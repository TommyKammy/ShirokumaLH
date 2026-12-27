import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import {
  appendFileSync,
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
import {
  ALLOWED_ENVIRONMENT,
  ALLOWED_SCOPE,
  EXIT_CODES,
  EXPECTED_VERIFY_SHA256,
  MIN_REQUIRED,
  VERIFY_TIMEOUT_MS,
  runRestoreWorkersOnce,
} from "./run.mjs";

const RUN_SOURCE = fileURLToPath(new URL("./run.mjs", import.meta.url));
const VERIFY_SOURCE = fileURLToPath(
  new URL("../../scripts/stage3b-restore-verify.mjs", import.meta.url),
);
const CLAIM_NAME = ".restore-workers-once-consumed";
const NOW_MS = Date.parse("2026-12-27T00:00:00.000Z");
const FUTURE = "2099-01-01T00:00:00.000Z";
const CHILD_STDOUT_SECRET = "DUMMY-VERIFY-STDOUT-SECRET";
const CHILD_STDERR_SECRET = "DUMMY-VERIFY-STDERR-SECRET";

function makeRoot(t) {
  const root = mkdtempSync(join(tmpdir(), "restore-workers-once-test-"));
  chmodSync(root, 0o700);
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function makeFixture(t, options = {}) {
  const root = makeRoot(t);
  const trusted = join(root, "trusted");
  const rcRoot = join(root, "rc");
  const scripts = join(rcRoot, "scripts");
  const verifyScript = join(scripts, "stage3b-restore-verify.mjs");

  mkdirSync(trusted, { mode: 0o700 });
  chmodSync(trusted, 0o700);
  copyFileSync(RUN_SOURCE, join(trusted, "run.mjs"));
  chmodSync(join(trusted, "run.mjs"), 0o600);

  mkdirSync(scripts, { recursive: true, mode: 0o700 });
  chmodSync(rcRoot, 0o700);
  if (!options.skipVerifyCopy) {
    if (options.verifySymlink) {
      const target = join(root, "elsewhere.mjs");
      copyFileSync(VERIFY_SOURCE, target);
      symlinkSync(target, verifyScript);
    } else {
      copyFileSync(VERIFY_SOURCE, verifyScript);
      chmodSync(verifyScript, 0o644);
    }
  }

  const approval = {
    jobId: options.jobId ?? "3e01b-workers-001",
    source: options.source ?? "workers-source",
    destination: options.destination ?? "workers-restore",
    scope: options.scope ?? ALLOWED_SCOPE,
    environment: options.environment ?? ALLOWED_ENVIRONMENT,
    rcRoot: options.rcRoot ?? rcRoot,
    expiresAt: options.expiresAt ?? FUTURE,
    ...(options.approval ?? {}),
  };
  if (options.mutateApproval) options.mutateApproval(approval);
  const approvalPath = join(trusted, "approval.json");
  writeFileSync(approvalPath, JSON.stringify(approval, null, 2) + "\n", { mode: 0o600 });
  chmodSync(approvalPath, options.approvalMode ?? 0o600);

  if (options.trustedMode !== undefined) chmodSync(trusted, options.trustedMode);
  if (options.claimExists) mkdirSync(join(trusted, CLAIM_NAME), { mode: 0o700 });

  return {
    root,
    trusted,
    rcRoot,
    scripts,
    verifyScript,
    approval,
    approvalPath,
    claimDir: join(trusted, CLAIM_NAME),
    attemptPath: join(trusted, CLAIM_NAME, "attempt.json"),
    resultPath: join(trusted, CLAIM_NAME, "result.json"),
    binDir: join(root, "bin"),
  };
}

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function defaultReport(overrides = {}) {
  return {
    target: ["workers"],
    run: "TESTRUN",
    requiredTotal: MIN_REQUIRED,
    requiredPassed: MIN_REQUIRED,
    checks: [{ name: "synthetic-check", ok: true }],
    gaps: [],
    failures: [],
    ...overrides,
  };
}

function createMockSpawn(fixture, behavior = {}) {
  const calls = [];
  const spawnMock = (command, args, options) => {
    calls.push({ command, args, options });
    if (behavior.onSpawn) behavior.onSpawn();
    if (behavior.throwError) throw new Error("spawn failed");
    if (behavior.spawnError) {
      return { error: behavior.spawnError, status: null, signal: null, stdout: "", stderr: "" };
    }
    if (behavior.slowMs) {
      const until = Date.now() + behavior.slowMs;
      while (Date.now() < until) {}
    }
    let stdout = behavior.stdout ?? "";
    const stderr = behavior.stderr ?? "";
    if (behavior.report !== undefined) {
      const report = behavior.report === "default" ? defaultReport() : behavior.report;
      const body = typeof report === "string" ? report : JSON.stringify(report, null, 2);
      stdout = (behavior.prefix ?? "local AI mock ready\nworkers: required=92/92 failed=0 gaps=0\n") + body + "\n";
    }
    return {
      status: behavior.status ?? 0,
      signal: behavior.signal ?? null,
      stdout,
      stderr,
    };
  };
  return { spawn: spawnMock, calls };
}

function runUnit(fixture, mock, env = {}) {
  return runRestoreWorkersOnce({
    scriptDir: fixture.trusted,
    args: [],
    now: () => NOW_MS,
    runCommand: mock.spawn,
    env,
  });
}

function sequenceNow(values) {
  let index = 0;
  return () => values[Math.min(index++, values.length - 1)];
}

async function captureOutput(work) {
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
    const code = await work();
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

test("正常: 固定コマンドだけを起動し、件数と成否だけを記録して消費を残す", async (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, { report: "default", status: 0 });
  const env = { PATH: "/test/bin", KEEP: "keep-me" };

  const output = await captureOutput(() => runUnit(fixture, mock, env));
  assert.equal(output.code, EXIT_CODES.OK);
  assert.equal(output.stdout, "WORKERS_RESTORE_REHEARSAL_OK\n");
  assert.equal(output.stderr, "");
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(lstatSync(fixture.claimDir).mode & 0o777, 0o700);
  assert.equal(lstatSync(fixture.attemptPath).mode & 0o777, 0o600);
  assert.equal(lstatSync(fixture.resultPath).mode & 0o777, 0o600);

  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "verified");
  assert.equal(result.reason, "workers_fixture_passed");
  assert.deepEqual(result.verify, {
    attempted: true,
    exitCode: 0,
    requiredPassed: 92,
    requiredTotal: 92,
    failureCount: 0,
    gapCount: 0,
    passed: true,
  });
  assert.deepEqual(Object.keys(result.verify).sort(), [
    "attempted",
    "exitCode",
    "failureCount",
    "gapCount",
    "passed",
    "requiredPassed",
    "requiredTotal",
  ]);

  assert.equal(mock.calls.length, 1);
  const call = mock.calls[0];
  assert.equal(call.command, process.execPath);
  assert.deepEqual(call.args, [fixture.verifyScript, "--only", "workers"]);
  assert.equal(call.options.shell, undefined);
  assert.equal(call.options.cwd, fixture.rcRoot);
  assert.deepEqual(call.options.stdio, ["ignore", "pipe", "pipe"]);
  assert.equal(call.options.timeout, VERIFY_TIMEOUT_MS);
  assert.deepEqual(call.options.env, { PATH: "/test/bin" });

  const second = await captureOutput(() => runUnit(fixture, mock, env));
  assert.equal(second.code, EXIT_CODES.CONSUMED);
  assert.match(second.stderr, /already consumed/);
  assert.equal(mock.calls.length, 1);
});

test("秘密を除外し、子出力の生内容や承認のパス・論理名・job id を記録しない", async (t) => {
  const fixture = makeFixture(t);
  const report = defaultReport({
    checks: [{ name: "DUMMY-REPORT-DETAIL-SECRET", ok: true }],
  });
  const mock = createMockSpawn(fixture, {
    prefix: `${CHILD_STDOUT_SECRET}\nworkers: required=92/92 failed=0 gaps=0\n`,
    stderr: `${CHILD_STDERR_SECRET}\n`,
    report,
    status: 0,
  });

  const output = await captureOutput(() => runUnit(fixture, mock));
  assert.equal(output.code, 0);
  const recorded = readFileSync(fixture.resultPath, "utf8");
  for (const secret of [
    CHILD_STDOUT_SECRET,
    CHILD_STDERR_SECRET,
    "DUMMY-REPORT-DETAIL-SECRET",
    fixture.rcRoot,
    fixture.verifyScript,
    fixture.approval.jobId,
    fixture.approval.source,
    fixture.approval.destination,
  ]) {
    assert.equal(output.stdout.includes(secret), false);
    assert.equal(output.stderr.includes(secret), false);
    assert.equal(recorded.includes(secret), false);
  }
});

test("子環境は明示許可されたローカル変数だけを継承し、その他を排除する", async (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, { report: "default" });
  const env = {
    HOME: "/home/operator",
    PATH: "/usr/bin:/bin",
    TMPDIR: "/tmp/local-test",
    USER: "operator",
    KEEP_LOCAL: "yes",
    SSH_AUTH_SOCK: "/tmp/agent.sock",
    CLOUDFLARE_API_TOKEN: "dummy-cloudflare-token",
    CLOUDFLARE_ACCOUNT_ID: "dummy-account",
    CF_API_KEY: "dummy-cf-key",
    NODE_OPTIONS: "--require=/tmp/nope.cjs",
  };
  const code = await runUnit(fixture, mock, env);
  assert.equal(code, 0);
  assert.deepEqual(mock.calls[0].options.env, {
    HOME: "/home/operator",
    PATH: "/usr/bin:/bin",
    TMPDIR: "/tmp/local-test",
  });
});

