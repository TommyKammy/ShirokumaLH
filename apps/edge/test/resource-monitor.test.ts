// Resource Monitor（仕様書 §9.13.3、§6）: 集計・共有・日跨ぎ・再プレイ・通知と2段の停止・権限、
// 実時間のタイマーと遅いエンジンでの通常停止／即時停止。
import { describe, expect, it } from "vitest";
import { Harness, deferred, errorCode } from "./harness";

async function eventually(cond: () => boolean | Promise<boolean>, ms = 5_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

async function drain(p: Promise<Response>): Promise<Response> {
  const res = await p;
  await res.arrayBuffer();
  return res;
}

async function monitorRows(h: Harness, token: string, like?: string) {
  const r = await h.ok(token, like ? `SHOW RESOURCE MONITORS LIKE '${like}'` : "SHOW RESOURCE MONITORS");
  const body = (await r.json()) as { columns: { name: string }[]; rows: unknown[][] };
  const at = (name: string) => body.columns.findIndex((c) => c.name === name);
  return body.rows.map((row) => ({
    name: row[at("name")],
    quota: row[at("credit_quota")],
    used: row[at("used_credits")],
    fired: row[at("fired_triggers")],
    notify: row[at("notify_fired")],
    suspend: row[at("suspend_fired")],
    immediate: row[at("suspend_immediate_fired")],
    count: row[at("notification_count")],
    last: row[at("last_notified_on")],
  }));
}

describe("Resource Monitor（仕様書 §9.13.3）", () => {
  it("defines, validates, authorizes, shares and reassigns monitors while running", async () => {
    let now = Date.UTC(2026, 0, 1, 0, 0, 0);
    const h = new Harness({ reconcile: true, clock: () => now, resourceTimer: false });
    const admin = await h.open("ADMIN");
    await h.all(admin, "USE ROLE ACCOUNTADMIN");
    await h.ok(admin, "CREATE WAREHOUSE wh1 AUTO_SUSPEND = 0");
    await h.ok(admin, "CREATE WAREHOUSE wh2 WAREHOUSE_SIZE = SMALL AUTO_SUSPEND = 0");
    await h.ok(admin, "USE WAREHOUSE wh1");

    // Validation errors and unsupported clauses are rejected, not silently ignored.
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 0 TRIGGERS ON 100 PERCENT DO SUSPEND"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 1 TRIGGERS ON 0 PERCENT DO NOTIFY"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND ON 100 PERCENT DO SUSPEND_IMMEDIATE"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND ON 110 PERCENT DO SUSPEND"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY ON 110 PERCENT DO NOTIFY ON 120 PERCENT DO NOTIFY ON 130 PERCENT DO NOTIFY ON 140 PERCENT DO NOTIFY ON 150 PERCENT DO NOTIFY"))).toBe("INVALID_PARAMETER_VALUE");
    expect(await errorCode(await h.sql(admin, "CREATE RESOURCE MONITOR bad WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY FREQUENCY = DAILY"))).toBe("SYNTAX_ERROR");

    await h.ok(
      admin,
      "CREATE RESOURCE MONITOR shared WITH CREDIT_QUOTA = 100 TRIGGERS ON 20 PERCENT DO NOTIFY ON 40 PERCENT DO SUSPEND",
    );
    // IF EXISTS applies only to the warehouse; a missing referenced monitor is still an error.
    expect(await errorCode(await h.sql(admin, "ALTER WAREHOUSE IF EXISTS wh1 SET RESOURCE_MONITOR = absent"))).toBe("OBJECT_NOT_FOUND");
    await h.ok(admin, "ALTER WAREHOUSE IF EXISTS missing SET RESOURCE_MONITOR = shared");
    await h.ok(
      admin,
      "CREATE RESOURCE MONITOR other WITH CREDIT_QUOTA = 100 TRIGGERS ON 50 PERCENT DO NOTIFY",
    );
    await h.ok(admin, "ALTER WAREHOUSE wh1 SET RESOURCE_MONITOR = shared");
    await h.ok(admin, "ALTER WAREHOUSE wh2 SET RESOURCE_MONITOR = shared");

    // Both instances run: XSMALL counts 1 unit/s and SMALL counts 2 units/s on the same monitor.
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    await h.ok(admin, "USE WAREHOUSE wh2");
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    expect(h.engine(h.id("WH1")).running).toBe(true);
    expect(h.engine(h.id("WH2")).running).toBe(true);

    now += 5_000;
    await h.account.resourceTick();
    let shared = (await monitorRows(h, admin, "SHARED"))[0]!;
    expect(shared.used).toBe(15);
    expect(shared.notify).toBe(false);
    expect(shared.suspend).toBe(false);

    now += 2_000;
    await h.account.resourceTick();
    shared = (await monitorRows(h, admin, "SHARED"))[0]!;
    expect(shared.used).toBe(21);
    expect(shared.notify).toBe(true);
    expect(shared.fired).toContain("NOTIFY@20");
    expect(shared.count).toBe(1);
    expect(shared.last).toBe(now * 1000);
    // Repeating the observation does not reissue the notification.
    await h.account.resourceTick();
    expect((await monitorRows(h, admin, "SHARED"))[0]!.count).toBe(1);

    // Reassign while running: the old monitor keeps accumulated usage, the new one starts now.
    await h.ok(admin, "ALTER WAREHOUSE wh1 SET RESOURCE_MONITOR = other");
    now += 3_000;
    await h.account.resourceTick();
    shared = (await monitorRows(h, admin, "SHARED"))[0]!;
    const other = (await monitorRows(h, admin, "OTHER"))[0]!;
    expect(shared.used).toBe(27);
    expect(other.used).toBe(3);
    expect(other.notify).toBe(false);

    // Unassignment freezes the old monitor and keeps counting only the newly assigned warehouse.
    await h.ok(admin, "ALTER WAREHOUSE wh2 UNSET RESOURCE_MONITOR");
    now += 5_000;
    await h.account.resourceTick();
    shared = (await monitorRows(h, admin, "SHARED"))[0]!;
    const other2 = (await monitorRows(h, admin, "OTHER"))[0]!;
    expect(shared.used).toBe(27);
    expect(other2.used).toBe(8);

    // Permissions: SHOW requires OWNERSHIP/MONITOR/MODIFY; creation and assignment/unassignment are ACCOUNTADMIN only.
    await h.createUser(admin, "BOB");
    await h.all(
      admin,
      `CREATE ROLE watcher;
       GRANT ROLE watcher TO USER bob;
       GRANT MONITOR ON RESOURCE MONITOR shared TO ROLE watcher;
       GRANT USAGE ON WAREHOUSE wh1 TO ROLE watcher`,
    );
    const bob = await h.open("BOB");
    await h.ok(bob, "USE ROLE watcher");
    expect((await monitorRows(h, bob)).map((r) => r.name)).toEqual(["SHARED"]);
    expect(await errorCode(await h.sql(bob, "CREATE RESOURCE MONITOR nope WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(bob, "ALTER WAREHOUSE wh1 SET RESOURCE_MONITOR = shared"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(bob, "ALTER WAREHOUSE wh1 UNSET RESOURCE_MONITOR"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(bob, "DROP RESOURCE MONITOR shared"))).toBe("INSUFFICIENT_PRIVILEGES");
    await h.createUser(admin, "NOBODY");
    const nobody = await h.open("NOBODY");
    expect(await monitorRows(h, nobody)).toEqual([]);

    // DROP is refused while assigned; after unassignment DROP works.
    expect(await errorCode(await h.sql(admin, "DROP RESOURCE MONITOR other"))).toBe("OBJECT_HAS_DEPENDENTS");
    await h.ok(admin, "ALTER WAREHOUSE wh1 UNSET RESOURCE_MONITOR");
    await h.ok(admin, "DROP RESOURCE MONITOR other");
    await h.ok(admin, "DROP RESOURCE MONITOR shared");
  }, 15_000);

  it("rolls over at UTC midnight, resets fired state and replays usage and suspension", async () => {
    const day = Date.UTC(2026, 0, 1, 0, 0, 0);
    let now = day + 86_400_000 - 1_500; // 23:59:58.5 UTC
    const h = new Harness({ reconcile: true, clock: () => now, resourceTimer: false });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh AUTO_SUSPEND = 0;
       CREATE RESOURCE MONITOR daily WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO NOTIFY ON 200 PERCENT DO SUSPEND;
       ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily;
       USE WAREHOUSE wh`,
    );
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    const wh = h.id("WH");
    // 1.5s after start (still 2026-01-01 23:59:59.5 UTC): 1s of usage reaches 100% (NOTIFY), not 200% (SUSPEND).
    now = day + 86_400_000 - 500;
    await h.account.resourceTick();
    let row = (await monitorRows(h, admin, "DAILY"))[0]!;
    expect(row.notify).toBe(true);
    expect(row.suspend).toBe(false);
    expect(row.used).toBe(1);
    // Midnight resets today's usage and fired state; the running instance keeps running.
    now = day + 86_400_000;
    await h.account.resourceTick();
    row = (await monitorRows(h, admin, "DAILY"))[0]!;
    expect(row.notify).toBe(false);
    expect(row.used).toBe(0);
    expect(row.count).toBe(1);
    expect((await h.account.warehouse(wh))?.state).toBe("STARTED");
    // 00:00:01 of day 2: the new day's usage fires NOTIFY again.
    now = day + 86_400_000 + 1_000;
    await h.account.resourceTick();
    row = (await monitorRows(h, admin, "DAILY"))[0]!;
    expect(row.notify).toBe(true);
    expect(row.used).toBe(1);
    expect(row.count).toBe(2);
    // Replay from the journal preserves the same usage and notifications.
    h.restartAccount();
    const replayed = (await monitorRows(h, admin, "DAILY"))[0]!;
    expect(replayed).toEqual(row);
    // 200% on day 2 (2 seconds at XSMALL) fires SUSPEND; restart preserves the rejection.
    now += 1_000;
    await h.account.resourceTick();
    await eventually(async () => (await h.account.warehouse(wh))?.state === "SUSPENDED");
    expect(await errorCode(await h.sql(admin, "SELECT 1"))).toBe("RESOURCE_LIMIT_EXCEEDED");
    h.restartAccount();
    expect(await errorCode(await h.sql(admin, "SELECT 1"))).toBe("RESOURCE_LIMIT_EXCEEDED");
    // Unassignment clears the block and normal execution is allowed again.
    await h.ok(admin, "ALTER WAREHOUSE wh UNSET RESOURCE_MONITOR");
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
  }, 15_000);

  it("fires NOTIFY and two-stage SUSPEND from real timers without normal cost limits, even when assigned while running", async () => {
    const h = new Harness({ reconcile: true });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh AUTO_SUSPEND = 0;
       USE WAREHOUSE wh`,
    );
    const engine = h.engine("WH");
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    expect(engine.running).toBe(true);
    // Assign a monitor to a warehouse that was already running, with no account cost limits configured.
    await h.ok(
      admin,
      "CREATE RESOURCE MONITOR timed WITH CREDIT_QUOTA = 2 TRIGGERS ON 25 PERCENT DO NOTIFY ON 100 PERCENT DO SUSPEND",
    );
    await h.ok(admin, "ALTER WAREHOUSE wh SET RESOURCE_MONITOR = timed");
    // Wait a real half second without querying, so only the account timer can record the notification.
    await new Promise((r) => setTimeout(r, 700));
    expect(h.log.entries.some((e) => e.type === "resource_tick")).toBe(true);
    const notified = await monitorRows(h, admin, "TIMED");
    expect(notified[0]?.notify).toBe(true);
    // NOTIFY does not stop the warehouse.
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    // Wait for the remaining part of the 100% (2 second) deadline; the timer must stop the warehouse.
    await new Promise((r) => setTimeout(r, 1_500));
    await eventually(async () => (await h.account.warehouse(h.id("WH")))?.state === "SUSPENDED", 3_000);
    const rejected = await h.sql(admin, "SELECT 1");
    expect(rejected.status).toBe(429);
    expect(await errorCode(rejected)).toBe("RESOURCE_LIMIT_EXCEEDED");
    const shown = (await monitorRows(h, admin, "TIMED"))[0]!;
    expect(shown.notify).toBe(true);
    expect(shown.suspend).toBe(true);
    // Unassignment keeps the control-plane unassign route available and allows resuming.
    await h.ok(admin, "ALTER WAREHOUSE wh UNSET RESOURCE_MONITOR");
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
  }, 15_000);

  it("normal SUSPEND waits for a slow statement to finish, while SUSPEND_IMMEDIATE interrupts it", async () => {
    const h = new Harness({ reconcile: true, gate: { maxConcurrent: 1 } });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh_slow AUTO_SUSPEND = 0 MAX_CONCURRENCY_LEVEL = 1 INITIALLY_SUSPENDED = TRUE;
       CREATE WAREHOUSE wh_stop AUTO_SUSPEND = 0 INITIALLY_SUSPENDED = TRUE;
       CREATE RESOURCE MONITOR later WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND;
       CREATE RESOURCE MONITOR now WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND_IMMEDIATE;
       ALTER WAREHOUSE wh_slow SET RESOURCE_MONITOR = later;
       ALTER WAREHOUSE wh_stop SET RESOURCE_MONITOR = now;
       USE WAREHOUSE wh_slow`,
    );
    const slowId = h.id("WH_SLOW");
    const slow = h.engine(slowId);
    const hold = deferred();
    slow.execHold = hold.promise;
    const running = h.sql(admin, "SELECT 1");
    await eventually(() => slow.received.length === 1);
    // With one concurrent slot, this statement waits in the queue when SUSPEND arrives.
    const queued = h.sql(admin, "SELECT 1");
    await eventually(async () => (await h.account.warehouse(slowId))?.state === "SUSPENDING", 4_000);
    const queuedResponse = await queued;
    expect(queuedResponse.status).toBe(429);
    expect(await errorCode(queuedResponse)).toBe("RESOURCE_LIMIT_EXCEEDED");
    let settled = false;
    void running.then(() => { settled = true; });
    await new Promise((r) => setTimeout(r, 60));
    expect(settled).toBe(false);
    expect(slow.running).toBe(true);
    hold.resolve();
    slow.execHold = undefined;
    const completed = await running;
    expect(completed.status).toBe(200);
    await completed.arrayBuffer();
    await eventually(() => !slow.running);
    await eventually(async () => (await h.account.warehouse(slowId))?.state === "SUSPENDED");
    expect((await h.sql(admin, "SELECT 1")).status).toBe(429);

    // Immediate stop interrupts the slow statement with the Resource Monitor reason.
    await h.ok(admin, "USE WAREHOUSE wh_stop");
    const stopId = h.id("WH_STOP");
    const stop = h.engine(stopId);
    const stopHold = deferred();
    stop.execHold = stopHold.promise;
    const interrupted = h.sql(admin, "SELECT 1");
    await eventually(() => stop.received.length === 1);
    const queryId = stop.received[0]!.query_id!;
    await eventually(() => stop.cancelled.includes(queryId), 4_000);
    const response = await interrupted;
    expect(response.status).toBe(499);
    const body = (await response.json()) as { code: string; message: string };
    expect(body.code).toBe("QUERY_CANCELLED");
    expect(body.message).toContain("resource monitor SUSPEND_IMMEDIATE");
    expect(body.message).not.toContain("ABORT ALL QUERIES");
    stopHold.resolve();
    stop.execHold = undefined;
    await eventually(() => !stop.running);
    await eventually(async () => (await h.account.warehouse(stopId))?.state === "SUSPENDED");
    const rejected = await h.sql(admin, "SELECT 1");
    expect(rejected.status).toBe(429);
    expect(await errorCode(rejected)).toBe("RESOURCE_LIMIT_EXCEEDED");
  }, 20_000);

  it("manual ABORT ALL QUERIES keeps its own cancellation message", async () => {
    const h = new Harness({ reconcile: true });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh_manual AUTO_SUSPEND = 0 INITIALLY_SUSPENDED = TRUE;
       USE WAREHOUSE wh_manual`,
    );
    const engine = h.engine(h.id("WH_MANUAL"));
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, "SELECT 1");
    await eventually(() => engine.received.length === 1);
    await h.ok(admin, "ALTER WAREHOUSE wh_manual ABORT ALL QUERIES");
    const response = await running;
    expect(response.status).toBe(499);
    const body = (await response.json()) as { code: string; message: string };
    expect(body.code).toBe("QUERY_CANCELLED");
    expect(body.message).toContain("ABORT ALL QUERIES");
    expect(body.message).not.toContain("resource monitor");
    hold.resolve();
  }, 15_000);

  it("retries an undelivered stop after journal replay, upgrades while draining, and never cancels after SUSPENDED or unassignment", async () => {
    const t0 = Date.UTC(2026, 0, 2, 12, 0, 0);
    let now = t0;
    const h = new Harness({
      reconcile: true,
      clock: () => now,
      resourceTimer: false,
      gate: { maxConcurrent: 1 },
    });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh_retry AUTO_SUSPEND = 0 INITIALLY_SUSPENDED = TRUE;
       CREATE RESOURCE MONITOR staged WITH CREDIT_QUOTA = 2
         TRIGGERS ON 50 PERCENT DO NOTIFY
                  ON 100 PERCENT DO SUSPEND
                  ON 150 PERCENT DO SUSPEND_IMMEDIATE;
       ALTER WAREHOUSE wh_retry SET RESOURCE_MONITOR = staged;
       USE WAREHOUSE wh_retry`,
    );
    const wh = h.id("WH_RETRY");
    const engine = h.engine(wh);
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, "SELECT 1");
    await eventually(() => engine.received.length === 1);

    // 2.5s: NOTIFY (50%) and SUSPEND (100%) fire; the gate reconcile delivery fails once.
    now = t0 + 2_500;
    h.reconcileFailures = 1;
    const beforeCalls = h.reconcileCalls;
    await h.account.resourceTick();
    expect(h.reconcileCalls - beforeCalls).toBe(1);
    expect((await h.account.warehouse(wh))?.state).toBe("SUSPENDING");
    expect(engine.running).toBe(true);
    let settled = false;
    void running.then(() => { settled = true; });
    await new Promise((r) => setTimeout(r, 60));
    expect(settled).toBe(false);
    let row = (await monitorRows(h, admin, "STAGED"))[0]!;
    expect(row.notify).toBe(true);
    expect(row.suspend).toBe(true);
    expect(row.count).toBe(1);
    const logBefore = h.log.entries.length;

    // Restart/replay derives the pending delivery from the ledger; retry does not duplicate the tick or notification.
    h.restartAccount();
    h.reconcileFailures = 0;
    await h.account.resourceTick();
    expect(h.log.entries.length).toBe(logBefore);
    expect((await monitorRows(h, admin, "STAGED"))[0]!.count).toBe(1);
    expect((await h.account.warehouse(wh))?.state).toBe("SUSPENDING");

    // 3.2s (150%): SUSPEND_IMMEDIATE upgrades while the normal stop is waiting and interrupts the slow query.
    now = t0 + 3_200;
    await h.account.resourceTick();
    const response = await running;
    expect(response.status).toBe(499);
    const body = (await response.json()) as { code: string; message: string };
    expect(body.code).toBe("QUERY_CANCELLED");
    expect(body.message).toContain("resource monitor SUSPEND_IMMEDIATE");
    expect(body.message).not.toContain("ABORT ALL QUERIES");
    await eventually(async () => (await h.account.warehouse(wh))?.state === "SUSPENDED");
    row = (await monitorRows(h, admin, "STAGED"))[0]!;
    expect(row.count).toBe(1);
    expect(row.immediate).toBe(true);
    expect(h.abortCalls.some((call) => call.warehouse === wh && call.reason === "monitor")).toBe(true);
    const abortsAfterStop = h.abortCalls.length;

    // After SUSPENDED and after unassignment, further observations do not cancel anything.
    now += 1_000;
    await h.account.resourceTick();
    expect(h.abortCalls.length).toBe(abortsAfterStop);
    await h.ok(admin, "ALTER WAREHOUSE wh_retry UNSET RESOURCE_MONITOR");
    now += 1_000;
    await h.account.resourceTick();
    expect(h.abortCalls.length).toBe(abortsAfterStop);
    hold.resolve();
  }, 15_000);

  it("retries a failed SUSPEND_IMMEDIATE abort delivery without raising notifications or cancelling after SUSPENDED", async () => {
    const t0 = Date.UTC(2026, 0, 3, 12, 0, 0);
    let now = t0;
    const h = new Harness({
      reconcile: true,
      clock: () => now,
      resourceTimer: false,
    });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh_abort AUTO_SUSPEND = 0 INITIALLY_SUSPENDED = TRUE;
       CREATE RESOURCE MONITOR immediate WITH CREDIT_QUOTA = 1
         TRIGGERS ON 50 PERCENT DO NOTIFY
                  ON 100 PERCENT DO SUSPEND_IMMEDIATE;
       ALTER WAREHOUSE wh_abort SET RESOURCE_MONITOR = immediate;
       USE WAREHOUSE wh_abort`,
    );
    const wh = h.id("WH_ABORT");
    const engine = h.engine(wh);
    const hold = deferred();
    engine.execHold = hold.promise;
    const running = h.sql(admin, "SELECT 1");
    await eventually(() => engine.received.length === 1);

    now = t0 + 1_100;
    h.abortFailures = 1;
    h.reconcileFailures = 1;
    const abortsBefore = h.abortCalls.length;
    await h.account.resourceTick();
    expect(h.abortCalls.slice(abortsBefore)).toEqual([{ warehouse: wh, reason: "monitor" }]);
    expect(engine.running).toBe(true);
    expect((await h.account.warehouse(wh))?.state).toBe("SUSPENDING");
    let settled = false;
    void running.then(() => { settled = true; });
    await new Promise((r) => setTimeout(r, 30));
    expect(settled).toBe(false);

    // The pending abort and stop are delivered on the next observation/tick with the same notification.
    await h.account.resourceTick();
    const response = await running;
    expect(response.status).toBe(499);
    const body = (await response.json()) as { code: string; message: string };
    expect(body.code).toBe("QUERY_CANCELLED");
    expect(body.message).toContain("resource monitor SUSPEND_IMMEDIATE");
    expect(body.message).not.toContain("ABORT ALL QUERIES");
    await eventually(async () => (await h.account.warehouse(wh))?.state === "SUSPENDED");
    const row = (await monitorRows(h, admin, "IMMEDIATE"))[0]!;
    expect(row.notify).toBe(true);
    expect(row.immediate).toBe(true);
    expect(row.count).toBe(1);
    expect(h.abortCalls.filter((call) => call.warehouse === wh && call.reason === "monitor").length).toBe(2);
    const abortsAfter = h.abortCalls.length;
    now += 1_000;
    await h.account.resourceTick();
    expect(h.abortCalls.length).toBe(abortsAfter);
    hold.resolve();
  }, 15_000);

  it("retries a failed SUSPEND delivery on the account timer with a bounded interval", async () => {
    const h = new Harness({ reconcile: true });
    const admin = await h.open("ADMIN");
    await h.all(
      admin,
      `USE ROLE ACCOUNTADMIN;
       CREATE WAREHOUSE wh_timer AUTO_SUSPEND = 0;
       USE WAREHOUSE wh_timer`,
    );
    const wh = h.id("WH_TIMER");
    const engine = h.engine(wh);
    expect((await drain(h.sql(admin, "SELECT 1"))).status).toBe(200);
    expect(engine.running).toBe(true);
    await h.ok(admin, "CREATE RESOURCE MONITOR timer_retry WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND");
    await h.ok(admin, "ALTER WAREHOUSE wh_timer SET RESOURCE_MONITOR = timer_retry");
    // Inject a failure only for the monitor delivery, after the ALTER's own reconcile.
    const before = h.reconcileCalls;
    h.reconcileFailures = 1;
    await eventually(() => h.reconcileCalls > before, 4_000);
    expect(h.reconcileFailures).toBe(0);
    // The failed delivery leaves the warehouse running while the stop stays pending.
    expect(engine.running).toBe(true);
    // Do not poll account.warehouse() here: only the account timer should drive the retry after ~1s.
    await eventually(() => !engine.running, 4_000);
    const attempts = h.reconcileCalls - before;
    expect(attempts).toBeGreaterThanOrEqual(2);
    expect(attempts).toBeLessThanOrEqual(3);
    await eventually(async () => (await h.account.warehouse(wh))?.state === "SUSPENDED", 2_000);
    expect((await h.sql(admin, "SELECT 1")).status).toBe(429);
  }, 15_000);
});
