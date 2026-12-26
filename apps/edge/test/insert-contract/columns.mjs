import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

async function describe(sql, path) {
  return (await sql(`DESCRIBE TABLE ${path}`)).rows.map(row => [row[0], row[1], row[3]]);
}

// A length change updates the logical type, while Iceberg keeps the same string field.
async function checkWidth({phase,dir,target,operationId,sql,probe}) {
  const file = `${dir}/width-${target}.json`;
  const table = "RID_COL_WIDTH";
  const path = `INSERT_CONTRACT_DB.S.${table}`;
  const check = async width => {
    assert.deepEqual(await describe(sql,path), [["LABEL", `VARCHAR(${width})`, "Y"]]);
    assert.deepEqual(await sql(`SELECT * FROM ${path}`), [["雪山"]]);
  };
  if (phase === "stop") {
    const operation = operationId();
    await sql(`CREATE TABLE ${path} (label VARCHAR(3))`);
    await sql(`INSERT INTO ${path} VALUES ('雪山')`, operationId());
    for (const statement of [
      `INSERT INTO ${path} VALUES ('ok'), ('abcd')`,
      `INSERT INTO ${path} SELECT '1234'`,
      `UPDATE ${path} SET label = '春夏秋冬'`,
    ]) {
      for (const id of [undefined, operationId()]) {
        await assert.rejects(sql(statement, id), /POLICY_VIOLATION/, statement);
      }
      await check(3);
    }
    assert.equal(await probe({table,operation,stop:"claimed"}), "STOPPED");
    await check(3);
    writeFileSync(file, JSON.stringify({operation}));
    return;
  }
  const {operation} = JSON.parse(readFileSync(file));
  await check(3);
  assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows, [[operation, "COMMITTED"]]);
  assert.equal(await probe({table,operation}), operation);
  await check(5);
  await sql(`INSERT INTO ${path} VALUES ('abcde')`, operationId());
  await assert.rejects(sql(`INSERT INTO ${path} SELECT '123456'`, operationId()), /POLICY_VIOLATION/);
  await sql(`ALTER TABLE ${path} ADD COLUMN short CHAR(1)`, operationId());
  await sql(`ALTER TABLE ${path} RENAME COLUMN short TO tag`, operationId());
  await sql(`UPDATE ${path} SET tag = '🐻'`, operationId());
  await assert.rejects(sql(`UPDATE ${path} SET tag = '🐻雪'`, operationId()), /POLICY_VIOLATION/);
  assert.deepEqual(await sql(`SELECT tag FROM ${path}`), [["🐻"], ["🐻"]]);
  assert.deepEqual(await sql(`SELECT label FROM ${path} WHERE label = 'abcde'`), [["abcde"]]);
  console.log(`OK: ${target} logical VARCHAR widening after restart, reconcile and replay`);
}

