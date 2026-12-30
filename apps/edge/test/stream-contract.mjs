// LH_TEST=stream bash scripts/gc-contracts.sh
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

const [port, target, work] = process.argv.slice(2);
const origin = "http://localhost:" + port;
let dropOperation;
let droppedSends = 0;
let inspectBarrier = null;
let heldInspect = null;
const sameOperation = (a, b) =>
  typeof a === "string" && typeof b === "string" &&
  a.replaceAll("-", "").toLowerCase() === b.replaceAll("-", "").toLowerCase();
const proxy = createServer(async (req, res) => {
  const chunks = [];
  for await (const data of req) chunks.push(data);
  const body = Buffer.concat(chunks);
  let msg = {};
  if (req.url.endsWith("/v1/operations/insert") && body.length) {
    try { msg = JSON.parse(body.toString()); } catch { /* opaque */ }
  }
  if (inspectBarrier !== null && msg.stage === "inspect") {
    const waiters = inspectBarrier;
    await new Promise((resolve) => {
      waiters.push(resolve);
      if (waiters.length === 2) {
        inspectBarrier = null;
        for (const release of waiters) release();
      }
    });
  }
  const upstream = await fetch("http://127.0.0.1:18280" + req.url, {
    method: req.method,
    headers: { "content-type": req.headers["content-type"] ?? "application/json" },
    body: body.length ? body : undefined,
  });
  const data = new Uint8Array(await upstream.arrayBuffer());
  if (msg.stage === "send" && dropOperation !== undefined && sameOperation(msg.operation, dropOperation)) {
    assert.equal(JSON.parse(new TextDecoder().decode(data)).kind, "committed");
    dropOperation = undefined;
    droppedSends++;
    res.writeHead(503).end();
    return;
  }
  if (heldInspect !== null && msg.stage === "inspect" && sameOperation(msg.operation, heldInspect.operation)) {
    const held = heldInspect;
    heldInspect = null;
    held.notify();
    await held.release;
  }
  res
    .writeHead(upstream.status, { "content-type": upstream.headers.get("content-type") ?? "application/json" })
    .end(data);
});
await new Promise((resolve) => proxy.listen(18281, "127.0.0.1", resolve));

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
      // The periodic GC may begin immediately after the observed completion; reads
      // rejected by that publication fence are retried until the next completion.
      if (
        r.status === 409 &&
        err.code === "CATALOG_VERSION_CHANGED" &&
        typeof err.message === "string" &&
        err.message.includes("GC publication fence active") &&
        attempt < 40
      ) {
        await sleep(100);
        continue;
      }
      throw Error(err.code + " " + err.message + " " + (body.sql ?? ""));
    }
    return r;
  }
}
async function login(user) {
  const { token } = await (await post("/v1/sessions", { user })).json();
  return async (sql, operation_id) => {
    const r = await post("/v1/sql", { sql, operation_id }, token);
    if (r.headers.get("content-type")?.includes("application/json")) return (await r.json()).rows;
    const t = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
    const rows = Array.from({ length: t.numRows }, (_, i) =>
      t.schema.fields.map((_, j) => {
        const v = t.getChildAt(j).get(i);
        return typeof v === "bigint" ? Number(v) : v;
      }),
    );
    Object.defineProperty(rows, "query", { value: r.headers.get("x-shirokuma-query-id") });
    Object.defineProperty(rows, "operation", { value: r.headers.get("x-shirokuma-operation-id") });
    return rows;
  };
}
const logPath = work && target ? `${work}/${target}` : null;
function gcCount() {
  if (!logPath) return 0;
  try {
    return [...readFileSync(logPath, "utf8").matchAll(/GC completed/g)].length;
  } catch {
    return 0;
  }
}
async function triggerGc() {
  const before = gcCount();
  if (target === "workers") {
    const r = await fetch(origin + "/__scheduled?cron=17+18+*+*+*");
    assert.ok(r.ok, "scheduled event");
  }
  for (let i = 0; i < 240; i++) {
    if (gcCount() > before) return;
    await sleep(250);
  }
  throw Error("no GC report");
}

const admin = await login("ADMIN");
const run = async (...commands) => {
  for (const q of commands) await admin(q);
};
const expectDenied = /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/;
const db = "STREAM_" + Date.now().toString(36).toUpperCase();
await run(
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  "CREATE WAREHOUSE STREAM_WH",
  "USE WAREHOUSE STREAM_WH",
  `CREATE DATABASE ${db}`,
  `CREATE SCHEMA ${db}.S`,
  `USE SCHEMA ${db}.S`,
  "CREATE TABLE SRC (ID BIGINT NOT NULL, V VARCHAR, N BIGINT)",
  "CREATE TABLE DST (ID BIGINT, V VARCHAR, N BIGINT, METADATA$ACTION VARCHAR, METADATA$ISUPDATE BOOLEAN, METADATA$ROW_ID VARCHAR)",
  "INSERT INTO SRC VALUES (1,'a',10),(2,'b',20),(3,'dup',30),(4,'dup',30)",
  "CREATE STREAM S ON TABLE SRC",
  "SELECT SYSTEM$STREAM_HAS_DATA('S')",
);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[false]]);
assert.deepEqual(await admin("SELECT * FROM S ORDER BY ID"), []);

