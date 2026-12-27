import assert from "node:assert/strict";
import { lstatSync, statSync, unlinkSync, writeFileSync } from "node:fs";
import { test } from "node:test";
import { GuardError, atomicWriteJson, parseIsoTime } from "../lib/fsutil.mjs";
import {
  carryoverUsage,
  getObservationConfig,
  getStatus,
  initObservation,
  observationPaths,
  recordFinish,
  recordLaunch,
  recordUsage,
  writeHeartbeat,
} from "../lib/ledger.mjs";
import {
  makeState,
  baseConfig,
  setupObservation,
  usageEvent,
  measurementEvent,
  prime,
  launchPayload,
  finishPayload,
  T0,
  T0_ISO,
} from "./helpers.mjs";

function expectGuardError(fn, code, exitCode) {
  assert.throws(fn, (error) => {
    assert.ok(error instanceof GuardError);
    assert.equal(error.code, code);
    if (exitCode !== undefined) assert.equal(error.exitCode, exitCode);
    return true;
  });
}

test("config validation, quota allocation <=10%, DO cap, run limits, and initialization", (t) => {
  const state = makeState(t);
  const config = baseConfig();
  const initialized = initObservation({ stateDir: state, config });
  assert.equal(initialized.observationId, "obs-test");
  assert.equal(initialized.maxTotalSeconds, 3600);
  assert.equal(initialized.dailyRunSeconds, 900);
  assert.equal(initialized.maxRunSeconds, 900);
  assert.equal(initialized.stopMarginSeconds, 300);
  assert.equal(initialized.measurementFreshnessMs, 300000);
  const paths = observationPaths(state, "obs-test");
  assert.equal(statSync(paths.config).mode & 0o777, 0o600);
  assert.equal(statSync(paths.ledger).mode & 0o777, 0o600);
  assert.equal(statSync(paths.observationDir).mode & 0o777, 0o700);
  assert.equal(lstatSync(paths.ledger).isFile(), true);
  expectGuardError(() => initObservation({ stateDir: state, config }), "observation_exists");

  const status = getStatus({ stateDir: state, observationId: "obs-test", now: T0 - 1000 });
  assert.equal(status.status, "stop");
  assert.ok(status.reasons.stop.includes("monitoring_interrupted"));
  assert.ok(status.reasons.stop.includes("measurement_missing"));

  const freshState = makeState(t);
  initObservation({
    stateDir: freshState,
    config: baseConfig({ observationId: "obs-ok", projection: undefined }),
  });
  writeHeartbeat({ stateDir: freshState, observationId: "obs-ok", at: T0 });
  recordUsage({
    stateDir: freshState,
    observationId: "obs-ok",
    event: measurementEvent({ observationId: "obs-ok", at: T0_ISO }),
    now: T0,
  });
  const ok = getStatus({ stateDir: freshState, observationId: "obs-ok", now: T0 });
  assert.equal(ok.status, "ok");
  assert.equal(ok.allowed, true);
  assert.deepEqual(ok.quotas[0], {
    name: "seconds-quota",
    metric: "seconds",
    remaining: 11000,
    otherUse: 1000,
    teardownReserve: 0,
    available: 10000,
    maxAllocation: 1000,
    allocation: 1000,
    measured: true,
    fresh: true,
    latestMeasurementAt: T0_ISO,
    measurementAgeMs: 0,
    used: 0,
    ratio: 0,
  });

  const highLoadState = makeState(t);
  initObservation({
    stateDir: highLoadState,
    config: baseConfig({
      observationId: "obs-high",
      loadMode: "highLoad",
      measurementFreshnessMs: 60000,
    }),
  });
  const highConfig = getObservationConfig({ stateDir: highLoadState, observationId: "obs-high" });
  assert.equal(highConfig.loadMode, "highLoad");
  assert.equal(highConfig.measurementFreshnessMs, 60000);

  const doCapState = makeState(t);
  initObservation({
    stateDir: doCapState,
    config: baseConfig({
      observationId: "obs-do-cap",
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 1_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 40000,
        },
      ],
    }),
  });

  const quota = (requested, remaining = 11000, otherUse = 1000, teardownReserve = 0) => [
    {
      name: "q",
      metric: "seconds",
      remaining,
      otherUse,
      teardownReserve,
      requested,
    },
  ];
  const badCases = [
    ["over 10 percent", baseConfig({ observationId: "b1", quotas: quota(1000.01) }), "quota_allocation_exceeds_10_percent"],
    ["deductions exhaust", baseConfig({ observationId: "b2", quotas: quota(1, 5000, 4000, 1000) }), "quota_unavailable_after_deductions"],
    ["concurrency must be 1", baseConfig({ observationId: "b3", maxConcurrent: 2 }), "invalid_max_concurrent"],
    [
      "unknown metric",
      baseConfig({
        observationId: "b4",
        quotas: [{ name: "q", metric: "unknownMetric", remaining: 1000, otherUse: 0, teardownReserve: 0, requested: 100 }],
      }),
      "invalid_quota_metric",
    ],
    ["unknown config field", { ...baseConfig({ observationId: "b5" }), extra: true }, "invalid_config_keys"],
    ["max total over 3600", baseConfig({ observationId: "b6", maxTotalSeconds: 3601 }), "max_total_seconds_exceeds_3600"],
    ["daily over 900", baseConfig({ observationId: "b7", dailyRunSeconds: 901 }), "invalid_daily_run_seconds"],
    ["run over 900", baseConfig({ observationId: "b8", maxRunSeconds: 901 }), "invalid_max_run_seconds"],
    ["margin under 300", baseConfig({ observationId: "b9", stopMarginSeconds: 299 }), "invalid_stop_margin_seconds"],
    ["margin over 300", baseConfig({ observationId: "b9b", stopMarginSeconds: 301 }), "invalid_stop_margin_seconds"],
    [
      "normal freshness over 5 min",
      baseConfig({ observationId: "b10", measurementFreshnessMs: 300001 }),
      "measurement_freshness_exceeds_limit",
    ],
    [
      "high load freshness over 1 min",
      baseConfig({ observationId: "b11", loadMode: "highLoad", measurementFreshnessMs: 60001 }),
      "measurement_freshness_exceeds_limit",
    ],
    [
      "DO allocation over 40000",
      baseConfig({
        observationId: "b12",
        quotas: [
          {
            name: "do",
            metric: "counter:doRequests",
            remaining: 1_100_000_000,
            otherUse: 0,
            teardownReserve: 0,
            requested: 40001,
          },
        ],
      }),
      "do_quota_exceeds_40000",
    ],
    [
      "projection minElapsed over 5 min",
      baseConfig({ observationId: "b15", projection: { minElapsedMs: 300001 } }),
      "invalid_projection",
    ],
    [
      "high load projection over 1 min",
      baseConfig({
        observationId: "b16",
        loadMode: "highLoad",
        measurementFreshnessMs: 60000,
        projection: { minElapsedMs: 60001 },
      }),
      "invalid_projection",
    ],
    [
      "window order",
      baseConfig({
        observationId: "b13",
        window: { start: "2027-01-02T00:00:00.000Z", deadline: "2027-01-01T00:00:00.000Z" },
      }),
      "invalid_window",
    ],
    [
      "nonexistent calendar date",
      baseConfig({
        observationId: "b14",
        window: { start: "2026-02-30T00:00:00.000Z", deadline: "2027-01-01T00:00:00.000Z" },
      }),
      "invalid_window_start",
    ],
  ];
  for (const [, cfg, code] of badCases) {
    const badState = makeState(t);
    expectGuardError(() => initObservation({ stateDir: badState, config: cfg }), code);
  }
});

test("strict ISO time parser rejects nonexistent calendar dates and invalid clock values", (t) => {
  assert.equal(parseIsoTime("2024-02-29T00:00:00Z").iso, "2024-02-29T00:00:00.000Z");
  assert.equal(
    parseIsoTime("2026-12-31T23:00:00+09:00").iso,
    "2026-12-31T14:00:00.000Z",
  );
  const invalid = [
    "2025-02-29T00:00:00Z",
    "2026-02-30T00:00:00Z",
    "2026-04-31T00:00:00Z",
    "2026-13-01T00:00:00Z",
    "2026-01-01T24:00:00Z",
    "2026-01-01T12:60:00Z",
    "2026-01-01T12:00:60Z",
    "2026-01-01T12:00:00+25:00",
    "2026-01-01T12:00:00+09:60",
    "2026-01-01T12:00:00",
  ];
  for (const value of invalid) {
    assert.throws(() => parseIsoTime(value, "test_time"), (error) => error instanceof GuardError, value);
  }
  const { state, observationId, record } = setupObservation(t);
  expectGuardError(
    () => record(usageEvent({ eventId: "bad-date", at: "2026-02-30T12:00:00.000Z" })),
    "invalid_event_at",
  );
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: "2026-02-30T12:00:00.000Z" }),
    "invalid_at",
  );
});

