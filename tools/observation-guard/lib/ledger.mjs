// Observation ledger and fail-closed guard rules. Node.js standard library only.
// Ledger data is append-only JSONL under state/observations/<observationId>/.
import { createHash } from "node:crypto";
import { lstatSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import {
  EXIT,
  GuardError,
  appendJsonLine,
  assertAllowedKeys,
  assertExactKeys,
  assertId,
  assertPlainObject,
  atomicWriteJson,
  createEmptyFile,
  ensureRealDirectory,
  ensureStateRoot,
  isPlainObject,
  parseIsoTime,
  readJsonFile,
  readJsonLines,
  readOptionalJsonFile,
  resolveStateDir,
  syncDirectory,
  withLock,
} from "./fsutil.mjs";

// Same Container specs and rates as apps/warehouse/src/budget.ts.
export const INSTANCE_SPECS = Object.freeze({
  lite: Object.freeze({ vcpu: 1 / 16, memoryGiB: 0.25, diskGB: 2 }),
  basic: Object.freeze({ vcpu: 1 / 4, memoryGiB: 1, diskGB: 4 }),
  "standard-1": Object.freeze({ vcpu: 1 / 2, memoryGiB: 4, diskGB: 8 }),
  "standard-4": Object.freeze({ vcpu: 4, memoryGiB: 12, diskGB: 20 }),
});
export const PRICE_PER_SECOND = Object.freeze({
  vcpu: 0.00002,
  memoryGiB: 0.0000025,
  diskGB: 0.00000007,
});
export const COST_PER_SECOND = Object.freeze(
  Object.fromEntries(
    Object.entries(INSTANCE_SPECS).map(([type, spec]) => [
      type,
      spec.vcpu * PRICE_PER_SECOND.vcpu +
        spec.memoryGiB * PRICE_PER_SECOND.memoryGiB +
        spec.diskGB * PRICE_PER_SECOND.diskGB,
    ]),
  ),
);

export const KINDS = Object.freeze(["original", "restore", "management"]);
export const METRIC_NAMES = Object.freeze([
  "seconds",
  "vcpuSeconds",
  "memoryGiBSeconds",
  "diskGBSeconds",
  "costUsd",
]);
export const THRESHOLDS = Object.freeze({
  ratio: Object.freeze({ notice: 0.5, warn: 0.7, hold: 0.8, stop: 0.9 }),
  costUsd: Object.freeze({ notice: 0.5, reestimate: 1, hold: 1.5, stop: 2 }),
});
export const LIMITS = Object.freeze({
  maxTotalSeconds: 3600,
  dailyRunSeconds: 900,
  maxRunSeconds: 900,
  minStopMarginSeconds: 300,
  normalMeasurementFreshnessMs: 300000,
  highLoadMeasurementFreshnessMs: 60000,
  maxDoRequestAllocation: 40000,
});
const EPS = 1e-9;
const QUOTA_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/;
const METRIC_COUNTER_RE = /^counter:([A-Za-z][A-Za-z0-9_.-]{0,63})$/;
const BILLING_PERIOD_RE = /^[A-Za-z0-9][A-Za-z0-9_.:/-]{0,63}$/;
const ISOLATION_RE = /^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$/;
const COUNTER_KEY_RE = /^[A-Za-z][A-Za-z0-9_.-]{0,63}$/;
const REASON_RE = /^[A-Za-z0-9_.:-]{1,200}$/;
const DAY_MS = 24 * 60 * 60 * 1000;

const round = (value, digits = 12) => {
  if (!Number.isFinite(value)) return value;
  const factor = 10 ** digits;
  return Math.round((value + Number.EPSILON) * factor) / factor;
};

function isFiniteNumber(value) {
  return typeof value === "number" && Number.isFinite(value);
}

function normalizeNow(now) {
  if (now === undefined) return Date.now();
  if (typeof now === "number") {
    if (!Number.isFinite(now)) throw new GuardError("invalid_now", "now must be a finite time");
    return Math.trunc(now);
  }
  return parseIsoTime(now, "now", { allowEpochMs: true }).ms;
}

function parseNowOrThrow(now) {
  const ms = normalizeNow(now);
  if (!Number.isFinite(ms)) throw new GuardError("invalid_now");
  return ms;
}

function parseStoredTime(value, label) {
  return parseIsoTime(value, label, { allowEpochMs: false }).ms;
}

export function validateMetric(metric) {
  if (typeof metric !== "string") throw new GuardError("invalid_quota_metric");
  if (METRIC_NAMES.includes(metric)) return metric;
  if (METRIC_COUNTER_RE.test(metric)) return metric;
  throw new GuardError("invalid_quota_metric", `unsupported quota metric: ${String(metric).slice(0, 80)}`);
}

export function observationPaths(stateDir, observationId) {
  assertId(observationId, "observation_id");
  const root = resolveStateDir(stateDir);
  const observationsDir = join(root, "observations");
  const observationDir = join(observationsDir, observationId);
  const simulationDir = join(observationDir, "simulation");
  return {
    root,
    observationsDir,
    observationDir,
    config: join(observationDir, "config.json"),
    ledger: join(observationDir, "ledger.jsonl"),
    violations: join(observationDir, "violations.jsonl"),
    guardState: join(observationDir, "guard-state.json"),
    heartbeat: join(observationDir, "heartbeat.json"),
    lock: join(observationDir, ".lock"),
    emergencyLock: join(observationDir, ".emergency-lock"),
    emergencyStop: join(observationDir, "emergency-stop.json"),
    simulationDir,
    simMarker: join(simulationDir, "simulation.json"),
    simControl: join(simulationDir, "control.json"),
    simIngestion: join(simulationDir, "ingestion.json"),
    simSchedules: join(simulationDir, "schedules.json"),
    simBudget: join(simulationDir, "budget.json"),
    simInstances: join(simulationDir, "instances.json"),
    simIndependentStop: join(simulationDir, "independent-stop.json"),
    stopReport: join(observationDir, "stop-report.json"),
  };
}

export function assertObservationDirectory(paths) {
  let info;
  try {
    info = lstatSync(paths.observationDir);
  } catch (error) {
    if (error?.code === "ENOENT") throw new GuardError("observation_not_initialized");
    throw new GuardError("state_directory_unreadable");
  }
  if (info.isSymbolicLink() || !info.isDirectory()) {
    throw new GuardError("state_path_not_directory");
  }
}

export function withObservationLock(stateDir, observationId, fn, options) {
  const paths = observationPaths(stateDir, observationId);
  assertObservationDirectory(paths);
  return withLock(paths.lock, () => fn(paths), options);
}

export function normalizeConfigInput(raw, expectedObservationId) {
  assertPlainObject(raw, "config");
  assertAllowedKeys(
    raw,
    [
      "schema",
      "observationId",
      "window",
      "maxTotalSeconds",
      "maxConcurrent",
      "heartbeatTimeoutMs",
      "isolationLabel",
      "quotas",
    ],
    [
      "projection",
      "dailyRunSeconds",
      "maxRunSeconds",
      "stopMarginSeconds",
      "loadMode",
      "measurementFreshnessMs",
      "requiredMetrics",
    ],
    "config",
  );
  if (raw.schema !== "observation-guard/config/v1") throw new GuardError("invalid_config_schema");
  const observationId = assertId(raw.observationId, "observation_id");
  if (expectedObservationId !== undefined && observationId !== expectedObservationId) {
    throw new GuardError("observation_id_mismatch");
  }

  assertPlainObject(raw.window, "window");
  assertExactKeys(raw.window, ["start", "deadline"], "window");
  const start = parseIsoTime(raw.window.start, "window_start", { allowEpochMs: true });
  const deadline = parseIsoTime(raw.window.deadline, "window_deadline", { allowEpochMs: true });
  if (start.ms >= deadline.ms) throw new GuardError("invalid_window", "window start must be before deadline");

  if (!isFiniteNumber(raw.maxTotalSeconds) || raw.maxTotalSeconds <= 0) {
    throw new GuardError("invalid_max_total_seconds");
  }
  if (raw.maxTotalSeconds > LIMITS.maxTotalSeconds) {
    throw new GuardError("max_total_seconds_exceeds_3600", "maxTotalSeconds must be <= 3600");
  }
  if (raw.maxConcurrent !== 1) {
    throw new GuardError("invalid_max_concurrent", "observation guard requires maxConcurrent=1");
  }
  if (
    !Number.isSafeInteger(raw.heartbeatTimeoutMs) ||
    raw.heartbeatTimeoutMs <= 0 ||
    raw.heartbeatTimeoutMs > 7 * 24 * 60 * 60 * 1000
  ) {
    throw new GuardError("invalid_heartbeat_timeout_ms");
  }
  if (typeof raw.isolationLabel !== "string" || !ISOLATION_RE.test(raw.isolationLabel)) {
    throw new GuardError("invalid_isolation_label");
  }

  const dailyRunSeconds = raw.dailyRunSeconds ?? LIMITS.dailyRunSeconds;
  if (!Number.isSafeInteger(dailyRunSeconds) || dailyRunSeconds < 1 || dailyRunSeconds > LIMITS.dailyRunSeconds) {
    throw new GuardError("invalid_daily_run_seconds", "dailyRunSeconds must be 1..900");
  }
  const maxRunSeconds = raw.maxRunSeconds ?? LIMITS.maxRunSeconds;
  if (!Number.isSafeInteger(maxRunSeconds) || maxRunSeconds < 1 || maxRunSeconds > LIMITS.maxRunSeconds) {
    throw new GuardError("invalid_max_run_seconds", "maxRunSeconds must be 1..900");
  }
  const stopMarginSeconds = raw.stopMarginSeconds ?? LIMITS.minStopMarginSeconds;
  if (stopMarginSeconds !== LIMITS.minStopMarginSeconds) {
    throw new GuardError("invalid_stop_margin_seconds", "stopMarginSeconds must be exactly 300");
  }
  const loadMode = raw.loadMode ?? "normal";
  if (loadMode !== "normal" && loadMode !== "highLoad") {
    throw new GuardError("invalid_load_mode");
  }
  const freshnessLimit =
    loadMode === "highLoad" ? LIMITS.highLoadMeasurementFreshnessMs : LIMITS.normalMeasurementFreshnessMs;
  const measurementFreshnessMs =
    raw.measurementFreshnessMs ?? (loadMode === "highLoad" ? 60000 : 300000);
  if (
    !Number.isSafeInteger(measurementFreshnessMs) ||
    measurementFreshnessMs < 1 ||
    measurementFreshnessMs > freshnessLimit
  ) {
    throw new GuardError(
      "measurement_freshness_exceeds_limit",
      `measurementFreshnessMs must be <= ${freshnessLimit} for loadMode=${loadMode}`,
    );
  }

  let projection = { minElapsedMs: freshnessLimit };
  if (raw.projection !== undefined) {
    assertPlainObject(raw.projection, "projection");
    assertExactKeys(raw.projection, ["minElapsedMs"], "projection");
    if (
      !Number.isSafeInteger(raw.projection.minElapsedMs) ||
      raw.projection.minElapsedMs < 0 ||
      raw.projection.minElapsedMs > freshnessLimit
    ) {
      throw new GuardError(
        "invalid_projection",
        `projection.minElapsedMs must be 0..${freshnessLimit} for loadMode=${loadMode}`,
      );
    }
    projection = { minElapsedMs: raw.projection.minElapsedMs };
  }

  if (!Array.isArray(raw.quotas) || raw.quotas.length === 0 || raw.quotas.length > 64) {
    throw new GuardError("invalid_quotas");
  }
  const names = new Set();
  const quotas = raw.quotas.map((quota, index) => {
    const label = `quota_${index}`;
    assertPlainObject(quota, label);
    assertExactKeys(quota, ["name", "metric", "remaining", "otherUse", "teardownReserve", "requested"], label);
    if (typeof quota.name !== "string" || !QUOTA_NAME_RE.test(quota.name)) {
      throw new GuardError("invalid_quota_name");
    }
    if (names.has(quota.name)) throw new GuardError("duplicate_quota_name");
    names.add(quota.name);
    const metric = validateMetric(quota.metric);
    for (const key of ["remaining", "otherUse", "teardownReserve", "requested"]) {
      if (!isFiniteNumber(quota[key])) throw new GuardError(`invalid_quota_${key}`);
    }
    if (quota.remaining <= 0) throw new GuardError("invalid_quota_remaining");
    if (quota.otherUse < 0 || quota.teardownReserve < 0) {
      throw new GuardError("invalid_quota_deduction");
    }
    const available = quota.remaining - quota.otherUse - quota.teardownReserve;
    if (!(available > 0)) throw new GuardError("quota_unavailable_after_deductions");
    if (!(quota.requested > 0)) throw new GuardError("invalid_quota_requested");
    const tolerance = 1e-9 * Math.max(1, Math.abs(available));
    if (quota.requested * 10 > available + tolerance) {
      throw new GuardError("quota_allocation_exceeds_10_percent");
    }
    const isDoRequestMetric = /^counter:(?:do|durable[-_.]?objects?)[-_.]?requests?$/i.test(metric);
    if (isDoRequestMetric && quota.requested > LIMITS.maxDoRequestAllocation) {
      throw new GuardError("do_quota_exceeds_40000", "DO request allocation must be <= 40000");
    }
    return {
      name: quota.name,
      metric,
      remaining: quota.remaining,
      otherUse: quota.otherUse,
      teardownReserve: quota.teardownReserve,
      requested: quota.requested,
    };
  });

  let requiredMetrics = [];
  if (raw.requiredMetrics !== undefined) {
    if (!Array.isArray(raw.requiredMetrics) || raw.requiredMetrics.length > 64) {
      throw new GuardError("invalid_required_metrics");
    }
    const seen = new Set();
    requiredMetrics = raw.requiredMetrics.map((metric) => {
      const normalized = validateMetric(metric);
      if (seen.has(normalized)) throw new GuardError("duplicate_required_metric");
      seen.add(normalized);
      return normalized;
    });
  }

  return {
    schema: "observation-guard/config/v1",
    observationId,
    window: { start: start.iso, deadline: deadline.iso },
    maxTotalSeconds: raw.maxTotalSeconds,
    maxConcurrent: 1,
    heartbeatTimeoutMs: raw.heartbeatTimeoutMs,
    isolationLabel: raw.isolationLabel,
    quotas,
    projection,
    dailyRunSeconds,
    maxRunSeconds,
    stopMarginSeconds,
    loadMode,
    measurementFreshnessMs,
    requiredMetrics,
  };
}

export function computeQuotas(config) {
  return config.quotas.map((quota) => {
    const available = quota.remaining - quota.otherUse - quota.teardownReserve;
    return {
      ...quota,
      available,
      maxAllocation: available / 10,
      allocation: quota.requested,
    };
  });
}

function writeObservationInit(paths, config) {
  atomicWriteJson(paths.config, config);
  createEmptyFile(paths.ledger);
  createEmptyFile(paths.violations);
  atomicWriteJson(paths.heartbeat, {
    schema: "observation-guard/heartbeat/v1",
    observationId: config.observationId,
    at: null,
  });
}

export function initObservation({ stateDir, config: rawConfig }) {
  const config = normalizeConfigInput(rawConfig);
  const paths = observationPaths(stateDir, config.observationId);
  ensureStateRoot(paths.root);
  ensureRealDirectory(paths.observationsDir, { privateMode: true });
  try {
    mkdirSync(paths.observationDir, { mode: 0o700 });
  } catch (error) {
    if (error?.code === "EEXIST") throw new GuardError("observation_exists", "observation directory already exists");
    throw new GuardError("state_directory_create_failed");
  }
  try {
    syncDirectory(paths.observationsDir);
    const info = lstatSync(paths.observationDir);
    if (info.isSymbolicLink() || !info.isDirectory()) throw new GuardError("state_path_not_directory");
    withLock(paths.lock, () => writeObservationInit(paths, config));
  } catch (error) {
    if (error instanceof GuardError) throw error;
    throw new GuardError("observation_init_failed");
  }
  return config;
}

export function loadConfigAt(paths, expectedObservationId) {
  const raw = readJsonFile(paths.config);
  return normalizeConfigInput(raw, expectedObservationId);
}

export function normalizeCounters(raw) {
  if (raw === undefined) return {};
  assertPlainObject(raw, "counters");
  const keys = Object.keys(raw).sort();
  if (keys.length > 64) throw new GuardError("too_many_counters");
  const out = {};
  for (const key of keys) {
    if (!COUNTER_KEY_RE.test(key)) throw new GuardError("invalid_counter_key");
    const value = raw[key];
    if (!isFiniteNumber(value) || value < 0 || value > 1e12) throw new GuardError("invalid_counter_value");
    out[key] = value;
  }
  return out;
}

export function normalizeCostMap(raw) {
  if (raw === undefined) return {};
  assertPlainObject(raw, "additional_costs");
  const keys = Object.keys(raw).sort();
  if (keys.length > 64) throw new GuardError("too_many_cost_categories");
  const out = {};
  for (const key of keys) {
    if (!COUNTER_KEY_RE.test(key)) throw new GuardError("invalid_cost_category");
    const value = raw[key];
    if (!isFiniteNumber(value) || value < 0 || value > 1e9) throw new GuardError("invalid_cost_value");
    out[key] = value;
  }
  return out;
}

function normalizeIsolation(value) {
  if (typeof value !== "string" || !ISOLATION_RE.test(value)) {
    throw new GuardError("invalid_isolation", "isolation must be a short identifier");
  }
  return value;
}

function normalizeUsageEvent(raw, config, { stored = false, carryoverFrom } = {}) {
  assertPlainObject(raw, stored ? "stored_usage_event" : "usage_event");
  const required = [
    "eventId",
    "observationId",
    "kind",
    "at",
    "instanceType",
    "durationSeconds",
    "isolation",
  ];
  if (stored) {
    assertExactKeys(
      raw,
      [
        ...required,
        "recordType",
        "billingPeriod",
        "launchId",
        "counters",
        "additionalCostsUsd",
        "carryoverFrom",
      ],
      "stored_usage_event",
    );
  } else {
    assertAllowedKeys(
      raw,
      required,
      ["billingPeriod", "launchId", "counters", "additionalCostsUsd"],
      "usage_event",
    );
  }
  if (stored && raw.recordType !== "usage") throw new GuardError("journal_corrupt", "unexpected record type");
  const eventId = assertId(raw.eventId, "event_id");
  const observationId = assertId(raw.observationId, "observation_id");
  if (observationId !== config.observationId) throw new GuardError("observation_id_mismatch");
  if (!KINDS.includes(raw.kind)) throw new GuardError("invalid_kind");
  const at = parseIsoTime(raw.at, "event_at", { allowEpochMs: !stored });
  if (typeof raw.instanceType !== "string" || !(raw.instanceType in INSTANCE_SPECS)) {
    throw new GuardError("invalid_instance_type");
  }
  if (!isFiniteNumber(raw.durationSeconds) || raw.durationSeconds < 0 || raw.durationSeconds > 1e12) {
    throw new GuardError("invalid_duration_seconds");
  }
  let billingPeriod = null;
  if (raw.billingPeriod !== undefined && raw.billingPeriod !== null) {
    if (typeof raw.billingPeriod !== "string" || !BILLING_PERIOD_RE.test(raw.billingPeriod)) {
      throw new GuardError("invalid_billing_period");
    }
    billingPeriod = raw.billingPeriod;
  }
  let launchId = null;
  if (raw.launchId !== undefined && raw.launchId !== null) {
    launchId = assertId(raw.launchId, "launch_id");
  }
  const isolation = normalizeIsolation(raw.isolation);
  const counters = normalizeCounters(raw.counters);
  const additionalCostsUsd = normalizeCostMap(raw.additionalCostsUsd);
  if (
    raw.durationSeconds === 0 &&
    Object.keys(counters).length === 0 &&
    Object.keys(additionalCostsUsd).length === 0
  ) {
    throw new GuardError("empty_usage_event", "usage event must have duration, counters, or additional cost");
  }
  let normalizedCarryoverFrom = null;
  if (stored) {
    if (raw.carryoverFrom !== null) normalizedCarryoverFrom = assertId(raw.carryoverFrom, "carryover_from");
  } else if (carryoverFrom !== undefined && carryoverFrom !== null) {
    normalizedCarryoverFrom = assertId(carryoverFrom, "carryover_from");
  }

  return {
    recordType: "usage",
    eventId,
    observationId,
    kind: raw.kind,
    at: at.iso,
    instanceType: raw.instanceType,
    durationSeconds: raw.durationSeconds,
    billingPeriod,
    launchId,
    isolation,
    counters,
    additionalCostsUsd,
    carryoverFrom: normalizedCarryoverFrom,
  };
}

function normalizeLaunchRecord(raw, config, { stored = false, nowMs } = {}) {
  assertPlainObject(raw, stored ? "stored_launch" : "launch");
  const required = ["observationId", "launchId", "kind", "at", "isolation"];
  if (stored) {
    assertExactKeys(raw, [...required, "recordType", "plannedSeconds"], "stored_launch");
  } else {
    // A live request has no timestamp until admission. Never rewrite an
    // explicit timestamp or fill a missing field in a persisted record.
    if (!Object.hasOwn(raw, "at")) raw = { ...raw, at: nowMs };
    assertAllowedKeys(raw, required, ["plannedSeconds"], "launch");
  }
  if (stored && raw.recordType !== "launch") throw new GuardError("journal_corrupt");
  const observationId = assertId(raw.observationId, "observation_id");
  if (observationId !== config.observationId) throw new GuardError("observation_id_mismatch");
  const launchId = assertId(raw.launchId, "launch_id");
  if (!KINDS.includes(raw.kind)) throw new GuardError("invalid_kind");
  const at = parseIsoTime(raw.at, "launch_at", { allowEpochMs: !stored });
  const isolation = normalizeIsolation(raw.isolation);
  const plannedSeconds = raw.plannedSeconds === undefined ? config.maxRunSeconds : raw.plannedSeconds;
  if (
    !isFiniteNumber(plannedSeconds) ||
    plannedSeconds <= 0 ||
    plannedSeconds > config.maxRunSeconds
  ) {
    throw new GuardError("invalid_planned_seconds", `plannedSeconds must be > 0 and <= ${config.maxRunSeconds}`);
  }
  return {
    recordType: "launch",
    observationId,
    launchId,
    kind: raw.kind,
    at: at.iso,
    isolation,
    plannedSeconds,
  };
}

function normalizeFinishRecord(raw, config, { stored = false } = {}) {
  assertPlainObject(raw, stored ? "stored_finish" : "finish");
  const required = ["observationId", "launchId", "at"];
  const allowed = stored ? [...required, "recordType"] : required;
  assertExactKeys(raw, allowed, stored ? "stored_finish" : "finish");
  if (stored && raw.recordType !== "finish") throw new GuardError("journal_corrupt");
  const observationId = assertId(raw.observationId, "observation_id");
  if (observationId !== config.observationId) throw new GuardError("observation_id_mismatch");
  const launchId = assertId(raw.launchId, "launch_id");
  const at = parseIsoTime(raw.at, "finish_at", { allowEpochMs: !stored });
  return {
    recordType: "finish",
    observationId,
    launchId,
    at: at.iso,
  };
}

export function loadJournal(paths, config) {
  const journal = {
    events: [],
    usageById: new Map(),
    launches: new Map(),
    finishes: new Map(),
    launchOrder: [],
  };
  const lines = readJsonLines(paths.ledger);
  for (const raw of lines) {
    if (!isPlainObject(raw) || typeof raw.recordType !== "string") {
      throw new GuardError("journal_corrupt", "unknown journal record");
    }
    if (raw.recordType === "usage") {
      const event = normalizeUsageEvent(raw, config, { stored: true });
      const canonical = JSON.stringify(event);
      if (journal.usageById.has(event.eventId)) {
        throw new GuardError("journal_corrupt", "duplicate usage event in journal");
      }
      journal.events.push(event);
      journal.usageById.set(event.eventId, canonical);
    } else if (raw.recordType === "launch") {
      const launch = normalizeLaunchRecord(raw, config, { stored: true });
      if (launch.isolation !== config.isolationLabel) {
        throw new GuardError("journal_corrupt", "stored launch violates isolation");
      }
      if (journal.launches.has(launch.launchId)) {
        throw new GuardError("journal_corrupt", "duplicate launch in journal");
      }
      journal.launches.set(launch.launchId, launch);
      journal.launchOrder.push(launch.launchId);
    } else if (raw.recordType === "finish") {
      const finish = normalizeFinishRecord(raw, config, { stored: true });
      const launch = journal.launches.get(finish.launchId);
      if (!launch) throw new GuardError("journal_corrupt", "finish without launch");
      if (journal.finishes.has(finish.launchId)) {
        throw new GuardError("journal_corrupt", "duplicate finish in journal");
      }
      if (Date.parse(finish.at) < Date.parse(launch.at)) {
        throw new GuardError("journal_corrupt", "finish before launch");
      }
      journal.finishes.set(finish.launchId, finish);
    } else {
      throw new GuardError("journal_corrupt", "unknown record type");
    }
  }
  return journal;
}

function normalizeReason(reason) {
  if (typeof reason !== "string" || !REASON_RE.test(reason)) {
    throw new GuardError("invalid_stop_reason");
  }
  return reason;
}

function normalizeGuardState(raw, config) {
  assertPlainObject(raw, "guard_state");
  assertExactKeys(
    raw,
    ["schema", "observationId", "stopped", "stopReasons", "firstStoppedAt", "updatedAt"],
    "guard_state",
  );
  if (raw.schema !== "observation-guard/guard-state/v1") throw new GuardError("guard_state_corrupt");
  if (raw.observationId !== config.observationId || raw.stopped !== true) {
    throw new GuardError("guard_state_corrupt");
  }
  if (!Array.isArray(raw.stopReasons) || raw.stopReasons.length === 0) {
    throw new GuardError("guard_state_corrupt");
  }
  const stopReasons = [...new Set(raw.stopReasons.map(normalizeReason))];
  const firstStoppedAt = parseStoredTime(raw.firstStoppedAt, "first_stopped_at");
  const updatedAt = parseStoredTime(raw.updatedAt, "updated_at");
  return {
    schema: "observation-guard/guard-state/v1",
    observationId: config.observationId,
    stopped: true,
    stopReasons,
    firstStoppedAt: new Date(firstStoppedAt).toISOString(),
    updatedAt: new Date(updatedAt).toISOString(),
  };
}

export function loadGuardStateAt(paths, config) {
  const raw = readOptionalJsonFile(paths.guardState);
  return raw === null ? null : normalizeGuardState(raw, config);
}

export function latchStopUnlocked(paths, config, reasons, nowMs) {
  const cleanReasons = [...new Set(reasons.map(normalizeReason))];
  if (cleanReasons.length === 0) return loadGuardStateAt(paths, config);
  const existing = loadGuardStateAt(paths, config);
  const merged = existing ? [...existing.stopReasons] : [];
  for (const reason of cleanReasons) {
    if (!merged.includes(reason)) merged.push(reason);
  }
  if (existing && merged.length === existing.stopReasons.length) return existing;
  const nowIso = new Date(nowMs).toISOString();
  const state = {
    schema: "observation-guard/guard-state/v1",
    observationId: config.observationId,
    stopped: true,
    stopReasons: merged,
    firstStoppedAt: existing ? existing.firstStoppedAt : nowIso,
    updatedAt: nowIso,
  };
  atomicWriteJson(paths.guardState, state);
  return state;
}

export function loadViolations(paths, config) {
  const lines = readJsonLines(paths.violations);
  const violations = [];
  for (const raw of lines) {
    assertPlainObject(raw, "violation");
    assertExactKeys(raw, ["recordType", "observationId", "at", "code"], "violation");
    if (raw.recordType !== "violation") throw new GuardError("violations_corrupt");
    if (raw.observationId !== config.observationId) throw new GuardError("violations_corrupt");
    const at = parseStoredTime(raw.at, "violation_at");
    const code = normalizeReason(raw.code);
    violations.push({ recordType: "violation", observationId: config.observationId, at: new Date(at).toISOString(), code });
  }
  return violations;
}

export function appendViolationUnlocked(paths, config, code, nowMs) {
  const record = {
    recordType: "violation",
    observationId: config.observationId,
    at: new Date(nowMs).toISOString(),
    code: normalizeReason(code),
  };
  appendJsonLine(paths.violations, record);
  latchStopUnlocked(paths, config, [record.code], nowMs);
  return record;
}

// Missing emergency marker returns null; any existing but invalid marker is fail-closed as corrupt.
export function readEmergencyStopAt(paths, config) {
  let info;
  try {
    info = lstatSync(paths.emergencyStop);
  } catch (error) {
    if (error?.code === "ENOENT") return null;
    return {
      corrupt: true,
      reason: "emergency_stop_unreadable",
      failures: ["emergency_stop_unreadable"],
      status: "unconfirmed",
      autoResume: false,
    };
  }
  try {
    if (info.isSymbolicLink() || !info.isFile()) throw new GuardError("not_regular_file");
    const raw = readJsonFile(paths.emergencyStop, { maxBytes: 1024 * 1024 });
    assertPlainObject(raw, "emergency_stop");
    if (
      raw.schema !== "observation-guard/emergency-stop/v1" ||
      raw.observationId !== config.observationId ||
      raw.status !== "unconfirmed" ||
      raw.autoResume !== false ||
      typeof raw.reason !== "string" ||
      !REASON_RE.test(raw.reason) ||
      !Array.isArray(raw.failures) ||
      raw.failures.some((item) => typeof item !== "string" || !REASON_RE.test(item)) ||
      !Number.isSafeInteger(raw.runningInstances) ||
      raw.runningInstances < 0 ||
      !Number.isSafeInteger(raw.activeLeases) ||
      raw.activeLeases < 0
    ) {
      throw new GuardError("emergency_stop_corrupt");
    }
    const triggeredAt = parseStoredTime(raw.triggeredAt, "emergency_triggered_at");
    return {
      corrupt: false,
      schema: raw.schema,
      observationId: raw.observationId,
      triggeredAt: new Date(triggeredAt).toISOString(),
      reason: raw.reason,
      status: "unconfirmed",
      autoResume: false,
      runningInstances: raw.runningInstances,
      activeLeases: raw.activeLeases,
      failures: raw.failures,
    };
  } catch {
    return {
      corrupt: true,
      reason: "emergency_stop_corrupt",
      failures: ["emergency_stop_corrupt"],
      status: "unconfirmed",
      autoResume: false,
    };
  }
}

function readHeartbeatInfo(paths, config, nowMs) {
  let raw = null;
  try {
    raw = readOptionalJsonFile(paths.heartbeat);
  } catch {
    raw = { corrupt: true };
  }
  if (raw === null) {
    return { at: null, atMs: null, ageMs: null, timeoutMs: config.heartbeatTimeoutMs, fresh: false, corrupt: false, missing: true };
  }
  if (
    isPlainObject(raw) &&
    raw.schema === "observation-guard/heartbeat/v1" &&
    raw.observationId === config.observationId &&
    raw.at === null
  ) {
    return { at: null, atMs: null, ageMs: null, timeoutMs: config.heartbeatTimeoutMs, fresh: false, corrupt: false, missing: false };
  }
  let atMs = null;
  try {
    if (isPlainObject(raw) && raw.schema === "observation-guard/heartbeat/v1" && raw.observationId === config.observationId) {
      atMs = parseStoredTime(raw.at, "heartbeat_at");
    }
  } catch {
    atMs = null;
  }
  if (atMs === null) {
    return { at: null, atMs: null, ageMs: null, timeoutMs: config.heartbeatTimeoutMs, fresh: false, corrupt: true, missing: false };
  }
  const ageMs = nowMs - atMs;
  const fresh = ageMs >= 0 && ageMs <= config.heartbeatTimeoutMs;
  return {
    at: new Date(atMs).toISOString(),
    atMs,
    ageMs,
    timeoutMs: config.heartbeatTimeoutMs,
    fresh,
    corrupt: false,
    missing: false,
  };
}

export function readStopReportAt(paths, config) {
  const raw = readOptionalJsonFile(paths.stopReport);
  if (raw === null) return null;
  assertPlainObject(raw, "stop_report");
  if (raw.schema !== "observation-guard/stop-report/v1" || raw.observationId !== config.observationId) {
    throw new GuardError("stop_report_corrupt");
  }
  if (raw.status !== "confirmed" && raw.status !== "unconfirmed") {
    throw new GuardError("stop_report_corrupt");
  }
  if (raw.autoResume !== false) throw new GuardError("stop_report_corrupt");
  if (typeof raw.trigger !== "string" || !REASON_RE.test(raw.trigger)) throw new GuardError("stop_report_corrupt");
  if (!Array.isArray(raw.failures)) throw new GuardError("stop_report_corrupt");
  const failures = raw.failures.map(normalizeReason);
  if (!Number.isSafeInteger(raw.runningInstances) || raw.runningInstances < 0) {
    throw new GuardError("stop_report_corrupt");
  }
  if (!Number.isSafeInteger(raw.activeLeases) || raw.activeLeases < 0) {
    throw new GuardError("stop_report_corrupt");
  }
  const triggeredAt = parseStoredTime(raw.triggeredAt, "triggered_at");
  return {
    schema: "observation-guard/stop-report/v1",
    observationId: config.observationId,
    trigger: raw.trigger,
    triggeredAt: new Date(triggeredAt).toISOString(),
    status: raw.status,
    autoResume: false,
    failures,
    runningInstances: raw.runningInstances,
    activeLeases: raw.activeLeases,
    actions: raw.actions,
    stopReasons: Array.isArray(raw.stopReasons) ? raw.stopReasons.map(normalizeReason) : [],
  };
}

function emptyBucket() {
  return { events: 0, seconds: 0, containerCostUsd: 0, additionalCostUsd: 0, costUsd: 0 };
}

function addBucket(bucket, seconds, containerCost, additionalCost) {
  bucket.events += 1;
  bucket.seconds += seconds;
  bucket.containerCostUsd += containerCost;
  bucket.additionalCostUsd += additionalCost;
  bucket.costUsd += containerCost + additionalCost;
}

function emptyMetricSummary() {
  return {
    events: 0,
    seconds: 0,
    containerCostUsd: 0,
    additionalCostUsd: 0,
    costUsd: 0,
    vcpuSeconds: 0,
    memoryGiBSeconds: 0,
    diskGBSeconds: 0,
    counters: {},
  };
}

export function aggregateUsage(events) {
  const totals = {
    events: 0,
    ownEvents: 0,
    seconds: 0,
    containerCostUsd: 0,
    additionalCostUsd: 0,
    costUsd: 0,
    vcpuSeconds: 0,
    memoryGiBSeconds: 0,
    diskGBSeconds: 0,
    counters: {},
    ownCounters: {},
    own: emptyMetricSummary(),
    carryover: emptyMetricSummary(),
    additionalCostsByCategory: {},
    byKind: {
      original: emptyBucket(),
      restore: emptyBucket(),
      management: emptyBucket(),
    },
    byUtcMonth: {},
    byBillingPeriod: {},
    byUtcDay: {},
    bySource: {},
    carryoverEvents: 0,
  };
  for (const event of events) {
    const ownEvent = event.carryoverFrom === null;
    if (ownEvent) totals.ownEvents += 1;
    const spec = INSTANCE_SPECS[event.instanceType];
    const containerCost = event.durationSeconds * COST_PER_SECOND[event.instanceType];
    let additionalCost = 0;
    for (const [category, value] of Object.entries(event.additionalCostsUsd)) {
      additionalCost += value;
      totals.additionalCostsByCategory[category] =
        (totals.additionalCostsByCategory[category] ?? 0) + value;
    }
    const cost = containerCost + additionalCost;
    const vcpuSeconds = event.durationSeconds * spec.vcpu;
    const memoryGiBSeconds = event.durationSeconds * spec.memoryGiB;
    const diskGBSeconds = event.durationSeconds * spec.diskGB;
    totals.events += 1;
    totals.seconds += event.durationSeconds;
    totals.containerCostUsd += containerCost;
    totals.additionalCostUsd += additionalCost;
    totals.costUsd += cost;
    totals.vcpuSeconds += vcpuSeconds;
    totals.memoryGiBSeconds += memoryGiBSeconds;
    totals.diskGBSeconds += diskGBSeconds;
    addBucket(totals.byKind[event.kind], event.durationSeconds, containerCost, additionalCost);
    const month = event.at.slice(0, 7);
    if (!totals.byUtcMonth[month]) totals.byUtcMonth[month] = emptyBucket();
    addBucket(totals.byUtcMonth[month], event.durationSeconds, containerCost, additionalCost);
    const period = event.billingPeriod ?? "unspecified";
    if (!totals.byBillingPeriod[period]) totals.byBillingPeriod[period] = emptyBucket();
    addBucket(totals.byBillingPeriod[period], event.durationSeconds, containerCost, additionalCost);
    const day = event.at.slice(0, 10);
    if (!totals.byUtcDay[day]) totals.byUtcDay[day] = emptyBucket();
    addBucket(totals.byUtcDay[day], event.durationSeconds, containerCost, additionalCost);
    const source = event.carryoverFrom ?? "own";
    if (!totals.bySource[source]) totals.bySource[source] = emptyBucket();
    addBucket(totals.bySource[source], event.durationSeconds, containerCost, additionalCost);

    const metricBucket = ownEvent ? totals.own : totals.carryover;
    metricBucket.events += 1;
    metricBucket.seconds += event.durationSeconds;
    metricBucket.containerCostUsd += containerCost;
    metricBucket.additionalCostUsd += additionalCost;
    metricBucket.costUsd += cost;
    metricBucket.vcpuSeconds += vcpuSeconds;
    metricBucket.memoryGiBSeconds += memoryGiBSeconds;
    metricBucket.diskGBSeconds += diskGBSeconds;
    for (const [key, value] of Object.entries(event.counters)) {
      totals.counters[key] = (totals.counters[key] ?? 0) + value;
      metricBucket.counters[key] = (metricBucket.counters[key] ?? 0) + value;
      if (ownEvent) {
        totals.ownCounters[key] = (totals.ownCounters[key] ?? 0) + value;
      }
    }
    if (!ownEvent) totals.carryoverEvents += 1;
  }
  return totals;
}

function metricFromSummary(summary, metric) {
  if (metric === "seconds") return summary.seconds;
  if (metric === "vcpuSeconds") return summary.vcpuSeconds;
  if (metric === "memoryGiBSeconds") return summary.memoryGiBSeconds;
  if (metric === "diskGBSeconds") return summary.diskGBSeconds;
  if (metric === "costUsd") return summary.costUsd;
  const match = METRIC_COUNTER_RE.exec(metric);
  if (match) return summary.counters[match[1]] ?? 0;
  throw new GuardError("invalid_quota_metric");
}

export function metricValue(metric, totals) {
  if (metric === "seconds") return totals.seconds;
  if (metric === "vcpuSeconds") return totals.vcpuSeconds;
  if (metric === "memoryGiBSeconds") return totals.memoryGiBSeconds;
  if (metric === "diskGBSeconds") return totals.diskGBSeconds;
  if (metric === "costUsd") return totals.costUsd;
  const match = METRIC_COUNTER_RE.exec(metric);
  if (match) {
    if (!Object.hasOwn(totals.counters, match[1])) {
      throw new GuardError("metric_missing", `counter metric is not measured: ${metric}`);
    }
    return totals.counters[match[1]];
  }
  throw new GuardError("invalid_quota_metric");
}

function latestOwnEventForMetric(metric, journal) {
  let latest = null;
  const counterMatch = METRIC_COUNTER_RE.exec(metric);
  for (const event of journal.events) {
    if (event.carryoverFrom !== null) continue;
    if (metric.startsWith("counter:")) {
      if (!counterMatch || !Object.hasOwn(event.counters, counterMatch[1])) continue;
    }
    const at = Date.parse(event.at);
    latest = latest === null ? at : Math.max(latest, at);
  }
  return latest;
}

function metricMeasurementState(metric, journal, config, nowMs) {
  const latestMs = latestOwnEventForMetric(metric, journal);
  const measured = latestMs !== null;
  const ageMs = measured ? nowMs - latestMs : null;
  const fresh = measured && ageMs >= 0 && ageMs <= config.measurementFreshnessMs;
  return {
    metric,
    measured,
    fresh,
    latestAt: latestMs === null ? null : new Date(latestMs).toISOString(),
    ageMs,
  };
}

function activeLaunchRecords(journal) {
  return journal.launchOrder
    .map((id) => journal.launches.get(id))
    .filter((launch) => !journal.finishes.has(launch.launchId));
}

function splitUtcDays(startMs, endMs) {
  const out = {};
  let cursor = startMs;
  while (cursor < endMs) {
    const iso = new Date(cursor).toISOString();
    const day = iso.slice(0, 10);
    const nextDayMs = Date.parse(`${day}T00:00:00.000Z`) + DAY_MS;
    const segmentEnd = Math.min(endMs, nextDayMs);
    out[day] = (out[day] ?? 0) + (segmentEnd - cursor) / 1000;
    cursor = segmentEnd;
  }
  return out;
}

function buildLaunchAccounting(journal, config, nowMs) {
  const reportedByLaunch = new Map();
  const reportedByLaunchDay = new Map();
  for (const event of journal.events) {
    if (event.launchId === null || event.carryoverFrom !== null) continue;
    reportedByLaunch.set(
      event.launchId,
      (reportedByLaunch.get(event.launchId) ?? 0) + event.durationSeconds,
    );
    let days = reportedByLaunchDay.get(event.launchId);
    if (!days) {
      days = new Map();
      reportedByLaunchDay.set(event.launchId, days);
    }
    const day = event.at.slice(0, 10);
    days.set(day, (days.get(day) ?? 0) + event.durationSeconds);
  }

  const estimate = {
    seconds: 0,
    costUsd: 0,
    vcpuSeconds: 0,
    memoryGiBSeconds: 0,
    diskGBSeconds: 0,
    activeSeconds: 0,
    finishedSeconds: 0,
    activeCostUsd: 0,
    finishedCostUsd: 0,
  };
  const estimatedByUtcDay = {};
  const activeInfo = [];
  const stopReasons = [];
  const unreconciledLaunches = [];
  const worstSpec = INSTANCE_SPECS["standard-4"];
  const worstCost = COST_PER_SECOND["standard-4"];

  for (const launchId of journal.launchOrder) {
    const launch = journal.launches.get(launchId);
    const finish = journal.finishes.get(launchId) ?? null;
    const launchAtMs = Date.parse(launch.at);
    const endMs = finish ? Date.parse(finish.at) : Math.max(launchAtMs, nowMs);
    const elapsedSeconds = Math.max(0, (endMs - launchAtMs) / 1000);
    if (elapsedSeconds > config.maxRunSeconds + EPS) addUnique(stopReasons, "run_seconds_limit");
    if (elapsedSeconds > config.maxRunSeconds + config.stopMarginSeconds + EPS) {
      addUnique(stopReasons, "run_lifetime_exceeded");
    }
    const reported = reportedByLaunch.get(launchId) ?? 0;
    const unreported = Math.max(0, elapsedSeconds - reported);
    if (unreported > EPS || !finish) {
      unreconciledLaunches.push({
        launchId,
        active: !finish,
        elapsedSeconds: round(elapsedSeconds),
        reportedSeconds: round(reported),
        unreportedSeconds: round(unreported),
      });
    }
    if (unreported > 0) {
      estimate.seconds += unreported;
      const cost = unreported * worstCost;
      estimate.costUsd += cost;
      estimate.vcpuSeconds += unreported * worstSpec.vcpu;
      estimate.memoryGiBSeconds += unreported * worstSpec.memoryGiB;
      estimate.diskGBSeconds += unreported * worstSpec.diskGB;
      if (finish) {
        estimate.finishedSeconds += unreported;
        estimate.finishedCostUsd += cost;
      } else {
        estimate.activeSeconds += unreported;
        estimate.activeCostUsd += cost;
      }
      if (endMs > launchAtMs) {
        const segments = splitUtcDays(launchAtMs, endMs);
        const reportedDays = reportedByLaunchDay.get(launchId) ?? new Map();
        const residualDays = {};
        let residualSum = 0;
        for (const [day, segmentSeconds] of Object.entries(segments)) {
          const residual = Math.max(0, segmentSeconds - (reportedDays.get(day) ?? 0));
          if (residual > 0) {
            residualDays[day] = residual;
            residualSum += residual;
          }
        }
        if (residualSum > 0) {
          const scale = Math.min(1, unreported / residualSum);
          for (const [day, residual] of Object.entries(residualDays)) {
            const share = residual * scale;
            if (share > 0) {
              estimatedByUtcDay[day] = (estimatedByUtcDay[day] ?? 0) + share;
            }
          }
        }
      }
    }
    if (!finish) {
      activeInfo.push({
        launchId: launch.launchId,
        kind: launch.kind,
        at: launch.at,
        isolation: launch.isolation,
        plannedSeconds: launch.plannedSeconds,
        elapsedSeconds: round(elapsedSeconds),
        reportedSeconds: round(reported),
        unreportedSeconds: round(unreported),
      });
    }
  }
  return { estimate, estimatedByUtcDay, activeInfo, stopReasons, unreconciledLaunches };
}

function addUnique(bucket, reason) {
  if (!bucket.includes(reason)) bucket.push(reason);
}

function inspectSimulationForStopReport(paths) {
  const failures = [];
  let runningInstances = 0;
  let activeLeases = 0;
  const readSim = (path) => {
    const raw = readOptionalJsonFile(path);
    if (raw === null) throw new GuardError("simulation_unreadable");
    return raw;
  };
  try {
    const instances = readSim(paths.simInstances);
    if (!Array.isArray(instances.instances)) throw new GuardError("simulation_unreadable");
    runningInstances = instances.instances.filter((item) => item?.running === true).length;
    if (runningInstances > 0) failures.push("residual_instances");
  } catch {
    failures.push("simulation_unreadable");
  }
  try {
    const budget = readSim(paths.simBudget);
    if (!Array.isArray(budget.leases)) throw new GuardError("simulation_unreadable");
    activeLeases = budget.leases.filter(
      (lease) => lease?.active === true || lease?.endedAt === null,
    ).length;
    if (activeLeases > 0) failures.push("residual_leases");
    if (budget.halted !== true) failures.push("residual_budget");
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    const ingestion = readSim(paths.simIngestion);
    if (ingestion.active !== false) failures.push("residual_ingestion");
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    const schedules = readSim(paths.simSchedules);
    if (schedules.active !== false) failures.push("residual_schedules");
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  try {
    const independent = readSim(paths.simIndependentStop);
    if (independent.triggered !== true) failures.push("residual_independent_stop");
  } catch {
    if (!failures.includes("simulation_unreadable")) failures.push("simulation_unreadable");
  }
  return { failures: [...new Set(failures)], runningInstances, activeLeases };
}

function reconcileStopReport(paths, config, stopReport, nowMs) {
  if (stopReport === null) return null;
  const reality = inspectSimulationForStopReport(paths);
  const failures = [...stopReport.failures];
  for (const failure of reality.failures) {
    if (!failures.includes(failure)) failures.push(failure);
  }
  if (stopReport.actions === undefined || !isPlainObject(stopReport.actions)) {
    if (!failures.includes("stop_actions_missing")) failures.push("stop_actions_missing");
  } else {
    for (const name of ["ingestion", "schedules", "budget", "independent_stop", "reconcile"]) {
      if (stopReport.actions[name]?.ok !== true) {
        const code = `action_failed:${name}`;
        if (!failures.includes(code)) failures.push(code);
      }
    }
  }
  if (stopReport.status !== "confirmed" && failures.length === 0) {
    failures.push("prior_stop_unconfirmed");
  }
  const needsUnconfirmed =
    stopReport.status !== "confirmed" ||
    failures.length > 0 ||
    reality.runningInstances !== 0 ||
    reality.activeLeases !== 0;
  if (!needsUnconfirmed) return stopReport;

  const updated = {
    ...stopReport,
    status: "unconfirmed",
    failures,
    runningInstances: reality.runningInstances,
    activeLeases: reality.activeLeases,
    stopReasons: [...new Set([...(stopReport.stopReasons ?? []), "stop_unconfirmed"])],
  };
  const changed =
    stopReport.status !== updated.status ||
    JSON.stringify(stopReport.failures) !== JSON.stringify(updated.failures) ||
    stopReport.runningInstances !== updated.runningInstances ||
    stopReport.activeLeases !== updated.activeLeases;
  if (changed) {
    atomicWriteJson(paths.stopReport, {
      schema: "observation-guard/stop-report/v1",
      observationId: config.observationId,
      trigger: updated.trigger,
      triggeredAt: updated.triggeredAt,
      status: "unconfirmed",
      autoResume: false,
      failures: updated.failures,
      runningInstances: updated.runningInstances,
      activeLeases: updated.activeLeases,
      stopReasons: updated.stopReasons,
      actions: updated.actions,
    });
    latchStopUnlocked(paths, config, ["stop_unconfirmed"], nowMs);
  }
  return updated;
}

function roundBucket(bucket) {
  return {
    events: bucket.events,
    seconds: round(bucket.seconds),
    containerCostUsd: round(bucket.containerCostUsd),
    additionalCostUsd: round(bucket.additionalCostUsd),
    costUsd: round(bucket.costUsd),
  };
}

function roundBuckets(object) {
  return Object.fromEntries(
    Object.keys(object)
      .sort()
      .map((key) => [key, roundBucket(object[key])]),
  );
}

function evaluateUnlocked({ paths, config, journal, nowMs }) {
  const notice = [];
  const warn = [];
  const hold = [];
  const stop = [];

  const guardState = loadGuardStateAt(paths, config);
  if (guardState) for (const reason of guardState.stopReasons) addUnique(stop, reason);
  const violations = loadViolations(paths, config);
  for (const violation of violations) addUnique(stop, violation.code);
  const emergencyStop = readEmergencyStopAt(paths, config);
  if (emergencyStop !== null) {
    addUnique(stop, "emergency_stop");
    addUnique(stop, "stop_unconfirmed");
    for (const failure of emergencyStop.failures) {
      if (typeof failure === "string" && REASON_RE.test(failure)) addUnique(stop, failure);
    }
  }
  const rawStopReport = readStopReportAt(paths, config);
  const stopReport = reconcileStopReport(paths, config, rawStopReport, nowMs);
  if (stopReport) {
    addUnique(stop, "simulated_stop");
    for (const failure of stopReport.failures) {
      if (typeof failure === "string" && REASON_RE.test(failure)) addUnique(stop, failure);
    }
    if (stopReport.status === "unconfirmed") addUnique(stop, "stop_unconfirmed");
  }

  const heartbeat = readHeartbeatInfo(paths, config, nowMs);
  if (!heartbeat.fresh) addUnique(stop, "monitoring_interrupted");

  const totals = aggregateUsage(journal.events);
  const startMs = Date.parse(config.window.start);
  const deadlineMs = Date.parse(config.window.deadline);

  if (nowMs < startMs) addUnique(hold, "before_window_start");
  if (nowMs >= deadlineMs) addUnique(stop, "deadline_exceeded");
  let latestRecordAt = null;
  for (const event of journal.events) {
    const at = Date.parse(event.at);
    latestRecordAt = latestRecordAt === null ? at : Math.max(latestRecordAt, at);
  }
  for (const launch of journal.launches.values()) {
    const at = Date.parse(launch.at);
    latestRecordAt = latestRecordAt === null ? at : Math.max(latestRecordAt, at);
  }
  for (const finish of journal.finishes.values()) {
    const at = Date.parse(finish.at);
    latestRecordAt = latestRecordAt === null ? at : Math.max(latestRecordAt, at);
  }
  if (latestRecordAt !== null && latestRecordAt >= deadlineMs) addUnique(stop, "deadline_exceeded");

  // Measurement freshness is about this observation's own measurements, not heartbeat or carryover.
  let latestMeasurementAt = null;
  for (const event of journal.events) {
    if (event.carryoverFrom !== null) continue;
    const at = Date.parse(event.at);
    latestMeasurementAt = latestMeasurementAt === null ? at : Math.max(latestMeasurementAt, at);
  }
  let measurementAgeMs = null;
  let measurementFresh = false;
  if (latestMeasurementAt === null) {
    addUnique(stop, "measurement_missing");
  } else {
    measurementAgeMs = nowMs - latestMeasurementAt;
    measurementFresh = measurementAgeMs >= 0 && measurementAgeMs <= config.measurementFreshnessMs;
    if (!measurementFresh) addUnique(stop, "measurement_stale");
  }

  // Active and finished launches retain unreported elapsed time and worst-case cost/resources.
  const launchAccounting = buildLaunchAccounting(journal, config, nowMs);
  const estimate = launchAccounting.estimate;
  const estimatedByUtcDay = launchAccounting.estimatedByUtcDay;
  const activeInfo = launchAccounting.activeInfo;
  for (const reason of launchAccounting.stopReasons) addUnique(stop, reason);

  const effective = {
    seconds: totals.seconds + estimate.seconds,
    containerCostUsd: totals.containerCostUsd + estimate.costUsd,
    additionalCostUsd: totals.additionalCostUsd,
    costUsd: totals.costUsd + estimate.costUsd,
    vcpuSeconds: totals.vcpuSeconds + estimate.vcpuSeconds,
    memoryGiBSeconds: totals.memoryGiBSeconds + estimate.memoryGiBSeconds,
    diskGBSeconds: totals.diskGBSeconds + estimate.diskGBSeconds,
  };

  const effectiveByUtcDay = {};
  for (const [day, bucket] of Object.entries(totals.byUtcDay)) {
    effectiveByUtcDay[day] = bucket.seconds + (estimatedByUtcDay[day] ?? 0);
  }
  for (const [day, seconds] of Object.entries(estimatedByUtcDay)) {
    if (!(day in effectiveByUtcDay)) effectiveByUtcDay[day] = seconds;
  }
  for (const [day, seconds] of Object.entries(effectiveByUtcDay)) {
    if (seconds > config.dailyRunSeconds + EPS) {
      addUnique(stop, `daily_seconds_limit:${day}`);
    }
  }

  if (effective.seconds + EPS >= config.maxTotalSeconds) addUnique(stop, "seconds_limit");

  const ratioReasons = (name, ratio) => {
    if (ratio + EPS >= THRESHOLDS.ratio.stop) addUnique(stop, `quota_stop:${name}`);
    if (ratio + EPS >= THRESHOLDS.ratio.hold) addUnique(hold, `quota_hold:${name}`);
    if (ratio + EPS >= THRESHOLDS.ratio.warn) addUnique(warn, `quota_warn:${name}`);
    if (ratio + EPS >= THRESHOLDS.ratio.notice) addUnique(notice, `quota_notice:${name}`);
  };

  const totalRatio = effective.seconds / config.maxTotalSeconds;
  ratioReasons("total-seconds", totalRatio);

  const effectiveMetric = (metric) => {
    if (metric === "seconds") return effective.seconds;
    if (metric === "vcpuSeconds") return effective.vcpuSeconds;
    if (metric === "memoryGiBSeconds") return effective.memoryGiBSeconds;
    if (metric === "diskGBSeconds") return effective.diskGBSeconds;
    if (metric === "costUsd") return effective.costUsd;
    const match = METRIC_COUNTER_RE.exec(metric);
    if (match && Object.hasOwn(totals.counters, match[1])) return totals.counters[match[1]];
    return null;
  };

  const configuredMetrics = [
    ...new Set([...computeQuotas(config).map((quota) => quota.metric), ...config.requiredMetrics]),
  ];
  const metricStates = new Map();
  for (const metric of configuredMetrics) {
    metricStates.set(metric, metricMeasurementState(metric, journal, config, nowMs));
  }

  const quotas = computeQuotas(config).map((quota) => {
    const state = metricStates.get(quota.metric);
    const base = {
      name: quota.name,
      metric: quota.metric,
      remaining: round(quota.remaining),
      otherUse: round(quota.otherUse),
      teardownReserve: round(quota.teardownReserve),
      available: round(quota.available),
      maxAllocation: round(quota.maxAllocation),
      allocation: round(quota.allocation),
      measured: state.measured,
      fresh: state.fresh,
      latestMeasurementAt: state.latestAt,
      measurementAgeMs: state.ageMs,
    };
    if (!state.measured) {
      addUnique(stop, `quota_metric_missing:${quota.name}`);
      return { ...base, used: null, ratio: null };
    }
    if (!state.fresh) addUnique(stop, `quota_metric_stale:${quota.name}`);
    const used = effectiveMetric(quota.metric);
    const ratio = used / quota.allocation;
    ratioReasons(quota.name, ratio);
    return {
      ...base,
      used: round(used),
      ratio: round(ratio),
    };
  });

  const requiredMetrics = config.requiredMetrics.map((metric) => {
    const state = metricStates.get(metric);
    if (!state.measured) addUnique(stop, `required_metric_missing:${metric}`);
    else if (!state.fresh) addUnique(stop, `required_metric_stale:${metric}`);
    return {
      metric,
      measured: state.measured,
      fresh: state.fresh,
      latestMeasurementAt: state.latestAt,
      measurementAgeMs: state.ageMs,
      value: state.measured ? round(effectiveMetric(metric)) : null,
    };
  });

  const cost = effective.costUsd;
  if (cost + EPS >= THRESHOLDS.costUsd.stop) addUnique(stop, "cost_stop");
  if (cost + EPS >= THRESHOLDS.costUsd.hold) addUnique(hold, "cost_hold");
  if (cost + EPS >= THRESHOLDS.costUsd.reestimate) addUnique(warn, "cost_reestimate");
  if (cost + EPS >= THRESHOLDS.costUsd.notice) addUnique(notice, "cost_notice");

  const durationMs = deadlineMs - startMs;
  const elapsedMs = nowMs - startMs;
  const projection = {
    elapsedMs,
    effectiveElapsedMs: null,
    projectedSeconds: null,
    projectedCostUsd: null,
    quotas: [],
  };
  if (elapsedMs > 0) {
    let effectiveElapsedMs = Math.max(elapsedMs, config.projection.minElapsedMs);
    if (effectiveElapsedMs <= 0) effectiveElapsedMs = elapsedMs;
    const factor = durationMs / effectiveElapsedMs;
    const ownEstimateMetric = (metric) => {
      if (metric === "seconds") return estimate.seconds;
      if (metric === "vcpuSeconds") return estimate.vcpuSeconds;
      if (metric === "memoryGiBSeconds") return estimate.memoryGiBSeconds;
      if (metric === "diskGBSeconds") return estimate.diskGBSeconds;
      if (metric === "costUsd") return estimate.costUsd;
      return 0;
    };
    // Carryover is a fixed historical baseline; only the current observation's increment is projected.
    const projectedMetric = (metric) =>
      metricFromSummary(totals.carryover, metric) +
      (metricFromSummary(totals.own, metric) + ownEstimateMetric(metric)) * factor;
    const projectedSeconds = projectedMetric("seconds");
    const projectedCost = projectedMetric("costUsd");
    projection.effectiveElapsedMs = effectiveElapsedMs;
    projection.projectedSeconds = round(projectedSeconds);
    projection.projectedCostUsd = round(projectedCost);
    if (projectedSeconds > config.maxTotalSeconds + EPS) addUnique(stop, "projected_seconds_overage");
    if (projectedCost + EPS >= THRESHOLDS.costUsd.stop) addUnique(stop, "projected_cost_overage");
    for (const quota of quotas) {
      if (!quota.measured) {
        projection.quotas.push({
          name: quota.name,
          metric: quota.metric,
          measured: false,
          projected: null,
          allocation: round(quota.allocation),
        });
        continue;
      }
      const projected = projectedMetric(quota.metric);
      projection.quotas.push({
        name: quota.name,
        metric: quota.metric,
        measured: true,
        projected: round(projected),
        allocation: round(quota.allocation),
      });
      if (projected > quota.allocation + EPS) addUnique(stop, `projected_quota_overage:${quota.name}`);
    }
  }

  let finalGuardState = guardState;
  if (stop.length > 0) {
    finalGuardState = latchStopUnlocked(paths, config, stop, nowMs);
  }

  const status =
    stop.length > 0
      ? "stop"
      : hold.length > 0
        ? "hold"
        : warn.length > 0
          ? "warn"
          : notice.length > 0
            ? "notice"
            : "ok";
  const allowed = status !== "stop" && status !== "hold";

  const cleanTotals = {
    events: totals.events,
    ownEvents: totals.ownEvents,
    seconds: round(totals.seconds),
    costUsd: round(totals.costUsd),
    containerCostUsd: round(totals.containerCostUsd),
    additionalCostUsd: round(totals.additionalCostUsd),
    vcpuSeconds: round(totals.vcpuSeconds),
    memoryGiBSeconds: round(totals.memoryGiBSeconds),
    diskGBSeconds: round(totals.diskGBSeconds),
    byKind: Object.fromEntries(KINDS.map((kind) => [kind, roundBucket(totals.byKind[kind])])),
    byUtcMonth: roundBuckets(totals.byUtcMonth),
    byBillingPeriod: roundBuckets(totals.byBillingPeriod),
    byUtcDay: roundBuckets(totals.byUtcDay),
    bySource: roundBuckets(totals.bySource),
    carryoverEvents: totals.carryoverEvents,
    counters: Object.fromEntries(
      Object.keys(totals.counters)
        .sort()
        .map((key) => [key, round(totals.counters[key])]),
    ),
    additionalCostsByCategory: Object.fromEntries(
      Object.keys(totals.additionalCostsByCategory)
        .sort()
        .map((key) => [key, round(totals.additionalCostsByCategory[key])]),
    ),
  };

  return {
    schema: "observation-guard/status/v1",
    observationId: config.observationId,
    evaluatedAt: new Date(nowMs).toISOString(),
    window: { start: config.window.start, deadline: config.window.deadline },
    status,
    allowed,
    stopLatched: stop.length > 0,
    firstStoppedAt: finalGuardState?.firstStoppedAt ?? null,
    unconfirmedStop:
      emergencyStop !== null ||
      stopReport?.status === "unconfirmed" ||
      stop.includes("stop_unconfirmed"),
    reasons: { stop, hold, warn, notice },
    thresholds: {
      ratio: THRESHOLDS.ratio,
      costUsd: THRESHOLDS.costUsd,
      maxTotalSeconds: config.maxTotalSeconds,
    },
    limits: {
      maxTotalSeconds: config.maxTotalSeconds,
      dailyRunSeconds: config.dailyRunSeconds,
      maxRunSeconds: config.maxRunSeconds,
      stopMarginSeconds: config.stopMarginSeconds,
      maxLifetimeSeconds: config.maxRunSeconds + config.stopMarginSeconds,
      measurementFreshnessMs: config.measurementFreshnessMs,
      loadMode: config.loadMode,
      maxConcurrent: config.maxConcurrent,
    },
    seconds: {
      used: round(effective.seconds),
      reported: round(totals.seconds),
      activeUnreported: round(estimate.activeSeconds),
      finishedUnreported: round(estimate.finishedSeconds),
      unreported: round(estimate.seconds),
      limit: config.maxTotalSeconds,
      ratio: round(totalRatio),
      byKind: {
        original: round(totals.byKind.original.seconds),
        restore: round(totals.byKind.restore.seconds),
        management: round(totals.byKind.management.seconds),
      },
    },
    daily: {
      limitSeconds: config.dailyRunSeconds,
      byUtcDay: Object.fromEntries(
        Object.keys(effectiveByUtcDay)
          .sort()
          .map((day) => [day, round(effectiveByUtcDay[day])]),
      ),
    },
    cost: {
      currency: "USD",
      used: round(cost),
      reported: round(totals.costUsd),
      containerReported: round(totals.containerCostUsd),
      additionalReported: round(totals.additionalCostUsd),
      activeUnreported: round(estimate.activeCostUsd),
      finishedUnreported: round(estimate.finishedCostUsd),
      unreported: round(estimate.costUsd),
      thresholdsUsd: THRESHOLDS.costUsd,
      projectedUsd: projection.projectedCostUsd,
    },
    totals: cleanTotals,
    measurement: {
      latestAt: latestMeasurementAt === null ? null : new Date(latestMeasurementAt).toISOString(),
      ageMs: measurementAgeMs,
      freshnessMs: config.measurementFreshnessMs,
      fresh: measurementFresh,
    },
    quotas,
    requiredMetrics,
    projection,
    heartbeat: {
      at: heartbeat.at,
      ageMs: heartbeat.ageMs,
      timeoutMs: heartbeat.timeoutMs,
      fresh: heartbeat.fresh,
    },
    activeLaunches: activeInfo,
    unreconciledLaunches: launchAccounting.unreconciledLaunches,
    stopReport: stopReport
      ? {
          status: stopReport.status,
          trigger: stopReport.trigger,
          triggeredAt: stopReport.triggeredAt,
          failures: stopReport.failures,
          runningInstances: stopReport.runningInstances,
          activeLeases: stopReport.activeLeases,
          autoResume: false,
        }
      : null,
    emergencyStop: emergencyStop
      ? {
          status: emergencyStop.status,
          reason: emergencyStop.reason,
          triggeredAt: emergencyStop.triggeredAt ?? null,
          failures: emergencyStop.failures,
          corrupt: emergencyStop.corrupt === true,
          autoResume: false,
        }
      : null,
  };
}

export function recordUsage({ stateDir, observationId, event, now }) {
  const nowMs = parseNowOrThrow(now);
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    const journal = loadJournal(paths, config);
    const normalized = normalizeUsageEvent(event, config);
    const canonical = JSON.stringify(normalized);
    const existing = journal.usageById.get(normalized.eventId);
    if (existing !== undefined) {
      if (existing !== canonical) {
        appendViolationUnlocked(paths, config, "event_conflict", nowMs);
        throw new GuardError("event_conflict", "eventId already exists with a different payload");
      }
      const evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { recorded: false, duplicate: true, event: normalized, evaluation };
    }
    if (normalized.launchId !== null && !journal.launches.has(normalized.launchId)) {
      throw new GuardError("unknown_launch", "usage event references an unknown launch");
    }
    appendJsonLine(paths.ledger, normalized);
    journal.events.push(normalized);
    journal.usageById.set(normalized.eventId, canonical);
    if (normalized.isolation !== config.isolationLabel) {
      appendViolationUnlocked(paths, config, "isolation_escape", nowMs);
    }
    const evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
    return { recorded: true, duplicate: false, event: normalized, evaluation };
  });
}

