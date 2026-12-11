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
  const statement = table => `CREATE TABLE CTAS_DB.S.${table} AS SELECT * FROM CTAS_DB.S.` +
    (table === "CTAS_REVOKED" ? "PRIVATE_SRC" : "SRC") +
    (table === "CTAS_ZERO" ? " WHERE ID < 0" : "");
  const ifAbsent = table => statement(table).replace("CREATE TABLE", "CREATE TABLE IF NOT EXISTS");
  const replace = table => statement(table).replace("CREATE TABLE", "CREATE OR REPLACE TABLE")
    .replace(/\.SRC$/, table === "CTAS_SWAP_SELF" ? "." + table : table === "CTAS_SWAP_POLICY" ? ".POLICY_SRC" : ".SRC");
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
    for (const src of ["SRC", "PRIVATE_SRC", "POLICY_SRC"]) {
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
    const swaps = {};
    const publicId = operationId();
    const swapId = operationId();
    const initial = execute(await session("CTAS_USER"));
    await initial("USE ROLE CTAS_OWNER");
    await initial("USE WAREHOUSE INSERT_CONTRACT");
    for (const suffix of ["CREATED", "DATA", "SELF", "CHANGED", "VERSION", "OWNER", "POLICY", "REPLY"]) {
      const table = "CTAS_SWAP_" + suffix;
      const dest = "CTAS_DB.S." + table;
      const operation = operationId();
      swaps[table] = operation;
      const self = suffix === "SELF";
      if (self) {
        await initial(statement(table), operationId());
      } else {
        await initial(`CREATE TABLE ${dest} (ID BIGINT)`);
        await initial(`INSERT INTO ${dest} VALUES (7)`, operationId());
      }
      const stop = suffix === "CREATED" ? "created" : suffix === "REPLY" ? "published" : "committed";
      assert.equal(await probe({ table, operation, stop }), "STOPPED");
      assert.deepEqual(await initial(`SELECT * FROM ${dest}`), self || suffix === "REPLY" ? [[42], [42]] : [[7]]);
    }
    await assert.rejects(initial("INSERT INTO CTAS_DB.S.CTAS_SWAP_DATA VALUES (8)", operationId()), /CATALOG_VERSION_CHANGED/);
    await assert.rejects(initial("INSERT INTO CTAS_DB.S.CTAS_SWAP_DATA VALUES (8)"), /CATALOG_VERSION_CHANGED/);
    await initial("CREATE OR REPLACE TABLE CTAS_DB.S.CTAS_SWAP_CHANGED (OTHER BIGINT)");
    await initial("INSERT INTO CTAS_DB.S.CTAS_SWAP_CHANGED VALUES (9)");
    await initial("ALTER TABLE CTAS_DB.S.CTAS_SWAP_VERSION ADD COLUMN EXTRA BIGINT");
    await admin("GRANT OWNERSHIP ON TABLE CTAS_DB.S.CTAS_SWAP_OWNER TO ROLE ACCOUNTADMIN");
    await initial("CREATE TABLE CTAS_DB.S.SAVED (OLD_VAL BIGINT)");
    await admin("ALTER TABLE CTAS_DB.S.POLICY_SRC DROP ROW ACCESS POLICY CTAS_DB.S.VISIBLE");
    await initial(replace("SAVED"), swapId);
    await initial("INSERT INTO CTAS_DB.S.SAVED VALUES (17)", operationId());
    await initial(statement("PUBLIC_COPY"), publicId); // discard response, retry after restart
    const copyId = operationId();
    await initial(ifAbsent("RETAINED"), copyId);
    await initial("INSERT INTO CTAS_DB.S.RETAINED VALUES (18)", operationId());
    const conditional = {};
    const noop = operationId();
    await initial("CREATE TABLE CTAS_DB.S.CTAS_IF_EXISTS (OLD_VAL BIGINT)");
    await initial("INSERT INTO CTAS_DB.S.CTAS_IF_EXISTS VALUES (17)");
    const skipped = await initial(ifAbsent("CTAS_IF_EXISTS"), noop);
    assert.deepEqual(skipped.rows, [["CTAS_IF_EXISTS already exists, statement succeeded."]]);
    assert.deepEqual(await initial("SELECT OLD_VAL FROM CTAS_DB.S.CTAS_IF_EXISTS"), [[17]]);
    await initial("DROP TABLE CTAS_DB.S.CTAS_IF_EXISTS");
    for (const [table, stop] of Object.entries({
      CTAS_IF_CREATED: "created", CTAS_IF_DATA: "committed",
      CTAS_IF_RACE: "committed", CTAS_IF_REPLY: "published",
    })) {
      const operation = operationId();
      conditional[table] = operation;
      assert.equal(await probe({ table, operation, stop }), "STOPPED");
    }
    await initial("CREATE TABLE CTAS_DB.S.CTAS_IF_RACE (WINNER BIGINT)");
    await initial("INSERT INTO CTAS_DB.S.CTAS_IF_RACE VALUES (23)");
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
    writeFileSync(file, JSON.stringify({ cases, swaps, conditional, noop, copyId, anchor, missing, publicId, swapId }));
    return;
  }
  const { cases, swaps, conditional, noop, copyId, missing, publicId, swapId } = JSON.parse(readFileSync(file));
  for (let attempt = 0; attempt < 2; attempt++) {
    assert.deepEqual((await admin(`ALTER OPERATION '${missing}' RECONCILE`)).rows, [[missing, "UNKNOWN"]]);
  }
  const writer = execute(await session("CTAS_USER"));
  await writer("USE ROLE CTAS_OWNER");
  await writer("USE WAREHOUSE INSERT_CONTRACT");
  const skipped = await writer(ifAbsent("CTAS_IF_EXISTS"), noop);
  assert.deepEqual(skipped.rows, [["CTAS_IF_EXISTS already exists, statement succeeded."]]);
  assert.equal(skipped.operation, noop);
  await assert.rejects(writer(statement("CTAS_IF_EXISTS"), noop), /OPERATION_ID_CONFLICT/);
  assert.equal((await writer(ifAbsent("RETAINED"), copyId)).operation, copyId);
  assert.deepEqual(await writer("SELECT * FROM CTAS_DB.S.RETAINED ORDER BY ID"), [[18], [42], [42]]);
  await admin("CREATE TABLE CTAS_DB.S.INVISIBLE (ID BIGINT)");
  await assert.rejects(writer(ifAbsent("INVISIBLE"), operationId()), /OBJECT_ALREADY_EXISTS/);
  const candidates = [31, 32].map(value => ({
    sql: `CREATE TABLE IF NOT EXISTS CTAS_DB.S.SINGLE AS SELECT ${value} AS ID`,
    id: operationId(), value,
  }));
  const outcomes = await Promise.all(candidates.map(c => writer(c.sql, c.id)));
  const created = outcomes.map(r => r.rows[0][0] === "Table SINGLE successfully created.");
  assert.equal(created.filter(Boolean).length, 1);
  for (const [index, c] of candidates.entries()) {
    assert.deepEqual((await writer(c.sql, c.id)).rows, outcomes[index].rows);
  }
  assert.deepEqual(await writer("SELECT ID FROM CTAS_DB.S.SINGLE"), [[candidates[created.indexOf(true)].value]]);
  await assert.rejects(writer("SELECT * FROM CTAS_DB.S.CTAS_IF_EXISTS"), /OBJECT_NOT_FOUND/);
  for (const [table, operation] of Object.entries(conditional)) {
    const race = table === "CTAS_IF_RACE";
    const reconcile = `ALTER OPERATION '${operation}' RECONCILE`;
    await assert.rejects(writer(reconcile), /INSUFFICIENT_PRIVILEGES/);
    if (table === "CTAS_IF_CREATED") assert.equal((await admin(reconcile)).rows[0][1], "COMMITTED");
    const [first, second, status] = await Promise.all([
      writer(ifAbsent(table), operation), writer(ifAbsent(table), operation), admin(reconcile),
    ]);
    assert.equal(status.rows[0][1], race ? "ENDED_UNPUBLISHED" : "COMMITTED");
    assert.deepEqual([first.operation, second.operation], [operation, operation]);
    assert.deepEqual(first.rows, second.rows);
    if (race) assert.deepEqual(first.rows, [[`${table} already exists, statement succeeded.`]]);
    if (table === "CTAS_IF_REPLY") {
      // The physical verifier compares this table’s UUID, snapshot, files and row IDs across restart.
      const skip = await writer(ifAbsent(table), operationId());
      assert.deepEqual(skip.rows, [[`${table} already exists, statement succeeded.`]]);
      assert.deepEqual((await writer(`DESCRIBE TABLE CTAS_DB.S.${table}`)).rows.map(r => r[0]), ["ID"]);
    }
    assert.equal((await writer(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2],
      race ? "ENDED_UNPUBLISHED" : "COMMITTED");
    assert.deepEqual(await writer(`SELECT ${race ? "WINNER" : "ID"} FROM CTAS_DB.S.${table}`),
      race ? [[23]] : [[42], [42]]);
  }
  for (const [table, operation] of Object.entries(swaps)) {
    const dest = "CTAS_DB.S." + table;
    const failure = ["CTAS_SWAP_CHANGED", "CTAS_SWAP_VERSION", "CTAS_SWAP_OWNER", "CTAS_SWAP_POLICY"].includes(table);
    const reconcile = `ALTER OPERATION '${operation}' RECONCILE`;
    await assert.rejects(writer(reconcile), /INSUFFICIENT_PRIVILEGES/);
    if (failure) {
      assert.equal((await admin(reconcile)).rows[0][1], "ENDED_UNPUBLISHED");
      await assert.rejects(writer(replace(table), operation));
    } else {
      if (table === "CTAS_SWAP_CREATED") assert.equal((await admin(reconcile)).rows[0][1], "COMMITTED");
      const [reply, status] = await Promise.all([writer(replace(table), operation), admin(reconcile)]);
      assert.equal(reply.operation, operation);
      assert.equal(status.rows[0][1], "COMMITTED");
    }
    assert.equal((await writer(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2],
      failure ? "ENDED_UNPUBLISHED" : "COMMITTED");
    const read = table === "CTAS_SWAP_OWNER" ? admin : writer;
    const expected = {CTAS_SWAP_POLICY: [[7]], CTAS_SWAP_OWNER: [[7]], CTAS_SWAP_VERSION: [[7, null]], CTAS_SWAP_CHANGED: [[9]]};
    assert.deepEqual(await read(`SELECT * FROM ${dest}`), expected[table] ?? [[42], [42]]);
  }
  assert.equal((await writer(replace("SAVED"), swapId)).operation, swapId);
  assert.deepEqual(await writer("SELECT * FROM CTAS_DB.S.SAVED ORDER BY ID"), [[17], [42], [42]]);
  await assert.rejects(writer(statement("SAVED"), swapId), /OPERATION_ID_CONFLICT/);
  await writer(replace("ABSENT"), operationId());
  assert.deepEqual(await writer("SELECT ID FROM CTAS_DB.S.ABSENT ORDER BY ID"), [[42], [42], [99]]);
  const replay = await writer(statement("PUBLIC_COPY"), publicId);
  assert.equal(replay.operation, publicId);
  assert.equal(replay.route, "warehouse");
  assert.deepEqual(await writer("SELECT * FROM CTAS_DB.S.PUBLIC_COPY"), [[42], [42]]);
  await assert.rejects(writer(statement("OTHER"), publicId), /OPERATION_ID_CONFLICT/);
  await admin("CREATE MASKING POLICY CTAS_DB.S.HIDE AS (v VARCHAR) RETURNS VARCHAR -> '***'");
  await admin("CREATE TABLE CTAS_DB.S.SECRETS (VAL VARCHAR WITH MASKING POLICY CTAS_DB.S.HIDE)");
  await admin("INSERT INTO CTAS_DB.S.SECRETS VALUES ('private')");
  await admin("GRANT SELECT ON TABLE CTAS_DB.S.SECRETS TO ROLE CTAS_OWNER");
  await writer("CREATE TABLE CTAS_DB.S.MASKED AS SELECT VAL FROM CTAS_DB.S.SECRETS");
  assert.deepEqual(await writer("SELECT * FROM CTAS_DB.S.MASKED"), [["***"]]);
  for (const [table, id] of Object.entries(cases)) {
    const reconcile = `ALTER OPERATION '${id}' RECONCILE`;
    await assert.rejects(writer(reconcile), /INSUFFICIENT_PRIVILEGES/);
    if (table === "CTAS_REVOKED") {
      assert.equal((await admin(reconcile)).rows[0][1], "ENDED_UNPUBLISHED");
      await assert.rejects(writer(statement(table), id));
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
      writer(statement(table), id),
      writer(statement(table), id),
      admin(reconcile),
    ]);
    assert.equal(status.rows[0][1], "COMMITTED");
    assert.deepEqual([first.operation, second.operation], [id, id]);
    assert.deepEqual(first.rows, second.rows);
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
  const conditionalTargets = visible.rows.filter(row => Object.hasOwn(conditional, row[column("name")]));
  assert.equal(conditionalTargets.length, 4);
  assert.ok(conditionalTargets.every(row => row[column("owner")] === "CTAS_OWNER"));
  const targets = visible.rows.filter((row) =>
    Object.hasOwn(cases, row[column("name")]),
  );
  assert.equal(targets.length, 4);
  assert.ok(targets.every((row) => row[column("owner")] === "CTAS_OWNER"));
  console.log(
    `OK: ${target} CTAS restored pinned, policy-filtered rows and original owner at all three crash boundaries`,
  );
}