test("設定読込より前に消費し、approval.json が無い失敗後も再利用できない", async (t) => {
  const fixture = makeFixture(t);
  unlinkSync(fixture.approvalPath);
  const mock = createMockSpawn(fixture, { report: "default" });

  const first = await runUnit(fixture, mock);
  assert.equal(first, EXIT_CODES.APPROVAL);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(mock.calls.length, 0);
  assert.equal(readJson(fixture.resultPath).reason, "approval_missing");

  writeFileSync(fixture.approvalPath, JSON.stringify(fixture.approval, null, 2) + "\n", {
    mode: 0o600,
  });
  chmodSync(fixture.approvalPath, 0o600);
  const second = await runUnit(fixture, mock);
  assert.equal(second, EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, 0);
});

test("クラッシュ後に残った消費ディレクトリでも再起動後は 75 で再利用不可", async (t) => {
  const fixture = makeFixture(t, { claimExists: true });
  const mock = createMockSpawn(fixture, { report: "default" });
  const output = await captureOutput(() => runUnit(fixture, mock));
  assert.equal(output.code, EXIT_CODES.CONSUMED);
  assert.match(output.stderr, /already consumed/);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(fixture.resultPath), false);
});

test("期限切れの承認は起動せず拒否し、消費を残して再実行は 75", async (t) => {
  const fixture = makeFixture(t, { expiresAt: "2026-01-01T00:00:00.000Z" });
  const mock = createMockSpawn(fixture, { report: "default" });
  const output = await captureOutput(() => runUnit(fixture, mock));
  assert.equal(output.code, EXIT_CODES.APPROVAL);
  assert.match(output.stderr, /approval_expired/);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(readJson(fixture.resultPath).reason, "approval_expired");
  assert.equal(await runUnit(fixture, mock), EXIT_CODES.CONSUMED);
  assert.equal(mock.calls.length, 0);
});

