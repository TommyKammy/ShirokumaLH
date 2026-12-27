import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { main } from "./cli.mjs";
import { runLocalDemo } from "./demo.mjs";
import {
  makeSimulatedInventory,
  makeSimulatedLedger,
  writeCaptureDirFromBundle,
} from "./fixtures.mjs";
import { preflightData, preflightPath } from "./preflight.mjs";
import {
  applyTeardown,
  createTeardownPlan,
  validateLedger,
  verifyTeardown,
} from "./teardown.mjs";
import {
  makeFailureVariants,
  makeMeasuredBundle,
  makeSyntheticBundle,
} from "../../scripts/stage3b-observe.fixtures.mjs";

function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), "observation-evidence-test-"));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function outputIo() {
  const io = {
    stdout: "",
    stderr: "",
    out: { write: (value) => (io.stdout += value) },
    err: { write: (value) => (io.stderr += value) },
  };
  return {
    stdout: io.out,
    stderr: io.err,
    get stdoutText() {
      return io.stdout;
    },
    get stderrText() {
      return io.stderr;
    },
  };
}

function makeSyntheticCapture(dir, mutate) {
  const bundle = makeSyntheticBundle();
  if (mutate) mutate(bundle);
  writeCaptureDirFromBundle(dir, bundle);
  return bundle;
}

function neutralMeasuredFixture() {
  const bundle = makeMeasuredBundle();
  delete bundle.notes;
  bundle.label = "isolated-24h-observation";
  return bundle;
}

function makeCleanMeasuredFixture() {
  const bundle = neutralMeasuredFixture();
  for (const probe of bundle.p95.probes) {
    probe.schema = "observation-probe/v1";
    probe.base = "https://probe.example";
    probe.formal = true;
    probe.qualification = "formal";
    probe.warmup = 100;
    probe.pairs = 1000;
    probe.provenance = "measured";
    probe.started_at = new Date(Date.parse(probe.at) - 20_000).toISOString();
    for (const result of probe.results) {
      if (Number(result.path) === 2) result.warmup = 100;
    }
  }
  return bundle;
}

test("preflight accepts the existing synthetic fixture only as a rehearsal, never production evidence", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const report = preflightPath(capture);
    assert.equal(report.verdict, "REHEARSAL_PASS");
    assert.equal(report.evidence, "synthetic");
    assert.equal(report.production_eligible, false);
    assert.equal(report.failures.length, 0);
    assert.equal(report.secret_scan.status, "PASS");
    assert.equal(report.observation_report.verdict, "REHEARSAL_PASS");
    assert.equal(report.checks.some((check) => check.id === "preflight.completeness"), true);
    assert.equal(report.checks.find((check) => check.id === "preflight.completeness").status, "PASS");
    assert.equal(report.checks.find((check) => check.id === "preflight.p95_conditions").status, "PASS");
  });
});

test("preflight rejects missing capture material with explicit failure codes", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    rmSync(join(capture, "management.json"));
    const report = preflightPath(capture);
    assert.equal(report.verdict, "FAIL");
    assert.equal(report.production_eligible, false);
    const codes = report.failures.map((item) => item.code);
    assert.ok(codes.includes("missing_capture:management"));
    assert.ok(codes.includes("missing_management"));
  });
});

test("preflight rejects a missing morning/evening four-condition probe", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    rmSync(join(capture, "probes", "4.json"));
    const report = preflightPath(capture);
    assert.equal(report.verdict, "FAIL");
    const codes = report.failures.map((item) => item.code);
    assert.ok(codes.includes("missing_p95_condition:night:load"));
    assert.ok(codes.includes("incomplete_p95_conditions"));
  });
});

test("preflight rejects secret contamination without echoing the secret", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const metaPath = join(capture, "meta.json");
    const meta = JSON.parse(readFileSync(metaPath, "utf8"));
    const secret = "super-secret-value-123456";
    meta.api_key = secret;
    writeFileSync(metaPath, JSON.stringify(meta));
    const report = preflightPath(capture);
    assert.equal(report.verdict, "FAIL");
    assert.ok(report.failures.some((item) => item.code === "secret_contamination"));
    assert.equal(JSON.stringify(report).includes(secret), false);
    assert.equal(report.label, null);
    assert.equal(report.observation_report, null);
    assert.equal(report.secret_scan.status, "FAIL");
    assert.equal(report.secret_scan.reason, "secret_contamination");
    assert.equal(Number.isInteger(report.secret_scan.count), true);
    assert.equal("findings" in report.secret_scan, false);
  });
});

test("preflight detects string and array secrets through the shared scanner without echoing values", () => {
  const cases = [
    {
      name: "raw bearer in notes string",
      mutate(bundle) {
        bundle.notes = "Bearer FAKE_SENTINEL_VALUE";
      },
    },
    {
      name: "sensitive key inside notes array",
      mutate(bundle) {
        bundle.notes = { token: ["FAKE_SENTINEL_VALUE"] };
      },
    },
    {
      name: "telemetry outcomes token string",
      mutate(bundle) {
        bundle.telemetry = { tail: { outcomes: { token: "FAKE_SENTINEL_VALUE" } } };
      },
    },
  ];
  for (const item of cases) {
    const bundle = makeSyntheticBundle();
    item.mutate(bundle);
    const report = preflightData(bundle);
    assert.equal(report.verdict, "FAIL", item.name);
    assert.ok(report.failures.some((entry) => entry.code === "secret_contamination"), item.name);
    assert.equal(JSON.stringify(report).includes("FAKE_SENTINEL_VALUE"), false, item.name);
    assert.equal(report.observation_report, null, item.name);
    assert.deepEqual(
      report.secret_scan,
      { status: "FAIL", reason: "secret_contamination", count: 1 },
      item.name,
    );
    assert.equal(report.label, null, item.name);
    assert.equal(report.window, null, item.name);
  }
});

