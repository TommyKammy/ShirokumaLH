// Run once to stop at each boundary, then run again after both edge processes restart.
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
const [phase, dir, workers, native] = process.argv.slice(2);
const points = ["admitted", "leased", "files", "child", "claimed", "sent", "version", "empty"];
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
  const sql = (sql) => post("/v1/sql", { sql }, { authorization: `Bearer ${token}` });
  const probe = (input) => post("/__insert_contract", input, { "x-contract-key": process.env.INSERT_CONTRACT_KEY });
  const file = `${dir}/insert-${target}.json`;
  if (phase === "stop") await sql("CREATE WAREHOUSE INSERT_CONTRACT INITIALLY_SUSPENDED = TRUE");
  await sql("USE WAREHOUSE INSERT_CONTRACT");
  if (phase === "stop") {
    await sql("CREATE DATABASE INSERT_CONTRACT_DB");
    await sql("CREATE SCHEMA INSERT_CONTRACT_DB.S");
  }
  const cases =
    phase === "stop"
      ? points.map((point, i) => ({ point, operation: operationId(), table: "C_" + point.toUpperCase(), seed: i % 2 }))
      : JSON.parse(readFileSync(file));
  const quarantine = async () => (await sql("SHOW LIMITS")).rows.find((row) => row[0] === "quarantined_storage")[2];
  for (const { point, operation, table, seed } of cases) {
    const path = "INSERT_CONTRACT_DB.S." + table;
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT)`);
      if (seed) await sql(`INSERT INTO ${path} (id) VALUES (7)`);
      assert.equal(await probe({ operation, table, stop: ["empty","version"].includes(point) ? "leased" : point }), "STOPPED", point);
      const rows = await sql(`SELECT id FROM ${path} ORDER BY id`);
      assert.deepEqual(rows, [...(seed ? [[7]] : []), ...(point === "sent" ? [[42]] : [])], point);
      if (point === "version") await sql(`INSERT INTO ${path} (id) VALUES (99)`);
      continue;
    }
    const before = await quarantine();
    const expected = point === "claimed" || point === "version" ? "FAILED" : "COMMITTED";
    const inserted = expected === "COMMITTED" && point !== "empty";
    const results = await Promise.all([probe({ operation, table }), probe({ operation, table })]);
    assert.deepEqual(results, [expected, expected], point);
    assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], expected);
    assert.deepEqual(
      await sql(`SELECT id FROM ${path} ORDER BY id`),
      [...(seed ? [[7]] : []), ...(inserted ? [[42]] : []), ...(point === "version" ? [[99]] : [])],
      point,
    );
    const after = await quarantine();
    if (point === "claimed" || point === "sent") assert.ok(after < before, point);
    console.log(
      `OK: ${target} ${point}: ${expected}, inserted rows=${inserted ? 1 : 0}, quarantine ${before} -> ${after}`,
    );
  }
  if (phase === "stop") writeFileSync(file, JSON.stringify(cases));
  else assert.equal(await quarantine(), 0);
}