test("incremental events persist per observation and kind; duplicates are idempotent across reloads", (t) => {
  const { state, observationId, status, record } = setupObservation(t, {
    config: { maxTotalSeconds: 3600 },
  });
  const e1 = usageEvent({ eventId: "e-original", kind: "original", instanceType: "lite", durationSeconds: 100 });
  const e2 = usageEvent({ eventId: "e-restore", kind: "restore", instanceType: "standard-1", durationSeconds: 50 });
  const e3 = usageEvent({ eventId: "e-management", kind: "management", instanceType: "basic", durationSeconds: 25 });
  assert.equal(record(e1).recorded, true);
  assert.equal(record(e3).recorded, true);
  assert.equal(record(e2).recorded, true);
  const duplicate = record(e1, T0 + 1000);
  assert.equal(duplicate.recorded, false);
  assert.equal(duplicate.duplicate, true);
  assert.equal(duplicate.evaluation.totals.events, 3);
  assert.equal(duplicate.evaluation.totals.seconds, 175);
  assert.equal(duplicate.evaluation.seconds.byKind.original, 100);
  assert.equal(duplicate.evaluation.seconds.byKind.restore, 50);
  assert.equal(duplicate.evaluation.seconds.byKind.management, 25);
  assert.ok(Math.abs(duplicate.evaluation.totals.costUsd - 0.001424) < 1e-9);

  initObservation({ stateDir: state, config: baseConfig({ observationId: "obs-other" }) });
  writeHeartbeat({ stateDir: state, observationId: "obs-other", at: T0 });
  const otherEvent = usageEvent({
    eventId: "e-original",
    observationId: "obs-other",
    kind: "restore",
    durationSeconds: 40,
  });
  recordUsage({ stateDir: state, observationId: "obs-other", event: otherEvent, now: T0 });
  assert.equal(status().totals.seconds, 175);
  const otherStatus = getStatus({ stateDir: state, observationId: "obs-other", now: T0 });
  assert.equal(otherStatus.totals.seconds, 40);
  assert.equal(otherStatus.seconds.byKind.restore, 40);

  expectGuardError(
    () => record(usageEvent({ eventId: "wrong-observation", observationId: "obs-other" })),
    "observation_id_mismatch",
  );
  assert.equal(status().totals.seconds, 175);
});

test("conflicting duplicate event ID fails closed without double counting", (t) => {
  const { status, record } = setupObservation(t);
  const event = usageEvent({ eventId: "same-id", durationSeconds: 10 });
  record(event);
  assert.equal(status().totals.seconds, 10);
  const conflicting = { ...event, durationSeconds: 11 };
  expectGuardError(() => record(conflicting), "event_conflict");
  assert.equal(status().totals.seconds, 10);
  const after = status(T0 + 1000);
  assert.equal(after.status, "stop");
  assert.ok(after.reasons.stop.includes("event_conflict"));
  assert.equal(after.stopLatched, true);
});

test("missing journals are an error, never an empty journal", (t) => {
  const { state, observationId } = setupObservation(t);
  const paths = observationPaths(state, observationId);
  unlinkSync(paths.ledger);
  expectGuardError(
    () => getStatus({ stateDir: state, observationId, now: T0 }),
    "journal_missing",
  );
  expectGuardError(
    () =>
      recordUsage({
        stateDir: state,
        observationId,
        event: usageEvent({ eventId: "after-missing" }),
        now: T0,
      }),
    "journal_missing",
  );

  const violationObs = setupObservation(t, { config: { observationId: "obs-missing-violations" } });
  unlinkSync(observationPaths(violationObs.state, "obs-missing-violations").violations);
  expectGuardError(
    () => violationObs.status(T0),
    "journal_missing",
  );
});

test("UTC month, billing period, and UTC day boundaries keep accumulating without reset", (t) => {
  const nowIso = "2027-01-01T00:04:30.000Z";
  const now = Date.parse(nowIso);
  const { status, record } = setupObservation(t, {
    config: {
      window: { start: "2026-12-31T22:00:00.000Z", deadline: "2027-01-01T02:00:00.000Z" },
      heartbeatTimeoutMs: 4 * 60 * 60 * 1000,
    },
    heartbeatAt: nowIso,
    now,
  });
  record(
    usageEvent({
      eventId: "dec-event",
      at: "2026-12-31T23:59:59.000Z",
      billingPeriod: "2026-12",
      durationSeconds: 20,
    }),
    now,
  );
  record(
    usageEvent({
      eventId: "jan-event",
      at: "2027-01-01T00:00:01.000Z",
      billingPeriod: "2027-01",
      kind: "restore",
      durationSeconds: 10,
    }),
    now,
  );
  const first = status(now);
  assert.equal(first.totals.events, 2);
  assert.equal(first.totals.seconds, 30);
  assert.deepEqual(Object.keys(first.totals.byUtcMonth), ["2026-12", "2027-01"]);
  assert.deepEqual(Object.keys(first.totals.byBillingPeriod), ["2026-12", "2027-01"]);
  assert.equal(first.totals.byUtcMonth["2026-12"].seconds, 20);
  assert.equal(first.totals.byUtcMonth["2027-01"].seconds, 10);
  assert.equal(first.totals.byBillingPeriod["2027-01"].seconds, 10);
  assert.equal(first.totals.byUtcDay["2026-12-31"].seconds, 20);
  assert.equal(first.totals.byUtcDay["2027-01-01"].seconds, 10);

  record(
    usageEvent({
      eventId: "jan-management",
      at: "2027-01-01T00:01:00.000Z",
      billingPeriod: "2027-01",
      kind: "management",
      durationSeconds: 15,
    }),
    now,
  );
  const second = status(now);
  assert.equal(second.totals.events, 3);
  assert.equal(second.totals.seconds, 45);
  assert.equal(second.totals.byUtcMonth["2026-12"].seconds, 20);
  assert.equal(second.totals.byUtcMonth["2027-01"].seconds, 25);
  assert.equal(second.totals.byUtcDay["2027-01-01"].seconds, 25);
  assert.equal(second.seconds.byKind.management, 15);
});

test("usage ratio thresholds 50/70/80 hold and 90 stop", (t) => {
  const { observationId, state, status, record } = setupObservation(t, {
    config: {
      maxTotalSeconds: 3600,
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
    },
  });
  let current = record(usageEvent({ eventId: "s500", durationSeconds: 500 }));
  assert.equal(current.evaluation.status, "notice");
  assert.equal(current.evaluation.allowed, true);
  assert.ok(current.evaluation.reasons.notice.includes("quota_notice:seconds-quota"));
  assert.equal(current.evaluation.stopLatched, false);

  current = record(usageEvent({ eventId: "s200", durationSeconds: 200 }));
  assert.equal(current.evaluation.status, "warn");
  assert.equal(current.evaluation.allowed, true);
  assert.ok(current.evaluation.reasons.warn.includes("quota_warn:seconds-quota"));

  current = record(usageEvent({ eventId: "s100", durationSeconds: 100 }));
  assert.equal(current.evaluation.status, "hold");
  assert.equal(current.evaluation.allowed, false);
  assert.ok(current.evaluation.reasons.hold.includes("quota_hold:seconds-quota"));
  assert.equal(current.evaluation.stopLatched, false);
  const heldLaunch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ launchId: "held-launch", observationId }),
    now: T0,
  });
  assert.equal(heldLaunch.allowed, false);
  assert.equal(heldLaunch.reason, "guard_not_allowed");
  assert.equal(heldLaunch.recorded, false);

  current = record(usageEvent({ eventId: "s100b", durationSeconds: 100 }));
  assert.equal(current.evaluation.status, "stop");
  assert.equal(current.evaluation.allowed, false);
  assert.equal(current.evaluation.stopLatched, true);
  assert.ok(current.evaluation.reasons.stop.includes("quota_stop:seconds-quota"));
  const blockedLaunch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ launchId: "blocked-launch", observationId }),
    now: T0,
  });
  assert.equal(blockedLaunch.allowed, false);
  assert.equal(blockedLaunch.reason, "guard_not_allowed");

  const later = status(T0 + 1);
  assert.equal(later.status, "stop");
  assert.equal(later.allowed, false);
  assert.equal(later.totals.seconds, 900);
});

