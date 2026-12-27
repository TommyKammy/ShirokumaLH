// Local-only simulation of the independent stop path and watchdog.
// No Docker, Cloudflare API, network, or production operation is used here.
import { lstatSync, mkdirSync } from "node:fs";
import {
  EXIT,
  GuardError,
  assertExactKeys,
  assertPlainObject,
  atomicWriteJson,
  parseIsoTime,
  readJsonFile,
  readOptionalJsonFile,
  syncDirectory,
  withLock,
} from "./fsutil.mjs";
import {
  assertObservationDirectory,
  getStatus,
  latchStopUnlocked,
  loadConfigAt,
  loadGuardStateAt,
  observationPaths,
  readEmergencyStopAt,
  readStopReportAt,
  withObservationLock,
  writeHeartbeat,
} from "./ledger.mjs";

export const SIM_FAIL_ACTIONS = Object.freeze([
  "ingestion",
  "schedules",
  "budget",
  "independent_stop",
  "reconcile",
]);

const STOP_ACTIONS = Object.freeze(["ingestion", "schedules", "budget", "independent_stop", "reconcile"]);

function nowMillis(value, label = "now") {
  if (value === undefined) return Date.now();
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  return parseIsoTime(value, label, { allowEpochMs: true }).ms;
}

function isoNow(nowMs) {
  return new Date(nowMs).toISOString();
}

function isTimeString(value) {
  try {
    parseIsoTime(value, "time");
    return true;
  } catch {
    return false;
  }
}

function validateFailActions(failActions) {
  if (!Array.isArray(failActions)) throw new GuardError("invalid_fail_actions");
  const out = [];
  for (const action of failActions) {
    if (!SIM_FAIL_ACTIONS.includes(action)) throw new GuardError("invalid_fail_action");
    if (!out.includes(action)) out.push(action);
  }
  return out;
}

function validateMarker(raw, observationId) {
  assertPlainObject(raw, "simulation_marker");
  assertExactKeys(raw, ["schema", "observationId", "initializedAt"], "simulation_marker");
  if (raw.schema !== "observation-guard/simulation/v1" || raw.observationId !== observationId) {
    throw new GuardError("simulation_corrupt");
  }
  if (!isTimeString(raw.initializedAt)) throw new GuardError("simulation_corrupt");
  return raw;
}

function validateControl(raw) {
  assertPlainObject(raw, "sim_control");
  assertExactKeys(raw, ["schema", "failActions"], "sim_control");
  if (raw.schema !== "observation-guard/sim-control/v1") throw new GuardError("simulation_corrupt");
  const failActions = validateFailActions(raw.failActions);
  return { schema: raw.schema, failActions };
}

function validateSwitchResource(raw, name) {
  assertPlainObject(raw, name);
  assertExactKeys(raw, ["schema", "name", "active", "updatedAt"], name);
  if (raw.schema !== "observation-guard/sim-resource/v1" || raw.name !== name) {
    throw new GuardError("simulation_corrupt");
  }
  if (typeof raw.active !== "boolean" || !isTimeString(raw.updatedAt)) {
    throw new GuardError("simulation_corrupt");
  }
  return raw;
}

function validateBudget(raw) {
  assertPlainObject(raw, "sim_budget");
  assertExactKeys(raw, ["schema", "name", "halted", "leases", "updatedAt"], "sim_budget");
  if (
    raw.schema !== "observation-guard/sim-resource/v1" ||
    raw.name !== "budget" ||
    typeof raw.halted !== "boolean" ||
    !isTimeString(raw.updatedAt) ||
    !Array.isArray(raw.leases)
  ) {
    throw new GuardError("simulation_corrupt");
  }
  for (const lease of raw.leases) {
    const label = "sim_lease";
    assertPlainObject(lease, label);
    assertExactKeys(lease, ["leaseId", "instanceId", "active", "startedAt", "endedAt"], label);
    if (
      typeof lease.leaseId !== "string" ||
      typeof lease.instanceId !== "string" ||
      typeof lease.active !== "boolean" ||
      !isTimeString(lease.startedAt) ||
      (lease.endedAt !== null && !isTimeString(lease.endedAt))
    ) {
      throw new GuardError("simulation_corrupt");
    }
  }
  return raw;
}

