import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { GuardError } from "../lib/fsutil.mjs";
import {
  getStatus,
  observationPaths,
  recordLaunch,
  recordUsage,
  writeHeartbeat,
} from "../lib/ledger.mjs";
import {
  emergencyStop,
  initSimulation,
  SIM_FAIL_ACTIONS,
  simulateStop,
} from "../lib/stop.mjs";
import {
  baseConfig,
  launchPayload,
  makeState,
  measurementEvent,
  setupObservation,
  T0,
} from "./helpers.mjs";

const CLI = fileURLToPath(new URL("../cli.mjs", import.meta.url));

function expectGuardError(fn, code, exitCode) {
  assert.throws(fn, (error) => {
    assert.ok(error instanceof GuardError);
    assert.equal(error.code, code);
    if (exitCode !== undefined) assert.equal(error.exitCode, exitCode);
    return true;
  });
}

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function runCli(args) {
  return spawnSync(process.execPath, [CLI, ...args], { encoding: "utf8", maxBuffer: 4 * 1024 * 1024 });
}

function waitChild(child, timeoutMs = 8000) {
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
      reject(new Error("child process timed out"));
    }, timeoutMs);
    child.on("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.on("exit", (code, signal) => {
      clearTimeout(timer);
      resolve({ code, signal, stdout, stderr });
    });
  });
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

test("simulated stop performs ingestion, schedules, budget, independent stop, and 0/0 reconciliation", (t) => {
  const { state, observationId, status } = setupObservation(t, {
    config: { observationId: "obs-stop" },
  });
  initSimulation({ stateDir: state, observationId, instances: 2, now: T0 });
  const paths = observationPaths(state, observationId);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 2);
  assert.equal(readJson(paths.simBudget).leases.filter((lease) => lease.active).length, 2);

  const report = simulateStop({
    stateDir: state,
    observationId,
    trigger: "manual_sim_stop",
    now: T0 + 1000,
  });
  assert.equal(report.status, "confirmed");
  assert.equal(report.autoResume, false);
  assert.equal(report.runningInstances, 0);
  assert.equal(report.activeLeases, 0);
  assert.deepEqual(report.failures, []);
  for (const action of ["ingestion", "schedules", "budget", "independent_stop", "reconcile"]) {
    assert.equal(report.actions[action].ok, true, action);
  }
  assert.equal(readJson(paths.simIngestion).active, false);
  assert.equal(readJson(paths.simSchedules).active, false);
  const budget = readJson(paths.simBudget);
  assert.equal(budget.halted, true);
  assert.ok(budget.leases.every((lease) => lease.active === false && lease.endedAt !== null));
  const instances = readJson(paths.simInstances);
  assert.ok(instances.instances.every((instance) => instance.running === false && instance.stoppedAt !== null));
  const independent = readJson(paths.simIndependentStop);
  assert.equal(independent.triggered, true);
  assert.equal(independent.stoppedInstanceIds.length, 2);

  // Repeated stop returns the existing report and never resumes anything.
  const again = simulateStop({
    stateDir: state,
    observationId,
    trigger: "manual_sim_stop",
    now: T0 + 2000,
  });
  assert.equal(again.status, "confirmed");
  assert.equal(again.triggeredAt, report.triggeredAt);
  assert.equal(again.autoResume, false);
  assert.equal(readJson(paths.simIngestion).active, false);

  const after = status(T0 + 3000);
  assert.equal(after.status, "stop");
  assert.equal(after.allowed, false);
  assert.equal(after.stopReport.status, "confirmed");
  assert.equal(after.unconfirmedStop, false);
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 3000 }),
    "guard_stopped",
    1,
  );
  const launchAfter = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ observationId, launchId: "after-stop" }),
    now: T0 + 3000,
  });
  assert.equal(launchAfter.allowed, false);
  assert.equal(launchAfter.reason, "guard_not_allowed");
  expectGuardError(
    () => initSimulation({ stateDir: state, observationId, instances: 0, now: T0 + 4000 }),
    "guard_stopped",
    1,
  );
});

