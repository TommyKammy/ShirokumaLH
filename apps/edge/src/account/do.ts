// Account DO（段階0の計画07）。アカウントに1つだけ置く、権限の正本。中身は service.ts の AccountService。
// 記録はDOのSQLiteに置く。`sql.exec` は同期的で、書いた内容は応答より前に永続化される（output gate）。
import { stageEnv } from "./stage";
import { Readers } from "./gc";
import { cloneHttp } from "./clone";
import { invalidateAfterRestore, migrateAccount } from "./schema";
import { CheckpointLog, isCheckpointEnabled } from "./checkpoint";
import { createSqlPatStore } from "./pat-store";
import type { AuditEvent } from "../audit";
import { AuditStore } from "./audit-store";
import { DurableObject } from "cloudflare:workers";
import coreModule from "../../wasm/core.wasm";
import { assertMaintenanceOpen, isMaintenanceFrozen, maintenanceFrozenFailure } from "../freeze";
import type {
  ColumnChangeResult,
  CreateProof,
  InstanceGrant,
  PendingColumns,
  PendingTable,
  SessionIdentity,
  SessionInfo,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
} from "../core/types";
import { type ExternalId, authIssuer } from "../auth/auth";
import type { Capability } from "../core/types";
import type { Env } from "../env";
import { fixedHint, gateStub, hint, regionOf, whereAmI } from "../placement";
import { type Outcome, capture, unwrap } from "../wire";
import {
  AccountService,
  type ExecuteResult,
  type LogStore,
  type LoginResult,
  type UploadAdmission,
  firstAdminConfig,
  firstAdminFromEnv,
  limitsFromEnv,
  taskMinuteMsFromEnv,
} from "./service";

/** Account DOの名前（idFromName）。 */
export const ACCOUNT_DO_NAME = "account";

/** 調べたこのDOの地域（placement.ts）。"" は分からなかった。 */
const REGION_KEY = "region";

class SqlLog extends CheckpointLog implements LogStore {
  constructor(sql: SqlStorage, transaction: <T>(work: () => T) => T, checkpoints: boolean) {
    migrateAccount(statement => sql.exec(statement).toArray(), { checkpoints });
    super(
      (statement, ...args) => sql.exec(statement, ...args).toArray() as Record<string, unknown>[],
      transaction,
      { enabled: checkpoints },
    );
  }
}

