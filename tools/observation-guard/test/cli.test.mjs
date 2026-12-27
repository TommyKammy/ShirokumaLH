import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { baseConfig, launchPayload, makeState, prime, setupObservation, T0_ISO } from "./helpers.mjs";

const CLI = fileURLToPath(new URL("../cli.mjs", import.meta.url));
const DEMO = fileURLToPath(new URL("../demo.mjs", import.meta.url));

function runCli(args, { input } = {}) {
  const result = spawnSync(process.execPath, [CLI, ...args], {
    encoding: "utf8",
    input,
    maxBuffer: 4 * 1024 * 1024,
  });
  let json = null;
  if (result.stdout.trim() !== "") {
    try {
      json = JSON.parse(result.stdout);
    } catch {}
  }
  let error = null;
  if (result.stderr.trim() !== "") {
    try {
      error = JSON.parse(result.stderr);
    } catch {}
  }
  return { ...result, json, error };
}

function writeJson(path, value) {
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
  return path;
}

test("CLI launch without --now uses the evaluation clock only when at is omitted", (t) => {
  const now = Date.now();
  const ctx = setupObservation(t, {
    config: { window: { start: now - 60000, deadline: now + 600000 } },
    heartbeatAt: now, now,
  });
  prime(ctx, { at: now });
  const args = ["--state", ctx.state, "--observation", ctx.observationId];
  const path = join(ctx.state, "launch.json");
  const launch = launchPayload();
  delete launch.at;
  writeJson(path, launch);
  const result = runCli(["launch", ...args, "--launch", path]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.json.recorded, true);
  const { evaluatedAt, activeLaunches, stopLatched } = result.json.evaluation;
  assert.equal(stopLatched, false);
  assert.equal(activeLaunches[0].at, evaluatedAt);
  assert.ok(Date.parse(evaluatedAt) >= now && Date.parse(evaluatedAt) <= Date.now());
  assert.equal(ctx.status(Date.now()).activeLaunches[0].at, evaluatedAt);
});

test("CLI launch without --now still stops on a stale explicit timestamp", (t) => {
  const now = Date.now();
  const ctx = setupObservation(t, {
    config: { window: { start: now - 60000, deadline: now + 600000 } },
    heartbeatAt: now, now,
  });
  prime(ctx, { at: now });
  const path = writeJson(join(ctx.state, "launch.json"), launchPayload({ at: now - 1 }));
  const result = runCli(["launch", "--state", ctx.state, "--observation", ctx.observationId, "--launch", path]);
  assert.equal(result.status, 1);
  assert.equal(result.json.reason, "retroactive_launch");
  assert.equal(ctx.status(Date.now()).stopLatched, true);
});

test("CLI persists ledger across separate process invocations and dedupes duplicates", (t) => {
  const state = makeState(t);
  const configPath = writeJson(join(state, "config.json"), baseConfig({ observationId: "cli-obs" }));
  const init = runCli(["init", "--state", state, "--config", configPath]);
  assert.equal(init.status, 0, init.stderr);
  assert.equal(init.json.observationId, "cli-obs");

  const heartbeat = runCli(["heartbeat", "--state", state, "--observation", "cli-obs", "--at", T0_ISO]);
  assert.equal(heartbeat.status, 0, heartbeat.stderr);

  const event = {
    eventId: "cli-event-1",
    observationId: "cli-obs",
    kind: "restore",
    at: "2026-12-31T11:58:00.000Z",
    instanceType: "lite",
    durationSeconds: 12,
    isolation: "synthetic-isolated",
  };
  const eventPath = writeJson(join(state, "event.json"), event);
  const first = runCli([
    "record",
    "--state",
    state,
    "--observation",
    "cli-obs",
    "--event",
    eventPath,
    "--now",
    T0_ISO,
  ]);
  assert.equal(first.status, 0, first.stderr);
  assert.equal(first.json.recorded, true);
  assert.equal(first.json.duplicate, false);

  // Separate OS process/restart: duplicate event is still recognized and not double counted.
  const second = runCli(
    ["record", "--state", state, "--observation", "cli-obs", "--event", "-", "--now", T0_ISO],
    { input: JSON.stringify(event) },
  );
  assert.equal(second.status, 0, second.stderr);
  assert.equal(second.json.recorded, false);
  assert.equal(second.json.duplicate, true);
  assert.equal(second.json.evaluation.totals.events, 1);
  assert.equal(second.json.evaluation.totals.seconds, 12);

  const status = runCli([
    "status",
    "--state",
    state,
    "--observation",
    "cli-obs",
    "--now",
    T0_ISO,
  ]);
  assert.equal(status.status, 0, status.stderr);
  assert.equal(status.json.totals.events, 1);
  assert.equal(status.json.totals.seconds, 12);
  assert.equal(status.json.seconds.byKind.restore, 12);

  const conflictPath = writeJson(join(state, "event-conflict.json"), { ...event, durationSeconds: 13 });
  const conflict = runCli([
    "record",
    "--state",
    state,
    "--observation",
    "cli-obs",
    "--event",
    conflictPath,
    "--now",
    T0_ISO,
  ]);
  assert.equal(conflict.status, 2);
  assert.equal(conflict.error.code, "event_conflict");
  const stopped = runCli([
    "status",
    "--state",
    state,
    "--observation",
    "cli-obs",
    "--now",
    T0_ISO,
  ]);
  assert.equal(stopped.status, 1);
  assert.equal(stopped.json.status, "stop");
  assert.ok(stopped.json.reasons.stop.includes("event_conflict"));
  assert.equal(stopped.json.totals.seconds, 12);
});

