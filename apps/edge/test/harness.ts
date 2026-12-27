// 計画07の契約テストの道具。本物のcore.wasmで、Account DO（AccountService）とウェアハウスのDO（WarehouseGate）を
// プロセスの中に組み立てる。Containerは偽物（FakeEngine）で、届いた文を記録する。
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tableFromArrays, tableToIPC } from "apache-arrow";
import { getMigrations } from "better-auth/db/migration";
import { deviceDB } from "../src/node/device-db";
import { BASE_URL } from "./base-url";
import { AccountService, MemoryLog, type PhysicalTables } from "../src/account/service";
import { MemoryPatStore } from "../src/account/pat-store";
import type { AuditEvent } from "../src/audit";
import { type AccountApi, createApp } from "../src/app";
import { type Auth, type ExternalId, authIssuer, createAuth, mcpResource } from "../src/auth/auth";
import type {
  InstanceGrant,
  Limits,
  PendingColumns,
  PendingTable,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
  WarehouseRequest,
} from "../src/core/types";
import { CoreWasm, edgeError } from "../src/core/wasm";
import { type EnginePort, type GateOptions, InstanceLimit, timeoutTimer, WarehouseGate } from "../src/warehouse/gate";
import { type PoolState, WarmPool } from "../src/warehouse/pool";
import { ARROW_STREAM, capture, errorResponse, gateResponse } from "../src/wire";

export function loadCore(): WebAssembly.Module {
  const path = new URL("../wasm/core.wasm", import.meta.url);
  let bytes: Uint8Array<ArrayBuffer>;
  try {
    bytes = new Uint8Array(readFileSync(path));
  } catch {
    throw new Error("apps/edge/wasm/core.wasm がありません。apps/edge/scripts/build-core.sh を先に実行してください");
  }
  return new WebAssembly.Module(bytes);
}

export const coreModule = loadCore();

/** テストの公開のURL（ループバックなのでHTTPでよい）。live.test.ts・production.test.ts では SHIROKUMA_EDGE_URL。 */
export { BASE_URL };
export const AUTH_SECRET = "test-secret-test-secret-test-secret-0123";

export function newAuth(database: DatabaseSync, options: { accessTokenExpiresIn?: number } = {}): Auth {
  return createAuth({
    database,
    baseURL: BASE_URL,
    secret: AUTH_SECRET,
    allowSignUp: true,
    ...options,
  });
}

/** Better Authの表を作るSQL（apps/edge/migrations/0001_better_auth.sql と同じであること。auth-schema.test.ts）。 */
export const AUTH_SCHEMA_SQL = await (async () => {
  const db = new DatabaseSync(":memory:");
  const { compileMigrations } = await getMigrations(newAuth(db).options);
  return compileMigrations();
})();

/** 解決を外から決められるPromise。 */
export function deferred<T = void>(): { promise: Promise<T>; resolve(v: T): void; reject(e: unknown): void } {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((a, b) => {
    resolve = a;
    reject = b;
  });
  return { promise, resolve, reject };
}

function engineError(code: string, status: number): Response {
  return Response.json({ code, sqlstate: "57014", message: code, query_id: null }, { status });
}

