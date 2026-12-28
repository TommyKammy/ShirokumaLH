// Cross the real OAuth, MCP and SQL endpoints with the same principal and role.
import assert from "node:assert/strict";
import { tableFromIPC } from "apache-arrow";
import { uuid7 } from "../../src/core/wasm";
import { BASE_URL as base } from "../base-url";
import { OAuthClient, mcpClient, toolJson } from "../oauth";
import { checkMcpTools } from "./tools-mcp.mjs";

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
const updTable = db + ".RID_MCP_UPDATE";
await command(`CREATE TABLE ${updTable} (id BIGINT)`);
const seed = async (values, table = delTable) => {
  const r = await post("/v1/sql", {sql:`INSERT INTO ${table} VALUES ${values}`, operation_id:uuid7()}, admin);
  assert.equal(r.status, 200);
  await r.arrayBuffer();
};
await seed("(1),(1),(2),(3)");
await seed("(1000)", updTable);
const update = `UPDATE ${updTable} SET id = id + 100 WHERE id >= 1000`;
const updateId = uuid7();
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
    "UPDATE ON TABLE " + updTable, "SELECT ON TABLE " + updTable,
    "DELETE ON TABLE " + delTable, "SELECT ON TABLE " + delTable, "SELECT ON TABLE " + src].map(g => g + " TO ROLE MCP_WRITER")]) await command("GRANT " + grant);
const mergeTable = db + ".MCP_MERGE";
await command(`CREATE TABLE ${mergeTable} (id BIGINT)`);
for (const priv of ["SELECT","INSERT","UPDATE","DELETE"])
  await command(`GRANT ${priv} ON TABLE ${mergeTable} TO ROLE MCP_WRITER`);
