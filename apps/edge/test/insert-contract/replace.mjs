import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkReplacement({ phase, dir, target, base, post, probe, operationId }) {
  const file = `${dir}/replace-${target}.json`;
  const session = async user => (await post("/v1/sessions", { user })).token;
  const execute = token => (sql, operation_id) =>
    post("/v1/sql", { sql, operation_id }, { authorization: `Bearer ${token}` });
  const adminToken = await session("ADMIN");
  const admin = execute(adminToken);
  await admin("USE ROLE ACCOUNTADMIN");
  await admin("USE WAREHOUSE INSERT_CONTRACT");
  if (phase === "stop") {
    await post("/v1/dev/users", { name: "REPLACE_WRITER" }, { authorization: `Bearer ${adminToken}` });
    for (const sql of [
      "CREATE ROLE REPLACE_OWNER", "GRANT ROLE REPLACE_OWNER TO USER REPLACE_WRITER",
      "GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE REPLACE_OWNER",
      "CREATE DATABASE REPLACE_DB", "CREATE SCHEMA REPLACE_DB.S",
      "GRANT USAGE ON DATABASE REPLACE_DB TO ROLE REPLACE_OWNER",
      "GRANT USAGE ON SCHEMA REPLACE_DB.S TO ROLE REPLACE_OWNER",
      "GRANT CREATE TABLE ON SCHEMA REPLACE_DB.S TO ROLE REPLACE_OWNER",
    ]) await admin(sql);
  }
  const token = await session("REPLACE_WRITER");
  const writer = execute(token);
  await writer("USE ROLE REPLACE_OWNER");
  await writer("USE WAREHOUSE INSERT_CONTRACT");
  const names = ["SWAP_SENT", "SWAP_REPLY", "SWAP_CHANGED", "SWAP_VERSION", "SWAP_REVOKED"];
  const path = name => `REPLACE_DB.S.${name}`;
  const replace = name => `CREATE OR REPLACE TABLE ${path(name)} (new_col BIGINT)`;
  const select = (column, name) => writer(`SELECT ${column} FROM ${path(name)}`);
  const reconcile = id => admin(`ALTER OPERATION '${id}' RECONCILE`);

  if (phase === "stop") {
    for (const definition of ["LIKE REPLACE_DB.S.SWAP_REPLY", "AS SELECT 1 AS id"]) {
      await assert.rejects(writer(`CREATE OR REPLACE TABLE REPLACE_DB.S.EXCLUDED ${definition}`, operationId()),
        /FEATURE_NOT_SUPPORTED/);
    }
    const cases = {};
    const originals = {};
    const later = operationId();
    for (const name of names) {
      cases[name] = operationId();
      originals[name] = operationId();
      await writer(`CREATE TABLE ${path(name)} (old_col BIGINT)`);
      await writer(`INSERT INTO ${path(name)} VALUES (1)`, originals[name]);
      if (name === "SWAP_REPLY") {
        const response = await fetch(base + "/v1/sql", {
          method: "POST", headers: { authorization: `Bearer ${token}`, origin: base, "content-type": "application/json" },
          body: JSON.stringify({ sql: replace(name), operation_id: cases[name] }),
        });
        assert.equal(response.status, 200);
        await response.body.cancel();
        assert.deepEqual(await select("new_col", name), []);
        await writer(`INSERT INTO ${path(name)} VALUES (2)`, later);
      } else {
        assert.equal(await probe({ table: name, operation: cases[name], stop: "sent" }), "STOPPED");
        assert.deepEqual(await select("old_col", name), [[1]]);
      }
    }
    await writer(`CREATE OR REPLACE TABLE ${path("SWAP_CHANGED")} (concurrent_col BIGINT)`);
    await writer(`INSERT INTO ${path("SWAP_CHANGED")} VALUES (3)`);
    await writer(`ALTER TABLE ${path("SWAP_VERSION")} ADD COLUMN later_col BIGINT`);
    await admin(`GRANT OWNERSHIP ON TABLE ${path("SWAP_REVOKED")} TO ROLE ACCOUNTADMIN`);
    writeFileSync(file, JSON.stringify({ cases, originals, anchor: later }));
    return;
  }
  const { cases } = JSON.parse(readFileSync(file));
  for (const name of ["SWAP_REPLY", "SWAP_SENT"]) {
    const id = cases[name];
    const [first, inspection, second] = await Promise.all([
      writer(replace(name), id), reconcile(id), writer(replace(name), id.toUpperCase()),
    ]);
    for (const result of [first, second]) {
      assert.deepEqual(result.rows, [[`Table ${name} successfully created.`]]);
      assert.equal(result.operation, id);
    }
    assert.deepEqual(inspection.rows, [[id, "COMMITTED"]]);
  }
  assert.deepEqual(await select("new_col", "SWAP_REPLY"), [[2]]);
  assert.deepEqual(await select("new_col", "SWAP_SENT"), []);
  await assert.rejects(writer(replace("SWAP_SENT"), cases.SWAP_REPLY), /OPERATION_ID_CONFLICT/);
  for (const name of ["SWAP_CHANGED", "SWAP_VERSION", "SWAP_REVOKED"]) {
    const id = cases[name];
    assert.deepEqual((await reconcile(id)).rows, [[id, "ENDED_UNPUBLISHED"]]);
    await assert.rejects(writer(replace(name), id));
  }
  assert.deepEqual(await select("old_col, later_col", "SWAP_VERSION"), [[1, null]]);
  assert.deepEqual(await select("concurrent_col", "SWAP_CHANGED"), [[3]]);
  assert.deepEqual(await admin(`SELECT old_col FROM ${path("SWAP_REVOKED")}`), [[1]]);
  for (const name of names) {
    const rows = (await writer(`SHOW OPERATIONS ID = '${cases[name]}'`)).rows;
    assert.equal(rows.length, 1);
    assert.equal(rows[0][2], ["SWAP_REPLY", "SWAP_SENT"].includes(name) ? "COMMITTED" : "ENDED_UNPUBLISHED");
  }
  const visible = await writer("SHOW TABLES IN SCHEMA REPLACE_DB.S");
  const index = name => visible.columns.findIndex(col => col.name.toLowerCase() === name);
  for (const name of ["SWAP_REPLY", "SWAP_SENT"]) {
    const owners = visible.rows.filter(row => row[index("name")] === name).map(row => row[index("owner")]);
    assert.deepEqual(owners, ["REPLACE_OWNER"]);
  }
  console.log(`OK: ${target} replacement replay and admin reconciliation preserved later data, ownership and concurrent replacement`);
}