// Existing rows are not part of the first diff; insert/update/delete, duplicates,
// insert-then-delete cancellation, insert-then-update final value, and file rewrite only.
await run(
  "INSERT INTO SRC VALUES (5,'c',50),(6,'dup',30),(7,'gone',70),(8,'late',80)",
  "UPDATE SRC SET V = 'bb', N = 21 WHERE ID = 2",
  "DELETE FROM SRC WHERE ID = 1",
  "UPDATE SRC SET N = 31 WHERE ID = 3",
  "DELETE FROM SRC WHERE ID = 4",
  "DELETE FROM SRC WHERE ID = 7",
  "UPDATE SRC SET N = 81 WHERE ID = 8",
);
const beforeRewrite = await admin(
  "SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S ORDER BY ID, METADATA$ACTION",
);
await run("UPDATE SRC SET N = N");
assert.deepEqual(
  await admin("SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S ORDER BY ID, METADATA$ACTION"),
  beforeRewrite,
  "relocation-only commit must not change the diff",
);
assert.equal(beforeRewrite.length, 9);
assert.deepEqual(beforeRewrite.map((r) => [r[0], r[1], r[2], r[3], r[4]]), [
  [1, "a", 10, "DELETE", false],
  [2, "b", 20, "DELETE", true],
  [2, "bb", 21, "INSERT", true],
  [3, "dup", 30, "DELETE", true],
  [3, "dup", 31, "INSERT", true],
  [4, "dup", 30, "DELETE", false],
  [5, "c", 50, "INSERT", false],
  [6, "dup", 30, "INSERT", false],
  [8, "late", 81, "INSERT", false],
]);
assert.equal(beforeRewrite.find((r) => r[0] === 2 && r[3] === "DELETE")[5], beforeRewrite.find((r) => r[0] === 2 && r[3] === "INSERT")[5]);
assert.notEqual(beforeRewrite.find((r) => r[0] === 3)[5], beforeRewrite.find((r) => r[0] === 6)[5]);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[true]]);
const partial = await admin(
  "SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S WHERE ID IN (2,5,8) ORDER BY ID, METADATA$ACTION",
);
assert.equal(partial.length, 4);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[true]]);

const consume = operation();
const consumed = await admin(
  "INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S WHERE ID IN (2,5,8)",
  consume,
);
assert.deepEqual(consumed, [[4]]);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[false]]);
assert.deepEqual(await admin("SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE FROM DST ORDER BY ID, METADATA$ACTION"), [
  [2, "b", 20, "DELETE", true],
  [2, "bb", 21, "INSERT", true],
  [5, "c", 50, "INSERT", false],
  [8, "late", 81, "INSERT", false],
]);
assert.deepEqual(await admin("SELECT * FROM S"), []);
const replay = await admin(
  "INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S WHERE ID IN (2,5,8)",
  consume,
);
assert.deepEqual(replay, [[4]]);
assert.equal((await admin("SELECT COUNT(*) FROM DST"))[0][0], 4);

// Zero-row consumption still commits a snapshot with evidence and advances the stream.
const beforeZero = (await admin(`SELECT OPERATION, QUERY_ID FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('${db}.S.DST'))`)).length;
const zero = operation();
assert.deepEqual(
  await admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S", zero),
  [[0]],
);
const afterZero = await admin(`SELECT OPERATION, QUERY_ID FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('${db}.S.DST'))`);
assert.equal(afterZero.length, beforeZero + 1);
assert.ok(afterZero.some((r) => r[0] === "INSERT"));
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[false]]);

// An empty table starts with an explicit empty set; zero-row consumption works even on an empty destination.
await run(
  "CREATE TABLE EMPTY_SRC (ID BIGINT)",
  "CREATE TABLE EMPTY_DST (ID BIGINT, A VARCHAR, U BOOLEAN, R VARCHAR)",
  "CREATE STREAM S_EMPTY ON TABLE EMPTY_SRC",
);
assert.deepEqual(await admin("SELECT * FROM S_EMPTY"), []);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S_EMPTY')"), [[false]]);
assert.deepEqual(
  await admin(
    "INSERT INTO EMPTY_DST SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S_EMPTY",
    operation(),
  ),
  [[0]],
);
await run("INSERT INTO EMPTY_SRC VALUES (1)");
const emptyDiff = await admin("SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S_EMPTY");
assert.equal(emptyDiff.length, 1);
assert.deepEqual(emptyDiff[0].slice(0, 3), [1, "INSERT", false]);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S_EMPTY')"), [[true]]);
assert.deepEqual(
  await admin(
    "INSERT INTO EMPTY_DST SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S_EMPTY",
    operation(),
  ),
  [[1]],
);
assert.deepEqual(await admin("SELECT ID, A, U, R FROM EMPTY_DST"), [[1, "INSERT", false, emptyDiff[0][3]]]);
assert.deepEqual(await admin("SELECT * FROM S_EMPTY"), []);
await admin("DROP STREAM S_EMPTY");