for (const action of SIM_FAIL_ACTIONS) {
  test(`injected ${action} failure leaves stop unconfirmed and never auto-resumes`, (t) => {
    const observationId = `obs-fail-${action.replaceAll("_", "-")}`;
    const { state, status } = setupObservation(t, {
      config: { observationId },
    });
    initSimulation({
      stateDir: state,
      observationId,
      instances: 1,
      failActions: [action],
      now: T0,
    });
    const paths = observationPaths(state, observationId);
    const report = simulateStop({
      stateDir: state,
      observationId,
      trigger: "manual_sim_stop",
      now: T0 + 1000,
    });
    assert.equal(report.status, "unconfirmed");
    assert.equal(report.autoResume, false);
    assert.ok(report.failures.includes(action), `expected failure ${action}`);
    assert.equal(report.actions[action].ok, false);
    assert.equal(report.actions[action].code, "injected_failure");
    assert.ok(report.stopReasons.includes("manual_sim_stop"));
    assert.ok(report.stopReasons.includes("stop_unconfirmed"));

    const persisted = readJson(paths.stopReport);
    assert.equal(persisted.status, "unconfirmed");
    assert.equal(persisted.autoResume, false);

    if (action === "ingestion") {
      assert.equal(readJson(paths.simIngestion).active, true);
      assert.equal(report.runningInstances, 0);
      assert.equal(report.activeLeases, 0);
    } else if (action === "schedules") {
      assert.equal(readJson(paths.simSchedules).active, true);
      assert.equal(report.runningInstances, 0);
      assert.equal(report.activeLeases, 0);
    } else if (action === "budget") {
      assert.equal(readJson(paths.simBudget).halted, false);
      assert.equal(readJson(paths.simBudget).leases.filter((lease) => lease.active).length, 1);
      assert.equal(report.runningInstances, 0);
      assert.equal(report.activeLeases, 1);
      assert.ok(report.failures.includes("reconcile"));
      assert.equal(report.actions.reconcile.code, "resources_remaining");
    } else if (action === "independent_stop") {
      assert.equal(readJson(paths.simIndependentStop).triggered, false);
      assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 1);
      assert.equal(report.runningInstances, 1);
      assert.equal(report.activeLeases, 0);
      assert.ok(report.failures.includes("reconcile"));
    } else if (action === "reconcile") {
      assert.equal(report.runningInstances, 0);
      assert.equal(report.activeLeases, 0);
      assert.deepEqual(report.failures, ["reconcile"]);
    }

    const after = status(T0 + 2000);
    assert.equal(after.status, "stop");
    assert.equal(after.allowed, false);
    assert.equal(after.unconfirmedStop, true);
    assert.equal(after.stopReport.status, "unconfirmed");
    expectGuardError(
      () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 2000 }),
      "guard_stopped",
      1,
    );

    const again = simulateStop({
      stateDir: state,
      observationId,
      trigger: "manual_sim_stop",
      now: T0 + 3000,
    });
    assert.equal(again.status, "unconfirmed");
    assert.equal(again.autoResume, false);
    // Failed stop components must not have been silently repaired/resumed by the second call.
    if (action === "ingestion") assert.equal(readJson(paths.simIngestion).active, true);
    if (action === "schedules") assert.equal(readJson(paths.simSchedules).active, true);
    if (action === "independent_stop") {
      assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 1);
    }
  });
}

function writeWatchConfig(state, observationId, nowMs, heartbeatTimeoutMs) {
  const config = {
    ...baseConfig({ observationId }),
    window: {
      start: new Date(nowMs - 60 * 60 * 1000).toISOString(),
      deadline: new Date(nowMs + 23 * 60 * 60 * 1000).toISOString(),
    },
    heartbeatTimeoutMs,
  };
  const file = join(state, "config.json");
  writeFileSync(file, JSON.stringify(config, null, 2) + "\n", { mode: 0o600 });
  return file;
}