test("SHA 確認後の期限再確認で期限切れなら起動しない", async (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, { report: "default" });
  const expiredDuringHash = Date.parse("2099-02-01T00:00:00.000Z");
  const output = await captureOutput(() =>
    runRestoreWorkersOnce({
      scriptDir: fixture.trusted,
      args: [],
      now: sequenceNow([NOW_MS, NOW_MS, expiredDuringHash, expiredDuringHash]),
      runCommand: mock.spawn,
      env: {},
    }),
  );
  assert.equal(output.code, EXIT_CODES.APPROVAL);
  assert.equal(mock.calls.length, 0);
  assert.equal(existsSync(fixture.claimDir), true);
  assert.equal(readJson(fixture.resultPath).reason, "approval_expired");
});

test("承認・期限・対象・許可範囲・RC スクリプトの事前確認失敗は起動せず消費を残す", async (t) => {
  const cases = [
    {
      name: "信頼ディレクトリのモード",
      options: { trustedMode: 0o755 },
      expected: "script_dir_mode",
    },
    {
      name: "approval.json のモード",
      options: { approvalMode: 0o644 },
      expected: "approval_mode",
    },
    {
      name: "approval.json の項目不足",
      options: { mutateApproval: (value) => delete value.scope },
      expected: "approval_invalid",
    },
    {
      name: "approval.json の余分な項目",
      options: { mutateApproval: (value) => (value.extra = "no") },
      expected: "approval_invalid",
    },
    {
      name: "job id の不正",
      options: { jobId: "bad job/id" },
      expected: "approval_invalid",
    },
    {
      name: "元と復元先が同一",
      options: { source: "workers-same", destination: "workers-same" },
      expected: "approval_invalid",
    },
    {
      name: "論理名の不正",
      options: { destination: "PROD_RESTORE" },
      expected: "approval_invalid",
    },
    {
      name: "許可範囲が違う",
      options: { scope: "production-workers" },
      expected: "approval_scope",
    },
    {
      name: "本番環境を指定",
      options: { environment: "production" },
      expected: "approval_environment",
    },
    {
      name: "rcRoot が相対パス",
      options: { rcRoot: "relative/rc" },
      expected: "approval_invalid",
    },
    {
      name: "rcRoot が存在しない",
      options: { rcRoot: "/nonexistent/rc-root-for-test" },
      expected: "rc_root_invalid",
    },
    {
      name: "検証スクリプトが存在しない",
      options: { skipVerifyCopy: true },
      expected: "verify_script_invalid",
    },
    {
      name: "検証スクリプトがシンボリックリンク",
      options: { verifySymlink: true },
      expected: "verify_script_invalid",
    },
    {
      name: "検証スクリプトの SHA 不一致",
      setup: (fixture) => appendFileSync(fixture.verifyScript, "\n// tampered\n"),
      expected: "verify_sha_mismatch",
    },
    {
      name: "存在しない日 2027-02-29",
      options: { expiresAt: "2027-02-29T00:00:00.000Z" },
      expected: "approval_invalid",
    },
    {
      name: "存在しない日 2026-04-31",
      options: { expiresAt: "2026-04-31T00:00:00.000Z" },
      expected: "approval_invalid",
    },
    {
      name: "存在しない月 2026-13-01",
      options: { expiresAt: "2026-13-01T00:00:00.000Z" },
      expected: "approval_invalid",
    },
    {
      name: "存在しない時刻 24:00:00",
      options: { expiresAt: "2026-12-30T24:00:00Z" },
      expected: "approval_invalid",
    },
    {
      name: "不正なタイムゾーンオフセット +24:00",
      options: { expiresAt: "2027-01-01T00:00:00+24:00" },
      expected: "approval_invalid",
    },
  ];

  for (const item of cases) {
    await t.test(item.name, async (st) => {
      const fixture = makeFixture(st, item.options ?? {});
      if (item.setup) item.setup(fixture);
      const mock = createMockSpawn(fixture, { report: "default" });
      const code = await runUnit(fixture, mock);
      assert.notEqual(code, EXIT_CODES.OK);
      assert.notEqual(code, EXIT_CODES.CONSUMED);
      assert.equal(mock.calls.length, 0);
      assert.equal(existsSync(fixture.claimDir), true);
      const result = readJson(fixture.resultPath);
      assert.equal(result.status, "failed");
      assert.equal(result.reason, item.expected);
      assert.equal(result.verify.attempted, false);
      assert.equal(result.verify.passed, false);
    });
  }
});

