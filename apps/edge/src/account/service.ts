import { sealCredentials, stageFiles, type StageEnv, type Ticket } from "./stage";
import { resumeClone, type CloneTransport } from "./clone";
import { Maintenance, type Readers, type Transport } from "./gc";
import type { CtasReservation } from "../core/types";
// アカウントの権限の正本（Account DOの中身。段階0の計画07、ADR-0001 §3、仕様書 §4.3の13）。
//
// - 状態はcore.wasmの中にあり、状態を変えた記録（Entry）だけを順に永続化する。記録の数が権限の版。
// - Account DOで完結する文（SHOW・DCL・USE・カタログを更新しないDDL）は、wasmの呼び出しと記録の永続化を
//   同期的に（awaitを挟まずに）行う。DOは1つの要求の同期的な処理の間に別の要求を進めないので、判定と実行と
//   永続化が1つの単位になる。応答は永続化の後に返る（DOのoutput gate）。
// - カタログを更新するDDL（CREATE TABLE）は、認可と意図の永続化（execute）→ Iceberg側の作成 → 公開
//   （publish。認可と期待する版を確かめ直す）に分ける。作成を待つ間に別の要求が進んでよい。
// - ウェアハウスのDOは sync で記録を取り、写しを追いつかせる。
import type { ExternalId } from "../auth/auth";
import { CoreFailure, CoreTrap, CoreWasm, type StatementActor, checkActor, edgeError, errorBody, random128, uuid7 } from "../core/wasm";
import type {
  ApplyReply,
  Capability,
  ColumnChangeResult,
  ColumnPlan,
  CopyBatch,
  CoreError,
  CreateProof,
  CtasInput,
  CtasStep,
  Entry,
  InstanceGrant,
  InsertAction,
  InsertEngineRequest,
  InsertExecution,
  InsertLease,
  InsertPin,
  InsertState,
  InsertTarget,
  Limits,
  PendingColumns,
  PendingTable,
  ResultSet,
  SessionInfo,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
} from "../core/types";

/** 記録の保存先。append は同期的で、DOのSQLiteでは要求の応答より前に永続化される。 */
export interface LogStore {
  /** 保存してある記録の数（= 版）。 */
  head(): number;
  /** `version` 番目（1始まり）の記録として追加する。 */
  append(version: number, entry: Entry): void;
  /** `after` 番目の次から、最大 `limit` 件。 */
  read(after: number, limit: number): Entry[];
}

/** Iceberg側のテーブルを作る（`warehouse`（オブジェクトID）のエンジンの POST /v1/tables）。 */
export interface PhysicalTables {
  clone?: CloneTransport;
  findCreated?(warehouse: string, pending: PendingTable): Promise<CreateProof | null>;
  insertStep?(warehouse: string, request: InsertEngineRequest, execution?: InsertExecution): Promise<string>;
  reconcileData?(warehouse: string, intent: import("../core/types").DataIntent): Promise<string>;
  /** Iceberg側のテーブルを作り、そのschema IDを返す（分からなければ undefined）。 */
  create(warehouse: string, pending: PendingTable): Promise<number | undefined>;
  /** Icebergに列の変更をコミットする（メタデータだけ）。 */
  alterColumns(warehouse: string, pending: PendingColumns): Promise<ColumnChangeResult>;
}

/**
 * ウェアハウスの実体（仕様書 §6.3）。状態の正本はカタログで、実体の起動・停止はウェアハウスのDO（門）が行う。
 * 門はオブジェクトIDで引く（改名の後も同じ門。置き換えたウェアハウスは別の門）。作成・変更・改名・削除の文の後に、
 * そのウェアハウスのDOにカタログの状態を読み直させて合わせる。
 */
export interface WarehouseInstances {
  reconcile(warehouse: string): Promise<void>;
  /** 実行中とキューの文をすべて中断する（`ALTER WAREHOUSE ... ABORT ALL QUERIES`）。 */
  abort(warehouse: string): Promise<void>;
}

export interface AccountConfig {
  stage?: StageEnv;
  account: string;
  adminUser: string;
  /** 外部IDの発行元（認証の発行者。auth.ts の authIssuer）。 */
  issuer: string;
  /**
   * 真なら、最初の管理者をセットアップ用の資格情報で作る（仕様書 §4.1。本番の既定）。偽なら `adminUser` を
   * 外部IDの `sub` とする管理者を最初から置く（開発用のセッションとテスト）。
   */
  setupCredential?: boolean;
  /** デプロイ時に設定した最初の管理者の外部ID（与えると `setupCredential` より優先する）。 */
  firstAdmin?: ExternalId;
  /** 費用の上限（デプロイの設定。仕様書 §6.4）。省くと記録してある上限を変えない。 */
  limits?: Limits;
}

/** 上限なし（既定）。 */
export const NO_LIMITS: Limits = { max_instances: null, daily_run_seconds: null, storage_bytes: null, warm_pool: 0 };

/**
 * 環境変数から費用の上限を読む（仕様書 §6.4）。どれも0以上の整数で、空なら上限なし（待機プールは0）。
 * 読めない値はデプロイの誤りなので、起動を失敗させる（黙って上限なしにしない）。
 *
 * | 変数 | 上限 |
 * |---|---|
 * | `MAX_RUNNING_INSTANCES` | 同時に動くインスタンスの数（サイズの変更中の2つ目と待機プールを含む） |
 * | `DAILY_RUN_SECONDS` | 1日（UTC）にインスタンスが動く時間の合計（秒） |
 * | `STORAGE_LIMIT_BYTES` | 保存量（コミットが書いたバイト数と、結果不明の操作が回収を止めているバイト数） |
 * | `WARM_POOL_SIZE` | 待機プールのインスタンスの数（既定0） |
 */
export function limitsFromEnv(env: {
  MAX_RUNNING_INSTANCES?: string | undefined;
  DAILY_RUN_SECONDS?: string | undefined;
  STORAGE_LIMIT_BYTES?: string | undefined;
  WARM_POOL_SIZE?: string | undefined;
}): Limits {
  const read = (name: keyof typeof env, max: number): number | null => {
    const v = (env[name] ?? "").trim();
    if (v === "") return null;
    if (!/^\d+$/.test(v) || !Number.isSafeInteger(Number(v)) || Number(v) > max) {
      throw new Error(`${name} must be an integer from 0 to ${max} (got ${JSON.stringify(v)})`);
    }
    return Number(v);
  };
  return {
    max_instances: read("MAX_RUNNING_INSTANCES", 0xffff_ffff),
    daily_run_seconds: read("DAILY_RUN_SECONDS", Number.MAX_SAFE_INTEGER),
    storage_bytes: read("STORAGE_LIMIT_BYTES", Number.MAX_SAFE_INTEGER),
    warm_pool: read("WARM_POOL_SIZE", 0xffff_ffff) ?? 0,
  };
}

function sameLimits(a: Limits, b: Limits): boolean {
  return (
    a.max_instances === b.max_instances &&
    a.daily_run_seconds === b.daily_run_seconds &&
    a.storage_bytes === b.storage_bytes &&
    a.warm_pool === b.warm_pool
  );
}

/** 最初の管理者の決め方（仕様書 §4.1）。 */
export type FirstAdminMode = "setup" | "dev" | ExternalId;

/**
 * 環境変数から最初の管理者の決め方を読む。`FIRST_ADMIN_SUBJECT` があれば、その外部IDの人（発行者は
 * `FIRST_ADMIN_ISSUER`、なければ `OIDC_ISSUER`）。`FIRST_ADMIN=dev` は開発用。既定はセットアップ用の資格情報。
 */
