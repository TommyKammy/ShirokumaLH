#!/usr/bin/env node
// observation-guard: local-only independent monitoring CLI. Node.js standard library only.
import { readFileSync } from "node:fs";
import { EXIT, GuardError, parseCliTime, readTextFile } from "./lib/fsutil.mjs";
import {
  carryoverUsage,
  getStatus,
  initObservation,
  recordFinish,
  recordLaunch,
  recordUsage,
  writeHeartbeat,
} from "./lib/ledger.mjs";
import { auditSettings, auditWranglerConfigs, parseJsonc } from "./lib/audit.mjs";
import {
  emergencyStop,
  initSimulation,
  runSimPrimary,
  SIM_FAIL_ACTIONS,
  simulateStop,
  watchObservation,
} from "./lib/stop.mjs";

const USAGE = `observation-guard (local only, no production operations)

Usage:
  node cli.mjs init --state DIR --config FILE
  node cli.mjs record --state DIR --observation ID --event FILE|- [--now TIME]
  node cli.mjs launch --state DIR --observation ID --launch FILE|- [--now TIME]
  node cli.mjs finish --state DIR --observation ID --finish FILE|- [--now TIME]
  node cli.mjs carryover --state DIR --from OBS --to OBS [--now TIME]
  node cli.mjs heartbeat --state DIR --observation ID [--at TIME]
  node cli.mjs status --state DIR --observation ID [--now TIME]
  node cli.mjs audit-config --settings FILE
  node cli.mjs audit-config --warehouse FILE --edge FILE
  node cli.mjs sim-init --state DIR --observation ID [--instances N] [--fail ACTION]... [--now TIME]
  node cli.mjs sim-primary --state DIR --observation ID [--beats N] [--interval-ms MS]
  node cli.mjs sim-stop --state DIR --observation ID [--now TIME] [--trigger NAME]
  node cli.mjs emergency-stop --state DIR --observation ID [--reason CODE] [--now TIME]
  node cli.mjs watch --state DIR --observation ID [--poll-ms MS] [--lock-timeout-ms MS] [--once]

Exit codes: 0 = OK/allowed/pass, 1 = blocked/stopped/mismatch, 2 = input/state error.
TIME is ISO-8601 with timezone or epoch milliseconds. Simulated stop failures: ${SIM_FAIL_ACTIONS.join(", ")}.
`;

function usageError(message = "invalid arguments") {
  return new GuardError("usage", `${message}\n${USAGE}`, EXIT.ERROR);
}

function parseOptions(args, definitions) {
  const out = {};
  for (const [name, def] of Object.entries(definitions)) {
    if (def.multi) out[name] = [];
    else if (def.boolean) out[name] = false;
    else out[name] = undefined;
  }
  let i = 0;
  while (i < args.length) {
    const token = args[i];
    if (!token.startsWith("--")) throw usageError("unexpected positional argument");
    const defs = definitions[token];
    if (!defs) throw usageError(`unknown option: ${token}`);
    if (defs.boolean) {
      if (out[token] === true) throw usageError(`duplicate option: ${token}`);
      out[token] = true;
      i += 1;
      continue;
    }
    if (i + 1 >= args.length) throw usageError(`missing value for ${token}`);
    const value = args[i + 1];
    if (defs.multi) {
      out[token].push(value);
    } else {
      if (out[token] !== undefined) throw usageError(`duplicate option: ${token}`);
      out[token] = value;
    }
    i += 2;
  }
  for (const [name, def] of Object.entries(definitions)) {
    if (def.required) {
      if (def.multi ? out[name].length === 0 : out[name] === undefined) {
        throw usageError(`missing required option: ${name}`);
      }
    }
  }
  return out;
}

function parseIntegerFlag(value, name, { min = Number.MIN_SAFE_INTEGER, max = Number.MAX_SAFE_INTEGER } = {}) {
  if (typeof value !== "string" || !/^(?:0|[1-9][0-9]*)$/.test(value)) {
    throw usageError(`${name} must be a non-negative integer`);
  }
  const parsed = Number(value);
  if (!Number.isSafeInteger(parsed) || parsed < min || parsed > max) {
    throw usageError(`${name} is out of range`);
  }
  return parsed;
}

function parseCliNow(value, label) {
  if (value === undefined) return undefined;
  return parseCliTime(value, label).ms;
}

function readInputJson(path, label) {
  let text;
  if (path === "-") {
    try {
      text = readFileSync(0, "utf8");
    } catch {
      throw new GuardError("stdin_read_failed");
    }
  } else {
    text = readTextFile(path, { maxBytes: 1024 * 1024 });
  }
  if (text.length > 1024 * 1024) throw new GuardError(`${label}_too_large`);
  try {
    return JSON.parse(text);
  } catch {
    throw new GuardError("invalid_json", `${label} is not valid JSON`);
  }
}

function printJson(value) {
  process.stdout.write(JSON.stringify(value, null, 2) + "\n");
}