test("seconds limit and daily limit fail closed; configured limits reject relaxation", (t) => {
  const { record } = setupObservation(t, {
    config: {
      maxTotalSeconds: 100,
      quotas: [
        {
          name: "huge",
          metric: "seconds",
          remaining: 1_100_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100_000_000,
        },
      ],
    },
  });
  const result = record(usageEvent({ eventId: "limit", durationSeconds: 100 }));
  assert.equal(result.evaluation.status, "stop");
  assert.ok(result.evaluation.reasons.stop.includes("seconds_limit"));
  assert.equal(result.evaluation.seconds.ratio, 1);

  const dailyObs = setupObservation(t, {
    config: { observationId: "obs-daily", dailyRunSeconds: 900 },
  });
  const first = dailyObs.record(
    usageEvent({ eventId: "day1", observationId: "obs-daily", durationSeconds: 500 }),
  );
  assert.equal(first.evaluation.allowed, true);
  assert.notEqual(first.evaluation.status, "stop");
  const second = dailyObs.record(
    usageEvent({ eventId: "day2", observationId: "obs-daily", durationSeconds: 401 }),
  );
  assert.equal(second.evaluation.status, "stop");
  assert.ok(second.evaluation.reasons.stop.includes("daily_seconds_limit:2026-12-31"));
  assert.equal(second.evaluation.daily.byUtcDay["2026-12-31"], 901);
});

test("active launch unreported elapsed affects seconds, cost, quota, and daily totals without double counting", (t) => {
  const { state, observationId, status, record } = setupObservation(t, {
    config: {
      observationId: "obs-active",
      quotas: [
        {
          name: "seconds-quota",
          metric: "seconds",
          remaining: 6000,
          otherUse: 1000,
          teardownReserve: 0,
          requested: 500,
        },
      ],
    },
  });
  record(measurementEvent({ observationId, at: T0_ISO }), T0);
  const launch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ observationId, launchId: "active-1" }),
    now: T0,
  });
  assert.equal(launch.allowed, true);
  assert.equal(launch.evaluation.status, "ok");

  const evalAt = T0 + 420_000;
  const measure = record(
    measurementEvent({
      observationId,
      at: new Date(evalAt - 10_000).toISOString(),
    }),
    evalAt,
  );
  assert.equal(measure.evaluation.status, "hold");
  assert.equal(measure.evaluation.seconds.used, 420);
  assert.equal(measure.evaluation.seconds.reported, 0);
  assert.equal(measure.evaluation.seconds.activeUnreported, 420);
  assert.equal(measure.evaluation.quotas[0].used, 420);
  assert.equal(measure.evaluation.activeLaunches[0].unreportedSeconds, 420);
  assert.ok(measure.evaluation.cost.activeUnreported > 0);
  assert.ok(measure.evaluation.reasons.hold.includes("quota_hold:seconds-quota"));
  assert.equal(measure.evaluation.daily.byUtcDay["2026-12-31"], 420);

  const reported = record(
    usageEvent({
      eventId: "active-report",
      observationId,
      launchId: "active-1",
      durationSeconds: 420,
      at: new Date(evalAt).toISOString(),
    }),
    evalAt,
  );
  assert.equal(reported.evaluation.seconds.reported, 420);
  assert.equal(reported.evaluation.seconds.used, 420);
  assert.equal(reported.evaluation.seconds.activeUnreported, 0);
  assert.equal(reported.evaluation.activeLaunches[0].unreportedSeconds, 0);
  assert.equal(reported.evaluation.daily.byUtcDay["2026-12-31"], 420);

  const later = status(T0 + 520_000);
  assert.equal(later.status, "stop");
  assert.ok(later.reasons.stop.includes("quota_stop:seconds-quota"));
  assert.equal(later.seconds.used, 520);
  assert.equal(later.seconds.reported, 420);
  assert.equal(later.seconds.activeUnreported, 100);
  assert.equal(later.daily.byUtcDay["2026-12-31"], 520);
});

test("single run limit and stop margin are enforced", (t) => {
  const { state, observationId, record } = setupObservation(t, {
    config: {
      observationId: "obs-run",
      window: {
        start: "2026-12-31T11:00:00.000Z",
        deadline: "2026-12-31T12:30:00.000Z",
      },
      maxRunSeconds: 900,
      stopMarginSeconds: 300,
    },
  });
  record(measurementEvent({ observationId, at: T0_ISO }), T0);
  const launch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ observationId, launchId: "run-1", plannedSeconds: 60 }),
    now: T0,
  });
  assert.equal(launch.allowed, true);
  const later = T0 + 901_000;
  const result = record(
    measurementEvent({
      observationId,
      at: new Date(later).toISOString(),
    }),
    later,
  );
  assert.equal(result.evaluation.status, "stop");
  assert.ok(result.evaluation.reasons.stop.includes("run_seconds_limit"));
  assert.equal(result.evaluation.limits.maxLifetimeSeconds, 1200);
  assert.equal(result.evaluation.activeLaunches[0].elapsedSeconds, 901);
});

test("cost thresholds 0.5 / 1 / 1.5 / 2 reflect zero-second additional cost input", (t) => {
  const { status, record } = setupObservation(t, {
    config: {
      observationId: "obs-cost",
      maxTotalSeconds: 3600,
      quotas: [
        {
          name: "huge",
          metric: "seconds",
          remaining: 1_100_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100_000_000,
        },
      ],
    },
  });
  let result = record(
    usageEvent({
      eventId: "c1",
      observationId: "obs-cost",
      instanceType: "lite",
      durationSeconds: 0,
      additionalCostsUsd: { workers: 0.4, pipelines: 0.2 },
    }),
  );
  assert.equal(result.evaluation.status, "notice");
  assert.ok(result.evaluation.reasons.notice.includes("cost_notice"));
  assert.ok(Math.abs(result.evaluation.cost.used - 0.6) < 1e-9);
  assert.equal(result.evaluation.totals.seconds, 0);
  assert.ok(Math.abs(result.evaluation.totals.additionalCostsByCategory.pipelines - 0.2) < 1e-9);

  result = record(
    usageEvent({
      eventId: "c2",
      observationId: "obs-cost",
      durationSeconds: 0,
      additionalCostsUsd: { durableObjects: 0.5 },
    }),
  );
  assert.equal(result.evaluation.status, "warn");
  assert.ok(result.evaluation.reasons.warn.includes("cost_reestimate"));
  assert.ok(Math.abs(result.evaluation.cost.used - 1.1) < 1e-9);

  result = record(
    usageEvent({
      eventId: "c3",
      observationId: "obs-cost",
      durationSeconds: 0,
      additionalCostsUsd: { r2: 0.5 },
    }),
  );
  assert.equal(result.evaluation.status, "hold");
  assert.equal(result.evaluation.allowed, false);
  assert.ok(result.evaluation.reasons.hold.includes("cost_hold"));

  result = record(
    usageEvent({
      eventId: "c4",
      observationId: "obs-cost",
      durationSeconds: 0,
      additionalCostsUsd: { workers: 0.5 },
    }),
  );
  assert.equal(result.evaluation.status, "stop");
  assert.equal(result.evaluation.allowed, false);
  assert.ok(result.evaluation.reasons.stop.includes("cost_stop"));
  assert.ok(Math.abs(result.evaluation.cost.used - 2.1) < 1e-9);
  assert.equal(result.evaluation.totals.seconds, 0);
  assert.ok(Math.abs(result.evaluation.totals.containerCostUsd) < 1e-12);
  assert.ok(Math.abs(result.evaluation.totals.additionalCostUsd - 2.1) < 1e-9);
  assert.equal(status().status, "stop");
});