export class AccountDO extends DurableObject<Env> {
  private readonly outbox: AuditStore;
  protected readonly service: AccountService;
  /** このインスタンスで知った地域（region()。undefined はまだ調べていない）。 */
  private regionSeen: string | null | undefined;
  /** Resource Monitor の次の確認時刻（Account DOのalarmで実現する）。 */
  private resourceDueAt: number | null = null;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    const frozen = isMaintenanceFrozen(env);
    const checkpoints = isCheckpointEnabled(env);
    const log = new SqlLog(ctx.storage.sql, work => ctx.storage.transactionSync(work), checkpoints);
    const restoreId = env.ACCOUNT_RESTORE_ID;
    if (restoreId !== undefined && !frozen) {
      ctx.storage.transactionSync(() => invalidateAfterRestore(
        (sql, ...args) => ctx.storage.sql.exec(sql, ...args).toArray(), restoreId,
      ));
    }
    this.outbox = new AuditStore(
      (sql, ...args) => ctx.storage.sql.exec(sql, ...args).toArray(),
      {
        ...(env.ENGINE_URL ? { engineUrl: env.ENGINE_URL } : {}),
        ...(env.AUDIT_PIPELINE ? { pipeline: env.AUDIT_PIPELINE } : {}),
        ...(env.AUDIT_NAMESPACE ? { namespace: env.AUDIT_NAMESPACE } : {}),
      },
    );
    // 再起動や送信先の設定後は、次のログインを待たず残っているイベントの送信を再開する。
    const resourceTimer = {
      set: (at: number) => {
        this.resourceDueAt = at;
        if (!this.frozen()) void this.armResourceAlarm();
      },
      clear: () => {
        this.resourceDueAt = null;
      },
    };
    this.service = new AccountService(
      coreModule,
      log,
      {
        ...(env.GC_ENGINE_URL && env.GC_TOKEN
          ? { clone: cloneHttp(env.GC_ENGINE_URL, env.GC_TOKEN, this.maintenanceFetch) }
          : env.ENGINE_URL ? { clone: cloneHttp(env.ENGINE_URL) } : {}),
        insertStep: async (warehouse, request, execution) => unwrap(await (await this.gate(warehouse)).insertStep(warehouse, request, execution)),
        reconcileData: async (warehouse, intent) => unwrap(await (await this.gate(warehouse)).reconcileData(warehouse, intent)),
        findCreated: async (warehouse, pending) => unwrap(await (await this.gate(warehouse)).findCreated(warehouse, pending)),
        create: (warehouse, pending) => this.createPhysical(warehouse, pending),
        alterColumns: (warehouse, pending) => this.alterPhysical(warehouse, pending),
        streamSource: async (warehouse, request) => unwrap(await (await this.gate(warehouse)).streamSource(warehouse, request)),
        executeQuery: async (warehouse, request, execution) =>
          unwrap(await (await this.gate(warehouse)).executeQuery(warehouse, request, execution)),
      },
      {
        account: env.ACCOUNT_NAME ?? "SHIROKUMA",
        adminUser: env.ADMIN_USER ?? "ADMIN",
        issuer: authIssuer(env.PUBLIC_URL ?? "http://localhost:8799"),
        // 本番の既定はセットアップ用の資格情報（仕様書 §4.1）。FIRST_ADMIN_SUBJECT を与えると、その外部IDの人だけを
        // 最初から管理者にする。開発用（FIRST_ADMIN=dev）は ADMIN_USER の管理者を置く。
        ...firstAdminConfig(firstAdminFromEnv(env)),
        stage: stageEnv(env),
        // 費用の上限（仕様書 §6.4）。読めない値ならDOの作成が失敗する（黙って上限なしにしない）。
        limits: limitsFromEnv(env),
        ...(() => {
          const taskMinuteMs = taskMinuteMsFromEnv(env);
          return taskMinuteMs === undefined ? {} : { taskMinuteMs };
        })(),
        maintenanceFrozen: () => this.frozen(),
        pats: createSqlPatStore((sql, ...args) => ctx.storage.sql.exec(sql, ...args).toArray()),
        ai: {
          env: () => ({
            AI_ROUTE_JSON: env.AI_ROUTE_JSON,
            AI_DEFAULT_MODELS_JSON: env.AI_DEFAULT_MODELS_JSON,
            AI_API_TOKEN: env.AI_API_TOKEN,
            AI_DAILY_BUDGET_MICROS: env.AI_DAILY_BUDGET_MICROS,
          }),
          storage: {
            sql: (sql, ...args) => ctx.storage.sql.exec(sql, ...args).toArray() as Record<string, unknown>[],
            transaction: <T>(work: () => T): T => ctx.storage.transactionSync(work),
            sync: () => ctx.storage.sync(),
          },
        },
      },
      Date.now,
      // 実体の起動・停止はウェアハウスのDO（門）が行う（計画1A-03）。
      {
        reconcile: async (warehouse) => {
          unwrap(await (await this.gate(warehouse)).reconcile(warehouse));
        },
        abort: async (warehouse, reason) => {
          unwrap(await (await this.gate(warehouse)).abort(warehouse, reason));
        },
      },
      resourceTimer,
      (event) => {
        if (this.frozen()) return;
        this.outbox.enqueue([event]);
        void this.scheduleAudit(5000).catch(() => {});
      },
    );
    // 再起動後も、Resource Monitor の期限と監査の送信をalarmで予約する。凍結中は予約も書き込みも止める。
    ctx.blockConcurrencyWhile(async () => {
      if (this.frozen()) {
        if (typeof ctx.storage.deleteAlarm === "function") await ctx.storage.deleteAlarm();
        return;
      }
      this.service.refreshResourceTimer();
      await this.scheduleAudit(5000);
      await this.armResourceAlarm();
    });
    if (env.GC_ENGINE_URL && !frozen) {
      this.service.enableCollection(new Readers((sql,...args) => ctx.storage.sql.exec(sql,...args).toArray()));
    }
  }

  private frozen(): boolean {
    return isMaintenanceFrozen(this.env);
  }

  pendingReads(owner: string) {
    return capture(() => this.service.pendingReads(owner));
  }

  readLease(id: string, active: boolean, owner?: string) {
    return capture(() => {
      if (active) assertMaintenanceOpen(this.env);
      this.service.readLease(id, active, owner);
    });
  }

  private readonly maintenanceFetch: typeof fetch = (input, init) => {
    const service = this.env.GC_SERVICE;
    return service ? service.fetch(input, init) : fetch(input, init);
  };

  async collect() {
    if (this.frozen()) throw maintenanceFrozenFailure();
    const endpoint = this.env.GC_ENGINE_URL;
    const token = this.env.GC_TOKEN;
    if (!endpoint || !token || token.length < 32) throw Error("Maintenance is disabled");
    const url = new URL("/gc",endpoint);
    if (url.protocol !== "https:" && url.hostname !== "127.0.0.1") throw Error("Invalid GC endpoint");
    const report = await this.service.collect(async input => {
      const response = await this.maintenanceFetch(url,{method:"POST",redirect:"manual",
        headers:{"content-type":"application/json",authorization:`Bearer ${token}`},body:JSON.stringify(input)});
      if (!response.ok) throw Error("GC rescan required");
      return response.json<import("./gc").GCReport>();
    });
    if ("busy" in report) return {busy:true};
    const {expired,unregistered,deleted,deferred} = report;
    return {expired,unregistered,deleted,deferred};
  }

  /** ウェアハウスのDO（オブジェクトIDで引く）。このDOと同じ地域に置く（placement.ts）。 */
  private async gate(warehouse: string) {
    return gateStub(this.env, warehouse, fixedHint(this.env) ?? hint(await this.region()));
  }

  /** CREATE TABLE のIceberg側の作成。ウェアハウスのDOが自動起動し、終わるまで枠を持って行う（計画1A-03）。 */
  protected async createPhysical(warehouse: string, pending: PendingTable): Promise<CreateProof | number | undefined> {
    return unwrap(await (await this.gate(warehouse)).createTable(warehouse, pending));
  }

  /** 列の変更のIcebergへのコミット。テーブルの作成と同じく、ウェアハウスのDOで行う。 */
  private async alterPhysical(warehouse: string, pending: PendingColumns): Promise<ColumnChangeResult> {
    return unwrap(await (await this.gate(warehouse)).alterColumns(warehouse, pending));
  }

  /**
   * このDOの地域（門・ContainerのDO・待機プールのDOの配置のヒント。placement.ts）。`ACCOUNT_LOCATION_HINT` があれば
   * それ。なければ自分の場所（`/cdn-cgi/trace`）から一度だけ調べて覚える（調べられなければ覚えずに null）。
   */
  async region(): Promise<string | null> {
    const fixed = hint(this.env.ACCOUNT_LOCATION_HINT);
    if (fixed !== undefined) return fixed;
    if (this.regionSeen !== undefined) return this.regionSeen;
    const stored = await this.ctx.storage.get<string>(REGION_KEY);
    if (stored !== undefined) return (this.regionSeen = stored === "" ? null : stored);
    if (this.frozen()) return (this.regionSeen = null);
    const { loc, colo } = await whereAmI();
    // 調べられなければ覚えない（次に作り直されたDOが調べ直す）。このインスタンスでは繰り返し調べない。
    if (loc === null) return (this.regionSeen = null);
    const region = regionOf(loc, colo) ?? null;
    // 分からない国は "" として覚える（毎回調べない）。
    await this.ctx.storage.put(REGION_KEY, region ?? "");
    console.log(JSON.stringify({ event: "account_region_detected", loc, colo, region }));
    return (this.regionSeen = region);
  }

  private async scheduleAudit(delay: number): Promise<void> {
    if (this.frozen()) return;
    if (!this.env.AUDIT_PIPELINE && !this.env.ENGINE_URL) return;
    const next = this.outbox.pending() ? Date.now() + delay : this.outbox.nextDeadline();
    if (next === null) return;
    const existing = await this.ctx.storage.getAlarm();
    if (existing === null || existing > next) await this.ctx.storage.setAlarm(next);
  }

  async beginAudit(event: AuditEvent): Promise<Outcome<null>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      this.outbox.begin(event);
      await this.scheduleAudit(5000);
      return null;
    });
  }

  async audit(events: AuditEvent[]): Promise<Outcome<null>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      this.outbox.enqueue(events);
      await this.scheduleAudit(5000);
      return null;
    });
  }

  private async armResourceAlarm(): Promise<void> {
    if (this.frozen()) return;
    const at = this.resourceDueAt;
    if (at === null) return;
    const existing = await this.ctx.storage.getAlarm();
    if (existing === null || existing > at) await this.ctx.storage.setAlarm(at);
  }

  override async alarm(): Promise<void> {
    this.resourceDueAt = null;
    if (this.frozen()) return;
    try {
      try {
        await this.service.resourceTick();
      } catch (e) {
        console.warn(JSON.stringify({ event: "resource_monitor_tick_failed", error: String(e) }));
      }
      if (this.outbox.pending()) await this.outbox.flush();
    } finally {
      await this.scheduleAudit(30000);
      await this.armResourceAlarm();
    }
  }

  async auditNamespace(): Promise<string> {
    if (this.frozen()) throw maintenanceFrozenFailure();
    return this.outbox.flush();
  }

  async openSession(session: string, user: string): Promise<Outcome<SessionInfo>> {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.openSession(session, user);
    });
  }

  async devCreateUser(
    session: string,
    user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean },
  ): Promise<Outcome<null>> {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      this.service.devCreateUser(session, user);
      return null;
    });
  }

  async queryTargets(session: string, actor?: import("../core/wasm").StatementActor, cancel?: string) {
    return capture(() => this.service.queryTargets(session, actor, cancel));
  }

  async ownsSession(session: string, id: ExternalId, userId: string) {
    return capture(() => this.service.ownsSession(session, id, userId));
  }

  async patCreate(session: string, request: import("./pat-store").PatCreateRequest) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.patCreate(session, request);
    });
  }

  async patAccess(tokenHash: string) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.patAccess(tokenHash);
    });
  }

  async patRevoke(session: string, id: string) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.patRevoke(session, id);
    });
  }

  async workbenchSession(session: string) {
    return capture(() => this.service.workbenchSession(session));
  }

  async assistantStatus(session: string) {
    return capture(() => this.service.assistantStatus(session));
  }

  async invokeAssistant(session: string, request: import("../ai/assistant").AssistantRequest) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.invokeAssistant(session, request);
    });
  }

  async sessionInfo(session: string): Promise<Outcome<SessionInfo>> {
    return capture(() => this.service.sessionInfo(session));
  }

  async sessionIdentity(session: string): Promise<Outcome<SessionIdentity>> {
    return capture(() => this.service.sessionIdentity(session));
  }

  async upload(session: string, request: UploadAdmission) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.upload(session, request);
    });
  }

  async execute(
    session: string,
    sql: string,
    allowed?: Capability[],
    operationId?: string,
    actor?: import("../core/wasm").StatementActor,
    queryId?: string,
    expectedVersion?: number,
    caller?: "SQL" | "WORKBENCH" | "CLI" | "MCP",
    deadlineMs?: number,
  ): Promise<Outcome<ExecuteResult>> {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.execute(session, sql, allowed, operationId, actor, queryId, expectedVersion, caller, deadlineMs);
    });
  }

  async login(session: string, id: ExternalId, displayName: string | null): Promise<Outcome<LoginResult>> {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.login(session, id, displayName);
    });
  }

  async completeSetup(name: string, id: ExternalId, credential: string): Promise<Outcome<{ recovered: boolean }>> {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.completeSetup(name, id, credential);
    });
  }

  /** 測定用（計画07の測定方法の経路(1)で、判定を外した側）。wasmも記録も触らずに返す。 */
  /** Task の予定・未決着の実行を進める（Workflow から呼ぶ）。 */
  async taskTick(): Promise<Outcome<null>> {
    return capture(async () => {
      assertMaintenanceOpen(this.env);
      await this.service.taskTick();
      return null;
    });
  }

  async ping(): Promise<Outcome<null>> {
    return { ok: null };
  }

  /** 測定用（計画07【本番】）: このDOの実際の場所。 */
  async placement(): Promise<{ colo: string | null; loc: string | null }> {
    return whereAmI();
  }

  async reserveSequences(ids: Record<string, number>) {
    return capture(() => {
      assertMaintenanceOpen(this.env);
      return this.service.reserveSequences(ids);
    });
  }

  async sync(after: number, limit: number): Promise<Outcome<SyncPage>> {
    return capture(() => this.service.sync(after, limit));
  }

  /** ウェアハウスのDOが実体を合わせるための、今の状態（計画1A-03。`id` はオブジェクトID）。 */
  async warehouse(id: string): Promise<Outcome<WarehouseInfo | null>> {
    return capture(() => this.service.warehouse(id));
  }

  /** ウェアハウスのDOが知らせる実体の出来事（計画1A-03）。停止側の出来事は凍結中も受け付ける。 */
  async warehouseEvent(id: string, event: WarehouseReport, gate: string): Promise<Outcome<WarehouseInfo>> {
    return capture(() => this.service.warehouseEvent(id, event, gate));
  }

  /** インスタンスの起動の許可（費用の上限。計画1A-03のステップ4）。 */
  async instanceStart(instance: string, size: string, replaces?: string): Promise<Outcome<InstanceGrant>> {
    return capture(() => this.service.instanceStart(instance, size, replaces));
  }

  async gateInstanceStop(gate: string, size: string): Promise<Outcome<null>> {
    return capture(() => {
      this.service.gateInstanceStop(gate, size);
      return null;
    });
  }

  async instanceStop(instance: string): Promise<Outcome<null>> {
    return capture(() => {
      this.service.instanceStop(instance);
      return null;
    });
  }

  async instanceRenew(): Promise<Outcome<InstanceGrant>> {
    return capture(() => this.service.instanceRenew());
  }

  async storageAdded(bytes: number): Promise<Outcome<null>> {
    return capture(() => {
      this.service.storageAdded(bytes);
      return null;
    });
  }
}
