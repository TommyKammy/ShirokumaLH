import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkDelete({ phase, dir, target, operationId, sql, probe }) {
  const db = "INSERT_CONTRACT_DB.S";
  const file = `${dir}/delete-${target}.json`;
  const cases = phase === "stop" ? [
    "admitted", "leased", "files", "child", "claimed", "sent", "reply", "all", "zero",
    "version", "filter", "policy", "policy_zero", "revoked", "admin", "legacy",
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
  for (const { point, operation, table } of cases) {
    const path = db + "." + table;
    const run = stop => probe({ table, operation, stop });
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL)`);
      await sql(`INSERT INTO ${path} VALUES ${values}`, operationId());
      if (point.startsWith("policy")) await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.DEL_VISIBLE ON (id)`);
      if (point === "revoked") {
        for (const p of ["SELECT","DELETE"]) await sql(`GRANT ${p} ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      if (point === "reply") {
        assert.equal(await run(), "COMMITTED:30");
        await sql(`INSERT INTO ${path} VALUES (7)`, operationId());
      } else if (point === "admin") {
        assert.equal(await run("lost-proof"), "UNKNOWN");
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
      } else {
        const stop = ["policy","revoked"].includes(point) ? "child"
          : ["leased","files","child","claimed","sent"].includes(point) ? point : "admitted";
        assert.equal(await run(stop), "STOPPED", point);
      }
      if (point === "version") await sql(`INSERT INTO ${path} VALUES (7)`, operationId());
      if (point === "revoked") await sql(`REVOKE DELETE ON TABLE ${path} FROM ROLE SELECT_AUTHOR`);
      continue;
    }
    if (point === "revoked") {
      assert.equal(await run("denied"), "DENIED");
      assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`), ids.map(i => [i]));
      await sql(`GRANT DELETE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
    }
    if (point === "admin") {
      assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], "UNKNOWN");
      for (let i = 0; i < 2; i++)
        assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows, [[operation, "COMMITTED"]]);
    }
    const failed = ["claimed","version","policy","policy_zero"].includes(point);
    const count = failed || point === "zero" ? 0 : point === "all" ? 100 : 30;
    const result = failed ? "FAILED" : `COMMITTED:${count}`;
    assert.deepEqual(await Promise.all([run(), run()]), [result, result], point);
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
