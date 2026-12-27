import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { EXIT_CODES, runRestoreOnce } from "./run.mjs";

const RUN_SOURCE = fileURLToPath(new URL("./run.mjs", import.meta.url));
const CLAIM_NAME = ".restore-once-consumed";
const NOW_MS = Date.parse("2026-12-27T00:00:00.000Z");
const FUTURE = "2099-01-01T00:00:00.000Z";
const CONTEXT = "restore-dedicated";
const SOURCE_PROJECT = "lh-aaaaaaaaaaaaaaaaaaaa";
const TARGET_PROJECT = "lh-bbbbbbbbbbbbbbbbbbbb";
const KEY_MATERIAL = "DUMMY-KEY-MATERIAL-DO-NOT-PRINT";
const STACK_STDOUT_SECRET = "DUMMY-STACK-STDOUT-SECRET";
const STACK_STDERR_SECRET = "DUMMY-STACK-STDERR-SECRET";
const ARCHIVE_BYTES = Buffer.from("synthetic encrypted archive bytes");

function sha256(value) {
  return createHash("sha256").update(value).digest("hex");
}

function makeRoot(t) {
  const root = mkdtempSync(join(tmpdir(), "restore-once-test-"));
  chmodSync(root, 0o700);
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function makeFixture(t, options = {}) {
  const root = makeRoot(t);
  const trusted = join(root, "trusted");
  const source = join(root, "source");
  const target = join(root, "restored");
  const archive = join(root, "backup.gcm");
  const key = join(root, "backup.key");
  const stack = join(root, "stack.mjs");
  const binDir = join(root, "bin");

  mkdirSync(trusted, { mode: 0o700 });
  chmodSync(trusted, 0o700);
  copyFileSync(RUN_SOURCE, join(trusted, "run.mjs"));
  chmodSync(join(trusted, "run.mjs"), 0o600);

  mkdirSync(source, { mode: 0o700 });
  chmodSync(source, 0o700);
  const sourceProject = options.sourceProject ?? SOURCE_PROJECT;
  writeFileSync(join(source, "project"), sourceProject, { mode: 0o600 });

  writeFileSync(archive, options.archiveBytes ?? ARCHIVE_BYTES, { mode: 0o600 });
  writeFileSync(key, options.keyMaterial ?? KEY_MATERIAL, { mode: 0o600 });
  writeFileSync(stack, "// mock stack location; spawnSync is replaced in unit tests\n", { mode: 0o644 });

  const approval = {
    stack,
    source,
    target,
    archive,
    key,
    sha256: options.sha256 ?? sha256(options.archiveBytes ?? ARCHIVE_BYTES),
    context: options.context ?? CONTEXT,
    expiresAt: options.expiresAt ?? FUTURE,
    ...(options.approval ?? {}),
  };
  const approvalPath = join(trusted, "approval.json");
  writeFileSync(approvalPath, JSON.stringify(approval, null, 2) + "\n", { mode: 0o600 });
  chmodSync(approvalPath, options.approvalMode ?? 0o600);
  if (options.keyMode !== undefined) chmodSync(key, options.keyMode);
  if (options.targetExists) {
    mkdirSync(target, { mode: 0o700 });
  }

  return {
    root,
    trusted,
    source,
    target,
    archive,
    key,
    stack,
    binDir,
    approvalPath,
    approval,
    sourceProject,
    targetProject: options.targetProject ?? TARGET_PROJECT,
    claimDir: join(trusted, CLAIM_NAME),
    resultPath: join(trusted, CLAIM_NAME, "result.json"),
  };
}

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function createMockSpawn(fixture, behavior = {}) {
  const calls = [];
  const spawn = (command, args, options) => {
    calls.push({ command, args, options });
    if (command === "docker") {
      if (behavior.dockerThrows) throw new Error("docker unavailable");
      if (args[0] === "context" && args[1] === "show") {
        return {
          status: behavior.contextShowStatus ?? 0,
          stdout: (behavior.contextShow ?? fixture.approval.context) + "\n",
          stderr: "",
        };
      }
      if (args[0] === "--context" && args[2] === "context" && args[3] === "inspect") {
        return {
          status: behavior.contextInspectStatus ?? 0,
          stdout: (behavior.contextInspect ?? fixture.approval.context) + "\n",
          stderr: "",
        };
      }
      if (args[0] === "--context" && args[2] === "ps") {
        return {
          status: behavior.psStatus ?? 0,
          stdout: behavior.sourceRunning ? "container-running\n" : "",
          stderr: "",
        };
      }
      return { status: 1, stdout: "", stderr: "" };
    }
    if (command === process.execPath) {
      if (behavior.stackThrows) throw new Error("stack spawn failed");
      const mode = behavior.stackMode ?? "success";
      if (mode !== "none") {
        mkdirSync(fixture.target, { mode: 0o700 });
        if (mode === "success") {
          writeFileSync(join(fixture.target, "project"), fixture.targetProject);
        } else if (mode === "fail") {
          writeFileSync(join(fixture.target, "project"), fixture.targetProject);
          writeFileSync(join(fixture.target, "RESTORING"), "offline");
          return { status: behavior.stackStatus ?? 1, signal: null, stdout: "", stderr: "" };
        } else if (mode === "same-project") {
          writeFileSync(join(fixture.target, "project"), fixture.sourceProject);
        } else if (mode === "restoring-present") {
          writeFileSync(join(fixture.target, "project"), fixture.targetProject);
          writeFileSync(join(fixture.target, "RESTORING"), "offline");
        } else if (mode === "missing-project") {
          // Intentionally leave the project file absent.
        }
      }
      return {
        status: behavior.stackStatus ?? 0,
        signal: null,
        stdout: "",
        stderr: "",
      };
    }
    return { status: 1, stdout: "", stderr: "" };
  };
  return { spawn, calls };
}

function runUnit(fixture, mock, env = {}) {
  return runRestoreOnce({
    scriptDir: fixture.trusted,
    args: [],
    now: () => NOW_MS,
    spawnSync: mock.spawn,
    env,
  });
}

function stackCalls(mock) {
  return mock.calls.filter((call) => call.command === process.execPath);
}

function sequenceNow(values) {
  let index = 0;
  return () => values[Math.min(index++, values.length - 1)];
}

function captureOutput(work) {
  const stdout = [];
  const stderr = [];
  const originalStdout = process.stdout.write;
  const originalStderr = process.stderr.write;
  process.stdout.write = (chunk) => {
    stdout.push(String(chunk));
    return true;
  };
  process.stderr.write = (chunk) => {
    stderr.push(String(chunk));
    return true;
  };
  try {
    const code = work();
    return { code, stdout: stdout.join(""), stderr: stderr.join("") };
  } finally {
    process.stdout.write = originalStdout;
    process.stderr.write = originalStderr;
  }
}

function writeTestPrivateJson(path, value) {
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n", { mode: 0o600, flag: "wx" });
  chmodSync(path, 0o600);
}

function writeFakeDocker(fixture, mode = "ok") {
  mkdirSync(fixture.binDir, { mode: 0o700 });
  const logPath = join(fixture.root, "docker.log");
  const content = `#!/usr/bin/env node
const fs = require("node:fs");
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({
  args,
  dockerContext: process.env.DOCKER_CONTEXT ?? null,
  dockerHost: process.env.DOCKER_HOST ?? null,
}) + "\\n");
const mode = ${JSON.stringify(mode)};
if (mode === "slow") {
  const until = Date.now() + 300;
  while (Date.now() < until) {}
}
if (args.length >= 2 && args[0] === "context" && args[1] === "show") {
  process.stdout.write((process.env.DOCKER_CONTEXT || ${JSON.stringify(CONTEXT)}) + "\\n");
  process.exit(0);
}
if (args[0] === "--context" && args[2] === "context" && args[3] === "inspect") {
  process.stdout.write((process.env.FAKE_INSPECT_NAME || args[1]) + "\\n");
  process.exit(0);
}
if (args[0] === "--context" && args[2] === "ps") {
  if (mode === "source-running") process.stdout.write("container-running\\n");
  process.exit(0);
}
process.exit(1);
`;
  const dockerPath = join(fixture.binDir, "docker");
  writeFileSync(dockerPath, content);
  chmodSync(dockerPath, 0o755);
  return { dockerPath, logPath };
}

function writeFakeStack(fixture, mode = "success", options = {}) {
  const logPath = join(fixture.root, "stack.log");
  const content = `import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";
const args = process.argv.slice(2);
appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({
  args,
  execPath: process.execPath,
  dockerContext: process.env.DOCKER_CONTEXT ?? null,
  keep: process.env.RESTORE_ONCE_TEST_KEEP ?? null,
  image: process.env.LH_IMAGE ?? null,
}) + "\\n");
if (${JSON.stringify(Boolean(options.emitSecrets))}) {
  process.stdout.write(${JSON.stringify(STACK_STDOUT_SECRET)} + "\\n");
  process.stderr.write(${JSON.stringify(STACK_STDERR_SECRET)} + "\\n");
}
const mode = ${JSON.stringify(mode)};
const target = args[1];
const sourceProject = ${JSON.stringify(fixture.sourceProject)};
const targetProject = ${JSON.stringify(fixture.targetProject)};
if (mode === "fail") {
  mkdirSync(target, { mode: 0o700 });
  writeFileSync(target + "/project", targetProject);
  writeFileSync(target + "/RESTORING", "offline");
  process.exit(1);
}
if (mode === "same-project") {
  mkdirSync(target, { mode: 0o700 });
  writeFileSync(target + "/project", sourceProject);
  process.exit(0);
}
if (mode === "restoring-present") {
  mkdirSync(target, { mode: 0o700 });
  writeFileSync(target + "/project", targetProject);
  writeFileSync(target + "/RESTORING", "offline");
  process.exit(0);
}
mkdirSync(target, { mode: 0o700 });
writeFileSync(target + "/project", targetProject);
process.exit(0);
`;
  writeFileSync(fixture.stack, content);
  chmodSync(fixture.stack, 0o644);
  return logPath;
}

function cleanEnv(extra = {}) {
  const env = { ...process.env };
  for (const name of [
    "DOCKER_HOST",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "DOCKER_CONTEXT",
    "FAKE_INSPECT_NAME",
    "RESTORE_ONCE_TEST_KEEP",
  ]) {
    delete env[name];
  }
  return { ...env, ...extra };
}

function runCli(fixture, extraEnv = {}) {
  return spawnSync(process.execPath, ["run.mjs"], {
    cwd: fixture.trusted,
    env: cleanEnv({
      PATH: fixture.binDir + ":" + (process.env.PATH ?? ""),
      DOCKER_CONTEXT: fixture.approval.context,
      ...extraEnv,
    }),
    encoding: "utf8",
  });
}

test("成功時は一度だけ復元し、異なるプロジェクトと RESTORING なしを確認して消費を残す", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture);
  const env = { PATH: "/test/bin", EXTRA: "keep-me" };

  const code = runUnit(fixture, mock, env);
  assert.equal(code, EXIT_CODES.OK);
  assert.equal(existsSync(fixture.claimDir), true);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "restored");
  assert.equal(result.reason, "restored_offline");
  assert.equal(result.restore.attempted, true);
  assert.equal(result.restore.exitCode, 0);
  assert.equal(result.restore.differentProject, true);
  assert.equal(result.restore.restoringAbsent, true);
  assert.equal(lstatSync(fixture.resultPath).mode & 0o777, 0o600);
  assert.equal(lstatSync(join(fixture.claimDir, "attempt.json")).mode & 0o777, 0o600);

  const calls = stackCalls(mock);
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].args, [
    fixture.approval.stack,
    "restore",
    fixture.approval.target,
    fixture.approval.archive,
    fixture.approval.key,
  ]);
  assert.deepEqual(calls[0].options, {
    stdio: "ignore",
    env: { ...env, DOCKER_CONTEXT: CONTEXT },
  });

  const dockerCalls = mock.calls.filter((call) => call.command === "docker");
  assert.ok(dockerCalls.every((call) => call.options.env === env));
  assert.deepEqual(
    dockerCalls.map((call) => call.args),
    [
      ["context", "show"],
      ["--context", CONTEXT, "context", "inspect", "--format", "{{.Name}}", CONTEXT],
      [
        "--context",
        CONTEXT,
        "ps",
        "-q",
        "--filter",
        "label=com.docker.compose.project=" + SOURCE_PROJECT,
      ],
    ],
  );

  const before = mock.calls.length;
  const second = runUnit(fixture, mock);
  assert.equal(second, EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, before);
});