function validateInstances(raw) {
  assertPlainObject(raw, "sim_instances");
  assertExactKeys(raw, ["schema", "name", "instances", "updatedAt"], "sim_instances");
  if (
    raw.schema !== "observation-guard/sim-resource/v1" ||
    raw.name !== "instances" ||
    !isTimeString(raw.updatedAt) ||
    !Array.isArray(raw.instances)
  ) {
    throw new GuardError("simulation_corrupt");
  }
  for (const instance of raw.instances) {
    const label = "sim_instance";
    assertPlainObject(instance, label);
    assertExactKeys(instance, ["instanceId", "running", "startedAt", "stoppedAt"], label);
    if (
      typeof instance.instanceId !== "string" ||
      typeof instance.running !== "boolean" ||
      !isTimeString(instance.startedAt) ||
      (instance.stoppedAt !== null && !isTimeString(instance.stoppedAt))
    ) {
      throw new GuardError("simulation_corrupt");
    }
  }
  return raw;
}

function validateIndependentStop(raw) {
  assertPlainObject(raw, "sim_independent_stop");
  assertExactKeys(
    raw,
    ["schema", "name", "triggered", "triggeredAt", "stoppedInstanceIds", "updatedAt"],
    "sim_independent_stop",
  );
  if (
    raw.schema !== "observation-guard/independent-stop/v1" ||
    raw.name !== "independent-stop" ||
    typeof raw.triggered !== "boolean" ||
    (raw.triggeredAt !== null && !isTimeString(raw.triggeredAt)) ||
    !Array.isArray(raw.stoppedInstanceIds) ||
    raw.stoppedInstanceIds.some((id) => typeof id !== "string") ||
    !isTimeString(raw.updatedAt)
  ) {
    throw new GuardError("simulation_corrupt");
  }
  return raw;
}

function assertSimulationMarker(paths, observationId) {
  const raw = readOptionalJsonFile(paths.simMarker);
  if (raw === null) throw new GuardError("simulation_not_initialized");
  return validateMarker(raw, observationId);
}

function readRequiredSimJson(path, validator) {
  const raw = readJsonFile(path, { maxBytes: 1024 * 1024 });
  return validator(raw);
}