// Additive source schema evolution keeps the original start and reads old snapshots with NULLs.
await run(
  "CREATE TABLE EV_SRC (ID BIGINT, V VARCHAR)",
  "INSERT INTO EV_SRC VALUES (1,'old')",
  "CREATE STREAM EV_S ON TABLE EV_SRC",
  "ALTER TABLE EV_SRC ADD COLUMN EXTRA BIGINT",
  "INSERT INTO EV_SRC VALUES (2,'new',7)",
);
const evolved = await admin("SELECT ID, V, EXTRA, METADATA$ACTION, METADATA$ISUPDATE FROM EV_S");
assert.deepEqual(evolved, [[2, "new", 7, "INSERT", false]]);
assert.deepEqual(await admin("SELECT ID FROM EV_S"), [[2]]);
await admin("DROP STREAM EV_S");

// A failed statement releases its reservation and does not consume the interval.
await run("INSERT INTO SRC VALUES (9,'fail',90)");
const bad = operation();
await assert.rejects(
  admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID, 1 FROM S", bad),
  /SYNTAX_ERROR|INVALID_VALUE_FOR_TYPE|FEATURE_NOT_SUPPORTED/,
);
assert.deepEqual(await admin("SELECT ID, METADATA$ACTION FROM S ORDER BY ID"), [[9, "INSERT"]]);
const afterBad = operation();
assert.deepEqual(
  await admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S", afterBad),
  [[1]],
);
assert.deepEqual(await admin("SELECT * FROM S"), []);

// APPEND_ONLY: insertion-time values, once, including later update/delete.
await run("CREATE STREAM SA ON TABLE SRC APPEND_ONLY = TRUE");
assert.deepEqual(await admin("SELECT * FROM SA"), []);
await run(
  "INSERT INTO SRC VALUES (10,'x',1),(11,'keep',2),(12,'z',3)",
  "UPDATE SRC SET V = 'y' WHERE ID = 10",
  "DELETE FROM SRC WHERE ID = 10",
  "UPDATE SRC SET V = 'keep2' WHERE ID = 11",
  "DELETE FROM SRC WHERE ID = 12",
);
const append = await admin("SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE FROM SA ORDER BY ID");
assert.deepEqual(append, [
  [10, "x", 1, "INSERT", false],
  [11, "keep", 2, "INSERT", false],
  [12, "z", 3, "INSERT", false],
]);
assert.deepEqual(await admin("SELECT ID, V FROM SA ORDER BY ID"), append.map((r) => r.slice(0, 2)));
const appendConsume = operation();
assert.deepEqual(
  await admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SA ORDER BY ID", appendConsume),
  [[3]],
);
assert.deepEqual(await admin("SELECT * FROM SA"), []);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('SA')"), [[false]]);
await run("INSERT INTO SRC VALUES (13,'new',13)");
assert.deepEqual(await admin("SELECT ID, V FROM SA ORDER BY ID"), [[13, "new"]]);
await admin("DROP STREAM SA");

// MERGE consumes only its input Stream. Views and CTAS remain unsupported.
await run(
  "CREATE TABLE MERGE_DST (ID BIGINT)",
  "INSERT INTO MERGE_DST VALUES (14),(15)",
  "CREATE STREAM MERGE_INPUT ON TABLE SRC",
  "INSERT INTO SRC VALUES (14,'merge',14)",
);
const consumeMerge = operation();
const mergeSql = "MERGE INTO MERGE_DST USING MERGE_INPUT ON MERGE_DST.ID = MERGE_INPUT.ID WHEN MATCHED THEN DELETE";
await admin(mergeSql, consumeMerge);
assert.deepEqual(await admin("SELECT ID FROM MERGE_DST"), [[15]]);
assert.deepEqual(await admin("SELECT ID FROM MERGE_INPUT"), []);
await run("DROP STREAM MERGE_INPUT", "DROP TABLE MERGE_DST");
await assert.rejects(
  admin("CREATE VIEW STREAM_VIEW AS SELECT * FROM S"),
  /FEATURE_NOT_SUPPORTED|OBJECT_NOT_FOUND/,
);
assert.deepEqual(await admin("SELECT ID FROM S ORDER BY ID"), [[11], [13], [14]]);
await assert.rejects(
  admin("SELECT SHIROKUMA_ROW_ID FROM S"),
  /OBJECT_NOT_FOUND|SYNTAX_ERROR/,
);
await assert.rejects(
  admin("CREATE TABLE STREAM_CTAS AS SELECT * FROM S"),
  /FEATURE_NOT_SUPPORTED/,
);
// A WHERE clause that outputs zero rows still consumes the whole interval.
const beforeFilteredZero = (await admin("SELECT COUNT(*) FROM DST"))[0][0];
assert.deepEqual(
  await admin(
    "INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM S WHERE FALSE",
    operation(),
  ),
  [[0]],
);
assert.equal((await admin("SELECT COUNT(*) FROM DST"))[0][0], beforeFilteredZero);
assert.deepEqual(await admin("SELECT * FROM S"), []);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('S')"), [[false]]);
await admin("DROP STREAM S");

