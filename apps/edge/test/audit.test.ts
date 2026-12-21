import { readFileSync } from "node:fs";
import { describe, expect, it, vi } from "vitest";
import { type AuditEvent, auditCommand, auditEvent, auditStatement, redactSql } from "../src/audit";
import { uuid7 } from "../src/core/wasm";
import { BASE_URL, Harness, type HarnessOptions, deferred, errorCode, standardSetup } from "./harness";
import { type Fetch, OAuthClient, mcpClient, signIn } from "./oauth";

function recording(options: HarnessOptions = {}) {
  const starts: AuditEvent[] = [];
  const events: AuditEvent[] = [];
  const h = new Harness({
    beginAudit: async (event) => {
      starts.push(event); // 完了時の書き換えから独立した受付値であることも確かめる。
      return { ok: null };
    },
    ...options,
    audit: async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    },
  });
  return { h, starts, events };
}

it("Pipelines の列名・順序・型を監査イベントに合わせる", () => {
  const schema = new URL("../../../deploy/cloudflare/audit.json", import.meta.url);
  expect(JSON.parse(readFileSync(schema, "utf8")).fields).toEqual(
    Object.entries(auditEvent("QUERY", "SQL")).map(([name, value]) => ({
      name, type: typeof value === "number" ? "int64" : "string", required: true,
    })),
  );
});

