import { describe, expect, it } from "vitest";
import { bytesToBase64 } from "../src/account/export";
import { aiSourceProof } from "../src/ai/source-proof";
import type { MlAction, MlPlan } from "../src/core/types";
import { CoreFailure, edgeError } from "../src/core/wasm";
import { parseMlAction, parseMlPlan, sameMlAction } from "../src/ml/contracts";
import type { ArrowQueryResult } from "../src/ml/service";
import {
  ARTIFACT_BASE64,
  QUERY_ID,
  SESSION,
  defaultRows,
  expectCode,
  makeMlFixture,
  makeRequest,
  runInferFixture,
  runTrainFixture,
  type MlFixtureState,
  type MlRunOverrides,
} from "./ml-fixture";

const SELECT_SQL = 'SELECT "x1", "x2", "label" FROM "DB"."S"."T" LIMIT 4097';
const TRAIN_SQL =
  'CREATE ML MODEL "DB"."S"."C" TYPE = CLASSIFICATION AS SELECT x1, x2, label FROM "DB"."S"."T"';
const INFER_SQL = 'SELECT * FROM TABLE(CLASSIFICATION("DB"."S"."C", \'[1.25,-0.5]\'))';

const TRAIN_PLAN: MlPlan = {
  select_sql: SELECT_SQL,
  proof: "ml-proof-train-classification",
  ml: { action: "train_classification" },
};

const CLASSIFICATION_PLAN: MlPlan = {
  select_sql: SELECT_SQL,
  proof: "ml-proof-classification",
  ml: { action: "classification", artifact: ARTIFACT_BASE64, features: [1.25, -0.5] },
};

const makeFixture = (overrides: Partial<MlFixtureState> = {}) =>
  makeMlFixture(CLASSIFICATION_PLAN, overrides);

function runTrain(f: ReturnType<typeof makeFixture>, overrides: MlRunOverrides = {}) {
  return runTrainFixture(f, TRAIN_SQL, overrides);
}

function runInfer(f: ReturnType<typeof makeFixture>, overrides: MlRunOverrides = {}) {
  return runInferFixture(f, INFER_SQL, overrides);
}

