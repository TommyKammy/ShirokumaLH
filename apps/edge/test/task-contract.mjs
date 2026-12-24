// LH_TEST=task bash scripts/gc-contracts.sh
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { randomBytes } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

const [port, target, work, mode = "main"] = process.argv.slice(2);
const origin = "http://localhost:" + port;
let dropNextInsertSend = false;
let droppedSends = 0;
let holdReconcile = false;
let reconcileWaiters = [];
const proxy = createServer(async (req, res) => {
  const chunks = [];
  for await (const data of req) chunks.push(data);
  const body = Buffer.concat(chunks);
  if (holdReconcile && req.url.endsWith("/v1/operations/reconcile")) {
    await new Promise((resolve) => reconcileWaiters.push(resolve));
  }
  let msg = {};
  if (req.url.endsWith("/v1/operations/insert") && body.length) {
    try { msg = JSON.parse(body.toString()); } catch { /* opaque */ }
  }
  const upstream = await fetch("http://127.0.0.1:18280" + req.url, {
    method: req.method,
    headers: { "content-type": req.headers["content-type"] ?? "application/json" },
    body: body.length ? body : undefined,
  });
  const data = new Uint8Array(await upstream.arrayBuffer());
  if (dropNextInsertSend && msg.stage === "send" && msg.statement === "INSERT") {
    dropNextInsertSend = false;
    const decoded = JSON.parse(new TextDecoder().decode(data));
    assert.equal(decoded.kind, "committed", "the dropped response is after a real commit");
    droppedSends++;
    res.writeHead(503).end();
    return;
  }
  res
    .writeHead(upstream.status, { "content-type": upstream.headers.get("content-type") ?? "application/json" })
    .end(data);
});
if (mode !== "resume") {
  await new Promise((resolve) => proxy.listen(18281, "127.0.0.1", resolve));
}

function operation() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}
async function post(path, body, token) {
  for (let attempt = 0; ; attempt++) {
    const r = await fetch(origin + path, {
      method: "POST",
      headers: { origin, "content-type": "application/json", ...(token && { authorization: "Bearer " + token }) },
      body: JSON.stringify(body),
    });
    if (!r.ok) {
      const text = await r.text();
      let err = { code: String(r.status), message: text };
      try { err = JSON.parse(text); } catch { /* opaque error */ }
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 80
      ) {
        await sleep(100);
        continue;
      }
      throw Error(err.code + " " + err.message + " " + (body.sql ?? ""));
    }
    return r;
  }
}
async function tx(body, token) {
  const r = await post("/v1/sql", body, token);
  if (r.headers.get("content-type")?.includes("application/json")) {
    const j = await r.json();
    return { columns: j.columns.map((c) => c.name), rows: j.rows };
  }
  const t = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
  const rows = Array.from({ length: t.numRows }, (_, i) =>
    t.schema.fields.map((_, j) => {
      const v = t.getChildAt(j).get(i);
      return typeof v === "bigint" ? Number(v) : v;
    }),
  );
  return { columns: t.schema.fields.map((f) => f.name), rows };
}
async function login(user) {
  const { token } = await (await post("/v1/sessions", { user })).json();
  const call = async (sql, operation_id) => (await tx({ sql, ...(operation_id && { operation_id }) }, token)).rows;
  call.token = token;
  call.tx = (sql) => tx({ sql }, token);
  return call;
}
async function waitFor(fn, label, timeoutMs = 25000) {
  const started = Date.now();
  for (;;) {
    const value = await fn();
    if (value) return value;
    if (Date.now() - started > timeoutMs) throw Error("timed out waiting for " + label);
    await sleep(100);
  }
}
async function triggerTaskTick() {
  if (target === "workers") {
    const r = await fetch(origin + "/__scheduled?cron=*+*+*+*+*");
    assert.ok(r.ok, "scheduled event for task");
  }
}

async function waitTaskQueryAudit(user, runId, label = "task audit") {
  let row;
  await waitFor(async () => {
    const rows = await user(
      "SELECT QUERY_ID, OPERATION_ID, USER_NAME, ROLE_NAME, WAREHOUSE_NAME, QUERY_TEXT, EXECUTION_STATUS, ERROR_CODE, PROFILE" +
      " FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + runId + "' AND EXECUTION_STATUS <> 'UNKNOWN'",
    );
    if (rows.length === 0) return false;
    row = rows[0];
    return true;
  }, label, 30000);
  return row;
}