test("設定読込より前に消費し、approval.json が無い失敗後も再利用できない", (t) => {
  const fixture = makeFixture(t);
  unlinkSync(fixture.approvalPath);
  const mock = createMockSpawn(fixture);

  const first = runUnit(fixture, mock);
  assert.equal(first, EXIT_CODES.APPROVAL);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(mock.calls.length, 0);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "approval_missing");

  // Put a valid approval back, but the same directory can never be reused.
  writeFileSync(fixture.approvalPath, JSON.stringify(fixture.approval, null, 2) + "\n", {
    mode: 0o600,
  });
  chmodSync(fixture.approvalPath, 0o600);
  const second = runUnit(fixture, mock);
  assert.equal(second, EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, 0);
});

test("クラッシュ後に残った消費ディレクトリでも再利用できない", (t) => {
  const fixture = makeFixture(t);
  mkdirSync(fixture.claimDir, { mode: 0o700 });
  const mock = createMockSpawn(fixture);
  const code = runUnit(fixture, mock);
  assert.equal(code, EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(fixture.resultPath), false);
});

test("期限切れの承認は Docker を呼ばずに拒否し、消費を残す", (t) => {
  const fixture = makeFixture(t, { expiresAt: "2026-01-01T00:00:00.000Z" });
  const mock = createMockSpawn(fixture);
  const code = runUnit(fixture, mock);
  assert.equal(code, EXIT_CODES.APPROVAL);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(fixture.claimDir), true);
  const result = readJson(fixture.resultPath);
  assert.equal(result.reason, "approval_expired");
  const second = runUnit(fixture, mock);
  assert.equal(second, EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, 0);
});

