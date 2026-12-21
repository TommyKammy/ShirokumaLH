import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { createReadStream, writeFileSync, unlinkSync } from "node:fs";
import {
  admin, query, run, cli, home, path, out, storage, base, endpoint, accessKeyId, secretAccessKey, login, target,
} from "./stage-fixture.mjs";

async function digest(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}
const size = Number(process.env.STAGE_TEST_MIB || 1024) * 1024 * 1024;
for (let n = 0; n < size; n += 1048576) writeFileSync(path, randomBytes(1048576), { flag: "a" });
const checksum = await digest(path);

assert.ok((await storage.fetch(base, { method: "PUT" })).ok);
let object;
try {
  await run(
    "USE ROLE ACCOUNTADMIN",
    "USE SECONDARY ROLES NONE",
    "CREATE DATABASE DEMO",
    "CREATE SCHEMA DEMO.S",
    "USE SCHEMA DEMO.S",
    "CREATE FILE FORMAT CSV_F TYPE=CSV FIELD_DELIMITER='|' SKIP_HEADER=1",
    "ALTER FILE FORMAT CSV_F SET SKIP_HEADER=2",
    "CREATE FILE FORMAT PAR TYPE=PARQUET BINARY_AS_TEXT=FALSE",
    "CREATE FILE FORMAT JS TYPE=JSON STRIP_OUTER_ARRAY=TRUE",
    "CREATE STAGE ST FILE_FORMAT=CSV_F",
    "ALTER FILE FORMAT CSV_F RENAME TO NEW_F",
  );
  assert.equal((await query("SHOW FILE FORMATS")).rows.length, 3);
  assert.equal(Object.fromEntries((await query("DESC FILE FORMAT NEW_F")).rows).SKIP_HEADER, "2");
  assert.equal(Object.fromEntries((await query("DESC STAGE ST")).rows).FILE_FORMAT, "DEMO.S.NEW_F");
  await run(
    "ALTER STAGE ST SET COMMENT='stage'",
    "ALTER STAGE ST RENAME TO LOAD_ST",
    "CREATE SCHEMA DEMO.C CLONE DEMO.S",
  );
  assert.equal(Object.fromEntries((await query("DESC STAGE DEMO.C.LOAD_ST")).rows).FILE_FORMAT, "DEMO.C.NEW_F");
  await query("USE SCHEMA DEMO.S");
  const put = "PUT file://" + path + " @LOAD_ST/in AUTO_COMPRESS=FALSE";
  const get = "GET @LOAD_ST/'in/payload.bin' 'file://" + out + "/'";
  const ticket = (await query(put)).transfer;
  const url = new URL(ticket.url);
  assert.equal(url.origin, endpoint);
  assert.equal(url.searchParams.get("X-Amz-Expires"), "900");
  assert.match(url.pathname, /\/stages\/[0-9a-f]{32}\/in\/payload.bin$/);
  object = url.origin + url.pathname;
  const start = Date.now();
  assert.deepEqual(cli("/* upload */ " + put + ";"), [["payload.bin", size, "UPLOADED"]]);
  const listing = cli("LIST @LOAD_ST PATTERN='.*[.]bin'");
  assert.deepEqual(listing[0].slice(0, 2), ["in/payload.bin", size]);
  assert.equal((await query("LS @DEMO.C.LOAD_ST")).rows.length, 0);
  assert.deepEqual(cli("-- download\n" + get + ";"), [["payload.bin", size, "DOWNLOADED"]]);
  const elapsed = Date.now() - start;
  assert.equal(await digest(out + "/payload.bin"), checksum);
  assert.throws(() => cli(get));
  assert.equal(await digest(out + "/payload.bin"), checksum);
  console.log("OK", target, size, "bytes PUT/LIST/GET SHA-256", checksum, "elapsed ms", elapsed);
  const location = "s3://" + url.pathname.slice(1, -"payload.bin".length);
  const ddl =
    "CREATE STAGE EXT URL='" +
    location +
    "' CREDENTIALS=(AWS_KEY_ID='" +
    accessKeyId +
    "' AWS_SECRET_KEY='" +
    secretAccessKey +
    "')";
  const operation = crypto.randomUUID().replace(
    /^.{8}-.{4}-./,
    Date.now()
      .toString(16)
      .padStart(12, "0")
      .replace(/^(.{8})/, "$1-") + "-7",
  );
  await query(ddl, admin, operation);
  await query(ddl, admin, operation);
  await assert.rejects(query(ddl.replace("EXT ", "OTHER "), admin, operation), /OPERATION_ID_CONFLICT/);
  for (const sql of ["DESC STAGE EXT", "SHOW STAGES", "SHOW OPERATIONS"]) {
    const text = JSON.stringify(await query(sql));
    assert.ok(!text.includes(secretAccessKey) && !text.includes("AWS_SECRET_KEY") && !text.includes("X-Amz-"));
  }
  assert.equal((await query("LIST @EXT")).rows[0][0], "payload.bin");
  const small = home + "/sample file.csv";
  writeFileSync(small, "a");
  const smallPut = "PUT 'file://" + small + "' @LOAD_ST";
  cli(smallPut);
  writeFileSync(small, "b");
  assert.throws(() => cli(smallPut));
  cli(smallPut + " OVERWRITE=TRUE");
  cli("GET @LOAD_ST/'sample file.csv' file://" + out + "/");
  assert.equal(await digest(small), await digest(out + "/sample file.csv"));
  assert.equal((await query("RM @LOAD_ST PATTERN='sample.*csv'")).rows.length, 1);
  await run(
    "CREATE ROLE READER",
    "CREATE USER READER_U EXTERNAL_ID=(ISSUER='https://stage.test' SUBJECT='reader') DEFAULT_ROLE=READER DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE READER TO USER READER_U",
    "GRANT USAGE ON DATABASE DEMO TO ROLE READER",
    "GRANT USAGE ON SCHEMA DEMO.S TO ROLE READER",
  );
  const token = await login("READER_U");
  const reader = (sql) => query(sql, token);
  await reader("USE SCHEMA DEMO.S");
  await assert.rejects(reader(get), /OBJECT_NOT_FOUND/);
  await assert.rejects(reader("CREATE STAGE Y"), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(reader("CREATE FILE FORMAT Y TYPE=CSV"), /INSUFFICIENT_PRIVILEGES/);
  await run(
    "GRANT CREATE STAGE ON SCHEMA DEMO.S TO ROLE READER",
    "GRANT CREATE FILE FORMAT ON SCHEMA DEMO.S TO ROLE READER",
  );
  await assert.rejects(reader("CREATE STAGE Y FILE_FORMAT=NEW_F"), /OBJECT_NOT_FOUND/);
  await query("GRANT USAGE ON FILE FORMAT NEW_F TO ROLE READER");
  await reader("CREATE STAGE Y FILE_FORMAT=NEW_F");
  await reader("CREATE FILE FORMAT Z TYPE=CSV");
  await reader("DROP STAGE Y");
  await reader("DROP FILE FORMAT Z");
  await assert.rejects(reader("ALTER FILE FORMAT NEW_F SET SKIP_HEADER=9"), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(query("GRANT WRITE ON STAGE LOAD_ST TO ROLE READER"), /INVALID_PRIVILEGE/);
  await query("GRANT READ ON STAGE LOAD_ST TO ROLE READER");
  assert.equal((await reader(get)).transfer.method, "GET");
  await assert.rejects(reader(put), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(reader("REMOVE @LOAD_ST"), /INSUFFICIENT_PRIVILEGES/);
  await assert.rejects(reader("LIST @EXT"), /OBJECT_NOT_FOUND/);
  await query("GRANT USAGE ON STAGE EXT TO ROLE READER");
  assert.equal((await reader("LIST @EXT")).rows.length, 1);
  await assert.rejects(reader("RM @EXT"), /FEATURE_NOT_SUPPORTED/);
  await run("REVOKE USAGE ON STAGE EXT FROM ROLE READER", "GRANT WRITE ON STAGE LOAD_ST TO ROLE READER");
  await assert.rejects(reader("LIST @EXT"), /OBJECT_NOT_FOUND/);
  await assert.rejects(query("REVOKE READ ON STAGE LOAD_ST FROM ROLE READER"), /INVALID_PRIVILEGE/);
  assert.equal((await reader(put)).transfer.method, "PUT");
  assert.equal((await reader("RM @LOAD_ST PATTERN='no_match'")).rows.length, 0);
  assert.equal((await reader("REMOVE @LOAD_ST/in PATTERN='.*bin$'")).rows.length, 1);
  assert.equal((await query("LS @LOAD_ST")).rows.length, 0);
  object = undefined;
  await run("DROP STAGE EXT", "DROP STAGE LOAD_ST", "DROP FILE FORMAT NEW_F");
  console.log("OK", target, "formats, clone, encrypted external stage, replay, READ/WRITE/USAGE, revoke and REMOVE");
} finally {
  if (object) {
    await storage.fetch(object, { method: "DELETE" });
    await storage.fetch(object.replace(/in\/payload.bin$/, "sample%20file.csv"), { method: "DELETE" });
  }
  assert.ok((await storage.fetch(base, { method: "DELETE" })).ok);
  unlinkSync(path);
}
