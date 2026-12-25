import { expect } from "vitest";
import { bytesToBase64 } from "../src/account/export";
import { aiSourceProof } from "../src/ai/source-proof";
import type {
  Capability,
  MlAction,
  ResultSet,
  SessionInfo,
  WarehouseRequest,
} from "../src/core/types";
import { CoreFailure, edgeError } from "../src/core/wasm";
import { runMlSql, type ArrowQueryResult, type MlSqlHost } from "../src/ml/service";

export const USER = "1".repeat(32);
export const ROLE = "2".repeat(32);
export const OTHER_ROLE = "3".repeat(32);
export const SESSION = "session";
export const QUERY_ID = "01234567-89ab-4def-8123-456789abcdef";
export const ARTIFACT_BASE64 = bytesToBase64(new Uint8Array([1, 2, 3, 4]));

export const defaultRows: ResultSet = {
  columns: [{ name: "status", type: "text" }],
  rows: [["Statement executed successfully."]],
};

export interface MlFixtureState {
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

export function makeRequest(sql: string, state: MlFixtureState): WarehouseRequest {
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

function isTrainingAction(action: MlAction["action"]): boolean {
  return action === "train" || action === "train_classification";
}

export function makeMlFixture(defaultPlan: unknown, overrides: Partial<MlFixtureState> = {}) {
  const state: MlFixtureState = {
    now: 1_700_000_000_000,
    timeoutSeconds: 30,
    route: "warehouse",
    capabilities: ["read"],
    plan: defaultPlan,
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
      const training = isTrainingAction(options.ml.action);
      const result: ArrowQueryResult = {
        kind: "arrow",
        arrow: training
          ? bytesToBase64(new Uint8Array([9, 8, 7, 6]))
          : bytesToBase64(new Uint8Array([5, 4, 3, 2])),
        authorization: JSON.stringify(auth),
        aiProof: proof,
        contentType: training
          ? "application/octet-stream"
          : "application/vnd.apache.arrow.stream",
        mlMarker: training ? "train" : "infer",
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

export type MlFixture = ReturnType<typeof makeMlFixture>;
export type MlRunOverrides = Partial<Parameters<typeof runMlSql>[1]>;

export function runTrainFixture(
  f: MlFixture,
  sql: string,
  overrides: MlRunOverrides = {},
) {
  return runMlSql(f.host, {
    session: SESSION,
    sql,
    mode: "train",
    allowed: ["admin", "read"],
    actor: { userId: USER, role: ROLE },
    queryId: QUERY_ID,
    ...overrides,
  });
}

export function runInferFixture(
  f: MlFixture,
  sql: string,
  overrides: MlRunOverrides = {},
) {
  return runMlSql(f.host, {
    session: SESSION,
    sql,
    mode: "infer",
    allowed: ["read"],
    actor: { userId: USER, role: ROLE },
    queryId: QUERY_ID,
    ...overrides,
  });
}

export async function expectCode(promise: Promise<unknown>, code: string): Promise<void> {
  try {
    await promise;
  } catch (error) {
    expect(error instanceof CoreFailure ? error.code : undefined).toBe(code);
    return;
  }
  throw new Error(`expected failure ${code}`);
}
