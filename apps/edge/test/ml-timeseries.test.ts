import { describe, expect, it } from "vitest";
import { bytesToBase64 } from "../src/account/export";
import { aiSourceProof } from "../src/ai/source-proof";
import type {
  Capability,
  MlAction,
  MlPlan,
  QueryResult,
  ResultSet,
  SessionInfo,
  WarehouseRequest,
} from "../src/core/types";
import { CoreFailure, edgeError, uuid7 } from "../src/core/wasm";
import { parseMlAction, parseMlPlan } from "../src/ml/contracts";
import { runMlSql, type ArrowQueryResult, type MlSqlHost, type MlSqlRunResult } from "../src/ml/service";
import { gateResponse } from "../src/wire";
import { sessionKey } from "../src/auth/token";
import { Harness, standardSetup } from "./harness";

const USER = "1".repeat(32);
const ROLE = "2".repeat(32);
const OTHER_ROLE = "3".repeat(32);
const SESSION = "session";
const QUERY_ID = "01234567-89ab-4def-8123-456789abcdef";
const SELECT_SQL = 'SELECT "ts", "y" FROM "DB"."S"."T" LIMIT 4097';
const TRAIN_SQL = 'CREATE ML MODEL "DB"."S"."F" TYPE = FORECAST AS SELECT ts, y FROM "DB"."S"."T"';
const INFER_SQL = 'SELECT * FROM TABLE(FORECAST("DB"."S"."F", 14))';
const ARTIFACT_BASE64 = bytesToBase64(new Uint8Array([1, 2, 3, 4]));

const TRAIN_PLAN: MlPlan = {
  select_sql: SELECT_SQL,
  proof: "ml-proof-train",
  ml: { action: "train", season_length: 7 },
};

const FORECAST_PLAN: MlPlan = {
  select_sql: SELECT_SQL,
  proof: "ml-proof-forecast",
  ml: { action: "forecast", artifact: ARTIFACT_BASE64, periods: 14 },
};

interface FixtureState {
  now: number;
  timeoutSeconds: number;
  route: "control" | "warehouse";
  capabilities: Capability[];
  plan: unknown;
  planHook: ((call: number) => unknown) | undefined;
  bindHook: ((call: number) => void) | undefined;
  timeDependentPolicy: boolean;
  result: Partial<ArrowQueryResult> | undefined;
  resultHook: ((result: ArrowQueryResult, request: WarehouseRequest) => void) | undefined;
  afterRead: (() => void) | undefined;
  readError: unknown;
  publishRows: ResultSet;
  publishError: unknown;
}

const defaultRows: ResultSet = {
  columns: [{ name: "status", type: "text" }],
  rows: [["Statement executed successfully."]],
};

function makeRequest(sql: string, state: FixtureState): WarehouseRequest {
  return {
    sql,
    bindings: [{
      name: "DB.S.T",
      namespace: "DB",
      table: "T",
      snapshot_id: "1",
      schema_id: 1,
      policies: null,
    }],
    views: [],
    security: {
      user: USER,
      role: ROLE,
      roles: [ROLE, OTHER_ROLE],
      sequences: {},
      functions: {},
    },
    operation_id: null,
    child_id: 0,
    result_authorization: {
      user_id: USER,
      primary_role_id: ROLE,
      effective_role_ids: [ROLE, OTHER_ROLE],
      grants_version: 1,
      object_versions: [["4".repeat(32), 1]],
      time_dependent_policy: state.timeDependentPolicy,
    },
    result_cache: { enabled: false, eligible: false, tables: [] },
  };
}

