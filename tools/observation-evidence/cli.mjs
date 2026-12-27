#!/usr/bin/env node
// Local-only CLI for Stage 3E-01B B0-07/08:
// evidence preflight and simulated teardown rehearsal.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { runLocalDemo } from "./demo.mjs";
import { preflightPath } from "./preflight.mjs";
import {
  applyTeardown,
  createTeardownPlan,
  verifyTeardown,
} from "./teardown.mjs";
import { nonEmpty } from "./util.mjs";

function parseArgs(argv) {
  const [command, ...rest] = argv;
  const options = { _: [] };
  for (let index = 0; index < rest.length; index++) {
    const arg = rest[index];
    if (arg.startsWith("--")) {
      const key = arg.slice(2);
      const next = rest[index + 1];
      if (next === undefined || next.startsWith("--")) {
        options[key] = true;
      } else {
        options[key] = next;
        index++;
      }
    } else {
      options._.push(arg);
    }
  }
  return { command, options };
}

function writeJson(path, value) {
  if (path === undefined) return;
  if (path === "-") {
    process.stdout.write(`${JSON.stringify(value, null, 2)}\n`);
    return;
  }
  const resolved = resolve(path);
  mkdirSync(dirname(resolved), { recursive: true });
  writeFileSync(resolved, `${JSON.stringify(value, null, 2)}\n`);
}

function readJson(path, label) {
  const resolved = resolve(path);
  let text;
  try {
    text = readFileSync(resolved, "utf8");
  } catch {
    throw Error(`cannot read ${label}`);
  }
  try {
    return JSON.parse(text);
  } catch {
    throw Error(`cannot parse ${label}: invalid JSON`);
  }
}

function usageText() {
  return [
    "usage (local-only; no network, credentials, or cloud operations):",
    "  node tools/observation-evidence/cli.mjs preflight --input <capture-dir> | --bundle <bundle.json> [--expect measured|synthetic] [--require-production] [--out <report.json>]",
    "  node tools/observation-evidence/cli.mjs teardown-plan --ledger <ledger.json> [--out <plan.json>]",
    "  node tools/observation-evidence/cli.mjs teardown-apply --ledger <ledger.json> --plan <plan.json> --inventory <inventory.json> --after <after-inventory.json> [--out <result.json>]",
    "  node tools/observation-evidence/cli.mjs teardown-verify --ledger <ledger.json> --plan <plan.json> --inventory <inventory.json> [--before <before-inventory.json>] [--out <result.json>]",
    "  node tools/observation-evidence/cli.mjs demo [--out <local-dir>]",
  ].join("\n");
}

function emit(io, options, value, summary) {
  if (options.out === undefined) {
    io.stdout.write(`${JSON.stringify(value, null, 2)}\n`);
  } else {
    writeJson(options.out, value);
    io.stdout.write(`${JSON.stringify({ ...summary, out: resolve(options.out) })}\n`);
  }
}

export function main(argv = process.argv.slice(2), io = { stdout: process.stdout, stderr: process.stderr }) {
  const { command, options } = parseArgs(argv);
  try {
    if (command === "preflight") {
      if (nonEmpty(options.input) === nonEmpty(options.bundle)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      if (options.expect !== undefined && !["measured", "synthetic"].includes(options.expect)) {
        io.stderr.write("--expect must be measured or synthetic\n");
        return 2;
      }
      const target = nonEmpty(options.input) ? options.input : options.bundle;
      const report = preflightPath(target, {
        expect: options.expect,
        requireProduction: options["require-production"] === true,
      });
      emit(io, options, report, {
        verdict: report.verdict,
        production_eligible: report.production_eligible,
        failures: report.failures.length,
      });
      return report.verdict === "PASS" || report.verdict === "REHEARSAL_PASS" ? 0 : 1;
    }
    if (command === "teardown-plan") {
      if (!nonEmpty(options.ledger)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      const ledger = readJson(options.ledger, "ledger");
      const result = createTeardownPlan(ledger);
      const output = result.ok ? result.plan : { schema: "observation-evidence-teardown/v1", verdict: "HALTED", failures: result.failures };
      emit(io, options, output, {
        verdict: result.verdict,
        failures: result.failures.length,
        actions: result.plan?.actions?.length ?? 0,
      });
      return result.ok ? 0 : 1;
    }
    if (command === "teardown-apply") {
      if (!nonEmpty(options.ledger) || !nonEmpty(options.plan) || !nonEmpty(options.inventory) || !nonEmpty(options.after)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      const ledger = readJson(options.ledger, "ledger");
      const plan = readJson(options.plan, "plan");
      const inventory = readJson(options.inventory, "inventory");
      const result = applyTeardown({ ledger, plan, inventory });
      if (result.after_inventory !== null) writeJson(options.after, result.after_inventory);
      const { after_inventory: _after, ...summaryResult } = result;
      emit(io, options, summaryResult, {
        verdict: result.verdict,
        halted: result.halted,
        actions_applied: result.actions_applied.length,
        already_clean: result.already_clean,
        failures: result.failures.length,
      });
      return result.verdict === "PASS" ? 0 : 1;
    }
    if (command === "teardown-verify") {
      if (!nonEmpty(options.ledger) || !nonEmpty(options.plan) || !nonEmpty(options.inventory)) {
        io.stderr.write(`${usageText()}\n`);
        return 2;
      }
      const ledger = readJson(options.ledger, "ledger");
      const plan = readJson(options.plan, "plan");
      const inventory = readJson(options.inventory, "inventory");
      const beforeInventory = nonEmpty(options.before) ? readJson(options.before, "before inventory") : undefined;
      const result = verifyTeardown({ ledger, plan, inventory, beforeInventory });
      emit(io, options, result, {
        verdict: result.verdict,
        failures: result.failures.length,
        residual_resources: result.residual_resources.length,
      });
      return result.verdict === "PASS" ? 0 : 1;
    }
    if (command === "demo") {
      const outDir = nonEmpty(options.out) ? options.out : undefined;
      const result = runLocalDemo(outDir);
      io.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
      return result.passed ? 0 : 1;
    }
    if (command === "help" || command === "--help" || command === "-h") {
      io.stdout.write(`${usageText()}\n`);
      return 0;
    }
    io.stderr.write(`${usageText()}\n`);
    return 2;
  } catch (error) {
    io.stderr.write(`observation-evidence: ${String(error?.message ?? error)}\n`);
    return 2;
  }
}

const isMain = process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  process.exitCode = main();
}
