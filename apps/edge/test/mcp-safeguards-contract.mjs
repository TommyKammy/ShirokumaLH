#!/usr/bin/env node
// Local-only 2-25 MCP safeguards contract for scripts/ai-sql-contracts.sh.
// Crosses the real OAuth provider and MCP SDK on each edge target with the
// shared local mock, engine and mock database setup from the AI SQL suite.
// No external calls, no real AI, synthetic inputs only.
import { Buffer } from "node:buffer";
import { randomBytes } from "node:crypto";
import { tableFromIPC } from "apache-arrow";
import { uuid7 } from "../src/core/wasm";
import { BASE_URL as base } from "./base-url";
import { OAuthClient, mcpClient } from "./oauth";

const MAX_ROWS = 1000;
const MAX_COLUMNS = 64;
const MAX_TOOL_BYTES = 262_144;
const ROUTE_ID = "ai-sql-route";
const ROUTE_VERSION = "ai-sql-v1";
const HUGE_UTF8_MARKER = "__AI_SQL_HUGE_UTF8__";
const HUGE_PREFIX_CHAR = "あ";
const HUGE_PREFIX_REPEAT = 2000;
const HUGE_PREFIX_TEXT = HUGE_PREFIX_CHAR.repeat(HUGE_PREFIX_REPEAT);
const TOOL_NAMES = ["describe_object", "explain", "list_objects", "query_history", "run_sql", "whoami"];

function parseArgs(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (!arg.startsWith("--")) continue;
    const key = arg.slice(2);
    const value = argv[i + 1];
    if (value === undefined || value.startsWith("--")) {
      out[key] = true;
    } else {
      out[key] = value;
      i++;
    }
  }
  return out;
}

function syntheticJson(value) {
  return JSON.stringify(value, (_key, item) => (typeof item === "bigint" ? item.toString() : item));
}

function check(condition, message, detail) {
  if (!condition) {
    throw new Error(detail === undefined ? message : `${message} detail=${syntheticJson(detail)}`);
  }
}