export class FakeEngine implements EnginePort {
  readonly received: WarehouseRequest[] = [];
  /** 文を送ったインスタンスのサイズ（received と同じ順）。 */
  readonly receivedSizes: string[] = [];
  /** Containerを起こした回数（動いている間の ensureRunning は数えない）。 */
  starts = 0;
  /** 起こしたサイズ（順に）。 */
  readonly startedSizes: string[] = [];
  /** 止めた回数（止まっている間の stop は数えない）。 */
  stops = 0;
  /** 止めたサイズ（順に）。 */
  readonly stoppedSizes: string[] = [];
  /** 設定すると、起動に失敗する。 */
  failStart: Error | undefined;
  /** 設定すると、停止に失敗する（止まらない）。 */
  failStop: Error | undefined;
  /** この回数だけ、停止に失敗する。 */
  failStops = 0;
  /** ensureRunning が呼ばれた回数。 */
  ensures = 0;
  /** 動いているサイズ。 */
  readonly runningSizes = new Set<string>();
  /** 同時に動かせるインスタンスの数（Budget DO の上限）。超える起動は InstanceLimit。 */
  maxInstances = Number.POSITIVE_INFINITY;
  /** 起動を許さないサイズ（費用の上限で許されないインスタンス種別）。 */
  readonly unavailable = new Set<string>();
  /** 設定すると、起動の完了を待たせる。 */
  startHold: Promise<void> | undefined;
  /** 設定すると、実行の完了を待たせる。 */
  execHold: Promise<void> | undefined;
  /** 設定すると、応答の本文の残りを、これが解決するまで送らない（本文が後から流れてくる応答）。 */
  bodyHold: Promise<void> | undefined;
  /** 設定すると、動いているサイズの確認（ensureRunning）を待たせる。 */
  checkHold: Promise<void> | undefined;
  /** 0より大きければ、文の応答にコミットが書いたバイト数（`x-shirokuma-added-bytes`）を付ける。 */
  addedBytes = 0;
  /** 待機プールから引き取ったスロット（順に）。 */
  readonly adopted: string[] = [];

  constructor(
    /** 待機プールの動いているスロット（Harness の poolSlots）。 */
    private readonly poolSlots?: Set<string>,
  ) {}

  async isRunning(size: string): Promise<boolean> {
    return this.runningSizes.has(size);
  }

  /** 待機プールのスロットの実体を、このサイズの実体にする（止まっていれば何もしない）。 */
  async adopt(size: string, slot: string): Promise<void> {
    if (this.poolSlots?.delete(slot) !== true) return;
    this.adopted.push(slot);
    this.runningSizes.add(size);
  }

  /** いずれかのサイズのインスタンスが動いている。false を入れると、すべて止まったことにする。 */
  get running(): boolean {
    return this.runningSizes.size > 0;
  }
  set running(v: boolean) {
    if (!v) this.runningSizes.clear();
  }

  async ensureRunning(size = "XSMALL"): Promise<void> {
    this.ensures++;
    if (this.failStart !== undefined) throw this.failStart;
    if (this.runningSizes.has(size)) {
      await this.checkHold;
      return;
    }
    {
      if (this.runningSizes.size >= this.maxInstances) throw new InstanceLimit("concurrency_limit");
      this.starts++;
      this.startedSizes.push(size);
    }
    await this.startHold;
    // 費用の上限の判断は起動の要求の後で分かる（Budget DO の応答）。
    if (this.unavailable.has(size)) throw edgeError("WAREHOUSE_SIZE_NOT_AVAILABLE", `Warehouse size ${size} is not available.`);
    this.runningSizes.add(size);
  }

  async stop(size = "XSMALL"): Promise<void> {
    if (this.failStop !== undefined) throw this.failStop;
    if (this.failStops > 0) {
      this.failStops--;
      throw new Error("stop failed");
    }
    if (this.runningSizes.delete(size)) {
      this.stops++;
      this.stoppedSizes.push(size);
    }
  }

  /** 中断を頼まれた問い合わせID。 */
  readonly cancelled: string[] = [];
  private readonly cancelReasons = new Map<string, "abort" | "monitor">();
  private readonly inFlight = new Map<string, () => void>();

  private cancelledResponse(queryId: string): Response {
    const monitor = this.cancelReasons.get(queryId) === "monitor";
    return Response.json(
      {
        code: "QUERY_CANCELLED",
        sqlstate: "57014",
        message: monitor
          ? "The statement was cancelled (resource monitor SUSPEND_IMMEDIATE)."
          : "The statement was cancelled (ALTER WAREHOUSE ... ABORT ALL QUERIES).",
        query_id: queryId,
      },
      { status: 499 },
    );
  }