export function firstAdminFromEnv(env: {
  FIRST_ADMIN?: string | undefined;
  FIRST_ADMIN_SUBJECT?: string | undefined;
  FIRST_ADMIN_ISSUER?: string | undefined;
  OIDC_ISSUER?: string | undefined;
}): FirstAdminMode {
  const subject = env.FIRST_ADMIN_SUBJECT ?? "";
  if (subject !== "") {
    if (env.FIRST_ADMIN === "dev") throw new Error("FIRST_ADMIN=dev cannot be combined with FIRST_ADMIN_SUBJECT");
    const issuer = env.FIRST_ADMIN_ISSUER || env.OIDC_ISSUER || "";
    if (issuer === "") throw new Error("FIRST_ADMIN_SUBJECT needs FIRST_ADMIN_ISSUER (or OIDC_ISSUER)");
    return { issuer, subject };
  }
  return env.FIRST_ADMIN === "dev" ? "dev" : "setup";
}

/** 最初の管理者の決め方を、Account DO の設定にする。 */
export function firstAdminConfig(mode: FirstAdminMode): Pick<AccountConfig, "setupCredential" | "firstAdmin"> {
  if (mode === "setup") return { setupCredential: true };
  if (mode === "dev") return { setupCredential: false };
  return { setupCredential: false, firstAdmin: mode };
}

/** ウェアハウスの文の操作IDは段階1Aの1A-04で受け付ける（同じ文を二重に実行しないよう、黙って無視しない）。 */
export function operationIdsForWarehouse(): CoreFailure {
  return edgeError(
    "FEATURE_NOT_SUPPORTED",
    "This warehouse statement does not support an operation ID.",
  );
}

/** クライアントの操作IDの形（UUID）。版（UUIDv7）と時刻は Account DO の台帳で確かめる。 */
export function isOperationId(value: string): boolean {
  return /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(value);
}

