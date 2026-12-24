import { DatabaseSync } from "node:sqlite";
import { Table, Utf8, tableFromIPC, tableToIPC, vectorFromArray, type Vector } from "apache-arrow";
import { afterEach, describe, expect, it } from "vitest";
import { base64ToBytes, bytesToBase64 } from "../src/account/export";
import { createAiAdapter, type AiAdapter, type AiResult } from "../src/ai/adapter";
import type { AiEnvSettings, AiGovernanceDeps } from "../src/ai/governance";
import {
  AiLedger,
  type AiHistoryEntry,
  type AiLedgerSql,
  type AiLedgerTransaction,
} from "../src/ai/ledger";
import { runAiSql, type AiSqlHost, type AiSqlRunInput } from "../src/ai/sql-service";
import { aiSourceProof } from "../src/ai/source-proof";
import type { AiSqlPlan, AiSqlPurpose } from "../src/ai/sql-batch";
import type {
  AiContext,
  Capability,
  QueryResult,
  SessionInfo,
  WarehouseRequest,
} from "../src/core/types";
import { CoreFailure, edgeError } from "../src/core/wasm";

const USER = "1".repeat(32);
const ROLE = "2".repeat(32);
const OTHER_ROLE = "3".repeat(32);
const MODEL = "4".repeat(32);
const SESSION = "session";
const QUERY_ID = "01234567-89ab-4def-8123-456789abcdef";

type ArrowResult = Extract<QueryResult, { kind: "arrow" }>;
type DecodedTable = Omit<Table, "getChildAt"> & {
  getChildAt(index: number): Vector;
};

const decoderTable = (bytes: Uint8Array): DecodedTable =>
  tableFromIPC(bytes) as unknown as DecodedTable;

const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

function defaultContext(overrides: Partial<AiContext> = {}): AiContext {
  return {
    user_id: USER,
    primary_role_id: ROLE,
    roles: [ROLE, OTHER_ROLE],
    monitor_usage: false,
    enabled: true,
    scope: "MASKED_DATA",
    model_id: MODEL,
    name: "adapter-model",
    purposes: ["SUMMARIZE", "COMPLETE"],
    dimension: null,
    row_error_mode: "ERROR",
    ...overrides,
  };
}

const defaultEnv: AiEnvSettings = {
  AI_ROUTE_JSON: "{\"id\":\"route-a\",\"version\":\"v1\",\"origin\":\"https://a.example\"}",
  AI_API_TOKEN: "token-that-must-not-leak",
  AI_DAILY_BUDGET_MICROS: "1000000",
  AI_DEFAULT_MODELS_JSON: JSON.stringify({
    CLASSIFY: "CLS",
    EXTRACT: "EXT",
    SUMMARIZE: "SUM",
    SENTIMENT: "SEN",
    TRANSLATE: "TRA",
  }),
};

const defaultReply: AiResult = {
  status: "ok",
  text: JSON.stringify({ rows: [{ id: 0, value: "summary" }] }),
  inputTokens: 10,
  outputTokens: 5,
  estimatedMicros: 250,
};

function inputArrow(values: (string | null)[] = ["hello"]): string {
  const table = new Table({
    ID: vectorFromArray(values.map((_, index) => `r${index}`), new Utf8()),
    INPUT: vectorFromArray(values, new Utf8()),
  });
  return bytesToBase64(new Uint8Array(tableToIPC(table, "stream")));
}

function planFor(
  purpose: AiSqlPurpose = "SUMMARIZE",
  model: string | null = null,
): AiSqlPlan {
  return {
    sql: "SELECT AI_FROM_INTERNAL(INPUT) FROM T",
    columns: [
      { kind: "pass", index: 0 },
      {
        kind: "ai",
        name: "RESULT",
        purpose,
        model,
        args: [1],
        ...(purpose === "CLASSIFY" ? { labels: ["a", "b"] } : {}),
      },
    ],
  };
}

function embedPlan(model: string | null = "EMBED_MODEL"): AiSqlPlan {
  return {
    sql: "SELECT ID, AI_EMBED('EMBED_MODEL', INPUT) AS EMBEDDING FROM T",
    columns: [
      { kind: "pass", index: 0 },
      {
        kind: "ai",
        name: "EMBEDDING",
        purpose: "EMBED",
        model,
        args: [1],
      },
    ],
  };
}

function makeLedger(): {
  ledger: AiLedger;
  sql: AiLedgerSql;
  close: () => void;
} {
  const db = new DatabaseSync(":memory:");
  const sql: AiLedgerSql = (text, ...args) =>
    db.prepare(text).all(...args) as Record<string, unknown>[];
  const transaction: AiLedgerTransaction = <T>(work: () => T): T => {
    db.exec("BEGIN IMMEDIATE");
    try {
      const value = work();
      db.exec("COMMIT");
      return value;
    } catch (error) {
      try {
        db.exec("ROLLBACK");
      } catch {
        // ignore rollback failure
      }
      throw error;
    }
  };
  return { ledger: new AiLedger(sql, transaction), sql, close: () => db.close() };
}