export function recordLaunch({ stateDir, observationId, launch, now }) {
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    const journal = loadJournal(paths, config);
    const nowMs = parseNowOrThrow(now);
    const normalized = normalizeLaunchRecord(launch, config, { nowMs });
    const startMs = Date.parse(config.window.start);
    const deadlineMs = Date.parse(config.window.deadline);
    const launchAtMs = Date.parse(normalized.at);
    if (nowMs < startMs || launchAtMs < startMs) {
      appendViolationUnlocked(paths, config, "before_window_start", nowMs);
      const evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "before_window_start", evaluation };
    }
    let evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
    if (!evaluation.allowed) {
      return { allowed: false, recorded: false, reason: "guard_not_allowed", evaluation };
    }
    if (launchAtMs > nowMs) {
      appendViolationUnlocked(paths, config, "future_launch", nowMs);
      evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "future_launch", evaluation };
    }
    if (launchAtMs < nowMs) {
      appendViolationUnlocked(paths, config, "retroactive_launch", nowMs);
      evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "retroactive_launch", evaluation };
    }
    if (normalized.isolation !== config.isolationLabel) {
      appendViolationUnlocked(paths, config, "isolation_escape", nowMs);
      evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "isolation_escape", evaluation };
    }
    if (journal.launches.has(normalized.launchId)) {
      appendViolationUnlocked(paths, config, "duplicate_launch_id", nowMs);
      evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "duplicate_launch_id", evaluation };
    }
    if (activeLaunchRecords(journal).length >= config.maxConcurrent) {
      appendViolationUnlocked(paths, config, "concurrency_exceeded", nowMs);
      evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { allowed: false, recorded: false, reason: "concurrency_exceeded", evaluation };
    }
    const planned = normalized.plannedSeconds;
    if (launchAtMs + (planned + config.stopMarginSeconds) * 1000 > deadlineMs) {
      return { allowed: false, recorded: false, reason: "planned_exceeds_window", evaluation };
    }
    if (evaluation.seconds.used + planned + config.stopMarginSeconds > config.maxTotalSeconds + EPS) {
      return { allowed: false, recorded: false, reason: "planned_exceeds_total", evaluation };
    }
    const plannedDays =
      planned > 0 ? splitUtcDays(launchAtMs, launchAtMs + planned * 1000) : {};
    for (const [day, seconds] of Object.entries(plannedDays)) {
      if ((evaluation.daily.byUtcDay[day] ?? 0) + seconds > config.dailyRunSeconds + EPS) {
        return { allowed: false, recorded: false, reason: "planned_exceeds_daily", evaluation };
      }
    }
    appendJsonLine(paths.ledger, normalized);
    journal.launches.set(normalized.launchId, normalized);
    journal.launchOrder.push(normalized.launchId);
    evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
    if (!evaluation.allowed) {
      return {
        allowed: false,
        recorded: true,
        reason: evaluation.status === "stop" ? "post_launch_stop" : "post_launch_hold",
        launch: normalized,
        evaluation,
      };
    }
    return { allowed: true, recorded: true, launch: normalized, evaluation };
  });
}

