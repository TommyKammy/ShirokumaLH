import { sealCredentials, stageFiles, type StageEnv, type Ticket } from "./stage";
import { resumeClone, type CloneTransport } from "./clone";
import { Maintenance, type Readers, type Transport } from "./gc";
import { MAINTENANCE_FROZEN_MESSAGE, maintenanceFrozenFailure } from "../freeze";
import type { CheckpointStatus, ReplayPlan } from "./checkpoint";
import {
  MemoryPatStore,
  type PatAccess,
  type PatCreateRequest,
  type PatIssued,
  type PatRevokeResult,
  type PatStore,
} from "./pat-store";
import type { BoundQuery, CtasReservation, PipePreflightEntry, QueryResult, StageAccess, StagePlan, StageQueryPlan, WarehouseRequest } from "../core/types";
import { arrowToCsv, base64ToBytes, sha256Hex } from "./export";
import { stageSelectSources, stageWriteExport } from "./stage";
import { redactSql, type AuditEvent } from "../audit";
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
import {
  createAiAdapterFromConfig,
  createDefaultAiLedger,
  invokeGovernedAi,
  readGovernedAiHistory,
  validateAiModelRegistration,
  type AiAccountConfig,
  type AiGovernanceDeps,
  type AiInvokeRequest,
  type AiLedgerLike,
} from "../ai/governance";
import { runAiSql, type AiSqlHost } from "../ai/sql-service";
import { runMlSql, type MlSqlHost } from "../ml/service";
import type { MlAction } from "../ml/contracts";
import { checkDeadline, scheduleDeadline } from "../mcp/deadline";
import type { AiSqlPlan } from "../ai/sql-batch";
import {
  ASSISTANT_DEADLINE_MS,
  type AssistantRequest,
  type AssistantScope,
  type AssistantStatus,
  isValidAssistantSuggestion,
  parseAssistantRequest,
} from "../ai/assistant";
import { CoreFailure, CoreTrap, CoreWasm, type StatementActor, checkActor, edgeError, errorBody, random128, uuid7 } from "../core/wasm";
import { normalizeRunId, pipeAuditEventId, pipeTerminalAudit, taskTerminalAudit } from "./run-audit";
import type {
  AiContext,
  AiModelRegistration,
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
  PipeRunInfo,
  QueryTargets,
  ResultSet,
  SessionIdentity,
  SessionInfo,
  StreamSourceProof,
  SyncPage,
  TaskRunInfo,
  WapEnginePin,
  WapReply,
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
  /** 任意: チェックポイントを使う再生計画。正本の連続性を確かめ、不正なチェックポイントは使わない。 */
  replayPlan?(): ReplayPlan;
  /** 任意: 正本から次の不変なチェックポイント区間を確定する。返り値は確定した記録の件数。 */
  sealCheckpoint?(force?: boolean): number;
  /** 任意: チェックポイントを正本から作り直す。 */
  rebuildCheckpoints?(): { segments: number; confirmed: number };
  /** 任意: チェックポイントの状態。 */
  checkpointStatus?(): CheckpointStatus;
}

/** Resource Monitor の期限を確かめるタイマー（Account DOのalarm、NodeのsetTimeout）。 */
export interface ResourceTimer {
  set(at: number): void;
  clear(): void;
}

/** Iceberg側のテーブルを作る（`warehouse`（オブジェクトID）のエンジンの POST /v1/tables）。 */
export interface PhysicalTables {
  clone?: CloneTransport;
  findCreated?(warehouse: string, pending: PendingTable): Promise<CreateProof | null>;
  insertStep?(warehouse: string, request: InsertEngineRequest, execution?: InsertExecution): Promise<string>;
  reconcileData?(warehouse: string, intent: import("../core/types").DataIntent): Promise<string>;
  /** Execute a fully bound read statement and return Arrow IPC bytes as base64. */
  executeQuery?(warehouse: string, query: BoundQuery, execution?: InsertExecution): Promise<QueryResult>;
  /** Iceberg側のテーブルを作り、そのschema ID（または固定した版）を返す（分からなければ undefined）。 */
  create(warehouse: string, pending: PendingTable): Promise<number | CreateProof | undefined>;
  /** Icebergに列の変更をコミットする（メタデータだけ）。 */
  alterColumns(warehouse: string, pending: PendingColumns): Promise<ColumnChangeResult>;
  /** Stream の元表の現在の版を確かめる（行識別子を持つ管理テーブルだけ）。 */
  streamSource?(warehouse: string, request: { namespace: string; table: string }): Promise<StreamSourceProof>;
}

/**
 * ウェアハウスの実体（仕様書 §6.3）。状態の正本はカタログで、実体の起動・停止はウェアハウスのDO（門）が行う。
 * 門はオブジェクトIDで引く（改名の後も同じ門。置き換えたウェアハウスは別の門）。作成・変更・改名・削除の文の後に、
 * そのウェアハウスのDOにカタログの状態を読み直させて合わせる。
 */
export interface WarehouseInstances {
  reconcile(warehouse: string): Promise<void>;
  /** 実行中とキューの文をすべて中断する（`ALTER WAREHOUSE ... ABORT ALL QUERIES` か Monitor の即時停止）。 */
  abort(warehouse: string, reason?: "abort" | "monitor"): Promise<void>;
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
  /** 開発・試験用の Task の1分（ミリ秒）。省くと既定の60秒。 */
  taskMinuteMs?: number;
  taskTiming?: (start: number, end: number) => void;
  /** 保守停止中（ACCOUNT_MAINTENANCE_FROZEN=1）。新しい記録・背景処理を止める。 */
  maintenanceFrozen?: boolean | (() => boolean);
  /** AI の配備設定と正本の台帳（未設定でも起動できる。設定は初回利用時に検証する）。 */
  ai?: AiAccountConfig;
  /** PAT の管理表（未指定ならメモリ。Account DO とネイティブ版は SQLite の account_pats を使う）。 */
  pats?: PatStore;
}

export type { AiInvokeRequest } from "../ai/governance";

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
/** 開発用: Task の SCHEDULE の1分の長さ（ミリ秒）。未設定なら undefined。 */
export function taskMinuteMsFromEnv(env: { DEV_TASK_MINUTE_MS?: string | undefined }): number | undefined {
  const v = (env.DEV_TASK_MINUTE_MS ?? "").trim();
  if (v === "") return undefined;
  if (!/^\d+$/.test(v) || Number(v) < 1 || Number(v) > 86_400_000) {
    throw new Error(`DEV_TASK_MINUTE_MS must be an integer from 1 to 86400000 (got ${JSON.stringify(v)})`);
  }
  return Number(v);
}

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
  | { state: "COMMITTED"; rows: string | null; merge?: string[]; copy?: ResultSet; profile?: string }
  | { state: "COMMITTED"; status: string; missing: boolean; profile?: string }
  | { state: "FAILED"; error: CoreError }
  | { state: "UNKNOWN" };

