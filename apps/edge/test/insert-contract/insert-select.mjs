import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkInsertSelect({ phase, dir, target, operationId, sql, probe }) {
  const file = `${dir}/select-${target}.json`;
  const db = "INSERT_CONTRACT_DB.S";
  const cases = phase === "stop"
    ? ["FROZEN", "SELF"].map(name => ({ table: "RID_SELECT_" + name, operation: operationId() }))
    : JSON.parse(readFileSync(file));
  if (phase === "stop") {
    await sql(`CREATE TABLE ${db}.SELECT_SRC (id BIGINT)`);
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (42), (42)`);
    for (const c of cases) {
      await sql(`CREATE TABLE ${db}.${c.table} (id BIGINT)`);
      if (c.table.endsWith("_SELF")) {
        const rows = Array.from({ length: 100 }, (_, i) => `(${i})`).join(",");
        await sql(`INSERT INTO ${db}.${c.table} VALUES ${rows}`, operationId());
      }
      assert.equal(await probe({ ...c, stop: "admitted" }), "STOPPED");
    }
    await sql(`INSERT INTO ${db}.SELECT_SRC VALUES (99)`);
    await sql(`ALTER TABLE ${db}.SELECT_SRC ADD COLUMN later BIGINT`);
    writeFileSync(file, JSON.stringify(cases));
  } else {
    for (const c of cases) assert.equal(await probe({ ...c, stop: "leased" }), "STOPPED");
  }
  console.log(`OK: ${target} INSERT SELECT ${phase} admission and self-read`);
}