/** セットアップ用の資格情報の要約（記録には資格情報そのものを残さない）。 */
export async function credentialDigest(token: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** ログインの結果。利用者でなければ登録待ちか、受け付けない。 */
export type LoginResult =
  | { kind: "session"; session: SessionInfo }
  | { kind: "registration"; registration: string }
  | { kind: "rejected"; reason: string };

export interface UploadAdmission {
  operation: string;
  objectId: string;
  sql: string;
  actor: StatementActor;
  queryId: string;
}
export interface UploadResult {
  outcome: WriteOutcome;
  executedOn?: string;
}

export type WriteOutcome =
  | { state: "COMMITTED"; rows: string | null; merge?: string[]; copy?: ResultSet }
  | { state: "COMMITTED"; status: string; missing: boolean }
  | { state: "FAILED"; error: CoreError }
  | { state: "UNKNOWN" };

export function writeOutcome({ state, result, statement, missing }: Pick<InsertState, "state" | "result" | "statement" | "missing">): WriteOutcome {
  if (state === "COMMITTED" && statement === "MERGE") {
    // Keep Int64 counts as decimal strings across the JS boundary.
    if (!result || !/^\[\d+,\d+,\d+\]$/.test(result))
      throw edgeError("INTERNAL_ERROR", "The committed MERGE counts are unavailable.");
    return { state, rows: null, merge: result.slice(1, -1).split(",") };
  }
  if (state === "COMMITTED" && statement === "COPY INTO") {
    if (result === null) throw edgeError("INTERNAL_ERROR", "The committed COPY report is unavailable.");
    const reports = JSON.parse(result) as {
      file: { name: string };
      status: string;
      parsed: number;
      loaded: number;
      errors: number;
    }[];
    return {
      state,
      rows: null,
      copy: {
        columns: [
          { name: "file", type: "text" },
          { name: "status", type: "text" },
          { name: "rows_parsed", type: "int" },
          { name: "rows_loaded", type: "int" },
          { name: "errors_seen", type: "int" },
        ],
        rows: reports.map((r) => [r.file.name, r.status, r.parsed, r.loaded, r.errors]),
      },
    };
  }
  if (state === "COMMITTED" && statement === "TRUNCATE") {
    if (result === null) throw edgeError("INTERNAL_ERROR", "The committed TRUNCATE status is unavailable.");
    return { state, status: result, missing: missing === true };
  }
  if (state === "COMMITTED") return { state, rows: result !== null && /^\d+$/.test(result) ? result : null };
  if (state === "FAILED") {
    // Preparation failures retain their SQL error. Older journals store plain text,
    // or the prepared row count when the catalog proves the child did not commit.
    let saved;
    try { saved = JSON.parse(result ?? "null"); } catch { /* legacy reason */ }
    if (saved?.body && typeof saved.body.code === "string" && typeof saved.body.message === "string" &&
        typeof saved.body.sqlstate === "string" && Number.isInteger(saved.status) && saved.status >= 400 && saved.status <= 599) {
      return { state, error: { ...saved.body, status: saved.status } };
    }
    const message = statement !== "COPY INTO" && statement !== "MERGE" && result && result !== "Statement executed successfully." && !/^\d+$/.test(result) ? result : `The ${statement ?? "INSERT"} did not commit.`;
    return { state, error: { code: "COMMIT_CONFLICT", sqlstate: "40001", status: 409, message } };
  }
  if (state === "UNKNOWN") return { state };
  throw edgeError("INTERNAL_ERROR", `Unexpected INSERT outcome: ${state}`);
}

export type ExecuteResult = { executedOn?: string } & (
  /**
   * `warehouse` は文の後のセッションのウェアハウスの名前、`warehouse_id` はそのオブジェクトID（利用者が次のウェアハウスの
   * 文で知らせる。ウェアハウスのDOを引く）。
   */
  | { kind: "rows"; show?: string; ticket?: Ticket; rows: ResultSet; version: number; warehouse: string | null; warehouse_id: string | null; operation?: string }
  | { kind: "truncate"; operation: string; status: string; missing: boolean; version: number; queryTag: string; queryId: string }
  | { kind: "merge"; counts: string[]; operation: string; version: number; queryTag: string; queryId: string }
  | ({ kind: "insert" } | { kind: "delete" } | { kind: "update" }) & { operation: string; rows: string; version: number; queryTag: string; queryId: string }
  | { kind: "warehouse"; warehouse: string | null; warehouse_id: string | null }
);

const SYNC_LIMIT_MAX = 1000;

/**
 * 新しく作るアカウントの記録の形式（crates/adapters/cloudflare の `LOG_FORMAT` と同じ値）。形式1では、記録の `now`
 * （この時計のミリ秒）をコアがマイクロ秒に直し、登録待ちの受付の頻度の上限を当てる。既存のアカウントは、作ったときの
 * 形式のまま適用し直す。
 */
export const LOG_FORMAT = 1;

export class AccountService {
  private readonly operations = new Map<string, Promise<void>>();
  private core: CoreWasm | undefined;
  private maintenance?: Maintenance;

  enableCollection(readers: Readers) {
    this.maintenance = new Maintenance(readers);
  }

  pendingReads(owner: string) {
    if (!this.maintenance) throw Error("GC is not configured");
    return this.maintenance.readers.pending(owner);
  }

  readLease(id: string, active: boolean, owner?: string) {
    if (!this.maintenance) throw Error("GC is not configured");
    if (active && this.gcLocked()) throw edgeError("CATALOG_VERSION_CHANGED", "GC publication fence active");
    this.maintenance.lease(id, active, owner);
  }

  private gcLocked() {
    return this.state().call({op:"gc_locked"}).locked;
  }

  collect(send: Transport) {
    if (!this.maintenance) throw Error("GC is not configured");
    return this.maintenance.collect(
      () => this.state().call({op:"gc_inventory", now:this.clock()}),
      (generation,now,roots,finish,storage) => this.apply({type:"gc_checkpoint",generation,now,roots,finish,...(storage===undefined ? {} : {storage_bytes:storage})}),
      send,
    );
  }

  constructor(
    private readonly module: WebAssembly.Module,
    private readonly log: LogStore,
    private readonly physical: PhysicalTables,
    private readonly config: AccountConfig,
    private readonly clock: () => number = Date.now,
    private readonly instances?: WarehouseInstances,
  ) {}

  /** 記録をすべて適用した状態。初回は作る（Bootstrapを記録する）。 */
  private state(): CoreWasm {
    if (this.core !== undefined) return this.core;
    const core = new CoreWasm(this.module);
    const head = this.log.head();
    let applied = 0;
    while (applied < head) {
      const entries = this.log.read(applied, SYNC_LIMIT_MAX);
      if (entries.length === 0) throw edgeError("INTERNAL_ERROR", `the log ends at ${applied} but head is ${head}`);
      for (const entry of entries) {
        const r = core.call({ op: "apply", entry });
        if (!r.changed || r.version !== applied + 1) {
          throw edgeError("INTERNAL_ERROR", `replaying entry ${applied + 1} did not reproduce the state`);
        }
        applied++;
      }
    }
    this.core = core;
    if (head === 0) {
      this.apply({
        type: "bootstrap",
        account: this.config.account,
        admin_user: this.config.adminUser,
        issuer: this.config.firstAdmin?.issuer ?? this.config.issuer,
        seed: random128(),
        now: this.clock(),
        setup_credential: this.config.firstAdmin === undefined && (this.config.setupCredential ?? false),
        format: LOG_FORMAT,
        ...(this.config.firstAdmin === undefined ? {} : { admin_subject: this.config.firstAdmin.subject }),
      });
    }
    // デプロイの設定の上限が記録と違えば、記録する（写しも同じ上限で判定する）。
    const limits = this.config.limits;
    if (limits !== undefined && !this.gcLocked() && !sameLimits(core.call({ op: "limits" }), limits)) {
      this.apply({ type: "set_limits", ...limits });
    }
    return core;
  }

  /**
   * 記録を適用し、状態が変わったら永続化する。awaitを挟まない。
   * wasmが落ちた・永続化に失敗した場合は、メモリの状態を捨てて次の要求で記録から作り直す。
   */
  private apply(entry: Entry): ApplyReply {
    // 旧ログは表制約を読み飛ばす文法で再生する。新しい文には適用時から同じ版を記録する。
    if (entry.type === "execute" || entry.type === "execute_columns" || entry.type === "prepare_create") {
      entry = { ...entry, ddl_v2: true };
    }
    const core = this.state();
    let r;
    try {
      r = core.call({ op: "apply", entry });
    } catch (e) {
      // コアのエラーでは状態は変わっていない。wasmが落ちたら作り直す。
      if (e instanceof CoreFailure) throw e;
      this.core = undefined;
      throw edgeError("INTERNAL_ERROR", e instanceof CoreTrap ? e.message : String(e));
    }
    if (r.changed) {
      try {
        const expected = this.log.head() + 1;
        if (r.version !== expected) throw edgeError("INTERNAL_ERROR", `version ${r.version} != ${expected}`);
        this.log.append(r.version, entry);
      } catch (e) {
        // メモリの状態が記録より進んだ。捨てて、次の要求で記録から作り直す。
        this.core = undefined;
        throw e;
      }
    }
    return r.reply;
  }

  reserveSequences(ids: Record<string, number>) {
    const reply = this.apply({ type: "reserve_sequences", ids });
    if ("error" in reply) throw new CoreFailure(reply.error);
    if (reply.kind !== "sequences") throw edgeError("INTERNAL_ERROR", "Missing sequence reservation.");
    return reply.ranges;
  }

  private withSequences(pin: InsertPin, sequences?: Record<string, number> | null) {
    return sequences ? { ...pin, ranges: this.reserveSequences(sequences) } : pin;
  }

  version(): number {
    this.state();
    return this.log.head();
  }

  /** 写しのための記録。応答の head はこの時点の版。 */
  sync(after: number, limit: number): SyncPage {
    this.state();
    const head = this.log.head();
    const n = Math.max(1, Math.min(limit, SYNC_LIMIT_MAX));
    return { head, entries: after >= head ? [] : this.log.read(Math.max(0, after), n) };
  }

  /**
   * セットアップ用の資格情報を示した人（検証はエッジで済ませる）を、最初の管理者にする。`credential` は資格情報の
   * 要約。セットアップの後に、まだ使っていない資格情報が示されたら、管理者の復旧になる（`recovered`）。
   * 復旧は Account DO の記録に残り（監査の記録）、ここでもログに1行書く。
   */
  completeSetup(name: string, id: ExternalId, credential: string): { recovered: boolean } {
    const now = this.clock();
    const r = this.apply({
      type: "complete_setup",
      name,
      issuer: id.issuer,
      subject: id.subject,
      seed: random128(),
      now,
      credential,
    });
    if ("error" in r) throw new CoreFailure(r.error);
    const recovered = r.kind === "done" && r.recovered === true;
    if (recovered) {
      console.warn(JSON.stringify({ event: "admin_recovered", admin: name, issuer: id.issuer, subject: id.subject, at: new Date(now).toISOString() }));
    }
    return { recovered };
  }

  /**
   * 認証済みの外部IDでセッションを開く。同じ鍵のセッションがあれば、それを使う（MCPのクライアントごとの
   * セッション）。利用者がいなければ登録待ちにする（権限は何も持たない）。
   */
  login(session: string, id: ExternalId, displayName: string | null): LoginResult {
    const { issuer, subject } = id;
    const core = this.state();
    // 同じ鍵のセッションは、持ち主が今もこの外部IDの利用者のときだけ使い回す（外部IDの付け替えや無効化の後は
    // 開き直す。同じ鍵の古いセッションは置き換えられる）。
    if (core.call({ op: "session_owner", session, issuer, subject }).owner) {
      return { kind: "session", session: core.call({ op: "session", session }) };
    }
    const r = this.apply({
      type: "open_session_for",
      key: session,
      issuer,
      subject,
      display_name: displayName,
      seed: random128(),
      now: this.clock(),
    });
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind === "session" || r.kind === "registration" || r.kind === "rejected") return r;
    throw edgeError("INTERNAL_ERROR", `unexpected reply ${r.kind}`);
  }

  openSession(session: string, user: string): SessionInfo {
    const r = this.apply({ type: "open_session", key: session, user });
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind !== "session") throw edgeError("INTERNAL_ERROR", "unexpected reply");
    return r.session;
  }

  /** 開発用の利用者の作成（計画08のログインが入るまで）。 */
  devCreateUser(
    session: string,
    user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean },
  ): void {
    const r = this.apply({
      type: "dev_create_user",
      session,
      name: user.name,
      issuer: this.config.issuer,
      subject: user.subject,
      default_role: user.defaultRole ?? null,
      no_secondary_roles: user.noSecondaryRoles ?? false,
      seed: random128(),
      now: this.clock(),
    });
    if ("error" in r) throw new CoreFailure(r.error);
  }

  queryTargets(session: string, actor?: StatementActor) {
    if (actor) checkActor(this.sessionInfo(session), actor);
    return this.state().call({op: "query_targets", session});
  }

  // CLI の許可を別の利用者に引き継がない。login と違い、古い鍵での開き直しは行わない。
  ownsSession(session: string, id: ExternalId, userId: string): boolean {
    const state = this.state();
    return state.call({ op: "session_owner", session, ...id }).owner &&
      state.call({ op: "session", session }).user_id === userId;
  }

  workbenchSession(session: string) {
    return this.state().call({ op: "workbench_session", session });
  }

  sessionInfo(session: string): SessionInfo {
    return this.state().call({ op: "session", session });
  }

  /** オブジェクトIDのウェアハウスの状態（ウェアハウスのDOが実体を合わせるのに使う。なければ null）。 */
  warehouse(id: string): WarehouseInfo | null {
    return this.state().call({ op: "warehouse", id });
  }

  /** 名前（正規化済み）のウェアハウスのオブジェクトID（なければ null。運用とテストで門を引く）。 */
  warehouseId(name: string): string | null {
    return this.state().call({ op: "warehouse_id", name }).id;
  }

  /** 停止中でないウェアハウスのオブジェクトID（ネイティブ版のエッジの再起動の後に、門と自動停止のタイマーを作り直す）。 */
  activeWarehouses(): string[] {
    return this.state().call({ op: "active_warehouses" }).ids;
  }

  /**
   * ウェアハウスのDOが知らせる実体の出来事を記録し、記録の後の状態を返す。停止中のクエリの到着で
   * `AUTO_RESUME = FALSE` なら WAREHOUSE_SUSPENDED。`gate` は知らせた門の名前（停止中になったら、その門の稼働を
   * 閉じる。仕様書 §6.4）。
   */
  warehouseEvent(id: string, event: WarehouseReport, gate: string): WarehouseInfo {
    const r = this.apply({ type: "warehouse_event", warehouse: id, event, now: this.clock(), gate });
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind !== "warehouse_state") throw edgeError("INTERNAL_ERROR", `unexpected reply ${r.kind}`);
    return r.warehouse;
  }

  /**
   * インスタンスの起動の許可を求める（費用の上限。仕様書 §6.4）。許されたら稼働を記録する。`instance` は
   * ウェアハウスのDOが決めるインスタンスの名前。`replaces` があれば、その名前で動いている稼働を付け替える
   * （`CREATE OR REPLACE` で動いている実体を使い続ける。枠を空けない）。
   */
  instanceStart(instance: string, size: string, replaces?: string): InstanceGrant {
    const r = this.apply({ type: "instance_start", instance, size, now: this.clock(), ...(replaces === undefined ? {} : { replaces }) });
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind !== "instance") throw edgeError("INTERNAL_ERROR", `unexpected reply ${r.kind}`);
    const { kind: _kind, ...grant } = r;
    return grant;
  }

  /** インスタンスの停止を記録する（動いていなければ何もしない）。 */
  instanceStop(instance: string): void {
    const r = this.apply({ type: "instance_stop", instance, now: this.clock() });
    if ("error" in r) throw new CoreFailure(r.error);
  }

  /** 門 `gate` のサイズ `size` の実体を止めた（どの名前で記録したか門が分からない）。その門とサイズの稼働を閉じる。 */
  gateInstanceStop(gate: string, size: string): void {
    const r = this.apply({ type: "gate_instance_stop", gate, size, now: this.clock() });
    if ("error" in r) throw new CoreFailure(r.error);
  }

  /** 動いているインスタンスが、1日の実行時間の上限の中で続けてよいか。 */
  instanceRenew(): InstanceGrant {
    return this.state().call({ op: "instance_renew", now: this.clock() });
  }

  /** コミットが書いたバイト数を、保存量に足す。 */
  storageAdded(bytes: number): void {
    if (!Number.isSafeInteger(bytes) || bytes <= 0) return;
    const r = this.apply({ type: "storage_added", bytes });
    if ("error" in r) throw new CoreFailure(r.error);
  }

  /**
   * 制御プレーンの文を実行する。`allowed` はトークンのスコープ（計画08）。
   * ウェアハウスの文なら実行せずに、セッションのウェアハウスを返す。
   */
  async execute(session: string, sql: string, allowed?: Capability[], operationId?: string, actor?: StatementActor, queryId: string = crypto.randomUUID(), expectedVersion?: number): Promise<ExecuteResult> {
    // The comparison and admission must be synchronous inside the operation queue.
    const checkSelection = () => {
      if (expectedVersion !== undefined && this.version() !== expectedVersion) {
        throw edgeError("STALE_TABLE_SELECTION", "The account changed after the table was selected.");
      }
    };
    // 操作 ID の順番待ちをする経路では、順番が回ってきた時点でも照合する。
    const run = () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      checkSelection();
      return this.executeStatement(session, sql, allowed, operationId);
    };
    const classification = this.state().call({ op: "classify", sql });
    if (classification.credentials) {
      // Keep the original SQL out of the durable log and its warehouse replicas.
      sql = await sealCredentials(this.config.stage, classification.credentials, sql);
    }
    if (classification.files) {
      if (operationId !== undefined) throw operationIdsForWarehouse();
      this.checkScope(session, sql, allowed);
      const plan = () => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        return this.state().call({ op: "stage_plan", session, sql });
      };
      const result = await stageFiles(this.config.stage, plan, (pattern, keys) =>
        this.state().call({ op: "stage_match", pattern, keys }),
      );
      return { ...this.rows(session, result.rows), ...(result.ticket && { ticket: result.ticket }) };
    }
    if (classification.reconcile_operation !== undefined) {
      // Serialize with the original writer, including its network round trip.
      return this.withOperation(classification.reconcile_operation, run);
    }
    if (classification.clone_object) {
      const operation = operationId ?? uuid7(this.clock());
      return this.withOperation(operation, async () => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        this.checkScope(session, sql, allowed);
        checkSelection();
        const initial = this.apply({ type: "prepare_clone", session, sql, operation, seed: random128(), now: this.clock() });
        const result = await resumeClone(session, initial, this.physical.clone, e => this.apply(e), this.clock);
        return { ...this.rows(session, result.rows), operation };
      });
    }
    if (classification.alter_columns) {
      return this.durableColumns(session,sql,operationId ?? uuid7(this.clock()),undefined,allowed,operationId !== undefined,actor);
    }
    // 操作の確定結果を返すだけの再送は、選択中のウェアハウスの履歴に加えない。
    const audit: { executedOn?: string } = {};
    const recordWarehouse = (id: string) => { audit.executedOn = id; };
    if (classification.ctas) {
      const result = await this.durableCtas(session, sql, operationId ?? uuid7(this.clock()), undefined, allowed, recordWarehouse, actor, queryId);
      if (!result.operation) throw edgeError("INTERNAL_ERROR", "Missing CTAS operation.");
      return { ...this.rows(session, result.rows), operation: result.operation, ...audit };
    }
    const requiresJournal = classification.copy_into || classification.merge || classification.overwrite;
    if (requiresJournal) operationId ??= uuid7(this.clock());
    if (operationId === undefined) return run();
    if (classification.empty_create) return this.durableCreate(session, sql, operationId, allowed, undefined, actor);
    if (requiresJournal || classification.insert_values || classification.insert_select ||
        classification.simple_delete || classification.simple_update || classification.truncate) {
      const queryTag = this.sessionInfo(session).query_tag ?? "";
      const result = await this.durableWrite(session, sql, operationId, undefined, allowed, queryId, recordWarehouse, actor);
      if (result.state === "FAILED") throw new CoreFailure(result.error);
      if (result.state === "UNKNOWN") throw edgeError("OPERATION_OUTCOME_UNKNOWN", "The write requires reconciliation.");
      if ("status" in result) return { kind: "truncate", operation: operationId, status: result.status,
        missing: result.missing, version: this.version(), queryId, queryTag, ...audit };
      if (result.merge) return { kind: "merge", counts: result.merge, operation: operationId, version: this.version(), queryId, queryTag, ...audit };
      if (result.copy) return { ...this.rows(session, result.copy), operation: operationId, ...audit };
      if (result.rows === null || BigInt(result.rows) > 0x7fffffffffffffffn)
        throw edgeError("INTERNAL_ERROR", "The write committed but its affected row count is unavailable.");
      return { kind: classification.simple_delete ? "delete" : classification.simple_update ? "update" : "insert", operation: operationId, rows: result.rows, version: this.version(), queryId, queryTag, ...audit };
    }
    return this.withOperation(operationId, run);
  }

  private writeExecution(session: string, queryId: string = crypto.randomUUID()): InsertExecution {
    const info = this.sessionInfo(session);
    return { queryId, user: info.user_id ?? "", tag: info.query_tag ?? "",
      queueSeconds: info.statement_queued_timeout_in_seconds, runSeconds: info.statement_timeout_in_seconds,
      queuedMs: 0, ranMs: 0 };
  }

  /** Charge each pre-commit stage against the same statement budget. */
  private async ctasStage<T>(warehouse: string, request: Extract<InsertEngineRequest,
    { stage: "plan_ctas" | "inspect" | "prepare_ctas" }>, execution: InsertExecution): Promise<T> {
    if (!this.physical.insertStep) throw edgeError("INTERNAL_ERROR", "Missing CTAS transport.");
    const raw = await this.physical.insertStep(warehouse, request, execution);
    const { queueUsedMs = 0, runUsedMs = 0, ...result } = JSON.parse(raw);
    execution.queuedMs += queueUsedMs;
    execution.ranMs += runUsedMs;
    return result as T;
  }

  /** Internal admission only. Call under the operation slot shared with reconciliation. */
  private async reserveCtas(session: string, sql: string, operation: string, execution = this.writeExecution(session), actor?: StatementActor) {
    const entry = {type:"admit_ctas" as const, session, operation, query_id:execution.queryId, sql, seed:random128(), now:this.clock()};
    const result = this.apply({...entry, input:null});
    if ("error" in result) throw new CoreFailure(result.error);
    if (result.kind !== "inspect_ctas") return result;
    const target = result.target;
    const previous = target && await this.ctasStage<InsertPin>(result.warehouse, {
      stage: "inspect", operation, namespace: target.namespace, table: target.table,
    }, execution);
    const input = await this.ctasStage<CtasInput>(result.warehouse,
      { stage: "plan_ctas", request: result.request }, execution);
    if (previous && target) {
      input.previous = previous;
      input.target_version = target.version;
    }
    if (actor) checkActor(this.sessionInfo(session), actor);
    const reserved = this.apply({ ...entry, input });
    if ("error" in reserved) throw new CoreFailure(reserved.error);
    return reserved;
  }

  async admitCtas(session:string, sql:string, operation:string) {
    return this.withOperation(operation, () => this.reserveCtas(session, sql, operation));
  }

  /** Serialize scope checks and admission with retries and administrator reconciliation. */
  async durableCtas(
    session: string,
    sql: string,
    operation: string,
    checkpoint?: (stage: "reserved" | "claimed" | "created" | "committed" | "published") => void,
    allowed?: Capability[],
    recordWarehouse?: (id: string) => void,
    actor?: StatementActor,
    queryId?: string,
  ) {
    return this.withOperation(operation, async () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      this.checkScope(session, sql, allowed);
      const execution = this.writeExecution(session, queryId);
      const state = await this.reserveCtas(session, sql, operation, execution, actor);
      if (state.kind === "done") return state;
      if (state.kind !== "ctas_reserved") throw edgeError("INTERNAL_ERROR", "Missing CTAS reservation.");
      recordWarehouse?.(state.warehouse);
      const result = await this.resumeCtas(session, operation, state, execution, undefined, checkpoint);
      if (result.kind !== "done") throw edgeError("INTERNAL_ERROR", "Expected CTAS result.");
      return result;
    });
  }

  private async resumeCtas(
    session: string, operation: string, state: CtasReservation, execution: InsertExecution, actor?: string,
    checkpoint?: (stage: "reserved" | "claimed" | "created" | "committed" | "published") => void,
  ) {
    const engine = this.physical.insertStep?.bind(this.physical);
    const reconcile = this.physical.reconcileData?.bind(this.physical);
    if (!engine || !reconcile) throw edgeError("INTERNAL_ERROR", "CTAS recovery is unavailable.");
    const step = (action: CtasStep) => {
      const result = this.apply({ type: "step_ctas", ...(actor && {actor}), session, operation, step: action, now: this.clock() });
      if ("error" in result) throw new CoreFailure(result.error);
      return result;
    };
    const abandon = (error: unknown, created?: CreateProof) => {
      if (error instanceof CoreFailure &&
          (error.status < 500 || error.code === "STATEMENT_TIMEOUT" || error.code === "QUEUE_TIMEOUT")) {
        return step({ stage: "abandon", message: error.message, code: error.code,
          ...(created && { created_uuid: created.table_uuid }) });
      }
      throw error;
    };
    const { pending, warehouse } = state;
    let { pin, intent } = state;
    checkpoint?.("reserved");
    if (!pin) {
      const claim = step({ stage: "claim_create" });
      if (claim.kind !== "ctas_claim") throw edgeError("INTERNAL_ERROR", "Missing CTAS create claim.");
      if (claim.send) {
        checkpoint?.("claimed");
        try {
          await this.physical.create(warehouse, pending);
        } catch {
          /* The create may have committed. Inspect its marker. */
        }
        checkpoint?.("created");
      }
      const proof = await this.inspectCreate(warehouse, pending);
      if (!proof) {
        return step({ stage: "unknown", child: 0 });
      }
      try {
        pin = await this.ctasStage<InsertPin>(warehouse, {
          stage: "inspect", operation, namespace: pending.namespace, table: pending.physical,
        }, execution);
      } catch (error) {
        if (proof.schema_id !== 0) throw error;
        return abandon(error, proof);
      }
      if (pin.table_uuid !== proof.table_uuid || pin.schema_id !== proof.schema_id) {
        throw edgeError("OPERATION_OUTCOME_UNKNOWN", "CTAS create evidence changed.");
      }
      step({ stage: "created", pin });
    }
    if (!intent) {
      let prepared: { body: string };
      try {
        prepared = await this.ctasStage(warehouse,
          { stage: "prepare_ctas", operation, plan: state.plan, pin: this.withSequences(pin, state.sequences) }, execution);
      } catch (e) {
        return abandon(e);
      }
      const claimed = step({ stage: "prepared", body: prepared.body });
      if (claimed.kind !== "ctas_reserved" || !claimed.intent)
        throw edgeError("INTERNAL_ERROR", "Missing CTAS data claim.");
      intent = claimed.intent;
      try {
        await engine(warehouse, { stage: "send", ...intent });
      } catch {
        /* Resolve ambiguous responses from the snapshot evidence. */
      }
      checkpoint?.("committed");
    }
    let proof: string;
    try {
      proof = await reconcile(warehouse, { ...intent, child_id: 1 });
    } catch {
      proof = JSON.stringify({ kind: "unknown" });
    }
    const mappingAccess =
      JSON.parse(proof).kind === "committed" &&
      JSON.parse(await engine(warehouse, { stage: "check_ctas_mappings", plan: state.plan })) === true;
    const old = state.previous;
    const previous = old && mappingAccess && await this.ctasStage<InsertPin>(warehouse, {
      stage: "inspect", operation, namespace: old.namespace, table: old.table,
    }, execution);
    const result = step({ stage: "finish", proof, mapping_access: mappingAccess, ...(previous && { previous }) });
    if (result.kind !== "done") throw edgeError("INTERNAL_ERROR", "Expected CTAS result.");
    checkpoint?.("published");
    return result;

  }

  async durableCreate(session: string, sql: string, operation: string, allowed?: Capability[], checkpoint?: (stage: "claimed" | "sent") => void, actor?: StatementActor): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      this.checkScope(session, sql, allowed);
      if (!this.physical.findCreated) throw edgeError("INTERNAL_ERROR", "Creation recovery is unavailable.");
      let reply = this.apply({ type: "prepare_create", session, sql, operation, seed: random128(), now: this.clock() });
      if (!("error" in reply) && reply.kind === "durable_create") {
        const { warehouse, pending, send } = reply;
        if (send) {
          checkpoint?.("claimed");
          try { await this.physical.create(warehouse, pending); }
          catch { /* The catalog may have committed before the connection failed. */ }
          checkpoint?.("sent");
        }
        const proof = await this.inspectCreate(warehouse, pending);
        reply = this.apply({ type: "finish_create", session, operation, proof, now: this.clock() });
      }
      if ("error" in reply) throw new CoreFailure(reply.error);
      if (reply.kind !== "done" || !reply.operation) throw edgeError("INTERNAL_ERROR", "Unexpected CREATE result.");
      return { ...this.rows(session, reply.rows), operation: reply.operation };
    });
  }

  private async inspectCreate(warehouse: string, pending: PendingTable): Promise<CreateProof | null> {
    if (!this.physical.findCreated) throw edgeError("INTERNAL_ERROR", "Creation recovery is unavailable.");
    try { return await this.physical.findCreated(warehouse, pending); }
    catch { return null; } // An unavailable catalog cannot establish whether the send committed.
  }

  /** 表示済みの表 ID を要求する入口。通常の SQL と同じキューと台帳を通る。 */
  async upload(session: string, upload: UploadAdmission): Promise<UploadResult> {
    const info: { executedOn?: string } = {};
    const outcome = await this.durableWrite(
      session, upload.sql, upload.operation, undefined, undefined, upload.queryId,
      (id) => { info.executedOn = id; }, upload.actor, upload.objectId,
    );
    return { outcome, ...info };
  }

  /** Internal durable writer. Keep the per-ID slot until the lease holder finishes its work. */
  async withInsertLease<T>(
    session: string,
    sql: string,
    operation: string,
    inspect: (target: InsertTarget) => Promise<InsertPin>,
    work: (step: InsertLease | InsertState) => Promise<T>,
    admitted?: () => void,
    allowed?: Capability[],
    actor?: StatementActor,
    uploadTarget?: string,
    queryId: string = crypto.randomUUID(),
  ): Promise<T> {
    return this.withOperation(operation, async () => {
      const admit = (pin: InsertPin | null) => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if (allowed !== undefined) this.checkScope(session, sql, allowed);
        const request = { session, operation, query_id: queryId, sql, pin, now: this.clock() };
        return this.apply(uploadTarget === undefined
          ? { type: "admit_insert", ...request }
          : { type: "admit_upload", object_id: uploadTarget, ...request });
      };
      let state = admit(null);
      if ("error" in state) throw new CoreFailure(state.error);
      if (state.kind === "inspect_insert") state = admit(await inspect(state));
      if ("error" in state) throw new CoreFailure(state.error);
      if (state.kind !== "insert_state") throw edgeError("INTERNAL_ERROR", "Unexpected INSERT admission reply.");
      admitted?.();
      if (state.children || state.state !== "RUNNING") return work(state);
      const lease = this.apply({ type: "lease_insert", session, operation, epoch: state.epoch, now: this.clock() });
      if ("error" in lease) throw new CoreFailure(lease.error);
      if (lease.kind !== "prepare_insert") throw edgeError("INTERNAL_ERROR", "Unexpected INSERT lease reply.");
      return work(lease);
    });
  }

  /** Internal INSERT driver. The account log is authoritative across edge and engine restarts. */
  async durableWrite(
    session: string,
    sql: string,
    operation: string,
    checkpoint?: (point: "admitted" | "leased" | "files" | "child" | "claimed" | "sent") => void,
    allowed?: Capability[],
    queryId: string = crypto.randomUUID(),
    recordWarehouse?: (id: string) => void,
    actor?: StatementActor,
    uploadTarget?: string,
  ): Promise<WriteOutcome> {
    const physical = this.physical;
    if (!physical.insertStep || !physical.reconcileData)
      throw edgeError("INTERNAL_ERROR", "Missing durable INSERT transport.");
    const engine = physical.insertStep.bind(physical);
    const reconcile = physical.reconcileData.bind(physical);
    let queuedMs = 0;
    let ranMs = 0;
    const execution = (): InsertExecution => {
      return { ...this.writeExecution(session, queryId), queuedMs, ranMs };
    };
    const stage = (reserved?: CopyBatch) => stageFiles(
      this.config.stage,
      () => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        return this.state().call({ op: "stage_plan", session, sql });
      },
      (pattern, keys) => this.state().call({ op: "stage_match", pattern, keys }),
      reserved,
    );
    return this.withInsertLease(
      session,
      sql,
      operation,
      async ({ warehouse, namespace, table, request, copy }) => {
        const inspected = JSON.parse(await engine(warehouse, { stage: "inspect", operation, namespace, table, ...(request ? { request } : {}) }, execution()));
        const { queueUsedMs = 0, runUsedMs = 0, ...pin } = inspected;
        queuedMs = queueUsedMs;
        ranMs = runUsedMs;
        if (copy) {
          if (!pin.input) throw edgeError("INTERNAL_ERROR", "Missing COPY binding.");
          pin.input.copy = (await stage()).selection;
          if (!pin.input.copy) throw edgeError("INTERNAL_ERROR", "Missing COPY selection.");
        }
        return pin as InsertPin;
      },
      async (work) => {
        if (work.kind === "insert_state" && (work.state === "FAILED" || work.state === "COMMITTED")) return writeOutcome(work);
        const apply = (action: InsertAction) => {
          if (allowed !== undefined && (action.stage === "claim" || action.stage === "prepared" || action.stage === "prepared_status"))
            this.checkScope(session, sql, allowed);
          const reply = this.apply({
            type: "insert_step",
            session,
            operation,
            epoch: work.epoch,
            action,
            now: this.clock(),
          });
          if ("error" in reply) throw new CoreFailure(reply.error);
          return reply;
        };
        if (work.kind === "prepare_insert") recordWarehouse?.(work.warehouse);
        const check = work.kind === "prepare_insert"
          ? work.pin.input && { warehouse: work.warehouse, plan: work.pin.input.plan }
          : work.mapping_check;
        const mappingFailure = async () => {
          if (!check || JSON.parse(await engine(check.warehouse, { stage: "check_ctas_mappings", plan: check.plan })) === true) return;
          const failed = apply({ stage: "fail", reason: "DML policy mapping changed." });
          if (failed.kind !== "insert_result") throw edgeError("INTERNAL_ERROR", "Missing DML failure.");
          return writeOutcome(failed);
        };
        if (work.kind === "prepare_insert") {
          checkpoint?.("leased");
          let prepared: { body: string | null; rows: string } | { body: string | null; status: string };
          try {
            const batch = work.pin.input?.copy;
            const copy = batch && (await stage(batch)).read;
            if (batch && !copy) throw edgeError("INTERNAL_ERROR", "Missing COPY sources.");
            prepared = JSON.parse(
              await engine(work.warehouse, { stage: "prepare", operation, request: work.request, pin: this.withSequences(work.pin, work.sequences), ...(copy && { copy }) }, execution()),
            );
          } catch (error) {
            // No child exists yet. A failed preparation cannot have sent a commit.
            const failed = apply({ stage: "fail", reason: JSON.stringify(errorBody(error)) });
            if (failed.kind !== "insert_result") throw edgeError("INTERNAL_ERROR", "Missing preparation outcome.");
            return writeOutcome(failed);
          }
          checkpoint?.("files");
          // A zero-row result is final at preparation and never reaches claim.
          if (prepared.body === null && check) {
            const denied = await mappingFailure();
            if (denied) return denied;
          }
          const saved = "status" in prepared ? apply({ stage: "prepared_status", ...prepared }) : apply({ stage: "prepared", ...prepared });
          if (saved.kind !== "insert_result") throw edgeError("INTERNAL_ERROR", "Missing INSERT preparation outcome.");
          if (saved.state === "COMMITTED") return writeOutcome(saved);
          checkpoint?.("child");
        }
        // Once claimed, reconcile only. Before the first send recheck policy data,
        // including when a restarted edge resumes an already prepared child.
        if (check) {
          const denied = await mappingFailure();
          if (denied) return denied;
        }
        const dispatch = apply({ stage: "claim" });
        if (dispatch.kind === "insert_result") return writeOutcome(dispatch);
        if (dispatch.kind !== "insert_dispatch") throw edgeError("INTERNAL_ERROR", "Missing INSERT intent.");
        if (dispatch.send) checkpoint?.("claimed");
        let proof: string;
        try {
          proof = dispatch.send
            ? await engine(dispatch.warehouse, { stage: "send", ...dispatch.intent })
            : await reconcile(dispatch.warehouse, dispatch.intent);
        } catch {
          proof = '{"kind":"unknown"}';
        }
        if (dispatch.send) checkpoint?.("sent");
        const result = apply({ stage: "proof", proof });
        if (result.kind !== "insert_result") throw edgeError("INTERNAL_ERROR", "Missing INSERT outcome.");
        return writeOutcome(result);
      },
      () => checkpoint?.("admitted"),
      allowed,
      actor,
      uploadTarget,
      queryId,
    );
  }

  private async withOperation<T>(operationId: string, work: () => Promise<T>): Promise<T> {
    const key = operationId.replaceAll("-", "").toLowerCase();
    const previous = this.operations.get(key);
    let release!: () => void;
    const current = new Promise<void>((resolve) => { release = resolve; });
    this.operations.set(key, current);
    try {
      if (previous) await previous;
      return await work();
    } finally {
      release();
      if (this.operations.get(key) === current) this.operations.delete(key);
    }
  }

  private checkScope(session: string, sql: string, allowed?: Capability[]) {
    const core = this.state();
    const analysis = core.call({ op: "analyze", session, sql });
    if (allowed !== undefined) {
      const missing = analysis.capabilities.filter((c) => !allowed.includes(c));
      if (missing.length > 0) {
        throw new CoreFailure({
          code: "INSUFFICIENT_PRIVILEGES",
          sqlstate: "42501",
          status: 403,
          message: `The statement requires capabilities (${missing.join(",")}) that the token scope does not allow.`,
        });
      }
    }
    return analysis;
  }

  private async executeStatement(session: string, sql: string, allowed?: Capability[], operationId?: string): Promise<ExecuteResult> {
    const core = this.state();
    const analysis = this.checkScope(session, sql, allowed);
    if (analysis.route === "warehouse") {
      if (operationId !== undefined) throw operationIdsForWarehouse();
      const info = core.call({ op: "session", session });
      return { kind: "warehouse", warehouse: info.warehouse, warehouse_id: info.warehouse_id };
    }
    // 操作ID: クライアントが作ったもの（再送に使う）か、エッジが作るもの。状態を変える文は台帳に記録される。
    const operation = operationId ?? uuid7(this.clock());
    const reply = this.apply({
      type: "execute",
      session,
      sql,
      operation,
      seed: random128(),
      now: this.clock(),
      ...(operationId === undefined ? {} : { client_operation: true }),
    });
    if ("error" in reply) throw new CoreFailure(reply.error);
    switch (reply.kind) {
      case "done": {
        // Keep the version that produced the inspected rows across any awaits.
        const observed = this.log.head();
        await this.reconcile(reply.reconcile ?? [], reply.resume === true);
        // 中断できなければ文をエラーにする（中断したと答えない）。
        for (const id of reply.abort ?? []) await this.instances?.abort(id);
        const r = this.rows(session, reply.rows);
        return { ...r, ...((reply.show || reply.rows?.object_id) && { version: observed }), ...(reply.show && { show: reply.show }), ...(reply.operation && { operation: reply.operation }) };
      }
      case "warehouse":
        return { kind: "warehouse", warehouse: reply.warehouse, warehouse_id: reply.warehouse_id };
      case "column_step":
        if (!reply.actor || !reply.plan) throw edgeError("INTERNAL_ERROR","Missing column reconciliation context");
        return this.resumeColumns(session,reply);
      case "clone_step": {
        const recorded = await resumeClone(session, reply, this.physical.clone, e => this.apply(e), this.clock);
        return this.rows(session, recorded.rows);
      }
      case "reconcile_ctas": {
        const state = { ...reply.reservation, warehouse: reply.warehouse };
        const recorded = await this.resumeCtas(session, state.pending.operation, state, this.writeExecution(session), reply.actor);
        if (recorded.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected CTAS recovery reply.");
        return this.rows(session, recorded.rows);
      }
      case "reconcile_create": {
        const proof = await this.inspectCreate(reply.warehouse, reply.pending);
        const recorded = this.apply({ type: "admin_create_proof", session, actor: reply.actor,
          operation: reply.pending.operation, proof, now: this.clock() });
        if ("error" in recorded) throw new CoreFailure(recorded.error);
        if (recorded.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected CREATE recovery reply.");
        return this.rows(session, recorded.rows);
      }
      case "reconcile_data": {
        if (!this.physical.reconcileData) throw edgeError("INTERNAL_ERROR", "Catalog recovery is unavailable.");
        const proof = await this.physical.reconcileData(reply.warehouse, reply.intent);
        const recorded = this.apply({ type: "data_proof", actor: reply.actor, operation: reply.intent.operation, session, proof, now: this.clock() });
        if ("error" in recorded) throw new CoreFailure(recorded.error);
        if (recorded.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected recovery reply.");
        return this.rows(session, recorded.rows);
      }
      case "create_table":
        return this.createTable(session, reply.pending);
      case "alter_columns":
        return this.alterColumns(session, reply.pending);
      default:
        throw edgeError("INTERNAL_ERROR", `unexpected reply ${reply.kind}`);
    }
  }

  /**
   * ウェアハウスのDOに実体を合わせさせる。`RESUME` で起動できなければ、文をエラーにする（カタログは起動の失敗を
   * 受けて SUSPENDED に戻っている）。それ以外の文は、文の結果を変えない（作成・変更・改名・削除は済んでいる）。
   */
  private async reconcile(ids: string[], resume: boolean): Promise<void> {
    if (this.instances === undefined) return;
    for (const id of ids) {
      try {
        await this.instances.reconcile(id);
      } catch (e) {
        if (resume) throw e;
        console.warn(JSON.stringify({ event: "warehouse_reconcile_failed", warehouse: id, error: String(e) }));
      }
    }
  }

  private async createTable(session: string, pending: PendingTable): Promise<ExecuteResult> {
    let created = false;
    let schemaId: number | undefined;
    let failure: unknown;
    try {
      // Containerを起こす前に、セッションのウェアハウスを使えるか確かめる（ウェアハウスの文と同じ判定）。
      const { warehouse } = this.state().call({ op: "usable_warehouse", session });
      schemaId = await this.physical.create(warehouse, pending);
      created = true;
    } catch (e) {
      failure = e;
    }
    if (!created) {
      // 作れなかった。公開しない（作りかけのIceberg側のテーブルは回収の手順に任せる。仕様書 §7.4）。
      this.apply({ type: "abandon_table", session, operation: pending.operation, now: this.clock() });
      throw failure;
    }
    const reply = this.apply({
      type: "publish_table",
      session,
      operation: pending.operation,
      now: this.clock(),
      ...(schemaId === undefined ? {} : { schema_id: schemaId }),
    });
    if ("error" in reply) throw new CoreFailure(reply.error);
    if (reply.kind !== "done") throw edgeError("INTERNAL_ERROR", "unexpected reply");
    return this.rows(session, reply.rows);
  }

  // 列の変更: Icebergにコミットしてから公開する（仕様書 §4.3の13）。コミットできなければ公開しない。
  // 公開できなかった場合も、エンジンは公開済みのschema IDで読むので、コミットした変更は見えない。
  async durableColumns(session:string, sql:string, operation:string, checkpoint?:(stage:string)=>void, allowed?:Capability[], client=true, actor?: StatementActor):Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      this.checkScope(session, sql, allowed);
      const reply = this.apply({type:"execute_columns",session,sql,operation,seed:random128(),now:this.clock(),client_operation:client});
      if ("error" in reply) throw new CoreFailure(reply.error);
      if (reply.kind === "done") return {...this.rows(session,reply.rows),operation:reply.operation ?? operation.toLowerCase()};
      if (reply.kind !== "column_step") throw edgeError("INTERNAL_ERROR","Missing column intent");
      checkpoint?.("admitted");
      return this.resumeColumns(session,reply,checkpoint);
    });
  }

  private async resumeColumns(session:string, reply:Extract<ApplyReply,{kind:"column_step"}>, checkpoint?:(stage:string)=>void):Promise<ExecuteResult> {
    const {warehouse,pending} = reply;
    const {operation} = pending;
    let plan = reply.plan;
    const inspect = !!plan;
    if (!plan) {
      try {
        const result = await this.physical.alterColumns(warehouse,{...pending, mode:"prepare"});
        if (!result.table_uuid || result.base_schema_id === null) throw edgeError("INTERNAL_ERROR","Missing column pin");
        if (pending.change.kind === "set_not_null" && !result.checked_snapshot) {
          throw edgeError("INTERNAL_ERROR", "Missing NOT NULL validation snapshot");
        }
        plan = {...result, table_uuid:result.table_uuid,base_schema_id:result.base_schema_id};
      } catch (e) {
        const failure = e instanceof CoreFailure ? {code:e.code,sqlstate:e.sqlstate,message:e.message,status:e.status} : undefined;
        const result = this.apply({type:"claim_columns",operation,plan:null,now:this.clock(),...(failure ? {failure} : {})});
        if ("error" in result) throw new CoreFailure(result.error);
        throw e;
      }
      const claim = this.apply({type:"claim_columns",operation,plan,now:this.clock()});
      if ("error" in claim) throw new CoreFailure(claim.error);
      checkpoint?.("claimed");
    }
    let proof:ColumnPlan|null = null;
    if (plan.schema_id !== plan.base_schema_id) {
      try {
        const result = await this.physical.alterColumns(warehouse,{...pending,expected_schema_id:plan.base_schema_id,
          mode:inspect ? {inspect:plan.table_uuid} : plan.checked_snapshot !== undefined
            ? {commit_checked:{uuid:plan.table_uuid,snapshot:plan.checked_snapshot}}
            : {commit:plan.table_uuid}});
        if (result.table_uuid) proof = {...result,table_uuid:result.table_uuid,base_schema_id:plan.base_schema_id};
      } catch (e) {
        if (!inspect && e instanceof CoreFailure && e.code==="CATALOG_VERSION_CHANGED") {
          const rejected=this.apply({type:"reject_columns",operation,now:this.clock()});
          if ("error" in rejected) throw new CoreFailure(rejected.error);
          throw e;
        }
        // A lost response cannot authorize a second metadata commit.
      }
    }
    checkpoint?.("sent");
    const recorded = this.apply({type:"column_proof",session,operation,proof,now:this.clock(),...(reply.actor ? {actor:reply.actor} : {})});
    if ("error" in recorded) throw new CoreFailure(recorded.error);
    if (recorded.kind !== "done") throw edgeError("INTERNAL_ERROR","Unexpected column proof reply");
    return reply.actor ? this.rows(session,recorded.rows) : {...this.rows(session,recorded.rows),operation};
  }

  private async alterColumns(session: string, pending: PendingColumns): Promise<ExecuteResult> {
    let result: ColumnChangeResult | undefined;
    let failure: unknown;
    try {
      const { warehouse } = this.state().call({ op: "usable_warehouse", session });
      result = await this.physical.alterColumns(warehouse, pending);
    } catch (e) {
      failure = e;
    }
    if (result === undefined) {
      this.apply({ type: "abandon_columns", session, operation: pending.operation, now: this.clock() });
      throw failure;
    }
    const reply = this.apply({
      type: "publish_columns",
      session,
      operation: pending.operation,
      now: this.clock(),
      schema_id: result.schema_id,
      ...(result.added_field_id === null ? {} : { added_field: result.added_field_id }),
      // 公開できなかったとき、公開済みのschema IDを持たないテーブルの読み取りを変更前で固定する。
      ...(result.base_schema_id === null ? {} : { base_schema_id: result.base_schema_id }),
    });
    if ("error" in reply) throw new CoreFailure(reply.error);
    if (reply.kind !== "done") throw edgeError("INTERNAL_ERROR", "unexpected reply");
    return this.rows(session, reply.rows);
  }

  private rows(session: string, rows: ResultSet | undefined): Extract<ExecuteResult, { kind: "rows" }> {
    const info = this.sessionInfo(session);
    return {
      kind: "rows",
      rows: rows ?? { columns: [], rows: [] },
      version: this.log.head(),
      warehouse: info.warehouse,
      warehouse_id: info.warehouse_id,
    };
  }
}

/** メモリの記録（テストとNodeの開発用。計画09でSQLiteにする）。 */
export class MemoryLog implements LogStore {
  readonly entries: Entry[] = [];
  head(): number {
    return this.entries.length;
  }
  append(version: number, entry: Entry): void {
    if (version !== this.entries.length + 1) throw new Error(`append ${version} at ${this.entries.length}`);
    this.entries.push(structuredClone(entry));
  }
  read(after: number, limit: number): Entry[] {
    return structuredClone(this.entries.slice(after, after + limit));
  }
}