test("fixed local fixture confirms measured success without network or real domains", () => {
  const fixture = makeCleanMeasuredFixture();
  assert.equal(fixture.p95.probes.every((probe) => new URL(probe.base).hostname.endsWith(".example")), true);
  const report = preflightData(fixture);
  assert.equal(report.verdict, "PASS", JSON.stringify(report.failures));
  assert.equal(report.evidence, "measured");
  assert.equal(report.production_eligible, true);
  assert.equal(report.failures.length, 0);
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    writeCaptureDirFromBundle(capture, makeCleanMeasuredFixture());
    const pathReport = preflightPath(capture, { expect: "measured", requireProduction: true });
    assert.equal(pathReport.verdict, "PASS", JSON.stringify(pathReport.failures));
    assert.equal(pathReport.production_eligible, true);
  });
});

test("preflight detects dedicated observation tokens and Access header names without echoing values", () => {
  const lhoToken = `lho.1700000000000.${"A".repeat(43)}`;
  const withLho = makeSyntheticBundle();
  withLho.label = lhoToken;
  const lhoReport = preflightData(withLho);
  assert.equal(lhoReport.verdict, "FAIL");
  assert.ok(lhoReport.failures.some((item) => item.code === "secret_contamination"));
  assert.equal(JSON.stringify(lhoReport).includes(lhoToken), false);
  assert.equal(lhoReport.observation_report, null);
  assert.deepEqual(lhoReport.secret_scan, { status: "FAIL", reason: "secret_contamination", count: 1 });

  const withHeader = makeSyntheticBundle();
  withHeader.notes = "CF-Access-Client-Secret: FAKE_ACCESS_SENTINEL";
  const headerReport = preflightData(withHeader);
  assert.equal(headerReport.verdict, "FAIL");
  assert.ok(headerReport.failures.some((item) => item.code === "secret_contamination"));
  const headerText = JSON.stringify(headerReport);
  assert.equal(headerText.includes("CF-Access-Client-Secret"), false);
  assert.equal(headerText.includes("FAKE_ACCESS_SENTINEL"), false);
  assert.equal(headerReport.secret_scan.status, "FAIL");
  assert.equal(headerReport.secret_scan.reason, "secret_contamination");
  assert.ok(headerReport.secret_scan.count >= 1);

  const withHeaderKey = makeSyntheticBundle();
  withHeaderKey.telemetry = {
    tail: { outcomes: { "CF-Access-Client-Secret": "FAKE_ACCESS_KEY_SENTINEL" } },
  };
  const headerKeyReport = preflightData(withHeaderKey);
  assert.equal(headerKeyReport.verdict, "FAIL");
  assert.equal(JSON.stringify(headerKeyReport).includes("FAKE_ACCESS_KEY_SENTINEL"), false);
  assert.equal(JSON.stringify(headerKeyReport).includes("CF-Access-Client-Secret"), false);

  const withProvenanceSecret = makeSyntheticBundle();
  withProvenanceSecret.provenance = "Bearer FAKE_PROVENANCE_SENTINEL";
  const provenanceReport = preflightData(withProvenanceSecret);
  assert.equal(provenanceReport.verdict, "FAIL");
  assert.ok(provenanceReport.failures.some((item) => item.code === "secret_contamination"));
  assert.equal(JSON.stringify(provenanceReport).includes("FAKE_PROVENANCE_SENTINEL"), false);
  assert.equal(provenanceReport.observation_report, null);
  assert.deepEqual(provenanceReport.secret_scan, { status: "FAIL", reason: "secret_contamination", count: 1 });
});

test("secret and symlink failures return fixed reasons before collect or evaluate", () => {
  withTempDir((dir) => {
    const secretOnly = join(dir, "secret-only");
    mkdirSync(secretOnly);
    writeFileSync(join(secretOnly, "leak.txt"), "Bearer EARLY_FAKE_SENTINEL");
    const secretReport = preflightPath(secretOnly);
    assert.equal(secretReport.verdict, "FAIL");
    assert.deepEqual(secretReport.failures.map((item) => item.code), ["secret_contamination"]);
    assert.equal(JSON.stringify(secretReport).includes("EARLY_FAKE_SENTINEL"), false);
    assert.equal(secretReport.observation_report, null);

    const linkedOnly = join(dir, "linked-only");
    mkdirSync(linkedOnly);
    const target = join(dir, "target.txt");
    writeFileSync(target, "Bearer LINK_TARGET_SENTINEL");
    symlinkSync(target, join(linkedOnly, "link.txt"));
    const linkReport = preflightPath(linkedOnly);
    assert.equal(linkReport.verdict, "FAIL");
    assert.deepEqual(linkReport.failures.map((item) => item.code), ["input_symlink_rejected"]);
    assert.equal(JSON.stringify(linkReport).includes("LINK_TARGET_SENTINEL"), false);
  });
});

test("CLI JSON parse errors do not echo input excerpts", () => {
  withTempDir((dir) => {
    const malformedBundle = join(dir, "bad-bundle.json");
    writeFileSync(malformedBundle, '{"x":"FAKE_PARSE_SENTINEL"');
    const io1 = outputIo();
    assert.equal(
      main(["preflight", "--bundle", malformedBundle], { stdout: io1.stdout, stderr: io1.stderr }),
      2,
    );
    assert.equal(io1.stdoutText.includes("FAKE_PARSE_SENTINEL"), false);
    assert.equal(io1.stderrText.includes("FAKE_PARSE_SENTINEL"), false);

    const malformedLedger = join(dir, "bad-ledger.json");
    writeFileSync(malformedLedger, '{"token":"FAKE_LEDGER_PARSE_SENTINEL"');
    const io2 = outputIo();
    assert.equal(
      main(["teardown-plan", "--ledger", malformedLedger], { stdout: io2.stdout, stderr: io2.stderr }),
      2,
    );
    assert.equal(io2.stdoutText.includes("FAKE_LEDGER_PARSE_SENTINEL"), false);
    assert.equal(io2.stderrText.includes("FAKE_LEDGER_PARSE_SENTINEL"), false);
  });
});

