#!/usr/bin/env node
// Regression tests for the local 3C live harness helpers and wrapper contract.
// These tests do not start the engine/edges and never touch real services.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  HOOK_ENV_KEYS,
  assertSqlIdentifier,
  buildHookEnv,
  cleanupSyntheticTarget,
  formatDecimal,
  makeRunTag,
  redactSecrets,
  runHook,
} from "./stage3c-live.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

test("run tags are unique safe uppercase SQL identifiers per target", () => {
  const a = makeRunTag("native", 1_800_000_000_000, "a1b2c3");
  const b = makeRunTag("workers", 1_800_000_000_000, "a1b2c3");
  assert.match(a, /^[A-Z][A-Z0-9_]*$/);
  assert.match(b, /^[A-Z][A-Z0-9_]*$/);
  assert.notEqual(a, b);
  assert.ok(a.endsWith("_NATIVE"));
  assert.ok(b.endsWith("_WORKERS"));
  assert.throws(() => makeRunTag("cloudflare"), /unknown target/);
  assert.throws(() => makeRunTag("native", 1, "../bad"), /invalid run suffix/);
});

test("synthetic SQL identifiers reject quotes, dots and lowercase", () => {
  assert.equal(assertSqlIdentifier("S3C_DB_ABC"), "S3C_DB_ABC");
  assert.throws(() => assertSqlIdentifier("db; DROP DATABASE x"));
  assert.throws(() => assertSqlIdentifier("DB.S.T"), /safe synthetic/);
  assert.throws(() => assertSqlIdentifier("lowercase"), /safe synthetic/);
});

test("decimal formatting preserves every digit and scale", () => {
  assert.equal(formatDecimal("123456789012345678901234567890", 10), "12345678901234567890.1234567890");
  assert.equal(formatDecimal("-12345", 4), "-1.2345");
  assert.equal(formatDecimal("5", 3), "0.005");
  assert.equal(formatDecimal("42", 0), "42");
  assert.throws(() => formatDecimal("1e3", 2));
  assert.throws(() => formatDecimal("12", -1));
});

test("secret redaction removes synthetic values and bearer credentials", () => {
  const text = "setup=SECRET_ONE pat=SECRET_TWO header=Bearer abc.DEF-123 tail";
  const out = redactSecrets(text, ["SECRET_ONE", "SECRET_TWO"]);
  assert.equal(out.includes("SECRET_ONE"), false);
  assert.equal(out.includes("SECRET_TWO"), false);
  assert.equal(out.includes("abc.DEF-123"), false);
  assert.match(out, /Bearer \[redacted\]/);
  assert.ok(out.endsWith("tail"));
});

test("hook environment contains only documented LH_* values and no internal run secrets", () => {
  const parent = {
    PATH: "/usr/bin:/bin",
    HOME: "/tmp/home",
    KEEP_ME: "yes",
    LH3C_SETUP_TOKEN: "internal-setup",
    SETUP_TOKEN: "leaked-setup",
    BETTER_AUTH_SECRET: "internal-auth",
    LH_URL: "http://old.invalid",
  };
  const vars = {
    url: "http://localhost:8948",
    target: "native",
    pat: "synthetic-pat-a",
    pat2: "synthetic-pat-b",
    adminToken: "synthetic-admin",
    table: "S3C_DB.S.SHARED",
    roleA: "S3C_ROLE_A",
    roleB: "S3C_ROLE_B",
    userAToken: "synthetic-user-a",
  };
  const env = buildHookEnv(parent, vars);
  assert.equal(env.PATH, "/usr/bin:/bin");
  assert.equal(env.KEEP_ME, "yes");
  assert.equal(env.LH_URL, vars.url);
  assert.equal(env.LH_TARGET, "native");
  assert.equal(env.LH_PAT, vars.pat);
  assert.equal(env.LH_PAT2, vars.pat2);
  assert.equal(env.LH_ADMIN_TOKEN, vars.adminToken);
  assert.equal(env.LH_TABLE, vars.table);
  assert.equal(env.LH_ROLE_A, vars.roleA);
  assert.equal(env.LH_ROLE_B, vars.roleB);
  assert.equal(env.LH_USER_A_TOKEN, vars.userAToken);
  for (const key of HOOK_ENV_KEYS) assert.ok(Object.hasOwn(env, key));
  assert.equal(Object.hasOwn(env, "LH3C_SETUP_TOKEN"), false);
  assert.equal(Object.hasOwn(env, "SETUP_TOKEN"), false);
  assert.equal(Object.hasOwn(env, "BETTER_AUTH_SECRET"), false);
  assert.equal(parent.LH_URL, "http://old.invalid");
  assert.equal(parent.LH3C_SETUP_TOKEN, "internal-setup");
  assert.throws(() => buildHookEnv(parent, { ...vars, target: "other" }), /unknown hook target/);
  assert.throws(() => buildHookEnv(parent, { ...vars, pat: "" }), /missing hook value/);
  assert.throws(() => buildHookEnv(parent, { ...vars, roleA: "" }), /missing hook value/);
  assert.throws(() => buildHookEnv(parent, { ...vars, userAToken: "" }), /missing hook value/);
});

