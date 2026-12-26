// ウェアハウスのライフサイクル（計画1A-03のステップ1。仕様書 §6.3）。状態の正本はカタログで、門が実体を起動・停止し、
// 起きた事実を Account DO に知らせる。`SHOW WAREHOUSES` の `state` が実体を映すことと、制御プレーンの文で
// ウェアハウスが起動しないことを確かめる。
import { describe, expect, it, vi } from "vitest";
import { timeoutTimer } from "../src/warehouse/gate";
import { Harness, deferred, errorCode } from "./harness";

const SELECT = "SELECT 1";

async function state(h: Harness, token: string, name: string): Promise<string> {
  const res = await h.ok(token, `SHOW WAREHOUSES LIKE '${name}'`);
  const body = (await res.json()) as { columns: { name: string }[]; rows: unknown[][] };
  const i = body.columns.findIndex((c) => c.name === "state");
  if (body.rows.length !== 1) throw new Error(`no warehouse ${name}`);
  return String(body.rows[0]?.[i]);
}

async function eventually(cond: () => boolean | Promise<boolean>, ms = 2_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

async function setup(options: ConstructorParameters<typeof Harness>[0] = {}) {
  const h = new Harness({ reconcile: true, ...options });
  const admin = await h.open("ADMIN");
  await h.ok(admin, "USE ROLE ACCOUNTADMIN");
  return { h, admin };
}

describe("ウェアハウスのライフサイクル（仕様書 §6.3）", () => {
  it("作成で起動し、INITIALLY_SUSPENDED なら起動しない", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    expect(await state(h, admin, "WH")).toBe("STARTED");
    expect(h.engine("WH").starts).toBe(1);
    await h.ok(admin, "CREATE WAREHOUSE cold INITIALLY_SUSPENDED = TRUE");
    expect(await state(h, admin, "COLD")).toBe("SUSPENDED");
    expect(h.engine("COLD").starts).toBe(0);
  });

  it("制御プレーンの文では起動せず、クエリで自動起動する", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE cold INITIALLY_SUSPENDED = TRUE");
    const calls = h.warehouseCalls;
    for (const sql of ["USE WAREHOUSE cold", "SHOW WAREHOUSES", "DESCRIBE WAREHOUSE cold", "SHOW GRANTS ON WAREHOUSE cold"]) {
      await h.ok(admin, sql);
    }
    expect(h.warehouseCalls).toBe(calls);
    expect(h.engine("COLD").starts).toBe(0);
    expect(await state(h, admin, "COLD")).toBe("SUSPENDED");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(await state(h, admin, "COLD")).toBe("STARTED");
    expect(h.engine("COLD").starts).toBe(1);
  });

  it("AUTO_RESUME = FALSE なら、停止中のクエリは WAREHOUSE_SUSPENDED", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE cold INITIALLY_SUSPENDED = TRUE AUTO_RESUME = FALSE");
    const res = await h.sql(admin, SELECT);
    expect(await errorCode(res)).toBe("WAREHOUSE_SUSPENDED");
    expect(await state(h, admin, "COLD")).toBe("SUSPENDED");
    expect(h.engine("COLD").starts).toBe(0);
    await h.ok(admin, "ALTER WAREHOUSE cold RESUME");
    expect(await state(h, admin, "COLD")).toBe("STARTED");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
  });

  it("SUSPEND と RESUME で実体を止めて起こす。状態に合わない操作は INVALID_STATE", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
    expect(await errorCode(await h.sql(admin, "ALTER WAREHOUSE wh SUSPEND"))).toBe("INVALID_STATE");
    await h.ok(admin, "ALTER WAREHOUSE wh RESUME");
    expect(await state(h, admin, "WH")).toBe("STARTED");
    expect(h.engine("WH").running).toBe(true);
    expect(await errorCode(await h.sql(admin, "ALTER WAREHOUSE wh RESUME"))).toBe("INVALID_STATE");
    await h.ok(admin, "ALTER WAREHOUSE wh RESUME IF SUSPENDED");
    await h.ok(admin, "ALTER WAREHOUSE IF EXISTS nothing SUSPEND");
    expect(h.engine("WH").starts).toBe(2);
  });

  it("実行中の文があれば SUSPENDING で待ち、終わってから止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    expect(engine.running).toBe(true);
    hold.resolve();
    expect((await running).status).toBe(200);
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(engine.running).toBe(false);
  });

  it("最後の文の終了から AUTO_SUSPEND 秒で止まる。0 なら止まらない", async () => {
    vi.useFakeTimers();
    try {
      const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
      await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 60");
      expect((await h.sql(admin, SELECT)).status).toBe(200);
      // 60秒（60ms）ちょうどまでは動き、その後の自動停止で止まる。
      await vi.advanceTimersByTimeAsync(59);
      expect(h.engine("WH").running).toBe(true);
      expect(await state(h, admin, "WH")).toBe("STARTED");
      await vi.advanceTimersByTimeAsync(1);
      for (let i = 0; i < 100 && (await state(h, admin, "WH")) !== "SUSPENDED"; i++) {
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(await state(h, admin, "WH")).toBe("SUSPENDED");
      expect(h.engine("WH").running).toBe(false);
      // 次のクエリで自動起動する。
      expect((await h.sql(admin, SELECT)).status).toBe(200);
      expect(h.engine("WH").starts).toBe(2);
      await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
      expect((await h.sql(admin, SELECT)).status).toBe(200);
      await vi.advanceTimersByTimeAsync(150);
      expect(await state(h, admin, "WH")).toBe("STARTED");
      expect(h.engine("WH").running).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it("RESUME で起動できなければ文はエラーになり、SUSPENDED に戻る", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE cold INITIALLY_SUSPENDED = TRUE");
    h.engine("COLD").failStart = Object.assign(new Error("budget denied"));
    expect((await h.sql(admin, "ALTER WAREHOUSE cold RESUME")).status).toBeGreaterThanOrEqual(400);
    expect(await state(h, admin, "COLD")).toBe("SUSPENDED");
    expect((await h.sql(admin, SELECT)).status).toBeGreaterThanOrEqual(400);
    expect(await state(h, admin, "COLD")).toBe("SUSPENDED");
    h.engine("COLD").failStart = undefined;
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(await state(h, admin, "COLD")).toBe("STARTED");
  });

  it("改名の後も同じ門と実体を使い続け、削除で止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const id = h.id("WH");
    const engine = h.engine(id);
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    expect(h.id("WH2")).toBe(id);
    expect(await state(h, admin, "WH2")).toBe("STARTED");
    expect(engine.running).toBe(true);
    expect(engine.starts).toBe(1);
    await h.ok(admin, "DROP WAREHOUSE wh2");
    expect(engine.running).toBe(false);
  });

  it("置き換えたウェアハウスは別の門と実体。前の実体を止め、新しい実体を起動する", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const old = h.id("WH");
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh");
    const id = h.id("WH");
    expect(id).not.toBe(old);
    expect(h.engine(old).running).toBe(false);
    expect(h.engine(id).running).toBe(true);
    expect(await state(h, admin, "WH")).toBe("STARTED");
  });

  it("エンジンを文ではない処理に使う間も枠を持ち、SUSPEND は終わるまで待つ", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const hold = deferred();
    const physical = h.gate("WH").use(() => hold.promise);
    await new Promise((r) => setTimeout(r, 5));
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    expect(h.engine("WH").running).toBe(true);
    hold.resolve();
    await physical;
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
  });

  it("止められなければ止まったと記録せず、次の判断で止め直す", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    h.engine("WH").failStop = new Error("destroy failed");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    expect(h.engine("WH").running).toBe(true);
    await expect(h.gate("WH").alarm()).rejects.toThrow("destroy failed");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    h.engine("WH").failStop = undefined;
    await h.gate("WH").alarm();
    expect(await state(h, admin, "WH")).toBe("SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
  });

  it("長く止まっていた後の RESUME は、すぐには自動停止しない", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 2 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 60");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    await new Promise((r) => setTimeout(r, 200));
    await h.ok(admin, "ALTER WAREHOUSE wh RESUME");
    await new Promise((r) => setTimeout(r, 30));
    expect(await state(h, admin, "WH")).toBe("STARTED");
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
  });

  it("setTimeout の上限より遠い自動停止は、上限で起こして数え直す", async () => {
    let fired = 0;
    const timer = timeoutTimer(() => fired++);
    timer.set(Date.now() + 30 * 24 * 3600 * 1000);
    await new Promise((r) => setTimeout(r, 30));
    expect(fired).toBe(0);
    timer.clear();
  });

  it("止める途中に来たクエリも、AUTO_RESUME = FALSE なら WAREHOUSE_SUSPENDED", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_RESUME = FALSE");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    engine.execHold = undefined;
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("WAREHOUSE_SUSPENDED");
    hold.resolve();
    expect((await running).status).toBe(200);
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
  });

  it("Account DO が答えなければ打ち切り、起動・停止の順番を止めない", async () => {
    const { h, admin } = await setup({ gate: { syncTimeoutMs: 20 } });
    await h.ok(admin, "CREATE WAREHOUSE cold INITIALLY_SUSPENDED = TRUE");
    const gate = h.gate("COLD");
    h.link("COLD").warehouseHang = true;
    await expect(gate.ensureStarted()).rejects.toMatchObject({ code: "AUTHORIZATION_UNAVAILABLE" });
    h.link("COLD").warehouseHang = false;
    await gate.ensureStarted();
    expect(await state(h, admin, "COLD")).toBe("STARTED");
  });

  it("削除の前に始まった処理は、終わってから実体を止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const hold = deferred();
    const engine = h.engine("WH");
    const physical = h.gate("WH").use(() => hold.promise);
    await new Promise((r) => setTimeout(r, 5));
    await h.ok(admin, "DROP WAREHOUSE wh");
    expect(engine.running).toBe(true);
    hold.resolve();
    await physical;
    await eventually(() => !engine.running);
  });

  it("停止中のウェアハウスへの置き換えも、前の処理が終わってから実体を止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const hold = deferred();
    const before = h.engine("WH");
    const physical = h.gate("WH").use(() => hold.promise);
    await new Promise((r) => setTimeout(r, 5));
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh INITIALLY_SUSPENDED = TRUE");
    expect(before.running).toBe(true);
    hold.resolve();
    await physical;
    await eventually(() => !before.running);
    expect(await state(h, admin, "WH")).toBe("SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
  });

  it("SUSPEND で止められなくても、少し後にもう一度止める", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 0");
    h.engine("WH").failStop = new Error("destroy failed");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    h.engine("WH").failStop = undefined;
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
  });

  it("止め直しを待つ間に拒否したクエリがあっても、止め直しの予定は消えない", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 5 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 0 AUTO_RESUME = FALSE");
    h.engine("WH").failStop = new Error("destroy failed");
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDING");
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("WAREHOUSE_SUSPENDED");
    h.engine("WH").failStop = undefined;
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
  });

  it("SUSPEND の前からキューで待っていたクエリは、AUTO_RESUME = FALSE でも流し切る", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_RESUME = FALSE MAX_CONCURRENCY_LEVEL = 1");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    const queued = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    await h.ok(admin, "ALTER WAREHOUSE wh SUSPEND");
    // SUSPEND の後に着いたクエリは、新しい到着として拒否する（これもキューで待つ）。
    const late = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    engine.execHold = undefined;
    hold.resolve();
    expect((await first).status).toBe(200);
    expect((await queued).status).toBe(200);
    expect(await errorCode(await late)).toBe("WAREHOUSE_SUSPENDED");
    expect(engine.received.length).toBe(2);
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(engine.running).toBe(false);
  });

  it("前の応答の warehouse_id は改名の後も同じ門に届き、置き換えの後は新しい門に送り直す", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const used = (await (await h.ok(admin, "USE WAREHOUSE wh")).json()) as { warehouse: string; warehouse_id: string };
    const id = used.warehouse_id;
    expect(used.warehouse).toBe("WH");
    expect(id).toBe(h.id("WH"));
    expect((await h.sql(admin, SELECT, id)).status).toBe(200);
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    expect((await h.sql(admin, SELECT, id)).status).toBe(200);
    expect(h.engine(id).received.length).toBe(2);
    expect(h.engine(id).starts).toBe(1);
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh2");
    expect((await h.sql(admin, SELECT, id)).status).toBe(200);
    expect(h.engine("WH2").received.length).toBe(1);
    expect(h.engine(id).running).toBe(false);
  });

  it("MAX_CONCURRENCY_LEVEL を超えた文はキューで待ち、上限を上げれば流れる", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh MAX_CONCURRENCY_LEVEL = 2");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const runs = [h.sql(admin, SELECT), h.sql(admin, SELECT), h.sql(admin, SELECT)];
    await eventually(() => engine.received.length === 2);
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.received.length).toBe(2);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 3");
    await eventually(() => engine.received.length === 3);
    hold.resolve();
    for (const r of runs) expect((await r).status).toBe(200);
  });

  it("作り直した門も、カタログの MAX_CONCURRENCY_LEVEL を読んでから枠を渡す", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh MAX_CONCURRENCY_LEVEL = 1");
    // DOの追い出し・Nodeの門の捨て直しの後（初めの上限は8）。
    h.gates.delete(h.id("WH"));
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const runs = [h.sql(admin, SELECT), h.sql(admin, SELECT)];
    await eventually(() => engine.received.length === 1);
    await new Promise((r) => setTimeout(r, 20));
    expect(engine.received.length).toBe(1);
    hold.resolve();
    for (const r of runs) expect((await r).status).toBe(200);
  });

  it("setTimeout の上限より長いキューの上限でも、すぐには QUEUE_TIMEOUT にしない", async () => {
    const { h, admin } = await setup();
    await h.all(
      admin,
      `CREATE WAREHOUSE wh MAX_CONCURRENCY_LEVEL = 1;
       ALTER WAREHOUSE wh SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 2592000`,
    );
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    const queued = h.sql(admin, SELECT);
    let settled = false;
    void queued.then(() => {
      settled = true;
    });
    await new Promise((r) => setTimeout(r, 50));
    expect(settled).toBe(false);
    hold.resolve();
    expect((await first).status).toBe(200);
    expect((await queued).status).toBe(200);
  });

  it("キューで STATEMENT_QUEUED_TIMEOUT_IN_SECONDS を超えて待った文は QUEUE_TIMEOUT", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
    await h.ok(admin, "CREATE WAREHOUSE wh MAX_CONCURRENCY_LEVEL = 1");
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    // 門の写しがセッションを知った後の ALTER SESSION も効く（待つ前に照合する）。
    await h.ok(admin, "ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 30");
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("QUEUE_TIMEOUT");
    hold.resolve();
    expect((await first).status).toBe(200);
    expect(engine.received.length).toBe(1);
  });

  it("文には問い合わせIDと時間の上限を付けて送り、上限を超えたら STATEMENT_TIMEOUT", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
    await h.all(
      admin,
      `CREATE WAREHOUSE wh AUTO_SUSPEND = 0;
       ALTER WAREHOUSE wh SET STATEMENT_TIMEOUT_IN_SECONDS = 40;
       ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 20`,
    );
    const engine = h.engine("WH");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    // セッションとウェアハウスの小さい方（仕様書 §5.2）。1秒は1ミリ秒に縮めてある。
    expect(engine.received[0]?.timeout_ms).toBe(20);
    expect(engine.received[0]?.query_id).toMatch(/^[0-9a-f-]{36}$/);
    expect(engine.received[0]?.queue_timeout_ms).toBe(0);
    engine.execHold = new Promise(() => {});
    expect(await errorCode(await h.sql(admin, SELECT))).toBe("STATEMENT_TIMEOUT");
    await h.ok(admin, "ALTER SESSION UNSET STATEMENT_TIMEOUT_IN_SECONDS");
    engine.execHold = undefined;
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(engine.received.at(-1)?.timeout_ms).toBe(40);
  });

  it("ABORT ALL QUERIES は実行中とキューの文を QUERY_CANCELLED にする。OPERATE が要る", async () => {
    const { h, admin } = await setup();
    await h.all(
      admin,
      `CREATE WAREHOUSE wh MAX_CONCURRENCY_LEVEL = 1;
       CREATE ROLE user_role;
       GRANT USAGE ON WAREHOUSE wh TO ROLE user_role`,
    );
    const engine = h.engine("WH");
    engine.execHold = new Promise(() => {});
    const running = h.sql(admin, SELECT);
    await eventually(() => engine.received.length === 1);
    const queued = h.sql(admin, SELECT);
    await new Promise((r) => setTimeout(r, 20));
    await h.createUser(admin, "U");
    await h.ok(admin, "GRANT ROLE user_role TO USER u");
    const u = await h.open("U");
    await h.ok(u, "USE ROLE user_role");
    expect(await errorCode(await h.sql(u, "ALTER WAREHOUSE wh ABORT ALL QUERIES"))).toBe("INSUFFICIENT_PRIVILEGES");
    await h.ok(admin, "ALTER WAREHOUSE wh ABORT ALL QUERIES");
    expect(await errorCode(await running)).toBe("QUERY_CANCELLED");
    expect(await errorCode(await queued)).toBe("QUERY_CANCELLED");
    expect(engine.received.length).toBe(1);
    expect(engine.cancelled).toEqual([engine.received[0]?.query_id]);
    // 中断の後の文は動く。何もないときの ABORT ALL QUERIES は何もしない。
    engine.execHold = undefined;
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    await h.ok(admin, "ALTER WAREHOUSE wh ABORT ALL QUERIES");
    await h.ok(admin, "ALTER WAREHOUSE IF EXISTS none ABORT ALL QUERIES");
    expect(await state(h, admin, "WH")).toBe("STARTED");
  });

  it("エンジンの待ち行列で待てる時間は、照合した版のキューの上限から決める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const engine = h.engine("WH");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(engine.received.at(-1)?.queue_timeout_ms).toBe(0);
    // 枠が空いていて、門の写しが古くても、照合した版の値を渡す。
    await h.ok(admin, "ALTER SESSION SET STATEMENT_QUEUED_TIMEOUT_IN_SECONDS = 30");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    const ms = engine.received.at(-1)?.queue_timeout_ms ?? 0;
    expect(ms).toBeGreaterThan(29_000);
    expect(ms).toBeLessThanOrEqual(30_000);
  });

  it("改名の前に始まった文も、新しい名前の ABORT ALL QUERIES で中断する。同じ名前の別のウェアハウスの文は中断しない", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const before = h.engine("WH");
    before.execHold = new Promise(() => {});
    const running = h.sql(admin, SELECT);
    await eventually(() => before.received.length === 1);
    await h.all(admin, "ALTER WAREHOUSE wh RENAME TO wh2; CREATE WAREHOUSE wh; USE WAREHOUSE wh");
    // 新しい WH は別の門と実体。
    const after = h.engine("WH");
    expect(after).not.toBe(before);
    after.execHold = new Promise(() => {});
    const other = h.sql(admin, SELECT);
    await eventually(() => after.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh2 ABORT ALL QUERIES");
    expect(await errorCode(await running)).toBe("QUERY_CANCELLED");
    expect(before.cancelled).toEqual([before.received[0]?.query_id]);
    await h.ok(admin, "ALTER WAREHOUSE wh ABORT ALL QUERIES");
    expect(await errorCode(await other)).toBe("QUERY_CANCELLED");
  });

  it("自動停止の判断に一度失敗しても、もう一度判断して止める", async () => {
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 60");
    h.link("WH").warehouseFailures = 1;
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(h.link("WH").warehouseFailures).toBe(0);
    expect(h.engine("WH").running).toBe(false);
  });

  it("起動・停止には OPERATE が要る", async () => {
    const { h, admin } = await setup();
    await h.all(
      admin,
      `CREATE WAREHOUSE wh;
       CREATE ROLE user_role;
       GRANT USAGE ON WAREHOUSE wh TO ROLE user_role`,
    );
    await h.createUser(admin, "U");
    await h.ok(admin, "GRANT ROLE user_role TO USER u");
    const u = await h.open("U");
    await h.ok(u, "USE ROLE user_role");
    expect(await errorCode(await h.sql(u, "ALTER WAREHOUSE wh SUSPEND"))).toBe("INSUFFICIENT_PRIVILEGES");
    await h.ok(admin, "GRANT OPERATE ON WAREHOUSE wh TO ROLE user_role");
    await h.ok(u, "ALTER WAREHOUSE wh SUSPEND");
    expect(await state(h, admin, "WH")).toBe("SUSPENDED");
  });
});