test("preflight rejects measured captures containing synthetic markers and accepts a clean measured shape", () => {
  const measuredFixture = makeMeasuredBundle();
  const confused = preflightData(measuredFixture);
  assert.equal(confused.verdict, "FAIL");
  assert.ok(confused.failures.some((item) => item.code === "measured_synthetic_confusion"));
  assert.equal(confused.production_eligible, false);

  const passed = preflightData(makeCleanMeasuredFixture());
  assert.equal(passed.verdict, "PASS", JSON.stringify(passed.failures));
  assert.equal(passed.evidence, "measured");
  assert.equal(passed.production_eligible, true);

  const syntheticMaskedAsMeasuredEnvironment = makeSyntheticBundle();
  syntheticMaskedAsMeasuredEnvironment.environment = {
    kind: "cloudflare-isolated",
    platform: "cloudflare",
    account_class: "workers-paid-isolated",
    isolated: true,
    warm_pool: 0,
  };
  const masked = preflightData(syntheticMaskedAsMeasuredEnvironment);
  assert.equal(masked.verdict, "FAIL");
  assert.ok(masked.failures.some((item) => item.code === "synthetic_measured_environment_conflict"));
});

test("preflight enforces fixed B-2 measured p95 conditions and never trusts input p95.criteria", () => {
  const tampered = neutralMeasuredFixture();
  tampered.p95.criteria = { alone_p95_ms: 999, load_p95_ms: 999, pairs: 50, load: 4, path: 2 };
  for (const probe of tampered.p95.probes) {
    probe.pairs = 50;
    probe.results[0].pairs = 50;
    probe.at = new Date(Date.parse(probe.at) + 40 * 24 * 60 * 60_000).toISOString();
    delete probe.warmup;
    delete probe.results[0].warmup;
    probe.formal = false;
  }
  const report = preflightData(tampered);
  assert.equal(report.verdict, "FAIL");
  assert.equal(report.production_eligible, false);
  const codes = report.failures.map((item) => item.code);
  assert.ok(codes.includes("p95_pairs_insufficient"));
  assert.ok(codes.includes("measured_probe_outside_window"));
  assert.ok(codes.includes("measured_warmup_insufficient"));
  assert.ok(codes.includes("measured_probe_not_formal"));
  assert.ok(codes.includes("measured_p95_base_not_production"));

  const mutations = [
    ["alone p95 threshold", "p95_alone_exceeded", (b) => {
      b.p95.criteria.alone_p95_ms = 1000;
      b.p95.probes[0].results[0].server.added_ms.p95 = 20.1;
    }],
    ["load p95 threshold", "p95_load_exceeded", (b) => {
      b.p95.criteria.load_p95_ms = 1000;
      b.p95.probes[1].results[0].server.added_ms.p95 = 50.1;
    }],
    ["pairs below 1000", "p95_pairs_insufficient", (b) => {
      b.p95.criteria.pairs = 10;
      b.p95.probes[0].pairs = 50;
      b.p95.probes[0].results[0].pairs = 50;
    }],
    ["probe date outside observation window", "measured_probe_outside_window", (b) => {
      b.p95.probes[0].at = new Date(Date.parse(b.p95.probes[0].at) + 40 * 24 * 60 * 60_000).toISOString();
    }],
    ["warmup missing", "measured_warmup_insufficient", (b) => {
      delete b.p95.probes[0].warmup;
      delete b.p95.probes[0].results[0].warmup;
    }],
    ["warmup below 100", "measured_warmup_insufficient", (b) => {
      b.p95.probes[0].warmup = 50;
      b.p95.probes[0].results[0].warmup = 50;
    }],
    ["formal false", "measured_probe_not_formal", (b) => {
      b.p95.probes[0].formal = false;
    }],
    ["reserved invalid TLD", "measured_p95_base_not_production", (b) => {
      b.p95.probes[0].base = "https://observe.example.invalid";
    }],
    ["wrong path", "missing_path2_result", (b) => {
      b.p95.probes[0].results[0].path = 1;
    }],
    ["load not 0 or 8", "load_concurrency_mismatch", (b) => {
      b.p95.probes[1].load = 4;
    }],
  ];
  for (const [name, code, mutate] of mutations) {
    const bundle = makeCleanMeasuredFixture();
    mutate(bundle);
    const mutated = preflightData(bundle);
    assert.equal(mutated.verdict, "FAIL", name);
    assert.equal(mutated.production_eligible, false, name);
    assert.ok(mutated.failures.some((item) => item.code === code), `${name}: ${mutated.failures.map((f) => f.code).join(",")}`);
  }
});

test("measured probes require started_at and at within the window, ordered, and in the same JST hour/day", () => {
  const cases = [
    {
      name: "started_at missing",
      code: "missing_probe_started_at",
      mutate(bundle) {
        delete bundle.p95.probes[0].started_at;
      },
    },
    {
      name: "at missing",
      code: "missing_probe_time",
      mutate(bundle) {
        delete bundle.p95.probes[0].at;
      },
    },
    {
      name: "both timestamps missing",
      codes: ["missing_probe_started_at", "missing_probe_time"],
      mutate(bundle) {
        delete bundle.p95.probes[0].started_at;
        delete bundle.p95.probes[0].at;
      },
    },
    {
      name: "started_at after at",
      code: "invalid_probe_time_order",
      mutate(bundle) {
        bundle.p95.probes[0].started_at = new Date(Date.parse(bundle.p95.probes[0].at) + 1000).toISOString();
      },
    },
    {
      name: "started_at outside observation window",
      code: "measured_probe_started_outside_window",
      mutate(bundle) {
        bundle.p95.probes[0].started_at = new Date(Date.parse(bundle.window.start) - 1000).toISOString();
      },
    },
    {
      name: "at outside observation window",
      code: "measured_probe_outside_window",
      mutate(bundle) {
        bundle.p95.probes[0].started_at = new Date(Date.parse(bundle.window.start) + 1000).toISOString();
        bundle.p95.probes[0].at = new Date(Date.parse(bundle.window.end) + 1000).toISOString();
      },
    },
    {
      name: "timestamps cross JST hour",
      code: "probe_time_window_mismatch",
      mutate(bundle) {
        const at = Date.parse(bundle.p95.probes[0].at);
        bundle.p95.probes[0].started_at = new Date(at - 20 * 60_000).toISOString();
      },
    },
    {
      name: "timestamps cross JST date",
      code: "probe_time_window_mismatch",
      mutate(bundle) {
        const night = bundle.p95.probes[2];
        night.started_at = "2026-12-26T14:55:00.000Z"; // 23:55 JST Dec 26
        night.at = "2026-12-26T15:15:00.000Z"; // 00:15 JST Dec 27
      },
    },
    {
      name: "started_at outside JST hour",
      code: "probe_started_outside_jst_window",
      mutate(bundle) {
        const at = Date.parse(bundle.p95.probes[0].at);
        bundle.p95.probes[0].started_at = new Date(at - 20 * 60_000).toISOString();
      },
    },
  ];
  for (const item of cases) {
    const bundle = makeCleanMeasuredFixture();
    item.mutate(bundle);
    const report = preflightData(bundle);
    assert.equal(report.verdict, "FAIL", item.name);
    assert.equal(report.production_eligible, false, item.name);
    const codes = report.failures.map((entry) => entry.code);
    for (const expected of item.codes ?? [item.code]) {
      assert.ok(codes.includes(expected), `${item.name}: expected ${expected}, got ${codes.join(",")}`);
    }
  }
});

