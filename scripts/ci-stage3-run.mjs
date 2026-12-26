#!/usr/bin/env node
// Stage 3 CI runner. Executes a test set, streams its output, enforces required
// counts and zero skips/ignored tests, and records a machine-readable result.
import { spawn } from "node:child_process";
import { appendFileSync, mkdirSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  evaluateCargoTest,
  evaluateGoTest,
  evaluatePytest,
  evaluateTap,
  evaluateUnittest,
  selectStage3NodeTests,
} from "./ci-stage3-config.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function record(entry) {
  const line = `CI-STAGE3-RESULT ${JSON.stringify(entry)}`;
  console.log(line);
  const summary = process.env.GITHUB_STEP_SUMMARY;
  if (summary) {
    try {
      const status = entry.ok ? "PASS" : "FAIL";
      appendFileSync(
        summary,
        `- CI-STAGE3 ${status} \`${entry.suite}\` (${entry.kind}): ` +
          `tests=${entry.tests}, passed=${entry.passed}, failed=${entry.failed}, ` +
          `skipped=${entry.skipped}${entry.files === undefined ? "" : `, files=${entry.files}`}\n`,
      );
    } catch {
      // Summary output is best-effort; the process exit code remains decisive.
    }
  }
  const recordPath = process.env.CI_STAGE3_RECORD;
  if (recordPath) {
    try {
      const target = resolve(recordPath);
      mkdirSync(dirname(target), { recursive: true });
      appendFileSync(target, `${JSON.stringify(entry)}\n`);
    } catch {
      // Recording is best-effort; the process exit code remains decisive.
    }
  }
}

function childEnv() {
  const env = { ...process.env };
  delete env.NODE_TEST_CONTEXT;
  return env;
}

function execute(command, args, { cwd, env }) {
  return new Promise((resolvePromise) => {
    let stdout = "";
    let stderr = "";
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      resolvePromise(value);
    };
    let child;
    try {
      child = spawn(command, args, {
        cwd,
        env: childEnv(),
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch (error) {
      finish({ status: null, signal: null, stdout, stderr, error });
      return;
    }
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
      process.stdout.write(chunk);
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
      process.stderr.write(chunk);
    });
    child.on("error", (error) => {
      finish({ status: null, signal: null, stdout, stderr, error });
    });
    child.on("close", (status, signal) => {
      finish({ status, signal, stdout, stderr, error: null });
    });
  });
}

function parseOptions(tokens, { allowRoot = false, requireCommand = false } = {}) {
  const options = { root: ROOT, cwd: ROOT, min: null, positional: [], command: null };
  for (let index = 0; index < tokens.length; index += 1) {
    const token = tokens[index];
    if (token === "--") {
      options.command = tokens.slice(index + 1);
      break;
    }
    if (token === "--root" && allowRoot) {
      const value = tokens[index + 1];
      if (!value) throw new Error("--root requires a directory");
      options.root = resolve(value);
      index += 1;
      continue;
    }
    if (token === "--cwd") {
      const value = tokens[index + 1];
      if (!value) throw new Error("--cwd requires a directory");
      options.cwd = resolve(ROOT, value);
      index += 1;
      continue;
    }
    if (token === "--min" || token === "--min-tests") {
      const value = tokens[index + 1];
      if (!value || !/^\d+$/.test(value)) {
        throw new Error(`${token} requires a non-negative integer`);
      }
      options.min = Number(value);
      index += 1;
      continue;
    }
    if (token.startsWith("--")) throw new Error(`unknown option: ${token}`);
    options.positional.push(token);
  }
  if (requireCommand && (!options.command || options.command.length === 0)) {
    throw new Error("a command is required after --");
  }
  if (allowRoot && options.min === null) options.min = 0;
  return options;
}

