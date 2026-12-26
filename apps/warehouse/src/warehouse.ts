// ウェアハウスのDurable Object（計画06b）。1つのDOが1つのContainerを持ち、起動・停止を制御する。
//
// scheduling policy は durable_object。この方式では、インスタンス種別とイメージを wrangler.jsonc ではなく
// `ctx.container.start({ image, instance })` で起動のたびに渡す。`@cloudflare/containers`（0.3.7）はこの2つを
// 渡せないので、`ctx.container` を直接使う。止まっているContainerを要求で自動起動しない（Budget DOを通らない
// 起動を作らない）のも、この方が確かめやすい。
import { DurableObject } from "cloudflare:workers";
import { isInstanceType, type InstanceType } from "./budget";
import { BUDGET_NAME } from "./budget-do";
import { WarehouseController, type Callback, type StartSource, type StoredLease } from "./controller";
import { catalogFromEnv, ENGINE_PORT, engineEnv, maxStatements } from "./engine-env";
import type { Env } from "./env";
import { addSchedule, cancelSchedules, runDueSchedules, type ScheduleEntry, type ScheduleStore } from "./schedules";

/** wrangler.jsonc の containers[].images のキー。 */
const ENGINE_IMAGE = "engine";
/** アイドル停止（段階0の判定条件の既定値、cost-guard §3.2）。変数 SLEEP_AFTER_SECONDS で変えられる（測定用）。 */
const SLEEP_AFTER_SECONDS = 60;
/** カタログへの接続（計画06c）を含めて、エンジンが待ち受けを始めるまで。 */
const PORT_READY_TIMEOUT_MS = 60_000;

const LEASE_KEY = "lease";
const NAME_KEY = "name";
const SCHEDULES_KEY = "schedules";
/** 最後に作ったスナップショットの控え（計画06b【本番】の測定）。スナップショットはイメージの版に結び付く。 */
const SNAPSHOT_KEY = "snapshot";

function json(body: unknown, status = 200): Response {
  return Response.json(body, { status });
}