function makeFixture(overrides: Partial<FixtureState> = {}) {
  const state: FixtureState = {
    now: 1_700_000_000_000,
    timeoutSeconds: 30,
    route: "warehouse",
    capabilities: ["read"],
    plan: FORECAST_PLAN,
    planHook: undefined,
    bindHook: undefined,
    timeDependentPolicy: false,
    result: undefined,
    resultHook: undefined,
    afterRead: undefined,
    readError: undefined,
    publishRows: defaultRows,
    publishError: undefined,
    ...overrides,
  };
  const calls = {
    actor: 0,
    verify: 0,
    selection: 0,
    scope: 0,
    plan: 0,
    bind: 0,
    warehouse: 0,
    read: 0,
    publish: 0,
  };
  const publishInputs: Parameters<MlSqlHost["publish"]>[0][] = [];
  const readInputs: {
    session: string;
    sql: string;
    queryId: string;
    warehouse: string;
    options: Parameters<MlSqlHost["executeRead"]>[4];
  }[] = [];
  const sessionInfo = (): SessionInfo => ({
    user_id: USER,
    query_tag: "",
    user: "ALICE",
    role: "ROLE",
    warehouse: "WH",
    warehouse_id: "WH",
    database: "DB",
    schema: "S",
    statement_timeout_in_seconds: state.timeoutSeconds,
    statement_queued_timeout_in_seconds: 0,
  });

  const host: MlSqlHost = {
    clock: () => state.now,
    verifyState: () => { calls.verify++; },
    sessionInfo: () => sessionInfo(),
    assertActor: () => { calls.actor++; },
    checkScope: () => {
      calls.scope++;
      return { route: state.route, capabilities: [...state.capabilities] };
    },
    checkSelection: () => { calls.selection++; },
    mlPlan: () => {
      calls.plan++;
      return state.planHook?.(calls.plan) ?? structuredClone(state.plan);
    },
    bind: (session, sql, _startedMs) => {
      calls.bind++;
      if (session !== SESSION) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
      state.bindHook?.(calls.bind);
      return makeRequest(sql, state);
    },
    usableWarehouse: () => {
      calls.warehouse++;
      return "WH";
    },
    executeRead: async (session, sql, queryId, warehouse, options) => {
      calls.read++;
      readInputs.push({
        session,
        sql,
        queryId,
        warehouse,
        options: structuredClone(options),
      });
      if (state.readError !== undefined) throw state.readError;
      const request = makeRequest(sql, state);
      request.ml = structuredClone(options.ml);
      const proof = aiSourceProof(request);
      if (proof === null) throw edgeError("INTERNAL_ERROR", "Missing test proof.");
      const auth = request.result_authorization;
      if (auth === undefined) throw edgeError("INTERNAL_ERROR", "Missing test authorization.");
      const result: ArrowQueryResult = {
        kind: "arrow",
        arrow: options.ml.action === "train"
          ? bytesToBase64(new Uint8Array([9, 8, 7, 6]))
          : bytesToBase64(new Uint8Array([5, 4, 3, 2])),
        authorization: JSON.stringify(auth),
        aiProof: proof,
        contentType: options.ml.action === "train"
          ? "application/octet-stream"
          : "application/vnd.apache.arrow.stream",
        mlMarker: options.ml.action === "train" ? "train" : "infer",
        ...(state.result ?? {}),
      };
      state.resultHook?.(result, request);
      state.afterRead?.();
      return { result, warehouse };
    },
    publish: (input) => {
      calls.publish++;
      publishInputs.push(structuredClone(input));
      if (state.publishError !== undefined) throw state.publishError;
      return structuredClone(state.publishRows);
    },
  };
  return { state, calls, host, publishInputs, readInputs };
}

function runTrain(f: ReturnType<typeof makeFixture>, overrides: Partial<Parameters<typeof runMlSql>[1]> = {}) {
  return runMlSql(f.host, {
    session: SESSION,
    sql: TRAIN_SQL,
    mode: "train",
    allowed: ["admin", "read"],
    actor: { userId: USER, role: ROLE },
    queryId: QUERY_ID,
    ...overrides,
  });
}

function runInfer(f: ReturnType<typeof makeFixture>, overrides: Partial<Parameters<typeof runMlSql>[1]> = {}) {
  return runMlSql(f.host, {
    session: SESSION,
    sql: INFER_SQL,
    mode: "infer",
    allowed: ["read"],
    actor: { userId: USER, role: ROLE },
    queryId: QUERY_ID,
    ...overrides,
  });
}

async function expectCode(promise: Promise<unknown>, code: string): Promise<void> {
  try {
    await promise;
  } catch (error) {
    expect(error instanceof CoreFailure ? error.code : undefined).toBe(code);
    return;
  }
  throw new Error(`expected failure ${code}`);
}

