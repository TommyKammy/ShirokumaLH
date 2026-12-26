import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { collectBundle, evaluateBundle, main, rehearseObserve } from "./stage3b-observe.mjs";
import {
  makeFailureVariants,
  makeMeasuredBundle,
  makeSyntheticBundle,
} from "./stage3b-observe.fixtures.mjs";

function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), "stage3b-observe-test-"));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function sqlResult(rows, columns, valueOf) {
  return {
    columns: columns.map((name) => ({ name })),
    rows: rows.map((row) => columns.map((column) => valueOf(row, column))),
  };
}

function makeCaptureDir(dir) {
  const bundle = makeSyntheticBundle();
  writeFileSync(
    join(dir, "meta.json"),
    JSON.stringify({
      schema: bundle.schema,
      provenance: bundle.provenance,
      label: bundle.label,
      captured_at: bundle.captured_at,
      window: bundle.window,
      environment: bundle.environment,
      notes: bundle.notes,
    }),
  );
  const automation = structuredClone(bundle.automation);
  const taskHistory = automation.tasks.history;
  delete automation.tasks.history;
  writeFileSync(join(dir, "automation.json"), JSON.stringify(automation));
  writeFileSync(join(dir, "tasks.json"), JSON.stringify(automation.tasks));
  writeFileSync(
    join(dir, "task-history.json"),
    JSON.stringify(
      sqlResult(
        taskHistory,
        ["NAME", "DATABASE_NAME", "SCHEMA_NAME", "RUN_ID", "SCHEDULED_TIME", "STATE", "ERROR_CODE"],
        (row, column) => {
          switch (column) {
            case "NAME":
              return row.name;
            case "DATABASE_NAME":
              return row.database;
            case "SCHEMA_NAME":
              return row.schema;
            case "RUN_ID":
              return row.run_id;
            case "SCHEDULED_TIME":
              return Date.parse(row.scheduled_at);
            case "STATE":
              return row.state;
            case "ERROR_CODE":
              return row.error_code;
            default:
              return null;
          }
        },
      ),
    ),
  );
  const ingestion = structuredClone(bundle.ingestion);
  const loadHistory = ingestion.load_history;
  delete ingestion.load_history;
  writeFileSync(join(dir, "ingestion.json"), JSON.stringify(ingestion));
  writeFileSync(
    join(dir, "load-history.json"),
    JSON.stringify(
      sqlResult(
        loadHistory,
        ["TABLE_NAME", "FILE_NAME", "STATUS", "ROW_COUNT", "ROW_PARSED", "ERROR_COUNT", "QUERY_ID"],
        (row, column) => row[column] ?? null,
      ),
    ),
  );
  writeFileSync(join(dir, "cost.json"), JSON.stringify(bundle.cost));
  writeFileSync(join(dir, "management.json"), JSON.stringify(bundle.management));
  writeFileSync(
    join(dir, "p95.json"),
    JSON.stringify({ criteria: bundle.p95.criteria, probes: [] }),
  );
  mkdirSync(join(dir, "probes"));
  bundle.p95.probes.forEach((probe, index) => {
    writeFileSync(join(dir, "probes", `${index + 1}.json`), JSON.stringify(probe));
  });
  const tail = [
    {
      outcome: "ok",
      cpuTime: 12,
      logs: [{ message: ["GC completed", 0, 0, 3], level: "info", timestamp: 1798272000000 }],
    },
    {
      outcome: "ok",
      cpuTime: 4,
      logs: [{ message: ["pipe_audit_deferred", { run: "synthetic" }], level: "warn", timestamp: 1798272060000 }],
    },
  ];
  writeFileSync(join(dir, "tail.jsonl"), `${JSON.stringify(tail[0], null, 2)}\n${JSON.stringify(tail[1], null, 2)}\n`);
}

