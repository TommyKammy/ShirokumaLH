// Use the real SDK and OAuth endpoints. The SQL administrator only sets up the
// owner role; the client issues the DDL, GRANT and REVOKE under test.
import assert from "node:assert/strict";
import { uuid7 } from "../../src/core/wasm";
import { BASE_URL as base } from "../base-url";
import { OAuthClient, mcpClient, toolJson } from "../oauth";

export async function checkMcpTools(command, cookie, adminQuery) {
  const database = "INSERT_CONTRACT_DB", schema = "S", table = "MCP_TOOLS";
  const path = [database, schema, table];
  const qualified = path.join(".");
  const read = "SELECT ID FROM " + qualified + " ORDER BY ID";
  const desc = {kind: "table", name: path};
  const list = {kind: "table", database, schema};
  await command("CREATE ROLE MCP_OWNER");
  for (const grant of ["USAGE ON DATABASE " + database, "USAGE ON SCHEMA " + database + ".S",
    "USAGE ON WAREHOUSE INSERT_CONTRACT", "CREATE TABLE ON SCHEMA " + database + ".S"]) {
    await command("GRANT " + grant + " TO ROLE MCP_OWNER");
  }
  await command("GRANT ROLE MCP_OWNER TO USER MCP_USER");
  const oauth = new OAuthClient(fetch, base + "/mcp");
  const tokens = await oauth.login(cookie, "openid sql:read sql:write sql:admin");
  const client = await mcpClient(fetch, tokens);
  const call = async (name, args) => toolJson(await client.callTool({ name, arguments: args }));
  async function ok(name, args) {
    const result = await call(name, args);
    assert.equal(result.isError, false, name + " " + result.body.code + " " + result.body.message);
    return result.body;
  }
  const run = sql => ok("run_sql", {sql});
  const write = sql => ok("run_sql", {sql, operation_id: uuid7()});
  const checkList = async expected => {
    const result = await ok("list_objects", list);
    const index = result.columns.findIndex(c => c.name === "name");
    assert.equal(result.rows.some(r => r[index] === table), expected);
    return result.query_id;
  };
  try {
    assert.deepEqual((await client.listTools()).tools.map(t => t.name).sort(),
      ["describe_object", "explain", "list_objects", "query_history", "run_sql", "whoami"]);
    assert.equal((await ok("whoami", {})).user, "MCP_USER");
    await run("USE SECONDARY ROLES NONE");
    await run("USE ROLE MCP_OWNER");
    await run("USE WAREHOUSE INSERT_CONTRACT");
    await write("CREATE TABLE " + qualified + " (ID BIGINT)");
    const values = Array.from({ length: 1001 }, (_, n) => "(" + n + ")").join(",");
    await write("INSERT INTO " + qualified + " VALUES " + values);
    await write("GRANT SELECT ON TABLE " + qualified + " TO ROLE MCP_WRITER");
    await run("USE ROLE MCP_WRITER");

    const queries = [await checkList(true)];
    const description = await ok("describe_object", desc);
    assert.equal(description.rows[0][0], "ID");
    queries.push(description.query_id);
    const plan = await ok("explain", {sql: read});
    const json = await ok("explain", {sql: read, format: "json"});
    assert.ok(plan.rows.length > 0);
    assert.deepEqual(JSON.parse(json.rows[0][0]).plan, plan.rows.map(r => r[0]));
    queries.push(plan.query_id, json.query_id);
    const protectedView = await ok("explain", {sql: "SELECT * FROM " + database + ".S.PF_READ"});
    assert.match(JSON.stringify(protectedView.rows), /policy applied/i);
    assert.doesNotMatch(JSON.stringify(protectedView.rows), /private-mask|PF_SOURCE|PF_REDACT|PF_VISIBLE|IcebergTableScan/i);
    const masked = await run("SELECT ID, PAYLOAD FROM " + database + ".S.PF_READ");
    assert.deepEqual(masked.rows, [[1, "masked"]]);
    queries.push(masked.query_id);
    const rows = await run(read);
    assert.equal(rows.truncated, true);
    assert.equal(rows.rows.length, 1000);
    assert.deepEqual(rows.rows[999], [999]);
    queries.push(rows.query_id);
    const wide = await run("SELECT " + Array.from({length: 65}, (_, i) => i + " AS C" + i).join(","));
    assert.equal(wide.truncated, true);
    assert.equal(wide.columns.length, 64);
    assert.equal(wide.rows[0].length, 64);
    assert.equal(wide.rows[0][63], 63);
    console.log("OK:", base, "MCP six tools, SHOW, DESCRIBE, text/JSON plans, secure view, 1000 rows and 64 columns");

    const other = await adminQuery("SELECT 'hidden-value' AS MONITORED");
    const control = await adminQuery("SHOW ROLES");
    const first = await ok("query_history", {limit: 1});
    assert.equal(first.rows.length, 1);
    queries.push(first.query_id);
    const history = await ok("query_history", {});
    const col = name => history.columns.findIndex(c => c.name.toUpperCase() === name);
    assert.ok(history.rows.every(r => r[col("USER_NAME")] === "MCP_USER"));
    assert.doesNotMatch(JSON.stringify(history.rows), /private-mask|mcp-private|PF_SOURCE/i);
    for (const id of queries) {
      assert.ok(id);
      const row = history.rows.find(r => r[col("QUERY_ID")] === id);
      assert.ok(row, "missing audit entry for " + id);
      assert.equal(row[col("ROUTE")], "MCP");
      assert.equal(row[col("EXECUTION_STATUS")], "SUCCESS");
    }

    console.log("OK:", base, "MCP masked SELECT and matching audit ID");
    // The administrator selected this warehouse for both statements. Only the
    // query actually executed on it becomes visible to the warehouse monitor.
    await command("GRANT MONITOR ON WAREHOUSE INSERT_CONTRACT TO ROLE MCP_WRITER");
    const monitored = await ok("query_history", {});
    const visible = monitored.rows.find(r => r[col("QUERY_ID")] === other);
    assert.ok(visible);
    assert.doesNotMatch(visible[col("QUERY_TEXT")], /hidden-value/);
    assert.ok(!monitored.rows.some(r => r[col("QUERY_ID")] === control));
    await command("REVOKE MONITOR ON WAREHOUSE INSERT_CONTRACT FROM ROLE MCP_WRITER");
    const restricted = await ok("query_history", {});
    assert.ok(!restricted.rows.some(r => r[col("QUERY_ID")] === other));
    console.log("OK:", base, "MCP history monitor grant, execution destination, redaction and revocation");

    await run("USE ROLE MCP_OWNER");
    await write("REVOKE SELECT ON TABLE " + qualified + " FROM ROLE MCP_WRITER");
    await run("USE ROLE MCP_WRITER");
    await checkList(false);
    for (const [tool, args] of [["describe_object", desc], ["explain", {sql:read}], ["run_sql", {sql:read}]]) {
      const denied = await call(tool, args);
      assert.ok(denied.isError && ["OBJECT_NOT_FOUND","INSUFFICIENT_PRIVILEGES"].includes(denied.body.code), tool);
    }
    console.log("OK:", base, "MCP role switch, DDL, DCL, visible history, MCP audit IDs and revocation");
  } finally {
    await client.close();
  }
}