test("separate watchdog process stops simulated resources after primary heartbeat loss", async (t) => {
  const state = makeState(t);
  const observationId = "obs-watch";
  const now = Date.now();
  const configPath = writeWatchConfig(state, observationId, now, 500);
  assert.equal(runCli(["init", "--state", state, "--config", configPath]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", observationId, "--instances", "1"]).status,
    0,
  );
  const beatMs = Date.now();
  assert.equal(
    runCli(["heartbeat", "--state", state, "--observation", observationId, "--at", new Date(beatMs).toISOString()]).status,
    0,
  );
  recordUsage({
    stateDir: state,
    observationId,
    event: measurementEvent({
      observationId,
      at: new Date(Date.now()).toISOString(),
    }),
    now: Date.now(),
  });

  const primary = spawn(
    process.execPath,
    [CLI, "sim-primary", "--state", state, "--observation", observationId, "--beats", "3", "--interval-ms", "70"],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  await sleep(50);
  const watchdog = spawn(
    process.execPath,
    [CLI, "watch", "--state", state, "--observation", observationId, "--poll-ms", "25"],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  const [primaryResult, watchdogResult] = await Promise.all([
    waitChild(primary),
    waitChild(watchdog),
  ]);
  assert.equal(primaryResult.code, 0, primaryResult.stderr);
  assert.equal(watchdogResult.code, 0, watchdogResult.stderr);
  const watched = JSON.parse(watchdogResult.stdout);
  assert.equal(watched.triggered, true);
  assert.equal(watched.report.status, "confirmed");
  assert.equal(watched.report.trigger, "monitoring_interrupted");
  assert.equal(watched.report.autoResume, false);
  assert.equal(watched.report.runningInstances, 0);
  assert.equal(watched.report.activeLeases, 0);
  assert.deepEqual(watched.report.failures, []);
  for (const action of ["ingestion", "schedules", "budget", "independent_stop", "reconcile"]) {
    assert.equal(watched.report.actions[action].ok, true);
  }

  const after = getStatus({ stateDir: state, observationId, now: Date.now() + 1000 });
  assert.equal(after.status, "stop");
  assert.equal(after.stopReport.status, "confirmed");
  const retryPrimary = spawnSync(
    process.execPath,
    [CLI, "sim-primary", "--state", state, "--observation", observationId, "--beats", "1"],
    { encoding: "utf8" },
  );
  assert.equal(retryPrimary.status, 1);
  assert.equal(JSON.parse(retryPrimary.stderr).code, "guard_stopped");
});

test("separate watchdog reports unconfirmed stop on failure and does not auto-resume", async (t) => {
  const state = makeState(t);
  const observationId = "obs-watch-fail";
  const now = Date.now();
  const configPath = writeWatchConfig(state, observationId, now, 400);
  assert.equal(runCli(["init", "--state", state, "--config", configPath]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", observationId, "--instances", "1", "--fail", "independent_stop"]).status,
    0,
  );
  const beatMs = Date.now();
  assert.equal(
    runCli(["heartbeat", "--state", state, "--observation", observationId, "--at", new Date(beatMs).toISOString()]).status,
    0,
  );
  recordUsage({
    stateDir: state,
    observationId,
    event: measurementEvent({
      observationId,
      at: new Date(Date.now()).toISOString(),
    }),
    now: Date.now(),
  });
  const watchdog = spawn(
    process.execPath,
    [CLI, "watch", "--state", state, "--observation", observationId, "--poll-ms", "25"],
    { stdio: ["ignore", "pipe", "pipe"] },
  );
  const result = await waitChild(watchdog);
  assert.equal(result.code, 1, result.stderr);
  const watched = JSON.parse(result.stdout);
  assert.equal(watched.triggered, true);
  assert.equal(watched.report.status, "unconfirmed");
  assert.equal(watched.report.autoResume, false);
  assert.equal(watched.report.runningInstances, 1);
  assert.ok(watched.report.failures.includes("independent_stop"));

  const paths = observationPaths(state, observationId);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 1);
  assert.equal(readJson(paths.simIngestion).active, false);
  assert.equal(readJson(paths.simBudget).halted, true);
  const after = getStatus({ stateDir: state, observationId, now: Date.now() + 1000 });
  assert.equal(after.status, "stop");
  assert.equal(after.unconfirmedStop, true);
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: Date.now() }),
    "guard_stopped",
    1,
  );
});