test("measured rejects synthetic probe provenance, mismatched probe origins, and invalid colo values", () => {
  const syntheticProbe = makeCleanMeasuredFixture();
  syntheticProbe.p95.probes[0].provenance = "synthetic";
  const provenanceReport = preflightData(syntheticProbe);
  assert.equal(provenanceReport.verdict, "FAIL");
  assert.ok(provenanceReport.failures.some((item) => item.code === "measured_probe_provenance_invalid"));

  const mixedOrigin = makeCleanMeasuredFixture();
  mixedOrigin.p95.probes[1].base = "https://other-probe.example";
  const originReport = preflightData(mixedOrigin);
  assert.equal(originReport.verdict, "FAIL");
  assert.ok(originReport.failures.some((item) => item.code === "measured_probe_origin_mismatch"));

  for (const field of ["account", "gate"]) {
    const unknownColo = makeCleanMeasuredFixture();
    unknownColo.p95.probes[0].placement[field].colo = "unknown";
    const coloReport = preflightData(unknownColo);
    assert.equal(coloReport.verdict, "FAIL", field);
    assert.ok(coloReport.failures.some((item) => item.code === "invalid_placement_colo"), field);
  }
});

test("preflight rejects provenance mismatches/conflicts and --expect never fills missing provenance", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const expectation = preflightPath(capture, { expect: "measured" });
    assert.equal(expectation.verdict, "FAIL");
    assert.ok(expectation.failures.some((item) => item.code === "provenance_mismatch"));

    const production = preflightPath(capture, { requireProduction: true });
    assert.equal(production.verdict, "FAIL");
    assert.ok(production.failures.some((item) => item.code === "synthetic_not_production_evidence"));

    writeFileSync(
      join(capture, "bundle.json"),
      JSON.stringify({ schema: "stage3b-observe/v1", provenance: "measured" }),
    );
    const conflict = preflightPath(capture);
    assert.equal(conflict.verdict, "FAIL");
    assert.ok(conflict.failures.some((item) => item.code === "provenance_conflict"));

    const empty = join(dir, "empty");
    mkdirSync(empty);
    const missing = preflightPath(empty, { expect: "synthetic" });
    assert.equal(missing.verdict, "FAIL");
    assert.ok(missing.failures.some((item) => item.code === "missing_provenance"));
  });
});

test("preflight scans hidden and unknown files, rejects symlinks, and hides secret details", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    writeFileSync(join(capture, ".hidden.txt"), "Bearer HIDDEN_FAKE_SENTINEL_VALUE");
    writeFileSync(join(capture, "unknown-extra.dat"), JSON.stringify({ token: ["UNKNOWN_FAKE_SENTINEL_VALUE"] }));
    const report = preflightPath(capture);
    assert.equal(report.verdict, "FAIL");
    assert.ok(report.failures.some((item) => item.code === "secret_contamination"));
    const serialized = JSON.stringify(report);
    assert.equal(serialized.includes("HIDDEN_FAKE_SENTINEL_VALUE"), false);
    assert.equal(serialized.includes("UNKNOWN_FAKE_SENTINEL_VALUE"), false);
    assert.equal(report.secret_scan.count, 2);
    assert.deepEqual(report.secret_scan, { status: "FAIL", reason: "secret_contamination", count: 2 });
  });

  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const target = join(dir, "outside.txt");
    writeFileSync(target, "Bearer OUTSIDE_FAKE_SENTINEL_VALUE");
    symlinkSync(target, join(capture, "linked-extra.txt"));
    const report = preflightPath(capture);
    assert.equal(report.verdict, "FAIL");
    assert.ok(report.failures.some((item) => item.code === "input_symlink_rejected"));
    assert.equal(JSON.stringify(report).includes("OUTSIDE_FAKE_SENTINEL_VALUE"), false);
  });

  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const link = join(dir, "capture-link");
    symlinkSync(capture, link);
    const report = preflightPath(link);
    assert.equal(report.verdict, "FAIL");
    assert.ok(report.failures.some((item) => item.code === "input_symlink_rejected"));
  });
});

test("preflight keeps every existing failure variant failing with its original code", () => {
  const variants = makeFailureVariants();
  assert.ok(variants.length >= 60);
  for (const variant of variants) {
    const report = preflightData(variant.build());
    const codes = report.failures.map((item) => item.code);
    assert.equal(report.verdict, "FAIL", variant.name);
    assert.equal(report.production_eligible, false, variant.name);
    assert.ok(
      codes.some((code) => code === variant.expectedFailure || code.startsWith(`${variant.expectedFailure}:`)),
      `${variant.name}: expected ${variant.expectedFailure}, got ${codes.join(", ")}`,
    );
  }
});

