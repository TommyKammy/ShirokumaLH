#!/usr/bin/env node
// Regression tests for the 3C acceptance matrix hook wrapper.
// These tests never start engines, edges or other services.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdtempSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  PROBE_PATH,
  buildProbeEnv,
  parseQualifiedTable,
  redactSecrets,
  secretValues,
  selectPython,
  validateHookEnv,
  validateLoopbackUrl,
} from "./stage3c-matrix.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const HOOK = join(ROOT, "scripts", "stage3c-matrix.mjs");

function baseEnv(overrides = {}) {
  return {
    LH_URL: "http://127.0.0.1:8948",
    LH_TARGET: "native",
    LH_PAT: "pat-secret-A",
    LH_PAT2: "pat-secret-B",
    LH_ADMIN_TOKEN: "admin-secret-C",
    LH_TABLE: "S3C_DB.S.SHARED",
    ...overrides,
  };
}

test("hook is executable and documents the environment contract without starting services", () => {
  const mode = statSync(HOOK).mode;
  assert.ok((mode & 0o111) !== 0, "stage3c-matrix.mjs must be executable");
  assert.ok(existsSync(PROBE_PATH));
  const res = spawnSync(process.execPath, [HOOK, "--help"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(res.status, 0);
  for (const token of [
    "LH_URL", "LH_TARGET", "LH_PAT", "LH_PAT2", "LH_ADMIN_TOKEN", "LH_TABLE",
    "LH_USER_A_TOKEN", "LH_ROLE_A", "SHIROKUMA_TEST_PYTHON",
  ]) {
    assert.match(res.stdout, new RegExp(token));
  }
});

test("loopback URL and qualified table validation reject unsafe inputs", () => {
  assert.equal(validateLoopbackUrl("http://127.0.0.1:8948"), "http://127.0.0.1:8948");
  assert.equal(validateLoopbackUrl("http://localhost:8949/"), "http://localhost:8949");
  assert.equal(validateLoopbackUrl("http://[::1]:8950"), "http://[::1]:8950");
  for (const bad of [
    "https://localhost:8948", "http://example.com:8948", "http://user:pass@localhost:8948",
    "http://localhost:8948/path", "http://localhost:8948?x=1", "http://localhost:8948#x", "",
  ]) {
    assert.throws(() => validateLoopbackUrl(bad), /LH_URL/);
  }
  const table = parseQualifiedTable("S3C_DB.S.SHARED");
  assert.equal(table.database, "S3C_DB");
  assert.equal(table.schema, "S");
  assert.equal(table.object, "SHARED");
  assert.equal(table.records, "S3C_DB.S.RECORDS");
  assert.equal(table.types, "S3C_DB.S.TYPES");
  for (const bad of [
    "S3C_DB.S", "S3C_DB.S.shared", "S3C_DB.S.SHARED; DROP TABLE x",
    "S3C_DB.S.A.B", "", "S3C_DB..SHARED",
  ]) {
    assert.throws(() => parseQualifiedTable(bad), /LH_TABLE/);
  }
});

test("hook environment validation rejects missing, duplicate and unsafe values", () => {
  const valid = validateHookEnv(baseEnv({
    LH_USER_A_TOKEN: "user-a-secret", LH_ROLE_A: "S3C_ROLE_A",
  }));
  assert.equal(valid.url, "http://127.0.0.1:8948");
  assert.equal(valid.target, "native");
  assert.equal(valid.table.qualified, "S3C_DB.S.SHARED");
  assert.equal(valid.userAToken, "user-a-secret");
  assert.equal(valid.roleA, "S3C_ROLE_A");
  assert.deepEqual(secretValues(baseEnv({ LH_USER_A_TOKEN: "user-a-secret" })), [
    "pat-secret-A", "pat-secret-B", "admin-secret-C", "user-a-secret",
  ]);
  assert.throws(() => validateHookEnv(baseEnv({ LH_TARGET: "cloudflare" })), /LH_TARGET/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_PAT: "pat-secret-A", LH_PAT2: "pat-secret-A" })),
    /distinct/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_PAT: "bad token" })), /LH_PAT/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_ROLE_A: "lower" })), /LH_ROLE_A/);
  assert.throws(() => validateHookEnv(baseEnv({ LH_USER_A_TOKEN: "" })), /LH_USER_A_TOKEN/);
  const missing = baseEnv();
  delete missing.LH_PAT;
  assert.throws(() => validateHookEnv(missing), /LH_PAT/);
});

test("redaction removes secrets and bearer tokens, including overlapping values", () => {
  const out = redactSecrets(
    "a=SECRET_LONG b=SECRET header=Bearer abc.DEF-123 tail",
    ["SECRET", "SECRET_LONG"],
  );
  assert.equal(out.includes("SECRET_LONG"), false);
  assert.equal(out.includes("SECRET"), false);
  assert.equal(out.includes("abc.DEF-123"), false);
  assert.match(out, /Bearer \[redacted\]/);
  assert.ok(out.endsWith("tail"));
});