// Stream creation and usage permissions.
await run(
  "CREATE ROLE R_CREATE",
  "CREATE ROLE R_NO_CREATE",
  "CREATE ROLE R_NO_SELECT",
  "CREATE ROLE R_READER",
  `GRANT USAGE ON DATABASE ${db} TO ROLE R_CREATE`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE R_CREATE`,
  `GRANT CREATE STREAM ON SCHEMA ${db}.S TO ROLE R_CREATE`,
  "GRANT SELECT ON TABLE SRC TO ROLE R_CREATE",
  `GRANT USAGE ON DATABASE ${db} TO ROLE R_NO_CREATE`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE R_NO_CREATE`,
  "GRANT SELECT ON TABLE SRC TO ROLE R_NO_CREATE",
  `GRANT USAGE ON DATABASE ${db} TO ROLE R_NO_SELECT`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE R_NO_SELECT`,
  `GRANT CREATE STREAM ON SCHEMA ${db}.S TO ROLE R_NO_SELECT`,
  `GRANT USAGE ON DATABASE ${db} TO ROLE R_READER`,
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE R_READER`,
  "GRANT USAGE ON WAREHOUSE STREAM_WH TO ROLE R_CREATE",
  "GRANT USAGE ON WAREHOUSE STREAM_WH TO ROLE R_NO_CREATE",
  "GRANT USAGE ON WAREHOUSE STREAM_WH TO ROLE R_NO_SELECT",
  "GRANT USAGE ON WAREHOUSE STREAM_WH TO ROLE R_READER",
  "CREATE USER U_CREATE EXTERNAL_ID=(ISSUER='https://stream.test' SUBJECT='create') DEFAULT_ROLE=R_CREATE DEFAULT_SECONDARY_ROLES=()",
  "CREATE USER U_NOCREATE EXTERNAL_ID=(ISSUER='https://stream.test' SUBJECT='nocreate') DEFAULT_ROLE=R_NO_CREATE DEFAULT_SECONDARY_ROLES=()",
  "CREATE USER U_NOSELECT EXTERNAL_ID=(ISSUER='https://stream.test' SUBJECT='noselect') DEFAULT_ROLE=R_NO_SELECT DEFAULT_SECONDARY_ROLES=()",
  "CREATE USER U_READER EXTERNAL_ID=(ISSUER='https://stream.test' SUBJECT='reader') DEFAULT_ROLE=R_READER DEFAULT_SECONDARY_ROLES=()",
  "GRANT ROLE R_CREATE TO USER U_CREATE",
  "GRANT ROLE R_NO_CREATE TO USER U_NOCREATE",
  "GRANT ROLE R_NO_SELECT TO USER U_NOSELECT",
  "GRANT ROLE R_READER TO USER U_READER",
);
const asCreate = await login("U_CREATE");
await asCreate("USE WAREHOUSE STREAM_WH");
await asCreate(`USE SCHEMA ${db}.S`);
await asCreate("CREATE STREAM OWNED ON TABLE SRC");
assert.deepEqual(await asCreate("SELECT ID FROM OWNED ORDER BY ID"), []);
await asCreate("DROP STREAM OWNED");
const asNoCreate = await login("U_NOCREATE");
await asNoCreate("USE WAREHOUSE STREAM_WH");
await asNoCreate(`USE SCHEMA ${db}.S`);
await assert.rejects(asNoCreate("CREATE STREAM BAD ON TABLE SRC"), /INSUFFICIENT_PRIVILEGES/);
const asNoSelect = await login("U_NOSELECT");
await asNoSelect("USE WAREHOUSE STREAM_WH");
await asNoSelect(`USE SCHEMA ${db}.S`);
await assert.rejects(asNoSelect("CREATE STREAM BAD ON TABLE SRC"), expectDenied);

// Source name collision and source rename/recreate identity.
await run(
  "CREATE TABLE COLLIDE (ID BIGINT)",
  "CREATE STREAM COLLIDES ON TABLE SRC",
);
await assert.rejects(admin("CREATE STREAM COLLIDE ON TABLE SRC"), /OBJECT_ALREADY_EXISTS/);
await assert.rejects(admin("CREATE TABLE COLLIDES (ID BIGINT)"), /OBJECT_ALREADY_EXISTS/);
await run("DROP STREAM COLLIDES", "CREATE TABLE R_SRC (ID BIGINT)", "INSERT INTO R_SRC VALUES (1)");
await run("CREATE STREAM R_S ON TABLE R_SRC", "INSERT INTO R_SRC VALUES (2)");
await run("ALTER TABLE R_SRC RENAME TO R_RENAMED");
await admin("INSERT INTO R_RENAMED VALUES (3)");
assert.deepEqual(await admin("SELECT ID FROM R_S ORDER BY ID"), [[2], [3]]);
await run("DROP TABLE R_RENAMED");
await assert.rejects(admin("SELECT ID FROM R_S"), expectDenied);
await run("CREATE TABLE R_RENAMED (ID BIGINT)", "INSERT INTO R_RENAMED VALUES (4)");
await assert.rejects(admin("SELECT ID FROM R_S"), expectDenied);
await run("DROP STREAM R_S");

// Usage permissions on the stream, source and parents.
await run("CREATE STREAM S ON TABLE SRC");
await run("INSERT INTO SRC VALUES (15,'perm',15)");
assert.deepEqual(await admin("SELECT ID FROM S ORDER BY ID"), [[15]]);
const asReader = await login("U_READER");
await asReader("USE WAREHOUSE STREAM_WH");
await asReader(`USE SCHEMA ${db}.S`);
await assert.rejects(asReader("SELECT ID FROM S"), expectDenied);
await admin("GRANT SELECT ON TABLE SRC TO ROLE R_READER");
await assert.rejects(asReader("SELECT ID FROM S"), expectDenied);
await admin("GRANT SELECT ON STREAM S TO ROLE R_READER");
assert.deepEqual(await asReader("SELECT ID FROM S ORDER BY ID"), [[15]]);
await admin("REVOKE SELECT ON TABLE SRC FROM ROLE R_READER");
await assert.rejects(asReader("SELECT ID FROM S"), expectDenied);
await admin("GRANT SELECT ON TABLE SRC TO ROLE R_READER");
await assert.rejects(asReader("DROP STREAM S"), /INSUFFICIENT_PRIVILEGES/);
assert.deepEqual(await admin("SELECT ID FROM S ORDER BY ID"), [[15]]);
await admin("DROP STREAM S");

