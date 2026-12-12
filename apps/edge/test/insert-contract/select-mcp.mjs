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
const delTable = db + ".RID_MCP_DELETE";
await command(`CREATE TABLE ${delTable} (id BIGINT)`);
const seed = async values => {
  const r = await post("/v1/sql", {sql:`INSERT INTO ${delTable} VALUES ${values}`, operation_id:uuid7()}, admin);
  assert.equal(r.status, 200);
  await r.arrayBuffer();
};
await seed("(1),(1),(2),(3)");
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
    "DELETE ON TABLE " + delTable, "SELECT ON TABLE " + delTable, "SELECT ON TABLE " + src].map(g => g + " TO ROLE MCP_WRITER")]) await command("GRANT " + grant);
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
const remove = `DELETE FROM ${delTable} WHERE id = 1`;
const removeId = uuid7();
async function deleted(sql, operation_id, expected) {
  const r = await post("/v1/sql", {sql, operation_id}, writer);
  assert.equal(r.status, 200);
  assert.equal(r.headers.get("x-shirokuma-operation-id"), operation_id);
  assert.ok(r.headers.get("x-shirokuma-query-id"));
  const table = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
  assert.equal(table.schema.fields[0].name, "number of rows deleted");
  assert.equal(table.getChildAt(0).get(0), BigInt(expected));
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
      assert.equal((await run({sql:remove, operation_id:removeId})).body.code, "INSUFFICIENT_PRIVILEGES");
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
    const removed = await run({sql:remove, operation_id:removeId});
    assert.deepEqual(removed.body.rows, [[2]]);
    assert.equal(removed.body.columns[0].name, "number of rows deleted");
    await seed("(1)");
    await deleted(remove, removeId, 2);
    for (const privilege of ["DELETE", "SELECT"]) {
      await command(`REVOKE ${privilege} ON TABLE ${delTable} FROM ROLE MCP_WRITER`);
      for (const operation_id of [removeId, uuid7()]) {
        const denied = await run({sql:remove, operation_id});
        assert.ok(denied.isError && ["INSUFFICIENT_PRIVILEGES","OBJECT_NOT_FOUND"].includes(denied.body.code));
      }
      await command(`GRANT ${privilege} ON TABLE ${delTable} TO ROLE MCP_WRITER`);
    }
    const all = {sql:`DELETE FROM ${delTable}`, operation_id:uuid7()};
    // Unconditional DELETE needs no SELECT privilege on the target.
    await command(`REVOKE SELECT ON TABLE ${delTable} FROM ROLE MCP_WRITER`);
    await deleted(all.sql, all.operation_id, 3);
    await seed("(9)");
    assert.deepEqual((await run(all)).body.rows, [[3]]);
    await command(`GRANT SELECT ON TABLE ${delTable} TO ROLE MCP_WRITER`);
    const remaining = await run({sql:`SELECT id FROM ${delTable}`});
    assert.deepEqual(remaining.body.rows, [[9]]);
    console.log(`OK: ${base} DELETE SQL/MCP replay in both directions, grants, later row preserved`);
  } finally { await client.close(); }
}
assert.equal((await (await insert(crypto.randomUUID())).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(uuid7(), query.replace("INSERT INTO","INSERT OVERWRITE INTO"))).json()).code, "FEATURE_NOT_SUPPORTED");
assert.equal((await (await insert(crypto.randomUUID(), remove)).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(uuid7(), `DELETE FROM ${delTable} USING ${src} WHERE ${delTable}.id = ${src}.id`)).json()).code, "FEATURE_NOT_SUPPORTED");
const ordinaryDelete = await post("/v1/sql", {sql:`DELETE FROM ${src} WHERE id < 0`}, admin);
assert.equal(ordinaryDelete.status, 200);
assert.equal(tableFromIPC(new Uint8Array(await ordinaryDelete.arrayBuffer())).getChildAt(0).get(0), 0n);
// A request without an operation ID still uses the existing warehouse route.
const ordinary = await post("/v1/sql", {sql:`INSERT INTO ${src} (id) SELECT id FROM ${src} WHERE id < 0`}, admin);
assert.equal(ordinary.status, 200);
assert.equal(tableFromIPC(new Uint8Array(await ordinary.arrayBuffer())).getChildAt(0).get(0), 0n);
const rows = await post("/v1/sql", {sql:`SELECT id FROM ${dest} ORDER BY id`}, admin);
assert.deepEqual([...tableFromIPC(new Uint8Array(await rows.arrayBuffer())).getChildAt(0)], [42n,42n,42n,42n,99n,99n]);
console.log(`OK: ${base} INSERT SELECT SQL/MCP both replay directions, OAuth scopes, grants and six rows`);
