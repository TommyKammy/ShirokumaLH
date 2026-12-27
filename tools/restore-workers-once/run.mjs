#!/usr/bin/env node
// Local-only Cloudflare Workers restore rehearsal once. Node.js standard library only.
// The directory containing this file is the approval/consumption directory.
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  closeSync,
  fsyncSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  openSync,
  readFileSync,
  readSync,
  realpathSync,
  writeSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const MODULE_PATH = fileURLToPath(import.meta.url);
const SCRIPT_DIR = dirname(MODULE_PATH);
const APPROVAL_NAME = "approval.json";
const CLAIM_NAME = ".restore-workers-once-consumed";
const ATTEMPT_NAME = "attempt.json";
const RESULT_NAME = "result.json";
const VERIFY_DIR = "scripts";
const VERIFY_FILE = "stage3b-restore-verify.mjs";
export const EXPECTED_VERIFY_SHA256 =
  "caad6fbc2715f7aa8ae80d7dab34936491367bc78793363fe5bc57f801f7b731";
export const ALLOWED_SCOPE = "local-workers-fixture";
export const ALLOWED_ENVIRONMENT = "local";
export const MIN_REQUIRED = 92;
export const VERIFY_TIMEOUT_MS = 30 * 60 * 1000;

const JOB_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
const LOGICAL_RE = /^[a-z][a-z0-9-]{2,62}$/;
const ISO_RE = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.\d{1,3})?(Z|[+-]\d{2}:\d{2})$/;
const APPROVAL_KEYS = [
  "destination",
  "environment",
  "expiresAt",
  "jobId",
  "rcRoot",
  "scope",
  "source",
];
const ALLOWED_CHILD_ENV = new Set(["HOME", "PATH", "TMPDIR", "TMP", "TEMP"]);
const MAX_CHILD_OUTPUT = 16 * 1024 * 1024;

export const EXIT_CODES = Object.freeze({
  OK: 0,
  USAGE: 64,
  APPROVAL: 65,
  VERIFY: 70,
  IO: 74,
  CONSUMED: 75,
});

class Stop extends Error {
  constructor(exitCode, reason) {
    super(reason);
    this.exitCode = exitCode;
    this.reason = reason;
  }
}

function fail(reason, exitCode = EXIT_CODES.APPROVAL) {
  throw new Stop(exitCode, reason);
}

