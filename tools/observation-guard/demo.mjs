#!/usr/bin/env node
// Reproducible local-only demo for observation-guard. No network or production operations.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const CLI = fileURLToPath(new URL("./cli.mjs", import.meta.url));
const KEEP = process.argv.includes("--keep");
const root = mkdtempSync(join(tmpdir(), "observation-guard-demo-"));

function log(line) {
  process.stdout.write(line + "\n");
}

function runCli(args, { expect } = {}) {
  const result = spawnSync(process.execPath, [CLI, ...args], {
    encoding: "utf8",
    maxBuffer: 8 * 1024 * 1024,
  });
  if (expect !== undefined) {
    assert.equal(result.status, expect, `CLI exit code for ${args.join(" ")}\nstderr: ${result.stderr}`);
  }
  let json = null;
  if (result.stdout.trim() !== "") {
    try {
      json = JSON.parse(result.stdout);
    } catch {
      throw new Error(`CLI did not emit JSON for ${args.join(" ")}: ${result.stdout}`);
    }
  }
  return { code: result.status, stdout: result.stdout, stderr: result.stderr, json };
}

function writeJson(path, value) {
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
}

function waitChild(child, label, timeoutMs = 12000) {
  return new Promise((resolve, reject) => {
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      reject(new Error(`${label} timed out`));
    }, timeoutMs);
    child.on("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.on("exit", (code, signal) => {
      clearTimeout(timer);
      let json = null;
      if (stdout.trim() !== "") {
        try {
          json = JSON.parse(stdout);
        } catch {
          // Report parsing failure below through assertions.
        }
      }
      resolve({ code, signal, stdout, stderr, json });
    });
  });
}

