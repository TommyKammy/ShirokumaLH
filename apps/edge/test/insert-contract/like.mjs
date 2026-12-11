import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";

export async function checkLikeRecovery({ phase, dir, target, base, post, probe, operationId }) {
  const file = `${dir}/like-${target}.json`;
  const session = async user => (await post("/v1/sessions", { user })).token;
  const execute = token => (sql, operation_id) => post("/v1/sql", { sql, operation_id }, { authorization: `Bearer ${token}` });
  const adminToken = await session("ADMIN");
  const admin = execute(adminToken);
  await admin("USE ROLE ACCOUNTADMIN");
  await admin("USE WAREHOUSE INSERT_CONTRACT");
  const table = name => `LIKE_DB.S.${name}`;
  const create = (dst, src) => `CREATE TABLE ${table(dst)} LIKE ${table(src)}`;
  const replySql = create("LIKE_REPLY", "SRC");
  const noop = `CREATE TABLE IF NOT EXISTS ${table("GONE")} LIKE ${table("SRC")}`;
  if (phase === "stop") {
    await post("/v1/dev/users", { name: "LIKE_WRITER" }, { authorization: `Bearer ${adminToken}` });
    for (const sql of [
      "CREATE ROLE LIKE_OWNER", "GRANT ROLE LIKE_OWNER TO USER LIKE_WRITER",
      "GRANT USAGE ON WAREHOUSE INSERT_CONTRACT TO ROLE LIKE_OWNER",
      "CREATE DATABASE LIKE_DB", "CREATE SCHEMA LIKE_DB.S", "GRANT USAGE ON DATABASE LIKE_DB TO ROLE LIKE_OWNER",
      "GRANT USAGE ON SCHEMA LIKE_DB.S TO ROLE LIKE_OWNER", "GRANT CREATE TABLE ON SCHEMA LIKE_DB.S TO ROLE LIKE_OWNER",
    ]) await admin(sql);
    for (const src of ["SRC", "OLD_SRC", "PRIVATE_SRC"]) {
      await admin(`CREATE TABLE ${table(src)} (id BIGINT NOT NULL COMMENT 'original id', label VARCHAR)`);
      await admin(`GRANT SELECT ON TABLE ${table(src)} TO ROLE LIKE_OWNER`);
    }
  }
  const writerToken = await session("LIKE_WRITER");
  const writer = execute(writerToken);
  await writer("USE ROLE LIKE_OWNER");
  await writer("USE WAREHOUSE INSERT_CONTRACT");
  const reconcile = id => admin(`ALTER OPERATION '${id}' RECONCILE`);

  if (phase === "stop") {
    const cases = {};
    const anchor = operationId();
    await admin(`INSERT INTO ${table("SRC")} VALUES (1, 'source')`, anchor);
    const columns = (await writer(`DESCRIBE TABLE ${table("SRC")}`)).rows;
    for (const name of ["LIKE_FROZEN", "LIKE_REPLACED", "LIKE_NO_SELECT", "LIKE_NO_CREATE"]) {
      cases[name] = operationId();
      assert.equal(await probe({ table: name, operation: cases[name], stop: "sent" }), "STOPPED");
    }
    cases.LIKE_REPLY = operationId();
    const lost = await fetch(base + "/v1/sql", {
      method: "POST", headers: { authorization: `Bearer ${writerToken}`, origin: base, "content-type": "application/json" },
      body: JSON.stringify({ sql: replySql, operation_id: cases.LIKE_REPLY }),
    });
    assert.equal(lost.status, 200);
    await lost.body.cancel();
    assert.deepEqual(await writer(`SELECT * FROM ${table("LIKE_REPLY")}`), []);
    await writer(`INSERT INTO ${table("LIKE_REPLY")} VALUES (2, 'later')`);
    await writer(`CREATE TABLE ${table("GONE")} (v BIGINT)`);
    const noopId = operationId();
    const noopRows = (await writer(noop, noopId)).rows;
    assert.deepEqual(noopRows, [["GONE already exists, statement succeeded."]]);
    await writer(`DROP TABLE ${table("GONE")}`);
    await admin(`ALTER TABLE ${table("SRC")} ADD COLUMN later BIGINT`);
    await admin(`CREATE OR REPLACE TABLE ${table("OLD_SRC")} (replacement BIGINT)`);
    await admin(`GRANT SELECT ON TABLE ${table("OLD_SRC")} TO ROLE LIKE_OWNER`);
    await admin(`REVOKE SELECT ON TABLE ${table("PRIVATE_SRC")} FROM ROLE LIKE_OWNER`);
    writeFileSync(file, JSON.stringify({ cases, anchor, columns, noopId, noopRows }));
    return;
  }

  const { cases, columns, noopId, noopRows } = JSON.parse(readFileSync(file));
  const retries = await Promise.all([cases.LIKE_REPLY, cases.LIKE_REPLY.toUpperCase()].map(id => writer(replySql, id)));
  for (const result of retries) {
    assert.deepEqual(result.rows, [["Table LIKE_REPLY successfully created."]]);
    assert.equal(result.operation, cases.LIKE_REPLY);
  }
  assert.deepEqual(await writer(`SELECT * FROM ${table("LIKE_REPLY")}`), [[2, "later"]]);
  await assert.rejects(writer(create("LIKE_REPLY", "OLD_SRC"), cases.LIKE_REPLY), /OPERATION_ID_CONFLICT/);
  assert.deepEqual((await writer(noop, noopId)).rows, noopRows);
  await assert.rejects(writer(`SELECT * FROM ${table("GONE")}`), /OBJECT_NOT_FOUND/);

  assert.deepEqual((await reconcile(cases.LIKE_FROZEN)).rows, [[cases.LIKE_FROZEN, "COMMITTED"]]);
  assert.deepEqual((await writer(`DESCRIBE TABLE ${table("LIKE_FROZEN")}`)).rows, columns);
  assert.equal((await writer(`DESCRIBE TABLE ${table("SRC")}`)).rows.length, columns.length + 1);
  assert.deepEqual(await writer(`SELECT * FROM ${table("LIKE_FROZEN")}`), []);
  // Isolate the source checks while the destination grant is still present.
  for (const id of [cases.LIKE_REPLACED, cases.LIKE_NO_SELECT]) {
    assert.deepEqual((await reconcile(id)).rows, [[id, "ENDED_UNPUBLISHED"]]);
  }
  await admin("REVOKE CREATE TABLE ON SCHEMA LIKE_DB.S FROM ROLE LIKE_OWNER");
  for (const [name, id] of Object.entries(cases)) {
    const expected = ["LIKE_FROZEN", "LIKE_REPLY"].includes(name) ? "COMMITTED" : "ENDED_UNPUBLISHED";
    assert.deepEqual((await reconcile(id)).rows, [[id, expected]]);
    const rows = (await writer(`SHOW OPERATIONS ID = '${id}'`)).rows;
    assert.equal(rows.length, 1);
    assert.equal(rows[0][2], expected);
  }
  const visible = await writer("SHOW TABLES IN SCHEMA LIKE_DB.S");
  const column = name => visible.columns.findIndex(c => c.name.toLowerCase() === name);
  const destinations = visible.rows.filter(row => row[column("name")].startsWith("LIKE_"));
  assert.deepEqual(destinations.map(row => [row[column("name")], row[column("owner")]]).sort(),
    [["LIKE_FROZEN", "LIKE_OWNER"], ["LIKE_REPLY", "LIKE_OWNER"]]);
  console.log(`OK: ${target} LIKE retained admitted columns, owner and later row; replacement and both revocations prevented publication; no-op stayed dropped`);
}
