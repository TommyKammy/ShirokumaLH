import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  getStatus,
  initObservation,
  recordUsage,
  writeHeartbeat,
} from "../lib/ledger.mjs";

export const T0 = Date.parse("2026-12-31T12:00:00.000Z");
export const T0_ISO = "2026-12-31T12:00:00.000Z";

export function makeState(t) {
  const dir = mkdtempSync(join(tmpdir(), "observation-guard-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

export function baseConfig(overrides = {}) {
  const id = overrides.observationId ?? "obs-test";
  return {
    schema: "observation-guard/config/v1",
    observationId: id,
    window: {
      start: "2026-12-31T11:00:00.000Z",
      deadline: "2026-12-31T12:10:00.000Z",
    },
    maxTotalSeconds: 3600,
    maxConcurrent: 1,
    heartbeatTimeoutMs: 60 * 60 * 1000,
    isolationLabel: "synthetic-isolated",
    dailyRunSeconds: 900,
    maxRunSeconds: 900,
    stopMarginSeconds: 300,
    loadMode: "normal",
    measurementFreshnessMs: 300000,
    requiredMetrics: [],
    quotas: [
      {
        name: "seconds-quota",
        metric: "seconds",
        remaining: 11000,
        otherUse: 1000,
        teardownReserve: 0,
        requested: 1000,
      },
    ],
    ...overrides,
  };
}

export function setupObservation(t, { config = {}, heartbeatAt = T0, now = T0 } = {}) {
  const state = makeState(t);
  const rawConfig = baseConfig(config);
  initObservation({ stateDir: state, config: rawConfig });
  if (heartbeatAt !== null) {
    writeHeartbeat({ stateDir: state, observationId: rawConfig.observationId, at: heartbeatAt });
  }
  const observationId = rawConfig.observationId;
  const status = (at = now) => getStatus({ stateDir: state, observationId, now: at });
  const heartbeat = (at = now) => writeHeartbeat({ stateDir: state, observationId, at });
  const record = (event, at = now) =>
    recordUsage({ stateDir: state, observationId, event, now: at });
  return { state, observationId, config: rawConfig, status, heartbeat, record };
}

let counter = 0;
export function usageEvent(overrides = {}) {
  counter += 1;
  return {
    eventId: overrides.eventId ?? `evt-${counter}`,
    observationId: overrides.observationId ?? "obs-test",
    kind: overrides.kind ?? "original",
    at: overrides.at ?? "2026-12-31T11:58:00.000Z",
    instanceType: overrides.instanceType ?? "lite",
    durationSeconds: overrides.durationSeconds ?? 1,
    isolation: overrides.isolation ?? "synthetic-isolated",
    ...(overrides.billingPeriod !== undefined ? { billingPeriod: overrides.billingPeriod } : {}),
    ...(overrides.launchId !== undefined ? { launchId: overrides.launchId } : {}),
    ...(overrides.counters !== undefined ? { counters: overrides.counters } : {}),
    ...(overrides.additionalCostsUsd !== undefined
      ? { additionalCostsUsd: overrides.additionalCostsUsd }
      : {}),
  };
}

export function measurementEvent(overrides = {}) {
  return usageEvent({
    durationSeconds: 0,
    counters: { probe: 0 },
    at: "2026-12-31T11:58:00.000Z",
    ...overrides,
  });
}

// Records a zero-second measurement event so status() can be evaluated without missing-metric stops.
export function prime(ctx, overrides = {}) {
  return ctx.record(measurementEvent({ observationId: ctx.observationId, ...overrides }));
}

export function launchPayload(overrides = {}) {
  return {
    observationId: overrides.observationId ?? "obs-test",
    launchId: overrides.launchId ?? "launch-1",
    kind: overrides.kind ?? "original",
    at: overrides.at ?? T0_ISO,
    isolation: overrides.isolation ?? "synthetic-isolated",
    ...(overrides.plannedSeconds === null
      ? {}
      : { plannedSeconds: overrides.plannedSeconds ?? 60 }),
  };
}

export function finishPayload(overrides = {}) {
  return {
    observationId: overrides.observationId ?? "obs-test",
    launchId: overrides.launchId ?? "launch-1",
    at: overrides.at ?? "2026-12-31T12:00:00.000Z",
  };
}