async function waitTaskAccessAudit(user, queryId, label = "task ACCESS_HISTORY") {
  let row;
  await waitFor(async () => {
    const rows = await user(
      "SELECT DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED, OBJECTS_MODIFIED" +
      " FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '" + queryId + "'",
    );
    if (rows.length === 0) return false;
    row = rows[0];
    return true;
  }, label, 30000);
  return row;
}

if (mode === "setup" || mode === "resume") {
  const statePath = `${work}/task-restart-${target}.json`;
  const admin = await login("ADMIN");
  if (mode === "setup") {
    const tag = target.toUpperCase() + "R" + Date.now().toString(36).toUpperCase();
    const wh = "LR_WH_" + tag;
    const db = "LR_DB_" + tag;
    const run = async (...commands) => { for (const q of commands) await admin(q); };
    await run(
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      `CREATE WAREHOUSE ${wh}`,
      "USE WAREHOUSE " + wh,
      `CREATE DATABASE ${db}`,
      `CREATE SCHEMA ${db}.S`,
      `USE SCHEMA ${db}.S`,
      "CREATE TABLE LR_SRC (ID BIGINT NOT NULL, V VARCHAR)",
      "CREATE TABLE LR_DST (ID BIGINT, V VARCHAR, A VARCHAR, U BOOLEAN, R VARCHAR)",
      "CREATE TABLE LR_COUNTS (N BIGINT)",
      "INSERT INTO LR_SRC VALUES (1,'start')",
      "CREATE STREAM LR_CH ON TABLE LR_SRC",
      "INSERT INTO LR_SRC VALUES (2,'recover')",
      "CREATE TASK LR_PARENT WAREHOUSE = " + wh +
        " AS INSERT INTO LR_DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM LR_CH",
      "CREATE TASK LR_CHILD WAREHOUSE = " + wh + " AFTER LR_PARENT AS INSERT INTO LR_COUNTS VALUES (1)",
      "ALTER TASK LR_CHILD RESUME",
    );
    dropNextInsertSend = true;
    holdReconcile = true;
    await admin("EXECUTE TASK LR_PARENT");
    assert.equal(droppedSends, 1);
    const hist = async (name) =>
      (await admin("SELECT NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"))
        .filter((r) => r[0] === name);
    const parent = await hist("LR_PARENT");
    assert.equal(parent.length, 1);
    assert.equal(parent[0][1], "RUNNING");
    assert.deepEqual(await admin("SELECT ID, V FROM LR_DST"), [[2, "recover"]]);
    assert.deepEqual(await admin("SELECT ID FROM LR_CH"), [[2]]);
    assert.equal((await hist("LR_CHILD")).length, 0);
    // An unsettled task has no success audit while its commit is being reconciled.
    const unsettled = await admin(
      "SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + parent[0][2] +
      "' AND EXECUTION_STATUS = 'SUCCESS'",
    );
    assert.equal(unsettled.length, 0, "unsettled task must not emit a success audit");
    writeFileSync(statePath, JSON.stringify({ wh, db, parent: "LR_PARENT", child: "LR_CHILD" }));
    console.log("OK", target, "setup committed output and stopped before offset advance");
    process.exit(0);
  }
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  await admin("USE ROLE ACCOUNTADMIN");
  await admin("USE WAREHOUSE " + state.wh);
  await admin("USE SCHEMA " + state.db + ".S");
  const hist = async (name) =>
    (await admin("SELECT NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"))
      .filter((r) => r[0] === name);
  await triggerTaskTick();
  await waitFor(async () => {
    const h = await hist(state.parent);
    return h.length === 1 && h[0][1] === "SUCCEEDED";
  }, "restarted parent settlement", 30000);
  await waitFor(async () => {
    const h = await hist(state.child);
    return h.length === 1 && h[0][1] === "SUCCEEDED";
  }, "restarted child launch", 30000);
  await triggerTaskTick();
  await triggerTaskTick();
  await sleep(1200);
  assert.deepEqual(await admin("SELECT ID, V FROM LR_DST"), [[2, "recover"]], "output applied once after restart");
  assert.deepEqual(await admin("SELECT ID FROM LR_CH"), [], "stream consumed once after restart");
  assert.deepEqual(await admin("SELECT N FROM LR_COUNTS"), [[1]], "child launched once after restart");
  const restartedParent = await hist(state.parent);
  const restartedChild = await hist(state.child);
  assert.equal(restartedParent.length, 1);
  assert.equal(restartedChild.length, 1);
  for (const [runRow, label, target, column] of [
    [restartedParent[0], "parent", "LR_DST", "ID"],
    [restartedChild[0], "child", "LR_COUNTS", "N"],
  ]) {
    const runId = runRow[2];
    const audit = await waitTaskQueryAudit(admin, runId, `restarted ${label} audit`);
    assert.equal(audit[1], runId, `restarted ${label} audit run identity`);
    assert.equal(audit[6], "SUCCESS", `restarted ${label} audit status`);
    assert.equal(audit[3], "ACCOUNTADMIN", `restarted ${label} audit owner role`);
    assert.equal(audit[4], state.wh, `restarted ${label} audit warehouse`);
    assert.ok(/^[0-9a-f-]{36}$/i.test(audit[0]), `restarted ${label} audit query ID`);
    assert.notEqual(audit[0], runId, `restarted ${label} audit query ID differs from run ID`);
    assert.ok(audit[8].includes('"route":"warehouse"'), `restarted ${label} profile`);
    const access = await waitTaskAccessAudit(admin, audit[0], `restarted ${label} ACCESS_HISTORY`);
    assert.ok(access[2].includes(target) && access[2].includes(`"columnName":"${column}"`),
      `restarted ${label} modified columns recorded`);
    const count = await admin(
      "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + runId + "'",
    );
    assert.equal(Number(count[0][0]), 1, `restarted ${label} audit is not duplicated`);
  }
  console.log("OK", target, "resume after restart: replay, offset and child once, audit with profile");
  if (mode !== "resume") proxy.close();
  process.exit(0);
}

