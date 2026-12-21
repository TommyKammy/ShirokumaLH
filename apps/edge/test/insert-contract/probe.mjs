import { checkUpload } from "./upload.mjs";
import { checkProfile } from "./profile.mjs";
import { checkAudit } from "./audit.mjs";
import { checkKeys } from "./keys.mjs";
import { checkColumns } from "./columns.mjs";
import { checkUpdate } from "./update.mjs";
import { checkDelete } from "./delete.mjs";
import { checkInsertSelect } from "./insert-select.mjs";
// Run once to stop at each boundary, then run again after both edge processes restart.
import { checkCtas } from "./ctas.mjs";
import { checkReplacement } from "./replace.mjs";
import { checkLikeRecovery } from "./like.mjs";
import { checkAdminCreate } from "./admin-create.mjs";
import { checkCreateRecovery } from "./create.mjs";
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
const [phase, dir, workers, native] = process.argv.slice(2);
const points = ["admitted", "leased", "files", "child", "claimed", "sent", "version", "empty", "reply"];
function operationId() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = (b[6] & 15) | 112;
  b[8] = (b[8] & 63) | 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}

for (const [target, port] of [
  ["Wrangler", workers],
  ["native", native],
]) {
  const base = `http://localhost:${port}`;
  const receipts = {};
  async function post(path, body, headers = {}, capture) {
    const response = await fetch(base + path, {
      method: "POST",
      headers: { "content-type": "application/json", origin: base, ...headers },
      body: JSON.stringify(body),
    });
    if (path === "/v1/sql") {
      assert.equal(response.headers.has("x-shirokuma-internal-profile"), false);
      assert.equal(response.headers.has("x-shirokuma-internal-mapping-pins"), false);
      const pins = response.headers.get("x-shirokuma-pinned") ?? "";
      assert.doesNotMatch(pins, /policy mapping/);
      if (response.ok && body.sql.includes("PF_DIRECT d JOIN")) {
        assert.deepEqual(JSON.parse(pins).map(pin => pin.name), ["INSERT_CONTRACT_DB.S.PF_DIRECT"]);
      }
      if (/FROM INSERT_CONTRACT_DB\.S\.PF_(READ|BAD)/.test(body.sql)) assert.doesNotMatch(pins, /PF_SOURCE/);
    }
    if (!response.ok) throw new Error(`${target} ${path} HTTP ${response.status}: ${await response.text()}`);
    if (capture || path === "/v1/uploads") {
      const name = capture ?? "upload";
      const query = response.headers.get("x-shirokuma-query-id");
      const operation = response.headers.get("x-shirokuma-operation-id");
      assert.ok(query && operation);
      receipts[name] ??= { query, operation };
    }
    if (response.headers.get("content-type")?.includes("application/json")) return response.json();
    const table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
    return Array.from({ length: table.numRows }, (_, row) =>
      table.schema.fields.map((_, col) => {
        const value = table.getChildAt(col).get(row);
        return typeof value === "bigint" ? Number(value) : value;
      }),
    );
  }
  const { token } = await post("/v1/sessions", { user: "ADMIN" });
  const sql = (sql, operation_id, capture) => post("/v1/sql", { sql, operation_id }, { authorization: `Bearer ${token}` }, capture);
  const probe = (input) => post("/__insert_contract", input, { "x-contract-key": process.env.INSERT_CONTRACT_KEY });
  const file = `${dir}/insert-${target}.json`;
  if (phase === "age") await sql("CREATE WAREHOUSE INSERT_CONTRACT INITIALLY_SUSPENDED = TRUE");
  await sql("USE ROLE ACCOUNTADMIN");
  await sql("USE WAREHOUSE INSERT_CONTRACT");
  // Isolate the lost DDL response from unrelated data intents across a real restart.
  const ageFile = `${dir}/age-${target}.json`;
  const checkAge = async (operation, state) => {
    assert.equal((await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows[0][2], state);
    const limits = Object.fromEntries((await sql("SHOW LIMITS")).rows.map(([key, , used]) => [key, used]));
    assert.equal(limits.quarantined_storage, 0);
    const age = limits.oldest_unsettled_operation;
    if (state === "UNKNOWN") assert.ok(Number.isInteger(age) && age >= 0, `age=${age}`);
    else assert.equal(age, null);
    return age;
  };
  if (phase === "age") {
    await sql("CREATE DATABASE INSERT_CONTRACT_DB");
    await sql("CREATE SCHEMA INSERT_CONTRACT_DB.S");
    await sql("CREATE TABLE INSERT_CONTRACT_DB.S.RID_COL_AGE (id BIGINT)");
    const operation = operationId();
    assert.equal(await probe({table: "RID_COL_AGE", operation, stop: "lost"}), "UNKNOWN");
    const age = await checkAge(operation, "UNKNOWN");
    writeFileSync(ageFile, JSON.stringify({operation, age}));
    continue;
  }
  if (phase === "stop") {
    const {operation, age} = JSON.parse(readFileSync(ageFile));
    const restored = await checkAge(operation, "UNKNOWN");
    assert.ok(restored >= age);
    assert.deepEqual((await sql(`ALTER OPERATION '${operation}' RECONCILE`)).rows, [[operation, "COMMITTED"]]);
    await checkAge(operation, "COMMITTED");
    console.log(`OK: ${target} column age ${age} -> ${restored} -> NULL, quarantined bytes 0`);
  }
  if (phase === "resume") {
    const saved = JSON.parse(readFileSync(`${dir}/snapshots-${target}.json`));
    const path = "INSERT_CONTRACT_DB.S.TT_HISTORY";
    const read = (name, when = "AT") => sql(`SELECT id FROM ${path} ${when}(STATEMENT => '${saved[name].query}') ORDER BY id`);
    assert.deepEqual(await read("first", "BEFORE"), []);
    assert.deepEqual(await read("second"), [[1],[2]]);
    assert.deepEqual(await read("update"), [[1],[3]]);
    assert.deepEqual(await read("delete"), [[1]]);
    assert.deepEqual(await read("truncate", "BEFORE"), [[1]]);
    assert.deepEqual(await read("truncate"), []);
    for (const name of ["empty", "retry", "copy"]) await assert.rejects(read(name), /TIME_TRAVEL_DATA_NOT_AVAILABLE/);
    const copy = `${path}_COPY`;
    const atCopy = `SELECT id FROM ${copy} AT(STATEMENT => '${saved.copy.query}')`;
    assert.deepEqual(await sql(atCopy), [[1]]);
    await sql(`ALTER TABLE ${copy} ADD COLUMN scope_flag BIGINT`);
    await sql("CREATE ROW ACCESS POLICY INSERT_CONTRACT_DB.S.TT_SCOPE AS (v BIGINT) RETURNS BOOLEAN -> v IS NULL");
    await sql(`ALTER TABLE ${copy} ADD ROW ACCESS POLICY INSERT_CONTRACT_DB.S.TT_SCOPE ON (scope_flag)`);
    assert.deepEqual(await sql(`SELECT id FROM ${copy}`), [[1]]);
    await assert.rejects(sql(atCopy), /POLICY_VIOLATION/);
    // Page authorization must keep the original clock while checking current grants.
    const headers = { authorization: `Bearer ${token}`, origin: base, "content-type": "application/json" };
    const response = await fetch(base + "/v1/sql", {
      method: "POST", headers,
      body: JSON.stringify({sql: `SELECT id FROM ${path} AT(STATEMENT => '${saved.second.query}') ORDER BY id`, page_size: 1}),
    });
    const next = response.headers.get("x-shirokuma-next-page");
    assert.ok(next);
    const pageId = async r => Number(tableFromIPC(new Uint8Array(await r.arrayBuffer())).getChildAt(0).get(0));
    assert.equal(await pageId(response), 1);
    const page = await fetch(new URL(next, base), {headers});
    assert.equal(page.status, 200);
    assert.equal(await pageId(page), 2);
    await sql(`ALTER TABLE ${path} SET DATA_RETENTION_TIME_IN_DAYS = 0`);
    assert.equal((await fetch(new URL(next, base), {headers})).status, 404);
    console.log(`OK: ${target} AT and BEFORE after restart, including update, delete, truncate and absent IDs`);
  }
  if (phase === "stop") {
    // Compare public statement IDs with the journal after the cold restart.
    const history = "INSERT_CONTRACT_DB.S.TT_HISTORY";
    await sql(`CREATE TABLE ${history} (id BIGINT)`);
    const write = async (name, text, operation) => {
      await sql(text, operation, name);
      if (operation) assert.equal(receipts[name].operation, operation);
    };
    await write("first", `INSERT INTO ${history} VALUES (1)`);
    const second = `INSERT INTO ${history} SELECT id + 1 FROM ${history}`;
    await write("second", second, operationId());
    await write("retry", second, receipts.second.operation);
    await write("update", `UPDATE ${history} SET id = 3 WHERE id = 2`);
    await write("empty", `DELETE FROM ${history} WHERE id = 0`);
    await write("delete", `DELETE FROM ${history} WHERE id = 3`);
    await write("copy", `CREATE TABLE ${history}_COPY AS SELECT * FROM ${history}`);
    await write("skip", `CREATE TABLE IF NOT EXISTS ${history}_COPY AS SELECT * FROM ${history}`);
    await write("truncate", `TRUNCATE TABLE ${history}`);
    assert.deepEqual(await sql(`SELECT id FROM ${history}_COPY`), [[1]]);
    const {query, operation: original} = receipts.first;
    assert.deepEqual(await sql("SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
      `WHERE OPERATION_ID = '${original}'`), [[query]]);
    await post("/v1/dev/users", {name:"COLUMN_WRITER"}, {authorization:`Bearer ${token}`});
    await sql("CREATE ROLE COLUMN_OWNER");
    await sql("GRANT ROLE COLUMN_OWNER TO ROLE ACCOUNTADMIN");
    // A real user column collides with the preferred physical name.
    const path = "INSERT_CONTRACT_DB.S.RID_SCHEMA";
    await sql(`CREATE TABLE ${path} (id BIGINT, SHIROKUMA_ROW_ID BIGINT)`);
    const columns = (await sql(`DESCRIBE TABLE ${path}`)).rows.map(r => r[0]);
    assert.deepEqual(columns, ["ID", "SHIROKUMA_ROW_ID"]);
    const response = await fetch(base + "/v1/sql", {method:"POST",headers:{
      "content-type":"application/json",origin:base, authorization:`Bearer ${token}`},body:JSON.stringify({sql:`SELECT * FROM ${path}`})});
    assert.equal(response.status, 200);
    assert.deepEqual(tableFromIPC(new Uint8Array(await response.arrayBuffer())).schema.fields.map(f=>f.name.toUpperCase()), columns);
    assert.deepEqual(await sql(`INSERT INTO ${path} VALUES (1, 2) LIMIT 0`), [[0]]);
    for (const statement of [
      `SELECT SHIROKUMA_ROW_ID_ FROM ${path}`,
      `INSERT INTO ${path} (SHIROKUMA_ROW_ID_) VALUES ('x')`,
      `INSERT INTO ${path} VALUES (1, 2, 3)`,
      `ALTER TABLE ${path} DROP COLUMN SHIROKUMA_ROW_ID_`,
      // This would succeed on an ordinary table. It verifies creation of the collision-suffixed field.
      `ALTER TABLE ${path} ADD COLUMN SHIROKUMA_ROW_ID_ VARCHAR`,
    ]) await assert.rejects(sql(statement), /HTTP 4/);
    // The new user column follows the hidden physical field.
    await sql(`ALTER TABLE ${path} ADD COLUMN extra BIGINT`);
    assert.deepEqual(await sql(`INSERT INTO ${path} VALUES (11, 22, 33)`), [[1]]);
    assert.deepEqual(await sql(`SELECT * FROM ${path}`), [[11,22,33]]);
    console.log(`OK: ${target} logical schema, name collision, positional INSERT and hidden-column rejection`);
  }
  await checkAudit({ phase, target, sql, post, token });
  await checkUpload({ phase, dir, target, operationId, base, token, sql, post });
  if (phase === "stop") {
    assert.ok(receipts.upload);
    writeFileSync(`${dir}/snapshots-${target}.json`, JSON.stringify(receipts));
  }
  if (phase === "stop") await checkProfile({ sql, post, token, target });
  await checkInsertSelect({ phase, dir, target, operationId, sql, probe, post, token });
  await checkDelete({ phase, dir, target, operationId, sql, probe, post });
  await checkKeys({phase, target, operationId, sql});
  await checkColumns({ phase,dir,target,operationId,sql,probe,post });
  await checkUpdate({ phase, dir, target, operationId, sql, probe, post });
  const cases =
    phase === "stop"
      ? points.flatMap((point, i) => ["C_", "RID_"].map(prefix => ({ point, operation: operationId(), table: prefix + point.toUpperCase(), seed: i % 2 })))
      : JSON.parse(readFileSync(file));
  let other;
  if (phase !== "stop") {
    await post("/v1/dev/users", { name: "INSERT_REPLAY_OTHER" }, { authorization: `Bearer ${token}` });
    other = (await post("/v1/sessions", { user: "INSERT_REPLAY_OTHER" })).token;
  }
  const quarantine = async () => (await sql("SHOW LIMITS")).rows.find((row) => row[0] === "quarantined_storage")[2];
  for (const { point, operation, table, seed } of cases) {
    const path = "INSERT_CONTRACT_DB.S." + table;
    const inserts = table.startsWith("RID_") ? [[42],[42]] : [[42]];
    const statement = `INSERT INTO ${path} (id) VALUES ${inserts.map(() => "(42)").join(", ")}${point === "empty" ? " LIMIT 0" : ""}`;
    if (phase === "stop") {
      await sql(`CREATE TABLE ${path} (id BIGINT)`);
      if (seed) await sql(`INSERT INTO ${path} (id) VALUES (7)`);
      if (point === "reply") {
        // Two fresh public requests race. One client discards the response body.
        const discarded = fetch(base + "/v1/sql", { method: "POST", headers: {
          authorization: `Bearer ${token}`, origin: base, "content-type": "application/json",
        }, body: JSON.stringify({ sql: statement, operation_id: operation }) }).then(async response => {
          assert.equal(response.status, 200);
          await response.body.cancel();
        });
        const [observed] = await Promise.all([sql(statement, operation), discarded]);
        assert.deepEqual(observed, [[inserts.length]]);
      } else assert.equal(await probe({ operation, table, stop: ["empty","version"].includes(point) ? "leased" : point }), "STOPPED", point);
      const rows = await sql(`SELECT id FROM ${path} ORDER BY id`);
      assert.deepEqual(rows, [...(seed ? [[7]] : []), ...(["reply","sent"].includes(point) ? inserts : [])], point);
      if (point === "version") await sql(`INSERT INTO ${path} (id) VALUES (99)`);
      continue;
    }
    const before = await quarantine();
    const expected = point === "claimed" || point === "version" ? "FAILED" : "COMMITTED";
    const inserted = expected === "COMMITTED" && point !== "empty";
    if (expected === "COMMITTED") {
      const count = inserted ? inserts.length : 0;
      assert.deepEqual(await Promise.all([sql(statement, operation), sql(statement, operation.toUpperCase())]), [[[count]], [[count]]], point);
    } else {
      const failures = await Promise.allSettled([sql(statement, operation), sql(statement, operation.toUpperCase())]);
      assert.equal(failures[0].status, "rejected");
      assert.equal(failures[1].status, "rejected");
      assert.equal(failures[0].reason.message, failures[1].reason.message);
    }
    if (point === "reply") {
      await assert.rejects(sql(statement + " LIMIT 0", operation), /OPERATION_ID_CONFLICT/);
      await assert.rejects(post("/v1/sql", { sql: statement, operation_id: operation },
        { authorization: `Bearer ${other}` }), /OPERATION_ID_CONFLICT/);
    }
    const operations = (await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
    assert.equal(operations.length, 1);
    assert.equal(operations[0][2], expected);
    assert.deepEqual(
      await sql(`SELECT id FROM ${path} ORDER BY id`),
      [...(seed ? [[7]] : []), ...(inserted ? inserts : []), ...(point === "version" ? [[99]] : [])],
      point,
    );
    const after = await quarantine();
    if (point === "claimed" || point === "sent") assert.ok(after < before, point);
    console.log(
      `OK: ${target} ${table}: ${expected}, inserted rows=${inserted ? inserts.length : 0}, quarantine ${before} -> ${after}`,
    );
  }
  await checkCreateRecovery({phase, dir, target, base, token, sql, probe, operationId});
  await checkAdminCreate({ phase, dir, target, post, probe, operationId });
  await checkCtas({phase,dir,target,post,probe,operationId});
  await checkReplacement({ phase, dir, target, base, post, probe, operationId });
  await checkLikeRecovery({ phase, dir, target, base, post, probe, operationId });
  const truncFile = `${dir}/truncate-${target}.json`;
  const truncations = phase === "stop"
    ? ["admitted", "child", "claimed", "sent", "version", "empty", "reply", "missing"].map(point =>
        ({point, operation: operationId(), table: `RID_TRUNC_${point.toUpperCase()}`}))
    : JSON.parse(readFileSync(truncFile));
  for (const {point, operation, table} of truncations) {
    const path = `INSERT_CONTRACT_DB.S.${table}`;
    const statement = `TRUNCATE TABLE ${point === "missing" ? "IF EXISTS " : ""}${path}`;
    if (phase === "stop") {
      if (point === "missing") {
        const first = await sql(statement, operation);
        assert.deepEqual(first.rows, [[`${table} does not exist, statement succeeded.`]]);
      }
      await sql(`CREATE TABLE ${path} (id BIGINT)`);
      if (point === "missing") {
        await sql(`INSERT INTO ${path} VALUES (2)`);
        continue;
      }
      if (point !== "empty") await sql(`INSERT INTO ${path} VALUES (1)`);
      if (point === "reply") {
        const response = await fetch(base + "/v1/sql", {
          method: "POST", headers: { authorization: `Bearer ${token}`, origin: base, "content-type": "application/json" },
          body: JSON.stringify({sql: statement, operation_id: operation}),
        });
        if (!response.ok) throw new Error(await response.text());
        await response.body.cancel();
        await sql(`INSERT INTO ${path} VALUES (2)`);
      } else {
        const stop = ["empty","version"].includes(point) ? "admitted" : point;
        assert.equal(await probe({operation, table, stop}), "STOPPED");
        if (point === "version") await sql(`INSERT INTO ${path} VALUES (2)`);
      }
    } else {
      const failed = point === "claimed" || point === "version";
      const retry = id => sql(statement, id);
      if (failed) {
        const expected = point === "version" ? /CATALOG_VERSION_CHANGED/ : /COMMIT_CONFLICT/;
        await Promise.all([assert.rejects(retry(operation), expected), assert.rejects(retry(operation), expected)]);
      } else {
        const expected = point === "missing" ? [[`${table} does not exist, statement succeeded.`]] : [["Statement executed successfully."]];
        const results = await Promise.all([retry(operation), retry(operation.toUpperCase())]);
        for (const response of results) assert.deepEqual(point === "missing" ? response.rows : response, expected);
      }
      if (point === "reply") {
        await assert.rejects(sql(statement + " ", operation), /OPERATION_ID_CONFLICT/);
        await assert.rejects(post("/v1/sql", {sql: statement, operation_id: operation},
          {authorization: `Bearer ${other}`}), /OPERATION_ID_CONFLICT/);
      }
      const ledger = (await sql(`SHOW OPERATIONS ID = '${operation}'`)).rows;
      assert.equal(ledger.length, 1);
      assert.deepEqual(ledger[0].slice(1,3), ["TRUNCATE", failed ? "FAILED" : "COMMITTED"]);
      assert.deepEqual(await sql(`SELECT id FROM ${path} ORDER BY id`),
        point === "version" ? [[1],[2]] : failed ? [[1]] : ["reply","missing"].includes(point) ? [[2]] : []);
      console.log(`OK: ${target} public TRUNCATE ${point}: ${ledger[0][2]}`);
    }
  }
  if (phase === "resume") {
    const path = "INSERT_CONTRACT_DB.S.RID_TRUNC_REPLY";
    const checkPin = async () => {
      const r = await fetch(base + "/v1/sql", {method: "POST", headers: {
        authorization: `Bearer ${token}`, origin: base, "content-type": "application/json",
      }, body: JSON.stringify({sql: `SELECT id FROM ${path}`})});
      assert.equal(r.status, 200);
      const pin = r.headers.get("x-shirokuma-pinned");
      assert.ok(pin && pin !== "[]");
      await r.arrayBuffer();
      return pin;
    };
    const before = await checkPin();
    await sql("CREATE ROLE TRUNCATE_READER");
    for (const object of ["WAREHOUSE INSERT_CONTRACT","DATABASE INSERT_CONTRACT_DB","SCHEMA INSERT_CONTRACT_DB.S"])
      await sql(`GRANT USAGE ON ${object} TO ROLE TRUNCATE_READER`);
    await sql(`GRANT SELECT ON TABLE ${path} TO ROLE TRUNCATE_READER`);
    await sql("GRANT ROLE TRUNCATE_READER TO USER INSERT_REPLAY_OTHER");
    const limited = (statement, operation_id) => post("/v1/sql", {sql: statement, operation_id}, {authorization: `Bearer ${other}`});
    await limited("USE ROLE TRUNCATE_READER");
    await limited("USE WAREHOUSE INSERT_CONTRACT");
    await assert.rejects(limited(`TRUNCATE TABLE ${path}`, operationId()), /INSUFFICIENT_PRIVILEGES/);
    await sql("CREATE ROW ACCESS POLICY INSERT_CONTRACT_DB.S.TRUNC_POLICY AS (v BIGINT) RETURNS BOOLEAN -> TRUE");
    await sql(`ALTER TABLE ${path} ADD ROW ACCESS POLICY INSERT_CONTRACT_DB.S.TRUNC_POLICY ON (id)`);
    const policyId = operationId();
    await assert.rejects(sql(`TRUNCATE TABLE ${path}`, policyId), /FEATURE_NOT_SUPPORTED/);
    await assert.rejects(sql(`TRUNCATE TABLE ${path}`, policyId), /FEATURE_NOT_SUPPORTED/);
    assert.deepEqual(await sql(`SELECT id FROM ${path}`), [[2]]);
    assert.equal(await checkPin(), before);
    console.log(`OK: ${target} TRUNCATE privilege and row access policy preserve rows and snapshot`);
  }
  if (phase === "stop") writeFileSync(truncFile, JSON.stringify(truncations));
  if (phase === "stop") writeFileSync(file, JSON.stringify(cases));
  else assert.equal(await quarantine(), 0);
}