test("復元コマンド失敗後は RESTORING を残し、再実行できない", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, { stackMode: "fail", stackStatus: 1 });
  const code = runUnit(fixture, mock);
  assert.equal(code, EXIT_CODES.RESTORE);
  assert.equal(stackCalls(mock).length, 1);
  assert.equal(existsSync(join(fixture.target, "RESTORING")), true);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "restore_failed");
  assert.equal(result.restore.exitCode, 1);
  assert.equal(existsSync(fixture.claimDir), true);

  const second = runUnit(fixture, mock);
  assert.equal(second, EXIT_CODES.CONSUMED);
  assert.equal(stackCalls(mock).length, 1);
  assert.equal(existsSync(join(fixture.target, "RESTORING")), true);
});

test("復元後の別プロジェクト確認と RESTORING なし確認に失敗したら成功にしない", async (t) => {
  await t.test("同一プロジェクト", (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { stackMode: "same-project" });
    const code = runUnit(fixture, mock);
    assert.equal(code, EXIT_CODES.RESTORE);
    const result = readJson(fixture.resultPath);
    assert.equal(result.reason, "project_same");
    assert.equal(result.restore.differentProject, false);
    assert.equal(result.restore.restoringAbsent, true);
    assert.equal(existsSync(fixture.claimDir), true);
  });

  await t.test("RESTORING が残る", (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { stackMode: "restoring-present" });
    const code = runUnit(fixture, mock);
    assert.equal(code, EXIT_CODES.RESTORE);
    const result = readJson(fixture.resultPath);
    assert.equal(result.reason, "restoring_present");
    assert.equal(result.restore.differentProject, true);
    assert.equal(result.restore.restoringAbsent, false);
    assert.equal(existsSync(fixture.claimDir), true);
  });

  await t.test("project ファイルがない", (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { stackMode: "missing-project" });
    const code = runUnit(fixture, mock);
    assert.equal(code, EXIT_CODES.RESTORE);
    const result = readJson(fixture.resultPath);
    assert.equal(result.reason, "project_missing");
    assert.equal(result.restore.differentProject, false);
  });
});

