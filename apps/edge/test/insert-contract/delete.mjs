import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkDelete({ phase, dir, target, operationId, sql, probe, post }) {
  const db = "INSERT_CONTRACT_DB.S";
  const file = `${dir}/delete-${target}.json`;
  const cases = phase === "stop" ? [
    "admitted", "leased", "files", "child", "child_resend", "claimed", "sent", "reply", "all", "zero",
    "version", "filter", "policy", "policy_zero", "revoked", "admin", "admin_all", "legacy",
  ].map(point => ({ point, operation: operationId(),
    table: point === "legacy" ? "LEGACY_DEL" : "RID_DEL_" + point.toUpperCase() }))
    : JSON.parse(readFileSync(file));
  const ids = Array.from({length:100}, (_, i) => i);
  const values = ids.map(i => `(${i})`).join(",");
  if (phase === "stop") {
    for (const name of ["DEL_FILTER","DEL_MAP"]) {
      await sql(`CREATE TABLE ${db}.${name} (id BIGINT)`);
      await sql(`INSERT INTO ${db}.${name} VALUES ${ids.slice(0,30).map(i => `(${i})`).join(",")}`);
    }
    await sql(`CREATE ROW ACCESS POLICY ${db}.DEL_VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${db}.DEL_MAP m WHERE m.id = v)`);
  }
  const usage = async () => Object.fromEntries((await sql("SHOW LIMITS")).rows
    .filter(([key]) => ["storage","quarantined_storage"].includes(key)).map(([key,,v]) => [key, Number(v)]));
  for (const { point, operation, table } of cases) {
    const path = db + "." + table;
    const run = stop => probe({ table, operation, stop });
    const predicate = point.endsWith("all") ? "" : point.endsWith("zero") ? " WHERE id < 0"
      : point === "filter" ? ` WHERE id IN (SELECT id FROM ${db}.DEL_FILTER)` : " WHERE id < 30";
    const query = `DELETE FROM ${path}${predicate}`;
    let execute = sql;
    if (phase !== "stop" && ["admin", "revoked"].includes(point)) {
      const {token} = await post("/v1/sessions", {user:"SELECT_WRITER"});
      execute = (sql, operation_id) => post("/v1/sql", {sql, operation_id}, {authorization:`Bearer ${token}`});
      await execute("USE ROLE SELECT_AUTHOR");
      await execute("USE WAREHOUSE INSERT_CONTRACT");
    }
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL)`);
      await sql(`INSERT INTO ${path} VALUES ${values}`, operationId());
      if (point.startsWith("policy")) await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.DEL_VISIBLE ON (id)`);
      if (["revoked","admin"].includes(point)) {
        for (const p of ["SELECT","DELETE"]) await sql(`GRANT ${p} ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      if (point === "reply") {
        assert.deepEqual(await sql(query, operation), [[30]]);
        await sql(`INSERT INTO ${path} VALUES (7)`, operationId());
      } else if (point.startsWith("admin")) {
        const before = await usage();
        assert.equal(await run("lost-proof"), "UNKNOWN");
        if (point === "admin_all") assert.deepEqual(await usage(), before);
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
      } else {
        const stage = point === "child_resend" ? "child" : point;
        const stop = ["policy","revoked"].includes(point) ? "child"
          : ["leased","files","child","claimed","sent"].includes(stage) ? stage : "admitted";
        assert.equal(await run(stop), "STOPPED", point);
      }
      if (point === "version") await sql(`INSERT INTO ${path} VALUES (7)`, operationId());
      if (["revoked","admin"].includes(point)) await sql(`REVOKE DELETE ON TABLE ${path} FROM ROLE SELECT_AUTHOR`);
      continue;
    }
    if (point === "revoked") {
      await assert.rejects(execute(query, operation), /INSUFFICIENT_PRIVILEGES/);
      assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), ids.map(i => [i]));
      await sql(`GRANT DELETE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
    }
    if (["child","claimed","sent","admin","admin_all"].includes(point)) {
      const before = await usage();
      const command = `ALTER OPERATION '${operation}' RECONCILE`;
      const state = point === "child" || point === "claimed" ? "FAILED" : "COMMITTED";
      if (point.startsWith("admin")) {
        assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], "UNKNOWN");
        if (point === "admin_all") {
          assert.equal(await run("no-evidence"), "UNKNOWN");
        } else {
          await assert.rejects(execute(command), /INSUFFICIENT_PRIVILEGES/);
          await assert.rejects(execute(query, operation), /INSUFFICIENT_PRIVILEGES/);
        }
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
        assert.deepEqual(await usage(), before);
      }
      const [first, retry] = await Promise.all([sql(command), point === "sent" ? execute(query, operation) : undefined]);
      assert.deepEqual(first.rows, [[operation, state]]);
      if (point === "sent") assert.deepEqual(retry, [[30]]);
      const after = await usage();
      assert.deepEqual((await sql(command)).rows, first.rows);
      assert.deepEqual(await usage(), after);
      if (point === "child" || point === "admin_all") assert.deepEqual(after, before);
      else {
        const released = before.quarantined_storage - after.quarantined_storage;
        assert.ok(released > 0);
        assert.equal(before.storage - after.storage, point === "claimed" ? released : 0);
      }
      if (point === "child") assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), ids.map(i=>[i]));
      if (point === "admin") {
        assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), ids.slice(30).map(i=>[i]));
        await sql(`GRANT DELETE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      console.log(`OK: ${target} reconcile DELETE ${point} repeated ${state}, storage verified`);
    }
    const failed = ["child","claimed","version","policy","policy_zero"].includes(point);
    const count = failed || point === "zero" ? 0 : point.endsWith("all") ? 100 : 30;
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
    if (point.startsWith("policy")) await sql(`ALTER TABLE ${path} DROP ROW ACCESS POLICY ${db}.DEL_VISIBLE`);
    const expected = ids.slice(count);
    if (["reply","version"].includes(point)) expected.push(7);
    expected.sort((a,b) => a-b);
    assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), expected.map(i => [i]), point);
    const operations = (await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(operations.length, 1);
    assert.equal(operations[0][2], failed ? "FAILED" : "COMMITTED");
    console.log(`OK: ${target} DELETE ${point} ${result} live=${expected.length}`);
  }
  if (phase === "stop") {
    await sql(`INSERT INTO ${db}.DEL_FILTER VALUES (99)`);
    await sql(`TRUNCATE TABLE ${db}.DEL_MAP`, operationId());
    writeFileSync(file, JSON.stringify(cases));
  }
}
