// Shared definitions and result parsers for the Stage 3 CI runners.
//
// The isolated-stack tests use the dedicated Lakekeeper (28181) and
// SeaweedFS (28333) endpoints. Everything else under scripts/stage3*.test.mjs
// is a unit/fixture test that must not depend on an isolated stack.
import { existsSync, readdirSync } from "node:fs";
import { join } from "node:path";

export const STAGE3_TEST_PATTERN = /^stage3.*\.test\.mjs$/;
export const STAGE3_RESTORE_PATTERN = /^stage3b-restore.*\.test\.mjs$/;
export const REQUIRED_INTEGRATION_FILES = Object.freeze(["stage3b-catalog.test.mjs"]);
// Current unit suite has 10 files (99 tests) including the new
// stage3b-restore*.test.mjs regressions. Keeping the file floor catches a
// deleted or renamed suite even when the remaining files still pass.
export const MIN_UNIT_FILES = 10;

export function classifyStage3Test(name) {
  if (typeof name !== "string" || !STAGE3_TEST_PATTERN.test(name)) return null;
  if (REQUIRED_INTEGRATION_FILES.includes(name)) return "isolated";
  return "unit";
}

export function discoverStage3NodeTests(root) {
  const directory = join(root, "scripts");
  if (!existsSync(directory)) return [];
  return readdirSync(directory, { withFileTypes: true })
    .filter((entry) => entry.isFile() && STAGE3_TEST_PATTERN.test(entry.name))
    .map((entry) => entry.name)
    .sort();
}

export function selectStage3NodeTests(root, group) {
  if (group !== "unit" && group !== "isolated") {
    throw new Error(`unknown node test group: ${group}`);
  }
  const all = discoverStage3NodeTests(root);
  const buckets = { unit: [], isolated: [] };
  for (const name of all) buckets[classifyStage3Test(name)].push(`scripts/${name}`);
  if (group === "unit") {
    if (buckets.unit.length < MIN_UNIT_FILES) {
      throw new Error(
        `unit node test files ${buckets.unit.length} < required ${MIN_UNIT_FILES}`,
      );
    }
    if (!buckets.unit.some((file) => STAGE3_RESTORE_PATTERN.test(file.slice("scripts/".length)))) {
      throw new Error(
        "required unit test pattern did not match: scripts/stage3b-restore*.test.mjs",
      );
    }
    return buckets.unit;
  }
  const missingRequired = REQUIRED_INTEGRATION_FILES.filter((name) => !all.includes(name));
  if (missingRequired.length > 0) {
    throw new Error(`required isolated test missing: scripts/${missingRequired[0]}`);
  }
  return buckets.isolated;
}

function parseTapCounts(text) {
  const counts = {};
  const missing = [];
  for (const key of ["tests", "pass", "fail", "cancelled", "skipped", "todo"]) {
    const matches = [...String(text).matchAll(new RegExp(`^# ${key} (\\d+)\\s*$`, "gm"))];
    if (matches.length === 0) missing.push(key);
    else counts[key] = Number(matches[matches.length - 1][1]);
  }
  return { counts, missing };
}

export function evaluateTap(text) {
  const { counts, missing } = parseTapCounts(text);
  const errors = [];
  if (missing.length > 0) {
    errors.push(`missing TAP summary field(s): ${missing.join(", ")}`);
    return { ok: false, errors, counts, tests: 0, passed: 0, failed: 0, skipped: 0 };
  }
  if (counts.tests <= 0) errors.push("no tests executed");
  if (counts.fail !== 0) errors.push(`failed=${counts.fail}`);
  if (counts.cancelled !== 0) errors.push(`cancelled=${counts.cancelled}`);
  if (counts.skipped !== 0) errors.push(`skipped=${counts.skipped}`);
  if (counts.todo !== 0) errors.push(`todo=${counts.todo}`);
  if (counts.pass !== counts.tests) {
    errors.push(`pass=${counts.pass} does not equal tests=${counts.tests}`);
  }
  return {
    ok: errors.length === 0,
    errors,
    counts,
    tests: counts.tests,
    passed: counts.pass,
    failed: counts.fail + counts.cancelled,
    skipped: counts.skipped + counts.todo,
  };
}

export function evaluatePytest(text, { exitCode, minTests = 0 }) {
  const lines = String(text).split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  let summaryLine = null;
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    const line = lines[index];
    if (
      /\bin\s+\d+(?:\.\d+)?s\b/.test(line) &&
      /\b(?:passed|failed|skipped|errors?|deselected)\b/.test(line)
    ) {
      summaryLine = line;
      break;
    }
  }
  const errors = [];
  const counts = {
    passed: 0,
    failed: 0,
    skipped: 0,
    errors: 0,
    xfailed: 0,
    xpassed: 0,
    deselected: 0,
    warnings: 0,
  };
  if (summaryLine === null) {
    errors.push("missing pytest summary line");
  } else {
    const pattern = /(\d+)\s+(passed|failed|skipped|errors?|xfailed|xpassed|deselected|warnings?)/g;
    let found = false;
    for (const match of summaryLine.matchAll(pattern)) {
      found = true;
      const count = Number(match[1]);
      const token = match[2];
      const key = token.startsWith("error")
        ? "errors"
        : token.startsWith("warning")
          ? "warnings"
          : token;
      counts[key] += count;
    }
    if (!found) errors.push(`unparsed pytest summary: ${summaryLine}`);
  }
  if (exitCode !== 0) errors.push(`exit code ${exitCode}`);
  if (counts.failed !== 0) errors.push(`failed=${counts.failed}`);
  if (counts.errors !== 0) errors.push(`errors=${counts.errors}`);
  if (counts.skipped !== 0) errors.push(`skipped=${counts.skipped}`);
  if (counts.xfailed !== 0) errors.push(`xfailed=${counts.xfailed}`);
  if (counts.xpassed !== 0) errors.push(`xpassed=${counts.xpassed}`);
  if (counts.deselected !== 0) errors.push(`deselected=${counts.deselected}`);
  if (counts.passed < minTests) {
    errors.push(`passed=${counts.passed} < required ${minTests}`);
  }
  return {
    ok: errors.length === 0,
    errors,
    counts,
    tests: counts.passed + counts.failed + counts.skipped + counts.errors + counts.xfailed + counts.xpassed,
    passed: counts.passed,
    failed: counts.failed + counts.errors,
    skipped: counts.skipped + counts.xfailed,
  };
}

