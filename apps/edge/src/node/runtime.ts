import { timedResponse } from "../query/timing";
// ネイティブ版のエッジ（段階0の計画09）。Workers版と同じHonoのアプリ（app.ts）を、Nodeの1つのプロセスで動かす。
//
// | Workers版 | ネイティブ版（ここ） |
// |---|---|
// | Account DO（記録はDOのSQLite） | プロセスの中の AccountService（記録は `node:sqlite` のファイル） |
// | ウェアハウスのDO（WarehouseGate） | プロセスの中の WarehouseGate（ウェアハウスごとに1つ） |
// | Better Auth（D1） | Better Auth（`node:sqlite` のファイル。表は同じマイグレーション） |
// | ContainerのDO → エンジン | エンジンサーバー（crates/server）にHTTP。`engineCommand` を与えたら、ウェアハウスとサイズの組ごとにプロセスを起動・停止する（processes.ts） |
//
// 一貫性はWorkers版と同じ形で守る: 記録の適用と書き込みは同期的（`node:sqlite` は同期のAPIで、書き込みは
// 戻る前に確定する）で、JSの1つのスレッドの中で別の要求が割り込まない。1つのアカウントに1つのプロセスだけを
// 動かす（複数のプロセスで同じ記録のファイルを書かない。複数台にする方法は段階1）。
import { Readers } from "../account/gc";
import { startCollector } from "./gc";
import { startTaskScheduler } from "./task";
import { invalidateAfterRestore, migrateAccount } from "../account/schema";
import { CheckpointLog, isCheckpointEnabled } from "../account/checkpoint";
import { createSqlPatStore } from "../account/pat-store";
import { firstPage, readPage, type PageObjects } from "../query/store";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { transactions } from "./transactions";
import { DatabaseSync } from "node:sqlite";
import { AccountService, type FirstAdminMode, type LogStore, firstAdminConfig } from "../account/service";
import type { AiEnvSettings } from "../ai/governance";
import type { BoundQuery, InsertExecution, Limits, QueryResult } from "../core/types";
import { type AccountApi, createApp } from "../app";
import { type OidcConfig, authIssuer, createAuth, mcpResource } from "../auth/auth";
import type { Entry } from "../core/types";
import { CoreFailure, CoreWasm, edgeError } from "../core/wasm";
import { cloneProcess } from "./clone";
import { cloneHttp } from "../account/clone";
import { engineFailure, HttpEngine } from "../engine/http";
import { aiSourceProof } from "../ai/source-proof";
import { AuditStore } from "../account/audit-store";
import { DEFAULT_GATE_OPTIONS, type EnginePort, type GateOptions, WarehouseGate, timeoutTimer } from "../warehouse/gate";
import { DEFAULT_POOL_OPTIONS, POOL_SIZE, type PoolEngine, type PoolOptions, type PoolState, WarmPool, poolKey } from "../warehouse/pool";
import { deviceDB } from "./device-db";
import { EngineProcesses, engineEnvFrom } from "./processes";
import { capture, decodeGateSubmitSession, errorResponse, gateResponse } from "../wire";
import { isMaintenanceFrozen, maintenanceFrozenFailure, maintenanceFrozenResponseFor } from "../freeze";
import { observationConfigFromEnv, type ObservationConfig } from "../observation";

