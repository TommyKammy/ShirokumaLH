import { DatabaseSync } from "node:sqlite";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AuditEvent } from "../src/audit";
import type { AiAdapter } from "../src/ai/adapter";
import type { AiAccountConfig, AiEnvSettings, AiStorage } from "../src/ai/governance";
import { externalIdOf } from "../src/auth/auth";
import { sessionKey, newToken } from "../src/auth/token";
import { createNodeEdge } from "../src/node/runtime";
import { BASE_URL, Harness, errorCode, standardSetup } from "./harness";

const cleanups: Array<() => void> = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

interface FakeAi {
  adapter: AiAdapter;
  prepares: Array<{
    name: string;
    purpose: string;
    fields: Record<string, unknown>;
    scope: string;
    sqlBatch?: boolean;
  }>;
  sends: number[];
  setReply(value: string): void;
}

function fakeAi(): FakeAi {
  const prepares: FakeAi["prepares"] = [];
  const sends: number[] = [];
  let reply = "提案です。";
  const adapter: AiAdapter = {
    id: "assistant-route",
    version: "v1",
    timeoutMs: 1_000,
    checkModel() {},
    prepare(name, purpose, fields, scope, sqlBatch) {
      prepares.push({
        name,
        purpose,
        fields: structuredClone(fields),
        scope,
        ...(sqlBatch === undefined ? {} : { sqlBatch }),
      });
      return {
        reservedMicros: 1_000,
        async send(timeoutMs) {
          sends.push(timeoutMs);
          return {
            status: "ok",
            text: reply,
            inputTokens: 10,
            outputTokens: 5,
            estimatedMicros: 25,
          };
        },
      };
    },
  };
  return {
    adapter,
    prepares,
    sends,
    setReply(value: string) {
      reply = value;
    },
  };
}

function aiConfig(adapter: AiAdapter, env: AiEnvSettings): { config: AiAccountConfig; close: () => void } {
  const db = new DatabaseSync(":memory:");
  const storage: AiStorage = {
    sql: (sql, ...args) => db.prepare(sql).all(...args) as Record<string, unknown>[],
    transaction: <T>(work: () => T): T => {
      db.exec("BEGIN IMMEDIATE");
      try {
        const result = work();
        db.exec("COMMIT");
        return result;
      } catch (error) {
        try {
          db.exec("ROLLBACK");
        } catch {
          // keep the original failure
        }
        throw error;
      }
    },
  };
  return {
    config: {
      env: () => env,
      adapterFactory: () => adapter,
      storage,
    },
    close: () => db.close(),
  };
}

const ROUTE_ENV: AiEnvSettings = {
  AI_ROUTE_JSON: JSON.stringify({ id: "assistant-route", version: "v1", origin: "http://127.0.0.1:9" }),
  AI_DAILY_BUDGET_MICROS: "1000000",
};

const validBody = {
  action: "generate",
  model: "MY_AI",
  table: '"SALES"."RAW"."ORDERS"',
  question: "注文を10件表示するSQL",
};

function get(h: Harness, token: string): Promise<Response> {
  return Promise.resolve(
    h.app.request("/v1/assistant", {
      headers: { authorization: "Bearer " + token },
    }),
  );
}

function post(h: Harness, token: string, body: unknown): Promise<Response> {
  return Promise.resolve(
    h.app.request("/v1/assistant", {
      method: "POST",
      headers: { authorization: "Bearer " + token },
      body: typeof body === "string" ? body : JSON.stringify(body),
    }),
  );
}

async function configured(
  options: {
    scope?: "METADATA_ONLY" | "MASKED_DATA";
    env?: AiEnvSettings;
    audit?: (events: AuditEvent[]) => Promise<{ ok: null }>;
  } = {},
): Promise<{ h: Harness; admin: string; alice: string; ai: FakeAi }> {
  const ai = fakeAi();
  const storage = aiConfig(ai.adapter, options.env ?? ROUTE_ENV);
  cleanups.push(storage.close);
  const h = new Harness({
    ai: storage.config,
    ...(options.audit === undefined ? {} : { audit: options.audit }),
  });
  const { admin, alice } = await standardSetup(h);
  const scope = options.scope ?? "MASKED_DATA";
  await h.all(
    admin,
    `ALTER ACCOUNT SET AI_ENABLED = TRUE AI_DATA_SCOPE = '${scope}';
     GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN;
     CREATE AI MODEL MY_AI MODEL_NAME = 'assistant-model' PURPOSES = (ASSISTANT);
     GRANT USAGE ON AI MODEL MY_AI TO ROLE analyst`,
  );
  return { h, admin, alice, ai };
}