const admin = await login("ADMIN");
const run = async (...commands) => {
  for (const q of commands) await admin(q);
};
const tag = target.toUpperCase() + "_" + Date.now().toString(36).toUpperCase();
const db = "TASK_DB_" + tag;
const wh = "TASK_WH_" + tag;
const cold = "TASK_COLD_" + tag;
await run(
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  `CREATE WAREHOUSE ${wh}`,
  `CREATE WAREHOUSE ${cold} INITIALLY_SUSPENDED = TRUE`,
  "USE WAREHOUSE " + wh,
  `CREATE DATABASE ${db}`,
  `CREATE SCHEMA ${db}.S`,
  `USE SCHEMA ${db}.S`,
);

const history = async (name, user = admin) =>
  (await user("SELECT NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())"))
    .filter((r) => !name || r[0] === name);

// ---- definitions, validation, dependency order ----
await run(
  "CREATE TABLE SRC (ID BIGINT NOT NULL, V VARCHAR)",
  "CREATE TABLE DST (ID BIGINT, V VARCHAR, A VARCHAR, U BOOLEAN, R VARCHAR)",
  "CREATE TABLE COUNTS (N BIGINT)",
  "INSERT INTO SRC VALUES (1,'a')",
  "CREATE STREAM CH ON TABLE SRC",
  "INSERT INTO SRC VALUES (2,'b')",
);
await assert.rejects(admin("CREATE TASK BAD_SCHED WAREHOUSE = " + wh + " SCHEDULE = '60 SECONDS' AS INSERT INTO COUNTS VALUES (1)"), /INVALID_PARAMETER_VALUE|SYNTAX_ERROR/);
await assert.rejects(admin("CREATE TASK BAD_BOTH WAREHOUSE = " + wh + " SCHEDULE = '1 MINUTES' AFTER SRC AS INSERT INTO COUNTS VALUES (1)"), /INVALID_PARAMETER_VALUE|SYNTAX_ERROR/);
await assert.rejects(admin("CREATE TASK BAD_BODY WAREHOUSE = " + wh + " AS SELECT 1"), /FEATURE_NOT_SUPPORTED|SYNTAX_ERROR/);
await assert.rejects(admin("CREATE TASK BAD_MULTI WAREHOUSE = " + wh + " AS INSERT INTO COUNTS VALUES (1); INSERT INTO COUNTS VALUES (2)"), /SYNTAX_ERROR/);
await run(
  "CREATE TASK A_ROOT WAREHOUSE = " + wh + " AS INSERT INTO COUNTS VALUES (1)",
  "CREATE TASK B_CHILD WAREHOUSE = " + wh + " AFTER A_ROOT AS INSERT INTO COUNTS VALUES (2)",
  "CREATE TASK C_GRAND WAREHOUSE = " + wh + " AFTER B_CHILD AS INSERT INTO COUNTS VALUES (3)",
  "ALTER TASK B_CHILD RESUME",
);
await assert.rejects(admin("EXECUTE TASK B_CHILD"), /INVALID_PARAMETER_VALUE|FEATURE_NOT_SUPPORTED/);
await assert.rejects(admin("DROP TASK A_ROOT"), /OBJECT_HAS_DEPENDENTS/);
await assert.rejects(admin("DROP TASK B_CHILD"), /OBJECT_HAS_DEPENDENTS/);
await run("DROP TASK C_GRAND", "DROP TASK B_CHILD", "DROP TASK A_ROOT");

