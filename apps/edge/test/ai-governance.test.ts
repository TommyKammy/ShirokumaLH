import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { afterEach, describe, expect, it } from "vitest";
import {
  invokeGovernedAi,
  invokeSqlBatch,
  preflightAiSql,
  readGovernedAiHistory,
  validateAiModelRegistration,
  type AiEnvSettings,
  type AiGovernanceDeps,
  type AiInvokeRequest,
} from "../src/ai/governance";
import type { AiAdapter, AiResult } from "../src/ai/adapter";
import {
  AiLedger,
  type AiHistoryEntry,
  type AiLedgerSql,
  type AiLedgerTransaction,
} from "../src/ai/ledger";
import { AccountService, MemoryLog, type PhysicalTables } from "../src/account/service";
import type { AiContext, Entry, ResultSet } from "../src/core/types";
import { CoreFailure } from "../src/core/wasm";

const USER = "1".repeat(32);
const ROLE = "2".repeat(32);
const OTHER_ROLE = "3".repeat(32);
const MODEL = "4".repeat(32);
const TABLE = "5".repeat(32);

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
    purposes: ["ASSISTANT", "COMPLETE"],
    dimension: null,
    table_id: TABLE,
    metadata: { objectName: "DB.S.T", columnNames: ["ID"], columnTypes: ["NUMBER"] },
    ...overrides,
  };
}

function makeLedger(): {
  ledger: AiLedger;
  query: (text: string, ...args: (string | number | null)[]) => Record<string, unknown>[];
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
  return { ledger: new AiLedger(sql, transaction), query: sql, close: () => db.close() };
}

function deferred<T = void>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function codeOf(error: unknown): string | undefined {
  return error instanceof CoreFailure ? error.code : undefined;
}

async function expectFailure(promise: Promise<unknown>, code: string): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    expect(codeOf(error)).toBe(code);
    return error;
  }
  throw new Error(`expected ${code}`);
}

interface FixtureOptions {
  context?: AiContext;
  env?: AiEnvSettings;
  result?: AiResult | ((attempt: number) => AiResult | Promise<AiResult>);
  timeoutMs?: number;
  reservedMicros?: number;
  sync?: () => Promise<void>;
}

function fixture(options: FixtureOptions = {}) {
  const db = makeLedger();
  let context = options.context ?? defaultContext();
  let env: AiEnvSettings = options.env ?? {
    AI_ROUTE_JSON: "{\"id\":\"route-a\",\"version\":\"v1\",\"origin\":\"https://a.example\"}",
    AI_API_TOKEN: "token-that-must-not-leak",
    AI_DAILY_BUDGET_MICROS: "1000000",
  };
  let now = 1_700_000_000_000;
  const sends: number[] = [];
  const fieldsSeen: Record<string, unknown>[] = [];
  const prepareSqlFlags: boolean[] = [];
  const contexts: { session: string; model?: string; table?: string }[] = [];
  const adapterResults: Array<AiResult | ((attempt: number) => AiResult | Promise<AiResult>)> = [];
  if (options.result !== undefined) adapterResults.push(options.result);
  let attemptCount = 0;
  let adapterCalls = 0;
  let checkModelError: unknown;
  let prepareError: unknown;
  let syncImpl = options.sync;
  let beforeContext: (() => void) | undefined;

  const adapter: AiAdapter = {
    id: "route-a",
    version: "v1",
    timeoutMs: options.timeoutMs ?? 1000,
    checkModel() {
      if (checkModelError !== undefined) throw checkModelError;
    },
    prepare(_name, _purpose, fields, _scope, sqlBatch) {
      prepareSqlFlags.push(sqlBatch === true);
      if (prepareError !== undefined) throw prepareError;
      fieldsSeen.push(structuredClone(fields));
      return {
        reservedMicros: options.reservedMicros ?? 1000,
        async send(timeoutMs: number): Promise<AiResult> {
          sends.push(timeoutMs);
          const current = adapterResults.length > 0 ? adapterResults.shift()! : options.result;
          if (current === undefined) {
            return {
              status: "ok",
              text: "answer",
              inputTokens: 10,
              outputTokens: 5,
              estimatedMicros: 250,
            };
          }
          return typeof current === "function" ? current(attemptCount++) : current;
        },
      };
    },
  };

  let adapterFactory: ((incoming: object) => AiAdapter) =
    (incoming) => {
      adapterCalls++;
      const route = (incoming as Record<string, unknown>)["AI_ROUTE_JSON"];
      if (typeof route !== "string" || route.length === 0) {
        throw Object.assign(new Error("route-config-secret"), { code: "AI_UNAVAILABLE" });
      }
      return adapter;
    };

  const deps: AiGovernanceDeps = {
    env: () => env,
    context: (query) => {
      contexts.push(query);
      beforeContext?.();
      return structuredClone(context);
    },
    adapter: (incoming) => adapterFactory(incoming),
    ledger: () => db.ledger,
    ...(syncImpl === undefined ? {} : { sync: () => syncImpl!() }),
    now: () => now,
  };

  const request = {
    model: "MY_AI",
    purpose: "ASSISTANT" as const,
    caller: "SQL" as const,
    queryId: "01234567-89ab-4def-8123-456789abcdef",
    allowed: ["read", "egress"] as import("../src/core/types").Capability[],
    table: "DB.S.T",
    deadlineMs: now + 10_000,
  };

  return {
    deps,
    ledger: db.ledger,
    query: db.query,
    env,
    request,
    sends,
    fieldsSeen,
    prepareSqlFlags,
    contexts,
    close: db.close,
    setContext(next: AiContext) {
      context = next;
    },
    setEnv(next: AiEnvSettings) {
      env = next;
    },
    setRouteJson(routeJson: string) {
      env = { ...env, AI_ROUTE_JSON: routeJson };
    },
    setNow(next: number) {
      now = next;
    },
    advance(ms: number) {
      now += ms;
    },
    setResult(result: AiResult | ((attempt: number) => AiResult | Promise<AiResult>)) {
      adapterResults.push(result);
    },
    setSync(next: (() => Promise<void>) | undefined) {
      syncImpl = next;
      deps.sync = next === undefined ? undefined : () => next!();
      if (next === undefined) delete (deps as { sync?: unknown }).sync;
    },
    setBeforeContext(next: (() => void) | undefined) {
      beforeContext = next;
    },
    setCheckModelError(error: unknown) {
      checkModelError = error;
    },
    setPrepareError(error: unknown) {
      prepareError = error;
    },
    setAdapterFactory(next: typeof adapterFactory) {
      adapterFactory = next;
    },
    get adapterCalls() {
      return adapterCalls;
    },
  };
}

const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

function setup(options: FixtureOptions = {}) {
  const f = fixture(options);
  cleanups.push(f.close);
  return f;
}

