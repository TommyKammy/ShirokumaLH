// Run with LH_TEST=clone bash scripts/gc-contracts.sh.
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";
import { randomBytes } from "node:crypto";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
async function post(path, body, token) {
  const r = await fetch(origin + path, {
    method: "POST",
    headers: { origin, "content-type": "application/json", ...(token ? { authorization: "Bearer " + token } : {}) },
    body: JSON.stringify(body),
  });
  if (!r.ok) throw Error((body.sql ?? path) + " " + (await r.json()).code);
  return r;
}
async function open(user) {
  const { token } = await (await post("/v1/sessions", { user })).json();
  return async (sql, operation_id) => {
    const r = await post("/v1/sql", { sql, operation_id }, token);
    if (sql.startsWith("INSERT")) {
      await r.arrayBuffer();
      return { query: r.headers.get("x-shirokuma-query-id") };
    }
    if (r.headers.get("content-type")?.includes("application/json"))
      return { ...(await r.json()), query: r.headers.get("x-shirokuma-query-id") };
    const table = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
    return Array.from({ length: table.numRows }, (_, row) =>
      table.schema.fields.map((_, i) => {
        const v = table.getChildAt(i).get(row);
        return typeof v === "bigint" ? Number(v) : v;
      }),
    );
  };
}
function operation() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}
const sql = await open("ADMIN");
const run = async (...statements) => {
  for (const q of statements) await sql(q);
};
await run(
  "USE ROLE ACCOUNTADMIN",
  "USE SECONDARY ROLES NONE",
  "CREATE WAREHOUSE CL_WH",
  "USE WAREHOUSE CL_WH",
  "CREATE DATABASE ORIG",
  "CREATE SCHEMA ORIG.S",
  "USE SCHEMA ORIG.S",
  "CREATE TABLE A (id BIGINT, region VARCHAR, secret VARCHAR)",
);
const first = (await sql("INSERT INTO A VALUES (1,'east','aa'), (2,'west','bb')", operation())).query;
const stamp = new Date().toISOString();
await new Promise((resolve) => setTimeout(resolve, 12));
const second = (await sql("INSERT INTO A VALUES (3,'east','cc')", operation())).query;
assert.ok(first && second);
await sql("CREATE TABLE BY_TIME CLONE A AT(TIMESTAMP => '" + stamp + "')");
assert.deepEqual(await sql("SELECT id FROM BY_TIME ORDER BY id"), [[1], [2]]);
const version = "CREATE TABLE ORIG.S.HIST CLONE ORIG.S.A BEFORE(STATEMENT => '" + second + "')";
const op = operation();
await sql(version, op);
await sql(version, op);
await assert.rejects(sql(version.replace("HIST", "OTHER"), op), /OPERATION_ID_CONFLICT/);
assert.deepEqual(await sql("SELECT * FROM HIST ORDER BY id"), [
  [1, "east", "aa"],
  [2, "west", "bb"],
]);
await run(
  "CREATE TABLE EMPTY_CL CLONE A BEFORE(STATEMENT => '" + first + "')",
  "INSERT INTO EMPTY_CL VALUES (5,'east','dd')",
  "ALTER TABLE HIST RENAME COLUMN secret TO new_secret",
  "INSERT INTO HIST VALUES (4,'west','zz')",
  "CREATE TABLE PRE_RENAME CLONE A AT(STATEMENT => '" + first + "')",
  "CREATE TABLE JUST_NOW CLONE A AT(OFFSET => 0)",
);
assert.deepEqual(await sql("SELECT * FROM EMPTY_CL"), [[5, "east", "dd"]]);
assert.deepEqual(await sql("SELECT new_secret FROM HIST ORDER BY id"), [["aa"], ["bb"], ["zz"]]);
assert.deepEqual(await sql("SELECT id FROM A ORDER BY id"), [[1], [2], [3]]);
await run(
  "CREATE SCHEMA ORIG.T",
  "CREATE TABLE ORIG.T.B (id BIGINT)",
  "INSERT INTO ORIG.T.B VALUES (9)",
  "CREATE VIEW ORIG.T.V AS SELECT id FROM ORIG.T.B",
  "CREATE SCHEMA ORIG.C CLONE ORIG.T",
  "CREATE DATABASE OTHER CLONE ORIG",
  "UPDATE ORIG.C.B SET id = 10",
);
assert.deepEqual(await sql("SELECT * FROM ORIG.C.V"), [[10]]);
assert.deepEqual(await sql("SELECT * FROM OTHER.T.B"), [[9]]);
await assert.rejects(sql("CREATE DATABASE BAD CLONE ORIG AT(OFFSET => 0)"), /FEATURE_NOT_SUPPORTED/);
const swap = operation();
for (let i = 0; i < 2; i++) await sql("ALTER TABLE ORIG.C.B SWAP WITH OTHER.T.B", swap);
assert.deepEqual(await sql("SELECT * FROM ORIG.C.B"), [[9]]);
assert.deepEqual(await sql("SELECT * FROM OTHER.T.B"), [[10]]);
await run("ALTER SCHEMA ORIG.T SWAP WITH OTHER.T", "ALTER DATABASE ORIG SWAP WITH OTHER");
assert.deepEqual(await sql("SELECT * FROM OTHER.T.B"), [[10]]);
await run("ALTER DATABASE ORIG SWAP WITH OTHER", "DROP SCHEMA ORIG.T");
assert.ok((await sql("SHOW SCHEMAS HISTORY LIKE 'T' IN DATABASE ORIG")).rows[0].at(-1));
await run("UNDROP SCHEMA ORIG.T", "DROP DATABASE OTHER");
assert.ok((await sql("SHOW DATABASES HISTORY LIKE 'OTHER'")).rows[0].at(-1));
await run("UNDROP DATABASE OTHER", "USE SCHEMA ORIG.S", "DROP TABLE HIST", "CREATE TABLE HIST (replacement BIGINT)");
await assert.rejects(sql("UNDROP TABLE HIST"), /OBJECT_ALREADY_EXISTS/);
assert.equal((await sql("SHOW TABLES HISTORY LIKE 'HIST'")).rows.length, 2);
await run("DROP TABLE HIST", "UNDROP TABLE HIST", "ALTER TABLE HIST RENAME TO REPLACEMENT", "UNDROP TABLE HIST");
assert.deepEqual(await sql("SELECT new_secret FROM HIST ORDER BY id"), [["aa"], ["bb"], ["zz"]]);
await run("ALTER TABLE REPLACEMENT SET DATA_RETENTION_TIME_IN_DAYS=0", "DROP TABLE REPLACEMENT");
await assert.rejects(sql("UNDROP TABLE REPLACEMENT"), /OBJECT_NOT_FOUND/);
assert.equal((await sql("SHOW TABLES HISTORY LIKE 'REPLACEMENT'")).rows.length, 0);
console.log("OK", target, "historical, empty, hierarchy, independent writes, name reuse, atomic cross-database swap");

