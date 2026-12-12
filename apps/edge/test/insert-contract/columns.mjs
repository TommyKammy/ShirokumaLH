import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkColumns({phase,dir,target,operationId,sql,probe}) {
  const file = `${dir}/columns-${target}.json`;
  const cases = phase === "stop" ? ["CONTEXT","REJECT","ADD","DROP","RENAME","NULL","TYPE","BEFORE","NOPROOF"]
    .map(point => ({point, operation:operationId()})) : JSON.parse(readFileSync(file));
  for (const {point, operation} of cases) {
    const table = "RID_COL_" + point;
    const path = "INSERT_CONTRACT_DB.S." + table;
    const run = stop => probe({table,operation,stop});
    const columns = async () => (await sql(`DESCRIBE TABLE ${path}`)).rows.map(r=>r[0]);
    const old = ["ID","VAL","AMOUNT"];
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, val BIGINT, amount NUMBER(10,2))`,operationId());
      await sql(`INSERT INTO ${path} VALUES (1,77,5)`,operationId());
      if(point==="REJECT") {
        assert.equal(await run("reject"),"CATALOG_VERSION_CHANGED");
        continue;
      }
      if(point==="CONTEXT") await sql("CREATE SCHEMA INSERT_CONTRACT_DB.OTHER_COL");
      assert.equal(await run(point==="BEFORE"?"admitted":point==="NOPROOF"?"claimed":"sent"),"STOPPED");
      assert.deepEqual(await columns(),old);
      continue;
    }
    assert.deepEqual(await columns(),old);
    assert.deepEqual(await sql(`SELECT id,val FROM ${path}`),[[1,77]]);
    if(point==="REJECT"){
      assert.equal(await run(),"CATALOG_VERSION_CHANGED");
      assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2],"FAILED");
      await sql(`INSERT INTO ${path} VALUES (2,99,5)`,operationId());
      continue;
    }
    if(point==="CONTEXT") assert.equal(await run("other"),"OPERATION_ID_CONFLICT");
    const unknown = point==="NOPROOF";
    const expected = unknown ? "UNKNOWN" : operation;
    assert.deepEqual(await Promise.all([run(),run()]),[expected,expected]);
    const state=(await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(state.length,1);
    assert.equal(state[0][2],unknown?"UNKNOWN":"COMMITTED");
    assert.deepEqual(await columns(),point==="DROP"?["ID","AMOUNT"]:point==="RENAME"?["ID","RENAMED","AMOUNT"]:
      ["CONTEXT","ADD","BEFORE"].includes(point)?[...old,"EXTRA"]:old);
    assert.deepEqual(await sql(`SELECT id FROM ${path}`),[[1]]);
    if(point==="ADD") {
      const next=operationId();
      assert.equal(await probe({table:"RID_COL_ADD",operation:next,stop:"next"}),next);
      assert.deepEqual(await columns(),[...old,"EXTRA","MORE"]);
    }
    console.log(`OK: ${target} columns ${point} ${state[0][2]}`);
  }
  if (phase==="stop") writeFileSync(file,JSON.stringify(cases));
}
