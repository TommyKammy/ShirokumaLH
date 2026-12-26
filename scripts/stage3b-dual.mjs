#!/usr/bin/env node
// Stage 3B-04 local two-transfer verification against the real native server
// (node dist/node-server.mjs) and the real local Workers runtime
// (wrangler dev --local). Both targets are started separately with fresh
// temporary state and dynamic ports. Account state is moved only through the
// split transfer API in deploy/cloudflare/restore-account.mjs; session/auth
// storage is copied with SQLite SQL and cleaned with deploy/clear-auth.sql.
//
// No engine is required: the scenario uses only control-plane DDL, and a
// loopback stub accepts /v1/audit while counting any non-audit engine request.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer as createNetServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { DatabaseSync } from "node:sqlite";
import {
  exportAccountParts,
  importAccountParts,
} from "../deploy/cloudflare/restore-account.mjs";

const MODULE_PATH = fileURLToPath(import.meta.url);
const REPO_ROOT = resolve(dirname(MODULE_PATH), "..");
const EDGE_DIR = join(REPO_ROOT, "apps", "edge");
const NODE_SERVER = join(EDGE_DIR, "dist", "node-server.mjs");
const CORE_WASM = join(EDGE_DIR, "wasm", "core.wasm");
const WRANGLER_BIN = join(EDGE_DIR, "node_modules", "wrangler", "bin", "wrangler.js");
export const CLEAR_AUTH_SQL_PATH = join(REPO_ROOT, "deploy", "clear-auth.sql");

export const FROZEN_ENV = Object.freeze({ ACCOUNT_MAINTENANCE_FROZEN: "1" });
export const STOP_CONFIRMATION = Object.freeze({
  quiescent: true,
  unsettled: 0,
  runningInstances: 0,
  tasksFrozen: true,
  pipesFrozen: true,
  gcFrozen: true,
  auditPending: 0,
});
export const FROZEN_ERROR = Object.freeze({
  code: "ACCOUNT_MAINTENANCE_FROZEN",
  sqlstate: "57P03",
  message: "The account is frozen for maintenance and does not accept new work.",
});

const AUTH_TABLES = [
  "user",
  "account",
  "session",
  "verification",
  "jwks",
  "oauthAccessToken",
  "oauthRefreshToken",
  "oauthClient",
  "cli_device",
  "cli_attempts",
];
const ROWS_PER_PART = 3;
const TEST_ADMIN_EMAIL = "admin@example.test";
const TEST_ANALYST_EMAIL = "analyst@example.test";
const TEST_PASSWORD = "correct horse battery staple";

function randomHex(bytes) {
  return randomBytes(bytes).toString("hex");
}

function uuidv7() {
  const bytes = randomBytes(16);
  let ms = Date.now();
  for (let i = 5; i >= 0; i--) {
    bytes[i] = ms % 256;
    ms = Math.floor(ms / 256);
  }
  bytes[6] = (bytes[6] & 0x0f) | 0x70;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = bytes.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function tableExists(db, name) {
  return db.prepare("SELECT 1 AS present FROM sqlite_master WHERE type='table' AND name=?").get(name) !== undefined;
}

function tableCount(db, name) {
  if (!tableExists(db, name)) return null;
  return Number(db.prepare(`SELECT COUNT(*) AS n FROM "${name}"`).get().n);
}

/** Creates an empty schema-compatible account SQLite database for a restore destination. */
export function openEmptyAccountDb(path, options = {}) {
  if (existsSync(path)) throw Error(`empty destination already exists: ${path}`);
  mkdirSync(dirname(path), { recursive: true });
  const db = new DatabaseSync(path);
  const statements = [];
  if (options.miniflare === true) {
    statements.push(
      "CREATE TABLE __miniflare_do_name (id INTEGER PRIMARY KEY, name TEXT)",
      "INSERT INTO __miniflare_do_name (id, name) VALUES (1, 'account')",
    );
  }
  statements.push(
    `CREATE TABLE authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL)`,
    `CREATE TABLE account_schema (
      id INTEGER PRIMARY KEY CHECK (id = 1),
      version INTEGER NOT NULL
    )`,
    `INSERT INTO account_schema (id, version) VALUES (1, 1)`,
    `CREATE TABLE IF NOT EXISTS account_checkpoint_segments (
      first_version INTEGER PRIMARY KEY,
      last_version INTEGER NOT NULL,
      entry_count INTEGER NOT NULL,
      format INTEGER NOT NULL,
      entries TEXT NOT NULL,
      digest TEXT NOT NULL,
      bytes INTEGER NOT NULL,
      CHECK (first_version >= 1),
      CHECK (last_version >= first_version),
      CHECK (entry_count = last_version - first_version + 1)
    )`,
    `CREATE TABLE IF NOT EXISTS audit_outbox (
      seq INTEGER PRIMARY KEY AUTOINCREMENT,
      payload TEXT NOT NULL
    )`,
    `CREATE TABLE IF NOT EXISTS audit_sink (
      id INTEGER PRIMARY KEY,
      namespace TEXT NOT NULL,
      cutoff INTEGER NOT NULL DEFAULT 0
    )`,
    `CREATE TABLE IF NOT EXISTS audit_inflight (
      event_id TEXT PRIMARY KEY,
      started_ms INTEGER NOT NULL,
      payload TEXT NOT NULL
    )`,
    `CREATE INDEX IF NOT EXISTS audit_inflight_started ON audit_inflight (started_ms)`,
    `CREATE TRIGGER IF NOT EXISTS audit_outbox_received AFTER INSERT ON audit_outbox
      BEGIN
        DELETE FROM audit_inflight WHERE event_id = json_extract(NEW.payload, '$.event_id');
      END`,
  );
  db.exec(statements.join(";\n") + ";");
  return db;
}

/** Wraps a node:sqlite DatabaseSync in the Account DO storage shape used by restore-account.mjs. */
export function sqliteAccountStorage(db) {
  return {
    sql: {
      exec(statement, ...args) {
        return { toArray: () => db.prepare(statement).all(...args) };
      },
    },
    transactionSync(work) {
      db.exec("BEGIN IMMEDIATE");
      try {
        const result = work();
        db.exec("COMMIT");
        return result;
      } catch (error) {
        try {
          db.exec("ROLLBACK");
        } catch {
          // Return the original failure.
        }
        throw error;
      }
    },
  };
}

/** Applies deploy/clear-auth.sql with the same pragma/transaction shape as deploy/native/reset.mjs. */
export function applyClearAuthSql(db, sqlPath = CLEAR_AUTH_SQL_PATH) {
  const sql = readFileSync(sqlPath, "utf8");
  db.exec("PRAGMA foreign_keys=ON; BEGIN;");
  try {
    db.exec(sql);
    db.exec("COMMIT;");
  } catch (error) {
    try {
      db.exec("ROLLBACK;");
    } catch {
      // Return the original failure.
    }
    throw error;
  }
}

/** Copies a SQLite database using SQLite's VACUUM INTO (never a directory copy). */
export function copySqliteByVacuum(sourcePath, destPath) {
  if (existsSync(destPath)) throw Error(`sqlite destination already exists: ${destPath}`);
  mkdirSync(dirname(destPath), { recursive: true });
  const source = new DatabaseSync(sourcePath, { readOnly: true });
  try {
    source.exec("PRAGMA busy_timeout = 5000");
    source.exec(`VACUUM INTO '${destPath.replaceAll("'", "''")}'`);
  } finally {
    source.close();
  }
}

function ledgerRows(db) {
  return db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all().map((row) => ({
    version: Number(row.version),
    entry: String(row.entry),
  }));
}

function ledgerSummary(db) {
  const rows = ledgerRows(db);
  return {
    count: rows.length,
    lastVersion: rows.at(-1)?.version ?? 0,
    sha256: createHash("sha256").update(JSON.stringify(rows)).digest("hex"),
    rows,
  };
}

function readAccountState(accountDbPath) {
  const db = new DatabaseSync(accountDbPath, { readOnly: true });
  try {
    const ledger = ledgerSummary(db);
    const sink = tableExists(db, "audit_sink")
      ? db.prepare("SELECT namespace, cutoff FROM audit_sink WHERE id=1").get()
      : undefined;
    return {
      ledger: {
        count: ledger.count,
        lastVersion: ledger.lastVersion,
        sha256: ledger.sha256,
      },
      ledgerRows: ledger.rows,
      auditSink: sink === undefined
        ? null
        : { namespace: String(sink.namespace), cutoff: Number(sink.cutoff) },
      auditOutbox: tableCount(db, "audit_outbox"),
      auditInflight: tableCount(db, "audit_inflight"),
      accountRestoresTable: tableExists(db, "account_restores"),
      accountRestores: tableExists(db, "account_restores")
        ? db.prepare("SELECT id FROM account_restores ORDER BY id").all().map((row) => String(row.id))
        : [],
      checkpointRows: tableCount(db, "account_checkpoint_segments"),
    };
  } finally {
    db.close();
  }
}

function readAuthState(authDbPath) {
  const db = new DatabaseSync(authDbPath, { readOnly: true });
  try {
    const counts = {};
    for (const name of AUTH_TABLES) counts[name] = tableExists(db, name) ? Number(db.prepare(`SELECT COUNT(*) AS n FROM "${name}"`).get().n) : null;
    const accountTokens = tableExists(db, "account")
      ? Number(db.prepare(
        `SELECT COUNT(*) AS n FROM account WHERE accessToken IS NOT NULL
          OR refreshToken IS NOT NULL OR idToken IS NOT NULL
          OR accessTokenExpiresAt IS NOT NULL OR refreshTokenExpiresAt IS NOT NULL`,
      ).get().n)
      : null;
    return { counts, accountTokens };
  } finally {
    db.close();
  }
}

function assertClearAuthApplied(before, after) {
  for (const name of ["user", "account"]) {
    assert.equal(after.counts[name], before.counts[name], `${name} rows must survive clear-auth.sql`);
  }
  for (const name of ["session", "oauthAccessToken", "oauthRefreshToken", "verification", "jwks", "cli_device", "cli_attempts"]) {
    if (after.counts[name] === null) continue;
    assert.equal(after.counts[name], 0, `${name} rows must be cleared by clear-auth.sql`);
  }
  assert.equal(after.accountTokens, 0, "account tokens must be cleared by clear-auth.sql");
}

function sanitizedLogs(handle) {
  return handle.logs().slice(-3000);
}

function freePort() {
  return new Promise((resolvePort, reject) => {
    const server = createNetServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close((error) => (error ? reject(error) : resolvePort(port)));
    });
  });
}

