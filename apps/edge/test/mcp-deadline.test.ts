// MCP のツール呼び出しの期限と中断（docs/spec/mcp-safeguards.md）。
// 30秒の期限を実時間で待たず、偽の時計を進めて確かめる。
import { setTimeout as realDelay } from "node:timers/promises";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AuditEvent } from "../src/audit";
import { sessionKey } from "../src/auth/token";
import { uuid7 } from "../src/core/wasm";
import { type AccountApi, fromAccount } from "../src/statement";
import { withDeadline } from "../src/mcp/deadline";
import { BASE_URL, Harness, deferred, errorCode, standardSetup } from "./harness";
import { type Fetch, OAuthClient, mcpClient, signIn, toolJson } from "./oauth";

const RESOURCE = `${BASE_URL}/mcp`;
const DEADLINE_MS = 30_000;
const WAIT_LIMIT_MS = 2_000;
const realNow = Date.now.bind(Date);

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

async function linkedUser(
  h: Harness,
  admin: string,
  name: string,
  defaultRole = "ANALYST",
): Promise<{ email: string; password: string; id: string }> {
  const email = `${name.toLowerCase()}@example.com`;
  const password = "correct horse battery staple";
  const r = await h.auth.api.signUpEmail({ body: { email, password, name } });
  const res = await h.app.request("/v1/dev/users", {
    method: "POST",
    headers: { authorization: `Bearer ${admin}` },
    body: JSON.stringify({ name, subject: r.user.id, no_secondary_roles: true, default_role: defaultRole }),
  });
  if (res.status !== 201) throw new Error(`link ${name}: ${res.status} ${await res.text()}`);
  return { email, password, id: r.user.id };
}

function fetchOf(h: Harness): Fetch {
  return (request) => h.app.request(request);
}

async function mcpFor(
  h: Harness,
  scopes = "openid sql:read",
  defaultRole = "ANALYST",
): Promise<{
  admin: string;
  email: string;
  password: string;
  mcp: Awaited<ReturnType<typeof mcpClient>>;
}> {
  const { admin } = await standardSetup(h);
  const bob = await linkedUser(h, admin, "BOB", defaultRole);
  await h.all(admin, "GRANT ROLE analyst TO USER bob");
  if (defaultRole !== "ANALYST") await h.ok(admin, `GRANT ROLE ${defaultRole} TO USER bob`);
  const cookie = await signIn(fetchOf(h), bob.email, bob.password);
  const client = new OAuthClient(fetchOf(h), RESOURCE);
  const tokens = await client.login(cookie, scopes);
  return { admin, email: bob.email, password: bob.password, mcp: await mcpClient(fetchOf(h), tokens) };
}

async function flushAsync(): Promise<void> {
  await vi.advanceTimersByTimeAsync(0);
}

async function until(condition: () => boolean, label: string): Promise<void> {
  const limit = realNow() + WAIT_LIMIT_MS;
  while (!condition()) {
    if (realNow() >= limit) throw new Error(`timed out waiting for ${label}`);
    // 偽の時計を進めず、実イベントループを1巡させて実非同期の到着を待つ。
    await realDelay(0);
  }
}