  execute(size: string, request: WarehouseRequest): Promise<Response> {
    const this_ = this;
    // 止まっているインスタンスには届かない（ContainerのDOは409を返す）。
    if (!this.runningSizes.has(size)) return Promise.resolve(engineError("NOT_RUNNING", 409));
    this.received.push(structuredClone(request));
    this.receivedSizes.push(size);
    const id = request.query_id;
    // エンジンと同じく、中断の要求か時間の上限（timeout_ms）で QUERY_CANCELLED・STATEMENT_TIMEOUT を返す。
    const stopped = new Promise<Response>((resolve) => {
      if (id !== undefined && this.cancelled.includes(id)) resolve(this.cancelledResponse(id));
      if (id !== undefined) this.inFlight.set(id, () => resolve(this.cancelledResponse(id)));
      const ms = request.timeout_ms ?? 0;
      if (ms > 0) setTimeout(() => resolve(engineError("STATEMENT_TIMEOUT", 504)), ms);
    });
    const bodyHold = this.bodyHold;
    const headers: Record<string, string> = { "content-type": ARROW_STREAM, "x-shirokuma-internal-mapping-pins": "[]" };
    if (this.addedBytes > 0) headers["x-shirokuma-added-bytes"] = String(this.addedBytes);
    const done = (this.execHold ?? Promise.resolve()).then(() => {
      const bytes = new Uint8Array(tableToIPC(tableFromArrays({ X: Int32Array.from([1, 2]) }), "stream"));
      if (bodyHold === undefined) return new Response(bytes, { headers });
      const half = Math.floor(bytes.length / 2);
      const stream = new ReadableStream<Uint8Array>({
        async start(controller) {
          controller.enqueue(bytes.slice(0, half));
          await bodyHold;
          // 止まったインスタンスからは、本文の残りが届かない。
          if (!this_.runningSizes.has(size)) {
            controller.error(new Error("terminated"));
            return;
          }
          controller.enqueue(bytes.slice(half));
          controller.close();
        },
      });
      return new Response(stream, { headers });
    });
    return Promise.race([done, stopped]).finally(() => {
      if (id !== undefined) this.inFlight.delete(id);
    });
  }

  async checkMappingPins(): Promise<boolean> {
    throw new Error("mapping version verification requires the engine");
  }

  async cancel(_size: string, queryId: string, reason?: "abort" | "monitor"): Promise<void> {
    this.cancelled.push(queryId);
    this.cancelReasons.set(queryId, reason === "monitor" ? "monitor" : "abort");
    this.inFlight.get(queryId)?.();
  }
}

/** ウェアハウスのDOから見たAccount DO。止めたり、応答の前に割り込ませたりできる。 */
export class AccountLink {
  down = false;
  hang = false;
  /** 各応答の直前に呼ぶ（取得中に版が進む状況を作る）。 */
  beforeReply: ((page: number) => void) | undefined;
  pages = 0;
  /** 設定すると、応答をこのPromiseの解決まで待たせる。 */
  hold: Promise<void> | undefined;
  constructor(private readonly account: () => AccountService) {}

  async sync(after: number, limit: number): Promise<SyncPage> {
    await Promise.resolve();
    await this.hold;
    if (this.down) throw new Error("connection refused");
    if (this.hang) return new Promise<SyncPage>(() => {});
    this.beforeReply?.(this.pages);
    this.pages++;
    return this.account().sync(after, limit);
  }

  /** 真なら、ウェアハウスの状態の問い合わせに答えない。 */
  warehouseHang = false;
  /** この回数だけ、ウェアハウスの状態の問い合わせに失敗する。 */
  warehouseFailures = 0;

  /** ウェアハウスの状態の問い合わせの回数（失敗したものを含む）。 */
  warehouseCalls = 0;

  async warehouse(name: string): Promise<WarehouseInfo | null> {
    this.warehouseCalls++;
    await Promise.resolve();
    if (this.warehouseHang) return new Promise<WarehouseInfo | null>(() => {});
    if (this.warehouseFailures > 0) {
      this.warehouseFailures--;
      throw new Error("connection reset");
    }
    if (this.down) throw new Error("connection refused");
    return this.account().warehouse(name);
  }

  /** 設定すると、この名前で始まる出来事の知らせだけを断る。 */
  failEvent: string | undefined;