// ---- manual root, AFTER order, suspended child, once per successful parent ----
await run(
  "CREATE TASK T_PARENT WAREHOUSE = " + wh + " AS INSERT INTO DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM CH",
  "CREATE TASK T_CHILD WAREHOUSE = " + wh + " AFTER T_PARENT AS INSERT INTO COUNTS SELECT COUNT(*) FROM DST",
  "CREATE TASK T_CHILD_OFF WAREHOUSE = " + wh + " AFTER T_PARENT AS INSERT INTO COUNTS VALUES (1000)",
  "ALTER TASK T_CHILD RESUME",
  "EXECUTE TASK T_PARENT",
);
assert.deepEqual(await admin("SELECT ID, V, A, U FROM DST ORDER BY ID"), [[2, "b", "INSERT", false]]);
assert.deepEqual(await admin("SELECT N FROM COUNTS"), [[1]]);
let hp = await history("T_PARENT");
let hc = await history("T_CHILD");
assert.equal(hp.length, 1);
assert.equal(hp[0][1], "SUCCEEDED");
assert.equal(hc.length, 1);
assert.equal(hc[0][1], "SUCCEEDED");
assert.equal((await history("T_CHILD_OFF")).length, 0);
assert.deepEqual(await admin("SELECT ID FROM CH"), []);

await run(
  "ALTER TASK T_CHILD_OFF RESUME",
  "INSERT INTO SRC VALUES (3,'c')",
  "EXECUTE TASK T_PARENT",
);
assert.deepEqual(await admin("SELECT ID, V FROM DST ORDER BY ID"), [[2, "b"], [3, "c"]]);
assert.deepEqual(await admin("SELECT N FROM COUNTS ORDER BY N"), [[1], [2], [1000]]);
assert.equal((await history("T_PARENT")).length, 2);
assert.equal((await history("T_CHILD")).length, 2);
assert.equal((await history("T_CHILD_OFF")).length, 1);

// ---- Task audit: profile, owner role, warehouse, stable query, run identity and redaction ----
await run(
  "CREATE TABLE AUD_SRC (ID BIGINT, X VARCHAR)",
  "CREATE TABLE AUD_DST (ID BIGINT, X VARCHAR)",
  "INSERT INTO AUD_SRC VALUES (1, 'AUD_SECRET_LITERAL')",
  "CREATE TASK T_AUDIT WAREHOUSE = " + wh +
    " AS INSERT INTO AUD_DST SELECT ID, X FROM AUD_SRC WHERE X = 'AUD_SECRET_LITERAL'",
  "EXECUTE TASK T_AUDIT",
);
const auditRun = await history("T_AUDIT");
assert.equal(auditRun.length, 1);
assert.equal(auditRun[0][1], "SUCCEEDED");
const auditRunId = auditRun[0][2];
const audit = await waitTaskQueryAudit(admin, auditRunId, "manual task audit");
assert.equal(audit[1], auditRunId, "task audit run identity");
assert.equal(audit[6], "SUCCESS", "task audit status");
assert.equal(audit[7], null, "task audit has no error");
assert.equal(audit[2], "ACCOUNTADMIN", "task audit owner principal");
assert.equal(audit[3], "ACCOUNTADMIN", "task audit owner role");
assert.equal(audit[4], wh, "task audit warehouse");
assert.ok(/^[0-9a-f-]{36}$/i.test(audit[0]), "task audit query ID");
assert.notEqual(audit[0], auditRunId, "task audit query ID is distinct from run ID");
assert.ok(audit[5].includes("INSERT INTO AUD_DST"), "task audit query text");
assert.ok(audit[5].includes("?"), "task SQL literal is redacted");
assert.equal(audit[5].includes("AUD_SECRET_LITERAL"), false, "task SQL literal is not stored");
assert.ok(audit[8].includes('"route":"warehouse"'), "task audit profile is a warehouse profile");
const auditAccess = await waitTaskAccessAudit(admin, audit[0], "manual task ACCESS_HISTORY");
assert.ok((auditAccess[0] + auditAccess[1]).includes("AUD_SRC") &&
  (auditAccess[0] + auditAccess[1]).includes('"columnName":"ID"') &&
  (auditAccess[0] + auditAccess[1]).includes('"columnName":"X"'),
  "task ACCESS_HISTORY records source columns");
