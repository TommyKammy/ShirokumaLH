#!/usr/bin/env node
// Local-only AI SQL contract harness for scripts/ai-sql-contracts.sh.
// Modes:
//   mock --port <port> --token <dummy-token>
//   run  --target workers|native --port <edge-port> --mock-port <mock-port>
// No external calls, no request/body logging, synthetic inputs only.
import http from "node:http";
import { randomBytes } from "node:crypto";
import { Precision, Type, tableFromIPC } from "apache-arrow";

const ROUTE_MODEL = "sql-chat";
const SQL_MODEL = "CHAT";
const ROUTE_EMBED_MODEL = "sql-embed";
const SQL_EMBED_MODEL = "EMBED";
const EMBED_DIMENSION = 3;
const ROUTE_ID = "ai-sql-route";
const ROUTE_VERSION = "ai-sql-v1";
const PURPOSES = ["COMPLETE", "CLASSIFY", "EXTRACT", "SUMMARIZE", "SENTIMENT", "TRANSLATE"];
const INVALID_MARKER = "__AI_SQL_FORCE_INVALID_ROW__";
const SLOW_MARKER = "__AI_SQL_SLOW_SEND__";
const SLOW_DELAY_MS = 5000;
const HISTORY_SENTINEL = "HIST_SENTINEL_7d2c";
const UNIQUE_INPUT_PATTERN = /^r[0-9]r[0-9]r[0-9]r[0-9]r[0-9]$/;
const EMBED_DUP_MARKER = "__AI_EMBED_FORCE_DUP__";
const EMBED_MISSING_MARKER = "__AI_EMBED_FORCE_MISSING__";
const EMBED_BAD_VALUE_MARKER = "__AI_EMBED_FORCE_BAD_VALUE__";
const EMBED_BAD_DIM_MARKER = "__AI_EMBED_FORCE_BAD_DIM__";
// Large synthetic UTF-8 response used by test/mcp-safeguards-contract.mjs.
const HUGE_UTF8_MARKER = "__AI_SQL_HUGE_UTF8__";
const HUGE_UTF8_TEXT = "あ".repeat(100_000);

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