test("preflight CLI returns 0 for synthetic rehearsal, 1 for failure, 2 for usage", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const io1 = outputIo();
    const out = join(dir, "report.json");
    const code = main(["preflight", "--input", capture, "--out", out], { stdout: io1.stdout, stderr: io1.stderr });
    assert.equal(code, 0, io1.stderrText);
    const report = JSON.parse(readFileSync(out, "utf8"));
    assert.equal(report.verdict, "REHEARSAL_PASS");
    assert.equal(report.production_eligible, false);

    rmSync(join(capture, "management.json"));
    const io2 = outputIo();
    assert.equal(main(["preflight", "--input", capture], { stdout: io2.stdout, stderr: io2.stderr }), 1);
    assert.match(io2.stdoutText, /"verdict": "FAIL"/);

    const io3 = outputIo();
    assert.equal(main(["preflight"], { stdout: io3.stdout, stderr: io3.stderr }), 2);
    assert.match(io3.stderrText, /usage/);
  });
});

test("teardown plan is deterministic, covers both dedicated environments and all 12 categories, and excludes shared resources", () => {
  const ledger = makeSimulatedLedger();
  const first = createTeardownPlan(ledger);
  const second = createTeardownPlan(structuredClone(ledger));
  assert.equal(first.ok, true);
  assert.equal(first.plan.actions.length, 24);
  assert.equal(first.plan.shared_resources.length, 2);
  assert.equal(first.plan.plan_digest, second.plan.plan_digest);
  assert.deepEqual(first.plan.actions, second.plan.actions);
  const actionIds = new Set(first.plan.actions.map((item) => item.id));
  assert.equal(actionIds.has("shared-existing-worker"), false);
  assert.equal(actionIds.has("shared-existing-token"), false);
  assert.equal(actionIds.has("sim-source-durable_objects"), true);
  assert.equal(actionIds.has("sim-source-pipeline_streams"), true);
  assert.equal(actionIds.has("sim-source-pipeline_sinks"), true);
  assert.equal(actionIds.has("sim-source-audit_destinations"), true);
  assert.equal(actionIds.has("sim-source-scheduled_processes"), true);
  assert.ok(first.plan.actions.filter((item) => item.action === "revoke").length === 2);
  assert.ok(first.plan.actions.filter((item) => item.action === "delete").length === 22);
});

test("teardown ledger requires DO, Pipeline stream/sink, audit destination, and scheduled process categories", () => {
  const ledger = makeSimulatedLedger();
  const oldKinds = new Set(["worker", "workflows", "d1", "r2_buckets", "container_app", "pipelines", "tokens"]);
  ledger.resources = ledger.resources.filter((resource) => oldKinds.has(resource.kind));
  const result = createTeardownPlan(ledger);
  assert.equal(result.ok, false);
  const codes = result.failures.map((item) => item.code);
  for (const kind of [
    "durable_objects",
    "pipeline_streams",
    "pipeline_sinks",
    "audit_destinations",
    "scheduled_processes",
  ]) {
    assert.ok(codes.includes(`missing_ledger_resource_kind:source:${kind}`), kind);
    assert.ok(codes.includes(`missing_ledger_resource_kind:restore:${kind}`), kind);
  }
});

test("teardown accepts documented kind aliases such as do for Durable Objects", () => {
  const ledger = makeSimulatedLedger();
  for (const resource of ledger.resources) {
    if (resource.kind === "durable_objects") resource.kind = "do";
  }
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger);
  assert.equal(plan.ok, true, JSON.stringify(plan.failures));
  const result = applyTeardown({ ledger, plan: plan.plan, inventory });
  assert.equal(result.verdict, "PASS", JSON.stringify(result.failures));
  assert.equal(result.checked_resources.includes("durable_objects"), true);
});

test("teardown apply simulates deletion, token revocation, re-listing, and shared preservation", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const before = JSON.stringify(inventory);
  const plan = createTeardownPlan(ledger).plan;
  const result = applyTeardown({ ledger, plan, inventory });
  assert.equal(result.verdict, "PASS", JSON.stringify(result.failures));
  assert.equal(result.simulated, true);
  assert.equal(result.halted, false);
  assert.equal(result.tokens_revoked, true);
  assert.equal(result.shared_resources_preserved, true);
  assert.equal(result.residual_resources.length, 0);
  assert.equal(result.actions_applied.length, 24);
  assert.equal(JSON.stringify(inventory), before, "input inventory must not be mutated");
  const afterIds = new Set(result.after_inventory.resources.map((item) => item.id));
  assert.equal(afterIds.has("sim-source-worker"), false);
  assert.equal(afterIds.has("sim-source-durable_objects"), false);
  assert.equal(afterIds.has("sim-restore-tokens"), true);
  const afterToken = result.after_inventory.resources.find((item) => item.id === "sim-restore-tokens");
  assert.equal(afterToken.active, false);
  assert.equal(afterToken.revoked, true);
  assert.equal(afterIds.has("shared-existing-worker"), true);
  assert.equal(afterIds.has("shared-existing-token"), true);
  const afterSharedToken = result.after_inventory.resources.find((item) => item.id === "shared-existing-token");
  assert.equal(afterSharedToken.active, true);

  const verify = verifyTeardown({
    ledger,
    plan,
    inventory: result.after_inventory,
    beforeInventory: inventory,
  });
  assert.equal(verify.verdict, "PASS", JSON.stringify(verify.failures));
  assert.equal(verify.checked_resources.length, 12);
  assert.equal(verify.checked_resources.includes("audit_destinations"), true);
  assert.equal(verify.checked_resources.includes("scheduled_processes"), true);
  assert.equal(verify.tokens_revoked, true);
  assert.equal(verify.shared_resources_preserved, true);
  assert.equal(verify.residual_resources.length, 0);
});

test("teardown rerun is idempotent and changes nothing", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger).plan;
  const first = applyTeardown({ ledger, plan, inventory });
  const firstAfter = JSON.stringify(first.after_inventory);
  const rerun = applyTeardown({ ledger, plan, inventory: first.after_inventory });
  assert.equal(rerun.verdict, "PASS", JSON.stringify(rerun.failures));
  assert.equal(rerun.already_clean, true);
  assert.equal(rerun.actions_applied.length, 0);
  assert.ok(rerun.skipped.some((item) => item.reason === "already_revoked"));
  assert.equal(JSON.stringify(rerun.after_inventory), firstAfter);
  const verify = verifyTeardown({ ledger, plan, inventory: rerun.after_inventory });
  assert.equal(verify.verdict, "PASS");
});

