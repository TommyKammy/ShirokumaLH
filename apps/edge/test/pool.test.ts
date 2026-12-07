// 待機プール（計画1A-03のステップ4の後半。仕様書 §6.3・§6.4）。XSMALL の実体を先に起動しておき、停止中のウェアハウスの
// 起動で門が引き取る。待機中の実体も費用の上限で数え、ほかの起動が同時に動く数の上限で断られたら枠を空ける。
import { describe, expect, it } from "vitest";
import { NO_LIMITS } from "../src/account/service";
import type { InstanceGrant, Limits } from "../src/core/types";
import { type PoolState, WarmPool, poolKey } from "../src/warehouse/pool";
import { Harness, deferred, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function eventually(cond: () => boolean | Promise<boolean>, ms = 3_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

async function drain(p: Promise<Response>): Promise<number> {
  const res = await p;
  await res.arrayBuffer();
  return res.status;
}

async function setup(limits: Partial<Limits>, warmPool = 1, clock?: () => number) {
  const h = new Harness({
    reconcile: true,
    limits: { ...NO_LIMITS, warm_pool: warmPool, ...limits },
    warmPool,
    ...(clock === undefined ? {} : { clock }),
  });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");
  await h.ok(admin, "CREATE WAREHOUSE wh INITIALLY_SUSPENDED = TRUE");
  return { h, admin, pool: h.pool as WarmPool };
}

async function limitsRows(h: Harness, token: string): Promise<Record<string, [unknown, unknown]>> {
  const res = await h.ok(token, "SHOW LIMITS");
  const body = (await res.json()) as { rows: [string, unknown, unknown, string][] };
  return Object.fromEntries(body.rows.map(([name, limit, used]) => [name, [limit, used]]));
}

describe("待機プールからの割り当て（仕様書 §6.3）", () => {
  it("停止中からの起動で待機中の実体を引き取り、枠を空けずに付け替えてから補充する", async () => {
    const { h, admin, pool } = await setup({ max_instances: 2 });
    await pool.tick();
    expect([...h.poolSlots]).toEqual(["pool-1"]);
    let rows = await limitsRows(h, admin);
    expect(rows.running_instances).toEqual([2, 1]);
    expect(rows.warm_pool).toEqual([1, 1]);

    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    // 新しく起動せず、待機中の実体を使った。稼働は付け替えたので2つにならない。
    expect(engine.starts).toBe(0);
    expect(engine.adopted).toEqual(["pool-1"]);
    rows = await limitsRows(h, admin);
    expect(rows.running_instances).toEqual([2, 1]);
    expect(rows.warm_pool).toEqual([1, 0]);

    // 引き取られたら補充する。
    expect(h.poolAlarm).not.toBeNull();
    await pool.tick();
    expect(h.poolStarted).toEqual(["pool-1", "pool-2"]);
    rows = await limitsRows(h, admin);
    expect(rows.running_instances).toEqual([2, 2]);
    expect(rows.warm_pool).toEqual([1, 1]);

    // 引き取った実体は、ウェアハウスの実体として止まる。
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await eventually(() => !engine.running);
    expect((await limitsRows(h, admin)).running_instances).toEqual([2, 1]);
    // 次の起動は、補充した実体を引き取る。
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(engine.adopted).toEqual(["pool-1", "pool-2"]);
    expect(engine.starts).toBe(0);
  });

  it("門が作り直された後は、実体が止まっていると確かめてから引き取る", async () => {
    const { h, admin, pool } = await setup({});
    const engine = h.engine("WH");
    await pool.tick();
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(engine.adopted).toEqual(["pool-1"]);
    await pool.tick();
    // 動いている間に門が作り直された。動いている実体をそのまま使い、待機中の実体は引き取らない。
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(engine.adopted).toEqual(["pool-1"]);
    expect([...h.poolSlots]).toEqual(["pool-2"]);
    // 止めた後に門が作り直された。止まっていると確かめて引き取る。
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await eventually(() => !engine.running);
    h.gates.get("WH")?.dispose();
    h.gates.delete("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(engine.adopted).toEqual(["pool-1", "pool-2"]);
    expect(engine.starts).toBe(0);
    expect((await limitsRows(h, admin)).running_instances).toEqual([null, 1]);
  });

  it("待機中の実体がなければ、いつもどおり起動して補充を始める", async () => {
    const { h, admin, pool } = await setup({});
    const engine = h.engine("WH");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(engine.starts).toBe(1);
    expect(engine.adopted).toEqual([]);
    expect(h.poolAlarm).not.toBeNull();
    await pool.tick();
    expect([...h.poolSlots]).toEqual(["pool-1"]);
  });

  it("XSMALL 以外のサイズは引き取らない", async () => {
    const { h, admin, pool } = await setup({});
    await pool.tick();
    await h.ok(admin, "CREATE WAREHOUSE big WAREHOUSE_SIZE = SMALL INITIALLY_SUSPENDED = TRUE");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(h.engine("BIG").startedSizes).toEqual(["SMALL"]);
    expect(h.engine("BIG").adopted).toEqual([]);
    expect([...h.poolSlots]).toEqual(["pool-1"]);
  });

  it("ほかの起動が同時に動く数の上限で断られたら、待機中の実体を止めて枠を空ける", async () => {
    const { h, admin, pool } = await setup({ max_instances: 1 });
    await pool.tick();
    expect([...h.poolSlots]).toEqual(["pool-1"]);
    await h.ok(admin, "CREATE WAREHOUSE big WAREHOUSE_SIZE = SMALL INITIALLY_SUSPENDED = TRUE");
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(h.engine("BIG").startedSizes).toEqual(["SMALL"]);
    expect([...h.poolSlots]).toEqual([]);
    const rows = await limitsRows(h, admin);
    expect(rows.running_instances).toEqual([1, 1]);
    expect(rows.warm_pool).toEqual([1, 0]);
    // しばらくは補充しない（補充しても、上限で断られる）。
    await pool.tick();
    expect(h.poolStarted).toEqual(["pool-1"]);
    // 空ける実体がなければ、いつもどおり断る。
    await h.ok(admin, "USE WAREHOUSE wh");
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("RESOURCE_LIMIT_EXCEEDED");
  });

  it("Budget DO の同時稼働の上限で断られたときも、待機中の実体を止めてから起動する", async () => {
    const { h, admin, pool } = await setup({});
    await pool.tick();
    await h.ok(admin, "CREATE WAREHOUSE big WAREHOUSE_SIZE = SMALL INITIALLY_SUSPENDED = TRUE");
    const engine = h.engine("BIG");
    // Budget DO は待機中の実体も数える（ここでは、待機中の実体が動いている間は断る）。
    let budgetFull = true;
    const ensure = engine.ensureRunning.bind(engine);
    engine.ensureRunning = async (size) => {
      budgetFull = h.poolSlots.size > 0;
      engine.maxInstances = budgetFull ? 0 : Number.POSITIVE_INFINITY;
      return ensure(size);
    };
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(budgetFull).toBe(false);
    expect(engine.startedSizes).toEqual(["SMALL"]);
    expect([...h.poolSlots]).toEqual([]);
  });

  it("待機プールを使わない（WARM_POOL_SIZE = 0）と、何も起動しない", async () => {
    const { h, admin, pool } = await setup({}, 0);
    await pool.tick();
    expect(h.poolStarted).toEqual([]);
    expect(await drain(h.sql(admin, SELECT))).toBe(200);
    expect(h.engine("WH").starts).toBe(1);
    expect(h.poolAlarm).toBeNull();
    expect((await limitsRows(h, admin)).warm_pool).toEqual([0, 0]);
  });
});

/** プールだけを動かす偽物。 */
function poolFixture(target: number, options: { now?: () => number } = {}) {
  const running = new Set<string>();
  const records = new Map<string, number>();
  const calls: string[] = [];
  const usage = {
    max: Number.POSITIVE_INFINITY,
    exhausted: false,
    startLost: false,
    stopFails: 0,
    renewAt: null as number | null,
    async instanceStart(instance: string): Promise<InstanceGrant> {
      calls.push(`start ${instance}`);
      if (records.size >= this.max) return { granted: false, limit: "instances", message: "full" };
      records.set(instance, 0);
      if (this.startLost) throw new Error("timed out");
      return { granted: true, renew_at: this.renewAt };
    },
    async instanceStop(instance: string): Promise<void> {
      calls.push(`stop ${instance}`);
      if (this.stopFails > 0) {
        this.stopFails--;
        throw new Error("connection refused");
      }
      records.delete(instance);
    },
    renewFails: false,
    async instanceRenew(): Promise<InstanceGrant> {
      calls.push("renew");
      if (this.renewFails) throw new Error("timed out");
      return this.exhausted
        ? { granted: false, limit: "daily_run_time", message: "used up" }
        : { granted: true, renew_at: this.renewAt };
    },
  };
  const engine = {
    failStart: false,
    failStop: false,
    startHold: undefined as Promise<void> | undefined,
    stopHold: undefined as Promise<void> | undefined,
    async start(slot: string) {
      if (this.failStart) throw new Error("start failed");
      await this.startHold;
      running.add(slot);
    },
    async stop(slot: string) {
      if (this.failStop) throw new Error("stop failed");
      running.delete(slot);
      await this.stopHold;
    },
    async alive(slot: string) {
      return running.has(slot);
    },
  };
  let saved: PoolState | undefined;
  const timer = { at: null as number | null };
  const make = () =>
    new WarmPool(
      target,
      usage,
      engine,
      {
        load: async () => (saved === undefined ? undefined : structuredClone(saved)),
        save: async (s) => {
          saved = structuredClone(s);
        },
      },
      {
        set: (at) => {
          timer.at = at;
        },
        clear: () => {
          timer.at = null;
        },
      },
      options.now ?? Date.now,
      { keepAliveMs: 30_000, claimGraceMs: 120_000, yieldHoldMs: 60_000, retryMs: 30_000, maxReadyMs: 600_000 },
    );
  return { pool: make(), make, running, records, calls, usage, engine, timer, state: () => saved };
}

describe("待機プールの判断", () => {
  it("動いているかを定期的に確かめ、止まっていたら閉じて補充する", async () => {
    let now = 1_000;
    const f = poolFixture(2, { now: () => now });
    await f.pool.tick();
    expect([...f.running]).toEqual(["pool-1", "pool-2"]);
    expect(f.timer.at).toBe(now + 30_000);
    // 連続稼働の上限などで止まった。
    f.running.delete("pool-1");
    now += 30_000;
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running].sort()).toEqual(["pool-2", "pool-3"]);
  });

  it("1日の実行時間を使い切ったら、待機中の実体をすべて止める", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    f.usage.renewAt = now + 10_000;
    await f.pool.tick();
    expect(f.timer.at).toBe(now + 10_000);
    f.usage.exhausted = true;
    now += 10_000;
    await f.pool.tick();
    expect([...f.running]).toEqual([]);
    expect(f.records.size).toBe(0);
    // 補充しようとしても、アカウントが起動を断る（ここでは上限0にして確かめる）。
    f.usage.max = 0;
    now += 30_000;
    await f.pool.tick();
    expect([...f.running]).toEqual([]);
  });

  it("上限で断られたら補充せず、少し後にもう一度試す", async () => {
    let now = 1_000;
    const f = poolFixture(2, { now: () => now });
    f.usage.max = 1;
    await f.pool.tick();
    expect([...f.running]).toEqual(["pool-1"]);
    expect(f.timer.at).toBe(now + 30_000);
    f.usage.max = 2;
    now += 30_000;
    await f.pool.tick();
    expect([...f.running].sort()).toEqual(["pool-1", "pool-3"]);
  });

  it("引き取らせた実体の稼働は、付け替えの答えを待つ時間の後に閉じる（付け替えていれば何もしない）", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    await f.pool.tick();
    const slot = await f.pool.claim("XSMALL");
    expect(slot).toEqual({ name: "pool-1", key: poolKey("pool-1") });
    // 門の付け替えが届かなかった（プールの名前の稼働が残っている）。
    expect(f.records.has(poolKey("pool-1"))).toBe(true);
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(true);
    now += 120_000;
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    // 引き取らせた実体そのものは止めない（門のものになった）。
    expect(f.running.has("pool-1")).toBe(true);
  });

  it("起動に失敗したら止めてから閉じ、止められなければ止め直す", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    f.engine.failStart = true;
    f.engine.failStop = true;
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(true);
    expect(f.state()?.dying).toEqual(["pool-1"]);
    f.engine.failStart = false;
    f.engine.failStop = false;
    now += 30_000;
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
  });

  it("起動の答えが届かなければ、記録されたかもしれない稼働を閉じておく", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    f.usage.startLost = true;
    f.usage.stopFails = 1;
    await f.pool.tick();
    expect([...f.running]).toEqual([]);
    expect(f.state()?.stale).toEqual([poolKey("pool-1")]);
    f.usage.startLost = false;
    now += 30_000;
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
  });

  it("作り直されたら、起動の途中だったスロットを止めてから閉じる", async () => {
    const f = poolFixture(1);
    const hold = deferred();
    const start = f.engine.start.bind(f.engine);
    f.engine.start = async (slot) => {
      f.running.add(slot);
      await hold.promise;
      return start(slot);
    };
    const first = f.pool.tick();
    await eventually(() => f.state()?.starting.length === 1);
    // DOが作り直された（前のオブジェクトの起動は終わらない）。
    f.engine.start = start;
    const again = f.make();
    await again.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect(f.running.has("pool-1")).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
    hold.resolve();
    await first;
  });

  it("確かめ直しに失敗したら、やり直しの間隔を置く（過ぎた時刻ですぐに呼び直さない）", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    f.usage.renewAt = now + 1_000;
    await f.pool.tick();
    f.usage.renewFails = true;
    now += 1_000;
    await f.pool.tick();
    expect(f.timer.at).toBe(now + 30_000);
  });

  it("待機できる時間を過ぎたスロットは引き取らせず、止めて入れ替える", async () => {
    let now = 1_000;
    const f = poolFixture(1, { now: () => now });
    await f.pool.tick();
    now += 600_000;
    expect(await f.pool.claim("XSMALL")).toBeNull();
    await f.pool.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
    expect(await f.pool.claim("XSMALL")).toEqual({ name: "pool-2", key: poolKey("pool-2") });
  });

  it("起動を待つ間に枠を空けたら、その枠で補充しない", async () => {
    const now = 1_000;
    const f = poolFixture(2, { now: () => now });
    f.usage.max = 2;
    const hold = deferred();
    const start = f.engine.start.bind(f.engine);
    f.engine.start = async (slot) => {
      if (slot === "pool-2") await hold.promise;
      return start(slot);
    };
    const filling = f.pool.tick();
    await eventually(() => f.state()?.starting.includes("pool-2") === true && f.records.size === 2);
    expect(await f.pool.yield()).toBe(true);
    hold.resolve();
    await filling;
    expect(f.calls.filter((c) => c.startsWith("start "))).toEqual([`start ${poolKey("pool-1")}`, `start ${poolKey("pool-2")}`]);
    expect(f.records.size).toBe(1);
  });

  it("枠を空ける途中で作り直されても、止め直して稼働を閉じる", async () => {
    const f = poolFixture(1);
    await f.pool.tick();
    // 止めた後、稼働を閉じる前に作り直された。
    f.engine.stopHold = new Promise(() => {});
    void f.pool.yield();
    await eventually(() => !f.running.has("pool-1"));
    expect(f.state()?.dying).toEqual(["pool-1"]);
    f.engine.stopHold = undefined;
    f.usage.max = 1;
    const again = f.make();
    await again.tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
  });

  it("起動の答えが届かず、閉じる前に作り直されても、その稼働を閉じる", async () => {
    const f = poolFixture(1);
    f.usage.startLost = true;
    const stop = f.usage.instanceStop.bind(f.usage);
    f.usage.instanceStop = () => new Promise<void>(() => {});
    void f.pool.tick();
    await eventually(() => f.state()?.stale.includes(poolKey("pool-1")) === true);
    expect(f.state()?.starting).toEqual([]);
    f.usage.instanceStop = stop;
    f.usage.startLost = false;
    f.usage.max = 1;
    await f.make().tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
  });

  it("枠を空けても、残った待機中の実体を確かめる予定を遅らせない", async () => {
    let now = 1_000;
    const f = poolFixture(2, { now: () => now });
    f.usage.renewAt = 2_000;
    await f.pool.tick();
    expect(f.timer.at).toBe(2_000);
    expect(await f.pool.yield()).toBe(true);
    // 判断し直す（補充はしない）。確かめ直しの時刻は holdUntil より早い。
    expect(f.timer.at).toBe(now);
    await f.pool.tick();
    expect(f.timer.at).toBe(2_000);
    expect([...f.running]).toEqual(["pool-1"]);
    now = 2_000;
    await f.pool.tick();
    expect(f.calls.filter((c) => c === "renew").length).toBeGreaterThan(0);
  });

  it("1日の実行時間を使い切って止める途中で作り直されても、すべてのスロットを止めて閉じる", async () => {
    let now = 1_000;
    const f = poolFixture(2, { now: () => now });
    f.usage.renewAt = now + 1_000;
    await f.pool.tick();
    f.usage.exhausted = true;
    f.engine.stopHold = new Promise(() => {});
    now += 1_000;
    void f.pool.tick();
    await eventually(() => !f.running.has("pool-1"));
    expect(f.state()?.dying.sort()).toEqual(["pool-1", "pool-2"]);
    f.engine.stopHold = undefined;
    f.usage.max = 0;
    await f.make().tick();
    expect(f.records.size).toBe(0);
    expect([...f.running]).toEqual([]);
  });

  it("起動に失敗して止める前に作り直されても、止めて閉じる", async () => {
    const f = poolFixture(1);
    f.engine.failStart = true;
    f.engine.stopHold = new Promise(() => {});
    void f.pool.tick();
    await eventually(() => f.state()?.dying.includes("pool-1") === true);
    expect(f.state()?.starting).toEqual([]);
    f.engine.failStart = false;
    f.engine.stopHold = undefined;
    f.usage.max = 1;
    await f.make().tick();
    expect(f.records.has(poolKey("pool-1"))).toBe(false);
    expect([...f.running]).toEqual(["pool-2"]);
  });

  it("WARM_POOL_SIZE を減らしたら、多い分を止める", async () => {
    const f = poolFixture(2);
    await f.pool.tick();
    const smaller = new WarmPool(
      1,
      f.usage,
      f.engine,
      { load: async () => structuredClone(f.state()), save: async () => undefined },
      { set: () => undefined, clear: () => undefined },
    );
    await smaller.tick();
    expect([...f.running]).toEqual(["pool-1"]);
    expect(f.records.has(poolKey("pool-2"))).toBe(false);
  });
});
