// Cross the real OAuth, MCP and SQL endpoints with the same principal and role.
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";
import { uuid7 } from "../../src/core/wasm";
import { BASE_URL as base } from "../base-url";
import { OAuthClient, mcpClient, toolJson } from "../oauth";

const post = (path, body, token) => fetch(base + path, {
  method: "POST", headers: { origin: base, "content-type": "application/json",
    ...(token && { authorization: `Bearer ${token}` }) }, body: JSON.stringify(body),
});
async function json(path, body, token) {
  const response = await post(path, body, token);
  assert.ok(response.ok, `${path} ${response.status}`);
  return response.json();
}
const admin = (await json("/v1/sessions", { user: "ADMIN" })).token;
const db = "INSERT_CONTRACT_DB.S";
const dest = db + ".RID_MCP_DST";
const src = db + ".SELECT_SRC";
const command = sql => json("/v1/sql", { sql }, admin);
await command("USE ROLE ACCOUNTADMIN");
await command("USE WAREHOUSE INSERT_CONTRACT");
await command("CREATE ROLE MCP_WRITER");
await command(`CREATE TABLE ${dest} (id BIGINT)`);
const signup = await post("/api/auth/sign-up/email", {
  name: "MCP_USER", email: "insert-select@example.com", password: crypto.randomUUID(),
});
assert.ok(signup.ok);
const cookie = signup.headers.getSetCookie().map(c => c.split(";")[0]).join("; ");
await json("/v1/dev/users", { name: "MCP_USER", subject: (await signup.json()).user.id,
  no_secondary_roles: true, default_role: "MCP_WRITER" }, admin);
for (const grant of ["ROLE MCP_WRITER TO USER MCP_USER",
  ...["USAGE ON DATABASE INSERT_CONTRACT_DB", "USAGE ON SCHEMA " + db,
    "USAGE ON WAREHOUSE INSERT_CONTRACT", "INSERT ON TABLE " + dest,
    "SELECT ON TABLE " + src].map(g => g + " TO ROLE MCP_WRITER")]) await command("GRANT " + grant);
const writer = (await json("/v1/sessions", { user: "MCP_USER" })).token;
await json("/v1/sql", {sql:"USE ROLE MCP_WRITER"}, writer);
await json("/v1/sql", {sql:"USE WAREHOUSE INSERT_CONTRACT"}, writer);
const query = `INSERT INTO ${dest} (id) SELECT id FROM ${src}`;
const id = uuid7();
const insert = (operation_id, sql = query) => post("/v1/sql", { sql, operation_id }, writer);
async function count(operation) {
  const r = await insert(operation);
  assert.equal(r.status, 200);
  assert.equal(r.headers.get("x-shirokuma-operation-id"), operation);
  assert.ok(r.headers.get("x-shirokuma-query-id"));
  assert.equal(tableFromIPC(new Uint8Array(await r.arrayBuffer())).getChildAt(0).get(0), 3n);
}
for (const scopes of ["openid sql:read", "openid sql:write", "openid sql:read sql:write"]) {
  const oauth = new OAuthClient(fetch, base + "/mcp");
  const tokens = await oauth.login(cookie, scopes);
  if (!scopes.includes("sql:read")) {
    const denied = await post("/mcp", {jsonrpc:"2.0", id:1, method:"tools/list"}, tokens.access_token);
    assert.equal(denied.status, 403);
    assert.match(denied.headers.get("www-authenticate"), /sql:read/);
    continue;
  }
  const client = await mcpClient(fetch, tokens);
  try {
    const run = async args => toolJson(await client.callTool({ name:"run_sql", arguments:args }));
    await run({sql:"USE WAREHOUSE INSERT_CONTRACT"});
    const result = await run({sql:query, operation_id:id});
    if (!scopes.includes("sql:write")) {
      assert.equal(result.body.code, "INSUFFICIENT_PRIVILEGES");
      continue;
    }
    assert.deepEqual(result.body.rows, [[3]], JSON.stringify(result.body));
    await count(id);
    const second = uuid7();
    await count(second);
    assert.deepEqual((await run({sql:query, operation_id:second})).body.rows, [[3]]);
    for (const privilege of ["SELECT ON TABLE " + src, "INSERT ON TABLE " + dest]) {
      await command(`REVOKE ${privilege} FROM ROLE MCP_WRITER`);
      for (const operation of [id, uuid7()]) {
        const denied = await insert(operation);
        assert.ok(["INSUFFICIENT_PRIVILEGES","OBJECT_NOT_FOUND"].includes((await denied.json()).code));
      }
      await command(`GRANT ${privilege} TO ROLE MCP_WRITER`);
    }
  } finally { await client.close(); }
}
assert.equal((await (await insert(crypto.randomUUID())).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(uuid7(), query.replace("INSERT INTO","INSERT OVERWRITE INTO"))).json()).code, "FEATURE_NOT_SUPPORTED");
// A request without an operation ID still uses the existing warehouse route.
const ordinary = await post("/v1/sql", {sql:`INSERT INTO ${src} (id) SELECT id FROM ${src} WHERE id < 0`}, admin);
assert.equal(ordinary.status, 200);
assert.equal(tableFromIPC(new Uint8Array(await ordinary.arrayBuffer())).getChildAt(0).get(0), 0n);
const rows = await post("/v1/sql", {sql:`SELECT id FROM ${dest} ORDER BY id`}, admin);
assert.deepEqual([...tableFromIPC(new Uint8Array(await rows.arrayBuffer())).getChildAt(0)], [42n,42n,42n,42n,99n,99n]);
console.log(`OK: ${base} INSERT SELECT SQL/MCP both replay directions, OAuth scopes, grants and six rows`);