test("synthetic baseline passes only as a rehearsal, never as production evidence", () => {
  const bundle = makeSyntheticBundle();
  const report = evaluateBundle(bundle);
  assert.equal(report.verdict, "REHEARSAL_PASS");
  assert.equal(report.evidence, "synthetic");
  assert.equal(report.production_eligible, false);
  assert.match(report.evidence_note, /SYNTHETIC/);
  assert.equal(report.failures.length, 0);
  assert.equal(report.summary.unexplained_missing, 0);
  assert.equal(report.summary.unexplained_duplicates, 0);
  assert.equal(report.summary.double_apply, 0);
  assert.equal(report.summary.empty_start_violations, 0);
  assert.equal(report.billing.basis, "estimated");
  assert.equal(report.billing.provisional, true);
  for (const check of report.checks) assert.equal(check.status, "PASS", check.id);
});

test("evaluating a bundle does not mutate it", () => {
  const bundle = makeSyntheticBundle();
  const before = JSON.stringify(bundle);
  evaluateBundle(bundle);
  assert.equal(JSON.stringify(bundle), before);
});

test("measured fixture shape passes verifier logic with separate provenance labelling", () => {
  const report = evaluateBundle(makeMeasuredBundle());
  assert.equal(report.verdict, "PASS");
  assert.equal(report.evidence, "measured");
  assert.equal(report.production_eligible, true);
  assert.equal(report.failures.length, 0);
  assert.ok(report.window.end > report.window.start);
});

test("p95 thresholds include their exact boundaries", () => {
  const bundle = makeSyntheticBundle();
  bundle.p95.probes[0].results[0].server.added_ms.p95 = 20;
  bundle.p95.probes[3].results[0].server.added_ms.p95 = 50;
  const report = evaluateBundle(bundle);
  assert.equal(report.verdict, "REHEARSAL_PASS", JSON.stringify(report.failures));
});

test("all injected failure variants are detected with the expected code", () => {
  const variants = makeFailureVariants();
  assert.ok(variants.length >= 60, `expected broad failure coverage, got ${variants.length}`);
  for (const variant of variants) {
    const report = evaluateBundle(variant.build());
    const codes = report.failures.map((failure) => failure.code);
    assert.equal(report.verdict, "FAIL", `${variant.name} should fail`);
    assert.equal(report.production_eligible, false, `${variant.name} must not be production eligible`);
    assert.ok(
      codes.some(
        (code) => code === variant.expectedFailure || code.startsWith(`${variant.expectedFailure}:`),
      ),
      `${variant.name}: expected ${variant.expectedFailure}, got ${codes.join(", ")}`,
    );
  }
});

test("provenance guards reject forged measured captures and unknown provenance", () => {
  const forged = makeSyntheticBundle();
  forged.provenance = "measured";
  forged.window.end = new Date(Date.parse(forged.window.start) + 24 * 60 * 60_000).toISOString();
  forged.captured_at = new Date(Date.parse(forged.window.end) + 60_000).toISOString();
  const report = evaluateBundle(forged);
  assert.equal(report.verdict, "FAIL");
  assert.equal(report.production_eligible, false);
  const codes = report.failures.map((failure) => failure.code);
  assert.ok(codes.includes("measured_platform_not_cloudflare"));
  assert.ok(codes.includes("measured_environment_not_isolated"));
  assert.ok(codes.includes("measured_p95_base_not_production"));

  const unknown = makeSyntheticBundle();
  unknown.provenance = "maybe";
  assert.ok(evaluateBundle(unknown).failures.some((failure) => failure.code === "invalid_provenance"));
});

test("retry observations require a single effect, and missing retry evidence fails", () => {
  const variant = makeFailureVariants().find((item) => item.name === "retry_double_apply");
  assert.ok(variant);
  const report = evaluateBundle(variant.build());
  assert.ok(report.failures.some((failure) => failure.code === "retry_double_apply"));
  const missing = makeFailureVariants().find((item) => item.name === "missing_retry_evidence");
  assert.ok(missing);
  assert.ok(
    evaluateBundle(missing.build()).failures.some((failure) => failure.code === "missing_retry_evidence"),
  );
});