test("lite 3600 seconds matches reference cost and coefficients across UTC days", (t) => {
  const { status, record } = setupObservation(t, {
    config: {
      observationId: "obs-reference",
      window: {
        start: "2026-12-27T00:00:00.000Z",
        deadline: "2027-01-02T00:00:00.000Z",
      },
      maxTotalSeconds: 3600,
      quotas: [
        {
          name: "huge",
          metric: "seconds",
          remaining: 1_100_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100_000_000,
        },
      ],
    },
  });
  for (const [index, day] of ["2026-12-28", "2026-12-29", "2026-12-30", "2026-12-31"].entries()) {
    record(
      usageEvent({
        eventId: `lite-${index}`,
        observationId: "obs-reference",
        instanceType: "lite",
        durationSeconds: 900,
        at: `${day}T11:58:00.000Z`,
      }),
    );
  }
  const statusNow = status();
  assert.equal(statusNow.totals.seconds, 3600);
  assert.ok(Math.abs(statusNow.totals.costUsd - 0.007254) < 1e-12);
  assert.ok(Math.abs(statusNow.totals.vcpuSeconds - 225) < 1e-9);
  assert.ok(Math.abs(statusNow.totals.memoryGiBSeconds - 900) < 1e-9);
  assert.ok(Math.abs(statusNow.totals.diskGBSeconds - 7200) < 1e-9);
  assert.ok(statusNow.reasons.stop.includes("seconds_limit"));
  assert.equal(statusNow.daily.byUtcDay["2026-12-28"], 900);
});

test("projected cost, quota, and seconds overage fail closed", (t) => {
  const start = "2027-01-01T00:00:00.000Z";
  const deadline = "2027-01-01T10:00:00.000Z";
  const mid = "2027-01-01T05:00:00.000Z";
  const midMs = Date.parse(mid);

  const costWindow = {
    start,
    deadline: "2027-01-02T16:00:00.000Z",
  };
  const costMid = "2027-01-01T20:00:00.000Z";
  const costObs = setupObservation(t, {
    config: {
      observationId: "obs-proj-cost",
      window: costWindow,
      projection: { minElapsedMs: 0 },
      maxTotalSeconds: 3600,
      quotas: [
        {
          name: "huge",
          metric: "seconds",
          remaining: 1_100_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100_000_000,
        },
      ],
    },
    heartbeatAt: costMid,
    now: Date.parse(costMid),
  });
  const costResult = costObs.record(
    usageEvent({
      eventId: "proj-cost",
      observationId: "obs-proj-cost",
      durationSeconds: 0,
      additionalCostsUsd: { workers: 1.1 },
      at: costMid,
    }),
    Date.parse(costMid),
  );
  assert.equal(costResult.evaluation.status, "stop");
  assert.ok(costResult.evaluation.reasons.stop.includes("projected_cost_overage"));
  assert.equal(costResult.evaluation.reasons.stop.includes("cost_stop"), false);
  assert.ok(costResult.evaluation.reasons.warn.includes("cost_reestimate"));
  assert.ok(costResult.evaluation.projection.projectedCostUsd >= 2);

  const quotaObs = setupObservation(t, {
    config: {
      observationId: "obs-proj-quota",
      window: { start, deadline },
      projection: { minElapsedMs: 0 },
      maxTotalSeconds: 3600,
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 11000,
          otherUse: 1000,
          teardownReserve: 0,
          requested: 1000,
        },
      ],
    },
    heartbeatAt: mid,
    now: midMs,
  });
  const quotaResult = quotaObs.record(
    usageEvent({
      eventId: "counter-event",
      observationId: "obs-proj-quota",
      at: mid,
      durationSeconds: 0,
      counters: { doRequests: 600 },
    }),
    midMs,
  );
  assert.equal(quotaResult.evaluation.status, "stop");
  assert.ok(quotaResult.evaluation.reasons.stop.includes("projected_quota_overage:do-requests"));
  assert.ok(!quotaResult.evaluation.reasons.stop.includes("quota_stop:do-requests"));
  assert.ok(quotaResult.evaluation.reasons.notice.includes("quota_notice:do-requests"));

  const secondsObs = setupObservation(t, {
    config: {
      observationId: "obs-proj-seconds",
      window: { start, deadline },
      projection: { minElapsedMs: 0 },
      maxTotalSeconds: 1000,
      quotas: [
        {
          name: "huge",
          metric: "seconds",
          remaining: 1_100_000_000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100_000_000,
        },
      ],
    },
    heartbeatAt: mid,
    now: midMs,
  });
  let result = secondsObs.record(
    usageEvent({ eventId: "p1", observationId: "obs-proj-seconds", durationSeconds: 300, at: mid }),
    midMs,
  );
  assert.equal(result.evaluation.status, "ok");
  result = secondsObs.record(
    usageEvent({ eventId: "p2", observationId: "obs-proj-seconds", durationSeconds: 300, at: mid }),
    midMs,
  );
  assert.equal(result.evaluation.status, "stop");
  assert.ok(result.evaluation.reasons.stop.includes("projected_seconds_overage"));
  assert.equal(result.evaluation.reasons.stop.includes("seconds_limit"), false);
});

test("missing configured metrics and DO required counters are not treated as zero", (t) => {
  const missingObs = setupObservation(t, {
    config: {
      observationId: "obs-missing-counter",
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 41000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 4000,
        },
      ],
    },
  });
  const missing = missingObs.record(
    usageEvent({ eventId: "no-counter", observationId: "obs-missing-counter", durationSeconds: 1 }),
  );
  assert.equal(missing.evaluation.status, "stop");
  assert.ok(missing.evaluation.reasons.stop.includes("quota_metric_missing:do-requests"));
  assert.equal(missing.evaluation.quotas[0].measured, false);
  assert.equal(missing.evaluation.quotas[0].used, null);
  assert.equal(missing.evaluation.quotas[0].ratio, null);
  assert.ok(!missing.evaluation.reasons.notice.includes("quota_notice:do-requests"));

  const zeroObs = setupObservation(t, {
    config: {
      observationId: "obs-explicit-zero",
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 41000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 4000,
        },
      ],
    },
  });
  const explicitZero = zeroObs.record(
    usageEvent({
      eventId: "explicit-zero",
      observationId: "obs-explicit-zero",
      durationSeconds: 0,
      counters: { doRequests: 0 },
    }),
  );
  assert.equal(explicitZero.evaluation.status, "ok");
  assert.equal(explicitZero.evaluation.quotas[0].measured, true);
  assert.equal(explicitZero.evaluation.quotas[0].used, 0);

  const requiredObs = setupObservation(t, {
    config: {
      observationId: "obs-required",
      requiredMetrics: ["counter:doRequests"],
    },
  });
  const missingRequired = requiredObs.record(
    measurementEvent({ eventId: "probe-only", observationId: "obs-required" }),
  );
  assert.equal(missingRequired.evaluation.status, "stop");
  assert.ok(
    missingRequired.evaluation.reasons.stop.includes("required_metric_missing:counter:doRequests"),
  );
  assert.equal(missingRequired.evaluation.requiredMetrics[0].measured, false);
  assert.equal(missingRequired.evaluation.requiredMetrics[0].value, null);

  const requiredOkObs = setupObservation(t, {
    config: {
      observationId: "obs-required-ok",
      requiredMetrics: ["counter:doRequests"],
    },
  });
  const requiredOk = requiredOkObs.record(
    measurementEvent({
      eventId: "with-do-counter",
      observationId: "obs-required-ok",
      counters: { doRequests: 0 },
    }),
  );
  assert.equal(requiredOk.evaluation.status, "ok");
  assert.equal(requiredOk.evaluation.requiredMetrics[0].measured, true);
  assert.equal(requiredOk.evaluation.requiredMetrics[0].value, 0);
});

test("measurement freshness enforces 5 minutes normally and 1 minute under high load", (t) => {
  const setupFresh = (observationId, loadMode) => {
    const state = makeState(t);
    initObservation({
      stateDir: state,
      config: baseConfig({
        observationId,
        loadMode,
        ...(loadMode === "highLoad" ? { measurementFreshnessMs: 60000 } : {}),
        window: {
          start: new Date(T0 - 60 * 60 * 1000).toISOString(),
          deadline: new Date(T0 + 60 * 60 * 1000).toISOString(),
        },
      }),
    });
    writeHeartbeat({ stateDir: state, observationId, at: T0 });
    recordUsage({
      stateDir: state,
      observationId,
      event: measurementEvent({ observationId, at: T0_ISO }),
      now: T0,
    });
    return state;
  };

  const normal = setupFresh("obs-fresh-normal", "normal");
  assert.equal(getStatus({ stateDir: normal, observationId: "obs-fresh-normal", now: T0 + 300000 }).status, "ok");
  const normalStale = getStatus({
    stateDir: normal,
    observationId: "obs-fresh-normal",
    now: T0 + 300001,
  });
  assert.equal(normalStale.status, "stop");
  assert.ok(normalStale.reasons.stop.includes("measurement_stale"));

  const high = setupFresh("obs-fresh-high", "highLoad");
  assert.equal(getStatus({ stateDir: high, observationId: "obs-fresh-high", now: T0 + 60000 }).status, "ok");
  const highStale = getStatus({
    stateDir: high,
    observationId: "obs-fresh-high",
    now: T0 + 60001,
  });
  assert.equal(highStale.status, "stop");
  assert.ok(highStale.reasons.stop.includes("measurement_stale"));
});

