#!/usr/bin/env node
// 3C-02 / 3C-04 local CLI + Python PAT verification against a local dev edge.
//
// Secrets are passed only through environment variables or a newly created 0600
// file. Management commands receive the interactive SQL session token directly
// via SHIROKUMA_SQL_SESSION_TOKEN; this harness never writes a CLI state file and
// never prints a PAT or a session token. It uses loopback HTTP only.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
export const DEFAULT_CLI = join(ROOT, "apps/cli/dist/cli.mjs");

export function pythonFromEnv(env = process.env) {
  return env.SHIROKUMA_TEST_PYTHON ?? env.PYTHON ?? "python3";
}

function withTimeout(promise, ms, label) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(label + " timed out")), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

export function scrub(text, secret) {
  if (typeof secret !== "string" || secret.length === 0) return text;
  return text.split(secret).join("[REDACTED]");
}

export async function spawnCli(cli, args, options = {}) {
  const { env = {}, input, timeout = 60_000 } = options;
  const base = { ...process.env };
  delete base.SHIROKUMA_PAT;
  delete base.SHIROKUMA_SQL_SESSION_TOKEN;
  delete base.SHIROKUMALH_URL;
  delete base.SHIROKUMALH_HOME;
  delete base.LH_PAT;
  delete base.LH_PAT2;
  delete base.LH_ADMIN_TOKEN;
  const child = spawn(process.execPath, [cli, ...args], {
    cwd: ROOT,
    env: { ...base, NODE_NO_WARNINGS: "1", ...env },
    stdio: ["pipe", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (chunk) => { stdout += chunk; });
  child.stderr.setEncoding("utf8").on("data", (chunk) => { stderr += chunk; });
  child.stdin.end(input ?? "");
  const done = new Promise((resolvePromise, reject) => {
    child.on("error", reject);
    child.on("close", (status, signal) => resolvePromise({ status, signal, stdout, stderr }));
  });
  try {
    return await withTimeout(done, timeout, "CLI process");
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
  }
}

export async function spawnPython(python, args, env, options = {}) {
  const { timeout = 60_000 } = options;
  const base = { ...process.env };
  delete base.SHIROKUMA_PAT;
  delete base.SHIROKUMA_SQL_SESSION_TOKEN;
  delete base.LH_PAT;
  delete base.LH_PAT2;
  delete base.LH_ADMIN_TOKEN;
  delete base.LH_PAT_VALUE;
  const child = spawn(python, args, {
    cwd: ROOT,
    env: { ...base, ...env },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let stdout = "";
  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (chunk) => { stdout += chunk; });
  child.stderr.setEncoding("utf8").on("data", (chunk) => { stderr += chunk; });
  const done = new Promise((resolvePromise, reject) => {
    child.on("error", reject);
    child.on("close", (status, signal) => resolvePromise({ status, signal, stdout, stderr }));
  });
  try {
    return await withTimeout(done, timeout, "Python process");
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
  }
}

export function normalizeRows(rows) {
  return rows.map((row) => row.map((value) => value == null ? null : String(value)));
}

function uuid7() {
  const ms = Date.now().toString(16).padStart(12, "0");
  const uuid = randomUUID();
  return ms.slice(0, 8) + "-" + ms.slice(8) + "-7" + uuid.slice(15);
}

async function discard(response) {
  try { await response.body?.cancel(); } catch {}
}

async function sqlDirect(origin, token, sql) {
  const headers = {
    authorization: "Bearer " + token,
    "x-shirokuma-client": "CLI",
    "content-type": "application/json",
  };
  const classified = await fetch(origin + "/v1/sql/classify", {
    method: "POST", headers, body: JSON.stringify({ sql }), redirect: "error",
  });
  if (!classified.ok) {
    await discard(classified);
    throw new Error("setup classify failed (HTTP " + classified.status + ")");
  }
  const body = await classified.json();
  if (typeof body?.operation_id_required !== "boolean")
    throw new Error("setup classify response is invalid");
  const operationId = body.operation_id_required ? uuid7() : undefined;
  const executed = await fetch(origin + "/v1/sql", {
    method: "POST",
    headers,
    body: JSON.stringify({ sql, ...(operationId === undefined ? {} : { operation_id: operationId }) }),
    redirect: "error",
  });
  if (!executed.ok) {
    await discard(executed);
    throw new Error("setup SQL failed (HTTP " + executed.status + ")");
  }
  const returned = executed.headers.get("x-shirokuma-operation-id");
  await discard(executed);
  if (operationId !== undefined && returned !== operationId)
    throw new Error("setup operation ID mismatch");
}

async function devSession(origin, user) {
  const res = await fetch(origin + "/v1/sessions", {
    method: "POST",
    headers: { "content-type": "application/json", "x-shirokuma-client": "CLI" },
    body: JSON.stringify({ user }),
  });
  if (res.status !== 201) throw new Error("local dev session is unavailable (HTTP " + res.status + ")");
  const body = await res.json();
  if (typeof body?.token !== "string" || !/^[\x21-\x7e]{1,4096}$/.test(body.token))
    throw new Error("local dev session response is invalid");
  return body.token;
}

const uuidPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export async function runLive({ url, cli = DEFAULT_CLI, python = pythonFromEnv(), adminUser = "ADMIN" }) {
  const parsed = new URL(url);
  if (
    !(parsed.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(parsed.hostname)) ||
    parsed.username || parsed.password || parsed.pathname !== "/" || parsed.search || parsed.hash
  ) throw new Error("live verification accepts only a loopback HTTP origin such as http://localhost:8798");
  const origin = parsed.origin;
  if (!/^[A-Za-z0-9_]{1,60}$/.test(adminUser)) throw new Error("invalid admin user name");
  if (!existsSync(cli)) throw new Error("CLI build is missing: " + cli);
  if (!existsSync(join(ROOT, "clients/python/shirokumalh")))
    throw new Error("Python client is missing: clients/python/shirokumalh");

  const work = mkdtempSync(join(tmpdir(), "lh3c-cli-"));
  chmodSync(work, 0o700);
  const noStateHome = join(work, "no-state");
  const suffix = randomBytes(4).toString("hex").toUpperCase();
  const warehouse = "LH3C_WH_" + suffix;
  const role = "LH3C_READ_" + suffix;
  const session = await devSession(origin, adminUser);
  const managementEnv = {
    SHIROKUMALH_URL: origin,
    SHIROKUMA_SQL_SESSION_TOKEN: session,
    SHIROKUMALH_HOME: noStateHome,
  };
  async function management(args, expectedStatus = 0) {
    const result = await spawnCli(cli, args, { env: managementEnv });
    assert.equal(result.status, expectedStatus, scrub(result.stderr, session));
    assert.ok(!result.stdout.includes(session) && !result.stderr.includes(session), "SQL session token leaked");
    assert.equal(existsSync(noStateHome), false, "management path created CLI state");
    return result;
  }
  let patToken;
  let patId;
  let patRevoked = false;
  try {
    const setup = [
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      "CREATE WAREHOUSE " + warehouse,
      "USE WAREHOUSE " + warehouse,
      "CREATE ROLE " + role,
      'GRANT ROLE ' + role + ' TO USER "' + adminUser + '"',
      "GRANT USAGE ON WAREHOUSE " + warehouse + " TO ROLE " + role,
    ];
    for (const sql of setup) await sqlDirect(origin, session, sql);

    // PAT issue: explicit interactive SQL session env; result goes to a new 0600 file.
    const patFile = join(work, "pat.json");
    const expiresAt = Date.now() + 300_000;
    const issued = await management([
      "pat", "issue", "--role", role, "--expires-at", String(expiresAt), "--out", patFile,
    ]);
    assert.match(issued.stderr, /PAT を発行しました。id: /);
    assert.equal(statSync(patFile).mode & 0o777, 0o600);
    const record = JSON.parse(readFileSync(patFile, "utf8"));
    assert.equal(typeof record.token, "string");
    assert.equal(typeof record.id, "string");
    patToken = record.token;
    patId = record.id;
    if (record.purpose !== undefined) assert.equal(record.purpose, "read");
    assert.equal(record.role, role);
    if (record.expires_at !== undefined) assert.equal(record.expires_at, expiresAt);
    assert.ok(!issued.stdout.includes(patToken) && !issued.stderr.includes(patToken), "PAT leaked in issue output");
    const before = readFileSync(patFile, "utf8");
    const again = await management([
      "pat", "issue", "--role", role, "--expires-at", String(expiresAt), "--out", patFile,
    ], 1);
    assert.match(again.stderr, /既にあります/);
    assert.equal(readFileSync(patFile, "utf8"), before);

    // CI-style usage: SHIROKUMA_PAT only, no CLI state, no prompt.
    const patEnv = { SHIROKUMA_PAT: patToken, SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: noStateHome };
    const use = await spawnCli(cli, ["--format", "json", "-e", "USE WAREHOUSE " + warehouse], { env: patEnv });
    assert.equal(use.status, 0, scrub(use.stderr, patToken));
    assert.ok(!existsSync(noStateHome), "PAT path created CLI state");
    const read = await spawnCli(cli, [
      "--format", "json", "-e", "SELECT 42 AS ANSWER, '雪' AS NOTE",
    ], { env: patEnv });
    assert.equal(read.status, 0, scrub(read.stderr, patToken));
    assert.ok(!existsSync(noStateHome), "PAT path created CLI state");
    const cliResult = JSON.parse(read.stdout);
    const expectedRows = [["42", "雪"]];
    assert.deepEqual(normalizeRows(cliResult.rows), expectedRows);
    assert.match(cliResult.query_id ?? "", uuidPattern);
    assert.ok(!read.stdout.includes(patToken) && !read.stderr.includes(patToken), "PAT leaked in read output");

    const piped = await spawnCli(cli, ["--format", "json"], { env: patEnv, input: "SELECT 7 AS N;\n" });
    assert.equal(piped.status, 0, scrub(piped.stderr, patToken));
    assert.deepEqual(normalizeRows(JSON.parse(piped.stdout).rows), [["7"]]);
    assert.ok(!piped.stderr.includes("shirokumalh>"));
    assert.ok(!piped.stdout.includes(patToken) && !piped.stderr.includes(patToken), "PAT leaked in stdin output");

    // Python client uses the same PAT and returns the same Arrow data.
    const pyCode = [
      "import json, os",
      "import shirokumalh as lh",
      "conn = lh.connect(os.environ['SHIROKUMA_URL'], token=os.environ['SHIROKUMA_PAT'])",
      "cur = conn.cursor()",
      "cur.execute(\"SELECT 42 AS ANSWER, '雪' AS NOTE\")",
      "table = cur.fetch_arrow_table()",
      "cols = table.column_names",
      "rows = [[row[c] for c in cols] for row in table.to_pylist()]",
      "print(json.dumps({'rows': rows, 'query_id': cur.query_id}))",
      "conn.close()",
    ].join("\n");
    const py = await spawnPython(python, ["-c", pyCode], {
      PYTHONPATH: join(ROOT, "clients/python"),
      SHIROKUMA_PAT: patToken,
      SHIROKUMA_URL: origin,
    });
    assert.equal(py.status, 0, scrub(py.stderr, patToken));
    const pyResult = JSON.parse(py.stdout.trim().split(/\r?\n/).at(-1));
    assert.deepEqual(normalizeRows(pyResult.rows), expectedRows);
    assert.match(pyResult.query_id ?? "", uuidPattern);
    assert.ok(!py.stdout.includes(patToken) && !py.stderr.includes(patToken), "PAT leaked in Python output");

    // Errors keep code/HTTP/query_id and never print SQL, response bodies, or the PAT.
    const badSql = "SELECT * FROM LH3C_MISSING_" + suffix;
    const bad = await spawnCli(cli, ["--format", "json", "-e", badSql], { env: patEnv });
    assert.equal(bad.status, 1);
    assert.equal(bad.stdout, "");
    assert.match(bad.stderr, /[A-Z][A-Z_]+ \(HTTP 4\d\d\) query_id: /);
    assert.ok(!bad.stderr.includes(patToken) && !bad.stderr.includes(badSql), "error leaked secret/SQL");

    const deniedRole = "LH3C_DENY_" + suffix;
    const write = await spawnCli(cli, ["-e", "CREATE ROLE " + deniedRole], { env: patEnv });
    assert.equal(write.status, 1);
    assert.equal(write.stdout, "");
    assert.match(write.stderr, /読み取り専用|\(HTTP 40[13]\)/);
    assert.ok(!write.stderr.includes(patToken), "write denial leaked PAT");

    // Parallel non-interactive runs share the PAT but never the SQLite state lock.
    const parallel = await Promise.all(Array.from({ length: 8 }, (_, i) => {
      const args = i < 6
        ? ["--format", "json", "-e", "SELECT " + (1000 + i) + " AS N"]
        : ["-e", "SELECT FROM"];
      return spawnCli(cli, args, { env: patEnv });
    }));
    const queryIds = new Set([cliResult.query_id, pyResult.query_id]);
    for (let i = 0; i < parallel.length; i++) {
      const result = parallel[i];
      assert.ok(!result.stdout.includes(patToken) && !result.stderr.includes(patToken), "PAT leaked in parallel output");
      if (i < 6) {
        assert.equal(result.status, 0, scrub(result.stderr, patToken));
        const body = JSON.parse(result.stdout);
        assert.deepEqual(normalizeRows(body.rows), [[String(1000 + i)]]);
        assert.match(body.query_id ?? "", uuidPattern);
        queryIds.add(body.query_id);
      } else {
        assert.equal(result.status, 1);
        assert.equal(result.stdout, "");
        assert.match(result.stderr, /SYNTAX_ERROR \(HTTP 400\)/);
      }
    }
    assert.equal(queryIds.size, 8);
    assert.ok(!existsSync(noStateHome), "parallel PAT runs created CLI state");

    // Revoke via the interactive session env, then both CLI and Python must reject the PAT.
    const revoked = await management(["pat", "revoke", patId]);
    patRevoked = true;
    assert.match(revoked.stderr, /PAT を失効しました。id: /);
    const after = await spawnCli(cli, ["--format", "json", "-e", "SELECT 1"], { env: patEnv });
    assert.equal(after.status, 1);
    assert.equal(after.stdout, "");
    assert.match(after.stderr, /SESSION_EXPIRED SHIROKUMA_PAT/);
    assert.ok(!after.stderr.includes(patToken), "revoked PAT leaked in error");

    const pyDeniedCode = [
      "import json, os",
      "import shirokumalh as lh",
      "denied = False",
      "try:",
      "    conn = lh.connect(os.environ['SHIROKUMA_URL'], token=os.environ['SHIROKUMA_PAT'])",
      "    cur = conn.cursor()",
      "    cur.execute('SELECT 1')",
      "    cur.fetch_arrow_table()",
      "except Exception:",
      "    denied = True",
      "print(json.dumps({'denied': denied}))",
    ].join("\n");
    const pyDenied = await spawnPython(python, ["-c", pyDeniedCode], {
      PYTHONPATH: join(ROOT, "clients/python"),
      SHIROKUMA_PAT: patToken,
      SHIROKUMA_URL: origin,
    });
    assert.equal(pyDenied.status, 0, scrub(pyDenied.stderr, patToken));
    assert.deepEqual(JSON.parse(pyDenied.stdout.trim().split(/\r?\n/).at(-1)), { denied: true });
    assert.ok(!pyDenied.stdout.includes(patToken) && !pyDenied.stderr.includes(patToken), "PAT leaked in Python denial");

    return {
      origin, role, warehouse, patId,
      checks: [
        "pat-issue-new-0600-file",
        "ci-noninteractive-pat",
        "python-arrow-pat-parity",
        "error-contract-query-id-no-secret",
        "parallel-pat-no-state-lock",
        "revoke-denies-cli-and-python",
        "sql-session-env-only-management",
      ],
    };
  } finally {
    if (patId && !patRevoked) {
      try {
        await spawnCli(cli, ["pat", "revoke", patId], { env: managementEnv, timeout: 15_000 });
      } catch {}
    }
    const cleanup = [
      "USE ROLE ACCOUNTADMIN",
      "USE SECONDARY ROLES NONE",
      "DROP ROLE " + role,
      "DROP WAREHOUSE " + warehouse,
    ];
    for (const sql of cleanup) {
      try {
        await sqlDirect(origin, session, sql);
      } catch {}
    }
    rmSync(work, { recursive: true, force: true });
  }
}

async function main() {
  const args = process.argv.slice(2);
  let url = process.env.SHIROKUMA_STAGE3C_URL;
  let python = process.env.SHIROKUMA_TEST_PYTHON;
  let adminUser = process.env.SHIROKUMA_STAGE3C_USER ?? "ADMIN";
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--url" && args[i + 1]) url = args[++i];
    else if (arg === "--python" && args[i + 1]) python = args[++i];
    else if (arg === "--user" && args[i + 1]) adminUser = args[++i];
    else {
      console.error("usage: node scripts/stage3c-cli.mjs --url http://localhost:8798 [--python PATH] [--user ADMIN]");
      process.exitCode = 2;
      return;
    }
  }
  if (!url) {
    console.error("usage: node scripts/stage3c-cli.mjs --url http://localhost:8798 [--python PATH] [--user ADMIN]");
    process.exitCode = 2;
    return;
  }
  const result = await runLive({ url, python: python ?? pythonFromEnv(), adminUser });
  console.log("OK " + result.origin + " " + result.checks.join(", "));
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : "stage3c CLI verification failed");
    process.exitCode = 1;
  });
}