describe("AI governed invocation", () => {
  it("authorizes from catalog metadata, reserves before sending, and records the settled attempt", async () => {
    const f = setup();
    const text = await invokeGovernedAi(f.deps, "session", f.request);
    expect(text).toBe("answer");
    expect(f.sends).toEqual([1000]);
    const expectedFields = {
      objectName: "DB.S.T",
      columnNames: ["ID"],
      columnTypes: ["NUMBER"],
    };
    expect(f.fieldsSeen.length).toBeGreaterThan(0);
    expect(f.fieldsSeen.every((fields) => JSON.stringify(fields) === JSON.stringify(expectedFields))).toBe(true);
    const history = f.ledger.history(USER, false);
    expect(history).toHaveLength(1);
    const row = history[0]!;
    expect(row.state).toBe("SUCCEEDED");
    expect(row.queryId).toBe(f.request.queryId);
    expect(row.userId).toBe(USER);
    expect(row.primaryRoleId).toBe(ROLE);
    expect(row.modelId).toBe(MODEL);
    expect(row.purpose).toBe("ASSISTANT");
    expect(row.route).toBe("route-a");
    expect(row.pricingVersion).toBe("v1");
    expect(row.reservedMicros).toBe(1000);
    expect(row.inputTokens).toBe(10);
    expect(row.outputTokens).toBe(5);
    expect(row.estimatedMicros).toBe(250);
    expect(row.errorCode).toBeNull();
  });

  it("allows metadata-only only for ASSISTANT and requires MASKED_DATA for free text", async () => {
    const f = setup({
      context: defaultContext({ scope: "METADATA_ONLY" }),
    });
    expect(await invokeGovernedAi(f.deps, "session", f.request)).toBe("answer");
    expect(
      f.fieldsSeen.every(
        (fields) =>
          JSON.stringify(fields) ===
          JSON.stringify({
            objectName: "DB.S.T",
            columnNames: ["ID"],
            columnTypes: ["NUMBER"],
          }),
      ),
    ).toBe(true);

    f.setResult({ status: "ok", text: "unused", inputTokens: 1, outputTokens: 1, estimatedMicros: 1 });
    const error = await expectFailure(
      invokeGovernedAi(f.deps, "session", { ...f.request, text: "free text" }),
      "AI_DATA_SCOPE_VIOLATION",
    );
    expect(String(error)).not.toContain("free text");
    expect(f.sends).toHaveLength(1);

    const complete = fixture({
      context: defaultContext({ scope: "MASKED_DATA" }),
    });
    cleanups.push(complete.close);
    await expectFailure(
      invokeGovernedAi(complete.deps, "session", { ...complete.request, purpose: "COMPLETE" }),
      "AI_DATA_SCOPE_VIOLATION",
    );
    expect(complete.sends).toHaveLength(0);
  });

  it("requires both read and egress scopes whenever allowed is present and for CLI and MCP callers", async () => {
    const f = setup();
    await expectFailure(
      invokeGovernedAi(f.deps, "session", { ...f.request, caller: "CLI", allowed: ["read"] }),
      "INSUFFICIENT_PRIVILEGES",
    );
    await expectFailure(
      invokeGovernedAi(f.deps, "session", { ...f.request, caller: "MCP", allowed: undefined }),
      "INSUFFICIENT_PRIVILEGES",
    );
    await expectFailure(
      invokeGovernedAi(f.deps, "session", { ...f.request, caller: "SQL", allowed: ["read"] }),
      "INSUFFICIENT_PRIVILEGES",
    );
    await expectFailure(
      invokeGovernedAi(f.deps, "session", { ...f.request, caller: "WORKBENCH", allowed: ["read"] }),
      "INSUFFICIENT_PRIVILEGES",
    );
    expect(f.sends).toHaveLength(0);
    const rejected = f.ledger.history(USER, false);
    expect(rejected).toHaveLength(4);
    expect(rejected.every((row) => row.state === "REJECTED" && row.reservedMicros === 0)).toBe(true);
    expect(rejected.every((row) => row.errorCode === "INSUFFICIENT_PRIVILEGES")).toBe(true);

    expect(
      await invokeGovernedAi(f.deps, "session", {
        ...f.request,
        caller: "CLI",
        allowed: ["read", "egress"],
      }),
    ).toBe("answer");
    expect(f.sends).toHaveLength(1);
  });

  it("generates a SQL query ID when absent", async () => {
    const f = setup();
    const { queryId, ...withoutQuery } = f.request;
    expect(queryId).toBeDefined();
    await invokeGovernedAi(f.deps, "session", withoutQuery);
    const row = f.ledger.history(USER, false)[0]!;
    expect(row.queryId).toMatch(/^[0-9a-f-]{36}$/);
  });

  it("fails closed with sanitized errors when disabled or route config is absent or invalid", async () => {
    const disabled = setup({ context: defaultContext({ enabled: false }) });
    const error = await expectFailure(
      invokeGovernedAi(disabled.deps, "session", disabled.request),
      "AI_UNAVAILABLE",
    );
    expect(String((error as Error).message)).not.toContain("secret");
    expect(disabled.sends).toHaveLength(0);
    const rows = disabled.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("REJECTED");
    expect(rows[0]!.modelId).toBe(MODEL);
    expect(rows[0]!.route).toBeNull();
    expect(rows[0]!.errorCode).toBe("AI_UNAVAILABLE");

    const absent = setup({ env: {} });
    const absentError = await expectFailure(
      invokeGovernedAi(absent.deps, "session", absent.request),
      "AI_UNAVAILABLE",
    );
    expect(String(absentError)).not.toContain("route-config-secret");
    expect(absent.sends).toHaveLength(0);
    expect(absent.ledger.history(USER, false)[0]!.errorCode).toBe("AI_UNAVAILABLE");

    const badBudget = setup({
      env: { AI_ROUTE_JSON: "{}", AI_API_TOKEN: "x", AI_DAILY_BUDGET_MICROS: "1.5" },
    });
    await expectFailure(
      invokeGovernedAi(badBudget.deps, "session", badBudget.request),
      "AI_UNAVAILABLE",
    );
    expect(badBudget.sends).toHaveLength(0);
  });

  it("stops before sending when authorization is revoked while the reservation sync is in flight", async () => {
    const f = setup();
    const hold = deferred<void>();
    f.setSync(() => hold.promise);
    const running = invokeGovernedAi(f.deps, "session", f.request);
    await Promise.resolve();
    await Promise.resolve();
    f.setContext(defaultContext({ roles: [ROLE] }));
    hold.resolve();
    await expectFailure(running, "AUTHORIZATION_UNAVAILABLE");
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.estimatedMicros).toBe(0);
    expect(rows[0]!.errorCode).toBe("AUTHORIZATION_UNAVAILABLE");
  });

  it("retries only on an explicit retry, with a fresh attempt and a separate reservation", async () => {
    const f = setup({
      result: (attempt) =>
        attempt === 0
          ? { status: "retry", code: "AI_UNAVAILABLE", inputTokens: 2, outputTokens: 0, estimatedMicros: 30 }
          : { status: "ok", text: "after-retry", inputTokens: 4, outputTokens: 3, estimatedMicros: 70 },
    });
    const text = await invokeGovernedAi(f.deps, "session", f.request);
    expect(text).toBe("after-retry");
    expect(f.sends).toHaveLength(2);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(2);
    expect(rows[0]!.attemptId).not.toBe(rows[1]!.attemptId);
    expect(rows[0]!.requestId).toBe(rows[1]!.requestId);
    expect(rows.map((row) => row.state).sort()).toEqual(["FAILED", "SUCCEEDED"]);
    expect(rows.reduce((sum, row) => sum + row.reservedMicros, 0)).toBe(2000);
    expect(rows.find((row) => row.state === "FAILED")!.estimatedMicros).toBe(30);
    expect(rows.find((row) => row.state === "SUCCEEDED")!.estimatedMicros).toBe(70);
  });

  it("keeps unknown-cost retry attempts held and only retries once", async () => {
    const f = setup({
      result: (attempt) =>
        attempt === 0
          ? { status: "retry", code: "AI_UNAVAILABLE" }
          : { status: "ok", text: "second", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 },
    });
    expect(await invokeGovernedAi(f.deps, "session", f.request)).toBe("second");
    expect(f.sends).toHaveLength(2);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(2);
    const pending = rows.find((row) => row.state === "SETTLEMENT_PENDING");
    expect(pending).toBeDefined();
    expect(pending!.estimatedMicros).toBeNull();
    expect(pending!.reservedMicros).toBe(1000);

    const twice = setup({
      result: { status: "retry", code: "AI_UNAVAILABLE" },
    });
    await expectFailure(invokeGovernedAi(twice.deps, "session", twice.request), "AI_UNAVAILABLE");
    expect(twice.sends).toHaveLength(2);
    expect(twice.ledger.history(USER, false)).toHaveLength(2);
  });

  it("does not auto-resend unknown results or valid outputs with unknown usage", async () => {
    const unknown = setup({ result: { status: "unknown", code: "STATEMENT_TIMEOUT" } });
    await expectFailure(
      invokeGovernedAi(unknown.deps, "session", unknown.request),
      "STATEMENT_TIMEOUT",
    );
    expect(unknown.sends).toHaveLength(1);
    const unknownRows = unknown.ledger.history(USER, false);
    expect(unknownRows).toHaveLength(1);
    expect(unknownRows[0]!.state).toBe("SETTLEMENT_PENDING");
    expect(unknownRows[0]!.estimatedMicros).toBeNull();
    expect(unknownRows[0]!.reservedMicros).toBe(1000);

    const okUnknownUsage = setup({
      result: { status: "ok", text: "answer-without-usage" },
    });
    expect(await invokeGovernedAi(okUnknownUsage.deps, "session", okUnknownUsage.request)).toBe(
      "answer-without-usage",
    );
    expect(okUnknownUsage.sends).toHaveLength(1);
    const rows = okUnknownUsage.ledger.history(USER, false);
    expect(rows[0]!.state).toBe("SETTLEMENT_PENDING");
    expect(rows[0]!.estimatedMicros).toBeNull();
    expect(rows[0]!.reservedMicros).toBe(1000);
  });

  it("stops a retry when the subject, model, table, route, or budget changes", async () => {
    const retry = setup({
      result: (attempt) =>
        attempt === 0
          ? { status: "retry", code: "AI_UNAVAILABLE", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 }
          : { status: "ok", text: "should-not-send", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 },
    });
    let calls = 0;
    retry.setBeforeContext(() => {
      calls++;
      if (calls === 3) retry.setContext(defaultContext({ roles: [ROLE] }));
    });
    await expectFailure(invokeGovernedAi(retry.deps, "session", retry.request), "AUTHORIZATION_UNAVAILABLE");
    expect(retry.sends).toHaveLength(1);
    const rows = retry.ledger.history(USER, false);
    expect(rows).toHaveLength(2);
    expect(rows.some((row) => row.state === "REJECTED" && row.errorCode === "AUTHORIZATION_UNAVAILABLE")).toBe(true);
  });

  it("compares the exact deployment route JSON during sync and retry", async () => {
    const changedRoute =
      "{\"id\":\"route-a\",\"version\":\"v1\",\"origin\":\"https://b.example\",\"rate\":1}";
    const f = setup({
      env: {
        AI_ROUTE_JSON:
          "{\"id\":\"route-a\",\"version\":\"v1\",\"origin\":\"https://a.example\",\"rate\":1}",
        AI_API_TOKEN: "token",
        AI_DAILY_BUDGET_MICROS: "1000000",
      },
    });
    f.setSync(async () => {
      f.setRouteJson(changedRoute);
    });
    await expectFailure(invokeGovernedAi(f.deps, "session", f.request), "AI_UNAVAILABLE");
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.estimatedMicros).toBe(0);
    expect(rows[0]!.errorCode).toBe("AI_UNAVAILABLE");

    const retry = setup({
      env: {
        AI_ROUTE_JSON:
          "{\"id\":\"route-a\",\"version\":\"v1\",\"origin\":\"https://a.example\",\"rate\":1}",
        AI_API_TOKEN: "token",
        AI_DAILY_BUDGET_MICROS: "1000000",
      },
      result: (attempt) =>
        attempt === 0
          ? { status: "retry", code: "AI_UNAVAILABLE", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 }
          : { status: "ok", text: "should-not-send", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 },
    });
    let calls = 0;
    retry.setBeforeContext(() => {
      calls++;
      if (calls === 3) retry.setRouteJson(changedRoute);
    });
    await expectFailure(invokeGovernedAi(retry.deps, "session", retry.request), "AI_UNAVAILABLE");
    expect(retry.sends).toHaveLength(1);
    const retryRows = retry.ledger.history(USER, false);
    expect(retryRows).toHaveLength(2);
    expect(retryRows.some((row) => row.state === "REJECTED" && row.errorCode === "AI_UNAVAILABLE")).toBe(true);
  });

  it("never attributes a retry rejection to a newly switched principal", async () => {
    const retry = setup({
      result: (attempt) =>
        attempt === 0
          ? { status: "retry", code: "AI_UNAVAILABLE", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 }
          : { status: "ok", text: "should-not-send", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 },
    });
    const newUser = "6".repeat(32);
    const newRole = "7".repeat(32);
    let calls = 0;
    retry.setBeforeContext(() => {
      calls++;
      if (calls === 3) {
        retry.setContext(
          defaultContext({
            user_id: newUser,
            primary_role_id: newRole,
            roles: [newRole],
          }),
        );
      }
    });
    await expectFailure(invokeGovernedAi(retry.deps, "session", retry.request), "AUTHORIZATION_UNAVAILABLE");
    expect(retry.sends).toHaveLength(1);
    const rows = retry.ledger.history(newUser, false);
    expect(rows).toHaveLength(0);
    const own = retry.ledger.history(USER, false);
    expect(own).toHaveLength(2);
    expect(own.some((row) => row.state === "REJECTED" && row.errorCode === "AUTHORIZATION_UNAVAILABLE")).toBe(true);
  });

  it("fails unsent at UTC midnight before POST and settles sent attempts on the original day", async () => {
    const day = 86_400_000;
    const midnight = 1_700_006_400_000;
    const start = midnight - 10;
    const originalDay = Math.floor(start / day);
    const crossed = setup();
    crossed.setNow(start);
    crossed.setSync(async () => {
      crossed.advance(20);
    });
    await expectFailure(
      invokeGovernedAi(crossed.deps, "session", { ...crossed.request, deadlineMs: start + 100_000 }),
      "AI_UNAVAILABLE",
    );
    expect(crossed.sends).toHaveLength(0);
    const crossedRows = crossed.ledger.history(USER, false);
    expect(crossedRows).toHaveLength(1);
    expect(crossedRows[0]!.state).toBe("FAILED");
    expect(crossedRows[0]!.estimatedMicros).toBe(0);
    const daysAfterReject = crossed
      .query("SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day")
      .map((row) => ({
        day: Number(row.utc_day),
        settled: Number(row.settled_micros),
        held: Number(row.held_micros),
      }));
    expect(daysAfterReject).toEqual([{ day: originalDay, settled: 0, held: 0 }]);

    const sent = setup();
    sent.setNow(start);
    sent.setResult(async () => {
      sent.advance(20);
      return { status: "ok", text: "late-settlement", inputTokens: 1, outputTokens: 1, estimatedMicros: 250 };
    });
    expect(
      await invokeGovernedAi(sent.deps, "session", { ...sent.request, deadlineMs: start + 100_000 }),
    ).toBe("late-settlement");
    expect(sent.sends).toHaveLength(1);
    const sentRows = sent.ledger.history(USER, false);
    expect(sentRows).toHaveLength(1);
    expect(sentRows[0]!.state).toBe("SUCCEEDED");
    expect(sentRows[0]!.estimatedMicros).toBe(250);
    const daysAfterSend = sent
      .query("SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day")
      .map((row) => ({
        day: Number(row.utc_day),
        settled: Number(row.settled_micros),
        held: Number(row.held_micros),
      }));
    expect(daysAfterSend).toEqual([{ day: originalDay, settled: 250, held: 0 }]);
  });

  it("enforces the daily budget and rejects invalid or expired requests before sending", async () => {
    const budget = setup({
      env: { AI_ROUTE_JSON: "{}", AI_API_TOKEN: "x", AI_DAILY_BUDGET_MICROS: "500" },
    });
    await expectFailure(
      invokeGovernedAi(budget.deps, "session", budget.request),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(budget.sends).toHaveLength(0);
    const budgetRows = budget.ledger.history(USER, false);
    expect(budgetRows).toHaveLength(1);
    expect(budgetRows[0]!.state).toBe("REJECTED");
    expect(budgetRows[0]!.errorCode).toBe("RESOURCE_LIMIT_EXCEEDED");

    const expired = setup();
    await expectFailure(
      invokeGovernedAi(expired.deps, "session", { ...expired.request, deadlineMs: 1_700_000_000_000 }),
      "STATEMENT_TIMEOUT",
    );
    expect(expired.sends).toHaveLength(0);

    const expiresDuringSync = setup({
      sync: async () => {
        expiresDuringSync.advance(20_000);
      },
    });
    await expectFailure(
      invokeGovernedAi(expiresDuringSync.deps, "session", expiresDuringSync.request),
      "STATEMENT_TIMEOUT",
    );
    expect(expiresDuringSync.sends).toHaveLength(0);
    const rows = expiresDuringSync.ledger.history(USER, false);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.estimatedMicros).toBe(0);
  });

  it("holds the reservation and stops when the adapter send times out", async () => {
    const f = setup({
      timeoutMs: 15,
      result: () => new Promise<AiResult>(() => {}),
    });
    await expectFailure(invokeGovernedAi(f.deps, "session", f.request), "STATEMENT_TIMEOUT");
    expect(f.sends).toHaveLength(1);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("SETTLEMENT_PENDING");
    expect(rows[0]!.estimatedMicros).toBeNull();
  });

  it("propagates cancellation as QUERY_CANCELLED, aborts in-flight sends promptly, and holds sent unknown reservations", async () => {
    const f = setup({
      timeoutMs: 1000,
      result: () => new Promise<AiResult>(() => undefined),
    });
    const controller = new AbortController();
    const running = invokeGovernedAi(f.deps, "session", {
      ...f.request,
      signal: controller.signal,
    });
    controller.abort();
    await expectFailure(running, "QUERY_CANCELLED");
    expect(f.sends).toHaveLength(1);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("SETTLEMENT_PENDING");
    expect(rows[0]!.estimatedMicros).toBeNull();
    expect(rows[0]!.reservedMicros).toBe(1000);
  });

  it("settles unsent reservations at zero and sends nothing when cancelled during sync", async () => {
    const f = setup({
      sync: () => new Promise<void>(() => undefined),
    });
    const controller = new AbortController();
    const running = invokeGovernedAi(f.deps, "session", {
      ...f.request,
      signal: controller.signal,
    });
    controller.abort();
    await expectFailure(running, "QUERY_CANCELLED");
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.estimatedMicros).toBe(0);
    expect(rows[0]!.reservedMicros).toBe(1000);
    expect(f.query("SELECT held_micros FROM ai_ledger_day")[0]?.["held_micros"]).toBe(0);
  });

  it("checks cancellation before a 429 retry and before returning a settled result", async () => {
    for (const scenario of ["retry", "return"] as const) {
      const f = setup({
        result: scenario === "retry"
          ? { status: "retry", code: "AI_UNAVAILABLE", inputTokens: 1, outputTokens: 1, estimatedMicros: 10 }
          : { status: "ok", text: "answer", inputTokens: 10, outputTokens: 5, estimatedMicros: 250 },
      });
      const controller = new AbortController();
      const originalLedger = f.deps.ledger;
      let settles = 0;
      f.deps.ledger = () => {
        const ledger = originalLedger();
        return {
          reserve: (meta, amount, dailyLimit) => ledger.reserve(meta, amount, dailyLimit),
          reject: (meta, code) => ledger.reject(meta, code),
          settle: (attemptId, result) => {
            ledger.settle(attemptId, result);
            settles++;
            if (settles === 1) controller.abort();
          },
          history: (userId, monitorUsage) => ledger.history(userId, monitorUsage),
        };
      };
      await expectFailure(
        invokeGovernedAi(f.deps, "session", {
          ...f.request,
          signal: controller.signal,
        }),
        "QUERY_CANCELLED",
      );
      expect(f.sends, scenario).toHaveLength(1);
      const rows = f.ledger.history(USER, false);
      expect(rows, scenario).toHaveLength(1);
      if (scenario === "return") {
        expect(rows[0]!.state).toBe("SUCCEEDED");
      } else {
        expect(rows[0]!.state).toBe("FAILED");
      }
    }
  });

  it("records malformed requests with valid caller and purpose without storing extra fields or sensitive values", async () => {
    const f = setup();
    const bad = { ...f.request, metadata: { objectName: "forged-secret-value" } } as unknown as typeof f.request;
    await expectFailure(invokeGovernedAi(f.deps, "session", bad), "INVALID_PARAMETER_VALUE");
    expect(f.contexts).toHaveLength(1);
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, true);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("REJECTED");
    expect(rows[0]!.errorCode).toBe("INVALID_PARAMETER_VALUE");
    expect(rows[0]!.userId).toBe(USER);
    expect(rows[0]!.modelId).toBeNull();
    expect(rows[0]!.route).toBeNull();
    expect(Object.keys(rows[0]!).sort()).toEqual([
      "at", "attemptId", "caller", "errorCode", "estimatedMicros", "inputTokens",
      "modelId", "neurons", "outputTokens", "pricingVersion", "primaryRoleId",
      "purpose", "queryId", "requestId", "reservedMicros", "route", "state", "userId",
    ]);
    expect((rows[0] as unknown as Record<string, unknown>)["metadata"]).toBeUndefined();
    expect(JSON.stringify(rows[0])).not.toContain("forged-secret-value");
  });

  it("checks deployment allowlists for model registration", () => {
    const f = setup();
    expect(() =>
      validateAiModelRegistration(
        {
          env: () => ({ AI_ROUTE_JSON: "{}", AI_API_TOKEN: "x" }),
          adapter: (env) => f.deps.adapter(env),
        },
        { name: "adapter-model", purposes: ["COMPLETE"], dimension: null },
      ),
    ).not.toThrow();
    f.setCheckModelError(Object.assign(new Error("not allowed"), { code: "AI_DATA_SCOPE_VIOLATION" }));
    expect(() =>
      validateAiModelRegistration(
        {
          env: () => ({ AI_ROUTE_JSON: "{}", AI_API_TOKEN: "x" }),
          adapter: (env) => f.deps.adapter(env),
        },
        { name: "adapter-model", purposes: ["COMPLETE"], dimension: null },
      ),
    ).toThrow(CoreFailure);
    expect(() =>
      validateAiModelRegistration(
        {
          env: () => ({}),
          adapter: (env) => f.deps.adapter(env),
        },
        { name: "adapter-model", purposes: ["COMPLETE"], dimension: null },
      ),
    ).toThrow(CoreFailure);
  });
});