test("collect normalizes local SQL exports, probes, and tail logs, then verify succeeds", () => {
  withTempDir((dir) => {
    makeCaptureDir(dir);
    const result = collectBundle(dir, { provenance: undefined, label: undefined });
    assert.equal(result.summary.provenance, "synthetic");
    assert.equal(result.bundle.schema, "stage3b-observe/v1");
    assert.ok(Array.isArray(result.bundle.automation.tasks.history));
    assert.ok(result.bundle.automation.tasks.history.length > 0);
    assert.ok(Array.isArray(result.bundle.ingestion.load_history));
    assert.equal(result.bundle.ingestion.load_history.length, 3);
    assert.equal(result.bundle.ingestion.load_history[0].STATUS, "LOADED");
    assert.equal(result.bundle.p95.probes.length, 4);
    assert.equal(result.bundle.telemetry.tail.events, 2);
    assert.equal(result.bundle.telemetry.tail.logs.gc_completed, 1);
    assert.equal(result.bundle.telemetry.tail.logs.pipe_audit_deferred, 1);
    const report = evaluateBundle(result.bundle);
    assert.equal(report.verdict, "REHEARSAL_PASS", JSON.stringify(report.failures));

    const outBundle = join(dir, "collected.json");
    let stdout = "";
    let stderr = "";
    const code = main(
      ["collect", "--input", dir, "--out", outBundle],
      { stdout: { write: (s) => (stdout += s) }, stderr: { write: (s) => (stderr += s) } },
    );
    assert.equal(code, 0, stderr);
    assert.match(stdout, /"provenance":"synthetic"/);
    const summary = JSON.parse(stdout);
    assert.equal(summary.provenance, "synthetic");
    const verified = JSON.parse(readFileSync(outBundle, "utf8"));
    assert.equal(evaluateBundle(verified).verdict, "REHEARSAL_PASS");

    const reportPath = join(dir, "report.json");
    let verifyOut = "";
    const verifyCode = main(
      ["verify", "--bundle", outBundle, "--out", reportPath],
      { stdout: { write: (s) => (verifyOut += s) }, stderr: { write: () => {} } },
    );
    assert.equal(verifyCode, 0, verifyOut);
    const verifiedReport = JSON.parse(readFileSync(reportPath, "utf8"));
    assert.equal(verifiedReport.verdict, "REHEARSAL_PASS");
    assert.equal(verifiedReport.production_eligible, false);
    assert.equal(verifiedReport.evidence, "synthetic");
    assert.equal(verifiedReport.telemetry.events, 2);
    assert.equal(verifiedReport.telemetry.logs.gc_completed, 1);
    assert.equal(verifiedReport.telemetry.logs.pipe_audit_deferred, 1);
  });
});

test("collect accepts raw SHOW LIMITS results and Budget DO snapshots named by phase", () => {
  withTempDir((dir) => {
    const baseline = makeSyntheticBundle();
    const meta = {
      schema: baseline.schema,
      provenance: baseline.provenance,
      label: baseline.label,
      captured_at: baseline.captured_at,
      window: baseline.window,
      environment: baseline.environment,
    };
    writeFileSync(join(dir, "meta.json"), JSON.stringify(meta));
    writeFileSync(join(dir, "automation.json"), JSON.stringify(baseline.automation));
    writeFileSync(join(dir, "ingestion.json"), JSON.stringify(baseline.ingestion));
    writeFileSync(join(dir, "management.json"), JSON.stringify(baseline.management));
    writeFileSync(join(dir, "p95.json"), JSON.stringify(baseline.p95));
    const cost = structuredClone(baseline.cost);
    delete cost.limits;
    delete cost.budget;
    writeFileSync(join(dir, "cost.json"), JSON.stringify(cost));
    for (const snapshot of baseline.cost.limits) {
      const rows = Object.entries(snapshot.rows).map(([name, value]) => [name, value.limit, value.used, value.unit]);
      writeFileSync(
        join(dir, `limits-${snapshot.phase}.json`),
        JSON.stringify({ columns: ["name", "limit", "used", "unit"], rows }),
      );
    }
    for (const snapshot of baseline.cost.budget) {
      const { phase, at, ...status } = snapshot;
      void phase;
      void at;
      writeFileSync(join(dir, `budget-${snapshot.phase}.json`), JSON.stringify(status));
    }
    const collected = collectBundle(dir);
    assert.equal(collected.bundle.cost.limits.length, 2);
    assert.deepEqual(
      collected.bundle.cost.limits.map((snapshot) => snapshot.phase),
      ["start", "end"],
    );
    assert.equal(collected.bundle.cost.budget.length, 3);
    assert.deepEqual(
      collected.bundle.cost.budget.map((snapshot) => snapshot.phase),
      ["start", "after_stop", "end"],
    );
    const report = evaluateBundle(collected.bundle);
    assert.equal(report.verdict, "REHEARSAL_PASS", JSON.stringify(report.failures));
  });
});