test("existing confirmed stop report is downgraded when current resources show residual instances or leases", (t) => {
  const { state, observationId } = setupObservation(t, {
    config: { observationId: "obs-recheck" },
  });
  const paths = observationPaths(state, observationId);
  initSimulation({ stateDir: state, observationId, instances: 1, now: T0 });
  const confirmed = simulateStop({ stateDir: state, observationId, now: T0 + 1000 });
  assert.equal(confirmed.status, "confirmed");

  const instances = readJson(paths.simInstances);
  instances.instances[0].running = true;
  instances.instances[0].stoppedAt = null;
  writeFileSync(paths.simInstances, JSON.stringify(instances, null, 2) + "\n", { mode: 0o600 });
  const budget = readJson(paths.simBudget);
  budget.leases[0].active = true;
  budget.leases[0].endedAt = null;
  writeFileSync(paths.simBudget, JSON.stringify(budget, null, 2) + "\n", { mode: 0o600 });

  const afterTamper = getStatus({ stateDir: state, observationId, now: T0 + 2000 });
  assert.equal(afterTamper.status, "stop");
  assert.equal(afterTamper.unconfirmedStop, true);
  assert.equal(afterTamper.stopReport.status, "unconfirmed");
  assert.ok(afterTamper.stopReport.failures.includes("residual_instances"));
  assert.ok(afterTamper.stopReport.failures.includes("residual_leases"));
  const persisted = readJson(paths.stopReport);
  assert.equal(persisted.status, "unconfirmed");
  assert.ok(persisted.failures.includes("residual_instances"));
  assert.ok(persisted.failures.includes("residual_leases"));

  const rechecked = simulateStop({ stateDir: state, observationId, now: T0 + 3000 });
  assert.equal(rechecked.status, "unconfirmed");
  assert.ok(rechecked.failures.includes("residual_instances"));
  assert.ok(rechecked.failures.includes("residual_leases"));
  assert.equal(rechecked.runningInstances, 0);
  assert.equal(rechecked.activeLeases, 0);
  assert.equal(rechecked.autoResume, false);
  assert.equal(readJson(paths.stopReport).status, "unconfirmed");
});

test("stuck normal lock still triggers independent emergency stop", async (t) => {
  const state = makeState(t);
  const observationId = "obs-lock";
  const now = Date.now();
  const configPath = writeWatchConfig(state, observationId, now, 60000);
  assert.equal(runCli(["init", "--state", state, "--config", configPath]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", observationId, "--instances", "1"]).status,
    0,
  );
  const paths = observationPaths(state, observationId);
  mkdirSync(paths.lock, { mode: 0o700 });
  const result = await waitChild(
    spawn(
      process.execPath,
      [
        CLI,
        "watch",
        "--state",
        state,
        "--observation",
        observationId,
        "--poll-ms",
        "25",
        "--lock-timeout-ms",
        "120",
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    ),
  );
  assert.equal(result.code, 1, result.stderr);
  const watched = JSON.parse(result.stdout);
  assert.equal(watched.triggered, true);
  assert.equal(watched.emergency, true);
  assert.equal(watched.report.status, "unconfirmed");
  assert.equal(watched.report.autoResume, false);
  assert.ok(watched.report.failures.includes("lock_timeout"));
  assert.equal(watched.report.runningInstances, 0);
  assert.equal(watched.report.activeLeases, 0);
  assert.equal(readJson(paths.simIngestion).active, false);
  assert.equal(readJson(paths.simSchedules).active, false);
  assert.equal(readJson(paths.simBudget).halted, true);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 0);
  assert.equal(readJson(paths.emergencyStop).status, "unconfirmed");
  assert.ok(Array.isArray(readJson(paths.emergencyStop).failures));
});

test("missing or corrupt ledger triggers emergency stop without normal lock, with persistent marker", async (t) => {
  const state = makeState(t);
  const observationId = "obs-corrupt";
  const now = Date.now();
  const configPath = writeWatchConfig(state, observationId, now, 60000);
  assert.equal(runCli(["init", "--state", state, "--config", configPath]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", observationId, "--instances", "1"]).status,
    0,
  );
  const paths = observationPaths(state, observationId);
  unlinkSync(paths.ledger);
  const result = await waitChild(
    spawn(
      process.execPath,
      [
        CLI,
        "watch",
        "--state",
        state,
        "--observation",
        observationId,
        "--poll-ms",
        "25",
        "--lock-timeout-ms",
        "200",
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    ),
  );
  assert.equal(result.code, 1, result.stderr);
  const watched = JSON.parse(result.stdout);
  assert.equal(watched.emergency, true);
  assert.equal(watched.report.status, "unconfirmed");
  assert.ok(watched.report.failures.includes("journal_missing"));
  assert.equal(watched.report.autoResume, false);
  assert.equal(watched.report.runningInstances, 0);
  assert.equal(watched.report.activeLeases, 0);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 0);
  assert.equal(readJson(paths.simIngestion).active, false);
  assert.equal(readJson(paths.emergencyStop).status, "unconfirmed");

  // Even if the stop report is removed, the persistent emergency marker blocks revival.
  unlinkSync(paths.stopReport);
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: Date.now() }),
    "guard_stopped",
    1,
  );
  expectGuardError(
    () => initSimulation({ stateDir: state, observationId, instances: 0, now: T0 }),
    "guard_stopped",
    1,
  );
  writeFileSync(paths.ledger, "", { mode: 0o600 });
  const launch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ observationId, launchId: "after-emergency" }),
    now: T0,
  });
  assert.equal(launch.allowed, false);
});

