#!/usr/bin/env node
// 3C local live integration harness (docs/plans/stage-3.md 3C).
//
// This process is started by scripts/stage3c-live.sh after the shared real
// engine (crates/server), the native Node edge and the Wrangler dev edge are
// listening. It talks only over HTTP to the two edges and uses the fixed local
// development Lakekeeper/SeaweedFS through the real engine. Every target gets
// its own synthetic database/warehouse/role/user names and its own temporary
// Account state.
//
// Secrets are generated for this run (BETTER_AUTH_SECRET, SETUP_TOKEN, user
// passwords, SQL session tokens and PATs). They are never printed. The
// optional SHIROKUMA_3C_HOOK command receives its inputs only through the
// documented child environment, before the target's synthetic database is
// dropped.
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { accessSync, constants, existsSync, realpathSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";

const MODULE_PATH = fileURLToPath(import.meta.url);
const ROOT = resolve(dirname(MODULE_PATH), "..");
const EDGE_DIR = join(ROOT, "apps", "edge");
const requireFromEdge = createRequire(join(EDGE_DIR, "package.json"));
const arrow = await import(pathToFileURL(requireFromEdge.resolve("apache-arrow")).href);
const { tableFromIPC, Type, TimeUnit } = arrow;

export const ARROW_STREAM = "application/vnd.apache.arrow.stream";
export const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
export const HOOK_ENV_KEYS = Object.freeze([
  "LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE",
  "LH_ROLE_A", "LH_ROLE_B", "LH_USER_A_TOKEN",
]);

/** Redact synthetic secrets and bearer tokens from diagnostic text. */
export function redactSecrets(text, secrets = []) {
  let out = String(text);
  for (const secret of secrets) {
    if (typeof secret !== "string" || secret.length === 0) continue;
    out = out.split(secret).join("[redacted]");
  }
  return out.replace(/\b(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1[redacted]");
}

/** Build a run-unique uppercase SQL identifier fragment for one target. */
export function makeRunTag(target, now = Date.now(), suffix = randomBytes(3).toString("hex")) {
  if (target !== "native" && target !== "workers") {
    throw new Error(`unknown target: ${target}`);
  }
  if (!/^[0-9a-fA-F]{2,32}$/.test(suffix)) throw new Error("invalid run suffix");
  if (!Number.isSafeInteger(now) || now < 0) throw new Error("invalid run timestamp");
  const tag = `LH3C_${now.toString(36).toUpperCase()}_${suffix.toUpperCase()}_${target.toUpperCase()}`;
  return assertSqlIdentifier(tag, "run tag");
}

/** Validate an unquoted SQL identifier made only of generated uppercase ASCII characters. */
export function assertSqlIdentifier(name, label = "identifier") {
  if (typeof name !== "string" || name.length === 0 || name.length > 120 || !/^[A-Z][A-Z0-9_]*$/.test(name)) {
    throw new Error(`${label} is not a safe synthetic SQL identifier`);
  }
  return name;
}

function qualifiedName(database, schema, object) {
  return `${assertSqlIdentifier(database, "database")}.${assertSqlIdentifier(schema, "schema")}.${assertSqlIdentifier(object, "object")}`;
}

/** Convert an unscaled signed decimal string and its scale to an exact decimal string. */
export function formatDecimal(raw, scale) {
  const text = typeof raw === "bigint" ? raw.toString() : String(raw);
  if (!/^-?[0-9]+$/.test(text)) throw new Error(`invalid raw decimal: ${text}`);
  if (!Number.isInteger(scale) || scale < 0 || scale > 100) throw new Error(`invalid decimal scale: ${scale}`);
  if (scale === 0) return text;
  const negative = text.startsWith("-");
  let digits = negative ? text.slice(1) : text;
  digits = digits.padStart(scale + 1, "0");
  const out = `${digits.slice(0, -scale)}.${digits.slice(-scale)}`;
  return negative ? `-${out}` : out;
}

/** Child environment for SHIROKUMA_3C_HOOK: documented LH_* values only, never internal run secrets. */
export function buildHookEnv(parentEnv, { url, target, pat, pat2, adminToken, table, roleA, roleB, userAToken }) {
  if (target !== "native" && target !== "workers") throw new Error(`unknown hook target: ${target}`);
  for (const [name, value] of Object.entries({ url, pat, pat2, adminToken, table, roleA, roleB, userAToken })) {
    if (typeof value !== "string" || value.length === 0) throw new Error(`missing hook value: ${name}`);
  }
  const env = {};
  for (const [key, value] of Object.entries(parentEnv)) {
    if (value === undefined) continue;
    if (key.startsWith("LH3C_")) continue;
    if (key === "SETUP_TOKEN" || key === "BETTER_AUTH_SECRET") continue;
    env[key] = value;
  }
  env.LH_URL = url;
  env.LH_TARGET = target;
  env.LH_PAT = pat;
  env.LH_PAT2 = pat2;
  env.LH_ADMIN_TOKEN = adminToken;
  env.LH_TABLE = table;
  env.LH_ROLE_A = roleA;
  env.LH_ROLE_B = roleB;
  env.LH_USER_A_TOKEN = userAToken;
  return env;
}

/**
 * Execute the optional external-client hook for one target. The process is
 * spawned asynchronously and awaited through close so long hooks (for example
 * a real Superset run) do not block the event loop and expire keepalive
 * connections used by cleanup. A nonzero hook still rejects only after the
 * process has exited, so the caller's finally block can clean up.
 */
export async function runHook(hook, { url, target, pat, pat2, adminToken, table, roleA, roleB, userAToken }, parentEnv = process.env) {
  if (hook === undefined || hook === null || hook === "") return { skipped: true };
  if (typeof hook !== "string") throw new Error("SHIROKUMA_3C_HOOK must be a path");
  const path = resolve(hook);
  if (!existsSync(path) || !statSync(path).isFile()) {
    throw new Error(`SHIROKUMA_3C_HOOK is not a file: ${hook}`);
  }
  try {
    accessSync(path, constants.X_OK);
  } catch {
    throw new Error(`SHIROKUMA_3C_HOOK is not executable: ${hook}`);
  }
  const env = buildHookEnv(parentEnv, { url, target, pat, pat2, adminToken, table, roleA, roleB, userAToken });
  const { code, signal } = await new Promise((resolveExit, rejectExit) => {
    let settled = false;
    const child = spawn(path, [], { cwd: ROOT, env, stdio: "inherit" });
    child.once("error", (error) => {
      if (settled) return;
      settled = true;
      rejectExit(new Error(`hook could not start: ${error.message}`));
    });
    child.once("close", (closeCode, closeSignal) => {
      if (settled) return;
      settled = true;
      resolveExit({ code: closeCode, signal: closeSignal });
    });
  });
  if (code !== 0) {
    throw new Error(`hook failed for ${target} (${signal ? `signal ${signal}` : `status ${code}`})`);
  }
  return { skipped: false, status: code };
}

/**
 * Clean up the synthetic database and warehouse after a run or failure.
 * Each independent DDL write is attempted once. Cleanup writes are not
 * automatically retried after transport failures (a write may have committed
 * before its response was lost), but a failure on one object does not prevent
 * attempting the remaining objects.
 */
export async function cleanupSyntheticTarget({
  base,
  adminToken,
  database,
  warehouse,
  createdDatabase = false,
  createdWarehouse = false,
  secrets = [],
  request = sqlRequest,
}) {
  const notes = [];
  const steps = [];
  if (createdDatabase) {
    steps.push({
      kind: "DROP DATABASE",
      name: assertSqlIdentifier(database, "database"),
      sql: `DROP DATABASE ${assertSqlIdentifier(database, "database")}`,
    });
  }
  if (createdWarehouse) {
    steps.push({
      kind: "DROP WAREHOUSE",
      name: assertSqlIdentifier(warehouse, "warehouse"),
      sql: `DROP WAREHOUSE ${assertSqlIdentifier(warehouse, "warehouse")}`,
    });
  }
  for (const step of steps) {
    try {
      const result = await request(base, adminToken, step.sql);
      if (result.status !== 200) {
        notes.push(`cleanup ${step.kind} ${step.name} failed: ${describeResult(result)}`);
      }
    } catch (error) {
      const message = redactSecrets(error instanceof Error ? error.message : String(error), secrets);
      notes.push(`cleanup ${step.kind} ${step.name} failed: ${message}`);
    }
  }
  return { attempted: steps.length, notes };
}

function stepLine(target, phase) {
  console.log(`[${target}] ${phase}`);
}

function errorCode(result) {
  if (result.body && typeof result.body === "object") {
    if (typeof result.body.code === "string") return result.body.code;
    if (typeof result.body.error === "string") return result.body.error;
  }
  return undefined;
}

function describeResult(result) {
  const code = errorCode(result);
  const parts = [`HTTP ${result.status}`];
  if (code !== undefined) parts.push(code);
  if (result.body && typeof result.body === "object" && typeof result.body.message === "string" &&
      result.body.message.length > 0) {
    parts.push(result.body.message.replace(/\s+/g, " ").slice(0, 200));
  } else if (typeof result.body === "string" && result.body.length > 0) {
    parts.push(result.body.replace(/\s+/g, " ").slice(0, 120));
  }
  return parts.join(" ");
}

function expectOk(result, label, expected = 200) {
  if (result.status !== expected) {
    throw new Error(`${label}: expected HTTP ${expected}, got ${describeResult(result)}`);
  }
  return result;
}

function expectDenied(result, label, statuses) {
  if (!Number.isInteger(result.status) || result.status < 400) {
    throw new Error(`${label}: expected denial, got ${describeResult(result)}`);
  }
  if (Array.isArray(statuses) && !statuses.includes(result.status)) {
    throw new Error(`${label}: expected status one of ${statuses.join("/")}, got ${describeResult(result)}`);
  }
  return result;
}

function expectObjectNotFound(result, label) {
  if (result.status !== 404 || errorCode(result) !== "OBJECT_NOT_FOUND") {
    throw new Error(`${label}: expected HTTP 404 OBJECT_NOT_FOUND, got ${describeResult(result)}`);
  }
  return result;
}

async function readResponse(res) {
  const contentType = (res.headers.get("content-type") ?? "").toLowerCase();
  const bytes = new Uint8Array(await res.arrayBuffer());
  if (contentType.startsWith(ARROW_STREAM)) {
    let table;
    try {
      table = tableFromIPC(bytes);
    } catch {
      throw new Error(`response with status ${res.status} declared Arrow IPC but could not be decoded`);
    }
    return {
      status: res.status,
      headers: res.headers,
      arrow: true,
      table,
      bytes: bytes.length,
      queryId: res.headers.get("x-shirokuma-query-id") ?? undefined,
      nextPage: res.headers.get("x-shirokuma-next-page") ?? undefined,
      firstPage: res.headers.get("x-shirokuma-first-page") ?? undefined,
    };
  }
  let body = null;
  if (bytes.length > 0) {
    const text = new TextDecoder().decode(bytes);
    try {
      body = JSON.parse(text);
    } catch {
      body = text;
    }
  }
  const bodyQueryId = body && typeof body === "object" && typeof body.query_id === "string" ? body.query_id : undefined;
  return {
    status: res.status,
    headers: res.headers,
    arrow: false,
    body,
    bytes: bytes.length,
    queryId: res.headers.get("x-shirokuma-query-id") ?? bodyQueryId,
    nextPage: res.headers.get("x-shirokuma-next-page") ?? undefined,
    firstPage: res.headers.get("x-shirokuma-first-page") ?? undefined,
  };
}

function headersFor(base, token, extra = {}) {
  return {
    origin: base,
    ...(token === undefined || token === null ? {} : { authorization: `Bearer ${token}` }),
    ...extra,
  };
}

async function postJson(base, path, body, token, extraHeaders = {}) {
  const res = await fetch(`${base}${path}`, {
    method: "POST",
    headers: headersFor(base, token, { "content-type": "application/json", ...extraHeaders }),
    body: JSON.stringify(body),
  });
  return readResponse(res);
}

async function sqlRequest(base, token, sql, { pageSize } = {}) {
  const payload = { sql };
  if (pageSize !== undefined) payload.page_size = pageSize;
  const res = await fetch(`${base}/v1/sql`, {
    method: "POST",
    headers: headersFor(base, token, { "content-type": "application/json" }),
    body: JSON.stringify(payload),
  });
  return readResponse(res);
}

async function getPage(base, token, link) {
  const res = await fetch(new URL(link, base), {
    method: "GET",
    headers: headersFor(base, token),
  });
  return readResponse(res);
}

async function openSqlSession(base, cookie) {
  const res = await fetch(`${base}/v1/sessions`, {
    method: "POST",
    headers: { origin: base, cookie },
  });
  const body = await res.json().catch(() => null);
  return { status: res.status, ...(body && typeof body === "object" ? body : {}) };
}

async function signUpAndSignIn(base, name, email, password) {
  const signUp = await fetch(`${base}/api/auth/sign-up/email`, {
    method: "POST",
    headers: { origin: base, "content-type": "application/json" },
    body: JSON.stringify({ name, email, password }),
  });
  if (signUp.status !== 200) {
    const body = await signUp.json().catch(() => null);
    const code = body && typeof body === "object" && typeof body.code === "string" ? body.code : undefined;
    throw new Error(`email sign-up failed for ${name}: HTTP ${signUp.status}${code ? ` ${code}` : ""}`);
  }
  const signIn = await fetch(`${base}/api/auth/sign-in/email`, {
    method: "POST",
    headers: { origin: base, "content-type": "application/json" },
    body: JSON.stringify({ email, password }),
  });
  if (signIn.status !== 200) {
    throw new Error(`email sign-in failed for ${name}: HTTP ${signIn.status}`);
  }
  const cookie = signIn.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
  if (cookie.length === 0) throw new Error(`email sign-in returned no cookie for ${name}`);
  return cookie;
}

function column(table, name) {
  const want = name.toUpperCase();
  const index = table.schema.fields.findIndex((field) => field.name.toUpperCase() === want);
  if (index < 0) {
    throw new Error(`missing column ${name} (got ${table.schema.fields.map((f) => f.name).join(", ")})`);
  }
  return { index, field: table.schema.fields[index], vector: table.getChildAt(index) };
}

function numericValue(value) {
  if (typeof value === "bigint") return Number(value);
  return value;
}

function isUtf8Type(field) {
  return field.type.typeId === Type.Utf8 || field.type.typeId === Type.LargeUtf8 || field.type.typeId === Type.Utf8View;
}

function arrowRows(table) {
  const fields = table.schema.fields;
  const rows = [];
  for (let i = 0; i < table.numRows; i++) {
    rows.push(fields.map((field, j) => {
      const value = table.getChildAt(j)?.get(i);
      if (value === null || value === undefined) return null;
      if (typeof value === "bigint") return Number.isSafeInteger(Number(value)) ? Number(value) : value.toString();
      if (field.type.typeId === Type.Decimal) return formatDecimal(String(value), field.type.scale);
      if (value instanceof Uint8Array) return Buffer.from(value).toString("hex");
      return value;
    }));
  }
  return rows;
}

function resultMatrix(result, label) {
  expectOk(result, label);
  if (result.arrow) {
    return {
      columns: result.table.schema.fields.map((f) => f.name.toUpperCase()),
      rows: arrowRows(result.table),
    };
  }
  if (result.body && typeof result.body === "object" && Array.isArray(result.body.rows)) {
    const columns = Array.isArray(result.body.columns)
      ? result.body.columns.map((c) => String(typeof c === "string" ? c : c?.name ?? "").toUpperCase())
      : [];
    return { columns, rows: result.body.rows };
  }
  throw new Error(`${label}: response has no rows`);
}

function expectRows(result, label, expectedRows, expectedColumns) {
  const matrix = resultMatrix(result, label);
  if (expectedColumns !== undefined && JSON.stringify(matrix.columns) !== JSON.stringify(expectedColumns)) {
    throw new Error(`${label}: expected columns ${JSON.stringify(expectedColumns)}, got ${JSON.stringify(matrix.columns)}`);
  }
  if (JSON.stringify(matrix.rows) !== JSON.stringify(expectedRows)) {
    throw new Error(`${label}: unexpected rows ${JSON.stringify(matrix.rows)}`);
  }
  return matrix;
}

function expectWarehouseQuery(result, label) {
  expectOk(result, label);
  if (!result.arrow) throw new Error(`${label}: expected Arrow IPC response`);
  if (result.headers.get("x-shirokuma-route") !== "warehouse") {
    throw new Error(`${label}: expected x-shirokuma-route=warehouse`);
  }
  if (typeof result.queryId !== "string" || !UUID_RE.test(result.queryId)) {
    throw new Error(`${label}: missing or malformed x-shirokuma-query-id`);
  }
  return result;
}

function checkTypesResult(result, label, { ltzTimezone = "UTC" } = {}) {
  expectWarehouseQuery(result, label);
  const table = result.table;
  const expectedColumns = ["ID", "DEC_VALUE", "NULL_VALUE", "DATE_VALUE", "TZ_VALUE", "LTZ_VALUE", "VARIANT_VALUE"];
  const columns = table.schema.fields.map((f) => f.name.toUpperCase());
  if (JSON.stringify(columns) !== JSON.stringify(expectedColumns)) {
    throw new Error(`${label}: expected columns ${JSON.stringify(expectedColumns)}, got ${JSON.stringify(columns)}`);
  }
  if (table.numRows !== 2) throw new Error(`${label}: expected 2 rows, got ${table.numRows}`);

  const id = column(table, "ID");
  if (numericValue(id.vector.get(0)) !== 1 || numericValue(id.vector.get(1)) !== 2) {
    throw new Error(`${label}: unexpected ID values`);
  }

  const dec = column(table, "DEC_VALUE");
  if (dec.field.type.typeId !== Type.Decimal || dec.field.type.precision !== 38 || dec.field.type.scale !== 10) {
    throw new Error(`${label}: DEC_VALUE must be Decimal128(38,10), got ${String(dec.field.type)}`);
  }
  const decText = formatDecimal(String(dec.vector.get(0)), dec.field.type.scale);
  if (decText !== "12345678901234567890.1234567890") {
    throw new Error(`${label}: DEC_VALUE lost precision: ${decText}`);
  }
  if (dec.vector.get(1) !== null) throw new Error(`${label}: DEC_VALUE NULL row is not null`);

  const nullValue = column(table, "NULL_VALUE");
  if (!isUtf8Type(nullValue.field)) throw new Error(`${label}: NULL_VALUE must be UTF-8, got ${String(nullValue.field.type)}`);
  if (nullValue.vector.get(0) !== null || nullValue.vector.get(1) !== "present") {
    throw new Error(`${label}: NULL_VALUE rows are wrong`);
  }

  const date = column(table, "DATE_VALUE");
  if (date.field.type.typeId !== Type.Date) throw new Error(`${label}: DATE_VALUE must be Date32, got ${String(date.field.type)}`);
  if (Number(date.vector.get(0)) !== Date.UTC(2026, 11, 9)) {
    throw new Error(`${label}: DATE_VALUE epoch mismatch (${String(date.vector.get(0))})`);
  }
  if (date.vector.get(1) !== null) throw new Error(`${label}: DATE_VALUE NULL row is not null`);

  const expectedEpochMs = Date.UTC(2026, 11, 8, 18, 4, 5) + 123.456;
  for (const [name, expectedZone] of [["TZ_VALUE", "UTC"], ["LTZ_VALUE", ltzTimezone]]) {
    const c = column(table, name);
    if (c.field.type.typeId !== Type.Timestamp || c.field.type.unit !== TimeUnit.MICROSECOND) {
      throw new Error(`${label}: ${name} must be microsecond Timestamp, got ${String(c.field.type)}`);
    }
    if (c.field.type.timezone !== expectedZone) {
      throw new Error(`${label}: ${name} timezone must be ${expectedZone}, got ${String(c.field.type.timezone)}`);
    }
    const actual = Number(c.vector.get(0));
    if (!Number.isFinite(actual) || Math.abs(actual - expectedEpochMs) > 0.01) {
      throw new Error(`${label}: ${name} epoch mismatch (${String(c.vector.get(0))})`);
    }
    if (c.vector.get(1) !== null) throw new Error(`${label}: ${name} NULL row is not null`);
  }

  const variant = column(table, "VARIANT_VALUE");
  if (!isUtf8Type(variant.field)) {
    throw new Error(`${label}: VARIANT_VALUE must travel as UTF-8 Arrow, got ${String(variant.field.type)}`);
  }
  const rawVariant = variant.vector.get(0);
  if (typeof rawVariant !== "string") throw new Error(`${label}: VARIANT_VALUE is not text`);
  const big = rawVariant.match(/"big"\s*:\s*([0-9]+)/);
  if (!big || big[1] !== "9007199254740993") {
    throw new Error(`${label}: VARIANT_VALUE lost the exact big integer`);
  }
  let parsed;
  try {
    parsed = JSON.parse(rawVariant);
  } catch {
    throw new Error(`${label}: VARIANT_VALUE is not valid JSON text`);
  }
  if (parsed.text !== "雪" || parsed.nil !== null) throw new Error(`${label}: VARIANT_VALUE content mismatch`);
  if (variant.vector.get(1) !== null) throw new Error(`${label}: VARIANT_VALUE NULL row is not null`);
}

function checkLongResult(result, label, padding) {
  expectWarehouseQuery(result, label);
  if (result.table.numRows !== 1000) {
    throw new Error(`${label}: expected 1000 rows, got ${result.table.numRows}`);
  }
  const id = column(result.table, "ID");
  const pad = column(result.table, "PAD");
  if (!isUtf8Type(pad.field)) throw new Error(`${label}: PAD must be UTF-8, got ${String(pad.field.type)}`);
  for (let i = 0; i < result.table.numRows; i++) {
    if (numericValue(id.vector.get(i)) !== i) {
      throw new Error(`${label}: ID mismatch at row ${i}`);
    }
    const value = pad.vector.get(i);
    if (typeof value !== "string" || value.length !== padding.length || value !== padding) {
      throw new Error(`${label}: PAD mismatch at row ${i} (length ${typeof value === "string" ? value.length : "non-string"})`);
    }
  }
}

async function issuePat(base, sessionToken, { role, expiresAt, purpose = "read" }, label) {
  const result = await postJson(base, "/v1/pats", { role, expires_at: expiresAt, purpose }, sessionToken);
  if (result.status !== 201) {
    throw new Error(`${label}: expected HTTP 201, got ${describeResult(result)}`);
  }
  const body = result.body;
  if (body === null || typeof body !== "object" || typeof body.token !== "string" || body.token.length === 0 ||
      typeof body.id !== "string" || body.id.length === 0) {
    throw new Error(`${label}: response is missing token/id`);
  }
  if (typeof sessionToken === "string" && body.token === sessionToken) {
    throw new Error(`${label}: PAT equals its interactive session token`);
  }
  return { token: body.token, id: body.id };
}

async function deletePat(base, sessionToken, id, label) {
  const res = await fetch(`${base}/v1/pats/${encodeURIComponent(id)}`, {
    method: "DELETE",
    headers: headersFor(base, sessionToken),
  });
  const result = await readResponse(res);
  if (result.status !== 204 && result.status !== 200) {
    throw new Error(`${label}: expected HTTP 200/204, got ${describeResult(result)}`);
  }
  return result;
}

async function waitForQueryAudit(base, adminToken, queryId, expected, label) {
  if (!UUID_RE.test(queryId)) throw new Error(`${label}: malformed query id`);
  const started = Date.now();
  for (;;) {
    const result = await sqlRequest(
      base,
      adminToken,
      `SELECT QUERY_ID, EVENT_ID, USER_NAME, ROLE_NAME, EXECUTION_STATUS FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE QUERY_ID = '${queryId}'`,
    );
    expectOk(result, `${label} history`);
    if (!result.arrow) throw new Error(`${label}: expected Arrow IPC for query history`);
    const matrix = resultMatrix(result, `${label} history`);
    const at = (name) => matrix.columns.indexOf(name);
    const qi = at("QUERY_ID"), ei = at("EVENT_ID"), ui = at("USER_NAME"), ri = at("ROLE_NAME"), si = at("EXECUTION_STATUS");
    if (qi < 0 || ei < 0 || ui < 0 || ri < 0 || si < 0) {
      throw new Error(`${label}: query history is missing expected columns`);
    }
    if (matrix.rows.length > 1) throw new Error(`${label}: duplicate query history rows (${matrix.rows.length})`);
    if (matrix.rows.length === 1) {
      const row = matrix.rows[0];
      if (row[qi] !== queryId) throw new Error(`${label}: query history QUERY_ID mismatch`);
      if (typeof row[ei] !== "string" || !UUID_RE.test(row[ei])) throw new Error(`${label}: missing audit EVENT_ID`);
      if (row[ui] !== expected.userName) throw new Error(`${label}: query history USER_NAME mismatch (${String(row[ui])})`);
      if (row[ri] !== expected.roleName) throw new Error(`${label}: query history ROLE_NAME mismatch (${String(row[ri])})`);
      if (row[si] !== "SUCCESS") throw new Error(`${label}: query history status is ${String(row[si])}`);
      return row[ei];
    }
    if (Date.now() - started > 30_000) throw new Error(`${label}: query history row did not appear`);
    await sleep(250);
  }
}

async function performSetupSql(base, adminToken, label, sql) {
  const result = await sqlRequest(base, adminToken, sql);
  if (result.status !== 200) {
    throw new Error(`${label}: setup SQL failed (${describeResult(result)})`);
  }
  return result;
}

async function runTarget({ target, base, setupToken, hook }) {
  const tag = makeRunTag(target);
  const names = {
    admin: assertSqlIdentifier(`S3C_ADMIN_${tag}`),
    userA: assertSqlIdentifier(`S3C_USER_A_${tag}`),
    userB: assertSqlIdentifier(`S3C_USER_B_${tag}`),
    roleA: assertSqlIdentifier(`S3C_ROLE_A_${tag}`),
    roleB: assertSqlIdentifier(`S3C_ROLE_B_${tag}`),
    wh: assertSqlIdentifier(`S3C_WH_${tag}`),
    db: assertSqlIdentifier(`S3C_DB_${tag}`),
    schema: "S",
  };
  names.shared = qualifiedName(names.db, "S", "SHARED");
  names.records = qualifiedName(names.db, "S", "RECORDS");
  names.types = qualifiedName(names.db, "S", "TYPES");
  names.rap = qualifiedName(names.db, "S", "RAP");
  names.mask = qualifiedName(names.db, "S", "MASK");

  const lowerTag = tag.toLowerCase();
  const emails = {
    admin: `${lowerTag}-admin@example.com`,
    a: `${lowerTag}-a@example.com`,
    b: `${lowerTag}-b@example.com`,
  };
  const passwords = {
    admin: `S3C-${randomBytes(18).toString("base64url")}!aA1`,
    a: `S3C-${randomBytes(18).toString("base64url")}!aA1`,
    b: `S3C-${randomBytes(18).toString("base64url")}!aA1`,
  };

  // These values are synthetic and are never logged. Only the documented
  // ones are handed to the hook, through its child environment.
  const secretValues = [
    ...Object.values(passwords),
    setupToken,
  ];
  let adminToken;
  let cleanupAdminReady = false;
  let createdWarehouse = false;
  let createdDatabase = false;
  let failure = null;
  const phase = { name: "health" };
  const enter = (name) => {
    phase.name = name;
    stepLine(target, name);
  };

  try {
    enter("health");
    const healthStarted = Date.now();
    for (;;) {
      try {
        const res = await fetch(`${base}/healthz`);
        if (res.ok) {
          const body = await res.json().catch(() => null);
          if (body?.service === "shirokumalh-edge" && body?.status === "ok") break;
        }
      } catch {
        // Keep polling until the bash wrapper's readiness probe is also done.
      }
      if (Date.now() - healthStarted > 30_000) throw new Error(`edge is not healthy at ${base}`);
      await sleep(250);
    }

    enter("real email auth and initial admin");
    // Development sessions must be off: the harness uses Better Auth email
    // registration and the one-time setup credential for the initial admin.
    const devSession = await postJson(base, "/v1/sessions", { user: "ADMIN" }, undefined);
    if (devSession.status < 400) throw new Error("development SQL sessions must be disabled");

    const adminCookie = await signUpAndSignIn(base, names.admin, emails.admin, passwords.admin);
    // In setup mode a real email login exists, but no SQL account can be opened
    // until the initial administrator has been established.
    const beforeSetup = await openSqlSession(base, adminCookie);
    expectOk({ status: beforeSetup.status, body: beforeSetup }, "SQL login before initial admin setup", 403);
    if (beforeSetup.reason !== "SetupRequired") {
      throw new Error(`login before setup had unexpected reason: ${String(beforeSetup.reason)}`);
    }
    const wrongSetup = await postJson(base, "/v1/setup", { token: `${setupToken}-wrong`, name: names.admin }, undefined, { cookie: adminCookie });
    expectOk(wrongSetup, "setup with wrong credential", 403);
    const completed = await postJson(base, "/v1/setup", { token: setupToken, name: names.admin }, undefined, { cookie: adminCookie });
    expectOk(completed, "initial admin setup", 201);
    if (completed.body?.admin !== names.admin || completed.body?.recovered !== false) {
      throw new Error("initial admin setup did not create a fresh administrator");
    }
    const adminSession = await openSqlSession(base, adminCookie);
    expectOk({ status: adminSession.status, body: adminSession }, "admin SQL session", 201);
    if (adminSession.session?.user !== names.admin || adminSession.session?.role !== "ACCOUNTADMIN") {
      throw new Error("admin SQL session has unexpected user or role");
    }
    if (typeof adminSession.token !== "string" || adminSession.token.length === 0) {
      throw new Error("admin SQL session has no token");
    }
    adminToken = adminSession.token;
    cleanupAdminReady = true;

    const cookieA = await signUpAndSignIn(base, names.userA, emails.a, passwords.a);
    const cookieB = await signUpAndSignIn(base, names.userB, emails.b, passwords.b);
    const pendingA = await openSqlSession(base, cookieA);
    const pendingB = await openSqlSession(base, cookieB);
    expectOk({ status: pendingA.status, body: pendingA }, "user A registration session", 202);
    expectOk({ status: pendingB.status, body: pendingB }, "user B registration session", 202);
    const regA = pendingA.registration;
    const regB = pendingB.registration;
    if (typeof regA !== "string" || !/^[0-9a-f]{32}$/.test(regA) ||
        typeof regB !== "string" || !/^[0-9a-f]{32}$/.test(regB)) {
      throw new Error("user registration ids are malformed");
    }

    enter("synthetic warehouse, tables, policies and two roles");
    const setup = (label, sql) => performSetupSql(base, adminToken, label, sql);
    await setup("use accountadmin", "USE ROLE ACCOUNTADMIN");
    await setup("use secondary roles none", "USE SECONDARY ROLES NONE");
    await setup("create warehouse", `CREATE WAREHOUSE ${names.wh} AUTO_SUSPEND = 600`);
    createdWarehouse = true;
    await setup("use warehouse", `USE WAREHOUSE ${names.wh}`);
    await setup("create database", `CREATE DATABASE ${names.db}`);
    createdDatabase = true;
    await setup("create schema", `CREATE SCHEMA ${names.db}.S`);
    await setup("use schema", `USE SCHEMA ${names.db}.S`);

    await setup("create shared table", `CREATE TABLE ${names.shared} (ID INT, LABEL VARCHAR)`);
    await setup("seed shared table", `INSERT INTO ${names.shared} VALUES (1, 'shared-one'), (2, 'shared-two'), (3, 'shared-three')`);
    await setup("create records table", `CREATE TABLE ${names.records} (ID BIGINT, REGION VARCHAR, SECRET VARCHAR)`);
    await setup("seed records table",
      `INSERT INTO ${names.records} VALUES (1, 'east', 'east-visible-1'), (2, 'west', 'west-visible-2'), (3, 'east', 'east-visible-3'), (4, 'west', 'west-visible-4')`);
    await setup("create row access policy",
      `CREATE ROW ACCESS POLICY ${names.rap} AS (ROW_REGION VARCHAR) RETURNS BOOLEAN -> ` +
      `(CURRENT_ROLE() = '${names.roleA}' AND ROW_REGION = 'east') OR (CURRENT_ROLE() = '${names.roleB}' AND ROW_REGION = 'west')`);
    await setup("create masking policy",
      `CREATE MASKING POLICY ${names.mask} AS (V VARCHAR) RETURNS VARCHAR -> ` +
      `CASE WHEN CURRENT_ROLE() = '${names.roleA}' THEN 'MASKED_A' ELSE V END`);
    await setup("attach row access policy", `ALTER TABLE ${names.records} ADD ROW ACCESS POLICY ${names.rap} ON (REGION)`);
    await setup("attach masking policy", `ALTER TABLE ${names.records} MODIFY COLUMN SECRET SET MASKING POLICY ${names.mask}`);

    await setup("create types table",
      `CREATE TABLE ${names.types} (ID BIGINT, DEC_VALUE NUMBER(38,10), NULL_VALUE VARCHAR, DATE_VALUE DATE, ` +
      `TZ_VALUE TIMESTAMP_TZ, LTZ_VALUE TIMESTAMP_LTZ, VARIANT_VALUE VARIANT)`);
    // Use the full 30-digit value as a numeric literal directly: casting a
    // string to NUMBER/DECIMAL is not supported yet (501), and precision loss
    // in the raw Arrow values on both edges is being fixed by the engine owner.
    await setup("seed types table",
      `INSERT INTO ${names.types} VALUES ` +
      `(1, 12345678901234567890.1234567890, NULL, TO_DATE('2026-12-09', 'AUTO'), ` +
      `TO_TIMESTAMP_TZ('2026-12-09T03:04:05.123456+09:00', 'AUTO'), ` +
      `TO_TIMESTAMP_LTZ('2026-12-09T03:04:05.123456+09:00', 'AUTO'), ` +
      `PARSE_JSON('{"big":9007199254740993,"text":"雪","nil":null}')), ` +
      `(2, NULL, 'present', NULL, NULL, NULL, NULL)`);

    await setup("create role A", `CREATE ROLE ${names.roleA}`);
    await setup("create role B", `CREATE ROLE ${names.roleB}`);
    for (const role of [names.roleA, names.roleB]) {
      await setup(`grant warehouse ${role}`, `GRANT USAGE ON WAREHOUSE ${names.wh} TO ROLE ${role}`);
      await setup(`grant database ${role}`, `GRANT USAGE ON DATABASE ${names.db} TO ROLE ${role}`);
      await setup(`grant schema ${role}`, `GRANT USAGE ON SCHEMA ${names.db}.S TO ROLE ${role}`);
      await setup(`grant shared ${role}`, `GRANT SELECT ON TABLE ${names.shared} TO ROLE ${role}`);
      await setup(`grant records ${role}`, `GRANT SELECT ON TABLE ${names.records} TO ROLE ${role}`);
      await setup(`grant types ${role}`, `GRANT SELECT ON TABLE ${names.types} TO ROLE ${role}`);
    }

    const registrations = await performSetupSql(base, adminToken, "show registrations", "SHOW REGISTRATIONS");
    const regMatrix = resultMatrix(registrations, "show registrations");
    const regIdColumn = regMatrix.columns.indexOf("ID");
    const regNameColumn = regMatrix.columns.indexOf("DISPLAY_NAME");
    if (regIdColumn >= 0 && regNameColumn >= 0) {
      const foundA = regMatrix.rows.find((row) => row[regIdColumn] === regA);
      const foundB = regMatrix.rows.find((row) => row[regIdColumn] === regB);
      if (foundA?.[regNameColumn] !== names.userA || foundB?.[regNameColumn] !== names.userB) {
        throw new Error("SHOW REGISTRATIONS did not list both real email registrations");
      }
    }

    await setup("create user A",
      `CREATE USER ${names.userA} DEFAULT_ROLE = ${names.roleA} DEFAULT_SECONDARY_ROLES = () FROM REGISTRATION '${regA}'`);
    await setup("create user B",
      `CREATE USER ${names.userB} DEFAULT_ROLE = ${names.roleB} DEFAULT_SECONDARY_ROLES = () FROM REGISTRATION '${regB}'`);
    await setup("grant role A", `GRANT ROLE ${names.roleA} TO USER ${names.userA}`);
    await setup("grant role B", `GRANT ROLE ${names.roleB} TO USER ${names.userB}`);
    await setup("user A defaults", `ALTER USER ${names.userA} SET DEFAULT_WAREHOUSE = ${names.wh} DEFAULT_NAMESPACE = ${names.db}.S`);
    await setup("user B defaults", `ALTER USER ${names.userB} SET DEFAULT_WAREHOUSE = ${names.wh} DEFAULT_NAMESPACE = ${names.db}.S`);

    const sessionA = await openSqlSession(base, cookieA);
    const sessionB = await openSqlSession(base, cookieB);
    expectOk({ status: sessionA.status, body: sessionA }, "user A SQL session", 201);
    expectOk({ status: sessionB.status, body: sessionB }, "user B SQL session", 201);
    for (const [who, session, role, user] of [["A", sessionA, names.roleA, names.userA], ["B", sessionB, names.roleB, names.userB]]) {
      if (session.session?.user !== user || session.session?.role !== role) {
        throw new Error(`user ${who} SQL session has unexpected user or role`);
      }
      if (session.session?.warehouse !== names.wh || session.session?.database !== names.db || session.session?.schema !== "S") {
        throw new Error(`user ${who} SQL session did not inherit the default warehouse/namespace`);
      }
      if (typeof session.token !== "string" || session.token.length === 0) throw new Error(`user ${who} SQL session has no token`);
    }
    const tokenA = sessionA.token;
    const tokenB = sessionB.token;
    secretValues.push(tokenA, tokenB, adminToken);

    enter("interactive role rows, types and long result");
    const interactiveA = await sqlRequest(base, tokenA, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(interactiveA, "interactive A records");
    expectRows(interactiveA, "interactive A records", [[1, "east", "MASKED_A"], [3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    const interactiveB = await sqlRequest(base, tokenB, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(interactiveB, "interactive B records");
    expectRows(interactiveB, "interactive B records", [[2, "west", "west-visible-2"], [4, "west", "west-visible-4"]], ["ID", "REGION", "SECRET"]);

    const interactiveSharedA = await sqlRequest(base, tokenA, `SELECT ID, LABEL FROM ${names.shared} ORDER BY ID`);
    expectRows(interactiveSharedA, "interactive A shared", [[1, "shared-one"], [2, "shared-two"], [3, "shared-three"]], ["ID", "LABEL"]);
    const interactiveSharedB = await sqlRequest(base, tokenB, `SELECT ID, LABEL FROM ${names.shared} ORDER BY ID`);
    expectRows(interactiveSharedB, "interactive B shared", [[1, "shared-one"], [2, "shared-two"], [3, "shared-three"]], ["ID", "LABEL"]);

    const interactiveTypes = await sqlRequest(
      base, tokenA, `SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE FROM ${names.types} ORDER BY ID`);
    checkTypesResult(interactiveTypes, "interactive types");

    await performSetupSql(base, tokenA, "user A timezone", "ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'");
    const tokyoTypes = await sqlRequest(
      base, tokenA, `SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE FROM ${names.types} ORDER BY ID`);
    checkTypesResult(tokyoTypes, "interactive types Asia/Tokyo", { ltzTimezone: "Asia/Tokyo" });
    const rendered = await sqlRequest(
      base, tokenA,
      `SELECT TO_CHAR(TZ_VALUE, 'YYYY-MM-DD HH24:MI:SS.FF6 TZHTZM') AS TZ_TEXT, ` +
      `TO_CHAR(LTZ_VALUE, 'YYYY-MM-DD HH24:MI:SS.FF6 TZHTZM') AS LTZ_TEXT FROM ${names.types} WHERE ID = 1`);
    expectRows(rendered, "interactive rendered timestamps",
      [["2026-12-08 18:04:05.123456 +0000", "2026-12-09 03:04:05.123456 +0900"]], ["TZ_TEXT", "LTZ_TEXT"]);
    await performSetupSql(base, tokenA, "user A timezone reset", "ALTER SESSION SET TIMEZONE = 'UTC'");

    const padding = "x".repeat(4096);
    const ten = "(VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9))";
    const longQuery = `SELECT a.x * 100 + b.x * 10 + c.x AS ID, '${padding}' AS PAD ` +
      `FROM ${ten} AS a (x), ${ten} AS b (x), ${ten} AS c (x) ORDER BY ID`;
    const interactiveLong = await sqlRequest(base, tokenA, longQuery);
    checkLongResult(interactiveLong, "interactive long result", padding);

    // Verify the audit path before PAT-dependent steps so a broken audit
    // pipeline is distinguishable from an incomplete PAT implementation.
    const interactiveAuditId = await waitForQueryAudit(base, adminToken, interactiveA.queryId, {
      userName: names.userA,
      roleName: names.roleA,
    }, "interactive query audit");
    if (typeof interactiveAuditId !== "string" || !UUID_RE.test(interactiveAuditId)) {
      throw new Error("interactive query audit returned no event id");
    }

    enter("PAT issuance, role binding and audit id");
    const now = Date.now();
    const anonPat = await postJson(base, "/v1/pats", { role: names.roleA, expires_at: now + 60_000, purpose: "read" }, undefined);
    expectDenied(anonPat, "PAT issuance without an interactive session", [401, 403, 404]);
    const missingExpiry = await postJson(base, "/v1/pats", { role: names.roleA, purpose: "read" }, tokenA);
    expectOk(missingExpiry, "PAT issuance without expiry must be rejected", 400);
    const ungrantedRole = await postJson(base, "/v1/pats", { role: names.roleB, expires_at: now + 60_000, purpose: "read" }, tokenA);
    expectDenied(ungrantedRole, "PAT issuance with an ungranted role", [403, 404]);

    const patA = await issuePat(base, tokenA, { role: names.roleA, expiresAt: now + 24 * 60 * 60 * 1000 }, "PAT A");
    const patB = await issuePat(base, tokenB, { role: names.roleB, expiresAt: now + 24 * 60 * 60 * 1000 }, "PAT B");
    secretValues.push(patA.token, patB.token);

    const patIssueAttempt = await postJson(base, "/v1/pats",
      { role: names.roleA, expires_at: now + 60_000, purpose: "read" }, patA.token);
    expectDenied(patIssueAttempt, "PAT issuance with a PAT bearer must be rejected", [401, 403, 404]);

    const patSharedA = await sqlRequest(base, patA.token, `SELECT ID, LABEL FROM ${names.shared} ORDER BY ID`);
    expectWarehouseQuery(patSharedA, "PAT A shared table");
    expectRows(patSharedA, "PAT A shared table", [[1, "shared-one"], [2, "shared-two"], [3, "shared-three"]], ["ID", "LABEL"]);
    const patSharedB = await sqlRequest(base, patB.token, `SELECT ID, LABEL FROM ${names.shared} ORDER BY ID`);
    expectWarehouseQuery(patSharedB, "PAT B shared table");
    expectRows(patSharedB, "PAT B shared table", [[1, "shared-one"], [2, "shared-two"], [3, "shared-three"]], ["ID", "LABEL"]);

    const patRoleA = await sqlRequest(base, patA.token, "SELECT CURRENT_ROLE() AS R, CURRENT_USER() AS U");
    expectWarehouseQuery(patRoleA, "PAT A current role/user");
    expectRows(patRoleA, "PAT A current role/user", [[names.roleA, names.userA]], ["R", "U"]);
    const patRecordsA = await sqlRequest(base, patA.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(patRecordsA, "PAT A records");
    expectRows(patRecordsA, "PAT A records", [[1, "east", "MASKED_A"], [3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    const patRecordsB = await sqlRequest(base, patB.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(patRecordsB, "PAT B records");
    expectRows(patRecordsB, "PAT B records", [[2, "west", "west-visible-2"], [4, "west", "west-visible-4"]], ["ID", "REGION", "SECRET"]);

    const patTypes = await sqlRequest(
      base, patA.token, `SELECT ID, DEC_VALUE, NULL_VALUE, DATE_VALUE, TZ_VALUE, LTZ_VALUE, VARIANT_VALUE FROM ${names.types} ORDER BY ID`);
    checkTypesResult(patTypes, "PAT A types");
    const patLong = await sqlRequest(base, patA.token, longQuery);
    checkLongResult(patLong, "PAT A long result", padding);

    const patAuditId = await waitForQueryAudit(base, adminToken, patRecordsA.queryId, {
      userName: names.userA,
      roleName: names.roleA,
    }, "PAT query audit");
    if (typeof patAuditId !== "string" || !UUID_RE.test(patAuditId)) {
      throw new Error("PAT query audit returned no event id");
    }

    const readWrite = await sqlRequest(base, patA.token, `INSERT INTO ${names.shared} VALUES (99, 'forbidden')`);
    expectDenied(readWrite, "read-purpose PAT rejects a write", [403]);

    enter("PAT revocation, ownership and saved-result refusal");
    const deleteByOther = await deletePatRaw(base, tokenB, patA.id);
    expectDenied(deleteByOther, "another user cannot delete PAT A", [403, 404]);
    const patAStillValid = await sqlRequest(base, patA.token, `SELECT ID FROM ${names.shared} WHERE ID = 1`);
    expectRows(patAStillValid, "PAT A survives foreign delete", [[1]], ["ID"]);

    const revokePat = await issuePat(base, tokenA, { role: names.roleA, expiresAt: Date.now() + 60 * 60 * 1000 }, "temporary revoke PAT");
    secretValues.push(revokePat.token);
    const revokePage = await sqlRequest(base, revokePat.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`, { pageSize: 1 });
    expectWarehouseQuery(revokePage, "revoke PAT page");
    expectRows(revokePage, "revoke PAT page", [[1, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    if (typeof revokePage.nextPage !== "string" || revokePage.nextPage.length === 0) {
      throw new Error("revoke PAT page did not return x-shirokuma-next-page");
    }
    const revokeScan = await sqlRequest(base, revokePat.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(revokeScan, "revoke PAT stored result");
    await deletePat(base, tokenA, revokePat.id, "delete temporary revoke PAT");
    const revokedStatement = await sqlRequest(base, revokePat.token, `SELECT ID FROM ${names.shared} ORDER BY ID`);
    expectDenied(revokedStatement, "deleted PAT cannot run a new statement", [401, 403, 404]);
    const revokedPage = await getPage(base, revokePat.token, revokePage.nextPage);
    expectDenied(revokedPage, "deleted PAT cannot fetch a saved result page", [401, 403, 404]);
    const revokedScan = await sqlRequest(base, revokePat.token, `SELECT * FROM TABLE(RESULT_SCAN('${revokeScan.queryId}'))`);
    expectDenied(revokedScan, "deleted PAT cannot RESULT_SCAN a saved result", [401, 403, 404]);

    enter("PAT expiry");
    const expiryAt = Date.now() + 5000;
    const expirePat = await issuePat(base, tokenA, { role: names.roleA, expiresAt: expiryAt }, "temporary expiry PAT");
    secretValues.push(expirePat.token);
    const expirePage = await sqlRequest(base, expirePat.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`, { pageSize: 1 });
    expectWarehouseQuery(expirePage, "expiry PAT page before expiry");
    expectRows(expirePage, "expiry PAT page before expiry", [[1, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    if (typeof expirePage.nextPage !== "string" || expirePage.nextPage.length === 0) {
      throw new Error("expiry PAT page did not return x-shirokuma-next-page");
    }
    const expireScan = await sqlRequest(base, expirePat.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(expireScan, "expiry PAT stored result before expiry");

    enter("permission change and saved-result refusal");
    const savedPage = await sqlRequest(base, patA.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`, { pageSize: 1 });
    expectWarehouseQuery(savedPage, "PAT A paged result");
    expectRows(savedPage, "PAT A paged result", [[1, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    if (typeof savedPage.nextPage !== "string" || savedPage.nextPage.length === 0) {
      throw new Error("PAT A paged result did not return x-shirokuma-next-page");
    }
    const savedPageNext = await getPage(base, patA.token, savedPage.nextPage);
    // Saved result pages are Arrow IPC responses; the gate does not add the
    // SQL route header, so verify status and rows instead of warehouse headers.
    expectRows(savedPageNext, "PAT A saved page before revoke", [[3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    const savedPlain = await sqlRequest(base, patA.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectWarehouseQuery(savedPlain, "PAT A saved result");
    expectRows(savedPlain, "PAT A saved result", [[1, "east", "MASKED_A"], [3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);
    const scanBefore = await sqlRequest(base, patA.token, `SELECT * FROM TABLE(RESULT_SCAN('${savedPlain.queryId}'))`);
    expectWarehouseQuery(scanBefore, "PAT A RESULT_SCAN before revoke");
    expectRows(scanBefore, "PAT A RESULT_SCAN before revoke", [[1, "east", "MASKED_A"], [3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);

    await setup("revoke records from role A", `REVOKE SELECT ON TABLE ${names.records} FROM ROLE ${names.roleA}`);
    const revokedSelect = await sqlRequest(base, patA.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectObjectNotFound(revokedSelect, "PAT A select after REVOKE");
    const oldPage = await getPage(base, patA.token, savedPage.nextPage);
    expectObjectNotFound(oldPage, "PAT A saved page after REVOKE");
    const oldScan = await sqlRequest(base, patA.token, `SELECT * FROM TABLE(RESULT_SCAN('${savedPlain.queryId}'))`);
    expectObjectNotFound(oldScan, "PAT A RESULT_SCAN after REVOKE");
    const oldScanInteractive = await sqlRequest(base, tokenA, `SELECT * FROM TABLE(RESULT_SCAN('${savedPlain.queryId}'))`);
    expectObjectNotFound(oldScanInteractive, "interactive RESULT_SCAN after REVOKE");
    await setup("restore records to role A", `GRANT SELECT ON TABLE ${names.records} TO ROLE ${names.roleA}`);
    const restored = await sqlRequest(base, patA.token, `SELECT ID, REGION, SECRET FROM ${names.records} ORDER BY ID`);
    expectRows(restored, "PAT A records after GRANT", [[1, "east", "MASKED_A"], [3, "east", "MASKED_A"]], ["ID", "REGION", "SECRET"]);

    const remaining = Math.max(0, expiryAt + 400 - Date.now());
    if (remaining > 0) await sleep(remaining);
    const expiredStatement = await sqlRequest(base, expirePat.token, `SELECT ID FROM ${names.shared} ORDER BY ID`);
    expectDenied(expiredStatement, "expired PAT cannot run a statement", [401, 403, 404]);
    const expiredPage = await getPage(base, expirePat.token, expirePage.nextPage);
    expectDenied(expiredPage, "expired PAT cannot fetch a saved result page", [401, 403, 404]);
    const expiredScan = await sqlRequest(base, expirePat.token, `SELECT * FROM TABLE(RESULT_SCAN('${expireScan.queryId}'))`);
    expectDenied(expiredScan, "expired PAT cannot RESULT_SCAN a saved result", [401, 403, 404]);

    enter("hook");
    await runHook(hook, {
      url: base,
      target,
      pat: patA.token,
      pat2: patB.token,
      adminToken,
      table: names.shared,
      roleA: names.roleA,
      roleB: names.roleB,
      userAToken: tokenA,
    });

    console.log(`OK: ${target} passed 3C live checks (table ${names.shared})`);
  } catch (error) {
    failure = error instanceof Error ? error : new Error(String(error));
    failure = new Error(`[${phase.name}] ${failure.message}`);
  } finally {
    if (cleanupAdminReady && adminToken) {
      let notes = [];
      try {
        const cleaned = await cleanupSyntheticTarget({
          base,
          adminToken,
          database: names.db,
          warehouse: names.wh,
          createdDatabase,
          createdWarehouse,
          secrets: secretValues,
        });
        notes = cleaned.notes;
        if ((createdDatabase || createdWarehouse) && notes.length === 0) {
          console.log(`[${target}] cleanup: dropped synthetic database and warehouse`);
        }
      } catch (error) {
        notes = [`cleanup failed: ${redactSecrets(error instanceof Error ? error.message : String(error), secretValues)}`];
      }
      if (notes.length > 0) {
        const note = notes.join("; ");
        if (failure) failure = new Error(`${failure.message}\n${note}`);
        else failure = new Error(note);
      }
    }
  }
  if (failure) {
    console.error(`NG: ${target} ${redactSecrets(failure.message, secretValues)}`);
    throw failure;
  }
}

async function deletePatRaw(base, sessionToken, id) {
  const res = await fetch(`${base}/v1/pats/${encodeURIComponent(id)}`, {
    method: "DELETE",
    headers: headersFor(base, sessionToken),
  });
  return readResponse(res);
}

async function main() {
  const setupToken = process.env.LH3C_SETUP_TOKEN;
  const nativeUrl = process.env.LH3C_NATIVE_URL;
  const workersUrl = process.env.LH3C_WORKERS_URL;
  const hook = process.env.SHIROKUMA_3C_HOOK || undefined;
  if (!setupToken || !nativeUrl || !workersUrl) {
    console.error("NG: LH3C_SETUP_TOKEN, LH3C_NATIVE_URL and LH3C_WORKERS_URL are required (run scripts/stage3c-live.sh)");
    process.exitCode = 2;
    return;
  }
  let failed = false;
  for (const [target, base] of [["native", nativeUrl], ["workers", workersUrl]]) {
    try {
      await runTarget({ target, base, setupToken, hook });
    } catch (error) {
      failed = true;
      if (!(error instanceof Error)) console.error(`NG: ${target}: ${String(error)}`);
    }
  }
  if (failed) process.exitCode = 1;
}

function isDirectExecution() {
  if (process.argv[1] === undefined) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(MODULE_PATH);
  } catch {
    return false;
  }
}

if (isDirectExecution()) {
  await main();
}