export function recordFinish({ stateDir, observationId, finish, now }) {
  const nowMs = parseNowOrThrow(now);
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    const journal = loadJournal(paths, config);
    const normalized = normalizeFinishRecord(finish, config);
    const launch = journal.launches.get(normalized.launchId);
    if (!launch) throw new GuardError("unknown_launch", "finish references an unknown launch");
    if (Date.parse(normalized.at) < Date.parse(launch.at)) {
      throw new GuardError("finish_before_launch", "finish time is before launch time");
    }
    const existing = journal.finishes.get(normalized.launchId);
    if (existing) {
      if (existing.at !== normalized.at) {
        throw new GuardError("finish_conflict", "launch is already finished at another time");
      }
      const evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
      return { recorded: false, duplicate: true, finish: normalized, evaluation };
    }
    appendJsonLine(paths.ledger, normalized);
    journal.finishes.set(normalized.launchId, normalized);
    const evaluation = evaluateUnlocked({ paths, config, journal, nowMs });
    return { recorded: true, duplicate: false, finish: normalized, evaluation };
  });
}

export function getStatus({ stateDir, observationId, now, lockTimeoutMs }) {
  const nowMs = parseNowOrThrow(now);
  const lockOptions = lockTimeoutMs === undefined ? undefined : { timeoutMs: lockTimeoutMs };
  return withObservationLock(
    stateDir,
    observationId,
    (paths) => {
      const config = loadConfigAt(paths, observationId);
      const journal = loadJournal(paths, config);
      return evaluateUnlocked({ paths, config, journal, nowMs });
    },
    lockOptions,
  );
}

