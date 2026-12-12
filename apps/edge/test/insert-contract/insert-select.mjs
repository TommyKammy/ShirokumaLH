import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkInsertSelect({ phase, dir, target, operationId, sql, probe }) {
  const file = `${dir}/select-${target}.json`;
  const db = "INSERT_CONTRACT_DB.S";
  const cases = phase === "stop"
    ? ["FROZEN", "SELF", "LEASED", "FILES", "CHILD", "CLAIMED", "SENT", "REPLY", "VERSION", "EMPTY", "POLICY", "VIEW", "INVALID", "NULLS", "CAST"].map(name => ({ table: "RID_SELECT_" + name, operation: operationId() }))
    : JSON.parse(readFileSync(file));
  if (phase === "stop") {
    await sql(`CREATE TABLE ${db}.SELECT_SRC (id BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (42), (42)`);
    await sql(`CREATE VIEW ${db}.SELECT_VIEW AS SELECT id FROM ${db}.SELECT_SRC`);
    await sql(`CREATE TABLE ${db}.SELECT_POLICY (id BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_POLICY VALUES (42), (42)`);
    await sql(`CREATE TABLE ${db}.SELECT_MAP (k BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_MAP VALUES (42)`);
    await sql(`CREATE ROW ACCESS POLICY ${db}.VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM ${db}.SELECT_MAP m WHERE m.k = v)`);
    await sql(`ALTER TABLE ${db}.SELECT_POLICY ADD ROW ACCESS POLICY ${db}.VISIBLE ON (id)`);
    for (const c of cases) {
      const point = c.table.slice("RID_SELECT_".length).toLowerCase();
      await sql(`CREATE TABLE ${db}.${c.table} (id BIGINT NOT NULL)`);
      if (c.table.endsWith("_SELF")) {
        const rows = Array.from({ length: 100 }, (_, i) => `(${i})`).join(",");
        await sql(`INSERT INTO ${db}.${c.table} VALUES ${rows}`, operationId());
      }
      if (point === "reply") {
        assert.equal(await probe(c), "COMMITTED:2");
        await sql(`INSERT INTO ${db}.${c.table} VALUES (99)`, operationId());
        continue;
      }
      const stop = point === "policy" ? "child"
        : ["leased", "files", "child", "claimed", "sent"].includes(point) ? point : "admitted";
      assert.equal(await probe({ ...c, stop }), "STOPPED", point);
      if (point === "version") await sql(`INSERT INTO ${db}.${c.table} VALUES (99)`, operationId());
    }
    await sql(`TRUNCATE TABLE ${db}.SELECT_MAP`, operationId());
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (99)`);
    await sql(`ALTER TABLE ${db}.SELECT_SRC ADD COLUMN later BIGINT`);
    writeFileSync(file, JSON.stringify(cases));
  } else {
    for (const c of cases) {
      const point = c.table.slice("RID_SELECT_".length).toLowerCase();
      const failed = ["version", "claimed", "policy", "invalid", "nulls"].includes(point);
      const count = point === "self" ? 100 : point === "empty" ? 0 : 2;
      const result = failed ? "FAILED" : `COMMITTED:${count}`;
      assert.deepEqual(await Promise.all([probe(c), probe(c)]), [result, result], point);
      const expected = point === "self" ? Array.from({ length: 200 }, (_, i) => [Math.floor(i / 2)])
        : [...(failed || count === 0 ? [] : [[42], [42]]), ...(["reply","version"].includes(point) ? [[99]] : [])];
      assert.deepEqual(await sql(`SELECT * FROM ${db}.${c.table} ORDER BY id`), expected, point);
      const operations = (await sql(`SHOW OPERATIONS ID = '${c.operation}'`)).rows;
      assert.equal(operations.length, 1);
      assert.equal(operations[0][2], failed ? "FAILED" : "COMMITTED");
      console.log(`OK: ${target} INSERT SELECT ${point} ${result} live=${expected.length}`);
    }
  }
  console.log(`OK: ${target} INSERT SELECT ${phase} admission and self-read`);
}