describe("AI SQL governance boundary", () => {
  function sqlRequest(overrides: Partial<AiInvokeRequest> = {}): AiInvokeRequest {
    return {
      model: "MY_AI",
      purpose: "COMPLETE",
      caller: "SQL",
      queryId: "01234567-89ab-4def-8123-456789abcdef",
      allowed: ["read", "egress"],
      text: "",
      deadlineMs: 1_700_000_010_000,
      ...overrides,
    };
  }

  function expectSyncFailure(fn: () => unknown, code: string): void {
    let caught: unknown;
    try {
      fn();
    } catch (error) {
      caught = error;
    }
    expect(codeOf(caught)).toBe(code);
  }

  it("preflights SQL authorization, fields, and route without reserving or sending", () => {
    const f = setup();
    preflightAiSql(f.deps, "session", sqlRequest());
    expect(f.sends).toHaveLength(0);
    expect(f.ledger.history(USER, true)).toHaveLength(0);
    expect(f.fieldsSeen).toEqual([{ text: "" }]);
    expect(f.prepareSqlFlags).toEqual([true]);
    expect(f.query("SELECT * FROM ai_ledger_day")).toHaveLength(0);
  });

  it("records SQL preflight rejections for disabled, scope denial, missing model, and missing route", () => {
    const disabled = setup({ context: defaultContext({ enabled: false }) });
    expectSyncFailure(
      () => preflightAiSql(disabled.deps, "session", sqlRequest()),
      "AI_UNAVAILABLE",
    );
    expect(disabled.sends).toHaveLength(0);
    const disabledRows = disabled.ledger.history(USER, false);
    expect(disabledRows).toHaveLength(1);
    expect(disabledRows[0]!.state).toBe("REJECTED");
    expect(disabledRows[0]!.errorCode).toBe("AI_UNAVAILABLE");
    expect(disabledRows[0]!.reservedMicros).toBe(0);
    expect(disabled.query("SELECT * FROM ai_ledger_day")).toHaveLength(0);

    const deniedScope = setup({ context: defaultContext({ scope: "METADATA_ONLY" }) });
    expectSyncFailure(
      () => preflightAiSql(deniedScope.deps, "session", sqlRequest()),
      "AI_DATA_SCOPE_VIOLATION",
    );
    const scopeRows = deniedScope.ledger.history(USER, false);
    expect(scopeRows).toHaveLength(1);
    expect(scopeRows[0]!.state).toBe("REJECTED");
    expect(scopeRows[0]!.errorCode).toBe("AI_DATA_SCOPE_VIOLATION");
    expect(deniedScope.sends).toHaveLength(0);

    const missingModel = setup();
    const baseContext = missingModel.deps.context;
    missingModel.deps.context = (query) => {
      if (query.model !== undefined) {
        throw Object.assign(new Error("hidden model"), { code: "OBJECT_NOT_FOUND" });
      }
      return baseContext(query);
    };
    expectSyncFailure(
      () => preflightAiSql(missingModel.deps, "session", sqlRequest()),
      "OBJECT_NOT_FOUND",
    );
    const modelRows = missingModel.ledger.history(USER, false);
    expect(modelRows).toHaveLength(1);
    expect(modelRows[0]!.state).toBe("REJECTED");
    expect(modelRows[0]!.errorCode).toBe("OBJECT_NOT_FOUND");
    expect(modelRows[0]!.modelId).toBeNull();
    expect(modelRows[0]!.route).toBeNull();
    expect(missingModel.sends).toHaveLength(0);

    const missingRoute = setup({ env: {} });
    expectSyncFailure(
      () => preflightAiSql(missingRoute.deps, "session", sqlRequest()),
      "AI_UNAVAILABLE",
    );
    const routeRows = missingRoute.ledger.history(USER, false);
    expect(routeRows).toHaveLength(1);
    expect(routeRows[0]!.state).toBe("REJECTED");
    expect(routeRows[0]!.errorCode).toBe("AI_UNAVAILABLE");
    expect(routeRows[0]!.modelId).toBe(MODEL);
    expect(routeRows[0]!.route).toBeNull();
    expect(missingRoute.sends).toHaveLength(0);
    expect(missingRoute.query("SELECT * FROM ai_ledger_day")).toHaveLength(0);
  });

  it("settles and returns valid SQL batch replies with the SQL instruction flag", async () => {
    const replyText = "{\"rows\":[{\"id\":0,\"value\":\"yes\"}]}";
    const f = setup({
      result: {
        status: "ok",
        text: replyText,
        inputTokens: 10,
        outputTokens: 5,
        estimatedMicros: 250,
      },
    });
    const batch = JSON.stringify({
      purpose: "COMPLETE",
      rows: [{ id: 0, args: ["hello"] }],
    });
    const seen: string[] = [];
    const reply = await invokeSqlBatch(
      f.deps,
      "session",
      sqlRequest({ text: batch }),
      (value) => {
        seen.push(value);
        return value === replyText;
      },
    );
    expect(reply).toBe(replyText);
    expect(seen).toEqual([replyText]);
    expect(f.sends).toHaveLength(1);
    expect(f.fieldsSeen.length).toBeGreaterThan(0);
    expect(
      f.fieldsSeen.every((fields) => JSON.stringify(fields) === JSON.stringify({ text: batch })),
    ).toBe(true);
    expect(f.prepareSqlFlags.length).toBeGreaterThan(0);
    expect(f.prepareSqlFlags.every((flag) => flag)).toBe(true);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("SUCCEEDED");
    expect(rows[0]!.errorCode).toBeNull();
    expect(rows[0]!.inputTokens).toBe(10);
    expect(rows[0]!.outputTokens).toBe(5);
    expect(rows[0]!.estimatedMicros).toBe(250);
  });

  it("records FAILED AI_RESPONSE_INVALID for invalid SQL reply text and returns the raw reply", async () => {
    const f = setup({
      result: {
        status: "ok",
        text: "not-json",
        inputTokens: 10,
        outputTokens: 5,
        estimatedMicros: 250,
      },
    });
    const reply = await invokeSqlBatch(
      f.deps,
      "session",
      sqlRequest({ text: "{\"purpose\":\"COMPLETE\",\"rows\":[{\"id\":0,\"args\":[\"hi\"]}]}" }),
      () => false,
    );
    expect(reply).toBe("not-json");
    expect(f.sends).toHaveLength(1);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.errorCode).toBe("AI_RESPONSE_INVALID");
    expect(rows[0]!.inputTokens).toBe(10);
    expect(rows[0]!.outputTokens).toBe(5);
    expect(rows[0]!.estimatedMicros).toBe(250);
    expect(rows[0]!.reservedMicros).toBe(1000);
  });

  it("keeps unknown-cost invalid SQL replies pending with AI_RESPONSE_INVALID", async () => {
    const f = setup({ result: { status: "ok", text: "bad" } });
    const reply = await invokeSqlBatch(
      f.deps,
      "session",
      sqlRequest({ text: "{\"purpose\":\"SUMMARIZE\",\"rows\":[{\"id\":0,\"args\":[\"x\"]}]}" }),
      () => false,
    );
    expect(reply).toBe("bad");
    expect(f.sends).toHaveLength(1);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("SETTLEMENT_PENDING");
    expect(rows[0]!.errorCode).toBe("AI_RESPONSE_INVALID");
    expect(rows[0]!.estimatedMicros).toBeNull();
    expect(rows[0]!.inputTokens).toBeNull();
    expect(rows[0]!.reservedMicros).toBe(1000);
    const day = f.query("SELECT held_micros FROM ai_ledger_day")[0];
    expect(day?.["held_micros"]).toBe(1000);
  });

  it("keeps ordinary governed invocation on the non-SQL instruction path", async () => {
    const f = setup();
    expect(await invokeGovernedAi(f.deps, "session", f.request)).toBe("answer");
    expect(f.prepareSqlFlags.length).toBeGreaterThan(0);
    expect(f.prepareSqlFlags.every((flag) => flag === false)).toBe(true);
  });
});