test("heartbeat gap forbids revival after interruption", (t) => {
  const { state, observationId, status } = setupObservation(t, {
    config: { observationId: "obs-hb-gap", heartbeatTimeoutMs: 1000 },
    heartbeatAt: T0,
  });
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 1001 }),
    "heartbeat_interrupted",
    1,
  );
  const afterGap = status(T0 + 1001);
  assert.equal(afterGap.status, "stop");
  assert.ok(afterGap.reasons.stop.includes("monitoring_interrupted"));
  assert.equal(afterGap.heartbeat.at, T0_ISO);
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 1002 }),
    "guard_stopped",
    1,
  );

  const deleted = setupObservation(t, {
    config: { observationId: "obs-hb-deleted", heartbeatTimeoutMs: 1000 },
    heartbeatAt: T0,
  });
  unlinkSync(observationPaths(deleted.state, "obs-hb-deleted").heartbeat);
  expectGuardError(
    () => writeHeartbeat({ stateDir: deleted.state, observationId: "obs-hb-deleted", at: T0 + 500 }),
    "heartbeat_interrupted",
    1,
  );

  const healthy = setupObservation(t, {
    config: { observationId: "obs-hb-good", heartbeatTimeoutMs: 1000 },
    heartbeatAt: T0,
  });
  assert.equal(
    writeHeartbeat({ stateDir: healthy.state, observationId: "obs-hb-good", at: T0 + 500 }).ok,
    true,
  );
  assert.equal(
    writeHeartbeat({ stateDir: healthy.state, observationId: "obs-hb-good", at: T0 + 1001 }).ok,
    true,
  );
});

test("launches before window start are forbidden and latched", (t) => {
  const startMs = T0 + 60_000;
  const { state, observationId, status } = setupObservation(t, {
    config: {
      observationId: "obs-start",
      window: {
        start: new Date(startMs).toISOString(),
        deadline: new Date(startMs + 3_600_000).toISOString(),
      },
    },
    heartbeatAt: T0,
    now: T0,
  });
  recordUsage({
    stateDir: state,
    observationId,
    event: measurementEvent({ observationId, at: T0_ISO }),
    now: T0,
  });
  const before = status(T0);
  assert.equal(before.status, "hold");
  assert.equal(before.allowed, false);
  assert.ok(before.reasons.hold.includes("before_window_start"));

  const denied = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({
      observationId,
      launchId: "early",
      at: new Date(T0 + 10_000).toISOString(),
    }),
    now: T0,
  });
  assert.equal(denied.allowed, false);
  assert.equal(denied.recorded, false);
  assert.equal(denied.reason, "before_window_start");
  assert.ok(denied.evaluation.reasons.stop.includes("before_window_start"));
  assert.equal(denied.evaluation.activeLaunches.length, 0);
});

test("duplicate launches and concurrency violations fail closed; finish allows next launch", (t) => {
  const { state, observationId } = setupObservation(t, { config: { observationId: "obs-launch" } });
  prime({
    record: (event) => recordUsage({ stateDir: state, observationId, event, now: T0 }),
    observationId,
  });
  const launch1 = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ launchId: "L1", observationId }),
    now: T0,
  });
  assert.equal(launch1.allowed, true);
  assert.equal(launch1.evaluation.activeLaunches.length, 1);

  const finish1 = recordFinish({
    stateDir: state,
    observationId,
    finish: finishPayload({ launchId: "L1", observationId }),
    now: T0,
  });
  assert.equal(finish1.recorded, true);
  assert.equal(finish1.evaluation.activeLaunches.length, 0);

  const launch2 = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ launchId: "L2", observationId }),
    now: T0,
  });
  assert.equal(launch2.allowed, true);

  const duplicate = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ launchId: "L2", observationId }),
    now: T0,
  });
  assert.equal(duplicate.allowed, false);
  assert.equal(duplicate.reason, "duplicate_launch_id");
  assert.equal(duplicate.recorded, false);
  assert.ok(duplicate.evaluation.reasons.stop.includes("duplicate_launch_id"));

  const concurrencyObs = setupObservation(t, { config: { observationId: "obs-concurrency" } });
  prime({
    record: (event) =>
      recordUsage({ stateDir: concurrencyObs.state, observationId: "obs-concurrency", event, now: T0 }),
    observationId: "obs-concurrency",
  });
  const first = recordLaunch({
    stateDir: concurrencyObs.state,
    observationId: "obs-concurrency",
    launch: launchPayload({ launchId: "C1", observationId: "obs-concurrency" }),
    now: T0,
  });
  assert.equal(first.allowed, true);
  const second = recordLaunch({
    stateDir: concurrencyObs.state,
    observationId: "obs-concurrency",
    launch: launchPayload({ launchId: "C2", observationId: "obs-concurrency" }),
    now: T0,
  });
  assert.equal(second.allowed, false);
  assert.equal(second.reason, "concurrency_exceeded");
  assert.ok(second.evaluation.reasons.stop.includes("concurrency_exceeded"));
  assert.equal(second.evaluation.activeLaunches.length, 1);
});

test("isolation escape on launch or usage fails closed and usage is still recorded", (t) => {
  const launchObs = setupObservation(t, { config: { observationId: "obs-iso-launch" } });
  prime({
    record: (event) =>
      recordUsage({ stateDir: launchObs.state, observationId: "obs-iso-launch", event, now: T0 }),
    observationId: "obs-iso-launch",
  });
  const denied = recordLaunch({
    stateDir: launchObs.state,
    observationId: "obs-iso-launch",
    launch: launchPayload({
      observationId: "obs-iso-launch",
      launchId: "escape",
      isolation: "shared-account",
    }),
    now: T0,
  });
  assert.equal(denied.allowed, false);
  assert.equal(denied.reason, "isolation_escape");
  assert.ok(denied.evaluation.reasons.stop.includes("isolation_escape"));
  assert.equal(denied.evaluation.activeLaunches.length, 0);

  const usageObs = setupObservation(t, { config: { observationId: "obs-iso-usage" } });
  const recorded = usageObs.record(
    usageEvent({
      eventId: "escape-event",
      observationId: "obs-iso-usage",
      isolation: "shared-account",
      durationSeconds: 10,
    }),
  );
  assert.equal(recorded.recorded, true);
  assert.equal(recorded.evaluation.status, "stop");
  assert.ok(recorded.evaluation.reasons.stop.includes("isolation_escape"));
  assert.equal(recorded.evaluation.totals.seconds, 10);
  const after = recordLaunch({
    stateDir: usageObs.state,
    observationId: "obs-iso-usage",
    launch: launchPayload({ observationId: "obs-iso-usage", launchId: "after" }),
    now: T0,
  });
  assert.equal(after.allowed, false);
});

test("monitoring interruption latches stop and rejects heartbeats; no auto-resume", (t) => {
  const { state, observationId, status, record } = setupObservation(t, {
    config: {
      window: { start: "2026-12-30T00:00:00.000Z", deadline: "2027-01-05T00:00:00.000Z" },
    },
    heartbeatAt: T0,
    now: T0,
  });
  prime({ record, observationId });
  assert.equal(status(T0 + 500).status, "ok");
  const stale = status(T0 + 60 * 60 * 1000 + 1);
  assert.equal(stale.status, "stop");
  assert.ok(stale.reasons.stop.includes("monitoring_interrupted"));
  assert.equal(stale.stopLatched, true);
  expectGuardError(
    () => writeHeartbeat({ stateDir: state, observationId, at: T0 + 60 * 60 * 1000 + 2 }),
    "guard_stopped",
  );
  const still = status(T0 + 60 * 60 * 1000 + 3);
  assert.equal(still.status, "stop");
  assert.ok(still.reasons.stop.includes("monitoring_interrupted"));
  assert.equal(still.heartbeat.fresh, false);
});

