#!/usr/bin/env node
// Regression tests for entrypoint detection when scripts are invoked through a
// symlink (for example macOS /tmp -> /private/tmp). These tests never start
// the engine, edges or mock services.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const LIVE_SCRIPT = join(ROOT, "scripts", "stage3c-live.mjs");
const RESTORE_SCRIPT = join(ROOT, "scripts", "stage3b-restore-verify.mjs");

function cleanEnv() {
  const env = { ...process.env };
  for (const key of [
    "LH3C_SETUP_TOKEN",
    "LH3C_NATIVE_URL",
    "LH3C_WORKERS_URL",
    "SHIROKUMA_3C_HOOK",
  ]) {
    delete env[key];
  }
  return env;
}

function withSymlinkRoot(fn) {
  const temp = mkdtempSync(join(tmpdir(), "shirokuma-3d-entry-"));
  const linkedRoot = join(temp, "linked");
  try {
    symlinkSync(ROOT, linkedRoot, process.platform === "win32" ? "junction" : "dir");
    return fn({ temp, linkedRoot });
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

test("3C entry runs through a symlink and reports missing required variables as exit 2", () => {
  withSymlinkRoot(({ linkedRoot }) => {
    const direct = spawnSync(process.execPath, [LIVE_SCRIPT], {
      cwd: ROOT,
      env: cleanEnv(),
      encoding: "utf8",
    });
    assert.equal(direct.status, 2, direct.stderr);
    assert.match(direct.stderr, /LH3C_SETUP_TOKEN/);

    const viaLink = spawnSync(
      process.execPath,
      [join(linkedRoot, "scripts", "stage3c-live.mjs")],
      { cwd: ROOT, env: cleanEnv(), encoding: "utf8" },
    );
    assert.equal(viaLink.status, 2, viaLink.stderr);
    assert.match(viaLink.stderr, /LH3C_SETUP_TOKEN/);
  });
});

test("3B entry rejects invalid or missing --only early as exit 2 through direct and symlink paths", () => {
  withSymlinkRoot(({ temp, linkedRoot }) => {
    const env = {
      ...cleanEnv(),
      TMPDIR: join(temp, "missing-tmp"),
      TMP: join(temp, "missing-tmp"),
      TEMP: join(temp, "missing-tmp"),
    };
    for (const script of [RESTORE_SCRIPT, join(linkedRoot, "scripts", "stage3b-restore-verify.mjs")]) {
      for (const args of [["--only", "invalid"], ["--only"], ["--keep", "--only"]]) {
        const result = spawnSync(process.execPath, [script, ...args], {
          cwd: ROOT,
          env,
          encoding: "utf8",
        });
        assert.equal(result.status, 2, `${script} ${args.join(" ")}\n${result.stderr}`);
        assert.match(result.stderr, /usage: node scripts\/stage3b-restore-verify\.mjs/);
        assert.equal(result.stdout, "");
      }
    }
  });
});

test("stdin module import tolerates process.argv[1] = '-' for both entry scripts", () => {
  withSymlinkRoot(({ linkedRoot }) => {
    const groups = [
      [LIVE_SCRIPT, RESTORE_SCRIPT],
      [
        join(linkedRoot, "scripts", "stage3c-live.mjs"),
        join(linkedRoot, "scripts", "stage3b-restore-verify.mjs"),
      ],
    ];
    for (const scripts of groups) {
      const source = [
        ...scripts.map((script) => `await import(${JSON.stringify(pathToFileURL(script).href)});`),
        "process.stdout.write(\"imported\\n\");",
        "",
      ].join("\n");
      const result = spawnSync(process.execPath, ["--input-type=module", "-"], {
        cwd: ROOT,
        env: cleanEnv(),
        encoding: "utf8",
        input: source,
      });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout, "imported\n");
    }
  });
});

test("importing the entry modules does not run main or validate CLI arguments", () => {
  withSymlinkRoot(({ temp, linkedRoot }) => {
    const probe = join(temp, "probe.mjs");
    writeFileSync(probe, [
      "const target = process.argv[2];",
      "process.argv = [process.execPath, process.argv[1], \"--only\", \"invalid\"];",
      "await import(target);",
      "process.stdout.write(\"imported\\n\");",
      "",
    ].join("\n"));
    for (const script of [
      LIVE_SCRIPT,
      join(linkedRoot, "scripts", "stage3c-live.mjs"),
      RESTORE_SCRIPT,
      join(linkedRoot, "scripts", "stage3b-restore-verify.mjs"),
    ]) {
      const result = spawnSync(process.execPath, [probe, pathToFileURL(script).href], {
        cwd: ROOT,
        env: cleanEnv(),
        encoding: "utf8",
      });
      assert.equal(result.status, 0, `${script}\n${result.stderr}`);
      assert.equal(result.stdout, "imported\n");
    }
  });
});
