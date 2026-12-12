import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkColumns({phase,dir,target,operationId,sql,probe,post}) {
  const file = `${dir}/columns-${target}.json`;
  const cases = phase === "stop" ? ["CONTEXT","REJECT","ADD","DROP","RENAME","NULL","TYPE","BEFORE","NOPROOF","REVOKED"]
    .map(point => ({point, operation:operationId(),insert:operationId()})) : JSON.parse(readFileSync(file));
  for (const {point, operation,insert} of cases) {
    const table = "RID_COL_" + point;
    const path = "INSERT_CONTRACT_DB.S." + table;
    const run = stop => probe({table,operation,stop});
    const columns = async () => (await sql(`DESCRIBE TABLE ${path}`)).rows.map(r=>r[0]);
    const reconcile = `ALTER OPERATION '${operation}' RECONCILE`;
    const verifyLock = async () => {
      for (const statement of [`INSERT INTO ${path} VALUES (9,9,9)`,`DELETE FROM ${path}`,
        `UPDATE ${path} SET id=0`,`TRUNCATE TABLE ${path}`]) {
        for(const op of [undefined,operationId()]) await assert.rejects(sql(statement,op),/OPERATION_OUTCOME_UNKNOWN/,statement);
      }
      for(const statement of [`ALTER TABLE ${path} ADD COLUMN forbidden BIGINT`,`DROP TABLE ${path}`,
        `ALTER TABLE ${path} RENAME TO forbidden`,`CREATE OR REPLACE TABLE ${path} (x BIGINT)`])
        await assert.rejects(sql(statement),/OPERATION_OUTCOME_UNKNOWN/,statement);
      assert.deepEqual(await sql(`SELECT id,val FROM ${path}`),[[1,77]]);
    };
    const old = ["ID","VAL","AMOUNT"];
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, val BIGINT, amount NUMBER(10,2))`,operationId());
      await sql(`INSERT INTO ${path} VALUES (1,77,5)`,insert);
      if(point==="REVOKED"){
        for(const cmd of ["GRANT ROLE COLUMN_OWNER TO USER COLUMN_WRITER",
          "GRANT USAGE ON DATABASE INSERT_CONTRACT_DB TO ROLE COLUMN_OWNER",
          "GRANT USAGE ON SCHEMA INSERT_CONTRACT_DB.S TO ROLE COLUMN_OWNER",
          "GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE COLUMN_OWNER",
          `GRANT OWNERSHIP ON TABLE ${path} TO ROLE COLUMN_OWNER`]) await sql(cmd);
      }
      if(point==="REJECT") {
        assert.equal(await run("reject"),"CATALOG_VERSION_CHANGED");
        continue;
      }
      if(point==="CONTEXT") await sql("CREATE SCHEMA INSERT_CONTRACT_DB.OTHER_COL");
      assert.equal(await run(point==="BEFORE"?"admitted":point==="NOPROOF"?"claimed":"sent"),"STOPPED");
      if(point==="REVOKED"){
        await sql("REVOKE ROLE COLUMN_OWNER FROM USER COLUMN_WRITER");
        assert.deepEqual((await sql(reconcile)).rows,[[operation,"CHANGED_UNPUBLISHED"]]);
      }
      if(point==="DROP") await verifyLock();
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
    if(point==="REVOKED" || unknown) {
      const state=unknown?"UNKNOWN":"CHANGED_UNPUBLISHED";
      assert.deepEqual((await sql(reconcile)).rows,[[operation,state]]);
      assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2],state);
      await verifyLock();
      if(!unknown) {
        const {token}=await post("/v1/sessions",{user:"COLUMN_WRITER"});
        await assert.rejects(post("/v1/sql",{sql:reconcile},{authorization:`Bearer ${token}`}),/INSUFFICIENT_PRIVILEGES/);
        await sql("GRANT ROLE COLUMN_OWNER TO USER COLUMN_WRITER");
        assert.deepEqual((await sql(reconcile)).rows,[[operation,"COMMITTED"]]);
      }
    }
    if(point==="DROP"){
      const query=`ALTER TABLE ${path} DROP COLUMN val`;
      const [admin,writer]=await Promise.all([sql(reconcile),sql(query,operation.toUpperCase())]);
      assert.deepEqual(admin.rows,[[operation,"COMMITTED"]]);
      assert.equal(writer.operation,operation);
      await assert.rejects(sql(`ALTER TABLE ${path} DROP COLUMN amount`,operation),/OPERATION_ID_CONFLICT/);
    }
    if(point==="BEFORE") assert.deepEqual((await sql(reconcile)).rows,[[operation,"RUNNING"]]);
    const expected = unknown ? "UNKNOWN" : operation;
    assert.deepEqual(await Promise.all([run(),run()]),[expected,expected]);
    const state=(await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(state.length,1);
    assert.equal(state[0][2],unknown?"UNKNOWN":"COMMITTED");
    assert.deepEqual(await columns(),["DROP","REVOKED"].includes(point)?["ID","AMOUNT"]:point==="RENAME"?["ID","RENAMED","AMOUNT"]:
      ["CONTEXT","ADD","BEFORE"].includes(point)?[...old,"EXTRA"]:old);
    assert.deepEqual(await sql(`SELECT id FROM ${path}`),[[1]]);
    assert.deepEqual((await sql(reconcile)).rows,[[operation,state[0][2]]]);
    if(point==="REVOKED"){
      const follow=`ALTER TABLE ${path} ADD COLUMN val BIGINT`;
      const next=operationId();
      assert.equal((await sql(follow,next)).operation,next);
      assert.equal((await sql(follow,next)).operation,next);
      assert.deepEqual(await sql(`SELECT id,val FROM ${path}`),[[1,null]]);
    }
    if(point==="ADD") {
      const next=operationId();
      assert.equal(await probe({table:"RID_COL_ADD",operation:next,stop:"next"}),next);
      assert.deepEqual(await columns(),[...old,"EXTRA","MORE"]);
    }
    console.log(`OK: ${target} columns ${point} ${state[0][2]}`);
  }
  if (phase==="stop") writeFileSync(file,JSON.stringify(cases));
}