// Row access and masking apply to both endpoints; invisible side is not revealed.
await run(
  "CREATE TABLE P_SRC (ID BIGINT NOT NULL, REGION VARCHAR, EMAIL VARCHAR)",
  "INSERT INTO P_SRC VALUES (1,'east','e1'),(2,'west','w2'),(5,'east','e5'),(6,'west','w6')",
  "CREATE ROW ACCESS POLICY RAP AS (r VARCHAR) RETURNS BOOLEAN -> IS_ROLE_IN_SESSION('ACCOUNTADMIN') OR r='east'",
  "CREATE MASKING POLICY MP AS (val VARCHAR) RETURNS VARCHAR -> CASE WHEN IS_ROLE_IN_SESSION('ACCOUNTADMIN') THEN val ELSE '***' END",
  "ALTER TABLE P_SRC ADD ROW ACCESS POLICY RAP ON (REGION)",
  "ALTER TABLE P_SRC MODIFY COLUMN EMAIL SET MASKING POLICY MP",
  "CREATE STREAM P_S ON TABLE P_SRC",
  `GRANT USAGE ON SCHEMA ${db}.S TO ROLE R_READER`,
  "GRANT SELECT ON TABLE P_SRC TO ROLE R_READER",
  "GRANT SELECT ON STREAM P_S TO ROLE R_READER",
);
await run(
  "INSERT INTO P_SRC VALUES (3,'east','e3'),(4,'west','w4')",
  "UPDATE P_SRC SET EMAIL='e1new' WHERE ID=1",
  "UPDATE P_SRC SET EMAIL='w2new' WHERE ID=2",
  "UPDATE P_SRC SET REGION='west' WHERE ID=5",
  "UPDATE P_SRC SET REGION='east' WHERE ID=6",
);
const restricted = await asReader("SELECT ID, EMAIL, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM P_S ORDER BY ID, METADATA$ACTION");
assert.deepEqual(restricted.map((r) => [r[0], r[1], r[2], r[3]]), [
  [1, "***", "DELETE", true],
  [1, "***", "INSERT", true],
  [3, "***", "INSERT", false],
  [5, "***", "DELETE", false],
  [6, "***", "INSERT", false],
]);
assert.equal(restricted[0][4], restricted[1][4]);
assert.deepEqual(await asReader("SELECT ID FROM P_S WHERE EMAIL='e1'"), []);
assert.equal((await asReader("SELECT ID FROM P_S WHERE EMAIL='***'")).length, 5);
await assert.rejects(asReader("SELECT SHIROKUMA_ROW_ID FROM P_S"), /OBJECT_NOT_FOUND|SYNTAX_ERROR/);
await admin("DROP STREAM P_S");

// A row access policy backed by a mapping table applies the current mapping to old and new endpoints.
await run(
  "CREATE TABLE MAP_SRC (ID BIGINT NOT NULL, REGION VARCHAR)",
  "INSERT INTO MAP_SRC VALUES (1,'east'),(2,'west')",
  "CREATE TABLE MAP_RULES (ROLE_NAME VARCHAR, REGION VARCHAR)",
  "INSERT INTO MAP_RULES VALUES ('R_READER','west')",
  "CREATE ROW ACCESS POLICY MRAP AS (r VARCHAR) RETURNS BOOLEAN -> CURRENT_ROLE()='ACCOUNTADMIN' OR EXISTS (SELECT 1 FROM MAP_RULES m WHERE m.ROLE_NAME = CURRENT_ROLE() AND m.REGION = r)",
  "ALTER TABLE MAP_SRC ADD ROW ACCESS POLICY MRAP ON (REGION)",
  "CREATE STREAM MAP_S ON TABLE MAP_SRC",
  "UPDATE MAP_SRC SET REGION='west' WHERE ID=1",
  "INSERT INTO MAP_SRC VALUES (3,'west')",
  "GRANT SELECT ON TABLE MAP_SRC TO ROLE R_READER",
  "GRANT SELECT ON STREAM MAP_S TO ROLE R_READER",
);
assert.deepEqual(
  await asReader("SELECT ID, REGION, METADATA$ACTION, METADATA$ISUPDATE FROM MAP_S ORDER BY ID, METADATA$ACTION"),
  [
    [1, "west", "INSERT", false],
    [3, "west", "INSERT", false],
  ],
);
// Changing the mapping now makes the past east value visible and hides the west end value.
await run("UPDATE MAP_RULES SET REGION='east' WHERE ROLE_NAME='R_READER'");
assert.deepEqual(
  await asReader("SELECT ID, REGION, METADATA$ACTION, METADATA$ISUPDATE FROM MAP_S ORDER BY ID, METADATA$ACTION"),
  [[1, "east", "DELETE", false]],
);
await admin("DROP STREAM MAP_S");