async function waitFor(predicate, options) {
  const { timeoutMs = 30000, intervalMs = 100, label = "condition" } = options ?? {};
  const deadline = Date.now() + timeoutMs;
  let lastError;
  while (Date.now() < deadline) {
    try {
      const value = await predicate();
      if (value) return value;
    } catch (error) {
      lastError = error;
    }
    await delay(intervalMs);
  }
  throw Error(`timed out waiting for ${label}${lastError ? `: ${lastError.message}` : ""}`);
}

function baseChildEnv(extra = {}) {
  const safe = {};
  for (const key of ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "USER", "SHELL"]) {
    if (process.env[key] !== undefined) safe[key] = process.env[key];
  }
  return { ...safe, ...extra };
}

function spawnManaged(command, args, options, base, redactions = []) {
  const child = spawn(command, args, {
    cwd: options.cwd,
    env: options.env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const exited = once(child, "exit").then(([code, signal]) => ({ code, signal }));
  const chunks = [];
  let size = 0;
  const retain = (chunk) => {
    const text = String(chunk);
    chunks.push(text);
    size += text.length;
    while (size > 12000 && chunks.length > 1) size -= chunks.shift().length;
  };
  child.stdout.on("data", retain);
  child.stderr.on("data", retain);
  const handle = {
    child,
    base,
    exited,
    label: options.label ?? command,
    logs() {
      let text = chunks.join("");
      for (const value of redactions) {
        if (typeof value === "string" && value.length > 0) text = text.replaceAll(value, "[redacted]");
      }
      return text;
    },
    async stop() {
      if (child.exitCode === null) {
        child.kill("SIGTERM");
        const result = await Promise.race([
          exited.then(() => "exited"),
          delay(10000).then(() => "timeout"),
        ]);
        if (result === "timeout") {
          child.kill("SIGKILL");
          await exited;
        }
      } else {
        await exited;
      }
    },
  };
  return handle;
}

async function waitUp(handle, timeoutMs = 40000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (handle.child.exitCode !== null) {
      throw Error(`${handle.label} exited early (${handle.child.exitCode}): ${sanitizedLogs(handle)}`);
    }
    try {
      const response = await fetch(handle.base + "/healthz");
      if (response.ok) return handle;
    } catch {
      // Keep waiting for the local listener.
    }
    await delay(200);
  }
  await handle.stop();
  throw Error(`${handle.label} did not become ready: ${sanitizedLogs(handle)}`);
}

async function startAuditEngineStub() {
  const state = {
    auditRequests: 0,
    acceptedEvents: 0,
    engineRequests: 0,
    enginePaths: [],
  };
  const server = createHttpServer(async (request, response) => {
    let body = "";
    try {
      for await (const chunk of request) body += chunk;
    } catch {
      response.writeHead(400).end();
      return;
    }
    if (request.method === "POST" && request.url === "/v1/audit") {
      try {
        const parsed = JSON.parse(body);
        const events = Array.isArray(parsed.events) ? parsed.events : [];
        state.auditRequests += 1;
        state.acceptedEvents += events.length;
        response.writeHead(200, { "content-type": "application/json" });
        response.end(JSON.stringify({ accepted: events.length }));
      } catch {
        response.writeHead(400).end();
      }
      return;
    }
    state.engineRequests += 1;
    state.enginePaths.push(`${request.method} ${request.url}`);
    response.writeHead(501, { "content-type": "application/json" });
    response.end(JSON.stringify({
      code: "ENGINE_UNAVAILABLE",
      sqlstate: "08001",
      message: "This local verification stub records audit delivery only.",
    }));
  });
  await new Promise((resolveListen, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolveListen);
  });
  const address = server.address();
  const port = typeof address === "object" && address !== null ? address.port : 0;
  return {
    url: `http://127.0.0.1:${port}`,
    state,
    snapshot() {
      return {
        auditRequests: state.auditRequests,
        acceptedEvents: state.acceptedEvents,
        engineRequests: state.engineRequests,
        enginePaths: [...state.enginePaths],
      };
    },
    async close() {
      if (typeof server.closeAllConnections === "function") server.closeAllConnections();
      await new Promise((resolveClose) => server.close(() => resolveClose()));
    },
  };
}

