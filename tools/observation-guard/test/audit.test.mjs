import assert from "node:assert/strict";
import { test } from "node:test";
import { GuardError } from "../lib/fsutil.mjs";
import {
  auditSettings,
  auditWranglerConfigs,
  parseJsonc,
  RC1_EXPECTED,
} from "../lib/audit.mjs";

const validSettings = {
  schema: "observation-guard/rc1-settings/v1",
  maxConcurrent: 1,
  dailyRunSeconds: 900,
  storageLimitBytes: 1073741824,
  overageUsd: 0,
};

function warehouseRaw(overrides = {}) {
  return {
    vars: {
      MAX_CONCURRENT_CONTAINERS: "1",
      OVERAGE_USD: "0",
      SECRET_VALUE: "DUMMY-SECRET-VALUE",
      ...overrides,
    },
  };
}

function edgeRaw(overrides = {}) {
  return {
    vars: {
      MAX_RUNNING_INSTANCES: "1",
      DAILY_RUN_SECONDS: "900",
      STORAGE_LIMIT_BYTES: "1073741824",
      OTHER_PRIVATE: "DO-NOT-ECHO",
      ...overrides,
    },
  };
}

test("audit settings accepts exact RC1 values and reports each mismatch", () => {
  const ok = auditSettings(validSettings);
  assert.equal(ok.ok, true);
  assert.equal(ok.schema, "observation-guard/config-audit/v1");
  assert.deepEqual(ok.findings, []);
  assert.deepEqual(ok.expected, RC1_EXPECTED);

  const cases = [
    [{ maxConcurrent: 2 }, "concurrency_not_1"],
    [{ dailyRunSeconds: 901 }, "daily_not_900"],
    [{ storageLimitBytes: 1_000_000_000 }, "storage_not_1gib"],
    [{ overageUsd: 2 }, "overage_not_0"],
    [{ overageUsd: 0.5 }, "overage_not_0"],
  ];
  for (const [patch, code] of cases) {
    const report = auditSettings({ ...validSettings, ...patch });
    assert.equal(report.ok, false, code);
    assert.ok(report.findings.some((finding) => finding.code === code), code);
  }

  const mixed = auditSettings({ ...validSettings, maxConcurrent: 2, dailyRunSeconds: 899 });
  assert.equal(mixed.ok, false);
  assert.deepEqual(
    mixed.findings.map((finding) => finding.code).sort(),
    ["concurrency_not_1", "daily_not_900"],
  );

  // Missing and wrong-typed settings fail the audit instead of silently passing.
  const missing = { ...validSettings };
  delete missing.overageUsd;
  const missingReport = auditSettings(missing);
  assert.equal(missingReport.ok, false);
  assert.equal(missingReport.observed.overageUsd, null);
  assert.ok(missingReport.findings.some((finding) => finding.code === "overage_not_0"));
  const stringly = auditSettings({ ...validSettings, maxConcurrent: "1" });
  assert.equal(stringly.ok, false);
  assert.ok(stringly.findings.some((finding) => finding.code === "concurrency_not_1"));

  assert.throws(
    () => auditSettings({ ...validSettings, unexpected: 1 }),
    (error) => error instanceof GuardError && error.code === "invalid_settings_keys",
  );
  assert.throws(
    () => auditSettings({ ...validSettings, schema: "wrong" }),
    (error) => error instanceof GuardError && error.code === "invalid_settings_schema",
  );
});

test("raw wrangler config audit enforces both sides and never echoes unrelated vars", () => {
  const ok = auditWranglerConfigs(warehouseRaw(), edgeRaw());
  assert.equal(ok.ok, true);
  assert.equal(ok.source, "wrangler");
  const serialized = JSON.stringify(ok);
  assert.ok(!serialized.includes("DUMMY-SECRET-VALUE"));
  assert.ok(!serialized.includes("DO-NOT-ECHO"));
  assert.deepEqual(ok.observed, {
    maxConcurrent: 1,
    dailyRunSeconds: 900,
    storageLimitBytes: 1073741824,
    overageUsd: 0,
  });

  const bad = auditWranglerConfigs(
    warehouseRaw({ MAX_CONCURRENT_CONTAINERS: "2", OVERAGE_USD: "2" }),
    edgeRaw({ DAILY_RUN_SECONDS: "901", STORAGE_LIMIT_BYTES: "1073741825" }),
  );
  assert.equal(bad.ok, false);
  assert.deepEqual(
    bad.findings.map((finding) => finding.code).sort(),
    ["concurrency_mismatch", "concurrency_not_1", "daily_not_900", "overage_not_0", "storage_not_1gib"],
  );

  const mismatch = auditWranglerConfigs(
    warehouseRaw({ MAX_CONCURRENT_CONTAINERS: "1" }),
    edgeRaw({ MAX_RUNNING_INSTANCES: "2" }),
  );
  assert.equal(mismatch.ok, false);
  assert.equal(mismatch.observed.maxConcurrent, null);
  assert.ok(mismatch.findings.some((finding) => finding.code === "concurrency_not_1"));
  assert.ok(mismatch.findings.some((finding) => finding.code === "concurrency_mismatch"));

  const missing = auditWranglerConfigs(warehouseRaw({ OVERAGE_USD: undefined }), edgeRaw({ DAILY_RUN_SECONDS: undefined }));
  assert.equal(missing.ok, false);
  assert.equal(missing.observed.overageUsd, null);
  assert.equal(missing.observed.dailyRunSeconds, null);
  assert.ok(missing.findings.some((finding) => finding.code === "overage_not_0"));
  assert.ok(missing.findings.some((finding) => finding.code === "daily_not_900"));
});

test("JSONC parser handles comments, trailing commas, and comment markers inside strings", () => {
  const value = parseJsonc(`{
    // line comment
    "url": "https://example.invalid/a//b/*not-comment*/",
    "text": "comma, inside",
    /* block
       comment */
    "list": [1, 2, 3,],
    "nested": { "ok": true, },
  }`);
  assert.deepEqual(value, {
    url: "https://example.invalid/a//b/*not-comment*/",
    text: "comma, inside",
    list: [1, 2, 3],
    nested: { ok: true },
  });
  assert.throws(() => parseJsonc("{ // unterminated"), (error) => error instanceof GuardError);
  assert.throws(() => parseJsonc("{ \"a\": 1 "), (error) => error instanceof GuardError && error.code === "invalid_json");
  assert.throws(() => parseJsonc("[]"), (error) => error instanceof GuardError && error.code === "invalid_config_root");
});