describe("ML classification orchestration", () => {
  it("trains over the bound SELECT and publishes only the opaque artifact", async () => {
    const profile = JSON.stringify({ route: "warehouse", nodes: [] });
    const f = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      result: { profile },
    });
    const result = await runTrain(f);
    expect(result.kind).toBe("rows");
    if (result.kind !== "rows") throw new Error("expected rows");
    expect(result.rows).toEqual(defaultRows);
    expect(result.executedOn).toBe("WH");
    expect(result.profile).toBe(profile);
    expect(f.calls.plan).toBe(2);
    expect(f.calls.bind).toBe(2);
    expect(f.calls.read).toBe(1);
    expect(f.calls.publish).toBe(1);
    expect(f.readInputs[0]).toMatchObject({
      session: SESSION,
      sql: SELECT_SQL,
      queryId: QUERY_ID,
      warehouse: "WH",
      options: {
        ml: TRAIN_PLAN.ml,
        startedMs: 1_700_000_000_000,
      },
    });
    const published = f.publishInputs[0]!;
    expect(published).toMatchObject({
      session: SESSION,
      sql: TRAIN_SQL,
      proof: TRAIN_PLAN.proof,
      artifact: bytesToBase64(new Uint8Array([9, 8, 7, 6])),
      now: f.state.now,
    });
    expect(JSON.stringify(result)).not.toContain(published.artifact);
  });

  it("infers with the bound SELECT and ordered features without publishing", async () => {
    const f = makeFixture();
    const result = await runInfer(f);
    expect(result).toEqual({
      kind: "arrow",
      arrow: bytesToBase64(new Uint8Array([5, 4, 3, 2])),
      executedOn: "WH",
    });
    expect(f.calls.publish).toBe(0);
    expect(f.calls.plan).toBe(2);
    expect(f.calls.bind).toBe(2);
    expect(f.readInputs[0]?.options.ml).toEqual(CLASSIFICATION_PLAN.ml);
    expect(f.readInputs[0]?.options.ml).not.toBe(f.state.plan);
    if (f.readInputs[0]?.options.ml.action !== "classification") throw new Error("expected classification");
    expect(f.readInputs[0].options.ml.features).toEqual([1.25, -0.5]);
  });

  it("rejects unknown actions and mismatch between mode and action", async () => {
    const trainWithInferAction = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: CLASSIFICATION_PLAN,
    });
    await expectCode(runTrain(trainWithInferAction), "FEATURE_NOT_SUPPORTED");
    expect(trainWithInferAction.calls.plan).toBe(1);
    expect(trainWithInferAction.calls.bind).toBe(0);

    const inferWithClassificationTrain = makeFixture({
      plan: TRAIN_PLAN,
    });
    await expectCode(runInfer(inferWithClassificationTrain), "FEATURE_NOT_SUPPORTED");
    expect(inferWithClassificationTrain.calls.plan).toBe(1);
    expect(inferWithClassificationTrain.calls.bind).toBe(0);

    const inferWithTimeseriesTrain = makeFixture({
      plan: { ...TRAIN_PLAN, ml: { action: "train", season_length: 7 } },
    });
    await expectCode(runInfer(inferWithTimeseriesTrain), "FEATURE_NOT_SUPPORTED");
    expect(inferWithTimeseriesTrain.calls.bind).toBe(0);

    const unknown = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: { ...TRAIN_PLAN, ml: { action: "train_other" } },
    });
    await expectCode(runTrain(unknown), "FEATURE_NOT_SUPPORTED");
    expect(unknown.calls.bind).toBe(0);

    const malformedFeatures = makeFixture({
      plan: { ...CLASSIFICATION_PLAN, ml: { ...CLASSIFICATION_PLAN.ml, features: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17] } },
    });
    await expectCode(runInfer(malformedFeatures), "FEATURE_NOT_SUPPORTED");
    expect(malformedFeatures.calls.read).toBe(0);
  });

  it("enforces admin+read for classification training and read for inference", async () => {
    const trainingCaps = makeFixture({
      route: "control",
      capabilities: ["admin"],
      plan: TRAIN_PLAN,
    });
    await expectCode(runTrain(trainingCaps), "INSUFFICIENT_PRIVILEGES");
    expect(trainingCaps.calls.plan).toBe(0);

    const trainingToken = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    await expectCode(runTrain(trainingToken, { allowed: ["read"] }), "INSUFFICIENT_PRIVILEGES");
    expect(trainingToken.calls.plan).toBe(0);

    const trainingRoute = makeFixture({
      route: "warehouse",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    await expectCode(runTrain(trainingRoute), "INTERNAL_ERROR");

    const inferCaps = makeFixture({ capabilities: [] });
    await expectCode(runInfer(inferCaps, { allowed: undefined }), "INSUFFICIENT_PRIVILEGES");
    expect(inferCaps.calls.plan).toBe(0);

    const inferToken = makeFixture();
    await expectCode(runInfer(inferToken, { allowed: ["write"] }), "INSUFFICIENT_PRIVILEGES");
    expect(inferToken.calls.plan).toBe(0);

    const inferRoute = makeFixture({ route: "control", capabilities: ["read"] });
    await expectCode(runInfer(inferRoute), "INTERNAL_ERROR");
  });

  it("requires the train marker and octet-stream for training, and infer marker and Arrow stream for inference", async () => {
    const trainCases: ((result: ArrowQueryResult) => void)[] = [
      (result) => { delete result.mlMarker; },
      (result) => { result.mlMarker = null; },
      (result) => { result.mlMarker = "infer"; },
      (result) => { result.mlMarker = "train_classification"; },
      (result) => { delete result.contentType; },
      (result) => { result.contentType = null; },
      (result) => { result.contentType = "application/vnd.apache.arrow.stream"; },
      (result) => { result.contentType = "application/octet-stream; charset=binary"; },
    ];
    for (const edit of trainCases) {
      const f = makeFixture({
        route: "control",
        capabilities: ["admin", "read"],
        plan: TRAIN_PLAN,
      });
      f.state.resultHook = (result) => { edit(result); };
      await expectCode(runTrain(f), "INTERNAL_ERROR");
      expect(f.calls.publish).toBe(0);
    }

    const inferCases: ((result: ArrowQueryResult) => void)[] = [
      (result) => { delete result.mlMarker; },
      (result) => { result.mlMarker = null; },
      (result) => { result.mlMarker = "train"; },
      (result) => { result.mlMarker = "classification"; },
      (result) => { delete result.contentType; },
      (result) => { result.contentType = null; },
      (result) => { result.contentType = "application/octet-stream"; },
      (result) => { result.contentType = "application/vnd.apache.arrow.stream; charset=binary"; },
    ];
    for (const edit of inferCases) {
      const f = makeFixture();
      f.state.resultHook = (result) => { edit(result); };
      await expectCode(runInfer(f), "INTERNAL_ERROR");
      expect(f.calls.publish).toBe(0);
    }
  });

  it("rejects artifact or feature drift after the read, and time-dependent policies", async () => {
    const driftCases: ((plan: MlPlan) => MlPlan)[] = [
      (plan) => ({
        ...plan,
        ml: plan.ml.action === "classification"
          ? { ...plan.ml, artifact: bytesToBase64(new Uint8Array([4, 3, 2, 1])) }
          : plan.ml,
      }),
      (plan) => ({
        ...plan,
        ml: plan.ml.action === "classification"
          ? { ...plan.ml, features: [1.25, 0.5] }
          : plan.ml,
      }),
      (plan) => ({
        ...plan,
        ml: plan.ml.action === "classification"
          ? { ...plan.ml, features: [-0.5, 1.25] }
          : plan.ml,
      }),
      (plan) => ({ ...plan, proof: "ml-proof-changed" }),
    ];
    for (const mutate of driftCases) {
      const f = makeFixture();
      f.state.afterRead = () => { f.state.plan = mutate(CLASSIFICATION_PLAN); };
      await expectCode(runInfer(f), "OBJECT_NOT_FOUND");
    }

    const trainDrift = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    trainDrift.state.afterRead = () => {
      trainDrift.state.plan = { ...TRAIN_PLAN, proof: "ml-proof-changed" };
    };
    await expectCode(runTrain(trainDrift), "CATALOG_VERSION_CHANGED");
    expect(trainDrift.calls.publish).toBe(0);

    for (const f of [
      makeFixture({ route: "control", capabilities: ["admin", "read"], plan: TRAIN_PLAN, timeDependentPolicy: true }),
      makeFixture({ plan: CLASSIFICATION_PLAN, timeDependentPolicy: true }),
    ]) {
      await expectCode(
        f.state.route === "control" ? runTrain(f) : runInfer(f),
        "FEATURE_NOT_SUPPORTED",
      );
      expect(f.calls.read).toBe(0);
      expect(f.calls.publish).toBe(0);
    }
  });

  it("does not expose the artifact in a publication failure", async () => {
    const f = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      publishError: edgeError("CATALOG_VERSION_CHANGED", "ML model changed before publish."),
    });
    try {
      await runTrain(f);
    } catch (error) {
      expect(error instanceof CoreFailure).toBe(true);
      expect(error instanceof CoreFailure ? error.code : undefined).toBe("CATALOG_VERSION_CHANGED");
      expect(String(error)).not.toContain(bytesToBase64(new Uint8Array([9, 8, 7, 6])));
      expect(f.calls.publish).toBe(1);
      return;
    }
    throw new Error("expected publication failure");
  });
});