function wranglerCommand(args, options = {}) {
  const env = baseChildEnv({
    CI: "true",
    WRANGLER_SEND_METRICS: "false",
    NO_COLOR: "1",
  });
  try {
    return execFileSync(process.execPath, [WRANGLER_BIN, ...args], {
      cwd: EDGE_DIR,
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch (error) {
    const stderr = String(error.stderr ?? error.stdout ?? error.message);
    throw Error(`wrangler ${args.slice(0, 3).join(" ")} failed: ${stderr.slice(-2000)}`);
  }
}

function spawnNativeEdge(scenario, role, options = {}) {
  const dir = scenario.dirs[role];
  const env = baseChildEnv({
    SHIROKUMA_EDGE_DATA: dir.dataDir,
    SHIROKUMA_EDGE_LISTEN: `127.0.0.1:${scenario.port}`,
    PUBLIC_URL: scenario.base,
    BETTER_AUTH_SECRET: scenario.secret,
    FIRST_ADMIN: "setup",
    SETUP_TOKEN: scenario.setupToken,
    ALLOW_SIGNUP: "1",
    ALLOW_DEV_SESSIONS: "1",
    ENGINE_URL: scenario.auditUrl,
    AUDIT_ENGINE_URL: scenario.auditUrl,
    SHIROKUMA_GC_COMMAND: "",
    SHIROKUMA_TASK_COMMAND: "",
    ENGINE_COMMAND: "",
    ...(options.frozen ? { ACCOUNT_MAINTENANCE_FROZEN: "1" } : {}),
    ...(options.restoreId ? { ACCOUNT_RESTORE_ID: options.restoreId } : {}),
  });
  return spawnManaged(
    process.execPath,
    [NODE_SERVER],
    { cwd: EDGE_DIR, env, label: `node ${role}${options.frozen ? " frozen" : ""}` },
    scenario.base,
    [scenario.secret, scenario.setupToken],
  );
}

function spawnWranglerEdge(scenario, role, options = {}) {
  const dir = scenario.dirs[role];
  const vars = [
    "PUBLIC_URL:" + scenario.base,
    "BETTER_AUTH_SECRET:" + scenario.secret,
    "ENGINE_URL:" + scenario.auditUrl,
    "FIRST_ADMIN:setup",
    "SETUP_TOKEN:" + scenario.setupToken,
    "ALLOW_SIGNUP:1",
    "ALLOW_DEV_SESSIONS:1",
    ...(options.frozen ? ["ACCOUNT_MAINTENANCE_FROZEN:1"] : []),
    ...(options.restoreId ? ["ACCOUNT_RESTORE_ID:" + options.restoreId] : []),
  ];
  const args = [
    WRANGLER_BIN,
    "dev",
    "--local",
    "--env",
    "dev",
    "--env-file",
    scenario.emptyEnvFile,
    "--port",
    String(scenario.port),
    "--inspector-port",
    "0",
    "--persist-to",
    dir.persist,
    ...vars.flatMap((value) => ["--var", value]),
  ];
  const env = baseChildEnv({
    CI: "true",
    WRANGLER_SEND_METRICS: "false",
    NO_COLOR: "1",
  });
  return spawnManaged(
    process.execPath,
    args,
    { cwd: EDGE_DIR, env, label: `wrangler ${role}${options.frozen ? " frozen" : ""}` },
    scenario.base,
    [scenario.secret, scenario.setupToken],
  );
}

function locateSqliteFiles(persistDir, predicate) {
  const root = join(persistDir, "v3");
  if (!existsSync(root)) return [];
  const found = [];
  const visit = (dir) => {
    let entries;
    try {
      entries = readdirSync(dir);
    } catch {
      return;
    }
    for (const entry of entries) {
      const path = join(dir, entry);
      let stat;
      try {
        stat = statSync(path);
      } catch {
        continue;
      }
      if (stat.isDirectory()) {
        visit(path);
      } else if (entry.endsWith(".sqlite") && entry !== "metadata.sqlite") {
        let db;
        try {
          db = new DatabaseSync(path, { readOnly: true });
          const tables = new Set(
            db.prepare("SELECT name FROM sqlite_master WHERE type='table'").all().map((row) => String(row.name)),
          );
          if (predicate(tables)) found.push({ path, rel: relative(persistDir, path), tables });
        } catch {
          // Ignore partial or unrelated SQLite files.
        } finally {
          db?.close();
        }
      }
    }
  };
  visit(root);
  return found;
}

function locateAccountDb(persistDir) {
  const found = locateSqliteFiles(
    persistDir,
    (tables) => tables.has("account_schema") && tables.has("authz_log"),
  );
  assert.equal(found.length, 1, `expected one AccountDO sqlite database in ${persistDir}`);
  return found[0];
}

function locateD1Db(persistDir) {
  const found = locateSqliteFiles(
    persistDir,
    (tables) => tables.has("user") && tables.has("session") && tables.has("account"),
  );
  assert.equal(found.length, 1, `expected one D1 auth sqlite database in ${persistDir}`);
  return found[0];
}

async function jsonRequest(base, path, options = {}) {
  const headers = { ...(options.headers ?? {}) };
  const init = { method: options.method ?? "GET", headers };
  if (options.body !== undefined) {
    headers["content-type"] = headers["content-type"] ?? "application/json";
    init.body = JSON.stringify(options.body);
  }
  const response = await fetch(base + path, init);
  const text = await response.text();
  let json = null;
  if (text !== "") {
    try {
      json = JSON.parse(text);
    } catch {
      json = null;
    }
  }
  return { status: response.status, headers: response.headers, text, json };
}

function updateCookies(existing, response) {
  const jar = new Map(
    existing.split("; ").filter((part) => part !== "").map((part) => [part.split("=")[0], part]),
  );
  const values = typeof response.headers.getSetCookie === "function"
    ? response.headers.getSetCookie()
    : [];
  for (const raw of values) {
    const pair = raw.split(";")[0];
    if (pair) jar.set(pair.split("=")[0], pair);
  }
  return [...jar.values()].join("; ");
}

async function signUp(base, email, password, name) {
  const response = await jsonRequest(base, "/api/auth/sign-up/email", {
    method: "POST",
    headers: { origin: base, accept: "application/json" },
    body: { email, password, name },
  });
  assert.equal(response.status, 200, `sign-up ${email}: ${response.status} ${response.text}`);
  const cookie = updateCookies("", response);
  assert.match(cookie, /better-auth\.session_token=/, "sign-up must set the session cookie");
  return { userId: response.json.user.id, cookie };
}

async function signIn(base, email, password) {
  const response = await jsonRequest(base, "/api/auth/sign-in/email", {
    method: "POST",
    headers: { origin: base, accept: "application/json" },
    body: { email, password },
  });
  assert.equal(response.status, 200, `sign-in ${email}: ${response.status} ${response.text}`);
  const cookie = updateCookies("", response);
  assert.match(cookie, /better-auth\.session_token=/, "sign-in must set the session cookie");
  const session = await jsonRequest(base, "/api/auth/get-session", {
    headers: { cookie, origin: base, accept: "application/json" },
  });
  assert.equal(session.status, 200, "get-session after sign-in");
  assert.equal(session.json?.user?.email, email, "get-session must return the signed-in user");
  return cookie;
}

async function openSqlSession(base, email, cookie) {
  const response = await jsonRequest(base, "/v1/sessions", {
    method: "POST",
    headers: { cookie, origin: base },
  });
  assert.equal(response.status, 201, `open SQL session for ${email}: ${response.status} ${response.text}`);
  assert.equal(response.json?.session?.user, email === TEST_ADMIN_EMAIL ? "ADMIN" : "ANALYST1");
  return {
    token: response.json.token,
    user: response.json.session.user,
    role: response.json.session.role,
    cookie,
  };
}

async function sqlAs(base, token, sql, operationId) {
  return jsonRequest(base, "/v1/sql", {
    method: "POST",
    headers: { authorization: "Bearer " + token, origin: base },
    body: operationId === undefined ? { sql } : { sql, operation_id: operationId },
  });
}

async function expectSqlOk(base, token, sql, operationId) {
  const response = await sqlAs(base, token, sql, operationId);
  assert.equal(response.status, 200, `${sql}: ${response.status} ${response.text}`);
  return response;
}

function normalizeSqlResult(response) {
  assert.equal(response.status, 200);
  const body = response.json;
  return {
    route: body.route ?? null,
    columns: body.columns ?? null,
    rows: body.rows ?? null,
    operation: body.operation ?? null,
    warehouse: body.warehouse ?? null,
    warehouse_id: body.warehouse_id ?? null,
  };
}

function normalizeShow(response) {
  assert.equal(response.status, 200);
  const columns = response.json.columns ?? [];
  // is_current depends on the new session's selected database/schema/role, not
  // on restored privileges or catalog state; compare the rest of the rows.
  const keep = columns.map((column) => String(column.name).toLowerCase() !== "is_current");
  return {
    columns: columns.filter((_, index) => keep[index]),
    rows: (response.json.rows ?? []).map((row) => row.filter((_, index) => keep[index])),
  };
}

async function showOperations(base, token, operationId) {
  const response = await expectSqlOk(base, token, `SHOW OPERATIONS ID = '${operationId}'`);
  return { version: response.json.version, snapshot: normalizeShow(response) };
}

async function captureAdminSnapshots(base, adminToken) {
  return {
    grants: normalizeShow(await expectSqlOk(base, adminToken, "SHOW GRANTS TO ROLE analyst")),
    databases: normalizeShow(await expectSqlOk(base, adminToken, "SHOW DATABASES")),
    schemas: normalizeShow(await expectSqlOk(base, adminToken, "SHOW SCHEMAS IN DATABASE sales")),
    roles: normalizeShow(await expectSqlOk(base, adminToken, "SHOW ROLES")),
  };
}

async function captureAnalystView(base, analystToken) {
  const allowed = [];
  for (const sql of ["USE DATABASE sales", "USE SCHEMA sales.raw"]) {
    const response = await sqlAs(base, analystToken, sql);
    allowed.push({ sql, status: response.status });
  }
  const tables = normalizeShow(await expectSqlOk(base, analystToken, "SHOW TABLES IN SCHEMA sales.raw"));
  const denied = await sqlAs(base, analystToken, "CREATE ROLE denied_role");
  return {
    allowed,
    tables,
    denied: { status: denied.status, code: denied.json?.code ?? null },
  };
}

async function waitAuditDrained(accountDbPath, label) {
  return waitFor(() => {
    const db = new DatabaseSync(accountDbPath, { readOnly: true });
    try {
      db.exec("PRAGMA busy_timeout = 1000");
      if (!tableExists(db, "audit_sink")) return null;
      const outbox = Number(db.prepare("SELECT COUNT(*) AS n FROM audit_outbox").get().n);
      const inflight = Number(db.prepare("SELECT COUNT(*) AS n FROM audit_inflight").get().n);
      const sink = db.prepare("SELECT namespace, cutoff FROM audit_sink WHERE id=1").get();
      if (outbox !== 0 || inflight !== 0 || sink === undefined) return null;
      return { namespace: String(sink.namespace), cutoff: Number(sink.cutoff) };
    } finally {
      db.close();
    }
  }, { timeoutMs: 30000, intervalMs: 200, label: `audit drain (${label})` });
}

async function setupSource(base, scenario, accountDbPath) {
  const adminEmail = TEST_ADMIN_EMAIL;
  const analystEmail = TEST_ANALYST_EMAIL;
  const password = TEST_PASSWORD;
  const adminSignup = await signUp(base, adminEmail, password, "Admin");
  const adminCookie = adminSignup.cookie;
  const setup = await jsonRequest(base, "/v1/setup", {
    method: "POST",
    headers: { cookie: adminCookie, origin: base },
    body: { token: scenario.setupToken, name: "ADMIN" },
  });
  assert.equal(setup.status, 201, `setup: ${setup.status} ${setup.text}`);
  const admin = await openSqlSession(base, adminEmail, adminCookie);
  assert.equal(admin.role, "ACCOUNTADMIN");

  const setupStatements = [
    "USE ROLE ACCOUNTADMIN",
    "CREATE ROLE analyst",
    "CREATE DATABASE sales",
    "CREATE SCHEMA sales.raw",
    "GRANT USAGE ON DATABASE sales TO ROLE analyst",
    "GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst",
  ];
  for (const sql of setupStatements) await expectSqlOk(base, admin.token, sql);

  const opRole = uuidv7();
  const opRoleSql = "CREATE ROLE dual_ops_role";
  const opRoleResponse = await expectSqlOk(base, admin.token, opRoleSql, opRole);
  const opRoleResult = normalizeSqlResult(opRoleResponse);
  assert.equal(opRoleResult.operation, opRole);
  const opRoleSnapshot = await showOperations(base, admin.token, opRole);

  const resendSource = await expectSqlOk(base, admin.token, opRoleSql, opRole);
  assert.deepEqual(normalizeSqlResult(resendSource), opRoleResult);
  assert.equal((await showOperations(base, admin.token, opRole)).version, opRoleSnapshot.version);
  const conflictResponse = await sqlAs(base, admin.token, "CREATE ROLE conflict_role", opRole);
  assert.equal(conflictResponse.status, 409);
  assert.equal(conflictResponse.json?.code, "OPERATION_ID_CONFLICT");

  const analystSignup = await signUp(base, analystEmail, password, "Analyst");
  const link = await jsonRequest(base, "/v1/dev/users", {
    method: "POST",
    headers: { authorization: "Bearer " + admin.token, origin: base },
    body: {
      name: "ANALYST1",
      subject: analystSignup.userId,
      default_role: "ANALYST",
      no_secondary_roles: true,
    },
  });
  assert.equal(link.status, 201, `link analyst: ${link.status} ${link.text}`);
  await expectSqlOk(base, admin.token, "GRANT ROLE analyst TO USER analyst1");
  const analyst = await openSqlSession(base, analystEmail, analystSignup.cookie);
  assert.equal(analyst.role, "ANALYST");

  const analystView = await captureAnalystView(base, analyst.token);
  assert.equal(analystView.denied.status, 403);
  assert.equal(analystView.denied.code, "INSUFFICIENT_PRIVILEGES");
  assert.deepEqual(analystView.allowed.map((item) => item.status), [200, 200]);
  const adminSnapshots = await captureAdminSnapshots(base, admin.token);

  const resolvedAccountDbPath = typeof accountDbPath === "function" ? accountDbPath() : accountDbPath;
  const audit = await waitAuditDrained(resolvedAccountDbPath, "source");
  return {
    adminEmail,
    analystEmail,
    password,
    setupToken: scenario.setupToken,
    admin: { token: admin.token, cookie: admin.cookie },
    analyst: { token: analyst.token, cookie: analyst.cookie },
    ops: [{
      operationId: opRole,
      sql: opRoleSql,
      result: opRoleResult,
      snapshot: opRoleSnapshot.snapshot,
    }],
    snapshots: adminSnapshots,
    analystView,
    conflict: { status: conflictResponse.status, code: conflictResponse.json?.code ?? null },
    audit,
  };
}

/** Exports split parts from a real SQLite database and imports them into a fresh empty one. */
export function splitTransferAccount({
  sourceAccountDbPath,
  destAccountDbPath,
  namespace,
  rowsPerPart = ROWS_PER_PART,
  miniflare = false,
  requireMultipleParts = true,
}) {
  const sourceDb = new DatabaseSync(sourceAccountDbPath, { readOnly: true });
  let sourceRows;
  let digestBefore;
  let exported;
  try {
    sourceRows = ledgerRows(sourceDb);
    digestBefore = createHash("sha256").update(JSON.stringify(sourceRows)).digest("hex");
    exported = exportAccountParts(sqliteAccountStorage(sourceDb), namespace, {
      env: FROZEN_ENV,
      confirmation: STOP_CONFIRMATION,
      rowsPerPart,
    });
    assert.equal(
      createHash("sha256").update(JSON.stringify(ledgerRows(sourceDb))).digest("hex"),
      digestBefore,
      "export must not modify the source SQLite database",
    );
  } finally {
    sourceDb.close();
  }
  const { manifest, parts } = exported;
  assert.equal(manifest.schema, 1, "control-ledger fixture must be schema 1");
  assert.equal(manifest.ns, namespace);
  assert.equal(manifest.physical, null);
  if (requireMultipleParts) assert.ok(parts.length >= 2, "split transfer must use multiple parts");
  for (const part of parts) {
    assert.ok(part.rows.length > 0 && part.rows.length <= rowsPerPart);
  }
  assert.equal(manifest.stopPoint.confirmation.quiescent, true);
  assert.equal(manifest.stopPoint.freeze.variable, "ACCOUNT_MAINTENANCE_FROZEN");
  assert.equal(manifest.stopPoint.freeze.value, "1");
  assert.equal(manifest.stopPoint.ledger.count, sourceRows.length);

  const destDb = openEmptyAccountDb(destAccountDbPath, { miniflare });
  try {
    assert.equal(ledgerRows(destDb).length, 0, "destination must start empty");
    assert.equal(tableCount(destDb, "audit_outbox"), 0);
    assert.equal(tableCount(destDb, "audit_inflight"), 0);
    importAccountParts(sqliteAccountStorage(destDb), namespace, manifest, parts, { env: FROZEN_ENV });
    const destRows = ledgerRows(destDb);
    assert.deepEqual(destRows, sourceRows, "imported ledger rows must match the source");
    const sink = destDb.prepare("SELECT namespace, cutoff FROM audit_sink WHERE id=1").get();
    assert.equal(sink?.namespace, namespace);
    assert.equal(Number(sink?.cutoff), 0);
    assert.equal(tableExists(destDb, "account_restores"), false);
    assert.equal(tableCount(destDb, "account_checkpoint_segments"), 0);
  } finally {
    destDb.close();
  }

  return {
    mode: "split-parts",
    parts: parts.length,
    rowsPerPart,
    rows: sourceRows.length,
    ledgerSha256: manifest.stopPoint.ledger.sha256,
    stopPoint: {
      accountSchema: manifest.stopPoint.accountSchema,
      audit: manifest.stopPoint.audit,
      queues: manifest.stopPoint.queues,
      gcReaders: manifest.stopPoint.gcReaders,
      freeze: manifest.stopPoint.freeze,
    },
  };
}

async function exportAndImportAccount({
  target,
  sourceAccountDbPath,
  destAccountDbPath,
  namespace,
}) {
  return splitTransferAccount({
    sourceAccountDbPath,
    destAccountDbPath,
    namespace,
    rowsPerPart: ROWS_PER_PART,
    miniflare: target === "wrangler",
  });
}

function restoreAuthStorage({
  target,
  sourceAuthDbPath,
  destAuthDbPath,
  destPersistDir,
  emptyEnvFile,
}) {
  copySqliteByVacuum(sourceAuthDbPath, destAuthDbPath);
  if (target === "native") {
    const db = new DatabaseSync(destAuthDbPath);
    try {
      applyClearAuthSql(db);
    } finally {
      db.close();
    }
  } else {
    wranglerCommand([
      "d1", "execute", "DB", "--local", "--env", "dev",
      "--env-file", emptyEnvFile,
      "--persist-to", destPersistDir,
      "--file", CLEAR_AUTH_SQL_PATH,
    ]);
  }
  const cleared = readAuthState(destAuthDbPath);
  return cleared;
}

async function verifyRestored(base, expected, context) {
  const {
    stage,
    oldSessions,
    oldCookies,
    accountDbPath,
    authDbPath,
    performPostWrite,
  } = context;
  for (const old of oldSessions) {
    const session = await jsonRequest(base, "/v1/session", {
      headers: { authorization: "Bearer " + old.token, origin: base },
    });
    assert.equal(session.status, 404, `${stage}: old SQL session ${old.label} must be rejected (${session.status})`);
    assert.equal(session.json?.code, "OBJECT_NOT_FOUND");
    const sql = await sqlAs(base, old.token, "SHOW DATABASES");
    assert.equal(sql.status, 404, `${stage}: old SQL token ${old.label} must be rejected for SQL`);
    assert.equal(sql.json?.code, "OBJECT_NOT_FOUND");
  }
  for (const old of oldCookies) {
    const session = await jsonRequest(base, "/api/auth/get-session", {
      headers: { cookie: old.cookie, origin: base, accept: "application/json" },
    });
    assert.ok(
      session.json === null || session.json === undefined || session.json.user === undefined,
      `${stage}: old Better Auth cookie ${old.label} must not resolve a user`,
    );
  }

  const adminCookie = await signIn(base, expected.adminEmail, expected.password);
  const admin = await openSqlSession(base, expected.adminEmail, adminCookie);
  assert.equal(admin.role, "ACCOUNTADMIN");
  const analystCookie = await signIn(base, expected.analystEmail, expected.password);
  const analyst = await openSqlSession(base, expected.analystEmail, analystCookie);
  assert.equal(analyst.role, "ANALYST");

  const snapshots = await captureAdminSnapshots(base, admin.token);
  assert.deepEqual(snapshots.grants, expected.snapshots.grants, `${stage}: grants must match`);
  assert.deepEqual(snapshots.databases, expected.snapshots.databases, `${stage}: databases must match`);
  assert.deepEqual(snapshots.schemas, expected.snapshots.schemas, `${stage}: schemas must match`);
  assert.deepEqual(snapshots.roles, expected.snapshots.roles, `${stage}: roles must match`);

  const analystView = await captureAnalystView(base, analyst.token);
  assert.deepEqual(analystView.allowed, expected.analystView.allowed, `${stage}: analyst USE statements`);
  assert.deepEqual(analystView.tables, expected.analystView.tables, `${stage}: analyst table view`);
  assert.deepEqual(analystView.denied, expected.analystView.denied, `${stage}: analyst denial must match`);

  for (const op of expected.ops) {
    const shownBefore = await showOperations(base, admin.token, op.operationId);
    assert.deepEqual(shownBefore.snapshot, op.snapshot, `${stage}: SHOW OPERATIONS ${op.operationId}`);
    const resend = await expectSqlOk(base, admin.token, op.sql, op.operationId);
    const resendResult = normalizeSqlResult(resend);
    assert.deepEqual(resendResult, op.result, `${stage}: resend result ${op.operationId}`);
    assert.equal(resend.json?.version, shownBefore.version, `${stage}: resend must not advance the ledger`);
    const shownAfter = await showOperations(base, admin.token, op.operationId);
    assert.deepEqual(shownAfter.snapshot, op.snapshot, `${stage}: operation after resend`);
    assert.equal(shownAfter.version, shownBefore.version, `${stage}: SHOW Operations version after resend`);
    const conflict = await sqlAs(base, admin.token, "CREATE ROLE conflict_role", op.operationId);
    assert.equal(conflict.status, 409, `${stage}: operation-id conflict status`);
    assert.equal(conflict.json?.code, "OPERATION_ID_CONFLICT");
  }

  const result = {
    admin: { token: admin.token, cookie: admin.cookie },
    analyst: { token: analyst.token, cookie: analyst.cookie },
    snapshots,
    analystView,
    ops: [...expected.ops],
    postOperation: null,
  };

  if (performPostWrite) {
    const operationId = uuidv7();
    const sql = "CREATE ROLE post_restore_role";
    const response = await expectSqlOk(base, admin.token, sql, operationId);
    const normalized = normalizeSqlResult(response);
    const shown = await showOperations(base, admin.token, operationId);
    assert.equal(normalized.operation, operationId);
    result.postOperation = { operationId, sql, result: normalized, snapshot: shown.snapshot };
    result.ops.push(result.postOperation);
    result.snapshots = await captureAdminSnapshots(base, admin.token);
    result.analystView = await captureAnalystView(base, analyst.token);
  }
  return result;
}

function frozenTableSnapshot(accountDbPath, authDbPath, queryResultsDbPath) {
  const account = readAccountState(accountDbPath);
  const auth = readAuthState(authDbPath);
  let pages = null;
  if (queryResultsDbPath && existsSync(queryResultsDbPath)) {
    const db = new DatabaseSync(queryResultsDbPath, { readOnly: true });
    try {
      pages = tableCount(db, "pages");
    } finally {
      db.close();
    }
  }
  return {
    ledger: account.ledger,
    auditSink: account.auditSink,
    auditOutbox: account.auditOutbox,
    auditInflight: account.auditInflight,
    accountRestoresTable: account.accountRestoresTable,
    accountRestores: account.accountRestores,
    checkpointRows: account.checkpointRows,
    auth,
    pages,
  };
}

async function frozenCheck({
  scenario,
  startEdge,
  stopEdge,
  role,
  restoreId,
  validToken,
  accountDbPath,
  authDbPath,
  queryResultsDbPath,
  auditStub,
  expectRestoreNotApplied = false,
}) {
  const before = frozenTableSnapshot(accountDbPath, authDbPath, queryResultsDbPath);
  const auditBefore = auditStub.snapshot();
  const handle = await startEdge(role, { frozen: true, restoreId });
  let requests;
  try {
    const health = await jsonRequest(handle.base, "/healthz");
    assert.equal(health.status, 200);
    const checks = [
      {
        name: "POST /v1/sessions",
        response: await jsonRequest(handle.base, "/v1/sessions", {
          method: "POST",
          headers: { origin: handle.base },
          body: { user: "ADMIN" },
        }),
      },
      {
        name: "POST /v1/sql",
        response: await jsonRequest(handle.base, "/v1/sql", {
          method: "POST",
          headers: { authorization: "Bearer " + validToken, origin: handle.base },
          body: { sql: "CREATE ROLE frozen_attempt" },
        }),
      },
      {
        name: "GET /v1/session",
        response: await jsonRequest(handle.base, "/v1/session", {
          headers: { authorization: "Bearer " + validToken, origin: handle.base },
        }),
      },
      {
        name: "POST /api/auth/sign-in/email",
        response: await jsonRequest(handle.base, "/api/auth/sign-in/email", {
          method: "POST",
          headers: { origin: handle.base, accept: "application/json" },
          body: { email: TEST_ADMIN_EMAIL, password: TEST_PASSWORD },
        }),
      },
      {
        name: "POST /v1/dev/users",
        response: await jsonRequest(handle.base, "/v1/dev/users", {
          method: "POST",
          headers: { authorization: "Bearer " + validToken, origin: handle.base },
          body: { name: "FROZEN_USER", no_secondary_roles: true },
        }),
      },
    ];
    requests = checks.map(({ name, response }) => {
      assert.equal(response.status, 503, `${name} must be 503 while frozen`);
      assert.match(response.headers.get("cache-control") ?? "", /no-store/);
      assert.deepEqual(response.json, FROZEN_ERROR, `${name} frozen error body`);
      return { request: name, status: response.status };
    });
  } finally {
    await stopEdge(handle);
  }
  const after = frozenTableSnapshot(accountDbPath, authDbPath, queryResultsDbPath);
  const auditAfter = auditStub.snapshot();
  assert.deepEqual(after, before, "frozen requests must not change account, audit, checkpoint or auth state");
  assert.equal(auditAfter.auditRequests, auditBefore.auditRequests, "frozen requests must not deliver new audit events");
  assert.equal(auditAfter.engineRequests, auditBefore.engineRequests, "frozen requests must not start engine work");
  if (expectRestoreNotApplied) {
    assert.equal(before.accountRestoresTable, false, `${role}: restore table must be absent before unfreeze`);
    assert.deepEqual(before.accountRestores, []);
    assert.equal(after.accountRestoresTable, false, `${role}: frozen restore ID must not create account_restores`);
    assert.deepEqual(after.accountRestores, [], `${role}: frozen restore ID must not be recorded`);
    assert.equal(after.ledger.count, before.ledger.count, `${role}: frozen restore ID must not append the invalidation`);
  }
  return {
    requests,
    restoreIdRecorded: after.accountRestores.includes(restoreId),
    execution: {
      ledgerRowsDelta: after.ledger.count - before.ledger.count,
      auditOutboxDelta: Number(after.auditOutbox ?? 0) - Number(before.auditOutbox ?? 0),
      auditInflightDelta: Number(after.auditInflight ?? 0) - Number(before.auditInflight ?? 0),
      accountRestoresDelta: after.accountRestores.length - before.accountRestores.length,
      sessionRowsDelta: Number(after.auth.counts.session ?? 0) - Number(before.auth.counts.session ?? 0),
      auditRequestsDelta: auditAfter.auditRequests - auditBefore.auditRequests,
      engineRequestsDelta: auditAfter.engineRequests - auditBefore.engineRequests,
    },
  };
}

async function assertRestoredLedger({ accountDbPath, sourceRows, restoreId, stage }) {
  const db = new DatabaseSync(accountDbPath, { readOnly: true });
  try {
    const rows = ledgerRows(db);
    assert.ok(rows.length >= sourceRows.length + 1, `${stage}: ledger must include the restore invalidation`);
    assert.deepEqual(rows.slice(0, sourceRows.length), sourceRows, `${stage}: preserved ledger prefix`);
    const invalidation = rows[sourceRows.length];
    assert.equal(invalidation.version, sourceRows.length + 1);
    assert.equal(invalidation.entry, JSON.stringify({ type: "invalidate_sessions" }));
    const restores = tableExists(db, "account_restores")
      ? db.prepare("SELECT id FROM account_restores ORDER BY id").all().map((row) => String(row.id))
      : [];
    assert.deepEqual(restores, [restoreId], `${stage}: restore ID must be recorded once`);
    return rows;
  } finally {
    db.close();
  }
}

async function runTarget(target) {
  const startedAt = Date.now();
  assert.ok(existsSync(NODE_SERVER), `missing existing ${NODE_SERVER}; do not rebuild in this test`);
  assert.ok(existsSync(CORE_WASM), `missing existing ${CORE_WASM}; do not rebuild in this test`);
  assert.ok(existsSync(WRANGLER_BIN), `missing existing wrangler at ${WRANGLER_BIN}`);
  assert.ok(existsSync(CLEAR_AUTH_SQL_PATH), "missing deploy/clear-auth.sql");

  const root = mkdtempSync(join(tmpdir(), `shirokuma-stage3b-dual-${target}-`));
  const emptyEnvFile = join(root, "empty.env");
  writeFileSync(emptyEnvFile, "");
  const auditStub = await startAuditEngineStub();
  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  const scenario = {
    target,
    root,
    emptyEnvFile,
    port,
    base,
    auditUrl: auditStub.url,
    secret: randomHex(32),
    setupToken: randomHex(24),
    dirs: target === "native"
      ? {
        source: { dataDir: join(root, "native-source") },
        dest1: { dataDir: join(root, "native-dest1") },
        dest2: { dataDir: join(root, "native-dest2") },
      }
      : {
        source: { persist: join(root, "wrangler-source") },
        dest1: { persist: join(root, "wrangler-dest1") },
        dest2: { persist: join(root, "wrangler-dest2") },
      },
  };
  const active = new Set();
  const startEdge = async (role, options = {}) => {
    const handle = target === "native"
      ? spawnNativeEdge(scenario, role, options)
      : spawnWranglerEdge(scenario, role, options);
    active.add(handle);
    try {
      await waitUp(handle);
      return handle;
    } catch (error) {
      await handle.stop();
      active.delete(handle);
      throw error;
    }
  };
  const stopEdge = async (handle) => {
    try {
      await handle.stop();
    } finally {
      active.delete(handle);
    }
  };
  try {
    if (target === "wrangler") {
      wranglerCommand([
        "d1", "migrations", "apply", "DB", "--local", "--env", "dev",
        "--env-file", emptyEnvFile,
        "--persist-to", scenario.dirs.source.persist,
      ]);
    }

    let sourceHandle = await startEdge("source");
    let source;
    try {
      const sourceAccountPath = target === "native"
        ? join(scenario.dirs.source.dataDir, "account.sqlite")
        : () => locateAccountDb(scenario.dirs.source.persist).path;
      source = await setupSource(base, scenario, sourceAccountPath);
    } finally {
      await stopEdge(sourceHandle);
    }

    const sourceAccountDbPath = target === "native"
      ? join(scenario.dirs.source.dataDir, "account.sqlite")
      : locateAccountDb(scenario.dirs.source.persist).path;
    const sourceAuthDbPath = target === "native"
      ? join(scenario.dirs.source.dataDir, "auth.sqlite")
      : locateD1Db(scenario.dirs.source.persist).path;
    const sourceAccountRel = target === "native" ? null : relative(scenario.dirs.source.persist, sourceAccountDbPath);
    const sourceAuthRel = target === "native" ? null : relative(scenario.dirs.source.persist, sourceAuthDbPath);

    const sourceDb = new DatabaseSync(sourceAccountDbPath, { readOnly: true });
    const sourceLedger = ledgerSummary(sourceDb);
    const sourceAccountState = readAccountState(sourceAccountDbPath);
    sourceDb.close();
    assert.equal(sourceAccountState.auditOutbox, 0);
    assert.equal(sourceAccountState.auditInflight, 0);
    assert.ok(sourceAccountState.auditSink?.namespace, "source audit namespace");
    assert.equal(sourceAccountState.auditSink.namespace, source.audit.namespace);
    assert.deepEqual(sourceAccountState.accountRestores, []);
    const sourceAuthState = readAuthState(sourceAuthDbPath);
    assert.equal(sourceAuthState.counts.user, 2);
    assert.equal(sourceAuthState.counts.account, 2);
    assert.ok(Number(sourceAuthState.counts.session) >= 2);
    const namespace = sourceAccountState.auditSink.namespace;

    const restoreId1 = randomHex(16);
    const dest1AccountDbPath = target === "native"
      ? join(scenario.dirs.dest1.dataDir, "account.sqlite")
      : join(scenario.dirs.dest1.persist, sourceAccountRel);
    const dest1AuthDbPath = target === "native"
      ? join(scenario.dirs.dest1.dataDir, "auth.sqlite")
      : join(scenario.dirs.dest1.persist, sourceAuthRel);
    const transfer1 = await exportAndImportAccount({
      target,
      sourceAccountDbPath,
      destAccountDbPath: dest1AccountDbPath,
      namespace,
    });
    const auth1BeforeClear = sourceAuthState;
    const auth1ClearState = restoreAuthStorage({
      target,
      sourceAuthDbPath,
      destAuthDbPath: dest1AuthDbPath,
      destPersistDir: scenario.dirs.dest1.persist,
      emptyEnvFile,
    });
    assertClearAuthApplied(auth1BeforeClear, auth1ClearState);
    assert.equal(auth1ClearState.counts.user, 2);
    assert.equal(auth1ClearState.counts.account, 2);

    // With the restore ID specified but the account frozen, startup must not
    // append the invalidation or create account_restores.
    const frozen1Before = await frozenCheck({
      scenario,
      startEdge,
      stopEdge,
      role: "dest1",
      restoreId: restoreId1,
      validToken: source.admin.token,
      accountDbPath: dest1AccountDbPath,
      authDbPath: dest1AuthDbPath,
      queryResultsDbPath: null,
      auditStub,
      expectRestoreNotApplied: true,
    });
    assert.equal(frozen1Before.restoreIdRecorded, false);

    let dest1Handle = await startEdge("dest1", { restoreId: restoreId1 });
    let dest1;
    try {
      dest1 = await verifyRestored(base, source, {
        stage: "first restore",
        oldSessions: [
          { label: "source admin", token: source.admin.token },
          { label: "source analyst", token: source.analyst.token },
        ],
        oldCookies: [
          { label: "source admin", cookie: source.admin.cookie },
          { label: "source analyst", cookie: source.analyst.cookie },
        ],
        accountDbPath: dest1AccountDbPath,
        authDbPath: dest1AuthDbPath,
        performPostWrite: true,
      });
      await waitAuditDrained(dest1AccountDbPath, "dest1");
    } finally {
      await stopEdge(dest1Handle);
    }
    await assertRestoredLedger({
      accountDbPath: dest1AccountDbPath,
      sourceRows: sourceLedger.rows,
      restoreId: restoreId1,
      stage: "first restore",
    });
    const dest1Final = readAccountState(dest1AccountDbPath);
    assert.deepEqual(dest1Final.accountRestores, [restoreId1]);

    // Restart with the same restore ID: the new session stays valid and no
    // second invalidation entry is appended by the real runtime restore step.
    const dest1RestartHandle = await startEdge("dest1", { restoreId: restoreId1 });
    try {
      const session = await jsonRequest(base, "/v1/session", {
        headers: { authorization: "Bearer " + dest1.admin.token },
      });
      assert.equal(session.status, 200, "new session must survive a same-restore-ID restart");
      assert.equal(session.json?.user, "ADMIN");
    } finally {
      await stopEdge(dest1RestartHandle);
    }
    const dest1AfterRestart = readAccountState(dest1AccountDbPath);
    assert.equal(dest1AfterRestart.ledger.count, dest1Final.ledger.count);
    assert.equal(dest1AfterRestart.ledger.sha256, dest1Final.ledger.sha256);
    assert.deepEqual(dest1AfterRestart.accountRestores, [restoreId1]);

    const frozen1 = await frozenCheck({
      scenario,
      startEdge,
      stopEdge,
      role: "dest1",
      restoreId: restoreId1,
      validToken: dest1.admin.token,
      accountDbPath: dest1AccountDbPath,
      authDbPath: dest1AuthDbPath,
      queryResultsDbPath: target === "native" ? join(scenario.dirs.dest1.dataDir, "query-results.sqlite") : null,
      auditStub,
    });
    assert.equal(frozen1.restoreIdRecorded, true);

    const dest1RowsForSecond = readAccountState(dest1AccountDbPath).ledgerRows;
    const auth1AfterVerification = readAuthState(dest1AuthDbPath);
    const restoreId2 = randomHex(16);
    const dest2AccountDbPath = target === "native"
      ? join(scenario.dirs.dest2.dataDir, "account.sqlite")
      : join(scenario.dirs.dest2.persist, sourceAccountRel);
    const dest2AuthDbPath = target === "native"
      ? join(scenario.dirs.dest2.dataDir, "auth.sqlite")
      : join(scenario.dirs.dest2.persist, sourceAuthRel);
    const transfer2 = await exportAndImportAccount({
      target,
      sourceAccountDbPath: dest1AccountDbPath,
      destAccountDbPath: dest2AccountDbPath,
      namespace,
    });
    const auth2ClearState = restoreAuthStorage({
      target,
      sourceAuthDbPath: dest1AuthDbPath,
      destAuthDbPath: dest2AuthDbPath,
      destPersistDir: scenario.dirs.dest2.persist,
      emptyEnvFile,
    });
    assertClearAuthApplied(auth1AfterVerification, auth2ClearState);
    assert.equal(auth2ClearState.counts.user, 2);
    assert.equal(auth2ClearState.counts.account, 2);

    const frozen2Before = await frozenCheck({
      scenario,
      startEdge,
      stopEdge,
      role: "dest2",
      restoreId: restoreId2,
      validToken: dest1.admin.token,
      accountDbPath: dest2AccountDbPath,
      authDbPath: dest2AuthDbPath,
      queryResultsDbPath: null,
      auditStub,
      expectRestoreNotApplied: true,
    });
    assert.equal(frozen2Before.restoreIdRecorded, false);

    const expectedSecond = {
      ...source,
      admin: { token: dest1.admin.token, cookie: dest1.admin.cookie },
      analyst: { token: dest1.analyst.token, cookie: dest1.analyst.cookie },
      ops: dest1.ops,
      snapshots: dest1.snapshots,
      analystView: dest1.analystView,
      conflict: source.conflict,
    };
    let dest2Handle = await startEdge("dest2", { restoreId: restoreId2 });
    let dest2;
    try {
      dest2 = await verifyRestored(base, expectedSecond, {
        stage: "second restore",
        oldSessions: [
          { label: "source admin", token: source.admin.token },
          { label: "source analyst", token: source.analyst.token },
          { label: "dest1 admin", token: dest1.admin.token },
          { label: "dest1 analyst", token: dest1.analyst.token },
        ],
        oldCookies: [
          { label: "source admin", cookie: source.admin.cookie },
          { label: "source analyst", cookie: source.analyst.cookie },
          { label: "dest1 admin", cookie: dest1.admin.cookie },
          { label: "dest1 analyst", cookie: dest1.analyst.cookie },
        ],
        accountDbPath: dest2AccountDbPath,
        authDbPath: dest2AuthDbPath,
        performPostWrite: false,
      });
      await waitAuditDrained(dest2AccountDbPath, "dest2");
    } finally {
      await stopEdge(dest2Handle);
    }
    await assertRestoredLedger({
      accountDbPath: dest2AccountDbPath,
      sourceRows: dest1RowsForSecond,
      restoreId: restoreId2,
      stage: "second restore",
    });
    const dest2Final = readAccountState(dest2AccountDbPath);
    assert.deepEqual(dest2Final.accountRestores, [restoreId2]);
    assert.equal(transfer2.rows, dest1RowsForSecond.length);

    const frozen2 = await frozenCheck({
      scenario,
      startEdge,
      stopEdge,
      role: "dest2",
      restoreId: restoreId2,
      validToken: dest2.admin.token,
      accountDbPath: dest2AccountDbPath,
      authDbPath: dest2AuthDbPath,
      queryResultsDbPath: target === "native" ? join(scenario.dirs.dest2.dataDir, "query-results.sqlite") : null,
      auditStub,
    });
    assert.equal(frozen2.restoreIdRecorded, true);

    const stubFinal = auditStub.snapshot();
    assert.equal(stubFinal.engineRequests, 0, "no statement may reach the loopback engine stub");
    assert.ok(stubFinal.auditRequests > 0, "audit delivery must use the loopback audit stub");

    return {
      target,
      status: "ok",
      runtime: target === "native" ? "node dist/node-server.mjs" : "wrangler dev --local",
      accountSchema: 1,
      auditNamespace: namespace,
      source: {
        ledger: sourceLedger.count,
        lastVersion: sourceLedger.lastVersion,
        auditCutoff: source.audit.cutoff,
        auth: sourceAuthState.counts,
      },
      transfers: [
        {
          from: "source",
          to: "dest1",
          restoreId: restoreId1,
          ...transfer1,
          invalidation: {
            version: sourceLedger.count + 1,
            appliedBy: target === "native"
              ? "native runtime ACCOUNT_RESTORE_ID"
              : "AccountDO ACCOUNT_RESTORE_ID",
            frozenNoChange: frozen1Before.restoreIdRecorded === false,
          },
          clearAuth: auth1ClearState.counts,
        },
        {
          from: "dest1",
          to: "dest2",
          restoreId: restoreId2,
          ...transfer2,
          invalidation: {
            version: dest1RowsForSecond.length + 1,
            appliedBy: target === "native"
              ? "native runtime ACCOUNT_RESTORE_ID"
              : "AccountDO ACCOUNT_RESTORE_ID",
            frozenNoChange: frozen2Before.restoreIdRecorded === false,
          },
          clearAuth: auth2ClearState.counts,
        },
      ],
      checks: {
        oldSqlSessionsRejected: true,
        oldAuthCookiesRejected: true,
        relogin: true,
        permissions: true,
        ledgerAndOperations: true,
        resendWithoutDoubleApply: true,
        restoreIdFrozenNoChange: true,
        restoreIdAppliedOnceOnUnfreeze: true,
        sameRestoreIdRestartKeepsSession: true,
        frozenHttp503: true,
        frozenExecutionZero: true,
        secondTransfer: true,
        postRestoreOperation: dest2.postOperation === null ? "replayed" : "created",
      },
      frozen: {
        beforeUnfreeze: { dest1: frozen1Before, dest2: frozen2Before },
        afterRestore: { dest1: frozen1, dest2: frozen2 },
      },
      auditStub: stubFinal,
      elapsedMs: Date.now() - startedAt,
    };
  } finally {
    for (const handle of [...active]) {
      try {
        await stopEdge(handle);
      } catch {
        // Best-effort cleanup.
      }
    }
    await auditStub.close();
    rmSync(root, { recursive: true, force: true });
  }
}

function parseArgs(argv) {
  let target = "all";
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--target") {
      target = argv[++i];
    } else if (arg.startsWith("--target=")) {
      target = arg.slice("--target=".length);
    } else {
      throw Error(`unknown argument: ${arg}`);
    }
  }
  if (!["native", "wrangler", "all"].includes(target)) {
    throw Error("usage: node scripts/stage3b-dual.mjs [--target native|wrangler|all]");
  }
  return { target };
}

export async function runDualTransferCheck(options = {}) {
  const target = options.target ?? "all";
  if (!["native", "wrangler", "all"].includes(target)) throw Error("invalid target");
  const targets = target === "all" ? ["native", "wrangler"] : [target];
  const results = [];
  for (const name of targets) {
    console.error(`[stage3b-dual] starting ${name}`);
    results.push(await runTarget(name));
    console.error(`[stage3b-dual] ${name} ok`);
  }
  return {
    ok: true,
    mode: "local-only",
    targets: results,
  };
}

if (process.argv[1] && resolve(process.argv[1]) === MODULE_PATH) {
  try {
    const { target } = parseArgs(process.argv.slice(2));
    const report = await runDualTransferCheck({ target });
    console.log(JSON.stringify(report, null, 2));
  } catch (error) {
    console.error(error instanceof Error ? error.stack ?? error.message : String(error));
    process.exitCode = 1;
  }
}