async function main() {
  log("[1/4] Config audit (RC1: concurrency 1, daily 900, 1 GiB, overage 0)");
  const settingsOk = join(root, "settings-ok.json");
  writeJson(settingsOk, {
    schema: "observation-guard/rc1-settings/v1",
    maxConcurrent: 1,
    dailyRunSeconds: 900,
    storageLimitBytes: 1073741824,
    overageUsd: 0,
  });
  const okAudit = runCli(["audit-config", "--settings", settingsOk], { expect: 0 });
  assert.equal(okAudit.json.ok, true);
  assert.deepEqual(okAudit.json.findings, []);

  const settingsBad = join(root, "settings-bad.json");
  writeJson(settingsBad, {
    schema: "observation-guard/rc1-settings/v1",
    maxConcurrent: 1,
    dailyRunSeconds: 900,
    storageLimitBytes: 1073741824,
    overageUsd: 2,
  });
  const badAudit = runCli(["audit-config", "--settings", settingsBad], { expect: 1 });
  assert.equal(badAudit.json.ok, false);
  assert.ok(badAudit.json.findings.some((finding) => finding.code === "overage_not_0"));

  const whRaw = join(root, "warehouse.jsonc");
  const edgeRaw = join(root, "edge.jsonc");
  const dummySecret = "DUMMY-SECRET-NOT-FOR-OUTPUT";
  writeFileSync(
    whRaw,
    `{
      // local raw fixture
      "vars": {
        "MAX_CONCURRENT_CONTAINERS": "1",
        "OVERAGE_USD": "0",
        "UNRELATED_SECRET": "${dummySecret}"
      }
    }\n`,
  );
  writeFileSync(
    edgeRaw,
    `{
      "vars": {
        "MAX_RUNNING_INSTANCES": "1",
        "DAILY_RUN_SECONDS": "900",
        "STORAGE_LIMIT_BYTES": "1073741824",
        "UNRELATED_URL": "https://example.invalid/a//b"
      }
    }\n`,
  );
  const rawAudit = runCli(["audit-config", "--warehouse", whRaw, "--edge", edgeRaw], { expect: 0 });
  assert.equal(rawAudit.json.ok, true);
  assert.ok(!rawAudit.stdout.includes(dummySecret));
  log("      OK: exact values pass; overage=2 fails; raw JSONC audit passes without echoing other vars.");

  log("[2/4] Usage ledger: per-kind events, duplicate dedupe, restart, UTC month and billing period");
  const ledgerConfig = join(root, "ledger-config.json");
  writeJson(ledgerConfig, {
    schema: "observation-guard/config/v1",
    observationId: "demo-ledger",
    window: {
      start: "2026-12-31T23:50:00.000Z",
      deadline: "2027-01-01T00:15:00.000Z",
    },
    maxTotalSeconds: 3600,
    maxConcurrent: 1,
    heartbeatTimeoutMs: 7200000,
    isolationLabel: "synthetic-isolated",
    quotas: [
      {
        name: "observation-seconds",
        metric: "seconds",
        remaining: 11000,
        otherUse: 1000,
        teardownReserve: 0,
        requested: 1000,
      },
      {
        name: "do-requests",
        metric: "counter:doRequests",
        remaining: 51000,
        otherUse: 10000,
        teardownReserve: 1000,
        requested: 4000,
      },
    ],
  });
  runCli(["init", "--state", root, "--config", ledgerConfig], { expect: 0 });
  runCli(["heartbeat", "--state", root, "--observation", "demo-ledger", "--at", "2026-12-31T23:50:00.000Z"], {
    expect: 0,
  });
  const eventFile = (name, value) => {
    const path = join(root, name);
    writeJson(path, value);
    return path;
  };
  const original = {
    eventId: "evt-original-1",
    observationId: "demo-ledger",
    kind: "original",
    at: "2026-12-31T23:59:30.000Z",
    billingPeriod: "2026-12",
    instanceType: "lite",
    durationSeconds: 300,
    isolation: "synthetic-isolated",
    counters: { doRequests: 120 },
  };
  runCli(["record", "--state", root, "--observation", "demo-ledger", "--event", eventFile("e1.json", original), "--now", "2026-12-31T23:59:35.000Z"], { expect: 0 });
  runCli(["record", "--state", root, "--observation", "demo-ledger", "--event", eventFile("e2.json", original), "--now", "2026-12-31T23:59:40.000Z"], { expect: 0 });
  runCli(["record", "--state", root, "--observation", "demo-ledger", "--event", eventFile("e3.json", {
    eventId: "evt-restore-1",
    observationId: "demo-ledger",
    kind: "restore",
    at: "2027-01-01T00:06:00.000Z",
    billingPeriod: "2027-01",
    instanceType: "lite",
    durationSeconds: 200,
    isolation: "synthetic-isolated",
    counters: { doRequests: 80 },
  }), "--now", "2027-01-01T00:06:05.000Z"], { expect: 0 });
  runCli(["record", "--state", root, "--observation", "demo-ledger", "--event", eventFile("e4.json", {
    eventId: "evt-management-1",
    observationId: "demo-ledger",
    kind: "management",
    at: "2027-01-01T00:11:00.000Z",
    billingPeriod: "2027-01",
    instanceType: "standard-1",
    durationSeconds: 100,
    isolation: "synthetic-isolated",
    counters: { doRequests: 20 },
  }), "--now", "2027-01-01T00:11:05.000Z"], { expect: 0 });
  const duplicate = runCli(["record", "--state", root, "--observation", "demo-ledger", "--event", eventFile("e5.json", original), "--now", "2027-01-01T00:11:10.000Z"], { expect: 0 });
  assert.equal(duplicate.json.duplicate, true);
  assert.equal(duplicate.json.recorded, false);

  const ledgerStatus = runCli(["status", "--state", root, "--observation", "demo-ledger", "--now", "2027-01-01T00:14:00.000Z"], { expect: 0 });
  const ls = ledgerStatus.json;
  assert.equal(ls.status, "notice");
  assert.equal(ls.totals.events, 3);
  assert.equal(ls.totals.seconds, 600);
  assert.deepEqual(ls.seconds.byKind, { original: 300, restore: 200, management: 100 });
  assert.deepEqual(Object.keys(ls.totals.byUtcMonth), ["2026-12", "2027-01"]);
  assert.deepEqual(Object.keys(ls.totals.byBillingPeriod), ["2026-12", "2027-01"]);
  assert.equal(ls.quotas[0].available, 10000);
  assert.equal(ls.quotas[0].allocation, 1000);
  assert.ok(ls.reasons.notice.includes("quota_notice:observation-seconds"));
  assert.equal(ls.totals.counters.doRequests, 220);
  log("      OK: 3 unique events / 600s total; duplicate ignored; UTC month + billing period both retained; quota <=10%.");

  log("[3/4] Separate-process heartbeat loss -> simulated stop -> 0 instances / 0 leases");
  const stopConfig = join(root, "stop-config.json");
  const now0 = Date.now();
  writeJson(stopConfig, {
    schema: "observation-guard/config/v1",
    observationId: "demo-stop",
    window: {
      start: new Date(now0 - 60 * 60 * 1000).toISOString(),
      deadline: new Date(now0 + 23 * 60 * 60 * 1000).toISOString(),
    },
    maxTotalSeconds: 3600,
    maxConcurrent: 1,
    heartbeatTimeoutMs: 800,
    isolationLabel: "synthetic-isolated",
    quotas: [
      {
        name: "do-requests",
        metric: "counter:doRequests",
        remaining: 9000,
        otherUse: 1000,
        teardownReserve: 0,
        requested: 800,
      },
    ],
  });
  runCli(["init", "--state", root, "--config", stopConfig], { expect: 0 });
  runCli(["sim-init", "--state", root, "--observation", "demo-stop", "--instances", "1"], { expect: 0 });
  runCli(["heartbeat", "--state", root, "--observation", "demo-stop"], { expect: 0 });
  const stopMeasureAt = new Date().toISOString();
  const stopMeasure = eventFile("demo-stop-measure.json", {
    eventId: "demo-stop-measure",
    observationId: "demo-stop",
    kind: "management",
    at: stopMeasureAt,
    instanceType: "lite",
    durationSeconds: 0,
    isolation: "synthetic-isolated",
    counters: { doRequests: 0 },
  });
  runCli([
    "record",
    "--state",
    root,
    "--observation",
    "demo-stop",
    "--event",
    stopMeasure,
    "--now",
    stopMeasureAt,
  ], { expect: 0 });
  const primary = spawn(process.execPath, [
    CLI,
    "sim-primary",
    "--state",
    root,
    "--observation",
    "demo-stop",
    "--beats",
    "4",
    "--interval-ms",
    "100",
  ], { stdio: ["ignore", "pipe", "pipe"] });
  await new Promise((resolve) => setTimeout(resolve, 60));
  const watchdog = spawn(process.execPath, [
    CLI,
    "watch",
    "--state",
    root,
    "--observation",
    "demo-stop",
    "--poll-ms",
    "30",
  ], { stdio: ["ignore", "pipe", "pipe"] });
  const [primaryResult, watchdogResult] = await Promise.all([
    waitChild(primary, "sim-primary"),
    waitChild(watchdog, "watch"),
  ]);
  assert.equal(primaryResult.code, 0, primaryResult.stderr);
  assert.equal(watchdogResult.code, 0, watchdogResult.stderr);
  assert.equal(watchdogResult.json.triggered, true);
  const report = watchdogResult.json.report;
  assert.equal(report.status, "confirmed");
  assert.equal(report.trigger, "monitoring_interrupted");
  assert.equal(report.runningInstances, 0);
  assert.equal(report.activeLeases, 0);
  assert.equal(report.autoResume, false);
  assert.deepEqual(report.failures, []);
  for (const action of ["ingestion", "schedules", "budget", "independent_stop", "reconcile"]) {
    assert.equal(report.actions[action].ok, true, `${action} action`);
  }
  const simDir = join(root, "observations", "demo-stop", "simulation");
  assert.equal(JSON.parse(readFileSync(join(simDir, "ingestion.json"), "utf8")).active, false);
  assert.equal(JSON.parse(readFileSync(join(simDir, "schedules.json"), "utf8")).active, false);
  const budget = JSON.parse(readFileSync(join(simDir, "budget.json"), "utf8"));
  assert.equal(budget.halted, true);
  assert.equal(budget.leases.filter((lease) => lease.active || lease.endedAt === null).length, 0);
  const instances = JSON.parse(readFileSync(join(simDir, "instances.json"), "utf8"));
  assert.equal(instances.instances.filter((instance) => instance.running).length, 0);
  assert.equal(JSON.parse(readFileSync(join(simDir, "independent-stop.json"), "utf8")).triggered, true);

  const afterStatus = runCli(["status", "--state", root, "--observation", "demo-stop"], { expect: 1 });
  assert.equal(afterStatus.json.status, "stop");
  assert.equal(afterStatus.json.allowed, false);
  const afterHeartbeat = runCli(["heartbeat", "--state", root, "--observation", "demo-stop"], { expect: 1 });
  assert.equal(JSON.parse(afterHeartbeat.stderr).code, "guard_stopped");
  const afterLaunch = runCli([
    "launch",
    "--state",
    root,
    "--observation",
    "demo-stop",
    "--launch",
    eventFile("launch-after-stop.json", {
      observationId: "demo-stop",
      launchId: "launch-after-stop",
      kind: "original",
      at: new Date().toISOString(),
      isolation: "synthetic-isolated",
    }),
  ], { expect: 1 });
  assert.equal(afterLaunch.json.allowed, false);
  assert.equal(afterLaunch.json.evaluation.status, "stop");
  log("      OK: watchdog stopped ingestion/schedules/budget/independent stop, reconciled 0 instances / 0 leases; stopped latch cannot resume.");

  log("[4/4] Injected stop failure -> unconfirmed, no automatic resume");
  const unconfirmedConfig = join(root, "unconfirmed-config.json");
  writeJson(unconfirmedConfig, {
    schema: "observation-guard/config/v1",
    observationId: "demo-stop-unconfirmed",
    window: {
      start: new Date(now0 - 60 * 60 * 1000).toISOString(),
      deadline: new Date(now0 + 23 * 60 * 60 * 1000).toISOString(),
    },
    maxTotalSeconds: 3600,
    maxConcurrent: 1,
    heartbeatTimeoutMs: 60000,
    isolationLabel: "synthetic-isolated",
    quotas: [
      {
        name: "observation-seconds",
        metric: "seconds",
        remaining: 11000,
        otherUse: 1000,
        teardownReserve: 0,
        requested: 1000,
      },
    ],
  });
  runCli(["init", "--state", root, "--config", unconfirmedConfig], { expect: 0 });
  runCli(["sim-init", "--state", root, "--observation", "demo-stop-unconfirmed", "--instances", "1", "--fail", "independent_stop"], { expect: 0 });
  const unconfirmed = runCli(["sim-stop", "--state", root, "--observation", "demo-stop-unconfirmed"], { expect: 1 });
  assert.equal(unconfirmed.json.status, "unconfirmed");
  assert.equal(unconfirmed.json.runningInstances, 1);
  assert.equal(unconfirmed.json.autoResume, false);
  assert.ok(unconfirmed.json.failures.includes("independent_stop"));
  const unconfirmedStatus = runCli(["status", "--state", root, "--observation", "demo-stop-unconfirmed"], { expect: 1 });
  assert.equal(unconfirmedStatus.json.unconfirmedStop, true);
  assert.equal(unconfirmedStatus.json.status, "stop");
  log("      OK: independent-stop failure is unconfirmed (1 running instance remains), guard remains stopped, autoResume=false.");

  log("DEMO OK");
}

try {
  await main();
  if (KEEP) {
    log(`kept temporary demo state: ${root}`);
  } else {
    rmSync(root, { recursive: true, force: true });
  }
} catch (error) {
  process.stderr.write(`DEMO FAILED: ${error instanceof Error ? error.message : String(error)}\n`);
  if (KEEP) process.stderr.write(`partial demo state: ${root}\n`);
  else rmSync(root, { recursive: true, force: true });
  process.exitCode = 1;
}
