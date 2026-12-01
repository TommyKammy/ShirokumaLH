// ウェアハウスのDurable Object（計画06b）。1つのDOが1つのContainerを持ち、起動・停止を制御する。
//
// scheduling policy は durable_object。この方式では、インスタンス種別とイメージを wrangler.jsonc ではなく
// `ctx.container.start({ image, instance })` で起動のたびに渡す。`@cloudflare/containers`（0.3.7）はこの2つを
// 渡せないので、`ctx.container` を直接使う。止まっているContainerを要求で自動起動しない（Budget DOを通らない
// 起動を作らない）のも、この方が確かめやすい。
import { DurableObject } from "cloudflare:workers";
import { isInstanceType, type InstanceType } from "./budget";
import { BUDGET_NAME } from "./budget-do";
import { WarehouseController, type Callback, type StoredLease } from "./controller";
import type { Env } from "./env";
import { addSchedule, runDueSchedules, type ScheduleEntry, type ScheduleStore } from "./schedules";

const ENGINE_PORT = 8080;
/** wrangler.jsonc の containers[].images のキー。 */
const ENGINE_IMAGE = "engine";
/** アイドル停止（段階0の判定条件の既定値、cost-guard §3.2）。 */
const SLEEP_AFTER_MS = 60_000;
const PORT_READY_TIMEOUT_MS = 30_000;

const LEASE_KEY = "lease";
const NAME_KEY = "name";
const SCHEDULES_KEY = "schedules";

function json(body: unknown, status = 200): Response {
  return Response.json(body, { status });
}

