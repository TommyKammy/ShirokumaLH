// LH_TEST=routines bash scripts/gc-contracts.sh
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";

const [port, target] = process.argv.slice(2);
const origin = "http://localhost:" + port;
function operation() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}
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
  return async (sql, operation_id) => {
    const r = await post("/v1/sql", { sql, operation_id }, token);
    if (r.headers.get("content-type")?.includes("application/json")) return (await r.json()).rows;
    const t = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
    if (operation_id) assert.equal(r.headers.get("x-shirokuma-operation-id"), operation_id);
    const rows = Array.from({ length: t.numRows }, (_, i) =>
      t.schema.fields.map((_, j) => {
        const v = t.getChildAt(j).get(i);
        return typeof v === "bigint" ? Number(v) : v;
      }),
    );
    Object.defineProperty(rows, "names", { value: t.schema.fields.map((f) => f.name) });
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
await admin("CREATE FUNCTION diff(x BIGINT) RETURNS BIGINT AS 'x-x'");
assert.deepEqual(await admin("SELECT diff(17)"), [[0]]);
for (const arg of ["ids.nextval", "ids.nextval + 2"]) {
  await assert.rejects(admin("SELECT diff(" + arg + ")"), /FEATURE_NOT_SUPPORTED/);
}
// Rejection happens before reserving the first range.
assert.deepEqual(await admin("SELECT ids.nextval AS n FROM T ORDER BY n"), [[5], [8], [11]]);
const [[a, b]] = await admin("SELECT ids.nextval a, ids.nextval b");
assert(a > 11 && b > a);
const [[p, q]] = await admin("SELECT ids.nextval, ids.nextval");
assert(p > b && q > p);
await admin("CREATE WAREHOUSE W2");
const other = await login("ADMIN");
await other("USE ROLE ACCOUNTADMIN");
await other("USE WAREHOUSE W2");
await other("USE SCHEMA D.S");
const concurrent = await Promise.all(
  Array.from({ length: 6 }, (_, i) => (i % 2 ? admin : other)("SELECT ids.nextval")),
);
const values = concurrent.flat(2);
assert.equal(new Set(values).size, 6);
assert(values.every((v) => v > q && (v - 5) % 3 === 0));
await run("ALTER SEQUENCE ids SET INCREMENT BY 2", "ALTER SEQUENCE ids RENAME TO gen");
assert.equal((await admin("SHOW SEQUENCES LIKE 'GEN'")).length, 1);
const info = await admin("DESCRIBE SEQUENCE gen");
assert(JSON.stringify(info).includes("increment"));
await run(
  "CREATE FUNCTION inc(x BIGINT) RETURNS BIGINT LANGUAGE SQL AS 'x + 1'",
  "CREATE FUNCTION plus2(x BIGINT) RETURNS BIGINT AS $$inc(inc(x))$$",
  "CREATE FUNCTION issue() RETURNS BIGINT AS 'gen.nextval'",
  "CREATE VIEW v AS SELECT gen.nextval AS n",
);
assert.deepEqual(await admin("SELECT plus2(id) AS n FROM t ORDER BY n"), [[5], [9], [13]]);
await assert.rejects(admin("SELECT diff(issue())"), /FEATURE_NOT_SUPPORTED/);
const [[x, y, z]] = await admin("SELECT gen.nextval x, issue() y, n z FROM v");
assert.equal(new Set([x, y, z]).size, 3);
assert(Math.min(x, y, z) > Math.max(...values));
assert.deepEqual(await admin("SELECT inc(3)*2, inc(1+2)"), [[8, 4]]);
await run("CREATE TABLE DST (id BIGINT)");
const op = operation();
for (let i = 0; i < 2; i++) await admin("INSERT INTO dst SELECT gen.nextval FROM t", op);
const written = (await admin("SELECT id FROM dst ORDER BY id")).flat();
assert.equal(written.length, 3);
assert.equal(written[1] - written[0], 2);
assert.equal(written[2] - written[1], 2);
await run("CREATE TABLE generated AS SELECT gen.nextval AS id FROM t");
assert((await admin("SELECT MIN(id) FROM generated"))[0][0] > written[2]);
await admin("INSERT INTO dst VALUES (issue()), (gen.nextval)");
const extras = (await admin("SELECT id FROM dst ORDER BY id")).flat().slice(3);
assert.equal(extras.length, 2);
assert(extras[0] > written[2] && extras[1] > extras[0]);
await run("CREATE SEQUENCE short_seq START=9223372036854775806");
const sequenceExhausted = (e) => {
  const [code] = e.message.split(" ", 1);
  return code === "SEQUENCE_EXHAUSTED" && /exhausted/i.test(e.message.slice(code.length));
};
await assert.rejects(admin("INSERT INTO dst SELECT short_seq.nextval FROM t"), sequenceExhausted);
assert.deepEqual(await admin("SELECT COUNT(*) FROM dst"), [[5]]);
console.log(target, "sequence", values, written);

await run(
  "CREATE ROLE READER",
  "CREATE ROLE DEFINER",
  "CREATE USER U EXTERNAL_ID=(ISSUER='https://routines.test' SUBJECT='user') DEFAULT_ROLE=READER DEFAULT_SECONDARY_ROLES=()",
  "GRANT ROLE READER TO USER U",
  "GRANT ROLE DEFINER TO USER ADMIN",
  ...["READER", "DEFINER"].flatMap((role) =>
    ["WAREHOUSE W", "DATABASE D", "SCHEMA D.S"].map((o) => "GRANT USAGE ON " + o + " TO ROLE " + role),
  ),
  "GRANT CREATE FUNCTION ON SCHEMA D.S TO ROLE DEFINER",
  "GRANT SELECT ON TABLE T TO ROLE DEFINER",
  "USE ROLE DEFINER",
  "CREATE SECURE FUNCTION lookup(k BIGINT) RETURNS BIGINT AS $$(SELECT MAX(id) FROM t WHERE id <= k)$$",
  "CREATE SECURE FUNCTION private_add(n BIGINT) RETURNS BIGINT AS 'n+34721'",
  "CREATE SECURE FUNCTION visible_max() RETURNS BIGINT AS $$SELECT MAX(id) FROM t$$",
  "GRANT USAGE ON FUNCTION visible_max() TO ROLE READER",
  "GRANT USAGE ON FUNCTION visible_max() TO ROLE ACCOUNTADMIN",
  "CREATE SECURE FUNCTION broken() RETURNS BIGINT AS $$CAST('hiddenValue' AS BIGINT)$$",
  "GRANT USAGE ON FUNCTION lookup(BIGINT) TO ROLE READER",
  "GRANT USAGE ON FUNCTION private_add(BIGINT) TO ROLE READER",
  "GRANT USAGE ON FUNCTION broken() TO ROLE READER",
);
assert(JSON.stringify(await admin("DESC FUNCTION private_add(BIGINT)")).includes("34721"));
const sql = await login("U");
await sql("USE WAREHOUSE W");
await sql("USE SCHEMA D.S");
await assert.rejects(sql("SELECT * FROM T"));
await assert.rejects(sql("SELECT gen.nextval"));
await assert.rejects(sql("SELECT inc(1)"));
assert.deepEqual(await sql("SELECT lookup(8)"), [[7]]);
const scalar = await sql("SELECT private_add(1)");
assert.deepEqual(scalar, [[34722]]);
assert(!scalar.names.join().includes("34721"));
for (const q of ["SHOW USER FUNCTIONS", "DESCRIBE FUNCTION private_add(BIGINT)", "DESC FUNCTION lookup(BIGINT)"]) {
  const out = await sql(q);
  assert(out.length > 0);
  assert(!/34721|MAX\(id\)/i.test(JSON.stringify(out)));
}
await assert.rejects(
  sql("SELECT broken()"),
  (e) => /protected object/i.test(e.message) && !e.message.includes("hiddenValue"),
);
await assert.rejects(sql("EXPLAIN SELECT private_add(3)"));
await run(
  "USE ROLE ACCOUNTADMIN",
  "CREATE ROW ACCESS POLICY rp AS (n BIGINT) RETURNS BOOLEAN -> CURRENT_ROLE()='ACCOUNTADMIN' OR n<10",
  "ALTER TABLE t ADD ROW ACCESS POLICY rp ON (id)",
);
assert.deepEqual(await sql("SELECT visible_max()"), [[7]]);
assert.deepEqual(await admin("SELECT visible_max()"), [[11]]);
await run(
  "ALTER TABLE t DROP ROW ACCESS POLICY rp",
  "CREATE MASKING POLICY mp AS (n BIGINT) RETURNS BIGINT -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN n ELSE 0 END",
  "ALTER TABLE t MODIFY COLUMN id SET MASKING POLICY mp",
);
assert.deepEqual(await sql("SELECT visible_max()"), [[0]]);
assert.deepEqual(await admin("SELECT visible_max()"), [[11]]);
await run(
  "ALTER TABLE t MODIFY COLUMN id UNSET MASKING POLICY",
  "REVOKE SELECT ON TABLE T FROM ROLE DEFINER",
  "GRANT SELECT ON TABLE T TO ROLE READER",
);
assert.deepEqual(await sql("SELECT MAX(id) FROM t"), [[11]]);
await assert.rejects(sql("SELECT lookup(8)"), /protected object/i);
await run("GRANT SELECT ON TABLE T TO ROLE DEFINER", "GRANT USAGE ON SEQUENCE gen TO ROLE READER");
assert.deepEqual(await sql("SELECT lookup(8)"), [[7]]);
assert((await sql("SELECT gen.nextval"))[0][0] > written[2]);
await assert.rejects(admin("DROP FUNCTION inc(VARCHAR)"));
await run("CREATE SEQUENCE max_seq START=9223372036854775807");
assert.deepEqual(await admin("SELECT CAST(max_seq.nextval AS VARCHAR)"), [["9223372036854775807"]]);
await assert.rejects(admin("SELECT max_seq.nextval"), sequenceExhausted);
await run("DROP FUNCTION inc(BIGINT)", "DROP SEQUENCE gen");
await assert.rejects(sql("SELECT gen.nextval"));
console.log(target, "routines passed");