async function run(argv) {
  if (argv.length === 0 || argv[0] === "help" || argv[0] === "--help" || argv[0] === "-h") {
    process.stdout.write(USAGE);
    return EXIT.OK;
  }
  const [command, ...rest] = argv;
  if (command === "init") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--config": { required: true },
    });
    const rawConfig = (() => {
      const text = readTextFile(opts["--config"], { maxBytes: 1024 * 1024 });
      try {
        return JSON.parse(text);
      } catch {
        throw new GuardError("invalid_json", "config is not valid JSON");
      }
    })();
    const config = initObservation({ stateDir: opts["--state"], config: rawConfig });
    printJson({ ok: true, observationId: config.observationId, config });
    return EXIT.OK;
  }
  if (command === "record") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--event": { required: true },
      "--now": {},
    });
    const event = readInputJson(opts["--event"], "event");
    const result = recordUsage({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      event,
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson({ ok: true, observationId: opts["--observation"], ...result });
    return EXIT.OK;
  }
  if (command === "launch") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--launch": { required: true },
      "--now": {},
    });
    const launch = readInputJson(opts["--launch"], "launch");
    const result = recordLaunch({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      launch,
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson({ ok: result.allowed, observationId: opts["--observation"], ...result });
    return result.allowed ? EXIT.OK : EXIT.BLOCKED;
  }
  if (command === "finish") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--finish": { required: true },
      "--now": {},
    });
    const finish = readInputJson(opts["--finish"], "finish");
    const result = recordFinish({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      finish,
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson({ ok: true, observationId: opts["--observation"], ...result });
    return EXIT.OK;
  }
  if (command === "carryover") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--from": { required: true },
      "--to": { required: true },
      "--now": {},
    });
    const result = carryoverUsage({
      stateDir: opts["--state"],
      fromObservationId: opts["--from"],
      toObservationId: opts["--to"],
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson(result);
    return EXIT.OK;
  }
  if (command === "heartbeat") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--at": {},
    });
    const result = writeHeartbeat({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      at: parseCliNow(opts["--at"], "at"),
    });
    printJson(result);
    return EXIT.OK;
  }
  if (command === "status") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--now": {},
    });
    const result = getStatus({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson(result);
    return result.allowed ? EXIT.OK : EXIT.BLOCKED;
  }
  if (command === "audit-config") {
    const opts = parseOptions(rest, {
      "--settings": {},
      "--warehouse": {},
      "--edge": {},
    });
    const hasSettings = opts["--settings"] !== undefined;
    const hasWarehouse = opts["--warehouse"] !== undefined;
    const hasEdge = opts["--edge"] !== undefined;
    if (hasSettings && (hasWarehouse || hasEdge)) throw usageError("use either --settings or --warehouse/--edge");
    let report;
    if (hasSettings) {
      const text = readTextFile(opts["--settings"], { maxBytes: 1024 * 1024 });
      report = auditSettings(parseJsonc(text));
    } else if (hasWarehouse && hasEdge) {
      const wh = parseJsonc(readTextFile(opts["--warehouse"], { maxBytes: 1024 * 1024 }));
      const edge = parseJsonc(readTextFile(opts["--edge"], { maxBytes: 1024 * 1024 }));
      report = auditWranglerConfigs(wh, edge);
    } else {
      throw usageError("audit-config requires --settings or both --warehouse and --edge");
    }
    printJson(report);
    return report.ok ? EXIT.OK : EXIT.BLOCKED;
  }
  if (command === "sim-init") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--instances": {},
      "--fail": { multi: true },
      "--now": {},
    });
    const result = initSimulation({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      instances: opts["--instances"] === undefined ? 1 : parseIntegerFlag(opts["--instances"], "--instances", { min: 0, max: 100 }),
      failActions: opts["--fail"],
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson(result);
    return EXIT.OK;
  }
  if (command === "sim-primary") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--beats": {},
      "--interval-ms": {},
    });
    const result = await runSimPrimary({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      beats: opts["--beats"] === undefined ? 3 : parseIntegerFlag(opts["--beats"], "--beats", { min: 1, max: 1000 }),
      intervalMs:
        opts["--interval-ms"] === undefined
          ? 100
          : parseIntegerFlag(opts["--interval-ms"], "--interval-ms", { min: 1, max: 60000 }),
    });
    printJson(result);
    return EXIT.OK;
  }
  if (command === "sim-stop") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--now": {},
      "--trigger": {},
    });
    const report = simulateStop({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      now: parseCliNow(opts["--now"], "now"),
      trigger: opts["--trigger"] ?? "manual_sim_stop",
    });
    printJson(report);
    return report.status === "confirmed" ? EXIT.OK : EXIT.BLOCKED;
  }
  if (command === "emergency-stop") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--reason": {},
      "--now": {},
    });
    const report = emergencyStop({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      reason: opts["--reason"] ?? "manual_emergency_stop",
      now: parseCliNow(opts["--now"], "now"),
    });
    printJson(report);
    return EXIT.BLOCKED;
  }
  if (command === "watch") {
    const opts = parseOptions(rest, {
      "--state": { required: true },
      "--observation": { required: true },
      "--poll-ms": {},
      "--lock-timeout-ms": {},
      "--once": { boolean: true },
    });
    const result = await watchObservation({
      stateDir: opts["--state"],
      observationId: opts["--observation"],
      pollMs:
        opts["--poll-ms"] === undefined
          ? 1000
          : parseIntegerFlag(opts["--poll-ms"], "--poll-ms", { min: 1, max: 60000 }),
      lockTimeoutMs:
        opts["--lock-timeout-ms"] === undefined
          ? 500
          : parseIntegerFlag(opts["--lock-timeout-ms"], "--lock-timeout-ms", { min: 1, max: 60000 }),
      once: opts["--once"],
    });
    printJson(result);
    if (result.triggered) return result.report?.status === "confirmed" ? EXIT.OK : EXIT.BLOCKED;
    return result.status?.allowed ? EXIT.OK : EXIT.BLOCKED;
  }
  throw usageError(`unknown command: ${command}`);
}

async function main() {
  try {
    const code = await run(process.argv.slice(2));
    process.exitCode = code;
  } catch (error) {
    if (error instanceof GuardError) {
      process.stderr.write(
        JSON.stringify({ ok: false, code: error.code, message: error.message }) + "\n",
      );
      process.exitCode = error.exitCode;
    } else {
      process.stderr.write(JSON.stringify({ ok: false, code: "internal_error" }) + "\n");
      process.exitCode = EXIT.ERROR;
    }
  }
}

main();