export class Warehouse extends DurableObject<Env> {
  private watchedLease: string | undefined;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // DOが立ち直ったとき、動いているContainerの終了を、その稼働として再び待つ。
    if (ctx.container?.running) {
      void ctx.blockConcurrencyWhile(async () => {
        const lease = await ctx.storage.get<StoredLease>(LEASE_KEY);
        if (lease !== undefined) this.watch(lease.id);
      });
    }
  }

  private get container(): Container {
    const c = this.ctx.container;
    if (c === undefined) throw new Error("this Durable Object has no container");
    return c;
  }

  private async name(): Promise<string> {
    return (await this.ctx.storage.get<string>(NAME_KEY)) ?? this.ctx.id.toString();
  }

  // 起動の直列化（controller.ts の start）が要求をまたいで効くように、DOごとに1つだけ作る。
  private ctl: WarehouseController | undefined;

  private controller(warehouse: string): WarehouseController {
    this.ctl ??= this.createController(warehouse);
    return this.ctl;
  }

  private createController(warehouse: string): WarehouseController {
    const budget = this.env.BUDGET.get(this.env.BUDGET.idFromName(BUDGET_NAME));
    const storage = this.ctx.storage;
    return new WarehouseController(
      warehouse,
      {
        acquire: (w, t) => budget.acquire(w, t),
        heartbeat: (id) => budget.heartbeat(id),
        release: (id) => budget.release(id),
      },
      {
        running: () => this.ctx.container?.running ?? false,
        start: (maxLifetimeSeconds, instanceType, leaseId) =>
          this.startContainer(maxLifetimeSeconds, instanceType, leaseId),
        destroy: () => this.container.destroy(),
      },
      { schedule: (delaySeconds, callback, leaseId) => this.schedule(delaySeconds, callback, leaseId) },
      {
        get: () => storage.get<StoredLease>(LEASE_KEY),
        put: (l) => storage.put(LEASE_KEY, l),
        delete: async () => {
          await storage.delete(LEASE_KEY);
        },
      },
    );
  }

  private async startContainer(maxLifetimeSeconds: number, instanceType: InstanceType, leaseId: string): Promise<void> {
    const c = this.container;
    const image = c.images[ENGINE_IMAGE];
    if (image === undefined) throw new Error(`image "${ENGINE_IMAGE}" is not configured`);
    c.start({
      image,
      instance: instanceType,
      // エンジンは自分の寿命を数えて終了する（cost-guard §3.3）。
      entrypoint: ["/shirokuma-server", "--max-lifetime", String(maxLifetimeSeconds)],
      env: { SHIROKUMA_LISTEN: `0.0.0.0:${ENGINE_PORT}` },
      // 06bではエンジンは外に出ない。R2への接続は計画06cで許可する先を絞って開ける。
      enableInternet: false,
    });
    this.watch(leaseId);
    await c.setInactivityTimeout(SLEEP_AFTER_MS);
    const deadline = Date.now() + PORT_READY_TIMEOUT_MS;
    for (;;) {
      try {
        const r = await c.getTcpPort(ENGINE_PORT).fetch("http://container/healthz");
        if (r.ok) return;
      } catch {
        // まだ待ち受けていない
      }
      if (!c.running) throw new Error("the container exited before it became ready");
      if (Date.now() > deadline) throw new Error("the engine did not become ready in time");
      await new Promise((r) => setTimeout(r, 250));
    }
  }

  /**
   * Containerの終了を待ち、台帳にその稼働の停止を書く。稼働のIDは待ち始めるときに決める。
   * 終了の通知が次の起動の後に届いても、新しい稼働を閉じない。
   */
  private watch(leaseId: string): void {
    if (this.watchedLease === leaseId) return;
    this.watchedLease = leaseId;
    const done = (exit: string) => {
      if (this.watchedLease === leaseId) this.watchedLease = undefined;
      console.log(`warehouse: container stopped (${exit}, lease ${leaseId})`);
      return this.name().then((n) => this.controller(n).stopped(leaseId));
    };
    this.ctx.waitUntil(
      this.container.monitor().then(
        () => done("exit 0"),
        (e: unknown) => done(typeof e === "number" ? `exit ${e}` : String(e)),
      ),
    );
  }

  // ---- alarm（連続稼働の上限と、Budget DOへの報告） ----

  private readonly schedules: ScheduleStore = {
    list: async () => (await this.ctx.storage.get<ScheduleEntry[]>(SCHEDULES_KEY)) ?? [],
    save: (list) => this.ctx.storage.put(SCHEDULES_KEY, list),
    setAlarm: (at) => this.ctx.storage.setAlarm(at),
  };

  private schedule(delaySeconds: number, callback: Callback, leaseId: string): Promise<void> {
    return addSchedule(this.schedules, { at: Date.now() + delaySeconds * 1000, callback, leaseId });
  }

  override async alarm(): Promise<void> {
    const c = this.controller(await this.name());
    await runDueSchedules(
      this.schedules,
      async (s) => {
        if (await c[s.callback](s.leaseId)) console.log(`warehouse: ${s.callback} stopped lease ${s.leaseId}`);
      },
      Date.now,
    );
  }

  // ---- HTTP ----

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    // 名前はパーセント符号化して運ぶ（引用符付きの識別子の日本語などはヘッダーにそのまま入らない。apps/edge の wire.ts）。
    const raw = request.headers.get("x-shirokuma-warehouse");
    let warehouse: string | null = null;
    if (raw !== null) {
      try {
        warehouse = decodeURIComponent(raw);
      } catch {
        return json({ ok: false, reason: "invalid_warehouse_header" }, 400);
      }
    }
    if (warehouse !== null) await this.ctx.storage.put(NAME_KEY, warehouse);
    const c = this.controller(warehouse ?? (await this.name()));
    switch (url.pathname) {
      case "/_control/start": {
        const size = url.searchParams.get("size") ?? "lite";
        if (!isInstanceType(size)) return json({ ok: false, reason: "instance_type_not_allowed" }, 403);
        const r = await c.start(size);
        if (r.ok) return json(r, r.alreadyRunning ? 200 : 201);
        const status =
          r.reason === "start_failed" ? 502 : r.reason === "ledger_unavailable" ? 503 : r.reason === "size_mismatch" ? 409 : 403;
        return json(r, status);
      }
      case "/_control/stop":
        await c.stop();
        return json({ ok: true });
      case "/_control/status":
        return json({
          running: this.ctx.container?.running ?? false,
          lease: (await this.ctx.storage.get<StoredLease>(LEASE_KEY)) ?? null,
          schedules: (await this.ctx.storage.get<ScheduleEntry[]>(SCHEDULES_KEY)) ?? [],
        });
    }
    // エンジンへの転送。動いていなければ起動せずに断る。
    if (!(this.ctx.container?.running ?? false)) {
      return json({ ok: false, reason: "not_running" }, 409);
    }
    const target = new URL(url.pathname.replace(/^\/engine/, "") + url.search, "http://container");
    return this.container.getTcpPort(ENGINE_PORT).fetch(target.toString(), request);
  }
}