assert.ok(auditAccess[2].includes("AUD_DST") && auditAccess[2].includes('"columnName":"ID"') &&
  auditAccess[2].includes('"columnName":"X"'), "task ACCESS_HISTORY records modified columns");
const auditCount = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + auditRunId + "'",
);
assert.equal(Number(auditCount[0][0]), 1, "one task audit per successful execution");
await triggerTaskTick();
await sleep(250);
const afterTickCount = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + auditRunId + "'",
);
assert.equal(Number(afterTickCount[0][0]), 1, "task audit is not duplicated by later ticks");
const auditAccessCount = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '" + audit[0] + "'",
);
assert.equal(Number(auditAccessCount[0][0]), 1, "one task ACCESS_HISTORY row");

// ---- WHEN false: SKIPPED, no stream consumption, warehouse not started ----
await run(
  "CREATE STREAM CH_SKIP ON TABLE SRC",
  "CREATE TASK T_SKIP WAREHOUSE = " + cold +
    " WHEN SYSTEM$STREAM_HAS_DATA('CH_SKIP') AS INSERT INTO DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM CH_SKIP",
  "EXECUTE TASK T_SKIP",
);
assert.equal((await history("T_SKIP"))[0][1], "SKIPPED");
const skippedRunId = (await history("T_SKIP"))[0][2];
const skippedAudit = await admin(
  "SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + skippedRunId + "'",
);
assert.equal(skippedAudit.length, 0, "skipped task has no success audit");
assert.equal((await admin("SHOW WAREHOUSES LIKE '" + cold + "'"))[0][1], "SUSPENDED");
assert.equal((await admin("SELECT COUNT(*) FROM DST"))[0][0], 2);

const writer = await login("ADMIN");
await writer("USE WAREHOUSE " + wh);
await writer("USE SCHEMA " + db + ".S");
await writer("INSERT INTO SRC VALUES (4,'d')");
await admin("EXECUTE TASK T_SKIP");
assert.equal((await history("T_SKIP"))[1][1], "SUCCEEDED");
assert.deepEqual(await admin("SELECT ID, V FROM DST WHERE ID = 4"), [[4, "d"]]);
assert.deepEqual(await admin("SELECT ID FROM CH_SKIP"), []);
await waitFor(async () => (await admin("SHOW WAREHOUSES LIKE '" + cold + "'"))[0][1] !== "SUSPENDED", "cold warehouse started");
await admin("EXECUTE TASK T_SKIP");
assert.equal((await history("T_SKIP"))[2][1], "SKIPPED", "WHEN false after consumption");

// ---- SCHEDULE: first at RESUME + interval, duplicate suppressed, late coalesced ----
// The contract runner sets DEV_TASK_MINUTE_MS=3000; SCHEDULED_TIME arrives as Apache Arrow epoch ms.
const scheduleInterval = 3000;
const scheduledHistory = async () =>
  (
    await admin("SELECT NAME, STATE, RUN_ID, SCHEDULED_TIME FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())")
  ).filter((r) => r[0] === "T_SCHED");
