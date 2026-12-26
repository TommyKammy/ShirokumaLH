#!/usr/bin/env node
// Regression tests for the 3C-02 / 3C-04 CLI PAT, CI error, and parallel execution
// contracts. The fixture is a loopback-only fake SQL API that mirrors the API
// authentication contract: PAT management accepts only an interactive SQL session,
// rejects lhc./lhp. tokens, and SQL accepts PAT and interactive sessions. Every CLI
// invocation is a separate built process, so login, state, and concurrency behavior
// are real. No test writes a CLI state database directly.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  chmodSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync,
} from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  DEFAULT_CLI, normalizeRows, pythonFromEnv, scrub, spawnCli,
} from "./stage3c-cli.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const CLI = DEFAULT_CLI;
const INTERACTIVE = "interactive-sql-session-token";
const CLI_LOGIN = "lhc.test-login-token";
const UUID_LIKE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

before(() => {
  const built = spawnSync("pnpm", ["--filter", "@shirokumalh/cli", "build"], {
    cwd: ROOT, stdio: "inherit", env: { ...process.env, NODE_NO_WARNINGS: "1" },
  });
  assert.equal(built.status, 0, "CLI build failed");
});
after(() => {});

function json(res, status, body, headers = {}) {
  const data = JSON.stringify(body);
  res.writeHead(status, { "content-type": "application/json", ...headers });
  res.end(data);
}

function empty(res, status) {
  res.writeHead(status);
  res.end();
}

