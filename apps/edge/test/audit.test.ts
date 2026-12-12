import { describe, expect, it } from "vitest";
import { type AuditEvent, auditCommand, auditEvent, auditStatement, redactSql } from "../src/audit";
import { uuid7 } from "../src/core/wasm";
import { BASE_URL, Harness, type HarnessOptions, errorCode, standardSetup } from "./harness";
import { type Fetch, OAuthClient, mcpClient, signIn } from "./oauth";

function recording(options: HarnessOptions = {}) {
  const events: AuditEvent[] = [];
  const h = new Harness({
    ...options,
    audit: async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    },
  });
  return { h, events };
}

describe("監査の入口", () => {
  it("構文エラー、引用符、コメント、資格情報の節も保存前に除去する", () => {
    for (const input of [
      "select 'a''PRIVATE', 123 -- PRIVATE", "select 'PRIVATE", "select $str$PRIVATE$str$",
      "select 1 // PRIVATE", "select 1 -- comment\rPRIVATE", "select /* PRIVATE */ 1", "SELECT /* /* comment */ PRIVATE */ 2", "SELECT E'\\'PRIVATE'",
      'CREATE STAGE st CREDENTIALS = (AWS_KEY_ID="PRIVATE")', "SET PASSWORD=PRIVATE",
      "CREATE USER foo EXTERNAL_ID = ('foo','PRIVATE')", "/* comment */ authorization: Bearer PRIVATE",
      "CREATE OR REPLACE SECURE /* comment */ VIEW v AS SELECT * FROM PRIVATE",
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
    const { h, events } = recording();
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
    h.accountFault = "hang";
    expect(await errorCode(await h.sql(alice, "SELECT 1"))).toBe("AUTHORIZATION_UNAVAILABLE");
    expect(events.at(-1)).toMatchObject({ execution_status: "FAIL", error_code: "AUTHORIZATION_UNAVAILABLE" });
  });

  it("登録待ち・管理者復旧・MCPログイン・run_sqlの失敗に秘密を残さない", async () => {
    const { h, events } = recording({ setupCredential: true, setupToken: "PRIVATE-owner" });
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