// Concurrent consumers into different output tables apply the same interval once.
await run(
  "CREATE STREAM SC ON TABLE SRC",
  "INSERT INTO SRC VALUES (16,'race',16)",
  "CREATE TABLE RACE_A (ID BIGINT, V VARCHAR, N BIGINT, METADATA$ACTION VARCHAR, METADATA$ISUPDATE BOOLEAN, METADATA$ROW_ID VARCHAR)",
  "CREATE TABLE RACE_B (ID BIGINT, V VARCHAR, N BIGINT, METADATA$ACTION VARCHAR, METADATA$ISUPDATE BOOLEAN, METADATA$ROW_ID VARCHAR)",
);
const raceA = operation();
const raceB = operation();
const raceSqlA = "INSERT INTO RACE_A SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SC";
const raceSqlB = "INSERT INTO RACE_B SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SC";
inspectBarrier = [];
const outcomes = await Promise.allSettled([admin(raceSqlA, raceA), admin(raceSqlB, raceB)]);
const raceOk = outcomes.filter((o) => o.status === "fulfilled");
const raceFailed = outcomes.filter((o) => o.status === "rejected");
assert.equal(raceOk.length, 1, JSON.stringify(outcomes.map((o) => o.status === "rejected" ? String(o.reason) : "ok")));
assert.match(String(raceFailed[0].reason), /COMMIT_CONFLICT|CATALOG_VERSION_CHANGED/);
assert.deepEqual(raceOk[0].value, [[1]]);
const raceCount = (await admin("SELECT COUNT(*) FROM RACE_A"))[0][0] +
  (await admin("SELECT COUNT(*) FROM RACE_B"))[0][0];
assert.equal(raceCount, 1);
assert.deepEqual(await admin("SELECT ID FROM SC"), []);
await admin("DROP STREAM SC");

// A delayed plan whose frozen start was already consumed is rejected without overwriting the interval.
await run(
  "CREATE STREAM STALE ON TABLE SRC",
  "INSERT INTO SRC VALUES (20,'stale',20)",
  "CREATE TABLE STALE_A (ID BIGINT, V VARCHAR, N BIGINT, METADATA$ACTION VARCHAR, METADATA$ISUPDATE BOOLEAN, METADATA$ROW_ID VARCHAR)",
  "CREATE TABLE STALE_B (ID BIGINT, V VARCHAR, N BIGINT, METADATA$ACTION VARCHAR, METADATA$ISUPDATE BOOLEAN, METADATA$ROW_ID VARCHAR)",
);
const staleOp = operation();
const freshOp = operation();
const staleSql = "INSERT INTO STALE_A SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM STALE";
const freshSql = "INSERT INTO STALE_B SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM STALE";
let notifyInspect;
const inspectReady = new Promise((resolve) => { notifyInspect = resolve; });
let releaseInspect;
const inspectGate = new Promise((resolve) => { releaseInspect = resolve; });
heldInspect = { operation: staleOp, notify: notifyInspect, release: inspectGate };
const stalePending = admin(staleSql, staleOp);
await inspectReady;
assert.deepEqual(await admin(freshSql, freshOp), [[1]]);
releaseInspect();
await assert.rejects(stalePending, /CATALOG_VERSION_CHANGED/);
assert.equal((await admin("SELECT COUNT(*) FROM STALE_A"))[0][0], 0);
assert.equal((await admin("SELECT COUNT(*) FROM STALE_B"))[0][0], 1);
assert.deepEqual(await admin("SELECT ID FROM STALE"), []);
await admin("DROP STREAM STALE");

// Lost response after the output commit (unknown): reservation stays protected, retry reconciles and advances once.
await run("CREATE STREAM SR ON TABLE SRC", "INSERT INTO SRC VALUES (17,'recover',17)");
const recoverSql = "INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SR";
const recoverOp = operation();
dropOperation = recoverOp;
await assert.rejects(admin(recoverSql, recoverOp), /OPERATION_OUTCOME_UNKNOWN/);
assert.equal(droppedSends, 1);
// A source change while the operation is unresolved belongs to the next interval.
await admin("INSERT INTO SRC VALUES (19,'next',19)");
assert.deepEqual(await admin("SELECT ID FROM SR ORDER BY ID"), [[17], [19]]);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('SR')"), [[true]]);
const blockedOp = operation();
await assert.rejects(admin(recoverSql, blockedOp), /COMMIT_CONFLICT|OPERATION_OUTCOME_UNKNOWN|CATALOG_VERSION_CHANGED/);
assert.equal((await admin("SELECT COUNT(*) FROM DST WHERE ID=17"))[0][0], 1);
const retried = await admin(recoverSql, recoverOp);
assert.deepEqual(retried, [[1]]);
assert.equal((await admin("SELECT COUNT(*) FROM DST WHERE ID=17"))[0][0], 1);
assert.deepEqual(await admin("SELECT ID FROM SR ORDER BY ID"), [[19]]);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('SR')"), [[true]]);
assert.deepEqual(
  await admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SR", operation()),
  [[1]],
);
assert.equal((await admin("SELECT COUNT(*) FROM DST WHERE ID=19"))[0][0], 1);
assert.deepEqual(await admin("SELECT ID FROM SR"), []);
assert.deepEqual(await admin("SELECT SYSTEM$STREAM_HAS_DATA('SR')"), [[false]]);