test("teardown safely halts before mutation for out-of-ledger resources and ID mismatches", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger).plan;

  const extra = structuredClone(inventory);
  extra.resources.push({ id: "rogue-worker", kind: "worker", environment: "source", name: "rogue", simulated: true });
  const extraResult = applyTeardown({ ledger, plan, inventory: extra });
  assert.equal(extraResult.verdict, "HALTED");
  assert.equal(extraResult.halted, true);
  assert.equal(extraResult.actions_applied.length, 0);
  assert.equal(extraResult.after_inventory, null);
  assert.ok(extraResult.failures.some((item) => item.code === "unledgered_resource"));
  assert.equal(extra.resources.some((item) => item.id === "rogue-worker"), true);

  const mismatch = structuredClone(inventory);
  const item = mismatch.resources.find((entry) => entry.id === "sim-source-worker");
  item.kind = "d1";
  const mismatchResult = applyTeardown({ ledger, plan, inventory: mismatch });
  assert.equal(mismatchResult.verdict, "HALTED");
  assert.equal(mismatchResult.actions_applied.length, 0);
  assert.ok(mismatchResult.failures.some((entry) => entry.code === "resource_identity_mismatch"));

  const environmentMismatch = structuredClone(inventory);
  environmentMismatch.resources.find((entry) => entry.id === "sim-restore-d1").environment = "source";
  const envResult = applyTeardown({ ledger, plan, inventory: environmentMismatch });
  assert.equal(envResult.verdict, "HALTED");
  assert.ok(envResult.failures.some((entry) => entry.code === "resource_identity_mismatch"));

  const duplicate = structuredClone(inventory);
  duplicate.resources.push(structuredClone(duplicate.resources[0]));
  const duplicateResult = applyTeardown({ ledger, plan, inventory: duplicate });
  assert.equal(duplicateResult.verdict, "HALTED");
  assert.ok(duplicateResult.failures.some((entry) => entry.code === "duplicate_inventory_id"));
});

test("teardown stops for missing names, protected flags, and missing or contradictory token evidence", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger).plan;

  const missingName = structuredClone(inventory);
  delete missingName.resources.find((item) => item.id === "sim-source-worker").name;
  const missingNameResult = applyTeardown({ ledger, plan, inventory: missingName });
  assert.equal(missingNameResult.verdict, "HALTED");
  assert.ok(missingNameResult.failures.some((item) => item.code === "resource_name_missing"));

  const sharedMissingName = structuredClone(inventory);
  delete sharedMissingName.resources.find((item) => item.id === "shared-existing-worker").name;
  const sharedMissingNameResult = applyTeardown({ ledger, plan, inventory: sharedMissingName });
  assert.equal(sharedMissingNameResult.verdict, "HALTED");
  assert.ok(sharedMissingNameResult.failures.some((item) => item.code === "resource_name_missing"));

  const protectedInventory = structuredClone(inventory);
  protectedInventory.resources.find((item) => item.id === "sim-source-worker").protected = true;
  const protectedResult = applyTeardown({ ledger, plan, inventory: protectedInventory });
  assert.equal(protectedResult.verdict, "HALTED");
  assert.ok(protectedResult.failures.some((item) => item.code === "protected_flag_not_allowed"));

  const protectedLedger = makeSimulatedLedger();
  protectedLedger.resources[0].protected = true;
  const protectedPlan = createTeardownPlan(protectedLedger);
  assert.equal(protectedPlan.ok, false);
  assert.ok(protectedPlan.failures.some((item) => item.code === "protected_flag_not_allowed"));

  const missingTokens = structuredClone(inventory);
  missingTokens.resources = missingTokens.resources.filter(
    (item) => item.id !== "sim-source-tokens" && item.id !== "sim-restore-tokens",
  );
  const missingTokensResult = applyTeardown({ ledger, plan, inventory: missingTokens });
  assert.equal(missingTokensResult.verdict, "HALTED");
  assert.ok(missingTokensResult.failures.some((item) => item.code === "missing_revocation_evidence"));

  const bareInactive = structuredClone(inventory);
  const bareToken = bareInactive.resources.find((item) => item.id === "sim-source-tokens");
  bareToken.active = false;
  delete bareToken.revoked;
  const bareInactiveResult = applyTeardown({ ledger, plan, inventory: bareInactive });
  assert.equal(bareInactiveResult.verdict, "HALTED");
  assert.ok(bareInactiveResult.failures.some((item) => item.code === "missing_revocation_evidence"));

  const contradictory = structuredClone(inventory);
  const contradictoryToken = contradictory.resources.find((item) => item.id === "sim-source-tokens");
  contradictoryToken.active = false;
  contradictoryToken.revoked = false;
  const contradictoryResult = applyTeardown({ ledger, plan, inventory: contradictory });
  assert.equal(contradictoryResult.verdict, "HALTED");
  assert.ok(contradictoryResult.failures.some((item) => item.code === "token_state_contradiction"));
});

test("teardown plan rejects shared resources in dedicated entries and plan tampering", () => {
  const ledger = makeSimulatedLedger();
  ledger.resources[0].shared = true;
  const invalid = createTeardownPlan(ledger);
  assert.equal(invalid.ok, false);
  assert.equal(invalid.verdict, "HALTED");
  assert.ok(invalid.failures.some((item) => item.code.startsWith("shared_resource_in_ledger_resources")));

  const validLedger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(validLedger);
  const plan = createTeardownPlan(validLedger).plan;
  const tampered = structuredClone(plan);
  tampered.actions[0].id = "unexpected-id";
  const tamperedResult = applyTeardown({ ledger: validLedger, plan: tampered, inventory });
  assert.equal(tamperedResult.verdict, "HALTED");
  assert.ok(tamperedResult.failures.some((item) => item.code === "plan_digest_mismatch"));

  const changedLedger = makeSimulatedLedger();
  changedLedger.resources[0].name = "renamed-resource";
  const changedResult = applyTeardown({ ledger: changedLedger, plan, inventory });
  assert.equal(changedResult.verdict, "HALTED");
  assert.ok(changedResult.failures.some((item) => item.code === "plan_ledger_mismatch"));
});