function historyEntry(overrides: Partial<AiHistoryEntry> = {}): AiHistoryEntry {
  return {
    attemptId: "attempt-1",
    requestId: "request-1",
    queryId: "query-1",
    userId: USER,
    primaryRoleId: ROLE,
    caller: "SQL",
    modelId: MODEL,
    purpose: "COMPLETE",
    route: "route-a",
    pricingVersion: "v1",
    at: 1_700_000_000_000,
    state: "SUCCEEDED",
    reservedMicros: 100,
    inputTokens: 10,
    outputTokens: 5,
    neurons: null,
    estimatedMicros: 42,
    errorCode: null,
    ...overrides,
  };
}

describe("AI usage history formatting", () => {
  it("returns only the documented uppercase columns and converts time to microseconds", () => {
    const entries = [
      historyEntry({
        attemptId: "newer",
        at: 2_000,
        neurons: 7,
        reservedMicros: 1000,
        estimatedMicros: 12,
        inputTokens: 1,
        outputTokens: 2,
      }),
      historyEntry({
        attemptId: "older",
        userId: "9".repeat(32),
        at: 1_000,
      }),
    ];
    const calls: { userId: string; monitorUsage: boolean }[] = [];
    const fakeLedger = {
      history: (userId: string, monitorUsage: boolean) => {
        calls.push({ userId, monitorUsage });
        return monitorUsage ? entries : entries.filter((entry) => entry.userId === userId);
      },
    } as unknown as import("../src/ai/governance").AiLedgerLike;

    const ownDeps = {
      context: () => defaultContext({ monitor_usage: false }) as AiContext,
      ledger: () => fakeLedger,
    };
    const own: ResultSet = readGovernedAiHistory(ownDeps, "session");
    expect(own.columns.map((column) => column.name)).toEqual([
      "ATTEMPT_ID",
      "REQUEST_ID",
      "QUERY_ID",
      "USER_ID",
      "PRIMARY_ROLE_ID",
      "CALLER",
      "MODEL_ID",
      "PURPOSE",
      "ROUTE",
      "AT",
      "STATE",
      "INPUT_TOKENS",
      "OUTPUT_TOKENS",
      "NEURONS_USED",
      "RESERVED_MICROS",
      "ESTIMATED_MICROS",
      "PRICING_VERSION",
      "ERROR_CODE",
    ]);
    expect(own.columns.map((column) => column.type)).toEqual([
      "text",
      "text",
      "text",
      "text",
      "text",
      "text",
      "text",
      "text",
      "text",
      "timestamp",
      "text",
      "int",
      "int",
      "int",
      "int",
      "int",
      "text",
      "text",
    ]);
    expect(own.rows).toEqual([[
      "newer",
      "request-1",
      "query-1",
      USER,
      ROLE,
      "SQL",
      MODEL,
      "COMPLETE",
      "route-a",
      2_000_000,
      "SUCCEEDED",
      1,
      2,
      7,
      1000,
      12,
      "v1",
      null,
    ]]);
    const monitorDeps = {
      context: () => defaultContext({ monitor_usage: true }) as AiContext,
      ledger: () => fakeLedger,
    };
    const all = readGovernedAiHistory(monitorDeps, "session");
    expect(all.rows.map((row) => row[0])).toEqual(["newer", "older"]);
    expect(calls).toEqual([
      { userId: USER, monitorUsage: false },
      { userId: USER, monitorUsage: true },
    ]);
  });
});