export function writeHeartbeat({ stateDir, observationId, at }) {
  let atMs;
  if (at === undefined) {
    atMs = Date.now();
  } else if (typeof at === "number") {
    if (!Number.isFinite(at)) throw new GuardError("invalid_at", "at must be a finite time");
    atMs = Math.trunc(at);
  } else {
    atMs = parseIsoTime(at, "at", { allowEpochMs: true }).ms;
  }
  return withObservationLock(stateDir, observationId, (paths) => {
    const config = loadConfigAt(paths, observationId);
    if (
      loadGuardStateAt(paths, config) !== null ||
      readStopReportAt(paths, config) !== null ||
      readEmergencyStopAt(paths, config) !== null
    ) {
      throw new GuardError("guard_stopped", "heartbeat rejected after stop latch", EXIT.BLOCKED);
    }
    const previous = readHeartbeatInfo(paths, config, atMs);
    if (previous.missing) {
      latchStopUnlocked(paths, config, ["monitoring_interrupted"], atMs);
      throw new GuardError("heartbeat_interrupted", "heartbeat journal was removed", EXIT.BLOCKED);
    }
    if (previous.corrupt) {
      latchStopUnlocked(paths, config, ["monitoring_interrupted"], atMs);
      throw new GuardError("heartbeat_interrupted", "heartbeat state is corrupt", EXIT.BLOCKED);
    }
    if (previous.atMs !== null) {
      if (atMs < previous.atMs) {
        latchStopUnlocked(paths, config, ["monitoring_interrupted"], atMs);
        throw new GuardError("heartbeat_non_monotonic", "heartbeat time went backwards", EXIT.BLOCKED);
      }
      if (atMs - previous.atMs > config.heartbeatTimeoutMs) {
        latchStopUnlocked(paths, config, ["monitoring_interrupted"], atMs);
        throw new GuardError(
          "heartbeat_interrupted",
          "heartbeat gap exceeds timeout; revival is forbidden",
          EXIT.BLOCKED,
        );
      }
    }
    const iso = new Date(atMs).toISOString();
    atomicWriteJson(paths.heartbeat, {
      schema: "observation-guard/heartbeat/v1",
      observationId,
      at: iso,
    });
    return { ok: true, observationId, at: iso };
  });
}