test("deadline fails closed at the exact window end", (t) => {
  const deadline = "2026-12-31T12:00:00.000Z";
  const deadlineMs = Date.parse(deadline);
  const { state, observationId, status } = setupObservation(t, {
    config: {
      observationId: "obs-deadline",
      window: { start: "2026-12-30T00:00:00.000Z", deadline },
    },
    heartbeatAt: deadlineMs - 1000,
    now: deadlineMs - 1000,
  });
  recordUsage({
    stateDir: state,
    observationId,
    event: measurementEvent({ observationId, at: new Date(deadlineMs - 5000).toISOString() }),
    now: deadlineMs - 1000,
  });
  const before = status(deadlineMs - 1000);
  assert.equal(before.status, "ok");
  const atDeadline = status(deadlineMs);
  assert.equal(atDeadline.status, "stop");
  assert.ok(atDeadline.reasons.stop.includes("deadline_exceeded"));
  const denied = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({ observationId, launchId: "too-late", at: new Date(deadlineMs - 500).toISOString() }),
    now: deadlineMs,
  });
  assert.equal(denied.allowed, false);
  assert.equal(denied.reason, "guard_not_allowed");
});

test("B1 usage can be carried into B2 and combined costs, seconds, and counters apply", (t) => {
  const state = makeState(t);
  const quotas = [
    {
      name: "seconds-quota",
      metric: "seconds",
      remaining: 11000,
      otherUse: 1000,
      teardownReserve: 0,
      requested: 1000,
    },
    {
      name: "do-requests",
      metric: "counter:doRequests",
      remaining: 41000,
      otherUse: 0,
      teardownReserve: 0,
      requested: 4000,
    },
  ];
  initObservation({ stateDir: state, config: baseConfig({ observationId: "b1", quotas }) });
  writeHeartbeat({ stateDir: state, observationId: "b1", at: T0 });
  recordUsage({
    stateDir: state,
    observationId: "b1",
    event: usageEvent({
      eventId: "b1-original",
      observationId: "b1",
      durationSeconds: 100,
      at: "2026-12-31T11:58:00.000Z",
      counters: { doRequests: 100 },
    }),
    now: T0,
  });
  recordUsage({
    stateDir: state,
    observationId: "b1",
    event: usageEvent({
      eventId: "b1-restore",
      observationId: "b1",
      kind: "restore",
      instanceType: "standard-1",
      durationSeconds: 50,
      at: "2026-12-31T11:58:00.000Z",
      counters: { doRequests: 20 },
      additionalCostsUsd: { workers: 0.12 },
    }),
    now: T0,
  });

  const b2Start = "2027-01-02T00:00:00.000Z";
  const b2Now = Date.parse("2027-01-02T12:00:00.000Z");
  initObservation({
    stateDir: state,
    config: baseConfig({
      observationId: "b2",
      window: { start: b2Start, deadline: "2027-01-03T00:00:00.000Z" },
      quotas,
    }),
  });
  writeHeartbeat({ stateDir: state, observationId: "b2", at: b2Now });
  const carried = carryoverUsage({
    stateDir: state,
    fromObservationId: "b1",
    toObservationId: "b2",
    now: b2Now,
  });
  assert.equal(carried.copied, 2);
  assert.equal(carried.duplicates, 0);
  assert.equal(carried.sourceTotals.seconds, 150);
  assert.equal(carried.sourceTotals.counters.doRequests, 120);

  const again = carryoverUsage({
    stateDir: state,
    fromObservationId: "b1",
    toObservationId: "b2",
    now: b2Now,
  });
  assert.equal(again.copied, 0);
  assert.equal(again.duplicates, 2);

  recordUsage({
    stateDir: state,
    observationId: "b2",
    event: usageEvent({
      eventId: "b2-original",
      observationId: "b2",
      durationSeconds: 800,
      at: "2027-01-02T11:58:00.000Z",
      counters: { doRequests: 50 },
    }),
    now: b2Now,
  });
  const status = getStatus({ stateDir: state, observationId: "b2", now: b2Now });
  assert.equal(status.totals.events, 3);
  assert.equal(status.totals.carryoverEvents, 2);
  assert.equal(status.totals.seconds, 950);
  assert.equal(status.totals.counters.doRequests, 170);
  assert.ok(Math.abs(status.totals.containerCostUsd - 0.0028415) < 1e-9);
  assert.ok(Math.abs(status.totals.additionalCostUsd - 0.12) < 1e-9);
  assert.ok(Math.abs(status.totals.costUsd - 0.1228415) < 1e-9);
  assert.equal(status.totals.bySource.own.seconds, 800);
  assert.equal(status.totals.bySource.b1.seconds, 150);
  assert.equal(status.totals.bySource.b1.costUsd, 0.1212295);
  assert.equal(status.quotas[0].used, 950);
  assert.ok(status.reasons.stop.includes("quota_stop:seconds-quota"));
  assert.equal(status.daily.byUtcDay["2027-01-02"], 800);

  unlinkSync(observationPaths(state, "b1").ledger);
  expectGuardError(
    () => carryoverUsage({ stateDir: state, fromObservationId: "b1", toObservationId: "b2", now: b2Now }),
    "journal_missing",
  );
});

test("finished launch retains unreported elapsed and cost instead of reverting to zero", (t) => {
  const { state, observationId, record, status } = setupObservation(t, {
    config: {
      observationId: "obs-finish-retain",
      window: {
        start: "2026-12-31T11:00:00.000Z",
        deadline: "2026-12-31T12:20:00.000Z",
      },
      quotas: [
        {
          name: "seconds-quota",
          metric: "seconds",
          remaining: 21000,
          otherUse: 1000,
          teardownReserve: 0,
          requested: 2000,
        },
      ],
    },
  });
  record(measurementEvent({ observationId, at: T0_ISO }), T0);
  const launch = recordLaunch({
    stateDir: state,
    observationId,
    launch: launchPayload({
      observationId,
      launchId: "finish-1",
      plannedSeconds: 600,
    }),
    now: T0,
  });
  assert.equal(launch.allowed, true);

  const finishAt = T0 + 600_000;
  const measured = record(
    measurementEvent({
      observationId,
      at: new Date(finishAt - 10_000).toISOString(),
    }),
    finishAt - 10_000,
  );
  assert.equal(measured.evaluation.status, "ok");

  const finished = recordFinish({
    stateDir: state,
    observationId,
    finish: finishPayload({
      observationId,
      launchId: "finish-1",
      at: new Date(finishAt).toISOString(),
    }),
    now: finishAt,
  });
  assert.equal(finished.recorded, true);
  const evaluation = finished.evaluation;
  assert.equal(evaluation.status, "ok");
  assert.equal(evaluation.seconds.used, 600);
  assert.equal(evaluation.seconds.reported, 0);
  assert.equal(evaluation.seconds.finishedUnreported, 600);
  assert.equal(evaluation.seconds.activeUnreported, 0);
  assert.equal(evaluation.seconds.unreported, 600);
  assert.ok(evaluation.cost.used > 0.066);
  assert.ok(Math.abs(evaluation.cost.finishedUnreported - 600 * 0.0001114) < 1e-9);
  assert.equal(evaluation.daily.byUtcDay["2026-12-31"], 600);
  assert.equal(evaluation.activeLaunches.length, 0);
  assert.equal(evaluation.unreconciledLaunches.length, 1);
  assert.equal(evaluation.unreconciledLaunches[0].launchId, "finish-1");
  assert.equal(evaluation.unreconciledLaunches[0].unreportedSeconds, 600);

  const again = status(finishAt);
  assert.equal(again.seconds.used, 600);
  assert.equal(again.cost.used, evaluation.cost.used);
  assert.equal(again.daily.byUtcDay["2026-12-31"], 600);
});

