// 管理用のオンデマンドContainerのDurable Object（ADR-0003、3B-01）。
//
// 1つの固定名のDO（アカウントに1つ）が管理用イメージのContainerを1台だけ持ち、要求のたびに
// 起動・転送・停止する。起動・期限・報告・停止の再試行は SQL 用の Warehouse と同じ
// WarehouseController に任せ、Budget DO には kind="management" の稼働として計上する。
import { DurableObject } from "cloudflare:workers";
import type { InstanceType } from "./budget";
import { BUDGET_NAME } from "./budget-do";
import { WarehouseController, type Callback, type StoredLease } from "./controller";
import type { Env } from "./env";
import {
  MAINTENANCE_IDENTITY,
  MAINTENANCE_IMAGE,
  MAINTENANCE_INACTIVITY_TIMEOUT_MS,
  MAINTENANCE_PATH,
  MAINTENANCE_PORT,
  MAINTENANCE_READY_TIMEOUT_MS,
  maintenanceAuthorized,
  maintenanceJson,
  maintenanceSettings,
  parseMaintenanceStage,
  runMaintenanceRequest,
  type MaintenanceReply,
} from "./maintenance";
import { addSchedule, cancelSchedules, runDueSchedules, type ScheduleEntry, type ScheduleStore } from "./schedules";

const LEASE_KEY = "lease";
const SCHEDULES_KEY = "schedules";