export function evaluateUnittest(text, { exitCode, minTests = 0 }) {
  const errors = [];
  const ranMatch = String(text).match(/^Ran (\d+) tests? in [\d.]+s$/m);
  let ran = 0;
  if (ranMatch === null) {
    errors.push("missing unittest ran line");
  } else {
    ran = Number(ranMatch[1]);
  }
  const lines = String(text).split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  let statusLine = null;
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    if (/^(?:OK|FAILED)(?:\s*\(.*\))?$/.test(lines[index])) {
      statusLine = lines[index];
      break;
    }
  }
  const counts = {
    ran,
    failures: 0,
    errors: 0,
    skipped: 0,
    expectedFailures: 0,
    unexpectedSuccesses: 0,
  };
  if (statusLine === null) {
    errors.push("missing unittest status line");
  } else {
    const detail = statusLine.match(/\(([^)]*)\)/);
    if (detail) {
      for (const part of detail[1].split(",")) {
        const match = part.trim().match(/^(.+?)=(\d+)$/);
        if (!match) continue;
        const key = match[1];
        const value = Number(match[2]);
        if (key === "failures") counts.failures = value;
        else if (key === "errors") counts.errors = value;
        else if (key === "skipped") counts.skipped = value;
        else if (key === "expected failures") counts.expectedFailures = value;
        else if (key === "unexpected successes") counts.unexpectedSuccesses = value;
      }
    }
    if (!statusLine.startsWith("OK")) errors.push(`unittest status=${statusLine}`);
  }
  if (exitCode !== 0) errors.push(`exit code ${exitCode}`);
  if (counts.failures !== 0) errors.push(`failures=${counts.failures}`);
  if (counts.errors !== 0) errors.push(`errors=${counts.errors}`);
  if (counts.skipped !== 0) errors.push(`skipped=${counts.skipped}`);
  if (counts.expectedFailures !== 0) errors.push(`expectedFailures=${counts.expectedFailures}`);
  if (counts.unexpectedSuccesses !== 0) errors.push(`unexpectedSuccesses=${counts.unexpectedSuccesses}`);
  if (ran < minTests) errors.push(`ran=${ran} < required ${minTests}`);
  return {
    ok: errors.length === 0,
    errors,
    counts,
    tests: ran,
    passed: Math.max(0, ran - counts.failures - counts.errors - counts.skipped - counts.expectedFailures),
    failed: counts.failures + counts.errors,
    skipped: counts.skipped + counts.expectedFailures,
  };
}

export function evaluateCargoTest(text, { exitCode, minTests = 0 }) {
  const errors = [];
  const counts = { passed: 0, failed: 0, ignored: 0, measured: 0, filteredOut: 0, resultLines: 0 };
  const pattern = /^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out;/gm;
  for (const match of String(text).matchAll(pattern)) {
    counts.resultLines += 1;
    if (match[1] !== "ok") errors.push("cargo test result is not ok");
    counts.passed += Number(match[2]);
    counts.failed += Number(match[3]);
    counts.ignored += Number(match[4]);
    counts.measured += Number(match[5]);
    counts.filteredOut += Number(match[6]);
  }
  if (counts.resultLines === 0) errors.push("missing cargo test result lines");
  if (exitCode !== 0) errors.push(`exit code ${exitCode}`);
  if (counts.failed !== 0) errors.push(`failed=${counts.failed}`);
  if (counts.ignored !== 0) errors.push(`ignored=${counts.ignored}`);
  if (counts.passed < minTests) errors.push(`passed=${counts.passed} < required ${minTests}`);
  return {
    ok: errors.length === 0,
    errors,
    counts,
    tests: counts.passed + counts.failed + counts.ignored,
    passed: counts.passed,
    failed: counts.failed,
    skipped: counts.ignored,
  };
}

export function evaluateGoTest(text, { exitCode, minTests = 0 }) {
  const errors = [];
  const output = String(text);
  const passed = [...output.matchAll(/^\s*--- PASS: .+$/gm)].length;
  const failed = [...output.matchAll(/^\s*--- FAIL: .+$/gm)].length;
  const skipped = [...output.matchAll(/^\s*--- SKIP: .+$/gm)].length;
  const packages = [...output.matchAll(/^ok\s+\S+/gm)].length;
  if (passed + failed + skipped === 0) errors.push("no Go tests executed");
  if (packages === 0 && exitCode === 0) errors.push("missing Go package ok line");
  if (exitCode !== 0) errors.push(`exit code ${exitCode}`);
  if (failed !== 0) errors.push(`failed=${failed}`);
  if (skipped !== 0) errors.push(`skipped=${skipped}`);
  if (passed < minTests) errors.push(`passed=${passed} < required ${minTests}`);
  return {
    ok: errors.length === 0,
    errors,
    counts: { passed, failed, skipped, packages },
    tests: passed + failed + skipped,
    passed,
    failed,
    skipped,
  };
}
