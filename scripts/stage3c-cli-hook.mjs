#!/usr/bin/env node
// 3C-02 / 3C-04 CLI + Python verification hook for scripts/stage3c-live.sh.
//
// Inputs are the documented LH_* child environment only. Secrets (LH_PAT,
// LH_PAT2, LH_ADMIN_TOKEN) are passed to the CLI only through SHIROKUMA_PAT or
// SHIROKUMA_SQL_SESSION_TOKEN and to Python only through its environment. No CLI
// state file is written; the admin interactive SQL session comes from the API.
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { chmodSync, mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  DEFAULT_CLI, normalizeRows, pythonFromEnv, scrub, spawnCli, spawnPython,
} from "./stage3c-cli.mjs";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const IDENT = /^[A-Z][A-Z0-9_]{0,119}$/;
const TABLE = /^[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}\.[A-Z][A-Z0-9_]{0,119}$/;
const SECRETS = [];

function secret(value, label) {
  if (typeof value !== "string" || value.length === 0)
    throw new Error("missing LH_" + label);
  SECRETS.push(value);
  return value;
}

function failMessage(error) {
  const message = error instanceof Error ? error.message : String(error);
  return SECRETS.reduce((text, value) => scrub(text, value), message);
}

async function main() {
  const url = process.env.LH_URL;
  const target = process.env.LH_TARGET;
  const pat = secret(process.env.LH_PAT, "PAT");
  const pat2 = secret(process.env.LH_PAT2, "PAT2");
  const admin = secret(process.env.LH_ADMIN_TOKEN, "ADMIN_TOKEN");
  const table = process.env.LH_TABLE;
  if (target !== "native" && target !== "workers") throw new Error("LH_TARGET is invalid");
  const parsed = new URL(url ?? "");
  if (
    !(parsed.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(parsed.hostname)) ||
    parsed.username || parsed.password || parsed.pathname !== "/" || parsed.search || parsed.hash
  ) throw new Error("LH_URL is not a loopback HTTP origin");
  const origin = parsed.origin;
  if (typeof table !== "string" || !TABLE.test(table)) throw new Error("LH_TABLE is invalid");
  if (!existsSync(DEFAULT_CLI)) throw new Error("CLI build is missing: " + DEFAULT_CLI);
  const python = pythonFromEnv();
  if (python.includes("/") && !existsSync(python)) throw new Error("test Python is missing: " + python);
  if (!existsSync(join(process.cwd(), "clients/python/shirokumalh")))
    throw new Error("Python client is missing");

  const work = mkdtempSync(join(tmpdir(), "lh3c-cli-hook-"));
  chmodSync(work, 0o700);
  const noState = join(work, "no-state");
  const managementEnv = {
    SHIROKUMALH_URL: origin,
    SHIROKUMA_SQL_SESSION_TOKEN: admin,
    SHIROKUMALH_HOME: noState,
  };
  async function management(args, status = 0) {
    const result = await spawnCli(DEFAULT_CLI, args, { env: managementEnv });
    assert.equal(result.status, status, scrub(result.stderr, admin));
    assert.ok(!result.stdout.includes(admin) && !result.stderr.includes(admin), "admin session leaked");
    assert.ok(!result.stdout.includes(pat) && !result.stderr.includes(pat), "PAT leaked");
    assert.ok(!result.stdout.includes(pat2) && !result.stderr.includes(pat2), "PAT2 leaked");
    assert.equal(existsSync(noState), false, "management path created CLI state");
    return result;
  }
  let issued;
  let revoked = false;
  try {
    // The admin session supplies the interactive SQL Bearer and its context.
    const sessionRes = await fetch(origin + "/v1/session", {
      headers: { authorization: "Bearer " + admin, "x-shirokuma-client": "CLI" },
      redirect: "error",
    });
    assert.equal(sessionRes.status, 200);
    const session = await sessionRes.json();
    const role = session?.role;
    const warehouse = session?.warehouse;
    if (typeof role !== "string" || !IDENT.test(role)) throw new Error("admin session has no usable role");
    if (typeof warehouse !== "string" || !IDENT.test(warehouse)) throw new Error("admin session has no usable warehouse");

    const patFile = join(work, "pat.json");
    const expiresAt = Date.now() + 300_000;
    const issuedRun = await management([
      "pat", "issue", "--role", role, "--expires-at", String(expiresAt), "--out", patFile,
    ]);
    assert.match(issuedRun.stderr, /PAT を発行しました。id: /);
    assert.equal(statSync(patFile).mode & 0o777, 0o600);
    issued = JSON.parse(readFileSync(patFile, "utf8"));
    if (typeof issued?.token === "string") SECRETS.push(issued.token);
    assert.equal(typeof issued.token, "string");
    assert.equal(typeof issued.id, "string");
    assert.equal(issued.role, role);
    assert.equal(issued.purpose, "read");
    assert.ok(!issuedRun.stdout.includes(issued.token) && !issuedRun.stderr.includes(issued.token));
    const before = readFileSync(patFile, "utf8");
    const again = await management([
      "pat", "issue", "--role", role, "--expires-at", String(expiresAt), "--out", patFile,
    ], 1);
    assert.match(again.stderr, /既にあります/);
    assert.equal(readFileSync(patFile, "utf8"), before);

    const patEnv = { SHIROKUMA_PAT: issued.token, SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: noState };
    const use = await spawnCli(DEFAULT_CLI, ["--format", "json", "-e", "USE WAREHOUSE " + warehouse], { env: patEnv });
    assert.equal(use.status, 0, scrub(use.stderr, issued.token));
    assert.equal(existsSync(noState), false);
    const cliCount = await spawnCli(DEFAULT_CLI, [
      "--format", "json", "-e", "SELECT COUNT(*) AS N FROM " + table,
    ], { env: patEnv });
    assert.equal(cliCount.status, 0, scrub(cliCount.stderr, issued.token));
    assert.equal(existsSync(noState), false);
    const cliResult = JSON.parse(cliCount.stdout);
    assert.match(cliResult.query_id, UUID);
    assert.equal(cliResult.rows.length, 1);
    assert.equal(Number(cliResult.rows[0][0]) >= 0, true);
    assert.ok(!cliCount.stdout.includes(issued.token) && !cliCount.stderr.includes(issued.token));

    // Python client sees the same Arrow result through the same PAT.
    const pyCode = [
      "import json, os",
      "import shirokumalh as lh",
      "conn = lh.connect(os.environ['LH_URL'], token=os.environ['LH_PAT_VALUE'])",
      "cur = conn.cursor()",
      "cur.execute('SELECT COUNT(*) AS N FROM ' + os.environ['LH_TABLE'])",
      "table = cur.fetch_arrow_table()",
      "cols = table.column_names",
      "rows = [[row[c] for c in cols] for row in table.to_pylist()]",
      "print(json.dumps({'rows': rows, 'query_id': cur.query_id}))",
      "conn.close()",
    ].join("\n");
    const pyEnv = {
      PYTHONPATH: join(process.cwd(), "clients/python"),
      LH_URL: origin,
      LH_PAT_VALUE: issued.token,
      LH_TABLE: table,
    };
    const py = await spawnPython(python, ["-c", pyCode], pyEnv);
    assert.equal(py.status, 0, scrub(py.stderr, issued.token));
    const pyResult = JSON.parse(py.stdout.trim().split(/\r?\n/).at(-1));
    assert.match(pyResult.query_id, UUID);
    assert.deepEqual(normalizeRows(pyResult.rows), normalizeRows(cliResult.rows));
    assert.ok(!py.stdout.includes(issued.token) && !py.stderr.includes(issued.token));

    // The harness-provided PATs (roles A/B) work directly in CI mode.
    for (const [label, token] of [["A", pat], ["B", pat2]]) {
      const env = { SHIROKUMA_PAT: token, SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: noState };
      const result = await spawnCli(DEFAULT_CLI, [
        "--format", "json", "-e", "SELECT COUNT(*) AS N FROM " + table,
      ], { env });
      assert.equal(result.status, 0, scrub(result.stderr, token));
      assert.deepEqual(normalizeRows(JSON.parse(result.stdout).rows), normalizeRows(cliResult.rows), "PAT " + label);
      assert.ok(!result.stdout.includes(token) && !result.stderr.includes(token));
    }

    // CI stdin execution does not create state or prompt.
    const ciEnv = { SHIROKUMA_PAT: pat, SHIROKUMALH_URL: origin, SHIROKUMALH_HOME: noState };
    const piped = await spawnCli(DEFAULT_CLI, ["--format", "json"], {
      env: ciEnv, input: "SELECT COUNT(*) AS N FROM " + table + ";\n",
    });
    assert.equal(piped.status, 0, scrub(piped.stderr, pat));
    assert.deepEqual(normalizeRows(JSON.parse(piped.stdout).rows), normalizeRows(cliResult.rows));
    assert.ok(!piped.stderr.includes("shirokumalh>"));
    assert.equal(existsSync(noState), false);

    // Error contract: code/HTTP/query_id, no secret/SQL leakage, write refused.
    const badSql = "SELECT * FROM LH3C_MISSING_" + target.toUpperCase();
    const bad = await spawnCli(DEFAULT_CLI, ["--format", "json", "-e", badSql], { env: ciEnv });
    assert.equal(bad.status, 1);
    assert.equal(bad.stdout, "");
    assert.match(bad.stderr, /[A-Z][A-Z_]+ \(HTTP 4\d\d\) query_id: /);
    assert.ok(!bad.stderr.includes(pat) && !bad.stderr.includes(badSql));
    const write = await spawnCli(DEFAULT_CLI, ["-e", "CREATE ROLE LH3C_HOOK_DENY_" + target.toUpperCase()], { env: ciEnv });
    assert.equal(write.status, 1);
    assert.equal(write.stdout, "");
    assert.match(write.stderr, /読み取り専用|\(HTTP 40[13]\)/);
    assert.ok(!write.stderr.includes(pat));

    // Parallel CLI processes share the PAT without a state lock.
    const parallel = await Promise.all(Array.from({ length: 8 }, (_, i) => {
      const args = i < 6
        ? ["--format", "json", "-e", "SELECT COUNT(*) AS N FROM " + table]
        : ["-e", "SELECT FROM"];
      return spawnCli(DEFAULT_CLI, args, { env: ciEnv });
    }));
    const ids = new Set([cliResult.query_id, pyResult.query_id]);
    for (let i = 0; i < parallel.length; i++) {
      const result = parallel[i];
      assert.ok(!result.stdout.includes(pat) && !result.stderr.includes(pat));
      if (i < 6) {
        assert.equal(result.status, 0, scrub(result.stderr, pat));
        const body = JSON.parse(result.stdout);
        assert.deepEqual(normalizeRows(body.rows), normalizeRows(cliResult.rows));
        assert.match(body.query_id, UUID);
        ids.add(body.query_id);
      } else {
        assert.equal(result.status, 1);
        assert.equal(result.stdout, "");
        assert.match(result.stderr, /SYNTAX_ERROR \(HTTP 400\)/);
      }
    }
    assert.equal(ids.size, 8);
    assert.equal(existsSync(noState), false);

    // Revoke the CLI-issued PAT; both CLI and Python must reject it afterwards.
    const revokedRun = await management(["pat", "revoke", issued.id]);
    revoked = true;
    assert.match(revokedRun.stderr, /PAT を失効しました。id: /);
    const after = await spawnCli(DEFAULT_CLI, ["--format", "json", "-e", "SELECT 1"], { env: patEnv });
    assert.equal(after.status, 1);
    assert.equal(after.stdout, "");
    assert.match(after.stderr, /SESSION_EXPIRED SHIROKUMA_PAT/);
    assert.ok(!after.stderr.includes(issued.token));

    const pyDeniedCode = [
      "import json, os",
      "import shirokumalh as lh",
      "denied = False",
      "try:",
      "    conn = lh.connect(os.environ['LH_URL'], token=os.environ['LH_PAT_VALUE'])",
      "    cur = conn.cursor()",
      "    cur.execute('SELECT 1')",
      "    cur.fetch_arrow_table()",
      "except Exception:",
      "    denied = True",
      "print(json.dumps({'denied': denied}))",
    ].join("\n");
    const pyDenied = await spawnPython(python, ["-c", pyDeniedCode], pyEnv);
    assert.equal(pyDenied.status, 0, scrub(pyDenied.stderr, issued.token));
    assert.deepEqual(JSON.parse(pyDenied.stdout.trim().split(/\r?\n/).at(-1)), { denied: true });
    assert.ok(!pyDenied.stdout.includes(issued.token) && !pyDenied.stderr.includes(issued.token));

    console.log(`OK: ${target} CLI PAT issue/use/revoke, CI, Python parity, errors, parallel`);
  } finally {
    if (issued && !revoked) {
      try {
        await spawnCli(DEFAULT_CLI, ["pat", "revoke", issued.id], { env: managementEnv, timeout: 15_000 });
      } catch {}
    }
    rmSync(work, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error("NG: stage3c CLI hook: " + failMessage(error));
  process.exitCode = 1;
});
