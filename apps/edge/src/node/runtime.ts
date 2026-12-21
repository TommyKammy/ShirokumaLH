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
import { migrateAccount } from "../account/schema";
import { firstPage, readPage, type PageObjects } from "../query/store";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { AccountService, type FirstAdminMode, type LogStore, firstAdminConfig } from "../account/service";
import type { Limits } from "../core/types";
import { type AccountApi, createApp } from "../app";
import { type OidcConfig, authIssuer, createAuth, mcpResource } from "../auth/auth";
import type { Entry } from "../core/types";
import { CoreWasm, edgeError } from "../core/wasm";
import { cloneProcess } from "./clone";
import { cloneHttp } from "../account/clone";
import { HttpEngine } from "../engine/http";
import { AuditStore } from "../account/audit-store";
import { DEFAULT_GATE_OPTIONS, type EnginePort, type GateOptions, WarehouseGate, timeoutTimer } from "../warehouse/gate";
import { DEFAULT_POOL_OPTIONS, POOL_SIZE, type PoolEngine, type PoolOptions, type PoolState, WarmPool, poolKey } from "../warehouse/pool";
import { deviceDB } from "./device-db";
import { EngineProcesses, engineEnvFrom } from "./processes";
import { capture, errorResponse, gateResponse } from "../wire";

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
  gate?: Partial<GateOptions>;
  /** 待機プールの間隔（テスト用）。 */
  pool?: Partial<PoolOptions>;
  /** 持つ門（ウェアハウス）の数の上限。 */
  maxGates?: number;
}

const MAX_GATES = 64;