test("CLI audit-config exit codes and input errors", (t) => {
  const state = makeState(t);
  const settings = writeJson(join(state, "settings.json"), {
    schema: "observation-guard/rc1-settings/v1",
    maxConcurrent: 1,
    dailyRunSeconds: 900,
    storageLimitBytes: 1073741824,
    overageUsd: 0,
  });
  const pass = runCli(["audit-config", "--settings", settings]);
  assert.equal(pass.status, 0);
  assert.equal(pass.json.ok, true);

  const badSettings = writeJson(join(state, "settings-bad.json"), {
    schema: "observation-guard/rc1-settings/v1",
    maxConcurrent: 2,
    dailyRunSeconds: 900,
    storageLimitBytes: 1073741824,
    overageUsd: 0,
  });
  const fail = runCli(["audit-config", "--settings", badSettings]);
  assert.equal(fail.status, 1);
  assert.equal(fail.json.ok, false);
  assert.equal(fail.json.findings[0].code, "concurrency_not_1");

  const malformed = join(state, "broken.json");
  writeFileSync(malformed, "{ not json", { mode: 0o600 });
  const invalid = runCli(["audit-config", "--settings", malformed]);
  assert.equal(invalid.status, 2);
  assert.equal(invalid.error.code, "invalid_json");

  const usage = runCli(["audit-config"]);
  assert.equal(usage.status, 2);
  assert.equal(usage.error.code, "usage");
  const unknown = runCli(["not-a-command"]);
  assert.equal(unknown.status, 2);
  assert.equal(unknown.error.code, "usage");
});

test("CLI carryover is idempotent and emergency-stop exits blocked with unconfirmed report", (t) => {
  const state = makeState(t);
  const b1Config = writeJson(join(state, "b1.json"), baseConfig({ observationId: "cli-b1" }));
  const b2Config = writeJson(join(state, "b2.json"), baseConfig({ observationId: "cli-b2" }));
  assert.equal(runCli(["init", "--state", state, "--config", b1Config]).status, 0);
  assert.equal(
    runCli(["heartbeat", "--state", state, "--observation", "cli-b1", "--at", T0_ISO]).status,
    0,
  );
  const event = writeJson(join(state, "carry-event.json"), {
    eventId: "carry-source-event",
    observationId: "cli-b1",
    kind: "original",
    at: "2026-12-31T11:58:00.000Z",
    instanceType: "lite",
    durationSeconds: 15,
    isolation: "synthetic-isolated",
    counters: { doRequests: 3 },
    additionalCostsUsd: { workers: 0.05 },
  });
  assert.equal(
    runCli([
      "record",
      "--state",
      state,
      "--observation",
      "cli-b1",
      "--event",
      event,
      "--now",
      T0_ISO,
    ]).status,
    0,
  );
  assert.equal(runCli(["init", "--state", state, "--config", b2Config]).status, 0);
  assert.equal(
    runCli(["heartbeat", "--state", state, "--observation", "cli-b2", "--at", T0_ISO]).status,
    0,
  );
  const carried = runCli([
    "carryover",
    "--state",
    state,
    "--from",
    "cli-b1",
    "--to",
    "cli-b2",
    "--now",
    T0_ISO,
  ]);
  assert.equal(carried.status, 0, carried.stderr);
  assert.equal(carried.json.copied, 1);
  assert.equal(carried.json.sourceTotals.counters.doRequests, 3);
  const again = runCli([
    "carryover",
    "--state",
    state,
    "--from",
    "cli-b1",
    "--to",
    "cli-b2",
    "--now",
    T0_ISO,
  ]);
  assert.equal(again.status, 0);
  assert.equal(again.json.copied, 0);
  assert.equal(again.json.duplicates, 1);

  const emConfig = writeJson(join(state, "em.json"), baseConfig({ observationId: "cli-em" }));
  assert.equal(runCli(["init", "--state", state, "--config", emConfig]).status, 0);
  assert.equal(
    runCli(["sim-init", "--state", state, "--observation", "cli-em", "--instances", "1"]).status,
    0,
  );
  const emergency = runCli([
    "emergency-stop",
    "--state",
    state,
    "--observation",
    "cli-em",
    "--reason",
    "review_test",
  ]);
  assert.equal(emergency.status, 1);
  assert.equal(emergency.json.status, "unconfirmed");
  assert.equal(emergency.json.autoResume, false);
  assert.ok(emergency.json.failures.includes("review_test"));
});

test("reproducible local demo exits 0 and prints DEMO OK", () => {
  const result = spawnSync(process.execPath, [DEMO], {
    encoding: "utf8",
    timeout: 30000,
    maxBuffer: 4 * 1024 * 1024,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /DEMO OK/);
  assert.doesNotMatch(result.stdout + result.stderr, /DUMMY-SECRET/);
});