  async warehouseEvent(id: string, event: WarehouseReport, gate: string): Promise<WarehouseInfo> {
    if (this.failEvent !== undefined && event.startsWith(this.failEvent)) throw new Error("connection refused");
    await Promise.resolve();
    if (this.down) throw new Error("connection refused");
    return this.account().warehouseEvent(id, event, gate);
  }

  /** 費用の上限の知らせ（起動・停止・確かめ直し・保存量）の記録。 */
  readonly usageCalls: string[] = [];
  /** 真なら、停止の知らせに失敗する。 */
  failInstanceStop = false;
  /** 真なら、起動の許可を記録した後で答えない（答えが届かない）。 */
  startReplyLost = false;
  /** 真なら、費用の上限の知らせ（起動・停止・保存量）に答えない。 */
  usageHang = false;

  async instanceStart(instance: string, size: string, replaces?: string): Promise<InstanceGrant> {
    await Promise.resolve();
    if (this.down) throw new Error("connection refused");
    if (this.usageHang) return new Promise<InstanceGrant>(() => {});
    this.usageCalls.push(replaces === undefined ? `start ${instance}` : `start ${instance} replaces ${replaces}`);
    const grant = this.account().instanceStart(instance, size, replaces);
    // 記録した後で答えを落とす（応答が届かない）。
    if (this.startReplyLost) return new Promise<InstanceGrant>(() => {});
    return grant;
  }

  async instanceStop(instance: string): Promise<void> {
    await Promise.resolve();
    if (this.down || this.failInstanceStop) throw new Error("connection refused");
    if (this.usageHang) return new Promise<void>(() => {});
    this.usageCalls.push(`stop ${instance}`);
    this.account().instanceStop(instance);
  }

  async gateInstanceStop(gate: string, size: string): Promise<void> {
    await Promise.resolve();
    if (this.down || this.failInstanceStop) throw new Error("connection refused");
    if (this.usageHang) return new Promise<void>(() => {});
    this.usageCalls.push(`stop gate ${gate} ${size}`);
    this.account().gateInstanceStop(gate, size);
  }

  async instanceRenew(): Promise<InstanceGrant> {
    await Promise.resolve();
    if (this.down) throw new Error("connection refused");
    this.usageCalls.push("renew");
    return this.account().instanceRenew();
  }

  /** 設定すると、保存量の知らせを、これが解決するまで待たせる（知らせが重なる状況を作る）。 */
  storageHold: Promise<void> | undefined;

  async storageAdded(bytes: number): Promise<void> {
    await Promise.resolve();
    await this.storageHold;
    if (this.down) throw new Error("connection refused");
    if (this.usageHang) return new Promise<void>(() => {});
    this.usageCalls.push(`storage ${bytes}`);
    this.account().storageAdded(bytes);
  }
}

export interface HarnessOptions {
  stage?: import("../src/account/stage").StageEnv;
  beginAudit?: AccountApi["beginAudit"];
  audit?: AccountApi["audit"];
  /** Account の監査コールバックを直接差し替える（同期保存の失敗・成功を試験する）。 */
  auditPipe?: (event: AuditEvent) => void;
  insert?: Pick<PhysicalTables, "insertStep" | "reconcileData">;
  gate?: Partial<GateOptions>;
  /** Account DO から門に実体を合わせさせる（計画1A-03。既定は偽: 文の到着でだけ合わせる）。 */
  reconcile?: boolean;
  /** 最初の管理者をセットアップ用の資格情報で作る（既定は偽: 開発用の ADMIN がいる）。 */
  setupCredential?: boolean;
  setupToken?: string;
  accessTokenExpiresIn?: number;
  /** デプロイ時に設定した最初の管理者の外部ID（与えると、セットアップ用の資格情報より優先）。 */
  firstAdmin?: ExternalId;
  /** 費用の上限（仕様書 §6.4）。 */
  limits?: Limits;
  /** Account の時計（ミリ秒。1日の実行時間のテスト）。既定は Date.now。 */
  clock?: () => number;
  /** 待機プールの実体の数（仕様書 §6.3）。与えると門が待機プールを使う。判断はテストが tick で進める。 */
  warmPool?: number;
  /** Resource Monitor のタイマーを実時間で動かす（既定は真。仮想時刻の試験では偽にする）。 */
  resourceTimer?: boolean;
  /** AI の配備設定と台帳（アシスタントの試験用）。 */
  ai?: import("../src/ai/governance").AiAccountConfig;
  /** PAT の凍結状態（3B-03 の保守停止の試験用）。 */
  maintenanceFrozen?: boolean | (() => boolean);
  /** 開発用セッションを許すか（既定は真。既存の試験を変えない）。 */
  allowDevSessions?: boolean;
  /** 隔離観測用APIの設定。 */
  observation?: import("../src/observation").ObservationConfig;
  /** 隔離観測用の配置の偽物。 */
  placement?: (warehouseId?: string) => Promise<unknown>;
}