test("検証の失敗・件数不足・対象違い・不正出力は成功にせず 70 で消費を残す", async (t) => {
  const cases = [
    {
      name: "子プロセスが失敗終了",
      behavior: { report: defaultReport({ failures: [{ check: "x" }] }), status: 1 },
      expected: "verify_failed",
      counts: { requiredPassed: 92, requiredTotal: 92, failureCount: 1, gapCount: 0 },
    },
    {
      name: "failures が残る",
      behavior: { report: defaultReport({ failures: [{ check: "x" }, { check: "y" }] }), status: 0 },
      expected: "verify_failures",
      counts: { requiredPassed: 92, requiredTotal: 92, failureCount: 2, gapCount: 0 },
    },
    {
      name: "gaps が残る",
      behavior: { report: defaultReport({ gaps: [{ check: "g" }] }), status: 0 },
      expected: "verify_gaps",
      counts: { requiredPassed: 92, requiredTotal: 92, failureCount: 0, gapCount: 1 },
    },
    {
      name: "必須件数が 92 未満",
      behavior: {
        report: defaultReport({ requiredTotal: 91, requiredPassed: 91 }),
        status: 0,
      },
      expected: "verify_required_total",
      counts: { requiredPassed: 91, requiredTotal: 91, failureCount: 0, gapCount: 0 },
    },
    {
      name: "合格数が合計と一致しない",
      behavior: {
        report: defaultReport({ requiredTotal: 92, requiredPassed: 91 }),
        status: 0,
      },
      expected: "verify_incomplete",
      counts: { requiredPassed: 91, requiredTotal: 92, failureCount: 0, gapCount: 0 },
    },
    {
      name: "対象が workers ではない",
      behavior: {
        report: defaultReport({ target: ["native"] }),
        status: 0,
      },
      expected: "verify_target_mismatch",
      counts: { requiredPassed: 92, requiredTotal: 92, failureCount: 0, gapCount: 0 },
    },
    {
      name: "対象が複数",
      behavior: {
        report: defaultReport({ target: ["workers", "native"] }),
        status: 0,
      },
      expected: "verify_target_mismatch",
      counts: { requiredPassed: 92, requiredTotal: 92, failureCount: 0, gapCount: 0 },
    },
    {
      name: "JSON 報告が壊れている",
      behavior: { report: "{ not json", status: 0 },
      expected: "verify_report_invalid",
      counts: null,
    },
    {
      name: "子プロセスを起動できない",
      behavior: { throwError: true },
      expected: "verify_spawn_failed",
      counts: null,
    },
    {
      name: "子出力が上限超過",
      behavior: {
        spawnError: Object.assign(new Error("buffer"), { code: "ENOBUFS" }),
      },
      expected: "verify_output_limit",
      counts: null,
    },
    {
      name: "子プロセスの終了待ちがタイムアウト",
      behavior: {
        spawnError: Object.assign(new Error("timed out"), { code: "ETIMEDOUT" }),
      },
      expected: "verify_timeout",
      counts: null,
    },
  ];

  for (const item of cases) {
    await t.test(item.name, async (st) => {
      const fixture = makeFixture(st);
      const mock = createMockSpawn(fixture, item.behavior);
      const output = await captureOutput(() => runUnit(fixture, mock));
      assert.equal(output.code, EXIT_CODES.VERIFY);
      assert.equal(output.stdout.includes("WORKERS_RESTORE_REHEARSAL_OK"), false);
      assert.match(output.stderr, /failed \(/);
      assert.equal(mock.calls.length, 1);
      assert.equal(existsSync(fixture.claimDir), true);
      const result = readJson(fixture.resultPath);
      assert.equal(result.status, "failed");
      assert.equal(result.reason, item.expected);
      assert.equal(result.verify.attempted, true);
      assert.equal(result.verify.passed, false);
      if (item.counts === null) {
        assert.equal(result.verify.requiredPassed, null);
        assert.equal(result.verify.requiredTotal, null);
        assert.equal(result.verify.failureCount, null);
        assert.equal(result.verify.gapCount, null);
      } else {
        assert.equal(result.verify.requiredPassed, item.counts.requiredPassed);
        assert.equal(result.verify.requiredTotal, item.counts.requiredTotal);
        assert.equal(result.verify.failureCount, item.counts.failureCount);
        assert.equal(result.verify.gapCount, item.counts.gapCount);
      }
      const second = await runUnit(fixture, mock);
      assert.equal(second, EXIT_CODES.CONSUMED);
      assert.equal(mock.calls.length, 1);
    });
  }
});

test("実在するうるう日 2028-02-29 の期限は有効として扱う", async (t) => {
  const fixture = makeFixture(t, { expiresAt: "2028-02-29T00:00:00.000Z" });
  const mock = createMockSpawn(fixture, { report: "default" });
  assert.equal(await runUnit(fixture, mock), EXIT_CODES.OK);
  assert.equal(mock.calls.length, 1);
});

test("必須合格数ちょうど 92 件で failures/gaps なしのときだけ成功する", async (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, {
    report: defaultReport({ requiredTotal: MIN_REQUIRED, requiredPassed: MIN_REQUIRED }),
  });
  assert.equal(await runUnit(fixture, mock), 0);
  assert.equal(readJson(fixture.resultPath).verify.passed, true);
});

