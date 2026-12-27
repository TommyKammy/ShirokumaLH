#!/usr/bin/env node
// Local Native restore once. Node.js standard library only.
// The directory containing this file is the approval/consumption directory.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  closeSync,
  fsyncSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  realpathSync,
  statSync,
  writeSync,
} from "node:fs";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const MODULE_PATH = fileURLToPath(import.meta.url);
const SCRIPT_DIR = dirname(MODULE_PATH);
const APPROVAL_NAME = "approval.json";
const CLAIM_NAME = ".restore-once-consumed";
const ATTEMPT_NAME = "attempt.json";
const RESULT_NAME = "result.json";
const PROJECT_RE = /^lh-[0-9a-f]{20}$/;
const CONTEXT_RE = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,254}$/;
const SHA256_RE = /^[0-9a-fA-F]{64}$/;
const ISO_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,3})?(?:Z|[+-]\d{2}:\d{2})$/;
const APPROVAL_KEYS = ["archive", "context", "expiresAt", "key", "sha256", "source", "stack", "target"];

export const EXIT_CODES = Object.freeze({
  OK: 0,
  USAGE: 64,
  APPROVAL: 65,
  RESTORE: 70,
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

  for (const field of ["stack", "source", "target", "archive", "key"]) {
    if (
      typeof value[field] !== "string" ||
      value[field].length === 0 ||
      value[field].length > 4096 ||
      value[field].includes("\0") ||
      !isAbsolute(value[field])
    ) {
      fail("approval_invalid");
    }
  }
  if (typeof value.sha256 !== "string" || !SHA256_RE.test(value.sha256)) fail("approval_invalid");
  if (
    typeof value.context !== "string" ||
    !CONTEXT_RE.test(value.context) ||
    value.context.toLowerCase() === "default"
  ) {
    fail("approval_invalid");
  }
  if (typeof value.expiresAt !== "string" || !ISO_RE.test(value.expiresAt)) fail("approval_invalid");
  const expiresAtMs = Date.parse(value.expiresAt);
  if (!Number.isFinite(expiresAtMs)) fail("approval_invalid");
  if (resolve(value.source) === resolve(value.target)) fail("approval_invalid");

  return {
    stack: value.stack,
    source: value.source,
    target: value.target,
    archive: value.archive,
    key: value.key,
    sha256: value.sha256.toLowerCase(),
    context: value.context,
    expiresAt: value.expiresAt,
    expiresAtMs,
  };
}

function checkStack(stack) {
  let info;
  try {
    info = lstatSync(stack);
  } catch {
    fail("stack_invalid");
  }
  if (info.isSymbolicLink() || !info.isFile()) fail("stack_invalid");
}

function checkTargetAbsent(target) {
  let exists = false;
  try {
    lstatSync(target);
    exists = true;
  } catch (error) {
    if (error?.code !== "ENOENT") fail("target_invalid");
  }
  if (exists) fail("target_exists");
  let parent;
  try {
    parent = statSync(dirname(target));
  } catch {
    fail("target_parent_invalid");
  }
  if (!parent.isDirectory()) fail("target_parent_invalid");
}

function checkArchive(archive) {
  let info;
  try {
    info = lstatSync(archive);
  } catch {
    fail("archive_invalid");
  }
  if (info.isSymbolicLink() || !info.isFile()) fail("archive_invalid");
}

function checkKey(key) {
  let info;
  try {
    info = lstatSync(key);
  } catch {
    fail("key_invalid");
  }
  if (info.isSymbolicLink() || !info.isFile()) fail("key_invalid");
  if ((info.mode & 0o077) !== 0 || (info.mode & 0o400) === 0) fail("key_mode");
}

function readProjectId(dir, missingReason, invalidReason, exitCode) {
  let dirInfo;
  try {
    dirInfo = lstatSync(dir);
  } catch {
    fail(missingReason, exitCode);
  }
  if (dirInfo.isSymbolicLink() || !dirInfo.isDirectory()) fail(invalidReason, exitCode);

  const file = join(dir, "project");
  let info;
  try {
    info = lstatSync(file);
  } catch {
    fail(missingReason, exitCode);
  }
  if (info.isSymbolicLink() || !info.isFile() || info.size > 128) fail(invalidReason, exitCode);
  let raw;
  try {
    raw = readFileSync(file, "utf8").trim();
  } catch {
    fail(invalidReason, exitCode);
  }
  if (!PROJECT_RE.test(raw)) fail(invalidReason, exitCode);
  return raw;
}

function sha256File(path) {
  const hash = createHash("sha256");
  let fd;
  try {
    fd = openSync(path, "r");
  } catch {
    fail("archive_invalid");
  }
  try {
    const buffer = Buffer.allocUnsafe(1024 * 1024);
    for (;;) {
      let count;
      try {
        count = readSync(fd, buffer, 0, buffer.length, null);
      } catch {
        fail("archive_invalid");
      }
      if (count === 0) break;
      hash.update(buffer.subarray(0, count));
    }
  } finally {
    try {
      closeSync(fd);
    } catch {
      // Ignore close errors after reading the archive.
    }
  }
  return hash.digest("hex");
}

function runDockerCapture(spawn, args, env, failureReason) {
  let result;
  try {
    result = spawn("docker", args, {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
      env,
      maxBuffer: 4 * 1024 * 1024,
    });
  } catch {
    fail("docker_unavailable");
  }
  if (!result || result.error) fail("docker_unavailable");
  if (result.status !== 0) fail(failureReason);
  return typeof result.stdout === "string" ? result.stdout.trim() : "";
}

function checkDockerContext(approval, spawn, env) {
  // Never rewrite the Docker environment for this wrapper or for stack.mjs.
  // Refuse ambient overrides that could bypass the approved context instead.
  for (const name of ["DOCKER_HOST", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"]) {
    if (typeof env?.[name] === "string" && env[name] !== "") fail("docker_env_conflict");
  }
  if (
    typeof env?.DOCKER_CONTEXT === "string" &&
    env.DOCKER_CONTEXT !== "" &&
    env.DOCKER_CONTEXT !== approval.context
  ) {
    fail("docker_context_mismatch");
  }

  const active = runDockerCapture(spawn, ["context", "show"], env, "docker_context_unavailable");
  if (active !== approval.context) fail("docker_context_mismatch");

  const inspected = runDockerCapture(
    spawn,
    ["--context", approval.context, "context", "inspect", "--format", "{{.Name}}", approval.context],
    env,
    "docker_context_unavailable",
  );
  if (inspected !== approval.context) fail("docker_context_invalid");
}

function checkSourceStopped(approval, sourceProject, spawn, env) {
  const running = runDockerCapture(
    spawn,
    [
      "--context",
      approval.context,
      "ps",
      "-q",
      "--filter",
      "label=com.docker.compose.project=" + sourceProject,
    ],
    env,
    "docker_source_check_failed",
  );
  if (running !== "") fail("source_running");
}

function runRestoreCommand(approval, spawn, restore, env) {
  restore.attempted = true;
  // Preserve the original environment, but pin only DOCKER_CONTEXT to the
  // approved value for the upstream stack.mjs process.
  const childEnv = { ...env, DOCKER_CONTEXT: approval.context };
  let result;
  try {
    // Only this fixed command form is executed; child output is ignored.
    result = spawn(
      process.execPath,
      [approval.stack, "restore", approval.target, approval.archive, approval.key],
      { stdio: "ignore", env: childEnv },
    );
  } catch {
    fail("restore_spawn_failed", EXIT_CODES.RESTORE);
  }
  if (!result || result.error) fail("restore_spawn_failed", EXIT_CODES.RESTORE);
  restore.exitCode = typeof result.status === "number" ? result.status : null;
  if (result.signal || result.status !== 0) fail("restore_failed", EXIT_CODES.RESTORE);
}

function verifyRestored(approval, sourceProject, restore) {
  let restoringAbsent = true;
  try {
    lstatSync(join(approval.target, "RESTORING"));
    restoringAbsent = false;
  } catch (error) {
    if (error?.code !== "ENOENT") restoringAbsent = false;
  }
  restore.restoringAbsent = restoringAbsent;

  let targetProject = null;
  let projectFailure = null;
  try {
    targetProject = readProjectId(
      approval.target,
      "project_missing",
      "project_invalid",
      EXIT_CODES.RESTORE,
    );
  } catch (error) {
    if (error instanceof Stop) projectFailure = error;
    else throw error;
  }
  restore.differentProject = targetProject !== null && targetProject !== sourceProject;

  if (!restoringAbsent) fail("restoring_present", EXIT_CODES.RESTORE);
  if (projectFailure) throw projectFailure;
  if (!restore.differentProject) fail("project_same", EXIT_CODES.RESTORE);
}

export function runRestoreOnce(options = {}) {
  const scriptDir = options.scriptDir ?? SCRIPT_DIR;
  const args = options.args ?? [];
  const now = options.now ?? Date.now;
  const spawn = options.spawnSync ?? spawnSync;
  const env = options.env ?? process.env;
  const syncDir = options.syncDirectory ?? syncDirectory;
  const writeJson = options.writePrivateJson ?? writePrivateJson;

  if (args.length !== 0) {
    process.stderr.write("restore-once: usage: node run.mjs (no arguments)\n");
    return EXIT_CODES.USAGE;
  }

  // Consume the approval before reading approval.json or touching Docker.
  // mkdir is atomic across concurrent processes and the directory is never removed.
  const claimDir = join(scriptDir, CLAIM_NAME);
  try {
    mkdirSync(claimDir, { mode: 0o700 });
  } catch (error) {
    if (error?.code === "EEXIST") {
      process.stderr.write("restore-once: approval already consumed\n");
      return EXIT_CODES.CONSUMED;
    }
    process.stderr.write("restore-once: could not create consumption marker\n");
    return EXIT_CODES.IO;
  }
  const startedAt = new Date(now()).toISOString();
  const restore = {
    attempted: false,
    exitCode: null,
    differentProject: null,
    restoringAbsent: null,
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
        tool: "restore-once",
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

    checkStack(approval.stack);
    const sourceProject = readProjectId(
      approval.source,
      "source_missing",
      "source_invalid",
      EXIT_CODES.APPROVAL,
    );
    checkTargetAbsent(approval.target);
    checkKey(approval.key);
    checkArchive(approval.archive);

    checkDockerContext(approval, spawn, env);

    const actualSha256 = sha256File(approval.archive);
    if (actualSha256 !== approval.sha256) fail("archive_sha_mismatch");

    // Hashing can take a long time. Re-check the source and the expiry
    // immediately before handing control to stack.mjs restore.
    checkSourceStopped(approval, sourceProject, spawn, env);
    if (now() >= approval.expiresAtMs) fail("approval_expired");

    runRestoreCommand(approval, spawn, restore, env);
    verifyRestored(approval, sourceProject, restore);

    status = "restored";
    reason = "restored_offline";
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
  }

  const finishedAt = new Date(now()).toISOString();
  let recorded = true;
  try {
    writeJson(join(claimDir, RESULT_NAME), {
      tool: "restore-once",
      version: 1,
      status,
      reason,
      startedAt,
      finishedAt,
      restore,
    });
    syncDir(claimDir);
  } catch {
    recorded = false;
  }
  if (!recorded) {
    process.stderr.write("restore-once: result record failed; manual verification required\n");
    exitCode = EXIT_CODES.IO;
  } else if (status === "restored") {
    process.stdout.write("RESTORED_OFFLINE\n");
  } else {
    process.stderr.write(`restore-once: failed (${reason})\n`);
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
    process.stderr.write("restore-once: symlinked entrypoint is not allowed\n");
    process.exitCode = EXIT_CODES.USAGE;
  } else {
    process.exitCode = runRestoreOnce({
      scriptDir: SCRIPT_DIR,
      args: process.argv.slice(2),
    });
  }
}