test("事前確認の失敗はすべて復元を実行せず消費を残す", async (t) => {
  const cases = [
    {
      name: "信頼ディレクトリのモード",
      setup: (fixture) => chmodSync(fixture.trusted, 0o755),
      behavior: {},
      expected: "script_dir_mode",
    },
    {
      name: "approval.json のモード",
      options: { approvalMode: 0o644 },
      behavior: {},
      expected: "approval_mode",
    },
    {
      name: "approval.json の項目不足",
      mutateApproval: (fixture) => {
        const value = { ...fixture.approval };
        delete value.context;
        writeFileSync(fixture.approvalPath, JSON.stringify(value), { mode: 0o600 });
      },
      behavior: {},
      expected: "approval_invalid",
    },
    {
      name: "既定コンテキスト",
      options: { context: "default" },
      behavior: {},
      expected: "approval_invalid",
    },
    {
      name: "作成済みの復元先",
      options: { targetExists: true },
      behavior: {},
      expected: "target_exists",
    },
    {
      name: "鍵のモード",
      options: { keyMode: 0o644 },
      behavior: {},
      expected: "key_mode",
    },
    {
      name: "SHA-256 不一致",
      options: { sha256: "0".repeat(64) },
      behavior: {},
      expected: "archive_sha_mismatch",
    },
    {
      name: "元プロジェクトが稼働中",
      behavior: { sourceRunning: true },
      expected: "source_running",
    },
    {
      name: "Docker コンテキスト不一致",
      behavior: { contextShow: "another-context" },
      expected: "docker_context_mismatch",
    },
    {
      name: "専用コンテキストが存在しない",
      behavior: { contextInspect: "other-name" },
      expected: "docker_context_invalid",
    },
    {
      name: "Docker 環境の上書き",
      env: { DOCKER_HOST: "unix:///tmp/other.sock" },
      behavior: {},
      expected: "docker_env_conflict",
      noDockerCall: true,
    },
    {
      name: "Docker コンテキスト環境の不一致",
      env: { DOCKER_CONTEXT: "another-context" },
      behavior: {},
      expected: "docker_context_mismatch",
      noDockerCall: true,
    },
  ];

  for (const item of cases) {
    await t.test(item.name, (st) => {
      const fixture = makeFixture(st, item.options ?? {});
      if (item.setup) item.setup(fixture);
      if (item.mutateApproval) {
        item.mutateApproval(fixture);
        chmodSync(fixture.approvalPath, 0o600);
      }
      const mock = createMockSpawn(fixture, item.behavior);
      const code = runUnit(fixture, mock, item.env ?? {});
      assert.notEqual(code, EXIT_CODES.OK);
      assert.notEqual(code, EXIT_CODES.CONSUMED);
      assert.equal(stackCalls(mock).length, 0);
      if (item.noDockerCall) {
        assert.equal(mock.calls.length, 0);
      }
      assert.equal(existsSync(fixture.claimDir), true);
      const result = readJson(fixture.resultPath);
      assert.equal(result.status, "failed");
      assert.equal(result.reason, item.expected);
    });
  }
});