test("carryover requires the source observation to be fully reconciled", (t) => {
  const state = makeState(t);
  const window = {
    start: "2026-12-31T11:00:00.000Z",
    deadline: "2026-12-31T12:20:00.000Z",
  };
  initObservation({
    stateDir: state,
    config: baseConfig({ observationId: "src", window }),
  });
  initObservation({
    stateDir: state,
    config: baseConfig({ observationId: "dst" }),
  });
  writeHeartbeat({ stateDir: state, observationId: "src", at: T0 });
  writeHeartbeat({ stateDir: state, observationId: "dst", at: T0 + 600_000 });
  recordUsage({
    stateDir: state,
    observationId: "src",
    event: measurementEvent({ observationId: "src", at: T0_ISO }),
    now: T0,
  });
  const launch = recordLaunch({
    stateDir: state,
    observationId: "src",
    launch: launchPayload({ observationId: "src", launchId: "src-launch", plannedSeconds: 600 }),
    now: T0,
  });
  assert.equal(launch.allowed, true);
  expectGuardError(
    () => carryoverUsage({ stateDir: state, fromObservationId: "src", toObservationId: "dst", now: T0 + 1000 }),
    "source_unreconciled",
    1,
  );

  const finishAt = T0 + 600_000;
  recordUsage({
    stateDir: state,
    observationId: "src",
    event: measurementEvent({ observationId: "src", at: new Date(finishAt - 10_000).toISOString() }),
    now: finishAt - 10_000,
  });
  recordFinish({
    stateDir: state,
    observationId: "src",
    finish: finishPayload({ observationId: "src", launchId: "src-launch", at: new Date(finishAt).toISOString() }),
    now: finishAt,
  });
  expectGuardError(
    () => carryoverUsage({ stateDir: state, fromObservationId: "src", toObservationId: "dst", now: finishAt }),
    "source_unreconciled",
    1,
  );

  recordUsage({
    stateDir: state,
    observationId: "src",
    event: usageEvent({
      eventId: "src-report",
      observationId: "src",
      launchId: "src-launch",
      durationSeconds: 600,
      at: new Date(finishAt).toISOString(),
    }),
    now: finishAt,
  });
  const carried = carryoverUsage({
    stateDir: state,
    fromObservationId: "src",
    toObservationId: "dst",
    now: finishAt,
  });
  assert.equal(carried.copied, 3);
  assert.equal(carried.sourceTotals.seconds, 600);
});

test("required metric freshness is checked per metric; management events and B1 carryover do not hide missing DO counters", (t) => {
  const observationId = "obs-metric-fresh";
  const { state, status, record } = setupObservation(t, {
    config: {
      observationId,
      window: {
        start: "2026-12-31T11:00:00.000Z",
        deadline: "2026-12-31T13:00:00.000Z",
      },
      requiredMetrics: ["counter:doRequests"],
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 41000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 4000,
        },
      ],
    },
  });
  const first = record(
    usageEvent({
      eventId: "do-own",
      observationId,
      durationSeconds: 0,
      counters: { doRequests: 5 },
      at: T0_ISO,
    }),
    T0,
  );
  assert.equal(first.evaluation.status, "ok");
  const managementTime = T0 + 240_000;
  const management = record(
    measurementEvent({
      eventId: "mgmt-only",
      observationId,
      at: new Date(managementTime).toISOString(),
    }),
    managementTime,
  );
  assert.equal(management.evaluation.status, "ok");

  const stale = status(T0 + 360_000);
  assert.equal(stale.status, "stop");
  assert.ok(stale.reasons.stop.includes("quota_metric_stale:do-requests"));
  assert.ok(stale.reasons.stop.includes("required_metric_stale:counter:doRequests"));
  assert.equal(stale.measurement.fresh, true);
  assert.equal(stale.quotas[0].measured, true);
  assert.equal(stale.quotas[0].fresh, false);
  assert.equal(stale.quotas[0].latestMeasurementAt, T0_ISO);
  assert.equal(stale.requiredMetrics[0].fresh, false);
  assert.equal(stale.requiredMetrics[0].latestMeasurementAt, T0_ISO);

  const crossState = makeState(t);
  initObservation({
    stateDir: crossState,
    config: baseConfig({ observationId: "b1-do" }),
  });
  writeHeartbeat({ stateDir: crossState, observationId: "b1-do", at: T0 });
  recordUsage({
    stateDir: crossState,
    observationId: "b1-do",
    event: measurementEvent({
      observationId: "b1-do",
      counters: { doRequests: 100 },
      at: T0_ISO,
    }),
    now: T0,
  });
  initObservation({
    stateDir: crossState,
    config: baseConfig({
      observationId: "b2-do",
      requiredMetrics: ["counter:doRequests"],
      quotas: [
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 41000,
          otherUse: 0,
          teardownReserve: 0,
          requested: 4000,
        },
      ],
    }),
  });
  writeHeartbeat({ stateDir: crossState, observationId: "b2-do", at: T0 });
  carryoverUsage({
    stateDir: crossState,
    fromObservationId: "b1-do",
    toObservationId: "b2-do",
    now: T0,
  });
  recordUsage({
    stateDir: crossState,
    observationId: "b2-do",
    event: measurementEvent({
      observationId: "b2-do",
      counters: { probe: 0 },
      at: T0_ISO,
    }),
    now: T0,
  });
  const b2 = getStatus({ stateDir: crossState, observationId: "b2-do", now: T0 });
  assert.equal(b2.totals.counters.doRequests, 100);
  assert.equal(b2.status, "stop");
  assert.ok(b2.reasons.stop.includes("quota_metric_missing:do-requests"));
  assert.ok(b2.reasons.stop.includes("required_metric_missing:counter:doRequests"));
  assert.equal(b2.quotas[0].measured, false);
  assert.equal(b2.requiredMetrics[0].measured, false);
});

test("projection keeps carryover fixed and scales only current observation increments", (t) => {
  const state = makeState(t);
  initObservation({
    stateDir: state,
    config: baseConfig({
      observationId: "b1-proj",
      window: {
        start: "2026-12-31T11:00:00.000Z",
        deadline: "2026-12-31T13:00:00.000Z",
      },
    }),
  });
  writeHeartbeat({ stateDir: state, observationId: "b1-proj", at: T0 });
  recordUsage({
    stateDir: state,
    observationId: "b1-proj",
    event: usageEvent({
      eventId: "b1-60s",
      observationId: "b1-proj",
      durationSeconds: 60,
      counters: { doRequests: 10 },
      additionalCostsUsd: { workers: 0.12 },
      at: T0_ISO,
    }),
    now: T0,
  });

  const b2Start = T0;
  const b2Now = T0 + 300_000;
  initObservation({
    stateDir: state,
    config: baseConfig({
      observationId: "b2-proj",
      window: {
        start: new Date(b2Start).toISOString(),
        deadline: new Date(b2Start + 24 * 60 * 60 * 1000).toISOString(),
      },
      requiredMetrics: ["counter:doRequests"],
      quotas: [
        {
          name: "seconds-quota",
          metric: "seconds",
          remaining: 1100,
          otherUse: 0,
          teardownReserve: 0,
          requested: 100,
        },
        {
          name: "do-requests",
          metric: "counter:doRequests",
          remaining: 1100,
          otherUse: 0,
          teardownReserve: 0,
          requested: 50,
        },
      ],
    }),
  });
  writeHeartbeat({ stateDir: state, observationId: "b2-proj", at: b2Now });
  carryoverUsage({
    stateDir: state,
    fromObservationId: "b1-proj",
    toObservationId: "b2-proj",
    now: b2Now,
  });
  recordUsage({
    stateDir: state,
    observationId: "b2-proj",
    event: measurementEvent({
      eventId: "b2-measure",
      observationId: "b2-proj",
      counters: { doRequests: 0 },
      at: new Date(b2Now).toISOString(),
    }),
    now: b2Now,
  });
  const carriedOnly = getStatus({ stateDir: state, observationId: "b2-proj", now: b2Now });
  assert.equal(carriedOnly.totals.seconds, 60);
  assert.equal(carriedOnly.totals.counters.doRequests, 10);
  assert.equal(carriedOnly.status, "notice");
  assert.equal(carriedOnly.allowed, true);
  assert.equal(carriedOnly.projection.projectedSeconds, 60);
  assert.ok(Math.abs(carriedOnly.projection.projectedCostUsd - carriedOnly.totals.costUsd) < 1e-9);
  assert.equal(carriedOnly.projection.quotas.find((q) => q.name === "seconds-quota").projected, 60);
  assert.equal(carriedOnly.projection.quotas.find((q) => q.name === "do-requests").projected, 10);

  const withOwn = recordUsage({
    stateDir: state,
    observationId: "b2-proj",
    event: usageEvent({
      eventId: "b2-own-5s",
      observationId: "b2-proj",
      durationSeconds: 5,
      counters: { doRequests: 1 },
      at: new Date(b2Now).toISOString(),
    }),
    now: b2Now,
  });
  assert.equal(withOwn.evaluation.projection.projectedSeconds, 1500); // 60 + 5 * 288
  assert.ok(withOwn.evaluation.reasons.stop.includes("projected_quota_overage:seconds-quota"));
  assert.ok(withOwn.evaluation.reasons.stop.includes("projected_quota_overage:do-requests"));
});