describe("ML classification contracts", () => {
  it("parses train_classification and classification with exact array order", () => {
    expect(parseMlAction({ action: "train_classification" })).toEqual({ action: "train_classification" });

    const features = [1.25, -0.5];
    const parsed = parseMlAction({ action: "classification", artifact: ARTIFACT_BASE64, features });
    expect(parsed).toEqual({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1.25, -0.5],
    });
    features[0] = 99;
    if (parsed?.action !== "classification") throw new Error("expected classification");
    expect(parsed.features).toEqual([1.25, -0.5]);

    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1],
    })).toEqual({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1],
    });
    const max = Array.from({ length: 16 }, (_, index) => index - 7.5);
    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: max,
    })).toEqual({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: max,
    });

    expect(parseMlPlan(structuredClone(CLASSIFICATION_PLAN))).toEqual(CLASSIFICATION_PLAN);
    expect(parseMlPlan(structuredClone(TRAIN_PLAN))).toEqual(TRAIN_PLAN);
  });

  it("rejects undefined keys on new classification actions only", () => {
    expect(parseMlAction({ action: "train_classification", season_length: 7 })).toBeNull();
    expect(parseMlAction({ action: "train_classification", artifact: ARTIFACT_BASE64 })).toBeNull();
    expect(parseMlAction({ action: "train_classification", features: [1] })).toBeNull();
    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1.25, -0.5],
      season_length: 7,
    })).toBeNull();
    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1.25, -0.5],
      periods: 14,
    })).toBeNull();
    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1.25, -0.5],
      extra: true,
    })).toBeNull();
    expect(parseMlAction({
      action: "classification",
      artifact: ARTIFACT_BASE64,
      features: [1.25, -0.5],
    })).toEqual(CLASSIFICATION_PLAN.ml);

    // Time-series actions keep their existing normalization behavior.
    expect(parseMlAction({ action: "train", season_length: 7, ignored: true })).toEqual({
      action: "train",
      season_length: 7,
    });
    expect(parseMlAction({
      action: "forecast",
      artifact: ARTIFACT_BASE64,
      periods: 14,
      ignored: true,
    })).toEqual({ action: "forecast", artifact: ARTIFACT_BASE64, periods: 14 });
    expect(parseMlAction({
      action: "anomaly",
      artifact: ARTIFACT_BASE64,
      timestamp: "70",
      value: 123.5,
      ignored: true,
    })).toEqual({
      action: "anomaly",
      artifact: ARTIFACT_BASE64,
      timestamp: "70",
      value: 123.5,
    });
  });

  it("rejects malformed classification actions, feature arrays, and artifacts", () => {
    const sparse = new Array<number>(2);
    sparse[0] = 1;
    const tooMany = Array.from({ length: 17 }, () => 0);
    const invalidFeatures: unknown[] = [
      undefined,
      null,
      "1.25,-0.5",
      { 0: 1.25, 1: -0.5 },
      [],
      tooMany,
      sparse,
      [1, "2"],
      [1, null],
      [1, Number.NaN],
      [1, Number.POSITIVE_INFINITY],
      [1, Number.NEGATIVE_INFINITY],
      [[1]],
    ];
    for (const features of invalidFeatures) {
      expect(parseMlAction({
        action: "classification",
        artifact: ARTIFACT_BASE64,
        features,
      })).toBeNull();
    }
    for (const artifact of [
      undefined,
      "",
      "not base64!",
      "AAAA\n",
      bytesToBase64(new Uint8Array(32769)),
    ]) {
      expect(parseMlAction({
        action: "classification",
        artifact,
        features: [1],
      })).toBeNull();
    }
    for (const raw of [
      null,
      [],
      { action: "classify", artifact: ARTIFACT_BASE64, features: [1] },
      { action: "classification" },
      { action: "classification", artifact: ARTIFACT_BASE64 },
    ]) {
      expect(parseMlAction(raw)).toBeNull();
    }
    expect(parseMlPlan({ ...CLASSIFICATION_PLAN, proof: "" })).toBeNull();
    expect(parseMlPlan({ ...CLASSIFICATION_PLAN, select_sql: "  " })).toBeNull();
    expect(parseMlPlan({ ...CLASSIFICATION_PLAN, ml: { ...CLASSIFICATION_PLAN.ml, features: [] } })).toBeNull();
  });

  it("compares artifact, feature values and order, and action changes", () => {
    const action: MlAction = { action: "classification", artifact: ARTIFACT_BASE64, features: [1.25, -0.5] };
    expect(sameMlAction(action, structuredClone(action))).toBe(true);
    expect(sameMlAction(action, { ...action, artifact: bytesToBase64(new Uint8Array([2, 3, 4, 5])) })).toBe(false);
    expect(sameMlAction(action, { ...action, features: [1.25, 0.5] })).toBe(false);
    expect(sameMlAction(action, { ...action, features: [-0.5, 1.25] })).toBe(false);
    expect(sameMlAction(action, { ...action, features: [1.25] })).toBe(false);
    expect(sameMlAction(action, { ...action, features: [1.25, -0.5, 0] })).toBe(false);

    const train: MlAction = { action: "train_classification" };
    expect(sameMlAction(train, { action: "train_classification" })).toBe(true);
    expect(sameMlAction(train, { action: "train", season_length: 7 })).toBe(false);
    expect(sameMlAction({ action: "train", season_length: 7 }, train)).toBe(false);
  });

  it("includes normalized classification actions in source proofs", () => {
    const base = makeRequest(SELECT_SQL, makeFixture().state);
    const classificationProof = aiSourceProof({ ...base, ml: structuredClone(CLASSIFICATION_PLAN.ml) });
    expect(classificationProof).not.toBeNull();
    const parsed = JSON.parse(classificationProof!) as unknown[];
    expect(parsed).toHaveLength(10);
    expect(parsed[9]).toEqual(CLASSIFICATION_PLAN.ml);

    const trainProof = aiSourceProof({ ...base, ml: { action: "train_classification" } });
    expect(trainProof).not.toBeNull();
    expect(JSON.parse(trainProof!)[9]).toEqual({ action: "train_classification" });

    expect(aiSourceProof({
      ...base,
      ml: structuredClone(CLASSIFICATION_PLAN.ml),
      query_id: "01234567-89ab-cdef-0123-456789abcdef",
      query_tag: "ignored",
      timeout_ms: 30_000,
      queue_timeout_ms: 100,
    })).toBe(classificationProof);

    expect(aiSourceProof({
      ...base,
      ml: {
        action: "classification",
        artifact: bytesToBase64(new Uint8Array([4, 3, 2, 1])),
        features: [1.25, -0.5],
      },
    })).not.toBe(classificationProof);
    expect(aiSourceProof({
      ...base,
      ml: { action: "classification", artifact: ARTIFACT_BASE64, features: [1.25, 0.5] },
    })).not.toBe(classificationProof);
    expect(aiSourceProof({
      ...base,
      ml: { action: "classification", artifact: ARTIFACT_BASE64, features: [-0.5, 1.25] },
    })).not.toBe(classificationProof);
    expect(aiSourceProof({
      ...base,
      ml: { action: "classification", artifact: ARTIFACT_BASE64, features: [1, Number.NaN] } as unknown as MlAction,
    })).toBeNull();
  });
});