/** 記録の保存先（`node:sqlite`）。Account DOの SqlLog と同じ表。 */
export class SqliteLog implements LogStore {
  constructor(private readonly db: DatabaseSync) {
    migrateAccount(statement => db.prepare(statement).all());
  }
  head(): number {
    const row = this.db.prepare("SELECT COALESCE(MAX(version), 0) AS v FROM authz_log").get() as { v: number };
    return Number(row.v);
  }
  append(version: number, entry: Entry): void {
    this.db.prepare("INSERT INTO authz_log (version, entry) VALUES (?, ?)").run(version, JSON.stringify(entry));
  }
  read(after: number, limit: number): Entry[] {
    return (
      this.db.prepare("SELECT entry FROM authz_log WHERE version > ? ORDER BY version LIMIT ?").all(after, limit) as {
        entry: string;
      }[]
    ).map((r) => JSON.parse(r.entry) as Entry);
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
  const coreModule = new WebAssembly.Module(new Uint8Array(readFileSync(config.coreWasmPath)));
  const resultsDb = open(config.dataDir, "query-results.sqlite");
  resultsDb.exec("CREATE TABLE IF NOT EXISTS pages (key TEXT PRIMARY KEY, bytes BLOB NOT NULL, expires INTEGER NOT NULL); CREATE INDEX IF NOT EXISTS page_expiry ON pages(expires)");
  const expirePages = () => resultsDb.prepare("DELETE FROM pages WHERE expires <= ?").run(Date.now());
  expirePages();
  const pageTimer = setInterval(expirePages, 60_000).unref();
  const pages: PageObjects = {
    put: async (key, bytes, expires) => { resultsDb.prepare("INSERT OR REPLACE INTO pages VALUES (?, ?, ?)").run(key, bytes, expires); },
    get: async (key) => {
      const row = resultsDb.prepare("SELECT bytes FROM pages WHERE key = ? AND expires > ?").get(key, Date.now());
      return row ? row.bytes as Uint8Array : null;
    },
  };
  const accountDb = open(config.dataDir, "account.sqlite");
  const log = new SqliteLog(accountDb);
  const auditUrl = config.auditEngineUrl ?? (config.engineCommand ? undefined : config.engineUrl);
  const outbox = new AuditStore(
    (sql, ...args) => accountDb.prepare(sql).all(...args),
    {
      ...(auditUrl ? { engineUrl: auditUrl } : {}),
      ...(config.auditNamespace ? { namespace: config.auditNamespace } : {}),
    },
  );
  const auditTimer = setInterval(() => {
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
    },
    {
      account: config.accountName,
      adminUser: config.adminUser,
      issuer: authIssuer(config.publicUrl),
      ...firstAdminConfig(config.firstAdmin),
      ...(config.stage && {stage: config.stage}),
      ...(config.limits === undefined ? {} : { limits: config.limits }),
    },
    Date.now,
    { reconcile: (warehouse) => gate(warehouse).reconcile(), abort: (warehouse) => gate(warehouse).abortAll() },
  );
  if (config.gcCommand) {
    account.enableCollection(new Readers((sql,...args) => accountDb.prepare(sql).all(...args)));
  }
  const stopCollector = config.gcCommand ? startCollector(account,config.gcCommand,engineEnv) : undefined;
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
    command === undefined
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
          auditNamespace: () => outbox.flush(),
          ...(config.gcCommand ? {
            readLease: async (id: string, active: boolean, owner?: string) =>
              account.readLease(id, active, owner && runtimeId + owner),
            ...(command ? { pendingReads: async (owner: string) => account.pendingReads(runtimeId + owner) } : {}),
          } : {}),
          reserveSequences: async ids => account.reserveSequences(ids),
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
  for (const name of account.activeWarehouses()) {
    void gate(name)
      .reconcile()
      .catch((e: unknown) => console.warn(JSON.stringify({ event: "warehouse_recover_failed", warehouse: name, error: String(e) })));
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
      outbox.begin(event);
      return null;
    }),
    audit: (events) => capture(() => {
      outbox.enqueue(events);
      return null;
    }),
    openSession: (s, u) => capture(() => account.openSession(s, u)),
    devCreateUser: (s, u) =>
      capture(() => {
        account.devCreateUser(s, u);
        return null;
      }),
    queryTargets: (s, actor) => capture(() => account.queryTargets(s, actor)),
    ownsSession: (s, id, user) => capture(() => account.ownsSession(s, id, user)),
    workbenchSession: (s) => capture(() => account.workbenchSession(s)),
    sessionInfo: (s) => capture(() => account.sessionInfo(s)),
    upload: (s, request) => capture(() => account.upload(s, request)),
    execute: (s, q, allowed, op, actor, queryId, version) => capture(() => account.execute(s, q, allowed, op, actor, queryId, version)),
    login: (s, id, name) => capture(() => account.login(s, id, name)),
    completeSetup: (name, id, credential) => capture(() => account.completeSetup(name, id, credential)),
    ping: async () => ({ ok: null }),
  };
  const deps = {
    core: new CoreWasm(coreModule),
    account: accountApi,
    results: pages,
    deviceDB: deviceDB(authDb, config.authMigrationPath),
    activeQueries: (warehouse: string, user: string, operate: boolean, cancel?: string) => gate(warehouse).activeQueries(user, operate, cancel),
    resultPage: (warehouse: string, session: string, id: string, index: number) => readPage(pages, gate(warehouse), session, id, index),
    warehouse: async (
      name: string,
      session: string,
      sql: string,
      options?: import("../statement").WarehouseOptions,
    ) => {
      try {
        // 門を作る前に、プロセスの中のAccountでセッションを確かめる（ネイティブ版では往復がない）。知らない
        // セッションは門を作らずに断り、知らせたウェアハウスがセッションのものでなければ送り直させる。だから門は、
        // どれかのセッションが今使っているウェアハウスのぶんしか作られない（任意の値で門と写しを作らせない）。門・プロセスは
        // ウェアハウスのオブジェクトIDで引く（改名の後も同じ門。計画1A-03のステップ5）。
        const info = account.sessionInfo(session);
        if (info.warehouse_id === null) {
          return errorResponse(edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session."));
        }
        if (info.warehouse_id !== name) return gateResponse({ kind: "redirect", warehouse: info.warehouse_id });
        if (options?.probe !== undefined) {
          return Response.json({ version: await gate(name).probe(session, sql, options.probe === "with") });
        }
        return await firstPage(pages, name, sql, await gate(name).submit(session, sql, options?.redirected === true, options?.allowed, options?.actor, pages), options?.pageRows);
      } catch (e) {
        return errorResponse(e);
      }
    },
    auth,
    resource: mcpResource(config.publicUrl),
    allowDevSessions: config.allowDevSessions,
    ...(config.setupToken === undefined ? {} : { setupToken: config.setupToken }),
  };
  const app = createApp(() => {
    if (deps.core.isBroken) deps.core = new CoreWasm(coreModule);
    return deps;
  });
  return {
    app,
    account,
    /** 持っている門の数（テスト用）。 */
    gateCount: () => gates.size,
    /** 待機プール（テスト用）。 */
    pool,
    close() {
      closed = true;
      stopCollector?.();
      clearInterval(auditTimer);
      for (const g of gates.values()) g.dispose();
      pool?.dispose();
      // 待機中のプロセスを止め、その稼働を閉じる。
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
      clearInterval(pageTimer);
      resultsDb.close();
      accountDb.close();
      authDb.close();
    },
  };
}