describe("ML time-series orchestration", () => {
  it("trains over the normal bound SELECT and publishes only the opaque artifact", async () => {
    const profile = JSON.stringify({ route: "warehouse", nodes: [] });
    const f = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      result: {
        mlMarker: "train",
        contentType: "application/octet-stream",
        profile,
      },
    });
    const result = await runTrain(f, { deadlineMs: f.state.now + 10_000 });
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
        deadlineMs: 1_700_000_010_000,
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
    expect(published.operation).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    expect(published.seed).toMatch(/^[0-9a-f]{32}$/);
    expect(JSON.stringify(result)).not.toContain(published.artifact);
  });

  it("infers with the bound SELECT and returns Arrow without publishing or rejecting mapping pins", async () => {
    const f = makeFixture({
      plan: FORECAST_PLAN,
      result: {
        mappingPins: JSON.stringify([{ namespace: "DB", table: "MAP", version: 1 }]),
        profile: JSON.stringify({ nodes: [] }),
      },
    });
    const result = await runInfer(f);
    expect(result).toEqual({
      kind: "arrow",
      arrow: bytesToBase64(new Uint8Array([5, 4, 3, 2])),
      executedOn: "WH",
      profile: JSON.stringify({ nodes: [] }),
    });
    expect(f.calls.publish).toBe(0);
    expect(f.calls.plan).toBe(2);
    expect(f.calls.bind).toBe(2);
    expect(f.readInputs[0]?.options.ml).toEqual(FORECAST_PLAN.ml);
  });

  it("supports anomaly inference with strict timestamp and value validation", async () => {
    const anomalyPlan: MlPlan = {
      select_sql: SELECT_SQL,
      proof: "ml-proof-anomaly",
      ml: { action: "anomaly", artifact: ARTIFACT_BASE64, timestamp: "70", value: 123.5 },
    };
    const f = makeFixture({ plan: anomalyPlan });
    expect(await runInfer(f)).toMatchObject({ kind: "arrow", executedOn: "WH" });
    expect(f.readInputs[0]?.options.ml).toEqual(anomalyPlan.ml);

    const badTimestamp = parseMlAction({ ...anomalyPlan.ml, timestamp: "9223372036854775808" });
    expect(badTimestamp).toBeNull();
    expect(parseMlAction({ ...anomalyPlan.ml, timestamp: "-9223372036854775808" })).not.toBeNull();
    expect(parseMlAction({ ...anomalyPlan.ml, timestamp: "s70" })).toBeNull();
    expect(parseMlAction({ ...anomalyPlan.ml, value: Number.POSITIVE_INFINITY })).toBeNull();
  });

  it("rejects unsupported, missing-proof, or malformed ml plans before binding", async () => {
    const cases: unknown[] = [
      { ...TRAIN_PLAN, proof: "" },
      { ...TRAIN_PLAN, select_sql: "  " },
      { ...TRAIN_PLAN, ml: { action: "forecast", artifact: ARTIFACT_BASE64, periods: 1 } },
      { ...TRAIN_PLAN, ml: { action: "train", season_length: 1 } },
      { ...TRAIN_PLAN, ml: { action: "train", season_length: 65 } },
      { ...TRAIN_PLAN, ml: { action: "classification" } },
    ];
    for (const plan of cases) {
      const f = makeFixture({ route: "control", capabilities: ["admin", "read"], plan });
      await expectCode(runTrain(f), "FEATURE_NOT_SUPPORTED");
      expect(f.calls.plan).toBe(1);
      expect(f.calls.bind).toBe(0);
      expect(f.calls.read).toBe(0);
      expect(f.calls.publish).toBe(0);
    }
    const missing = makeFixture({ route: "control", capabilities: ["admin", "read"], plan: { ...TRAIN_PLAN, proof: "" } });
    expect(parseMlPlan({ ...TRAIN_PLAN, proof: "" })).toBeNull();
    await expectCode(runTrain(missing), "FEATURE_NOT_SUPPORTED");
    for (const action of [
      { action: "forecast", artifact: ARTIFACT_BASE64, periods: 0 },
      { action: "forecast", artifact: ARTIFACT_BASE64, periods: 65 },
      { action: "forecast", artifact: ARTIFACT_BASE64, periods: 1.5 },
      { action: "forecast", artifact: "not base64!", periods: 1 },
      { action: "anomaly", artifact: ARTIFACT_BASE64, timestamp: 70, value: 1 },
    ]) {
      expect(parseMlAction(action)).toBeNull();
    }
  });

  it("enforces admin+read for training and read for inference", async () => {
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

    const inferToken = makeFixture({ plan: FORECAST_PLAN });
    await expectCode(runInfer(inferToken, { allowed: ["write"] }), "INSUFFICIENT_PRIVILEGES");
    expect(inferToken.calls.plan).toBe(0);

    const wrongRoute = makeFixture({
      route: "warehouse",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    await expectCode(runTrain(wrongRoute), "INTERNAL_ERROR");
  });

  it("rejects training artifacts outside 1..32768 bytes or with the wrong content type, without publishing", async () => {
    for (const bytes of [new Uint8Array(0), new Uint8Array(32769)]) {
      const f = makeFixture({
        route: "control",
        capabilities: ["admin", "read"],
        plan: TRAIN_PLAN,
        result: { arrow: bytesToBase64(bytes) },
      });
      await expectCode(runTrain(f), bytes.length === 0 ? "INTERNAL_ERROR" : "RESOURCE_LIMIT_EXCEEDED");
      expect(f.calls.publish, String(bytes.length)).toBe(0);
    }
    for (const size of [1, 32768]) {
      const f = makeFixture({
        route: "control",
        capabilities: ["admin", "read"],
        plan: TRAIN_PLAN,
        result: { arrow: bytesToBase64(new Uint8Array(size).fill(7)) },
      });
      const result = await runTrain(f);
      expect(result.kind, String(size)).toBe("rows");
      expect(f.calls.publish, String(size)).toBe(1);
    }
    const wrongType = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      result: { contentType: "application/vnd.apache.arrow.stream" },
    });
    await expectCode(runTrain(wrongType), "INTERNAL_ERROR");
    expect(wrongType.calls.publish).toBe(0);

    const nonCanonical = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      result: { arrow: "AAAA\n" },
    });
    await expectCode(runTrain(nonCanonical), "INTERNAL_ERROR");
    expect(nonCanonical.calls.publish).toBe(0);
  });

  it("rejects missing or mismatched internal ml markers and exact media types for both actions", async () => {
    const trainCases: {
      name: string;
      edit: (result: ArrowQueryResult) => void;
    }[] = [
      { name: "missing marker", edit: (result) => { delete result.mlMarker; } },
      { name: "null marker", edit: (result) => { result.mlMarker = null; } },
      { name: "wrong marker", edit: (result) => { result.mlMarker = "infer"; } },
      { name: "missing content type", edit: (result) => { delete result.contentType; } },
      { name: "null content type", edit: (result) => { result.contentType = null; } },
      { name: "arrow content type", edit: (result) => { result.contentType = "application/vnd.apache.arrow.stream"; } },
      { name: "content type parameters", edit: (result) => { result.contentType = "application/octet-stream; charset=binary"; } },
      {
        // ローリング更新の旧エンジン: ml を無視して元のSELECTをArrowで返す。
        name: "old engine original SELECT Arrow",
        edit: (result) => {
          delete result.mlMarker;
          result.contentType = "application/vnd.apache.arrow.stream";
          result.arrow = bytesToBase64(new Uint8Array([0, 1, 2, 3]));
        },
      },
    ];
    for (const testCase of trainCases) {
      const f = makeFixture({
        route: "control",
        capabilities: ["admin", "read"],
        plan: TRAIN_PLAN,
        result: { mlMarker: "train", contentType: "application/octet-stream" },
      });
      f.state.resultHook = testCase.edit;
      await expectCode(runTrain(f), "INTERNAL_ERROR");
      expect(f.calls.publish, testCase.name).toBe(0);
    }

    const inferCases: {
      name: string;
      edit: (result: ArrowQueryResult) => void;
    }[] = [
      { name: "missing marker", edit: (result) => { delete result.mlMarker; } },
      { name: "wrong marker", edit: (result) => { result.mlMarker = "train"; } },
      { name: "missing content type", edit: (result) => { delete result.contentType; } },
      { name: "null content type", edit: (result) => { result.contentType = null; } },
      { name: "octet content type", edit: (result) => { result.contentType = "application/octet-stream"; } },
      { name: "content type parameters", edit: (result) => { result.contentType = "application/vnd.apache.arrow.stream; charset=binary"; } },
      {
        // ローリング更新の旧エンジン: ml を無視して元の2列SELECTのArrowを返す。
        name: "old engine original SELECT Arrow",
        edit: (result) => {
          delete result.mlMarker;
          result.contentType = "application/vnd.apache.arrow.stream";
          result.arrow = bytesToBase64(new Uint8Array([0, 1, 2, 3]));
        },
      },
    ];
    for (const testCase of inferCases) {
      const f = makeFixture({
        plan: FORECAST_PLAN,
        result: { mlMarker: "infer", contentType: "application/vnd.apache.arrow.stream" },
      });
      f.state.resultHook = testCase.edit;
      await expectCode(runInfer(f), "INTERNAL_ERROR");
      expect(f.calls.publish, testCase.name).toBe(0);
    }
  });

  it("rejects missing or mismatched execution proofs before publish or Arrow return", async () => {
    for (const mode of ["missing", "bad", "null"] as const) {
      const f = makeFixture({ plan: TRAIN_PLAN, route: "control", capabilities: ["admin", "read"] });
      f.state.resultHook = (result) => {
        if (mode === "missing") delete result.aiProof;
        else if (mode === "null") result.aiProof = null;
        else result.aiProof = "bad-proof";
      };
      await expectCode(runTrain(f), "CATALOG_VERSION_CHANGED");
      expect(f.calls.publish, mode).toBe(0);
    }
    const infer = makeFixture({ plan: FORECAST_PLAN });
    infer.state.resultHook = (result) => { result.aiProof = "bad-proof"; };
    await expectCode(runInfer(infer), "OBJECT_NOT_FOUND");

    const auth = makeFixture({ plan: FORECAST_PLAN });
    auth.state.resultHook = (result, request) => {
      result.authorization = JSON.stringify({
        ...request.result_authorization!,
        grants_version: 2,
      });
    };
    await expectCode(runInfer(auth), "OBJECT_NOT_FOUND");

    const inferContentType = makeFixture({
      plan: FORECAST_PLAN,
      result: { contentType: "application/octet-stream" },
    });
    await expectCode(runInfer(inferContentType), "INTERNAL_ERROR");
  });

  it("rejects time-dependent policies, sequence/stream dependencies, and proof drift without publishing", async () => {
    const timeDependent = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      timeDependentPolicy: true,
    });
    await expectCode(runTrain(timeDependent), "FEATURE_NOT_SUPPORTED");
    expect(timeDependent.calls.read).toBe(0);

    const planDrift = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    planDrift.state.afterRead = () => {
      planDrift.state.plan = { ...TRAIN_PLAN, proof: "ml-proof-changed" };
    };
    await expectCode(runTrain(planDrift), "CATALOG_VERSION_CHANGED");
    expect(planDrift.calls.publish).toBe(0);

    const inferPlanDrift = makeFixture({ plan: FORECAST_PLAN });
    inferPlanDrift.state.afterRead = () => {
      inferPlanDrift.state.plan = { ...FORECAST_PLAN, select_sql: SELECT_SQL + " " };
    };
    await expectCode(runInfer(inferPlanDrift), "OBJECT_NOT_FOUND");

    const bindDrift = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      result: { authorization: JSON.stringify({
        user_id: USER,
        primary_role_id: ROLE,
        effective_role_ids: [ROLE, OTHER_ROLE],
        grants_version: 2,
        object_versions: [["4".repeat(32), 1]],
        time_dependent_policy: false,
      }) },
    });
    await expectCode(runTrain(bindDrift), "CATALOG_VERSION_CHANGED");
    expect(bindDrift.calls.publish).toBe(0);

    const rebound = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    rebound.state.afterRead = () => {
      rebound.state.bindHook = () => {
        throw edgeError("OBJECT_NOT_FOUND", "Input table changed.");
      };
    };
    await expectCode(runTrain(rebound), "OBJECT_NOT_FOUND");
    expect(rebound.calls.publish).toBe(0);
  });

  it("rejects changed authorization or selection after the read, and never publishes on engine failure", async () => {
    const f = makeFixture({ plan: FORECAST_PLAN });
    f.state.afterRead = () => {
      f.state.plan = { ...FORECAST_PLAN, proof: "ml-proof-changed" };
    };
    await expectCode(runInfer(f), "OBJECT_NOT_FOUND");

    const readError = edgeError("OBJECT_NOT_FOUND", "ML model mismatch.");
    const failing = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      readError,
    });
    await expectCode(runTrain(failing), "OBJECT_NOT_FOUND");
    expect(failing.calls.publish).toBe(0);

    const publishError = edgeError("CATALOG_VERSION_CHANGED", "ML model changed before publish.");
    const publishFail = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      publishError,
    });
    await expectCode(runTrain(publishFail), "CATALOG_VERSION_CHANGED");
    expect(publishFail.calls.publish).toBe(1);

    const noArtifactOnError = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      publishError,
    });
    try {
      await runTrain(noArtifactOnError);
    } catch (error) {
      expect(error instanceof CoreFailure).toBe(true);
      expect(String(error)).not.toContain(ARTIFACT_BASE64);
    }
  });

  it("enforces the statement and MCP deadlines before publish or return", async () => {
    const expired = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    await expectCode(runTrain(expired, { deadlineMs: expired.state.now }), "STATEMENT_TIMEOUT");
    expect(expired.calls.plan).toBe(0);
    expect(expired.calls.read).toBe(0);
    expect(expired.calls.publish).toBe(0);

    const slowRead = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
      timeoutSeconds: 1,
    });
    slowRead.state.afterRead = () => { slowRead.state.now += 1000; };
    await expectCode(runTrain(slowRead), "STATEMENT_TIMEOUT");
    expect(slowRead.calls.publish).toBe(0);

    const slow = makeFixture({
      route: "control",
      capabilities: ["admin", "read"],
      plan: TRAIN_PLAN,
    });
    slow.state.afterRead = () => { slow.state.now += 500; };
    await expectCode(runTrain(slow, { deadlineMs: slow.state.now + 500 }), "STATEMENT_TIMEOUT");
    expect(slow.calls.publish).toBe(0);

    const slowInfer = makeFixture({ plan: FORECAST_PLAN });
    slowInfer.state.afterRead = () => { slowInfer.state.now += 30_000; };
    await expectCode(runInfer(slowInfer), "STATEMENT_TIMEOUT");
  });
});