export function writeOutcome({ state, result, statement, missing }: Pick<InsertState, "state" | "result" | "statement" | "missing">, profile?: string): WriteOutcome {
  if (state === "COMMITTED" && statement === "MERGE") {
    // Keep Int64 counts as decimal strings across the JS boundary.
    if (!result || !/^\[\d+,\d+,\d+\]$/.test(result))
      throw edgeError("INTERNAL_ERROR", "The committed MERGE counts are unavailable.");
    return { state, rows: null, merge: result.slice(1, -1).split(","), ...(profile ? { profile } : {}) };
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
      ...(profile ? { profile } : {}),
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
  if (state === "COMMITTED" && (statement === "TRUNCATE" || statement === "CLUSTER BY" || statement === "DROP CLUSTERING KEY" || statement === "COMPACT")) {
    if (result === null) throw edgeError("INTERNAL_ERROR", `The committed ${statement} status is unavailable.`);
    return { state, status: result, missing: missing === true, ...(profile ? { profile } : {}) };
  }
  if (state === "COMMITTED") return { state, rows: result !== null && /^\d+$/.test(result) ? result : null, ...(profile ? { profile } : {}) };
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

export type ExecuteResult = { executedOn?: string; profile?: string } & (
  /**
   * `warehouse` は文の後のセッションのウェアハウスの名前、`warehouse_id` はそのオブジェクトID（利用者が次のウェアハウスの
   * 文で知らせる。ウェアハウスのDOを引く）。
   */
  | { kind: "rows"; show?: string; ticket?: Ticket; rows: ResultSet; version: number; warehouse: string | null; warehouse_id: string | null; operation?: string }
  | { kind: "truncate"; operation: string; status: string; missing: boolean; version: number; queryTag: string; queryId: string }
  | { kind: "maintenance"; operation: string; status: string; version: number; queryTag: string; queryId: string }
  | { kind: "merge"; counts: string[]; operation: string; version: number; queryTag: string; queryId: string }
  | ({ kind: "insert" } | { kind: "delete" } | { kind: "update" }) & { operation: string; rows: string; version: number; queryTag: string; queryId: string }
  | { kind: "warehouse"; warehouse: string | null; warehouse_id: string | null }
  | { kind: "stage_arrow"; arrow: string; version: number; warehouse: string | null; warehouse_id: string | null }
);

const SYNC_LIMIT_MAX = 1000;

/**
 * 新しく作るアカウントの記録の形式（crates/adapters/cloudflare の `LOG_FORMAT` と同じ値）。形式1では、記録の `now`
 * （この時計のミリ秒）をコアがマイクロ秒に直し、登録待ちの受付の頻度の上限を当てる。既存のアカウントは、作ったときの
 * 形式のまま適用し直す。
 */
export const LOG_FORMAT = 1;

interface ActiveAiQuery {
  queryId: string;
  userId: string;
  warehouseId: string;
  tag: string;
  abort: AbortController;
}

type WapSendReply = WapReply & {
  kind: "wap_write_send" | "wap_publish_send" | "wap_discard_send";
};

type WapReconcileReply = WapReply & {
  kind: "wap_write_reconcile" | "wap_publish_reconcile" | "wap_discard_reconcile";
};

type WapSendOutcome = "committed" | "rejected" | "unknown";

export class AccountService {
  private readonly previews = new Set<string>();
  private readonly activePredicates = new Map<string, string>();
  private readonly sending = new Set<string>();
  private readonly operations = new Map<string, Promise<void>>();
  private readonly activeAiQueries = new Map<string, ActiveAiQuery>();
  private core: CoreWasm | undefined;
  private aiLedger: AiLedgerLike | undefined;
  private maintenance?: Maintenance;
  private resourceBusy = false;
  private monitorEffectsBusy = false;
  private monitorEffectsAgain = false;
  private resourceTimerAt: number | null = null;
  private taskAuditsInitialized = false;
  private pipeAuditsInitialized = false;
  private readonly pats: PatStore;

  private get frozen(): boolean {
    const value = this.config.maintenanceFrozen;
    return typeof value === "function" ? value() : value === true;
  }

  enableCollection(readers: Readers) {
    this.maintenance = new Maintenance(readers);
  }

  pendingReads(owner: string) {
    if (!this.maintenance) throw Error("GC is not configured");
    return this.maintenance.readers.pending(owner);
  }

  readLease(id: string, active: boolean, owner?: string) {
    if (this.frozen && active) throw maintenanceFrozenFailure();
    if (!this.maintenance) throw Error("GC is not configured");
    if (active && this.gcLocked()) throw edgeError("CATALOG_VERSION_CHANGED", "GC publication fence active");
    this.maintenance.lease(id, active, owner);
  }

  private gcLocked() {
    return this.state().call({op:"gc_locked"}).locked;
  }

  collect(send: Transport) {
    if (this.frozen) throw maintenanceFrozenFailure();
    if (!this.maintenance) throw Error("GC is not configured");
    return this.maintenance.collect(
      () => this.state().call({op:"gc_inventory", now:this.clock()}),
      (generation,now,roots,finish,storage) => this.apply({type:"gc_checkpoint",generation,now,roots,finish,...(storage===undefined ? {} : {storage_bytes:storage})}),
      send,
    );
  }

  /** Pipe の予定を確かめ、期限の来た実行と未決着の実行を進める。 */
  async taskTick(): Promise<void> {
    if (this.frozen) throw maintenanceFrozenFailure();
    this.apply({ type: "task_tick", now: this.clock() });
    await this.runPendingTasks();
    const launch = await this.pipePreflightLaunchIds();
    if (launch === null) {
      this.apply({ type: "pipe_tick", now: this.clock() });
    } else if (launch.length > 0) {
      this.apply({ type: "pipe_tick_selected", now: this.clock(), pipes: launch });
    }
    await this.runPendingPipes();
  }

  /** 新しい入力または確認すべき失敗がある期限到来 Pipe の ID だけを返す。 */
  private async pipePreflightLaunchIds(): Promise<string[] | null> {
    let last: string[] = [];
    for (let attempt = 0; attempt < 2; attempt++) {
      const version = this.log.head();
      const now = this.clock();
      let pipes: PipePreflightEntry[];
      try {
        const reply = this.state().call({ op: "apply", entry: { type: "pipe_preflight", now } });
        if (!("kind" in reply.reply) || reply.reply.kind !== "pipe_preflight") return null;
        pipes = reply.reply.pipes;
      } catch {
        return null;
      }
      last = pipes.map((entry) => entry.pipe);
      const launch = new Set<string>();
      for (const entry of pipes) {
        if (entry.requires_run || !entry.plan) {
          launch.add(entry.pipe);
          continue;
        }
        const known = [...(entry.loads ?? []), ...(entry.reserved ?? [])];
        const isKnown = (file: { location: string; etag: string; size: number }) =>
          known.some((history) =>
            history.location === file.location && history.etag === file.etag && history.size === file.size);
        let selection;
        try {
          selection = await stageFiles(
            this.config.stage,
            () => entry.plan!,
            (pattern, keys) => this.state().call({ op: "stage_match", pattern, keys }),
          );
        } catch {
          // 一覧や認可の失敗を空と区別し、通常の実行経路で失敗と監査を記録する。
          launch.add(entry.pipe);
          continue;
        }
        const files = selection.selection?.files;
        if (!files) {
          launch.add(entry.pipe);
          continue;
        }
        if (files.some((file) => !isKnown(file))) launch.add(entry.pipe);
      }
      // 一覧の待ちの間にカタログが変わったら、古い判断で空振りを確定しない。
      if (this.log.head() !== version) continue;
      return [...launch];
    }
    return last;
  }

  private async runPendingPipes(): Promise<void> {
    const seen = new Set<string>();
    const seenAudits = new Set<string>();
    for (;;) {
      const pending = this.state().call({ op: "pipe_pending" }) as { runs: string[]; audits?: string[] };
      let progressed = false;
      for (const id of pending.runs) {
        const key = normalizeRunId(id);
        if (seen.has(key)) continue;
        seen.add(key);
        await this.runPipe(key);
        progressed = true;
      }
      for (const id of pending.audits ?? []) {
        const key = normalizeRunId(id);
        if (seenAudits.has(key)) continue;
        seenAudits.add(key);
        this.emitPipeAudit(key);
        progressed = true;
      }
      if (!progressed) return;
    }
  }

  private pipeStep(run: string, action: { stage: "skip" } | { stage: "fail"; code: string }): void {
    try {
      const reply = this.apply({ type: "pipe_step", run, action, now: this.clock() });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch (e) {
      if (e instanceof CoreFailure && e.code === "OBJECT_NOT_FOUND") return;
      throw e;
    }
  }

  /** 終端の Pipe 実行の監査を一度だけ記録する。event_id は実行 ID から固定する。 */
  private emitPipeAudit(run: string): void {
    const hex = normalizeRunId(run);
    const audit = this.auditPipe;
    if (!audit) return;
    let info: PipeRunInfo;
    try {
      info = this.state().call({ op: "pipe_get", run: hex });
    } catch {
      return;
    }
    if (info.audit_emitted) return;
    if (info.state !== "SUCCEEDED" && info.state !== "FAILED") return;
    if (typeof info.profile !== "string" || info.profile === "") return;
    const start = typeof info.start_time_ms === "number" && Number.isFinite(info.start_time_ms)
      ? info.start_time_ms
      : this.clock();
    const event = pipeTerminalAudit(info, hex, start, info.profile);
    try {
      audit(event);
    } catch {
      console.warn(JSON.stringify({ event: "pipe_audit_deferred", run: hex }));
      return;
    }
    try {
      const reply = this.apply({
        type: "insert_step",
        session: `pipe:${hex}`,
        operation: info.run_id ?? hex,
        epoch: info.epoch ?? 0,
        action: { stage: "pipe_audit_ack" },
        now: this.clock(),
      });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch {
      // 同じ event_id で再試行するため、履歴側で一件に畳まれる。
      console.warn(JSON.stringify({ event: "pipe_audit_ack_failed", run: hex }));
    }
  }

  /** 送信前にアクセスプロファイルを台帳へ残す。失敗の記録には経路だけの印を付ける。 */
  private ensurePipeAuditProfile(run: string): void {
    const hex = normalizeRunId(run);
    try {
      const info = this.state().call({ op: "pipe_get", run: hex });
      if (typeof info.profile === "string" && info.profile !== "") return;
      const reply = this.apply({
        type: "insert_step",
        session: `pipe:${hex}`,
        operation: info.run_id,
        epoch: info.epoch ?? 0,
        action: { stage: "pipe_profile", profile: JSON.stringify({ route: "warehouse" }) },
        now: this.clock(),
      });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch (e) {
      if (e instanceof CoreFailure && e.code === "OBJECT_NOT_FOUND") return;
      console.warn(JSON.stringify({ event: "pipe_audit_profile_failed", run: hex }));
    }
  }

  /** 結果不明の実行に、同じイベント ID の UNKNOWN 監査を残す（確定後の終端監査と一件に畳まれる）。 */
  private emitPipeUnknownAudit(run: string, code: string): void {
    if (!this.auditPipe) return;
    const hex = normalizeRunId(run);
    let info: PipeRunInfo;
    try {
      info = this.state().call({ op: "pipe_get", run: hex });
    } catch {
      return;
    }
    if (info.state !== "RUNNING") return;
    const now = this.clock();
    const start = typeof info.start_time_ms === "number" && Number.isFinite(info.start_time_ms)
      ? info.start_time_ms
      : now;
    const runId = info.run_id ?? hex;
    try {
      this.auditPipe({
        event_id: pipeAuditEventId(runId),
        event_type: "QUERY",
        route: "SQL",
        query_id: info.query_id ?? "",
        operation_id: runId,
        user_id: info.owner ?? "",
        user_name: info.owner_name ?? "",
        role_name: info.owner_name ?? "",
        warehouse_id: info.warehouse ?? "",
        warehouse_name: info.warehouse_name ?? "",
        query_tag: "",
        query_text: redactSql(info.body ?? "").slice(0, 8192),
        execution_status: "UNKNOWN",
        error_code: code,
        object_name: "",
        grantee_name: "",
        privilege: "",
        profile: JSON.stringify({ route: "warehouse" }),
        start_time: start,
        end_time: Math.max(start, now),
        bytes_scanned: -1,
      });
    } catch {
      console.warn(JSON.stringify({ event: "pipe_audit_deferred", run: hex }));
    }
  }

  /** 1つの Pipe 実行を、所有ロールの権限と固定した実行 ID で進める。 */
  private async runPipe(run: string): Promise<void> {
    const hex = normalizeRunId(run);
    let info: PipeRunInfo;
    try {
      info = this.state().call({ op: "pipe_get", run: hex });
    } catch {
      return;
    }
    if (info.state !== "RUNNING") return;
    let recovery: { kind: "none" } | { kind: "continue" } | { kind: "unknown" } |
      { kind: "reconcile"; warehouse: string; intent: import("../core/types").DataIntent; epoch: number };
    try {
      recovery = this.state().call({ op: "pipe_recovery", run: hex });
    } catch {
      return;
    }
    if (recovery.kind === "unknown") return;
    if (recovery.kind === "reconcile") {
      const reconcile = this.physical.reconcileData?.bind(this.physical);
      if (!reconcile) return;
      let proof = '{"kind":"unknown"}';
      try {
        proof = await reconcile(recovery.warehouse, recovery.intent);
      } catch {
        proof = '{"kind":"unknown"}';
      }
      try {
        this.apply({
          type: "insert_step",
          session: `pipe:${hex}`,
          operation: info.run_id,
          epoch: recovery.epoch,
          action: { stage: "proof", proof },
          now: this.clock(),
        });
      } catch (e) {
        if (e instanceof CoreFailure && e.code !== "OBJECT_NOT_FOUND") throw e;
      }
      // 確定した終端の監査は、永続化した未確定監査の列から送る。
      return;
    }
    let prepared: { warehouse: string; body: string; owner: string; owner_name: string; warehouse_name: string };
    try {
      prepared = this.state().call({ op: "pipe_prepare", run: hex });
    } catch (e) {
      const code = e instanceof CoreFailure ? e.code : errorBody(e).body.code;
      this.ensurePipeAuditProfile(hex);
      this.pipeStep(hex, { stage: "fail", code });
      return;
    }
    const session = `pipe:${hex}`;
    try {
      const outcome = await this.durableWrite(
        session,
        prepared.body,
        info.run_id,
        undefined,
        undefined,
        info.query_id,
      );
      if (outcome.state === "FAILED") {
        this.ensurePipeAuditProfile(hex);
        this.pipeStep(hex, { stage: "fail", code: outcome.error.code });
      } else if (outcome.state === "UNKNOWN") {
        this.emitPipeUnknownAudit(hex, "OPERATION_OUTCOME_UNKNOWN");
      } else {
        const copy = "copy" in outcome ? outcome.copy : undefined;
        // 新しい入力のない定期確認は、同じ成功監査を何度も増やさない。
        if (copy?.rows.length !== 0) {
          this.ensurePipeAuditProfile(hex);
        }
      }
    } catch (e) {
      if (e instanceof CoreFailure) {
        if (e.code === "OPERATION_OUTCOME_UNKNOWN") {
          this.emitPipeUnknownAudit(hex, e.code);
          return;
        }
        this.ensurePipeAuditProfile(hex);
        this.pipeStep(hex, { stage: "fail", code: e.code });
      } else {
        const code = errorBody(e).body.code;
        this.ensurePipeAuditProfile(hex);
        this.pipeStep(hex, { stage: "fail", code });
      }
    }
  }

  /** 実行中の Task 実行（子の起動を含む）と未配信の終端監査を、この呼び出しで一度ずつ進める。 */
  private async runPendingTasks(initial: string[] = []): Promise<void> {
    const seen = new Set<string>();
    const seenAudits = new Set<string>();
    for (const id of initial) {
      const key = normalizeRunId(id);
      if (seen.has(key)) continue;
      seen.add(key);
      await this.runTask(key);
    }
    for (;;) {
      const pending = this.state().call({ op: "task_pending" });
      let progressed = false;
      for (const id of pending.runs) {
        const key = normalizeRunId(id);
        if (seen.has(key)) continue;
        seen.add(key);
        await this.runTask(key);
        progressed = true;
      }
      for (const id of pending.audits ?? []) {
        const key = normalizeRunId(id);
        if (seenAudits.has(key)) continue;
        seenAudits.add(key);
        this.emitTaskAudit(key);
        progressed = true;
      }
      if (!progressed) return;
    }
  }

  private taskStep(run: string, action: { stage: "skip" } | { stage: "fail"; code: string }): void {
    try {
      const reply = this.apply({ type: "task_step", run, action, now: this.clock() });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch (e) {
      if (e instanceof CoreFailure && e.code === "OBJECT_NOT_FOUND") return;
      throw e;
    }
  }

  /** 送信前にアクセスプロファイルを台帳へ残す。失敗の記録には経路だけの印を付ける。 */
  private ensureTaskAuditProfile(run: string): void {
    const hex = normalizeRunId(run);
    try {
      const info = this.state().call({ op: "task_get", run: hex });
      if (info.state !== "RUNNING" && info.state !== "FAILED") return;
      if (typeof info.profile === "string" && info.profile !== "") return;
      const reply = this.apply({
        type: "insert_step",
        session: `task:${hex}`,
        operation: info.run_id,
        epoch: info.epoch ?? 0,
        action: { stage: "task_profile", profile: JSON.stringify({ route: "warehouse" }) },
        now: this.clock(),
      });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch (e) {
      if (e instanceof CoreFailure && e.code === "OBJECT_NOT_FOUND") return;
      console.warn(JSON.stringify({ event: "task_audit_profile_failed", run: hex, error: String(e) }));
    }
  }

  /** 終端の Task 実行の監査を一度だけ記録する。event_id は実行 ID から固定する。 */
  private emitTaskAudit(run: string): void {
    const hex = normalizeRunId(run);
    let info: TaskRunInfo;
    try {
      info = this.state().call({ op: "task_get", run: hex });
    } catch {
      return;
    }
    if (info.audit_emitted) return;
    if (info.state !== "SUCCEEDED" && info.state !== "FAILED") return;
    if (typeof info.profile !== "string" || info.profile === "") return;
    const now = this.clock();
    const event = taskTerminalAudit(info, hex, now);
    if (this.auditPipe) {
      try {
        this.auditPipe(event);
      } catch (e) {
        console.warn(JSON.stringify({ event: "task_audit_deferred", run: hex, error: String(e) }));
        return;
      }
    }
    try {
      const reply = this.apply({
        type: "insert_step",
        session: `task:${hex}`,
        operation: info.run_id ?? hex,
        epoch: info.epoch ?? 0,
        action: { stage: "task_audit_ack" },
        now: this.clock(),
      });
      if ("error" in reply) throw new CoreFailure(reply.error);
    } catch (e) {
      // 同じ event_id で再試行するため、履歴側で一件に畳まれる。
      console.warn(JSON.stringify({ event: "task_audit_ack_failed", run: hex, error: String(e) }));
    }
  }

  private failTask(run: string, code: string): void {
    const hex = normalizeRunId(run);
    this.ensureTaskAuditProfile(hex);
    this.taskStep(hex, { stage: "fail", code });
  }

  /** 1つの Task 実行を、所有ロールの権限と固定した実行 ID で進める。 */
  private async runTask(run: string): Promise<void> {
    const hex = normalizeRunId(run);
    let info: TaskRunInfo;
    try {
      info = this.state().call({ op: "task_get", run: hex });
    } catch {
      return;
    }
    if (info.state !== "RUNNING") return;
    // Sent intents are reconciled with their stored operation ID before any new authorization or WHEN.
    // This also settles committed evidence after the owner role lost EXECUTE TASK.
    let recovery: { kind: "none" } | { kind: "continue" } | { kind: "unknown" } | { kind: "reconcile"; warehouse: string; intent: import("../core/types").DataIntent; epoch: number };
    try {
      recovery = this.state().call({ op: "task_recovery", run: hex });
    } catch {
      return;
    }
    if (recovery.kind === "unknown") return;
    if (recovery.kind === "reconcile") {
      const reconcile = this.physical.reconcileData?.bind(this.physical);
      if (!reconcile) return;
      let proof = '{"kind":"unknown"}';
      try {
        proof = await reconcile(recovery.warehouse, recovery.intent);
      } catch {
        proof = '{"kind":"unknown"}';
      }
      try {
        const recorded = this.apply({
          type: "insert_step",
          session: `task:${hex}`,
          operation: info.run_id,
          epoch: recovery.epoch,
          action: { stage: "proof", proof },
          now: this.clock(),
        });
        if ("error" in recorded) throw new CoreFailure(recorded.error);
      } catch (e) {
        if (e instanceof CoreFailure && e.code !== "OBJECT_NOT_FOUND") throw e;
      }
      return;
    }
    let prepared: {
      warehouse: string;
      body: string;
      parents_pending?: boolean;
      when: null | {
        stream_id: string;
        consumed_snapshot: string | null;
        source_known: boolean;
        source_snapshot: string | null;
        has_data: boolean;
      };
    };
    try {
      prepared = this.state().call({ op: "task_prepare", run: hex });
    } catch (e) {
      if (e instanceof CoreFailure) this.failTask(hex, e.code);
      return;
    }
    if (recovery.kind === "none" && (prepared.parents_pending || (prepared.when !== null && !prepared.when.has_data))) {
      this.taskStep(hex, { stage: "skip" });
      return;
    }
    const session = `task:${hex}`;
    const taskStart = Date.now();
    try {
      const outcome = await this.durableWrite(
        session,
        prepared.body,
        info.run_id,
        undefined,
        undefined,
        typeof info.query_id === "string" ? info.query_id : crypto.randomUUID(),
      );
      if (outcome.state === "COMMITTED") this.config.taskTiming?.(taskStart, Date.now());
      if (outcome.state === "FAILED") {
        this.failTask(hex, outcome.error.code);
      }
    } catch (e) {
      if (e instanceof CoreFailure) {
        if (e.code === "OPERATION_OUTCOME_UNKNOWN") return;
        this.failTask(hex, e.code);
      } else {
        this.failTask(hex, errorBody(e).body.code);
      }
    }
  }

  constructor(
    private readonly module: WebAssembly.Module,
    private readonly log: LogStore,
    private readonly physical: PhysicalTables,
    private readonly config: AccountConfig,
    private readonly clock: () => number = Date.now,
    private readonly instances?: WarehouseInstances,
    private readonly resourceTimer?: ResourceTimer,
    private readonly auditPipe?: (event: AuditEvent) => void,
  ) {
    this.pats = config.pats ?? new MemoryPatStore();
  }

  /** Resource Monitor の次の期限でタイマーを予約し直す（上限が未設定でも常に行う）。 */
  refreshResourceTimer(): void {
    if (this.frozen) {
      this.resourceTimerAt = null;
      this.resourceTimer?.clear();
      return;
    }
    if (this.resourceTimer === undefined) return;
    const core = this.state();
    const next = core.call({ op: "resource_deadline", now: this.clock() });
    if (next.next_at === null) {
      this.resourceTimer.clear();
      this.resourceTimerAt = null;
      return;
    }
    // 観測のたびに期限を先へ延ばさない（待っている再配送の時刻を逃さない）。
    if (this.resourceTimerAt !== null && this.resourceTimerAt <= next.next_at) return;
    this.resourceTimerAt = next.next_at;
    this.resourceTimer.set(next.next_at);
  }

  /** 記録をすべて適用した状態。初回は作る（Bootstrapを記録する）。 */
  private state(): CoreWasm {
    if (this.core !== undefined) return this.core;
    const core = new CoreWasm(this.module);
    const plan = this.log.replayPlan?.();
    const head = plan?.head ?? this.log.head();
    let applied = 0;
    while (applied < head) {
      const entries = plan === undefined ? this.log.read(applied, SYNC_LIMIT_MAX) : plan.read(applied, SYNC_LIMIT_MAX);
      if (entries.length === 0) throw edgeError("INTERNAL_ERROR", `the log ends at ${applied} but head is ${head}`);
      for (const entry of entries) {
        const r = core.call({ op: "apply", entry });
        if (!r.changed || r.version !== applied + 1) {
          throw edgeError("INTERNAL_ERROR", `replaying entry ${applied + 1} did not reproduce the state`);
        }
        applied++;
      }
    }
    if (head === 0 && this.frozen) throw maintenanceFrozenFailure();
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
    if (!this.frozen && limits !== undefined && !this.gcLocked() && !sameLimits(core.call({ op: "limits" }), limits)) {
      this.apply({ type: "set_limits", ...limits });
    }
    if (
      !this.frozen &&
      this.config.taskMinuteMs !== undefined &&
      !this.gcLocked() &&
      core.call({ op: "task_timing" }).minute_millis !== this.config.taskMinuteMs
    ) {
      this.apply({ type: "set_task_timing", minute_millis: this.config.taskMinuteMs });
    }
    this.refreshResourceTimer();
    if (!this.frozen && !this.taskAuditsInitialized) {
      this.taskAuditsInitialized = true;
      // 再起動前に確定した実行の監査も、次のティックを待たずに送信待ちへ積む。
      let pending: { audits?: string[] };
      try {
        pending = this.state().call({ op: "task_pending" });
      } catch {
        pending = {};
      }
      for (const id of pending.audits ?? []) this.emitTaskAudit(normalizeRunId(id));
    }
    if (!this.frozen && !this.pipeAuditsInitialized) {
      this.pipeAuditsInitialized = true;
      // 再起動前に確定した Pipe の実行も、次のティックを待たずに送信待ちへ積む。
      let pending: { audits?: string[] };
      try {
        pending = this.state().call({ op: "pipe_pending" });
      } catch {
        pending = {};
      }
      for (const id of pending.audits ?? []) this.emitPipeAudit(normalizeRunId(id));
    }
    return core;
  }

  /**
   * 記録を適用し、状態が変わったら永続化する。awaitを挟まない。
   * wasmが落ちた・永続化に失敗した場合は、メモリの状態を捨てて次の要求で記録から作り直す。
   */
  private apply(entry: Entry, allowFrozenStop = false): ApplyReply {
    if (this.frozen && !allowFrozenStop) throw maintenanceFrozenFailure();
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
        this.sealCheckpointAfterAppend();
      } catch (e) {
        // メモリの状態が記録より進んだ。捨てて、次の要求で記録から作り直す。
        this.core = undefined;
        throw e;
      }
    }
    this.refreshResourceTimer();
    return r.reply;
  }

  /** 書き込みの後に、正本から次のチェックポイント区間を機会的に確定する。失敗しても正本の書き込みは成功のまま。 */
  private sealCheckpointAfterAppend(): void {
    if (this.frozen || this.log.sealCheckpoint === undefined) return;
    try {
      this.log.sealCheckpoint(false);
    } catch (e) {
      console.warn(JSON.stringify({ event: "account_checkpoint_deferred", error: String(e) }));
    }
  }

  private monitorActions(reply: unknown): { aborts: string[]; reconciles: string[] } {
    if (reply === null || typeof reply !== "object") return { aborts: [], reconciles: [] };
    const actions = reply as { monitor_abort?: unknown; abort?: unknown; reconcile?: unknown };
    const aborts = Array.isArray(actions.monitor_abort)
      ? actions.monitor_abort
      : Array.isArray(actions.abort)
        ? actions.abort
        : [];
    const reconciles = Array.isArray(actions.reconcile) ? actions.reconcile : [];
    return {
      aborts: aborts.filter((id): id is string => typeof id === "string"),
      reconciles: reconciles.filter((id): id is string => typeof id === "string"),
    };
  }

  private async deliverMonitorActions(actions: { aborts: string[]; reconciles: string[] }): Promise<void> {
    for (const id of actions.aborts) {
      this.abortActiveAi(id, "monitor");
      try {
        await this.instances?.abort(id, "monitor");
      } catch (e) {
        console.warn(JSON.stringify({ event: "resource_monitor_abort_failed", warehouse: id, error: String(e) }));
      }
    }
    for (const id of actions.reconciles) {
      try {
        await this.instances?.reconcile(id);
      } catch (e) {
        console.warn(JSON.stringify({ event: "resource_monitor_reconcile_failed", warehouse: id, error: String(e) }));
      }
    }
  }

  private async handleMonitorEffects(reply: unknown, recheckWhenBusy = false): Promise<void> {
    let actions = this.monitorActions(reply);
    if (actions.aborts.length === 0 && actions.reconciles.length === 0) return;
    if (this.monitorEffectsBusy) {
      // 配送中の観測（門からの状態問い合わせなど）で再入しない。明示的な tick の間だけ、
      // 終わった後に現在のカタログから配送対象を取り直す。
      if (recheckWhenBusy) this.monitorEffectsAgain = true;
      return;
    }
    this.monitorEffectsBusy = true;
    try {
      for (;;) {
        await this.deliverMonitorActions(actions);
        if (!this.monitorEffectsAgain) break;
        this.monitorEffectsAgain = false;
        const fresh = this.apply({ type: "resource_tick", now: this.clock() });
        if (typeof fresh === "object" && fresh !== null && "error" in fresh) {
          throw new CoreFailure((fresh as { error: CoreError }).error);
        }
        actions = this.monitorActions(fresh);
        if (actions.aborts.length === 0 && actions.reconciles.length === 0) break;
      }
    } finally {
      this.monitorEffectsBusy = false;
      this.monitorEffectsAgain = false;
    }
  }

  /** 期限の来た Resource Monitor を評価し、停止・中断をウェアハウスのDOへ伝える。 */
  async resourceTick(): Promise<void> {
    // タイマーが鳴った（または明示的に観測した）ので、次の予約は適用処理で決め直す。
    this.resourceTimerAt = null;
    if (this.frozen) {
      this.resourceTimer?.clear();
      return;
    }
    if (this.resourceBusy) return;
    this.resourceBusy = true;
    try {
      const reply = this.apply({ type: "resource_tick", now: this.clock() });
      if (typeof reply === "object" && reply !== null && "error" in reply) {
        throw new CoreFailure((reply as { error: CoreError }).error);
      }
      await this.handleMonitorEffects(reply, true);
    } finally {
      this.resourceBusy = false;
      this.refreshResourceTimer();
    }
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

  /** チェックポイントの状態を返す（正本の連続性も確かめる）。 */
  checkpointStatus(): CheckpointStatus {
    this.state();
    if (this.log.checkpointStatus === undefined) {
      throw edgeError("INTERNAL_ERROR", "Account checkpoints are unavailable.");
    }
    return this.log.checkpointStatus();
  }

  /** 正本の未確定範囲をチェックポイントとして確定する。 */
  sealCheckpoints(force = true): CheckpointStatus {
    if (this.frozen) throw maintenanceFrozenFailure();
    this.state();
    if (this.log.sealCheckpoint === undefined || this.log.checkpointStatus === undefined) {
      throw edgeError("INTERNAL_ERROR", "Account checkpoints are unavailable.");
    }
    if (force) {
      while (this.log.sealCheckpoint(true) > 0) {
        // 区間ごとに確定する。
      }
    } else {
      this.log.sealCheckpoint(false);
    }
    return this.log.checkpointStatus();
  }

  /** チェックポイントを正本から作り直す（移送先ではキャッシュを引き継がず再構築する）。 */
  rebuildCheckpoints(): CheckpointStatus {
    if (this.frozen) throw maintenanceFrozenFailure();
    this.state();
    if (this.log.rebuildCheckpoints === undefined || this.log.checkpointStatus === undefined) {
      throw edgeError("INTERNAL_ERROR", "Account checkpoints are unavailable.");
    }
    this.log.rebuildCheckpoints();
    return this.log.checkpointStatus();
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

  queryTargets(session: string, actor?: StatementActor, cancel?: string): QueryTargets {
    if (actor) checkActor(this.sessionInfo(session), actor);
    const base = this.state().call({op: "query_targets", session}) as QueryTargets;
    const operate = new Map(base.targets.map((target) => [target.warehouse.toLowerCase(), target.operate]));
    const ai: NonNullable<QueryTargets["ai"]> = [];
    let cancelled = false;
    for (const active of this.activeAiQueries.values()) {
      if (active.userId.toLowerCase() !== base.user.toLowerCase() && operate.get(active.warehouseId.toLowerCase()) !== true) continue;
      ai.push({ query_id: active.queryId, query_tag: active.tag, warehouse_id: active.warehouseId });
      if (cancel !== undefined && active.queryId.toLowerCase() === cancel.toLowerCase()) {
        if (!active.abort.signal.aborted) {
          active.abort.abort(edgeError("QUERY_CANCELLED", "The statement was cancelled."));
        }
        cancelled = true;
      }
    }
    return {
      ...base,
      ...(ai.length > 0 ? { ai } : {}),
      ...(cancelled ? { cancelled: true } : {}),
    };
  }

  private abortActiveAi(warehouse: string, reason?: "abort" | "monitor"): void {
    const message = reason === "monitor"
      ? "The statement was cancelled (resource monitor SUSPEND_IMMEDIATE)."
      : "The statement was cancelled (ALTER WAREHOUSE ... ABORT ALL QUERIES).";
    const id = warehouse.toLowerCase();
    for (const active of this.activeAiQueries.values()) {
      if (active.warehouseId.toLowerCase() !== id || active.abort.signal.aborted) continue;
      active.abort.abort(edgeError("QUERY_CANCELLED", message));
    }
  }

  // CLI の許可を別の利用者に引き継がない。login と違い、古い鍵での開き直しは行わない。
  ownsSession(session: string, id: ExternalId, userId: string): boolean {
    const state = this.state();
    return state.call({ op: "session_owner", session, ...id }).owner &&
      state.call({ op: "session", session }).user_id === userId;
  }

  private assertInteractiveSession(session: string): void {
    if (
      session.startsWith("pat:") || session.startsWith("cli:") ||
      session.startsWith("task:") || session.startsWith("pipe:")
    ) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "An interactive SQL session is required.");
    }
  }

  /** 対話 SQL セッションの本人が、自分の固定ロール PAT を発行する。 */
  patCreate(session: string, request: PatCreateRequest): PatIssued {
    if (this.frozen) throw maintenanceFrozenFailure();
    this.assertInteractiveSession(session);
    const now = this.clock();
    if (typeof request.role !== "string" || request.role.length === 0 || request.role.length > 512) {
      throw edgeError("INVALID_PARAMETER_VALUE", "role must be a non-empty identifier.");
    }
    if (
      !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(request.id) ||
      !/^[0-9a-f]{64}$/i.test(request.tokenHash)
    ) {
      throw edgeError("INTERNAL_ERROR", "Invalid personal access token identity.");
    }
    if (request.purpose !== "read") {
      throw edgeError("INVALID_PARAMETER_VALUE", "purpose must be read.");
    }
    if (
      typeof request.expiresAt !== "number" || !Number.isSafeInteger(request.expiresAt) ||
      request.expiresAt <= now
    ) {
      throw edgeError("INVALID_PARAMETER_VALUE", "expires_at must be a future Unix millisecond timestamp.");
    }
    const core = this.state();
    const identity = core.call({ op: "session_identity", session });
    if (identity.fixed_role || identity.read_only) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "A personal access token cannot issue another token.");
    }
    const patSession = "pat:" + request.id;
    const applied = this.apply({
      type: "open_session_for",
      key: patSession,
      issuer: identity.issuer,
      subject: identity.subject,
      display_name: null,
      seed: random128(),
      now,
      fixed_role: request.role,
      read_only: true,
      ...(identity.warehouse_id === null ? {} : { warehouse_id: identity.warehouse_id }),
      ...(identity.database_id === null ? {} : { database_id: identity.database_id }),
      ...(identity.schema_id === null ? {} : { schema_id: identity.schema_id }),
    });
    if ("error" in applied) throw new CoreFailure(applied.error);
    if (applied.kind !== "session") {
      throw edgeError("INVALID_PARAMETER_VALUE", "The role is not available to this user.");
    }
    const info = this.state().call({ op: "session", session: patSession });
    if (info.user_id !== identity.user_id || info.role === null || info.user === null) {
      throw edgeError("INTERNAL_ERROR", "The personal access token session is invalid.");
    }
    const record = {
      id: request.id,
      token_hash: request.tokenHash.toLowerCase(),
      user_id: identity.user_id,
      user_name: info.user,
      role_name: info.role,
      purpose: "read" as const,
      expires_at: request.expiresAt,
      created_at: now,
      revoked_at: null,
    };
    this.pats.insert(record);
    return {
      id: record.id,
      role: record.role_name,
      user: record.user_name,
      user_id: record.user_id,
      expires_at: record.expires_at,
      purpose: record.purpose,
      created_at: record.created_at,
    };
  }

  /** PAT の要約から、有効で今のカタログでも使えるセッションを引く（期限・失効・権限変更を毎回確認）。 */
  patAccess(tokenHash: string): PatAccess | null {
    if (this.frozen) throw maintenanceFrozenFailure();
    if (!/^[0-9a-f]{64}$/i.test(tokenHash)) return null;
    const now = this.clock();
    const record = this.pats.findByHash(tokenHash.toLowerCase());
    if (
      record === null || record.revoked_at !== null ||
      !Number.isSafeInteger(record.expires_at) || record.expires_at <= now
    ) {
      return null;
    }
    const key = "pat:" + record.id;
    const valid = this.state().call({ op: "session_valid", session: key }).valid;
    if (!valid) return null;
    return {
      id: record.id,
      key,
      role: record.role_name,
      user: record.user_name,
      user_id: record.user_id,
      expires_at: record.expires_at,
    };
  }

  /** 本人の PAT を失効させる。他人の PAT は拒否する。 */
  patRevoke(session: string, id: string): PatRevokeResult {
    if (this.frozen) throw maintenanceFrozenFailure();
    if (typeof id !== "string" || id.length === 0 || id.length > 128) {
      throw edgeError("OBJECT_NOT_FOUND", "Personal access token not found.");
    }
    this.assertInteractiveSession(session);
    const identity = this.state().call({ op: "session_identity", session });
    if (identity.fixed_role || identity.read_only) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "A personal access token cannot revoke another token.");
    }
    const existing = this.pats.findById(id);
    if (existing === null || existing.revoked_at !== null) {
      throw edgeError("OBJECT_NOT_FOUND", "Personal access token not found.");
    }
    if (existing.user_id !== identity.user_id) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "The personal access token belongs to another user.");
    }
    const now = this.clock();
    const revoked = this.pats.revoke(id, identity.user_id, now);
    if (revoked === null) {
      throw edgeError("OBJECT_NOT_FOUND", "Personal access token not found.");
    }
    return {
      id: revoked.record.id,
      role: revoked.record.role_name,
      user: revoked.record.user_name,
      user_id: revoked.record.user_id,
      revoked_at: revoked.record.revoked_at ?? now,
      already_revoked: revoked.already,
    };
  }

  workbenchSession(session: string) {
    return this.state().call({ op: "workbench_session", session });
  }

  sessionInfo(session: string): SessionInfo {
    return this.state().call({ op: "session", session });
  }

  /** 会話の本人・外部ID・現在のロール（固定ロール・読み取り専用も返す）。 */
  sessionIdentity(session: string): SessionIdentity {
    return this.state().call({ op: "session_identity", session });
  }

  /** オブジェクトIDのウェアハウスの状態（ウェアハウスのDOが実体を合わせるのに使う。なければ null）。 */
  warehouse(id: string): WarehouseInfo | null {
    // 観測のたびに期限を確かめ、日付変更や閾値の到達をカタログへ反映する。
    // 配送はタイマー／呼び出し元の経路で行い、ここでの観測が配送を再入させないようにする。
    if (!this.frozen) {
      const reply = this.apply({ type: "resource_tick", now: this.clock() });
      if ("error" in reply) throw new CoreFailure(reply.error);
    }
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
    const stopEvent =
      event === "auto_suspend" || event === "drained" || event === "previous_stopped" ||
      event === "start_failed" || event.startsWith("resize_failed:");
    const r = this.apply({ type: "warehouse_event", warehouse: id, event, now: this.clock(), gate }, stopEvent);
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind !== "warehouse_state") throw edgeError("INTERNAL_ERROR", `unexpected reply ${r.kind}`);
    void this.handleMonitorEffects(r);
    return r.warehouse;
  }

  /**
   * インスタンスの起動の許可を求める（費用の上限。仕様書 §6.4）。許されたら稼働を記録する。`instance` は
   * ウェアハウスのDOが決めるインスタンスの名前。`replaces` があれば、その名前で動いている稼働を付け替える
   * （`CREATE OR REPLACE` で動いている実体を使い続ける。枠を空けない）。
   */
  instanceStart(instance: string, size: string, replaces?: string): InstanceGrant {
    if (this.frozen) {
      return { granted: false, limit: "resource_monitor", message: MAINTENANCE_FROZEN_MESSAGE };
    }
    const r = this.apply({ type: "instance_start", instance, size, now: this.clock(), ...(replaces === undefined ? {} : { replaces }) });
    if ("error" in r) throw new CoreFailure(r.error);
    if (r.kind !== "instance") throw edgeError("INTERNAL_ERROR", `unexpected reply ${r.kind}`);
    void this.handleMonitorEffects(r);
    const { kind: _kind, ...grant } = r;
    return grant;
  }

  /** インスタンスの停止を記録する（動いていなければ何もしない）。 */
  instanceStop(instance: string): void {
    const r = this.apply({ type: "instance_stop", instance, now: this.clock() }, true);
    if ("error" in r) throw new CoreFailure(r.error);
    void this.handleMonitorEffects(r);
  }

  /** 門 `gate` のサイズ `size` の実体を止めた（どの名前で記録したか門が分からない）。その門とサイズの稼働を閉じる。 */
  gateInstanceStop(gate: string, size: string): void {
    const r = this.apply({ type: "gate_instance_stop", gate, size, now: this.clock() }, true);
    if ("error" in r) throw new CoreFailure(r.error);
    void this.handleMonitorEffects(r);
  }

  /** 動いているインスタンスが、1日の実行時間の上限の中で続けてよいか。 */
  instanceRenew(): InstanceGrant {
    return this.state().call({ op: "instance_renew", now: this.clock() });
  }

  /** コミットが書いたバイト数を、保存量に足す。 */
  storageAdded(bytes: number): void {
    if (!Number.isSafeInteger(bytes) || bytes <= 0) return;
    const r = this.apply({ type: "storage_added", bytes }, true);
    if ("error" in r) throw new CoreFailure(r.error);
  }

  /**
   * 内部の AI 呼び出し（ai-governance §4.4）。認証済みセッションからだけ使う。
   * 設定と台帳は初回利用時にだけ作り、送らない場合は拒否を記録する。
   * 公開の HTTP / DO RPC からは呼ばず、用途ごとの専用メソッドを通す。
   */
  async invokeAi(session: string, request: AiInvokeRequest): Promise<string> {
    if (this.frozen) throw maintenanceFrozenFailure();
    const deps = this.aiRuntime();
    if (deps === undefined) throw edgeError("AI_UNAVAILABLE", "AI is unavailable.");
    return invokeGovernedAi(deps, session, request);
  }

  /**
   * ワークベンチのアシスタント状態（2-24）。セッションとカタログの有効状態・範囲を確かめ、
   * 経路設定が使える形で存在するときだけ有効とする。送信・予約・ウェアハウス起動は行わない。
   */
  assistantStatus(session: string): AssistantStatus {
    const context = this.aiContext({ session });
    const known = context.scope === "METADATA_ONLY" || context.scope === "MASKED_DATA";
    const scope: AssistantScope = context.scope === "MASKED_DATA" ? "MASKED_DATA" : "METADATA_ONLY";
    if (context.enabled !== true || !known) return { enabled: false, scope };
    const config = this.config.ai;
    if (config === undefined) return { enabled: false, scope };
    let rawEnv: unknown;
    try {
      rawEnv = config.env();
    } catch {
      return { enabled: false, scope };
    }
    if (typeof rawEnv !== "object" || rawEnv === null || Array.isArray(rawEnv)) {
      return { enabled: false, scope };
    }
    const routeRaw = Object.hasOwn(rawEnv, "AI_ROUTE_JSON")
      ? (rawEnv as Record<string, unknown>)["AI_ROUTE_JSON"]
      : undefined;
    if (typeof routeRaw !== "string" || routeRaw.length === 0) return { enabled: false, scope };
    try {
      const adapter = createAiAdapterFromConfig(config)(rawEnv);
      if (
        typeof adapter !== "object" || adapter === null ||
        typeof adapter.id !== "string" || adapter.id.length === 0 ||
        typeof adapter.version !== "string" || adapter.version.length === 0 ||
        typeof adapter.timeoutMs !== "number" || !Number.isSafeInteger(adapter.timeoutMs) ||
        adapter.timeoutMs < 1 || adapter.timeoutMs > 30_000 ||
        typeof adapter.checkModel !== "function" || typeof adapter.prepare !== "function"
      ) {
        return { enabled: false, scope };
      }
    } catch {
      return { enabled: false, scope };
    }
    return { enabled: true, scope };
  }

  /**
   * ワークベンチのアシスタント呼び出し（2-24）。固定用途の入力だけを検査し、
   * モデル・表・用途・呼び出し元・期限はサーバー側で組み立てて invokeAi に渡す。
   */
  async invokeAssistant(session: string, request: AssistantRequest): Promise<string> {
    if (this.frozen) throw maintenanceFrozenFailure();
    const parsed = parseAssistantRequest(request);
    if (parsed === null) throw edgeError("INVALID_PARAMETER_VALUE", "The AI request is invalid.");
    const now = this.clock();
    if (!Number.isSafeInteger(now) || now < 0 || now > Number.MAX_SAFE_INTEGER - ASSISTANT_DEADLINE_MS) {
      throw edgeError("INTERNAL_ERROR", "The AI request could not be completed.");
    }
    const deadlineMs = now + ASSISTANT_DEADLINE_MS;
    const common = {
      model: parsed.model,
      purpose: "ASSISTANT" as const,
      caller: "WORKBENCH" as const,
      table: parsed.table,
      deadlineMs,
    };
    let invoke: AiInvokeRequest;
    switch (parsed.action) {
      case "generate":
        invoke = { ...common, text: parsed.question };
        break;
      case "diagnose":
        invoke = { ...common, errorCode: parsed.errorCode };
        break;
      case "explain":
        invoke = { ...common, queryShape: [...parsed.shape] };
        break;
      case "comment":
        invoke = common;
        break;
    }
    const suggestion = await this.invokeAi(session, invoke);
    if (!isValidAssistantSuggestion(suggestion)) {
      throw edgeError("AI_RESPONSE_INVALID", "The AI response is invalid.");
    }
    return suggestion;
  }

  // Native gates share the account event loop. Never hand the gate the
  // mutable core or retain it across an account reset.
  localRead<R extends Extract<import("../core/types").CoreRequest, { op: "session" | "bind" }>>(request: R) {
    if (request.op !== "session" && request.op !== "bind") throw new Error("Invalid local read");
    try {
      return this.checkedState().call(request);
    } catch (error) {
      if (error instanceof CoreTrap) this.core = undefined;
      if (error instanceof CoreTrap || error instanceof CoreFailure) throw error;
      throw edgeError("AUTHORIZATION_UNAVAILABLE", "The local account state is unavailable.");
    }
  }

  private checkedState(): CoreWasm {
    const core = this.state();
    if (core.call({ op: "version" }).version !== this.log.head()) {
      throw edgeError("AUTHORIZATION_UNAVAILABLE", "The authorization state is stale.");
    }
    return core;
  }

  private aiContext(query: { session: string; model?: string; table?: string }): AiContext {
    return this.checkedState().call({ op: "ai_context", ...query });
  }

  private getAiLedger(): AiLedgerLike {
    const config = this.config.ai;
    if (config?.storage === undefined) {
      throw edgeError("AI_UNAVAILABLE", "AI storage is unavailable.");
    }
    if (this.aiLedger === undefined) {
      const factory = config.ledgerFactory ?? createDefaultAiLedger;
      this.aiLedger = factory(config.storage.sql, config.storage.transaction);
    }
    return this.aiLedger;
  }

  private aiRuntime(): AiGovernanceDeps | undefined {
    const config = this.config.ai;
    if (config === undefined) return undefined;
    const adapter = createAiAdapterFromConfig(config);
    return {
      env: config.env,
      context: (query) => this.aiContext(query),
      adapter: (env) => adapter(env),
      ledger: () => this.getAiLedger(),
      ...(config.storage?.sync === undefined ? {} : { sync: config.storage.sync }),
      now: () => this.clock(),
      newId: () => uuid7(this.clock()),
    };
  }

  private validateAiRegistration(model: AiModelRegistration): void {
    const config = this.config.ai;
    if (config === undefined) throw edgeError("AI_UNAVAILABLE", "AI is unavailable.");
    this.checkedState();
    const adapter = createAiAdapterFromConfig(config);
    validateAiModelRegistration({ env: config.env, adapter: (env) => adapter(env) }, model);
  }

  private async executeAiSql(
    session: string,
    sql: string,
    plan: AiSqlPlan,
    allowed: Capability[] | undefined,
    actor: StatementActor | undefined,
    queryId: string,
    caller: "SQL" | "WORKBENCH" | "CLI" | "MCP",
    checkSelection: () => void,
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    const checked = actor ? this.sessionInfo(session) : undefined;
    if (actor) checkActor(checked!, actor);
    checkSelection();
    const initial = checked ?? this.sessionInfo(session);
    const abort = new AbortController();
    const active: ActiveAiQuery = {
      queryId,
      userId: initial.user_id ?? "",
      warehouseId: initial.warehouse_id ?? "",
      tag: initial.query_tag ?? "",
      abort,
    };
    const activeKey = queryId.toLowerCase();
    this.activeAiQueries.set(activeKey, active);
    try {
      const host: AiSqlHost = {
        clock: () => this.clock(),
        verifyState: () => { this.checkedState(); },
        sessionInfo: (s) => this.sessionInfo(s),
        assertActor: (s, a) => { if (a) checkActor(this.sessionInfo(s), a); },
        checkScope: (s, q, a) => this.checkScope(s, q, a),
        context: (query) => this.aiContext(query),
        usableWarehouse: (s) => this.checkedState().call({ op: "usable_warehouse", session: s }).warehouse,
        bind: (s, q, startedMs, a) => {
          const reply = this.checkedState().call({
            op: "bind",
            started_ms: startedMs,
            session: s,
            sql: q,
            operation: random128(),
            ...(a === undefined ? {} : { allowed: a }),
          });
          return reply.bound.kind === "request" ? reply.bound.request : null;
        },
        executeRead: (s, q, id, warehouse, options) => this.executeOnWarehouse(s, q, id, warehouse, options),
      };
      let result;
      try {
        result = await runAiSql(host, this.aiRuntime(), {
          session,
          sql,
          plan,
          allowed,
          actor,
          queryId,
          caller,
          signal: abort.signal,
          ...(deadlineMs === undefined ? {} : { deadlineMs }),
        });
      } catch (error) {
        if (abort.signal.aborted && abort.signal.reason instanceof CoreFailure) throw abort.signal.reason;
        throw error;
      }
      const info = this.sessionInfo(session);
      return {
        kind: "stage_arrow",
        arrow: result.arrow,
        version: this.version(),
        warehouse: info.warehouse,
        warehouse_id: info.warehouse_id,
        executedOn: result.executedOn,
        ...(result.profile === undefined ? {} : { profile: result.profile }),
      };
    } finally {
      if (this.activeAiQueries.get(activeKey) === active) this.activeAiQueries.delete(activeKey);
    }
  }

  private async executeMlSql(
    session: string,
    sql: string,
    mode: "train" | "infer",
    allowed: Capability[] | undefined,
    actor: StatementActor | undefined,
    queryId: string,
    checkSelection: () => void,
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    const checked = actor ? this.sessionInfo(session) : undefined;
    if (actor) checkActor(checked!, actor);
    checkSelection();
    const host: MlSqlHost = {
      clock: () => this.clock(),
      verifyState: () => { this.checkedState(); },
      sessionInfo: (s) => this.sessionInfo(s),
      assertActor: (s, a) => { if (a) checkActor(this.sessionInfo(s), a); },
      checkScope: (s, q, a) => this.checkScope(s, q, a),
      checkSelection: () => { checkSelection(); },
      mlPlan: (s, q) => this.checkedState().call({ op: "ml_plan", session: s, sql: q }),
      bind: (s, q, startedMs, a) => {
        const reply = this.checkedState().call({
          op: "bind",
          started_ms: startedMs,
          session: s,
          sql: q,
          operation: random128(),
          ...(a === undefined ? {} : { allowed: a }),
        });
        return reply.bound.kind === "request" ? reply.bound.request : null;
      },
      usableWarehouse: (s) => this.checkedState().call({ op: "usable_warehouse", session: s }).warehouse,
      executeRead: (s, q, id, warehouse, options) =>
        this.executeOnWarehouse(s, q, id, warehouse, options),
      publish: (input) => {
        const reply = this.apply({ type: "publish_ml", ...input });
        if ("error" in reply) throw new CoreFailure(reply.error);
        if ((reply.kind === "rows" || reply.kind === "done") && reply.rows !== undefined) return reply.rows;
        throw edgeError("INTERNAL_ERROR", "Missing ML publication result.");
      },
    };
    const result = await runMlSql(host, {
      session,
      sql,
      mode,
      allowed,
      actor,
      queryId,
      ...(deadlineMs === undefined ? {} : { deadlineMs }),
    });
    if (result.kind === "rows") {
      return {
        ...this.rows(session, result.rows),
        executedOn: result.executedOn,
        ...(result.profile === undefined ? {} : { profile: result.profile }),
      };
    }
    const info = this.sessionInfo(session);
    return {
      kind: "stage_arrow",
      arrow: result.arrow,
      version: this.version(),
      warehouse: info.warehouse,
      warehouse_id: info.warehouse_id,
      executedOn: result.executedOn,
      ...(result.profile === undefined ? {} : { profile: result.profile }),
    };
  }

  private executeAiHistory(
    session: string,
    sql: string,
    allowed: Capability[] | undefined,
    actor: StatementActor | undefined,
    expectedVersion: number | undefined,
  ): ExecuteResult {
    if (expectedVersion !== undefined && this.version() !== expectedVersion) {
      throw edgeError("STALE_TABLE_SELECTION", "The account changed after the table was selected.");
    }
    this.checkedState();
    if (actor) checkActor(this.sessionInfo(session), actor);
    const analysis = this.checkScope(session, sql, allowed);
    if (analysis.route !== "control") {
      throw edgeError("INTERNAL_ERROR", "AI usage history must use the control route.");
    }
    if (
      !analysis.capabilities.includes("read") ||
      (allowed !== undefined && !allowed.includes("read"))
    ) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "Read capability is required.");
    }
    const config = this.config.ai;
    this.checkedState();
    const rows = readGovernedAiHistory(
      {
        context: (query) => this.aiContext(query),
        ledger: config?.storage === undefined ? null : () => this.getAiLedger(),
      },
      session,
    );
    return this.rows(session, rows);
  }

  /**
   * 制御プレーンの文を実行する。`allowed` はトークンのスコープ（計画08）。
   * ウェアハウスの文なら実行せずに、セッションのウェアハウスを返す。
   */
  async execute(session: string, sql: string, allowed?: Capability[], operationId?: string, actor?: StatementActor, queryId: string = crypto.randomUUID(), expectedVersion?: number, caller: "SQL" | "WORKBENCH" | "CLI" | "MCP" = "SQL", deadlineMs?: number): Promise<ExecuteResult> {
    checkDeadline(deadlineMs);
    // The comparison and admission must be synchronous inside the operation queue.
    const checkSelection = () => {
      if (expectedVersion !== undefined && this.version() !== expectedVersion) {
        throw edgeError("STALE_TABLE_SELECTION", "The account changed after the table was selected.");
      }
    };
    // 操作 ID の順番待ちをする経路では、順番が回ってきた時点でも照合する。
    const run = () => {
      checkDeadline(deadlineMs);
      if (actor) checkActor(this.sessionInfo(session), actor);
      checkSelection();
      return this.executeStatement(session, sql, allowed, operationId);
    };
    const classification = this.state().call({ op: "classify", sql });
    if (classification.ai_sql !== undefined) {
      if (operationId !== undefined) throw operationIdsForWarehouse();
      return this.executeAiSql(session, sql, classification.ai_sql, allowed, actor, queryId, caller, checkSelection, deadlineMs);
    }
    if (classification.ml !== undefined) {
      if (operationId !== undefined) throw operationIdsForWarehouse();
      const mode = classification.ml;
      if (mode !== "train" && mode !== "infer") {
        throw edgeError("FEATURE_NOT_SUPPORTED", "This ML statement is not supported.");
      }
      if (
        (mode === "train" && classification.route !== "control") ||
        (mode === "infer" && classification.route !== "warehouse")
      ) {
        throw edgeError("INTERNAL_ERROR", "The ML statement route is invalid.");
      }
      return this.executeMlSql(session, sql, mode, allowed, actor, queryId, checkSelection, deadlineMs);
    }
    if (classification.ai_history === true) {
      if (classification.route !== "control") {
        throw edgeError("INTERNAL_ERROR", "AI usage history requires the control route.");
      }
      const work = async () => {
        checkDeadline(deadlineMs);
        return this.executeAiHistory(session, sql, allowed, actor, expectedVersion);
      };
      return operationId === undefined ? work() : this.withOperation(operationId, work, deadlineMs);
    }
    if (classification.ai_model !== undefined) {
      const validate = () => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        checkSelection();
        this.checkedState();
        const analysis = this.checkScope(session, sql, allowed);
        if (analysis.route !== "control") {
          throw edgeError("INTERNAL_ERROR", "AI model management requires the control route.");
        }
        this.validateAiRegistration(classification.ai_model as AiModelRegistration);
      };
      if (operationId === undefined) {
        validate();
        return this.executeStatement(session, sql, allowed, operationId);
      }
      return this.withOperation(operationId, async () => {
        validate();
        return this.executeStatement(session, sql, allowed, operationId);
      }, deadlineMs);
    }
    if (classification.credentials) {
      // Keep the original SQL out of the durable log and its warehouse replicas.
      sql = await sealCredentials(this.config.stage, classification.credentials, sql);
      checkDeadline(deadlineMs);
    }
    if (classification.stage_select) {
      return this.stageQuery(session, sql, allowed, actor, queryId, deadlineMs);
    }
    if (classification.copy_export) {
      const operation = operationId ?? uuid7(this.clock());
      return this.durableCopyExport(session, sql, operation, allowed, actor, queryId, deadlineMs);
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
      checkDeadline(deadlineMs);
      return { ...this.rows(session, result.rows), ...(result.ticket && { ticket: result.ticket }) };
    }
    if (classification.reconcile_operation !== undefined) {
      // Serialize with the original writer, including its network round trip.
      return this.withOperation(classification.reconcile_operation, run, deadlineMs);
    }
    if (classification.clone_object) {
      const operation = operationId ?? uuid7(this.clock());
      return this.withOperation(operation, async () => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        this.checkScope(session, sql, allowed);
        checkSelection();
        checkDeadline(deadlineMs);
        const initial = this.apply({ type: "prepare_clone", session, sql, operation, seed: random128(), now: this.clock() });
        const result = await resumeClone(session, initial, this.physical.clone, e => this.apply(e), this.clock);
        return { ...this.rows(session, result.rows), operation };
      }, deadlineMs);
    }
    if (classification.alter_columns) {
      return this.durableColumns(session,sql,operationId ?? uuid7(this.clock()),undefined,allowed,operationId !== undefined,actor);
    }
    if (classification.stream_create) {
      return this.durableStreamCreate(session, sql, operationId ?? uuid7(this.clock()), allowed, actor);
    }
    if (classification.wap_write) {
      return this.durableWapWrite(session, sql, operationId ?? uuid7(this.clock()), allowed, actor, queryId, deadlineMs);
    }
    if (classification.wap_audit) {
      return this.durableWapAudit(session, sql, operationId ?? uuid7(this.clock()), allowed, actor, queryId, deadlineMs);
    }
    if (classification.wap_publish) {
      return this.durableWapPublish(session, sql, operationId ?? uuid7(this.clock()), allowed, actor, queryId, deadlineMs);
    }
    if (classification.wap_discard) {
      return this.durableWapDiscard(session, sql, operationId ?? uuid7(this.clock()), allowed, actor, queryId, deadlineMs);
    }
    // 操作の確定結果を返すだけの再送は、選択中のウェアハウスの履歴に加えない。
    const audit: { executedOn?: string } = {};
    const recordWarehouse = (id: string) => { audit.executedOn = id; };
    if (classification.ctas) {
      const result = await this.durableCtas(session, sql, operationId ?? uuid7(this.clock()), undefined, allowed, recordWarehouse, actor, queryId, deadlineMs);
      if (!result.operation) throw edgeError("INTERNAL_ERROR", "Missing CTAS operation.");
      return { ...this.rows(session, result.rows), operation: result.operation, ...audit,
        ...(result.profile ? { profile: result.profile } : {}) };
    }
    const requiresJournal = classification.copy_into || classification.merge || classification.overwrite;
    const maintenance = classification.maintenance === true;
    if (requiresJournal || maintenance) operationId ??= uuid7(this.clock());
    if (operationId === undefined) return run();
    if (classification.empty_create) return this.durableCreate(session, sql, operationId, allowed, undefined, actor);
    if (requiresJournal || classification.insert_values || classification.insert_select ||
        classification.simple_delete || classification.simple_update || classification.truncate || maintenance) {
      const queryTag = this.sessionInfo(session).query_tag ?? "";
      const result = await this.durableWrite(session, sql, operationId, undefined, allowed, queryId, recordWarehouse, actor, undefined, deadlineMs,
        classification.simple_update ? "update" : classification.simple_delete ? "delete" : undefined);
      if (result.state === "FAILED") throw new CoreFailure(result.error);
      if (result.state === "UNKNOWN") throw edgeError("OPERATION_OUTCOME_UNKNOWN", "The write requires reconciliation.");
      if ("status" in result) {
        const base = { operation: operationId, status: result.status, version: this.version(), queryId, queryTag, ...audit,
          ...(result.profile ? { profile: result.profile } : {}) };
        return maintenance ? { kind: "maintenance", ...base }
          : { kind: "truncate", ...base, missing: result.missing };
      }
      if (result.merge && classification.joined) return { kind: classification.joined,
        rows: result.merge[classification.joined === "update" ? 1 : 2]!, operation: operationId,
        version: this.version(), queryId, queryTag, ...audit, ...(result.profile ? { profile: result.profile } : {}) };
      if (result.merge) return { kind: "merge", counts: result.merge, operation: operationId, version: this.version(), queryId, queryTag, ...audit,
        ...(result.profile ? { profile: result.profile } : {}) };
      if (result.copy) return { ...this.rows(session, result.copy), operation: operationId, ...audit,
        ...(result.profile ? { profile: result.profile } : {}) };
      if (result.rows === null || BigInt(result.rows) > 0x7fffffffffffffffn)
        throw edgeError("INTERNAL_ERROR", "The write committed but its affected row count is unavailable.");
      return { kind: classification.simple_delete ? "delete" : classification.simple_update ? "update" : "insert", operation: operationId, rows: result.rows, version: this.version(), queryId, queryTag, ...audit,
        ...(result.profile ? { profile: result.profile } : {}) };
    }
    return this.withOperation(operationId, run, deadlineMs);
  }

  private writeExecution(session: string, queryId: string = crypto.randomUUID(), deadlineMs?: number): InsertExecution {
    const info = this.sessionInfo(session);
    return { queryId, user: info.user_id ?? "", tag: info.query_tag ?? "",
      queueSeconds: info.statement_queued_timeout_in_seconds, runSeconds: info.statement_timeout_in_seconds,
      queuedMs: 0, ranMs: 0, ...(deadlineMs === undefined ? {} : { deadlineMs }) };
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
    deadlineMs?: number,
  ) {
    return this.withOperation(operation, async () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      this.checkScope(session, sql, allowed);
      const execution = this.writeExecution(session, queryId, deadlineMs);
      const state = await this.reserveCtas(session, sql, operation, execution, actor);
      if (state.kind === "done") return state;
      if (state.kind !== "ctas_reserved") throw edgeError("INTERNAL_ERROR", "Missing CTAS reservation.");
      recordWarehouse?.(state.warehouse);
      const result = await this.resumeCtas(session, operation, state, execution, undefined, checkpoint);
      if (result.kind !== "done") throw edgeError("INTERNAL_ERROR", "Expected CTAS result.");
      return result;
    }, deadlineMs);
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
      let prepared: { body: string; profile?: string };
      try {
        prepared = await this.ctasStage(warehouse,
          { stage: "prepare_ctas", operation, plan: state.plan, pin: this.withSequences(pin, state.sequences),
            ...(state.pending.qualified ? { target: state.pending.qualified } : {}) }, execution);
      } catch (e) {
        return abandon(e);
      }
      const claimed = step({ stage: "prepared", body: prepared.body,
        ...(typeof prepared.profile === "string" ? { profile: prepared.profile } : {}) });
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

  private wapStatusRows(): ResultSet {
    return { columns: [{ name: "status", type: "text" }], rows: [["Statement executed successfully."]] };
  }

  private wapResult(session: string, reply: ApplyReply, operation?: string) {
    const replyRows = (reply as { rows?: unknown }).rows;
    const rows =
      replyRows !== undefined && replyRows !== null && typeof replyRows === "object"
        ? (replyRows as ResultSet)
        : this.wapStatusRows();
    const profile = (reply as { profile?: unknown }).profile;
    return {
      ...this.rows(session, rows),
      ...(operation ? { operation } : {}),
      ...(typeof profile === "string" ? { profile } : {}),
    };
  }

  private wapApply(entry: Entry): ApplyReply {
    const reply = this.apply(entry);
    if ("error" in reply) throw new CoreFailure(reply.error);
    return reply;
  }

  private async wapEngine<T>(warehouse: string, request: InsertEngineRequest, execution: InsertExecution): Promise<T> {
    if (!this.physical.insertStep) throw edgeError("INTERNAL_ERROR", "Missing WAP engine transport.");
    const raw = await this.physical.insertStep(warehouse, request, execution);
    const { queueUsedMs = 0, runUsedMs = 0, ...result } = JSON.parse(raw);
    execution.queuedMs += queueUsedMs;
    execution.ranMs += runUsedMs;
    return result as T;
  }

  private wapPin(raw: Record<string, unknown>): WapEnginePin {
    const namespace = raw.namespace;
    const table = raw.table;
    const table_uuid = raw.table_uuid;
    const schema_id = raw.schema_id;
    const snapshot = raw.snapshot_id;
    const prefixes = raw.prefixes;
    if (
      typeof namespace !== "string" ||
      typeof table !== "string" ||
      typeof table_uuid !== "string" ||
      typeof schema_id !== "number" ||
      (snapshot !== null && typeof snapshot !== "string") ||
      !Array.isArray(prefixes) ||
      !prefixes.every((p) => typeof p === "string" && p.length > 0)
    ) {
      throw edgeError("INTERNAL_ERROR", "Invalid WAP table pin.");
    }
    return {
      namespace,
      table,
      table_uuid,
      schema_id,
      snapshot_id: snapshot as string | null,
      prefixes: prefixes as string[],
    };
  }

  private wapProofText(result: { proof?: unknown }): string {
    if (typeof result.proof === "string") return result.proof;
    if (result.proof && typeof result.proof === "object") return JSON.stringify(result.proof);
    throw edgeError("INTERNAL_ERROR", "Invalid WAP proof.");
  }

  private hasWapKind<K extends WapReply["kind"]>(r: WapReply, kind: K): r is WapReply & { kind: K } {
    return r.kind === kind;
  }

  private wapSendOutcome(kind: unknown): WapSendOutcome {
    return kind === "committed" || kind === "rejected" || kind === "unknown" ? kind : "unknown";
  }

  private wapRecordProof(session: string, operation: string, epoch: number, proof: string): ApplyReply {
    return this.wapApply({
      type: "wap_proof",
      session,
      operation,
      epoch,
      proof,
      now: this.clock(),
    });
  }

  private async wapSendProof(
    session: string,
    operation: string,
    epoch: number,
    r: WapSendReply,
    execution: InsertExecution,
  ): Promise<ApplyReply> {
    let kind: WapSendOutcome = "unknown";
    try {
      const sent = await this.wapEngine<{ kind?: string }>(r.warehouse!, {
        stage: "send_wap",
        operation,
        kind: r.kind === "wap_write_send" ? "write" : r.kind === "wap_publish_send" ? "publish" : "discard",
        namespace: r.namespace!,
        table: r.table!,
        table_uuid: r.table_uuid!,
        branch: r.branch!,
        body: r.body!,
      }, execution);
      kind = this.wapSendOutcome(sent.kind);
    } catch {
      kind = "unknown";
    }
    return this.wapRecordProof(session, operation, epoch, JSON.stringify({ kind }));
  }

  private wapReconcileRequest(
    operation: string,
    r: WapReconcileReply,
  ): Extract<InsertEngineRequest, { stage: "reconcile_wap" }> {
    const common = {
      stage: "reconcile_wap" as const,
      operation,
      namespace: r.namespace!,
      table: r.table!,
      table_uuid: r.table_uuid!,
      branch: r.branch!,
    };
    if (r.kind === "wap_write_reconcile") {
      return {
        ...common,
        kind: "write",
        base_snapshot: r.base_snapshot ?? null,
      };
    }
    if (r.kind === "wap_publish_reconcile") {
      return {
        ...common,
        kind: "publish",
        base_snapshot: r.base_snapshot ?? null,
        candidate_snapshot: r.candidate_snapshot!,
      };
    }
    return {
      ...common,
      kind: "discard",
      candidate_snapshot: r.candidate_snapshot!,
    };
  }

  private async wapReconcileProof(
    session: string,
    operation: string,
    epoch: number,
    r: WapReconcileReply,
    execution: InsertExecution,
  ): Promise<ApplyReply> {
    let proof = JSON.stringify({ kind: "unknown" });
    try {
      const result = await this.wapEngine<{ proof?: unknown }>(
        r.warehouse!,
        this.wapReconcileRequest(operation, r),
        execution,
      );
      proof = this.wapProofText(result);
    } catch {
      // Remain unknown until the catalog can be inspected.
    }
    return this.wapRecordProof(session, operation, epoch, proof);
  }

  private async wapEngineFailure(session: string, operation: string, epoch: number, error: unknown): Promise<never> {
    const { body } = errorBody(error);
    try {
      this.apply({
        type: "wap_fail",
        session,
        operation,
        epoch,
        error: { code: body.code, sqlstate: body.sqlstate, message: body.message },
        now: this.clock(),
      });
    } catch (inner) {
      if (!(inner instanceof CoreFailure && inner.code === "OBJECT_NOT_FOUND")) {
        console.warn(JSON.stringify({ event: "wap_fail_record_failed", error: String(inner) }));
      }
    }
    throw error;
  }

  async durableWapWrite(
    session: string,
    sql: string,
    operation: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId: string = crypto.randomUUID(),
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      this.assertOperationActor(session, allowed, actor, sql);
      const execution = this.writeExecution(session, queryId, deadlineMs);
      const admission = this.apply({
        type: "wap_write_admit",
        session,
        operation,
        query_id: queryId,
        sql,
        now: this.clock(),
      });
      if ("error" in admission) throw new CoreFailure(admission.error);
      let reply: ApplyReply = admission;
      for (let guard = 0; guard < 16; guard++) {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if ("error" in reply) throw new CoreFailure(reply.error);
        if (reply.kind === "done") return this.wapResult(session, reply, operation);
        const r = reply as WapReply;
        const epoch = r.epoch ?? 0;
        if (r.kind === "wap_write_inspect") {
          let raw: Record<string, unknown>;
          try {
            raw = await this.wapEngine<Record<string, unknown>>(r.warehouse!, {
              stage: "inspect",
              operation: r.operation!,
              namespace: r.namespace!,
              table: r.table!,
            }, execution);
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          const pin = this.wapPin({ ...raw, namespace: r.namespace, table: r.table });
          reply = this.wapApply({ type: "wap_write_pin", session, operation, pin, now: this.clock() });
          continue;
        }
        if (r.kind === "wap_write_prepare") {
          let prepared: { body: string; snapshot_id: string; rows: string; columns?: unknown };
          try {
            const pin = r.sequences && Object.keys(r.sequences).length > 0
              ? this.withSequences(r.pin!, r.sequences)
              : r.pin!;
            prepared = await this.wapEngine<{ body: string; snapshot_id: string; rows: string; columns?: unknown }>(r.warehouse!, {
              stage: "prepare_wap_write",
              operation: r.operation!,
              request: r.request!,
              pin,
              branch: r.branch!,
            }, execution);
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          const columns = Array.isArray(prepared.columns)
            ? prepared.columns.filter((column): column is string => typeof column === "string")
            : [];
          reply = this.wapApply({
            type: "wap_write_prepared",
            session,
            operation,
            body: prepared.body,
            snapshot_id: prepared.snapshot_id,
            rows: prepared.rows,
            columns,
            now: this.clock(),
          });
          continue;
        }
        if (this.hasWapKind(r, "wap_write_send")) {
          reply = await this.wapSendProof(session, operation, epoch, r, execution);
          continue;
        }
        if (this.hasWapKind(r, "wap_write_reconcile")) {
          reply = await this.wapReconcileProof(session, operation, epoch, r, execution);
          continue;
        }
        throw edgeError("INTERNAL_ERROR", `Unexpected WRITE WAP reply: ${r.kind}`);
      }
      throw edgeError("INTERNAL_ERROR", "WRITE WAP did not settle.");
    }, deadlineMs);
  }

  async durableWapAudit(
    session: string,
    sql: string,
    operation: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId: string = crypto.randomUUID(),
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      this.assertOperationActor(session, allowed, actor, sql);
      const execution = this.writeExecution(session, queryId, deadlineMs);
      const admission = this.apply({
        type: "wap_audit_admit",
        session,
        operation,
        query_id: queryId,
        sql,
        now: this.clock(),
      });
      if ("error" in admission) throw new CoreFailure(admission.error);
      let reply: ApplyReply = admission;
      for (let guard = 0; guard < 8; guard++) {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if ("error" in reply) throw new CoreFailure(reply.error);
        if (reply.kind === "done") return this.wapResult(session, reply, operation);
        const r = reply as WapReply;
        const epoch = r.epoch ?? 0;
        if (r.kind === "wap_audit_read") {
          let rows: string;
          try {
            const result = await this.wapEngine<{ rows?: unknown }>(r.warehouse!, {
              stage: "audit_wap",
              operation: r.operation!,
              namespace: r.namespace!,
              table: r.table!,
              table_uuid: r.table_uuid!,
              branch: r.branch!,
              snapshot_id: r.snapshot_id!,
            }, execution);
            if (typeof result.rows !== "string") throw edgeError("INTERNAL_ERROR", "Invalid WAP audit count.");
            rows = result.rows;
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          reply = this.wapApply({
            type: "wap_audit_result",
            session,
            operation,
            epoch,
            rows,
            now: this.clock(),
          });
          continue;
        }
        throw edgeError("INTERNAL_ERROR", `Unexpected AUDIT WAP reply: ${r.kind}`);
      }
      throw edgeError("INTERNAL_ERROR", "AUDIT WAP did not settle.");
    }, deadlineMs);
  }

  async durableWapPublish(
    session: string,
    sql: string,
    operation: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId: string = crypto.randomUUID(),
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      this.assertOperationActor(session, allowed, actor, sql);
      const execution = this.writeExecution(session, queryId, deadlineMs);
      const admission = this.apply({
        type: "wap_publish_admit",
        session,
        operation,
        query_id: queryId,
        sql,
        now: this.clock(),
      });
      if ("error" in admission) throw new CoreFailure(admission.error);
      let reply: ApplyReply = admission;
      for (let guard = 0; guard < 16; guard++) {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if ("error" in reply) throw new CoreFailure(reply.error);
        if (reply.kind === "done") return this.wapResult(session, reply, operation);
        const r = reply as WapReply;
        const epoch = r.epoch ?? 0;
        if (r.kind === "wap_publish_inspect") {
          let raw: Record<string, unknown>;
          try {
            raw = await this.wapEngine<Record<string, unknown>>(r.warehouse!, {
              stage: "inspect",
              operation: r.operation!,
              namespace: r.namespace!,
              table: r.table!,
            }, execution);
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          const pin = this.wapPin({ ...raw, namespace: r.namespace, table: r.table });
          reply = this.wapApply({ type: "wap_publish_pin", session, operation, pin, now: this.clock() });
          continue;
        }
        if (r.kind === "wap_publish_prepare") {
          let prepared: { body: string; snapshot_id: string; timestamp_ms: number };
          try {
            prepared = await this.wapEngine<{ body: string; snapshot_id: string; timestamp_ms: number }>(r.warehouse!, {
              stage: "prepare_wap_publish",
              operation: r.operation!,
              namespace: r.namespace!,
              table: r.table!,
              pin: r.pin!,
              branch: r.branch!,
              table_uuid: r.table_uuid!,
              schema_id: r.schema_id!,
              candidate_snapshot: r.candidate_snapshot!,
              base_snapshot: r.base_snapshot ?? null,
            }, execution);
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          reply = this.wapApply({
            type: "wap_publish_prepared",
            session,
            operation,
            body: prepared.body,
            snapshot_id: prepared.snapshot_id,
            timestamp_ms: prepared.timestamp_ms,
            now: this.clock(),
          });
          continue;
        }
        if (this.hasWapKind(r, "wap_publish_send")) {
          reply = await this.wapSendProof(session, operation, epoch, r, execution);
          continue;
        }
        if (this.hasWapKind(r, "wap_publish_reconcile")) {
          reply = await this.wapReconcileProof(session, operation, epoch, r, execution);
          continue;
        }
        throw edgeError("INTERNAL_ERROR", `Unexpected PUBLISH WAP reply: ${r.kind}`);
      }
      throw edgeError("INTERNAL_ERROR", "PUBLISH WAP did not settle.");
    }, deadlineMs);
  }

  async durableWapDiscard(
    session: string,
    sql: string,
    operation: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId: string = crypto.randomUUID(),
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      this.assertOperationActor(session, allowed, actor, sql);
      const execution = this.writeExecution(session, queryId, deadlineMs);
      const admission = this.apply({
        type: "wap_discard_admit",
        session,
        operation,
        query_id: queryId,
        sql,
        now: this.clock(),
      });
      if ("error" in admission) throw new CoreFailure(admission.error);
      let reply: ApplyReply = admission;
      for (let guard = 0; guard < 16; guard++) {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if ("error" in reply) throw new CoreFailure(reply.error);
        if (reply.kind === "done") return this.wapResult(session, reply, operation);
        const r = reply as WapReply;
        const epoch = r.epoch ?? 0;
        if (r.kind === "wap_discard_prepare") {
          let prepared: { body: string };
          try {
            prepared = await this.wapEngine<{ body: string }>(r.warehouse!, {
              stage: "prepare_wap_discard",
              operation: r.operation!,
              namespace: r.namespace!,
              table: r.table!,
              table_uuid: r.table_uuid!,
              branch: r.branch!,
              candidate_snapshot: r.candidate_snapshot!,
            }, execution);
          } catch (e) {
            return this.wapEngineFailure(session, operation, epoch, e);
          }
          reply = this.wapApply({
            type: "wap_discard_prepared",
            session,
            operation,
            body: prepared.body,
            now: this.clock(),
          });
          continue;
        }
        if (this.hasWapKind(r, "wap_discard_send")) {
          reply = await this.wapSendProof(session, operation, epoch, r, execution);
          continue;
        }
        if (this.hasWapKind(r, "wap_discard_reconcile")) {
          reply = await this.wapReconcileProof(session, operation, epoch, r, execution);
          continue;
        }
        throw edgeError("INTERNAL_ERROR", `Unexpected DISCARD WAP reply: ${r.kind}`);
      }
      throw edgeError("INTERNAL_ERROR", "DISCARD WAP did not settle.");
    }, deadlineMs);
  }

  async durableStreamCreate(session: string, sql: string, operation: string, allowed?: Capability[], actor?: StatementActor): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      if (actor) checkActor(this.sessionInfo(session), actor);
      this.checkScope(session, sql, allowed);
      const inspect = this.physical.streamSource?.bind(this.physical);
      if (!inspect) throw edgeError("INTERNAL_ERROR", "Stream inspection is unavailable.");
      let reply = this.apply({ type: "prepare_stream", session, sql, operation, seed: random128(), now: this.clock() });
      if ("error" in reply) throw new CoreFailure(reply.error);
      if (reply.kind === "done") {
        return { ...this.rows(session, reply.rows), ...(reply.operation && { operation: reply.operation }) };
      }
      if (reply.kind !== "create_stream") throw edgeError("INTERNAL_ERROR", "Unexpected CREATE STREAM result.");
      const pending = reply.pending;
      let source: StreamSourceProof;
      try {
        source = await inspect(reply.warehouse, { namespace: pending.namespace, table: pending.table });
      } catch (e) {
        const failure = errorBody(e);
        this.apply({
          type: "abandon_stream",
          session,
          operation,
          failure: { ...failure.body, status: failure.status },
          now: this.clock(),
        });
        throw e;
      }
      reply = this.apply({ type: "publish_stream", session, operation, source, now: this.clock() });
      if ("error" in reply) throw new CoreFailure(reply.error);
      if (reply.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected CREATE STREAM publication.");
      return { ...this.rows(session, reply.rows), ...(reply.operation && { operation: reply.operation }) };
    });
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

  /** 実行中の主体が変わっていないことと、トークンの範囲を現在も満たすことを確かめる。 */
  /** Local Edge only: use the canonical session, not the query replica. */
  async streamBoundary(session:string,name:string,allowed?:Capability[],actor?:StatementActor) {
    const {bound}=this.checkTransactionInput(session,"SELECT * FROM "+name,allowed,actor);
    if (bound.kind!=="request" || bound.request.streams?.length!==1 || bound.request.views?.length || !this.physical.streamSource)
      throw edgeError("FEATURE_NOT_SUPPORTED","Expected one direct Stream.");
    const input=bound.request.streams[0] as {stream_id:string;source_table_uuid:string;start_snapshot:string|null;source:{namespace:string;table:string}};
    const {warehouse}=this.checkedState().call({op:"usable_warehouse", session});
    const {namespace,table}=input.source;
    const proof=await this.physical.streamSource(warehouse,{namespace,table});
    if(proof.table_uuid!==input.source_table_uuid || proof.snapshot_id===null)
      throw edgeError("COMMIT_CONFLICT","Missing or replaced Stream source.");
    return {name,stream:input.stream_id,start:input.start_snapshot,end:proof.snapshot_id,
      binding:{...input,end_fixed:true,end_snapshot:proof.snapshot_id}};
  }

  atomicStream(operation:string,input:{stream:string;start:string|null;end:string},release:boolean) {
    const {stream,start,end}=input;
    this.apply({type:"atomic_stream",operation,stream,start,end,release});
  }

  publishAtomic(operation:string,changes: import("../core/types").AtomicChange[],stream?:string) {
    this.apply({type:"atomic_published",operation,changes,...(stream?{stream}:{})});
  }

  checkTransactionInput(session: string, sql: string, allowed?: Capability[], actor?: StatementActor) {
    this.assertOperationActor(session, allowed, actor, sql);
    const core = this.checkedState();
    core.call({op:"usable_warehouse", session});
    return core.call({op:"bind", session, sql, operation:random128(),
      ...(allowed === undefined ? {} : {allowed})});
  }

  bindAtomic(session: string, sql: string, allowed?: Capability[], actor?: StatementActor) {
    const {bound} = this.checkTransactionInput(session, sql, allowed, actor);
    if (bound.kind !== "request" || bound.request.bindings.length !== 1 ||
        bound.request.views?.length || bound.request.streams?.length || bound.request.stages?.length)
      throw edgeError("FEATURE_NOT_SUPPORTED","Expected one ordinary table per atomic target.");
    return bound.request;
  }

  private assertOperationActor(session: string, allowed: Capability[] | undefined, actor: StatementActor | undefined, sql?: string): void {
    if (actor) checkActor(this.sessionInfo(session), actor);
    if (sql !== undefined) this.checkScope(session, sql, allowed);
  }

  /** 正本のカタログで得たウェアハウスIDの門へ、内部の読み取りを送る（移った場合は追随する）。 */
  private async executeOnWarehouse(
    session: string,
    sql: string,
    queryId: string,
    warehouse: string,
    options: {
      allowed?: Capability[] | undefined;
      actor?: StatementActor | undefined;
      startedMs: number;
      stageAccess?: StageAccess | undefined;
      deadlineMs?: number | undefined;
      ml?: MlAction | undefined;
    },
  ): Promise<{ result: Extract<QueryResult, { kind: "arrow" }>; warehouse: string }> {
    let target = warehouse;
    for (let attempt = 0; attempt < 3; attempt++) {
      if (!this.physical.executeQuery) throw edgeError("INTERNAL_ERROR", "Query execution is unavailable.");
      checkDeadline(options.deadlineMs);
      const result = await this.physical.executeQuery(
        target,
        {
          session,
          sql,
          ...(options.allowed === undefined ? {} : { allowed: options.allowed }),
          ...(options.actor === undefined ? {} : { actor: options.actor }),
          startedMs: options.startedMs,
          ...(options.stageAccess === undefined ? {} : { stageAccess: options.stageAccess }),
          ...(options.deadlineMs === undefined ? {} : { deadlineMs: options.deadlineMs }),
          ...(options.ml === undefined ? {} : { ml: options.ml }),
        },
        this.writeExecution(session, queryId, options.deadlineMs),
      );
      if (result.kind !== "redirect") return { result, warehouse: target };
      target = result.warehouse;
    }
    throw edgeError("CATALOG_VERSION_CHANGED", "The session warehouse changed during the query.");
  }

  private async stageQuery(
    session: string,
    sql: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId: string = crypto.randomUUID(),
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    this.assertOperationActor(session, allowed, actor, sql);
    const startedMs = this.clock();
    const { plan, sources } = await stageSelectSources(this.config.stage, () => {
      checkDeadline(deadlineMs);
      if (actor) checkActor(this.sessionInfo(session), actor);
      return this.state().call({ op: "stage_query_plan", session, sql });
    });
    const access: StageAccess = { id: plan.id, revision: plan.revision, root: plan.root, sources };
    const warehouse = this.state().call({ op: "usable_warehouse", session }).warehouse as string;
    const executed = await this.executeOnWarehouse(session, sql, queryId, warehouse, {
      allowed,
      actor,
      startedMs,
      stageAccess: access,
      deadlineMs,
    });
    const info = this.sessionInfo(session);
    return {
      kind: "stage_arrow",
      arrow: executed.result.arrow,
      version: this.version(),
      warehouse: info.warehouse,
      warehouse_id: info.warehouse_id,
      executedOn: executed.warehouse,
      ...(executed.result.profile ? { profile: executed.result.profile } : {}),
    };
  }

  /** Durable `COPY INTO @stage FROM table | (SELECT ...)`. */
  private async durableCopyExport(
    session: string,
    sql: string,
    operation: string,
    allowed?: Capability[],
    actor?: StatementActor,
    queryId?: string,
    deadlineMs?: number,
  ): Promise<ExecuteResult> {
    return this.withOperation(operation, async () => {
      const auditQueryId = queryId ?? crypto.randomUUID();
      this.assertOperationActor(session, allowed, actor, sql);
      const fail = (e: unknown): never => {
        const err = errorBody(e);
        // A denied revalidation must leave an existing reservation/result intact
        // so the operation can complete after the permission is restored.
        const keep = err.body.code === "INSUFFICIENT_PRIVILEGES" ||
          err.body.code === "OBJECT_NOT_FOUND" ||
          err.body.code === "AUTHORIZATION_UNAVAILABLE";
        if (err.body.code !== "OPERATION_ID_CONFLICT" && !keep) {
          try {
            const applied = this.apply({ type: "fail_export", session, operation, error: { ...err.body, status: err.status }, now: this.clock() });
            if ("error" in applied) throw new CoreFailure(applied.error);
          } catch (inner) {
            if (inner instanceof CoreFailure && inner.code === "OBJECT_NOT_FOUND") throw inner;
          }
        }
        throw e;
      };
      let reply;
      try {
        reply = this.apply({ type: "prepare_export", session, operation, sql, now: this.clock() });
        if ("error" in reply) throw new CoreFailure(reply.error);
      } catch (e) {
        // prepare_export has not mutated the journal on refusal; do not fail a
        // prior reservation when revalidation rejects a replay.
        throw e;
      }
      if (reply.kind === "done" && reply.rows) {
        return { ...this.rows(session, reply.rows), operation: reply.operation ?? operation };
      }
      if (typeof reply === "object" && reply !== null && "error" in reply) {
        throw new CoreFailure((reply as { error: import("../core/types").CoreError }).error);
      }
      if (reply.kind !== "export_state") throw edgeError("INTERNAL_ERROR", "Unexpected export reply.");
      const plan = reply.plan;
      const existing = reply.result;
      const startedMs = this.clock();
      let out: { csv: Uint8Array; rows: number; bytes: number; sha256: string };
      let executedOn: string | undefined;
      let profile: string | undefined;
      let authorization: string | null = null;
      try {
        const warehouse = this.state().call({ op: "usable_warehouse", session }).warehouse as string;
        const executed = await this.executeOnWarehouse(session, plan.select_sql, auditQueryId, warehouse, {
          allowed,
          actor,
          startedMs,
          deadlineMs,
        });
        checkDeadline(deadlineMs);
        executedOn = executed.warehouse;
        profile = executed.result.profile;
        authorization = executed.result.authorization ?? null;
        const arrow = base64ToBytes(executed.result.arrow);
        const converted = arrowToCsv(arrow, plan.options);
        out = { ...converted, sha256: await sha256Hex(converted.csv) };
      } catch (e) {
        if (existing && e instanceof CoreFailure && e.code === "RESOURCE_LIMIT_EXCEEDED") throw e;
        return fail(e);
      }
      if (existing && (
        existing.file !== plan.file ||
        existing.rows !== out.rows ||
        existing.bytes !== out.bytes ||
        existing.sha256 !== out.sha256
      )) {
        return fail(edgeError("CATALOG_VERSION_CHANGED", "The export result changed before upload."));
      }
      if (!existing) {
        try {
          const ready = this.apply({
            type: "export_ready",
            operation,
            result: { file: plan.file, rows: out.rows, bytes: out.bytes, sha256: out.sha256 },
            now: this.clock(),
          });
          if ("error" in ready) throw new CoreFailure(ready.error);
        } catch (e) {
          return fail(e);
        }
      }
      try {
        await stageWriteExport(this.config.stage, plan, out.csv, () => {
          this.assertOperationActor(session, allowed, actor, sql);
          const check = this.apply({ type: "prepare_export", session, operation, sql, now: this.clock() });
          if ("error" in check) throw new CoreFailure(check.error);
          if (check.kind !== "export_state") throw edgeError("CATALOG_VERSION_CHANGED", "Export plan changed.");
          const rebound = this.state().call({
            op: "bind",
            started_ms: startedMs,
            session,
            sql: plan.select_sql,
            operation: random128(),
            ...(allowed === undefined ? {} : { allowed }),
          });
          if (rebound.bound.kind !== "request") {
            throw edgeError("CATALOG_VERSION_CHANGED", "The export source authorization changed.");
          }
          const current = rebound.bound.request.result_authorization;
          const currentAuthorization = current ? JSON.stringify(current) : null;
          if (currentAuthorization !== authorization) {
            throw edgeError("CATALOG_VERSION_CHANGED", "The export source authorization changed.");
          }
          return check.plan;
        });
      } catch (e) {
        if (e instanceof CoreFailure && e.code === "OPERATION_OUTCOME_UNKNOWN") throw e;
        return fail(e);
      }
      let done;
      try {
        done = this.apply({ type: "finish_export", session, operation, now: this.clock() });
        if ("error" in done) throw new CoreFailure(done.error);
      } catch (e) {
        return fail(e);
      }
      if (done.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected export completion.");
      return {
        ...this.rows(session, done.rows),
        operation: done.operation ?? operation,
        ...(executedOn ? { executedOn } : {}),
        ...(profile ? { profile } : {}),
      };
    });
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
    deadlineMs?: number,
    rewriteWait?: (ms: number) => void,
    preview?: (target: InsertTarget) => Promise<void>,
  ): Promise<T> {
    return this.withOperation(operation, async () => {
      const started = this.clock();
      const admit = (pin: InsertPin | null) => {
        if (actor) checkActor(this.sessionInfo(session), actor);
        if (allowed !== undefined) this.checkScope(session, sql, allowed);
        const request = { session, operation, query_id: queryId, sql, pin, now: this.clock() };
        const reply = this.apply(uploadTarget === undefined
          ? { type: "admit_insert", ...request }
          : { type: "admit_upload", object_id: uploadTarget, ...request });
        if (!("error" in reply) && reply.kind === "rewrite_busy") {
          if (!this.sending.has(reply.owner.replaceAll("-", "")) || this.clock() >= reply.expires)
            throw edgeError("OPERATION_OUTCOME_UNKNOWN", "A pending commit on this table requires reconciliation.");
          if (pin) throw new CoreFailure(reply.error_info);
        }
        return reply;
      };
      const probe = () => {
        const reply = admit(null);
        if ("error" in reply) throw new CoreFailure(reply.error);
        return reply;
      };
      // Retry only a read-only admission probe. No reservation, preparation
      // or catalog send has occurred. A replay of an existing ID returns
      // insert_state directly and always follows the durable ledger.
      let state = probe();
      const seconds = state.kind === "rewrite_busy" || rewriteWait
        ? this.sessionInfo(session).statement_queued_timeout_in_seconds : 0;
      const queueDeadline = seconds > 0 ? started + seconds * 1000 : undefined;
      for (let attempt = 0; state.kind === "rewrite_busy"; attempt++) {
        const busy = state;
        if (attempt >= 3) throw new CoreFailure(busy.error_info);
        // Only a live catalog send can be awaited. A crashed sender has no
        // local slot even if its persisted lease is still valid.
        await this.withOperation(busy.owner, async () => {}, deadlineMs,
          Math.min(queueDeadline ?? Infinity, busy.expires));
        state = probe();
        if ((state.kind === "inspect_insert" || state.kind === "rewrite_busy") &&
            (busy.table !== state.table || busy.namespace !== state.namespace))
          throw edgeError("CATALOG_VERSION_CHANGED", "Rewrite target changed while waiting.");
      }
      const proceed = async (state: ApplyReply) => {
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
      };
      // A rewrite must inspect the snapshot *after* its predecessor's proof.
      // Keep this local slot separate from per-ID recovery. Readers, unrelated
      // tables and existing operations do not wait here.
      if (!rewriteWait || state.kind !== "inspect_insert") return proceed(state);
      const target = state;
      const key = "rewrite:" + JSON.stringify([target.namespace, target.table]);
      // Only the first waiter can overlap its in-memory encoding with the
      // active writer. No speculative pin is admitted or persisted.
      const slot = key.replaceAll("-", "").toLowerCase();
      // Scheduling hint only. Identical numeric point predicates usually
      // replace the same file, making the preview wasted work. A false match
      // merely selects the ordinary serial path, never authorizes reuse.
      const predicate = /\bwhere\b[\s\S]*$/i.exec(sql)?.[0];
      const same = predicate && !predicate.includes("?") && predicate === this.activePredicates.get(slot);
      const pending = preview && !same && this.operations.has(slot) && !this.previews.has(slot);
      if (pending) this.previews.add(slot);
      const encoding = pending ? preview(target).then(() => null, (e: unknown) => ({ e }))
        .finally(() => this.previews.delete(slot)) : undefined;
      return this.withOperation(key, async () => {
        rewriteWait(Math.max(0, this.clock() - started));
        if (encoding) {
          const failed = await encoding;
          checkDeadline(deadlineMs);
          // A stale plan or transport error during optional inspection is not
          // evidence of a failed update. Cancellation and budgets still apply.
          if (failed?.e instanceof CoreFailure &&
              ["QUERY_CANCELLED", "STATEMENT_TIMEOUT", "QUEUE_TIMEOUT"].includes(failed.e.code))
            throw failed.e;
        }
        const current = probe();
        if (current.kind === "rewrite_busy") throw new CoreFailure(current.error_info);
        if (current.kind === "inspect_insert" &&
            (current.table !== target.table || current.namespace !== target.namespace ||
             current.warehouse !== target.warehouse || current.request !== target.request))
          throw edgeError("CATALOG_VERSION_CHANGED", "Rewrite target changed while waiting.");
        if (predicate) this.activePredicates.set(slot, predicate);
        try {
          return await proceed(current);
        } finally {
          this.activePredicates.delete(slot);
        }
      }, deadlineMs, queueDeadline);
    }, deadlineMs);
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
    deadlineMs?: number,
    sequenceRewrite?: "update" | "delete",
  ): Promise<WriteOutcome> {
    const physical = this.physical;
    if (!physical.insertStep || !physical.reconcileData)
      throw edgeError("INTERNAL_ERROR", "Missing durable INSERT transport.");
    const engine = physical.insertStep.bind(physical);
    const reconcile = physical.reconcileData.bind(physical);
    let queuedMs = 0;
    let ranMs = 0;
    let profile: string | undefined;
    const execution = (): InsertExecution => {
      return { ...this.writeExecution(session, queryId, deadlineMs), queuedMs, ranMs };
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
        queuedMs += queueUsedMs;
        ranMs += runUsedMs;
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
          let prepared: { body: string | null; rows: string; profile?: string } | { body: string | null; status: string; profile?: string };
          try {
            const batch = work.pin.input?.copy;
            const copy = batch && (await stage(batch)).read;
            if (batch && !copy) throw edgeError("INTERNAL_ERROR", "Missing COPY sources.");
            prepared = JSON.parse(
              await engine(work.warehouse, { stage: "prepare", operation, request: work.request, pin: this.withSequences(work.pin, work.sequences), ...(copy && { copy }) }, execution()),
            );
            if (typeof prepared.profile === "string") {
              profile = prepared.profile;
            }
            // Persist before the prepared child is recorded and before any catalog send.
            if (session.startsWith("task:") && typeof prepared.profile === "string") {
              apply({ stage: "task_profile", profile: prepared.profile });
            } else if (session.startsWith("pipe:")) {
              const saved = typeof prepared.profile === "string" && prepared.profile !== ""
                ? prepared.profile
                : JSON.stringify({ route: "warehouse" });
              profile = saved;
              apply({ stage: "pipe_profile", profile: saved });
            }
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
          if (saved.state === "COMMITTED" || saved.state === "FAILED") return writeOutcome(saved, profile);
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
        const key = operation.replaceAll("-", "").toLowerCase();
        if (dispatch.send) this.sending.add(key);
        try {
          proof = dispatch.send
            ? await engine(dispatch.warehouse, { stage: "send", ...dispatch.intent })
            : await reconcile(dispatch.warehouse, dispatch.intent);
        } catch {
          proof = '{"kind":"unknown"}';
        } finally {
          if (dispatch.send) this.sending.delete(key);
        }
        if (dispatch.send) checkpoint?.("sent");
        const result = apply({ stage: "proof", proof });
        if (result.kind !== "insert_result") throw edgeError("INTERNAL_ERROR", "Missing INSERT outcome.");
        return writeOutcome(result, profile);
      },
      () => checkpoint?.("admitted"),
      allowed,
      actor,
      uploadTarget,
      queryId,
      deadlineMs,
      sequenceRewrite ? (ms) => { queuedMs = Math.max(queuedMs, ms); } : undefined,
      sequenceRewrite === "update" ? async ({ warehouse, namespace, table, request }) => {
        if (!request) return;
        const reply = await engine(warehouse, { stage: "inspect", operation, namespace, table, request, preview: true }, execution());
        const { queueUsedMs = 0, runUsedMs = 0 } = JSON.parse(reply);
        // The warehouse and predecessor waits overlap.
        queuedMs = Math.max(queuedMs, queueUsedMs);
        ranMs += runUsedMs;
      } : undefined,
    );
  }

  private async withOperation<T>(operationId: string, work: () => Promise<T>, deadlineMs?: number, queueDeadline?: number): Promise<T> {
    const key = operationId.replaceAll("-", "").toLowerCase();
    const previous = this.operations.get(key);
    let release!: () => void;
    const done = new Promise<void>((resolve) => { release = resolve; });
    // A timed-out waiter must never let the next writer pass its predecessor.
    const current = previous ? previous.then(() => done) : done;
    this.operations.set(key, current);
    const timeout = () => edgeError("QUEUE_TIMEOUT", "Timed out waiting for a previous rewrite.");
    try {
      if (previous && queueDeadline !== undefined) {
        let cancel!: () => void;
        const expiry = new Promise<never>((_, reject) => {
          cancel = scheduleDeadline(queueDeadline, this.clock, () => reject(timeout()));
        });
        try { await Promise.race([previous, expiry]); } finally { cancel(); }
      } else if (previous) await previous;
      checkDeadline(deadlineMs);
      if (queueDeadline !== undefined && this.clock() >= queueDeadline) throw timeout();
      return await work();
    } finally {
      release();
      void current.then(() => {
        if (this.operations.get(key) === current) this.operations.delete(key);
      });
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
        for (const id of reply.monitor_abort ?? []) {
          this.abortActiveAi(id, "monitor");
          try {
            await this.instances?.abort(id, "monitor");
          } catch (e) {
            console.warn(JSON.stringify({ event: "resource_monitor_abort_failed", warehouse: id, error: String(e) }));
          }
        }
        await this.reconcile(reply.reconcile ?? [], reply.resume === true);
        // 中断できなければ文をエラーにする（中断したと答えない）。
        for (const id of reply.abort ?? []) {
          this.abortActiveAi(id, "abort");
          await this.instances?.abort(id);
        }
        const r = this.rows(session, reply.rows);
        if (reply.task_runs && reply.task_runs.length > 0) {
          await this.runPendingTasks(reply.task_runs);
        }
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
      case "reconcile_wap": {
        const proof = await this.wapEngine<{ proof?: unknown }>(reply.warehouse, {
          stage: "reconcile_wap",
          operation: reply.operation,
          kind: reply.wap_kind,
          namespace: reply.namespace,
          table: reply.table,
          table_uuid: reply.table_uuid,
          branch: reply.branch,
          base_snapshot: reply.base_snapshot,
          ...(reply.candidate_snapshot === null ? {} : { candidate_snapshot: reply.candidate_snapshot }),
        }, this.writeExecution(session));
        const recorded = this.apply({
          type: "wap_proof",
          session,
          operation: reply.operation,
          epoch: reply.epoch,
          actor: reply.actor,
          proof: this.wapProofText(proof),
          now: this.clock(),
        });
        if ("error" in recorded) throw new CoreFailure(recorded.error);
        if (recorded.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected WAP recovery reply.");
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
    let proof: CreateProof | undefined;
    let warehouse = "";
    let failure: unknown;
    try {
      // Containerを起こす前に、セッションのウェアハウスを使えるか確かめる（ウェアハウスの文と同じ判定）。
      ({ warehouse } = this.state().call({ op: "usable_warehouse", session }));
      const result = await this.physical.create(warehouse, pending);
      if (typeof result === "number") schemaId = result;
      else if (result !== undefined) {
        schemaId = result.schema_id;
        proof = result;
      }
      created = true;
    } catch (e) {
      failure = e;
    }
    if (!created) {
      // 作れなかった。公開しない（作りかけのIceberg側のテーブルは回収の手順に任せる。仕様書 §7.4）。
      this.apply({ type: "abandon_table", session, operation: pending.operation, now: this.clock() });
      throw failure;
    }
    // 旧い CREATE TABLE 経路でも、結果キャッシュが使えるよう物理テーブルUUIDを記録する。
    if (proof === undefined && this.physical.findCreated) {
      try {
        proof = await this.inspectCreate(warehouse, pending) ?? undefined;
      } catch {
        // 物理テーブルは作れている。版が分からなければキャッシュだけを無効のままにする。
      }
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
    if (proof !== undefined) {
      try {
        this.apply({
          type: "register_table_data",
          table: pending.table,
          table_uuid: proof.table_uuid,
        });
      } catch {
        // 作成自体は成功している。記録できなければキャッシュを使わないだけにする。
      }
    }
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
