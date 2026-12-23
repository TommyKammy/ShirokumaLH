// LH_TEST=metadata bash scripts/gc-contracts.sh
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
async function post(path, body, token) {
  const r = await fetch(origin + path, {
    method: "POST",
    headers: { origin, "content-type": "application/json", ...(token && { authorization: "Bearer " + token }) },
    body: JSON.stringify(body),
  });
  if (!r.ok) {
    const err = await r.json();
    throw Error(err.code + " " + err.message + " " + body.sql);
  }
  return r;
}
async function login(user) {
  const { token } = await (await post("/v1/sessions", { user })).json();
  return async (sql, page_size) => {
    const r = await post("/v1/sql", { sql, page_size }, token);
    const query = r.headers.get("x-shirokuma-query-id");
    assert(query);
    if (r.headers.get("content-type")?.includes("application/json")) {
      const result = await r.json();
      return Object.defineProperties(result.rows, {
        query: { value: query },
        names: { value: result.columns.map((c) => c.name) },
      });
    }
    const t = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
    const rows = Array.from({ length: t.numRows }, (_, i) =>
      t.schema.fields.map((_, j) => {
        const v = t.getChildAt(j).get(i);
        return typeof v === "bigint" ? Number(v) : v;
      }),
    );
    Object.defineProperty(rows, "names", { value: t.schema.fields.map((f) => f.name) });
    Object.defineProperty(rows, "query", { value: query });
    Object.defineProperty(rows, "page", {
      value: async () =>
        fetch(origin + r.headers.get("x-shirokuma-first-page"), { headers: { authorization: "Bearer " + token } }),
    });
    return rows;
  };
}
const admin = await login("ADMIN");
const run = async (...commands) => {
  for (const q of commands) await admin(q);
};
await run(
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  "CREATE WAREHOUSE W",
  "USE WAREHOUSE W",
  "CREATE DATABASE D",
  "CREATE SCHEMA D.S",
  "USE SCHEMA D.S",
  "CREATE SEQUENCE ids START WITH 5 INCREMENT BY 3 COMMENT='batch'",
  "CREATE TABLE T (id BIGINT)",
  "INSERT INTO T VALUES (3),(7),(11)",
);
const snapshots =
  "SELECT OPERATION, USER_NAME, QUERY_ID FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('D.S.T')) ORDER BY COMMITTED_AT DESC";