test("引数付き実行は拒否し、承認を消費しない", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture);
  const code = runRestoreOnce({
    scriptDir: fixture.trusted,
    args: ["extra"],
    now: () => NOW_MS,
    spawnSync: mock.spawn,
    env: {},
  });
  assert.equal(code, EXIT_CODES.USAGE);
  assert.equal(existsSync(fixture.claimDir), false);
  assert.equal(mock.calls.length, 0);
});

test("SHA-256 確認後の期限再確認で期限切れなら復元しない", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture);
  const expiredDuringSha = Date.parse("2099-02-01T00:00:00.000Z");
  const code = runRestoreOnce({
    scriptDir: fixture.trusted,
    args: [],
    now: sequenceNow([NOW_MS, NOW_MS, expiredDuringSha, expiredDuringSha]),
    spawnSync: mock.spawn,
    env: {},
  });
  assert.equal(code, EXIT_CODES.APPROVAL);
  assert.equal(stackCalls(mock).length, 0);
  assert.equal(existsSync(fixture.claimDir), true);
  const result = readJson(fixture.resultPath);
  assert.equal(result.reason, "approval_expired");
});

test("消費印のディレクトリ fsync 失敗は握りつぶさず 74 で起動しない", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture);
  const code = runRestoreOnce({
    scriptDir: fixture.trusted,
    args: [],
    now: () => NOW_MS,
    spawnSync: mock.spawn,
    env: {},
    syncDirectory: (path) => {
      if (path === fixture.trusted) throw new Error("fsync failed");
    },
  });
  assert.equal(code, EXIT_CODES.IO);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(join(fixture.claimDir, "attempt.json")), false);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "claim_fsync_failed");
});