export class Harness {
  readonly log = new MemoryLog();
  readonly patStore = new MemoryPatStore();
  account: AccountService;
  readonly engines = new Map<string, FakeEngine>();
  readonly links = new Map<string, AccountLink>();
  readonly gates = new Map<string, WarehouseGate>();
  readonly created: PendingTable[] = [];
  /** Icebergにコミットした列の変更（偽のエンジン）。 */
  readonly altered: PendingColumns[] = [];
  /** Iceberg側のテーブルを作ったウェアハウス。 */
  readonly createdOn: string[] = [];
  /** エッジから見たAccount DOの読むだけの問い合わせ（sessionInfo）の異常。 */
  accountFault: "down" | "hang" | undefined;
  /** ウェアハウスのDOに届いた文の数（制御プレーンの文で0のままか）。 */
  warehouseCalls = 0;
  /** Resource Monitor の配送の試験用: 呼び出し回数と失敗注入。 */
  reconcileCalls = 0;
  reconcileFailures = 0;
  abortFailures = 0;
  readonly abortCalls: { warehouse: string; reason?: "abort" | "monitor" | undefined }[] = [];
  /** 待機プール（options.warmPool を与えたとき）。 */
  readonly pool: WarmPool | undefined;
  /** 待機プールの、動いているスロット。 */
  readonly poolSlots = new Set<string>();
  /** 待機プールが起動したスロット（順に）。 */
  readonly poolStarted: string[] = [];
  /** 待機プールの次の判断の時刻（null は予定なし）。 */
  poolAlarm: number | null = null;
  /** Resource Monitor の期限タイマー（resourceTimer: false のときは undefined）。 */
  private readonly resourceTimer: ReturnType<typeof timeoutTimer> | undefined;
  readonly app;
  readonly db = new DatabaseSync(":memory:");
  readonly auth: Auth;