const changes = await admin(snapshots);
assert.equal(changes.length, 1);
assert.deepEqual(changes[0].slice(0, 2), ["INSERT", "ADMIN"]);
const scan = (id) => "SELECT * FROM TABLE(RESULT_SCAN('" + id + "')) ORDER BY 1";
const first = await admin("SELECT id FROM t ORDER BY id");
assert.deepEqual(await admin("SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID())) ORDER BY 1"), first);
assert.deepEqual(await admin("SELECT id+1 FROM TABLE(RESULT_SCAN('" + first.query + "')) WHERE id>3 ORDER BY 1"), [
  [8],
  [12],
]);
const stats = await admin(
  "SELECT OPERATOR_ID,OPERATOR_TYPE,OUTPUT_ROWS,ELAPSED_NS,SPILL_BYTES FROM TABLE(GET_QUERY_OPERATOR_STATS('" +
    first.query +
    "'))",
);
assert(stats.length > 0);
assert(stats.some(([, op, rows]) => typeof op === "string" && rows === 3));
console.log(target, "operators", stats.length);
const paged = await admin("SELECT id FROM t ORDER BY id", 1);
assert.deepEqual(paged, [[3]]);
await admin("INSERT INTO t VALUES(21)");
assert.deepEqual(await admin(scan(paged.query)), first);
assert.deepEqual(await admin("SELECT id FROM T AT(STATEMENT => '" + changes[0][2] + "') ORDER BY 1"), first);
assert.equal((await admin(snapshots)).length, 2);
assert.deepEqual(
  await admin(
    "SELECT t.id FROM T AT(STATEMENT => '" + changes[0][2] + "') t " +
      "JOIN TABLE(RESULT_SCAN('" + paged.query + "')) s ON t.id=s.id ORDER BY 1",
  ),
  first,
);
assert.deepEqual(
  await admin(
    "SELECT t.id FROM t LEFT JOIN TABLE(RESULT_SCAN('" +
      paged.query +
      "')) AS old_rows ON t.id=old_rows.id WHERE old_rows.id IS NULL",
  ),
  [[21]],
);
const wide = await admin("SELECT REPEAT('a', 2100000) AS txt");
assert.deepEqual(await admin("SELECT LENGTH(txt) FROM TABLE(RESULT_SCAN('" + wide.query + "'))"), [[2100000]]);
const terseCols = await admin("SHOW TERSE COLUMNS IN TABLE T");
assert(terseCols.names.includes("column_name") && !terseCols.names.includes("comment"));
const tables = await admin("SHOW TERSE TABLES");
assert(!tables.names.includes("owner") && tables.names.includes("name"));
assert.deepEqual(await admin('SELECT "name" FROM TABLE(RESULT_SCAN(LAST_QUERY_ID())) WHERE "name"=\'T\''), [["T"]]);
const marker = await admin("SELECT 99");
assert.deepEqual(await admin("SELECT LAST_QUERY_ID()"), [[marker.query]]);
await run(
  "CREATE TABLE DD (id BIGINT NOT NULL, s VARCHAR(23) COMMENT='don''t',CONSTRAINT pk PRIMARY KEY(id)) COMMENT=$$C:\\temp\\new$$",
);
const ddl = async (kind, name, query = admin) => (await query("SELECT GET_DDL('" + kind + "','" + name + "')"))[0][0];
const before = await ddl("TABLE", "DD");
assert.ok(before.includes("C:\\\\temp\\\\new"));
await run("DROP TABLE DD", before);
assert.equal(await ddl("TABLE", "DD"), before);
console.log(target, "DDL", before);
await run(
  "CREATE ROLE R",
  "CREATE USER U EXTERNAL_ID=(ISSUER='https://metadata.test' SUBJECT='user') DEFAULT_ROLE=R DEFAULT_SECONDARY_ROLES=()",
  "GRANT ROLE R TO USER U",
  "GRANT ROLE R TO USER ADMIN",
  ...["USAGE ON WAREHOUSE W", "USAGE ON DATABASE D", "USAGE ON SCHEMA D.S", "SELECT ON TABLE T"].map(
    (g) => "GRANT " + g + " TO ROLE R",
  ),
);
const u = await login("U");
await u("USE WAREHOUSE W");
await u("USE SCHEMA D.S");
assert.deepEqual(
  (await u(snapshots)).map((r) => r[1]),
  [null, null],
);
await assert.rejects(u(snapshots.replace("D.S.T", "D.S.DD")), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
const original = await admin("SELECT * FROM T");
await assert.rejects(u(scan(original.query)), /OBJECT_NOT_FOUND/);
await admin("USE ROLE R");
await assert.rejects(admin(scan(original.query)), /OBJECT_NOT_FOUND/);
await admin("USE ROLE ACCOUNTADMIN");
await run(
  "CREATE TABLE mapping (v BIGINT)",
  "INSERT INTO mapping VALUES(3),(7)",
  "CREATE ROW ACCESS POLICY rp AS (n BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM mapping WHERE v=n)",
  "ALTER TABLE t ADD ROW ACCESS POLICY rp ON (id)",
);
const limited = await u("SELECT id FROM t ORDER BY id", 1);
assert.deepEqual(await u(scan(limited.query)), [[3], [7]]);
assert((await limited.page()).ok);
await admin("DELETE FROM mapping WHERE v=3");
assert.equal((await limited.page()).status, 404);
await assert.rejects(u(scan(limited.query)), /OBJECT_NOT_FOUND/);
assert.deepEqual(await u("SELECT id FROM t"), [[7]]);
console.log(target, "reauthorization passed");
const info = "INFORMATION_SCHEMA.";
const usage = "SHIROKUMA.ACCOUNT_USAGE.";
assert.deepEqual(
  await admin(
    "SELECT REF_ENTITY_NAME, POLICY_KIND FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(POLICY_NAME=>'D.S.RP'))",
  ),
  [["T", "ROW_ACCESS_POLICY"]],
);
assert.deepEqual(
  await admin(
    "SELECT POLICY_NAME, REF_ARG_COLUMN_NAMES FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(REF_ENTITY_NAME=>'T', REF_ENTITY_DOMAIN=>'TABLE'))",
  ),
  [["RP", "ID"]],
);
await assert.rejects(
  u("SELECT * FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(REF_ENTITY_NAME=>'T', REF_ENTITY_DOMAIN=>'TABLE'))"),
  /INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/,
);
await run(
  "CREATE SECURE FUNCTION plus1(n BIGINT) RETURNS BIGINT AS 'n+1'",
  "CREATE SECURE VIEW vv AS SELECT ID FROM DD",
  "CREATE FILE FORMAT ff TYPE=CSV FIELD_DELIMITER='|' SKIP_HEADER=1",
  "CREATE STAGE st FILE_FORMAT=ff",
);
for (const [kind, name] of [
  ["SEQUENCE", "ids"],
  ["FUNCTION", "plus1(BIGINT)"],
  ["VIEW", "vv"],
  ["STAGE", "st"],
]) {
  const text = await ddl(kind, name);
  await run("DROP " + kind + " " + name, text);
  assert.equal(await ddl(kind, name), text);
}
const format = await ddl("FILE FORMAT", "ff");
await run("DROP STAGE st", "DROP FILE FORMAT ff", format);
assert.equal(await ddl("FILE FORMAT", "ff"), format);
await run(
  "CREATE STAGE st FILE_FORMAT=ff",
  "GRANT USAGE ON FUNCTION plus1(BIGINT) TO ROLE R",
  "GRANT SELECT ON VIEW vv TO ROLE R",
);
for (const [expr, expected] of [
  ["SEQUENCE_NAME,START_VALUE,INCREMENT FROM " + info + "SEQUENCES", ["IDS", 5, 3]],
  ["FUNCTION_NAME,IS_SECURE FROM " + info + "FUNCTIONS", ["PLUS1", "YES"]],
  ["STAGE_NAME,STAGE_TYPE FROM " + info + "STAGES", ["ST", "INTERNAL"]],
  ["FILE_FORMAT_NAME,FILE_FORMAT_TYPE FROM " + info + "FILE_FORMATS", ["FF", "CSV"]],
  ["CONSTRAINT_NAME,CONSTRAINT_TYPE FROM " + info + "TABLE_CONSTRAINTS", ["PK", "PRIMARY KEY"]],
  ["GRANTEE FROM " + info + "OBJECT_PRIVILEGES WHERE OBJECT_NAME='T' AND PRIVILEGE_TYPE='SELECT'", ["R"]],
  ["GRANTEE FROM " + info + "USAGE_PRIVILEGES WHERE OBJECT_NAME='PLUS1'", ["R"]],
  ["DATABASE_NAME FROM " + usage + "DATABASES WHERE DATABASE_NAME='D'", ["D"]],
  ["SCHEMA_NAME FROM " + usage + "SCHEMATA WHERE SCHEMA_NAME='S'", ["S"]],
  ["TABLE_NAME FROM " + usage + "TABLES WHERE TABLE_NAME='DD' AND DELETED IS NOT NULL", ["DD"]],
  ["COUNT(*) FROM " + usage + "COLUMNS WHERE TABLE_NAME='DD' AND DELETED IS NOT NULL", [2]],
  ["TABLE_NAME FROM " + usage + "VIEWS WHERE DELETED IS NOT NULL", ["VV"]],
  ["WAREHOUSE_NAME FROM " + usage + "WAREHOUSE_EVENTS_HISTORY WHERE EVENT_NAME='CREATE'", ["W"]],
])
  assert.deepEqual(await admin("SELECT " + expr), [expected], expr);
await run("CREATE SEQUENCE large_ids START WITH 9007199254740993");
assert.deepEqual(
  await admin("SELECT CAST(NEXT_VALUE AS VARCHAR) FROM INFORMATION_SCHEMA.SEQUENCES WHERE SEQUENCE_NAME='LARGE_IDS'"),
  [["9007199254740993"]],
);
const events = await admin("SELECT EVENT_NAME FROM " + usage + "WAREHOUSE_EVENTS_HISTORY");
const runs = await admin("SELECT RUN_TIME_MS FROM " + usage + "WAREHOUSE_METERING_HISTORY");
console.log(target, events, runs);
assert(events.some(([event]) => event === "START") && runs.some(([ms]) => ms > 0));
assert.deepEqual(await u("SELECT FUNCTION_DEFINITION FROM " + info + "FUNCTIONS"), [[null]]);
assert.deepEqual(await u("SELECT TABLE_NAME FROM " + info + "TABLES ORDER BY 1"), [["T"], ["VV"]]);
await assert.rejects(ddl("FUNCTION", "plus1(BIGINT)", u), /OBJECT_NOT_FOUND/);
await assert.rejects(ddl("VIEW", "vv", u), /OBJECT_NOT_FOUND/);
await assert.rejects(u("SELECT * FROM " + usage + "TABLES"), /OBJECT_NOT_FOUND/);
await assert.rejects(u("SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS('" + first.query + "'))"), /OBJECT_NOT_FOUND/);
const plain = await u("SELECT id FROM t");
await run(
  "CREATE MASKING POLICY mp AS (n BIGINT) RETURNS BIGINT -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN n ELSE 0 END",
  "ALTER TABLE t MODIFY COLUMN id SET MASKING POLICY mp",
);
await assert.rejects(u(scan(plain.query)), /OBJECT_NOT_FOUND/);
const masked = await u("SELECT id FROM t");
assert.deepEqual(await u(scan(masked.query)), [[0]]);
assert.deepEqual(
  await admin("SELECT REF_COLUMN_NAME FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(POLICY_NAME=>'MP'))"),
  [["ID"]],
);
await run("ALTER TABLE t MODIFY COLUMN id UNSET MASKING POLICY");
await assert.rejects(u(scan(masked.query)), /OBJECT_NOT_FOUND/);
const maskDefinition = await ddl("MASKING POLICY", "mp");
await run("DROP MASKING POLICY mp", maskDefinition);
assert.equal(await ddl("MASKING POLICY", "mp"), maskDefinition);
const prior = await u("SELECT * FROM t");
await run("REVOKE SELECT ON TABLE t FROM ROLE R");
await assert.rejects(u(scan(prior.query)), /OBJECT_NOT_FOUND/);
await assert.rejects(u(snapshots), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
console.log(target, "metadata passed");
await run(
  "CREATE ROW ACCESS POLICY clock_check AS (k BIGINT) RETURNS BOOLEAN -> CURRENT_TIMESTAMP() IS NOT NULL",
  "ALTER TABLE mapping ADD ROW ACCESS POLICY clock_check ON (v)",
);
const timed = await admin("SELECT v FROM mapping", 1);
assert.deepEqual(timed, [[7]]);
await assert.rejects(admin(scan(timed.query)), /OBJECT_NOT_FOUND/);
await run("ALTER WAREHOUSE w SUSPEND");
for (let i = 0; i < 100; i++) {
  const wh = await admin("SHOW WAREHOUSES");
  if (wh[0][wh.names.indexOf("state")] === "SUSPENDED") break;
  await new Promise((resolve) => setTimeout(resolve, 50));
}
await run("ALTER WAREHOUSE w SET WAREHOUSE_SIZE=SMALL");
const changed = await admin("SELECT EVENT_NAME FROM " + usage + "WAREHOUSE_EVENTS_HISTORY");
assert(
  changed.some(([event]) => event === "STOP") && changed.some(([event]) => event === "RESIZE"),
  JSON.stringify(changed),
);
const closed = await admin(
  "SELECT RUN_TIME_MS FROM " + usage + "WAREHOUSE_METERING_HISTORY WHERE END_TIME IS NOT NULL",
);
assert(closed.some(([ms]) => ms > 0));
console.log(target, "clock, stop, resize and completed intervals passed");

await run(
  "CREATE WAREHOUSE old_wh",
  "USE WAREHOUSE old_wh",
  "SELECT 1",
  "USE WAREHOUSE w",
  "DROP WAREHOUSE old_wh",
);
const oldEvents = "SELECT WAREHOUSE_ID FROM " + usage + "WAREHOUSE_EVENTS_HISTORY WHERE WAREHOUSE_NAME='OLD_WH'";
const started = await admin(oldEvents + " AND EVENT_NAME='START'");
assert.equal(started.length, 1);
let stopped;
for (let i = 0; i < 100; i++) {
  stopped = await admin(oldEvents + " AND EVENT_NAME='STOP'");
  if (stopped.length) break;
  await new Promise((resolve) => setTimeout(resolve, 50));
}
assert.deepEqual(stopped, started);
const finalRun = await admin(
  "SELECT WAREHOUSE_ID FROM " + usage + "WAREHOUSE_METERING_HISTORY WHERE WAREHOUSE_NAME='OLD_WH' AND END_TIME IS NOT NULL",
);
assert.deepEqual(finalRun, started);
console.log(target, "dropped warehouse retains its final interval and stop event");
await import("./result-cache-contract.mjs");