test("probe environment is sanitized and excludes internal secrets and unknown variables", () => {
  const parent = {
    PATH: "/usr/bin:/bin",
    HOME: "/tmp/home",
    GOCACHE: "/tmp/go-cache",
    SETUP_TOKEN: "internal-setup",
    BETTER_AUTH_SECRET: "internal-auth",
    LH3C_SETUP_TOKEN: "internal-lh3c",
    LEAK_ME: "leak",
    SHIROKUMA_TEST_PYTHON: "/some/python",
    LH_URL: "http://old.invalid",
  };
  const values = validateHookEnv(baseEnv({ LH_USER_A_TOKEN: "user-a-secret", LH_ROLE_A: "ROLE_A" }));
  const env = buildProbeEnv(parent, values);
  assert.equal(env.PATH, "/usr/bin:/bin");
  assert.equal(env.HOME, "/tmp/home");
  assert.equal(env.GOCACHE, "/tmp/go-cache");
  assert.equal(env.PYTHONPATH, join(ROOT, "clients", "python"));
  assert.equal(env.PYTHONDONTWRITEBYTECODE, "1");
  assert.equal(env.GOPROXY, "off");
  assert.equal(env.GOSUMDB, "off");
  assert.equal(env.GOTOOLCHAIN, "local");
  assert.equal(env.LH_URL, "http://127.0.0.1:8948");
  assert.equal(env.LH_TARGET, "native");
  assert.equal(env.LH_PAT, "pat-secret-A");
  assert.equal(env.LH_PAT2, "pat-secret-B");
  assert.equal(env.LH_ADMIN_TOKEN, "admin-secret-C");
  assert.equal(env.LH_TABLE, "S3C_DB.S.SHARED");
  assert.equal(env.LH_USER_A_TOKEN, "user-a-secret");
  assert.equal(env.LH_ROLE_A, "ROLE_A");
  for (const key of [
    "SETUP_TOKEN", "BETTER_AUTH_SECRET", "LH3C_SETUP_TOKEN", "LEAK_ME",
    "SHIROKUMA_TEST_PYTHON",
  ]) {
    assert.equal(Object.hasOwn(env, key), false, key);
  }
  const minimal = buildProbeEnv(parent, validateHookEnv(baseEnv()));
  assert.equal(Object.hasOwn(minimal, "LH_USER_A_TOKEN"), false);
  assert.equal(Object.hasOwn(minimal, "LH_ROLE_A"), false);
  assert.equal(parent.LH_URL, "http://old.invalid");
});