export function initSimulation({ stateDir, observationId, instances = 1, failActions = [], now }) {
  if (!Number.isSafeInteger(instances) || instances < 0 || instances > 100) {
    throw new GuardError("invalid_simulation_instances");
  }
  const cleanFailActions = validateFailActions(failActions);
  const nowMs = nowMillis(now);
  const nowIso = isoNow(nowMs);

  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    if (
      loadGuardStateAt(paths, config) !== null ||
      readStopReportAt(paths, config) !== null ||
      readEmergencyStopAt(paths, config) !== null
    ) {
      throw new GuardError("guard_stopped", "cannot initialize simulation after stop latch", EXIT.BLOCKED);
    }
    try {
      lstatSync(paths.simulationDir);
      throw new GuardError("simulation_exists", "simulation directory already exists");
    } catch (error) {
      if (error instanceof GuardError) throw error;
      if (error?.code !== "ENOENT") throw new GuardError("simulation_exists");
    }
    mkdirSync(paths.simulationDir, { mode: 0o700 });
    syncDirectory(paths.observationDir);

    const simInstances = [];
    const leases = [];
    for (let i = 1; i <= instances; i += 1) {
      const instanceId = `sim-instance-${i}`;
      simInstances.push({ instanceId, running: true, startedAt: nowIso, stoppedAt: null });
      leases.push({
        leaseId: `sim-lease-${i}`,
        instanceId,
        active: true,
        startedAt: nowIso,
        endedAt: null,
      });
    }

    atomicWriteJson(paths.simMarker, {
      schema: "observation-guard/simulation/v1",
      observationId,
      initializedAt: nowIso,
    });
    atomicWriteJson(paths.simControl, {
      schema: "observation-guard/sim-control/v1",
      failActions: cleanFailActions,
    });
    atomicWriteJson(paths.simIngestion, {
      schema: "observation-guard/sim-resource/v1",
      name: "ingestion",
      active: true,
      updatedAt: nowIso,
    });
    atomicWriteJson(paths.simSchedules, {
      schema: "observation-guard/sim-resource/v1",
      name: "schedules",
      active: true,
      updatedAt: nowIso,
    });
    atomicWriteJson(paths.simBudget, {
      schema: "observation-guard/sim-resource/v1",
      name: "budget",
      halted: false,
      leases,
      updatedAt: nowIso,
    });
    atomicWriteJson(paths.simInstances, {
      schema: "observation-guard/sim-resource/v1",
      name: "instances",
      instances: simInstances,
      updatedAt: nowIso,
    });
    atomicWriteJson(paths.simIndependentStop, {
      schema: "observation-guard/independent-stop/v1",
      name: "independent-stop",
      triggered: false,
      triggeredAt: null,
      stoppedInstanceIds: [],
      updatedAt: nowIso,
    });
    return {
      ok: true,
      observationId,
      instances: simInstances.length,
      leases: leases.length,
      failActions: cleanFailActions,
    };
  });
}

export function getStopReport({ stateDir, observationId }) {
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    return readStopReportAt(paths, config);
  });
}

function executeStopActions(paths, { nowIso, failActions }) {
  const actions = {};
  const failures = [];

  const runAction = (name, fn) => {
    if (failActions.includes(name)) {
      actions[name] = { ok: false, code: "injected_failure" };
      failures.push(name);
      return;
    }
    try {
      const detail = fn();
      actions[name] = { ok: true, ...(detail ?? {}) };
      if (actions[name].ok !== true) failures.push(name);
    } catch (error) {
      actions[name] = {
        ok: false,
        code: error instanceof GuardError ? error.code : "action_failed",
      };
      failures.push(name);
    }
  };

  runAction("ingestion", () => {
    const resource = readRequiredSimJson(paths.simIngestion, (raw) => validateSwitchResource(raw, "ingestion"));
    atomicWriteJson(paths.simIngestion, { ...resource, active: false, updatedAt: nowIso });
  });

  runAction("schedules", () => {
    const resource = readRequiredSimJson(paths.simSchedules, (raw) => validateSwitchResource(raw, "schedules"));
    atomicWriteJson(paths.simSchedules, { ...resource, active: false, updatedAt: nowIso });
  });

  runAction("budget", () => {
    const resource = readRequiredSimJson(paths.simBudget, validateBudget);
    const leases = resource.leases.map((lease) => ({
      ...lease,
      active: false,
      endedAt: lease.endedAt ?? nowIso,
    }));
    atomicWriteJson(paths.simBudget, { ...resource, halted: true, leases, updatedAt: nowIso });
  });

  runAction("independent_stop", () => {
    const instances = readRequiredSimJson(paths.simInstances, validateInstances);
    const independent = readRequiredSimJson(paths.simIndependentStop, validateIndependentStop);
    const stoppedInstanceIds = [];
    const updated = instances.instances.map((instance) => {
      if (!instance.running) return instance;
      stoppedInstanceIds.push(instance.instanceId);
      return { ...instance, running: false, stoppedAt: nowIso };
    });
    atomicWriteJson(paths.simInstances, { ...instances, instances: updated, updatedAt: nowIso });
    atomicWriteJson(paths.simIndependentStop, {
      ...independent,
      triggered: true,
      triggeredAt: independent.triggeredAt ?? nowIso,
      stoppedInstanceIds: [
        ...new Set([...(independent.stoppedInstanceIds ?? []), ...stoppedInstanceIds]),
      ],
      updatedAt: nowIso,
    });
  });

  let runningInstances = 0;
  let activeLeases = 0;
  const readCounts = () => {
    const instances = readRequiredSimJson(paths.simInstances, validateInstances);
    const budget = readRequiredSimJson(paths.simBudget, validateBudget);
    runningInstances = instances.instances.filter((instance) => instance.running === true).length;
    activeLeases = budget.leases.filter((lease) => lease.active === true || lease.endedAt === null).length;
  };

  runAction("reconcile", () => {
    readCounts();
    if (runningInstances !== 0 || activeLeases !== 0) {
      return { ok: false, code: "resources_remaining", runningInstances, activeLeases };
    }
    return { runningInstances: 0, activeLeases: 0 };
  });

  if (!actions.reconcile || actions.reconcile.runningInstances === undefined) {
    try {
      readCounts();
    } catch {
      runningInstances = 0;
      activeLeases = 0;
    }
  }

  const uniqueFailures = [...new Set(failures)];
  const confirmed =
    uniqueFailures.length === 0 &&
    runningInstances === 0 &&
    activeLeases === 0 &&
    STOP_ACTIONS.every((name) => actions[name]?.ok === true);
  return { actions, failures: uniqueFailures, runningInstances, activeLeases, confirmed };
}