// DROP during unknown does not bypass protection; admin reconciliation settles the old operation.
await run("CREATE STREAM SD ON TABLE SRC", "INSERT INTO SRC VALUES (18,'drop',18)");
const dropSql = "INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SD";
const dropOp = operation();
dropOperation = dropOp;
await assert.rejects(admin(dropSql, dropOp), /OPERATION_OUTCOME_UNKNOWN/);
await admin("DROP STREAM SD");
await assert.rejects(admin("SELECT ID FROM SD"), expectDenied);
await assert.rejects(
  admin("INSERT INTO DST SELECT ID, V, N, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM SD", operation()),
  /OBJECT_NOT_FOUND|OPERATION_OUTCOME_UNKNOWN|COMMIT_CONFLICT|CATALOG_VERSION_CHANGED/,
);
const adminReconcile = await admin(`ALTER OPERATION '${dropOp}' RECONCILE`);
assert.ok(adminReconcile.some((r) => r[1] === "COMMITTED"), JSON.stringify(adminReconcile));
assert.equal((await admin("SELECT COUNT(*) FROM DST WHERE ID=18"))[0][0], 1);
await admin("DROP STREAM SR");

// Retention: stream snapshots survive DATA_RETENTION = 0 within MAX_DATA_EXTENSION,
// Time Travel stays bounded by DATA_RETENTION, and extension 0 allows expiry.
await run(
  "CREATE TABLE GCSRC (ID BIGINT)",
  "INSERT INTO GCSRC VALUES (1)",
  "ALTER TABLE GCSRC SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "CREATE STREAM GR ON TABLE GCSRC",
  "INSERT INTO GCSRC VALUES (2)",
  "CREATE TABLE GC2 (ID BIGINT, V VARCHAR)",
  "INSERT INTO GC2 VALUES (1,'base')",
  "ALTER TABLE GC2 SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "CREATE STREAM GA ON TABLE GC2 APPEND_ONLY = TRUE",
  "INSERT INTO GC2 VALUES (2,'x'),(3,'keep')",
);
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID FROM GR ORDER BY ID"), [[2]]);
assert.deepEqual(await admin("SELECT ID, V FROM GA ORDER BY ID"), [[2, "x"], [3, "keep"]]);
await run("UPDATE GC2 SET V='x2' WHERE ID=2", "DELETE FROM GC2 WHERE ID=3");
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID, V FROM GA ORDER BY ID"), [[2, "x"], [3, "keep"]]);
await assert.rejects(admin("SELECT * FROM GCSRC AT(OFFSET => -86400)"), /TIME_TRAVEL_DATA_NOT_AVAILABLE/);
await run(
  "ALTER TABLE GCSRC SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 0",
  "ALTER TABLE GC2 SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 0",
);
await sleep(10);
await triggerGc();
await assert.rejects(admin("SELECT ID FROM GR"), /TIME_TRAVEL_DATA_NOT_AVAILABLE/);
await assert.rejects(admin("SELECT ID FROM GA"), /TIME_TRAVEL_DATA_NOT_AVAILABLE/);
await run("DROP STREAM GR", "DROP STREAM GA");

// Multiple streams on one source compose their snapshot pins and consume independently.
await run(
  "CREATE TABLE GCM (ID BIGINT, V VARCHAR)",
  "INSERT INTO GCM VALUES (1,'base')",
  "ALTER TABLE GCM SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "CREATE STREAM GM_NET ON TABLE GCM",
  "INSERT INTO GCM VALUES (2,'before')",
  "CREATE STREAM GM_APP ON TABLE GCM APPEND_ONLY = TRUE",
  "INSERT INTO GCM VALUES (3,'gone')",
  "UPDATE GCM SET V='after' WHERE ID=2",
  "DELETE FROM GCM WHERE ID=3",
  "CREATE TABLE GM_DST (ID BIGINT, V VARCHAR, A VARCHAR, U BOOLEAN, R VARCHAR)",
);
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE FROM GM_NET ORDER BY ID"), [
  [2, "after", "INSERT", false],
]);
assert.deepEqual(await admin("SELECT ID, V FROM GM_APP ORDER BY ID"), [[3, "gone"]]);
assert.deepEqual(
  await admin("INSERT INTO GM_DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM GM_NET", operation()),
  [[1]],
);
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT * FROM GM_NET"), []);
assert.deepEqual(await admin("SELECT ID, V FROM GM_APP ORDER BY ID"), [[3, "gone"]]);
assert.deepEqual(
  await admin("INSERT INTO GM_DST SELECT ID, V, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM GM_APP", operation()),
  [[1]],
);
assert.deepEqual(await admin("SELECT ID, V, A, U FROM GM_DST ORDER BY ID"), [
  [2, "after", "INSERT", false],
  [3, "gone", "INSERT", false],
]);
assert.deepEqual(await admin("SELECT * FROM GM_APP"), []);
await run("DROP STREAM GM_NET", "DROP STREAM GM_APP");