test("attempt.json 書込失敗は握りつぶさず 74 で起動しない", (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture);
  const code = runRestoreOnce({
    scriptDir: fixture.trusted,
    args: [],
    now: () => NOW_MS,
    spawnSync: mock.spawn,
    env: {},
    writePrivateJson: (path, value) => {
      if (path.endsWith("attempt.json")) throw new Error("attempt write failed");
      writeTestPrivateJson(path, value);
    },
  });
  assert.equal(code, EXIT_CODES.IO);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(join(fixture.claimDir, "attempt.json")), false);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "attempt_write_failed");
});

test("result.json 記録失敗は 74 にし、成功時も RESTORED_OFFLINE を出さず要照合にする", async (t) => {
  await t.test("復元成功後の結果記録失敗", (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture);
    const output = captureOutput(() =>
      runRestoreOnce({
        scriptDir: fixture.trusted,
        args: [],
        now: () => NOW_MS,
        spawnSync: mock.spawn,
        env: {},
        writePrivateJson: (path, value) => {
          if (path.endsWith("result.json")) throw new Error("result write failed");
          writeTestPrivateJson(path, value);
        },
      }),
    );
    assert.equal(output.code, EXIT_CODES.IO);
    assert.equal(output.stdout.includes("RESTORED_OFFLINE"), false);
    assert.match(output.stderr, /result record failed/);
    assert.match(output.stderr, /manual verification required/);
    assert.equal(stackCalls(mock).length, 1);
    assert.equal(existsSync(fixture.claimDir), true);
    assert.equal(existsSync(join(fixture.claimDir, "attempt.json")), true);
    assert.equal(existsSync(fixture.resultPath), false);
    assert.equal(existsSync(join(fixture.target, "project")), true);
  });

  await t.test("事前確認失敗後の結果記録失敗も 74", (st) => {
    const fixture = makeFixture(st, { expiresAt: "2026-01-01T00:00:00.000Z" });
    const mock = createMockSpawn(fixture);
    const output = captureOutput(() =>
      runRestoreOnce({
        scriptDir: fixture.trusted,
        args: [],
        now: () => NOW_MS,
        spawnSync: mock.spawn,
        env: {},
        writePrivateJson: (path, value) => {
          if (path.endsWith("result.json")) throw new Error("result write failed");
          writeTestPrivateJson(path, value);
        },
      }),
    );
    assert.equal(output.code, EXIT_CODES.IO);
    assert.equal(output.stdout.includes("RESTORED_OFFLINE"), false);
    assert.match(output.stderr, /result record failed/);
    assert.equal(stackCalls(mock).length, 0);
    assert.equal(existsSync(fixture.claimDir), true);
  });
});

