// Test only. Called on localhost with the disposable issuer running inside the edge container.
import { execFileSync } from "node:child_process";
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { tableFromIPC } from "apache-arrow";
import { uuid7 } from "../src/core/wasm";

const [phase, base, file] = process.argv.slice(2);
assert.equal(new URL(base).hostname, "localhost");
const post = (path, body, headers = {}) =>
  fetch(base + path, {
    method: "POST",
    redirect: "manual",
    headers: { origin: base, "content-type": "application/json", ...headers },
    body: JSON.stringify(body),
  });
const jar = new Map();
function cookies(res) {
  for (const set of res.headers.getSetCookie()) {
    const pair = set.split(";")[0];
    jar.set(pair.split("=")[0], pair);
  }
  return [...jar.values()].join("; ");
}
async function login(subject) {
  jar.clear();
  const start = await post("/api/auth/sign-in/social", { provider: "oidc", callbackURL: "/", loginHint: subject });
  assert.equal(start.status, 200);
  const { url } = await start.json();
  assert.equal(new URL(url).origin, "http://localhost:18090");
  const callback = execFileSync(
    "docker",
    [
      "exec",
      "-i",
      process.env.TEST_EDGE,
      "node",
      "-e",
      "fetch(require('node:fs').readFileSync(0,'utf8'),{redirect:'manual'}).then(r=>{if(r.status!==302)process.exit(1);console.log(r.headers.get('location'))})",
    ],
    { input: url, encoding: "utf8" },
  ).trim();
  assert.ok(callback.startsWith(base + "/api/auth/callback/oidc?"));
  const done = await fetch(callback, { redirect: "manual", headers: { cookie: cookies(start) } });
  assert.equal(done.status, 302);
  assert.ok(!done.headers.get("location")?.includes("error"));
  const cookie = cookies(done);
  const response = await post("/v1/sessions", {}, { cookie });
  assert.ok([201, 202].includes(response.status), "SQL login " + response.status);
  return { ...(await response.json()), cookie };
}
const auth = (token) => ({ authorization: "Bearer " + token });
async function sql(user, sql, operation_id) {
  const response = await post("/v1/sql", { sql, operation_id }, auth(user.token));
  if (!response.ok) throw Error(sql.split(" ")[0] + " " + response.status + " " + (await response.json()).code);
  if (response.headers.get("content-type").includes("json")) return (await response.json()).rows;
  return tableFromIPC(new Uint8Array(await response.arrayBuffer()))
    .toArray()
    .map((row) => row.toArray());
}
const query = "INSERT INTO DEMO.S.T VALUES (7,'recovered')";
const read = "SELECT ID, NOTE FROM DEMO.S.T";
assert.equal((await fetch(base + "/")).status, 200);
assert.equal((await post("/v1/sessions", { user: "ADMIN" })).status, 401);
const first = phase === "seed";
const saved = first ? { id: uuid7() } : JSON.parse(readFileSync(file, "utf8"));
if (phase === "restore") {
  assert.equal((await post("/v1/sessions", {}, { cookie: saved.cookie })).status, 401);
  for (const denied of [
    await fetch(base + "/v1/session", { headers: auth(saved.token) }),
    await post("/v1/sql", { sql: read }, auth(saved.token)),
  ]) {
    assert.equal(denied.status, 404);
    assert.equal((await denied.json()).code, "OBJECT_NOT_FOUND");
  }
} else if (!first) {
  assert.equal((await fetch(base + "/v1/session", { headers: auth(saved.token) })).status, 200);
}
const admin = await login("owner");
assert.ok(admin.token);
await sql(admin, "USE ROLE ACCOUNTADMIN");
if (first) {
  const guest = await login("guest");
  assert.match(guest.registration, /^[a-f0-9]{32}$/);
  for (const statement of [
    "CREATE WAREHOUSE WH",
    "USE WAREHOUSE WH",
    "CREATE DATABASE DEMO",
    "CREATE SCHEMA DEMO.S",
    "CREATE TABLE DEMO.S.T (ID BIGINT, NOTE VARCHAR)",
    "CREATE ROLE READER",
    "CREATE USER GUEST FROM REGISTRATION '" + guest.registration + "'",
    "GRANT ROLE READER TO USER GUEST",
    "GRANT USAGE ON WAREHOUSE WH TO ROLE READER",
    "GRANT USAGE ON DATABASE DEMO TO ROLE READER",
    "GRANT USAGE ON SCHEMA DEMO.S TO ROLE READER",
    "GRANT SELECT ON TABLE DEMO.S.T TO ROLE READER",
  ])
    await sql(admin, statement, statement.startsWith("USE") ? undefined : uuid7());
} else {
  await sql(admin, "USE WAREHOUSE WH");
  assert.deepEqual(await sql(admin, read), [[7n, "recovered"]]);
}
await sql(admin, query, saved.id);
const guest = await login("guest");
await sql(guest, "USE ROLE READER");
await sql(guest, "USE WAREHOUSE WH");
assert.deepEqual(await sql(guest, read), [[7n, "recovered"]]);
await assert.rejects(sql(guest, query, uuid7()), /INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND/);
const history = await sql(
  admin,
  "SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE OPERATION_ID='" + saved.id + "'",
);
assert.ok(history.length);
if (first) {
  saved.original = history[0][0];
  saved.token = guest.token;
  saved.cookie = guest.cookie;
  writeFileSync(file, JSON.stringify(saved), { mode: 0o600, flag: "wx" });
} else assert.ok(history.some((row) => row[0] === saved.original));
await sql(admin, "ALTER WAREHOUSE WH SUSPEND");
console.log("OK", phase, "Workbench, OIDC, SQL, reader grants and denial, UUIDv7, Iceberg data and audit");