function plain(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function tableRows(table) {
  const fields = table.schema.fields;
  const vectors = fields.map((_, index) => table.getChildAt(index));
  return Array.from({ length: table.numRows }, (_, rowIndex) =>
    fields.map((field, columnIndex) => {
      const value = vectors[columnIndex]?.get(rowIndex);
      if (value === null || value === undefined) return null;
      if (typeof value === "bigint") return Number.isSafeInteger(Number(value)) ? Number(value) : value.toString();
      if (value instanceof Date) return value.toISOString();
      return value;
    }),
  );
}

async function runSuite(args) {
  const target = typeof args.target === "string" ? args.target : "";
  const port = Number(args.port);
  const mockPort = Number(args["mock-port"]);
  if (target !== "workers" && target !== "native") {
    throw new Error("mcp-safeguards-contract: --target must be workers or native");
  }
  if (!Number.isInteger(port) || port <= 0 || !Number.isInteger(mockPort) || mockPort <= 0) {
    throw new Error("mcp-safeguards-contract: --port and --mock-port are required");
  }
  const origin = `http://127.0.0.1:${port}`;
  const configuredBase = base.replace(/\/$/, "");
  if (configuredBase !== origin) {
    throw new Error(
      `mcp-safeguards-contract: SHIROKUMA_EDGE_URL must be ${origin} for this run (got ${configuredBase})`,
    );
  }
  const mockOrigin = `http://127.0.0.1:${mockPort}`;

  async function post(path, body, token, label) {
    const headers = { origin, "content-type": "application/json" };
    if (typeof token === "string") headers.authorization = "Bearer " + token;
    let response;
    try {
      response = await fetch(origin + path, {
        method: "POST",
        headers,
        body: JSON.stringify(body),
      });
    } catch {
      throw new Error(`${label}: NETWORK_ERROR`);
    }
    if (!response.ok) {
      let code = `HTTP_${response.status}`;
      try {
        const parsed = await response.json();
        if (typeof parsed?.code === "string") code = parsed.code;
        else if (typeof parsed?.error === "string") code = parsed.error;
      } catch {
        // Keep the generic status code.
      }
      throw new Error(`${label}: ${code}`);
    }
    return response;
  }

  async function httpSql(token, statement, label) {
    const response = await post("/v1/sql", { sql: statement }, token, label);
    const queryId = response.headers.get("x-shirokuma-query-id");
    const contentType = response.headers.get("content-type") ?? "";
    if (contentType.includes("application/json")) {
      let payload;
      try {
        payload = await response.json();
      } catch {
        throw new Error(`${label}: INVALID_JSON_RESPONSE`);
      }
      if (!Array.isArray(payload?.rows)) throw new Error(`${label}: INVALID_JSON_RESPONSE`);
      const columns = Array.isArray(payload.columns)
        ? payload.columns.map((column) => (typeof column === "string" ? column : String(column?.name ?? "")))
        : [];
      return { columns, rows: payload.rows, queryId };
    }
    let table;
    try {
      table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
    } catch {
      throw new Error(`${label}: INVALID_ARROW_RESPONSE`);
    }
    return {
      columns: table.schema.fields.map((field) => String(field.name)),
      rows: tableRows(table),
      queryId,
    };
  }

  async function stats() {
    let lastError = new Error(`${target}: mock stats unavailable`);
    for (let attempt = 0; attempt < 5; attempt++) {
      let response;
      try {
        response = await fetch(mockOrigin + "/__stats");
      } catch {
        lastError = new Error(`${target}: mock stats NETWORK_ERROR`);
        await sleep(100 * (attempt + 1));
        continue;
      }
      if (!response.ok) {
        lastError = new Error(`${target}: mock stats HTTP_${response.status}`);
        if (response.body) await response.body.cancel().catch(() => undefined);
        await sleep(100 * (attempt + 1));
        continue;
      }
      try {
        return await response.json();
      } catch {
        lastError = new Error(`${target}: mock stats INVALID_RESPONSE`);
        await sleep(100 * (attempt + 1));
      }
    }
    throw lastError;
  }

  function checkStatsClean(value) {
    check(value.unauthorized === 0, `${target}: mock saw unauthorized requests`, value.unauthorized);
    check(value.bad === 0, `${target}: mock saw malformed requests`, value.bad);
    check(value.requests === value.valid, `${target}: mock request accounting mismatch`, {
      requests: value.requests,
      valid: value.valid,
    });
  }

  function checkNoMockSend(label, before, after) {
    checkStatsClean(after);
    check(after.requests === before.requests, `${label}: mock request was sent`, {
      before: before.requests,
      after: after.requests,
    });
    check(after.totalRows === before.totalRows, `${label}: mock input rows were sent`, {
      before: before.totalRows,
      after: after.totalRows,
    });
    check(after.payloads.length === before.payloads.length, `${label}: mock payload was logged`);
  }

  function checkMockSend(label, before, after, expectedBatches, expectedRows) {
    checkStatsClean(after);
    check(after.requests - before.requests === expectedBatches, `${label}: unexpected mock request count`, {
      before: before.requests,
      after: after.requests,
      expectedBatches,
    });
    check(after.totalRows - before.totalRows === expectedRows, `${label}: unexpected mock input row count`, {
      before: before.totalRows,
      after: after.totalRows,
      expectedRows,
    });
    check(
      after.payloads.length - before.payloads.length === expectedBatches,
      `${label}: unexpected mock payload count`,
      {
        before: before.payloads.length,
        after: after.payloads.length,
        expectedBatches,
      },
    );
    return after.payloads.slice(before.payloads.length);
  }

  async function callTool(client, name, toolArgs, label) {
    let raw;
    try {
      raw = await client.callTool({ name, arguments: toolArgs });
    } catch (error) {
      throw new Error(`${label}: MCP call failed: ${error instanceof Error ? error.message : String(error)}`);
    }
    const first = Array.isArray(raw?.content) ? raw.content[0] : undefined;
    check(first?.type === "text" && typeof first.text === "string", `${label}: missing content[0].text`);
    const text = first.text;
    const bytes = Buffer.byteLength(text, "utf8");
    let body;
    try {
      body = JSON.parse(text);
    } catch {
      throw new Error(`${label}: content[0].text is not JSON`);
    }
    check(plain(body), `${label}: tool JSON is not an object`);
    return { raw, text, bytes, isError: raw?.isError === true, body };
  }

  async function callOk(client, name, toolArgs, label) {
    const result = await callTool(client, name, toolArgs, label);
    check(!result.isError, `${label}: unexpected tool error`, {
      code: result.body?.code ?? null,
      bytes: result.bytes,
    });
    check(result.bytes <= MAX_TOOL_BYTES, `${label}: tool text exceeds byte limit`, {
      bytes: result.bytes,
      limit: MAX_TOOL_BYTES,
    });
    return result;
  }

  async function callError(client, name, toolArgs, label, pattern) {
    const result = await callTool(client, name, toolArgs, label);
    check(result.isError, `${label}: expected tool error`, {
      code: result.body?.code ?? null,
      bytes: result.bytes,
    });
    const code = typeof result.body.code === "string" ? result.body.code : "UNKNOWN";
    check(pattern.test(code), `${label}: unexpected error code`, {
      actual: code,
      expected: String(pattern),
    });
    check(result.bytes <= MAX_TOOL_BYTES, `${label}: error text exceeds byte limit`, {
      bytes: result.bytes,
      limit: MAX_TOOL_BYTES,
    });
    return result;
  }

  async function runOk(client, toolArgs, label) {
    const result = await callOk(client, "run_sql", toolArgs, label);
    check(
      typeof result.body.query_id === "string" && result.body.query_id.length > 0,
      `${label}: missing query_id`,
      { keys: Object.keys(result.body) },
    );
    return result;
  }

  async function prepareSession(client, label) {
    await runOk(client, { sql: "USE SECONDARY ROLES NONE" }, `${label}-use-secondary`);
    await runOk(client, { sql: `USE ROLE ${ROLE}` }, `${label}-use-role`);
    await runOk(client, { sql: `USE WAREHOUSE ${WH}` }, `${label}-use-warehouse`);
    await runOk(client, { sql: `USE SCHEMA ${DB}.S` }, `${label}-use-schema`);
  }

  async function runSqlNoMockSend(client, toolArgs, label, pattern) {
    const before = await stats();
    const result = await callError(client, "run_sql", toolArgs, label, pattern);
    const after = await stats();
    checkNoMockSend(label, before, after);
    return result;
  }

  async function waitForQueryAudit(queryId, expectedUser, label) {
    const started = Date.now();
    for (;;) {
      const history = await adminSql(
        `SELECT QUERY_ID, ROUTE, USER_NAME, EXECUTION_STATUS FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY()) ` +
          `WHERE QUERY_ID = '${queryId}'`,
        `${label}-history`,
      );
      if (history.rows.length > 0) {
        check(history.rows.length === 1, `${label}: duplicate query history rows`, { count: history.rows.length });
        const index = new Map(history.columns.map((name, column) => [name.toUpperCase(), column]));
        const row = history.rows[0];
        const route = row[index.get("ROUTE")];
        const user = row[index.get("USER_NAME")];
        const status = row[index.get("EXECUTION_STATUS")];
        check(route === "MCP", `${label}: expected MCP audit route`, { actual: route ?? null });
        check(user === expectedUser, `${label}: unexpected audit user`, { actual: user ?? null, expected: expectedUser });
        check(status === "SUCCESS", `${label}: unexpected audit status`, { actual: status ?? null });
        return;
      }
      if (Date.now() - started > 10_000) throw new Error(`${label}: query history row missing`);
      await sleep(100);
    }
  }

  const runId = randomBytes(6).toString("hex").toUpperCase();
  const WH = `MCP25_WH_${runId}`;
  const DB = `MCP25_DB_${runId}`;
  const SCHEMA_PATH = `${DB}.S`;
  const ROLE = `MCP25_ROLE_${runId}`;
  const ACCOUNT_USER = `MCP25_U_${runId}`;
  const MODEL = `MCP25_CHAT_${runId}`;
  const STREAM_NAME = "MCP25_STREAM";
  const TASK_NAME = "MCP25_TASK";
  const TAG_NAME = "MCP25_TAG";
  const MASK_NAME = "MCP25_MASK";

  const adminResponse = await post("/v1/sessions", { user: "ADMIN" }, undefined, "admin-login");
  const adminSession = await adminResponse.json().catch(() => null);
  check(
    typeof adminSession?.token === "string" && adminSession.token.length > 0,
    "admin-login: invalid session response",
  );
  const adminToken = adminSession.token;
  const adminSql = (statement, label) => httpSql(adminToken, statement, label);

  await adminSql("USE ROLE ACCOUNTADMIN", "setup#role");
  await adminSql("USE SECONDARY ROLES NONE", "setup#secondary");
  await adminSql(`CREATE WAREHOUSE ${WH}`, "setup#warehouse");
  await adminSql(`USE WAREHOUSE ${WH}`, "setup#use-warehouse");
  await adminSql(`CREATE DATABASE ${DB}`, "setup#database");
  await adminSql(`CREATE SCHEMA ${SCHEMA_PATH}`, "setup#schema");
  await adminSql(`USE SCHEMA ${SCHEMA_PATH}`, "setup#use-schema");
  await adminSql("GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN", "setup#ai-model-grant");
  await adminSql(
    `CREATE AI MODEL ${MODEL} MODEL_NAME = 'sql-chat' PURPOSES = (COMPLETE, CLASSIFY, EXTRACT, SUMMARIZE, SENTIMENT, TRANSLATE)`,
    "setup#ai-model",
  );
  await adminSql("ALTER ACCOUNT SET AI_ENABLED=TRUE", "setup#ai-enabled");
  await adminSql("ALTER ACCOUNT SET AI_DATA_SCOPE='MASKED_DATA'", "setup#ai-scope");
  await adminSql(`CREATE TABLE ${SCHEMA_PATH}.MCP_AI_T (id BIGINT, note VARCHAR)`, "setup#ai-table");
  await adminSql(
    `INSERT INTO ${SCHEMA_PATH}.MCP_AI_T VALUES (1,'mcp-synthetic-alpha'),(2,'mcp-synthetic-beta')`,
    "setup#ai-rows",
  );
  await adminSql(`CREATE TABLE ${SCHEMA_PATH}.MCP_DIGITS (d BIGINT)`, "setup#digits-table");
  await adminSql(
    `INSERT INTO ${SCHEMA_PATH}.MCP_DIGITS VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)`,
    "setup#digits-rows",
  );
  await adminSql(`CREATE TABLE ${SCHEMA_PATH}.MCP_MANY (id BIGINT)`, "setup#many-table");
  await adminSql(
    `INSERT INTO ${SCHEMA_PATH}.MCP_MANY VALUES ${Array.from({ length: 1001 }, (_, index) => `(${index})`).join(",")}`,
    "setup#many-rows",
  );
  await adminSql(`CREATE TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC (id BIGINT)`, "setup#stream-src");
  await adminSql(`INSERT INTO ${SCHEMA_PATH}.MCP_STREAM_SRC VALUES (1)`, "setup#stream-src-row");
  await adminSql(`CREATE TABLE ${SCHEMA_PATH}.MCP_TASK_DST (id BIGINT)`, "setup#task-dst");
  await adminSql(
    `CREATE MASKING POLICY ${SCHEMA_PATH}.${MASK_NAME} AS (v VARCHAR) RETURNS VARCHAR -> ` +
      "CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE '***' END",
    "setup#masking-policy",
  );
  await adminSql(`CREATE ROLE ${ROLE}`, "setup#role-create");

  const grants = [
    `GRANT USAGE ON WAREHOUSE ${WH} TO ROLE ${ROLE}`,
    `GRANT USAGE ON DATABASE ${DB} TO ROLE ${ROLE}`,
    `GRANT USAGE ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`,
    `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_AI_T TO ROLE ${ROLE}`,
    `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_DIGITS TO ROLE ${ROLE}`,
    `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_MANY TO ROLE ${ROLE}`,
    `GRANT USAGE ON AI MODEL ${MODEL} TO ROLE ${ROLE}`,
    `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC TO ROLE ${ROLE}`,
    `GRANT INSERT ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC TO ROLE ${ROLE}`,
    `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_TASK_DST TO ROLE ${ROLE}`,
    `GRANT INSERT ON TABLE ${SCHEMA_PATH}.MCP_TASK_DST TO ROLE ${ROLE}`,
    `GRANT CREATE TABLE ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`,
    `GRANT CREATE STREAM ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`,
    `GRANT CREATE TASK ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`,
    `GRANT CREATE TAG ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`,
    `GRANT EXECUTE TASK ON ACCOUNT TO ROLE ${ROLE}`,
    `GRANT APPLY ON MASKING POLICY ${SCHEMA_PATH}.${MASK_NAME} TO ROLE ${ROLE}`,
  ];
  for (let index = 0; index < grants.length; index++) {
    await adminSql(grants[index], `setup#grant-${index + 1}`);
  }

  const password = `mcp25-${runId}-${randomBytes(12).toString("hex")}`;
  const email = `mcp25-${target}-${runId.toLowerCase()}@example.com`;
  let signupResponse;
  try {
    signupResponse = await fetch(origin + "/api/auth/sign-up/email", {
      method: "POST",
      headers: { origin, "content-type": "application/json" },
      body: JSON.stringify({ name: ACCOUNT_USER, email, password }),
    });
  } catch {
    throw new Error("oauth-signup: NETWORK_ERROR");
  }
  if (!signupResponse.ok) {
    throw new Error(`oauth-signup: HTTP_${signupResponse.status}`);
  }
  const signupPayload = await signupResponse.json().catch(() => null);
  check(
    typeof signupPayload?.user?.id === "string" && signupPayload.user.id.length > 0,
    "oauth-signup: missing user id",
  );
  const cookie = signupResponse.headers
    .getSetCookie()
    .map((value) => value.split(";")[0])
    .join("; ");
  check(cookie.length > 0, "oauth-signup: missing session cookie");

  const devUserResponse = await post(
    "/v1/dev/users",
    {
      name: ACCOUNT_USER,
      subject: signupPayload.user.id,
      no_secondary_roles: true,
      default_role: ROLE,
    },
    adminToken,
    "oauth-dev-user",
  );
  const devUserPayload = await devUserResponse.json().catch(() => null);
  check(devUserPayload?.created === ACCOUNT_USER, "oauth-dev-user: unexpected response");
  await adminSql(`GRANT ROLE ${ROLE} TO USER ${ACCOUNT_USER}`, "setup#grant-role-user");

  async function withOAuth(scopes, label, fn) {
    const oauth = new OAuthClient(fetch, origin + "/mcp");
    const tokens = await oauth.login(cookie, scopes);
    check(
      typeof tokens?.access_token === "string" && tokens.access_token.length > 0,
      `${label}: missing access token`,
    );
    const client = await mcpClient(fetch, tokens);
    try {
      return await fn(client, tokens);
    } finally {
      await client.close();
    }
  }

  const aiQuery = `SELECT id, AI_COMPLETE('${MODEL}', note) AS completion FROM ${SCHEMA_PATH}.MCP_AI_T ORDER BY id`;

  // Without sql:egress, AI SELECT is rejected before any provider request,
  // even if sql:admin and sql:write are present.
  for (const [label, scopes] of [
    ["mcp-ai-no-egress-read", "openid sql:read"],
    ["mcp-ai-no-egress-admin-write", "openid sql:read sql:write sql:admin"],
  ]) {
    await withOAuth(scopes, label, async (client) => {
      await prepareSession(client, label);
      const before = await stats();
      await callError(client, "run_sql", { sql: aiQuery }, label, /^INSUFFICIENT_PRIVILEGES$/);
      const after = await stats();
      checkNoMockSend(label, before, after);
    });
  }

  // With sql:egress, the same SELECT reaches the local mock and records MCP
  // as the AI_USAGE_HISTORY caller. Egress alone does not grant model or data access.
  await withOAuth("openid sql:read sql:egress", "mcp-ai-egress", async (client) => {
    const label = "mcp-ai-egress";
    const tools = await client.listTools();
    check(
      JSON.stringify(tools.tools.map((tool) => tool.name).sort()) === JSON.stringify(TOOL_NAMES),
      `${label}: unexpected tool list`,
      { tools: tools.tools.map((tool) => tool.name) },
    );
    const me = await callOk(client, "whoami", {}, `${label}-whoami`);
    check(me.body.user === ACCOUNT_USER, `${label}: unexpected whoami user`, { actual: me.body.user ?? null });
    check(Array.isArray(me.body.scopes) && me.body.scopes.includes("sql:egress"), `${label}: missing egress scope`);
    check(
      Array.isArray(me.body.capabilities) &&
        me.body.capabilities.includes("read") &&
        me.body.capabilities.includes("egress"),
      `${label}: missing read/egress capability`,
      { capabilities: me.body.capabilities },
    );
    await prepareSession(client, label);

    const before = await stats();
    const allowed = await runOk(client, { sql: aiQuery }, `${label}-allowed`);
    const after = await stats();
    const payloads = checkMockSend(`${label}-allowed`, before, after, 1, 2);
    check(
      JSON.stringify(allowed.body.rows) ===
        JSON.stringify([
          [1, "C:mcp-synthetic-alpha"],
          [2, "C:mcp-synthetic-beta"],
        ]),
      `${label}-allowed: unexpected result rows`,
      { rows: allowed.body.rows },
    );
    const payload = payloads[0];
    check(payload?.purpose === "COMPLETE", `${label}-allowed: unexpected mock purpose`, { purpose: payload?.purpose });
    check(payload?.rows?.length === 2, `${label}-allowed: unexpected mock row count`, {
      count: payload?.rows?.length,
    });
    check(
      JSON.stringify(payload.rows.map((row) => ({ id: row.id, args: row.args }))) ===
        JSON.stringify([
          { id: 0, args: ["mcp-synthetic-alpha"] },
          { id: 1, args: ["mcp-synthetic-beta"] },
        ]),
      `${label}-allowed: exact mock payload mismatch`,
    );

    const usage = await adminSql("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY", `${label}-usage`);
    const usageIndex = new Map(usage.columns.map((name, column) => [name.toUpperCase(), column]));
    const usageRows = usage.rows.map((values) => {
      const row = {};
      for (const [name, column] of usageIndex) row[name] = values[column];
      return row;
    });
    check(
      !JSON.stringify(usageRows).includes("mcp-synthetic-alpha") &&
        !JSON.stringify(usageRows).includes("mcp-synthetic-beta"),
      `${label}-usage: synthetic inputs leaked into AI_USAGE_HISTORY`,
    );
    const queryId = allowed.body.query_id.toLowerCase();
    const aiRows = usageRows.filter(
      (row) => String(row.QUERY_ID ?? "").toLowerCase() === queryId && row.PURPOSE === "COMPLETE",
    );
    check(aiRows.length === 1, `${label}-usage: missing MCP AI usage row`, { count: aiRows.length, queryId });
    check(aiRows[0].CALLER === "MCP", `${label}-usage: expected MCP caller`, { actual: aiRows[0].CALLER });
    check(aiRows[0].STATE === "SUCCEEDED", `${label}-usage: expected SUCCEEDED state`, {
      actual: aiRows[0].STATE,
    });
    check(aiRows[0].MODEL_ID !== null && aiRows[0].MODEL_ID !== undefined, `${label}-usage: missing model id`);
    check(aiRows[0].ROUTE === ROUTE_ID, `${label}-usage: unexpected route id`, { actual: aiRows[0].ROUTE });
    check(aiRows[0].PRICING_VERSION === ROUTE_VERSION, `${label}-usage: unexpected pricing version`, {
      actual: aiRows[0].PRICING_VERSION,
    });
    await waitForQueryAudit(allowed.body.query_id, ACCOUNT_USER, `${label}-audit`);

    // Egress does not replace model USAGE.
    await adminSql(`REVOKE USAGE ON AI MODEL ${MODEL} FROM ROLE ${ROLE}`, `${label}-revoke-model`);
    await runSqlNoMockSend(
      client,
      { sql: aiQuery },
      `${label}-model-revoked`,
      /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/,
    );
    await adminSql(`GRANT USAGE ON AI MODEL ${MODEL} TO ROLE ${ROLE}`, `${label}-regrant-model`);

    // Egress does not replace data SELECT.
    await adminSql(`REVOKE SELECT ON TABLE ${SCHEMA_PATH}.MCP_AI_T FROM ROLE ${ROLE}`, `${label}-revoke-select`);
    await runSqlNoMockSend(
      client,
      { sql: aiQuery },
      `${label}-select-revoked`,
      /^(INSUFFICIENT_PRIVILEGES|OBJECT_NOT_FOUND)$/,
    );
    await adminSql(`GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_AI_T TO ROLE ${ROLE}`, `${label}-regrant-select`);

    // Huge multibyte AI output is bounded by the tool body byte limit.
    const beforeHuge = await stats();
    const hugeAiSql = `SELECT AI_COMPLETE('${MODEL}', '${HUGE_UTF8_MARKER}') AS HUGE_AI`;
    const huge = await runOk(client, { sql: hugeAiSql }, `${label}-huge-ai`);
    const afterHuge = await stats();
    const hugePayloads = checkMockSend(`${label}-huge-ai`, beforeHuge, afterHuge, 1, 1);
    check(
      JSON.stringify(hugePayloads[0]?.rows?.map((row) => row.args)) === JSON.stringify([[HUGE_UTF8_MARKER]]),
      `${label}-huge-ai: exact mock payload mismatch`,
    );
    check(huge.bytes <= MAX_TOOL_BYTES, `${label}-huge-ai: tool bytes exceed limit`, {
      bytes: huge.bytes,
      limit: MAX_TOOL_BYTES,
    });
    check(huge.body.truncated === true, `${label}-huge-ai: expected truncated=true`);
    check(
      Array.isArray(huge.body.rows) && huge.body.rows.length === 0,
      `${label}-huge-ai: oversized first row must yield an empty row set`,
      { rowsLength: Array.isArray(huge.body.rows) ? huge.body.rows.length : null, bytes: huge.bytes },
    );
    check(
      Array.isArray(huge.body.columns) &&
        huge.body.columns.length === 1 &&
        String(huge.body.columns[0]?.name ?? "").toUpperCase() === "HUGE_AI",
      `${label}-huge-ai: column definition should remain when it fits`,
      { columns: huge.body.columns },
    );
  });

  // Representative Stage-2 SQL through run_sql with an admin-capable token
  // and a role that owns/uses the objects. Also check role and scope denials.
  await withOAuth("openid sql:read sql:write sql:admin", "mcp-stage2", async (client) => {
    const label = "mcp-stage2";
    await prepareSession(client, label);

    const streamCreate = await runOk(
      client,
      {
        sql: `CREATE STREAM ${SCHEMA_PATH}.${STREAM_NAME} ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC`,
        operation_id: uuid7(),
      },
      `${label}-stream-create`,
    );
    await runOk(
      client,
      { sql: `INSERT INTO ${SCHEMA_PATH}.MCP_STREAM_SRC VALUES (2)`, operation_id: uuid7() },
      `${label}-stream-insert`,
    );
    const streamRows = await runOk(
      client,
      { sql: `SELECT id, METADATA$ACTION, METADATA$ISUPDATE FROM ${SCHEMA_PATH}.${STREAM_NAME} ORDER BY id` },
      `${label}-stream-select`,
    );
    check(
      JSON.stringify(streamRows.body.rows) === JSON.stringify([[2, "INSERT", false]]),
      `${label}-stream-select: unexpected stream diff`,
      { rows: streamRows.body.rows },
    );
    await waitForQueryAudit(streamCreate.body.query_id, ACCOUNT_USER, `${label}-stream-audit`);

    await adminSql(`REVOKE SELECT ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC FROM ROLE ${ROLE}`, `${label}-stream-revoke`);
    await callError(
      client,
      "run_sql",
      { sql: `SELECT id FROM ${SCHEMA_PATH}.${STREAM_NAME} ORDER BY id` },
      `${label}-stream-role-denied`,
      /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
    );
    await adminSql(`GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC TO ROLE ${ROLE}`, `${label}-stream-regrant`);

    const taskCreate = await runOk(
      client,
      {
        sql: `CREATE TASK ${SCHEMA_PATH}.${TASK_NAME} WAREHOUSE = ${WH} AS ` +
          `INSERT INTO ${SCHEMA_PATH}.MCP_TASK_DST VALUES (1)`,
        operation_id: uuid7(),
      },
      `${label}-task-create`,
    );
    await runOk(client, { sql: `EXECUTE TASK ${SCHEMA_PATH}.${TASK_NAME}` }, `${label}-task-execute`);
    const taskCount = await runOk(
      client,
      { sql: `SELECT COUNT(*) AS N FROM ${SCHEMA_PATH}.MCP_TASK_DST` },
      `${label}-task-count`,
    );
    check(Number(taskCount.body.rows?.[0]?.[0]) === 1, `${label}-task-count: task did not insert once`, {
      rows: taskCount.body.rows,
    });
    const taskHistory = await runOk(
      client,
      { sql: "SELECT NAME, STATE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())" },
      `${label}-task-history`,
    );
    check(
      taskHistory.body.rows.some((row) => row[0] === TASK_NAME && row[1] === "SUCCEEDED"),
      `${label}-task-history: expected SUCCEEDED task run`,
      { rows: taskHistory.body.rows },
    );
    await waitForQueryAudit(taskCreate.body.query_id, ACCOUNT_USER, `${label}-task-audit`);

    await adminSql(`REVOKE CREATE TASK ON SCHEMA ${SCHEMA_PATH} FROM ROLE ${ROLE}`, `${label}-task-revoke`);
    await callError(
      client,
      "run_sql",
      {
        sql: `CREATE TASK ${SCHEMA_PATH}.MCP25_TASK_DENIED WAREHOUSE = ${WH} AS ` +
          `INSERT INTO ${SCHEMA_PATH}.MCP_TASK_DST VALUES (2)`,
        operation_id: uuid7(),
      },
      `${label}-task-role-denied`,
      /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
    );
    await adminSql(`GRANT CREATE TASK ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`, `${label}-task-regrant`);

    await runOk(
      client,
      { sql: `CREATE TABLE ${SCHEMA_PATH}.MCP_TAG_T (id BIGINT, label VARCHAR)`, operation_id: uuid7() },
      `${label}-tag-table-create`,
    );
    await runOk(
      client,
      {
        sql: `GRANT SELECT ON TABLE ${SCHEMA_PATH}.MCP_TAG_T TO ROLE ACCOUNTADMIN`,
        operation_id: uuid7(),
      },
      `${label}-tag-table-grant-admin`,
    );
    await runOk(
      client,
      { sql: `INSERT INTO ${SCHEMA_PATH}.MCP_TAG_T VALUES (1,'tag-secret')`, operation_id: uuid7() },
      `${label}-tag-insert`,
    );
    await runOk(
      client,
      { sql: `CREATE TAG ${SCHEMA_PATH}.${TAG_NAME}`, operation_id: uuid7() },
      `${label}-tag-create`,
    );
    await runOk(
      client,
      {
        sql: `ALTER TABLE ${SCHEMA_PATH}.MCP_TAG_T MODIFY COLUMN label SET TAG ${TAG_NAME} = 'pii'`,
        operation_id: uuid7(),
      },
      `${label}-tag-set`,
    );
    await runOk(
      client,
      {
        sql: `ALTER TAG ${TAG_NAME} SET MASKING POLICY ${MASK_NAME}`,
        operation_id: uuid7(),
      },
      `${label}-tag-policy`,
    );
    const tagRefs = await runOk(
      client,
      {
        sql: `SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('${SCHEMA_PATH}.MCP_TAG_T.LABEL','COLUMN'))`,
      },
      `${label}-tag-refs`,
    );
    const refIndex = new Map(tagRefs.body.columns?.map((column, index) => [String(column.name).toUpperCase(), index]) ?? []);
    check(
      tagRefs.body.rows.some((row) => row[refIndex.get("TAG_VALUE")] === "pii"),
      `${label}-tag-refs: expected tag value pii`,
      { rows: tagRefs.body.rows, columns: tagRefs.body.columns },
    );
    const masked = await runOk(
      client,
      { sql: `SELECT id, label FROM ${SCHEMA_PATH}.MCP_TAG_T ORDER BY id` },
      `${label}-tag-select`,
    );
    check(
      JSON.stringify(masked.body.rows) === JSON.stringify([[1, "***"]]),
      `${label}-tag-select: tag masking was not applied`,
      { rows: masked.body.rows },
    );
    const adminRead = await adminSql(`SELECT id, label FROM ${SCHEMA_PATH}.MCP_TAG_T ORDER BY id`, `${label}-tag-admin-read`);
    check(
      JSON.stringify(adminRead.rows) === JSON.stringify([[1, "tag-secret"]]),
      `${label}-tag-admin-read: unexpected unmasked value`,
      { rows: adminRead.rows },
    );
    await waitForQueryAudit(masked.body.query_id, ACCOUNT_USER, `${label}-tag-audit`);

    await adminSql(`REVOKE CREATE TAG ON SCHEMA ${SCHEMA_PATH} FROM ROLE ${ROLE}`, `${label}-tag-revoke`);
    await callError(
      client,
      "run_sql",
      { sql: `CREATE TAG ${SCHEMA_PATH}.MCP25_TAG_DENIED`, operation_id: uuid7() },
      `${label}-tag-role-denied`,
      /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
    );
    await adminSql(`GRANT CREATE TAG ON SCHEMA ${SCHEMA_PATH} TO ROLE ${ROLE}`, `${label}-tag-regrant`);
  });

  // Result row/column/byte limits, actual UTF-8 byte measurement, truncation
  // boundary, and Stage-2 scope denials with a read-only token.
  await withOAuth("openid sql:read", "mcp-read", async (client) => {
    const label = "mcp-read";
    await prepareSession(client, label);

    const exactRows = await runOk(
      client,
      { sql: `SELECT id FROM ${SCHEMA_PATH}.MCP_MANY WHERE id < 1000 ORDER BY id` },
      `${label}-exact-rows`,
    );
    check(exactRows.body.truncated !== true, `${label}-exact-rows: exact limit must not truncate`);
    check(exactRows.body.rows?.length === MAX_ROWS, `${label}-exact-rows: unexpected row count`, {
      rowsLength: exactRows.body.rows?.length,
    });
    check(
      JSON.stringify(exactRows.body.rows[0]) === JSON.stringify([0]) &&
        JSON.stringify(exactRows.body.rows[MAX_ROWS - 1]) === JSON.stringify([MAX_ROWS - 1]),
      `${label}-exact-rows: unexpected boundary row values`,
    );

    const overRows = await runOk(
      client,
      { sql: `SELECT id FROM ${SCHEMA_PATH}.MCP_MANY ORDER BY id` },
      `${label}-over-rows`,
    );
    check(overRows.bytes <= MAX_TOOL_BYTES, `${label}-over-rows: byte limit exceeded`, { bytes: overRows.bytes });
    check(overRows.body.truncated === true, `${label}-over-rows: expected truncated=true`);
    check(overRows.body.rows?.length === MAX_ROWS, `${label}-over-rows: expected first 1000 rows`, {
      rowsLength: overRows.body.rows?.length,
    });
    check(
      JSON.stringify(overRows.body.rows[MAX_ROWS - 1]) === JSON.stringify([MAX_ROWS - 1]),
      `${label}-over-rows: unexpected last returned row`,
    );

    const cols = (count) => `SELECT ${Array.from({ length: count }, (_, index) => `${index} AS C${index}`).join(", ")}`;
    const exactCols = await runOk(client, { sql: cols(MAX_COLUMNS) }, `${label}-exact-cols`);
    check(exactCols.body.truncated !== true, `${label}-exact-cols: exact column limit must not truncate`);
    check(exactCols.body.columns?.length === MAX_COLUMNS, `${label}-exact-cols: unexpected column count`, {
      columnsLength: exactCols.body.columns?.length,
    });
    check(exactCols.body.rows?.[0]?.length === MAX_COLUMNS, `${label}-exact-cols: unexpected row width`);

    const overCols = await runOk(client, { sql: cols(MAX_COLUMNS + 1) }, `${label}-over-cols`);
    check(overCols.bytes <= MAX_TOOL_BYTES, `${label}-over-cols: byte limit exceeded`, { bytes: overCols.bytes });
    check(overCols.body.truncated === true, `${label}-over-cols: expected truncated=true`);
    check(overCols.body.columns?.length === MAX_COLUMNS, `${label}-over-cols: expected first 64 columns`, {
      columnsLength: overCols.body.columns?.length,
    });
    check(overCols.body.rows?.[0]?.length === MAX_COLUMNS, `${label}-over-cols: row width not clipped`, {
      rowWidth: overCols.body.rows?.[0]?.length,
    });
    check(overCols.body.rows[0][MAX_COLUMNS - 1] === MAX_COLUMNS - 1, `${label}-over-cols: last value mismatch`);

    const scalar = await runOk(
      client,
      { sql: "SELECT NULL AS Z, a.dup, b.dup, 1 / 3 AS RATIO FROM (SELECT 1 AS dup) a CROSS JOIN (SELECT 2 AS dup) b" },
      `${label}-scalar-preservation`,
    );
    check(scalar.body.truncated !== true, `${label}-scalar-preservation: small result was truncated`);
    check(
      scalar.body.columns?.map((column) => String(column.name).toUpperCase()).join(",") === "Z,DUP,DUP,RATIO",
      `${label}-scalar-preservation: duplicate column positions were not preserved`,
      { columns: scalar.body.columns },
    );
    check(
      JSON.stringify(scalar.body.rows) === JSON.stringify([[null, 1, 2, "0.333333"]]),
      `${label}-scalar-preservation: NULL, duplicate positions or decimal precision did not round-trip`,
      { rows: scalar.body.rows },
    );

    const prefixRows = await runOk(
      client,
      {
        sql:
          `SELECT a.d * 10 + b.d AS id, REPEAT('${HUGE_PREFIX_CHAR}', ${HUGE_PREFIX_REPEAT}) AS txt ` +
          `FROM ${SCHEMA_PATH}.MCP_DIGITS a CROSS JOIN ${SCHEMA_PATH}.MCP_DIGITS b ORDER BY id`,
      },
      `${label}-utf8-prefix`,
    );
    check(prefixRows.bytes <= MAX_TOOL_BYTES, `${label}-utf8-prefix: byte limit exceeded`, {
      bytes: prefixRows.bytes,
      limit: MAX_TOOL_BYTES,
    });
    check(prefixRows.body.truncated === true, `${label}-utf8-prefix: expected truncated=true`);
    const prefix = prefixRows.body.rows;
    check(
      Array.isArray(prefix) && prefix.length > 0 && prefix.length < 100,
      `${label}-utf8-prefix: expected a positive prefix of the 100 rows`,
      { rowsLength: Array.isArray(prefix) ? prefix.length : null, bytes: prefixRows.bytes },
    );
    for (let index = 0; index < prefix.length; index++) {
      check(
        Array.isArray(prefix[index]) &&
          prefix[index].length === 2 &&
          prefix[index][0] === index &&
          prefix[index][1] === HUGE_PREFIX_TEXT,
        `${label}-utf8-prefix: row was skipped, split, or reordered`,
        { index, id: prefix[index]?.[0], textLength: prefix[index]?.[1]?.length },
      );
    }
    const nextRow = [prefix.length, HUGE_PREFIX_TEXT];
    const withNextBytes = Buffer.byteLength(
      JSON.stringify({ ...prefixRows.body, rows: [...prefix, nextRow] }),
      "utf8",
    );
    check(
      withNextBytes > MAX_TOOL_BYTES,
      `${label}-utf8-prefix: a further complete row would still fit`,
      { withNextBytes, limit: MAX_TOOL_BYTES, rowsLength: prefix.length },
    );

    const firstTooLarge = await runOk(
      client,
      { sql: `SELECT REPEAT('${HUGE_PREFIX_CHAR}', 100000) AS HUGE_TXT` },
      `${label}-utf8-first-too-large`,
    );
    check(firstTooLarge.bytes <= MAX_TOOL_BYTES, `${label}-utf8-first-too-large: byte limit exceeded`, {
      bytes: firstTooLarge.bytes,
    });
    check(firstTooLarge.body.truncated === true, `${label}-utf8-first-too-large: expected truncated=true`);
    check(
      Array.isArray(firstTooLarge.body.rows) && firstTooLarge.body.rows.length === 0,
      `${label}-utf8-first-too-large: expected empty row set`,
      { rowsLength: Array.isArray(firstTooLarge.body.rows) ? firstTooLarge.body.rows.length : null },
    );
    check(
      Array.isArray(firstTooLarge.body.columns) &&
        firstTooLarge.body.columns.length === 1 &&
        String(firstTooLarge.body.columns[0]?.name ?? "").toUpperCase() === "HUGE_TXT",
      `${label}-utf8-first-too-large: column definition should remain`,
      { columns: firstTooLarge.body.columns },
    );

    // Exact byte boundary: the full row must remain when the JSON text is
    // exactly 262,144 UTF-8 bytes, and one extra byte must omit it.
    const boundaryBase = await runOk(
      client,
      { sql: "SELECT REPEAT('a', 10) AS BOUNDARY_TXT" },
      `${label}-byte-boundary-base`,
    );
    check(boundaryBase.body.truncated !== true, `${label}-byte-boundary-base: unexpected truncation`);
    const needle = JSON.stringify("a".repeat(10));
    const needleAt = boundaryBase.text.indexOf(needle);
    check(needleAt >= 0, `${label}-byte-boundary-base: base value missing from serialized text`);
    const emptyRowText =
      boundaryBase.text.slice(0, needleAt) + '""' + boundaryBase.text.slice(needleAt + needle.length);
    const overhead = Buffer.byteLength(emptyRowText, "utf8");
    const fill = MAX_TOOL_BYTES - overhead;
    check(fill > 0 && fill < MAX_TOOL_BYTES, `${label}-byte-boundary: invalid derived fill length`, {
      overhead,
      fill,
    });
    const exactBytes = await runOk(
      client,
      { sql: `SELECT REPEAT('a', ${fill}) AS BOUNDARY_TXT` },
      `${label}-byte-boundary-exact`,
    );
    check(
      exactBytes.bytes === MAX_TOOL_BYTES,
      `${label}-byte-boundary-exact: serialized JSON length is not exactly the limit`,
      { bytes: exactBytes.bytes, limit: MAX_TOOL_BYTES, fill },
    );
    check(exactBytes.body.truncated !== true, `${label}-byte-boundary-exact: exact limit must not truncate`);
    check(
      Array.isArray(exactBytes.body.rows) &&
        exactBytes.body.rows.length === 1 &&
        exactBytes.body.rows[0]?.[0] === "a".repeat(fill),
      `${label}-byte-boundary-exact: row value was changed at the exact limit`,
      {
        rowsLength: exactBytes.body.rows?.length,
        valueLength: exactBytes.body.rows?.[0]?.[0]?.length,
        fill,
      },
    );
    const overBytes = await runOk(
      client,
      { sql: `SELECT REPEAT('a', ${fill + 1}) AS BOUNDARY_TXT` },
      `${label}-byte-boundary-over`,
    );
    check(overBytes.bytes <= MAX_TOOL_BYTES, `${label}-byte-boundary-over: byte limit exceeded`, {
      bytes: overBytes.bytes,
      limit: MAX_TOOL_BYTES,
    });
    check(overBytes.body.truncated === true, `${label}-byte-boundary-over: expected truncated=true`);
    check(
      Array.isArray(overBytes.body.rows) && overBytes.body.rows.length === 0,
      `${label}-byte-boundary-over: oversized row should be omitted whole`,
      { rowsLength: Array.isArray(overBytes.body.rows) ? overBytes.body.rows.length : null },
    );

    // Stage-2 statements need admin capability even when the role has grants.
    for (const [denyLabel, sql] of [
      [
        "stream",
        `CREATE STREAM ${SCHEMA_PATH}.MCP25_SCOPE_DENIED_STREAM ON TABLE ${SCHEMA_PATH}.MCP_STREAM_SRC`,
      ],
      [
        "task",
        `CREATE TASK ${SCHEMA_PATH}.MCP25_SCOPE_DENIED_TASK WAREHOUSE = ${WH} AS ` +
          `INSERT INTO ${SCHEMA_PATH}.MCP_TASK_DST VALUES (9)`,
      ],
      ["tag", `CREATE TAG ${SCHEMA_PATH}.MCP25_SCOPE_DENIED_TAG`],
    ]) {
      await callError(
        client,
        "run_sql",
        { sql, operation_id: uuid7() },
        `${label}-${denyLabel}-scope-denied`,
        /^INSUFFICIENT_PRIVILEGES$/,
      );
    }
  });

  const finalStats = await stats();
  checkStatsClean(finalStats);
  console.log(
    `OK ${target}: MCP safeguards OAuth egress/no-send, MCP usage history, ` +
      `rows/columns/UTF-8 bytes/truncated/boundary, Stream/Task/Tag run_sql and denials`,
  );
}

const modeArgs = parseArgs(process.argv.slice(2));
try {
  await runSuite(modeArgs);
} catch (error) {
  const message = error instanceof Error ? error.message : "MCP safeguards contract failure";
  console.error(`NG ${message}`);
  process.exit(1);
}
