// Run once to stop at each boundary, then run again after both edge processes restart.
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
const [phase, dir, workers, native] = process.argv.slice(2);
const points = ["admitted", "leased", "files", "child", "claimed", "sent", "version", "empty", "reply"];
function operationId() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = (b[6] & 15) | 112;
  b[8] = (b[8] & 63) | 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}

for (const [target, port] of [
  ["Wrangler", workers],
  ["native", native],
]) {
  const base = `http://localhost:${port}`;
  async function post(path, body, headers = {}) {
    const response = await fetch(base + path, {
      method: "POST",
      headers: { "content-type": "application/json", origin: base, ...headers },
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(`${target} ${path} HTTP ${response.status}: ${await response.text()}`);
    if (response.headers.get("content-type")?.includes("application/json")) return response.json();
    const table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
    return Array.from({ length: table.numRows }, (_, row) =>
      table.schema.fields.map((_, col) => Number(table.getChildAt(col).get(row))),
    );
  }
  const { token } = await post("/v1/sessions", { user: "ADMIN" });
  const sql = (sql, operation_id) => post("/v1/sql", { sql, operation_id }, { authorization: `Bearer ${token}` });
  const probe = (input) => post("/__insert_contract", input, { "x-contract-key": process.env.INSERT_CONTRACT_KEY });
  const file = `${dir}/insert-${target}.json`;
  if (phase === "stop") await sql("CREATE WAREHOUSE INSERT_CONTRACT INITIALLY_SUSPENDED = TRUE");
  await sql("USE ROLE ACCOUNTADMIN");
  await sql("USE WAREHOUSE INSERT_CONTRACT");
  if (phase === "stop") {
    await sql("CREATE DATABASE INSERT_CONTRACT_DB");
    await sql("CREATE SCHEMA INSERT_CONTRACT_DB.S");
    // A real user column collides with the preferred physical name.
    const path = "INSERT_CONTRACT_DB.S.RID_SCHEMA";
    await sql(`CREATE TABLE ${path} (id BIGINT, SHIROKUMA_ROW_ID BIGINT)`);
    const columns = (await sql(`DESCRIBE TABLE ${path}`)).rows.map(r => r[0]);
    assert.deepEqual(columns, ["ID", "SHIROKUMA_ROW_ID"]);
    const response = await fetch(base + "/v1/sql", {method:"POST",headers:{
      "content-type":"application/json",origin:base, authorization:`Bearer ${token}`},body:JSON.stringify({sql:`SELECT * FROM ${path}`})});
    assert.equal(response.status, 200);
    assert.deepEqual(tableFromIPC(new Uint8Array(await response.arrayBuffer())).schema.fields.map(f=>f.name.toUpperCase()), columns);
    assert.deepEqual(await sql(`INSERT INTO ${path} VALUES (1, 2) LIMIT 0`), [[0]]);
    for (const statement of [
      `SELECT SHIROKUMA_ROW_ID_ FROM ${path}`,
      `INSERT INTO ${path} (SHIROKUMA_ROW_ID_) VALUES ('x')`,
      `INSERT INTO ${path} VALUES (1, 2, 3)`,
      `ALTER TABLE ${path} DROP COLUMN SHIROKUMA_ROW_ID_`,
      // This would succeed on an ordinary table. It verifies creation of the collision-suffixed field.
      `ALTER TABLE ${path} ADD COLUMN SHIROKUMA_ROW_ID_ VARCHAR`,
    ]) await assert.rejects(sql(statement), /HTTP 4/);
    // The new user column follows the hidden physical field.
    await sql(`ALTER TABLE ${path} ADD COLUMN extra BIGINT`);
    assert.deepEqual(await sql(`INSERT INTO ${path} VALUES (11, 22, 33)`), [[1]]);
    assert.deepEqual(await sql(`SELECT * FROM ${path}`), [[11,22,33]]);
    console.log(`OK: ${target} logical schema, name collision, positional INSERT and hidden-column rejection`);
  }
  const cases =
    phase === "stop"
      ? points.flatMap((point, i) => ["C_", "RID_"].map(prefix => ({ point, operation: operationId(), table: prefix + point.toUpperCase(), seed: i % 2 })))
      : JSON.parse(readFileSync(file));
  let other;
  if (phase !== "stop") {
    await post("/v1/dev/users", { name: "INSERT_REPLAY_OTHER" }, { authorization: `Bearer ${token}` });
    other = (await post("/v1/sessions", { user: "INSERT_REPLAY_OTHER" })).token;
  }
  const quarantine = async () => (await sql("SHOW LIMITS")).rows.find((row) => row[0] === "quarantined_storage")[2];
  for (const { point, operation, table, seed } of cases) {
    const path = "INSERT_CONTRACT_DB.S." + table;
    const inserts = table.startsWith("RID_") ? [[42],[42]] : [[42]];
    const statement = `INSERT INTO ${path} (id) VALUES ${inserts.map(() => "(42)").join(", ")}${point === "empty" ? " LIMIT 0" : ""}`;
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT)`);
      if (seed) await sql(`INSERT INTO ${path} (id) VALUES (7)`);
      if (point === "reply") {
        // Two fresh public requests race. One client discards the response body.
        const discarded = fetch(base + "/v1/sql", { method: "POST", headers: {
          authorization: `Bearer ${token}`, origin: base, "content-type": "application/json",
        }, body: JSON.stringify({ sql: statement, operation_id: operation }) }).then(async response => {
          assert.equal(response.status, 200);
          await response.body.cancel();
        });
        const [observed] = await Promise.all([sql(statement, operation), discarded]);
        assert.deepEqual(observed, [[inserts.length]]);
      } else assert.equal(await probe({ operation, table, stop: ["empty","version"].includes(point) ? "leased" : point }), "STOPPED", point);
      const rows = await sql(`SELECT id FROM ${path} ORDER BY id`);
      assert.deepEqual(rows, [...(seed ? [[7]] : []), ...(["reply","sent"].includes(point) ? inserts : [])], point);
      if (point === "version") await sql(`INSERT INTO ${path} (id) VALUES (99)`);
      continue;
    }
    const before = await quarantine();
    const expected = point === "claimed" || point === "version" ? "FAILED" : "COMMITTED";
    const inserted = expected === "COMMITTED" && point !== "empty";
    if (expected === "COMMITTED") {
      const count = inserted ? inserts.length : 0;
      assert.deepEqual(await Promise.all([sql(statement, operation), sql(statement, operation.toUpperCase())]), [[[count]], [[count]]], point);
    } else {
      const failures = await Promise.allSettled([sql(statement, operation), sql(statement, operation.toUpperCase())]);
      assert.equal(failures[0].status, "rejected");
      assert.equal(failures[1].status, "rejected");
      assert.equal(failures[0].reason.message, failures[1].reason.message);
    }
    if (point === "reply") {
      await assert.rejects(sql(statement + " LIMIT 0", operation), /OPERATION_ID_CONFLICT/);
      await assert.rejects(post("/v1/sql", { sql: statement, operation_id: operation },
        { authorization: `Bearer ${other}` }), /OPERATION_ID_CONFLICT/);
    }
    const operations = (await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(operations.length, 1);
    assert.equal(operations[0][2], expected);
    assert.deepEqual(
      await sql(`SELECT id FROM ${path} ORDER BY id`),
      [...(seed ? [[7]] : []), ...(inserted ? inserts : []), ...(point === "version" ? [[99]] : [])],
      point,
    );
    const after = await quarantine();
    if (point === "claimed" || point === "sent") assert.ok(after < before, point);
    console.log(
      `OK: ${target} ${table}: ${expected}, inserted rows=${inserted ? inserts.length : 0}, quarantine ${before} -> ${after}`,
    );
  }
  const truncFile = `${dir}/truncate-${target}.json`;
  const truncations = phase === "stop"
    ? ["admitted", "child", "claimed", "sent", "version", "empty"].map(point =>
        ({point, operation: operationId(), table: `RID_TRUNC_${point.toUpperCase()}`}))
    : JSON.parse(readFileSync(truncFile));
  for (const {point, operation, table} of truncations) {
    const path = `INSERT_CONTRACT_DB.S.${table}`;
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT)`);
      if (point !== "empty") await sql(`INSERT INTO ${path} VALUES (1)`);
      const stop = ["empty","version"].includes(point) ? "admitted" : point;
      assert.equal(await probe({operation, table, stop}), "STOPPED");
      if (point === "version") await sql(`INSERT INTO ${path} VALUES (2)`);
    } else {
      const failed = point === "claimed" || point === "version";
      const result = failed ? "FAILED" : "COMMITTED:Statement executed successfully.";
      assert.deepEqual(await Promise.all([probe({operation, table}), probe({operation, table})]), [result, result]);
      assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], failed ? "FAILED" : "COMMITTED");
      assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), point === "version" ? [[1],[2]] : failed ? [[1]] : []);
      console.log(`OK: ${target} TRUNCATE ${point}: ${result}`);
    }
  }
  if (phase === "stop") writeFileSync(truncFile, JSON.stringify(truncations));
  if (phase === "stop") writeFileSync(file, JSON.stringify(cases));
  else assert.equal(await quarantine(), 0);
}