async function validDeviceToken(h: Harness, admin: string): Promise<string> {
  const { user } = await h.auth.api.signUpEmail({
    body: { name: "DEVICE", email: "device@example.com", password: "device-password-123" },
  });
  const id = await externalIdOf(h.auth, user.id);
  const token = "lhc." + newToken();
  const hash = await sessionKey(token);
  const key = "cli:" + hash;
  let login = h.account.login(key, id, null);
  if (login.kind === "registration") {
    await h.ok(admin, `CREATE USER DEVICE FROM REGISTRATION '${login.registration.replaceAll("'", "''")}'`);
    login = h.account.login(key, id, null);
  }
  if (login.kind !== "session" || typeof login.session.user_id !== "string") {
    throw new Error("device session was not created");
  }
  h.db.prepare(
    "INSERT INTO cli_device(device_hash,code_hash,origin,scope,status,expires_at,poll_ms,auth_user,user_id,identity_hash,token_hash) " +
      "VALUES(?,?,?,?,?,?,?,?,?,?,?)",
  ).run(
    hash,
    "code-" + hash,
    new URL(BASE_URL).origin,
    "sql:read",
    "issued",
    Date.now() + 60_000,
    3_000,
    user.id,
    login.session.user_id,
    await sessionKey(JSON.stringify([id.issuer, id.subject])),
    hash,
  );
  return token;
}

