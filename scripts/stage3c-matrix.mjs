#!/usr/bin/env node
// 3C acceptance matrix hook for scripts/stage3c-live.sh (docs/plans/stage-3.md 3C).
//
// The hook validates the documented LH_* child environment, starts the
// Python matrix probe in scripts/stage3c-matrix-probe.py with a sanitized
// child environment, and redacts credentials from all child output.
// Credentials are never passed on the command line or written to files.
import { spawn } from "node:child_process";
import { accessSync, constants, existsSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const MODULE_PATH = fileURLToPath(import.meta.url);
const ROOT = resolve(dirname(MODULE_PATH), "..");

export const PROBE_PATH = join(ROOT, "scripts", "stage3c-matrix-probe.py");
export const REQUIRED_ENV = Object.freeze([
  "LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE",
]);
export const OPTIONAL_ENV = Object.freeze(["LH_USER_A_TOKEN", "LH_ROLE_A"]);
export const SECRET_ENV = Object.freeze([
  "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_USER_A_TOKEN",
]);

const SYSTEM_ENV_KEYS = Object.freeze([
  "PATH", "HOME", "TMPDIR", "TMP", "TEMP", "USER", "LOGNAME", "SHELL",
  "LANG", "LC_ALL", "LC_CTYPE", "SDKROOT", "DEVELOPER_DIR", "CC", "CXX",
  "GOCACHE", "GOMODCACHE", "GOPATH", "GOROOT", "GOENV",
]);
const SQL_IDENT = /^[A-Z][A-Z0-9_]{0,119}$/;
const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"]);
const TOKEN_RE = /^[\x21-\x7e]{1,65536}$/;
const MATRIX_TIMEOUT_MS = 240_000;

/** Redact known secret values and any Bearer token from diagnostic text. */
export function redactSecrets(text, secrets = []) {
  let out = String(text);
  const values = [...new Set(
    secrets.filter((value) => typeof value === "string" && value.length > 0),
  )].sort((a, b) => b.length - a.length);
  for (const secret of values) out = out.split(secret).join("[redacted]");
  return out.replace(/\b(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1[redacted]");
}

/** Validate a loopback HTTP origin. */
export function validateLoopbackUrl(raw) {
  if (typeof raw !== "string" || raw.length === 0) throw new Error("LH_URL is required");
  let url;
  try {
    url = new URL(raw);
  } catch {
    throw new Error("LH_URL must be a valid loopback HTTP origin");
  }
  if (url.protocol !== "http:" || !LOOPBACK_HOSTS.has(url.hostname) ||
      url.username || url.password || url.pathname !== "/" || url.search || url.hash) {
    throw new Error("LH_URL must be an http loopback origin without path, query, fragment or credentials");
  }
  return url.origin;
}

/** Parse a fully qualified uppercase synthetic table name and derive siblings. */
export function parseQualifiedTable(raw) {
  if (typeof raw !== "string") throw new Error("LH_TABLE must be a string");
  const parts = raw.split(".");
  if (parts.length !== 3 || !parts.every((part) => SQL_IDENT.test(part))) {
    throw new Error("LH_TABLE must be a fully qualified uppercase SQL identifier (DB.SCHEMA.TABLE)");
  }
  const [database, schema, object] = parts;
  return {
    qualified: raw,
    database,
    schema,
    object,
    records: `${database}.${schema}.RECORDS`,
    types: `${database}.${schema}.TYPES`,
  };
}

function validateToken(name, value, required) {
  if (value === undefined && !required) return undefined;
  if (typeof value !== "string" || !TOKEN_RE.test(value)) {
    throw new Error(`${name} must be a non-empty printable bearer token`);
  }
  return value;
}

export function validateHookEnv(env = process.env) {
  const url = validateLoopbackUrl(env.LH_URL);
  const target = env.LH_TARGET;
  if (target !== "native" && target !== "workers") {
    throw new Error("LH_TARGET must be native or workers");
  }
  const table = parseQualifiedTable(env.LH_TABLE);
  const pat = validateToken("LH_PAT", env.LH_PAT, true);
  const pat2 = validateToken("LH_PAT2", env.LH_PAT2, true);
  const adminToken = validateToken("LH_ADMIN_TOKEN", env.LH_ADMIN_TOKEN, true);
  if (new Set([pat, pat2, adminToken]).size !== 3) {
    throw new Error("LH_PAT, LH_PAT2 and LH_ADMIN_TOKEN must be distinct tokens");
  }
  const userAToken = validateToken("LH_USER_A_TOKEN", env.LH_USER_A_TOKEN, false);
  let roleA;
  if (env.LH_ROLE_A !== undefined) {
    if (typeof env.LH_ROLE_A !== "string" || !SQL_IDENT.test(env.LH_ROLE_A)) {
      throw new Error("LH_ROLE_A must be an uppercase SQL role identifier");
    }
    roleA = env.LH_ROLE_A;
  }
  return { url, target, table, pat, pat2, adminToken, userAToken, roleA };
}

export function secretValues(env = process.env) {
  const out = [];
  for (const key of SECRET_ENV) {
    const value = env[key];
    if (typeof value === "string" && value.length > 0) out.push(value);
  }
  return out;
}

/** Select the test Python from SHIROKUMA_TEST_PYTHON or PATH (python3). */
export function selectPython(env = process.env) {
  const configured = env.SHIROKUMA_TEST_PYTHON;
  if (configured === undefined) return "python3";
  if (typeof configured !== "string" || configured.trim().length === 0) {
    throw new Error("SHIROKUMA_TEST_PYTHON must be a non-empty executable path");
  }
  const path = resolve(configured);
  if (!existsSync(path) || !statSync(path).isFile()) {
    throw new Error("SHIROKUMA_TEST_PYTHON is not a file");
  }
  try {
    accessSync(path, constants.X_OK);
  } catch {
    throw new Error("SHIROKUMA_TEST_PYTHON is not executable");
  }
  return path;
}

/** Build the minimal child environment for the matrix probe. */
export function buildProbeEnv(parentEnv, values) {
  const env = {};
  for (const key of SYSTEM_ENV_KEYS) {
    if (typeof parentEnv[key] === "string" && parentEnv[key].length > 0) {
      env[key] = parentEnv[key];
    }
  }
  env.PYTHONPATH = join(ROOT, "clients", "python");
  env.PYTHONDONTWRITEBYTECODE = "1";
  env.GOPROXY = "off";
  env.GOSUMDB = "off";
  env.GOTOOLCHAIN = "local";
  env.LH_URL = values.url;
  env.LH_TARGET = values.target;
  env.LH_PAT = values.pat;
  env.LH_PAT2 = values.pat2;
  env.LH_ADMIN_TOKEN = values.adminToken;
  env.LH_TABLE = values.table.qualified;
  if (values.userAToken !== undefined) env.LH_USER_A_TOKEN = values.userAToken;
  if (values.roleA !== undefined) env.LH_ROLE_A = values.roleA;
  return env;
}

function usage() {
  return [
    "usage: scripts/stage3c-matrix.mjs",
    "",
    "Hook for: SHIROKUMA_3C_HOOK=scripts/stage3c-matrix.mjs bash scripts/stage3c-live.sh --prebuilt",
    "Required child environment: LH_URL, LH_TARGET, LH_PAT, LH_PAT2, LH_ADMIN_TOKEN, LH_TABLE",
    "Optional child environment: LH_USER_A_TOKEN, LH_ROLE_A",
    "Python selection: SHIROKUMA_TEST_PYTHON (otherwise python3 from PATH)",
    "Outputs phase results, verdict, established and 未実施 (not-established) scope; exits 0 only on PASS.",
    "",
  ].join("\n");
}

function printPreflightFailure(message, secrets, target) {
  const redacted = redactSecrets(message, secrets);
  process.stdout.write(`[matrix ${target}] NG: ${redacted}\n`);
  process.stdout.write("verdict: FAIL (preflight)\n");
  process.stdout.write(`target: ${target}\n`);
  process.stdout.write("established: none\n");
  process.stdout.write("failed: preflight\n");
  process.stdout.write("not-established: all phases\n");
  process.stdout.write("未実施: すべての検査（preflight失敗）\n");
  process.stdout.write("exit: 2\n");
}

function lineRedactor(stream, secrets) {
  let pending = "";
  return {
    push(chunk) {
      pending += chunk;
      let index;
      while ((index = pending.indexOf("\n")) >= 0) {
        const line = pending.slice(0, index);
        pending = pending.slice(index + 1);
        stream.write(redactSecrets(line, secrets) + "\n");
      }
    },
    flush() {
      if (pending.length > 0) {
        stream.write(redactSecrets(pending, secrets));
        pending = "";
      }
    },
  };
}

function runProbe(python, env, secrets) {
  return new Promise((resolvePromise) => {
    let child;
    try {
      child = spawn(python, [PROBE_PATH], {
        cwd: ROOT,
        env,
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (error) {
      resolvePromise({ code: 1, pass: false, error: error.message });
      return;
    }
    const out = lineRedactor(process.stdout, secrets);
    const err = lineRedactor(process.stderr, secrets);
    let passVerdict = false;
    let passBuffer = "";
    let timedOut = false;
    const detectPass = (chunk) => {
      passBuffer += chunk;
      let index;
      while ((index = passBuffer.indexOf("\n")) >= 0) {
        const line = passBuffer.slice(0, index).trimEnd();
        passBuffer = passBuffer.slice(index + 1);
        if (/^verdict:\s*PASS\s*$/.test(line)) passVerdict = true;
      }
    };
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      detectPass(chunk);
      out.push(chunk);
    });
    child.stderr.on("data", (chunk) => err.push(chunk));
    const timer = setTimeout(() => {
      timedOut = true;
      child.kill("SIGKILL");
    }, MATRIX_TIMEOUT_MS);
    child.on("error", (error) => {
      clearTimeout(timer);
      out.flush();
      err.flush();
      process.stdout.write(`[matrix] NG: could not start test Python: ${redactSecrets(error.message, secrets)}\n`);
      process.stdout.write("verdict: FAIL (spawn)\n");
      process.stdout.write("established: none\n");
      process.stdout.write("not-established: all phases\n");
      process.stdout.write("未実施: すべての検査（Python起動失敗）\n");
      process.stdout.write("exit: 1\n");
      resolvePromise({ code: 1, pass: false, handled: true });
    });
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      if (passBuffer.trim().length > 0 && passBuffer.split(/\r?\n/).some((line) => /^verdict:\s*PASS\s*$/.test(line.trimEnd()))) {
        passVerdict = true;
      }
      out.flush();
      err.flush();
      if (timedOut) {
        process.stdout.write(`[matrix] NG: matrix probe timed out after ${MATRIX_TIMEOUT_MS} ms\n`);
        process.stdout.write("verdict: FAIL (timeout)\n");
        process.stdout.write("not-established: 未完了の残り検査\n");
        process.stdout.write("未実施: timeout により完了していない残り検査\n");
        process.stdout.write("exit: 124\n");
        resolvePromise({ code: 124, pass: false });
        return;
      }
      if (code === 0 && !passVerdict) {
        process.stderr.write("NG: matrix probe exited 0 without a PASS verdict; treating as failure\n");
        resolvePromise({ code: 1, pass: false });
        return;
      }
      const status = code === null ? (signal ? 1 : 0) : code;
      resolvePromise({ code: status, pass: status === 0 && passVerdict });
    });
  });
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("-h") || args.includes("--help")) {
    process.stdout.write(usage());
    return;
  }
  if (args.length > 0) {
    process.stderr.write(`NG: unknown argument: ${args[0]}\n`);
    process.exitCode = 2;
    return;
  }
  const parent = process.env;
  const secrets = secretValues(parent);
  const target = parent.LH_TARGET && /^[a-z]+$/.test(parent.LH_TARGET) ? parent.LH_TARGET : "unknown";
  let values;
  let python;
  try {
    values = validateHookEnv(parent);
    python = selectPython(parent);
    if (!existsSync(PROBE_PATH) || !statSync(PROBE_PATH).isFile()) {
      throw new Error("matrix probe script is missing");
    }
  } catch (error) {
    printPreflightFailure(error instanceof Error ? error.message : String(error), secrets, target);
    process.exitCode = 2;
    return;
  }
  const env = buildProbeEnv(parent, values);
  const result = await runProbe(python, env, secrets);
  if (result.handled) {
    process.exitCode = result.code;
    return;
  }
  process.exitCode = result.pass ? 0 : (result.code && result.code !== 0 ? result.code : 1);
}

const invokedDirectly = process.argv[1] !== undefined &&
  resolve(process.argv[1]) === MODULE_PATH;
if (invokedDirectly) {
  await main();
}