test("collect refuses a provenance conflict instead of relabelling synthetic data", () => {
  withTempDir((dir) => {
    writeFileSync(
      join(dir, "meta.json"),
      JSON.stringify({
        schema: "stage3b-observe/v1",
        provenance: "synthetic",
        label: "conflict",
        window: { start: "2026-12-26T00:00:00.000Z", end: "2026-12-26T00:10:00.000Z" },
        captured_at: "2026-12-26T00:11:00.000Z",
      }),
    );
    assert.throws(() => collectBundle(dir, { provenance: "measured" }), /provenance conflict/);
  });
});

test("verify returns 1 for a failed bundle, 2 for usage errors, and never writes production state", () => {
  withTempDir((dir) => {
    const variant = makeFailureVariants().find((item) => item.name === "missing_cron_workflow");
    assert.ok(variant);
    const bundlePath = join(dir, "bad.json");
    const reportPath = join(dir, "bad-report.json");
    writeFileSync(bundlePath, JSON.stringify(variant.build()));
    const code = main(
      ["verify", "--bundle", bundlePath, "--out", reportPath],
      { stdout: { write: () => {} }, stderr: { write: () => {} } },
    );
    assert.equal(code, 1);
    const report = JSON.parse(readFileSync(reportPath, "utf8"));
    assert.equal(report.verdict, "FAIL");
    assert.equal(report.production_eligible, false);
    assert.ok(report.failures.some((failure) => failure.code === "missing_cron_slot"));

    let stderr = "";
    assert.equal(main(["verify"], { stdout: { write: () => {} }, stderr: { write: (s) => (stderr += s) } }), 2);
    assert.match(stderr, /usage:/);
    assert.equal(main(["bogus"], { stdout: { write: () => {} }, stderr: { write: () => {} } }), 2);
    assert.equal(
      main(["verify", "--bundle", join(dir, "missing.json")], { stdout: { write: () => {} }, stderr: { write: () => {} } }),
      2,
    );
  });
});

test("rehearse CLI covers baseline, measured-shaped fixture, and every synthetic failure case", () => {
  withTempDir((dir) => {
    const out = join(dir, "rehearsal.json");
    let stdout = "";
    const code = main(
      ["rehearse", "--out", out],
      { stdout: { write: (s) => (stdout += s) }, stderr: { write: () => {} } },
    );
    assert.equal(code, 0, stdout);
    const summary = JSON.parse(stdout);
    assert.equal(summary.passed, true);
    assert.deepEqual(summary.failed, []);
    const report = JSON.parse(readFileSync(out, "utf8"));
    assert.equal(report.evidence, "synthetic");
    assert.match(report.note, /Synthetic fixtures only/);
    assert.equal(report.total, 2 + makeFailureVariants().length);
    assert.equal(report.cases.find((item) => item.name === "synthetic_baseline").actual_verdict, "REHEARSAL_PASS");
    assert.equal(report.cases.find((item) => item.name === "synthetic_baseline").production_eligible, false);
    for (const item of report.cases) assert.equal(item.ok, true, item.name);

    const direct = rehearseObserve();
    assert.equal(direct.passed, true);
    assert.equal(direct.evidence, "synthetic");
  });
});
