import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkCtas({
  phase,
  dir,
  target,
  post,
  probe,
  operationId,
}) {
  const session = async (user) => (await post("/v1/sessions", { user })).token;
  const execute = (token) => (sql, operation_id) =>
    post(
      "/v1/sql",
      { sql, operation_id },
      { authorization: `Bearer ${token}` },
    );
  const adminToken = await session("ADMIN");
  const admin = execute(adminToken);
  await admin("USE ROLE ACCOUNTADMIN");
  await admin("USE WAREHOUSE INSERT_CONTRACT");
  const stages = {
    CTAS_CREATED: "created",
    CTAS_DATA: "committed",
    CTAS_REPLY: "published",
    CTAS_ZERO: "created",
    CTAS_REVOKED: "committed",
  };
  const file = `${dir}/ctas-${target}.json`;
  if (phase === "stop") {
    await post(
      "/v1/dev/users",
      { name: "CTAS_USER" },
      { authorization: `Bearer ${adminToken}` },
    );
    for (const sql of [
      "CREATE DATABASE CTAS_DB",
      "CREATE SCHEMA CTAS_DB.S",
      "CREATE ROLE CTAS_OWNER",
      "GRANT ROLE CTAS_OWNER TO USER CTAS_USER",
      "GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE CTAS_OWNER",
      "GRANT USAGE ON DATABASE CTAS_DB TO ROLE CTAS_OWNER",
      "GRANT USAGE ON SCHEMA CTAS_DB.S TO ROLE CTAS_OWNER",
      "GRANT CREATE TABLE ON SCHEMA CTAS_DB.S TO ROLE CTAS_OWNER",
      "CREATE ROW ACCESS POLICY CTAS_DB.S.VISIBLE AS (v BIGINT) RETURNS BOOLEAN -> v > 0",
    ])
      await admin(sql);
    const anchor = operationId();
    for (const src of ["SRC", "PRIVATE_SRC"]) {
      await admin(`CREATE TABLE CTAS_DB.S.${src} (ID BIGINT)`);
      await admin(
        `INSERT INTO CTAS_DB.S.${src} VALUES (42),(42),(-1)`,
        src === "SRC" ? anchor : operationId(),
      );
      await admin(
        `ALTER TABLE CTAS_DB.S.${src} ADD ROW ACCESS POLICY CTAS_DB.S.VISIBLE ON (ID)`,
      );
      await admin(`GRANT SELECT ON TABLE CTAS_DB.S.${src} TO ROLE CTAS_OWNER`);
    }
    const cases = {};
    for (const [table, stop] of Object.entries(stages)) {
      cases[table] = operationId();
      assert.equal(
        await probe({ table, operation: cases[table], stop }),
        "STOPPED",
      );
    }
    const owner = execute(await session("CTAS_USER"));
    await owner("USE ROLE CTAS_OWNER");
    const names = (await owner("SHOW TABLES IN SCHEMA CTAS_DB.S")).rows.flat();
    for (const name of Object.keys(cases))
      assert.equal(names.includes(name), name === "CTAS_REPLY");
    await admin("INSERT INTO CTAS_DB.S.SRC VALUES (99)");
    await admin("ALTER TABLE CTAS_DB.S.SRC ADD COLUMN LATER BIGINT");
    await admin(
      "REVOKE SELECT ON TABLE CTAS_DB.S.PRIVATE_SRC FROM ROLE CTAS_OWNER",
    );
    const missing = operationId();
    assert.equal(await probe({ table: "CTAS_MISSING", operation: missing, stop: "claimed" }), "STOPPED");
    writeFileSync(file, JSON.stringify({ cases, anchor, missing }));
    return;
  }
  const { cases, missing } = JSON.parse(readFileSync(file));
  for (let attempt = 0; attempt < 2; attempt++) {
    assert.deepEqual((await admin(`ALTER OPERATION '${missing}' RECONCILE`)).rows, [[missing, "UNKNOWN"]]);
  }
  const writer = execute(await session("CTAS_USER"));
  await writer("USE ROLE CTAS_OWNER");
  await writer("USE WAREHOUSE INSERT_CONTRACT");
  for (const [table, id] of Object.entries(cases)) {
    const reconcile = `ALTER OPERATION '${id}' RECONCILE`;
    await assert.rejects(writer(reconcile), /INSUFFICIENT_PRIVILEGES/);
    if (table === "CTAS_REVOKED") {
      assert.equal((await admin(reconcile)).rows[0][1], "ENDED_UNPUBLISHED");
      await assert.rejects(probe({ table, operation: id }));
      assert.equal(
        (await writer(`SHOW OPERATIONS ID = '${id}'`)).rows[0][2],
        "ENDED_UNPUBLISHED",
      );
      await assert.rejects(
        writer(`SELECT * FROM CTAS_DB.S.${table}`),
        /OBJECT_NOT_FOUND/,
      );
      continue;
    }
    if (table === "CTAS_CREATED" || table === "CTAS_DATA")
      assert.equal((await admin(reconcile)).rows[0][1], "COMMITTED");
    const [first, second, status] = await Promise.all([
      probe({ table, operation: id }),
      probe({ table, operation: id }),
      admin(reconcile),
    ]);
    assert.equal(status.rows[0][1], "COMMITTED");
    assert.deepEqual([first, second], [id, id]);
    assert.deepEqual(
      await writer(`SELECT * FROM CTAS_DB.S.${table}`),
      table === "CTAS_ZERO" ? [] : [[42], [42]],
    );
    assert.deepEqual(
      (await writer(`DESCRIBE TABLE CTAS_DB.S.${table}`)).rows.map(
        (row) => row[0],
      ),
      ["ID"],
    );
    assert.equal(
      (await writer(`SHOW OPERATIONS ID = '${id}'`)).rows[0][2],
      "COMMITTED",
    );
  }
  const visible = await writer("SHOW TABLES IN SCHEMA CTAS_DB.S");
  const column = (name) =>
    visible.columns.findIndex((c) => c.name.toLowerCase() === name);
  const targets = visible.rows.filter((row) =>
    row[column("name")].startsWith("CTAS_"),
  );
  assert.equal(targets.length, 4);
  assert.ok(targets.every((row) => row[column("owner")] === "CTAS_OWNER"));
  console.log(
    `OK: ${target} CTAS restored pinned, policy-filtered rows and original owner at all three crash boundaries`,
  );
}