export class MaintenanceDO extends DurableObject<Env> {
  private ctl: WarehouseController | undefined;
  private busy = false;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    const container = ctx.container;
    if (container?.running) {
      void ctx.blockConcurrencyWhile(() => container.setInactivityTimeout(MAINTENANCE_INACTIVITY_TIMEOUT_MS));
    }
  }

  private get container(): Container {
    const c = this.ctx.container;
    if (c === undefined) throw new Error("this Durable Object has no container");
    return c;
  }

  private readonly schedules: ScheduleStore = {
    list: async () => (await this.ctx.storage.get<ScheduleEntry[]>(SCHEDULES_KEY)) ?? [],
    save: (list) => this.ctx.storage.put(SCHEDULES_KEY, list),
    setAlarm: (at) => this.ctx.storage.setAlarm(at),
    deleteAlarm: () => this.ctx.storage.deleteAlarm(),
  };

  private controller(): WarehouseController {
    if (this.ctl !== undefined) return this.ctl;
    const env = this.env;
    const budget = env.BUDGET.get(env.BUDGET.idFromName(BUDGET_NAME));
    const storage = this.ctx.storage;
    this.ctl = new WarehouseController(
      MAINTENANCE_IDENTITY,
      {
        // 既存のBudgetClientの2引数に合わせ、管理用だけ第3引数で kind="management" を付ける（3B-05の台帳）。
        acquire: (warehouse, instanceType) => budget.acquire(warehouse, instanceType, "management"),
        heartbeat: (leaseId) => budget.heartbeat(leaseId),
        release: (leaseId, stoppedAt) => budget.release(leaseId, stoppedAt),
      },
      {
        running: () => this.ctx.container?.running ?? false,
        start: (maxLifetimeSeconds, instanceType) => this.startContainer(maxLifetimeSeconds, instanceType),
        destroy: async () => {
          const c = this.ctx.container;
          if (c?.running) await c.destroy();
        },
      },
      {
        schedule: (delaySeconds, callback, leaseId) => this.schedule(delaySeconds, callback, leaseId),
        cancel: (leaseId) => cancelSchedules(this.schedules, leaseId),
      },
      {
        get: () => storage.get<StoredLease>(LEASE_KEY),
        put: (lease) => storage.put(LEASE_KEY, lease),
        delete: async () => {
          await storage.delete(LEASE_KEY);
        },
      },
      Date.now,
    );
    return this.ctl;
  }

  private schedule(delaySeconds: number, callback: Callback, leaseId: string): Promise<void> {
    return addSchedule(this.schedules, { at: Date.now() + delaySeconds * 1000, callback, leaseId });
  }

  private async startContainer(maxLifetimeSeconds: number, instanceType: InstanceType): Promise<void> {
    const settings = maintenanceSettings(this.env);
    if (!settings.ok) throw new Error("maintenance is not configured");
    const c = this.container;
    const image = c.images[MAINTENANCE_IMAGE];
    if (image === undefined) throw new Error(`image "${MAINTENANCE_IMAGE}" is not configured`);
    c.start({
      image,
      instance: instanceType,
      // 管理専用の起動。SQLルーターは起動せず、既存の保守プロトコル（--gc-http）だけを待ち受ける。
      // 管理用も Container 自身が期限で終了できるよう、Budget の許可から求めた寿命を必ず渡す。
      entrypoint: ["/shirokuma-server", "--gc-http", "--max-lifetime", String(maxLifetimeSeconds)],
      env: settings.settings.containerEnv,
      enableInternet: true,
    });
    await c.setInactivityTimeout(Math.min(Math.max(1, maxLifetimeSeconds), 21_600) * 1000);
    const deadline = Date.now() + MAINTENANCE_READY_TIMEOUT_MS;
    for (;;) {
      try {
        // --gc-http には生存確認の専用パスがない。待受が開いてHTTP応答（GET / は404）が返れば準備完了。
        await c.getTcpPort(MAINTENANCE_PORT).fetch("http://container/");
        return;
      } catch {
        // まだ待ち受けていない。
      }
      if (!c.running) throw new Error("the maintenance container exited before it became ready");
      if (Date.now() > deadline) throw new Error("the maintenance container did not become ready in time");
      await new Promise((resolve) => setTimeout(resolve, 250));
    }
  }

  private async forwardToContainer(body: string, token: string): Promise<MaintenanceReply> {
    const res = await this.container.getTcpPort(MAINTENANCE_PORT).fetch(`http://container${MAINTENANCE_PATH}`, {
      method: "POST",
      redirect: "manual",
      headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
      body,
    });
    const text = await res.text();
    return { status: res.status, body: text, contentType: res.headers.get("content-type") };
  }

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname !== MAINTENANCE_PATH || url.search !== "") return maintenanceJson({ error: "not_found" }, 404);
    if (request.method !== "POST") return maintenanceJson({ error: "method_not_allowed" }, 405, { allow: "POST" });
    if (this.env.ACCOUNT_MAINTENANCE_FROZEN === "1") return maintenanceJson({ error: "maintenance_frozen" }, 503);
    const config = maintenanceSettings(this.env);
    if (!config.ok) return maintenanceJson({ error: "maintenance_unavailable" }, 503);
    if (!(await maintenanceAuthorized(request, config.settings.token))) {
      return maintenanceJson({ error: "unauthorized" }, 401);
    }
    const body = await request.text();
    const parsed = parseMaintenanceStage(body);
    if (!parsed.ok) return maintenanceJson({ error: "invalid_request" }, 400);
    if (this.busy) return maintenanceJson({ error: "maintenance_busy" }, 503);
    this.busy = true;
    try {
      return await runMaintenanceRequest({
        settings: config.settings,
        body,
        stage: parsed.stage,
        controller: this.controller(),
        storedLease: () => this.ctx.storage.get<StoredLease>(LEASE_KEY),
        forward: (text, token) => this.forwardToContainer(text, token),
        log: (event) => console.log(JSON.stringify(event)),
      });
    } finally {
      this.busy = false;
    }
  }

  override async alarm(): Promise<void> {
    const c = this.controller();
    await runDueSchedules(
      this.schedules,
      async (s) => {
        if (await c[s.callback](s.leaseId)) {
          console.log(JSON.stringify({ event: "maintenance_stopped", lease: s.leaseId, reason: s.callback }));
        }
      },
      Date.now,
    );
  }
}

export { handleMaintenanceRequest } from "./maintenance";