test("引数付き実行は拒否し、承認を消費しない", async (t) => {
  const fixture = makeFixture(t);
  const mock = createMockSpawn(fixture, { report: "default" });
  const code = await runRestoreWorkersOnce({
    scriptDir: fixture.trusted,
    args: ["--only", "workers"],
    now: () => NOW_MS,
    runCommand: mock.spawn,
    env: {},
  });
  assert.equal(code, EXIT_CODES.USAGE);
  assert.equal(existsSync(fixture.claimDir), false);
  assert.equal(mock.calls.length, 0);
});

test("消費印の fsync 失敗・attempt 書込失敗は 74 で起動しない", async (t) => {
  await t.test("claim fsync", async (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { report: "default" });
    const code = await runRestoreWorkersOnce({
      scriptDir: fixture.trusted,
      args: [],
      now: () => NOW_MS,
      runCommand: mock.spawn,
      env: {},
      syncDirectory: (path) => {
        if (path === fixture.trusted) throw new Error("fsync failed");
      },
    });
    assert.equal(code, EXIT_CODES.IO);
    assert.equal(existsSync(fixture.claimDir), true);
    assert.equal(mock.calls.length, 0);
    assert.equal(existsSync(fixture.attemptPath), false);
    assert.equal(readJson(fixture.resultPath).reason, "claim_fsync_failed");
  });

  await t.test("attempt.json 書込", async (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { report: "default" });
    const code = await runRestoreWorkersOnce({
      scriptDir: fixture.trusted,
      args: [],
      now: () => NOW_MS,
      runCommand: mock.spawn,
      env: {},
      writePrivateJson: (path, value) => {
        if (path.endsWith("attempt.json")) throw new Error("attempt write failed");
        writeTestPrivateJson(path, value);
      },
    });
    assert.equal(code, EXIT_CODES.IO);
    assert.equal(existsSync(fixture.claimDir), true);
    assert.equal(mock.calls.length, 0);
    assert.equal(existsSync(fixture.attemptPath), false);
    assert.equal(readJson(fixture.resultPath).reason, "attempt_write_failed");
  });
});