function plain(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function syntheticJson(value) {
  return JSON.stringify(value, (_key, item) => (typeof item === "bigint" ? Number(item) : item));
}

function check(condition, message, detail) {
  if (!condition) {
    throw new Error(detail === undefined ? message : `${message} detail=${syntheticJson(detail)}`);
  }
}

function fail(label, code, queryId, detail) {
  const suffix = detail === undefined ? "" : ` detail=${syntheticJson(detail)}`;
  const error = new Error(`${label}: ${code}${suffix}`);
  error.code = code;
  if (typeof queryId === "string" && queryId.length > 0) error.queryId = queryId;
  if (detail !== undefined) error.detail = detail;
  return error;
}

function pickLabel(text, labels) {
  let sum = 0;
  for (const char of text) sum += char.codePointAt(0) ?? 0;
  return labels[sum % labels.length];
}

function validArgs(purpose, args) {
  if (!Array.isArray(args)) return false;
  if (purpose === "CLASSIFY") {
    if (args.length !== 2 || typeof args[0] !== "string" || !Array.isArray(args[1])) return false;
    const labels = args[1];
    return (
      labels.length > 0 &&
      labels.every((label) => typeof label === "string") &&
      new Set(labels).size === labels.length
    );
  }
  if (purpose === "EXTRACT" || purpose === "TRANSLATE") {
    const expected = purpose === "EXTRACT" ? 2 : 3;
    return args.length === expected && args.every((arg) => typeof arg === "string");
  }
  if (purpose === "COMPLETE" || purpose === "SUMMARIZE" || purpose === "SENTIMENT") {
    return args.length === 1 && typeof args[0] === "string";
  }
  return false;
}

function replyValue(purpose, args) {
  const text = args[0];
  switch (purpose) {
    case "COMPLETE":
      return "C:" + text;
    case "CLASSIFY":
      return pickLabel(text, args[1]);
    case "EXTRACT":
      return "E:" + text + "|" + args[1];
    case "SUMMARIZE":
      return "S:" + text;
    case "SENTIMENT":
      return text.includes("negative") ? -0.5 : 0.25;
    case "TRANSLATE":
      return "T:" + text + ":" + args[1] + "->" + args[2];
    default:
      return "";
  }
}

function embeddingFor(text) {
  let hash = 2166136261;
  for (const char of text) {
    hash ^= char.codePointAt(0) ?? 0;
    hash = Math.imul(hash, 16777619) >>> 0;
  }
  const component = (shift) => (((hash >>> shift) % 15) + 1) / 8;
  return [component(0), component(4), component(8)];
}

function parseBatchRequest(raw) {
  let body;
  try {
    body = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!plain(body) || body.model !== ROUTE_MODEL || !Array.isArray(body.messages)) return null;
  const system = body.messages.find((message) => plain(message) && message.role === "system");
  const users = body.messages.filter((message) => plain(message) && message.role === "user");
  if (!system || typeof system.content !== "string" || users.length !== 1) return null;
  if (typeof users[0].content !== "string") return null;
  let field;
  try {
    field = JSON.parse(users[0].content);
  } catch {
    return null;
  }
  if (!plain(field) || Object.getOwnPropertyNames(field).length !== 1 || typeof field.text !== "string") {
    return null;
  }
  let batch;
  try {
    batch = JSON.parse(field.text);
  } catch {
    return null;
  }
  if (!plain(batch) || !PURPOSES.includes(batch.purpose)) return null;
  if (!Array.isArray(batch.rows) || batch.rows.length === 0 || batch.rows.length > 128) return null;
  const rows = [];
  for (let i = 0; i < batch.rows.length; i++) {
    const row = batch.rows[i];
    if (!plain(row) || row.id !== i || !Array.isArray(row.args)) return null;
    if (!validArgs(batch.purpose, row.args)) return null;
    rows.push({ id: row.id, args: row.args });
  }
  return { purpose: batch.purpose, rows };
}

function parseEmbeddingRequest(raw) {
  let body;
  try {
    body = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!plain(body) || body.model !== ROUTE_EMBED_MODEL || !Array.isArray(body.input)) return null;
  const keys = Object.getOwnPropertyNames(body);
  if (keys.length !== 2 || !Object.hasOwn(body, "model") || !Object.hasOwn(body, "input")) return null;
  if (body.input.length === 0 || body.input.length > 128) return null;
  if (!body.input.every((entry) => typeof entry === "string")) return null;
  return body;
}

function startMock(args) {
  const port = Number(args.port);
  const token = typeof args.token === "string" ? args.token : "";
  if (!Number.isInteger(port) || port <= 0 || !token) {
    console.error("ai-sql-contract mock: --port and --token are required");
    process.exit(2);
  }
  const state = {
    ready: true,
    requests: 0,
    valid: 0,
    unauthorized: 0,
    bad: 0,
    totalRows: 0,
    uniqueRows: 0,
    batchSizes: [],
    payloads: [],
    embeddingRequests: 0,
    embeddingRows: 0,
    embeddingBatchSizes: [],
    embeddingPayloads: [],
  };
  const seenRowArgs = new Set();
  const server = http.createServer((req, res) => {
    res.on("error", () => undefined);
    const path = new URL(req.url ?? "/", "http://127.0.0.1").pathname;
    if (req.method === "GET" && path === "/__stats") {
      res.writeHead(200, {
        "content-type": "application/json",
        "cache-control": "no-store",
        connection: "close",
      });
      res.end(JSON.stringify(state));
      return;
    }
    if (req.method === "POST" && path === "/v1/embeddings") {
      if (req.headers.authorization !== `Bearer ${token}`) {
        state.unauthorized++;
        res.writeHead(401).end();
        return;
      }
      state.requests++;
      let raw = "";
      let tooLarge = false;
      req.on("data", (chunk) => {
        raw += chunk;
        if (Buffer.byteLength(raw, "utf8") > 256 * 1024) {
          tooLarge = true;
          req.destroy();
        }
      });
      req.on("end", () => {
        if (tooLarge) return;
        const body = parseEmbeddingRequest(raw);
        if (body === null) {
          state.bad++;
          res.writeHead(400).end();
          return;
        }
        state.valid++;
        state.embeddingRequests++;
        state.totalRows += body.input.length;
        state.embeddingRows += body.input.length;
        state.embeddingBatchSizes.push(body.input.length);
        if (body.input.length <= 64 && state.embeddingPayloads.length < 128) {
          state.embeddingPayloads.push({ model: body.model, input: body.input.slice() });
        }
        let data = body.input.map((text, index) => ({ index, embedding: embeddingFor(text) }));
        data.reverse();
        if (body.input.some((text) => text.includes(EMBED_DUP_MARKER))) {
          data.push({ ...data[data.length - 1] });
        } else if (body.input.some((text) => text.includes(EMBED_MISSING_MARKER))) {
          data.shift();
        } else if (body.input.some((text) => text.includes(EMBED_BAD_VALUE_MARKER))) {
          data[0] = { ...data[0], embedding: ["not-a-number", 0, 0] };
        } else if (body.input.some((text) => text.includes(EMBED_BAD_DIM_MARKER))) {
          data[0] = { ...data[0], embedding: [1, 0] };
        }
        const payload = JSON.stringify({
          object: "list",
          model: ROUTE_EMBED_MODEL,
          data,
          usage: { prompt_tokens: 10, total_tokens: 10 },
        });
        if (res.destroyed || res.writableEnded) return;
        try {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(payload);
        } catch {
          // Client cancelled while reading the response.
        }
      });
      return;
    }
    if (req.method !== "POST" || path !== "/v1/chat/completions") {
      res.writeHead(404).end();
      return;
    }
    if (req.headers.authorization !== `Bearer ${token}`) {
      state.unauthorized++;
      res.writeHead(401).end();
      return;
    }
    state.requests++;
    let raw = "";
    let tooLarge = false;
    req.on("data", (chunk) => {
      raw += chunk;
      if (Buffer.byteLength(raw, "utf8") > 256 * 1024) {
        tooLarge = true;
        req.destroy();
      }
    });
    req.on("end", () => {
      if (tooLarge) return;
      const batch = parseBatchRequest(raw);
      if (batch === null) {
        state.bad++;
        res.writeHead(400).end();
        return;
      }
      state.valid++;
      state.totalRows += batch.rows.length;
      state.batchSizes.push(batch.rows.length);
      const uniqueWorkload =
        batch.purpose === "SUMMARIZE" &&
        batch.rows.every(
          (row) => typeof row.args[0] === "string" && UNIQUE_INPUT_PATTERN.test(row.args[0]),
        );
      if (!uniqueWorkload && batch.rows.length <= 64 && state.payloads.length < 128) {
        state.payloads.push(batch);
      }
      const out = batch.rows.map((row) => {
        const key = JSON.stringify(row.args);
        if (!seenRowArgs.has(key)) {
          seenRowArgs.add(key);
          state.uniqueRows++;
        }
        if (row.args[0].includes(INVALID_MARKER)) return { id: row.id };
        if (row.args[0].includes(HUGE_UTF8_MARKER)) return { id: row.id, value: HUGE_UTF8_TEXT };
        return { id: row.id, value: replyValue(batch.purpose, row.args) };
      });
      out.reverse();
      const content = JSON.stringify({ rows: out });
      const body = JSON.stringify({
        id: "chatcmpl-ai-sql-contract",
        object: "chat.completion",
        created: Math.floor(Date.now() / 1000),
        model: ROUTE_MODEL,
        choices: [{
          index: 0,
          message: { role: "assistant", content },
          finish_reason: "stop",
        }],
        usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
      });
      const respond = () => {
        if (res.destroyed || res.writableEnded) return;
        try {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(body);
        } catch {
          // Client cancelled while the mock held the slow response.
        }
      };
      const slow = batch.rows.some(
        (row) => typeof row.args[0] === "string" && row.args[0].includes(SLOW_MARKER),
      );
      if (slow) setTimeout(respond, SLOW_DELAY_MS);
      else respond();
    });
  });
  server.listen(port, "127.0.0.1", () => {
    console.log(`ai-sql-contract mock listening on 127.0.0.1:${port}`);
  });
  const shutdown = () => {
    server.close(() => process.exit(0));
    setTimeout(() => process.exit(0), 500).unref();
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);
}

function vectorToArray(value) {
  if (value === null || value === undefined) return value;
  if (Array.isArray(value)) return value.map((item) => Number(item));
  if (ArrayBuffer.isView(value)) return Array.from(value, (item) => Number(item));
  if (typeof value?.length === "number" && typeof value?.get === "function") {
    const out = new Array(value.length);
    for (let index = 0; index < value.length; index++) out[index] = Number(value.get(index));
    return out;
  }
  if (typeof value?.toArray === "function") return Array.from(value.toArray(), (item) => Number(item));
  return value;
}

function tableRows(table) {
  const fields = table.schema.fields;
  const columns = fields.map((_, columnIndex) => table.getChildAt(columnIndex));
  return Array.from({ length: table.numRows }, (_, rowIndex) =>
    columns.map((column, columnIndex) => {
      const value = column.get(rowIndex);
      if (fields[columnIndex]?.type.typeId === Type.FixedSizeList) return vectorToArray(value);
      return typeof value === "bigint" ? Number(value) : value;
    }),
  );
}

function checkVectorField(result, columnIndex, dimension, label) {
  const field = result.fields?.[columnIndex];
  check(field !== undefined, `${label}: missing Arrow field metadata`, { columns: result.columns });
  check(field.fixedSizeList !== null, `${label}: expected Arrow FixedSizeList<Float32>`, { field });
  check(field.fixedSizeList.listSize === dimension, `${label}: vector dimension mismatch`, { field, dimension });
  check(field.fixedSizeList.childIsFloat32, `${label}: expected Float32 vector child`, { field });
  check(field.fixedSizeList.childNullable === false, `${label}: vector child must be non-nullable`, { field });
}

function checkVectorArray(actual, expected, label, tolerance = 1e-6) {
  check(Array.isArray(actual), `${label}: expected vector array`, { actual });
  check(actual.length === expected.length, `${label}: vector length mismatch`, { expected, actual });
  for (let index = 0; index < expected.length; index++) {
    const value = actual[index];
    check(typeof value === "number" && Number.isFinite(value), `${label}: non-finite vector element`, {
      index,
      actual: value,
    });
    check(Math.abs(value - expected[index]) <= tolerance, `${label}: vector value mismatch`, {
      index,
      expected: expected[index],
      actual: value,
    });
  }
}

function checkNumberClose(actual, expected, label, tolerance = 1e-6) {
  check(typeof actual === "number" && Number.isFinite(actual), `${label}: expected finite number`, {
    expected,
    actual,
  });
  check(Math.abs(actual - expected) <= tolerance, `${label}: number mismatch`, { expected, actual, tolerance });
}

async function runSuite(args) {
  const port = Number(args.port);
  const mockPort = Number(args["mock-port"]);
  const target = typeof args.target === "string" ? args.target : "";
  if (!Number.isInteger(port) || port <= 0 || !Number.isInteger(mockPort) || mockPort <= 0) {
    console.error("ai-sql-contract run: --port and --mock-port are required");
    process.exit(2);
  }
  if (target !== "workers" && target !== "native") {
    console.error("ai-sql-contract run: --target must be workers or native");
    process.exit(2);
  }
  const origin = `http://127.0.0.1:${port}`;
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
      throw fail(label, "NETWORK_ERROR");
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
      const queryId = response.headers.get("x-shirokuma-query-id");
      throw fail(label, code, queryId ?? undefined, { status: response.status, queryId: queryId ?? null });
    }
    return response;
  }

  async function login(user) {
    const response = await post("/v1/sessions", { user }, undefined, "login");
    let payload;
    try {
      payload = await response.json();
    } catch {
      throw fail("login", "INVALID_SESSION_RESPONSE");
    }
    if (typeof payload?.token !== "string" || payload.token.length === 0) {
      throw fail("login", "INVALID_SESSION_RESPONSE");
    }
    return payload.token;
  }

  async function sql(token, statement, label) {
    const response = await post("/v1/sql", { sql: statement }, token, label);
    const queryId = response.headers.get("x-shirokuma-query-id");
    const cacheControl = response.headers.get("cache-control") ?? "";
    const contentType = response.headers.get("content-type") ?? "";
    if (contentType.includes("application/json")) {
      let payload;
      try {
        payload = await response.json();
      } catch {
        throw fail(label, "INVALID_RESPONSE");
      }
      if (!Array.isArray(payload?.rows)) throw fail(label, "INVALID_RESPONSE");
      const columns = Array.isArray(payload.columns)
        ? payload.columns.map((column) => (typeof column === "string" ? column : String(column?.name ?? "")))
        : [];
      return { columns, rows: payload.rows, queryId, cacheControl, numRows: payload.rows.length, fields: [] };
    }
    let table;
    try {
      table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
    } catch {
      throw fail(label, "INVALID_ARROW_RESPONSE");
    }
    const columns = table.schema.fields.map((field) => String(field.name));
    const fields = table.schema.fields.map((field) => {
      const fixed = field.type.typeId === Type.FixedSizeList ? field.type : null;
      const child = fixed?.children?.[0];
      const childType = child?.type;
      return {
        name: String(field.name),
        type: String(field.type),
        typeId: field.type.typeId,
        precision: field.type.precision ?? null,
        isFloat32: field.type.typeId === Type.Float && field.type.precision === Precision.SINGLE,
        isFloat64: field.type.typeId === Type.Float && field.type.precision === Precision.DOUBLE,
        fixedSizeList:
          fixed === null
            ? null
            : {
                listSize: fixed.listSize,
                childType: String(childType ?? ""),
                childTypeId: childType?.typeId ?? null,
                childPrecision: childType?.precision ?? null,
                childIsFloat32:
                  childType?.typeId === Type.Float && childType?.precision === Precision.SINGLE,
                childNullable: child?.nullable ?? null,
              },
      };
    });
    return {
      columns,
      fields,
      rows: tableRows(table),
      queryId,
      cacheControl,
      numRows: table.numRows,
    };
  }

  function hasNoStore(value) {
    return typeof value === "string" && value.toLowerCase().split(",").some((part) => part.trim() === "no-store");
  }

  async function stats() {
    let lastError = fail("mock-stats", "NETWORK_ERROR");
    for (let attempt = 0; attempt < 5; attempt++) {
      let response;
      try {
        response = await fetch(mockOrigin + "/__stats");
      } catch {
        lastError = fail("mock-stats", "NETWORK_ERROR");
        await new Promise((resolve) => setTimeout(resolve, 100 * (attempt + 1)));
        continue;
      }
      if (!response.ok) {
        lastError = fail("mock-stats", `HTTP_${response.status}`);
        if (response.body) await response.body.cancel().catch(() => undefined);
        await new Promise((resolve) => setTimeout(resolve, 100 * (attempt + 1)));
        continue;
      }
      try {
        return await response.json();
      } catch {
        lastError = fail("mock-stats", "INVALID_RESPONSE");
        await new Promise((resolve) => setTimeout(resolve, 100 * (attempt + 1)));
      }
    }
    throw lastError;
  }

  function checkStatsClean(value) {
    check(value.unauthorized === 0, `${target}: mock saw unauthorized requests`);
    check(value.bad === 0, `${target}: mock saw malformed requests`);
    check(value.requests === value.valid, `${target}: mock request accounting mismatch`);
  }

  async function expectReject(label, work, pattern, detail) {
    try {
      await work;
    } catch (error) {
      const code = typeof error?.code === "string" ? error.code : "UNKNOWN";
      if (!pattern.test(code)) {
        throw new Error(
          `${label}: unexpected error code ${code} expected=${String(pattern)} detail=${syntheticJson({
            ...(detail ?? {}),
            queryId: typeof error?.queryId === "string" ? error.queryId : null,
          })}`,
        );
      }
      return { code, queryId: typeof error?.queryId === "string" ? error.queryId : undefined };
    }
    throw new Error(`${label}: expected rejection detail=${syntheticJson(detail ?? {})}`);
  }

  async function activeQueries(token, label) {
    let response;
    try {
      response = await fetch(origin + "/v1/queries/active", {
        headers: { origin, authorization: "Bearer " + token },
      });
    } catch {
      throw fail(label, "NETWORK_ERROR");
    }
    if (!response.ok) {
      let code = `HTTP_${response.status}`;
      try {
        const parsed = await response.json();
        if (typeof parsed?.code === "string") code = parsed.code;
      } catch {
        // Keep the generic status code.
      }
      throw fail(label, code);
    }
    const payload = await response.json();
    if (!Array.isArray(payload?.queries)) throw fail(label, "INVALID_RESPONSE");
    return payload.queries;
  }

  async function waitForMockRequest(count, label) {
    const started = Date.now();
    for (;;) {
      const current = await stats();
      if (current.requests > count) return;
      if (Date.now() - started > 5000) throw new Error(`${label}: mock send did not start`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  async function waitForActiveQuery(token, tag, label) {
    const started = Date.now();
    for (;;) {
      const matches = (await activeQueries(token, label)).filter((query) => query?.query_tag === tag);
      if (matches.length > 0) {
        check(matches.length === 1, `${label}: duplicate active query entries`);
        const queryId = String(matches[0].query_id ?? "");
        check(
          /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(queryId),
          `${label}: invalid active query id`,
        );
        return queryId;
      }
      if (Date.now() - started > 5000) throw new Error(`${label}: active query missing`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  async function waitForInactiveQuery(token, queryId, label) {
    const started = Date.now();
    for (;;) {
      const queries = await activeQueries(token, label);
      if (!queries.some((query) => String(query?.query_id ?? "").toLowerCase() === queryId.toLowerCase())) return;
      if (Date.now() - started > 5000) throw new Error(`${label}: query stayed active`);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  const runId = randomBytes(6).toString("hex").toUpperCase();
  const DB = "AI_SQL_" + runId;
  const SCHEMA = "S";
  const WH = "W_" + runId;
  const adminToken = await login("ADMIN");
  const admin = (statement, label = "admin") => sql(adminToken, statement, label);

  let setupCallCount = 0;
  let setupOrdinal = 0;
  function setupObjectName(statement) {
    const patterns = [
      /^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:WAREHOUSE|DATABASE|SCHEMA|TABLE|VIEW|FUNCTION|ROLE|USER|RESOURCE\s+MONITOR|ROW\s+ACCESS\s+POLICY|MASKING\s+POLICY|AI\s+MODEL)\s+([A-Za-z_][A-Za-z0-9_$.]*)/i,
      /^\s*(?:ALTER|DROP)\s+(?:WAREHOUSE|DATABASE|SCHEMA|TABLE|VIEW|FUNCTION|ROLE|USER|RESOURCE\s+MONITOR|AI\s+MODEL)\s+([A-Za-z_][A-Za-z0-9_$.]*)/i,
      /^\s*INSERT\s+INTO\s+([A-Za-z_][A-Za-z0-9_$.]*)/i,
      /^\s*GRANT\s+.+?\s+ON\s+(?:TABLE|VIEW|FUNCTION|AI\s+MODEL|WAREHOUSE|DATABASE|SCHEMA)\s+([A-Za-z_][A-Za-z0-9_$.]*)/i,
    ];
    for (const pattern of patterns) {
      const match = pattern.exec(statement);
      if (match !== null) return match[1];
    }
    return null;
  }

  async function setup(statements) {
    setupCallCount++;
    const call = setupCallCount;
    for (let index = 0; index < statements.length; index++) {
      setupOrdinal++;
      const ordinal = setupOrdinal;
      const objectName = setupObjectName(statements[index]);
      const label = `setup#${call}.${index + 1}${objectName === null ? "" : `(${objectName})`}`;
      try {
        await admin(statements[index], label);
      } catch (error) {
        const code = typeof error?.code === "string" ? error.code : "UNKNOWN";
        const queryId = typeof error?.queryId === "string" ? error.queryId : undefined;
        const detail = {
          setupCall: call,
          setupIndex: index + 1,
          setupOrdinal: ordinal,
          ...(objectName === null ? {} : { objectName }),
          ...(typeof error?.detail?.status === "number" ? { httpStatus: error.detail.status } : {}),
        };
        throw fail(label, code, queryId, detail);
      }
    }
  }

  async function waitForFailedQueryId(errorCode, label) {
    const started = Date.now();
    for (;;) {
      const result = await admin(
        `SELECT QUERY_ID, ERROR_CODE FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE ERROR_CODE='${errorCode}' AND EXECUTION_STATUS='FAIL'`,
        label,
      );
      if (result.rows.length > 0) {
        check(result.rows.length === 1, `${label}: expected exactly one failed query row`);
        return String(result.rows[0][0]).toLowerCase();
      }
      if (Date.now() - started > 30000) throw new Error(`${label}: failed query audit row missing`);
      await new Promise((resolve) => setTimeout(resolve, 250));
    }
  }

  await setup([
    "USE ROLE ACCOUNTADMIN",
    "USE SECONDARY ROLES NONE",
  ]);

  // Genuinely disabled before warehouse selection and before model registration.
  const beforeDisabled = await stats();
  await expectReject(
    "ai-disabled",
    admin("SELECT AI_SUMMARIZE('disabled_sentinel') AS summary_text", "ai-disabled"),
    /^AI_UNAVAILABLE$/,
  );
  const afterDisabled = await stats();
  checkStatsClean(afterDisabled);
  check(afterDisabled.requests === beforeDisabled.requests, "ai-disabled: request was sent");
  check(afterDisabled.payloads.length === beforeDisabled.payloads.length, "ai-disabled: payload was logged");

  await setup([
    `CREATE WAREHOUSE ${WH}`,
    `USE WAREHOUSE ${WH}`,
    `CREATE DATABASE ${DB}`,
    `CREATE SCHEMA ${DB}.${SCHEMA}`,
    `USE SCHEMA ${DB}.${SCHEMA}`,
    "GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN",
    `CREATE AI MODEL ${SQL_MODEL} MODEL_NAME = '${ROUTE_MODEL}' PURPOSES = (COMPLETE, CLASSIFY, EXTRACT, SUMMARIZE, SENTIMENT, TRANSLATE)`,
    `CREATE AI MODEL ${SQL_EMBED_MODEL} MODEL_NAME = '${ROUTE_EMBED_MODEL}' PURPOSES = (EMBED) DIMENSION = ${EMBED_DIMENSION}`,
    "ALTER ACCOUNT SET AI_ENABLED=TRUE",
    "ALTER ACCOUNT SET AI_DATA_SCOPE='METADATA_ONLY'",
    "CREATE TABLE PT (id BIGINT, region VARCHAR, secret VARCHAR, note VARCHAR)",
    "INSERT INTO PT VALUES (1,'east','secret1','noteA'),(2,'west','secret2','noteB'),(3,'east','secret3','noteC')",
    "CREATE ROW ACCESS POLICY RAP AS (r VARCHAR) RETURNS BOOLEAN -> CURRENT_ROLE()='ACCOUNTADMIN' OR r='east'",
    "CREATE MASKING POLICY MP AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN CURRENT_ROLE()='ACCOUNTADMIN' THEN v ELSE '***' END",
    "ALTER TABLE PT ADD ROW ACCESS POLICY RAP ON (region)",
    "ALTER TABLE PT MODIFY COLUMN secret SET MASKING POLICY MP",
    "CREATE VIEW PT_VIEW AS SELECT id, secret, note FROM PT",
    "CREATE FUNCTION SQL_IDENTITY(v VARCHAR) RETURNS VARCHAR AS 'v'",
    "CREATE ROLE AI_SQL_READER",
    "CREATE USER AI_SQL_U EXTERNAL_ID=(ISSUER='https://ai-sql.test' SUBJECT='reader') DEFAULT_ROLE=AI_SQL_READER DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE AI_SQL_READER TO USER AI_SQL_U",
    `GRANT USAGE ON WAREHOUSE ${WH} TO ROLE AI_SQL_READER`,
    `GRANT USAGE ON DATABASE ${DB} TO ROLE AI_SQL_READER`,
    `GRANT USAGE ON SCHEMA ${DB}.${SCHEMA} TO ROLE AI_SQL_READER`,
    "GRANT SELECT ON TABLE PT TO ROLE AI_SQL_READER",
    "GRANT SELECT ON VIEW PT_VIEW TO ROLE AI_SQL_READER",
    "GRANT USAGE ON FUNCTION SQL_IDENTITY(VARCHAR) TO ROLE AI_SQL_READER",
    `GRANT USAGE ON AI MODEL ${SQL_MODEL} TO ROLE AI_SQL_READER`,
    `GRANT USAGE ON AI MODEL ${SQL_EMBED_MODEL} TO ROLE AI_SQL_READER`,
    "CREATE ROLE AI_SQL_MON",
    "GRANT MONITOR USAGE ON ACCOUNT TO ROLE AI_SQL_MON",
    "CREATE USER AI_SQL_MON_U EXTERNAL_ID=(ISSUER='https://ai-sql.test' SUBJECT='monitor') DEFAULT_ROLE=AI_SQL_MON DEFAULT_SECONDARY_ROLES=()",
    "GRANT ROLE AI_SQL_MON TO USER AI_SQL_MON_U",
    `GRANT USAGE ON WAREHOUSE ${WH} TO ROLE AI_SQL_MON`,
    "CREATE TABLE DUP_T (v VARCHAR)",
    "INSERT INTO DUP_T VALUES ('dup'),('dup'),('other')",
    "CREATE TABLE INV_T (id BIGINT, v VARCHAR)",
    `INSERT INTO INV_T VALUES (1,'normal text'),(2,'${INVALID_MARKER}')`,
    "CREATE TABLE TEN (v VARCHAR)",
    "INSERT INTO TEN VALUES ('r0'),('r1'),('r2'),('r3'),('r4'),('r5'),('r6'),('r7'),('r8'),('r9')",
    "CREATE TABLE VEC_DOCS (id BIGINT, embedding VECTOR(FLOAT,3), alt_embedding VECTOR(FLOAT,3), note VARCHAR)",
    "CREATE TABLE VEC_NULL_T (v VARCHAR)",
    "INSERT INTO VEC_NULL_T VALUES (NULL)",
    "CREATE TABLE VEC_EMPTY_T (v VARCHAR)",
  ]);

  // METADATA_ONLY refusal: no request may reach the provider.
  const beforeScope = await stats();
  await expectReject(
    "metadata-only",
    admin("SELECT AI_SUMMARIZE('scope_sentinel') AS summary_text", "metadata-only"),
    /^AI_DATA_SCOPE_VIOLATION$/,
  );
  const afterScope = await stats();
  checkStatsClean(afterScope);
  check(afterScope.requests === beforeScope.requests, "metadata-only: request was sent");
  await admin("ALTER ACCOUNT SET AI_DATA_SCOPE='MASKED_DATA'", "scope-enable");

  // All six functions with default model resolution except explicit AI_COMPLETE.
  const beforeSix = await stats();
  const six = await admin(
    `SELECT AI_COMPLETE('${SQL_MODEL}', 'complete input') AS c_complete, ` +
      "AI_CLASSIFY('classify input', ['a','b']) AS c_classify, " +
      "AI_EXTRACT('extract input', 'extract question') AS c_extract, " +
      "AI_SUMMARIZE('summarize input') AS c_summarize, " +
      "AI_SENTIMENT('sentiment input') AS c_sentiment, " +
      "AI_TRANSLATE('translate input', 'en', 'ja') AS c_translate",
    "six-functions",
  );
  const afterSix = await stats();
  checkStatsClean(afterSix);
  check(afterSix.requests - beforeSix.requests === 6, "six-functions: unexpected mock call count");
  check(hasNoStore(six.cacheControl), "six-functions: cache-control must include no-store");
  const sixPayloads = afterSix.payloads.slice(beforeSix.payloads.length);
  check(sixPayloads.length === 6, "six-functions: missing batch payloads");
  check(six.rows.length === 1, "six-functions: expected one row");
  const sixRow = six.rows[0];
  check(Array.isArray(sixRow) && sixRow.length === 6, "six-functions: expected six columns");
  check(
    JSON.stringify(six.columns.map((name) => name.toUpperCase())) ===
      JSON.stringify(["C_COMPLETE", "C_CLASSIFY", "C_EXTRACT", "C_SUMMARIZE", "C_SENTIMENT", "C_TRANSLATE"]),
    "six-functions: unexpected column order or aliases",
  );
  const expectedClassify = pickLabel("classify input", ["a", "b"]);
  check(sixRow[0] === "C:complete input", "six-functions: complete value");
  check(sixRow[1] === expectedClassify, "six-functions: classify value");
  check(sixRow[2] === "E:extract input|extract question", "six-functions: extract value");
  check(sixRow[3] === "S:summarize input", "six-functions: summarize value");
  check(
    typeof sixRow[4] === "number" && Number.isFinite(sixRow[4]) && sixRow[4] >= -1 && sixRow[4] <= 1,
    "six-functions: sentiment must be a finite number in range",
  );
  check(sixRow[4] === 0.25, "six-functions: sentiment value");
  check(sixRow[5] === "T:translate input:en->ja", "six-functions: translate value");
  const byPurpose = new Map(sixPayloads.map((payload) => [payload.purpose, payload]));
  check(byPurpose.size === 6, "six-functions: expected one batch per purpose");
  for (const purpose of PURPOSES) {
    const payload = byPurpose.get(purpose);
    check(payload !== undefined && payload.rows.length === 1, `six-functions: batch shape for ${purpose}`);
  }
  check(JSON.stringify(byPurpose.get("COMPLETE").rows[0].args) === JSON.stringify(["complete input"]), "six-functions: complete args");
  check(
    JSON.stringify(byPurpose.get("CLASSIFY").rows[0].args) === JSON.stringify(["classify input", ["a", "b"]]),
    "six-functions: classify args",
  );
  check(
    JSON.stringify(byPurpose.get("EXTRACT").rows[0].args) === JSON.stringify(["extract input", "extract question"]),
    "six-functions: extract args",
  );
  check(JSON.stringify(byPurpose.get("SUMMARIZE").rows[0].args) === JSON.stringify(["summarize input"]), "six-functions: summarize args");
  check(JSON.stringify(byPurpose.get("SENTIMENT").rows[0].args) === JSON.stringify(["sentiment input"]), "six-functions: sentiment args");
  check(
    JSON.stringify(byPurpose.get("TRANSLATE").rows[0].args) === JSON.stringify(["translate input", "en", "ja"]),
    "six-functions: translate args",
  );

  // SQL NULL rows are not sent; empty string is distinct and is sent.
  const beforeNull = await stats();
  const nullResult = await admin(
    `SELECT AI_COMPLETE('${SQL_MODEL}', NULL) AS n1, AI_CLASSIFY(NULL, ['a','b']) AS n2, ` +
      "AI_EXTRACT(NULL, 'q') AS n3, AI_SUMMARIZE(NULL) AS n4, AI_SENTIMENT(NULL) AS n5, " +
      "AI_TRANSLATE(NULL, 'en', 'ja') AS n6, AI_SUMMARIZE('') AS empty, " +
      "AI_CLASSIFY('no-send', NULL) AS classify_null_labels, " +
      "AI_CLASSIFY('no-send', ['x', NULL]) AS classify_bracket_null_labels",
    "sql-null",
  );
  const afterNull = await stats();
  checkStatsClean(afterNull);
  check(afterNull.requests - beforeNull.requests === 1, "sql-null: only empty string should be sent");
  check(afterNull.payloads.length - beforeNull.payloads.length === 1, "sql-null: expected one batch");
  const nullPayload = afterNull.payloads[afterNull.payloads.length - 1];
  check(nullPayload.purpose === "SUMMARIZE", "sql-null: unexpected purpose");
  check(nullPayload.rows.length === 1 && nullPayload.rows[0].id === 0, "sql-null: unexpected batch rows");
  check(JSON.stringify(nullPayload.rows[0].args) === JSON.stringify([""]), "sql-null: empty string args");
  check(nullResult.rows.length === 1 && nullResult.rows[0].length === 9, "sql-null: result shape");
  for (const index of [0, 1, 2, 3, 4, 5, 7, 8]) {
    check(nullResult.rows[0][index] === null, "sql-null: expected NULL result");
  }
  check(nullResult.rows[0][6] === "S:", "sql-null: empty string result");

  // Same inputs reuse within a statement across rows and columns; no cross-statement cache.
  const reuseSql = "SELECT AI_SUMMARIZE(v) AS s, AI_SUMMARIZE(v) AS s2 FROM DUP_T ORDER BY v";
  const beforeReuse1 = await stats();
  const reuse1 = await admin(reuseSql, "reuse-1");
  const afterReuse1 = await stats();
  checkStatsClean(afterReuse1);
  check(afterReuse1.requests - beforeReuse1.requests === 1, "reuse-1: expected one batch");
  const reusePayload1 = afterReuse1.payloads.slice(beforeReuse1.payloads.length);
  check(reusePayload1.length === 1 && reusePayload1[0].rows.length === 2, "reuse-1: duplicate inputs were not collapsed");
  check(reusePayload1[0].purpose === "SUMMARIZE", "reuse-1: purpose");
  check(
    JSON.stringify(
      Array.from(new Set(reusePayload1[0].rows.map((row) => JSON.stringify(row.args)))).sort(),
    ) === JSON.stringify([JSON.stringify(["dup"]), JSON.stringify(["other"])].sort()),
    "reuse-1: unexpected unique args",
  );
  check(
    JSON.stringify(reuse1.rows) === JSON.stringify([["S:dup", "S:dup"], ["S:dup", "S:dup"], ["S:other", "S:other"]]),
    "reuse-1: unexpected rows",
  );
  const beforeReuse2 = await stats();
  const reuse2 = await admin(reuseSql, "reuse-2");
  const afterReuse2 = await stats();
  checkStatsClean(afterReuse2);
  check(afterReuse2.requests - beforeReuse2.requests === 1, "reuse-2: cross-statement cache reused a response");
  check(afterReuse2.payloads.length - beforeReuse2.payloads.length === 1, "reuse-2: expected one batch");
  check(JSON.stringify(reuse2.rows) === JSON.stringify(reuse1.rows), "reuse-2: result mismatch");

  // Invalid response row: ERROR fails the statement, NULL nulls only that row.
  const invSql = "SELECT id, AI_SUMMARIZE(v) AS summary_text FROM INV_T ORDER BY id";
  const beforeInvalid = await stats();
  const invalidFailure = await expectReject(
    "invalid-row-error",
    admin(invSql, "invalid-row-error"),
    /^AI_RESPONSE_INVALID$/,
  );
  const afterInvalid = await stats();
  checkStatsClean(afterInvalid);
  check(afterInvalid.requests - beforeInvalid.requests === 1, "invalid-row-error: expected one call");
  check(afterInvalid.payloads[afterInvalid.payloads.length - 1].rows.length === 2, "invalid-row-error: batch shape");
  await admin("ALTER SESSION SET AI_ROW_ERROR_MODE='NULL'", "row-mode-null");
  const beforeInvalidNull = await stats();
  const invalidNull = await admin(invSql, "invalid-row-null");
  const afterInvalidNull = await stats();
  checkStatsClean(afterInvalidNull);
  check(afterInvalidNull.requests - beforeInvalidNull.requests === 1, "invalid-row-null: expected one call");
  check(
    JSON.stringify(invalidNull.rows) === JSON.stringify([[1, "S:normal text"], [2, null]]),
    "invalid-row-null: expected only invalid row to be NULL",
  );
  await admin("ALTER SESSION SET AI_ROW_ERROR_MODE='ERROR'", "row-mode-error");
  const invalidRowQueryId = await waitForFailedQueryId("AI_RESPONSE_INVALID", "invalid-row-query-history");
  if (invalidFailure.queryId !== undefined) {
    check(
      invalidFailure.queryId.toLowerCase() === invalidRowQueryId,
      "invalid-row-error: response query id does not match original query id",
    );
  }

  // Task 100k rows with only 10 unique inputs: one batch, exact row count, bounded time.
  const beforeBig = await stats();
  const started = process.hrtime.bigint();
  const big = await admin(
    "SELECT AI_SUMMARIZE(a.v) AS s FROM TEN a CROSS JOIN TEN b CROSS JOIN TEN c CROSS JOIN TEN d CROSS JOIN TEN e",
    "100k-rows",
  );
  const bigMs = Number(process.hrtime.bigint() - started) / 1e6;
  const afterBig = await stats();
  checkStatsClean(afterBig);
  check(big.numRows === 100000 && big.rows.length === 100000, "100k-rows: unexpected returned row count");
  check(afterBig.requests - beforeBig.requests === 1, "100k-rows: expected one mock call");
  const bigPayloads = afterBig.payloads.slice(beforeBig.payloads.length);
  check(bigPayloads.length === 1 && bigPayloads[0].purpose === "SUMMARIZE", "100k-rows: unexpected batch purpose");
  check(bigPayloads[0].rows.length === 10, "100k-rows: expected 10 unique batch rows");
  const bigArgs = bigPayloads[0].rows.map((row) => row.args[0]).sort();
  check(
    JSON.stringify(bigArgs) === JSON.stringify(Array.from({ length: 10 }, (_, i) => "r" + i).sort()),
    "100k-rows: unexpected unique batch arguments",
  );
  const counts = new Map();
  for (const row of big.rows) {
    check(row.length === 1 && typeof row[0] === "string", "100k-rows: unexpected output shape");
    counts.set(row[0], (counts.get(row[0]) ?? 0) + 1);
  }
  check(counts.size === 10, "100k-rows: expected 10 distinct output values");
  for (let i = 0; i < 10; i++) {
    check(counts.get("S:r" + i) === 10000, "100k-rows: unexpected value frequency");
  }
  check(bigMs < 15000, "100k-rows: timing limit exceeded");

  // Real SQL policies under a restricted role: only masked, visible, needed values leave.
  const readerToken = await login("AI_SQL_U");
  const reader = (statement, label) => sql(readerToken, statement, label);
  await reader("USE SECONDARY ROLES NONE", "reader-setup");
  await reader(`USE WAREHOUSE ${WH}`, "reader-setup");
  await reader(`USE SCHEMA ${DB}.${SCHEMA}`, "reader-setup");
  const direct = await reader("SELECT id, secret FROM PT ORDER BY id", "policy-direct");
  check(JSON.stringify(direct.rows) === JSON.stringify([[1, "***"], [3, "***"]]), "policy-direct: row access/masking not applied");
  const beforePolicy = await stats();
  const policy = await reader(
    `SELECT id, AI_COMPLETE('${SQL_MODEL}', secret) AS completion, note FROM PT ORDER BY id`,
    "policy-ai",
  );
  const afterPolicy = await stats();
  checkStatsClean(afterPolicy);
  check(afterPolicy.requests - beforePolicy.requests === 1, "policy-ai: expected one mock call");
  check(hasNoStore(policy.cacheControl), "policy-ai: cache-control must include no-store");
  const policyPayloads = afterPolicy.payloads.slice(beforePolicy.payloads.length);
  check(policyPayloads.length === 1, "policy-ai: expected one payload");
  const policyPayload = policyPayloads[0];
  check(policyPayload.purpose === "COMPLETE", "policy-ai: unexpected purpose");
  check(policyPayload.rows.length === 1, "policy-ai: masked inputs were not deduplicated");
  check(policyPayload.rows[0].id === 0, "policy-ai: batch id must start at zero");
  check(JSON.stringify(policyPayload.rows[0].args) === JSON.stringify(["***"]), "policy-ai: exact payload mismatch");
  const policyWire = JSON.stringify(policyPayloads);
  for (const forbidden of [
    "secret1",
    "secret2",
    "secret3",
    "noteA",
    "noteB",
    "noteC",
    "west",
    "east",
    "sql-chat",
  ]) {
    check(!policyWire.includes(forbidden), "policy-ai: forbidden payload content");
  }
  check(
    JSON.stringify(policy.rows) === JSON.stringify([[1, "C:***", "noteA"], [3, "C:***", "noteC"]]),
    "policy-ai: unexpected visible result rows",
  );
  check(!JSON.stringify(policy.rows).includes("secret"), "policy-ai: original value leaked in output");

  // Hidden-row notes and order+limit are also enforced before provider exposure.
  const beforeNestedPolicy = await stats();
  const nestedPolicy = await reader(
    "SELECT id, AI_SUMMARIZE(note) AS summary_text FROM (SELECT id, note FROM PT) nested ORDER BY id",
    "policy-nested",
  );
  const afterNestedPolicy = await stats();
  checkStatsClean(afterNestedPolicy);
  check(afterNestedPolicy.requests - beforeNestedPolicy.requests === 1, "policy-nested: expected one mock call");
  check(hasNoStore(nestedPolicy.cacheControl), "policy-nested: cache-control must include no-store");
  const nestedPayloads = afterNestedPolicy.payloads.slice(beforeNestedPolicy.payloads.length);
  check(nestedPayloads.length === 1, "policy-nested: expected one payload");
  check(nestedPayloads[0].purpose === "SUMMARIZE", "policy-nested: unexpected purpose");
  check(
    JSON.stringify(nestedPayloads[0].rows) ===
      JSON.stringify([{ id: 0, args: ["noteA"] }, { id: 1, args: ["noteC"] }]),
    "policy-nested: exact note payload mismatch",
  );
  const nestedWire = JSON.stringify(nestedPayloads);
  for (const forbidden of ["noteB", "secret1", "secret2", "secret3", "west", "east", "sql-chat"]) {
    check(!nestedWire.includes(forbidden), "policy-nested: forbidden payload content");
  }
  check(
    JSON.stringify(nestedPolicy.rows) === JSON.stringify([[1, "S:noteA"], [3, "S:noteC"]]),
    "policy-nested: unexpected nested result rows",
  );

  const beforeLimitOne = await stats();
  const limitOne = await reader(
    "SELECT id, AI_SUMMARIZE(note) AS summary_text FROM PT ORDER BY id LIMIT 1",
    "policy-limit-one",
  );
  const afterLimitOne = await stats();
  checkStatsClean(afterLimitOne);
  check(afterLimitOne.requests - beforeLimitOne.requests === 1, "policy-limit-one: expected one mock call");
  check(hasNoStore(limitOne.cacheControl), "policy-limit-one: cache-control must include no-store");
  const limitPayloads = afterLimitOne.payloads.slice(beforeLimitOne.payloads.length);
  check(limitPayloads.length === 1, "policy-limit-one: expected one payload");
  check(
    JSON.stringify(limitPayloads[0].rows) === JSON.stringify([{ id: 0, args: ["noteA"] }]),
    "policy-limit-one: exact first-row payload mismatch",
  );
  const limitWire = JSON.stringify(limitPayloads);
  for (const forbidden of ["noteB", "noteC", "secret1", "secret2", "secret3", "west", "east"]) {
    check(!limitWire.includes(forbidden), "policy-limit-one: forbidden payload content");
  }
  check(
    JSON.stringify(limitOne.rows) === JSON.stringify([[1, "S:noteA"]]),
    "policy-limit-one: unexpected limited result rows",
  );

  // Ordinary view + identity SQL UDF still expose only the masked value to the provider.
  const beforeViewUdf = await stats();
  const viewUdf = await reader(
    "SELECT id, AI_SUMMARIZE(SQL_IDENTITY(secret)) AS summary_text FROM PT_VIEW ORDER BY id",
    "policy-view-udf",
  );
  const afterViewUdf = await stats();
  checkStatsClean(afterViewUdf);
  check(afterViewUdf.requests - beforeViewUdf.requests === 1, "policy-view-udf: expected one mock call");
  check(hasNoStore(viewUdf.cacheControl), "policy-view-udf: cache-control must include no-store");
  const viewUdfPayloads = afterViewUdf.payloads.slice(beforeViewUdf.payloads.length);
  check(viewUdfPayloads.length === 1, "policy-view-udf: expected one payload");
  check(viewUdfPayloads[0].purpose === "SUMMARIZE", "policy-view-udf: unexpected purpose");
  check(
    JSON.stringify(viewUdfPayloads[0].rows) === JSON.stringify([{ id: 0, args: ["***"] }]),
    "policy-view-udf: exact masked payload mismatch",
  );
  const viewUdfWire = JSON.stringify(viewUdfPayloads);
  for (const forbidden of ["secret1", "secret2", "secret3", "noteA", "noteB", "noteC", "west", "east"]) {
    check(!viewUdfWire.includes(forbidden), "policy-view-udf: forbidden payload content");
  }
  check(
    JSON.stringify(viewUdf.rows) === JSON.stringify([[1, "S:***"], [3, "S:***"]]),
    "policy-view-udf: unexpected masked result rows",
  );

  // History: SQL query id/purpose/caller recorded; inputs/outputs are not retained.
  const historyRun = await admin(`SELECT AI_SUMMARIZE('${HISTORY_SENTINEL}') AS h`, "history-sentinel");
  check(historyRun.rows[0]?.[0] === "S:" + HISTORY_SENTINEL, "history-sentinel: result");
  const monitorToken = await login("AI_SQL_MON_U");
  const monitor = (statement, label) => sql(monitorToken, statement, label);
  await monitor("USE SECONDARY ROLES NONE", "history-setup");
  const history = await monitor("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY", "history");
  const columnIndex = new Map(history.columns.map((name, index) => [name.toUpperCase(), index]));
  for (const required of [
    "QUERY_ID",
    "CALLER",
    "MODEL_ID",
    "PURPOSE",
    "ROUTE",
    "STATE",
    "PRICING_VERSION",
    "ERROR_CODE",
  ]) {
    check(columnIndex.has(required), `history: missing column ${required}`);
  }
  const historyRows = history.rows.map((values) => {
    const row = {};
    for (const [name, index] of columnIndex) row[name] = values[index];
    return row;
  });
  const historyText = JSON.stringify(historyRows);
  check(!historyText.includes(HISTORY_SENTINEL), "history: input/output leaked into history");
  const reuseRow = historyRows.find(
    (row) =>
      String(row.QUERY_ID ?? "").toLowerCase() === String(reuse2.queryId ?? "").toLowerCase() &&
      row.PURPOSE === "SUMMARIZE",
  );
  check(reuseRow !== undefined, "history: missing SQL AI attempt row");
  check(reuseRow.CALLER === "SQL", "history: expected SQL caller");
  check(reuseRow.STATE === "SUCCEEDED", "history: expected SUCCEEDED state");
  check(reuseRow.MODEL_ID !== null && reuseRow.MODEL_ID !== undefined, "history: missing model id");
  check(reuseRow.ROUTE === ROUTE_ID, "history: unexpected route id");
  check(reuseRow.PRICING_VERSION === ROUTE_VERSION, "history: unexpected pricing version");
  check(
    historyRows.some((row) => row.STATE === "REJECTED" && row.ERROR_CODE === "AI_DATA_SCOPE_VIOLATION"),
    "history: missing metadata-only rejection",
  );
  const invalidUsageRows = historyRows.filter(
    (row) => String(row.QUERY_ID ?? "").toLowerCase() === invalidRowQueryId,
  );
  check(invalidUsageRows.length === 1, "history: expected one invalid-row usage failure");
  check(invalidUsageRows[0].STATE === "FAILED", "history: invalid-row usage state");
  check(invalidUsageRows[0].ERROR_CODE === "AI_RESPONSE_INVALID", "history: invalid-row usage error code");
  check(invalidUsageRows[0].CALLER === "SQL", "history: invalid-row usage caller");
  check(invalidUsageRows[0].PURPOSE === "SUMMARIZE", "history: invalid-row usage purpose");

  // Revoking model USAGE blocks SQL functions before sending.
  await admin(`REVOKE USAGE ON AI MODEL ${SQL_MODEL} FROM ROLE AI_SQL_READER`, "revoke-usage");
  const beforeRevoke = await stats();
  await expectReject(
    "usage-revoked",
    reader("SELECT AI_SUMMARIZE('revoked_sentinel') AS summary_text", "usage-revoked"),
    /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
  );
  const afterRevoke = await stats();
  checkStatsClean(afterRevoke);
  check(afterRevoke.requests === beforeRevoke.requests, "usage-revoked: request was sent");

  // Nested AI and AI in WHERE are rejected before sending.
  const beforeUnsupported = await stats();
  for (const [label, statement] of [
    ["nested-ai", `SELECT AI_SUMMARIZE(AI_COMPLETE('${SQL_MODEL}', 'nested_sentinel')) AS summary_text`],
    ["where-ai", "SELECT id FROM PT WHERE AI_CLASSIFY(secret, ['a','b']) = 'a'"],
  ]) {
    await expectReject(label, admin(statement, label), /^(FEATURE_NOT_SUPPORTED|SYNTAX_ERROR)$/);
  }
  const afterUnsupported = await stats();
  checkStatsClean(afterUnsupported);
  check(afterUnsupported.requests === beforeUnsupported.requests, "unsupported-statement: request was sent");

  // 100k unique inputs: 782 batches (781x128 + last 32), distinct outputs, guarded timeout.
  await admin("ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 300", "unique-timeout");
  const beforeUnique = await stats();
  const uniqueStarted = process.hrtime.bigint();
  const unique = await admin(
    "SELECT AI_SUMMARIZE(a.v||b.v||c.v||d.v||e.v) AS summary_text " +
      "FROM TEN a CROSS JOIN TEN b CROSS JOIN TEN c CROSS JOIN TEN d CROSS JOIN TEN e",
    "100k-unique",
  );
  const uniqueMs = Number(process.hrtime.bigint() - uniqueStarted) / 1e6;
  await admin("ALTER SESSION UNSET STATEMENT_TIMEOUT_IN_SECONDS", "unique-timeout-reset");
  const afterUnique = await stats();
  checkStatsClean(afterUnique);
  check(hasNoStore(unique.cacheControl), "100k-unique: cache-control must include no-store");
  check(unique.numRows === 100000 && unique.rows.length === 100000, "100k-unique: unexpected returned row count");
  check(afterUnique.requests - beforeUnique.requests === 782, "100k-unique: expected 782 mock calls");
  check(afterUnique.totalRows - beforeUnique.totalRows === 100000, "100k-unique: expected 100000 sent rows");
  check(
    afterUnique.uniqueRows - beforeUnique.uniqueRows === 100000,
    "100k-unique: sent inputs were not all distinct",
  );
  const uniqueBatchSizes = afterUnique.batchSizes.slice(beforeUnique.batchSizes.length);
  check(uniqueBatchSizes.length === 782, "100k-unique: expected 782 batch sizes");
  let tailBatches = 0;
  let sentRows = 0;
  for (let index = 0; index < uniqueBatchSizes.length; index++) {
    const size = uniqueBatchSizes[index];
    sentRows += size;
    const expected = index === 781 ? 32 : 128;
    check(size === expected, "100k-unique: unexpected batch order or size");
    if (size === 32) tailBatches++;
  }
  check(tailBatches === 1, "100k-unique: expected last batch of 32");
  check(sentRows === 100000, "100k-unique: batch sizes did not sum to 100000");
  check(afterUnique.payloads.length === beforeUnique.payloads.length, "100k-unique: large batches must not be logged");
  const uniqueOutputs = new Set();
  for (const row of unique.rows) {
    check(row.length === 1 && typeof row[0] === "string", "100k-unique: unexpected output shape");
    check(/^S:r[0-9]r[0-9]r[0-9]r[0-9]r[0-9]$/.test(row[0]), "100k-unique: unexpected output value");
    uniqueOutputs.add(row[0]);
  }
  check(uniqueOutputs.size === 100000, "100k-unique: outputs were not distinct");
  check(uniqueMs < 300000, "100k-unique: timing limit exceeded");

  // Dedicated end coverage for ARRAY_CONSTRUCT label handling after both 100k cases.
  const beforeNullArray = await stats();
  const nullArray = await admin(
    "SELECT AI_CLASSIFY('no-send', ARRAY_CONSTRUCT('x', NULL)) AS classify_array_null_labels",
    "av-null-array",
  );
  const afterNullArray = await stats();
  checkStatsClean(afterNullArray);
  check(afterNullArray.requests === beforeNullArray.requests, "av-null-array: request was sent");
  check(afterNullArray.payloads.length === beforeNullArray.payloads.length, "av-null-array: payload was logged");
  check(hasNoStore(nullArray.cacheControl), "av-null-array: cache-control must include no-store");
  check(JSON.stringify(nullArray.rows) === JSON.stringify([[null]]), "av-null-array: expected NULL result");

  const beforePositiveArray = await stats();
  const positiveArray = await admin(
    "SELECT AI_CLASSIFY('array positive', ARRAY_CONSTRUCT('a','b')) AS classify_array_labels",
    "av-positive-array",
  );
  const afterPositiveArray = await stats();
  checkStatsClean(afterPositiveArray);
  check(
    afterPositiveArray.requests - beforePositiveArray.requests === 1,
    "av-positive-array: expected one mock call",
  );
  check(hasNoStore(positiveArray.cacheControl), "av-positive-array: cache-control must include no-store");
  const positiveArrayPayloads = afterPositiveArray.payloads.slice(beforePositiveArray.payloads.length);
  check(positiveArrayPayloads.length === 1, "av-positive-array: expected one payload");
  check(positiveArrayPayloads[0].purpose === "CLASSIFY", "av-positive-array: unexpected purpose");
  check(
    JSON.stringify(positiveArrayPayloads[0].rows) ===
      JSON.stringify([{ id: 0, args: ["array positive", ["a", "b"]] }]),
    "av-positive-array: exact payload mismatch",
  );
  const expectedPositiveArray = pickLabel("array positive", ["a", "b"]);
  check(
    JSON.stringify(positiveArray.rows) === JSON.stringify([[expectedPositiveArray]]),
    "av-positive-array: exact reply mismatch",
  );

  // Semi-structured dynamic arguments are rejected before sending; explicit
  // conversions to strings remain accepted.
  await setup([
    "CREATE TABLE ARG_T (id BIGINT, payload VARIANT, obj OBJECT, arr ARRAY, json_null VARIANT, note VARCHAR)",
    `INSERT INTO ARG_T VALUES (1, PARSE_JSON('{"user":{"name":"Ada"},"items":[10,20]}'), PARSE_JSON('{"o":1}'), PARSE_JSON('[1,2]'), PARSE_JSON('null'), 'noteA')`,
    "CREATE VIEW ARG_V AS SELECT id, payload, obj, arr, json_null, note, payload::VARCHAR AS payload_text, TO_JSON(payload) AS payload_json FROM ARG_T",
    "CREATE VIEW ARG_MIX_V AS SELECT COALESCE(payload, 'x') AS j FROM ARG_T",
    "CREATE VIEW ARG_MIX_V2 AS SELECT j FROM ARG_MIX_V",
    "CREATE VIEW ARG_MIX_V_TEXT AS SELECT COALESCE(payload, 'x')::VARCHAR AS j FROM ARG_T",
  ]);
  async function expectNoAiSend(label, statement) {
    const before = await stats();
    await expectReject(label, admin(statement, label), /^INVALID_PARAMETER_VALUE$/);
    const after = await stats();
    checkStatsClean(after);
    check(after.requests === before.requests, `${label}: request was sent`);
    check(after.payloads.length === before.payloads.length, `${label}: payload was logged`);
  }
  for (const [label, statement] of [
    ["arg-variant-whole", "SELECT AI_SUMMARIZE(payload) AS s FROM ARG_T"],
    ["arg-variant-path", "SELECT AI_SUMMARIZE(payload:user.name) AS s FROM ARG_T"],
    ["arg-variant-json-null", "SELECT AI_SUMMARIZE(json_null) AS s FROM ARG_T"],
    ["arg-parse-json-null", "SELECT AI_SUMMARIZE(PARSE_JSON('null')) AS s"],
    ["arg-object", "SELECT AI_SUMMARIZE(obj) AS s FROM ARG_T"],
    ["arg-array", "SELECT AI_SUMMARIZE(arr) AS s FROM ARG_T"],
    ["arg-multiple", "SELECT AI_TRANSLATE(note, obj, arr) AS s FROM ARG_T"],
    ["arg-alias", "SELECT AI_SUMMARIZE(x) AS s FROM (SELECT payload AS x FROM ARG_T) q"],
    ["arg-view", "SELECT AI_SUMMARIZE(payload) AS s FROM ARG_V"],
    ["arg-cte", "WITH c AS (SELECT arr AS a FROM ARG_T) SELECT AI_SUMMARIZE(a) AS s FROM c"],
    ["arg-mixed-view", "SELECT AI_SUMMARIZE(j) AS s FROM ARG_MIX_V"],
    ["arg-mixed-view-nested", "SELECT AI_SUMMARIZE(j) AS s FROM ARG_MIX_V2"],
    ["arg-coalesce-mixed", "SELECT AI_SUMMARIZE(COALESCE(payload, 'x')) AS s FROM ARG_T"],
    ["arg-ifnull-mixed", "SELECT AI_SUMMARIZE(IFNULL(payload, 'x')) AS s FROM ARG_T"],
    ["arg-nvl-mixed", "SELECT AI_SUMMARIZE(NVL(payload, 'x')) AS s FROM ARG_T"],
    ["arg-nullif-mixed", "SELECT AI_SUMMARIZE(NULLIF(payload, 'x')) AS s FROM ARG_T"],
    [
      "arg-case-mixed",
      "SELECT AI_SUMMARIZE(CASE WHEN note = 'null' THEN payload ELSE 'ok' END) AS s FROM ARG_T",
    ],
    [
      "arg-union-mixed",
      "SELECT AI_SUMMARIZE(j) AS s FROM (SELECT payload AS j FROM ARG_T UNION ALL SELECT 'x' AS j) u",
    ],
    [
      "arg-values-mixed",
      "SELECT AI_SUMMARIZE(x) AS s FROM (VALUES (PARSE_JSON('[1]')), ('t')) d(x)",
    ],
  ]) {
    await expectNoAiSend(label, statement);
  }

  const beforeTextExpr = await stats();
  const textExpr = await admin(
    "SELECT AI_SUMMARIZE(UPPER(note)) AS u, AI_SUMMARIZE(note || '!') AS c, " +
      "AI_SUMMARIZE(COALESCE(note, 'x')) AS n FROM ARG_T",
    "arg-text-expr",
  );
  const afterTextExpr = await stats();
  checkStatsClean(afterTextExpr);
  check(afterTextExpr.requests - beforeTextExpr.requests === 1, "arg-text-expr: expected one mock call");
  check(
    JSON.stringify(textExpr.rows) === JSON.stringify([["S:NOTEA", "S:noteA!", "S:noteA"]]),
    "arg-text-expr: unexpected text expression result",
  );

  const beforeConverted = await stats();
  const converted = await admin(
    "SELECT AI_SUMMARIZE(payload::VARCHAR) AS p, AI_SUMMARIZE(obj::VARCHAR) AS o, " +
      "AI_SUMMARIZE(arr::VARCHAR) AS a, AI_SUMMARIZE(TO_JSON(json_null)) AS jn, " +
      "AI_SUMMARIZE(json_null::VARCHAR) AS cn, AI_SUMMARIZE(payload:user.name::VARCHAR) AS path " +
      "FROM ARG_T",
    "arg-converted",
  );
  const afterConverted = await stats();
  checkStatsClean(afterConverted);
  check(afterConverted.requests - beforeConverted.requests === 1, "arg-converted: expected one mock call");
  check(hasNoStore(converted.cacheControl), "arg-converted: cache-control must include no-store");
  const convertedPayloads = afterConverted.payloads.slice(beforeConverted.payloads.length);
  check(convertedPayloads.length === 1, "arg-converted: expected one payload");
  check(convertedPayloads[0].purpose === "SUMMARIZE", "arg-converted: unexpected purpose");
  check(
    JSON.stringify(convertedPayloads[0].rows.map((row) => row.args)) ===
      JSON.stringify([
        ['{"user":{"name":"Ada"},"items":[10,20]}'],
        ['{"o":1}'],
        ["[1,2]"],
        ["null"],
        ["Ada"],
      ]),
    "arg-converted: unexpected converted args",
  );
  check(
    JSON.stringify(converted.rows) ===
      JSON.stringify([[
        'S:{"user":{"name":"Ada"},"items":[10,20]}',
        'S:{"o":1}',
        "S:[1,2]",
        "S:null",
        null,
        "S:Ada",
      ]]),
    "arg-converted: unexpected converted result",
  );

  const beforeViewConverted = await stats();
  const viewConverted = await admin(
    "SELECT AI_SUMMARIZE(payload_text) AS t, AI_SUMMARIZE(payload_json) AS j, AI_SUMMARIZE(note) AS n FROM ARG_V",
    "arg-view-converted",
  );
  const afterViewConverted = await stats();
  checkStatsClean(afterViewConverted);
  check(
    afterViewConverted.requests - beforeViewConverted.requests === 1,
    "arg-view-converted: expected one mock call",
  );
  check(
    JSON.stringify(viewConverted.rows) ===
      JSON.stringify([[
        'S:{"user":{"name":"Ada"},"items":[10,20]}',
        'S:{"user":{"name":"Ada"},"items":[10,20]}',
        "S:noteA",
      ]]),
    "arg-view-converted: unexpected view result",
  );

  const beforeMixedViewText = await stats();
  const mixedViewText = await admin(
    "SELECT AI_SUMMARIZE(j) AS s FROM ARG_MIX_V_TEXT",
    "arg-mixed-view-converted",
  );
  const afterMixedViewText = await stats();
  checkStatsClean(afterMixedViewText);
  check(
    afterMixedViewText.requests - beforeMixedViewText.requests === 1,
    "arg-mixed-view-converted: expected one mock call",
  );
  check(
    JSON.stringify(mixedViewText.rows) ===
      JSON.stringify([['S:{"user":{"name":"Ada"},"items":[10,20]}']]),
    "arg-mixed-view-converted: unexpected converted view result",
  );

  // Query control while an AI statement is evaluating a slow provider send.
  const cancelTag = "ai_sql_cancel_" + runId;
  await admin(`ALTER SESSION SET QUERY_TAG = '${cancelTag}'`, "cancel-tag");
  const beforeCancel = await stats();
  const slowCancel = admin(`SELECT AI_SUMMARIZE('${SLOW_MARKER}_cancel') AS slow_text`, "slow-cancel");
  void slowCancel.catch(() => undefined);
  await waitForMockRequest(beforeCancel.requests, "slow-cancel");
  const cancelId = await waitForActiveQuery(adminToken, cancelTag, "slow-cancel");
  const readerActive = await activeQueries(readerToken, "slow-cancel-reader");
  check(
    !readerActive.some((query) => String(query?.query_id ?? "").toLowerCase() === cancelId.toLowerCase()),
    "slow-cancel: leaked another user's active query",
  );
  await expectReject(
    "slow-cancel-other",
    reader(`SELECT SYSTEM$CANCEL_QUERY('${cancelId}')`, "slow-cancel-other"),
    /^OBJECT_NOT_FOUND$/,
  );
  check(
    (await activeQueries(adminToken, "slow-cancel-still")).some(
      (query) => String(query?.query_id ?? "").toLowerCase() === cancelId.toLowerCase(),
    ),
    "slow-cancel: unauthorized cancel removed query",
  );
  const cancelled = await admin(`SELECT SYSTEM$CANCEL_QUERY('${cancelId}')`, "slow-cancel-self");
  check(JSON.stringify(cancelled.rows) === JSON.stringify([[cancelId]]), "slow-cancel: unexpected cancel result");
  await expectReject("slow-cancel-result", slowCancel, /^QUERY_CANCELLED$/);
  await waitForInactiveQuery(adminToken, cancelId, "slow-cancel-cleanup");
  const afterCancel = await stats();
  checkStatsClean(afterCancel);
  check(afterCancel.requests - beforeCancel.requests === 1, "slow-cancel: unexpected extra provider requests");

  const abortTag = "ai_sql_abort_" + runId;
  await admin(`ALTER SESSION SET QUERY_TAG = '${abortTag}'`, "abort-tag");
  const beforeAbort = await stats();
  const slowAbort = admin(`SELECT AI_SUMMARIZE('${SLOW_MARKER}_abort') AS slow_text`, "slow-abort");
  void slowAbort.catch(() => undefined);
  await waitForMockRequest(beforeAbort.requests, "slow-abort");
  const abortId = await waitForActiveQuery(adminToken, abortTag, "slow-abort");
  await admin(`ALTER WAREHOUSE ${WH} ABORT ALL QUERIES`, "slow-abort-cancel");
  await expectReject("slow-abort-result", slowAbort, /^QUERY_CANCELLED$/);
  await waitForInactiveQuery(adminToken, abortId, "slow-abort-cleanup");
  const afterAbort = await stats();
  checkStatsClean(afterAbort);
  check(afterAbort.requests - beforeAbort.requests === 1, "slow-abort: unexpected extra provider requests");

  const whMonitor = `WH_MON_${runId}`;
  const monMonitor = `MON_${runId}`;
  await admin("ALTER SESSION UNSET QUERY_TAG", "monitor-tag-reset");
  await setup([
    `CREATE WAREHOUSE ${whMonitor} AUTO_SUSPEND = 0`,
    `CREATE RESOURCE MONITOR ${monMonitor} WITH CREDIT_QUOTA = 1 TRIGGERS ON 100 PERCENT DO SUSPEND_IMMEDIATE`,
    `USE WAREHOUSE ${whMonitor}`,
    "SELECT 1",
    `ALTER WAREHOUSE ${whMonitor} SET RESOURCE_MONITOR = ${monMonitor}`,
  ]);
  const monitorTag = "ai_sql_monitor_" + runId;
  await admin(`ALTER SESSION SET QUERY_TAG = '${monitorTag}'`, "monitor-tag");
  const beforeMonitor = await stats();
  const slowMonitor = admin(`SELECT AI_SUMMARIZE('${SLOW_MARKER}_monitor') AS slow_text`, "slow-monitor");
  void slowMonitor.catch(() => undefined);
  await waitForMockRequest(beforeMonitor.requests, "slow-monitor");
  const monitorId = await waitForActiveQuery(adminToken, monitorTag, "slow-monitor");
  await expectReject("slow-monitor-result", slowMonitor, /^QUERY_CANCELLED$/);
  await waitForInactiveQuery(adminToken, monitorId, "slow-monitor-cleanup");
  const afterMonitor = await stats();
  checkStatsClean(afterMonitor);
  check(afterMonitor.requests - beforeMonitor.requests === 1, "slow-monitor: unexpected extra provider requests");
  await admin("ALTER SESSION UNSET QUERY_TAG", "monitor-cleanup");
  await admin(`ALTER WAREHOUSE ${whMonitor} UNSET RESOURCE_MONITOR`, "monitor-cleanup");
  await admin(`USE WAREHOUSE ${WH}`, "monitor-cleanup");
  await admin(`DROP RESOURCE MONITOR ${monMonitor}`, "monitor-cleanup");

  const beforeRecovered = await stats();
  const recovered = await admin("SELECT AI_SUMMARIZE('after_cancel_control') AS summary_text", "query-control-recovered");
  const afterRecovered = await stats();
  checkStatsClean(afterRecovered);
  check(afterRecovered.requests - beforeRecovered.requests === 1, "query-control-recovered: expected one mock call");
  check(
    JSON.stringify(recovered.rows) === JSON.stringify([["S:after_cancel_control"]]),
    "query-control-recovered: unexpected result",
  );

  // 2-23 vector operations, Arrow FixedSizeList, AI_EMBED and optional 1M benchmark.
  async function expectVectorReject(label, statement, pattern, detail) {
    const before = await stats();
    const rejected = await expectReject(label, admin(statement, label), pattern, detail);
    const after = await stats();
    checkStatsClean(after);
    check(after.requests === before.requests, `${label}: provider request was sent`, {
      before: before.requests,
      after: after.requests,
    });
    return rejected;
  }

  async function expectEmbeddingFailure(label, statement, pattern, detail) {
    const before = await stats();
    const rejected = await expectReject(label, admin(statement, label), pattern, detail);
    const after = await stats();
    checkStatsClean(after);
    check(after.requests - before.requests === 1, `${label}: expected one embedding request`, {
      before: before.requests,
      after: after.requests,
    });
    check(after.embeddingRequests - before.embeddingRequests === 1, `${label}: expected one embeddings call`, {
      before: before.embeddingRequests,
      after: after.embeddingRequests,
    });
    return { before, after, rejected };
  }

  // Vector arithmetic works while AI is disabled and never sends a request.
  await admin("ALTER ACCOUNT SET AI_ENABLED=FALSE", "vector-ai-disabled");
  const beforeDisabledOps = await stats();
  const disabledOps = await admin(
    "SELECT VECTOR_INNER_PRODUCT(CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[0,1,0]' AS VECTOR(FLOAT,3))) AS ip, " +
      "VECTOR_L2_DISTANCE(CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[0,1,0]' AS VECTOR(FLOAT,3))) AS l2, " +
      "VECTOR_COSINE_SIMILARITY(CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS cos",
    "vector-ops-ai-disabled",
  );
  const afterDisabledOps = await stats();
  checkStatsClean(afterDisabledOps);
  check(afterDisabledOps.requests === beforeDisabledOps.requests, "vector-ops-ai-disabled: provider request was sent");
  check(disabledOps.rows.length === 1 && disabledOps.rows[0].length === 3, "vector-ops-ai-disabled: result shape", {
    rows: disabledOps.rows,
  });
  checkNumberClose(disabledOps.rows[0][0], 0, "vector-ops-ai-disabled: inner product");
  checkNumberClose(disabledOps.rows[0][1], Math.SQRT2, "vector-ops-ai-disabled: l2 distance");
  checkNumberClose(disabledOps.rows[0][2], 1, "vector-ops-ai-disabled: cosine similarity");
  await expectReject(
    "vector-ai-disabled-embed",
    admin(`SELECT AI_EMBED('${SQL_EMBED_MODEL}', 'disabled_sentinel') AS embedding`, "vector-ai-disabled-embed"),
    /^AI_UNAVAILABLE$/,
    { model: SQL_EMBED_MODEL, marker: "disabled_sentinel" },
  );
  const afterDisabledEmbed = await stats();
  checkStatsClean(afterDisabledEmbed);
  check(afterDisabledEmbed.requests === afterDisabledOps.requests, "vector-ai-disabled-embed: request was sent");
  check(
    afterDisabledEmbed.embeddingPayloads.length === afterDisabledOps.embeddingPayloads.length,
    "vector-ai-disabled-embed: payload was logged",
  );
  await admin("ALTER ACCOUNT SET AI_ENABLED=TRUE", "vector-ai-enabled");

  // METADATA_ONLY also refuses AI_EMBED without contacting the provider.
  await admin("ALTER ACCOUNT SET AI_DATA_SCOPE='METADATA_ONLY'", "vector-scope-metadata");
  const beforeScopeEmbed = await stats();
  await expectReject(
    "vector-scope-embed",
    admin(`SELECT AI_EMBED('${SQL_EMBED_MODEL}', 'scope_sentinel') AS embedding`, "vector-scope-embed"),
    /^AI_DATA_SCOPE_VIOLATION$/,
    { model: SQL_EMBED_MODEL },
  );
  const afterScopeEmbed = await stats();
  checkStatsClean(afterScopeEmbed);
  check(afterScopeEmbed.requests === beforeScopeEmbed.requests, "vector-scope-embed: request was sent");
  await admin("ALTER ACCOUNT SET AI_DATA_SCOPE='MASKED_DATA'", "vector-scope-restore");

  // AI_EMBED: 3 inputs, reversed data order, index mapping and Arrow type.
  const alphaText = "embed-alpha";
  const betaText = "embed-beta";
  const gammaText = "embed-gamma";
  const expectedAlpha = embeddingFor(alphaText);
  const expectedBeta = embeddingFor(betaText);
  const expectedGamma = embeddingFor(gammaText);
  check(
    JSON.stringify(expectedAlpha) !== JSON.stringify(expectedBeta) &&
      JSON.stringify(expectedBeta) !== JSON.stringify(expectedGamma) &&
      JSON.stringify(expectedAlpha) !== JSON.stringify(expectedGamma),
    "vector-embed-generate: synthetic embeddings must be distinct",
  );
  const beforeGen = await stats();
  const generated = await admin(
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', '${alphaText}') AS e_alpha, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${betaText}') AS e_beta, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${gammaText}') AS e_gamma`,
    "vector-embed-generate",
  );
  const afterGen = await stats();
  checkStatsClean(afterGen);
  check(hasNoStore(generated.cacheControl), "vector-embed-generate: cache-control must include no-store");
  check(afterGen.requests - beforeGen.requests === 1, "vector-embed-generate: expected one embedding request", {
    before: beforeGen.requests,
    after: afterGen.requests,
  });
  check(afterGen.embeddingRequests - beforeGen.embeddingRequests === 1, "vector-embed-generate: expected one call", {
    before: beforeGen.embeddingRequests,
    after: afterGen.embeddingRequests,
  });
  check(afterGen.embeddingRows - beforeGen.embeddingRows === 3, "vector-embed-generate: expected three sent inputs", {
    before: beforeGen.embeddingRows,
    after: afterGen.embeddingRows,
  });
  const genPayloads = afterGen.embeddingPayloads.slice(beforeGen.embeddingPayloads.length);
  check(genPayloads.length === 1, "vector-embed-generate: expected one payload", { genPayloads });
  check(genPayloads[0].model === ROUTE_EMBED_MODEL, "vector-embed-generate: unexpected model", { payload: genPayloads[0] });
  check(
    JSON.stringify([...genPayloads[0].input].sort()) ===
      JSON.stringify([alphaText, betaText, gammaText].sort()),
    "vector-embed-generate: unexpected input set",
    { input: genPayloads[0].input },
  );
  check(generated.rows.length === 1 && generated.rows[0].length === 3, "vector-embed-generate: result shape", {
    rows: generated.rows,
  });
  for (const [index, expected] of [[0, expectedAlpha], [1, expectedBeta], [2, expectedGamma]]) {
    checkVectorField(generated, index, EMBED_DIMENSION, `vector-embed-generate[${index}]`);
    checkVectorArray(generated.rows[0][index], expected, `vector-embed-generate[${index}]`);
  }

  // Duplicate inputs are deduplicated within a statement and restored per row.
  const beforeDedupe = await stats();
  const dedupe = await admin(
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', v) AS embedding FROM DUP_T ORDER BY v`,
    "vector-embed-dedupe",
  );
  const afterDedupe = await stats();
  checkStatsClean(afterDedupe);
  check(afterDedupe.requests - beforeDedupe.requests === 1, "vector-embed-dedupe: expected one embedding request");
  check(afterDedupe.embeddingRows - beforeDedupe.embeddingRows === 2, "vector-embed-dedupe: duplicate inputs were sent");
  const dedupePayloads = afterDedupe.embeddingPayloads.slice(beforeDedupe.embeddingPayloads.length);
  check(dedupePayloads.length === 1, "vector-embed-dedupe: expected one payload", { dedupePayloads });
  check(
    JSON.stringify([...dedupePayloads[0].input].sort()) === JSON.stringify(["dup", "other"].sort()),
    "vector-embed-dedupe: unexpected unique inputs",
    { input: dedupePayloads[0].input },
  );
  check(dedupe.numRows === 3, "vector-embed-dedupe: expected three rows", { rows: dedupe.rows });
  checkVectorField(dedupe, 0, EMBED_DIMENSION, "vector-embed-dedupe");
  checkVectorArray(dedupe.rows[0][0], embeddingFor("dup"), "vector-embed-dedupe row 0");
  checkVectorArray(dedupe.rows[1][0], embeddingFor("dup"), "vector-embed-dedupe row 1");
  checkVectorArray(dedupe.rows[2][0], embeddingFor("other"), "vector-embed-dedupe row 2");

  // SQL NULL is not sent; empty string is sent; all-NULL and 0-row types are known.
  const beforeNullEmbed = await stats();
  const nullEmbed = await admin(
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', NULL) AS n, AI_EMBED('${SQL_EMBED_MODEL}', '') AS e`,
    "vector-embed-null",
  );
  const afterNullEmbed = await stats();
  checkStatsClean(afterNullEmbed);
  check(afterNullEmbed.requests - beforeNullEmbed.requests === 1, "vector-embed-null: expected one embedding request");
  check(afterNullEmbed.embeddingRows - beforeNullEmbed.embeddingRows === 1, "vector-embed-null: NULL row was sent");
  const nullPayloads = afterNullEmbed.embeddingPayloads.slice(beforeNullEmbed.embeddingPayloads.length);
  check(nullPayloads.length === 1, "vector-embed-null: expected one payload", { nullPayloads });
  check(JSON.stringify(nullPayloads[0].input) === JSON.stringify([""]), "vector-embed-null: empty string payload mismatch", {
    input: nullPayloads[0].input,
  });
  checkVectorField(nullEmbed, 0, EMBED_DIMENSION, "vector-embed-null.n");
  checkVectorField(nullEmbed, 1, EMBED_DIMENSION, "vector-embed-null.e");
  check(nullEmbed.numRows === 1 && nullEmbed.rows[0][0] === null, "vector-embed-null: expected NULL row");
  checkVectorArray(nullEmbed.rows[0][1], embeddingFor(""), "vector-embed-null: empty string result");

  const beforeAllNull = await stats();
  const allNull = await admin(
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', v) AS embedding FROM VEC_NULL_T`,
    "vector-embed-all-null",
  );
  const afterAllNull = await stats();
  checkStatsClean(afterAllNull);
  check(afterAllNull.requests === beforeAllNull.requests, "vector-embed-all-null: request was sent");
  check(
    afterAllNull.embeddingPayloads.length === beforeAllNull.embeddingPayloads.length,
    "vector-embed-all-null: payload was logged",
  );
  check(allNull.numRows === 1 && allNull.rows[0][0] === null, "vector-embed-all-null: expected NULL row", {
    rows: allNull.rows,
  });
  checkVectorField(allNull, 0, EMBED_DIMENSION, "vector-embed-all-null");

  const beforeEmpty = await stats();
  const empty = await admin(
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', v) AS embedding FROM VEC_EMPTY_T`,
    "vector-embed-empty",
  );
  const afterEmpty = await stats();
  checkStatsClean(afterEmpty);
  check(afterEmpty.requests === beforeEmpty.requests, "vector-embed-empty: request was sent");
  check(empty.numRows === 0 && empty.rows.length === 0, "vector-embed-empty: expected zero rows", { rows: empty.rows });
  checkVectorField(empty, 0, EMBED_DIMENSION, "vector-embed-empty");

  // Generated Arrow vectors -> JSON string -> explicit CAST -> 2-column INSERT VALUES.
  const alphaJson = JSON.stringify(generated.rows[0][0]);
  const betaJson = JSON.stringify(generated.rows[0][1]);
  const gammaJson = JSON.stringify(generated.rows[0][2]);
  await admin(
    `INSERT INTO VEC_DOCS VALUES ` +
      `(1, CAST('${alphaJson}' AS VECTOR(FLOAT,3)), CAST('${betaJson}' AS VECTOR(FLOAT,3)), 'alpha-beta'), ` +
      `(2, CAST('${gammaJson}' AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3)), 'gamma-unit'), ` +
      `(3, CAST('[1,1,0]' AS VECTOR(FLOAT,3)), CAST('[0,1,0]' AS VECTOR(FLOAT,3)), 'diag'), ` +
      `(4, CAST('[-1,0,0]' AS VECTOR(FLOAT,3)), CAST('[0,0,1]' AS VECTOR(FLOAT,3)), 'neg'), ` +
      `(5, CAST('[0,0,1]' AS VECTOR(FLOAT,3)), CAST('[0,1,0]' AS VECTOR(FLOAT,3)), 'z'), ` +
      `(6, CAST('[0,1,0]' AS VECTOR(FLOAT,3)), CAST('[0,0,1]' AS VECTOR(FLOAT,3)), 'y'), ` +
      `(7, NULL, NULL, 'null-row')`,
    "vector-insert-values",
  );
  const reread = await admin(
    "SELECT id, embedding, alt_embedding FROM VEC_DOCS ORDER BY id",
    "vector-reread",
  );
  const expectedDocs = [
    [1, expectedAlpha, expectedBeta],
    [2, expectedGamma, [1, 0, 0]],
    [3, [1, 1, 0], [0, 1, 0]],
    [4, [-1, 0, 0], [0, 0, 1]],
    [5, [0, 0, 1], [0, 1, 0]],
    [6, [0, 1, 0], [0, 0, 1]],
    [7, null, null],
  ];
  check(reread.numRows === expectedDocs.length, "vector-reread: unexpected row count", {
    expected: expectedDocs.length,
    actual: reread.numRows,
  });
  checkVectorField(reread, 1, EMBED_DIMENSION, "vector-reread.embedding");
  checkVectorField(reread, 2, EMBED_DIMENSION, "vector-reread.alt_embedding");
  for (let index = 0; index < expectedDocs.length; index++) {
    const [expectedId, expectedEmbedding, expectedAlt] = expectedDocs[index];
    const row = reread.rows[index];
    check(Array.isArray(row) && Number(row[0]) === expectedId, "vector-reread: id mismatch", {
      index,
      expected: expectedId,
      actual: row?.[0],
    });
    if (expectedEmbedding === null) {
      check(row[1] === null, "vector-reread: expected NULL embedding", { index, actual: row[1] });
    } else {
      checkVectorArray(row[1], expectedEmbedding, `vector-reread embedding id=${expectedId}`);
    }
    if (expectedAlt === null) {
      check(row[2] === null, "vector-reread: expected NULL alt_embedding", { index, actual: row[2] });
    } else {
      checkVectorArray(row[2], expectedAlt, `vector-reread alt_embedding id=${expectedId}`);
    }
  }

  // A failed multi-row INSERT must not commit the valid row.
  await expectReject(
    "vector-insert-partial",
    admin(
      `INSERT INTO VEC_DOCS VALUES ` +
        `(20, CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3)), 'good'), ` +
        `(21, CAST('[1,0]' AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3)), 'bad')`,
      "vector-insert-partial",
    ),
    /^VECTOR_DIMENSION_MISMATCH$/,
    { goodId: 20, badId: 21, badVector: "[1,0]" },
  );
  const afterPartial = await admin("SELECT COUNT(*) AS n FROM VEC_DOCS WHERE id >= 20", "vector-insert-partial-check");
  check(Number(afterPartial.rows[0]?.[0]) === 0, "vector-insert-partial: partial row committed", {
    rows: afterPartial.rows,
  });

  // Three operations on stored vectors, NULL operands, and deterministic Top 5.
  const ops = await admin(
    "SELECT id, VECTOR_INNER_PRODUCT(embedding, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS ip, " +
      "VECTOR_L2_DISTANCE(embedding, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS l2, " +
      "VECTOR_COSINE_SIMILARITY(embedding, CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS cos " +
      "FROM VEC_DOCS ORDER BY id",
    "vector-ops",
  );
  check(ops.numRows === expectedDocs.length, "vector-ops: unexpected row count", { rows: ops.rows });
  for (const [column, name] of [[1, "ip"], [2, "l2"], [3, "cos"]]) {
    check(ops.fields[column]?.isFloat64 === true, `vector-ops: expected Float64 ${name}`, {
      field: ops.fields[column],
    });
  }
  const docById = new Map(reread.rows.map((row) => [Number(row[0]), row[1]]));
  for (let index = 0; index < expectedDocs.length; index++) {
    const id = expectedDocs[index][0];
    const row = ops.rows[index];
    check(Number(row[0]) === id, "vector-ops: id mismatch", { index, expected: id, actual: row[0] });
    if (id === 7) {
      for (const column of [1, 2, 3]) {
        check(row[column] === null, "vector-ops: NULL row operation must be NULL", { id, column, actual: row[column] });
      }
      continue;
    }
    const vector = docById.get(id);
    const norm = Math.sqrt(vector[0] ** 2 + vector[1] ** 2 + vector[2] ** 2);
    checkNumberClose(row[1], vector[0], `vector-ops: inner product id=${id}`);
    checkNumberClose(
      row[2],
      Math.sqrt((vector[0] - 1) ** 2 + vector[1] ** 2 + vector[2] ** 2),
      `vector-ops: l2 distance id=${id}`,
    );
    checkNumberClose(row[3], vector[0] / norm, `vector-ops: cosine similarity id=${id}`);
  }
  const top = await admin(
    "SELECT id, VECTOR_COSINE_SIMILARITY(embedding, '[1,0,0]'::VECTOR(FLOAT,3)) AS score " +
      "FROM VEC_DOCS WHERE embedding IS NOT NULL ORDER BY score DESC, id LIMIT 5",
    "vector-top",
  );
  const expectedTop = expectedDocs
    .filter(([, embedding]) => embedding !== null)
    .map(([id, embedding]) => {
      const norm = Math.sqrt(embedding[0] ** 2 + embedding[1] ** 2 + embedding[2] ** 2);
      return { id, score: embedding[0] / norm };
    })
    .sort((left, right) => right.score - left.score || left.id - right.id)
    .slice(0, 5);
  check(top.numRows === expectedTop.length, "vector-top: unexpected top count", {
    expected: expectedTop,
    actual: top.rows,
  });
  for (let index = 0; index < expectedTop.length; index++) {
    const row = top.rows[index];
    check(Number(row[0]) === expectedTop[index].id, "vector-top: id order mismatch", {
      index,
      expected: expectedTop,
      actual: top.rows.map((entry) => [Number(entry[0]), entry[1]]),
    });
    checkNumberClose(row[1], expectedTop[index].score, `vector-top: score mismatch index=${index}`);
  }

  // NULL operands and error cases: zero norm, dimension mismatch, invalid elements.
  const nullOps = await admin(
    "SELECT VECTOR_INNER_PRODUCT(CAST(NULL AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS a, " +
      "VECTOR_L2_DISTANCE(CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST(NULL AS VECTOR(FLOAT,3))) AS b, " +
      "VECTOR_COSINE_SIMILARITY(CAST(NULL AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS c, " +
      "CAST(NULL AS VECTOR(FLOAT,3)) AS d",
    "vector-null-ops",
  );
  check(
    nullOps.rows.length === 1 && nullOps.rows[0].every((value) => value === null),
    "vector-null-ops: expected NULL results",
    { rows: nullOps.rows },
  );
  checkVectorField(nullOps, 3, EMBED_DIMENSION, "vector-null-ops.cast-null");
  await expectVectorReject(
    "vector-cosine-zero",
    "SELECT VECTOR_COSINE_SIMILARITY(CAST('[0,0,0]' AS VECTOR(FLOAT,3)), CAST('[1,0,0]' AS VECTOR(FLOAT,3))) AS cos",
    /^INVALID_VALUE_FOR_TYPE$/,
    { vector: "[0,0,0]" },
  );
  for (const [label, statement, pattern] of [
    ["vector-cast-short", "SELECT CAST('[1,0]' AS VECTOR(FLOAT,3)) AS v", /^VECTOR_DIMENSION_MISMATCH$/],
    ["vector-cast-long", "SELECT CAST('[1,0,0,0]' AS VECTOR(FLOAT,3)) AS v", /^VECTOR_DIMENSION_MISMATCH$/],
    ["vector-cast-null-element", "SELECT CAST('[null,0,0]' AS VECTOR(FLOAT,3)) AS v", /^INVALID_VALUE_FOR_TYPE$/],
    ["vector-cast-overflow", "SELECT CAST('[1e39,0,0]' AS VECTOR(FLOAT,3)) AS v", /^INVALID_VALUE_FOR_TYPE$/],
    ["vector-cast-nonnumeric", 'SELECT CAST(\'["x",0,0]\' AS VECTOR(FLOAT,3)) AS v', /^INVALID_VALUE_FOR_TYPE$/],
  ]) {
    await expectVectorReject(label, statement, pattern, { case: label });
  }
  for (const fn of ["VECTOR_INNER_PRODUCT", "VECTOR_L2_DISTANCE", "VECTOR_COSINE_SIMILARITY"]) {
    await expectVectorReject(
      `vector-op-dim-${fn}`,
      `SELECT ${fn}(CAST('[1,0,0]' AS VECTOR(FLOAT,3)), CAST('[1,0]' AS VECTOR(FLOAT,2))) AS v`,
      /^VECTOR_DIMENSION_MISMATCH$/,
      { function: fn, left: 3, right: 2 },
    );
  }
  for (const [label, statement] of [
    ["vector-decl-zero", "CREATE TABLE VEC_BAD_ZERO (v VECTOR(FLOAT,0))"],
    ["vector-decl-large", "CREATE TABLE VEC_BAD_LARGE (v VECTOR(FLOAT,4097))"],
  ]) {
    await expectVectorReject(
      label,
      statement,
      /^(SYNTAX_ERROR|INVALID_PARAMETER_VALUE)$/,
      { declaration: label },
    );
  }

  // Malformed embeddings responses: duplicate/missing index, bad value, bad dimension.
  await expectEmbeddingFailure(
    "vector-embed-response-dup",
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', '${EMBED_DUP_MARKER}') AS a, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${betaText}') AS b`,
    /^AI_RESPONSE_INVALID$/,
    { fault: "duplicate_index", inputs: [EMBED_DUP_MARKER, betaText] },
  );
  await expectEmbeddingFailure(
    "vector-embed-response-missing",
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', '${EMBED_MISSING_MARKER}') AS a, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${betaText}') AS b`,
    /^AI_RESPONSE_INVALID$/,
    { fault: "missing_index", inputs: [EMBED_MISSING_MARKER, betaText] },
  );
  await expectEmbeddingFailure(
    "vector-embed-response-bad-value",
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', '${EMBED_BAD_VALUE_MARKER}') AS a, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${betaText}') AS b`,
    /^AI_RESPONSE_INVALID$/,
    { fault: "bad_value", inputs: [EMBED_BAD_VALUE_MARKER, betaText] },
  );
  await admin("ALTER SESSION SET AI_ROW_ERROR_MODE='NULL'", "vector-embed-null-mode");
  await expectEmbeddingFailure(
    "vector-embed-response-bad-dim-null-mode",
    `SELECT AI_EMBED('${SQL_EMBED_MODEL}', '${EMBED_BAD_DIM_MARKER}') AS a, ` +
      `AI_EMBED('${SQL_EMBED_MODEL}', '${betaText}') AS b`,
    /^VECTOR_DIMENSION_MISMATCH$/,
    { fault: "bad_dimension", mode: "NULL", inputs: [EMBED_BAD_DIM_MARKER, betaText] },
  );
  await admin("ALTER SESSION SET AI_ROW_ERROR_MODE='ERROR'", "vector-embed-error-mode");

  // Masking, hidden rows, and model USAGE under the restricted reader role.
  const beforeEmbedPolicy = await stats();
  const embedPolicy = await reader(
    `SELECT id, AI_EMBED('${SQL_EMBED_MODEL}', secret) AS embedding FROM PT ORDER BY id`,
    "vector-policy-ai",
  );
  const afterEmbedPolicy = await stats();
  checkStatsClean(afterEmbedPolicy);
  check(afterEmbedPolicy.requests - beforeEmbedPolicy.requests === 1, "vector-policy-ai: expected one embedding request");
  check(hasNoStore(embedPolicy.cacheControl), "vector-policy-ai: cache-control must include no-store");
  const embedPolicyPayloads = afterEmbedPolicy.embeddingPayloads.slice(beforeEmbedPolicy.embeddingPayloads.length);
  check(embedPolicyPayloads.length === 1, "vector-policy-ai: expected one payload", { embedPolicyPayloads });
  check(embedPolicyPayloads[0].model === ROUTE_EMBED_MODEL, "vector-policy-ai: unexpected model", {
    payload: embedPolicyPayloads[0],
  });
  check(
    JSON.stringify(embedPolicyPayloads[0].input) === JSON.stringify(["***"]),
    "vector-policy-ai: masked inputs were not deduplicated",
    { input: embedPolicyPayloads[0].input },
  );
  const policyInputText = JSON.stringify(embedPolicyPayloads[0].input);
  for (const forbidden of ["secret1", "secret2", "secret3", "noteA", "noteB", "noteC", "west", "east"]) {
    check(!policyInputText.includes(forbidden), "vector-policy-ai: forbidden payload content", { forbidden });
  }
  check(embedPolicy.numRows === 2, "vector-policy-ai: unexpected visible row count", { rows: embedPolicy.rows });
  checkVectorField(embedPolicy, 1, EMBED_DIMENSION, "vector-policy-ai");
  for (const [index, expectedId] of [[0, 1], [1, 3]]) {
    const row = embedPolicy.rows[index];
    check(Number(row[0]) === expectedId, "vector-policy-ai: unexpected visible id", {
      index,
      expected: expectedId,
      actual: row[0],
    });
    checkVectorArray(row[1], embeddingFor("***"), `vector-policy-ai id=${expectedId}`);
  }
  check(!JSON.stringify(embedPolicy.rows).includes("secret"), "vector-policy-ai: original value leaked in output");

  const beforeEmbedHidden = await stats();
  const embedHidden = await reader(
    `SELECT id, AI_EMBED('${SQL_EMBED_MODEL}', note) AS embedding FROM (SELECT id, note FROM PT) nested ORDER BY id`,
    "vector-policy-nested",
  );
  const afterEmbedHidden = await stats();
  checkStatsClean(afterEmbedHidden);
  check(afterEmbedHidden.requests - beforeEmbedHidden.requests === 1, "vector-policy-nested: expected one embedding request");
  check(hasNoStore(embedHidden.cacheControl), "vector-policy-nested: cache-control must include no-store");
  const hiddenPayloads = afterEmbedHidden.embeddingPayloads.slice(beforeEmbedHidden.embeddingPayloads.length);
  check(hiddenPayloads.length === 1, "vector-policy-nested: expected one payload", { hiddenPayloads });
  check(
    JSON.stringify([...hiddenPayloads[0].input].sort()) === JSON.stringify(["noteA", "noteC"].sort()),
    "vector-policy-nested: unexpected note payload",
    { input: hiddenPayloads[0].input },
  );
  const hiddenInputText = JSON.stringify(hiddenPayloads[0].input);
  for (const forbidden of ["noteB", "secret1", "secret2", "secret3", "west", "east"]) {
    check(!hiddenInputText.includes(forbidden), "vector-policy-nested: forbidden payload content", { forbidden });
  }
  check(embedHidden.numRows === 2, "vector-policy-nested: unexpected visible row count", { rows: embedHidden.rows });
  checkVectorField(embedHidden, 1, EMBED_DIMENSION, "vector-policy-nested");
  checkVectorArray(embedHidden.rows[0][1], embeddingFor("noteA"), "vector-policy-nested row 0");
  checkVectorArray(embedHidden.rows[1][1], embeddingFor("noteC"), "vector-policy-nested row 1");

  await admin(`REVOKE USAGE ON AI MODEL ${SQL_EMBED_MODEL} FROM ROLE AI_SQL_READER`, "vector-revoke-usage");
  const beforeEmbedRevoke = await stats();
  await expectReject(
    "vector-usage-revoked",
    reader(`SELECT AI_EMBED('${SQL_EMBED_MODEL}', 'revoked_sentinel') AS embedding`, "vector-usage-revoked"),
    /^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/,
    { model: SQL_EMBED_MODEL, role: "AI_SQL_READER" },
  );
  const afterEmbedRevoke = await stats();
  checkStatsClean(afterEmbedRevoke);
  check(afterEmbedRevoke.requests === beforeEmbedRevoke.requests, "vector-usage-revoked: request was sent");
  check(
    afterEmbedRevoke.embeddingPayloads.length === beforeEmbedRevoke.embeddingPayloads.length,
    "vector-usage-revoked: payload was logged",
  );

  if (process.env.LH_VECTOR_BENCH === "1") {
    const benchDimension = 8;
    const benchRows = 1000000;
    const benchQuery = [4, 4, 4, 4, 4, 4, 0, 0];
    const benchQueryJson = JSON.stringify(benchQuery);
    const benchVector = (id) => {
      const digits = [];
      for (let divisor = 100000; divisor >= 1; divisor /= 10) digits.push(Math.floor(id / divisor) % 10);
      return [...digits, digits[0] - digits[4], digits[1] - digits[5]];
    };
    await setup([
      "CREATE TABLE BENCH_DIGITS (d BIGINT)",
      "INSERT INTO BENCH_DIGITS VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)",
      `CREATE TABLE VEC_BENCH (id BIGINT, embedding VECTOR(FLOAT,${benchDimension}))`,
    ]);
    await admin("ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 300", "vector-bench-timeout");
    await admin("ALTER SESSION SET USE_CACHED_RESULT = FALSE", "vector-bench-cache-off");
    const idExpr = "a.d*100000 + b.d*10000 + c.d*1000 + d.d*100 + e.d*10 + f.d";
    const jsonExpr =
      "'[' || CAST(a.d AS VARCHAR) || ',' || CAST(b.d AS VARCHAR) || ',' || CAST(c.d AS VARCHAR) || ',' || " +
      "CAST(d.d AS VARCHAR) || ',' || CAST(e.d AS VARCHAR) || ',' || CAST(f.d AS VARCHAR) || ',' || " +
      "CAST(a.d - e.d AS VARCHAR) || ',' || CAST(b.d - f.d AS VARCHAR) || ']'";
    const insertStarted = process.hrtime.bigint();
    for (let chunk = 0; chunk < 10; chunk++) {
      await admin(
        `INSERT INTO VEC_BENCH SELECT ${idExpr}, CAST(${jsonExpr} AS VECTOR(FLOAT,${benchDimension})) ` +
          "FROM BENCH_DIGITS a CROSS JOIN BENCH_DIGITS b CROSS JOIN BENCH_DIGITS c " +
          "CROSS JOIN BENCH_DIGITS d CROSS JOIN BENCH_DIGITS e CROSS JOIN BENCH_DIGITS f " +
          `WHERE a.d = ${chunk}`,
        `vector-bench-insert-${chunk}`,
      );
    }
    const insertMs = Number(process.hrtime.bigint() - insertStarted) / 1e6;
    const count = await admin("SELECT COUNT(*) AS n FROM VEC_BENCH", "vector-bench-count");
    check(Number(count.rows[0]?.[0]) === benchRows, "vector-bench: unexpected persisted row count", {
      expected: benchRows,
      actual: count.rows,
    });
    const sample = await admin(
      "SELECT id, embedding FROM VEC_BENCH WHERE id IN (0, 999999) ORDER BY id",
      "vector-bench-sample",
    );
    check(
      sample.numRows === 2 && Number(sample.rows[0][0]) === 0 && Number(sample.rows[1][0]) === 999999,
      "vector-bench: sample ids mismatch",
      { rows: sample.rows.map((row) => row[0]) },
    );
    checkVectorField(sample, 1, benchDimension, "vector-bench-sample");
    checkVectorArray(sample.rows[0][1], benchVector(0), "vector-bench-sample id=0");
    checkVectorArray(sample.rows[1][1], benchVector(999999), "vector-bench-sample id=999999");

    const best = [];
    for (let id = 0; id < benchRows; id++) {
      const vector = benchVector(id);
      let squared = 0;
      for (let index = 0; index < benchDimension; index++) {
        const diff = vector[index] - benchQuery[index];
        squared += diff * diff;
      }
      if (
        best.length < 5 ||
        squared < best[best.length - 1].squared ||
        (squared === best[best.length - 1].squared && id < best[best.length - 1].id)
      ) {
        let position = best.length;
        while (
          position > 0 &&
          (squared < best[position - 1].squared ||
            (squared === best[position - 1].squared && id < best[position - 1].id))
        ) {
          position--;
        }
        best.splice(position, 0, { id, squared });
        if (best.length > 5) best.pop();
      }
    }
    const expectedBenchTop = best.map(({ id, squared }) => ({ id, distance: Math.sqrt(squared) }));
    const beforeBench = await stats();
    const benchRuns = [];
    let actualBenchTop = null;
    for (let run = 0; run < 3; run++) {
      const started = process.hrtime.bigint();
      const result = await admin(
        `SELECT id, VECTOR_L2_DISTANCE(embedding, CAST('${benchQueryJson}' AS VECTOR(FLOAT,${benchDimension}))) AS distance ` +
          "FROM VEC_BENCH ORDER BY distance ASC, id ASC LIMIT 5",
        `vector-bench-search-${run + 1}`,
      );
      benchRuns.push(Number(process.hrtime.bigint() - started) / 1e6);
      check(result.numRows === expectedBenchTop.length, "vector-bench: unexpected top count", {
        run: run + 1,
        expected: expectedBenchTop,
        actual: result.rows,
      });
      for (let index = 0; index < expectedBenchTop.length; index++) {
        const row = result.rows[index];
        check(Number(row[0]) === expectedBenchTop[index].id, "vector-bench: top id mismatch", {
          run: run + 1,
          index,
          expected: expectedBenchTop,
          actual: result.rows.map((entry) => [Number(entry[0]), entry[1]]),
        });
        checkNumberClose(
          row[1],
          expectedBenchTop[index].distance,
          `vector-bench: distance mismatch run=${run + 1} index=${index}`,
          1e-5,
        );
      }
      actualBenchTop = result.rows.map((row) => [Number(row[0]), Number(row[1])]);
    }
    const afterBench = await stats();
    checkStatsClean(afterBench);
    check(afterBench.requests === beforeBench.requests, "vector-bench: external AI request was sent");
    check(
      afterBench.embeddingPayloads.length === beforeBench.embeddingPayloads.length,
      "vector-bench: embedding payload was logged",
    );
    await admin("ALTER SESSION UNSET USE_CACHED_RESULT", "vector-bench-cache-reset");
    await admin("ALTER SESSION UNSET STATEMENT_TIMEOUT_IN_SECONDS", "vector-bench-timeout-reset");
    console.log(
      `VECTOR_BENCH target=${target} dim=${benchDimension} rows=${benchRows} scope=full-scan-l2-top5 cache=off ` +
        `insert=${insertMs.toFixed(0)}ms run1=${benchRuns[0].toFixed(0)}ms run2=${benchRuns[1].toFixed(0)}ms ` +
        `run3=${benchRuns[2].toFixed(0)}ms top=${JSON.stringify(actualBenchTop)}`,
    );
  }

  const finalStats = await stats();
  checkStatsClean(finalStats);
  console.log(
    `OK ${target}: AI SQL contracts all 6, NULL, reuse, error modes, policies, history, revoke, unsupported, ` +
      `query-control, vector/embed, 100k=${bigMs.toFixed(0)}ms unique100k=${uniqueMs.toFixed(0)}ms batches=782`,
  );
}

const mode = process.argv[2];
if (mode === "mock") {
  startMock(parseArgs(process.argv.slice(3)));
} else if (mode === "run") {
  try {
    await runSuite(parseArgs(process.argv.slice(3)));
  } catch (error) {
    const message = error instanceof Error ? error.message : "AI SQL contract failure";
    console.error(`NG ${message}`);
    process.exit(1);
  }
} else {
  console.error("ai-sql-contract: expected mode mock or run");
  process.exit(2);
}
