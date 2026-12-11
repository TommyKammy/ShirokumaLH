import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkAdminCreate({ phase, dir, target, post, probe, operationId }) {
  const { token } = await post("/v1/sessions", { user: "ADMIN" });
  const sql = (statement, operation_id) => post("/v1/sql", { sql: statement, operation_id }, { authorization: `Bearer ${token}` });
  await sql("USE ROLE ACCOUNTADMIN");
  await sql("USE WAREHOUSE INSERT_CONTRACT");
  const file = `${dir}/admin-create-${target}.json`;
  const statement = table => `CREATE TABLE ADMIN_RECOVERY.S.${table} (id BIGINT)`;
  const reconcile = id => `ALTER OPERATION '${id}' RECONCILE`;
  if (phase === "stop") {
    await post("/v1/dev/users", { name: "DDL_WRITER" }, { authorization: `Bearer ${token}` });
    for (const command of [
      "CREATE ROLE DDL_AUTHOR", "GRANT ROLE DDL_AUTHOR TO USER DDL_WRITER",
      "CREATE WAREHOUSE DDL_WH INITIALLY_SUSPENDED = TRUE", "GRANT USAGE ON WAREHOUSE DDL_WH TO ROLE DDL_AUTHOR",
      "CREATE DATABASE ADMIN_RECOVERY", "CREATE SCHEMA ADMIN_RECOVERY.S",
      "GRANT USAGE ON DATABASE ADMIN_RECOVERY TO ROLE DDL_AUTHOR",
      "GRANT USAGE ON SCHEMA ADMIN_RECOVERY.S TO ROLE DDL_AUTHOR",
      "GRANT CREATE TABLE ON SCHEMA ADMIN_RECOVERY.S TO ROLE DDL_AUTHOR",
      statement("ANCHOR"),
    ]) await sql(command);
    const anchor = operationId();
    await sql("INSERT INTO ADMIN_RECOVERY.S.ANCHOR VALUES (1)", anchor);
    const cases = {};
    for (const table of ["SOLO", "RACE", "REVOKED", "NO_PROOF"]) {
      cases[table] = operationId();
      assert.equal(await probe({ table, operation: cases[table], stop: table === "NO_PROOF" ? "claimed" : "sent" }), "STOPPED");
    }
    assert.equal((await sql("SHOW TABLES IN SCHEMA ADMIN_RECOVERY.S")).rows.length, 1);
    writeFileSync(file, JSON.stringify({ anchor, cases }));
    return;
  }

  const { cases } = JSON.parse(readFileSync(file));
  const writer = (await post("/v1/sessions", { user: "DDL_WRITER" })).token;
  const writerSql = (sql, operation_id) => post("/v1/sql", { sql, operation_id }, { authorization: `Bearer ${writer}` });
  await writerSql("USE ROLE DDL_AUTHOR");
  await writerSql("USE WAREHOUSE DDL_WH");
  const show = id => sql(`SHOW OPERATIONS ID = '${id}'`);
  const before = (await show(cases.SOLO)).rows;
  await assert.rejects(writerSql(reconcile(cases.SOLO)), /INSUFFICIENT_PRIVILEGES/);
  assert.deepEqual((await show(cases.SOLO)).rows, before);

  const [observed, retry] = await Promise.all([
    sql(reconcile(cases.RACE.toUpperCase())), writerSql(statement("RACE"), cases.RACE),
  ]);
  assert.deepEqual(observed.rows, [[cases.RACE, "COMMITTED"]]);
  assert.deepEqual(retry.rows, [["Table RACE successfully created."]]);
  // The administrator uses INSERT_CONTRACT. The original execution warehouse is gone.
  await sql("DROP WAREHOUSE DDL_WH");
  assert.deepEqual((await sql(reconcile(cases.SOLO))).rows, [[cases.SOLO, "COMMITTED"]]);
  await sql("REVOKE CREATE TABLE ON SCHEMA ADMIN_RECOVERY.S FROM ROLE DDL_AUTHOR");
  for (const [table, expected] of Object.entries({
    SOLO: "COMMITTED", RACE: "COMMITTED", REVOKED: "ENDED_UNPUBLISHED", NO_PROOF: "UNKNOWN",
  })) {
    const id = cases[table];
    assert.deepEqual((await sql(reconcile(id))).rows, [[id, expected]]);
    const ledger = (await show(id)).rows;
    assert.equal(ledger.length, 1);
    assert.deepEqual(ledger[0].slice(1, 3), ["CREATE TABLE", expected]);
  }
  const tables = await writerSql("SHOW TABLES IN SCHEMA ADMIN_RECOVERY.S");
  const column = name => tables.columns.findIndex(c => c.name.toLowerCase() === name);
  const owners = Object.fromEntries(tables.rows.map(row => [row[column("name")], row[column("owner")]]));
  assert.deepEqual(owners, { SOLO: "DDL_AUTHOR", RACE: "DDL_AUTHOR" });
  console.log(`OK: ${target} admin CREATE recovery, creator race, original owner, revoked grant and missing evidence`);
}