test("hook command receives LH_URL, LH_TARGET, LH_PAT, LH_PAT2, LH_ADMIN_TOKEN, LH_TABLE, LH_ROLE_A, LH_ROLE_B and LH_USER_A_TOKEN", async () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-hook-test-"));
  try {
    const outFile = join(temp, "hook-env.txt");
    const hook = join(temp, "hook.sh");
    writeFileSync(hook, [
      "#!/bin/sh",
      "set -eu",
      "printf '%s\\n' \"$LH_URL\" \"$LH_TARGET\" \"$LH_PAT\" \"$LH_PAT2\" \"$LH_ADMIN_TOKEN\" \"$LH_TABLE\" \"$LH_ROLE_A\" \"$LH_ROLE_B\" \"$LH_USER_A_TOKEN\" > \"$LH_TEST_OUT\"",
      "",
    ].join("\n"));
    chmodSync(hook, 0o755);
    const parent = { PATH: process.env.PATH ?? "/usr/bin:/bin", LH_TEST_OUT: outFile, LH3C_SETUP_TOKEN: "must-not-leak", SETUP_TOKEN: "must-not-leak" };
    const result = await runHook(hook, {
      url: "http://localhost:8948",
      target: "native",
      pat: "pat-a",
      pat2: "pat-b",
      adminToken: "admin-token",
      table: "S3C_DB.S.SHARED",
      roleA: "S3C_ROLE_A",
      roleB: "S3C_ROLE_B",
      userAToken: "user-a-token",
    }, parent);
    assert.deepEqual(result, { skipped: false, status: 0 });
    const lines = readFileSync(outFile, "utf8").trimEnd().split("\n");
    assert.deepEqual(lines, [
      "http://localhost:8948",
      "native",
      "pat-a",
      "pat-b",
      "admin-token",
      "S3C_DB.S.SHARED",
      "S3C_ROLE_A",
      "S3C_ROLE_B",
      "user-a-token",
    ]);
    assert.equal((await runHook(undefined, {}, parent)).skipped, true);
    assert.equal((await runHook("", {}, parent)).skipped, true);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("long-running hook is awaited asynchronously without blocking timers and finishes before returning", async () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-hook-long-"));
  try {
    const outFile = join(temp, "done.txt");
    const hook = join(temp, "long.sh");
    writeFileSync(hook, [
      "#!/bin/sh",
      "set -eu",
      "sleep 0.3",
      "printf done > \"$LH_TEST_OUT\"",
      "",
    ].join("\n"));
    chmodSync(hook, 0o755);
    const parent = { PATH: process.env.PATH ?? "/usr/bin:/bin", LH_TEST_OUT: outFile };
    const vars = {
      url: "http://localhost:8948",
      target: "workers",
      pat: "p1",
      pat2: "p2",
      adminToken: "a",
      table: "DB.S.T",
      roleA: "R_A",
      roleB: "R_B",
      userAToken: "u-a",
    };
    let timerFired = false;
    const timer = setTimeout(() => { timerFired = true; }, 50);
    const started = Date.now();
    const pending = runHook(hook, vars, parent);
    assert.equal(typeof pending?.then, "function");
    const result = await pending;
    clearTimeout(timer);
    assert.deepEqual(result, { skipped: false, status: 0 });
    assert.equal(timerFired, true, "event loop must remain free while the hook runs");
    assert.ok(Date.now() - started >= 250, "runHook must wait for the hook process to finish");
    assert.equal(readFileSync(outFile, "utf8"), "done");
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("hook failures and invalid paths are reported", async () => {
  const temp = mkdtempSync(join(tmpdir(), "lh3c-hook-fail-"));
  try {
    const failing = join(temp, "fail.sh");
    writeFileSync(failing, "#!/bin/sh\nexit 7\n");
    chmodSync(failing, 0o755);
    const vars = {
      url: "http://localhost:8948",
      target: "workers",
      pat: "p1",
      pat2: "p2",
      adminToken: "a",
      table: "DB.S.T",
      roleA: "R_A",
      roleB: "R_B",
      userAToken: "u-a",
    };
    await assert.rejects(runHook(failing, vars, { PATH: process.env.PATH ?? "/usr/bin:/bin" }), /status 7/);
    const plain = join(temp, "plain.sh");
    writeFileSync(plain, "#!/bin/sh\nexit 0\n");
    await assert.rejects(runHook(plain, vars, { PATH: process.env.PATH ?? "/usr/bin:/bin" }), /not executable/);
    await assert.rejects(runHook(join(temp, "missing.sh"), vars, {}), /not a file/);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test("cleanup continues to every object when one write fails and does not auto-retry writes", async () => {
  const calls = [];
  const request = async (_base, _token, sql) => {
    calls.push(sql);
    if (sql === "DROP DATABASE S3C_DB_TEST") throw new Error("fetch failed");
    return { status: 200, body: null };
  };
  const result = await cleanupSyntheticTarget({
    base: "http://localhost:8948",
    adminToken: "synthetic-admin",
    database: "S3C_DB_TEST",
    warehouse: "S3C_WH_TEST",
    createdDatabase: true,
    createdWarehouse: true,
    secrets: ["synthetic-admin"],
    request,
  });
  assert.deepEqual(calls, ["DROP DATABASE S3C_DB_TEST", "DROP WAREHOUSE S3C_WH_TEST"]);
  assert.equal(result.attempted, 2);
  assert.equal(result.notes.length, 1);
  assert.match(result.notes[0], /DROP DATABASE S3C_DB_TEST failed: fetch failed/);
});

test("shell wrapper exposes --prebuilt, isolated mode, hook and child env contract in help without starting services", () => {
  const help = spawnSync("bash", ["scripts/stage3c-live.sh", "--help"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /--prebuilt/);
  assert.match(help.stdout, /SHIROKUMA_3C_ISOLATED=1/);
  assert.match(help.stdout, /localhost:38181\/catalog/);
  assert.match(help.stdout, /localhost:38333/);
  assert.match(help.stdout, /SHIROKUMA_3C_HOOK/);
  assert.match(help.stdout, /LH_URL/);
  assert.match(help.stdout, /LH_TARGET/);
  assert.match(help.stdout, /LH_PAT2/);
  assert.match(help.stdout, /LH_ADMIN_TOKEN/);
  assert.match(help.stdout, /LH_TABLE/);
  assert.match(help.stdout, /LH_ROLE_A/);
  assert.match(help.stdout, /LH_ROLE_B/);
  assert.match(help.stdout, /LH_USER_A_TOKEN/);
  const bad = spawnSync("bash", ["scripts/stage3c-live.sh", "--unknown"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(bad.status, 2);
  assert.match(bad.stderr, /unknown argument/);
  const badIsolated = spawnSync("bash", ["scripts/stage3c-live.sh", "--prebuilt"], {
    cwd: ROOT,
    encoding: "utf8",
    env: { ...process.env, SHIROKUMA_3C_ISOLATED: "2" },
  });
  assert.equal(badIsolated.status, 2);
  assert.match(badIsolated.stderr, /invalid SHIROKUMA_3C_ISOLATED/);
  const missingHook = spawnSync("bash", ["scripts/stage3c-live.sh", "--prebuilt"], {
    cwd: ROOT,
    encoding: "utf8",
    env: { ...process.env, SHIROKUMA_3C_HOOK: "/nonexistent/lh3c-hook" },
  });
  assert.equal(missingHook.status, 1);
  assert.match(missingHook.stderr, /SHIROKUMA_3C_HOOK must be an executable file/);
});