  constructor(private readonly options: HarnessOptions = {}) {
    this.db.exec(AUTH_SCHEMA_SQL);
    this.auth = newAuth(this.db, options.accessTokenExpiresIn === undefined ? {} : { accessTokenExpiresIn: options.accessTokenExpiresIn });
    const clock = () => (options.clock ?? Date.now)();
    this.resourceTimer = options.resourceTimer === false
      ? undefined
      : timeoutTimer(() => {
          void this.account.resourceTick().catch((e: unknown) => console.warn(JSON.stringify({ event: "resource_monitor_tick_failed", error: String(e) })));
        }, clock);
    this.account = this.newAccount();
    if (options.warmPool !== undefined) {
      let state: PoolState | undefined;
      this.pool = new WarmPool(
        options.warmPool,
        {
          instanceStart: async (instance, size) => this.account.instanceStart(instance, size),
          instanceStop: async (instance) => this.account.instanceStop(instance),
          instanceRenew: async () => this.account.instanceRenew(),
        },
        {
          start: async (slot) => {
            this.poolStarted.push(slot);
            this.poolSlots.add(slot);
          },
          stop: async (slot) => {
            this.poolSlots.delete(slot);
          },
          alive: async (slot) => this.poolSlots.has(slot),
        },
        {
          load: async () => state,
          save: async (s) => {
            state = structuredClone(s);
          },
        },
        {
          set: (at) => {
            this.poolAlarm = at;
          },
          clear: () => {
            this.poolAlarm = null;
          },
        },
        () => (options.clock ?? Date.now)(),
      );
    }
    const device = deviceDB(this.db, new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname);
    this.app = createApp(() => ({
      deviceDB: device,
      core: new CoreWasm(coreModule),
      account: {
        ...(options.beginAudit ? { beginAudit: options.beginAudit } : {}),
        ...(options.audit ? { audit: options.audit } : {}),
        openSession: (s, u) => capture(() => this.account.openSession(s, u)),
        devCreateUser: (s, u) =>
          capture(() => {
            this.account.devCreateUser(s, u);
            return null;
          }),
        queryTargets: (s, actor, cancel) => capture(() => this.account.queryTargets(s, actor, cancel)),
        ownsSession: (s, id, user) => capture(() => this.account.ownsSession(s, id, user)),
        patCreate: (s, request) => capture(() => this.account.patCreate(s, request)),
        patAccess: (hash) => capture(() => this.account.patAccess(hash)),
        patRevoke: (s, id) => capture(() => this.account.patRevoke(s, id)),
        workbenchSession: (s) => capture(() => this.account.workbenchSession(s)),
        assistantStatus: (s) => capture(() => this.account.assistantStatus(s)),
        invokeAssistant: (s, request) => capture(() => this.account.invokeAssistant(s, request)),
        sessionInfo: (s) => {
          if (this.accountFault === "down") return Promise.reject(new Error("connection refused"));
          if (this.accountFault === "hang") return new Promise(() => {});
          return capture(() => this.account.sessionInfo(s));
        },
        sessionIdentity: (s) => {
          if (this.accountFault === "down") return Promise.reject(new Error("connection refused"));
          if (this.accountFault === "hang") return new Promise(() => {});
          return capture(() => this.account.sessionIdentity(s));
        },
        upload: (s, request) => capture(() => this.account.upload(s, request)),
        execute: (s, q, allowed, op, actor, queryId, _version, _caller, deadlineMs) =>
          capture(() => this.account.execute(s, q, allowed, op, actor, queryId, undefined, undefined, deadlineMs)),
        login: (s, subject, name) => capture(() => this.account.login(s, subject, name)),
        completeSetup: (name, id, credential) => capture(() => this.account.completeSetup(name, id, credential)),
        ping: async () => ({ ok: null }),
      },
      activeQueries: (warehouse, user, operate, cancel) => this.gate(warehouse).activeQueries(user, operate, cancel),
      warehouse: async (name, session, sql, options) => {
        this.warehouseCalls++;
        try {
          const probe = options?.probe;
          if (probe !== undefined) return Response.json({ version: await this.gate(name).probe(session, sql, probe === "with") });
          return gateResponse(await this.gate(name).submit(session, sql, options?.redirected === true, options?.allowed, options?.actor, undefined, options?.pageRows, options?.deadlineMs));
        } catch (e) {
          return errorResponse(e);
        }
      },
      allowDevSessions: options.allowDevSessions ?? true,
      accountLookupTimeoutMs: 100,
      auth: this.auth,
      resource: mcpResource(BASE_URL),
      ...(options.setupToken === undefined ? {} : { setupToken: options.setupToken }),
      ...(options.observation === undefined ? {} : { observation: options.observation }),
      ...(options.placement === undefined ? {} : { placement: options.placement }),
    }));
  }