function inspectCurrentSimulation(paths) {
  const failures = [];
  let runningInstances = 0;
  let activeLeases = 0;
  try {
    const instances = readRequiredSimJson(paths.simInstances, validateInstances);
    runningInstances = instances.instances.filter((instance) => instance.running === true).length;
    if (runningInstances > 0) failures.push("residual_instances");
  } catch {
    failures.push("simulation_unreadable");
  }
  try {
    const budget = readRequiredSimJson(paths.simBudget, validateBudget);
    activeLeases = budget.leases.filter((lease) => lease.active === true || lease.endedAt === null).length;
    if (activeLeases > 0) failures.push("residual_leases");
    if (budget.halted !== true) failures.push("residual_budget");
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    if (readRequiredSimJson(paths.simIngestion, (raw) => validateSwitchResource(raw, "ingestion")).active !== false) {
      failures.push("residual_ingestion");
    }
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    if (readRequiredSimJson(paths.simSchedules, (raw) => validateSwitchResource(raw, "schedules")).active !== false) {
      failures.push("residual_schedules");
    }
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    if (readRequiredSimJson(paths.simIndependentStop, validateIndependentStop).triggered !== true) {
      failures.push("residual_independent_stop");
    }
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  return { failures: [...new Set(failures)], runningInstances, activeLeases };
}

function recheckExistingReportLocked(paths, config, existing, nowMs) {
  const recheck = inspectCurrentSimulation(paths);
  const failures = [...existing.failures];
  for (const failure of recheck.failures) {
    if (!failures.includes(failure)) failures.push(failure);
  }
  if (existing.status !== "confirmed") {
    if (!failures.includes("prior_stop_unconfirmed")) failures.push("prior_stop_unconfirmed");
  }
  if (!existing.actions || typeof existing.actions !== "object") {
    if (!failures.includes("stop_actions_missing")) failures.push("stop_actions_missing");
  } else {
    for (const name of STOP_ACTIONS) {
      if (existing.actions[name]?.ok !== true) {
        const code = `action_failed:${name}`;
        if (!failures.includes(code)) failures.push(code);
      }
    }
  }
  if (existing.status === "confirmed" && failures.length === 0) {
    return existing;
  }

  // Residual resources are stopped again (best effort), but the report stays unconfirmed.
  const nowIso = isoNow(nowMs);
  let failActions = [];
  try {
    const control = readRequiredSimJson(paths.simControl, validateControl);
    failActions = control.failActions;
  } catch {
    if (!failures.includes("control_unreadable")) failures.push("control_unreadable");
  }
  const result = executeStopActions(paths, { nowIso, failActions });
  for (const failure of result.failures) {
    if (!failures.includes(failure)) failures.push(failure);
  }
  const stopReport = {
    schema: "observation-guard/stop-report/v1",
    observationId: config.observationId,
    trigger: existing.trigger,
    triggeredAt: existing.triggeredAt,
    status: "unconfirmed",
    autoResume: false,
    failures,
    runningInstances: result.runningInstances,
    activeLeases: result.activeLeases,
    stopReasons: [...new Set([...(existing.stopReasons ?? []), "stop_unconfirmed"])],
    actions: result.actions,
  };
  atomicWriteJson(paths.stopReport, stopReport);
  latchStopUnlocked(paths, config, ["simulated_stop", "stop_unconfirmed"], nowMs);
  return stopReport;
}

export function simulateStop({ stateDir, observationId, trigger = "manual_sim_stop", now }) {
  const nowMs = nowMillis(now);
  if (typeof trigger !== "string" || !/^[A-Za-z0-9_.:-]{1,200}$/.test(trigger)) {
    throw new GuardError("invalid_stop_trigger");
  }
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    assertSimulationMarker(paths, observationId);
    const existing = readStopReportAt(paths, config);
    if (existing !== null) {
      return recheckExistingReportLocked(paths, config, existing, nowMs);
    }

    const control = readRequiredSimJson(paths.simControl, validateControl);
    const nowIso = isoNow(nowMs);
    const result = executeStopActions(paths, { nowIso, failActions: control.failActions });
    const confirmed = result.confirmed;
    const stopReasons = [trigger];
    if (!confirmed) stopReasons.push("stop_unconfirmed");
    latchStopUnlocked(paths, config, stopReasons, nowMs);
    if (!confirmed) latchStopUnlocked(paths, config, ["stop_unconfirmed"], nowMs);

    const report = {
      schema: "observation-guard/stop-report/v1",
      observationId,
      trigger,
      triggeredAt: nowIso,
      status: confirmed ? "confirmed" : "unconfirmed",
      autoResume: false,
      failures: result.failures,
      runningInstances: result.runningInstances,
      activeLeases: result.activeLeases,
      stopReasons,
      actions: result.actions,
    };
    atomicWriteJson(paths.stopReport, report);
    latchStopUnlocked(paths, config, ["simulated_stop", ...(confirmed ? [] : ["stop_unconfirmed"])], nowMs);
    return report;
  });
}