test("result.json 記録失敗は 74 にし、成功表示を出さず要確認にする", async (t) => {
  await t.test("成功後の記録失敗", async (st) => {
    const fixture = makeFixture(st);
    const mock = createMockSpawn(fixture, { report: "default" });
    const output = await captureOutput(() =>
      runRestoreWorkersOnce({
        scriptDir: fixture.trusted,
        args: [],
        now: () => NOW_MS,
        runCommand: mock.spawn,
        env: {},
        writePrivateJson: (path, value) => {
          if (path.endsWith("result.json")) throw new Error("result write failed");
          writeTestPrivateJson(path, value);
        },
      }),
    );
    assert.equal(output.code, EXIT_CODES.IO);
    assert.equal(output.stdout.includes("WORKERS_RESTORE_REHEARSAL_OK"), false);
    assert.match(output.stderr, /result record failed/);
    assert.match(output.stderr, /manual verification required/);
    assert.equal(mock.calls.length, 1);
    assert.equal(existsSync(fixture.claimDir), true);
    assert.equal(existsSync(fixture.attemptPath), true);
    assert.equal(existsSync(fixture.resultPath), false);
  });

  await t.test("事前確認失敗後の記録失敗も 74", async (st) => {
    const fixture = makeFixture(st, { expiresAt: "2026-01-01T00:00:00.000Z" });
    const mock = createMockSpawn(fixture, { report: "default" });
    const output = await captureOutput(() =>
      runRestoreWorkersOnce({
        scriptDir: fixture.trusted,
        args: [],
        now: () => NOW_MS,
        runCommand: mock.spawn,
        env: {},
        writePrivateJson: (path, value) => {
          if (path.endsWith("result.json")) throw new Error("result write failed");
          writeTestPrivateJson(path, value);
        },
      }),
    );
    assert.equal(output.code, EXIT_CODES.IO);
    assert.equal(mock.calls.length, 0);
    assert.match(output.stderr, /result record failed/);
  });
});