  private newAccount(): AccountService {
    return new AccountService(
      coreModule,
      this.log,
      {
        ...this.options.insert,
        findCreated: async (_warehouse, pending) => this.created.some(table =>
          table.operation === pending.operation && table.physical === pending.physical && table.namespace === pending.namespace)
          ? { table_uuid: pending.operation, schema_id: 0 } : null,
        create: async (warehouse, pending) => {
          this.createdOn.push(warehouse);
          this.created.push(pending);
          return 0;
        },
        // 偽のエンジン: schema IDを1つ進め、追加した列には大きなfield IDを付ける。
        alterColumns: async (_warehouse, pending) => {
          const field = 1001 + this.altered.length;
          if (pending.mode !== "prepare") this.altered.push(pending);
          return {
            table_uuid: pending.physical,
            schema_id: (pending.expected_schema_id ?? 0) + 1,
            added_field_id: pending.change.kind === "add" ? field : null,
            base_schema_id: pending.expected_schema_id ?? 0,
          };
        },
      },
      {
        account: "ACME",
        ...(this.options.stage && {stage:this.options.stage}),
        adminUser: "ADMIN",
        issuer: authIssuer(BASE_URL),
        setupCredential: this.options.setupCredential ?? false,
        ...(this.options.firstAdmin === undefined ? {} : { firstAdmin: this.options.firstAdmin }),
        ...(this.options.limits === undefined ? {} : { limits: this.options.limits }),
        ...(this.options.ai === undefined ? {} : { ai: this.options.ai }),
        ...(this.options.maintenanceFrozen === undefined ? {} : { maintenanceFrozen: this.options.maintenanceFrozen }),
        pats: this.patStore,
      },
      () => (this.options.clock ?? Date.now)(),
      this.options.reconcile === true
        ? {
            reconcile: async (id) => {
              this.reconcileCalls++;
              if (this.reconcileFailures > 0) {
                this.reconcileFailures--;
                throw new Error("reconcile failed");
              }
              await this.gate(id).reconcile();
            },
            abort: async (id, reason) => {
              this.abortCalls.push(reason === undefined ? { warehouse: id } : { warehouse: id, reason });
              if (this.abortFailures > 0) {
                this.abortFailures--;
                throw new Error("abort failed");
              }
              await this.gate(id).abortAll(undefined, reason);
            },
          }
        : undefined,
      this.resourceTimer,
      this.options.auditPipe ?? ((event) => {
        const audit = this.options.audit;
        if (!audit) return;
        try {
          void Promise.resolve(audit([event])).catch(() => {});
        } catch {
          /* test sink */
        }
      }),
    );
  }

  /** 最初の管理者の外部IDを設定する（記録が空のうち。利用者を登録して、そのIDが分かってから）。 */
  configureFirstAdmin(id: ExternalId): void {
    if (this.log.head() !== 0) throw new Error("the account is already bootstrapped");
    this.options.firstAdmin = id;
    this.restartAccount();
  }

  /** デプロイの所有者がセットアップ用の資格情報を変えた（wrangler secret put SETUP_TOKEN）。 */
  rotateSetupToken(token: string): void {
    this.options.setupToken = token;
  }

  /** Account DOの再起動（メモリの状態を捨てて、記録から作り直す）。 */
  restartAccount(): void {
    this.account = this.newAccount();
    this.account.refreshResourceTimer();
  }

  /**
   * 門・実体・Account DO への窓口はウェアハウスのオブジェクトIDで引く（計画1A-03のステップ5）。テストは今の名前でも
   * 引ける（その名前の今のウェアハウスのID）。
   */
  id(warehouse: string): string {
    if (/^[0-9a-f]{32}$/.test(warehouse)) return warehouse;
    const id = this.account.warehouseId(warehouse);
    if (id === null) throw new Error(`no warehouse named ${warehouse}`);
    return id;
  }

  /** まだないウェアハウスの名前で用意した実体（作られたら、そのIDの実体にする）。 */
  private readonly planned = new Map<string, FakeEngine>();

  engine(warehouse: string): FakeEngine {
    if (!/^[0-9a-f]{32}$/.test(warehouse) && this.account.warehouseId(warehouse) === null) {
      let e = this.planned.get(warehouse);
      if (e === undefined) {
        e = new FakeEngine(this.poolSlots);
        this.planned.set(warehouse, e);
      }
      return e;
    }
    const id = this.id(warehouse);
    let e = this.engines.get(id);
    if (e === undefined) {
      const name = this.account.warehouse(id)?.name;
      e = (name === undefined ? undefined : this.planned.get(name)) ?? new FakeEngine(this.poolSlots);
      if (name !== undefined) this.planned.delete(name);
      this.engines.set(id, e);
    }
    return e;
  }