async function startFixture(options = {}) {
  const state = {
    interactiveToken: INTERACTIVE,
    cliLoginToken: CLI_LOGIN,
    pats: new Map(),
    requests: [],
    postPats: 0,
    activeSql: 0,
    maxActiveSql: 0,
    sqlDelayMs: options.sqlDelayMs ?? 0,
    queryCounter: 0,
    tokenPolls: 0,
  };
  function newQueryId() {
    state.queryCounter++;
    return "00000000-0000-4000-8000-" + String(state.queryCounter).padStart(12, "0");
  }
  function createPat(role, expiresAt) {
    const id = "pat-" + (state.pats.size + 1);
    const record = {
      token: "lhp.pat-token-" + randomBytes(8).toString("hex"),
      id,
      role,
      expires_at: expiresAt,
      purpose: "read",
    };
    state.pats.set(id, { ...record, revoked: false });
    return record;
  }
  function authenticate(token) {
    if (token === state.interactiveToken) return "interactive";
    if (token === state.cliLoginToken) return "cli";
    for (const pat of state.pats.values()) {
      if (pat.token === token && !pat.revoked) return "pat";
    }
    return undefined;
  }
  const server = createServer(async (req, res) => {
    try {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const raw = Buffer.concat(chunks).toString("utf8");
      let body;
      if (raw !== "") {
        if ((req.headers["content-type"] ?? "").includes("x-www-form-urlencoded")) {
          body = Object.fromEntries(new URLSearchParams(raw));
        } else {
          try { body = JSON.parse(raw); } catch { body = undefined; }
        }
      }
      const url = new URL(req.url ?? "/", "http://127.0.0.1");
      const authHeader = req.headers.authorization;
      const token = typeof authHeader === "string" && authHeader.startsWith("Bearer ")
        ? authHeader.slice(7) : undefined;
      const record = {
        method: req.method,
        path: url.pathname,
        token,
        auth: authenticate(token),
        client: req.headers["x-shirokuma-client"],
        body,
      };
      state.requests.push(record);

      if (req.method === "POST" && url.pathname === "/v1/pats") {
        if (token === undefined) return json(res, 401, { error: "invalid_token" });
        if (record.auth !== "interactive")
          return json(res, 403, { error: "interactive SQL session required", message: "bearer " + token });
        if (
          typeof body?.role !== "string" || body.role.length === 0 ||
          !Number.isSafeInteger(body?.expires_at) || body.expires_at <= 0 ||
          body?.purpose !== "read" ||
          Object.keys(body).sort().join(",") !== "expires_at,purpose,role"
        ) return json(res, 400, { code: "INVALID_PARAMETER_VALUE" });
        const issued = createPat(body.role, body.expires_at);
        state.postPats++;
        return json(res, 201, issued);
      }
      if (req.method === "DELETE" && url.pathname.startsWith("/v1/pats/")) {
        if (token === undefined) return json(res, 401, { error: "invalid_token" });
        if (record.auth !== "interactive")
          return json(res, 403, { error: "interactive SQL session required", message: "bearer " + token });
        const id = decodeURIComponent(url.pathname.slice("/v1/pats/".length));
        const pat = state.pats.get(id);
        if (!pat) return json(res, 404, { code: "OBJECT_NOT_FOUND" });
        pat.revoked = true;
        return empty(res, 204);
      }
      if (req.method === "POST" && url.pathname === "/v1/cli/device") {
        if (body?.client_id !== "shirokumalh-cli" || body?.scope !== "sql:read")
          return json(res, 400, { error: "invalid_request" });
        return json(res, 200, {
          device_code: "device-test-code",
          user_code: "ABCD-2345",
          verification_uri: "http://" + req.headers.host + "/?device=1",
          expires_in: 60,
          interval: 1,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/cli/token") {
        if (
          body?.client_id !== "shirokumalh-cli" ||
          body?.grant_type !== "urn:ietf:params:oauth:grant-type:device_code" ||
          body?.device_code !== "device-test-code"
        ) return json(res, 400, { error: "invalid_grant" });
        state.tokenPolls++;
        return json(res, 200, {
          access_token: state.cliLoginToken,
          scope: "sql:read",
          token_type: "Bearer",
          expires_in: 3600,
        });
      }
      if (req.method === "POST" && url.pathname === "/v1/cli/logout") {
        if (token !== state.cliLoginToken) return json(res, 401, { error: "invalid_token" });
        return empty(res, 204);
      }
      if (req.method === "POST" && url.pathname === "/v1/sql/classify") {
        if (!record.auth) return json(res, 401, { error: "invalid_token" });
        if (typeof body?.sql !== "string") return json(res, 400, { code: "INVALID_PARAMETER_VALUE" });
        const write = /^\s*(?:CREATE|INSERT|UPDATE|DELETE|DROP|ALTER)\b/i.test(body.sql);
        return json(res, 200, { operation_id_required: write });
      }
      if (req.method === "POST" && url.pathname === "/v1/sql") {
        if (!record.auth) return json(res, 401, { error: "invalid_token" });
        state.activeSql++;
        state.maxActiveSql = Math.max(state.maxActiveSql, state.activeSql);
        try {
          if (state.sqlDelayMs > 0) {
            await new Promise((resolvePromise) => setTimeout(resolvePromise, state.sqlDelayMs));
          }
          if (typeof body?.sql !== "string") {
            return json(res, 400, { code: "INVALID_PARAMETER_VALUE", message: "sql" }, {
              "x-shirokuma-query-id": newQueryId(),
            });
          }
          const queryId = newQueryId();
          if (/^\s*SELECT\s+FROM\b/i.test(body.sql)) {
            return json(res, 400, {
              code: "SYNTAX_ERROR",
              message: "private server detail: " + body.sql + " " + (token ?? ""),
            }, { "x-shirokuma-query-id": queryId });
          }
          if (/^\s*SELECT\s+COUNT\(\*\)\s+AS\s+N\s+FROM\s+[A-Z][A-Z0-9_]*\.[A-Z][A-Z0-9_]*\.[A-Z][A-Z0-9_]*\s*$/i.test(body.sql)) {
            return json(res, 200, {
              columns: [{ name: "N", type: "bigint" }],
              rows: [[3]],
            }, { "x-shirokuma-query-id": queryId });
          }
          const match = /^\s*SELECT\s+(-?\d+)\b/i.exec(body.sql);
          if (match) {
            return json(res, 200, {
              columns: [{ name: "N", type: "text" }],
              rows: [[Number(match[1])]],
            }, { "x-shirokuma-query-id": queryId });
          }
          if (/^\s*USE\s+WAREHOUSE\s+[A-Z][A-Z0-9_]*\s*$/i.test(body.sql)) {
            return json(res, 200, {
              columns: [{ name: "status", type: "text" }],
              rows: [["OK"]],
            }, { "x-shirokuma-query-id": queryId });
          }
          return json(res, 400, { code: "SYNTAX_ERROR", message: "private" }, {
            "x-shirokuma-query-id": queryId,
          });
        } finally {
          state.activeSql--;
        }
      }
      if (req.method === "GET" && url.pathname === "/v1/session") {
        if (record.auth !== "interactive") return json(res, 401, { code: "SESSION_EXPIRED" });
        return json(res, 200, { role: "ACCOUNTADMIN", warehouse: "TEST_WH" });
      }
      return json(res, 404, { code: "OBJECT_NOT_FOUND" });
    } catch {
      return json(res, 500, { code: "INTERNAL_ERROR" });
    }
  });
  await new Promise((resolvePromise) => server.listen(0, "127.0.0.1", resolvePromise));
  const address = server.address();
  assert.ok(address && typeof address === "object");
  const origin = "http://127.0.0.1:" + address.port;
  return {
    origin,
    state,
    createPat,
    async close() {
      await new Promise((resolvePromise) => server.close(resolvePromise));
    },
  };
}

function tempWork() {
  const work = mkdtempSync(join(tmpdir(), "lh3c-cli-test-"));
  chmodSync(work, 0o700);
  return work;
}

async function runCli(fixture, args, env = {}, options = {}) {
  const base = { SHIROKUMALH_URL: fixture.origin, ...env };
  return spawnCli(CLI, args, { ...options, env: base });
}

test("PAT 発行・失効は SHIROKUMA_SQL_SESSION_TOKEN の対話 SQL セッションでのみ動作し、login 不可を説明する", async () => {
  const fixture = await startFixture();
  const work = tempWork();
  try {
    const noState = join(work, "no-state");
    const out = join(work, "issued.json");
    const expiry = 1893456000000;
    const managementEnv = {
      SHIROKUMALH_HOME: noState,
      SHIROKUMA_SQL_SESSION_TOKEN: INTERACTIVE,
      SHIROKUMA_PAT: "must-not-be-used",
    };
    const issued = await runCli(fixture, [
      "pat", "issue", "--role", "ANALYST", "--expires-at", String(expiry), "--out", out,
    ], managementEnv);
    assert.equal(issued.status, 0, issued.stderr);
    assert.equal(existsSync(noState), false, "management command must not create CLI state");
    assert.equal(statSync(out).mode & 0o777, 0o600);
    const record = JSON.parse(readFileSync(out, "utf8"));
    assert.equal(record.role, "ANALYST");
    assert.equal(record.expires_at, expiry);
    assert.equal(record.purpose, "read");
    assert.equal(typeof record.id, "string");
    assert.equal(typeof record.token, "string");
    assert.match(issued.stderr, /PAT を発行しました。id: /);
    for (const secret of [record.token, INTERACTIVE, "must-not-be-used"]) {
      assert.ok(!issued.stdout.includes(secret) && !issued.stderr.includes(secret));
    }
    const fileText = readFileSync(out, "utf8");
    assert.ok(!fileText.includes(INTERACTIVE));
    const post = fixture.state.requests.find((r) => r.method === "POST" && r.path === "/v1/pats");
    assert.ok(post);
    assert.equal(post.token, INTERACTIVE);
    assert.equal(post.auth, "interactive");
    assert.equal(post.client, "CLI");
    assert.deepEqual(post.body, { role: "ANALYST", expires_at: expiry, purpose: "read" });
    assert.equal(fixture.state.postPats, 1);

    const before = readFileSync(out, "utf8");
    const again = await runCli(fixture, [
      "pat", "issue", "--role", "OTHER", "--expires-at", String(expiry), "--out", out,
    ], managementEnv);
    assert.equal(again.status, 1);
    assert.match(again.stderr, /既にあります/);
    assert.equal(fixture.state.postPats, 1);
    assert.equal(readFileSync(out, "utf8"), before);

    // No explicit interactive SQL session token, even with CLI state untouched.
    const noTokenOut = join(work, "no-token.json");
    const noToken = await runCli(fixture, [
      "pat", "issue", "--role", "ANALYST", "--expires-at", String(expiry), "--out", noTokenOut,
    ], { SHIROKUMALH_HOME: noState });
    assert.equal(noToken.status, 1);
    assert.match(noToken.stderr, /SHIROKUMA_SQL_SESSION_TOKEN/);
    assert.match(noToken.stderr, /\/v1\/sessions/);
    assert.match(noToken.stderr, /login/);
    assert.equal(fixture.state.postPats, 1);
    assert.equal(existsSync(noTokenOut), false);
    assert.equal(existsSync(noState), false);

    // A normal CLI device-login token is lhc. and must not be accepted for management.
    const loginOut = join(work, "login.json");
    const loginToken = await runCli(fixture, [
      "pat", "issue", "--role", "ANALYST", "--expires-at", String(expiry), "--out", loginOut,
    ], { SHIROKUMALH_HOME: noState, SHIROKUMA_SQL_SESSION_TOKEN: CLI_LOGIN });
    assert.equal(loginToken.status, 1);
    assert.match(loginToken.stderr, /login/);
    assert.match(loginToken.stderr, /SHIROKUMA_SQL_SESSION_TOKEN/);
    assert.equal(fixture.state.postPats, 1);
    assert.equal(existsSync(loginOut), false);
    assert.equal(existsSync(noState), false);

    // The API rejects a non-interactive session token with 403; no token is leaked.
    const wrongOut = join(work, "wrong.json");
    const wrong = await runCli(fixture, [
      "pat", "issue", "--role", "ANALYST", "--expires-at", String(expiry), "--out", wrongOut,
    ], { SHIROKUMALH_HOME: noState, SHIROKUMA_SQL_SESSION_TOKEN: "not-an-interactive-session" });
    assert.equal(wrong.status, 1);
    assert.match(wrong.stderr, /INTERACTIVE_SQL_SESSION_REQUIRED \(HTTP 403\)/);
    assert.ok(!wrong.stderr.includes("not-an-interactive-session"));
    assert.equal(existsSync(wrongOut), false);
    assert.equal(fixture.state.postPats, 1);

    const revoked = await runCli(fixture, ["pat", "revoke", record.id], managementEnv);
    assert.equal(revoked.status, 0, revoked.stderr);
    assert.match(revoked.stderr, /PAT を失効しました。id: /);
    assert.equal(existsSync(noState), false);
    const del = fixture.state.requests.find((r) => r.method === "DELETE");
    assert.ok(del);
    assert.equal(del.path, "/v1/pats/" + record.id);
    assert.equal(del.token, INTERACTIVE);
    assert.equal(del.auth, "interactive");
    assert.equal(del.client, "CLI");
    assert.equal(fixture.state.pats.get(record.id).revoked, true);
    for (const secret of [record.token, INTERACTIVE]) {
      assert.ok(!revoked.stdout.includes(secret) && !revoked.stderr.includes(secret));
    }

    const revokeNoToken = await runCli(fixture, ["pat", "revoke", record.id], {
      SHIROKUMALH_HOME: noState,
    });
    assert.equal(revokeNoToken.status, 1);
    assert.match(revokeNoToken.stderr, /SHIROKUMA_SQL_SESSION_TOKEN/);
    const revokeLogin = await runCli(fixture, ["pat", "revoke", record.id], {
      SHIROKUMALH_HOME: noState, SHIROKUMA_SQL_SESSION_TOKEN: CLI_LOGIN,
    });
    assert.equal(revokeLogin.status, 1);
    assert.match(revokeLogin.stderr, /login/);
    assert.equal(fixture.state.requests.filter((r) => r.method === "DELETE").length, 1);
  } finally {
    await fixture.close();
    rmSync(work, { recursive: true, force: true });
  }
});

test("CI 非対話実行は SHIROKUMA_PAT を直接使い、状態を作らず、エラーと書き込み拒否を保つ", async () => {
  const fixture = await startFixture();
  const work = tempWork();
  try {
    const pat = fixture.createPat("ANALYST", Date.now() + 300_000);
    const home = join(work, "ci-home");
    const env = { SHIROKUMA_PAT: pat.token, SHIROKUMALH_HOME: home };

    const direct = await runCli(fixture, ["--format", "json", "-e", "SELECT 42"], env);
    assert.equal(direct.status, 0, scrub(direct.stderr, pat.token));
    assert.deepEqual(normalizeRows(JSON.parse(direct.stdout).rows), [["42"]]);
    assert.match(JSON.parse(direct.stdout).query_id, UUID_LIKE);
    assert.equal(existsSync(home), false, "PAT execution must not create SQLite state");
    const readReqs = fixture.state.requests.filter((r) => r.path === "/v1/sql" || r.path === "/v1/sql/classify");
    assert.ok(readReqs.length >= 2);
    for (const request of readReqs) {
      assert.equal(request.token, pat.token);
      assert.equal(request.auth, "pat");
      assert.equal(request.client, "CLI");
    }
    assert.equal(fixture.state.requests.filter((r) => r.path === "/v1/pats" || r.path === "/v1/session").length, 0);

    const piped = await runCli(fixture, ["--format", "json"], env, { input: "SELECT 7;\n" });
    assert.equal(piped.status, 0, scrub(piped.stderr, pat.token));
    assert.deepEqual(normalizeRows(JSON.parse(piped.stdout).rows), [["7"]]);
    assert.ok(!piped.stderr.includes("shirokumalh>"));

    const sqlFile = join(work, "query.sql");
    writeFileSync(sqlFile, "SELECT 11;\n", { mode: 0o600 });
    const fromFile = await runCli(fixture, ["--format", "json", "-f", sqlFile], env);
    assert.equal(fromFile.status, 0, scrub(fromFile.stderr, pat.token));
    assert.deepEqual(normalizeRows(JSON.parse(fromFile.stdout).rows), [["11"]]);

    const sqlRequestsBefore = fixture.state.requests.filter((r) => r.path === "/v1/sql").length;
    const failed = await runCli(fixture, ["--format", "json", "-e", "SELECT FROM secret-input"], env);
    assert.equal(failed.status, 1);
    assert.equal(failed.stdout, "");
    assert.match(failed.stderr, /^SYNTAX_ERROR \(HTTP 400\) query_id: [0-9a-f-]{36}\n$/);
    assert.ok(!failed.stderr.includes(pat.token));
    assert.ok(!failed.stderr.includes("secret-input"));
    assert.ok(!failed.stderr.includes("private server detail"));
    assert.equal(fixture.state.requests.filter((r) => r.path === "/v1/sql").length, sqlRequestsBefore + 1);

    const sessionCalls = fixture.state.requests.filter((r) => r.path === "/v1/session").length;
    const write = await runCli(fixture, ["-e", "CREATE ROLE DENIED"], env);
    assert.equal(write.status, 1);
    assert.equal(write.stdout, "");
    assert.match(write.stderr, /読み取り専用/);
    assert.ok(!write.stderr.includes(pat.token));
    assert.equal(fixture.state.requests.filter((r) => r.path === "/v1/session").length, sessionCalls);

    const requestCount = fixture.state.requests.length;
    const invalid = await runCli(fixture, ["-e", "SELECT 1"], { SHIROKUMA_PAT: "bad pat", SHIROKUMALH_HOME: home });
    assert.equal(invalid.status, 1);
    assert.match(invalid.stderr, /SHIROKUMA_PAT/);
    assert.equal(fixture.state.requests.length, requestCount);
    assert.equal(existsSync(home), false);

    fixture.state.pats.get(pat.id).revoked = true;
    const afterRevoke = await runCli(fixture, ["--format", "json", "-e", "SELECT 1"], env);
    assert.equal(afterRevoke.status, 1);
    assert.equal(afterRevoke.stdout, "");
    assert.match(afterRevoke.stderr, /SESSION_EXPIRED SHIROKUMA_PAT/);
    assert.ok(!afterRevoke.stderr.includes(pat.token));
    assert.equal(fixture.state.requests.at(-1).path, "/v1/sql/classify");
    assert.equal(existsSync(home), false);
  } finally {
    await fixture.close();
    rmSync(work, { recursive: true, force: true });
  }
});

test("並行する PAT の CLI プロセスは保存先の排他ロックなしで完了し、失敗を混在させても他へ漏らさない", async () => {
  const fixture = await startFixture({ sqlDelayMs: 300 });
  const work = tempWork();
  try {
    const pat = fixture.createPat("ANALYST", Date.now() + 300_000);
    const home = join(work, "parallel-home");
    const env = { SHIROKUMA_PAT: pat.token, SHIROKUMALH_HOME: home };
    const runs = await Promise.all(Array.from({ length: 10 }, (_, i) => {
      const args = i < 8
        ? ["--format", "json", "-e", "SELECT " + (1000 + i)]
        : ["-e", "SELECT FROM"];
      return runCli(fixture, args, env);
    }));
    const queryIds = new Set();
    for (let i = 0; i < runs.length; i++) {
      const result = runs[i];
      assert.ok(!result.stdout.includes(pat.token) && !result.stderr.includes(pat.token));
      if (i < 8) {
        assert.equal(result.status, 0, scrub(result.stderr, pat.token));
        const body = JSON.parse(result.stdout);
        assert.deepEqual(normalizeRows(body.rows), [[String(1000 + i)]]);
        assert.match(body.query_id, UUID_LIKE);
        assert.equal(queryIds.has(body.query_id), false);
        queryIds.add(body.query_id);
      } else {
        assert.equal(result.status, 1);
        assert.equal(result.stdout, "");
        assert.match(result.stderr, /SYNTAX_ERROR \(HTTP 400\) query_id: [0-9a-f-]{36}/);
        assert.ok(!result.stderr.includes(pat.token));
      }
    }
    assert.equal(queryIds.size, 8);
    assert.ok(fixture.state.maxActiveSql >= 2, "expected overlapping SQL requests, got " + fixture.state.maxActiveSql);
    assert.equal(existsSync(home), false, "parallel PAT processes must not create state or a lock file");
    const sqlReqs = fixture.state.requests.filter((r) => r.path === "/v1/sql");
    assert.equal(sqlReqs.length, 10);
    for (const request of sqlReqs) {
      assert.equal(request.token, pat.token);
      assert.equal(request.auth, "pat");
    }
  } finally {
    await fixture.close();
    rmSync(work, { recursive: true, force: true });
  }
});

test("既存の login/logout と SQL 経路は保存先を使い、通常 login では PAT を管理できない", async () => {
  const fixture = await startFixture();
  const work = tempWork();
  try {
    const home = join(work, "home");
    const env = { SHIROKUMALH_HOME: home };
    const login = await runCli(fixture, ["login", "--scope", "sql:read"], env, { timeout: 15_000 });
    assert.equal(login.status, 0, login.stderr);
    assert.match(login.stderr, /verification_uri: /);
    assert.match(login.stderr, /user_code: ABCD-2345/);
    assert.ok(!login.stdout.includes(CLI_LOGIN) && !login.stderr.includes(CLI_LOGIN));
    assert.equal(fixture.state.tokenPolls, 1);
    const files = readdirSync(home);
    assert.equal(files.length, 1);
    assert.equal(statSync(join(home, files[0])).mode & 0o777, 0o600);

    const result = await runCli(fixture, ["--format", "json", "-e", "SELECT 5"], env);
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(normalizeRows(JSON.parse(result.stdout).rows), [["5"]]);
    const sql = fixture.state.requests.find((r) => r.path === "/v1/sql");
    assert.ok(sql);
    assert.equal(sql.token, CLI_LOGIN);
    assert.equal(sql.auth, "cli");

    const denied = await runCli(fixture, [
      "pat", "issue", "--role", "ANALYST", "--expires-at", "1893456000000", "--out", join(work, "pat.json"),
    ], env);
    assert.equal(denied.status, 1);
    assert.match(denied.stderr, /SHIROKUMA_SQL_SESSION_TOKEN/);
    assert.match(denied.stderr, /login/);
    assert.match(denied.stderr, /\/v1\/sessions/);
    assert.equal(fixture.state.postPats, 0);
    assert.equal(existsSync(join(work, "pat.json")), false);

    const logout = await runCli(fixture, ["logout"], env);
    assert.equal(logout.status, 0, logout.stderr);
    const sqlCount = fixture.state.requests.filter((r) => r.path === "/v1/sql").length;
    const after = await runCli(fixture, ["-e", "SELECT 5"], env);
    assert.equal(after.status, 1);
    assert.match(after.stderr, /login/);
    assert.equal(fixture.state.requests.filter((r) => r.path === "/v1/sql").length, sqlCount);
  } finally {
    await fixture.close();
    rmSync(work, { recursive: true, force: true });
  }
});

test("stage3c-live フックは実 CLI と Python クライアントを同じ擬似 PAT API で照合する", async () => {
  const python = pythonFromEnv();
  const fixture = await startFixture();
  try {
    const patA = fixture.createPat("ROLE_A", Date.now() + 300_000);
    const patB = fixture.createPat("ROLE_B", Date.now() + 300_000);
    const hook = join(ROOT, "scripts/stage3c-cli-hook.mjs");
    const base = { ...process.env };
    delete base.SHIROKUMA_PAT;
    delete base.SHIROKUMA_SQL_SESSION_TOKEN;
    const result = await new Promise((resolvePromise, reject) => {
      const child = spawn(process.execPath, [hook], {
        cwd: ROOT,
        env: {
          ...base,
          LH_URL: fixture.origin,
          LH_TARGET: "native",
          LH_PAT: patA.token,
          LH_PAT2: patB.token,
          LH_ADMIN_TOKEN: INTERACTIVE,
          LH_TABLE: "TEST_DB.S.SHARED",
          SHIROKUMA_TEST_PYTHON: python,
        },
        stdio: ["ignore", "pipe", "pipe"],
      });
      let stdout = "";
      let stderr = "";
      child.stdout.setEncoding("utf8").on("data", (chunk) => { stdout += chunk; });
      child.stderr.setEncoding("utf8").on("data", (chunk) => { stderr += chunk; });
      child.on("error", reject);
      child.on("close", (status, signal) => resolvePromise({ status, signal, stdout, stderr }));
    });
    let detail = result.stderr;
    for (const secret of [patA.token, patB.token, INTERACTIVE]) detail = detail.split(secret).join("[REDACTED]");
    assert.equal(result.status, 0, detail);
    assert.match(result.stdout, /OK: native CLI PAT issue\/use\/revoke/);
    for (const secret of [patA.token, patB.token, INTERACTIVE]) {
      assert.ok(!result.stdout.includes(secret) && !result.stderr.includes(secret));
    }
    const created = fixture.state.requests.find((r) => r.method === "POST" && r.path === "/v1/pats");
    assert.ok(created);
    assert.equal(created.token, INTERACTIVE);
    assert.equal(created.auth, "interactive");
    assert.equal(created.body.role, "ACCOUNTADMIN");
    const deletes = fixture.state.requests.filter((r) => r.method === "DELETE" && r.path.startsWith("/v1/pats/"));
    assert.ok(deletes.length >= 1);
    assert.equal(deletes[0].token, INTERACTIVE);
  } finally {
    await fixture.close();
  }
});