test("test Python is selected from SHIROKUMA_TEST_PYTHON without a fixed tmp path", () => {
  const unset = { PATH: "/usr/bin:/bin" };
  assert.equal(selectPython(unset), "python3");
  const temp = mkdtempSync(join(tmpdir(), "lh3c-matrix-test-"));
  try {
    const exe = join(temp, "python-fake");
    writeFileSync(exe, "#!/bin/sh\nexit 0\n");
    chmodSync(exe, 0o755);
    assert.equal(selectPython({ SHIROKUMA_TEST_PYTHON: exe }), exe);
    assert.throws(() => selectPython({ SHIROKUMA_TEST_PYTHON: join(temp, "missing") }), /not a file/);
    const plain = join(temp, "plain");
    writeFileSync(plain, "#!/bin/sh\nexit 0\n");
    chmodSync(plain, 0o644);
    assert.throws(() => selectPython({ SHIROKUMA_TEST_PYTHON: plain }), /not executable/);
    assert.throws(() => selectPython({ SHIROKUMA_TEST_PYTHON: "" }), /non-empty/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("hook preflight failure reports FAIL and 未実施 without leaking secrets", () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-matrix-preflight-"));
  try {
    const res = spawnSync(process.execPath, [HOOK], {
      cwd: ROOT,
      env: {
        PATH: process.env.PATH ?? "/usr/bin:/bin",
        LH_URL: "http://127.0.0.1:8948",
        LH_TARGET: "native",
        LH_PAT: "pat-secret-A",
        LH_PAT2: "pat-secret-B",
        LH_ADMIN_TOKEN: "admin-secret-C",
        LH_TABLE: "bad.table",
      },
      encoding: "utf8",
    });
    assert.equal(res.status, 2);
    assert.match(res.stdout, /verdict: FAIL \(preflight\)/);
    assert.match(res.stdout, /not-established: all phases/);
    assert.match(res.stdout, /未実施:/);
    assert.equal(res.stdout.includes("pat-secret-A"), false);
    assert.equal(res.stdout.includes("admin-secret-C"), false);
    const missing = spawnSync(process.execPath, [HOOK], {
      cwd: ROOT,
      env: { PATH: process.env.PATH ?? "/usr/bin:/bin" },
      encoding: "utf8",
    });
    assert.equal(missing.status, 2);
    assert.match(missing.stdout, /verdict: FAIL \(preflight\)/);
    assert.match(missing.stdout, /未実施:/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("hook passes only the documented child environment, relays PASS, and redacts secrets", () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-matrix-fake-py-"));
  try {
    const fake = join(temp, "fake-python.sh");
    writeFileSync(fake, [
      "#!/bin/sh",
      "set -eu",
      "echo \"URL=$LH_URL\"",
      "echo \"TARGET=$LH_TARGET\"",
      "echo \"TABLE=$LH_TABLE\"",
      "echo \"PAT=$LH_PAT\"",
      "echo \"PAT2=$LH_PAT2\"",
      "echo \"ADMIN=$LH_ADMIN_TOKEN\"",
      "echo \"USERA=$LH_USER_A_TOKEN\"",
      "echo \"ROLEA=$LH_ROLE_A\"",
      "echo \"SETUP=${SETUP_TOKEN-unset}\"",
      "echo \"AUTH=${BETTER_AUTH_SECRET-unset}\"",
      "echo \"LEAK=${LEAK_ME-unset}\"",
      "echo \"HEADER=Bearer fake-bearer-token\"",
      "echo \"verdict: PASS\"",
      "",
    ].join("\n"));
    chmodSync(fake, 0o755);
    const res = spawnSync(process.execPath, [HOOK], {
      cwd: ROOT,
      encoding: "utf8",
      env: {
        PATH: process.env.PATH ?? "/usr/bin:/bin",
        HOME: "/tmp/fake-home",
        LH_URL: "http://127.0.0.1:8948",
        LH_TARGET: "workers",
        LH_PAT: "pat-secret-A",
        LH_PAT2: "pat-secret-B",
        LH_ADMIN_TOKEN: "admin-secret-C",
        LH_TABLE: "S3C_DB.S.SHARED",
        LH_USER_A_TOKEN: "user-a-secret-D",
        LH_ROLE_A: "S3C_ROLE_A",
        SHIROKUMA_TEST_PYTHON: fake,
        SETUP_TOKEN: "internal-setup-E",
        BETTER_AUTH_SECRET: "internal-auth-F",
        LEAK_ME: "leak-G",
      },
    });
    assert.equal(res.status, 0, res.stderr);
    assert.match(res.stdout, /URL=http:\/\/127\.0\.0\.1:8948/);
    assert.match(res.stdout, /TARGET=workers/);
    assert.match(res.stdout, /TABLE=S3C_DB\.S\.SHARED/);
    assert.match(res.stdout, /ROLEA=S3C_ROLE_A/);
    assert.match(res.stdout, /PAT=\[redacted\]/);
    assert.match(res.stdout, /PAT2=\[redacted\]/);
    assert.match(res.stdout, /ADMIN=\[redacted\]/);
    assert.match(res.stdout, /USERA=\[redacted\]/);
    assert.match(res.stdout, /HEADER=Bearer \[redacted\]/);
    assert.match(res.stdout, /SETUP=unset/);
    assert.match(res.stdout, /AUTH=unset/);
    assert.match(res.stdout, /LEAK=unset/);
    for (const secret of [
      "pat-secret-A", "pat-secret-B", "admin-secret-C", "user-a-secret-D",
      "internal-setup-E", "internal-auth-F", "leak-G", "fake-bearer-token",
    ]) {
      assert.equal(res.stdout.includes(secret), false, secret);
    }
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("hook never treats a missing PASS verdict or nonzero exit as success", () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-matrix-fake-fail-"));
  try {
    const noVerdict = join(temp, "no-verdict.sh");
    writeFileSync(noVerdict, "#!/bin/sh\necho done\nexit 0\n");
    chmodSync(noVerdict, 0o755);
    const envBase = {
      PATH: process.env.PATH ?? "/usr/bin:/bin",
      LH_URL: "http://127.0.0.1:8948",
      LH_TARGET: "native",
      LH_PAT: "pat-secret-A",
      LH_PAT2: "pat-secret-B",
      LH_ADMIN_TOKEN: "admin-secret-C",
      LH_TABLE: "S3C_DB.S.SHARED",
    };
    const noPass = spawnSync(process.execPath, [HOOK], {
      cwd: ROOT, encoding: "utf8",
      env: { ...envBase, SHIROKUMA_TEST_PYTHON: noVerdict },
    });
    assert.notEqual(noPass.status, 0);
    assert.match(noPass.stderr, /without a PASS verdict/);

    const failing = join(temp, "failing.sh");
    writeFileSync(failing, [
      "#!/bin/sh",
      "echo \"verdict: FAIL\"",
      "echo \"token=$LH_PAT\"",
      "echo \"bad bearer: Bearer tok-123\" >&2",
      "exit 7",
      "",
    ].join("\n"));
    chmodSync(failing, 0o755);
    const failed = spawnSync(process.execPath, [HOOK], {
      cwd: ROOT, encoding: "utf8",
      env: { ...envBase, SHIROKUMA_TEST_PYTHON: failing },
    });
    assert.equal(failed.status, 7);
    assert.equal(failed.stdout.includes("pat-secret-A"), false);
    assert.equal(failed.stderr.includes("tok-123"), false);
    assert.match(failed.stderr, /Bearer \[redacted\]/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});