await run("CREATE TABLE SC_EV (id BIGINT, v VARCHAR)");
const ev = (await sql("INSERT INTO SC_EV VALUES (7,'old')", operation())).query;
const beforeAlter = "AT(TIMESTAMP => '" + new Date().toISOString() + "')";
await new Promise((resolve) => setTimeout(resolve, 12));
await run(
  "ALTER TABLE SC_EV RENAME COLUMN v TO renamed",
  "ALTER TABLE SC_EV ADD COLUMN flag VARCHAR",
  "CREATE MASKING POLICY LATER AS (v VARCHAR) RETURNS VARCHAR -> 'hidden'",
  "ALTER TABLE SC_EV MODIFY COLUMN renamed SET MASKING POLICY LATER",
);
await assert.rejects(sql("CREATE TABLE COLLISION CLONE SC_EV AT(STATEMENT => '" + ev + "')"), /POLICY_VIOLATION/);
await run(
  "ALTER TABLE SC_EV MODIFY COLUMN renamed UNSET MASKING POLICY",
  "CREATE MASKING POLICY EARLY AS (arg VARCHAR) RETURNS VARCHAR -> 'hidden'",
  "ALTER TABLE SC_EV MODIFY COLUMN renamed SET MASKING POLICY EARLY",
  "CREATE TABLE OLD_EV CLONE SC_EV AT(STATEMENT => '" + ev + "')",
);
assert.deepEqual(await sql("SELECT v FROM OLD_EV"), [["hidden"]]);
assert.deepEqual(
  (await sql("DESCRIBE TABLE OLD_EV")).rows.map((r) => r[0]),
  ["ID", "V"],
);
await run("ALTER TABLE SC_EV MODIFY COLUMN flag SET MASKING POLICY LATER");
await assert.rejects(sql("CREATE TABLE MISSING CLONE SC_EV AT(STATEMENT => '" + ev + "')"), /POLICY_VIOLATION/);
await assert.rejects(sql("SELECT id FROM SC_EV " + beforeAlter), /POLICY_VIOLATION/);
await assert.rejects(sql("CREATE TABLE MISSING_TIME CLONE SC_EV " + beforeAlter), /POLICY_VIOLATION/);
await run(
  "CREATE SCHEMA ORIG.D",
  "USE SCHEMA ORIG.S",
  "CREATE TABLE M (who VARCHAR, area VARCHAR)",
  "INSERT INTO M VALUES ('MAKER','east'),('READER','west'),('FUTURE_R','west'),('ACCOUNTADMIN','east'),('ACCOUNTADMIN','west')",
  "CREATE ROW ACCESS POLICY RAP AS (r VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ORIG.S.M m WHERE m.who=CURRENT_ROLE() AND m.area=r)",
  "CREATE MASKING POLICY MP AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE()='MAKER' THEN '***' ELSE v END",
  "ALTER TABLE A ADD ROW ACCESS POLICY RAP ON (region)",
  "ALTER TABLE A MODIFY COLUMN secret SET MASKING POLICY MP",
);
for (const role of ["MAKER", "READER", "FUTURE_R"]) {
  await run(
    "CREATE ROLE " + role,
    "CREATE USER U_" +
      role +
      " EXTERNAL_ID=(ISSUER='https://clone.test' SUBJECT='" +
      role +
      "') DEFAULT_ROLE=" +
      role +
      " DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE " + role + " TO USER U_" + role,
    "GRANT USAGE ON DATABASE ORIG TO ROLE " + role,
    "GRANT USAGE ON SCHEMA ORIG.S TO ROLE " + role,
    "GRANT USAGE ON SCHEMA ORIG.D TO ROLE " + role,
  );
}
await run(
  "GRANT SELECT ON TABLE A TO ROLE MAKER",
  "GRANT SELECT ON TABLE A TO ROLE READER",
  "GRANT CREATE TABLE ON SCHEMA ORIG.D TO ROLE MAKER",
  "GRANT APPLY ON MASKING POLICY MP TO ROLE MAKER",
  "GRANT APPLY ON ROW ACCESS POLICY RAP TO ROLE MAKER",
  "GRANT SELECT ON FUTURE TABLES IN SCHEMA ORIG.D TO ROLE FUTURE_R",
  "ALTER WAREHOUSE CL_WH SUSPEND",
);
const maker = await open("U_MAKER");
const reader = await open("U_READER");
const future = await open("U_FUTURE_R");
await maker("CREATE TABLE ORIG.D.PRIVATE_CL CLONE ORIG.S.A");
await maker("CREATE TABLE ORIG.D.PUBLIC_CL CLONE ORIG.S.A COPY GRANTS");
assert.equal((await sql("SHOW WAREHOUSES LIKE 'CL_WH'")).rows[0][1], "SUSPENDED");
assert.equal((await maker("SHOW TABLES IN SCHEMA ORIG.D")).rows[0][6], "MAKER");
const refs = async () =>
  (await sql("SHOW POLICY REFERENCES FOR POLICY ORIG.S.MP")).rows.filter((r) => r[7] === "INHERITED_BY_CLONE");
