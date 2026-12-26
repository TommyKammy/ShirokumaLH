import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkUpdate({ phase, dir, target, operationId, sql, probe, post }) {
  const db = "INSERT_CONTRACT_DB.S";
  const file = `${dir}/update-${target}.json`;
  const cases = phase === "stop" ? [
    "admitted","leased","files","child","child_resend","claimed","sent","reply","all","zero",
    "version","filter","policy","violation","revoked","admin","nulls","cast","legacy",
  ].map(point => ({ point, operation: operationId(),
    table: point === "legacy" ? "LEGACY_UPD" : "RID_UPD_" + point.toUpperCase() }))
    : JSON.parse(readFileSync(file));
  const keys = Array.from({length:100}, (_, i) => i);
  const values = keys.map(i => `(${1000+i},${i})`).join(",");
  if (phase === "stop") {
    for (const name of ["UPD_FILTER","UPD_MAP"]) {
      await sql(`CREATE TABLE ${db}.${name} (k BIGINT)`);
      await sql(`INSERT INTO ${db}.${name} VALUES ${keys.slice(0,30).map(i => `(${i})`).join(",")}`);
    }
    await sql(`CREATE ROW ACCESS POLICY ${db}.UPD_VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${db}.UPD_MAP m WHERE m.k = v)`);
    await sql(`CREATE ROW ACCESS POLICY ${db}.UPD_BOUND AS (v BIGINT) RETURNS BOOLEAN -> v < 1100`);
  }
  const usage = async () => Object.fromEntries((await sql("SHOW LIMITS")).rows
    .filter(([key]) => ["storage","quarantined_storage"].includes(key)).map(([key,,v]) => [key, Number(v)]));
  for (const { point, operation, table } of cases) {
    const path = db + "." + table;
    const run = stop => probe({ table, operation, stop });
    const value = point === "nulls" ? "NULL" : point === "cast" ? "'bad'" : "id + 100";
    const predicate = point === "all" ? "" : point === "zero" ? " WHERE k < 0"
      : point === "filter" ? ` WHERE k IN (SELECT k FROM ${db}.UPD_FILTER)` : " WHERE k < 30";
    const query = `UPDATE ${path} SET id = ${value}${predicate}`;
    let execute = sql;
    if (phase !== "stop" && ["admin", "revoked"].includes(point)) {
      const {token} = await post("/v1/sessions", {user:"SELECT_WRITER"});
      execute = (sql, operation_id) => post("/v1/sql", {sql, operation_id}, {authorization:`Bearer ${token}`});
      await execute("USE ROLE SELECT_AUTHOR");
      await execute("USE WAREHOUSE INSERT_CONTRACT");
    }
    const rows = () => sql(`SELECT id, k FROM ${path} ORDER BY k`);
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, k BIGINT NOT NULL)`);
      await sql(`INSERT INTO ${path} VALUES ${values}`, operationId());
      if (point === "policy") await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.UPD_VISIBLE ON (k)`);
      if (point === "violation") await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.UPD_BOUND ON (id)`);
      if (["revoked","admin"].includes(point)) {
        for (const p of ["SELECT","UPDATE"]) await sql(`GRANT ${p} ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      if (point === "reply") {
        assert.deepEqual(await sql(query, operation), [[30]]);
        assert.equal((await rows())[0][0], 1100);
        assert.deepEqual(await sql(query, operation), [[30]]);
        assert.equal((await rows())[0][0], 1100);
        assert.deepEqual(await sql(query.replace("id + 100", "id + 50"), operationId()), [[30]]);
        assert.equal((await rows())[0][0], 1150);
      } else if (point === "admin") {
        assert.equal(await run("lost-proof"), "UNKNOWN");
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7,7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
      } else {
        const stage = point === "child_resend" ? "child" : point;
        const stop = ["policy","revoked"].includes(point) ? "child"
          : ["leased","files","child","claimed","sent"].includes(stage) ? stage : "admitted";
        assert.equal(await run(stop), "STOPPED", point);
      }
      if (point === "version") assert.equal(await probe({table, operation:operationId(), stop:"later"}), "COMMITTED:30");
      if (["revoked","admin"].includes(point)) await sql(`REVOKE UPDATE ON TABLE ${path} FROM ROLE SELECT_AUTHOR`);
      continue;
    }
    if (point === "revoked") {
      await assert.rejects(execute(query, operation), /INSUFFICIENT_PRIVILEGES/);
      assert.deepEqual(await rows(), keys.map(i=>[1000+i,i]));
      await sql(`GRANT UPDATE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
    }
    if (["child","claimed","sent","admin"].includes(point)) {
      const before = await usage();
      const command = `ALTER OPERATION '${operation}' RECONCILE`;
      const state = point === "child" || point === "claimed" ? "FAILED" : "COMMITTED";
      if (point === "admin") {
        assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], "UNKNOWN");
        await assert.rejects(execute(command), /INSUFFICIENT_PRIVILEGES/);
        await assert.rejects(execute(query, operation), /INSUFFICIENT_PRIVILEGES/);
        assert.equal(await run("no-evidence"), "UNKNOWN");
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7,7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
        assert.deepEqual(await usage(), before);
      }
      const [first, retry] = await Promise.all([sql(command), point === "sent" ? execute(query, operation) : undefined]);
      assert.deepEqual(first.rows, [[operation, state]]);
      if (point === "sent") assert.deepEqual(retry, [[30]]);
      const after = await usage();
      assert.deepEqual((await sql(command)).rows, first.rows);
      assert.deepEqual(await usage(), after);
      if (point === "child") assert.deepEqual(after, before);
      else {
        const released = before.quarantined_storage - after.quarantined_storage;
        assert.ok(released > 0);
        assert.equal(before.storage - after.storage, point === "claimed" ? released : 0);
      }
      if (point === "child" || point === "claimed") assert.deepEqual(await rows(), keys.map(i=>[1000+i,i]));
      if (point === "admin") {
        assert.deepEqual(await rows(), keys.map(i=>[1000+i+(i<30 ? 100 : 0),i]));
        await sql(`GRANT UPDATE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      console.log(`OK: ${target} reconcile UPDATE ${point} repeated ${state}, storage verified`);
    }
    const failed = ["child","claimed","version","policy","violation","nulls","cast"].includes(point);
    const count = failed || point === "zero" ? 0 : point === "all" ? 100 : 30;
    const result = failed ? "FAILED" : `COMMITTED:${count}`;
    const beforeRetries = await usage();
    const retries = [execute(query, operation), execute(query, operation.toUpperCase())];
    if (failed) {
      const errors = await Promise.allSettled(retries);
      assert.ok(errors.every(e => e.status === "rejected"), point);
      assert.equal(errors[0].reason.message, errors[1].reason.message);
      if (point === "child" || point === "claimed") {
        for (const error of errors) assert.match(error.reason.message, /COMMIT_CONFLICT/);
        assert.deepEqual(await usage(), beforeRetries);
        assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows,
          [[operation, "FAILED"]]);
      }
    } else {
      assert.deepEqual(await Promise.all(retries), [[[count]], [[count]]], point);
      if (point === "reply") await assert.rejects(execute(query + " AND id = 7", operation), /OPERATION_ID_CONFLICT/);
      if (point === "child_resend") {
        const afterRetries = await usage();
        assert.equal(afterRetries.quarantined_storage, beforeRetries.quarantined_storage);
        assert.ok(afterRetries.storage > beforeRetries.storage);
        assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows,
          [[operation, "COMMITTED"]]);
      }
    }
    if (point === "policy") await sql(`ALTER TABLE ${path} DROP ROW ACCESS POLICY ${db}.UPD_VISIBLE`);
    if (point === "violation") await sql(`ALTER TABLE ${path} DROP ROW ACCESS POLICY ${db}.UPD_BOUND`);
    const later = ["reply","version"].includes(point);
    const expected = keys.map(i => [1000+i+(i<count ? 100 : 0)+(later && i<30 ? 50 : 0),i]);
    assert.deepEqual(await rows(), expected, point);
    const operations = (await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(operations.length, 1);
    assert.equal(operations[0][2], failed ? "FAILED" : "COMMITTED");
    console.log(`OK: ${target} UPDATE ${point} ${result} first=${expected[0][0]}`);
  }
  if (phase === "stop") {
    await sql(`INSERT INTO ${db}.UPD_FILTER VALUES (99)`);
    await sql(`TRUNCATE TABLE ${db}.UPD_MAP`, operationId());
    writeFileSync(file, JSON.stringify(cases));
  }
}