test("teardown verify detects residual resources, unrecovered tokens, and shared resource changes", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger).plan;
  const applied = applyTeardown({ ledger, plan, inventory });

  const leftover = structuredClone(applied.after_inventory);
  leftover.resources.push(structuredClone(inventory.resources.find((item) => item.id === "sim-source-worker")));
  const residual = verifyTeardown({ ledger, plan, inventory: leftover, beforeInventory: inventory });
  assert.equal(residual.verdict, "FAIL");
  assert.ok(residual.residual_resources.includes("sim-source-worker"));
  assert.ok(residual.failures.some((item) => item.code === "residual_resources"));

  const activeToken = structuredClone(applied.after_inventory);
  const token = activeToken.resources.find((item) => item.id === "sim-source-tokens");
  token.active = true;
  token.revoked = false;
  const tokenResult = verifyTeardown({ ledger, plan, inventory: activeToken, beforeInventory: inventory });
  assert.equal(tokenResult.verdict, "FAIL");
  assert.equal(tokenResult.tokens_revoked, false);
  assert.ok(tokenResult.failures.some((item) => item.code === "tokens_not_revoked"));
  assert.ok(tokenResult.residual_resources.includes("sim-source-tokens"));

  const missingTokens = structuredClone(applied.after_inventory);
  missingTokens.resources = missingTokens.resources.filter((item) => item.id !== "sim-source-tokens");
  const missingTokenResult = verifyTeardown({ ledger, plan, inventory: missingTokens, beforeInventory: inventory });
  assert.equal(missingTokenResult.verdict, "FAIL");
  assert.equal(missingTokenResult.tokens_revoked, false);
  assert.ok(missingTokenResult.failures.some((item) => item.code === "missing_revocation_evidence"));
  assert.ok(missingTokenResult.failures.some((item) => item.code === "tokens_not_revoked"));

  const activeFalseOnly = structuredClone(applied.after_inventory);
  const bareToken = activeFalseOnly.resources.find((item) => item.id === "sim-source-tokens");
  bareToken.active = false;
  delete bareToken.revoked;
  const bareResult = verifyTeardown({ ledger, plan, inventory: activeFalseOnly, beforeInventory: inventory });
  assert.equal(bareResult.verdict, "FAIL");
  assert.equal(bareResult.tokens_revoked, false);
  assert.ok(bareResult.failures.some((item) => item.code === "missing_revocation_evidence"));

  const revokedFalseOnly = structuredClone(applied.after_inventory);
  const notRevokedToken = revokedFalseOnly.resources.find((item) => item.id === "sim-source-tokens");
  delete notRevokedToken.active;
  notRevokedToken.revoked = false;
  const notRevokedResult = verifyTeardown({ ledger, plan, inventory: revokedFalseOnly, beforeInventory: inventory });
  assert.equal(notRevokedResult.verdict, "FAIL");
  assert.equal(notRevokedResult.tokens_revoked, false);
  assert.ok(notRevokedResult.failures.some((item) => item.code === "tokens_not_revoked"));

  const contradictory = structuredClone(applied.after_inventory);
  const contradictoryToken = contradictory.resources.find((item) => item.id === "sim-source-tokens");
  contradictoryToken.active = false;
  contradictoryToken.revoked = false;
  const contradictoryResult = verifyTeardown({ ledger, plan, inventory: contradictory, beforeInventory: inventory });
  assert.equal(contradictoryResult.verdict, "FAIL");
  assert.ok(contradictoryResult.failures.some((item) => item.code === "token_state_contradiction"));

  const missingShared = structuredClone(applied.after_inventory);
  missingShared.resources = missingShared.resources.filter((item) => item.id !== "shared-existing-worker");
  const missingResult = verifyTeardown({ ledger, plan, inventory: missingShared, beforeInventory: inventory });
  assert.equal(missingResult.verdict, "FAIL");
  assert.ok(missingResult.failures.some((item) => item.code === "shared_resource_missing"));

  const modifiedShared = structuredClone(applied.after_inventory);
  modifiedShared.resources.find((item) => item.id === "shared-existing-worker").name = "changed";
  const modifiedResult = verifyTeardown({ ledger, plan, inventory: modifiedShared, beforeInventory: inventory });
  assert.equal(modifiedResult.verdict, "FAIL");
  assert.equal(modifiedResult.shared_resources_preserved, false);
  assert.ok(modifiedResult.failures.some((item) => item.code === "shared_resource_modified"));
});

test("teardown verify validates the before snapshot and refuses missing shared entries", () => {
  const ledger = makeSimulatedLedger();
  const inventory = makeSimulatedInventory(ledger);
  const plan = createTeardownPlan(ledger).plan;
  const applied = applyTeardown({ ledger, plan, inventory });

  const emptyBefore = structuredClone(inventory);
  emptyBefore.resources = [];
  const emptyResult = verifyTeardown({
    ledger,
    plan,
    inventory: applied.after_inventory,
    beforeInventory: emptyBefore,
  });
  assert.equal(emptyResult.verdict, "FAIL");
  assert.equal(emptyResult.shared_resources_preserved, false);
  assert.ok(emptyResult.failures.some((item) => item.code === "shared_resource_missing"));
  assert.ok(emptyResult.failures.some((item) => item.code === "missing_revocation_evidence"));

  const invalidBefore = { schema: "wrong", resources: "not-an-array" };
  const invalidResult = verifyTeardown({
    ledger,
    plan,
    inventory: applied.after_inventory,
    beforeInventory: invalidBefore,
  });
  assert.equal(invalidResult.verdict, "FAIL");
  assert.equal(invalidResult.shared_resources_preserved, false);
  assert.ok(invalidResult.failures.some((item) => item.code === "invalid_inventory_schema"));
  assert.ok(invalidResult.failures.some((item) => item.code === "invalid_inventory_resources"));

  const missingSharedBefore = structuredClone(inventory);
  missingSharedBefore.resources = missingSharedBefore.resources.filter(
    (item) => item.id !== "shared-existing-worker",
  );
  const missingSharedResult = verifyTeardown({
    ledger,
    plan,
    inventory: applied.after_inventory,
    beforeInventory: missingSharedBefore,
  });
  assert.equal(missingSharedResult.verdict, "FAIL");
  assert.equal(missingSharedResult.shared_resources_preserved, false);
  assert.ok(missingSharedResult.failures.some((item) => item.code === "shared_resource_missing"));

  const outOfLedgerBefore = structuredClone(inventory);
  outOfLedgerBefore.resources.push({
    id: "before-rogue",
    kind: "worker",
    environment: "source",
    name: "rogue",
    simulated: true,
  });
  const rogueResult = verifyTeardown({
    ledger,
    plan,
    inventory: applied.after_inventory,
    beforeInventory: outOfLedgerBefore,
  });
  assert.equal(rogueResult.verdict, "FAIL");
  assert.equal(rogueResult.shared_resources_preserved, false);
  assert.ok(rogueResult.failures.some((item) => item.code === "unledgered_resource"));
});

