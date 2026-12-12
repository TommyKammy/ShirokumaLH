import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkUpdate({ phase, dir, target, operationId, sql, probe }) {
  const db = "INSERT_CONTRACT_DB.S";
  const file = `${dir}/update-${target}.json`;
  const cases = phase === "stop" ? [
    "admitted","leased","files","child","claimed","sent","reply","all","zero",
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
  for (const { point, operation, table } of cases) {
    const path = db + "." + table;
    const run = stop => probe({ table, operation, stop });
    const rows = () => sql(`SELECT id, k FROM ${path} ORDER BY k`);
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, k BIGINT NOT NULL)`);
      await sql(`INSERT INTO ${path} VALUES ${values}`, operationId());
      if (point === "policy") await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.UPD_VISIBLE ON (k)`);
      if (point === "violation") await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY ${db}.UPD_BOUND ON (id)`);
      if (point === "revoked") {
        for (const p of ["SELECT","UPDATE"]) await sql(`GRANT ${p} ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
      }
      if (point === "reply") {
        assert.equal(await run(), "COMMITTED:30");
        assert.equal((await rows())[0][0], 1100);
        assert.equal(await run(), "COMMITTED:30");
        assert.equal((await rows())[0][0], 1100);
        assert.equal(await probe({ table, operation: operationId(), stop:"later" }), "COMMITTED:30");
      } else if (point === "admin") {
        assert.equal(await run("lost-proof"), "UNKNOWN");
        await assert.rejects(sql(`INSERT INTO ${path} VALUES (7,7)`, operationId()), /OPERATION_OUTCOME_UNKNOWN/);
      } else {
        const stop = ["policy","revoked"].includes(point) ? "child"
          : ["leased","files","child","claimed","sent"].includes(point) ? point : "admitted";
        assert.equal(await run(stop), "STOPPED", point);
      }
      if (point === "version") assert.equal(await probe({table, operation:operationId(), stop:"later"}), "COMMITTED:30");
      if (point === "revoked") await sql(`REVOKE UPDATE ON TABLE ${path} FROM ROLE SELECT_AUTHOR`);
      continue;
    }
    if (point === "revoked") {
      assert.equal(await run("denied"), "DENIED");
      assert.deepEqual(await rows(), keys.map(i=>[1000+i,i]));
      await sql(`GRANT UPDATE ON TABLE ${path} TO ROLE SELECT_AUTHOR`);
    }
    if (point === "admin") {
      assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], "UNKNOWN");
      for (let i = 0; i < 2; i++)
        assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows, [[operation, "COMMITTED"]]);
    }
    const failed = ["claimed","version","policy","violation","nulls","cast"].includes(point);
    const count = failed || point === "zero" ? 0 : point === "all" ? 100 : 30;
    const result = failed ? "FAILED" : `COMMITTED:${count}`;
    assert.deepEqual(await Promise.all([run(), run()]), [result, result], point);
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