describe("workbench assistant API", () => {
  it("GET returns account state only when the AI feature and route are usable, without sending or reserving", async () => {
    const unconfigured = new Harness();
    const first = await standardSetup(unconfigured);
    let res = await get(unconfigured, first.alice);
    expect(res.status).toBe(200);
    expect(res.headers.get("cache-control")).toContain("no-store");
    expect(await res.json()).toEqual({ enabled: false, scope: "METADATA_ONLY" });

    await unconfigured.ok(first.admin, "ALTER ACCOUNT SET AI_ENABLED = TRUE AI_DATA_SCOPE = 'MASKED_DATA'");
    res = await get(unconfigured, first.alice);
    expect(await res.json()).toEqual({ enabled: false, scope: "MASKED_DATA" });

    const { h, alice, ai } = await configured();
    const calls = h.warehouseCalls;
    res = await get(h, alice);
    expect(res.status).toBe(200);
    expect(res.headers.get("cache-control")).toContain("no-store");
    expect(await res.json()).toEqual({ enabled: true, scope: "MASKED_DATA" });
    expect(ai.prepares).toHaveLength(0);
    expect(ai.sends).toHaveLength(0);
    expect(h.warehouseCalls).toBe(calls);

    const missingRoute = aiConfig(ai.adapter, {});
    cleanups.push(missingRoute.close);
    const h2 = new Harness({ ai: missingRoute.config });
    const second = await standardSetup(h2);
    await h2.ok(second.admin, "ALTER ACCOUNT SET AI_ENABLED = TRUE AI_DATA_SCOPE = 'MASKED_DATA'");
    res = await get(h2, second.alice);
    expect(await res.json()).toEqual({ enabled: false, scope: "MASKED_DATA" });
    expect(h2.warehouseCalls).toBe(0);
  });

  it("GET and POST authenticate the real account session and reject device tokens", async () => {
    const { h, admin, alice } = await configured();
    let res = await get(h, "not-a-session");
    expect(res.status).toBe(404);
    expect(await errorCode(res)).toBe("OBJECT_NOT_FOUND");
    expect(res.headers.get("cache-control")).toContain("no-store");

    res = await post(h, alice, validBody);
    expect(res.status).toBe(200);

    const device = await validDeviceToken(h, admin);
    const spy = vi.spyOn(h.account, "invokeAssistant");
    res = await get(h, device);
    expect(res.status).toBe(403);
    expect(await errorCode(res)).toBe("INSUFFICIENT_PRIVILEGES");
    expect(res.headers.get("cache-control")).toContain("no-store");
    res = await post(h, device, validBody);
    expect(res.status).toBe(403);
    expect(await errorCode(res)).toBe("INSUFFICIENT_PRIVILEGES");
    expect(spy).not.toHaveBeenCalled();
  });

  it("records authentication failures in the normal audit without request content or tokens", async () => {
    const events: AuditEvent[] = [];
    const { h, admin } = await configured({
      audit: async (items) => {
        events.push(...structuredClone(items));
        return { ok: null };
      },
    });
    const device = await validDeviceToken(h, admin);
    events.length = 0;
    const secret = "PRIVATE_QUESTION_DO_NOT_AUDIT";
    const res = await post(h, device, { ...validBody, question: secret });
    expect(res.status).toBe(403);
    expect(events).toHaveLength(1);
    expect(events[0]).toMatchObject({
      event_type: "LOGIN",
      route: "WEB",
      execution_status: "FAIL",
      error_code: "INSUFFICIENT_PRIVILEGES",
      query_text: "",
    });
    expect(JSON.stringify(events)).not.toContain(secret);
    expect(JSON.stringify(events)).not.toContain(device);
    expect(JSON.stringify(events)).not.toContain("SALES");
  });

  it("POST sends only the fixed action fields through AccountService.invokeAi with server-built metadata", async () => {
    const { h, alice, ai } = await configured();
    const invoke = vi.spyOn(h.account, "invokeAi");
    const before = Date.now();

    let res = await post(h, alice, {
      action: "generate",
      model: "MY_AI",
      table: "sales.raw.orders",
      question: "  注文を10件表示するSQL  ",
    });
    expect(res.status).toBe(200);
    expect(res.headers.get("cache-control")).toContain("no-store");
    expect(await res.json()).toEqual({ suggestion: "提案です。" });
    expect(invoke).toHaveBeenCalledTimes(1);
    const generate = invoke.mock.calls[0]![1];
    expect(generate.model).toBe("MY_AI");
    expect(generate.table).toBe('"SALES"."RAW"."ORDERS"');
    expect(generate.purpose).toBe("ASSISTANT");
    expect(generate.caller).toBe("WORKBENCH");
    expect(generate.text).toBe("注文を10件表示するSQL");
    expect(generate.errorCode).toBeUndefined();
    expect(generate.queryShape).toBeUndefined();
    expect(generate.deadlineMs).toBeGreaterThanOrEqual(before + 29_000);
    expect(generate.deadlineMs).toBeLessThanOrEqual(Date.now() + 30_001);
    const generated = ai.prepares.at(-1)!;
    expect(generated.purpose).toBe("ASSISTANT");
    expect(generated.fields).toEqual({
      objectName: "SALES.RAW.ORDERS",
      columnNames: ["ID", "REGION", "EMAIL"],
      columnTypes: ["NUMBER", "VARCHAR", "VARCHAR"],
      text: "注文を10件表示するSQL",
    });

    res = await post(h, alice, {
      action: "diagnose",
      model: "MY_AI",
      table: '"SALES"."RAW"."ORDERS"',
      errorCode: "SYNTAX_ERROR",
    });
    expect(res.status).toBe(200);
    const diagnose = invoke.mock.calls[1]![1];
    expect(diagnose.errorCode).toBe("SYNTAX_ERROR");
    expect(diagnose.text).toBeUndefined();
    expect(diagnose.queryShape).toBeUndefined();
    expect(ai.prepares.at(-1)!.fields).toMatchObject({ errorCode: "SYNTAX_ERROR" });
    expect(ai.prepares.at(-1)!.fields).not.toHaveProperty("text");

    const shape = ["SELECT", "WHERE", "ORDER BY", "LIMIT"];
    res = await post(h, alice, {
      action: "explain",
      model: "MY_AI",
      table: '"SALES"."RAW"."ORDERS"',
      shape,
    });
    expect(res.status).toBe(200);
    const explain = invoke.mock.calls[2]![1];
    expect(explain.queryShape).toEqual(shape);
    expect(explain.text).toBeUndefined();
    expect(explain.errorCode).toBeUndefined();
    expect(ai.prepares.at(-1)!.fields).toMatchObject({ queryShape: shape });
    expect(ai.prepares.at(-1)!.fields).not.toHaveProperty("text");

    res = await post(h, alice, {
      action: "comment",
      model: "MY_AI",
      table: '"SALES"."RAW"."ORDERS"',
    });
    expect(res.status).toBe(200);
    const comment = invoke.mock.calls[3]![1];
    expect(comment).not.toHaveProperty("text");
    expect(comment).not.toHaveProperty("errorCode");
    expect(comment).not.toHaveProperty("queryShape");
    expect(ai.prepares.at(-1)!.fields).toEqual({
      objectName: "SALES.RAW.ORDERS",
      columnNames: ["ID", "REGION", "EMAIL"],
      columnTypes: ["NUMBER", "VARCHAR", "VARCHAR"],
    });
  });

  it("POST rejects malformed bodies, unknown keys and invalid values without calling the account", async () => {
    const { h, alice, ai } = await configured();
    const invoke = vi.spyOn(h.account, "invokeAssistant");
    const warehouseCalls = h.warehouseCalls;
    const sentinel = "SECRET_INPUT_SENTINEL_42";
    const invalid: unknown[] = [
      null,
      [],
      "text",
      { ...validBody, extra: sentinel },
      { ...validBody, purpose: "COMPLETE" },
      { ...validBody, prompt: sentinel },
      { ...validBody, allowed: ["read", "egress"] },
      { ...validBody, modelName: "adapter-model" },
      { ...validBody, columnNames: ["ID"] },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS", question: "   " },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS", question: "a".repeat(1001) },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS", question: 123 },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS", question: ["ID"] },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS", question: { text: sentinel } },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS" },
      { action: "generate", model: "", table: "SALES.RAW.ORDERS", question: sentinel },
      { action: "generate", model: "   ", table: "SALES.RAW.ORDERS", question: sentinel },
      { action: "generate", model: 123, table: "SALES.RAW.ORDERS", question: sentinel },
      { action: "generate", model: "a".repeat(1025), table: "SALES.RAW.ORDERS", question: sentinel },
      { action: "generate", model: "MY_AI", table: "SALES.RAW", question: sentinel },
      { action: "generate", model: "MY_AI", table: "SALES.RAW.ORDERS.EXTRA", question: sentinel },
      { action: "generate", model: "MY_AI", table: "", question: sentinel },
      { action: "generate", model: "MY_AI", table: '"SALES"."RAW', question: sentinel },
      { action: "generate", model: "MY_AI", table: "SALES..ORDERS", question: sentinel },
      { action: "generate", model: "MY_AI", table: 123, question: sentinel },
      { action: "diagnose", model: "MY_AI", table: "SALES.RAW.ORDERS", errorCode: "UNKNOWN" },
      { action: "diagnose", model: "MY_AI", table: "SALES.RAW.ORDERS", errorCode: "SECRET error body" },
      { action: "diagnose", model: "MY_AI", table: "SALES.RAW.ORDERS", errorCode: 1 },
      { action: "diagnose", model: "MY_AI", table: "SALES.RAW.ORDERS" },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: [] },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: ["WHERE", "SELECT"] },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: ["SELECT", "SELECT"] },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: ["SELECT", "DROP"] },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: "SELECT" },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: ["SELECT", sentinel] },
      { action: "explain", model: "MY_AI", table: "SALES.RAW.ORDERS", queryShape: ["SELECT"] },
      { action: "comment", model: "MY_AI", table: "SALES.RAW.ORDERS", question: sentinel },
      { action: "comment", model: "MY_AI", table: "SALES.RAW.ORDERS", shape: ["SELECT"] },
      { action: "other", model: "MY_AI", table: "SALES.RAW.ORDERS" },
      { model: "MY_AI", table: "SALES.RAW.ORDERS" },
    ];
    for (const body of invalid) {
      const res = await post(h, alice, body);
      expect(res.status, JSON.stringify(body)).toBe(400);
      expect(res.headers.get("cache-control")).toContain("no-store");
      const text = await res.text();
      expect(text).not.toContain(sentinel);
      expect(JSON.parse(text)).toMatchObject({
        code: "INVALID_PARAMETER_VALUE",
        message: "The AI request is invalid.",
      });
    }
    const malformed = await post(h, alice, "{");
    expect(malformed.status).toBe(400);
    expect(await errorCode(malformed)).toBe("INVALID_PARAMETER_VALUE");

    const huge = await post(
      h,
      alice,
      JSON.stringify({ ...validBody, padding: "x".repeat(17 * 1024) }),
    );
    expect(huge.status).toBe(413);
    expect(huge.headers.get("cache-control")).toContain("no-store");
    expect(await errorCode(huge)).toBe("INVALID_PARAMETER_VALUE");

    expect(invoke).not.toHaveBeenCalled();
    expect(ai.prepares).toHaveLength(0);
    expect(ai.sends).toHaveLength(0);
    expect(h.warehouseCalls).toBe(warehouseCalls);
  });

  it("POST isolates unconfigured AI and enforces account scope and catalog authorization", async () => {
    const plain = new Harness();
    const base = await standardSetup(plain);
    let res = await post(plain, base.alice, validBody);
    expect(res.status).toBe(503);
    expect(res.headers.get("cache-control")).toContain("no-store");
    expect(JSON.parse(await res.text())).toEqual({
      code: "AI_UNAVAILABLE",
      sqlstate: "08006",
      message: "The AI service is unavailable.",
    });

    const { h, admin, alice, ai } = await configured({ scope: "METADATA_ONLY" });
    res = await post(h, alice, validBody);
    expect(res.status).toBe(403);
    expect(await errorCode(res)).toBe("AI_DATA_SCOPE_VIOLATION");
    expect(ai.sends).toHaveLength(0);
    res = await post(h, alice, {
      action: "comment",
      model: "MY_AI",
      table: '"SALES"."RAW"."ORDERS"',
    });
    expect(res.status).toBe(200);
    expect(ai.sends.length).toBeGreaterThan(0);
    await h.ok(admin, "ALTER ACCOUNT SET AI_DATA_SCOPE = 'MASKED_DATA'");

    const beforeSends = ai.sends.length;
    res = await post(h, alice, {
      action: "generate",
      model: "MY_AI",
      table: '"SALES"."RAW"."REGIONS"',
      question: "地域一覧",
    });
    expect(res.status).toBe(404);
    const denied = await res.text();
    expect(JSON.parse(denied)).toMatchObject({
      code: "OBJECT_NOT_FOUND",
      message: "The requested AI object is not visible.",
    });
    expect(denied).not.toContain("REGIONS");
    expect(ai.sends).toHaveLength(beforeSends);

    await h.all(
      admin,
      "CREATE AI MODEL OTHER_AI MODEL_NAME = 'other-model' PURPOSES = (ASSISTANT)",
    );
    res = await post(h, alice, {
      action: "comment",
      model: "OTHER_AI",
      table: '"SALES"."RAW"."ORDERS"',
    });
    expect(res.status).toBe(404);
    expect(await errorCode(res)).toBe("OBJECT_NOT_FOUND");
    expect(ai.sends).toHaveLength(beforeSends);
  });

  it("POST isolates disabled AI, rejects invalid suggestions and keeps suggestion text as plain data", async () => {
    const { h, admin, alice, ai } = await configured();

    ai.setReply("   ");
    let res = await post(h, alice, validBody);
    expect(res.status).toBe(502);
    expect(await errorCode(res)).toBe("AI_RESPONSE_INVALID");
    expect(res.headers.get("cache-control")).toContain("no-store");

    ai.setReply("x".repeat(32 * 1024 + 1));
    res = await post(h, alice, validBody);
    expect(res.status).toBe(502);
    expect(await errorCode(res)).toBe("AI_RESPONSE_INVALID");

    ai.setReply("x".repeat(32 * 1024));
    res = await post(h, alice, validBody);
    expect(res.status).toBe(200);

    await h.ok(admin, "ALTER ACCOUNT SET AI_ENABLED = FALSE");
    const before = ai.sends.length;
    res = await post(h, alice, validBody);
    expect(res.status).toBe(503);
    expect(await errorCode(res)).toBe("AI_UNAVAILABLE");
    expect(ai.sends.length).toBe(before);
  });

  it("Native runtime wires the dedicated assistant methods through its AccountApi", async () => {
    const edge = createNodeEdge({
      dataDir: ":memory:",
      coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
      authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
      engineUrl: "http://127.0.0.1:9",
      publicUrl: "http://localhost:8798",
      secret: "node-assistant-secret-node-assistant-0123",
      allowSignUp: false,
      allowDevSessions: true,
      firstAdmin: "dev",
      accountName: "ACME",
      adminUser: "ADMIN",
      aiEnv: () => ({}),
    });
    cleanups.push(() => edge.close());
    const statusSpy = vi.spyOn(edge.account, "assistantStatus");
    const invokeSpy = vi.spyOn(edge.account, "invokeAssistant");
    const session = await edge.app.request("http://localhost:8798/v1/sessions", {
      method: "POST",
      body: JSON.stringify({ user: "ADMIN" }),
    });
    expect(session.status).toBe(201);
    const token = ((await session.json()) as { token: string }).token;
    const headers = { authorization: "Bearer " + token };

    let res = await edge.app.request("http://localhost:8798/v1/assistant", { headers });
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ enabled: false, scope: "METADATA_ONLY" });
    expect(statusSpy).toHaveBeenCalled();

    res = await edge.app.request("http://localhost:8798/v1/assistant", {
      method: "POST",
      headers,
      body: JSON.stringify({
        action: "comment",
        model: "MY_AI",
        table: "SALES.RAW.ORDERS",
      }),
    });
    expect(res.status).not.toBe(200);
    expect(await errorCode(res)).toBe("OBJECT_NOT_FOUND");
    expect(invokeSpy).toHaveBeenCalled();
  });
});