const hidden = await refs();
assert.equal(hidden.length, 2);
for (const r of hidden) {
  assert.match(r[2], /^[a-f0-9]{32}$/);
  assert.deepEqual(r.slice(3, 7), [null, null, null, null]);
}
await assert.rejects(
  maker("ALTER TABLE ORIG.D.PUBLIC_CL MODIFY COLUMN secret UNSET MASKING POLICY"),
  /INSUFFICIENT_PRIVILEGES/,
);
await assert.rejects(
  maker("ALTER TABLE ORIG.D.PUBLIC_CL DROP ROW ACCESS POLICY ORIG.S.RAP"),
  /INSUFFICIENT_PRIVILEGES/,
);
await assert.rejects(maker("ALTER TABLE ORIG.D.PUBLIC_CL SWAP WITH ORIG.S.A"), /INSUFFICIENT_PRIVILEGES/);
for (const [role, as] of [
  ["MAKER", maker],
  ["READER", reader],
  ["FUTURE_R", future],
]) {
  await sql("GRANT USAGE ON WAREHOUSE CL_WH TO ROLE " + role);
  await as("USE WAREHOUSE CL_WH");
}
const show = "SELECT id,secret FROM ORIG.D.PUBLIC_CL ORDER BY id";
const priv = show.replace("PUBLIC_CL", "PRIVATE_CL");
await assert.rejects(reader(priv), /OBJECT_NOT_FOUND/);
assert.deepEqual(await future(priv), [[2, "bb"]]);
assert.deepEqual(await future(show), [[2, "bb"]]);
assert.deepEqual(await maker(show), [
  [1, "***"],
  [3, "***"],
]);
assert.deepEqual(await reader(show), [[2, "bb"]]);
await maker("INSERT INTO ORIG.D.PUBLIC_CL VALUES (4,'east','dd')");
assert.deepEqual(await maker(show), [
  [1, "***"],
  [3, "***"],
  [4, "***"],
]);
assert.deepEqual(await reader(show), [[2, "bb"]]);
await run("UPDATE ORIG.S.M SET area='east' WHERE who='READER'");
assert.deepEqual(await reader(show), [
  [1, "aa"],
  [3, "cc"],
  [4, "dd"],
]);
await run("CREATE TABLE ORIG.S.M2 (who VARCHAR, area VARCHAR)", "ALTER TABLE ORIG.S.M SWAP WITH ORIG.S.M2");
assert.deepEqual(await reader(show), [
  [1, "aa"],
  [3, "cc"],
  [4, "dd"],
]);
await run("ALTER TABLE ORIG.S.M SWAP WITH ORIG.S.M2");
await maker("DROP TABLE ORIG.D.PUBLIC_CL");
await maker("DROP TABLE ORIG.D.PRIVATE_CL");
const dropped = await refs();
assert.deepEqual(
  dropped.map((r) => r[2]),
  hidden.map((r) => r[2]),
);
assert.ok(dropped.every((r) => r[8] && r[3] === null));
await run("CREATE SCHEMA ORIG.PROTECTED CLONE ORIG.S", "CREATE DATABASE PROTECTED_DB CLONE ORIG");
for (const scope of ["ORIG.PROTECTED", "PROTECTED_DB.S"]) {
  assert.equal((await sql("SHOW TABLES LIKE 'M' IN SCHEMA " + scope)).rows.length, 0);
  assert.equal((await sql("SHOW MASKING POLICIES IN SCHEMA " + scope)).rows.length, 0);
  assert.deepEqual(await sql("SELECT id FROM " + scope + ".A ORDER BY id"), [[1], [2], [3]]);
}
await run("DROP SCHEMA ORIG.PROTECTED", "DROP DATABASE PROTECTED_DB");
assert.equal((await refs()).filter((r) => r[8]).length, 5);
await run(
  "ALTER TABLE ORIG.S.A MODIFY COLUMN secret UNSET MASKING POLICY",
  "ALTER TABLE ORIG.S.A DROP ROW ACCESS POLICY ORIG.S.RAP",
);
for (const q of [
  "DROP MASKING POLICY ORIG.S.MP",
  "DROP ROW ACCESS POLICY ORIG.S.RAP",
  "DROP TABLE ORIG.S.M",
  "DROP SCHEMA ORIG.S",
  "CREATE OR REPLACE TABLE ORIG.S.M (who VARCHAR, area VARCHAR)",
]) {
  await assert.rejects(sql(q), /OBJECT_HAS_DEPENDENTS/);
}
await maker("UNDROP TABLE ORIG.D.PUBLIC_CL");
assert.deepEqual(await maker(show), [
  [1, "***"],
  [3, "***"],
  [4, "***"],
]);
await run("ALTER MASKING POLICY ORIG.S.MP SET BODY -> 'revised'");
assert.deepEqual(await reader(show), [
  [1, "revised"],
  [3, "revised"],
  [4, "revised"],
]);
await run(
  "CREATE SCHEMA ORIG.READ_SET",
  "CREATE TABLE ORIG.READ_SET.A (id BIGINT)",
  "CREATE TABLE ORIG.READ_SET.B (id BIGINT)",
  "INSERT INTO ORIG.READ_SET.B VALUES (21)",
  "GRANT USAGE ON SCHEMA ORIG.READ_SET TO ROLE MAKER",
  "GRANT CREATE SCHEMA ON DATABASE ORIG TO ROLE MAKER",
  "GRANT SELECT ON TABLE ORIG.READ_SET.A TO ROLE MAKER",
  "GRANT SELECT ON FUTURE TABLES IN SCHEMA ORIG.READ_SET TO ROLE READER",
);
const hierarchical = "CREATE SCHEMA ORIG.FORK CLONE ORIG.READ_SET";
await assert.rejects(maker(hierarchical), /INSUFFICIENT_PRIVILEGES/);
await sql("GRANT SELECT ON TABLE ORIG.READ_SET.B TO ROLE MAKER");
await maker(hierarchical);
const children = (await maker("SHOW TABLES IN SCHEMA ORIG.FORK")).rows;
assert.deepEqual(
  children.map((row) => [row[1], row[6]]),
  [
    ["A", "ACCOUNTADMIN"],
    ["B", "ACCOUNTADMIN"],
  ],
);
assert.equal((await maker("SHOW SCHEMAS LIKE 'FORK' IN DATABASE ORIG")).rows[0][5], "MAKER");
assert.equal((await maker("SHOW FUTURE GRANTS IN SCHEMA ORIG.FORK")).rows.length, 0);
assert.deepEqual(await maker("SELECT * FROM ORIG.FORK.B"), [[21]]);
await run(
  "CREATE TABLE ORIG.READ_SET.C CLONE ORIG.READ_SET.A",
  "CREATE TABLE IF NOT EXISTS ORIG.READ_SET.C CLONE ORIG.READ_SET.B",
);
assert.deepEqual(await sql("SELECT * FROM ORIG.READ_SET.C"), []);
await sql("CREATE OR REPLACE TABLE ORIG.READ_SET.C CLONE ORIG.READ_SET.B");
assert.deepEqual(await sql("SELECT * FROM ORIG.READ_SET.C"), [[21]]);
await run("DROP ROLE MAKER", "UNDROP TABLE ORIG.D.PRIVATE_CL");
assert.equal((await sql("SHOW TABLES IN SCHEMA ORIG.D")).rows.length, 2);
assert.ok((await sql("SHOW TABLES IN SCHEMA ORIG.D")).rows.every((r) => r[6] === "ACCOUNTADMIN"));
console.log(
  "OK",
  target,
  "no warehouse, ownership, COPY/FUTURE grants, policy references, mapping, retention, DROP ROLE",
);