export function carryoverUsage({ stateDir, fromObservationId, toObservationId, now }) {
  const nowMs = parseNowOrThrow(now);
  const fromId = assertId(fromObservationId, "from_observation_id");
  const toId = assertId(toObservationId, "to_observation_id");
  if (fromId === toId) throw new GuardError("invalid_carryover", "source and destination observations must differ");

  const sourceEvents = withObservationLock(stateDir, fromId, (paths) => {
    const config = loadConfigAt(paths, fromId);
    const journal = loadJournal(paths, config);
    if (activeLaunchRecords(journal).length > 0) {
      throw new GuardError(
        "source_unreconciled",
        "source observation has active launches; reconcile before carryover",
        EXIT.BLOCKED,
      );
    }
    const sourceAccounting = buildLaunchAccounting(journal, config, parseNowOrThrow(now));
    if (sourceAccounting.unreconciledLaunches.some((item) => item.unreportedSeconds > EPS || item.active)) {
      throw new GuardError(
        "source_unreconciled",
        "source observation has unreported launch seconds; reconcile before carryover",
        EXIT.BLOCKED,
      );
    }
    return journal.events;
  });

  return withObservationLock(stateDir, toId, (paths) => {
    const config = loadConfigAt(paths, toId);
    if (
      loadGuardStateAt(paths, config) !== null ||
      readStopReportAt(paths, config) !== null ||
      readEmergencyStopAt(paths, config) !== null
    ) {
      throw new GuardError("guard_stopped", "carryover rejected after stop latch", EXIT.BLOCKED);
    }
    const journal = loadJournal(paths, config);
    // A carried ID already identifies the original observation/event pair.
    // Reject a return to its origin before appending any of the batch.
    if (sourceEvents.some((event) => event.carryoverFrom === toId)) {
      throw new GuardError("carryover_cycle", "cannot carry usage back to its origin", EXIT.BLOCKED);
    }
    let copied = 0;
    let duplicates = 0;
    for (const source of sourceEvents) {
      const eventId = source.carryoverFrom === null
        ? "carry-" + createHash("sha256").update(`${fromId}\0${source.eventId}`).digest("hex").slice(0, 40)
        : source.eventId;
      const normalized = normalizeUsageEvent(
        {
          eventId,
          observationId: toId,
          kind: source.kind,
          at: source.at,
          instanceType: source.instanceType,
          durationSeconds: source.durationSeconds,
          billingPeriod: source.billingPeriod,
          launchId: null,
          isolation: config.isolationLabel,
          counters: source.counters,
          additionalCostsUsd: source.additionalCostsUsd,
        },
        config,
        { carryoverFrom: source.carryoverFrom ?? fromId },
      );
      const canonical = JSON.stringify(normalized);
      const existing = journal.usageById.get(eventId);
      if (existing !== undefined) {
        if (existing !== canonical) throw new GuardError("carryover_conflict");
        duplicates += 1;
        continue;
      }
      appendJsonLine(paths.ledger, normalized);
      journal.events.push(normalized);
      journal.usageById.set(eventId, canonical);
      copied += 1;
    }
    const sourceTotals = aggregateUsage(sourceEvents);
    return {
      ok: true,
      fromObservationId: fromId,
      toObservationId: toId,
      copied,
      duplicates,
      sourceTotals: {
        events: sourceTotals.events,
        seconds: round(sourceTotals.seconds),
        containerCostUsd: round(sourceTotals.containerCostUsd),
        additionalCostUsd: round(sourceTotals.additionalCostUsd),
        costUsd: round(sourceTotals.costUsd),
        counters: Object.fromEntries(
          Object.keys(sourceTotals.counters)
            .sort()
            .map((key) => [key, round(sourceTotals.counters[key])]),
        ),
      },
      evaluatedAt: new Date(nowMs).toISOString(),
    };
  });
}

export function getObservationConfig({ stateDir, observationId }) {
  const paths = observationPaths(stateDir, observationId);
  assertObservationDirectory(paths);
  return loadConfigAt(paths, observationId);
}