export class Warehouse extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // アイドル停止の時間はDOの作り直しで消えるので、動いているContainerがあれば設定し直す
    // （Containersの文書 setInactivityTimeout）。
    const container = ctx.container;
    if (container?.running) {
      void ctx.blockConcurrencyWhile(() => container.setInactivityTimeout(this.sleepAfterMs()));
    }
  }

  private sleepAfterSeconds(): number {
    const v = Number(this.env.SLEEP_AFTER_SECONDS ?? SLEEP_AFTER_SECONDS);
    return Number.isFinite(v) && v > 0 ? Math.min(v, 21_600) : SLEEP_AFTER_SECONDS;
  }

  private sleepAfterMs(): number {
    return this.sleepAfterSeconds() * 1000;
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
        release: (id, stoppedAt) => budget.release(id, stoppedAt),
      },
      {
        running: () => this.ctx.container?.running ?? false,
        start: (maxLifetimeSeconds, instanceType, leaseId, source) =>
          this.startContainer(maxLifetimeSeconds, instanceType, source),
        destroy: () => this.container.destroy(),
      },
      {
        schedule: (delaySeconds, callback, leaseId) => this.schedule(delaySeconds, callback, leaseId),
        cancel: (leaseId) => cancelSchedules(this.schedules, leaseId),
      },
      {
        get: () => storage.get<StoredLease>(LEASE_KEY),
        put: (l) => storage.put(LEASE_KEY, l),
        delete: async () => {
          await storage.delete(LEASE_KEY);
        },
      },
      Date.now,
      // 報告のalarmもアイドル停止の時間を数え直させるので、アイドル停止より長い間隔にする。
      this.sleepAfterSeconds() + 30,
    );
  }

  private async startContainer(
    maxLifetimeSeconds: number,
    instanceType: InstanceType,
    source: StartSource,
  ): Promise<void> {
    const c = this.container;
    let from: { image: string } | { containerSnapshot: { id: string } };
    if (source === "snapshot") {
      // スナップショットはファイルシステムだけを戻し、エントリポイント（--max-lifetime 付き）をもう一度走らせる。
      const snap = await this.ctx.storage.get<ContainerSnapshot>(SNAPSHOT_KEY);
      if (snap === undefined) throw new Error("no snapshot has been taken for this warehouse");
      from = { containerSnapshot: { id: snap.id } };
    } else {
      const image = c.images[ENGINE_IMAGE];
      if (image === undefined) throw new Error(`image "${ENGINE_IMAGE}" is not configured`);
      from = { image };
    }
    const catalog = catalogFromEnv(this.env);
    c.start({
      ...from,
      instance: instanceType,
      // エンジンは自分の寿命を数えて終了する（cost-guard §3.3）。
      entrypoint: ["/shirokuma-server", "--max-lifetime", String(maxLifetimeSeconds)],
      env: engineEnv(instanceType, catalog, maxStatements(this.env.ENGINE_MAX_CONCURRENT_STATEMENTS)),
      // カタログがなければ外に出ない（06b）。カタログ（Basin Catalog と R2）に接続するときだけ開ける（06c）。
      enableInternet: catalog !== null,
    });
    await c.setInactivityTimeout(this.sleepAfterMs());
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

  // ---- alarm（連続稼働の上限と、Budget DOへの報告） ----

  private readonly schedules: ScheduleStore = {
    list: async () => (await this.ctx.storage.get<ScheduleEntry[]>(SCHEDULES_KEY)) ?? [],
    save: (list) => this.ctx.storage.put(SCHEDULES_KEY, list),
    setAlarm: (at) => this.ctx.storage.setAlarm(at),
    deleteAlarm: () => this.ctx.storage.deleteAlarm(),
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
        const from = url.searchParams.get("from") ?? "image";
        if (from !== "image" && from !== "snapshot") return json({ ok: false, reason: "invalid_source" }, 400);
        // DOの中の時計は、I/Oを待つ間に進む。許可の取得からエンジンの /healthz が返るまでの時間（計画06b【本番】）。
        const t0 = Date.now();
        const r = await c.start(size, from);
        const elapsedMs = Date.now() - t0;
        if (r.ok) return json({ ...r, from, elapsedMs }, r.alreadyRunning ? 200 : 201);
        const status =
          r.reason === "start_failed" ? 502 : r.reason === "ledger_unavailable" ? 503 : r.reason === "size_mismatch" ? 409 : 403;
        return json(r, status);
      }
      case "/_control/snapshot": {
        if (!(this.ctx.container?.running ?? false)) return json({ ok: false, reason: "not_running" }, 409);
        const t0 = Date.now();
        const snap = await this.container.snapshotContainer({ name: `${warehouse ?? (await this.name())}-${t0}` });
        await this.ctx.storage.put(SNAPSHOT_KEY, snap);
        return json({ ok: true, snapshot: snap, elapsedMs: Date.now() - t0 }, 201);
      }
      case "/_control/stop":
        try {
          await c.stop();
          return json({ ok: true });
        } catch (e) {
          console.warn(JSON.stringify({ event: "warehouse_stop_failed", warehouse, error: String(e) }));
          return json({ ok: false, reason: "stop_failed", detail: String(e) }, 503);
        }
      case "/_control/status":
        return json({
          running: this.ctx.container?.running ?? false,
          lease: (await this.ctx.storage.get<StoredLease>(LEASE_KEY)) ?? null,
          schedules: (await this.ctx.storage.get<ScheduleEntry[]>(SCHEDULES_KEY)) ?? [],
          snapshot: (await this.ctx.storage.get<ContainerSnapshot>(SNAPSHOT_KEY)) ?? null,
          // 停止失敗の検知と回復（解決するまで残る）。
          stopFailure: c.lastStopFailure(),
          // カタログを渡して起動するか（計画06c）。値は出さない。
          catalog: catalogFromEnv(this.env) !== null,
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
