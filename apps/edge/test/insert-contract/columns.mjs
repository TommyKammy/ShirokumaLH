import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkColumns({phase,dir,target,operationId,sql,probe}) {
  const file = `${dir}/columns-${target}.json`;
  const cases = phase === "stop" ? ["ADD","DROP","RENAME","NULL","TYPE","BEFORE","NOPROOF"]
    .map(point => ({point, operation:operationId()})) : JSON.parse(readFileSync(file));
  for (const {point, operation} of cases) {
    const table = "RID_COL_" + point;
    const path = "INSERT_CONTRACT_DB.S." + table;
    const run = stop => probe({table,operation,stop});
    const columns = async () => (await sql(`DESCRIBE TABLE ${path}`)).rows.map(r=>r[0]);
    const old = ["ID","VAL","AMOUNT"];
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, val BIGINT, amount NUMBER(10,2))`);
      await sql(`INSERT INTO ${path} VALUES (1,77,5)`,operationId());
      assert.equal(await run(point==="BEFORE"?"admitted":point==="NOPROOF"?"claimed":"sent"),"STOPPED");
      assert.deepEqual(await columns(),old);
      continue;
    }
    assert.deepEqual(await columns(),old);
    assert.deepEqual(await sql(`SELECT id,val FROM ${path}`),[[1,77]]);
    const unknown = point==="NOPROOF";
    const expected = unknown ? "UNKNOWN" : operation;
    assert.deepEqual(await Promise.all([run(),run()]),[expected,expected]);
    const state=(await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(state.length,1);
    assert.equal(state[0][2],unknown?"UNKNOWN":"COMMITTED");
    assert.deepEqual(await columns(),point==="DROP"?["ID","AMOUNT"]:point==="RENAME"?["ID","RENAMED","AMOUNT"]:
      ["ADD","BEFORE"].includes(point)?[...old,"EXTRA"]:old);
    assert.deepEqual(await sql(`SELECT id FROM ${path}`),[[1]]);
    console.log(`OK: ${target} columns ${point} ${state[0][2]}`);
  }
  if (phase==="stop") writeFileSync(file,JSON.stringify(cases));
}