const scheduledDueMs = (row) => Number(row[3]);
await run(
  "CREATE TASK T_SCHED WAREHOUSE = " + wh + " SCHEDULE = '1 MINUTES' AS INSERT INTO COUNTS VALUES (500)",
);
await triggerTaskTick();
await sleep(250);
assert.equal((await history("T_SCHED")).length, 0, "suspended scheduled task does not run");
await admin("ALTER TASK T_SCHED RESUME");
const resumedAt = Date.now();
await triggerTaskTick();
await sleep(700);
assert.equal((await history("T_SCHED")).length, 0, "before the first due time");
await waitFor(async () => Date.now() - resumedAt > scheduleInterval + 300, "schedule due");
await triggerTaskTick();
await waitFor(async () => {
  const h = await history("T_SCHED");
  return h.length === 1 && h[0][1] === "SUCCEEDED";
}, "first scheduled run");
const [firstRun] = await scheduledHistory();
const scheduledRunId = firstRun[2];
const firstDue = scheduledDueMs(firstRun);
const secondDue = firstDue + scheduleInterval;
const missedDue = firstDue + 2 * scheduleInterval;
const nextDue = firstDue + 3 * scheduleInterval;
await triggerTaskTick();
await triggerTaskTick();
await sleep(250);
assert.equal((await history("T_SCHED")).length, 1, "duplicate notification at the same time");
if (target === "workers") {
  // secondDue and missedDue are both overdue; one tick must coalesce them into a run at secondDue.
  const coalesceAt = missedDue + 200;
  if (Date.now() < coalesceAt) await sleep(coalesceAt - Date.now());
  await triggerTaskTick();
  await triggerTaskTick();
  await triggerTaskTick();
  await waitFor(async () => {
    const rows = await scheduledHistory();
    return rows.length >= 2 && rows.every((r) => r[1] === "SUCCEEDED");
  }, "coalesced scheduled run");
  await sleep(250);
  const coalesced = (await scheduledHistory()).map(scheduledDueMs);
  assert.deepEqual(coalesced.filter((t) => t !== nextDue), [firstDue, secondDue],
    "missed intervals are coalesced into one run at the first unprocessed due");
  assert.equal(coalesced.includes(missedDue), false,
    "missed interval does not launch a separate run");
  assert.equal(coalesced.filter((t) => t === nextDue).length <= 1, true,
    "a slow duplicate notification only launches the next legitimate due once");
  const nextAt = nextDue + 200;
  if (Date.now() < nextAt) await sleep(nextAt - Date.now());
  await triggerTaskTick();
  await waitFor(async () => {
    const rows = await scheduledHistory();
    return rows.filter((r) => scheduledDueMs(r) === nextDue).length === 1 &&
      rows.every((r) => r[1] === "SUCCEEDED");
  }, "next scheduled run after coalescing");
  assert.deepEqual((await scheduledHistory()).map(scheduledDueMs), [firstDue, secondDue, nextDue],
    "next legitimate due runs once with no skipped or repeated due");
} else {
  const nativeWaitUntil = missedDue + 1500;
  if (Date.now() < nativeWaitUntil) await sleep(nativeWaitUntil - Date.now());
  await waitFor(async () => {
    const h = await history("T_SCHED");
    return h.length >= 2 && h.every((r) => r[1] === "SUCCEEDED");
  }, "native tokio scheduled runs");
}
let scheduledRuns = [];
await waitFor(async () => {
  scheduledRuns = await scheduledHistory();
  return scheduledRuns.length >= 2 && scheduledRuns.every((r) => r[1] === "SUCCEEDED");
}, "scheduled runs settled");
const scheduledDue = scheduledRuns.map((r) => String(r[3]));
assert.equal(new Set(scheduledDue).size, scheduledDue.length,
  "missed runs do not duplicate or overlap a scheduled due time");
await run("ALTER TASK T_SCHED SUSPEND");
const beforeSuspend = (await history("T_SCHED")).length;
await triggerTaskTick();
await sleep(3500);
assert.equal((await history("T_SCHED")).length, beforeSuspend, "SUSPEND stops new automatic launches");
const scheduledAudit = await waitTaskQueryAudit(admin, scheduledRunId, "scheduled task audit");
assert.equal(scheduledAudit[1], scheduledRunId, "scheduled task audit run identity");
assert.equal(scheduledAudit[6], "SUCCESS", "scheduled task audit status");
assert.equal(scheduledAudit[3], "ACCOUNTADMIN", "scheduled task audit owner role");
assert.equal(scheduledAudit[4], wh, "scheduled task audit warehouse");
assert.ok(scheduledAudit[5].includes("VALUES (?)") && !scheduledAudit[5].includes("500"),
  "scheduled task audit redacts SQL literals");
assert.notEqual(scheduledAudit[0], scheduledRunId, "scheduled task query ID is distinct from run ID");
const scheduledAccess = await waitTaskAccessAudit(admin, scheduledAudit[0], "scheduled task ACCESS_HISTORY");
assert.ok(scheduledAccess[2].includes("COUNTS") && scheduledAccess[2].includes('"columnName":"N"'),
  "scheduled task ACCESS_HISTORY records modified columns");
const scheduledAuditCount = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + scheduledRunId + "'",
);
assert.equal(Number(scheduledAuditCount[0][0]), 1, "one audit per scheduled execution");
await run("DROP TASK T_SCHED");