// Emergency stop deliberately uses only the separate emergency lock and local simulation files.
// It does not read the ledger, config, guard-state, or normal lock.
export function emergencyStop({ stateDir, observationId, reason = "monitoring_exception", now }) {
  const nowMs = nowMillis(now);
  if (typeof reason !== "string" || !/^[A-Za-z0-9_.:-]{1,200}$/.test(reason)) {
    throw new GuardError("invalid_emergency_reason");
  }
  const paths = observationPaths(stateDir, observationId);
  assertObservationDirectory(paths);
  return withLock(paths.emergencyLock, () => {
    const nowIso = isoNow(nowMs);
    let failActions = [];
    let controlFailure = null;
    try {
      const control = readRequiredSimJson(paths.simControl, validateControl);
      failActions = control.failActions;
    } catch {
      controlFailure = "control_unavailable";
    }
    const result = executeStopActions(paths, { nowIso, failActions });
    const failures = [...new Set([reason, ...(controlFailure ? [controlFailure] : []), ...result.failures])];
    const marker = {
      schema: "observation-guard/emergency-stop/v1",
      observationId,
      triggeredAt: nowIso,
      reason,
      status: "unconfirmed",
      autoResume: false,
      runningInstances: result.runningInstances,
      activeLeases: result.activeLeases,
      failures,
    };
    atomicWriteJson(paths.emergencyStop, marker);
    const report = {
      schema: "observation-guard/stop-report/v1",
      observationId,
      trigger: reason,
      triggeredAt: nowIso,
      status: "unconfirmed",
      autoResume: false,
      failures: [...new Set([...failures, "emergency_stop"])],
      runningInstances: result.runningInstances,
      activeLeases: result.activeLeases,
      stopReasons: [...new Set([reason, "emergency_stop", "stop_unconfirmed"])],
      actions: result.actions,
    };
    atomicWriteJson(paths.stopReport, report);
    return report;
  });
}

