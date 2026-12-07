// ウェアハウスのライフサイクル（計画1A-03のステップ1。仕様書 §6.3）。状態の正本はカタログで、門が実体を起動・停止し、
// 起きた事実を Account DO に知らせる。`SHOW WAREHOUSES` の `state` が実体を映すことと、制御プレーンの文で
// ウェアハウスが起動しないことを確かめる。
import { describe, expect, it } from "vitest";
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
    const { h, admin } = await setup({ gate: { autoSuspendUnitMs: 1 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_SUSPEND = 60");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    await eventually(async () => (await state(h, admin, "WH")) === "SUSPENDED");
    expect(h.engine("WH").running).toBe(false);
    // 次のクエリで自動起動する。
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    expect(h.engine("WH").starts).toBe(2);
    await h.ok(admin, "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 0");
    expect((await h.sql(admin, SELECT)).status).toBe(200);
    await new Promise((r) => setTimeout(r, 150));
    expect(await state(h, admin, "WH")).toBe("STARTED");
    expect(h.engine("WH").running).toBe(true);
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

  it("削除・改名で前の実体を止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    expect(h.engine("WH").running).toBe(false);
    expect(await state(h, admin, "WH2")).toBe("STARTED");
    expect(h.engine("WH2").running).toBe(true);
    await h.ok(admin, "DROP WAREHOUSE wh2");
    expect(h.engine("WH2").running).toBe(false);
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
    const physical = h.gate("WH").use(() => hold.promise);
    await new Promise((r) => setTimeout(r, 5));
    await h.ok(admin, "DROP WAREHOUSE wh");
    expect(h.engine("WH").running).toBe(true);
    hold.resolve();
    await physical;
    await eventually(() => !h.engine("WH").running);
  });

  it("停止中のウェアハウスへの置き換えも、前の処理が終わってから実体を止める", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    const hold = deferred();
    const physical = h.gate("WH").use(() => hold.promise);
    await new Promise((r) => setTimeout(r, 5));
    await h.ok(admin, "CREATE OR REPLACE WAREHOUSE wh INITIALLY_SUSPENDED = TRUE");
    expect(h.engine("WH").running).toBe(true);
    hold.resolve();
    await physical;
    await eventually(() => !h.engine("WH").running);
    expect(await state(h, admin, "WH")).toBe("SUSPENDED");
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
    const { h, admin } = await setup({ gate: { maxConcurrent: 1 } });
    await h.ok(admin, "CREATE WAREHOUSE wh AUTO_RESUME = FALSE");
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

  it("改名の前の名前で送られた文は、新しい名前に送り直す", async () => {
    const { h, admin } = await setup();
    await h.ok(admin, "CREATE WAREHOUSE wh");
    await h.ok(admin, "USE WAREHOUSE wh");
    expect((await h.sql(admin, SELECT, "WH")).status).toBe(200);
    await h.ok(admin, "ALTER WAREHOUSE wh RENAME TO wh2");
    expect((await h.sql(admin, SELECT, "WH")).status).toBe(200);
    expect(h.engine("WH2").received.length).toBe(1);
    expect(h.engine("WH").running).toBe(false);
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