test("CLI シンボリックリンク経由では黙って終了コード 0 にしない", (t) => {
  const fixture = makeFixture(t);
  writeFakeDocker(fixture, "ok");
  writeFakeStack(fixture, "success");
  const linkDir = join(fixture.root, "linkdir");
  mkdirSync(linkDir, { mode: 0o700 });
  const link = join(linkDir, "run.mjs");
  symlinkSync(join(fixture.trusted, "run.mjs"), link);
  const result = spawnSync(process.execPath, [link], {
    cwd: linkDir,
    env: cleanEnv({ PATH: fixture.binDir + ":" + (process.env.PATH ?? "") }),
    encoding: "utf8",
  });
  assert.equal(result.status, EXIT_CODES.USAGE);
  assert.match(result.stderr, /symlinked entrypoint/);
  assert.equal(existsSync(fixture.claimDir), false);
  assert.equal(existsSync(fixture.target), false);
});

test("CLI stack 子の標準出力・標準エラーに流したダミー秘密を表示しない", (t) => {
  const fixture = makeFixture(t);
  writeFakeDocker(fixture, "ok");
  const stackLog = writeFakeStack(fixture, "success", { emitSecrets: true });
  const result = runCli(fixture, { DOCKER_CONTEXT: CONTEXT });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /RESTORED_OFFLINE/);
  const recorded = readFileSync(fixture.resultPath, "utf8");
  for (const secret of [STACK_STDOUT_SECRET, STACK_STDERR_SECRET]) {
    assert.equal(result.stdout.includes(secret), false);
    assert.equal(result.stderr.includes(secret), false);
    assert.equal(recorded.includes(secret), false);
  }
  assert.equal(readFileSync(stackLog, "utf8").trim().split("\n").length, 1);
});

test("CLI 成功: 引数なし・環境を差し替えず・秘密を出さず結果を記録", (t) => {
  const fixture = makeFixture(t);
  const docker = writeFakeDocker(fixture, "ok");
  const stackLog = writeFakeStack(fixture, "success");

  const result = runCli(fixture, {
    DOCKER_CONTEXT: CONTEXT,
    RESTORE_ONCE_TEST_KEEP: "keep-value",
    LH_IMAGE: "shirokumalh-native:test",
  });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /RESTORED_OFFLINE/);
  assert.equal(result.stdout.includes(KEY_MATERIAL), false);
  assert.equal(result.stderr.includes(KEY_MATERIAL), false);
  assert.equal(result.stdout.includes(fixture.key), false);
  assert.equal(result.stderr.includes(fixture.key), false);
  assert.equal(existsSync(fixture.claimDir), true);

  const record = readJson(fixture.resultPath);
  assert.equal(record.status, "restored");
  assert.equal(record.reason, "restored_offline");
  assert.equal(record.restore.differentProject, true);
  assert.equal(record.restore.restoringAbsent, true);
  assert.equal(JSON.stringify(record).includes(KEY_MATERIAL), false);
  assert.equal(JSON.stringify(record).includes(fixture.key), false);
  assert.equal(JSON.stringify(record).includes(fixture.archive), false);

  const stackLines = readFileSync(stackLog, "utf8").trim().split("\n").map(JSON.parse);
  assert.equal(stackLines.length, 1);
  assert.deepEqual(stackLines[0].args, [
    "restore",
    fixture.approval.target,
    fixture.approval.archive,
    fixture.approval.key,
  ]);
  assert.equal(stackLines[0].execPath, process.execPath);
  assert.equal(stackLines[0].dockerContext, CONTEXT);
  assert.equal(stackLines[0].keep, "keep-value");
  assert.equal(stackLines[0].image, "shirokumalh-native:test");

  const dockerLines = readFileSync(docker.logPath, "utf8").trim().split("\n").map(JSON.parse);
  assert.equal(dockerLines.length, 3);
  assert.ok(dockerLines.every((line) => line.dockerContext === CONTEXT));
  assert.ok(dockerLines.every((line) => line.dockerHost === null));

  const second = runCli(fixture, { DOCKER_CONTEXT: CONTEXT });
  assert.equal(second.status, 75);
  assert.match(second.stderr, /already consumed/);
  const stackAfter = readFileSync(stackLog, "utf8").trim().split("\n");
  assert.equal(stackAfter.length, 1);
  const dockerAfter = readFileSync(docker.logPath, "utf8").trim().split("\n");
  assert.equal(dockerAfter.length, 3);
});