await run("CREATE SCHEMA ORIG.EVOLUTION", "USE SCHEMA ORIG.EVOLUTION");
for (const table of ["POPULATED", "NO_ROWS"]) {
  await sql("CREATE TABLE " + table + " (id BIGINT)");
  const filled = table === "POPULATED";
  const before = filled ? (await sql("INSERT INTO POPULATED VALUES (1)", operation())).query : undefined;
  const oldTime = new Date().toISOString();
  await new Promise((resolve) => setTimeout(resolve, 12));
  await sql("ALTER TABLE " + table + " ADD COLUMN v BIGINT");
  const middle = new Date().toISOString();
  const expected = filled ? [[1, null]] : [];
  assert.deepEqual(await sql("SELECT id,v FROM " + table + " AT(OFFSET => 0)"), expected);
  await sql("CREATE TABLE C_" + table + " CLONE " + table + " AT(OFFSET => 0)");
  assert.deepEqual((await sql("DESC TABLE C_" + table)).rows.map((r) => r[0]), ["ID", "V"]);
  assert.deepEqual(await sql("SELECT id,v FROM C_" + table + " AT(OFFSET => 0)"), expected);
  await sql("ALTER TABLE " + table + " RENAME COLUMN v TO renamed");
  assert.deepEqual(await sql("SELECT id,renamed FROM " + table + " AT(OFFSET => 0)"), expected);
  await sql("CREATE TABLE OLD_" + table + " CLONE " + table + " AT(TIMESTAMP => '" + oldTime + "')");
  assert.deepEqual((await sql("DESC TABLE OLD_" + table)).rows.map((r) => r[0]), ["ID"]);
  // A historical clone keeps the names at that instant. Time Travel projects today's columns.
  await sql("CREATE TABLE MID_" + table + " CLONE " + table + " AT(TIMESTAMP => '" + middle + "')");
  assert.deepEqual(await sql("SELECT id,v FROM MID_" + table), expected);
  const next = (await sql("INSERT INTO " + table + " VALUES (2,9)", operation())).query;
  assert.deepEqual(await sql("SELECT id,renamed FROM " + table + " AT(TIMESTAMP => '" + middle + "')"), expected);
  assert.deepEqual(await sql("SELECT id,renamed FROM " + table + " BEFORE(STATEMENT => '" + next + "')"), expected);
  if (filled) assert.deepEqual(await sql("SELECT * FROM POPULATED AT(STATEMENT => '" + before + "')"), expected);
}
console.log("OK", target, "published schema at ADD, RENAME, empty and populated CLONE, before and after DML");