// Regression: a normal stream with an existing start and intermediate snapshots
// survives repeated GC runs (its whole chain must stay contiguous), then consumes once.
await run(
  "CREATE TABLE GCN (ID BIGINT, V VARCHAR)",
  "INSERT INTO GCN VALUES (1,'existing')",
  "ALTER TABLE GCN SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "CREATE STREAM GN ON TABLE GCN",
  "INSERT INTO GCN VALUES (5,'five')",
  "INSERT INTO GCN VALUES (6,'six')",
  "CREATE TABLE GCN_DST (ID BIGINT, A VARCHAR, U BOOLEAN, R VARCHAR)",
);
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID FROM GN ORDER BY ID"), [[5], [6]]);
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID FROM GN ORDER BY ID"), [[5], [6]]);
assert.deepEqual(
  await admin("INSERT INTO GCN_DST SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM GN", operation()),
  [[2]],
);
assert.deepEqual(await admin("SELECT ID, A, U FROM GCN_DST ORDER BY ID"), [
  [5, "INSERT", false],
  [6, "INSERT", false],
]);
assert.deepEqual(await admin("SELECT * FROM GN"), []);
await run("DROP STREAM GN");
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID, V FROM GCN ORDER BY ID"), [
  [1, "existing"],
  [5, "five"],
  [6, "six"],
]);

// Regression: an empty-start normal stream also keeps its continuous interval across repeated GC runs.
await run(
  "CREATE TABLE GCE (ID BIGINT, V VARCHAR)",
  "ALTER TABLE GCE SET DATA_RETENTION_TIME_IN_DAYS = 0",
  "CREATE STREAM GE_N ON TABLE GCE",
  "INSERT INTO GCE VALUES (5,'five')",
  "INSERT INTO GCE VALUES (6,'six')",
  "CREATE TABLE GCE_DST (ID BIGINT, A VARCHAR, U BOOLEAN, R VARCHAR)",
);
await sleep(10);
await triggerGc();
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID FROM GE_N ORDER BY ID"), [[5], [6]]);
assert.deepEqual(
  await admin("INSERT INTO GCE_DST SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM GE_N", operation()),
  [[2]],
);
assert.deepEqual(await admin("SELECT ID, A, U FROM GCE_DST ORDER BY ID"), [
  [5, "INSERT", false],
  [6, "INSERT", false],
]);
assert.deepEqual(await admin("SELECT * FROM GE_N"), []);
await run("DROP STREAM GE_N");
await sleep(10);
await triggerGc();
assert.deepEqual(await admin("SELECT ID, V FROM GCE ORDER BY ID"), [
  [5, "five"],
  [6, "six"],
]);

// Regression: a cloned stream binds to the cloned table UUID and snapshot, so it
// starts empty and sees changes to the new table only.
await run(
  `CREATE SCHEMA ${db}.CL_SRC`,
  `CREATE TABLE ${db}.CL_SRC.T (ID BIGINT)`,
  `INSERT INTO ${db}.CL_SRC.T VALUES (1)`,
  `CREATE STREAM ${db}.CL_SRC.S ON TABLE ${db}.CL_SRC.T`,
  `INSERT INTO ${db}.CL_SRC.T VALUES (2)`,
  `CREATE SCHEMA ${db}.CL_DST CLONE ${db}.CL_SRC`,
);
assert.deepEqual(await admin(`SELECT ID FROM ${db}.CL_DST.S`), []);
await admin(`INSERT INTO ${db}.CL_DST.T VALUES (3)`);
assert.deepEqual(await admin(`SELECT ID FROM ${db}.CL_SRC.S ORDER BY ID`), [[2]]);
assert.deepEqual(await admin(`SELECT ID FROM ${db}.CL_DST.S ORDER BY ID`), [[3]]);
assert.deepEqual(await admin(`SELECT ID FROM ${db}.CL_SRC.T ORDER BY ID`), [[1], [2]]);
assert.deepEqual(await admin(`SELECT ID FROM ${db}.CL_DST.T ORDER BY ID`), [[1], [2], [3]]);

assert.deepEqual(await admin("DROP STREAM IF EXISTS MISSING"), [
  ["Drop statement executed successfully (MISSING already dropped)."],
]);

// 2-09: a lost COMPACT acknowledgement reconciles on retry without a second snapshot or stream change.
await run(
  `USE SCHEMA ${db}.S`,
  "CREATE TABLE MC_SRC (ID BIGINT, V VARCHAR)",
  "INSERT INTO MC_SRC VALUES (1,'a'),(2,'b'),(3,'c')",
  "CREATE STREAM MC_S ON TABLE MC_SRC",
);
const mcBefore = (await admin(`SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('${db}.S.MC_SRC'))`)).length;
const compactOp = operation();
dropOperation = compactOp;
await assert.rejects(admin("ALTER TABLE MC_SRC COMPACT", compactOp), /OPERATION_OUTCOME_UNKNOWN/);
await admin("ALTER TABLE MC_SRC COMPACT", compactOp);
await admin("ALTER TABLE MC_SRC COMPACT", compactOp);
const mcAfter = (await admin(`SELECT QUERY_ID AS Q FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('${db}.S.MC_SRC'))`)).length;
assert.equal(mcAfter, mcBefore + 1, "COMPACT retry must publish exactly one snapshot");
assert.deepEqual(await admin("SELECT ID, V FROM MC_S ORDER BY ID"), []);
proxy.close();
console.log(
  "OK",
  target,
  "stream diff, append-only, zero-row, conflicts, permissions, policies, recovery, retention, compaction",
);