describe("MCP の期限（6ツール共通）", () => {
  it.each([
    ["whoami", {}],
    ["describe_object", { kind: "database", name: ["SALES"] }],
    ["list_objects", { kind: "database" }],
    ["explain", { sql: "SELECT 1" }],
    ["query_history", {}],
    ["run_sql", { sql: "SELECT 1" }],
  ] as const)("%s は遅いログインから30秒で STATEMENT_TIMEOUT を返し、SQL を始めない", async (name, args) => {
    const h = new Harness();
    const { mcp } = await mcpFor(h);
    const loginStarted = deferred();
    const releaseLogin = deferred();
    const originalLogin = h.account.login.bind(h.account);
    const login = vi.spyOn(h.account, "login").mockImplementation(((...loginArgs: Parameters<typeof originalLogin>) => {
      loginStarted.resolve();
      return releaseLogin.promise.then(() => originalLogin(...loginArgs));
    }) as unknown as typeof h.account.login);
    vi.useFakeTimers({ now: Date.now() });

    const operation = name === "run_sql" ? uuid7() : undefined;
    const running = mcp.callTool({
      name,
      arguments: operation === undefined ? args : { ...args, operation_id: operation },
    });
    await loginStarted.promise;
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError, name).toBe(true);
    expect(result.body.code, name).toBe("STATEMENT_TIMEOUT");
    if (operation !== undefined) expect(result.body.operation_id).toBe(operation);

    releaseLogin.resolve();
    await flushAsync();
    expect(h.warehouseCalls, name).toBe(0);
    expect(h.engine("WH").received, name).toHaveLength(0);
    login.mockRestore();
  });

  it("ツール説明に上限・段階2のSQL・外部送信の要件を示す", async () => {
    const h = new Harness();
    const { mcp } = await mcpFor(h);
    const tools = (await mcp.listTools()).tools;
    for (const tool of tools) {
      expect(tool.description, tool.name).toContain("1000 rows");
      expect(tool.description, tool.name).toContain("64 columns");
      expect(tool.description, tool.name).toContain("262144 bytes");
      expect(tool.description, tool.name).toContain("30000 ms");
    }
    const run = tools.find(tool => tool.name === "run_sql");
    expect(run?.description).toContain("Stage 2 SQL");
    expect(run?.description).toContain("sql:egress");
    expect(run?.description).toContain("SHOW OPERATIONS ID");
    expect(tools.find(tool => tool.name === "explain")?.description).toContain("sql:egress");
  });
});

describe("遅延した副作用の防止と監査", () => {
  it("遅い監査開始から戻っても SQL を実行せず、ツールは時間切れになる", async () => {
    const events: AuditEvent[] = [];
    let beginAuditImpl: NonNullable<AccountApi["beginAudit"]> = async () => ({ ok: null });
    const auditImpl: NonNullable<AccountApi["audit"]> = async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    };
    const h = new Harness({
      beginAudit: event => beginAuditImpl(event),
      audit: items => auditImpl(items),
    });
    const { mcp } = await mcpFor(h);
    events.length = 0;
    const auditStarted = deferred();
    const releaseAudit = deferred();
    beginAuditImpl = async (event) => {
      if (event.event_type === "QUERY") {
        auditStarted.resolve();
        await releaseAudit.promise;
      }
      return { ok: null };
    };
    vi.useFakeTimers({ now: Date.now() });
    const running = mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 1" } });
    await auditStarted.promise;
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError).toBe(true);
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(h.warehouseCalls).toBe(0);
    expect(h.engine("WH").received).toHaveLength(0);
    releaseAudit.resolve();
    await until(() => events.some(event => event.event_type === "QUERY"), "query audit");
    expect(events.find(event => event.event_type === "QUERY")).toMatchObject({
      route: "MCP",
      execution_status: "FAIL",
      error_code: "STATEMENT_TIMEOUT",
    });
    expect(h.warehouseCalls).toBe(0);
  });

  it("期限切れの後に届いた redirect で次のウェアハウスへ送らない", async () => {
    const h = new Harness();
    const { mcp } = await mcpFor(h);
    const use = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "USE WAREHOUSE wh" } }));
    expect(use.isError).toBe(false);
    vi.useFakeTimers({ now: Date.now() });
    const gate = h.gate("WH2");
    const redirectStarted = deferred();
    const releaseRedirect = deferred();
    gate.submit = async () => {
      redirectStarted.resolve();
      await releaseRedirect.promise;
      return { kind: "redirect", warehouse: h.id("WH") };
    };
    const running = mcp.callTool({
      name: "run_sql",
      arguments: { sql: "SELECT 1", warehouse_id: h.id("WH2") },
    });
    await redirectStarted.promise;
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError).toBe(true);
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(h.warehouseCalls).toBe(1);
    releaseRedirect.resolve();
    await flushAsync();
    expect(h.warehouseCalls).toBe(1);
    expect(h.engine("WH").received).toHaveLength(0);
  });

  it("コミット済みの文の監査は、ツールの時間切れで失敗に上書きされず operation_id を返す", async () => {
    const events: AuditEvent[] = [];
    let auditImpl: NonNullable<AccountApi["audit"]> = async () => ({ ok: null });
    const h = new Harness({
      beginAudit: async () => ({ ok: null }),
      audit: async (items) => {
        const result = await auditImpl(items);
        events.push(...structuredClone(items));
        return result;
      },
    });
    const { mcp } = await mcpFor(h, "openid sql:read sql:admin", "ACCOUNTADMIN");
    events.length = 0;
    const auditStarted = deferred();
    const releaseAudit = deferred();
    auditImpl = async (items) => {
      if (items.some(event => event.event_type === "QUERY")) {
        auditStarted.resolve();
        await releaseAudit.promise;
      }
      return { ok: null };
    };
    vi.useFakeTimers({ now: Date.now() });
    const operation = uuid7();
    const running = mcp.callTool({
      name: "run_sql",
      arguments: { sql: "CREATE ROLE mcp_timeout_committed", operation_id: operation },
    });
    await auditStarted.promise;
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError).toBe(true);
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(result.body.operation_id).toBe(operation);
    releaseAudit.resolve();
    await until(() => events.some(event => event.event_type === "QUERY"), "committed audit");
    expect(events.find(event => event.event_type === "QUERY")).toMatchObject({
      operation_id: operation,
      execution_status: "SUCCESS",
      error_code: "",
    });
    expect(h.log.entries.some(entry => entry.type === "execute" && entry.sql.includes("CREATE ROLE mcp_timeout_committed"))).toBe(true);
  });
});