describe("AccountService AI state freshness", () => {
  it("fails AUTHORIZATION_UNAVAILABLE when the cached core is behind the account log", async () => {
    const coreModule = new WebAssembly.Module(
      new Uint8Array(readFileSync(new URL("../wasm/core.wasm", import.meta.url))),
    );
    const log = new MemoryLog();
    const service = new AccountService(
      coreModule,
      log,
      {} as PhysicalTables,
      {
        account: "ACME",
        adminUser: "ADMIN",
        issuer: "http://localhost",
        setupCredential: false,
        ai: {
          env: () => ({ AI_ROUTE_JSON: "{}", AI_API_TOKEN: "token" }),
        },
      },
      () => 1_700_000_000_000,
    );
    service.version();
    log.append(log.head() + 1, { type: "invalidate_sessions" } as Entry);
    await expectFailure(
      service.invokeAi("session", {
        model: "MY_AI",
        purpose: "ASSISTANT",
        caller: "SQL",
        queryId: "01234567-89ab-4def-8123-456789abcdef",
        allowed: ["read", "egress"],
        table: "DB.S.T",
        deadlineMs: 1_700_000_010_000,
      }),
      "AUTHORIZATION_UNAVAILABLE",
    );
  });
});

describe("WORKBENCH AI assistant governance", () => {
  const METADATA = {
    objectName: "DB.S.T",
    columnNames: ["ID"],
    columnTypes: ["NUMBER"],
  };

  function workbenchRequest(overrides: Partial<AiInvokeRequest> = {}): AiInvokeRequest {
    return {
      model: "MY_AI",
      purpose: "ASSISTANT",
      caller: "WORKBENCH",
      queryId: "01234567-89ab-4def-8123-456789abcdef",
      allowed: ["read", "egress"],
      table: "DB.S.T",
      deadlineMs: 1_700_000_010_000,
      ...overrides,
    };
  }

  it("forwards only mode-specific assistant fields and records workbench attempts", async () => {
    const question = "作成日時の新しい順に最大100件表示するSQLを作成してください。";
    const generated = setup();
    expect(
      await invokeGovernedAi(generated.deps, "session", workbenchRequest({ text: question })),
    ).toBe("answer");
    expect(generated.fieldsSeen.length).toBeGreaterThan(0);
    for (const fields of generated.fieldsSeen) {
      expect(fields).toEqual({ ...METADATA, text: question });
      expect(Object.hasOwn(fields, "errorCode")).toBe(false);
      expect(Object.hasOwn(fields, "queryShape")).toBe(false);
    }
    expect(generated.contexts.length).toBeGreaterThanOrEqual(3);
    expect(
      generated.contexts.every((query) => query.model === "MY_AI" && query.table === "DB.S.T"),
    ).toBe(true);
    const generatedRow = generated.ledger.history(USER, false)[0]!;
    expect(generatedRow.caller).toBe("WORKBENCH");
    expect(generatedRow.purpose).toBe("ASSISTANT");
    expect(generatedRow.queryId).toBe("01234567-89ab-4def-8123-456789abcdef");
    expect(generatedRow.state).toBe("SUCCEEDED");

    const diagnosed = setup();
    expect(
      await invokeGovernedAi(
        diagnosed.deps,
        "session",
        workbenchRequest({ errorCode: "OBJECT_NOT_FOUND" }),
      ),
    ).toBe("answer");
    for (const fields of diagnosed.fieldsSeen) {
      expect(fields).toEqual({ ...METADATA, errorCode: "OBJECT_NOT_FOUND" });
      expect(Object.hasOwn(fields, "text")).toBe(false);
      expect(Object.hasOwn(fields, "queryShape")).toBe(false);
    }

    const explained = setup();
    const shape = ["SELECT", "WHERE", "LIMIT"];
    let mutated = false;
    explained.setBeforeContext(() => {
      if (!mutated) {
        mutated = true;
        shape.push("ORDER BY");
      }
    });
    const running = invokeGovernedAi(
      explained.deps,
      "session",
      workbenchRequest({ queryShape: shape }),
    );
    shape.push("MAX");
    expect(await running).toBe("answer");
    for (const fields of explained.fieldsSeen) {
      expect(fields).toEqual({
        ...METADATA,
        queryShape: ["SELECT", "WHERE", "LIMIT"],
      });
      expect(Object.hasOwn(fields, "text")).toBe(false);
      expect(Object.hasOwn(fields, "errorCode")).toBe(false);
    }

    const commented = setup({ context: defaultContext({ scope: "METADATA_ONLY" }) });
    expect(await invokeGovernedAi(commented.deps, "session", workbenchRequest())).toBe("answer");
    for (const fields of commented.fieldsSeen) {
      expect(fields).toEqual(METADATA);
    }
    const commentedMasked = setup();
    expect(await invokeGovernedAi(commentedMasked.deps, "session", workbenchRequest())).toBe(
      "answer",
    );
    for (const fields of commentedMasked.fieldsSeen) {
      expect(fields).toEqual(METADATA);
    }

    const maxQuestion = setup();
    expect(
      await invokeGovernedAi(
        maxQuestion.deps,
        "session",
        workbenchRequest({ text: "q".repeat(1000) }),
      ),
    ).toBe("answer");
  });

  it("rejects assistant fields for non-ASSISTANT, METADATA_ONLY, or contradictory combinations", async () => {
    const cases: { name: string; request: AiInvokeRequest; scope?: "METADATA_ONLY" }[] = [
      {
        name: "errorCode on COMPLETE",
        request: workbenchRequest({ purpose: "COMPLETE", errorCode: "SYNTAX_ERROR" }),
      },
      {
        name: "queryShape on COMPLETE",
        request: workbenchRequest({ purpose: "COMPLETE", queryShape: ["SELECT"] }),
      },
      {
        name: "errorCode on METADATA_ONLY",
        request: workbenchRequest({ errorCode: "SYNTAX_ERROR" }),
        scope: "METADATA_ONLY",
      },
      {
        name: "queryShape on METADATA_ONLY",
        request: workbenchRequest({ queryShape: ["SELECT"] }),
        scope: "METADATA_ONLY",
      },
      {
        name: "text with errorCode",
        request: workbenchRequest({ text: "質問", errorCode: "SYNTAX_ERROR" }),
      },
      {
        name: "text with queryShape",
        request: workbenchRequest({ text: "質問", queryShape: ["SELECT"] }),
      },
      {
        name: "errorCode with queryShape",
        request: workbenchRequest({ errorCode: "SYNTAX_ERROR", queryShape: ["SELECT"] }),
      },
      {
        name: "all additions",
        request: workbenchRequest({
          text: "質問",
          errorCode: "SYNTAX_ERROR",
          queryShape: ["SELECT"],
        }),
      },
    ];
    for (const item of cases) {
      const f = setup(
        item.scope === undefined
          ? {}
          : { context: defaultContext({ scope: item.scope }) },
      );
      await expectFailure(
        invokeGovernedAi(f.deps, "session", item.request),
        "AI_DATA_SCOPE_VIOLATION",
      );
      expect(f.sends, item.name).toHaveLength(0);
      const rows = f.ledger.history(USER, true);
      expect(rows, item.name).toHaveLength(1);
      expect(rows[0]!.state, item.name).toBe("REJECTED");
      expect(rows[0]!.errorCode, item.name).toBe("AI_DATA_SCOPE_VIOLATION");
      expect(rows[0]!.caller, item.name).toBe("WORKBENCH");
      expect(rows[0]!.purpose, item.name).toBe(item.request.purpose);
    }
  });

  it("rejects malformed assistant values and missing targets with audited failures before sending", async () => {
    const f = setup();
    const cases: { name: string; request: AiInvokeRequest; code: string }[] = [
      {
        name: "unknown errorCode",
        request: workbenchRequest({ errorCode: "NOT_A_CODE_SECRET" }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "lowercase errorCode",
        request: workbenchRequest({ errorCode: "syntax_error" }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "errorCode type",
        request: workbenchRequest({ errorCode: 1 as unknown as string }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "null errorCode",
        request: workbenchRequest({ errorCode: null as unknown as string }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "empty queryShape",
        request: workbenchRequest({ queryShape: [] }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "queryShape out of order",
        request: workbenchRequest({ queryShape: ["SELECT", "WHERE", "FROM"] }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "duplicate queryShape",
        request: workbenchRequest({ queryShape: ["SELECT", "SELECT"] }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "queryShape without SELECT",
        request: workbenchRequest({ queryShape: ["FROM"] }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "unknown queryShape term",
        request: workbenchRequest({ queryShape: ["SELECT", "UNKNOWN"] }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "queryShape item type",
        request: workbenchRequest({
          queryShape: ["SELECT", 1] as unknown as string[],
        }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "non-array queryShape",
        request: workbenchRequest({
          queryShape: "SELECT" as unknown as string[],
        }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "blank question",
        request: workbenchRequest({ text: " \n\t\u3000" }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "question over 1000 characters",
        request: workbenchRequest({ text: "q".repeat(1001) }),
        code: "INVALID_PARAMETER_VALUE",
      },
      {
        name: "missing table",
        request: workbenchRequest({ table: undefined }),
        code: "AI_DATA_SCOPE_VIOLATION",
      },
      {
        name: "empty table",
        request: workbenchRequest({ table: "" }),
        code: "INVALID_PARAMETER_VALUE",
      },
    ];
    for (const item of cases) {
      await expectFailure(
        invokeGovernedAi(f.deps, "session", item.request),
        item.code,
      );
    }
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, true);
    expect(rows).toHaveLength(cases.length);
    for (let index = 0; index < cases.length; index++) {
      const item = cases[index]!;
      const row = rows.find((entry) => entry.errorCode === item.code && entry.caller === "WORKBENCH");
      expect(row, item.name).toBeDefined();
    }
    expect(rows.every((row) => row.state === "REJECTED")).toBe(true);
    expect(rows.every((row) => row.purpose === "ASSISTANT")).toBe(true);
    expect(JSON.stringify(rows)).not.toContain("NOT_A_CODE_SECRET");
  });

  it("rechecks authorization and target before returning while preserving cost records", async () => {
    const scenarios: {
      name: string;
      mutate: (f: ReturnType<typeof setup>) => void;
      errorCode: string;
      ledgerCode: string;
    }[] = [
      {
        name: "role revoked",
        mutate: (f) => f.setContext(defaultContext({ roles: [ROLE] })),
        errorCode: "AUTHORIZATION_UNAVAILABLE",
        ledgerCode: "AUTHORIZATION_UNAVAILABLE",
      },
      {
        name: "primary role changed",
        mutate: (f) =>
          f.setContext(defaultContext({ primary_role_id: OTHER_ROLE, roles: [OTHER_ROLE] })),
        errorCode: "AUTHORIZATION_UNAVAILABLE",
        ledgerCode: "AUTHORIZATION_UNAVAILABLE",
      },
      {
        name: "scope downgraded",
        mutate: (f) => f.setContext(defaultContext({ scope: "METADATA_ONLY" })),
        errorCode: "AI_DATA_SCOPE_VIOLATION",
        ledgerCode: "AI_DATA_SCOPE_VIOLATION",
      },
      {
        name: "table metadata changed",
        mutate: (f) =>
          f.setContext(
            defaultContext({
              metadata: {
                objectName: "DB.S.OTHER",
                columnNames: ["ID"],
                columnTypes: ["NUMBER"],
              },
            }),
          ),
        errorCode: "AI_DATA_SCOPE_VIOLATION",
        ledgerCode: "AI_DATA_SCOPE_VIOLATION",
      },
      {
        name: "table identity changed",
        mutate: (f) => f.setContext(defaultContext({ table_id: "6".repeat(32) })),
        errorCode: "AUTHORIZATION_UNAVAILABLE",
        ledgerCode: "AUTHORIZATION_UNAVAILABLE",
      },
      {
        name: "disabled",
        mutate: (f) => f.setContext(defaultContext({ enabled: false })),
        errorCode: "AI_UNAVAILABLE",
        ledgerCode: "AI_UNAVAILABLE",
      },
      {
        name: "deadline expired",
        mutate: (f) => f.advance(10_000),
        errorCode: "STATEMENT_TIMEOUT",
        ledgerCode: "AI_UNAVAILABLE",
      },
    ];
    for (const scenario of scenarios) {
      const f = setup({
        result: () => {
          scenario.mutate(f);
          return {
            status: "ok",
            text: "stale proposal",
            inputTokens: 10,
            outputTokens: 5,
            estimatedMicros: 250,
          };
        },
      });
      const error = await expectFailure(
        invokeGovernedAi(f.deps, "session", workbenchRequest()),
        scenario.errorCode,
      );
      expect(String(error), scenario.name).not.toContain("stale proposal");
      expect(f.sends, scenario.name).toHaveLength(1);
      const rows = f.ledger.history(USER, true);
      expect(rows, scenario.name).toHaveLength(1);
      expect(rows[0]!.state, scenario.name).toBe("FAILED");
      expect(rows[0]!.errorCode, scenario.name).toBe(scenario.ledgerCode);
      expect(rows[0]!.estimatedMicros, scenario.name).toBe(250);
      expect(rows[0]!.inputTokens, scenario.name).toBe(10);
      expect(rows[0]!.outputTokens, scenario.name).toBe(5);
      expect(rows[0]!.reservedMicros, scenario.name).toBe(1000);
      const day = f.query("SELECT settled_micros, held_micros FROM ai_ledger_day")[0]!;
      expect(day["settled_micros"], scenario.name).toBe(250);
      expect(day["held_micros"], scenario.name).toBe(0);
    }

    let blocked = false;
    const failedContext = setup({
      result: () => {
        blocked = true;
        return {
          status: "ok",
          text: "stale proposal",
          inputTokens: 10,
          outputTokens: 5,
          estimatedMicros: 250,
        };
      },
    });
    const originalContext = failedContext.deps.context;
    failedContext.deps.context = (query) => {
      if (blocked) throw Object.assign(new Error("target revoked"), { code: "OBJECT_NOT_FOUND" });
      return originalContext(query);
    };
    await expectFailure(
      invokeGovernedAi(failedContext.deps, "session", workbenchRequest()),
      "OBJECT_NOT_FOUND",
    );
    expect(failedContext.sends).toHaveLength(1);
    const failedContextRow = failedContext.ledger.history(USER, false)[0]!;
    expect(failedContextRow.state).toBe("FAILED");
    expect(failedContextRow.errorCode).toBe("OBJECT_NOT_FOUND");
    expect(failedContextRow.estimatedMicros).toBe(250);
  });

  it("rejects blank or oversized assistant responses with failure audit and preserves cost", async () => {
    for (const text of ["", " ", "\n\t\r", "\u3000"]) {
      const f = setup({
        result: {
          status: "ok",
          text,
          inputTokens: 10,
          outputTokens: 5,
          estimatedMicros: 250,
        },
      });
      await expectFailure(
        invokeGovernedAi(f.deps, "session", workbenchRequest()),
        "AI_RESPONSE_INVALID",
      );
      expect(f.sends, JSON.stringify(text)).toHaveLength(1);
      const rows = f.ledger.history(USER, false);
      expect(rows, JSON.stringify(text)).toHaveLength(1);
      expect(rows[0]!.state).toBe("FAILED");
      expect(rows[0]!.errorCode).toBe("AI_RESPONSE_INVALID");
      expect(rows[0]!.estimatedMicros).toBe(250);
      expect(rows[0]!.inputTokens).toBe(10);
      expect(rows[0]!.outputTokens).toBe(5);
      const day = f.query("SELECT settled_micros, held_micros FROM ai_ledger_day")[0]!;
      expect(day["settled_micros"]).toBe(250);
      expect(day["held_micros"]).toBe(0);
    }

    const exactText = "a".repeat(32 * 1024);
    const exact = setup({
      result: {
        status: "ok",
        text: exactText,
        inputTokens: 10,
        outputTokens: 5,
        estimatedMicros: 250,
      },
    });
    expect(await invokeGovernedAi(exact.deps, "session", workbenchRequest())).toBe(exactText);
    expect(exact.ledger.history(USER, false)[0]!.state).toBe("SUCCEEDED");

    const oversized = [
      "a".repeat(32 * 1024 + 1),
      "あ".repeat(Math.floor((32 * 1024) / 3) + 1),
    ];
    for (const text of oversized) {
      const f = setup({
        result: {
          status: "ok",
          text,
          inputTokens: 10,
          outputTokens: 5,
          estimatedMicros: 250,
        },
      });
      await expectFailure(
        invokeGovernedAi(f.deps, "session", workbenchRequest()),
        "AI_RESPONSE_INVALID",
      );
      expect(f.sends).toHaveLength(1);
      const row = f.ledger.history(USER, false)[0]!;
      expect(row.state).toBe("FAILED");
      expect(row.errorCode).toBe("AI_RESPONSE_INVALID");
      expect(row.estimatedMicros).toBe(250);
      expect(row.inputTokens).toBe(10);
      expect(row.outputTokens).toBe(5);
      const day = f.query("SELECT settled_micros, held_micros FROM ai_ledger_day")[0]!;
      expect(day["settled_micros"]).toBe(250);
      expect(day["held_micros"]).toBe(0);
    }

    const pending = setup({
      result: {
        status: "ok",
        text: "a".repeat(32 * 1024 + 1),
        inputTokens: 10,
        outputTokens: 5,
      },
    });
    await expectFailure(
      invokeGovernedAi(pending.deps, "session", workbenchRequest()),
      "AI_RESPONSE_INVALID",
    );
    const pendingRow = pending.ledger.history(USER, false)[0]!;
    expect(pendingRow.state).toBe("SETTLEMENT_PENDING");
    expect(pendingRow.errorCode).toBe("AI_RESPONSE_INVALID");
    expect(pendingRow.estimatedMicros).toBeNull();
    expect(pendingRow.reservedMicros).toBe(1000);
    expect(pendingRow.inputTokens).toBe(10);
    expect(pendingRow.outputTokens).toBe(5);
    const pendingDay = pending.query(
      "SELECT settled_micros, held_micros FROM ai_ledger_day",
    )[0]!;
    expect(pendingDay["settled_micros"]).toBe(0);
    expect(pendingDay["held_micros"]).toBe(1000);
  });

  it("caps workbench assistant deadlines at 30 seconds", async () => {
    const f = setup({
      timeoutMs: 30000,
      sync: async () => {
        f.advance(30_001);
      },
    });
    await expectFailure(
      invokeGovernedAi(
        f.deps,
        "session",
        workbenchRequest({ deadlineMs: 1_700_000_060_000 }),
      ),
      "STATEMENT_TIMEOUT",
    );
    expect(f.sends).toHaveLength(0);
    const rows = f.ledger.history(USER, false);
    expect(rows).toHaveLength(1);
    expect(rows[0]!.state).toBe("FAILED");
    expect(rows[0]!.estimatedMicros).toBe(0);
    expect(rows[0]!.reservedMicros).toBe(1000);
  });

  it("keeps generic governed invocation behavior unchanged", async () => {
    const whitespace = setup({ result: { status: "ok", text: "  \n" } });
    expect(await invokeGovernedAi(whitespace.deps, "session", whitespace.request)).toBe("  \n");
    expect(whitespace.sends).toHaveLength(1);

    const errorCode = setup();
    expect(
      await invokeGovernedAi(errorCode.deps, "session", {
        ...errorCode.request,
        errorCode: "SYNTAX_ERROR",
      }),
    ).toBe("answer");
    expect(errorCode.fieldsSeen.every((fields) => fields["errorCode"] === "SYNTAX_ERROR")).toBe(
      true,
    );
    expect(errorCode.fieldsSeen.every((fields) => !Object.hasOwn(fields, "text"))).toBe(true);
  });
});
