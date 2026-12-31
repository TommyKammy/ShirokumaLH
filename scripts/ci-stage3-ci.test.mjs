#!/usr/bin/env node
// Unit regression for the Stage 3 CI definition itself (IR-05).
// This test does not start Docker, servers, or real CI; it checks the workflow,
// the isolated-stack script, the runner's failure detection and count parsing.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  classifyStage3Test,
  evaluateCargoTest,
  evaluateGoTest,
  evaluatePytest,
  evaluateTap,
  evaluateUnittest,
  selectStage3NodeTests,
} from "./ci-stage3-config.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const RUNNER = join(ROOT, "scripts", "ci-stage3-run.mjs");
const WORKFLOW_PATH = join(ROOT, ".github", "workflows", "ci.yml");

function readWorkflow() {
  return readFileSync(WORKFLOW_PATH, "utf8");
}

function workflowJobs(text) {
  const jobs = new Map();
  let inJobs = false;
  let current = null;
  let lines = [];
  for (const line of text.split(/\r?\n/)) {
    if (/^jobs:\s*$/.test(line)) {
      inJobs = true;
      continue;
    }
    if (!inJobs) continue;
    const start = line.match(/^  ([A-Za-z0-9_-]+):\s*$/);
    if (start) {
      if (current !== null) jobs.set(current, lines.join("\n"));
      current = start[1];
      lines = [];
      continue;
    }
    if (current !== null) lines.push(line);
  }
  if (current !== null) jobs.set(current, lines.join("\n"));
  return jobs;
}