async function runNodeGroup(group, options) {
  const suite = `node-${group}`;
  let files;
  try {
    files = selectStage3NodeTests(options.root, group);
  } catch (error) {
    record({
      suite,
      kind: "node",
      ok: false,
      files: 0,
      tests: 0,
      passed: 0,
      failed: 0,
      skipped: 0,
      errors: [error.message],
    });
    console.error(`NG: ${suite}: ${error.message}`);
    return 1;
  }

  const totals = { tests: 0, pass: 0, fail: 0, cancelled: 0, skipped: 0, todo: 0 };
  const errors = [];
  const perFile = [];
  for (const relative of files) {
    const absolute = resolve(options.root, relative);
    console.log(`== node --test ${relative}`);
    const result = await execute(
      process.execPath,
      ["--test", "--test-reporter=tap", absolute],
      { cwd: options.root, env: process.env },
    );
    const evaluated = evaluateTap(`${result.stdout}\n${result.stderr}`);
    for (const key of Object.keys(totals)) totals[key] += evaluated.counts[key] ?? 0;
    perFile.push({ file: relative, tests: evaluated.tests, passed: evaluated.passed, failed: evaluated.failed, skipped: evaluated.skipped });
    if (result.error) errors.push(`${relative}: spawn error: ${result.error.message}`);
    if (result.signal) errors.push(`${relative}: signal ${result.signal}`);
    if (result.status !== 0) errors.push(`${relative}: exit code ${result.status}`);
    if (!evaluated.ok) errors.push(`${relative}: ${evaluated.errors.join("; ")}`);
  }
  if (totals.tests < options.min) {
    errors.push(`total tests=${totals.tests} < required ${options.min}`);
  }
  const entry = {
    suite,
    kind: "node",
    ok: errors.length === 0,
    files: files.length,
    tests: totals.tests,
    passed: totals.pass,
    failed: totals.fail + totals.cancelled,
    skipped: totals.skipped + totals.todo,
    errors,
    perFile,
  };
  record(entry);
  if (errors.length > 0) {
    console.error(`NG: ${suite}: ${errors.join("; ")}`);
    return 1;
  }
  console.log(`OK: ${suite}: files=${files.length} tests=${totals.tests} passed=${totals.pass}`);
  return 0;
}

async function runCommandSuite(kind, suite, options) {
  const command = options.command[0];
  const args = options.command.slice(1);
  console.log(`== ${suite} (${kind}): ${command} ${args.join(" ")}`);
  const result = await execute(command, args, { cwd: options.cwd, env: process.env });
  const output = `${result.stdout}\n${result.stderr}`;
  const exitCode = result.status ?? 1;
  let evaluated;
  if (kind === "pytest") {
    evaluated = evaluatePytest(output, { exitCode, minTests: options.min });
  } else if (kind === "unittest") {
    evaluated = evaluateUnittest(output, { exitCode, minTests: options.min });
  } else if (kind === "cargo") {
    evaluated = evaluateCargoTest(output, { exitCode, minTests: options.min });
  } else if (kind === "go") {
    evaluated = evaluateGoTest(output, { exitCode, minTests: options.min });
  } else {
    throw new Error(`unknown suite kind: ${kind}`);
  }
  const errors = [...evaluated.errors];
  if (result.error) errors.push(`spawn error: ${result.error.message}`);
  if (result.signal) errors.push(`signal ${result.signal}`);
  const entry = {
    suite,
    kind,
    ok: errors.length === 0,
    tests: evaluated.tests,
    passed: evaluated.passed,
    failed: evaluated.failed,
    skipped: evaluated.skipped,
    counts: evaluated.counts,
    errors,
  };
  record(entry);
  if (errors.length > 0) {
    console.error(`NG: ${suite}: ${errors.join("; ")}`);
    return 1;
  }
  console.log(
    `OK: ${suite}: tests=${evaluated.tests} passed=${evaluated.passed} skipped=${evaluated.skipped}`,
  );
  return 0;
}

async function main(argv) {
  const [mode, ...rest] = argv;
  if (mode === "node") {
    const options = parseOptions(rest, { allowRoot: true });
    const group = options.positional[0];
    if (!group) throw new Error("usage: ci-stage3-run.mjs node <unit|isolated> [--root DIR] [--min-tests N]");
    return runNodeGroup(group, options);
  }
  if (["pytest", "unittest", "cargo", "go"].includes(mode)) {
    const options = parseOptions(rest, { requireCommand: true });
    if (options.min === null) throw new Error(`${mode} requires --min N`);
    const suite = options.positional[0];
    if (!suite) throw new Error(`${mode} requires a suite name`);
    return runCommandSuite(mode, suite, options);
  }
  throw new Error(
    "usage: ci-stage3-run.mjs <node unit|isolated|pytest|unittest|cargo|go> ...",
  );
}

main(process.argv.slice(2))
  .then((code) => {
    process.exitCode = code;
  })
  .catch((error) => {
    console.error(`NG: ${error.message}`);
    process.exitCode = 2;
  });