test("monitoring exception from corrupt config triggers independent emergency stop", async (t) => {
  const state = makeState(t);
  const observationId = "obs-corrupt-config";
  const now = Date.now();
  const configPath = writeWatchConfig(state, observationId, now, 60000);
  assert.equal(runCli(["init", "--state", state, "--config", configPath]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", observationId, "--instances", "1"]).status,
    0,
  );
  const paths = observationPaths(state, observationId);
  writeFileSync(paths.config, "{ broken json", { mode: 0o600 });
  const result = await waitChild(
    spawn(
      process.execPath,
      [
        CLI,
        "watch",
        "--state",
        state,
        "--observation",
        observationId,
        "--poll-ms",
        "25",
        "--lock-timeout-ms",
        "200",
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    ),
  );
  assert.equal(result.code, 1, result.stderr);
  const watched = JSON.parse(result.stdout);
  assert.equal(watched.emergency, true);
  assert.equal(watched.report.status, "unconfirmed");
  assert.ok(watched.report.failures.includes("invalid_json"));
  assert.equal(watched.report.autoResume, false);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 0);
  assert.equal(readJson(paths.emergencyStop).status, "unconfirmed");
});

test("existing confirmed report with recorded action failure cannot stay confirmed", (t) => {
  const { state, observationId } = setupObservation(t, {
    config: { observationId: "obs-recheck-actions" },
  });
  const paths = observationPaths(state, observationId);
  initSimulation({ stateDir: state, observationId, instances: 1, now: T0 });
  const confirmed = simulateStop({ stateDir: state, observationId, now: T0 + 1000 });
  assert.equal(confirmed.status, "confirmed");
  assert.equal(getStatus({ stateDir: state, observationId, now: T0 + 1500 }).stopReport.status, "confirmed");
  const persisted = readJson(paths.stopReport);
  persisted.actions.ingestion = { ok: false, code: "earlier_failure" };
  writeFileSync(paths.stopReport, JSON.stringify(persisted, null, 2) + "\n", { mode: 0o600 });
  const after = getStatus({ stateDir: state, observationId, now: T0 + 2000 });
  assert.equal(after.unconfirmedStop, true);
  assert.equal(after.stopReport.status, "unconfirmed");
  assert.ok(after.stopReport.failures.includes("action_failed:ingestion"));
  assert.equal(readJson(paths.stopReport).status, "unconfirmed");
});

test("emergency stop works without normal lock and records action failures as unconfirmed", (t) => {
  const { state, observationId } = setupObservation(t, {
    config: { observationId: "obs-emergency-fail" },
  });
  const paths = observationPaths(state, observationId);
  initSimulation({
    stateDir: state,
    observationId,
    instances: 1,
    failActions: ["independent_stop"],
    now: T0,
  });
  const report = emergencyStop({
    stateDir: state,
    observationId,
    reason: "monitoring_exception",
    now: T0 + 1000,
  });
  assert.equal(report.status, "unconfirmed");
  assert.equal(report.autoResume, false);
  assert.equal(report.runningInstances, 1);
  assert.equal(report.activeLeases, 0);
  assert.ok(report.failures.includes("monitoring_exception"));
  assert.ok(report.failures.includes("independent_stop"));
  assert.ok(report.failures.includes("reconcile"));
  assert.equal(readJson(paths.simIngestion).active, false);
  assert.equal(readJson(paths.simSchedules).active, false);
  assert.equal(readJson(paths.simBudget).halted, true);
  assert.equal(readJson(paths.simIndependentStop).triggered, false);
  assert.equal(readJson(paths.simInstances).instances.filter((instance) => instance.running).length, 1);
  const marker = readJson(paths.emergencyStop);
  assert.equal(marker.status, "unconfirmed");
  assert.equal(marker.autoResume, false);
  assert.ok(marker.failures.includes("monitoring_exception"));
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 2000 }),
    "guard_stopped",
    1,
  );
});
