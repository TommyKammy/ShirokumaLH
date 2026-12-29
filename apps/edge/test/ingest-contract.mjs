// LH_TEST=ingest bash scripts/stage-contracts.sh
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { chmodSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";
import { randomBytes } from "node:crypto";
import {
  admin,
  query,
  run,
  home,
  out,
  storage,
  base,
  login,
  target,
} from "./stage-fixture.mjs";

const [port] = process.argv.slice(2);
const origin = "http://localhost:" + port;
const work = process.argv[4];
const bucket = process.env.STAGE_BUCKET;
const secret = process.env.STAGE_SECRET_ACCESS_KEY;
const integrationSecret = process.env.STORAGE_INTEGRATION_SECRET_ACCESS_KEY || secret;
assert.ok(bucket);
assert.ok(integrationSecret);

const operation = () => {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
};
const rows = async (sql, token = admin, op) => (await query(sql, token, op)).rows;
const sqlAs = (token) => (sql, op) => rows(sql, token, op);
const count = async (table, where = "") =>
  Number((await rows(`SELECT COUNT(*) FROM ${table} ${where}`))[0][0]);

async function triggerTaskTick() {
  if (target !== "workers") return;
  const r = await fetch(origin + "/__scheduled?cron=*+*+*+*+*");
  assert.ok(r.ok, "scheduled event for pipe verification");
}

async function waitForTask(fn, label, timeoutMs = 30000) {
  const started = Date.now();
  let lastTrigger = 0;
  for (;;) {
    if (await fn()) return;
    if (Date.now() - started > timeoutMs) throw Error("timed out waiting for " + label);
    if (target === "workers" && Date.now() - lastTrigger > 1500) {
      await triggerTaskTick();
      lastTrigger = Date.now();
    }
    await sleep(300);
  }
}

async function waitForAudit(fn, label, timeoutMs = 30000) {
  const started = Date.now();
  for (;;) {
    if (await fn()) return;
    if (Date.now() - started > timeoutMs) throw Error("timed out waiting for " + label);
    await sleep(400);
  }
}

const localDir = home + "/ingest";
const localOut = out + "/ingest";
mkdirSync(localDir, { recursive: true });
mkdirSync(localOut, { recursive: true });

function userCliHome(token, name) {
  const dir = home + "-" + name;
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  chmodSync(dir, 0o700);
  return import(work + "/state.mjs").then(({ State }) => {
    const state = new State(origin, dir);
    state.save(token, Date.now() + 3600000);
    state.close();
    return dir;
  });
}
function cliRows(homeDir, sql) {
  const output = execFileSync(
    process.execPath,
    ["../cli/dist/cli.mjs", "--format", "json", "-e", sql],
    {
      env: { ...process.env, SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: homeDir, NODE_NO_WARNINGS: "1" },
      encoding: "utf8",
      stdio: "pipe",
    },
  );
  return JSON.parse(output).rows;
}
const putObject = async (key, data) => {
  const url = base + "/" + key.split("/").map(encodeURIComponent).join("/");
  const r = await storage.fetch(url, { method: "PUT", body: data });
  assert.ok(r.ok, "put " + key);
  await r.arrayBuffer();
};
async function cleanupBucket() {
  let token = "";
  for (let page = 0; page < 20; page++) {
    const url = base + "?list-type=2" + (token ? "&continuation-token=" + encodeURIComponent(token) : "");
    const r = await storage.fetch(url);
    if (!r.ok) break;
    const xml = await r.text();
    const keys = [...xml.matchAll(/<Key>([^<]*)<\/Key>/g)].map((m) => m[1]);
    for (const key of keys) {
      const decoded = key.replaceAll("&amp;", "&").replaceAll("&lt;", "<").replaceAll("&gt;", ">");
      const del = await storage.fetch(
        base + "/" + decoded.split("/").map(encodeURIComponent).join("/"),
        { method: "DELETE" },
      );
      assert.ok(del.ok || del.status === 404);
    }
    const next = xml.match(/<NextContinuationToken>([^<]*)<\/NextContinuationToken>/)?.[1];
    if (!next) break;
    token = next;
  }
  await storage.fetch(base, { method: "DELETE" }).catch(() => undefined);
}

assert.ok((await storage.fetch(base, { method: "PUT" })).ok);
try {
  await run(
    "USE ROLE ACCOUNTADMIN",
    "USE SECONDARY ROLES NONE",
    "CREATE WAREHOUSE INGEST_WH",
    "USE WAREHOUSE INGEST_WH",
    "CREATE DATABASE INGEST_DB",
    "CREATE SCHEMA INGEST_DB.S",
    "USE SCHEMA INGEST_DB.S",
    "CREATE FILE FORMAT ING_CSV TYPE=CSV",
  );
  const adminHome = home;

  // ---- implicit user and table stages ----
  await run(
    "CREATE ROLE ING_ROLE",
    "GRANT USAGE ON WAREHOUSE INGEST_WH TO ROLE ING_ROLE",
    "GRANT USAGE ON DATABASE INGEST_DB TO ROLE ING_ROLE",
    "GRANT USAGE ON SCHEMA INGEST_DB.S TO ROLE ING_ROLE",
    "GRANT CREATE TABLE ON SCHEMA INGEST_DB.S TO ROLE ING_ROLE",
    "CREATE USER ALICE EXTERNAL_ID=(ISSUER='https://ingest.test' SUBJECT='alice') DEFAULT_ROLE=ING_ROLE DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE ING_ROLE TO USER ALICE",
  );
  const aliceToken = await login("ALICE");
  const alice = sqlAs(aliceToken);
  await alice("USE WAREHOUSE INGEST_WH");
  await alice("USE SCHEMA INGEST_DB.S");

  // @~ belongs to the authenticated user, using equal relative names.
  // PUT stores the local basename, so give both files the same basename in separate directories.
  mkdirSync(home + "/a", { recursive: true });
  mkdirSync(home + "/b", { recursive: true });
  writeFileSync(home + "/a/same.csv", "admin-data\n");
  writeFileSync(home + "/b/same.csv", "alice-data\n");
  cliRows(adminHome, "PUT file://" + home + "/a/same.csv @~/in AUTO_COMPRESS=FALSE");
  const aliceHome = await userCliHome(aliceToken, "alice");
  cliRows(aliceHome, "PUT file://" + home + "/b/same.csv @~/in AUTO_COMPRESS=FALSE");
  assert.deepEqual(await rows("SELECT $1 AS v FROM @~/in"), [["admin-data"]]);
  assert.deepEqual(await alice("SELECT $1 AS v FROM @~/in"), [["alice-data"]]);
  assert.deepEqual((await rows("LIST @~/in")).map((r) => r[0]), ["in/same.csv"]);
  assert.deepEqual((await alice("LIST @~/in")).map((r) => r[0]), ["in/same.csv"]);
  assert.equal(cliRows(adminHome, "GET @~/in/same.csv file://" + localOut + "/")[0][2], "DOWNLOADED");
  assert.equal(readFileSync(localOut + "/same.csv", "utf8"), "admin-data\n");
  assert.deepEqual(await alice("REMOVE @~/in/same.csv"), [["in/same.csv", "REMOVED"]]);
  assert.equal((await rows("LIST @~/in")).length, 1, "alice REMOVE does not touch admin user stage");
  assert.equal((await alice("LIST @~/in")).length, 0);
  assert.deepEqual(await rows("SELECT $1 AS v FROM @~/in"), [["admin-data"]]);

  // @%t belongs to the table owner (ING_ROLE), not to ACCOUNTADMIN.
  await alice("CREATE TABLE AT (ID BIGINT)");
  await assert.rejects(rows("LIST @%AT"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(rows("SELECT $1 FROM @%AT/in"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(rows("REMOVE @%AT/in"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  mkdirSync(home + "/t", { recursive: true });
  writeFileSync(home + "/t/table.csv", "table-data\n");
  cliRows(aliceHome, "PUT file://" + home + "/t/table.csv @%AT/in AUTO_COMPRESS=FALSE");
  assert.deepEqual((await alice("LIST @%AT")).map((r) => r[0]), ["in/table.csv"]);
  assert.deepEqual(await alice("SELECT $1 AS v FROM @%AT/in"), [["table-data"]]);
  assert.throws(() => cliRows(adminHome, "GET @%AT/in/table.csv file://" + localOut + "/"));
  assert.deepEqual(await alice("REMOVE @%AT/in"), [["in/table.csv", "REMOVED"]]);
  assert.equal((await alice("LIST @%AT")).length, 0);

  // Rename keeps the table stage; same-name recreation uses a different immutable area.
  writeFileSync(home + "/t/rename.csv", "renamed\n");
  cliRows(aliceHome, "PUT file://" + home + "/t/rename.csv @%AT/in AUTO_COMPRESS=FALSE");
  await alice("ALTER TABLE AT RENAME TO AT2");
  assert.deepEqual((await alice("LIST @%AT2")).map((r) => r[0]), ["in/rename.csv"]);
  await alice("DROP TABLE AT2");
  await alice("CREATE TABLE AT (ID BIGINT)");
  assert.equal((await alice("LIST @%AT")).length, 0, "recreated table has a fresh stage root");

  // Parent USAGE is required for a table stage even for its owner.
  await run("REVOKE USAGE ON SCHEMA INGEST_DB.S FROM ROLE ING_ROLE");
  await assert.rejects(alice("LIST @%AT"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await run("GRANT USAGE ON SCHEMA INGEST_DB.S TO ROLE ING_ROLE");
  assert.equal((await alice("LIST @%AT")).length, 0);
  // Exports to implicit table stages use the same immutable table area.
  await alice("CREATE TABLE AT_SRC (ID BIGINT, TXT VARCHAR)");
  await alice("INSERT INTO AT_SRC VALUES (7, 'table-stage')");
  const tableStageExport = await alice("COPY INTO @%AT/out FROM AT_SRC");
  assert.equal(tableStageExport[0][1], "UNLOADED");
  assert.deepEqual(await alice("SELECT $1 AS id, $2 AS txt FROM @%AT/out"), [["7", "table-stage"]]);
  console.log("OK", target, "implicit user/table stages, isolation, rename/recreate and parent usage");

  // ---- storage integration ----
  const allowed = `s3://${bucket}/ingest-allowed/`;
  await run(
    `CREATE STORAGE INTEGRATION S3_INT TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('${allowed}')`,
  );
  const shownInt = await query("SHOW INTEGRATIONS");
  assert.ok(shownInt.rows.some((r) => r[1] === "S3_INT"));
  const descInt = await query("DESCRIBE STORAGE INTEGRATION S3_INT");
  assert.ok(descInt.rows.some((r) => r[0] === "ENABLED" && r[1] === "true"));
  assert.ok(descInt.rows.some((r) => r[0] === "STORAGE_ALLOWED_LOCATIONS" && r[1].includes(allowed)));
  await run(
    "CREATE ROLE INT_ROLE",
    "GRANT USAGE ON WAREHOUSE INGEST_WH TO ROLE INT_ROLE",
    "GRANT USAGE ON DATABASE INGEST_DB TO ROLE INT_ROLE",
    "GRANT USAGE ON SCHEMA INGEST_DB.S TO ROLE INT_ROLE",
    "GRANT CREATE STAGE ON SCHEMA INGEST_DB.S TO ROLE INT_ROLE",
    "CREATE USER INT_U EXTERNAL_ID=(ISSUER='https://ingest.test' SUBJECT='int') DEFAULT_ROLE=INT_ROLE DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE INT_ROLE TO USER INT_U",
    "CREATE TABLE INT_T (A VARCHAR, B VARCHAR)",
    "GRANT SELECT, INSERT ON TABLE INT_T TO ROLE INT_ROLE",
  );
  const intToken = await login("INT_U");
  const intUser = sqlAs(intToken);
  await intUser("USE WAREHOUSE INGEST_WH");
  await intUser("USE SCHEMA INGEST_DB.S");
  await assert.rejects(
    intUser(`CREATE STAGE INT_ST URL='${allowed}data' STORAGE_INTEGRATION=S3_INT`),
    /INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/,
  );
  await run("GRANT USAGE ON INTEGRATION S3_INT TO ROLE INT_ROLE");
  await intUser(`CREATE STAGE INT_ST URL='${allowed}data' STORAGE_INTEGRATION=S3_INT`);
  await assert.rejects(
    intUser(`CREATE STAGE BAD_URL URL='s3://${bucket}/ingest-allowedness/data' STORAGE_INTEGRATION=S3_INT`),
    /INVALID_PARAMETER_VALUE|INSUFFICIENT_PRIVILEGES/,
  );
  await assert.rejects(
    intUser(`CREATE STAGE BAD_PARENT URL='s3://${bucket}/ingest-allowed/../x' STORAGE_INTEGRATION=S3_INT`),
    /SYNTAX_ERROR|INVALID_PARAMETER_VALUE|INSUFFICIENT_PRIVILEGES/,
  );
  await putObject("ingest-allowed/data/in.csv", "int,ok\n");
  assert.deepEqual((await intUser("LIST @INT_ST")).map((r) => r[0]), ["in.csv"]);
  assert.deepEqual(await intUser("SELECT $1 AS a, $2 AS b FROM @INT_ST"), [["int", "ok"]]);
  assert.equal((await intUser("COPY INTO INT_T FROM @INT_ST"))[0][1], "LOADED");
  assert.deepEqual(await rows("SELECT A, B FROM INT_T"), [["int", "ok"]]);

  await run("ALTER STORAGE INTEGRATION S3_INT SET ENABLED=FALSE");
  await assert.rejects(intUser("LIST @INT_ST"), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(intUser("SELECT $1 FROM @INT_ST"), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(intUser("COPY INTO INT_T FROM @INT_ST"), /INSUFFICIENT_PRIVILEGES/);
  await run("ALTER STORAGE INTEGRATION S3_INT SET ENABLED=TRUE");
  assert.deepEqual((await intUser("LIST @INT_ST")).map((r) => r[0]), ["in.csv"]);

  // Runtime integration changes are checked by path-element boundary.
  await run(
    `ALTER STORAGE INTEGRATION S3_INT SET STORAGE_ALLOWED_LOCATIONS=('s3://${bucket}/ingest-allowed/other/')`,
  );
  await assert.rejects(intUser("LIST @INT_ST"), /INSUFFICIENT_PRIVILEGES/);
  await run(
    `ALTER STORAGE INTEGRATION S3_INT SET STORAGE_ALLOWED_LOCATIONS=('${allowed}')`,
  );
  assert.deepEqual((await intUser("LIST @INT_ST")).map((r) => r[0]), ["in.csv"]);
  await assert.rejects(
    run("DROP STORAGE INTEGRATION S3_INT"),
    /OBJECT_HAS_DEPENDENTS/,
  );
  await assert.rejects(
    run(`CREATE OR REPLACE STORAGE INTEGRATION S3_INT TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('${allowed}')`),
    /OBJECT_HAS_DEPENDENTS/,
  );
  // External stage writes are out of scope.
  await assert.rejects(
    intUser("COPY INTO @INT_ST/out FROM INT_T"),
    /FEATURE_NOT_SUPPORTED/,
  );
  const exposed = JSON.stringify([
    await query("SHOW INTEGRATIONS"),
    await query("DESC STORAGE INTEGRATION S3_INT"),
    await intUser("SHOW STAGES"),
    await intUser("DESC STAGE INT_ST"),
    await query("SHOW OPERATIONS"),
  ]);
  assert.ok(!exposed.includes(integrationSecret) && !exposed.includes("AWS_SECRET_KEY") && !exposed.includes("X-Amz-"));
  await intUser("DROP STAGE INT_ST");
  await assert.rejects(
    run(`CREATE STORAGE INTEGRATION S3_INT TYPE=EXTERNAL_STAGE STORAGE_PROVIDER='S3' ENABLED=TRUE STORAGE_ALLOWED_LOCATIONS=('${allowed}')`),
    /OBJECT_ALREADY_EXISTS/,
  );
  await run("DROP STORAGE INTEGRATION S3_INT");
  console.log("OK", target, "storage integration permissions, prefix boundaries, disable, dependents and no secret leaks");

  // ---- export + direct stage SELECT ----
  await run(
    "CREATE TABLE EXPORT_SRC (ID BIGINT, TXT VARCHAR, N BIGINT)",
    "CREATE STAGE ST",
  );
  await query(
    `INSERT INTO EXPORT_SRC VALUES
      (1, 'plain', 9007199254740993),
      (2, '', -9223372036854775808),
      (3, NULL, 42),
      (4, 'comma,"quote"\nline', 0),
      (5, '日本語 テスト', 123)`,
  );
  const exportOp = operation();
  const exportSql = "COPY INTO @ST/out FROM EXPORT_SRC";
  const exported = await query(exportSql, admin, exportOp);
  const [file, status, unloaded, inputBytes, outputBytes] = exported.rows[0];
  assert.equal(status, "UNLOADED");
  assert.equal(Number(unloaded), 5);
  assert.ok(Number(inputBytes) > 0 && Number(outputBytes) > 0);
  assert.match(file, /^out\/data_[0-9a-f]{32}\.csv$/);
  const replay = await query(exportSql, admin, exportOp);
  assert.deepEqual(replay.rows, exported.rows, "same operation returns the recorded result");
  assert.equal((await rows("LIST @ST/out")).length, 1, "replay does not create another file");

  // The operation identity binds the name-resolution context and session settings.
  // The same COPY INTO @ST/r06_scope/ FROM W in a sibling schema with same-named W and
  // ST must conflict without creating files; same-context replay still succeeds.
  await run("USE SCHEMA INGEST_DB.S");
  await run("CREATE TABLE W (ID BIGINT)", "INSERT INTO W VALUES (1), (2)");
  const scopeOp = operation();
  const scopeSql = "COPY INTO @ST/r06_scope/ FROM W";
  const scopeFirst = await query(scopeSql, admin, scopeOp);
  assert.equal(scopeFirst.rows[0][1], "UNLOADED");
  assert.equal(Number(scopeFirst.rows[0][2]), 2);
  const scopeFiles = (await rows("LIST @ST/r06_scope/")).map((r) => r[0]);
  await run(
    "CREATE SCHEMA INGEST_DB.R06_SCOPE",
    "USE SCHEMA INGEST_DB.R06_SCOPE",
    "CREATE TABLE W (ID BIGINT)",
    "CREATE STAGE ST",
  );
  await assert.rejects(query(scopeSql, admin, scopeOp), /OPERATION_ID_CONFLICT/);
  assert.equal((await rows("LIST @ST/r06_scope/")).length, 0, "conflicting COPY INTO @stage creates no files");
  await run("USE SCHEMA INGEST_DB.S");
  const scopeReplay = await query(scopeSql, admin, scopeOp);
  assert.deepEqual(scopeReplay.rows, scopeFirst.rows, "same-context export replay returns the recorded result");
  assert.deepEqual(
    (await rows("LIST @ST/r06_scope/")).map((r) => r[0]),
    scopeFiles,
    "export replay does not create another file",
  );
  await run(
    "DROP TABLE W",
    "USE SCHEMA INGEST_DB.R06_SCOPE",
    "DROP STAGE ST",
    "DROP TABLE W",
    "USE SCHEMA INGEST_DB.S",
    "DROP SCHEMA INGEST_DB.R06_SCOPE",
  );
  // Export source columns are recorded under the same query ID, without leaking them to QUERY_HISTORY.
  let exportAccess;
  await waitForAudit(async () => {
    const h = await rows(
      `SELECT DIRECT_OBJECTS_ACCESSED, BASE_OBJECTS_ACCESSED FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '${exported.queryId}'`,
    );
    if (h.length === 0) return false;
    exportAccess = h[0];
    return true;
  }, "export ACCESS_HISTORY");
  const exportAccessText = exportAccess.join("\n");
  assert.ok(exportAccessText.includes("INGEST_DB.S.EXPORT_SRC"), "export source table recorded");
  for (const column of ["ID", "TXT", "N"]) {
    assert.ok(exportAccessText.includes(`"columnName":"${column}"`), "export source column " + column);
  }
  const exportQueryHistory = await rows(
    `SELECT PROFILE, QUERY_PLAN FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_ID = '${exported.queryId}'`,
  );
  assert.equal(exportQueryHistory.length, 1);
  const historyText = JSON.stringify(exportQueryHistory);
  assert.ok(!historyText.includes("EXPORT_SRC") && !historyText.includes("\"access\""), "QUERY_HISTORY hides internal access data");
  await run(
    "CREATE TABLE EXPORT_DST (ID BIGINT, TXT VARCHAR, N BIGINT)",
  );
  const loaded = await query(`COPY INTO EXPORT_DST FROM @ST FILES=('${file}')`);
  assert.equal(loaded.rows.length, 1);
  assert.equal(loaded.rows[0][1], "LOADED");
  const expected = [
    ["1", "plain", "9007199254740993"],
    ["2", "", "-9223372036854775808"],
    ["3", null, "42"],
    ["4", 'comma,"quote"\nline', "0"],
    ["5", "日本語 テスト", "123"],
  ];
  assert.deepEqual(await rows("SELECT ID, TXT, N FROM EXPORT_DST ORDER BY ID"), expected);
  const direct = await rows("SELECT $1 AS id, $2 AS txt, $3 AS n FROM @ST/out");
  assert.equal(direct.length, 5);
  for (const [id, txt, n] of expected) {
    const found = direct.find((r) => r[0] === id);
    assert.ok(found, "direct stage row " + id);
    assert.deepEqual(found, [id, txt, n]);
  }
  assert.deepEqual(await rows("SELECT COUNT(*) FROM @ST/out"), [["5"]]);
  assert.deepEqual(await rows("SELECT COUNT(*) FROM @ST/out WHERE $1 = '1'"), [["1"]]);
  assert.deepEqual(await rows("SELECT $2 AS label FROM @ST/out WHERE $1 = '5'"), [["日本語 テスト"]]);
  const userStageExport = await query(
    "COPY INTO @~/out FROM (SELECT ID, TXT FROM EXPORT_SRC WHERE ID = 1)",
  );
  assert.equal(userStageExport.rows[0][1], "UNLOADED");
  assert.deepEqual(await rows("SELECT $1 AS id, $2 AS txt FROM @~/out"), [["1", "plain"]]);

  // Stage paths preserve dots and case; a complete file path selects only that file.
  mkdirSync(home + "/paths/upper", { recursive: true });
  mkdirSync(home + "/paths/lower", { recursive: true });
  const upperPath = home + "/paths/upper/Events.CSV";
  const lowerDir = home + "/paths/lower";
  writeFileSync(upperPath, "upper\n");
  cliRows(adminHome, "PUT file://" + upperPath + " @ST/landing AUTO_COMPRESS=FALSE");
  const pathFiles = {
    "events.csv": "lower\n",
    "events.csv.bak": "backup\n",
    "event-file.csv": "hyphen\n",
  };
  for (const [name, content] of Object.entries(pathFiles)) {
    writeFileSync(lowerDir + "/" + name, content);
    cliRows(adminHome, "PUT file://" + lowerDir + "/" + name + " @ST/landing AUTO_COMPRESS=FALSE");
  }
  assert.deepEqual(
    (await rows("LIST @ST/landing")).map((r) => r[0]).sort(),
    ["landing/Events.CSV", "landing/event-file.csv", "landing/events.csv", "landing/events.csv.bak"],
  );
  assert.deepEqual(await rows("SELECT $1 FROM @ST/landing/Events.CSV"), [["upper"]]);
  assert.deepEqual(await rows("SELECT $1 FROM @ST/landing/events.csv"), [["lower"]]);
  assert.deepEqual(await rows("SELECT COUNT(*) FROM @ST/landing/events.csv"), [["1"]]);
  assert.deepEqual(
    await rows("SELECT $1 AS v FROM @INGEST_DB.S.ST/landing/events.csv AS e"),
    [["lower"]],
  );
  assert.deepEqual(
    await rows("SELECT $1 FROM @ST/landing/event-file.csv (FILE_FORMAT => 'ING_CSV')"),
    [["hyphen"]],
  );
  cliRows(adminHome, "PUT file://" + upperPath + " @~/landing AUTO_COMPRESS=FALSE");
  assert.deepEqual(await rows("SELECT $1 FROM @~/landing/Events.CSV"), [["upper"]]);
  cliRows(adminHome, "PUT file://" + lowerDir + "/events.csv @%EXPORT_SRC/landing AUTO_COMPRESS=FALSE");
  assert.deepEqual(await rows("SELECT $1 FROM @%EXPORT_SRC/landing/events.csv"), [["lower"]]);

  // Query source and format options (delimiter, quote, NULL_IF).
  await run(
    "CREATE FILE FORMAT EXPORT_FMT TYPE=CSV FIELD_DELIMITER='|' FIELD_OPTIONALLY_ENCLOSED_BY='\"' NULL_IF=('NIL')",
  );
  const customOp = operation();
  const custom = await query(
    "COPY INTO @ST/custom FROM (SELECT ID, TXT, N FROM EXPORT_SRC WHERE ID <= 3) FILE_FORMAT=EXPORT_FMT",
    admin,
    customOp,
  );
  assert.equal(Number(custom.rows[0][2]), 3);
  const customDirect = await rows("SELECT $1 AS id, $2 AS txt, $3 AS n FROM @ST/custom (FILE_FORMAT => 'EXPORT_FMT')");
  assert.equal(customDirect.length, 3);
  assert.deepEqual(customDirect.find((r) => r[0] === "1"), ["1", "plain", "9007199254740993"]);
  assert.deepEqual(customDirect.find((r) => r[0] === "2"), ["2", "", "-9223372036854775808"]);
  assert.deepEqual(customDirect.find((r) => r[0] === "3"), ["3", null, "42"]);
  await assert.rejects(
    query("COPY INTO @ST/bad FROM EXPORT_SRC FILE_FORMAT=(TYPE=PARQUET)"),
    /FEATURE_NOT_SUPPORTED/,
  );
  await assert.rejects(
    query("COPY INTO @ST/bad FROM EXPORT_SRC FILE_FORMAT=(TYPE=CSV SKIP_HEADER=1)"),
    /FEATURE_NOT_SUPPORTED/,
  );

  // Row access and masking policies apply before writing the file.
  await run(
    "CREATE TABLE EXPORT_POL (ID BIGINT, TXT VARCHAR)",
    "INSERT INTO EXPORT_POL VALUES (1, 'one'), (2, 'two'), (3, 'three')",
    "CREATE MASKING POLICY MASK_TXT AS (v VARCHAR) RETURNS VARCHAR -> 'masked'",
    "CREATE ROW ACCESS POLICY RAP_ID AS (v BIGINT) RETURNS BOOLEAN -> v >= 2",
    "ALTER TABLE EXPORT_POL MODIFY COLUMN TXT SET MASKING POLICY MASK_TXT",
    "ALTER TABLE EXPORT_POL ADD ROW ACCESS POLICY RAP_ID ON (ID)",
  );
  const policyExport = await query("COPY INTO @ST/policy FROM EXPORT_POL");
  assert.equal(Number(policyExport.rows[0][2]), 2);
  const policyRows = (await rows("SELECT $1 AS id, $2 AS txt FROM @ST/policy")).sort((a, b) => a[0].localeCompare(b[0]));
  assert.deepEqual(policyRows, [["2", "masked"], ["3", "masked"]]);

  // Typed CSV export must round-trip exactly, or reject before creating a file.
  await run(
    "CREATE TABLE ROUND_SRC (A DECIMAL(18,4), B DECIMAL(18,4), C BIGINT, D DATE, E TIMESTAMP_NTZ)",
    "INSERT INTO ROUND_SRC VALUES " +
      "(123.4567, -0.0012, -9007199254740993, TO_DATE('1969-12-31'), TO_TIMESTAMP_NTZ('1969-12-31 23:59:59.123456')), " +
      "(0.0000, 999.9999, 9007199254740993, TO_DATE('2024-02-29'), TO_TIMESTAMP_NTZ('2024-02-29 12:34:56.000001'))",
    "CREATE TABLE ROUND_DST (A DECIMAL(18,4), B DECIMAL(18,4), C BIGINT, D DATE, E TIMESTAMP_NTZ)",
  );
  const roundExport = await query("COPY INTO @ST/round FROM ROUND_SRC");
  const roundFile = roundExport.rows[0][0];
  assert.equal(Number(roundExport.rows[0][2]), 2);
  assert.equal((await query(`COPY INTO ROUND_DST FROM @ST FILES=('${roundFile}')`)).rows[0][1], "LOADED");
  const roundRows = await rows(
    "SELECT CAST(A AS VARCHAR) AS A, CAST(B AS VARCHAR) AS B, CAST(C AS VARCHAR) AS C FROM ROUND_DST",
  );
  roundRows.sort((a, b) => (BigInt(a[2]) < BigInt(b[2]) ? -1 : 1));
  assert.deepEqual(roundRows, [
    ["123.4567", "-0.0012", "-9007199254740993"],
    ["0.0000", "999.9999", "9007199254740993"],
  ]);
  assert.deepEqual(
    await rows("SELECT COUNT(*) FROM ROUND_DST WHERE D = TO_DATE('1969-12-31') AND E = TO_TIMESTAMP_NTZ('1969-12-31 23:59:59.123456')"),
    [["1"]],
  );
  assert.deepEqual(
    await rows("SELECT COUNT(*) FROM ROUND_DST WHERE D = TO_DATE('2024-02-29') AND E = TO_TIMESTAMP_NTZ('2024-02-29 12:34:56.000001')"),
    [["1"]],
  );
  await run(
    "CREATE TABLE ROUND_TZ_SRC (F TIME, G TIMESTAMP_TZ, H TIMESTAMP_LTZ)",
    "INSERT INTO ROUND_TZ_SRC VALUES " +
      "(CAST('23:59:58.123456' AS TIME), TO_TIMESTAMP_TZ('1969-12-31T23:59:59.123456Z'), TO_TIMESTAMP_LTZ('1969-12-31 23:59:59.123456')), " +
      "(CAST('00:30:00' AS TIME), TO_TIMESTAMP_TZ('2024-01-01T00:30:00.123456+05:30'), TO_TIMESTAMP_LTZ('2024-01-01 00:30:00'))",
    "CREATE TABLE ROUND_TZ_DST (F TIME, G TIMESTAMP_TZ, H TIMESTAMP_LTZ)",
  );
  const tzExport = await query("COPY INTO @ST/tz FROM ROUND_TZ_SRC");
  const tzFile = tzExport.rows[0][0];
  assert.equal((await query(`COPY INTO ROUND_TZ_DST FROM @ST FILES=('${tzFile}')`)).rows[0][1], "LOADED");
  assert.deepEqual(
    await rows(
      "SELECT COUNT(*) FROM ROUND_TZ_SRC s JOIN ROUND_TZ_DST d ON s.F = d.F AND s.G = d.G AND s.H = d.H",
    ),
    [["2"]],
  );
  assert.deepEqual(
    await rows("SELECT TO_CHAR(G, 'YYYY-MM-DD HH24:MI:SS.FF6 TZHTZM') FROM ROUND_TZ_DST ORDER BY G DESC LIMIT 1"),
    [["2024-01-01 00:30:00.123456 +0530"]],
  );
  await run(
    "CREATE TABLE ROUND_BIN_SRC (I BINARY)",
    "INSERT INTO ROUND_BIN_SRC VALUES (TO_BINARY('4142'))",
  );
  await assert.rejects(query("COPY INTO @ST/bin_reject FROM ROUND_BIN_SRC"), /FEATURE_NOT_SUPPORTED/);
  assert.equal((await rows("LIST @ST/bin_reject")).length, 0, "rejected binary export creates no file");
  const binExport = await query("COPY INTO @ST/bin_text FROM (SELECT TO_CHAR(I) AS I FROM ROUND_BIN_SRC)");
  assert.equal(binExport.rows[0][1], "UNLOADED");
  assert.deepEqual(await rows("SELECT $1 AS i FROM @ST/bin_text"), [["4142"]]);

  // Every NULL_IF candidate is quoted when it is a real string value.
  await run(
    "CREATE FILE FORMAT FF_NULL TYPE=CSV NULL_IF=('xx','A')",
    "CREATE TABLE NULL_SRC (ID BIGINT, V VARCHAR)",
    "INSERT INTO NULL_SRC VALUES (1, 'A'), (2, 'xx'), (3, NULL), (4, '')",
    "CREATE TABLE NULL_DST (ID BIGINT, V VARCHAR)",
  );
  const nullExport = await query("COPY INTO @ST/nulls FROM NULL_SRC FILE_FORMAT=FF_NULL");
  const nullFile = nullExport.rows[0][0];
  assert.equal((await query(`COPY INTO NULL_DST FROM @ST FILES=('${nullFile}') FILE_FORMAT=FF_NULL`)).rows[0][1], "LOADED");
  assert.deepEqual(await rows("SELECT ID, V FROM NULL_DST ORDER BY ID"), [
    ["1", "A"],
    ["2", "xx"],
    ["3", null],
    ["4", ""],
  ]);
  await assert.rejects(
    query("COPY INTO @ST/bad_csv FROM NULL_SRC FILE_FORMAT=(TYPE=CSV FIELD_DELIMITER='|' FIELD_OPTIONALLY_ENCLOSED_BY='|')"),
    /FEATURE_NOT_SUPPORTED/,
  );
  assert.equal((await rows("LIST @ST/bad_csv")).length, 0, "ambiguous CSV format creates no file");
  await assert.rejects(
    query("COPY INTO @ST/bad_null FROM NULL_SRC FILE_FORMAT=(TYPE=CSV NULL_IF=('a,b'))"),
    /FEATURE_NOT_SUPPORTED/,
  );
  assert.equal((await rows("LIST @ST/bad_null")).length, 0, "ambiguous NULL_IF creates no file");

  // Direct stage SELECT limits are checked before materializing large inputs.
  mkdirSync(home + "/limits", { recursive: true });
  const limitFiles = {
    "wide.csv": "1" + ",1".repeat(1024) + "\n",
    "rows.csv": "1\n".repeat(200001),
    "cells.csv": ("1" + ",1".repeat(1023) + "\n").repeat(978),
    "bytes.csv": "a".repeat(16 * 1024 * 1024 + 1),
  };
  for (const [name, content] of Object.entries(limitFiles)) {
    writeFileSync(home + "/limits/" + name, content);
    const dir = name.split(".")[0];
    cliRows(adminHome, "PUT file://" + home + "/limits/" + name + " @ST/limits/" + dir + " AUTO_COMPRESS=FALSE");
  }
  await assert.rejects(rows("SELECT $1 FROM @ST/limits/wide"), /RESOURCE_LIMIT_EXCEEDED/);
  await assert.rejects(rows("SELECT $1 FROM @ST/limits/rows"), /RESOURCE_LIMIT_EXCEEDED/);
  await assert.rejects(rows("SELECT $1 FROM @ST/limits/cells"), /RESOURCE_LIMIT_EXCEEDED/);
  await assert.rejects(rows("SELECT $1 FROM @ST/limits/bytes"), /RESOURCE_LIMIT_EXCEEDED/);
  // Padded Arrow cells count rows × columns across files and requested columns.
  mkdirSync(home + "/limits/padded", { recursive: true });
  writeFileSync(home + "/limits/padded/wide.csv", "1" + ",1".repeat(10) + "\n");
  writeFileSync(home + "/limits/padded/long.csv", "1\n".repeat(95000));
  for (const name of ["wide.csv", "long.csv"]) {
    cliRows(adminHome, "PUT file://" + home + "/limits/padded/" + name + " @ST/limits/padded AUTO_COMPRESS=FALSE");
  }
  await assert.rejects(rows("SELECT COUNT(*) FROM @ST/limits/padded"), /RESOURCE_LIMIT_EXCEEDED/);
  await assert.rejects(
    rows("SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11 FROM @ST/limits/padded/long.csv"),
    /RESOURCE_LIMIT_EXCEEDED/,
  );
  assert.deepEqual(await rows("SELECT $1 FROM @ST/limits/padded/wide.csv"), [["1"]]);
  console.log("OK", target, "typed CSV round-trip, NULL_IF safety, binary rejection and direct stage limits");

  // Stage permissions, revocation and idempotent replay.
  await run(
    "CREATE ROLE EXP_ROLE",
    "GRANT USAGE ON WAREHOUSE INGEST_WH TO ROLE EXP_ROLE",
    "GRANT USAGE ON DATABASE INGEST_DB TO ROLE EXP_ROLE",
    "GRANT USAGE ON SCHEMA INGEST_DB.S TO ROLE EXP_ROLE",
    "GRANT SELECT ON TABLE EXPORT_SRC TO ROLE EXP_ROLE",
    "CREATE USER EXP_U EXTERNAL_ID=(ISSUER='https://ingest.test' SUBJECT='exp') DEFAULT_ROLE=EXP_ROLE DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE EXP_ROLE TO USER EXP_U",
  );
  const expToken = await login("EXP_U");
  const exp = sqlAs(expToken);
  await exp("USE WAREHOUSE INGEST_WH");
  await exp("USE SCHEMA INGEST_DB.S");
  await assert.rejects(exp("COPY INTO @ST/user FROM EXPORT_SRC"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(exp("SELECT $1 FROM @ST/out"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await run("GRANT READ, WRITE ON STAGE ST TO ROLE EXP_ROLE");
  assert.equal((await exp("SELECT $1 FROM @ST/out")).length, 5);
  const userOp = operation();
  const userExport = await exp("COPY INTO @ST/user FROM EXPORT_SRC", userOp);
  assert.equal(userExport.length, 1);
  assert.equal(userExport[0][1], "UNLOADED");
  await run("REVOKE WRITE ON STAGE ST FROM ROLE EXP_ROLE");
  await assert.rejects(exp("COPY INTO @ST/user FROM EXPORT_SRC", userOp), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(exp("COPY INTO @ST/user2 FROM EXPORT_SRC"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await run("REVOKE READ ON STAGE ST FROM ROLE EXP_ROLE");
  await assert.rejects(exp("SELECT $1 FROM @ST/out"), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await run("GRANT READ, WRITE ON STAGE ST TO ROLE EXP_ROLE");
  assert.deepEqual(await exp("COPY INTO @ST/user FROM EXPORT_SRC", userOp), userExport);
  assert.equal((await rows("LIST @ST/user")).length, 1);
  await run("REVOKE SELECT ON TABLE EXPORT_SRC FROM ROLE EXP_ROLE");
  await assert.rejects(exp("COPY INTO @ST/user FROM EXPORT_SRC", userOp), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await run("GRANT SELECT ON TABLE EXPORT_SRC TO ROLE EXP_ROLE");
  assert.deepEqual(await exp("COPY INTO @ST/user FROM EXPORT_SRC", userOp), userExport);
  assert.equal((await rows("LIST @ST/user")).length, 1, "regranted replay still does not rewrite the file");

  // Same-name stage recreation gets a fresh area and replay does not write into it.
  await run("CREATE STAGE RECREATE_ST");
  const oldOp = operation();
  const oldExport = await query("COPY INTO @RECREATE_ST/out FROM EXPORT_SRC", admin, oldOp);
  assert.equal((await rows("LIST @RECREATE_ST/out")).length, 1);
  await run("DROP STAGE RECREATE_ST", "CREATE STAGE RECREATE_ST");
  assert.equal((await rows("LIST @RECREATE_ST/out")).length, 0);
  assert.deepEqual((await query("COPY INTO @RECREATE_ST/out FROM EXPORT_SRC", admin, oldOp)).rows, oldExport.rows);
  assert.equal((await rows("LIST @RECREATE_ST/out")).length, 0);
  const newExport = await query("COPY INTO @RECREATE_ST/out FROM EXPORT_SRC");
  assert.equal(Number(newExport.rows[0][2]), 5);
  assert.equal((await rows("LIST @RECREATE_ST/out")).length, 1);
  console.log("OK", target, "export readback, direct SELECT, policies, permissions, replay and stage recreation");

  // ---- automatic ingestion pipes ----
  await run(
    "CREATE TABLE PIPE_T (ID BIGINT, TXT VARCHAR)",
    "CREATE STAGE PST",
    "CREATE PIPE P AUTO_INGEST=TRUE AS COPY INTO PIPE_T FROM @PST/in/",
  );
  await assert.rejects(
    run("CREATE PIPE BAD1 AUTO_INGEST=FALSE AS COPY INTO PIPE_T FROM @PST/in"),
    /FEATURE_NOT_SUPPORTED/,
  );
  await assert.rejects(
    run("CREATE PIPE BAD2 AUTO_INGEST=TRUE AS COPY INTO PIPE_T FROM @~/in"),
    /FEATURE_NOT_SUPPORTED/,
  );
  await assert.rejects(
    run("CREATE PIPE BAD3 AUTO_INGEST=TRUE AS COPY INTO PIPE_T FROM @PST/in FORCE=TRUE"),
    /FEATURE_NOT_SUPPORTED|SYNTAX_ERROR/,
  );
  mkdirSync(home + "/p", { recursive: true });
  writeFileSync(home + "/p/a.csv", "1,one\n2,two\n");
  cliRows(adminHome, "PUT file://" + home + "/p/a.csv @PST/in AUTO_COMPRESS=FALSE");
  await waitForTask(async () => (await count("PIPE_T")) === 2, "pipe initial load");
  assert.deepEqual(await rows("SELECT ID, TXT FROM PIPE_T ORDER BY ID"), [["1", "one"], ["2", "two"]]);
  let pipes = await rows("SHOW PIPES");
  assert.ok(pipes.some((r) => r[1] === "P" && r[7] === false));
  // Automatic COPY has a distinct query ID and records the destination in ACCESS_HISTORY.
  let pipeAudit;
  await waitForAudit(async () => {
    const h = await rows(
      "SELECT QUERY_ID, OPERATION_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_TEXT LIKE 'COPY INTO PIPE_T%' AND EXECUTION_STATUS = 'SUCCESS'",
    );
    if (h.length === 0) return false;
    pipeAudit = h[0];
    return true;
  }, "pipe success audit");
  assert.ok(/^[0-9a-f-]{36}$/i.test(pipeAudit[0]), "pipe audit query ID");
  assert.notEqual(pipeAudit[0], pipeAudit[1], "pipe query ID is not the run ID");
  let pipeAccess;
  await waitForAudit(async () => {
    const h = await rows(
      `SELECT OBJECTS_MODIFIED FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '${pipeAudit[0]}'`,
    );
    if (h.length === 0) return false;
    pipeAccess = h[0][0];
    return true;
  }, "pipe ACCESS_HISTORY");
  assert.ok(pipeAccess.includes("INGEST_DB.S.PIPE_T") && pipeAccess.includes("\"columnName\":\"ID\""), "pipe target recorded");

  // Pause prevents new files from being picked up; resume processes them.
  await sleep(1200);
  await run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = TRUE");
  pipes = await rows("SHOW PIPES");
  assert.ok(pipes.some((r) => r[1] === "P" && r[7] === true));
  await sleep(1200);
  writeFileSync(home + "/p/b.csv", "3,three\n");
  cliRows(adminHome, "PUT file://" + home + "/p/b.csv @PST/in AUTO_COMPRESS=FALSE");
  await sleep(2500);
  if (target === "workers") {
    await triggerTaskTick();
    await sleep(800);
  }
  assert.equal(await count("PIPE_T"), 2, "paused pipe does not ingest");
  await run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
  await waitForTask(async () => (await count("PIPE_T")) === 3, "pipe resume load");
  assert.deepEqual(await rows("SELECT ID, TXT FROM PIPE_T WHERE ID = 3"), [["3", "three"]]);

  // Manual COPY dedups against automatic runs in both directions.
  assert.deepEqual((await query("COPY INTO PIPE_T FROM @PST/in FILES=('a.csv')")).rows, []);
  await run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = TRUE");
  await sleep(1200);
  writeFileSync(home + "/p/c.csv", "4,four\n");
  cliRows(adminHome, "PUT file://" + home + "/p/c.csv @PST/in AUTO_COMPRESS=FALSE");
  const manual = await query("COPY INTO PIPE_T FROM @PST/in FILES=('c.csv')");
  assert.equal(manual.rows[0][1], "LOADED");
  const before = await count("PIPE_T");
  assert.equal(before, 4);
  await run("ALTER PIPE P SET PIPE_EXECUTION_PAUSED = FALSE");
  await sleep(2500);
  if (target === "workers") {
    await triggerTaskTick();
    await sleep(800);
  }
  assert.equal(await count("PIPE_T"), 4, "pipe does not re-load a manually loaded file");
  const history = await rows(
    "SELECT FILE_NAME, STATUS FROM INFORMATION_SCHEMA.LOAD_HISTORY WHERE TABLE_NAME='PIPE_T' ORDER BY FILE_NAME",
  );
  assert.equal(history.length, 3);
  assert.ok(history.every((r) => r[1] === "LOADED"));

  // JSON MATCH_BY_COLUMN_NAME.
  await run(
    "CREATE TABLE PIPE_JSON (ID BIGINT, NAME VARCHAR)",
    "CREATE PIPE PJ AUTO_INGEST=TRUE AS COPY INTO PIPE_JSON FROM @PST/json/ FILE_FORMAT=(TYPE=JSON) MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE",
  );
  writeFileSync(localDir + "/json.json", '{"id":10,"name":"ten"}\n{"id":11,"name":"eleven"}\n');
  cliRows(adminHome, "PUT file://" + localDir + "/json.json @PST/json AUTO_COMPRESS=FALSE");
  await waitForTask(async () => (await count("PIPE_JSON")) === 2, "pipe JSON load");
  assert.deepEqual(await rows("SELECT ID, NAME FROM PIPE_JSON ORDER BY ID"), [
    ["10", "ten"],
    ["11", "eleven"],
  ]);
  await sleep(2000);
  if (target === "workers") await triggerTaskTick();
  await sleep(500);
  assert.equal(await count("PIPE_JSON"), 2);
  await run("DROP PIPE PJ");

  // A recreated table does not auto-follow the old definition.
  await run(
    "ALTER TABLE PIPE_T RENAME TO PIPE_T_OLD",
    "CREATE TABLE PIPE_T (ID BIGINT, TXT VARCHAR)",
  );
  writeFileSync(home + "/p/d.csv", "5,five\n");
  cliRows(adminHome, "PUT file://" + home + "/p/d.csv @PST/in AUTO_COMPRESS=FALSE");
  await sleep(2500);
  if (target === "workers") {
    await triggerTaskTick();
    await sleep(1000);
  }
  assert.equal(await count("PIPE_T"), 0, "pipe keeps the creation-time table ID");
  await run("DROP PIPE P");

  // A recreated stage does not auto-follow the old definition either.
  await run(
    "CREATE TABLE PIPE_ST (ID BIGINT, TXT VARCHAR)",
    "CREATE STAGE SREC",
    "CREATE PIPE PS AUTO_INGEST=TRUE AS COPY INTO PIPE_ST FROM @SREC/in/",
  );
  writeFileSync(home + "/p/st1.csv", "1,one\n");
  cliRows(adminHome, "PUT file://" + home + "/p/st1.csv @SREC/in AUTO_COMPRESS=FALSE");
  await waitForTask(async () => (await count("PIPE_ST")) === 1, "pipe stage initial load");
  await run("DROP STAGE SREC", "CREATE STAGE SREC");
  writeFileSync(home + "/p/st2.csv", "2,two\n");
  cliRows(adminHome, "PUT file://" + home + "/p/st2.csv @SREC/in AUTO_COMPRESS=FALSE");
  await sleep(2500);
  if (target === "workers") {
    await triggerTaskTick();
    await sleep(1000);
  }
  assert.equal(await count("PIPE_ST"), 1, "pipe keeps the creation-time stage ID");
  await run("DROP PIPE PS");

  // Owner-role permission failure is recorded, then retried after the grant is restored.
  await run(
    "CREATE TABLE PIPE_PERM (ID BIGINT, TXT VARCHAR)",
    "CREATE STAGE SHARED_ST",
    "CREATE ROLE PIPE_OWNER",
    "GRANT USAGE ON WAREHOUSE INGEST_WH TO ROLE PIPE_OWNER",
    "GRANT USAGE ON DATABASE INGEST_DB TO ROLE PIPE_OWNER",
    "GRANT USAGE ON SCHEMA INGEST_DB.S TO ROLE PIPE_OWNER",
    "GRANT CREATE PIPE ON SCHEMA INGEST_DB.S TO ROLE PIPE_OWNER",
    "GRANT READ ON STAGE SHARED_ST TO ROLE PIPE_OWNER",
    "GRANT SELECT, INSERT ON TABLE PIPE_PERM TO ROLE PIPE_OWNER",
    "CREATE USER PIPE_U EXTERNAL_ID=(ISSUER='https://ingest.test' SUBJECT='pipe') DEFAULT_ROLE=PIPE_OWNER DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE PIPE_OWNER TO USER PIPE_U",
  );
  const pipeToken = await login("PIPE_U");
  const pipeUser = sqlAs(pipeToken);
  await pipeUser("USE WAREHOUSE INGEST_WH");
  await pipeUser("USE SCHEMA INGEST_DB.S");
  await pipeUser("CREATE PIPE PP AUTO_INGEST=TRUE AS COPY INTO PIPE_PERM FROM @SHARED_ST/in/");
  await sleep(1200);
  await run("REVOKE INSERT ON TABLE PIPE_PERM FROM ROLE PIPE_OWNER");
  writeFileSync(home + "/p/perm.csv", "9,nine\n");
  cliRows(adminHome, "PUT file://" + home + "/p/perm.csv @SHARED_ST/in AUTO_COMPRESS=FALSE");
  await waitForTask(async () => {
    const h = await rows(
      "SELECT EXECUTION_STATUS, ERROR_CODE FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_TEXT LIKE 'COPY INTO PIPE_PERM%'",
    );
    return h.some((r) => r[0] === "FAIL" && r[1] === "INSUFFICIENT_PRIVILEGES");
  }, "pipe permission failure audit", 35000);
  assert.equal(await count("PIPE_PERM"), 0, "failed pipe run must not load rows");
  await run("GRANT INSERT ON TABLE PIPE_PERM TO ROLE PIPE_OWNER");
  await waitForTask(async () => (await count("PIPE_PERM")) === 1, "pipe permission retry");
  assert.deepEqual(await rows("SELECT ID, TXT FROM PIPE_PERM"), [["9", "nine"]]);
  await waitForAudit(async () => {
    const h = await rows(
      "SELECT EXECUTION_STATUS FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_TEXT LIKE 'COPY INTO PIPE_PERM%'",
    );
    return h.some((r) => r[0] === "SUCCESS");
  }, "pipe success audit", 30000);
  const pipeSuccess = await rows(
    "SELECT QUERY_ID, OPERATION_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_TEXT LIKE 'COPY INTO PIPE_PERM%' AND EXECUTION_STATUS = 'SUCCESS'",
  );
  assert.equal(pipeSuccess.length, 1, "successful pipe audit is not duplicated across ticks");
  assert.notEqual(pipeSuccess[0][0], pipeSuccess[0][1], "pipe query ID differs from run ID");
  const permAccess = await rows(
    `SELECT OBJECTS_MODIFIED FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY WHERE QUERY_ID = '${pipeSuccess[0][0]}'`,
  );
  assert.equal(permAccess.length, 1);
  assert.ok(permAccess[0][0].includes("INGEST_DB.S.PIPE_PERM") && permAccess[0][0].includes("\"columnName\":\"TXT\""), "pipe load records destination columns");
  await sleep(1500);
  if (target === "workers") {
    await triggerTaskTick();
    await sleep(500);
  }
  assert.equal(Number((await rows(
    "SELECT COUNT(*) FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_TEXT LIKE 'COPY INTO PIPE_PERM%' AND EXECUTION_STATUS = 'SUCCESS'",
  ))[0][0]), 1, "repeated ticks do not duplicate successful pipe audit");
  await pipeUser("DROP PIPE PP");
  console.log("OK", target, "pipe auto ingest, pause/resume, dedup, JSON, ID pinning, permission retry and audit");
  await run("DROP TABLE PIPE_T", "DROP TABLE PIPE_T_OLD", "DROP TABLE PIPE_JSON", "DROP TABLE PIPE_ST", "DROP TABLE PIPE_PERM", "DROP STAGE PST", "DROP STAGE SREC", "DROP STAGE SHARED_ST");
  console.log("OK", target, "stage expansion and auto-ingest contract completed");
} finally {
  await cleanupBucket().catch((e) => console.warn("cleanup warning", e));
}