// ---- different roles, owner-role permissions, history visibility ----
const role = "TASK_OWN_" + tag;
const user = "TASK_U_" + tag;
await run(
  "CREATE TABLE P_SRC (ID BIGINT NOT NULL, V VARCHAR)",
  "CREATE TABLE P_DST (ID BIGINT, V VARCHAR, A VARCHAR, U BOOLEAN, R VARCHAR)",
  "CREATE TABLE P_COUNTS (N BIGINT)",
  "INSERT INTO P_SRC VALUES (1,'x')",
  "CREATE STREAM P_CH ON TABLE P_SRC",
  "INSERT INTO P_SRC VALUES (2,'y')",
  `CREATE ROLE ${role}`,
  `GRANT EXECUTE TASK ON ACCOUNT TO ROLE ${role}`,
  `GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${role}`,
  `GRANT USAGE ON DATABASE ${db} TO ROLE ${role}`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${role}`,
  `GRANT CREATE TASK ON SCHEMA ${db}.S TO ROLE ${role}`,
  `GRANT SELECT, INSERT ON TABLE P_SRC TO ROLE ${role}`,
  `GRANT SELECT, INSERT ON TABLE P_DST TO ROLE ${role}`,
  `GRANT SELECT, INSERT ON TABLE P_COUNTS TO ROLE ${role}`,
  `GRANT SELECT ON STREAM P_CH TO ROLE ${role}`,
  `CREATE USER ${user} EXTERNAL_ID=(ISSUER='https://task.test' SUBJECT='own-${tag}') DEFAULT_ROLE=${role} DEFAULT_SECONDARY_ROLES=()`,
  `GRANT ROLE ${role} TO USER ${user}`,
);
const asOwner = await login(user);
await asOwner("USE WAREHOUSE " + wh);
await asOwner(`USE SCHEMA ${db}.S`);
await asOwner("CREATE TASK P_T WAREHOUSE = " + wh + " AS INSERT INTO P_DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM P_CH");
await asOwner("CREATE TASK P_C WAREHOUSE = " + wh + " AFTER P_T AS INSERT INTO P_COUNTS SELECT COUNT(*) FROM P_DST");
await asOwner("ALTER TASK P_C RESUME");
await asOwner("EXECUTE TASK P_T");
assert.deepEqual(await admin("SELECT ID, V FROM P_DST"), [[2, "y"]]);
assert.deepEqual(await admin("SELECT N FROM P_COUNTS"), [[1]]);
assert.equal((await history("P_T", asOwner)).length, 1);
assert.equal((await history("P_T", asOwner))[0][1], "SUCCEEDED");

const noneRole = "TASK_NONE_" + tag;
const noneUser = "TASK_UN_" + tag;
await run(
  `CREATE ROLE ${noneRole}`,
  `GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${noneRole}`,
  `CREATE USER ${noneUser} EXTERNAL_ID=(ISSUER='https://task.test' SUBJECT='none-${tag}') DEFAULT_ROLE=${noneRole} DEFAULT_SECONDARY_ROLES=()`,
  `GRANT ROLE ${noneRole} TO USER ${noneUser}`,
);
const asNone = await login(noneUser);
await asNone("USE WAREHOUSE " + wh);
assert.equal((await history(null, asNone)).length, 0, "unprivileged history is empty");

const obsRole = "TASK_OBS_" + tag;
const obsUser = "TASK_UO_" + tag;
await run(
  `CREATE ROLE ${obsRole}`,
  `GRANT USAGE ON WAREHOUSE ${wh} TO ROLE ${obsRole}`,
  `GRANT USAGE ON DATABASE ${db} TO ROLE ${obsRole}`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE ${obsRole}`,
  `GRANT OPERATE ON TASK P_T TO ROLE ${obsRole}`,
  `CREATE USER ${obsUser} EXTERNAL_ID=(ISSUER='https://task.test' SUBJECT='obs-${tag}') DEFAULT_ROLE=${obsRole} DEFAULT_SECONDARY_ROLES=()`,
  `GRANT ROLE ${obsRole} TO USER ${obsUser}`,
);
const asObs = await login(obsUser);
await asObs("USE WAREHOUSE " + wh);
const obsHistory = await asObs.tx("SELECT * FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())");
assert.ok(obsHistory.rows.length > 0);
assert.ok(obsHistory.rows.every((r) => r[0] === "P_T"));
assert.ok(!obsHistory.columns.some((c) => /QUERY_TEXT|RESULT|BODY/.test(c)), "history metadata has no SQL body or result");