describe("ゲートの期限と別呼び出しの独立性", () => {
  it("キューで待つ MCP の文だけが時間切れになり、実行中の別の文は止めない", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { admin, mcp } = await mcpFor(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const use = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "USE WAREHOUSE wh" } }));
    expect(use.isError).toBe(false);
    vi.useFakeTimers({ now: Date.now() });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = h.sql(admin, "SELECT 1");
    await until(() => engine.received.length === 1, "first statement");
    const beforeCalls = h.warehouseCalls;
    const queued = mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 2" } });
    await until(() => h.warehouseCalls > beforeCalls, "queued MCP statement");
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const timedOut = toolJson(await queued);
    expect(timedOut.isError).toBe(true);
    expect(timedOut.body.code).toBe("STATEMENT_TIMEOUT");
    expect(engine.received).toHaveLength(1);
    expect(engine.cancelled).toHaveLength(0);
    let firstSettled = false;
    void first.then(() => { firstSettled = true; });
    await flushAsync();
    expect(firstSettled).toBe(false);
    hold.resolve();
    expect((await first).status).toBe(200);
    engine.execHold = undefined;
    const after = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 3" } }));
    expect(after.isError).toBe(false);
    expect(engine.received).toHaveLength(2);
  });

  it("ゲートの内部読み取り（AI の実行経路）にも期限を渡し、待機を止めて実行をそのIDで中断する", async () => {
    const h = new Harness({ gate: { maxConcurrent: 1 } });
    const { admin } = await standardSetup(h);
    await h.ok(admin, "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 1");
    const session = await sessionKey(admin);
    vi.useFakeTimers({ now: Date.now() });
    const engine = h.engine("WH");
    const gate = h.gate("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const first = gate.executeBoundQuery(session, "SELECT 1", uuid7());
    await until(() => engine.received.length === 1, "bound query");
    const queued = gate.executeBoundQuery(session, "SELECT 2", uuid7(), {
      deadlineMs: Date.now() + DEADLINE_MS,
    });
    const queuedRejection = expect(queued).rejects.toMatchObject({ code: "STATEMENT_TIMEOUT" });
    await flushAsync();
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    await queuedRejection;
    expect(engine.received).toHaveLength(1);
    hold.resolve();
    const done = await first;
    expect(done.kind).toBe("engine");

    const runningHold = deferred();
    engine.execHold = runningHold.promise;
    const timed = gate.executeBoundQuery(session, "SELECT 3", uuid7(), {
      deadlineMs: Date.now() + DEADLINE_MS,
    });
    await until(() => engine.received.length === 2, "timed bound query");
    expect(engine.received[1]?.timeout_ms).toBeGreaterThan(0);
    expect(engine.received[1]?.timeout_ms).toBeLessThanOrEqual(DEADLINE_MS);
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = await timed;
    expect(result.kind).toBe("engine");
    expect(engine.cancelled).toEqual([engine.received[1]?.query_id]);
    if (result.kind === "engine") {
      expect(result.response.status).toBe(499);
      expect(await errorCode(result.response)).toBe("QUERY_CANCELLED");
    }
    runningHold.resolve();
  });

  it("実行中の文には期限から残り時間を timeout_ms として渡し、時間切れ後も別の文は動く", async () => {
    const h = new Harness();
    const { admin, mcp } = await mcpFor(h);
    const use = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "USE WAREHOUSE wh" } }));
    expect(use.isError).toBe(false);
    vi.useFakeTimers({ now: Date.now() });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const other = h.sql(admin, "SELECT 10");
    await until(() => engine.received.length === 1, "other statement");
    const running = mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 1" } });
    await until(() => engine.received.length === 2, "MCP statement");
    const request = engine.received[1]!;
    expect(request.timeout_ms).toBeGreaterThan(0);
    expect(request.timeout_ms).toBeLessThanOrEqual(DEADLINE_MS);
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError).toBe(true);
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(engine.cancelled).toEqual([request.query_id]);
    let otherSettled = false;
    void other.then(() => { otherSettled = true; });
    await flushAsync();
    expect(otherSettled).toBe(false);
    hold.resolve();
    expect((await other).status).toBe(200);
    engine.execHold = undefined;
    const after = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 2" } }));
    expect(after.isError).toBe(false);
  });

  it("期限到達で送信済みの対象だけを中断し、cancel 失敗後の遅着成功を採用しない", async () => {
    const h = new Harness();
    const { admin, mcp } = await mcpFor(h);
    const use = toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql: "USE WAREHOUSE wh" } }));
    expect(use.isError).toBe(false);
    vi.useFakeTimers({ now: Date.now() });
    const engine = h.engine("WH");
    const hold = deferred();
    engine.execHold = hold.promise;
    const other = h.sql(admin, "SELECT 10");
    await until(() => engine.received.length === 1, "other statement");
    const running = mcp.callTool({ name: "run_sql", arguments: { sql: "SELECT 1" } });
    await until(() => engine.received.length === 2, "MCP statement");
    const request = engine.received[1]!;
    const cancel = vi.spyOn(engine, "cancel").mockImplementation(async (_size, id) => {
      engine.cancelled.push(id);
      throw new Error("cancel failed");
    });
    await vi.advanceTimersByTimeAsync(DEADLINE_MS);
    const result = toolJson(await running);
    expect(result.isError).toBe(true);
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(cancel).toHaveBeenCalledTimes(1);
    expect(engine.cancelled).toEqual([request.query_id]);
    hold.resolve();
    await flushAsync();
    expect(result.body.code).toBe("STATEMENT_TIMEOUT");
    expect(engine.received).toHaveLength(2);
  });

  it("同期的に期限を超えた work の成功は採用しない", async () => {
    let now = 1_700_000_000_000;
    const result = withDeadline(async () => {
      now += DEADLINE_MS;
      return { ok: true };
    }, DEADLINE_MS, () => now);
    await expect(result).rejects.toMatchObject({ code: "STATEMENT_TIMEOUT" });
  });

  it("fromAccount は期限付きでも即時の失敗をタイムアウトにしない", async () => {
    const deadlineMs = Date.now() + DEADLINE_MS;
    await expect(fromAccount(async () => {
      throw new Error("account unavailable");
    }, undefined, deadlineMs)).rejects.toMatchObject({ code: "AUTHORIZATION_UNAVAILABLE" });
    const syncDeadlineMs = Date.now() + DEADLINE_MS;
    await expect(fromAccount((() => {
      throw new Error("account unavailable");
    }) as () => never, undefined, syncDeadlineMs)).rejects.toMatchObject({ code: "AUTHORIZATION_UNAVAILABLE" });
  });
});