describe("ML contract validation and proof", () => {
  it("includes the normalized ml action in aiSourceProof without letting volatile fields change it", () => {
    const base = makeRequest(SELECT_SQL, makeFixture().state);
    const without = aiSourceProof(base);
    const withMl = aiSourceProof({ ...base, ml: { action: "train", season_length: 7 } });
    expect(without).not.toBeNull();
    expect(withMl).not.toBeNull();
    expect(withMl).not.toBe(without);
    expect(JSON.parse(withMl!)).toHaveLength(10);
    expect(JSON.parse(withMl!)[9]).toEqual({ action: "train", season_length: 7 });

    const volatile: WarehouseRequest = {
      ...base,
      ml: { action: "train", season_length: 7 },
      query_id: "01234567-89ab-cdef-0123-456789abcdef",
      query_tag: "ignored",
      timeout_ms: 30_000,
      queue_timeout_ms: 100,
    };
    expect(aiSourceProof(volatile)).toBe(withMl);

    const changed = aiSourceProof({
      ...base,
      ml: { action: "forecast", artifact: ARTIFACT_BASE64, periods: 14 },
    });
    expect(changed).not.toBe(withMl);
    expect(aiSourceProof({
      ...base,
      ml: { action: "forecast", artifact: ARTIFACT_BASE64, periods: 15 },
    })).not.toBe(changed);
    expect(aiSourceProof({
      ...base,
      ml: { action: "train", season_length: 65 } as unknown as MlAction,
    })).toBeNull();
  });

  it("passes the internal ml field through the warehouse gate for both shared edge paths", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const session = await sessionKey(admin);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const ml: MlAction = { action: "forecast", artifact: ARTIFACT_BASE64, periods: 14 };
    const sql = "SELECT id FROM sales.raw.orders";
    const result = await gate.executeBoundQuery(session, sql, uuid7(), { ml });
    expect(result.kind).toBe("engine");
    expect(engine.received).toHaveLength(1);
    expect(engine.received[0]?.ml).toEqual(ml);
    if (result.kind === "engine") {
      expect(result.request.ml).toEqual(ml);
    }

    // The public submit path never accepts or attaches an ml specification.
    const publicResult = await gate.submit(session, sql);
    expect(publicResult.kind).toBe("engine");
    expect(engine.received).toHaveLength(2);
    expect(engine.received[1]?.ml).toBeUndefined();
  });

  it("never exposes the internal ml response marker on public gate responses", async () => {
    const request = makeRequest(SELECT_SQL, makeFixture().state);
    const response = gateResponse({
      kind: "engine",
      queryId: QUERY_ID,
      request,
      version: 1,
      response: new Response(new Uint8Array([1]), {
        headers: {
          "content-type": "application/vnd.apache.arrow.stream",
          "x-shirokuma-internal-ml": "infer",
        },
      }),
    });
    expect(response.headers.has("x-shirokuma-internal-ml")).toBe(false);
    expect(new Uint8Array(await response.arrayBuffer())).toEqual(new Uint8Array([1]));
  });
});