test("CLI 期限切れ: Docker を呼ばず拒否し、二度目は 75", (t) => {
  const fixture = makeFixture(t, { expiresAt: "2026-01-01T00:00:00.000Z" });
  writeFakeDocker(fixture, "ok");
  writeFakeStack(fixture, "success");
  const dockerLog = join(fixture.root, "docker.log");
  const stackLog = join(fixture.root, "stack.log");

  const first = runCli(fixture, { DOCKER_CONTEXT: CONTEXT });
  assert.equal(first.status, EXIT_CODES.APPROVAL);
  assert.match(first.stderr, /approval_expired/);
  assert.equal(existsSync(dockerLog), false);
  assert.equal(existsSync(stackLog), false);
  assert.equal(existsSync(fixture.claimDir), true);
  const record = readJson(fixture.resultPath);
  assert.equal(record.reason, "approval_expired");

  const second = runCli(fixture, { DOCKER_CONTEXT: CONTEXT });
  assert.equal(second.status, EXIT_CODES.CONSUMED);
  assert.equal(existsSync(dockerLog), false);
  assert.equal(existsSync(stackLog), false);
});

test("CLI 並行実行: 片方だけが復元し、敗者は終了コード 75", async (t) => {
  const fixture = makeFixture(t);
  writeFakeDocker(fixture, "slow");
  const stackLog = writeFakeStack(fixture, "success");
  const env = cleanEnv({
    PATH: fixture.binDir + ":" + (process.env.PATH ?? ""),
    DOCKER_CONTEXT: CONTEXT,
  });

  const runChild = () =>
    new Promise((resolve, reject) => {
      const child = spawn(process.execPath, ["run.mjs"], {
        cwd: fixture.trusted,
        env,
        stdio: ["ignore", "pipe", "pipe"],
      });
      let stdout = "";
      let stderr = "";
      child.stdout.on("data", (chunk) => (stdout += chunk));
      child.stderr.on("data", (chunk) => (stderr += chunk));
      child.on("error", reject);
      child.on("close", (code) => resolve({ code, stdout, stderr }));
    });

  const results = await Promise.all([runChild(), runChild()]);
  const codes = results.map((item) => item.code).sort((a, b) => a - b);
  assert.deepEqual(codes, [0, 75]);
  const winner = results.find((item) => item.code === 0);
  const loser = results.find((item) => item.code === 75);
  assert.match(winner.stdout, /RESTORED_OFFLINE/);
  assert.match(loser.stderr, /already consumed/);
  const stackLines = readFileSync(stackLog, "utf8").trim().split("\n");
  assert.equal(stackLines.length, 1);
  const record = readJson(fixture.resultPath);
  assert.equal(record.status, "restored");
});