describe("監査の入口", () => {
  it("構文エラー、引用符、コメント、資格情報の節も保存前に除去する", () => {
    for (const input of [
      "select 'a''PRIVATE', 123 -- PRIVATE", "select 'PRIVATE", "select $str$PRIVATE$str$",
      "select 1 // PRIVATE", "select 1 -- comment\rPRIVATE", "select /* PRIVATE */ 1", "SELECT /* /* comment */ PRIVATE */ 2", "SELECT E'\\'PRIVATE'",
      'CREATE STAGE st CREDENTIALS = (AWS_KEY_ID="PRIVATE")', "SET PASSWORD=PRIVATE",
      "CREATE USER foo EXTERNAL_ID = ('foo','PRIVATE')", "/* comment */ authorization: Bearer PRIVATE",
      "CREATE OR REPLACE SECURE /* comment */ VIEW v AS SELECT * FROM PRIVATE",
      "CREATE SECURE FUNCTION f(PRIVATE INT) RETURNS INT AS 'PRIVATE + 1'",
      "CREATE OR REPLACE SECURE FUNCTION f() RETURNS INT AS $$SELECT MAX(n) FROM PRIVATE$$",
      "CREATE ROW ACCESS POLICY p AS (x INT) RETURNS BOOLEAN -> PRIVATE",
      "ALTER MASKING POLICY p SET BODY -> PRIVATE",
      "GRANT ROLE foo TO USER bar /* PRIVATE */", "select 1; -- PRIVATE\nselect 'PRIVATE'",
    ]) expect(redactSql(input)).not.toContain("PRIVATE");
    expect(redactSql('SELECT "ID" FROM t WHERE col = 44')).toBe('SELECT "ID" FROM t WHERE col = ?');
    const dcl = auditEvent("QUERY", "SQL");
    auditStatement(dcl, '/* hidden */ REVOKE ROLE "a""1" FROM USER "u 1"');
    auditCommand(dcl, {}); // old core.wasm
    expect(dcl).toMatchObject({ event_type: "REVOKE_USER", object_name: 'a"1', grantee_name: "u 1" });
    const op = uuid7();
    const reconcile = auditEvent("QUERY", "SQL");
    auditStatement(reconcile, "ALTER OPERATION '" + op + "' RECONCILE");
    auditCommand(reconcile, { reconcile_operation: op });
    expect(reconcile).toMatchObject({ event_type: "RECONCILE", operation_id: op });
  });

  it("ログイン・DCL・文失敗・実行者と経路・Arrowの問い合わせIDを記録する", async () => {
    const { h, starts, events } = recording();
    const { admin, alice } = await standardSetup(h);
    expect(events).toContainEqual(expect.objectContaining({ event_type: "LOGIN", user_name: "ALICE", execution_status: "SUCCESS" }));
    expect(events).toContainEqual(expect.objectContaining({ event_type: "GRANT_ROLE", privilege: "SELECT", object_name: "SALES.RAW.ORDERS", grantee_name: "ANALYST" }));
    expect(events).toContainEqual(expect.objectContaining({ event_type: "GRANT_USER", privilege: "ROLE", object_name: "ANALYST", grantee_name: "ALICE" }));
    await h.ok(alice, "ALTER SESSION SET QUERY_TAG = 'tag/report-001'");
    const res = await h.app.request("/v1/sql", {
      method: "POST", headers: { authorization: "Bearer " + alice, "x-shirokuma-client": "cli" },
      body: JSON.stringify({ sql: "SELECT 'PRIVATE' FROM orders -- PRIVATE" }),
    });
    expect(res.ok).toBe(true);
    const id = res.headers.get("x-shirokuma-query-id");
    expect(id).toBeTruthy();
    expect(events.at(-1)).toMatchObject({
      event_type: "QUERY", route: "CLI", query_id: id, user_name: "ALICE", role_name: "ANALYST",
      warehouse_id: h.id("WH"), warehouse_name: "WH", query_tag: "tag/report-001", query_text: "SELECT ? FROM orders",
      execution_status: "SUCCESS", error_code: "",
    });
    expect(events.at(-1)?.user_id).toBeTruthy();
    expect(starts.at(-1)).toMatchObject({
      event_id: events.at(-1)?.event_id, user_id: events.at(-1)?.user_id, user_name: "ALICE",
      role_name: "ANALYST", route: "CLI", query_text: "SELECT ? FROM orders", query_tag: "tag/report-001",
      execution_status: "UNKNOWN", end_time: 0,
    });
    expect(starts).toContainEqual(expect.objectContaining({
      event_type: "GRANT_USER", privilege: "ROLE", object_name: "ANALYST", grantee_name: "ALICE",
    }));
    await h.ok(alice, "ALTER SESSION SET QUERY_TAG = 'Bearer PRIVATE'");
    expect((await h.sql(alice, "SELECT * FROM 'PRIVATE' WHERE")).ok).toBe(false);
    expect(events.at(-1)).toMatchObject({ execution_status: "FAIL", query_tag: "[REDACTED]", user_name: "ALICE" });
    await h.ok(admin, "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst");
    expect(events.at(-1)).toMatchObject({ event_type: "REVOKE_ROLE", warehouse_id: "", warehouse_name: "", privilege: "SELECT", object_name: "SALES.RAW.ORDERS" });
    expect(events.at(-1)?.operation_id).toBeTruthy();
    expect(events.every(e => e.start_time > 0 && e.start_time <= e.end_time)).toBe(true);
    expect(new Set(events.map(e => e.event_id)).size).toBe(events.length);
    expect(JSON.stringify(events)).not.toContain("PRIVATE");
    expect(JSON.stringify(events)).not.toContain(alice);
    expect(JSON.stringify(starts)).not.toContain("PRIVATE");
    expect(JSON.stringify(starts)).not.toContain(alice);
    const before = starts.length;
    h.accountFault = "hang";
    expect(await errorCode(await h.sql(alice, "SELECT 1"))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(events.at(-1)).toMatchObject({ execution_status: "FAIL", error_code: "AUTHORIZATION_UNAVAILABLE" });
    expect(starts).toHaveLength(before);
  });

  it.each(["SHOW ROLES", "SELECT id FROM sales.raw.orders"])(
    "監査の受付待ちに主ロールが変わったら %s を元の実行者の失敗として記録する",
    async (sql) => {
      const pending = deferred<AuditEvent>();
      const release = deferred();
      const { h, events } = recording({ beginAudit: async event => {
        if (event.query_text === sql) {
          pending.resolve(event);
          await release.promise;
        }
        return { ok: null };
      } });
      const { admin } = await standardSetup(h);
      await h.ok(admin, "GRANT ROLE analyst TO USER admin");
      const engine = h.engine("WH");
      const before = engine.received.length;
      const original = h.sql(admin, sql);
      const receipt = await pending.promise;
      try {
        expect(receipt).toMatchObject({ user_name: "ADMIN", role_name: "ACCOUNTADMIN" });
        await h.ok(admin, "USE ROLE analyst");
      } finally {
        release.resolve();
      }
      expect(await errorCode(await original)).toBe("AUTHORIZATION_UNAVAILABLE");
      expect(engine.received).toHaveLength(before);
      expect(events.filter(e => e.event_id === receipt.event_id)).toMatchObject([{
        user_name: "ADMIN", role_name: "ACCOUNTADMIN", query_text: sql,
        execution_status: "FAIL", error_code: "AUTHORIZATION_UNAVAILABLE",
      }]);
    },
  );

  it("登録待ち・管理者復旧・MCPログイン・run_sqlの失敗に秘密を残さない", async () => {
    const { h, starts, events } = recording({ setupCredential: true, setupToken: "PRIVATE-owner" });
    const fetch: Fetch = (request) => h.app.request(request);
    const person = async (name: string) => {
      const email = name + "@example.org", password = "PRIVATE-password";
      await h.auth.api.signUpEmail({ body: { email, password, name } });
      return signIn(fetch, email, password);
    };
    const owner = await person("owner");
    expect(events.at(-1)).toMatchObject({ event_type: "LOGIN", execution_status: "SUCCESS", route: "WEB" });
    const setup = (cookie: string, name: string) => h.app.request("/v1/setup", {
      method: "POST", headers: { cookie }, body: JSON.stringify({ name, token: "PRIVATE-" + name }),
    });
    expect((await setup(owner, "owner")).status).toBe(201);
    expect(events.at(-1)).toMatchObject({ event_type: "SETUP", execution_status: "SUCCESS" });
    const guest = await person("guest");
    expect((await h.app.request("/v1/sessions", { method: "POST", headers: { cookie: guest } })).status).toBe(202);
    expect(events.at(-1)).toMatchObject({ event_type: "LOGIN", error_code: "REGISTRATION_PENDING" });
    h.rotateSetupToken("PRIVATE-guest");
    expect((await setup(guest, "guest")).status).toBe(201);
    expect(events.at(-1)).toMatchObject({ event_type: "ADMIN_RECOVERED", execution_status: "SUCCESS" });
    expect((await h.app.request("/mcp", { method: "POST" })).status).toBe(401);
    expect(events.at(-1)).toMatchObject({ event_type: "LOGIN", route: "MCP", execution_status: "FAIL" });
    const oauth = new OAuthClient(fetch, BASE_URL + "/mcp");
    const client = await mcpClient(fetch, await oauth.login(owner, "openid sql:read"));
    await client.callTool({ name: "run_sql", arguments: { sql: "CREATE ROLE analyst /* PRIVATE */" } });
    expect(events.at(-2)).toMatchObject({ event_type: "LOGIN", user_name: "OWNER", route: "MCP" });
    expect(events.at(-1)).toMatchObject({ event_type: "QUERY", user_name: "OWNER", route: "MCP", error_code: "INSUFFICIENT_PRIVILEGES" });
    expect(JSON.stringify(events)).not.toContain("PRIVATE");
    expect(JSON.stringify(events)).not.toContain(owner);
    expect(starts.map(e => e.event_id)).toEqual(events.map(e => e.event_id));
    expect(starts.at(-2)).toMatchObject({ event_type: "LOGIN", route: "MCP" });
    expect(starts.at(-1)).toMatchObject({ event_type: "QUERY", user_name: "OWNER", route: "MCP" });
    expect(starts.filter(e => e.event_type === "SETUP")).toHaveLength(2);
    expect(JSON.stringify(starts)).not.toContain("PRIVATE");
    expect(JSON.stringify(starts)).not.toContain(owner);
    expect(JSON.stringify(starts)).not.toContain("@example.org");
  });

  it("受付が確定するまで書き込みを送らず、失敗しても同じ操作 ID を使える", async () => {
    const pending = deferred<AuditEvent>();
    const release = deferred();
    const operation = uuid7();
    let reject = true;
    const { h, events } = recording({ beginAudit: async event => {
      if (event.event_type !== "QUERY" || !reject) return { ok: null };
      pending.resolve(event);
      await release.promise;
      return { error: { code: "INTERNAL_ERROR", status: 500, sqlstate: "XX000", message: "PRIVATE" } };
    } });
    const admin = await h.open("ADMIN");
    const execute = vi.spyOn(h.account, "execute");
    const send = () => h.app.request("/v1/sql", {
      method: "POST", headers: { authorization: "Bearer " + admin },
      body: JSON.stringify({ sql: "CREATE ROLE audit_pending /* PRIVATE */", operation_id: operation }),
    });
    const first = send();
    const receipt = await pending.promise;
    expect(receipt).toMatchObject({
      operation_id: operation, user_name: "ADMIN", query_text: "CREATE ROLE audit_pending", execution_status: "UNKNOWN",
    });
    expect(execute).not.toHaveBeenCalled();
    release.resolve();
    const failed = await first;
    expect(failed.status).toBe(503);
    expect(await failed.text()).not.toContain("PRIVATE");
    expect(execute).not.toHaveBeenCalled();
    expect(events.at(-1)).toMatchObject({
      event_id: receipt.event_id, execution_status: "FAIL", error_code: "AUTHORIZATION_UNAVAILABLE",
    });
    reject = false;
    expect((await send()).status).toBe(200);
    expect(execute).toHaveBeenCalledTimes(1);
  });

  it("受付の通信失敗時に認証・セッション作成・管理者設定を開始しない", async () => {
    const { h, events } = recording({
      setupCredential: true, setupToken: "PRIVATE",
      beginAudit: async () => { throw new Error("PRIVATE"); },
    });
    const auth = vi.spyOn(h.auth, "handler");
    const session = vi.spyOn(h.account, "openSession");
    const setup = vi.spyOn(h.account, "completeSetup");
    for (const [path, body] of [
      ["/api/auth/sign-in/email", { email: "buyer@example.org", password: "PRIVATE" }],
      ["/v1/sessions", { user: "ADMIN" }],
      ["/v1/setup", { token: "PRIVATE", name: "ADMIN" }],
    ] as const) {
      const res = await h.app.request(path, { method: "POST", body: JSON.stringify(body) });
      expect(res.status).toBe(503);
      expect(await res.text()).not.toContain("PRIVATE");
    }
    expect(auth).not.toHaveBeenCalled();
    expect(session).not.toHaveBeenCalled();
    expect(setup).not.toHaveBeenCalled();
    expect(events).toHaveLength(3);
    expect(JSON.stringify(events)).not.toContain("PRIVATE");
  });

  it("監査を保存できなければ成功を返さない", async () => {
    const h = new Harness({ audit: async () => { throw new Error("PRIVATE"); } });
    const res = await h.app.request("/v1/sessions", { method: "POST", body: JSON.stringify({ user: "ADMIN" }) });
    expect(res.status).toBe(503);
    expect(await res.text()).not.toContain("PRIVATE");
    const operation = uuid7();
    const failAfterWrite = new Harness({ audit: async ([event]) => {
      if (event?.operation_id === operation) throw new Error("PRIVATE");
      return { ok: null };
    } });
    const admin = await failAfterWrite.open("ADMIN");
    const write = await failAfterWrite.app.request("/v1/sql", {
      method: "POST", headers: { authorization: "Bearer " + admin },
      body: JSON.stringify({ sql: "CREATE ROLE audit_test", operation_id: operation }),
    });
    expect(await errorCode(write)).toBe("OPERATION_OUTCOME_UNKNOWN");
  });
});
