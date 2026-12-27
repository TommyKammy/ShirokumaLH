// Local synthetic demo using existing stage3b-observe fixtures.
// Writes only under the caller-provided output directory (or a temp directory).
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import {
  makeFailureVariants,
  makeMeasuredBundle,
  makeSyntheticBundle,
} from "../../scripts/stage3b-observe.fixtures.mjs";
import { writeCaptureDirFromBundle, makeSimulatedInventory, makeSimulatedLedger } from "./fixtures.mjs";
import { preflightData, preflightPath } from "./preflight.mjs";
import {
  RESULT_SCHEMA,
  applyTeardown,
  createTeardownPlan,
  verifyTeardown,
} from "./teardown.mjs";

function writeJson(path, value) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, `${JSON.stringify(value, null, 2)}\n`);
}

export function runLocalDemo(outputDir) {
  const tempDir = outputDir === undefined ? mkdtempSync(join(tmpdir(), "observation-evidence-demo-")) : null;
  const dir = outputDir === undefined ? tempDir : resolve(outputDir);
  mkdirSync(dir, { recursive: true });
  try {
    const syntheticBundle = makeSyntheticBundle();
    const captureDir = join(dir, "capture-synthetic");
    writeCaptureDirFromBundle(captureDir, syntheticBundle);
    const syntheticPreflight = preflightPath(captureDir);
    writeJson(join(dir, "preflight-synthetic.json"), syntheticPreflight);

    const measuredFixturePreflight = preflightData(makeMeasuredBundle());
    writeJson(join(dir, "preflight-measured-fixture.json"), measuredFixturePreflight);

    const failureVariant = makeFailureVariants().find((item) => item.name === "missing_cron_workflow");
    const failurePreflight = preflightData(failureVariant.build());
    writeJson(join(dir, "preflight-failure-variant.json"), failurePreflight);

    const ledger = makeSimulatedLedger();
    const inventory = makeSimulatedInventory(ledger);
    writeJson(join(dir, "ledger.json"), ledger);
    writeJson(join(dir, "inventory-before.json"), inventory);

    const planResult = createTeardownPlan(ledger);
    writeJson(join(dir, "teardown-plan.json"), planResult);
    const applyResult = planResult.ok ? applyTeardown({ ledger, plan: planResult.plan, inventory }) : null;
    writeJson(join(dir, "teardown-result.json"), applyResult);
    if (applyResult?.after_inventory) {
      writeJson(join(dir, "inventory-after.json"), applyResult.after_inventory);
    }
    const secondApply = planResult.ok && applyResult?.after_inventory
      ? applyTeardown({ ledger, plan: planResult.plan, inventory: applyResult.after_inventory })
      : null;
    writeJson(join(dir, "teardown-result-rerun.json"), secondApply);
    const verifyResult = planResult.ok && applyResult?.after_inventory
      ? verifyTeardown({
          ledger,
          plan: planResult.plan,
          inventory: applyResult.after_inventory,
          beforeInventory: inventory,
        })
      : null;
    writeJson(join(dir, "teardown-verify.json"), verifyResult);

    const unsafeInventory = structuredClone(inventory);
    unsafeInventory.resources.push({
      id: "unledgered-worker",
      kind: "worker",
      environment: "source",
      name: "unexpected-resource",
      simulated: true,
    });
    writeJson(join(dir, "inventory-unledgered.json"), unsafeInventory);
    const unsafeResult = planResult.ok
      ? applyTeardown({ ledger, plan: planResult.plan, inventory: unsafeInventory })
      : null;
    writeJson(join(dir, "teardown-result-halted.json"), unsafeResult);

    const checks = {
      preflight_synthetic_rehearsal:
        syntheticPreflight.verdict === "REHEARSAL_PASS" &&
        syntheticPreflight.production_eligible === false &&
        syntheticPreflight.failures.length === 0,
      measured_fixture_rejected_as_confused:
        measuredFixturePreflight.verdict === "FAIL" &&
        measuredFixturePreflight.failures.some((item) => item.code === "measured_synthetic_confusion"),
      failure_variant_rejected:
        failurePreflight.verdict === "FAIL" &&
        failurePreflight.failures.some((item) => item.code === "missing_cron_slot"),
      teardown_plan_pass: planResult.ok === true && planResult.verdict === "PASS",
      teardown_apply_pass:
        applyResult?.verdict === "PASS" &&
        applyResult.tokens_revoked === true &&
        applyResult.residual_resources.length === 0 &&
        applyResult.shared_resources_preserved === true,
      teardown_rerun_idempotent:
        secondApply?.verdict === "PASS" &&
        secondApply.already_clean === true &&
        secondApply.actions_applied.length === 0,
      teardown_verify_pass:
        verifyResult?.verdict === "PASS" &&
        verifyResult.residual_resources.length === 0 &&
        verifyResult.tokens_revoked === true,
      teardown_unledgered_halted:
        unsafeResult?.verdict === "HALTED" &&
        unsafeResult.halted === true &&
        unsafeResult.failures.some((item) => item.code === "unledgered_resource"),
    };
    const passed = Object.values(checks).every(Boolean);
    const summary = {
      schema: RESULT_SCHEMA,
      mode: "local-synthetic-demo",
      simulated: true,
      passed,
      checks,
      output_files: [
        "preflight-synthetic.json",
        "preflight-measured-fixture.json",
        "preflight-failure-variant.json",
        "ledger.json",
        "inventory-before.json",
        "teardown-plan.json",
        "teardown-result.json",
        "inventory-after.json",
        "teardown-result-rerun.json",
        "teardown-verify.json",
        "inventory-unledgered.json",
        "teardown-result-halted.json",
      ],
    };
    writeJson(join(dir, "demo-summary.json"), summary);
    return { ...summary, output_dir: outputDir === undefined ? null : dir };
  } finally {
    if (tempDir !== null) rmSync(tempDir, { recursive: true, force: true });
  }
}