function makeRequest(sql: string, state: FixtureState): WarehouseRequest {
  return {
    sql,
    bindings: [
      { name: "DB.S.T", namespace: "db", table: "t", snapshot_id: "1", schema_id: 1 },
    ],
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
      grants_version: state.grantsVersion,
      object_versions: [["object", state.objectVersion]],
      time_dependent_policy: false,
    },
    result_cache: { enabled: false, eligible: false, tables: [] },
  };
}

interface FixtureState {
  context: AiContext;
  env: AiEnvSettings;
  route: string;
  capabilities: Capability[];
  timeoutSeconds: number;
  now: number;
  grantsVersion: number;
  objectVersion: number;
  inputArrow: string;
  aiProofMode: "valid" | "missing" | "bad" | "null";
  mappingPinsMode: "valid" | "missing" | "null" | "nonempty";
  includeAuthorization: boolean;
  authorizationOverride: string | undefined;
  executedWarehouse: string | undefined;
  reply: AiResult;
  modelContextError: unknown;
  warehouseError: unknown;
  readHook: (() => void) | undefined;
  afterReadHook: (() => void) | undefined;
  syncHook: (() => void) | undefined;
  sendHook: (() => void) | undefined;
}

function makeFixture(options: {
  context?: Partial<AiContext>;
  env?: AiEnvSettings;
  capabilities?: Capability[];
  timeoutSeconds?: number;
  inputValues?: (string | null)[];
} = {}) {
  const db = makeLedger();
  cleanups.push(db.close);
  const state: FixtureState = {
    context: defaultContext(options.context),
    env: options.env ?? { ...defaultEnv },
    route: "warehouse",
    capabilities: options.capabilities ?? ["read", "egress"],
    timeoutSeconds: options.timeoutSeconds ?? 30,
    now: 1_700_000_000_000,
    grantsVersion: 1,
    objectVersion: 1,
    inputArrow: inputArrow(options.inputValues),
    aiProofMode: "valid",
    mappingPinsMode: "valid",
    includeAuthorization: true,
    authorizationOverride: undefined,
    executedWarehouse: undefined,
    reply: { ...defaultReply },
    modelContextError: undefined,
    warehouseError: undefined,
    readHook: undefined,
    afterReadHook: undefined,
    syncHook: undefined,
    sendHook: undefined,
  };
  const calls = {
    actor: 0,
    verify: 0,
    scope: 0,
    context: 0,
    contextModel: 0,
    warehouse: 0,
    bind: 0,
    read: 0,
    prepare: 0,
    send: 0,
    sendTimeouts: [] as number[],
  };

  const adapter: AiAdapter = {
    id: "route-a",
    version: "v1",
    timeoutMs: 1000,
    checkModel() {},
    prepare() {
      calls.prepare++;
      return {
        reservedMicros: 1000,
        async send(timeoutMs) {
          calls.send++;
          calls.sendTimeouts.push(timeoutMs);
          state.sendHook?.();
          return state.reply;
        },
      };
    },
  };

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

  const host: AiSqlHost = {
    clock: () => state.now,
    verifyState: () => { calls.verify++; },
    sessionInfo: () => sessionInfo(),
    assertActor: () => { calls.actor++; },
    checkScope: () => {
      calls.scope++;
      return { route: state.route, capabilities: [...state.capabilities] };
    },
    context: (query) => {
      calls.context++;
      if (query.model !== undefined) calls.contextModel++;
      if (query.model !== undefined && state.modelContextError !== undefined) {
        throw state.modelContextError;
      }
      return structuredClone(state.context);
    },
    usableWarehouse: () => {
      calls.warehouse++;
      if (state.warehouseError !== undefined) throw state.warehouseError;
      return "WH";
    },
    bind: (session, sql) => {
      calls.bind++;
      if (session !== SESSION) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
      return makeRequest(sql, state);
    },
    executeRead: async (session, sql, _queryId, warehouse) => {
      calls.read++;
      if (session !== SESSION) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
      state.readHook?.();
      const request = makeRequest(sql, state);
      const auth = request.result_authorization;
      if (auth === undefined) throw edgeError("INTERNAL_ERROR", "Missing test authorization.");
      const proof = aiSourceProof(request);
      if (proof === null) throw edgeError("INTERNAL_ERROR", "Missing test proof.");
      const result: ArrowResult = { kind: "arrow", arrow: state.inputArrow };
      if (state.includeAuthorization) {
        result.authorization = state.authorizationOverride ?? JSON.stringify(auth);
      }
      switch (state.aiProofMode) {
        case "valid":
          result.aiProof = proof;
          break;
        case "bad":
          result.aiProof = "bad-proof";
          break;
        case "null":
          result.aiProof = null;
          break;
        case "missing":
          break;
      }
      switch (state.mappingPinsMode) {
        case "valid":
          result.mappingPins = "[]";
          break;
        case "null":
          result.mappingPins = null;
          break;
        case "nonempty":
          result.mappingPins = "[{\"namespace\":\"DB\",\"table\":\"MAP\",\"version\":1}]";
          break;
        case "missing":
          break;
      }
      state.afterReadHook?.();
      return {
        result,
        warehouse: state.executedWarehouse ?? warehouse,
      };
    },
  };

  const deps: AiGovernanceDeps = {
    env: () => state.env,
    context: (query) => {
      calls.context++;
      if (query.model !== undefined) calls.contextModel++;
      if (query.model !== undefined && state.modelContextError !== undefined) {
        throw state.modelContextError;
      }
      return structuredClone(state.context);
    },
    adapter: () => adapter,
    ledger: () => db.ledger,
    sync: async () => { state.syncHook?.(); },
    now: () => state.now,
  };

  return { state, calls, host, deps, ledger: db.ledger, sql: db.sql };
}