const overwrite = `INSERT OVERWRITE INTO ${mergeTable} SELECT 1`;
const merge = `MERGE INTO ${mergeTable} t USING (SELECT 1 AS id) s ON t.id=s.id WHEN MATCHED THEN UPDATE SET id=t.id+1`;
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
async function affected(sql, operation_id, expected, action = "deleted") {
  const r = await post("/v1/sql", {sql, operation_id}, writer);
  assert.equal(r.status, 200);
  assert.equal(r.headers.get("x-shirokuma-operation-id"), operation_id);
  assert.ok(r.headers.get("x-shirokuma-query-id"));
  const table = tableFromIPC(new Uint8Array(await r.arrayBuffer()));
  assert.equal(table.schema.fields[0].name, "number of rows " + action);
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
    if (!scopes.includes("sql:write")) {
      await command("GRANT SELECT ON VIEW " + db + ".PF_READ TO ROLE MCP_WRITER");
      const marker = await run({sql:"SELECT 'mcp-private' AS MCP_AUDIT FROM " + db + ".PF_READ"});
      assert.deepEqual(marker.body.rows, [["mcp-private"]]);
      const history = await run({sql:"SELECT USER_NAME, ROUTE, PROFILE, BYTES_SCANNED, QUERY_TEXT " +
        "FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY()) WHERE QUERY_TEXT LIKE '%MCP_AUDIT%'"});
      assert.equal(history.body.rows.length, 1);
      const [user, route, profile, bytes] = history.body.rows[0];
      assert.equal(user, "MCP_USER");
      assert.equal(route, "MCP");
      assert.equal(bytes, null);
      assert.ok(JSON.parse(profile).nodes.some(n => n.op === "Protected"));
      assert.doesNotMatch(JSON.stringify(history.body.rows), /owners|private-mask|mcp-private|PF_SOURCE|IcebergTableScan/i);
      assert.equal((await run({sql:"SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY"})).body.code, "OBJECT_NOT_FOUND");
      console.log("OK: " + base + " MCP history, private profile and ACCOUNT_USAGE denial");
    }
    const result = await run({sql:query, operation_id:id});
    if (!scopes.includes("sql:write")) {
      assert.equal(result.body.code, "INSUFFICIENT_PRIVILEGES");
      for (const sql of [overwrite,merge])
        assert.equal((await run({sql, operation_id:uuid7()})).body.code, "INSUFFICIENT_PRIVILEGES");
      assert.equal((await run({sql:update, operation_id:updateId})).body.code, "INSUFFICIENT_PRIVILEGES");
      assert.equal((await run({sql:remove, operation_id:removeId})).body.code, "INSUFFICIENT_PRIVILEGES");
      continue;
    }
    assert.deepEqual(result.body.rows, [[3]], JSON.stringify(result.body));
    const overId = uuid7(), mergeId = uuid7();
    await affected(overwrite, overId, 1, "inserted");
    assert.deepEqual((await run({sql:merge, operation_id:mergeId})).body.rows, [[0,1,0]]);
    assert.deepEqual((await run({sql:overwrite, operation_id:overId})).body.rows, [[1]]);
    const merged = await insert(mergeId,merge);
    assert.equal(merged.status,200);
    const counts = tableFromIPC(new Uint8Array(await merged.arrayBuffer()));
    assert.equal(counts.getChildAt(1).get(0),1n);
    assert.deepEqual((await run({sql:`SELECT id FROM ${mergeTable}`})).body.rows,[[2]]);
    console.log(`OK: ${base} MERGE and INSERT OVERWRITE SQL/MCP cross-replay and scope checks`);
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
    const updated = await run({sql:update, operation_id:updateId});
    assert.deepEqual(updated.body.rows, [[1]], JSON.stringify(updated.body));
    assert.equal(updated.body.columns[0].name, "number of rows updated");
    const later = {sql:`UPDATE ${updTable} SET id = id + 50`, operation_id:uuid7()};
    await affected(later.sql, later.operation_id, 1, "updated");
    await affected(update, updateId, 1, "updated");
    assert.deepEqual((await run(later)).body.rows, [[1]]);
    const current = async () => (await run({sql:`SELECT id FROM ${updTable}`})).body.rows;
    assert.deepEqual(await current(), [[1150]]);
    for (const privilege of ["UPDATE", "SELECT"]) {
      await command(`REVOKE ${privilege} ON TABLE ${updTable} FROM ROLE MCP_WRITER`);
      for (const args of [later, {sql:later.sql, operation_id:uuid7()},
        {sql:update, operation_id:updateId}, {sql:`UPDATE ${updTable} SET id = 0 WHERE id > 0`, operation_id:uuid7()}]) {
        const denied = await run(args);
        assert.ok(denied.isError && ["INSUFFICIENT_PRIVILEGES","OBJECT_NOT_FOUND"].includes(denied.body.code), JSON.stringify(denied.body));
      }
      if (privilege === "SELECT") await affected(`UPDATE ${updTable} SET id = 42`, uuid7(), 1, "updated");
      await command(`GRANT ${privilege} ON TABLE ${updTable} TO ROLE MCP_WRITER`);
    }
    await affected(update, updateId, 1, "updated");
    assert.deepEqual(await current(), [[42]]);
    console.log(`OK: ${base} UPDATE SQL/MCP replay in both directions, grants, later value preserved`);
    const removed = await run({sql:remove, operation_id:removeId});
    assert.deepEqual(removed.body.rows, [[2]]);
    assert.equal(removed.body.columns[0].name, "number of rows deleted");
    await seed("(1)");
    await affected(remove, removeId, 2);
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
    await affected(all.sql, all.operation_id, 3);
    await seed("(9)");
    assert.deepEqual((await run(all)).body.rows, [[3]]);
    await command(`GRANT SELECT ON TABLE ${delTable} TO ROLE MCP_WRITER`);
    const remaining = await run({sql:`SELECT id FROM ${delTable}`});
    assert.deepEqual(remaining.body.rows, [[9]]);
    console.log(`OK: ${base} DELETE SQL/MCP replay in both directions, grants, later row preserved`);
  } finally { await client.close(); }
}
assert.equal((await (await insert(crypto.randomUUID())).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(uuid7(), query.replace("INSERT INTO","INSERT OVERWRITE INTO"))).json()).code, "INSUFFICIENT_PRIVILEGES");
assert.equal((await (await insert(crypto.randomUUID(), remove)).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(crypto.randomUUID(), update)).json()).code, "INVALID_PARAMETER_VALUE");
assert.equal((await (await insert(uuid7(), `UPDATE ${updTable} SET id = 0 FROM ${src}`)).json()).code, "FEATURE_NOT_SUPPORTED");
// Supported equijoins lower to MERGE and return Arrow row counts.
await seed("(42)");
await affected(`UPDATE ${updTable} t SET id=s.id-33 FROM ${delTable} s WHERE t.id=s.id`, uuid7(), 1, "affected");
await affected(`DELETE FROM ${delTable} t USING ${updTable} s WHERE t.id=s.id`, uuid7(), 1, "affected");
// The ordinary warehouse route also rewrites rows with their physical IDs.
const direct = await post("/v1/sql", {sql:`UPDATE ${updTable} SET id = id + 1`}, admin);
assert.equal(direct.status, 200, direct.ok ? undefined : await direct.text());
assert.equal(tableFromIPC(new Uint8Array(await direct.arrayBuffer())).getChildAt(0).get(0), 1n);
const ordinaryUpdate = await post("/v1/sql", {sql:`UPDATE ${src} SET id = 0 WHERE id < 0`}, admin);
assert.equal(ordinaryUpdate.status, 200, ordinaryUpdate.ok ? undefined : await ordinaryUpdate.text());
assert.equal(tableFromIPC(new Uint8Array(await ordinaryUpdate.arrayBuffer())).getChildAt(0).get(0), 0n);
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
await checkMcpTools(command, cookie, async sql => {
  const res = await post("/v1/sql", {sql}, admin);
  assert.equal(res.status, 200);
  await res.arrayBuffer();
  const query = res.headers.get("x-shirokuma-query-id");
  assert.ok(query);
  return query;
});