export async function checkColumns({phase,dir,target,operationId,sql,probe,post}) {
  const file = `${dir}/columns-${target}.json`;
  const usage = async () => Object.fromEntries((await sql("SHOW LIMITS")).rows
    .filter(([key]) => ["storage", "quarantined_storage"].includes(key))
    .map(([key,,value]) => [key, Number(value)]));
  if (phase==="stop") {
    const race="INSERT_CONTRACT_DB.S.RID_NN_RACE";
    await sql(`CREATE TABLE ${race} (id BIGINT, val BIGINT)`);
    await sql(`INSERT INTO ${race} VALUES (1,77)`,operationId());
    const id=operationId();
    assert.equal(await probe({table:"RID_NN_RACE",operation:id}),"CATALOG_VERSION_CHANGED");
    assert.equal((await sql(`SHOW OPERATIONS ID = '${id}'`)).rows[0][2],"FAILED");
    assert.deepEqual(await sql(`SELECT * FROM ${race} ORDER BY id`),[[1,77],[2,null]]);
    const stmt=`ALTER TABLE ${race} ALTER COLUMN val SET NOT NULL`;
    const failed=operationId();
    await sql(`CREATE ROW ACCESS POLICY INSERT_CONTRACT_DB.S.NN_VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> v = 1`);
    await sql(`ALTER TABLE ${race} ADD ROW ACCESS POLICY INSERT_CONTRACT_DB.S.NN_VISIBLE ON (id)`);
    assert.deepEqual(await sql(`SELECT val FROM ${race}`),[[77]]);
    await assert.rejects(sql(stmt,failed),/POLICY_VIOLATION/);
    await sql(`ALTER TABLE ${race} DROP ROW ACCESS POLICY INSERT_CONTRACT_DB.S.NN_VISIBLE`);
    await sql(`DELETE FROM ${race} WHERE id = 2`,operationId());
    await assert.rejects(sql(stmt,failed),/POLICY_VIOLATION/);
    await sql(stmt,operationId());
    assert.equal((await sql(`DESCRIBE TABLE ${race}`)).rows[1][3],"N");
    await sql(`ALTER TABLE ${race} ALTER COLUMN val DROP NOT NULL`,operationId());
    await sql(`INSERT INTO ${race} VALUES (3,NULL)`,operationId());
    assert.deepEqual(await sql(`SELECT val FROM ${race} ORDER BY id`),[[77],[null]]);
    const empty="INSERT_CONTRACT_DB.S.RID_NN_EMPTY";
    await sql(`CREATE TABLE ${empty} (id BIGINT)`);
    await sql(`ALTER TABLE ${empty} ALTER COLUMN id SET NOT NULL`);
    await sql(`INSERT INTO ${empty} VALUES (1)`,operationId());
    await sql(`ALTER TABLE ${empty} ADD COLUMN extra BIGINT`);
    await assert.rejects(sql(`ALTER TABLE ${empty} ALTER COLUMN extra SET NOT NULL`),/POLICY_VIOLATION/);
    console.log(`OK: ${target} SET NOT NULL concurrent insert, hidden NULL, failed replay, empty and added column`);
  }
  await checkWidth({phase,dir,target,operationId,sql,probe});
  const cases = phase === "stop" ? ["REQUIRED","CONTEXT","REJECT","ADD","DROP","RENAME","NULL","TYPE","BEFORE","RESEND","NOPROOF","REVOKED"]
    .map(point => ({point, operation:operationId(),insert:operationId()})) : JSON.parse(readFileSync(file));
  for (const {point, operation,insert} of cases) {
    const table = "RID_COL_" + point;
    const path = "INSERT_CONTRACT_DB.S." + table;
    const run = stop => probe({table,operation,stop});
    const id = ["ID","BIGINT","N"];
    const val = ["VAL","BIGINT","Y"];
    const amount = ["AMOUNT","NUMBER(10,2)","Y"];
    const old = [id,val,amount];
    const checkRow = async (schema, expected) => {
      assert.deepEqual(await describe(sql,path), schema, table);
      // Compare the decimal in SQL to avoid depending on the Arrow JS decimal representation.
      const projection = schema.map(([name]) => name === "AMOUNT" ? "amount = 5.25" : name);
      assert.deepEqual(await sql(`SELECT ${projection.join(", ")} FROM ${path}`), [expected], table);
    };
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
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT NOT NULL, val BIGINT, amount NUMBER(10,2))`,operationId());
      await sql(`INSERT INTO ${path} VALUES (1,77,5.25)`,insert);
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
      assert.equal(await run(["BEFORE","RESEND"].includes(point)?"admitted":point==="NOPROOF"?"claimed":"sent"),"STOPPED");
      if(point==="REVOKED"){
        await sql("REVOKE ROLE COLUMN_OWNER FROM USER COLUMN_WRITER");
        assert.deepEqual((await sql(reconcile)).rows,[[operation,"CHANGED_UNPUBLISHED"]]);
      }
      if(point==="DROP") await verifyLock();
      assert.deepEqual(await describe(sql,path),old);
      continue;
    }
    await checkRow(old,[1,77,true]);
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
    if(point==="REQUIRED"){
      const query=`ALTER TABLE ${path} ALTER COLUMN val SET NOT NULL`;
      assert.equal((await sql(`DESCRIBE TABLE ${path}`)).rows[1][3],"Y");
      await assert.rejects(sql(`INSERT INTO ${path} VALUES (2,NULL,5)`,operationId()),/OPERATION_OUTCOME_UNKNOWN/);
      assert.deepEqual((await sql(reconcile)).rows,[[operation,"COMMITTED"]]);
      assert.equal((await sql(query,operation)).operation,operation);
      assert.equal((await sql(`DESCRIBE TABLE ${path}`)).rows[1][3],"N");
      await assert.rejects(sql(`INSERT INTO ${path} VALUES (2,NULL,5)`,operationId()),/POLICY_VIOLATION/);
      await assert.rejects(sql(`UPDATE ${path} SET val=NULL`,operationId()),/POLICY_VIOLATION/);
    }
    if(point==="DROP"){
      const query=`ALTER TABLE ${path} DROP COLUMN val`;
      const [admin,writer]=await Promise.all([sql(reconcile),sql(query,operation.toUpperCase())]);
      assert.deepEqual(admin.rows,[[operation,"COMMITTED"]]);
      assert.equal(writer.operation,operation);
      await assert.rejects(sql(`ALTER TABLE ${path} DROP COLUMN amount`,operation),/OPERATION_ID_CONFLICT/);
    }
    const resendUsage = ["BEFORE","RESEND"].includes(point) ? await usage() : undefined;
    if(point==="BEFORE") {
      assert.deepEqual((await sql(reconcile)).rows,[[operation,"FAILED"]]);
      assert.deepEqual((await sql(reconcile)).rows,[[operation,"FAILED"]]);
      assert.deepEqual(await usage(),resendUsage);
    }
    const expected = unknown ? "UNKNOWN" : point==="BEFORE" ? "CATALOG_VERSION_CHANGED" : operation;
    assert.deepEqual(await Promise.all([run(),run()]),[expected,expected]);
    const state=(await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(state.length,1);
    assert.equal(state[0][2],unknown?"UNKNOWN":point==="BEFORE"?"FAILED":"COMMITTED");
    if(point==="BEFORE") {
      assert.deepEqual(await usage(),resendUsage);
      assert.deepEqual((await sql(reconcile)).rows,[[operation,"FAILED"]]);
    }
    if(point==="RESEND") {
      assert.equal((await usage()).quarantined_storage,resendUsage.quarantined_storage);
      assert.deepEqual((await sql(reconcile)).rows,[[operation,"COMMITTED"]]);
    }
    const extra = ["EXTRA","BIGINT","Y"];
    if (["DROP","REVOKED"].includes(point)) {
      await checkRow([id,amount],[1,true]);
    } else if (["CONTEXT","ADD","RESEND"].includes(point)) {
      await checkRow([...old,extra],[1,77,true,null]);
    } else if (point === "BEFORE") {
      await checkRow(old,[1,77,true]);
    } else {
      const schema = {
        RENAME: [id,["RENAMED","BIGINT","Y"],amount],
        REQUIRED: [id,["VAL","BIGINT","N"],amount],
        NULL: [["ID","BIGINT","Y"],val,amount],
        TYPE: [id,val,["AMOUNT","NUMBER(12,2)","Y"]],
        NOPROOF: old,
      }[point];
      await checkRow(schema,[1,77,true]);
    }
    assert.deepEqual((await sql(reconcile)).rows,[[operation,state[0][2]]]);
    if(point==="REVOKED"){
      const follow=`ALTER TABLE ${path} ADD COLUMN val BIGINT`;
      const next=operationId();
      assert.equal((await sql(follow,next)).operation,next);
      assert.equal((await sql(follow,next)).operation,next);
      await checkRow([id,amount,val],[1,true,null]);
    }
    if(point==="ADD") {
      const next=operationId();
      assert.equal(await probe({table:"RID_COL_ADD",operation:next,stop:"next"}),next);
      await checkRow([...old,extra,["MORE","BIGINT","Y"]],[1,77,true,null,null]);
    }
    console.log(`OK: ${target} columns ${point} ${state[0][2]}`);
  }
  if (phase==="stop") writeFileSync(file,JSON.stringify(cases));
}
