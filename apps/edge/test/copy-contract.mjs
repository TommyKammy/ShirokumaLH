// LH_TEST=copy bash scripts/stage-contracts.sh
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { gzipSync } from "node:zlib";
import { randomBytes } from "node:crypto";
import { existsSync, writeFileSync } from "node:fs";
import {
  admin,
  query,
  run,
  cli,
  cliAsync,
  home,
  storage,
  base,
  accessKeyId,
  secretAccessKey,
  login,
  target,
} from "./stage-fixture.mjs";

function operation() {
  const b = randomBytes(16);
  b.writeUIntBE(Date.now(), 0, 6);
  b[6] = 112;
  b[8] = 128;
  return b.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
}

// Gate a real preparation and lose a real Iceberg acknowledgment.
const work = process.argv[4];
async function waitRestart() {
  for (let n = 0; n < 300; n++) {
    if (existsSync(work + "/restarted")) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw Error("Native restart timed out");
}
let hold,
  drop,
  prepares = 0,
  commits = 0,
  reconciles = 0;
const server = createServer(async (req, res) => {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  let body = Buffer.concat(chunks);
  const msg = req.url.endsWith("/insert") ? JSON.parse(body) : {};
  if (msg.stage === "prepare" && msg.copy) {
    prepares++;
    if (hold) await hold();
  }
  // On the first reconciliation supply a deliberately inconsistent file list.
  // Keep the opaque Iceberg IDs out of a JSON number round-trip.
  if (req.url.endsWith("/reconcile") && ++reconciles === 1) {
    const intent = JSON.parse(body);
    const report = JSON.parse(intent.body).updates[0].snapshot.summary["shirokuma.copy.files"];
    intent.body = intent.body.replace(JSON.stringify(report), '"[]"');
    body = Buffer.from(JSON.stringify(intent));
  }
  const r = await fetch("http://127.0.0.1:18388" + req.url, {
    method: req.method,
    headers: { "content-type": req.headers["content-type"] || "application/json" },
    body: body.length ? body : undefined,
  });
  const data = new Uint8Array(await r.arrayBuffer());
  if (r.ok && msg.stage === "send" && msg.statement === "COPY INTO") {
    const summary = JSON.parse(msg.body).updates[0].snapshot.summary;
    assert.ok(JSON.parse(summary["shirokuma.copy.files"]).length);
    assert.ok(!msg.body.includes("X-Amz-") && !msg.body.includes(secretAccessKey));
    commits++;
    if (drop) {
      drop = false;
      if (target === "native") writeFileSync(work + "/committed", "");
      else res.writeHead(503).end();
      return;
    }
  }
  res.writeHead(r.status, { "content-type": r.headers.get("content-type") ?? "application/json" }).end(data);
});
await new Promise((resolve) => server.listen(18389, "127.0.0.1", resolve));
const rows = async (sql) => (await query(sql)).rows;
const count = async () => Number((await rows("SELECT COUNT(*) FROM T"))[0][0]);
const history = () =>
  rows(
    "SELECT FILE_NAME,STATUS,ROW_COUNT,QUERY_ID FROM INFORMATION_SCHEMA.LOAD_HISTORY WHERE TABLE_NAME='T' ORDER BY FILE_NAME",
  );
const put = (name, data) => {
  const path = home + "/" + name;
  writeFileSync(path, data);
  cli("PUT file://" + path + " @ST/in AUTO_COMPRESS=FALSE OVERWRITE=TRUE");
};
assert.ok((await storage.fetch(base, { method: "PUT" })).ok);
try {
  await run(
    "USE ROLE ACCOUNTADMIN",
    "USE SECONDARY ROLES NONE",
    "CREATE WAREHOUSE COPY_WH",
    "USE WAREHOUSE COPY_WH",
    "CREATE DATABASE DEMO",
    "CREATE SCHEMA DEMO.S",
    "USE SCHEMA DEMO.S",
    "CREATE TABLE T (id BIGINT NOT NULL, label VARCHAR)",
    "CREATE FILE FORMAT F TYPE=CSV SKIP_HEADER=1",
    "CREATE STAGE ST FILE_FORMAT=F",
  );
  put("a.csv", "ID,LABEL\n1,first\n");
  put("b.csv", "ID,LABEL\n2,second\nbad,invalid\n");
  const copy = "COPY INTO T FROM @ST/in ";
  const both = copy + "FILES=('a.csv','b.csv')";
  await assert.rejects(query(both), /INVALID_VALUE_FOR_TYPE/);
  assert.equal(await count(), 0);
  assert.deepEqual(await history(), []);
  const skipped = await query(both + " ON_ERROR=SKIP_FILE");
  assert.deepEqual(skipped.rows, [
    ["in/a.csv", "LOADED", 1, 1, 0],
    ["in/b.csv", "LOAD_FAILED", 2, 0, 1],
  ]);
  const partial = await query(copy + "PATTERN='.*[.]csv' ON_ERROR='CONTINUE'");
  assert.deepEqual(partial.rows, [["in/b.csv", "PARTIALLY_LOADED", 2, 1, 1]]);
  assert.deepEqual(await rows(both), []);
  assert.equal(await count(), 2);
  assert.ok(skipped.queryId);
  assert.equal(Number((await rows("SELECT COUNT(*) FROM T AT(STATEMENT => '" + skipped.queryId + "')"))[0][0]), 1);
  assert.equal((await history()).length, 3);
  assert.ok((await history()).some((r) => r[3] === partial.queryId));
  const force = copy + "FILES=('a.csv') FORCE=TRUE";
  const id = operation();
  assert.deepEqual((await query(force, admin, id)).rows, (await query(force, admin, id)).rows);
  assert.equal(await count(), 3);
  console.log("OK", target, "ABORT, SKIP_FILE, CONTINUE, history, AT, dedup and FORCE");
  put("c.csv", "id,label\n3,third\n");
  const concurrent = copy + "FILES=('c.csv')";
  const before = prepares;
  const entered = Promise.withResolvers();
  const unblock = Promise.withResolvers();
  hold = () => {
    entered.resolve();
    return unblock.promise;
  };
  const first = query(concurrent, admin, operation());
  try {
    await Promise.race([entered.promise, first.then(() => assert.fail("Missing prepare"))]);
    hold = undefined;
    await assert.rejects(query(concurrent, admin, operation()), /COMMIT_CONFLICT/);
    assert.equal(prepares, before + 1);
  } finally {
    unblock.resolve();
  }
  await first;
  assert.deepEqual(await rows(concurrent), []);
  assert.equal(await count(), 4);
  console.log("OK", target, "one admission across concurrent operation IDs");

  put("d.csv", "id,label\n4,fourth\n");
  const lost = copy + "FILES=('d.csv')";
  const retry = operation();
  const sent = commits;
  drop = true;
  await assert.rejects(query(lost, admin, retry), target === "native" ? /fetch failed/ : /OPERATION_OUTCOME_UNKNOWN/);
  if (target === "native") {
    await waitRestart();
  }
  assert.equal(commits, sent + 1);
  assert.equal((await history()).filter((r) => r[0] === "in/d.csv").length, 0);
  await assert.rejects(query(lost + " FORCE=TRUE", admin, operation()), /COMMIT_CONFLICT|OPERATION_OUTCOME_UNKNOWN/);
  await assert.rejects(query(lost, admin, retry), /OPERATION_OUTCOME_UNKNOWN/);
  assert.equal((await history()).filter((r) => r[0] === "in/d.csv").length, 0);
  const recovered = await query(lost, admin, retry);
  assert.deepEqual(recovered.rows, [["in/d.csv", "LOADED", 1, 1, 0]]);
  assert.equal((await history()).filter((r) => r[0] === "in/d.csv").length, 1);
  assert.equal(await count(), 5);
  assert.deepEqual(await rows(lost), []);
  assert.equal(commits, sent + 1);
  assert.equal(reconciles, 2);
  console.log("OK", target, "lost acknowledgment, reservation until reconciliation, single history and commit");
  // Replace the object after reservation, before GET. Its new contents must
  // not be committed under the previous ETag, even with CONTINUE.
  put("mutable.csv", "id,label\n19,old\n");
  const mutable = copy + "FILES=('mutable.csv') ON_ERROR=CONTINUE";
  hold = async () => {
    hold = undefined;
    put("mutable.csv", "id,label\n19,new\n");
  };
  await assert.rejects(query(mutable), /CATALOG_VERSION_CHANGED/);
  assert.equal(await count(), 5);
  assert.ok(!(await history()).some((r) => r[0] === "in/mutable.csv"));
  console.log("OK", target, "ETag checked again on download");
  put("empty.csv", "id,label\n");
  put("bad.csv", "id,label\nbad,failed\n");
  const empty = copy + "FILES=('empty.csv','bad.csv') ON_ERROR=CONTINUE";
  const noData = commits;
  assert.deepEqual(await rows(empty), [
    ["in/bad.csv", "LOAD_FAILED", 1, 0, 1],
    ["in/empty.csv", "LOADED", 0, 0, 0],
  ]);
  assert.deepEqual(await rows(empty), [["in/bad.csv", "LOAD_FAILED", 1, 0, 1]]);
  assert.equal(commits, noData);
  put("x.csv", "id,label\n7,allowed\n");
  put("y.csv", "id,label\n8,ok\n-1,denied\nbad,invalid\n");
  await run(
    "CREATE ROW ACCESS POLICY RAP AS (v BIGINT) RETURNS BOOLEAN -> v > 0",
    "ALTER TABLE T ADD ROW ACCESS POLICY RAP ON (id)",
  );
  const checkpoint = await history();
  for (const mode of ["CONTINUE", "SKIP_FILE"]) {
    await assert.rejects(query(copy + "FILES=('x.csv','y.csv') ON_ERROR=" + mode), /POLICY_VIOLATION/);
    assert.equal(await count(), 5);
    assert.deepEqual(await history(), checkpoint);
  }
  await query("ALTER TABLE T DROP ROW ACCESS POLICY RAP");
  put("y.csv", "id,label\n8,ok\n");
  assert.equal((await rows(copy + "FILES=('x.csv','y.csv')")).length, 2);
  assert.equal(await count(), 7);
  console.log("OK", target, "row policy aborts entire statement, successful multi-file retry");

  put("header.csv", gzipSync('label|id\n"alpha|beta"|9\n'));
  await run(
    "CREATE FILE FORMAT NAMED TYPE=CSV FIELD_DELIMITER='|' PARSE_HEADER=TRUE",
    copy + "FILES=('header.csv') FILE_FORMAT=(FORMAT_NAME=NAMED) MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE",
  );
  put("columns.csv", "reordered,10\n");
  const columns = "COPY INTO T (label,id) FROM @ST/in FILES=('columns.csv') FILE_FORMAT=(TYPE=CSV)";
  assert.equal((await cliAsync(columns))[0][1], "LOADED");
  put("columns.csv", "overwrite,11\n");
  assert.equal((await rows(columns))[0][1], "LOADED");
  // DuckDB: COPY (SELECT 'Parquet' AS label, 12::BIGINT AS id) TO 'sample.parquet' (FORMAT PARQUET, COMPRESSION SNAPPY);
  put(
    "sample.parquet",
    Buffer.from(
      "UEFSMRUAFRYVGiwVAhUAFQYVBgAACygHAAAAUGFycXVldBUAFRAVFCwVAhUAFQYVBgAACBwMAAAAAAAAABUCGTw1ABgNZHVja2RiX3NjaGVtYRUEABUMJQAYBWxhYmVsJQAAFQQlABgCaWQlJAAWAhkcGSwmABwVDBkVABkYBWxhYmVsFQIWAhY4FjwmCDwYB1BhcnF1ZXQYB1BhcnF1ZXQWACgHUGFycXVldBgHUGFycXVldBERABkcFQAVABUCAAAAJgAcFQQZFQAZGAJpZBUCFgIWMhY2JkQ8GAgMAAAAAAAAABgIDAAAAAAAAAAWACgIDAAAAAAAAAAYCAwAAAAAAAAAEREAGRwVABUAFQIAAAAWahYCJggWcgAoKER1Y2tEQiB2ZXJzaW9uIHYyLjAuMSAoYnVpbGQgOGQ3ODExNGU5MCkZLBwAABwAAAASAQAAUEFSMQ==",
      "base64",
    ),
  );
  await query(copy + "FILES=('sample.parquet') FILE_FORMAT=(TYPE=PARQUET) MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE");
  await query("CREATE TABLE precise_json (n DECIMAL(22,2))");
  const decimals = ["9007199254740991.11", "123456789012345.67", "1234567890123456.78", "1.01"];
  const values = decimals.map(n => '{"N":' + n + '}');
  for (const array of [false, true]) {
    put("precise.json", array ? "[" + values.join(",") + "]" : values.join("\n"));
    const load = "COPY INTO precise_json FROM @ST/in FILES=('precise.json') FILE_FORMAT=(TYPE=JSON STRIP_OUTER_ARRAY=" +
      (array ? "TRUE" : "FALSE") + ") MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE";
    assert.deepEqual(await rows(load), [["in/precise.json", "LOADED", 4, 4, 0]]);
    assert.deepEqual((await rows("SELECT CAST(n AS VARCHAR) AS txt FROM precise_json")).flat().sort(), [...decimals].sort());
    assert.deepEqual(await rows(load), []);
    await query("TRUNCATE TABLE precise_json");
  }
  await query("CREATE TABLE broken_json (n BIGINT)");
  put("broken.json", Buffer.concat([Buffer.from('{"N":1}\n'), Buffer.from([0xff]), Buffer.from('\n{"N":2}\n')]));
  const broken = "COPY INTO broken_json FROM @ST/in FILES=('broken.json') FILE_FORMAT=(TYPE=JSON) MATCH_BY_COLUMN_NAME=CASE_INSENSITIVE";
  await assert.rejects(query(broken), /INVALID_VALUE_FOR_TYPE/);
  assert.deepEqual(await rows(broken + " ON_ERROR=SKIP_FILE"), [["in/broken.json", "LOAD_FAILED", 3, 0, 1]]);
  assert.deepEqual(await rows("SELECT * FROM broken_json"), []);
  assert.deepEqual(await rows(broken + " ON_ERROR=CONTINUE"), [["in/broken.json", "PARTIALLY_LOADED", 3, 2, 1]]);
  assert.deepEqual(await rows("SELECT * FROM broken_json ORDER BY n"), [["1"], ["2"]]);
  assert.deepEqual(await rows(broken + " ON_ERROR=CONTINUE"), []);
  console.log("OK", target, "exact JSON decimals and per-line invalid UTF-8 handling");
  put("j.json", '[{"ID":9007199254740993,"LABEL":"precise"}]');
  const js = copy + "FILES=('j.json') FILE_FORMAT=(TYPE=JSON STRIP_OUTER_ARRAY=TRUE)";
  await assert.rejects(query(js), /FEATURE_NOT_SUPPORTED/);
  await query(js + " MATCH_BY_COLUMN_NAME=CASE_SENSITIVE");
  assert.deepEqual(await rows("SELECT ID,LABEL FROM T WHERE ID>=9 ORDER BY ID"), [
    ["9", "alpha|beta"],
    ["10", "reordered"],
    ["11", "overwrite"],
    ["12", "Parquet"],
    ["9007199254740993", "precise"],
  ]);
  console.log("OK", target, "gzip, CSV header, named/inline, target columns, changed ETag, Parquet, JSON BIGINT");

  await run(
    "CREATE TABLE M (allowed BIGINT)",
    "INSERT INTO M VALUES (7)",
    "CREATE ROW ACCESS POLICY MAP_RAP AS (v BIGINT) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM DEMO.S.M m WHERE m.allowed=v)",
    "ALTER TABLE T ADD ROW ACCESS POLICY MAP_RAP ON (id)",
  );
  const mapped = copy + "FILES=('x.csv') FORCE=TRUE";
  hold = async () => {
    hold = undefined;
    await query("DELETE FROM M WHERE allowed=7");
  };
  const oldHistory = await history();
  await assert.rejects(query(mapped), /COMMIT_CONFLICT|POLICY_VIOLATION/);
  assert.deepEqual(await history(), oldHistory);
  await assert.rejects(query(mapped), /POLICY_VIOLATION/);
  await query("ALTER TABLE T DROP ROW ACCESS POLICY MAP_RAP");
  assert.deepEqual(await rows("SELECT ID FROM T WHERE ID=7"), [["7"]]);
  console.log("OK", target, "mapping change while preparing COPY");

  const ticket = (await query("GET @ST/in/a.csv file:///tmp/")).transfer;
  const dir = new URL(ticket.url).pathname.slice(1, -5);
  await run(
    "CREATE STAGE EXT URL='s3://" +
      dir +
      "' CREDENTIALS=(AWS_KEY_ID='" +
      accessKeyId +
      "' AWS_SECRET_KEY='" +
      secretAccessKey +
      "') FILE_FORMAT=F",
    "CREATE TABLE R (id BIGINT, label VARCHAR)",
    "CREATE ROLE LOADER",
    "CREATE USER LOADER_U EXTERNAL_ID=(ISSUER='https://copy.test' SUBJECT='loader') DEFAULT_ROLE=LOADER DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE LOADER TO USER LOADER_U",
    "GRANT USAGE ON WAREHOUSE COPY_WH TO ROLE LOADER",
    "GRANT USAGE ON DATABASE DEMO TO ROLE LOADER",
    "GRANT USAGE ON SCHEMA DEMO.S TO ROLE LOADER",
  );
  const token = await login("LOADER_U");
  const restricted = (sql) => query(sql, token);
  await restricted("USE SCHEMA DEMO.S");
  await restricted("USE WAREHOUSE COPY_WH");
  const ext = "COPY INTO R FROM @EXT FILES=('a.csv')";
  const internal = "COPY INTO R FROM @ST/in FILES=('a.csv')";
  await assert.rejects(restricted(ext), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await query("GRANT INSERT ON TABLE R TO ROLE LOADER");
  await assert.rejects(restricted(ext), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await query("GRANT USAGE ON STAGE EXT TO ROLE LOADER");
  await assert.rejects(restricted(ext), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await query("GRANT USAGE ON FILE FORMAT F TO ROLE LOADER");
  assert.equal((await restricted(ext)).rows.length, 1);
  await assert.rejects(restricted(internal), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await query("GRANT READ ON STAGE ST TO ROLE LOADER");
  assert.deepEqual((await restricted(internal)).rows, []);
  const visible = "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.LOAD_HISTORY";
  assert.deepEqual((await restricted(visible)).rows, [["R"]]);
  await query("REVOKE INSERT ON TABLE R FROM ROLE LOADER");
  await assert.rejects(restricted(internal), /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  assert.deepEqual((await restricted(visible)).rows, []);
  await run("GRANT INSERT ON TABLE R TO ROLE LOADER");
  const paused = Promise.withResolvers();
  const release = Promise.withResolvers();
  hold = () => {
    paused.resolve();
    return release.promise;
  };
  const original = operation();
  const inFlight = query(internal + " FORCE=TRUE", token, original);
  try {
    await Promise.race([paused.promise, inFlight.then(() => assert.fail("Missing prepare"))]);
    hold = undefined;
    await query("REVOKE READ ON STAGE ST FROM ROLE LOADER");
  } finally {
    release.resolve();
  }
  await assert.rejects(inFlight, /OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES/);
  await query("ALTER OPERATION '" + original + "' RECONCILE");
  assert.deepEqual(await rows("SELECT ID FROM R"), [["1"]]);
  await query("GRANT READ ON STAGE ST TO ROLE LOADER");
  assert.equal((await restricted(internal + " FORCE=TRUE")).rows.length, 1);
  console.log("OK", target, "external alias dedup, INSERT/READ/USAGE, restricted history, revoke");
  await import("./variant-contract.mjs");
} finally {
  server.close();
  // Cleanup is independent of the journal and of the failure point.
  const list = await (await storage.fetch(base + "?list-type=2")).text();
  for (const [, key] of list.matchAll(/<Key>(stages\/[a-f0-9]+\/in\/[a-z.]+)<\/Key>/g))
    assert.ok((await storage.fetch(base + "/" + key, { method: "DELETE" })).ok);
  assert.ok((await storage.fetch(base, { method: "DELETE" })).ok);
}