// Revoking the owner role's EXECUTE TASK fails the next run and records it without moving output/stream.
await run(`REVOKE EXECUTE TASK ON ACCOUNT FROM ROLE ${role}`, "INSERT INTO P_SRC VALUES (3,'z')");
await asOwner("EXECUTE TASK P_T");
const failed = (await history("P_T", asOwner)).at(-1);
assert.equal(failed[1], "FAILED");
assert.equal(failed[3], "INSUFFICIENT_PRIVILEGES");
const failedAudit = await waitTaskQueryAudit(admin, failed[2], "failed task audit");
assert.equal(failedAudit[1], failed[2], "failed task audit run identity");
assert.equal(failedAudit[6], "FAIL", "failed task is not a false success");
assert.equal(failedAudit[7], "INSUFFICIENT_PRIVILEGES", "failed task error code");
assert.equal(failedAudit[3], role, "failed task keeps the owner role");
assert.equal(failedAudit[4], wh, "failed task warehouse");
const failedSuccess = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID = '" + failed[2] +
  "' AND EXECUTION_STATUS = 'SUCCESS'",
);
assert.equal(Number(failedSuccess[0][0]), 0, "failed task has no success audit");
const failedAccess = await admin(
  "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '" + failedAudit[0] + "'",
);
assert.equal(Number(failedAccess[0][0]), 0, "failed task has no access profile row");
assert.equal((await admin("SELECT COUNT(*) FROM P_DST"))[0][0], 1);
assert.deepEqual(await admin("SELECT ID FROM P_CH"), [[3]]);
await run(`GRANT EXECUTE TASK ON ACCOUNT TO ROLE ${role}`);
await asOwner("EXECUTE TASK P_T");
assert.equal((await history("P_T", asOwner)).at(-1)[1], "SUCCEEDED");
assert.deepEqual(await admin("SELECT ID, V FROM P_DST ORDER BY ID"), [[2, "y"], [3, "z"]]);
assert.deepEqual(await admin("SELECT ID FROM P_CH"), []);

await asOwner("DROP TASK P_C");
await asOwner("DROP TASK P_T");
assert.ok((await history("P_T", asOwner)).length >= 2, "history survives DROP TASK");

// ---- lost response after commit, reconcile and resume without double apply ----
await run(
  "CREATE TABLE L_SRC (ID BIGINT NOT NULL, V VARCHAR)",
  "CREATE TABLE L_DST (ID BIGINT, V VARCHAR, A VARCHAR, U BOOLEAN, R VARCHAR)",
  "CREATE TABLE L_COUNTS (N BIGINT)",
  "INSERT INTO L_SRC VALUES (1,'start')",
  "CREATE STREAM L_CH ON TABLE L_SRC",
  "INSERT INTO L_SRC VALUES (2,'recover')",
  "CREATE TASK L_PARENT WAREHOUSE = " + wh + " AS INSERT INTO L_DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM L_CH",
  "CREATE TASK L_CHILD WAREHOUSE = " + wh + " AFTER L_PARENT AS INSERT INTO L_COUNTS VALUES (1)",
  "ALTER TASK L_CHILD RESUME",
);
dropNextInsertSend = true;
holdReconcile = true;
await admin("EXECUTE TASK L_PARENT");
assert.equal(droppedSends, 1);
const running = await history("L_PARENT");
assert.equal(running.length, 1);
assert.equal(running[0][1], "RUNNING");
assert.deepEqual(await admin("SELECT ID, V FROM L_DST"), [[2, "recover"]]);
assert.deepEqual(await admin("SELECT ID FROM L_CH"), [[2]], "offset is still protected while unknown");
assert.equal((await history("L_CHILD")).length, 0, "child waits for confirmed parent success");
holdReconcile = false;
for (const release of reconcileWaiters.splice(0)) release();

await triggerTaskTick();
await waitFor(async () => (await history("L_PARENT"))[0][1] === "SUCCEEDED", "parent reconciled", 30000);
await waitFor(async () => (await history("L_CHILD")).length === 1 && (await history("L_CHILD"))[0][1] === "SUCCEEDED", "child after reconcile", 30000);
await triggerTaskTick();
await sleep(400);
await triggerTaskTick();
assert.deepEqual(await admin("SELECT ID, V FROM L_DST"), [[2, "recover"]], "output applied once");
assert.deepEqual(await admin("SELECT N FROM L_COUNTS"), [[1]], "child launched once");
assert.deepEqual(await admin("SELECT ID FROM L_CH"), []);
assert.equal((await history("L_PARENT")).length, 1);
assert.equal((await history("L_CHILD")).length, 1);

if (mode !== "resume") proxy.close();
console.log("OK", target, "task schedule, AFTER order, WHEN skipped/zero-start, permissions/history, recovery");