export interface NodeEdgeConfig {
  /** 記録と認証のSQLiteのファイルを置くディレクトリ（`:memory:` ならメモリ）。 */
  dataDir: string;
  /** core.wasm のパス。 */
  coreWasmPath: string;
  /** Better AuthのD1のマイグレーション（同じSQLをSQLiteに当てる）。 */
  authMigrationPath: string;
  /** エンジンサーバーのURL（すべてのウェアハウス・サイズで共有する、動き続けるエンジン）。 */
  engineUrl: string;
  auditEngineUrl?: string;
  auditNamespace?: string;
  /**
   * エンジンサーバーの実行ファイル。与えたら `engineUrl` を使わずに、ウェアハウスとサイズの組ごとにプロセスを起動・停止する
   * （サイズごとのCPUとメモリの上限。計画1A-03のステップ3）。
   */
  engineCommand?: string;
  gcCommand?: string;
  /** Task の tokio タイマー（shirokuma-server --task-worker）。GC の周期とは分ける。 */
  taskCommand?: string;
  /** エンジンのプロセスに渡す環境変数（カタログの接続など）。既定はこのプロセスの `SHIROKUMA_` の変数（processes.ts）。 */
  engineEnv?: NodeJS.ProcessEnv;
  publicUrl: string;
  secret: string;
  allowSignUp: boolean;
  /** 汎用のOIDCのIdP（auth.ts の oidcFromEnv）。 */
  oidc?: OidcConfig;
  allowDevSessions: boolean;
  /** "dev" なら ADMIN を最初から置く。既定はセットアップ用の資格情報。 */
  /** 最初の管理者（service.ts の firstAdminFromEnv）。 */
  firstAdmin: FirstAdminMode;
  setupToken?: string;
  stage?: import("../account/stage").StageEnv;
  accountName: string;
  adminUser: string;
  /** 費用の上限（仕様書 §6.4。service.ts の limitsFromEnv）。 */
  limits?: Limits;
  /** 開発用の Task の1分（ミリ秒）。 */
  taskMinuteMs?: number;
  /** AI の配備設定（初回利用時に読む）。省略時は process.env の AI_* を読む。 */
  aiEnv?: () => AiEnvSettings;
  gate?: Partial<GateOptions>;
  /** 待機プールの間隔（テスト用）。 */
  pool?: Partial<PoolOptions>;
  /** 持つ門（ウェアハウス）の数の上限。 */
  maxGates?: number;
  /** 保守停止（ACCOUNT_MAINTENANCE_FROZEN=1）を明示する。省略時は process.env の同名の値を見る。 */
  maintenanceFrozen?: boolean;
  /** 復元直後に旧セッションを失効させる ID（ACCOUNT_RESTORE_ID）。省略時は process.env の同名の値を見る。 */
  accountRestoreId?: string;
  /** accountRestoreId の別名（ACCOUNT_RESTORE_ID）。 */
  restoreId?: string;
  /** 隔離観測用APIの設定。省略時は process.env の OBSERVATION_* を見る。 */
  observation?: ObservationConfig;
}

const MAX_GATES = 64;

/** 記録の保存先（`node:sqlite`）。Account DOの SqlLog と同じ表。 */
export class SqliteLog extends CheckpointLog implements LogStore {
  constructor(db: DatabaseSync, options: { checkpoints?: boolean } = {}) {
    const checkpoints = options.checkpoints ?? isCheckpointEnabled(process.env);
    migrateAccount(statement => db.prepare(statement).all(), { checkpoints });
    super(
      (statement, ...args) => db.prepare(statement).all(...args) as Record<string, unknown>[],
      (work) => {
        db.exec("BEGIN IMMEDIATE");
        try {
          const result = work();
          db.exec("COMMIT");
          return result;
        } catch (error) {
          try {
            db.exec("ROLLBACK");
          } catch {
            // 元の失敗を返す。
          }
          throw error;
        }
      },
      { enabled: checkpoints },
    );
  }
}

function open(dataDir: string, name: string): DatabaseSync {
  if (dataDir === ":memory:") return new DatabaseSync(":memory:");
  mkdirSync(dataDir, { recursive: true });
  const db = new DatabaseSync(join(dataDir, name));
  // 書き込みは戻る前に確定させる（Workers版のoutput gateに当たる）。
  db.exec("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA busy_timeout = 5000;");
  return db;
}

/** Better Authの表がなければ、D1と同じマイグレーションを当てる。 */
function migrateAuth(db: DatabaseSync, migrationPath: string): void {
  const exists = db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'user'").get();
  if (exists === undefined) db.exec(readFileSync(migrationPath, "utf8"));
}