type Fixture = ReturnType<typeof makeFixture>;

function run(f: Fixture, overrides: Partial<AiSqlRunInput> = {}) {
  return runAiSql(f.host, f.deps, {
    session: SESSION,
    sql: "SELECT AI_SUMMARIZE(INPUT) FROM T",
    plan: planFor(),
    allowed: ["read", "egress"],
    actor: { userId: USER, role: ROLE },
    queryId: QUERY_ID,
    caller: "SQL",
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

async function expectCodeAndMessage(
  promise: Promise<unknown>,
  code: string,
  message: string,
): Promise<void> {
  try {
    await promise;
  } catch (error) {
    expect(error instanceof CoreFailure ? error.code : undefined).toBe(code);
    expect(error instanceof CoreFailure ? error.message : undefined).toBe(message);
    return;
  }
  throw new Error(`expected failure ${code}`);
}

function history(f: Fixture): AiHistoryEntry[] {
  return f.ledger.history(USER, false);
}

describe("runAiSql orchestration", () => {
  it("evaluates a valid real Arrow batch through governed SQL batching", async () => {
    const f = makeFixture();
    const result = await run(f);
    const decoded = decoderTable(base64ToBytes(result.arrow));
    expect(decoded.numRows).toBe(1);
    expect(decoded.getChildAt(0).get(0)).toBe("r0");
    expect(decoded.getChildAt(1).get(0)).toBe("summary");
    expect(f.calls.send).toBe(1);
    expect(result.executedOn).toBe("WH");
    expect(history(f)).toMatchObject([{ state: "SUCCEEDED", errorCode: null }]);
  });

  it("fails SQL and holds the reservation for inconsistent usage in ERROR and NULL modes, blocking later reservations", async () => {
    const routeJson = JSON.stringify({
      id: "route-a",
      version: "v1",
      provider: "openai",
      origin: "http://127.0.0.1:11434",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 1000,
      models: [
        {
          name: "adapter-model",
          purposes: ["SUMMARIZE", "COMPLETE"],
          fields: ["text"],
          inputTokenLimit: 100,
          maxTokens: 10,
          inputMicrosPerMillion: 1_000_000,
          outputMicrosPerMillion: 1_000_000,
        },
      ],
    });
    const env: AiEnvSettings = {
      ...defaultEnv,
      AI_ROUTE_JSON: routeJson,
      AI_DAILY_BUDGET_MICROS: "165",
    };
    for (const mode of ["ERROR", "NULL"] as const) {
      const f = makeFixture({ env, context: { row_error_mode: mode } });
      let requests = 0;
      const fetcher = async (): Promise<Response> => {
        requests++;
        const usage =
          requests === 1
            ? { prompt_tokens: 0, completion_tokens: 0, total_tokens: 5000 }
            : { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 };
        return new Response(
          JSON.stringify({
            choices: [
              {
                message: {
                  role: "assistant",
                  content: JSON.stringify({ rows: [{ id: 0, value: "summary" }] }),
                },
              },
            ],
            usage,
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      };
      f.deps.adapter = (incoming) => createAiAdapter(incoming, fetcher);

      await expectCodeAndMessage(
        run(f),
        "RESOURCE_LIMIT_EXCEEDED",
        "AI usage could not be verified.",
      );
      expect(requests, mode).toBe(1);
      const rows = history(f);
      expect(rows, mode).toHaveLength(1);
      expect(rows[0], mode).toMatchObject({
        state: "SETTLEMENT_PENDING",
        errorCode: "RESOURCE_LIMIT_EXCEEDED",
        purpose: "SUMMARIZE",
        queryId: QUERY_ID,
        userId: USER,
        primaryRoleId: ROLE,
        caller: "SQL",
        modelId: MODEL,
        route: "route-a",
        pricingVersion: "v1",
        reservedMicros: 110,
        inputTokens: null,
        outputTokens: null,
        neurons: null,
        estimatedMicros: null,
      });
      expect(f.sql("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"], mode).toBe(110);

      await expectCodeAndMessage(
        run(f),
        "RESOURCE_LIMIT_EXCEEDED",
        "The AI daily budget is exhausted.",
      );
      expect(requests, mode).toBe(1);
      const after = history(f);
      expect(after, mode).toHaveLength(2);
      expect(
        after.some(
          (row) =>
            row.state === "SETTLEMENT_PENDING" &&
            row.estimatedMicros === null &&
            row.reservedMicros === 110,
        ),
        mode,
      ).toBe(true);
      expect(
        after.some(
          (row) =>
            row.state === "REJECTED" &&
            row.errorCode === "RESOURCE_LIMIT_EXCEEDED" &&
            row.reservedMicros === 0,
        ),
        mode,
      ).toBe(true);
      expect(f.sql("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"], mode).toBe(110);
    }
  });

  it("treats oversized responses as unknown RESOURCE_LIMIT_EXCEEDED, pending, and fatal in NULL mode without later sends", async () => {
    const routeJson = JSON.stringify({
      id: "route-a",
      version: "v1",
      provider: "openai",
      origin: "http://127.0.0.1:11434",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 1000,
      models: [
        {
          name: "adapter-model",
          purposes: ["SUMMARIZE", "COMPLETE"],
          fields: ["text"],
          inputTokenLimit: 100,
          maxTokens: 10,
          inputMicrosPerMillion: 1_000_000,
          outputMicrosPerMillion: 1_000_000,
        },
      ],
    });
    const plan: AiSqlPlan = {
      sql: "SELECT AI_FROM_INTERNAL(INPUT) FROM T",
      columns: [
        { kind: "ai", name: "SUMMARY", purpose: "SUMMARIZE", model: null, args: [1] },
        { kind: "ai", name: "COMPLETE_OUT", purpose: "COMPLETE", model: "adapter-model", args: [1] },
      ],
    };
    for (const kind of ["content-length", "stream"] as const) {
      const f = makeFixture({
        env: { ...defaultEnv, AI_ROUTE_JSON: routeJson },
        context: { row_error_mode: "NULL" },
      });
      let requests = 0;
      f.deps.adapter = (incoming) =>
        createAiAdapter(incoming, async () => {
          requests++;
          if (kind === "content-length") {
            return new Response(
              new ReadableStream<Uint8Array>({
                start(controller) {
                  controller.enqueue(new TextEncoder().encode('{"choices":'));
                },
              }),
              {
                status: 200,
                headers: { "content-length": String(1024 * 1024 + 1) },
              },
            );
          }
          return new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                controller.enqueue(new Uint8Array(600_000));
                controller.enqueue(new Uint8Array(600_000));
              },
            }),
            { status: 200 },
          );
        });
      await expectCodeAndMessage(
        run(f, { plan }),
        "RESOURCE_LIMIT_EXCEEDED",
        "AI usage could not be verified.",
      );
      expect(requests, kind).toBe(1);
      const rows = history(f);
      expect(rows, kind).toHaveLength(1);
      expect(rows[0], kind).toMatchObject({
        state: "SETTLEMENT_PENDING",
        errorCode: "RESOURCE_LIMIT_EXCEEDED",
        reservedMicros: 110,
        inputTokens: null,
        outputTokens: null,
        estimatedMicros: null,
      });
      expect(f.sql("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"], kind).toBe(110);
    }
  });

  it("keeps truly missing usage as a successful SQL evaluation with a pending reservation", async () => {
    const routeJson = JSON.stringify({
      id: "route-a",
      version: "v1",
      provider: "openai",
      origin: "http://127.0.0.1:11434",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 1000,
      models: [
        {
          name: "adapter-model",
          purposes: ["SUMMARIZE", "COMPLETE"],
          fields: ["text"],
          inputTokenLimit: 100,
          maxTokens: 10,
          inputMicrosPerMillion: 1_000_000,
          outputMicrosPerMillion: 1_000_000,
        },
      ],
    });
    const f = makeFixture({
      env: { ...defaultEnv, AI_ROUTE_JSON: routeJson },
    });
    let requests = 0;
    f.deps.adapter = (incoming) =>
      createAiAdapter(incoming, async () => {
        requests++;
        return new Response(
          JSON.stringify({
            choices: [
              {
                message: {
                  role: "assistant",
                  content: JSON.stringify({ rows: [{ id: 0, value: "summary" }] }),
                },
              },
            ],
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      });
    const result = await run(f);
    expect(requests).toBe(1);
    expect(decoderTable(base64ToBytes(result.arrow)).getChildAt(1).get(0)).toBe("summary");
    const rows = history(f);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      state: "SETTLEMENT_PENDING",
      errorCode: null,
      reservedMicros: 110,
      inputTokens: null,
      outputTokens: null,
      estimatedMicros: null,
    });
  });

  it("requires both read and egress in original analysis and allowed capabilities", async () => {
    for (const scenario of [
      { capabilities: ["read"] as Capability[], allowed: ["read", "egress"] as Capability[] },
      { capabilities: ["egress"] as Capability[], allowed: ["read", "egress"] as Capability[] },
      { capabilities: ["read", "egress"] as Capability[], allowed: ["read"] as Capability[] },
      { capabilities: ["read", "egress"] as Capability[], allowed: ["egress"] as Capability[] },
    ]) {
      const f = makeFixture({ capabilities: scenario.capabilities });
      await expectCode(run(f, { allowed: scenario.allowed }), "INSUFFICIENT_PRIVILEGES");
      expect(f.calls.warehouse).toBe(0);
      expect(f.calls.read).toBe(0);
      expect(f.calls.send).toBe(0);
    }
  });

  it("fails AI_UNAVAILABLE for a missing default model before warehouse checks and audits rejection", async () => {
    const f = makeFixture({
      env: { ...defaultEnv, AI_DEFAULT_MODELS_JSON: undefined },
    });
    await expectCode(run(f), "AI_UNAVAILABLE");
    expect(f.calls.warehouse).toBe(0);
    expect(f.calls.read).toBe(0);
    expect(f.calls.send).toBe(0);
    expect(history(f)).toEqual([
      expect.objectContaining({
        state: "REJECTED",
        errorCode: "AI_UNAVAILABLE",
        purpose: "SUMMARIZE",
        queryId: QUERY_ID,
        userId: USER,
        primaryRoleId: ROLE,
        caller: "SQL",
        modelId: null,
        route: null,
        pricingVersion: null,
        reservedMicros: 0,
        inputTokens: null,
        outputTokens: null,
        neurons: null,
        estimatedMicros: 0,
      }),
    ]);
  });

  it("audits unavailable default model resolution with the failing purpose and no duplicate rows", async () => {
    const f = makeFixture({
      env: {
        ...defaultEnv,
        AI_DEFAULT_MODELS_JSON: JSON.stringify({ SUMMARIZE: "SUM" }),
      },
    });
    const plan: AiSqlPlan = {
      sql: "SELECT AI_FROM_INTERNAL(INPUT) FROM T",
      columns: [
        { kind: "ai", name: "SUMMARY", purpose: "SUMMARIZE", model: null, args: [1] },
        { kind: "ai", name: "SCORE", purpose: "SENTIMENT", model: null, args: [1] },
        { kind: "ai", name: "SCORE_AGAIN", purpose: "SENTIMENT", model: null, args: [1] },
      ],
    };
    await expectCode(run(f, { plan }), "AI_UNAVAILABLE");
    expect(f.calls.bind).toBe(0);
    expect(f.calls.read).toBe(0);
    expect(f.calls.send).toBe(0);
    const rows = history(f);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      state: "REJECTED",
      errorCode: "AI_UNAVAILABLE",
      purpose: "SENTIMENT",
      queryId: QUERY_ID,
      userId: USER,
      primaryRoleId: ROLE,
      caller: "SQL",
      modelId: null,
      route: null,
      reservedMicros: 0,
    });
  });

  it("audits malformed or unset default model settings before resolution without storing SQL text", async () => {
    const settings: { name: string; value: unknown }[] = [
      { name: "missing", value: undefined },
      { name: "empty", value: "" },
      { name: "malformed JSON", value: "{bad" },
      { name: "unknown purpose", value: JSON.stringify({ UNKNOWN: "SUM" }) },
      { name: "non-string model", value: JSON.stringify({ SUMMARIZE: 1 }) },
      { name: "wrong setting type", value: 42 },
    ];
    for (const setting of settings) {
      const f = makeFixture({
        env: {
          ...defaultEnv,
          AI_DEFAULT_MODELS_JSON: setting.value as string | undefined,
        },
      });
      const plan: AiSqlPlan = {
        sql: "SELECT AI_FROM_INTERNAL(INPUT) FROM T WHERE 'body-sentinel-4b7d' <> ''",
        columns: [
          { kind: "ai", name: "SUMMARY", purpose: "SUMMARIZE", model: null, args: [1] },
          { kind: "ai", name: "SCORE", purpose: "SENTIMENT", model: null, args: [1] },
        ],
      };
      await expectCode(run(f, { plan }), "AI_UNAVAILABLE");
      expect(f.calls.bind, setting.name).toBe(0);
      expect(f.calls.read, setting.name).toBe(0);
      expect(f.calls.send, setting.name).toBe(0);
      const rows = history(f);
      expect(rows, setting.name).toHaveLength(1);
      expect(rows[0], setting.name).toMatchObject({
        state: "REJECTED",
        errorCode: "AI_UNAVAILABLE",
        purpose: "SUMMARIZE",
        queryId: QUERY_ID,
        userId: USER,
        primaryRoleId: ROLE,
        caller: "SQL",
        modelId: null,
        route: null,
        reservedMicros: 0,
      });
      expect(JSON.stringify(rows[0]), setting.name).not.toContain("body-sentinel-4b7d");
    }
  });

  it("fails disabled AI as AI_UNAVAILABLE before model visibility or warehouse, and audits rejection", async () => {
    const f = makeFixture({ context: { enabled: false } });
    f.state.modelContextError = edgeError("OBJECT_NOT_FOUND", "AI MODEL not found.");
    f.state.warehouseError = edgeError("NO_CURRENT_WAREHOUSE", "No warehouse.");
    await expectCode(run(f), "AI_UNAVAILABLE");
    expect(f.calls.contextModel).toBe(0);
    expect(f.calls.warehouse).toBe(0);
    expect(f.calls.bind).toBe(0);
    expect(f.calls.read).toBe(0);
    expect(f.calls.send).toBe(0);
    expect(history(f)).toMatchObject([
      { state: "REJECTED", errorCode: "AI_UNAVAILABLE", modelId: null, route: null },
    ]);
  });

  it("runs preflight and audits its refusal before warehouse checks", async () => {
    const f = makeFixture({ context: { purposes: ["COMPLETE"] } });
    f.state.modelContextError = edgeError("OBJECT_NOT_FOUND", "AI MODEL not found.");
    await expectCode(run(f), "OBJECT_NOT_FOUND");
    expect(f.calls.warehouse).toBe(0);
    expect(f.calls.read).toBe(0);
    expect(f.calls.send).toBe(0);
    expect(history(f)).toMatchObject([
      { state: "REJECTED", errorCode: "OBJECT_NOT_FOUND", modelId: null, route: null },
    ]);
  });

  it("rejects missing, null and mismatched binding proofs before HTTP", async () => {
    for (const mode of ["missing", "null", "bad"] as const) {
      const f = makeFixture();
      f.state.aiProofMode = mode;
      await expectCode(run(f), "CATALOG_VERSION_CHANGED");
      expect(f.calls.send).toBe(0);
    }
    const f = makeFixture();
    f.state.includeAuthorization = false;
    await expectCode(run(f), "CATALOG_VERSION_CHANGED");
    expect(f.calls.send).toBe(0);
  });

  it("rejects missing, null and nonempty mappingPins before HTTP", async () => {
    for (const mode of ["missing", "null", "nonempty"] as const) {
      const f = makeFixture();
      f.state.mappingPinsMode = mode;
      await expectCode(run(f), "FEATURE_NOT_SUPPORTED");
      expect(f.calls.send).toBe(0);
    }
  });

  it("rejects source authorization/version drift after read before HTTP", async () => {
    for (const hook of [
      (f: Fixture) => { f.state.afterReadHook = () => { f.state.grantsVersion += 1; }; },
      (f: Fixture) => { f.state.afterReadHook = () => { f.state.objectVersion += 1; }; },
    ]) {
      const f = makeFixture();
      hook(f);
      await expectCode(run(f), "CATALOG_VERSION_CHANGED");
      expect(f.calls.send).toBe(0);
    }
  });

  it("rejects source drift on reservation sync before HTTP", async () => {
    const f = makeFixture();
    f.state.syncHook = () => { f.state.grantsVersion += 1; };
    await expectCode(run(f), "AUTHORIZATION_UNAVAILABLE");
    expect(f.calls.send).toBe(0);
  });

  it("rejects role revocation after provider response instead of returning results", async () => {
    const f = makeFixture();
    f.state.sendHook = () => { f.state.context.roles = [ROLE]; };
    await expectCode(run(f), "AUTHORIZATION_UNAVAILABLE");
    expect(f.calls.send).toBe(1);
    expect(history(f).some((row) => row.state === "SUCCEEDED")).toBe(true);
  });

  it("enforces statement timeout after read even when all inputs are NULL", async () => {
    const f = makeFixture({ timeoutSeconds: 1, inputValues: [null] });
    f.state.afterReadHook = () => { f.state.now += 1000; };
    await expectCode(run(f), "STATEMENT_TIMEOUT");
    expect(f.calls.send).toBe(0);
  });

  it("enforces statement timeout after the final provider response", async () => {
    const f = makeFixture({ timeoutSeconds: 1 });
    f.state.sendHook = () => { f.state.now += 1000; };
    await expectCode(run(f), "STATEMENT_TIMEOUT");
    expect(f.calls.send).toBe(1);
  });

  it("propagates an internal MCP deadline to the read and provider call, and rejects an expired one before read", async () => {
    const f = makeFixture({ timeoutSeconds: 30 });
    const deadlineMs = f.state.now + 500;
    const originalRead = f.host.executeRead;
    let readDeadline: number | undefined;
    f.host.executeRead = async (session, sql, queryId, warehouse, options) => {
      readDeadline = options.deadlineMs;
      return originalRead(session, sql, queryId, warehouse, options);
    };
    await run(f, { deadlineMs });
    expect(readDeadline).toBe(deadlineMs);
    expect(f.calls.sendTimeouts).toEqual([500]);

    const normal = makeFixture({ timeoutSeconds: 30 });
    const originalNormalRead = normal.host.executeRead;
    let normalReadDeadline: number | undefined;
    normal.host.executeRead = async (session, sql, queryId, warehouse, options) => {
      normalReadDeadline = options.deadlineMs;
      return originalNormalRead(session, sql, queryId, warehouse, options);
    };
    await run(normal);
    expect(normalReadDeadline).toBeUndefined();

    const expired = makeFixture({ timeoutSeconds: 30 });
    await expectCode(run(expired, { deadlineMs: expired.state.now }), "STATEMENT_TIMEOUT");
    expect(expired.calls.bind).toBe(0);
    expect(expired.calls.read).toBe(0);
    expect(expired.calls.send).toBe(0);

    const late = makeFixture({ timeoutSeconds: 30 });
    late.state.sendHook = () => { late.state.now += 500; };
    await expectCode(run(late, { deadlineMs: late.state.now + 500 }), "STATEMENT_TIMEOUT");
    expect(late.calls.send).toBe(1);
  });

  it("propagates cancellation during in-flight fetch and streaming reads as QUERY_CANCELLED in NULL mode", async () => {
    const routeJson = JSON.stringify({
      id: "route-a",
      version: "v1",
      provider: "openai",
      origin: "http://127.0.0.1:11434",
      logsDisabled: true,
      cacheDisabled: true,
      retriesDisabled: true,
      timeoutMs: 1000,
      models: [
        {
          name: "adapter-model",
          purposes: ["SUMMARIZE", "COMPLETE"],
          fields: ["text"],
          inputTokenLimit: 100,
          maxTokens: 10,
          inputMicrosPerMillion: 1_000_000,
          outputMicrosPerMillion: 1_000_000,
        },
      ],
    });
    for (const kind of ["fetch", "stream"] as const) {
      const f = makeFixture({
        env: { ...defaultEnv, AI_ROUTE_JSON: routeJson },
        context: { row_error_mode: "NULL" },
      });
      const controller = new AbortController();
      let requests = 0;
      let fetchSignal: AbortSignal | undefined;
      let cancelled = false;
      let markRequest!: () => void;
      const requestStarted = new Promise<void>((resolve) => {
        markRequest = resolve;
      });
      f.deps.adapter = (incoming) =>
        createAiAdapter(incoming, (_url, init) => {
          requests++;
          fetchSignal = init.signal ?? undefined;
          markRequest();
          if (kind === "fetch") return new Promise<Response>(() => undefined);
          return Promise.resolve(
            new Response(
              new ReadableStream<Uint8Array>({
                start(streamController) {
                  streamController.enqueue(new TextEncoder().encode('{"choices":'));
                },
                cancel() {
                  cancelled = true;
                },
              }),
              { status: 200 },
            ),
          );
        });
      const running = run(f, { signal: controller.signal });
      await requestStarted;
      if (kind === "stream") {
        await Promise.resolve();
        await Promise.resolve();
      }
      controller.abort();
      await expectCode(running, "QUERY_CANCELLED");
      expect(requests, kind).toBe(1);
      expect(fetchSignal?.aborted, kind).toBe(true);
      if (kind === "stream") {
        await Promise.resolve();
        await Promise.resolve();
        expect(cancelled, kind).toBe(true);
      }
      const rows = history(f);
      expect(rows, kind).toHaveLength(1);
      expect(rows[0], kind).toMatchObject({
        state: "SETTLEMENT_PENDING",
        reservedMicros: 110,
        inputTokens: null,
        outputTokens: null,
        estimatedMicros: null,
      });
      expect(f.sql("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"], kind).toBe(110);
    }
  });

  it("settles unsent reservations at zero without HTTP sends when cancelled in NULL mode", async () => {
    const f = makeFixture({ context: { row_error_mode: "NULL" } });
    const controller = new AbortController();
    f.state.syncHook = () => { controller.abort(); };
    await expectCode(run(f, { signal: controller.signal }), "QUERY_CANCELLED");
    expect(f.calls.send).toBe(0);
    const rows = history(f);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      state: "FAILED",
      reservedMicros: 1000,
      estimatedMicros: 0,
      inputTokens: null,
      outputTokens: null,
    });
    expect(f.sql("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"]).toBe(0);
  });

  it("runs AI_EMBED with the registered model dimension, fixed output type, and EMBED ledger accounting", async () => {
    const f = makeFixture({
      context: { purposes: ["EMBED"], dimension: 3 },
      inputValues: ["hello"],
    });
    f.state.reply = {
      status: "ok",
      text: JSON.stringify({ rows: [{ id: 0, value: [1, 0, 0] }] }),
      inputTokens: 4,
      outputTokens: 0,
      estimatedMicros: 4,
    };
    const result = await run(f, { plan: embedPlan() });
    const decoded = decoderTable(base64ToBytes(result.arrow));
    expect(decoded.schema.fields[1]!.type.toString()).toBe("FixedSizeList[3]<Float32>");
    const vector = decoded.getChildAt(1).get(0) as unknown as ArrayLike<number>;
    expect(Array.from(vector)).toEqual([1, 0, 0]);
    expect(decoded.getChildAt(0).get(0)).toBe("r0");
    expect(f.calls.send).toBe(1);
    expect(history(f)).toMatchObject([
      {
        state: "SUCCEEDED",
        purpose: "EMBED",
        modelId: MODEL,
        inputTokens: 4,
        outputTokens: 0,
        estimatedMicros: 4,
        errorCode: null,
      },
    ]);
  });

  it("rejects an EMBED model without a valid registered dimension before reading or sending", async () => {
    const cases: { dimension: number | null; code: string }[] = [
      { dimension: null, code: "AI_DATA_SCOPE_VIOLATION" },
      { dimension: 0, code: "AUTHORIZATION_UNAVAILABLE" },
      { dimension: 4097, code: "AUTHORIZATION_UNAVAILABLE" },
    ];
    for (const testCase of cases) {
      const f = makeFixture({
        context: { purposes: ["EMBED"], dimension: testCase.dimension },
      });
      await expectCode(run(f, { plan: embedPlan() }), testCase.code);
      expect(f.calls.read, String(testCase.dimension)).toBe(0);
      expect(f.calls.send, String(testCase.dimension)).toBe(0);
    }
  });

  it("fails the whole EMBED statement on a wrong dimension response even in NULL row mode", async () => {
    const f = makeFixture({
      context: { purposes: ["EMBED"], dimension: 3, row_error_mode: "NULL" },
      inputValues: ["hello"],
    });
    f.state.reply = {
      status: "ok",
      text: JSON.stringify({ rows: [{ id: 0, value: [1, 0] }] }),
      inputTokens: 4,
      outputTokens: 0,
      estimatedMicros: 4,
    };
    await expectCode(run(f, { plan: embedPlan() }), "VECTOR_DIMENSION_MISMATCH");
    expect(f.calls.send).toBe(1);
    expect(history(f)).toMatchObject([
      {
        state: "FAILED",
        purpose: "EMBED",
        errorCode: "AI_RESPONSE_INVALID",
        inputTokens: 4,
        outputTokens: 0,
        estimatedMicros: 4,
      },
    ]);
  });

  it("keeps the EMBED output type known for all-null inputs without sending", async () => {
    const f = makeFixture({
      context: { purposes: ["EMBED"], dimension: 3 },
      inputValues: [null],
    });
    const result = await run(f, { plan: embedPlan() });
    const decoded = decoderTable(base64ToBytes(result.arrow));
    expect(decoded.schema.fields[1]!.type.toString()).toBe("FixedSizeList[3]<Float32>");
    expect(decoded.getChildAt(1).get(0)).toBeNull();
    expect(f.calls.send).toBe(0);
    expect(history(f)).toEqual([]);
  });

  it("rejects an EMBED plan without an explicit model name before warehouse access", async () => {
    const f = makeFixture({
      context: { purposes: ["EMBED"], dimension: 3 },
    });
    await expectCode(run(f, { plan: embedPlan(null) }), "INVALID_PARAMETER_VALUE");
    expect(f.calls.bind).toBe(0);
    expect(f.calls.read).toBe(0);
    expect(f.calls.send).toBe(0);
  });

  it("checks cancellation before returning the final result after settlement", async () => {
    const f = makeFixture();
    const controller = new AbortController();
    const originalVerify = f.host.verifyState;
    let aborted = false;
    f.host.verifyState = () => {
      originalVerify();
      if (f.calls.send > 0 && !aborted) {
        aborted = true;
        controller.abort();
      }
    };
    await expectCode(run(f, { signal: controller.signal }), "QUERY_CANCELLED");
    expect(f.calls.send).toBe(1);
    const rows = history(f);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ state: "SUCCEEDED", estimatedMicros: 250 });
  });
});
