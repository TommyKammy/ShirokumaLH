import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { tableFromIPC } from "apache-arrow";

export async function checkCreateRecovery({ phase, dir, target, base, token, sql, probe, operationId }) {
  const createFile = `${dir}/create-${target}.json`;
  const create = phase === "stop" ? { operation: operationId(), insert: operationId(), noop: operationId(), sent: operationId() }
    : JSON.parse(readFileSync(createFile));
  const path = "CREATE_RECOVERY.S.KEPT";
  const statement = `CREATE TABLE ${path} (id BIGINT)`;
  const noopPath = "INSERT_CONTRACT_DB.S.GONE";
  const noop = `CREATE TABLE IF NOT EXISTS ${noopPath} (v BIGINT)`;
  const request = (body) => fetch(base + "/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, origin: base, "content-type": "application/json" },
    body: JSON.stringify(body),
  });

  async function readKept() {
    const response = await request({ sql: `SELECT id FROM ${path}` });
    assert.equal(response.status, 200);
    assert.deepEqual(Array.from(tableFromIPC(new Uint8Array(await response.arrayBuffer())).getChildAt(0)), [2n]);
    return response.headers.get("x-shirokuma-pinned");
  }

  if (phase === "stop") {
    await sql("CREATE DATABASE CREATE_RECOVERY");
    await sql("CREATE SCHEMA CREATE_RECOVERY.S");
    const response = await request({ sql: statement, operation_id: create.operation });
    assert.equal(response.status, 200);
    await response.body.cancel();
    await sql(`INSERT INTO ${path} VALUES (2)`, create.insert);
    create.pin = await readKept();
    create.tables = (await sql("SHOW TABLES IN SCHEMA CREATE_RECOVERY.S")).rows;
    assert.equal(create.tables.length, 1);
    assert.ok(JSON.parse(create.pin)[0].version.table_uuid);
    await sql(`CREATE TABLE ${noopPath} (id BIGINT)`);
    create.noopRows = (await sql(noop, create.noop)).rows;
    assert.deepEqual(create.noopRows, [["GONE already exists, statement succeeded."]]);
    await sql(`DROP TABLE ${noopPath}`);
    assert.equal(await probe({ table: "CREATE_SENT", stop: "sent", operation: create.sent }), "STOPPED");
    writeFileSync(createFile, JSON.stringify(create));
  } else {
    const results = await Promise.all([create.operation, create.operation.toUpperCase()].map(id => sql(statement, id)));
    for (const result of results) {
      assert.deepEqual(result.rows, [["Table KEPT successfully created."]]);
      assert.equal(result.operation, create.operation);
    }
    assert.equal(await readKept(), create.pin);
    assert.deepEqual((await sql("SHOW TABLES IN SCHEMA CREATE_RECOVERY.S")).rows, create.tables);
    const ledger = (await sql(`SHOW OPERATIONS ID = '${create.operation}'`)).rows;
    assert.equal(ledger.length, 1);
    assert.deepEqual(ledger[0].slice(1,3), ["CREATE TABLE", "COMMITTED"]);
    await assert.rejects(sql(`CREATE TABLE ${path} (id VARCHAR)`, create.operation), /OPERATION_ID_CONFLICT/);
    assert.deepEqual((await sql(noop, create.noop)).rows, create.noopRows);
    await assert.rejects(sql(`SELECT * FROM ${noopPath}`), /OBJECT_NOT_FOUND/);
    assert.deepEqual((await sql("CREATE TABLE INSERT_CONTRACT_DB.S.CREATE_SENT (id BIGINT)", create.sent)).rows,
      [["Table CREATE_SENT successfully created."]]);
    console.log(`OK: ${target} CREATE recovered from physical send and lost response; one logical table, one committed operation, same UUID, snapshot and row B; dropped no-op stayed absent`);
  }
}