test("teardown ledger rejects non-simulated resources and non-dedicated environments", () => {
  const ledger = makeSimulatedLedger();
  ledger.resources[0].simulated = false;
  ledger.environments.restore.dedicated = false;
  const validation = validateLedger(ledger);
  assert.equal(validation.valid, false);
  const codes = validation.failures.map((item) => item.code);
  assert.ok(codes.some((code) => code.startsWith("ledger_resource_not_simulated")));
  assert.ok(codes.includes("ledger_environment_not_dedicated:restore"));
});

test("teardown CLI writes plan, after inventory, verify result, and halts without writing after state", () => {
  withTempDir((dir) => {
    const ledger = makeSimulatedLedger();
    const inventory = makeSimulatedInventory(ledger);
    const ledgerPath = join(dir, "ledger.json");
    const inventoryPath = join(dir, "inventory.json");
    const planPath = join(dir, "plan.json");
    const afterPath = join(dir, "after.json");
    const applyPath = join(dir, "apply.json");
    const verifyPath = join(dir, "verify.json");
    writeFileSync(ledgerPath, JSON.stringify(ledger));
    writeFileSync(inventoryPath, JSON.stringify(inventory));

    let io = outputIo();
    assert.equal(main(["teardown-plan", "--ledger", ledgerPath, "--out", planPath], { stdout: io.stdout, stderr: io.stderr }), 0, io.stderrText);
    io = outputIo();
    assert.equal(
      main(
        ["teardown-apply", "--ledger", ledgerPath, "--plan", planPath, "--inventory", inventoryPath, "--after", afterPath, "--out", applyPath],
        { stdout: io.stdout, stderr: io.stderr },
      ),
      0,
      io.stderrText,
    );
    assert.equal(existsSync(afterPath), true);
    assert.equal(JSON.parse(readFileSync(applyPath, "utf8")).verdict, "PASS");
    io = outputIo();
    assert.equal(
      main(
        ["teardown-verify", "--ledger", ledgerPath, "--plan", planPath, "--inventory", afterPath, "--before", inventoryPath, "--out", verifyPath],
        { stdout: io.stdout, stderr: io.stderr },
      ),
      0,
      io.stderrText,
    );
    assert.equal(JSON.parse(readFileSync(verifyPath, "utf8")).verdict, "PASS");

    const unsafePath = join(dir, "unsafe.json");
    const unsafeAfter = join(dir, "unsafe-after.json");
    const unsafe = structuredClone(inventory);
    unsafe.resources.push({ id: "outside", kind: "d1", environment: "source", name: "outside", simulated: true });
    writeFileSync(unsafePath, JSON.stringify(unsafe));
    io = outputIo();
    assert.equal(
      main(
        ["teardown-apply", "--ledger", ledgerPath, "--plan", planPath, "--inventory", unsafePath, "--after", unsafeAfter],
        { stdout: io.stdout, stderr: io.stderr },
      ),
      1,
    );
    assert.equal(existsSync(unsafeAfter), false);
    assert.match(io.stdoutText, /"HALTED"/);

    io = outputIo();
    assert.equal(main(["teardown-plan"], { stdout: io.stdout, stderr: io.stderr }), 2);
  });
});

test("local demo uses existing observation fixtures and simulated teardown end to end", () => {
  withTempDir((dir) => {
    const summary = runLocalDemo(dir);
    assert.equal(summary.passed, true, JSON.stringify(summary.checks));
    assert.equal(summary.simulated, true);
    assert.equal(summary.checks.preflight_synthetic_rehearsal, true);
    assert.equal(summary.checks.measured_fixture_rejected_as_confused, true);
    assert.equal(summary.checks.teardown_unledgered_halted, true);
    assert.equal(existsSync(join(dir, "demo-summary.json")), true);
    assert.equal(existsSync(join(dir, "preflight-synthetic.json")), true);
    assert.equal(existsSync(join(dir, "teardown-verify.json")), true);
    const io = outputIo();
    assert.equal(main(["demo"], { stdout: io.stdout, stderr: io.stderr }), 0, io.stderrText);
    assert.match(io.stdoutText, /"passed": true/);
  });
});

test("JSONL checks whole compact and multiline records and rejects incomplete input", () => {
  withTempDir((dir) => {
    const capture = join(dir, "capture");
    makeSyntheticCapture(capture);
    const file = join(capture, "extra.jsonl");
    const clean = JSON.stringify({ rows: [{ text: 'braces } [ and "quotes"' }] }, null, 2);
    writeFileSync(file, [clean, "", clean].join("\r\n"));
    assert.equal(preflightPath(capture).secret_scan.status, "PASS");
    const value = { nested: [{ cookie: "FAKE_JSONL_SENTINEL" }] };
    for (const record of [JSON.stringify(value), JSON.stringify(value, null, 2), '{"unfinished":']) {
      writeFileSync(file, [clean, record, clean].join("\r\n"));
      const result = preflightPath(capture);
      assert.equal(result.verdict, "FAIL");
      assert.equal(result.secret_scan.status, "FAIL");
      assert.equal(JSON.stringify(result).includes("FAKE_JSONL_SENTINEL"), false);
    }
  });
});