test("CLI: 引数付き・シンボリックリンク起動は 64 で消費しない", async (t) => {
  const fixture = makeFixture(t);
  const withArgs = spawnSync(process.execPath, ["run.mjs", "extra"], {
    cwd: fixture.trusted,
    encoding: "utf8",
  });
  assert.equal(withArgs.status, EXIT_CODES.USAGE);
  assert.match(withArgs.stderr, /usage: node run\.mjs/);
  assert.equal(existsSync(fixture.claimDir), false);

  const linkDir = join(fixture.root, "linkdir");
  mkdirSync(linkDir, { mode: 0o700 });
  const link = join(linkDir, "run.mjs");
  symlinkSync(join(fixture.trusted, "run.mjs"), link);
  const viaLink = spawnSync(process.execPath, [link], {
    cwd: linkDir,
    encoding: "utf8",
  });
  assert.equal(viaLink.status, EXIT_CODES.USAGE);
  assert.match(viaLink.stderr, /symlinked entrypoint/);
  assert.equal(existsSync(fixture.claimDir), false);
});

test("CLI 並行: 期限切れ承認でも片方だけ消費し、敗者は 75", async (t) => {
  const fixture = makeFixture(t, { expiresAt: "2026-01-01T00:00:00.000Z" });
  const runChild = () =>
    new Promise((resolve, reject) => {
      const child = spawn(process.execPath, ["run.mjs"], {
        cwd: fixture.trusted,
        env: { PATH: process.env.PATH ?? "/usr/bin:/bin" },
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
  assert.deepEqual(codes, [EXIT_CODES.APPROVAL, EXIT_CODES.CONSUMED]);
  assert.equal(readJson(fixture.resultPath).reason, "approval_expired");
});

test("CLI 並行: モック起動でも片方だけ成功し、敗者は 75", async (t) => {
  const fixture = makeFixture(t);
  const spawnLog = join(fixture.root, "spawn.log");
  const code = `
    import { appendFileSync } from "node:fs";
    import { runRestoreWorkersOnce } from ${JSON.stringify(join(fixture.trusted, "run.mjs"))};
    const run = () => {
      appendFileSync(${JSON.stringify(spawnLog)}, "spawn\\n");
      const until = Date.now() + 250;
      while (Date.now() < until) {}
      return {
        status: 0,
        signal: null,
        stdout: JSON.stringify({
          target: ["workers"],
          requiredTotal: 92,
          requiredPassed: 92,
          checks: [],
          gaps: [],
          failures: [],
        }) + "\\n",
        stderr: "",
      };
    };
    process.exit(await runRestoreWorkersOnce({
      scriptDir: ${JSON.stringify(fixture.trusted)},
      args: [],
      now: () => ${NOW_MS},
      runCommand: run,
      env: {},
    }));
  `;
  const runChild = () =>
    new Promise((resolve, reject) => {
      const child = spawn(process.execPath, ["--input-type=module", "-e", code], {
        cwd: fixture.root,
        env: { PATH: process.env.PATH ?? "/usr/bin:/bin" },
        stdio: ["ignore", "pipe", "pipe"],
      });
      let stdout = "";
      let stderr = "";
      child.stdout.on("data", (chunk) => (stdout += chunk));
      child.stderr.on("data", (chunk) => (stderr += chunk));
      child.on("error", reject);
      child.on("close", (status) => resolve({ status, stdout, stderr }));
    });

  const results = await Promise.all([runChild(), runChild()]);
  const codes = results.map((item) => item.status).sort((a, b) => a - b);
  assert.deepEqual(codes, [EXIT_CODES.OK, EXIT_CODES.CONSUMED]);
  const winner = results.find((item) => item.status === EXIT_CODES.OK);
  const loser = results.find((item) => item.status === EXIT_CODES.CONSUMED);
  assert.match(winner.stdout, /WORKERS_RESTORE_REHEARSAL_OK/);
  assert.match(loser.stderr, /already consumed/);
  assert.equal(readFileSync(spawnLog, "utf8").trim().split("\n").length, 1);
  const result = readJson(fixture.resultPath);
  assert.equal(result.status, "verified");
  assert.equal(result.verify.requiredPassed, 92);
  assert.equal(result.verify.requiredTotal, 92);
  assert.equal(result.verify.passed, true);
});

for (const reason of ["verify_timeout", "verify_output_limit", "verify_cleanup_failed", "workers_fixture_passed"]) {
  test(`CLI: ${reason} checks descendants, removes private temporary data and keeps claim`, { timeout: 15000 }, (t) => {
    const f = makeFixture(t);
    const success = reason === "workers_fixture_passed";
    const worker = `
      import { spawn } from "node:child_process";
      import { writeFileSync } from "node:fs";
      import { tmpdir } from "node:os";
      import { join } from "node:path";
      const file = join(tmpdir(), "restore-temp-" + process.pid);
      writeFileSync(file, "fixture");
      const sub = ${success} ? null : spawn(process.execPath, ["-e", "setTimeout(()=>{}, 12000)"], { stdio: "ignore" });
      writeFileSync("children.json", JSON.stringify({ pid: sub?.pid, file }));
      if (${reason === "verify_output_limit"}) process.stderr.write("A".repeat(100000));
      if (${reason === "verify_cleanup_failed" || success}) {
        sub?.unref();
        console.log(JSON.stringify(${JSON.stringify(defaultReport())}));
      } else {
        setInterval(() => {}, 1000);
      }
    `;
    writeFileSync(f.verifyScript, worker);
    // Only the isolated test copy is pinned to the synthetic verifier.
    const local = readFileSync(RUN_SOURCE, "utf8")
      .replace(EXPECTED_VERIFY_SHA256, createHash("sha256").update(worker).digest("hex"))
      .replace("30 * 60 * 1000", "2000")
      .replace("16 * 1024 * 1024", "4096");
    writeFileSync(join(f.trusted, "run.mjs"), local);
    const run = () => spawnSync(process.execPath, ["run.mjs"], {
      cwd: f.trusted, env: { TMPDIR: f.root }, timeout: 10000, encoding: "utf8",
    });
    const result = run();
    const { pid, file } = readJson(join(f.rcRoot, "children.json"));
    assert.equal(result.status, success ? EXIT_CODES.OK : EXIT_CODES.VERIFY, result.stderr);
    assert.equal(readJson(f.resultPath).reason, reason);
    if (!success) assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
    assert.equal(existsSync(file), false);
    assert.equal(run().status, EXIT_CODES.CONSUMED);
  });
}