test("future and retroactive launch timestamps are rejected and latched", (t) => {
  const future = setupObservation(t, { config: { observationId: "obs-future" } });
  prime({
    record: (event) => recordUsage({ stateDir: future.state, observationId: "obs-future", event, now: T0 }),
    observationId: "obs-future",
  });
  const futureResult = recordLaunch({
    stateDir: future.state,
    observationId: "obs-future",
    launch: launchPayload({
      observationId: "obs-future",
      launchId: "future",
      at: new Date(T0 + 1000).toISOString(),
    }),
    now: T0,
  });
  assert.equal(futureResult.allowed, false);
  assert.equal(futureResult.recorded, false);
  assert.equal(futureResult.reason, "future_launch");
  assert.ok(futureResult.evaluation.reasons.stop.includes("future_launch"));

  const retro = setupObservation(t, { config: { observationId: "obs-retro" } });
  prime({
    record: (event) => recordUsage({ stateDir: retro.state, observationId: "obs-retro", event, now: T0 }),
    observationId: "obs-retro",
  });
  const retroResult = recordLaunch({
    stateDir: retro.state,
    observationId: "obs-retro",
    launch: launchPayload({
      observationId: "obs-retro",
      launchId: "retro",
      at: new Date(T0 - 1000).toISOString(),
    }),
    now: T0,
  });
  assert.equal(retroResult.allowed, false);
  assert.equal(retroResult.recorded, false);
  assert.equal(retroResult.reason, "retroactive_launch");
  assert.ok(retroResult.evaluation.reasons.stop.includes("retroactive_launch"));
});

test("planned seconds plus 300s stop margin are checked before launch against window, total, and daily budget", (t) => {
  // Missing plannedSeconds uses the conservative maxRunSeconds (900).
  const defaultObs = setupObservation(t, {
    config: { observationId: "obs-plan-default" },
  });
  prime({
    record: (event) =>
      recordUsage({ stateDir: defaultObs.state, observationId: "obs-plan-default", event, now: T0 }),
    observationId: "obs-plan-default",
  });
  const missingPlanned = recordLaunch({
    stateDir: defaultObs.state,
    observationId: "obs-plan-default",
    launch: launchPayload({
      observationId: "obs-plan-default",
      launchId: "missing-planned",
      plannedSeconds: null,
    }),
    now: T0,
  });
  assert.equal(missingPlanned.allowed, false);
  assert.equal(missingPlanned.recorded, false);
  assert.equal(missingPlanned.reason, "planned_exceeds_window");
  assert.equal(defaultObs.status(T0).allowed, true);

  const fits = recordLaunch({
    stateDir: defaultObs.state,
    observationId: "obs-plan-default",
    launch: launchPayload({
      observationId: "obs-plan-default",
      launchId: "fits",
      plannedSeconds: 200,
    }),
    now: T0,
  });
  assert.equal(fits.allowed, true);

  const totalObs = setupObservation(t, {
    config: {
      observationId: "obs-plan-total",
      maxTotalSeconds: 600,
      quotas: [
        {
          name: "seconds-quota",
          metric: "seconds",
          remaining: 21000,
          otherUse: 1000,
          teardownReserve: 0,
          requested: 2000,
        },
      ],
    },
  });
  recordUsage({
    stateDir: totalObs.state,
    observationId: "obs-plan-total",
    event: usageEvent({ eventId: "used-300", observationId: "obs-plan-total", durationSeconds: 300 }),
    now: T0,
  });
  const totalDenied = recordLaunch({
    stateDir: totalObs.state,
    observationId: "obs-plan-total",
    launch: launchPayload({
      observationId: "obs-plan-total",
      launchId: "total-denied",
      plannedSeconds: 50,
    }),
    now: T0,
  });
  assert.equal(totalDenied.allowed, false);
  assert.equal(totalDenied.recorded, false);
  assert.equal(totalDenied.reason, "planned_exceeds_total");

  const dailyObs = setupObservation(t, {
    config: {
      observationId: "obs-plan-daily",
      window: {
        start: "2026-12-31T11:00:00.000Z",
        deadline: "2026-12-31T12:20:00.000Z",
      },
    },
    now: T0,
  });
  recordUsage({
    stateDir: dailyObs.state,
    observationId: "obs-plan-daily",
    event: usageEvent({ eventId: "used-500", observationId: "obs-plan-daily", durationSeconds: 500 }),
    now: T0,
  });
  const dailyDenied = recordLaunch({
    stateDir: dailyObs.state,
    observationId: "obs-plan-daily",
    launch: launchPayload({
      observationId: "obs-plan-daily",
      launchId: "daily-denied",
      plannedSeconds: 401,
    }),
    now: T0,
  });
  assert.equal(dailyDenied.allowed, false);
  assert.equal(dailyDenied.recorded, false);
  assert.equal(dailyDenied.reason, "planned_exceeds_daily");
});

test("ledger corruption is surfaced as an error (fail closed)", (t) => {
  const { state, observationId } = setupObservation(t);
  const paths = observationPaths(state, observationId);
  atomicWriteJson(paths.config, baseConfig());
  writeFileSync(paths.ledger, '{"recordType":"usage"', { mode: 0o600 });
  expectGuardError(
    () => getStatus({ stateDir: state, observationId, now: T0 }),
    "journal_corrupt",
  );
});

test("chained carryover counts each original observation/event once, independent of path", (t) => {
  const stateDir = makeState(t);
  for (const observationId of ["obs-a", "obs-b", "obs-c", "obs-d"]) {
    initObservation({ stateDir, config: baseConfig({ observationId }) });
    writeHeartbeat({ stateDir, observationId, at: T0 });
  }
  const carry = (fromObservationId, toObservationId) =>
    carryoverUsage({ stateDir, fromObservationId, toObservationId, now: T0 });
  const totals = (observationId) => getStatus({ stateDir, observationId, now: T0 }).totals;
  for (const observationId of ["obs-a", "obs-b"]) {
    recordUsage({ stateDir, observationId, now: T0, event: usageEvent({
      observationId, eventId: "same-id", durationSeconds: 10,
      counters: { doRequests: 100 }, additionalCostsUsd: { workers: 0.01 },
    }) });
  }
  carry("obs-a", "obs-b");
  carry("obs-a", "obs-c");
  assert.equal(carry("obs-b", "obs-c").duplicates, 1);
  assert.equal(totals("obs-c").seconds, 20);
  assert.equal(totals("obs-c").counters.doRequests, 200);
  assert.equal(totals("obs-c").additionalCostUsd, 0.02);
  assert.equal(carry("obs-c", "obs-d").copied, 2);
  assert.equal(carry("obs-a", "obs-d").duplicates, 1);
  assert.equal(carry("obs-b", "obs-d").duplicates, 2);
  assert.equal(totals("obs-d").bySource["obs-a"].seconds, 10);
  assert.throws(() => carry("obs-d", "obs-a"), { code: "carryover_cycle" });
  assert.equal(totals("obs-a").seconds, 10);
});

test("only a new launch may omit at, never a null input or an incomplete journal", (t) => {
  const ctx = setupObservation(t);
  prime(ctx);
  const params = { stateDir: ctx.state, observationId: ctx.observationId, now: T0 };
  const launch = launchPayload();
  assert.throws(() => recordLaunch({ ...params, launch: { ...launch, at: null } }), GuardError);
  delete launch.at;
  const result = recordLaunch({ ...params, launch });
  assert.equal(result.allowed, true);
  assert.equal(result.evaluation.activeLaunches[0].at, T0_ISO);
  assert.equal(Object.hasOwn(launch, "at"), false);
  const paths = observationPaths(ctx.state, ctx.observationId);
  writeFileSync(paths.ledger, JSON.stringify({ recordType: "launch", ...launch }) + "\n");
  expectGuardError(() => ctx.status(), "invalid_stored_launch_keys");
});