export function checkSimulationInitialized({ stateDir, observationId }) {
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    return assertSimulationMarker(paths, observationId);
  });
}

export async function runSimPrimary({ stateDir, observationId, beats = 3, intervalMs = 100 }) {
  if (!Number.isSafeInteger(beats) || beats < 1 || beats > 1000) {
    throw new GuardError("invalid_beats");
  }
  if (!Number.isSafeInteger(intervalMs) || intervalMs < 1 || intervalMs > 60000) {
    throw new GuardError("invalid_interval_ms");
  }
  checkSimulationInitialized({ stateDir, observationId });
  const sent = [];
  for (let i = 0; i < beats; i += 1) {
    const beat = writeHeartbeat({ stateDir, observationId, at: Date.now() });
    sent.push(beat.at);
    if (i < beats - 1) await sleep(intervalMs);
  }
  return { ok: true, observationId, beats, intervalMs, heartbeats: sent };
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export async function watchObservation({
  stateDir,
  observationId,
  pollMs = 1000,
  once = false,
  now,
  lockTimeoutMs = 500,
  sleepFn = sleep,
}) {
  if (!Number.isSafeInteger(pollMs) || pollMs < 1 || pollMs > 60000) {
    throw new GuardError("invalid_poll_ms");
  }
  if (!Number.isSafeInteger(lockTimeoutMs) || lockTimeoutMs < 1 || lockTimeoutMs > 60000) {
    throw new GuardError("invalid_lock_timeout_ms");
  }
  const readNow = () => {
    if (now === undefined) return Date.now();
    return typeof now === "function" ? now() : now;
  };
  for (;;) {
    let current;
    try {
      current = getStatus({ stateDir, observationId, now: readNow(), lockTimeoutMs });
    } catch (error) {
      const reason = error instanceof GuardError ? error.code : "monitoring_exception";
      const report = emergencyStop({ stateDir, observationId, reason, now: readNow() });
      return { triggered: true, emergency: true, alreadyReported: false, report };
    }
    if (current.status === "stop") {
      if (current.emergencyStop !== null) {
        return {
          triggered: true,
          emergency: true,
          alreadyReported: true,
          report: {
            schema: "observation-guard/stop-report/v1",
            observationId,
            trigger: current.emergencyStop.reason,
            triggeredAt: current.emergencyStop.triggeredAt,
            status: "unconfirmed",
            autoResume: false,
            failures: current.emergencyStop.failures,
            runningInstances: current.emergencyStop.runningInstances ?? 0,
            activeLeases: current.emergencyStop.activeLeases ?? 0,
          },
        };
      }
      let report;
      try {
        const trigger = current.reasons.stop.includes("monitoring_interrupted")
          ? "monitoring_interrupted"
          : "guard_stop";
        report = simulateStop({ stateDir, observationId, trigger, now: readNow() });
      } catch (error) {
        const reason = error instanceof GuardError ? error.code : "monitoring_exception";
        report = emergencyStop({ stateDir, observationId, reason, now: readNow() });
        return { triggered: true, emergency: true, alreadyReported: false, report };
      }
      return {
        triggered: true,
        emergency: false,
        alreadyReported: current.stopReport !== null,
        report,
      };
    }
    if (once) return { triggered: false, emergency: false, alreadyReported: false, status: current };
    await sleepFn(pollMs);
  }
}