function isLeapYear(year) {
  return (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
}

function parseStrictIsoTimestamp(value) {
  if (typeof value !== "string") fail("approval_invalid");
  const match = ISO_RE.exec(value);
  if (!match) fail("approval_invalid");
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = Number(match[4]);
  const minute = Number(match[5]);
  const second = Number(match[6]);
  const zone = match[7];
  if (month < 1 || month > 12) fail("approval_invalid");
  const daysInMonth =
    month === 2
      ? isLeapYear(year)
        ? 29
        : 28
      : [4, 6, 9, 11].includes(month)
        ? 30
        : 31;
  if (day < 1 || day > daysInMonth) fail("approval_invalid");
  if (hour > 23 || minute > 59 || second > 59) fail("approval_invalid");
  if (zone !== "Z") {
    const offsetHour = Number(zone.slice(1, 3));
    const offsetMinute = Number(zone.slice(4, 6));
    if (offsetHour > 23 || offsetMinute > 59) fail("approval_invalid");
  }
  const parsed = Date.parse(value);
  if (!Number.isFinite(parsed)) fail("approval_invalid");
  return parsed;
}

function syncDirectory(path) {
  const fd = openSync(path, "r");
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

function writePrivateJson(path, value) {
  const data = JSON.stringify(value, null, 2) + "\n";
  const fd = openSync(path, "wx", 0o600);
  try {
    writeSync(fd, data);
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
  chmodSync(path, 0o600);
}

function checkTrustedDirectory(scriptDir) {
  let info;
  try {
    info = lstatSync(scriptDir);
  } catch {
    fail("script_dir_invalid");
  }
  if (info.isSymbolicLink() || !info.isDirectory() || (info.mode & 0o777) !== 0o700) {
    fail("script_dir_mode");
  }
}

function loadApproval(scriptDir) {
  const path = join(scriptDir, APPROVAL_NAME);
  let info;
  try {
    info = lstatSync(path);
  } catch (error) {
    if (error?.code === "ENOENT") fail("approval_missing");
    fail("approval_invalid");
  }
  if (info.isSymbolicLink() || !info.isFile()) fail("approval_invalid");
  if ((info.mode & 0o777) !== 0o600) fail("approval_mode");
  if (info.size > 64 * 1024) fail("approval_invalid");

  let raw;
  try {
    raw = readFileSync(path, "utf8");
  } catch {
    fail("approval_invalid");
  }

  let value;
  try {
    value = JSON.parse(raw);
  } catch {
    fail("approval_invalid");
  }
  if (value === null || typeof value !== "object" || Array.isArray(value)) fail("approval_invalid");
  const keys = Object.keys(value).sort();
  if (keys.length !== APPROVAL_KEYS.length || keys.some((key, index) => key !== APPROVAL_KEYS[index])) {
    fail("approval_invalid");
  }

  if (typeof value.jobId !== "string" || !JOB_RE.test(value.jobId)) fail("approval_invalid");
  for (const field of ["source", "destination"]) {
    if (typeof value[field] !== "string" || !LOGICAL_RE.test(value[field])) {
      fail("approval_invalid");
    }
  }
  if (value.source === value.destination) fail("approval_invalid");
  if (value.scope !== ALLOWED_SCOPE) fail("approval_scope");
  if (value.environment !== ALLOWED_ENVIRONMENT) fail("approval_environment");
  if (
    typeof value.rcRoot !== "string" ||
    value.rcRoot.length === 0 ||
    value.rcRoot.length > 4096 ||
    value.rcRoot.includes("\0") ||
    !isAbsolute(value.rcRoot)
  ) {
    fail("approval_invalid");
  }
  const expiresAtMs = parseStrictIsoTimestamp(value.expiresAt);

  return {
    jobId: value.jobId,
    source: value.source,
    destination: value.destination,
    scope: value.scope,
    environment: value.environment,
    rcRoot: value.rcRoot,
    expiresAt: value.expiresAt,
    expiresAtMs,
  };
}

function resolveVerifyScript(rcRoot) {
  let rootInfo;
  try {
    rootInfo = lstatSync(rcRoot);
  } catch {
    fail("rc_root_invalid");
  }
  if (rootInfo.isSymbolicLink() || !rootInfo.isDirectory()) fail("rc_root_invalid");

  const scriptsDir = join(rcRoot, VERIFY_DIR);
  let dirInfo;
  try {
    dirInfo = lstatSync(scriptsDir);
  } catch {
    fail("verify_script_invalid");
  }
  if (dirInfo.isSymbolicLink() || !dirInfo.isDirectory()) fail("verify_script_invalid");

  const scriptPath = join(scriptsDir, VERIFY_FILE);
  let info;
  try {
    info = lstatSync(scriptPath);
  } catch {
    fail("verify_script_invalid");
  }
  if (info.isSymbolicLink() || !info.isFile()) fail("verify_script_invalid");
  return scriptPath;
}

function sha256File(path) {
  const hash = createHash("sha256");
  let fd;
  try {
    fd = openSync(path, "r");
  } catch {
    fail("verify_script_invalid");
  }
  try {
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    for (;;) {
      let count;
      try {
        count = readSync(fd, buffer, 0, buffer.length, null);
      } catch {
        fail("verify_script_invalid");
      }
      if (count === 0) break;
      hash.update(buffer.subarray(0, count));
    }
  } finally {
    try {
      closeSync(fd);
    } catch {
      // Ignore close errors after reading the trusted verification script.
    }
  }
  return hash.digest("hex");
}

function localChildEnv(env) {
  const childEnv = {};
  for (const name of ALLOWED_CHILD_ENV) {
    const value = env?.[name];
    if (typeof value === "string") childEnv[name] = value;
  }
  return childEnv;
}

function parseReport(stdout) {
  const text = typeof stdout === "string" ? stdout : "";
  const lines = text.split(/\r?\n/);
  for (let index = lines.length - 1; index >= 0; index--) {
    if (!lines[index].trimStart().startsWith("{")) continue;
    let value;
    try {
      value = JSON.parse(lines.slice(index).join("\n"));
    } catch {
      continue;
    }
    if (value === null || typeof value !== "object" || Array.isArray(value)) continue;
    if (!Array.isArray(value.target)) continue;
    if (!Number.isSafeInteger(value.requiredTotal) || value.requiredTotal < 0) continue;
    if (!Number.isSafeInteger(value.requiredPassed) || value.requiredPassed < 0) continue;
    if (!Array.isArray(value.failures) || !Array.isArray(value.gaps)) continue;
    return value;
  }
  return null;
}

// The fixed verifier starts servers in its own process group. A synchronous
// timeout on its PID alone leaves those servers and the fixture tree alive.
function signalGroup(pid, signal) {
  try {
    process.kill(-pid, signal);
    return true;
  } catch (error) {
    if (error.code === "ESRCH") return false;
    // macOS can report EPERM on the zero-signal probe while the last
    // descendant is exiting. Keep waiting, never infer absence from EPERM.
    if (signal === 0 && error.code === "EPERM") return true;
    throw error;
  }
}

async function runManaged(command, args, { cwd, env, timeout, maxBuffer, stdio }) {
  if (process.platform === "win32") fail("verify_group_unsupported", EXIT_CODES.VERIFY);
  const scratch = mkdtempSync(join(tmpdir(), "lh-"));
  const interrupts = ["SIGINT", "SIGTERM", "SIGHUP"];
  let child;
  let timer;
  let error;
  const abort = (code) => {
    if (error) return;
    error = { code };
    if (child.pid) {
      try {
        signalGroup(child.pid, "SIGKILL");
      } catch {
        error = { code: "CLEANUP" };
        if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
        child.stdout.destroy();
        child.stderr.destroy();
      }
    }
  };
  const interrupt = () => abort("EINTR");
  try {
    child = spawn(command, args, {
      cwd, stdio, detached: true,
      env: { ...env, TMPDIR: scratch, TMP: scratch, TEMP: scratch },
    });
    for (const signal of interrupts) process.on(signal, interrupt);
    const chunks = [];
    let bytes = 0;
    const consume = (chunk, keep) => {
      bytes += chunk.length;
      if (bytes > maxBuffer) abort("ENOBUFS");
      else if (keep) chunks.push(chunk);
    };
    child.stdout.on("data", (chunk) => consume(chunk, true));
    child.stderr.on("data", (chunk) => consume(chunk, false));
    for (const stream of [child.stdout, child.stderr]) stream.on("error", () => abort("EIO"));
    child.once("error", () => abort("EIO"));
    timer = setTimeout(() => abort("ETIMEDOUT"), timeout);
    const result = await new Promise((resolve) => {
      // A leftover descendant can hold the pipes open after the leader exits.
      child.once("exit", () => {
        if (child.pid && !error) {
          try {
            if (signalGroup(child.pid, 0)) abort("CLEANUP");
          } catch {
            abort("CLEANUP");
          }
        }
      });
      child.once("close", (status, signal) => resolve({ status, signal }));
    });
    clearTimeout(timer);
    if (child.pid && error) {
      for (let i = 0; i < 100 && signalGroup(child.pid, 0); i++) await delay(20);
      if (signalGroup(child.pid, 0)) error = { code: "CLEANUP" };
    }
    return { ...result, error, stdout: Buffer.concat(chunks).toString("utf8") };
  } finally {
    clearTimeout(timer);
    for (const signal of interrupts) process.off(signal, interrupt);
    try {
      rmSync(scratch, { recursive: true, force: true, maxRetries: 3 });
    } catch {
      fail("verify_cleanup_failed", EXIT_CODES.VERIFY);
    }
  }
}

async function runVerifyCommand(approval, scriptPath, run, env, verify) {
  verify.attempted = true;
  let result;
  try {
    result = await run(process.execPath, [scriptPath, "--only", "workers"], {
      cwd: approval.rcRoot,
      stdio: ["ignore", "pipe", "pipe"],
      env: localChildEnv(env),
      maxBuffer: MAX_CHILD_OUTPUT,
      timeout: VERIFY_TIMEOUT_MS,
    });
  } catch (error) {
    if (error instanceof Stop) throw error;
    fail("verify_spawn_failed", EXIT_CODES.VERIFY);
  }
  if (!result || result.error) {
    const code = result?.error?.code;
    if (code === "CLEANUP") fail("verify_cleanup_failed", EXIT_CODES.VERIFY);
    if (code === "EINTR") fail("verify_interrupted", EXIT_CODES.VERIFY);
    if (code === "ETIMEDOUT") fail("verify_timeout", EXIT_CODES.VERIFY);
    fail(code === "ENOBUFS" ? "verify_output_limit" : "verify_spawn_failed", EXIT_CODES.VERIFY);
  }
  const exitCode = typeof result.status === "number" ? result.status : null;
  verify.exitCode = exitCode;

  const report = parseReport(result.stdout);
  if (!report) fail("verify_report_invalid", EXIT_CODES.VERIFY);
  verify.requiredPassed = report.requiredPassed;
  verify.requiredTotal = report.requiredTotal;
  verify.failureCount = report.failures.length;
  verify.gapCount = report.gaps.length;

  if (
    report.target.length !== 1 ||
    report.target[0] !== "workers"
  ) {
    fail("verify_target_mismatch", EXIT_CODES.VERIFY);
  }
  if (result.signal || exitCode !== 0) fail("verify_failed", EXIT_CODES.VERIFY);
  if (report.failures.length > 0) fail("verify_failures", EXIT_CODES.VERIFY);
  if (report.gaps.length > 0) fail("verify_gaps", EXIT_CODES.VERIFY);
  if (report.requiredTotal < MIN_REQUIRED) fail("verify_required_total", EXIT_CODES.VERIFY);
  if (report.requiredPassed !== report.requiredTotal) fail("verify_incomplete", EXIT_CODES.VERIFY);

  verify.passed = true;
}

export async function runRestoreWorkersOnce(options = {}) {
  const scriptDir = options.scriptDir ?? SCRIPT_DIR;
  const args = options.args ?? [];
  const now = options.now ?? Date.now;
  const run = options.runCommand ?? runManaged;
  const env = options.env ?? process.env;
  const syncDir = options.syncDirectory ?? syncDirectory;
  const writeJson = options.writePrivateJson ?? writePrivateJson;

  if (args.length !== 0) {
    process.stderr.write("restore-workers-once: usage: node run.mjs (no arguments)\n");
    return EXIT_CODES.USAGE;
  }

  // Consume before reading approval.json or launching anything.
  // mkdir is atomic across concurrent processes and the directory is never removed.
  const claimDir = join(scriptDir, CLAIM_NAME);
  try {
    mkdirSync(claimDir, { mode: 0o700 });
  } catch (error) {
    if (error?.code === "EEXIST") {
      process.stderr.write("restore-workers-once: approval already consumed\n");
      return EXIT_CODES.CONSUMED;
    }
    process.stderr.write("restore-workers-once: could not create consumption marker\n");
    return EXIT_CODES.IO;
  }
  const startedAt = new Date(now()).toISOString();
  const verify = {
    attempted: false,
    exitCode: null,
    requiredPassed: null,
    requiredTotal: null,
    failureCount: null,
    gapCount: null,
    passed: false,
  };
  let status = "failed";
  let reason = "unexpected_error";
  let exitCode = EXIT_CODES.IO;

  try {
    try {
      syncDir(scriptDir);
    } catch {
      fail("claim_fsync_failed", EXIT_CODES.IO);
    }
    try {
      writeJson(join(claimDir, ATTEMPT_NAME), {
        tool: "restore-workers-once",
        version: 1,
        startedAt,
        pid: process.pid,
      });
    } catch {
      fail("attempt_write_failed", EXIT_CODES.IO);
    }

    checkTrustedDirectory(scriptDir);
    const approval = loadApproval(scriptDir);

    if (now() >= approval.expiresAtMs) fail("approval_expired");

    const scriptPath = resolveVerifyScript(approval.rcRoot);
    const actualSha256 = sha256File(scriptPath);
    if (actualSha256 !== EXPECTED_VERIFY_SHA256) fail("verify_sha_mismatch");

    // Hashing can take time. Re-check expiry immediately before the fixed launch.
    if (now() >= approval.expiresAtMs) fail("approval_expired");

    await runVerifyCommand(approval, scriptPath, run, env, verify);

    status = "verified";
    reason = "workers_fixture_passed";
    exitCode = EXIT_CODES.OK;
  } catch (error) {
    if (error instanceof Stop) {
      exitCode = error.exitCode;
      reason = error.reason;
    } else {
      exitCode = EXIT_CODES.IO;
      reason = "unexpected_error";
    }
    status = "failed";
    verify.passed = false;
  }

  const finishedAt = new Date(now()).toISOString();
  let recorded = true;
  try {
    writeJson(join(claimDir, RESULT_NAME), {
      tool: "restore-workers-once",
      version: 1,
      status,
      reason,
      startedAt,
      finishedAt,
      verify,
    });
    syncDir(claimDir);
  } catch {
    recorded = false;
  }
  if (!recorded) {
    process.stderr.write(
      "restore-workers-once: result record failed; manual verification required\n",
    );
    exitCode = EXIT_CODES.IO;
  } else if (status === "verified") {
    process.stdout.write("WORKERS_RESTORE_REHEARSAL_OK\n");
  } else {
    process.stderr.write(`restore-workers-once: failed (${reason})\n`);
  }

  return exitCode;
}

function isMainModule() {
  if (typeof import.meta.main === "boolean") return import.meta.main;
  try {
    return process.argv[1] !== undefined && realpathSync(process.argv[1]) === realpathSync(MODULE_PATH);
  } catch {
    return false;
  }
}

if (isMainModule()) {
  const invokedPath = process.argv[1] ? resolve(process.argv[1]) : "";
  let symlinkEntry = false;
  if (invokedPath !== "") {
    try {
      symlinkEntry = lstatSync(invokedPath).isSymbolicLink();
    } catch {
      symlinkEntry = false;
    }
  }
  if (symlinkEntry) {
    process.stderr.write("restore-workers-once: symlinked entrypoint is not allowed\n");
    process.exitCode = EXIT_CODES.USAGE;
  } else {
    process.exitCode = await runRestoreWorkersOnce({
      scriptDir: SCRIPT_DIR,
      args: process.argv.slice(2),
    });
  }
}