  link(warehouse: string): AccountLink {
    const id = this.id(warehouse);
    let l = this.links.get(id);
    if (l === undefined) {
      l = new AccountLink(() => this.account);
      this.links.set(id, l);
    }
    return l;
  }

  gate(warehouse: string): WarehouseGate {
    const id = this.id(warehouse);
    let g = this.gates.get(id);
    if (g === undefined) {
      g = new WarehouseGate(coreModule, id, this.link(id), this.engine(id), {
        maxConcurrent: 4,
        pageSize: 500,
        syncTimeoutMs: 200,
        ...this.options.gate,
      }, undefined, Date.now, this.pool);
      this.gates.set(id, g);
    }
    return g;
  }

  /** DOの追い出し（門のメモリの状態を捨てる。次の h.gate で作り直す）。 */
  evict(warehouse: string): void {
    const id = this.id(warehouse);
    this.gates.get(id)?.dispose();
    this.gates.delete(id);
  }

  async open(user: string): Promise<string> {
    const res = await this.app.request("/v1/sessions", { method: "POST", body: JSON.stringify({ user }) });
    if (res.status !== 201) throw new Error(`open ${user}: ${res.status} ${await res.text()}`);
    return ((await res.json()) as { token: string }).token;
  }

  async createUser(admin: string, name: string): Promise<void> {
    const res = await this.app.request("/v1/dev/users", {
      method: "POST",
      headers: { authorization: `Bearer ${admin}` },
      body: JSON.stringify({ name, no_secondary_roles: true }),
    });
    if (res.status !== 201) throw new Error(`create user ${name}: ${res.status} ${await res.text()}`);
  }

  /** `warehouseId` は前の応答の `warehouse_id`（ウェアハウスのDOを引くオブジェクトID）。 */
  sql(token: string, sql: string, warehouseId?: string): Promise<Response> {
    return Promise.resolve(
      this.app.request("/v1/sql", {
        method: "POST",
        headers: { authorization: `Bearer ${token}` },
        body: JSON.stringify(warehouseId === undefined ? { sql } : { sql, warehouse_id: warehouseId }),
      }),
    );
  }

  /** 成功しなければ例外。 */
  async ok(token: string, sql: string): Promise<Response> {
    const res = await this.sql(token, sql);
    if (res.status !== 200) throw new Error(`${sql}: ${res.status} ${await res.text()}`);
    return res;
  }

  async all(token: string, script: string): Promise<void> {
    for (const s of script.split(";").map((x) => x.trim()).filter((x) => x !== "")) await this.ok(token, s);
  }
}

/** 管理者と、ANALYSTロールだけを持つ利用者ALICE。ALICEはウェアハウスWHで SALES.RAW.ORDERS を読める。 */
export async function standardSetup(h: Harness): Promise<{ admin: string; alice: string }> {
  const admin = await h.open("ADMIN");
  await h.all(
    admin,
    `USE ROLE ACCOUNTADMIN;
     CREATE WAREHOUSE wh;
     CREATE WAREHOUSE wh2;
     USE WAREHOUSE wh;
     CREATE DATABASE sales;
     CREATE SCHEMA raw;
     CREATE TABLE orders (id NUMBER, region VARCHAR, email VARCHAR);
     CREATE TABLE regions (region VARCHAR, role_name VARCHAR);
     CREATE ROLE analyst;
     GRANT USAGE ON WAREHOUSE wh TO ROLE analyst;
     GRANT USAGE ON WAREHOUSE wh2 TO ROLE analyst;
     GRANT USAGE ON DATABASE sales TO ROLE analyst;
     GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst;
     GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst`,
  );
  await h.createUser(admin, "ALICE");
  await h.ok(admin, "GRANT ROLE analyst TO USER alice");
  const alice = await h.open("ALICE");
  await h.all(alice, "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw");
  return { admin, alice };
}

export async function errorCode(res: Response): Promise<string> {
  return ((await res.json()) as { code: string }).code;
}