export function createNodeEdge(config: NodeEdgeConfig) {
  if (!existsSync(config.coreWasmPath)) {
    throw new Error(`${config.coreWasmPath} がありません。apps/edge/scripts/build-core.sh を先に実行してください`);
  }
  const frozen = () => config.maintenanceFrozen === true || isMaintenanceFrozen(process.env);
  const frozenAtStart = frozen();
  const coreModule = new WebAssembly.Module(new Uint8Array(readFileSync(config.coreWasmPath)));
  const resultsDb = open(config.dataDir, "query-results.sqlite");
  resultsDb.exec("CREATE TABLE IF NOT EXISTS pages (key TEXT PRIMARY KEY, bytes BLOB NOT NULL, expires INTEGER NOT NULL); CREATE INDEX IF NOT EXISTS page_expiry ON pages(expires)");
  const expirePages = () => {
    if (frozen()) return;
    resultsDb.prepare("DELETE FROM pages WHERE expires <= ?").run(Date.now());
  };
  expirePages();
  const pageTimer = frozenAtStart ? undefined : setInterval(expirePages, 60_000).unref();
  const pages: PageObjects = {
    put: async (key, bytes, expires) => { resultsDb.prepare("INSERT OR REPLACE INTO pages VALUES (?, ?, ?)").run(key, bytes, expires); },
    get: async (key) => {
      const row = resultsDb.prepare("SELECT bytes FROM pages WHERE key = ? AND expires > ?").get(key, Date.now());
      return row ? row.bytes as Uint8Array : null;
    },
  };
  const accountDb = open(config.dataDir, "account.sqlite");
  const log = new SqliteLog(accountDb, { checkpoints: isCheckpointEnabled(process.env) });
  const restoreId = config.accountRestoreId ?? config.restoreId ?? process.env.ACCOUNT_RESTORE_ID;
  if (restoreId !== undefined && !frozen()) {
    accountDb.exec("BEGIN IMMEDIATE");
    try {
      invalidateAfterRestore(
        (statement, ...args) => accountDb.prepare(statement).all(...args) as Record<string, unknown>[],
        restoreId,
      );
      accountDb.exec("COMMIT");
    } catch (error) {
      try {
        accountDb.exec("ROLLBACK");
      } catch {
        // 元の失敗を返す。
      }
      throw error;
    }
  }
  const pats = createSqlPatStore(
    (sql, ...args) => accountDb.prepare(sql).all(...args) as Record<string, unknown>[],
  );
  const auditUrl = config.auditEngineUrl ?? (config.engineCommand ? undefined : config.engineUrl);
  const outbox = new AuditStore(
    (sql, ...args) => accountDb.prepare(sql).all(...args),
    {
      ...(auditUrl ? { engineUrl: auditUrl } : {}),
      ...(config.auditNamespace ? { namespace: config.auditNamespace } : {}),
    },
  );
  const auditTimer = frozenAtStart ? undefined : setInterval(() => {
    if (frozen()) return;
    if (auditUrl && outbox.pending()) {
      void outbox.flush().catch(() => console.warn("Audit delivery deferred"));
    }
  }, 5000);
  const authDb = open(config.dataDir, "auth.sqlite");
  migrateAuth(authDb, config.authMigrationPath);

  const shared = Object.assign(new HttpEngine(config.engineUrl), { engine: (_size: string) => shared });
  // ウェアハウスごとのプロセス。門を捨てても残す（作り直した門が同じプロセスを引き継ぐ）。
  let closed = false;
  // A new Node process cannot confirm termination of children from an older runtime.
  const runtimeId = crypto.randomUUID();
  const processes = new Map<string, EngineProcesses>();
  const command = config.engineCommand;
  const engineEnv = config.engineEnv ?? engineEnvFrom(process.env);
  // 待機プールのスロットのプロセス（仕様書 §6.3。門が引き取ったら、そのウェアハウスのプロセスになる）。
  const poolProcesses = new Map<string, EngineProcesses>();
  const takeSlot = (slot: string): EngineProcesses | undefined => {
    const p = poolProcesses.get(slot);
    poolProcesses.delete(slot);
    return p;
  };
  function engineFor(warehouse: string): EnginePort & { engine(size: string): HttpEngine } {
    if (command === undefined) return shared;
    let p = processes.get(warehouse);
    if (p === undefined) {
      p = new EngineProcesses(warehouse, { command, env: engineEnv, pool: takeSlot });
      processes.set(warehouse, p);
    }
    return p;
  }
  const resourceTimer = timeoutTimer(() => {
    if (!closed && !frozen()) void account.resourceTick().catch((e: unknown) => console.warn(JSON.stringify({ event: "resource_monitor_tick_failed", error: String(e) })));
  }, Date.now);
  const account: AccountService = new AccountService(
    coreModule,
    log,
    {
      // ウェアハウスの門を通して自動起動してから、そのサイズのエンジンを使う（状態の遷移をカタログに残す。計画1A-03）。
      clone: command ? cloneProcess(command, engineEnv) : cloneHttp(config.engineUrl),
      insertStep: (warehouse, request, execution) => gate(warehouse).useInsert(request, execution, (size, input) => engineFor(warehouse).engine(size).insertStep(input)),
      reconcileData: (warehouse, intent) => gate(warehouse).use((size) => engineFor(warehouse).engine(size).reconcileData(intent)),
      findCreated: (warehouse, pending) => gate(warehouse).use(size => engineFor(warehouse).engine(size).findCreated(pending)),
      create: (warehouse, pending) => gate(warehouse).use((size) => engineFor(warehouse).engine(size).createTable(pending)),
      alterColumns: (warehouse, pending) =>
        gate(warehouse).use((size) => engineFor(warehouse).engine(size).alterColumns(pending)),
      streamSource: (warehouse, request) =>
        gate(warehouse).use((size) => engineFor(warehouse).engine(size).streamSource(request)),
      executeQuery: async (warehouse: string, query: BoundQuery, execution?: InsertExecution): Promise<QueryResult> => {
        if (!execution) throw edgeError("INTERNAL_ERROR", "Missing query execution context.");
        const r = await gate(warehouse).executeBoundQuery(query.session, query.sql, execution.queryId, {
          ...(query.allowed ? { allowed: query.allowed } : {}),
          ...(query.actor ? { actor: query.actor } : {}),
          ...(query.startedMs !== undefined ? { startedMs: query.startedMs } : {}),
          ...(query.stageAccess ? { stageAccess: query.stageAccess } : {}),
          ...(query.deadlineMs !== undefined ? { deadlineMs: query.deadlineMs } : {}),
          ...(query.ml === undefined ? {} : { ml: query.ml }),
        });
        if (r.kind === "redirect") return r;
        if (r.kind !== "engine") throw edgeError("INTERNAL_ERROR", "Unexpected query result.");
        const res = r.response;
        if (!res.ok) {
          const text = await res.text();
          throw engineFailure(res, text);
        }
        const bytes = new Uint8Array(await res.arrayBuffer());
        return {
          kind: "arrow" as const,
          arrow: Buffer.from(bytes).toString("base64"),
          ...(r.profile ? { profile: r.profile } : {}),
          authorization: r.request.result_authorization ? JSON.stringify(r.request.result_authorization) : null,
          aiProof: aiSourceProof(r.request),
          mappingPins: res.headers.get("x-shirokuma-internal-mapping-pins"),
          contentType: res.headers.get("content-type"),
          mlMarker: res.headers.get("x-shirokuma-internal-ml"),
        };
      },
    },
    {
      account: config.accountName,
      adminUser: config.adminUser,
      issuer: authIssuer(config.publicUrl),
      ...firstAdminConfig(config.firstAdmin),
      ...(config.stage && {stage: config.stage}),
      ...(config.limits === undefined ? {} : { limits: config.limits }),
      ...(process.env.LH_TASK_TIMING === "1" && { taskTiming: (start:number,end:number) => console.info("TASK_WINDOW",start,end) }),
      ...(config.taskMinuteMs === undefined ? {} : { taskMinuteMs: config.taskMinuteMs }),
      maintenanceFrozen: frozen,
      pats,
      ai: {
        env:
          config.aiEnv ??
          (() => ({
            AI_ROUTE_JSON: process.env.AI_ROUTE_JSON,
            AI_DEFAULT_MODELS_JSON: process.env.AI_DEFAULT_MODELS_JSON,
            AI_API_TOKEN: process.env.AI_API_TOKEN,
            AI_DAILY_BUDGET_MICROS: process.env.AI_DAILY_BUDGET_MICROS,
          })),
        storage: {
          sql: (sql, ...args) => accountDb.prepare(sql).all(...args) as Record<string, unknown>[],
          transaction: <T>(work: () => T): T => {
            accountDb.exec("BEGIN IMMEDIATE");
            try {
              const result = work();
              accountDb.exec("COMMIT");
              return result;
            } catch (error) {
              try {
                accountDb.exec("ROLLBACK");
              } catch {
                // 元の失敗を返す。
              }
              throw error;
            }
          },
        },
      },
    },
    Date.now,
    { reconcile: (warehouse) => gate(warehouse).reconcile(), abort: (warehouse, reason) => gate(warehouse).abortAll(undefined, reason) },
    resourceTimer,
    (event) => {
      if (frozen()) return;
      outbox.enqueue([event]);
    },
  );
  if (!frozenAtStart) account.refreshResourceTimer();
  if (config.gcCommand && !frozenAtStart) {
    account.enableCollection(new Readers((sql,...args) => accountDb.prepare(sql).all(...args)));
  }
  const stopCollector = config.gcCommand && !frozenAtStart ? startCollector(account,config.gcCommand,engineEnv) : undefined;
  const stopTaskScheduler = config.taskCommand && !frozenAtStart
    ? startTaskScheduler(account, config.taskCommand, engineEnv)
    : undefined;
  // 待機プール（`WARM_POOL_SIZE`）。プロセスを起動・停止するとき（engineCommand）だけ。共有のエンジンには実体がない。
  const poolEngine: PoolEngine = {
    start: async (slot) => {
      if (command === undefined) throw new Error("the warm pool needs an engine command");
      const p = new EngineProcesses(slot, { command, env: engineEnv });
      poolProcesses.set(slot, p);
      await p.ensureRunning(POOL_SIZE);
    },
    stop: async (slot) => {
      const p = poolProcesses.get(slot);
      if (p === undefined) return;
      await p.stop(POOL_SIZE);
      poolProcesses.delete(slot);
    },
    alive: async (slot) => poolProcesses.get(slot)?.sizes().includes(POOL_SIZE) ?? false,
  };
  let poolState: PoolState | undefined;
  const pool =
    command === undefined || frozenAtStart
      ? undefined
      : new WarmPool(
          config.limits?.warm_pool ?? 0,
          {
            instanceStart: async (instance, size) => account.instanceStart(instance, size),
            instanceStop: async (instance) => account.instanceStop(instance),
            instanceRenew: async () => account.instanceRenew(),
          },
          poolEngine,
          {
            load: async () => poolState,
            save: async (s) => {
              poolState = s;
            },
          },
          timeoutTimer(() => void pool?.tick().catch((e: unknown) => console.warn(JSON.stringify({ event: "warm_pool_tick_failed", error: String(e) })))),
          Date.now,
          // プロセスには連続稼働の上限がないので、待機できる時間で入れ替えない。
          { ...DEFAULT_POOL_OPTIONS, maxReadyMs: Number.POSITIVE_INFINITY, ...config.pool },
        );
  if (pool !== undefined) {
    // 前のプロセスの待機中の実体は、このプロセスの子ではないので動いていない（エッジとともに終わった）。その稼働を閉じる。
    account.gateInstanceStop("", POOL_SIZE);
    pool.kick();
  }
  // ウェアハウスごとの門。持つ数に上限を置き、使っていない順に捨てる（写しはアカウントの大きさのメモリを使う）。
  const gates = new Map<string, WarehouseGate>();
  function gate(name: string): WarehouseGate {
    let g = gates.get(name);
    if (g === undefined) {
      g = new WarehouseGate(
        coreModule,
        name,
        {
          auditNamespace: () => {
            if (frozen()) throw maintenanceFrozenFailure();
            return outbox.flush();
          },
          ...(config.gcCommand ? {
            readLease: async (id: string, active: boolean, owner?: string) =>
              account.readLease(id, active, owner && runtimeId + owner),
            ...(command ? { pendingReads: async (owner: string) => account.pendingReads(runtimeId + owner) } : {}),
          } : {}),
          reserveSequences: async ids => account.reserveSequences(ids),
          localReader: { call: request => account.localRead(request) },
          sync: async (after, limit) => account.sync(after, limit),
          warehouse: async (id) => account.warehouse(id),
          warehouseEvent: async (id, event, gate) => account.warehouseEvent(id, event, gate),
          instanceStart: async (instance, size, replaces) => account.instanceStart(instance, size, replaces),
          // close() synchronously settles pending starts before SQLite is closed.
          instanceStop: async (instance) => { if (!closed) account.instanceStop(instance); },
          gateInstanceStop: async (gate, size) => { if (!closed) account.gateInstanceStop(gate, size); },
          instanceRenew: async () => account.instanceRenew(),
          storageAdded: async (bytes) => account.storageAdded(bytes),
        },
        engineFor(name),
        { ...DEFAULT_GATE_OPTIONS, ...config.gate },
        undefined,
        Date.now,
        pool,
      );
    } else {
      gates.delete(name);
    }
    gates.set(name, g);
    // 捨てるのは、使っていない門だけ（動いている門を捨てると、同じウェアハウスに2つ目の門ができて同時実行の
    // 上限とキューの順番が崩れる）。すべて動いていれば、一時的に上限を超えてよい。
    for (const [key, candidate] of gates) {
      if (gates.size <= (config.maxGates ?? MAX_GATES)) break;
      if (key !== name && candidate.isIdle()) gates.delete(key);
    }
    return g;
  }
  // 再起動の後: 記録から戻した状態で動いている（停止中でない）ウェアハウスの門を作り直し、実体を合わせて自動停止の
  // タイマーを入れ直す（setTimeout はプロセスとともに消える。Workers版はDOのalarmが残る）。自動停止は再起動の時刻から数える。
  if (!frozenAtStart) {
    for (const name of account.activeWarehouses()) {
      void gate(name)
        .reconcile()
        .catch((e: unknown) => console.warn(JSON.stringify({ event: "warehouse_recover_failed", warehouse: name, error: String(e) })));
    }
  }
  const auth = createAuth({
    database: authDb,
    baseURL: config.publicUrl,
    secret: config.secret,
    allowSignUp: config.allowSignUp,
    ...(config.oidc === undefined ? {} : { oidc: config.oidc }),
  });
  const accountApi: AccountApi = {
    beginAudit: (event) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      outbox.begin(event);
      return null;
    }),
    audit: (events) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      outbox.enqueue(events);
      return null;
    }),
    openSession: (s, u) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.openSession(s, u);
    }),
    devCreateUser: (s, u) =>
      capture(() => {
        if (frozen()) throw maintenanceFrozenFailure();
        account.devCreateUser(s, u);
        return null;
      }),
    queryTargets: (s, actor, cancel) => capture(() => account.queryTargets(s, actor, cancel)),
    ownsSession: (s, id, user) => capture(() => account.ownsSession(s, id, user)),
    patCreate: (s, request) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.patCreate(s, request);
    }),
    patAccess: (hash) => capture(() => account.patAccess(hash)),
    patRevoke: (s, id) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.patRevoke(s, id);
    }),
    workbenchSession: (s) => capture(() => account.workbenchSession(s)),
    assistantStatus: (s) => capture(() => account.assistantStatus(s)),
    invokeAssistant: (s, request) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.invokeAssistant(s, request);
    }),
    sessionInfo: (s) => capture(() => account.sessionInfo(s)),
    sessionIdentity: (s) => capture(() => account.sessionIdentity(s)),
    upload: (s, request) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.upload(s, request);
    }),
    execute: (s, q, allowed, op, actor, queryId, version, caller, deadlineMs) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.execute(s, q, allowed, op, actor, queryId, version, caller, deadlineMs);
    }),
    login: (s, id, name) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.login(s, id, name);
    }),
    completeSetup: (name, id, credential) => capture(() => {
      if (frozen()) throw maintenanceFrozenFailure();
      return account.completeSetup(name, id, credential);
    }),
    ping: async () => ({ ok: null }),
  };
  const observation = config.observation ?? observationConfigFromEnv(process.env);
  const deps = {
    ...(process.env.SHIROKUMA_SESSION_TX === "1" && { transaction: transactions(accountDb, Date.now, command ? undefined : {account, url:config.engineUrl}, !!config.taskCommand) }),
    core: new CoreWasm(coreModule),
    account: accountApi,
    results: pages,
    deviceDB: deviceDB(authDb, config.authMigrationPath),
    activeQueries: (warehouse: string, user: string, operate: boolean, cancel?: string) => gate(warehouse).activeQueries(user, operate, cancel),
    resultPage: (warehouse: string, session: string, id: string, index: number) => readPage(pages, gate(warehouse), session, id, index),
    profile: async (warehouse: string, queryId: string) => gate(warehouse).takeProfile(queryId),
    warehouse: async (
      name: string,
      session: string,
      sql: string,
      options?: import("../statement").WarehouseOptions,
    ) => {
      if (frozen()) return errorResponse(maintenanceFrozenFailure());
      try {
        // 門を作る前に、プロセスの中のAccountでセッションを確かめる（ネイティブ版では往復がない）。知らない
        // セッションは門を作らずに断り、知らせたウェアハウスがセッションのものでなければ送り直させる。だから門は、
        // どれかのセッションが今使っているウェアハウスのぶんしか作られない（任意の値で門と写しを作らせない）。門・プロセスは
        // ウェアハウスのオブジェクトIDで引く（改名の後も同じ門。計画1A-03のステップ5）。
        // 通常SQLの照合補助IDは門へ渡す封筒に含めて届く。セッションの照合には実体の鍵を使い、
        // gate.submit へは元の封筒を渡す（門が復号して文の照合補助IDを保持する）。
        const realSession = decodeGateSubmitSession(session).session;
        const info = account.sessionInfo(realSession);
        if (info.warehouse_id === null) {
          return errorResponse(edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session."));
        }
        if (info.warehouse_id !== name) return gateResponse({ kind: "redirect", warehouse: info.warehouse_id });
        if (options?.probe !== undefined) {
          return Response.json({ version: await gate(name).probe(realSession, sql, options.probe === "with") });
        }
        const result = await gate(name).submit(session, sql, options?.redirected === true, options?.allowed, options?.actor, pages, options?.pageRows, options?.deadlineMs);
        const response = await firstPage(pages, name, sql, result, options?.pageRows);
        return timedResponse(response, result.kind === "engine" ? result.timing : undefined);
      } catch (e) {
        return errorResponse(e);
      }
    },
    auth,
    resource: mcpResource(config.publicUrl),
    allowDevSessions: config.allowDevSessions,
    ...(observation === undefined ? {} : { observation }),
    ...(config.setupToken === undefined ? {} : { setupToken: config.setupToken }),
  };
  const app = createApp(() => {
    if (deps.core.isBroken) deps.core = new CoreWasm(coreModule);
    return deps;
  });
  const appFetch = app.fetch.bind(app);
  app.fetch = ((request: Request, ...rest: unknown[]) => {
    if (frozen()) {
      const blocked = maintenanceFrozenResponseFor(
        request,
        { ACCOUNT_MAINTENANCE_FROZEN: "1" },
      );
      if (blocked !== null) return blocked;
    }
    return appFetch(request, ...(rest as []));
  }) as typeof app.fetch;
  return {
    app,
    account,
    /** 持っている門の数（テスト用）。 */
    gateCount: () => gates.size,
    /** 待機プール（テスト用）。 */
    pool,
    close() {
      closed = true;
      resourceTimer.clear();
      stopCollector?.();
      stopTaskScheduler?.();
      if (auditTimer !== undefined) clearInterval(auditTimer);
      for (const g of gates.values()) g.dispose();
      pool?.dispose();
      // 待機中のプロセスを止め、その稼働を閉じる（停止通知は凍結中も通す）。
      for (const [slot, p] of poolProcesses) {
        p.kill();
        try {
          account.instanceStop(poolKey(slot));
        } catch (e) {
          console.warn(JSON.stringify({ event: "instance_stop_report_failed", instance: poolKey(slot), error: String(e) }));
        }
      }
      poolProcesses.clear();
      // 止めたプロセスの稼働を、アカウントの記録を閉じる前に閉じる（費用の上限。再起動の後に、止まっていた時間を
      // 1日の実行時間に数えない）。門とサイズで閉じる（どの名前で記録したかは門が持っていた）。
      for (const [warehouse, p] of processes) {
        for (const size of p.kill()) {
          try {
            account.gateInstanceStop(warehouse, size);
          } catch (e) {
            console.warn(JSON.stringify({ event: "instance_stop_report_failed", instance: `${warehouse}/${size}`, error: String(e) }));
          }
        }
      }
      if (pageTimer !== undefined) clearInterval(pageTimer);
      resultsDb.close();
      accountDb.close();
      authDb.close();
    },
  };
}