function withFixture(files, fn) {
  const temp = mkdtempSync(join(tmpdir(), "ci-stage3-test-"));
  try {
    mkdirSync(join(temp, "scripts"), { recursive: true });
    for (const [name, content] of Object.entries(files)) {
      writeFileSync(join(temp, "scripts", name), content);
    }
    return fn(temp);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

function unitFixtureFiles(count = 9) {
  const files = {};
  for (let index = 1; index <= count; index += 1) {
    files[`stage3b-unit-${index}.test.mjs`] = 'import test from "node:test"; test("ok", () => {});\n';
  }
  return files;
}

const PASS_TEST = 'import test from "node:test";\nimport assert from "node:assert/strict";\ntest("pass", () => assert.equal(1, 1));\n';
const SKIP_TEST = 'import test from "node:test";\ntest("skip", { skip: "environment missing" }, () => {});\n';

function runRunner(args, { env = {}, cwd = ROOT } = {}) {
  const result = spawnSync(process.execPath, [RUNNER, ...args], {
    cwd,
    encoding: "utf8",
    env: {
      ...process.env,
      GITHUB_STEP_SUMMARY: "",
      CI_STAGE3_RECORD: "",
      ...env,
    },
  });
  let record = null;
  const match = result.stdout.match(/^CI-STAGE3-RESULT (.+)$/m);
  if (match) record = JSON.parse(match[1]);
  return { ...result, record };
}

test("CIの既存ジョブと検証手順を弱めていない", () => {
  const text = readWorkflow();
  assert.match(text, /^on:\s*$/m);
  assert.match(text, /^permissions:\n  contents: read$/m);
  assert.equal(text.includes("pull_request_target"), false);
  const jobs = workflowJobs(text);
  for (const name of [
    "rust", "wasm", "typescript", "contracts-base", "contracts-automation",
    "contracts-gc", "contracts-stage", "contracts", "musl", "container",
  ]) {
    assert.equal(jobs.has(name), true, `missing existing job: ${name}`);
  }
  const expectations = {
    rust: [
      "cargo fmt --all -- --check",
      "scripts/check-zero-deps.sh",
      "cargo clippy --workspace --all-targets -- -D warnings",
      "deploy/native/up.sh",
      "cargo test --workspace",
      "shirokuma-server-debug",
    ],
    wasm: [
      "cargo build -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-unknown-unknown",
      "cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1",
    ],
    typescript: [
      "apps/edge/scripts/build-core.sh",
      "cargo build -p shirokuma-server",
      "pnpm typecheck",
      "pnpm test",
      "node deploy/cloudflare/test-restore-account.mjs",
      "bash scripts/ai-contracts.sh",
    ],
    "contracts-base": [
      "scripts/contracts.sh",
      "SHIROKUMA_BROWSER_TEST",
      "scripts/assistant-contracts.sh",
    ],
    "contracts-automation": [
      "scripts/gc-contracts.sh",
      "LH_TEST: stream",
      "LH_TEST: task",
      "LH_TEST: resource-monitor",
      "LH_TEST: ml",
      "scripts/ai-sql-contracts.sh",
    ],
    "contracts-gc": [
      "scripts/gc-contracts.sh",
      "LH_TEST: routines",
      "LH_TEST: clone",
      "LH_TEST: merge",
      "LH_TEST: metadata",
      "LH_TEST: gc",
    ],
    "contracts-stage": [
      "scripts/stage-contracts.sh",
      "LH_TEST: ingest",
      "LH_TEST: copy",
    ],
    contracts: [
      "contracts-base",
      "contracts-automation",
      "contracts-gc",
      "contracts-stage",
      'if [[ "$BASE_RESULT" != success',
    ],
    musl: [
      "apps/warehouse/scripts/build-engine.sh",
      "100000000",
      "--max-lifetime 5",
      "shirokuma-server-musl",
    ],
    container: [
      "deploy/cloudflare/check.sh",
      "deploy/native/test.sh",
      "deploy/cloudflare/test_restore_iceberg.py",
    ],
  };
  for (const [job, needles] of Object.entries(expectations)) {
    const block = jobs.get(job);
    for (const needle of needles) {
      assert.equal(block.includes(needle), true, `${job}: missing ${needle}`);
    }
  }
});

test("CIに単体・隔離スタック・独立ADBC・Flight SQLの必須ジョブがある", () => {
  const text = readWorkflow();
  const jobs = workflowJobs(text);
  for (const name of ["stage3-unit", "stage3-isolated", "stage3-adbc", "stage3-flightsql"]) {
    assert.equal(jobs.has(name), true, `missing job: ${name}`);
    assert.equal(jobs.get(name).includes("actions/checkout@v4"), true, `${name}: checkout`);
  }
  assert.equal(text.includes("stage3b-restore*.test.mjs"), true);

  const unit = jobs.get("stage3-unit");
  for (const needle of [
    "pnpm install --frozen-lockfile",
    "actions/setup-python@",
    'python-version: "3.12"',
    "pytest==9.2.0",
    "pyarrow==27.0.0",
    "fastavro==1.14.0",
    "https://github.com/duckdb/duckdb/releases/download/v2.0.1/duckdb-cli-linux-amd64.tar.gz",
    "b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca  $tarball\" | sha256sum -c -",
    'tar -xzf "$tarball" -C "$RUNNER_TEMP/duckdb-cli"',
    '"$RUNNER_TEMP/duckdb-cli/duckdb" --version',
    'echo "$RUNNER_TEMP/duckdb-cli" >> "$GITHUB_PATH"',
    "node --test scripts/ci-stage3*.test.mjs",
    "SHIROKUMA_TEST_PYTHON",
    "scripts/ci-stage3-run.mjs node unit --min-tests 99",
    "unittest stage3b-physical --min 5",
    "scripts/stage3b-physical.test.py",
    "unittest stage3c-matrix-probe --min 17",
    "scripts/stage3c-matrix-probe.test.py",
    "pytest python-client --min 68",
    "clients/python/tests",
  ]) {
    assert.equal(unit.includes(needle), true, `stage3-unit: missing ${needle}`);
  }
  assert.equal(unit.includes("duckdb_cli-linux-amd64.zip"), false, "stage3-unit: stale DuckDB zip URL");
  assert.equal(unit.includes("unzip "), false, "stage3-unit: stale unzip step");

  const isolated = jobs.get("stage3-isolated");
  for (const needle of [
    "pnpm install --frozen-lockfile",
    "apps/edge/scripts/build-core.sh",
    "cargo build -p shirokuma-server",
    "pnpm --dir apps/edge build:node",
    "actions/setup-python@",
    'python-version: "3.12"',
    "-m pip install --only-binary=:all: uv==0.9.28",
    "uv run --with fastavro==1.14.0 python -B -c 'import fastavro'",
    "uv run --offline --with fastavro==1.14.0 python -B -c 'import fastavro'",
    "bash scripts/ci-stage3-isolated.sh",
  ]) {
    assert.equal(isolated.includes(needle), true, `stage3-isolated: missing ${needle}`);
  }
  let previousIndex = -1;
  for (const needle of [
    "actions/setup-python@",
    "-m pip install --only-binary=:all: uv==0.9.28",
    "uv run --with fastavro==1.14.0 python -B -c 'import fastavro'",
    "uv run --offline --with fastavro==1.14.0 python -B -c 'import fastavro'",
    "bash scripts/ci-stage3-isolated.sh",
    "bash scripts/quickstart.sh ci-prepare",
    "bash scripts/quickstart.sh ci-test",
  ]) {
    const index = isolated.indexOf(needle);
    assert.ok(index > previousIndex, `stage3-isolated: out of order: ${needle}`);
    previousIndex = index;
  }

  const adbc = jobs.get("stage3-adbc");
  for (const needle of [
    "actions/setup-python@",
    'python-version: "3.12"',
    "pytest==9.2.0",
    "pyarrow==27.0.0",
    "adbc-driver-manager==1.13.0",
    "scripts/ci-stage3-run.mjs cargo adbc-rust --min 11",
    "cargo test --manifest-path clients/adbc/Cargo.toml --locked",
    "cargo build --manifest-path clients/adbc/Cargo.toml --locked",
    "LH_ADBC_LIB:",
    "clients/adbc/target/debug/libadbc_driver_shirokumalh.so",
    "pytest adbc-python --min 22",
    "clients/adbc/tests",
  ]) {
    assert.equal(adbc.includes(needle), true, `stage3-adbc: missing ${needle}`);
  }

  const flightsql = jobs.get("stage3-flightsql");
  for (const needle of [
    "actions/setup-go@",
    "go-version-file: native/flight/go.mod",
    "cache-dependency-path: native/flight/go.sum",
    "actions/setup-python@",
    "adbc-driver-manager==1.13.0",
    "adbc-driver-flightsql==1.13.0",
    "go flightsql-go --min 16 --cwd native/flight -- go test -count=1 -v ./...",
    "pytest flightsql-python --min 9 --cwd native/flight/tests",
    "test_flightsql.py",
  ]) {
    assert.equal(flightsql.includes(needle), true, `stage3-flightsql: missing ${needle}`);
  }
});

test("隔離スタックスクリプトが既存のポート・ビルド・掃除手順に一致する", () => {
  const script = readFileSync(join(ROOT, "scripts", "ci-stage3-isolated.sh"), "utf8");
  for (const needle of [
    "127.0.0.1:28333:8333",
    "127.0.0.1:28181:8181",
    "-volume.max=1000",
    "'s/1024\"/32\", \"-volume.max=1000\"/'",
    "lh3ci-$(openssl rand -hex 6)",
    "mktemp -d",
    'docker compose -p "$project" -f "$compose" up -d',
    "lakekeeper-setup",
    "http://localhost:28181/management/v1/warehouse",
    "http://localhost:28333/",
    "trap cleanup EXIT",
    'down -v --remove-orphans',
    "rm -rf \"$work\"",
    "node scripts/ci-stage3-run.mjs node isolated --min-tests 2",
  ]) {
    assert.equal(script.includes(needle), true, `isolated script: missing ${needle}`);
  }
  assert.equal(script.includes("--pull never"), false, "fresh CI must be able to pull images");
  assert.equal(script.includes("./s3.json:"), true);
  assert.equal(script.includes("$root/deploy/native/s3.json:"), true);
  assert.equal(script.includes("$root/deploy/native/setup-lakekeeper.sh:"), true);
  assert.equal(script.includes("deploy/native/compose.yaml"), true);

  const catalogTest = readFileSync(join(ROOT, "scripts", "stage3b-catalog.test.mjs"), "utf8");
  const restoreVerify = readFileSync(join(ROOT, "scripts", "stage3b-restore-verify.mjs"), "utf8");
  assert.match(catalogTest, /const LAKEKEEPER = "http:\/\/localhost:28181";/);
  assert.match(catalogTest, /const S3 = "http:\/\/localhost:28333";/);
  assert.match(restoreVerify, /ISOLATED_LAKEKEEPER_ORIGIN = "http:\/\/localhost:28181";/);
  assert.match(restoreVerify, /ISOLATED_S3_ENDPOINT = "http:\/\/localhost:28333";/);
  assert.match(catalogTest, /target\/debug\/shirokuma-server/);
});

test("Node試験の分類は新規restore単体を単体へ、catalogを隔離スタックへ分ける", () => {
  const files = {
    ...unitFixtureFiles(9),
    "stage3b-restore-verify.test.mjs": PASS_TEST,
    "stage3b-restore-transfer.test.mjs": PASS_TEST,
    "stage3b-catalog.test.mjs": PASS_TEST,
    "ci-stage3-other.test.mjs": PASS_TEST,
  };
  withFixture(files, (temp) => {
    assert.equal(classifyStage3Test("stage3b-catalog.test.mjs"), "isolated");
    assert.equal(classifyStage3Test("stage3b-restore-verify.test.mjs"), "unit");
    assert.equal(classifyStage3Test("stage3b-restore-transfer.test.mjs"), "unit");
    assert.equal(classifyStage3Test("stage3b-observe.test.mjs"), "unit");
    assert.equal(classifyStage3Test("stage3d-extra.test.mjs"), "unit");
    assert.equal(classifyStage3Test("ci-stage3-other.test.mjs"), null);
    const unit = selectStage3NodeTests(temp, "unit");
    assert.equal(unit.length, 11);
    assert.equal(unit.includes("scripts/stage3b-restore-verify.test.mjs"), true);
    assert.equal(unit.includes("scripts/stage3b-restore-transfer.test.mjs"), true);
    assert.equal(unit.includes("scripts/stage3b-catalog.test.mjs"), false);
    const isolated = selectStage3NodeTests(temp, "isolated");
    assert.deepEqual(isolated, ["scripts/stage3b-catalog.test.mjs"]);
  });
  withFixture({ ...unitFixtureFiles(10), "stage3b-catalog.test.mjs": PASS_TEST }, (temp) => {
    assert.throws(() => selectStage3NodeTests(temp, "unit"), /stage3b-restore\*\.test\.mjs/);
  });
  withFixture({ ...unitFixtureFiles(9), "stage3b-restore-a.test.mjs": PASS_TEST }, (temp) => {
    assert.throws(() => selectStage3NodeTests(temp, "isolated"), /stage3b-catalog\.test\.mjs/);
  });
  withFixture(unitFixtureFiles(9), (temp) => {
    assert.throws(() => selectStage3NodeTests(temp, "unit"), /unit node test files 9 < required 10/);
  });
  const realUnit = selectStage3NodeTests(ROOT, "unit");
  assert.ok(realUnit.length >= 10);
  assert.equal(realUnit.includes("scripts/stage3d-package.test.mjs"), true);
  assert.equal(realUnit.includes("scripts/stage3b-restore-verify.test.mjs"), true);
  assert.equal(realUnit.includes("scripts/stage3b-catalog.test.mjs"), false);
  assert.equal(realUnit.includes("scripts/ci-stage3-ci.test.mjs"), false);
});

test("TAP集計は合格件数を返しskip・失敗・未実行を拒否する", () => {
  const pass = "# tests 4\n# pass 4\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n";
  const result = evaluateTap(pass);
  assert.equal(result.ok, true);
  assert.equal(result.tests, 4);
  assert.equal(result.passed, 4);
  for (const [text, pattern] of [
    ["# tests 2\n# pass 1\n# fail 0\n# cancelled 0\n# skipped 1\n# todo 0\n", /skipped=1/],
    ["# tests 1\n# pass 0\n# fail 1\n# cancelled 0\n# skipped 0\n# todo 0\n", /failed=1/],
    ["# tests 1\n# pass 0\n# fail 0\n# cancelled 1\n# skipped 0\n# todo 0\n", /cancelled=1/],
    ["# tests 1\n# pass 0\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 1\n", /todo=1/],
    ["# tests 0\n# pass 0\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n", /no tests executed/],
    ["not tap", /missing TAP summary/],
  ]) {
    const bad = evaluateTap(text);
    assert.equal(bad.ok, false);
    assert.ok(bad.errors.some((error) => pattern.test(error)), `${pattern} in ${bad.errors}`);
  }
});

test("pytest/unittest/cargo/go集計は件数を記録しskip・失敗・不足を拒否する", () => {
  const pytestOk = evaluatePytest("68 passed in 1.76s\n", { exitCode: 0, minTests: 68 });
  assert.equal(pytestOk.ok, true);
  assert.equal(pytestOk.tests, 68);
  assert.equal(pytestOk.passed, 68);
  const pytestSkip = evaluatePytest("22 passed, 1 skipped in 14.65s\n", { exitCode: 0, minTests: 22 });
  assert.equal(pytestSkip.ok, false);
  assert.ok(pytestSkip.errors.some((error) => /skipped=1/.test(error)));
  assert.equal(evaluatePytest("1 passed in 0.10s\n", { exitCode: 0, minTests: 2 }).ok, false);
  assert.equal(evaluatePytest("1 failed, 2 passed in 0.10s\n", { exitCode: 1, minTests: 1 }).ok, false);
  assert.equal(evaluatePytest("no tests ran in 0.01s\n", { exitCode: 0, minTests: 0 }).ok, false);
  assert.equal(evaluatePytest("2 passed, 1 warning in 0.10s\n", { exitCode: 0, minTests: 2 }).ok, true);

  const unittestOk = evaluateUnittest("Ran 5 tests in 0.061s\n\nOK\n", { exitCode: 0, minTests: 5 });
  assert.equal(unittestOk.ok, true);
  assert.equal(unittestOk.tests, 5);
  assert.equal(evaluateUnittest("Ran 5 tests in 0.061s\n\nOK (skipped=1)\n", { exitCode: 0, minTests: 5 }).ok, false);
  assert.equal(evaluateUnittest("Ran 5 tests in 0.061s\n\nFAILED (failures=1, errors=1)\n", { exitCode: 1, minTests: 5 }).ok, false);
  assert.equal(evaluateUnittest("Ran 4 tests in 0.061s\n\nOK\n", { exitCode: 0, minTests: 5 }).ok, false);

  const cargoLine = "test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
  const cargoOk = evaluateCargoTest(cargoLine, { exitCode: 0, minTests: 11 });
  assert.equal(cargoOk.ok, true);
  assert.equal(cargoOk.passed, 11);
  assert.equal(
    evaluateCargoTest("test result: ok. 11 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n", { exitCode: 0, minTests: 11 }).ok,
    false,
  );
  assert.equal(evaluateCargoTest("no results\n", { exitCode: 0, minTests: 1 }).ok, false);

  const goOk = evaluateGoTest("--- PASS: TestA (0.00s)\n--- PASS: TestB (0.00s)\nok\tshirokumalh.local/native/flight\t0.1s\n", { exitCode: 0, minTests: 2 });
  assert.equal(goOk.ok, true);
  assert.equal(goOk.passed, 2);
  assert.equal(evaluateGoTest("--- SKIP: TestA (0.00s)\nok\tx\t0.1s\n", { exitCode: 0, minTests: 1 }).ok, false);
  assert.equal(evaluateGoTest("--- FAIL: TestA (0.00s)\nok\tx\t0.1s\n", { exitCode: 1, minTests: 1 }).ok, false);
  assert.equal(evaluateGoTest("ok\tx\t0.1s\n", { exitCode: 0, minTests: 1 }).ok, false);
});

test("runnerは単体のrestore試験と隔離catalog試験の件数を記録しskip・未実行で終了コード1になる", () => {
  withFixture(
    { ...unitFixtureFiles(9), "stage3b-restore-verify.test.mjs": PASS_TEST },
    (temp) => {
      const recordPath = join(temp, "record.jsonl");
      const summaryPath = join(temp, "summary.md");
      const result = runRunner(["node", "unit", "--root", temp, "--min-tests", "10"], {
        env: { CI_STAGE3_RECORD: recordPath, GITHUB_STEP_SUMMARY: summaryPath },
      });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.record.ok, true);
      assert.equal(result.record.suite, "node-unit");
      assert.equal(result.record.files, 10);
      assert.equal(result.record.tests, 10);
      assert.equal(result.record.passed, 10);
      assert.equal(result.record.skipped, 0);
      assert.equal(result.record.perFile.some((item) => item.file === "scripts/stage3b-restore-verify.test.mjs"), true);
      const lines = readFileSync(recordPath, "utf8").trim().split("\n");
      assert.equal(lines.length, 1);
      assert.equal(JSON.parse(lines[0]).suite, "node-unit");
      assert.match(readFileSync(summaryPath, "utf8"), /CI-STAGE3 PASS `node-unit`/);
    },
  );
  withFixture(
    { ...unitFixtureFiles(10) },
    (temp) => {
      const result = runRunner(["node", "unit", "--root", temp, "--min-tests", "10"]);
      assert.equal(result.status, 1);
      assert.match(result.stderr + result.stdout, /stage3b-restore\*\.test\.mjs/);
      assert.equal(result.record.ok, false);
    },
  );
  withFixture({ "stage3b-catalog.test.mjs": PASS_TEST }, (temp) => {
    const result = runRunner(["node", "isolated", "--root", temp, "--min-tests", "1"], {
      env: { CI_STAGE3_RECORD: join(temp, "record.jsonl") },
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.record.ok, true);
    assert.equal(result.record.suite, "node-isolated");
    assert.equal(result.record.files, 1);
    assert.equal(result.record.tests, 1);
    assert.equal(result.record.passed, 1);
    assert.equal(result.record.skipped, 0);
    assert.deepEqual(
      result.record.perFile.map((item) => item.file),
      ["scripts/stage3b-catalog.test.mjs"],
    );
  });
  withFixture({ "stage3b-catalog.test.mjs": SKIP_TEST }, (temp) => {
    const result = runRunner(["node", "isolated", "--root", temp, "--min-tests", "1"]);
    assert.equal(result.status, 1, result.stdout);
    assert.equal(result.record.ok, false);
    assert.equal(result.record.skipped, 1);
    assert.ok(result.record.errors.some((error) => /skipped=1/.test(error)));
  });
  withFixture({ "stage3b-restore-verify.test.mjs": PASS_TEST }, (temp) => {
    const result = runRunner(["node", "isolated", "--root", temp, "--min-tests", "1"]);
    assert.equal(result.status, 1);
    assert.match(result.stderr + result.stdout, /stage3b-catalog\.test\.mjs/);
    assert.equal(result.record.ok, false);
  });
});

test("runnerはコマンド試験の最低件数不足とskipを失敗として記録する", () => {
  const onePass = ["pytest", "fake", "--min", "2", "--", process.execPath, "-e", "console.log('1 passed in 0.01s')"];
  const tooFew = runRunner(onePass);
  assert.equal(tooFew.status, 1);
  assert.equal(tooFew.record.ok, false);
  assert.ok(tooFew.record.errors.some((error) => /passed=1 < required 2/.test(error)));
  const enough = runRunner(["pytest", "fake", "--min", "1", "--", process.execPath, "-e", "console.log('1 passed in 0.01s')"]);
  assert.equal(enough.status, 0, enough.stderr);
  assert.equal(enough.record.tests, 1);
  assert.equal(enough.record.passed, 1);
  const skipped = runRunner([
    "pytest", "fake", "--min", "1", "--", process.execPath, "-e",
    "console.log('1 passed, 1 skipped in 0.01s')",
  ]);
  assert.equal(skipped.status, 1);
  assert.equal(skipped.record.skipped, 1);
});

test("IR-05のCI運用記録に単体・隔離・必須件数・未実行方針がある", () => {
  const doc = readFileSync(join(ROOT, "docs", "ops", "stage3-ir-ci.md"), "utf8");
  for (const needle of [
    "stage3-unit",
    "stage3-isolated",
    "stage3-adbc",
    "stage3-flightsql",
    "stage3b-restore*.test.mjs",
    "28181",
    "28333",
    "skip",
    "未実行",
    "件数",
    "CI",
  ]) {
    assert.equal(doc.includes(needle), true, `docs/ops/stage3-ir-ci.md: missing ${needle}`);
  }
});
