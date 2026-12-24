// 段階0の計画08のローカルの受け入れ条件（認証とMCP）。
import { describe, expect, it } from "vitest";
import { uuid7 } from "../src/core/wasm";
import { authIssuer } from "../src/auth/auth";
import { BASE_URL, Harness, standardSetup } from "./harness";
import { type Fetch, OAuthClient, dpopKey, mcpClient, signIn, toolJson } from "./oauth";

const RESOURCE = `${BASE_URL}/mcp`;

/** Better Authの利用者を作り、Account DOの利用者（同じ外部ID）に結び付ける。 */
async function linkedUser(h: Harness, admin: string, name: string): Promise<{ email: string; password: string; id: string }> {
  const email = `${name.toLowerCase()}@example.com`;
  const password = "correct horse battery staple";
  const r = await h.auth.api.signUpEmail({ body: { email, password, name } });
  const res = await h.app.request("/v1/dev/users", {
    method: "POST",
    headers: { authorization: `Bearer ${admin}` },
    body: JSON.stringify({ name, subject: r.user.id, no_secondary_roles: true, default_role: "ANALYST" }),
  });
  if (res.status !== 201) throw new Error(`link ${name}: ${res.status} ${await res.text()}`);
  return { email, password, id: r.user.id };
}

function fetchOf(h: Harness): Fetch {
  return (request) => h.app.request(request);
}

async function aliceWithMcp(h: Harness) {
  const { admin } = await standardSetup(h);
  // standardSetup の ALICE は開発用の外部IDなので、Better Authの利用者に結び付いた BOB を使う。
  const bob = await linkedUser(h, admin, "BOB");
  await h.all(admin, "GRANT ROLE analyst TO USER bob");
  const cookie = await signIn(fetchOf(h), bob.email, bob.password);
  return { admin, bob, cookie };
}

describe("認証とMCP（計画08）", () => {
  it.each(["CREATE TABLE", "CREATE OR REPLACE TABLE", "CREATE TABLE IF NOT EXISTS"])("checks %s CTAS scopes and replays run_sql", async (verb) => {
    const operation = uuid7();
    let sends = 0;
    const stages: [string, string, number, number][] = [];
    const h = new Harness({ insert: {
      insertStep: async (_warehouse, request, execution) => {
        if (execution) {
          expect(execution.user).toBeTruthy();
          stages.push([request.stage, execution.queryId, execution.queuedMs, execution.ranMs]);
        }
        switch (request.stage) {
          case "plan_ctas":
            return JSON.stringify({ request: request.request, plan: "fixture", queueUsedMs: 3, runUsedMs: 5,
              columns: [{ name: "ID", logical_type: "BIGINT", nullable: true }] });
          case "inspect":
            return JSON.stringify({ ...request, table_uuid: operation, schema_id: 0,
              snapshot_id: null, prefixes: ["fixture/data"], queueUsedMs: 7, runUsedMs: 11 });
          case "prepare_ctas":
            return JSON.stringify({ body: JSON.stringify({ updates: [{ snapshot: {
              "snapshot-id": 42, "schema-id": 0, "timestamp-ms": 1700000000000, summary: { "added-files-size": "512",
                [`shirokuma.op.${operation.replaceAll("-", "")}.1`]: "ctas" },
            } }] }) });
          case "send":
            sends++;
            return "{}";
          case "check_ctas_mappings":
            return "true";
          default:
            throw new Error("Unexpected CTAS step");
        }
      },
      reconcileData: async () => JSON.stringify({ kind: "committed",
        version: { table_uuid: operation, schema_id: 0, snapshot_id: 42 } }),
    } });
    const { admin, cookie } = await aliceWithMcp(h);
    await h.all(admin, "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst");
    const args = { sql: `${verb} sales.raw.copy_orders AS SELECT * FROM sales.raw.orders`, operation_id: operation };
    for (const scopes of ["openid sql:read", "openid sql:read sql:admin", "openid sql:read sql:admin sql:write"]) {
      const client = new OAuthClient(fetchOf(h), RESOURCE);
      const mcp = await mcpClient(fetchOf(h), await client.login(cookie, scopes));
      const run = async (input: { sql: string; operation_id?: string }) =>
        toolJson(await mcp.callTool({ name: "run_sql", arguments: input }));
      await run({ sql: "USE WAREHOUSE wh" });
      if (!scopes.includes("sql:write")) {
        expect(JSON.stringify((await run(args)).body)).toContain("INSUFFICIENT_PRIVILEGES");
        expect(sends).toBe(0);
        continue;
      }
      if (verb === "CREATE OR REPLACE TABLE") {
        expect((await run({ sql: "CREATE TABLE sales.raw.copy_orders (old_val BIGINT)" })).isError).toBe(false);
      }
      for (let attempt = 0; attempt < 2; attempt++) {
        const result = await run(args);
        expect(result.isError, JSON.stringify(result.body)).toBe(false);
        expect(result.body.rows).toEqual([["Table COPY_ORDERS successfully created."]]);
      }
      if (verb === "CREATE TABLE IF NOT EXISTS") {
        const noop = { ...args, operation_id: uuid7() };
        for (let attempt = 0; attempt < 2; attempt++) {
          const result = await run(noop);
          expect(result.isError).toBe(false);
          expect(result.body.rows).toEqual([["COPY_ORDERS already exists, statement succeeded."]]);
        }
      }
    }
    expect(sends).toBe(1);
    const id = stages[0]?.[1];
    expect(id).toBeTruthy();
    expect(stages).toEqual(verb !== "CREATE OR REPLACE TABLE" ? [
      ["plan_ctas", id, 0, 0], ["inspect", id, 3, 5], ["prepare_ctas", id, 10, 16],
    ] : [
      ["inspect", id, 0, 0], ["plan_ctas", id, 7, 11], ["inspect", id, 10, 16],
      ["prepare_ctas", id, 17, 27], ["inspect", id, 17, 27],
    ]);
  });

  it.each([["CREATE", "(id BIGINT)"], ["CREATE", "LIKE sales.raw.orders"], ["CREATE OR REPLACE", "(id BIGINT)"], ["CREATE OR REPLACE", "LIKE sales.raw.orders"]])("run_sql replays %s TABLE %s", async (verb, definition) => {
    const h = new Harness();
    const {admin, cookie} = await aliceWithMcp(h);
    await h.all(admin, "GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst");
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const mcp = await mcpClient(fetchOf(h), await client.login(cookie, "openid sql:read sql:admin"));
    const run = async (args: {sql: string; operation_id?: string}) => toolJson(await mcp.callTool({name:"run_sql", arguments:args}));
    expect((await run({sql:"USE WAREHOUSE wh"})).isError).toBe(false);
    if (verb === "CREATE OR REPLACE") {
      expect((await run({sql:"CREATE TABLE sales.raw.mcp_create (old_col BIGINT)"})).isError).toBe(false);
    }
    const args = {sql:`${verb} TABLE sales.raw.mcp_create ${definition}`, operation_id:uuid7()};
    const count = h.created.length;
    for (let i = 0; i < 2; i++) {
      const result = await run(args);
      expect(result.isError, JSON.stringify(result.body)).toBe(false);
      expect(result.body.rows).toEqual([["Table MCP_CREATE successfully created."]]);
    }
    expect(h.created.length).toBe(count + 1);
  });

  it("トークンのない要求には、保護リソースのメタデータへの案内を返す", async () => {
    const h = new Harness();
    const res = await h.app.request("/mcp", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    expect(res.status).toBe(401);
    expect(res.headers.get("www-authenticate")).toContain(`resource_metadata="${BASE_URL}/.well-known/oauth-protected-resource/mcp"`);
    const meta = (await (await h.app.request("/.well-known/oauth-protected-resource/mcp")).json()) as Record<string, unknown>;
    expect(meta.resource).toBe(RESOURCE);
    expect(meta.authorization_servers).toEqual([`${BASE_URL}/api/auth`]);
    const as = (await (await h.app.request("/.well-known/oauth-authorization-server/api/auth")).json()) as Record<string, unknown>;
    expect(as.issuer).toBe(`${BASE_URL}/api/auth`);
    expect(as.code_challenge_methods_supported).toEqual(["S256"]);
  });

  it("Bearer＋PKCEのクライアントで、接続 → ツールの一覧 → 本人確認が通る", async () => {
    const h = new Harness();
    const { cookie } = await aliceWithMcp(h);
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const tokens = await client.login(cookie, "openid offline_access sql:read");
    expect(tokens.token_type.toLowerCase()).toBe("bearer");
    const mcp = await mcpClient(fetchOf(h), tokens);
    const tools = await mcp.listTools();
    expect(tools.tools.map((t) => t.name).sort()).toEqual(["describe_object", "explain", "list_objects", "query_history", "run_sql", "whoami"]);
    const me = toolJson(await mcp.callTool({ name: "whoami", arguments: {} }));
    expect(me.isError).toBe(false);
    expect(me.body).toMatchObject({ user: "BOB", role: "ANALYST", capabilities: ["read"] });
  });
});

describe("トークンの拒否とDPoP（計画08）", () => {
  it("DPoP対応のクライアントで、接続 → ツールの一覧 → 本人確認が通り、証明の使い回しは拒否する", async () => {
    const h = new Harness();
    const { cookie } = await aliceWithMcp(h);
    const key = await dpopKey();
    const client = new OAuthClient(fetchOf(h), RESOURCE, key);
    const tokens = await client.login(cookie, "openid sql:read");
    expect(tokens.token_type).toBe("DPoP");
    const mcp = await mcpClient(fetchOf(h), tokens, key);
    expect((await mcp.listTools()).tools.map((t) => t.name)).toContain("whoami");
    expect(toolJson(await mcp.callTool({ name: "whoami", arguments: {} })).body).toMatchObject({ user: "BOB" });

    // 同じ証明をもう一度使うと拒否する（使用済みの記録は認証DBにある）。
    const proof = await key.proof("POST", RESOURCE, tokens.access_token);
    const call = () =>
      h.app.request(RESOURCE, {
        method: "POST",
        headers: { authorization: `DPoP ${tokens.access_token}`, DPoP: proof, "content-type": "application/json", accept: "application/json, text/event-stream" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: { _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } }),
      });
    const first = await call();
    expect(first.status).not.toBe(401);
    const replay = await call();
    expect(replay.status).toBe(401);
    // DPoPに結び付いたトークンを、Bearerとして使うことはできない。
    const asBearer = await h.app.request("/mcp", {
      method: "POST",
      headers: { authorization: `Bearer ${tokens.access_token}`, "content-type": "application/json" },
      body: "{}",
    });
    expect(asBearer.status).toBe(401);
    // 別の鍵の証明も拒否する。
    const other = await dpopKey();
    expect(
      (
        await h.app.request("/mcp", {
          method: "POST",
          headers: {
            authorization: `DPoP ${tokens.access_token}`,
            DPoP: await other.proof("POST", RESOURCE, tokens.access_token),
            "content-type": "application/json",
          },
          body: "{}",
        })
      ).status,
    ).toBe(401);
  });

  it("audienceの違うトークンではツールを実行しない", async () => {
    const h = new Harness();
    const { cookie } = await aliceWithMcp(h);
    // 同じ認証DB・同じ鍵で、別の保護リソースに向けたトークンを作る。
    const { createAuth } = await import("../src/auth/auth");
    const other = createAuth({
      database: h.db,
      baseURL: BASE_URL,
      secret: (await import("./harness")).AUTH_SECRET,
      allowSignUp: false,
      resource: `${BASE_URL}/other`,
    });
    const client = new OAuthClient((r) => other.handler(r), `${BASE_URL}/other`);
    const tokens = await client.login(cookie, "openid sql:read");
    const res = await h.app.request("/mcp", {
      method: "POST",
      headers: { authorization: `Bearer ${tokens.access_token}`, "content-type": "application/json" },
      body: "{}",
    });
    expect(res.status).toBe(401);
  });

  it("期限切れのトークンではツールを実行しない", async () => {
    const h = new Harness({ accessTokenExpiresIn: 1 });
    const { cookie } = await aliceWithMcp(h);
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const tokens = await client.login(cookie, "openid sql:read");
    await new Promise((r) => setTimeout(r, 2_100));
    const res = await h.app.request("/mcp", {
      method: "POST",
      headers: { authorization: `Bearer ${tokens.access_token}`, "content-type": "application/json" },
      body: "{}",
    });
    expect(res.status).toBe(401);
  });

  it("SQLのスコープがないトークンは、MCPの入口で insufficient_scope", async () => {
    const h = new Harness();
    const { cookie } = await aliceWithMcp(h);
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const tokens = await client.login(cookie, "openid offline_access");
    const res = await h.app.request("/mcp", {
      method: "POST",
      headers: { authorization: `Bearer ${tokens.access_token}`, "content-type": "application/json" },
      body: "{}",
    });
    expect(res.status).toBe(403);
    expect(res.headers.get("www-authenticate")).toContain("insufficient_scope");
  });

  it("同時にリフレッシュしても、トークンのローテーションが壊れない", async () => {
    const h = new Harness();
    const { cookie } = await aliceWithMcp(h);
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const tokens = await client.login(cookie, "openid offline_access sql:read");
    const refresh = tokens.refresh_token!;
    const [a, b] = await Promise.all([client.refresh(refresh), client.refresh(refresh)]);
    const statuses = [a.status, b.status];
    expect(statuses).toContain(200);
    const winner = (await (a.status === 200 ? a : b).json()) as { refresh_token: string; access_token: string };
    if (statuses.every((s) => s === 200)) {
      const other = (await (a.status === 200 ? b : a).json()) as { refresh_token: string };
      expect(other.refresh_token).toBe(winner.refresh_token);
    } else {
      // 同時に届いたもう1つは invalid_grant になりうる。再送の猶予（30秒）の間にやり直せば、勝った側と同じ応答が返る。
      const retry = await client.refresh(refresh);
      expect(retry.status).toBe(200);
      expect(((await retry.json()) as { refresh_token: string }).refresh_token).toBe(winner.refresh_token);
    }
    const ta = winner;
    // 新しいリフレッシュトークンで続けられ、得たアクセストークンでMCPを使える。
    const next = await client.refresh(ta.refresh_token);
    expect(next.status).toBe(200);
    const tn = (await next.json()) as { access_token: string; token_type: string };
    const mcp = await mcpClient(fetchOf(h), { access_token: tn.access_token, token_type: tn.token_type });
    expect(toolJson(await mcp.callTool({ name: "whoami", arguments: {} })).body).toMatchObject({ user: "BOB" });
  });
});

describe("スコープと文の能力（計画08、仕様書 §9）", () => {
  async function readOnly(h: Harness) {
    const ctx = await aliceWithMcp(h);
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const tokens = await client.login(ctx.cookie, "openid sql:read");
    return { ...ctx, mcp: await mcpClient(fetchOf(h), tokens) };
  }

  it("オブジェクト名を要素ごとに扱い、参照権限の取り消しを反映する", async () => {
    const h = new Harness();
    const { admin, mcp } = await readOnly(h);
    const call = async (name: string, args: Record<string, unknown>) =>
      toolJson(await mcp.callTool({ name, arguments: args }));
    const name = 'x.雪"; SHOW USERS; --';
    const target = 'SALES.RAW."x.雪""; SHOW USERS; --"';
    await h.ok(admin, "CREATE TABLE " + target + " (n BIGINT)");
    await h.ok(admin, "GRANT SELECT ON TABLE " + target + " TO ROLE analyst");
    const args = { kind: "table", name: ["SALES", "RAW", name] };
    const list = { kind: "table", database: "SALES", schema: "RAW" };
    expect((await call("list_objects", list)).body.rows).toContainEqual(expect.arrayContaining([name]));
    const result = await call("describe_object", args);
    expect(result.isError, JSON.stringify(result.body)).toBe(false);
    expect(result.body.rows).toContainEqual(expect.arrayContaining(["N", "BIGINT"]));
    await h.ok(admin, "REVOKE SELECT ON TABLE " + target + " FROM ROLE analyst");
    expect((await call("describe_object", args)).isError).toBe(true);
    expect((await call("list_objects", list)).body.rows).not.toContainEqual(expect.arrayContaining([name]));
    expect(h.engine("WH").received).toHaveLength(0);
  });

  it("EXPLAIN は内側の文の能力も検査し、複数文を受け付けない", async () => {
    const h = new Harness();
    const { mcp } = await readOnly(h);
    await mcp.callTool({ name: "run_sql", arguments: { sql: "USE WAREHOUSE wh" } });
    for (const sql of ["SELECT seq.NEXTVAL", "SELECT 1; SELECT 2"]) {
      const denied = toolJson(await mcp.callTool({ name: "explain", arguments: { sql } }));
      expect(denied.isError).toBe(true);
      if (sql.includes("NEXTVAL")) expect(denied.body.code).toBe("INSUFFICIENT_PRIVILEGES");
    }
    expect(h.engine("WH").received).toHaveLength(0);
  });

  it("引数の範囲や組み合わせが不正なときは SQL を実行しない", async () => {
    const h = new Harness();
    const { mcp } = await readOnly(h);
    const cases: [string, Record<string, unknown>][] = [
      ["describe_object", { kind: "table", name: [] }],
      ["describe_object", { kind: "user", name: ["A", "B"] }],
      ["list_objects", { kind: "role", database: "SALES" }],
      ["list_objects", { kind: "table", sql: "SHOW USERS" }],
      ["query_history", { limit: 1001 }],
      ["query_history", { limit: 1.2 }],
      ["query_history", { limit: "1" }],
      ["explain", { sql: "SELECT 1", format: "analyze" }],
    ];
    for (const [name, args] of cases) {
      const result = await mcp.callTool({ name, arguments: args });
      expect(result.isError, JSON.stringify(args)).toBe(true);
    }
    expect(h.engine("WH").received).toHaveLength(0);
  });

  it("読取だけのスコープで、読む文は通り、DDL・書込・NEXTVALは拒否する", async () => {
    const unexpected = async () => { throw new Error("Read-only scope reached write transport"); };
    const h = new Harness({ insert: { insertStep: unexpected, reconcileData: unexpected } });
    const { admin, mcp } = await readOnly(h);
    await h.all(admin, "USE SCHEMA sales.raw; GRANT INSERT ON TABLE sales.raw.orders TO ROLE analyst; GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst");
    const run = async (sql: string) => toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql } }));
    // MCPのセッションは次の呼び出しにも残る（USE WAREHOUSE は読取の能力で足りる）。
    expect((await run("USE WAREHOUSE wh")).isError).toBe(false);
    const read = await run("SELECT id FROM sales.raw.orders");
    expect(read.isError, JSON.stringify(read.body)).toBe(false);
    expect(read.body).toMatchObject({ route: "warehouse", columns: [{ name: "X" }], rows: [[1], [2]] });
    const show = await run("SHOW TABLES IN SCHEMA sales.raw");
    expect(show.isError).toBe(false);
    for (const sql of [
      "CREATE TABLE sales.raw.t2 (x INT)",
      "INSERT INTO sales.raw.orders (id) VALUES (1)",
      "SELECT seq.NEXTVAL",
      "GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
    ]) {
      const r = await run(sql);
      expect(r.isError, sql).toBe(true);
      expect(r.body.code, sql).toBe("INSUFFICIENT_PRIVILEGES");
    }
    // 拒否した文はエンジンに届かない（届いたのは最初の SELECT だけ）。
    expect(h.engine("WH").received).toHaveLength(1);
  });

  it("定義の中で NEXTVAL を使うビュー越しの読み取りも、読取だけのスコープでは拒否する", async () => {
    const unexpected = async () => { throw new Error("Read-only scope reached write transport"); };
    const h = new Harness({ insert: { insertStep: unexpected, reconcileData: unexpected } });
    const { admin, mcp } = await readOnly(h);
    await h.all(
      admin,
      `USE SCHEMA sales.raw;
       CREATE SEQUENCE mcp_seq;
       CREATE VIEW mcp_nextval_view AS SELECT mcp_seq.NEXTVAL AS n;
       CREATE VIEW mcp_plain_view AS SELECT id FROM orders;
       GRANT SELECT ON VIEW mcp_nextval_view TO ROLE analyst;
       GRANT USAGE ON SEQUENCE mcp_seq TO ROLE analyst;
       GRANT SELECT ON VIEW mcp_plain_view TO ROLE analyst`,
    );
    const run = async (sql: string) => toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql } }));
    expect((await run("USE WAREHOUSE wh")).isError).toBe(false);
    const denied = await run("SELECT n FROM sales.raw.mcp_nextval_view");
    expect(denied.isError, JSON.stringify(denied.body)).toBe(true);
    expect(denied.body.code, JSON.stringify(denied.body)).toBe("INSUFFICIENT_PRIVILEGES");
    // 拒否した文はエンジンに届かない。
    expect(h.engine("WH").received).toHaveLength(0);
    // 対照: 通常のビューは読取だけのスコープでも読める。
    const control = await run("SELECT id FROM sales.raw.mcp_plain_view");
    expect(control.isError, JSON.stringify(control.body)).toBe(false);
    expect(control.body).toMatchObject({ route: "warehouse", rows: [[1], [2]] });
    expect(h.engine("WH").received).toHaveLength(1);
  });
});

describe("最初の管理者とログイン（仕様書 §4.1）", () => {
  it("セットアップ用の資格情報で最初の管理者を作り、知らない人は登録待ちになる", async () => {
    const h = new Harness({ setupCredential: true, setupToken: "setup-0123456789" });
    const f = fetchOf(h);
    await h.auth.api.signUpEmail({ body: { email: "owner@example.com", password: "owner password 123", name: "Owner" } });
    await h.auth.api.signUpEmail({ body: { email: "guest@example.com", password: "guest password 123", name: "Guest" } });
    const owner = await signIn(f, "owner@example.com", "owner password 123");
    const guest = await signIn(f, "guest@example.com", "guest password 123");
    const setup = (cookie: string, token: string) =>
      h.app.request("/v1/setup", { method: "POST", headers: { cookie }, body: JSON.stringify({ token, name: "OWNER" }) });
    // 管理者がいない間は、ログインしてもセッションを開けない。
    expect((await h.app.request("/v1/sessions", { method: "POST", headers: { cookie: owner } })).status).toBe(403);
    expect((await setup(owner, "wrong")).status).toBe(403);
    expect((await setup(owner, "setup-0123456789")).status).toBe(201);
    // 2回目は使えない。
    expect((await setup(guest, "setup-0123456789")).status).toBeGreaterThanOrEqual(400);
    const s = await h.app.request("/v1/sessions", { method: "POST", headers: { cookie: owner } });
    expect(s.status).toBe(201);
    const { token, session } = (await s.json()) as { token: string; session: { user: string; role: string } };
    expect(session).toMatchObject({ user: "OWNER", role: "ACCOUNTADMIN" });
    expect((await h.sql(token, "SHOW DATABASES")).status).toBe(200);
    // 知らない人は登録待ち（SQLの権限なし）。
    const g = await h.app.request("/v1/sessions", { method: "POST", headers: { cookie: guest } });
    expect(g.status).toBe(202);
    expect(((await g.json()) as { registration?: string }).registration).toMatch(/^[0-9a-f]{32}$/);
  });

  it("MCPでも、知らない人の whoami は登録待ちを返し、SQL ツールは実行しない", async () => {
    const h = new Harness();
    await standardSetup(h);
    await h.auth.api.signUpEmail({ body: { email: "eve@example.com", password: "eve password 1234", name: "Eve" } });
    const cookie = await signIn(fetchOf(h), "eve@example.com", "eve password 1234");
    const client = new OAuthClient(fetchOf(h), RESOURCE);
    const mcp = await mcpClient(fetchOf(h), await client.login(cookie, "openid sql:read"));
    const me = toolJson(await mcp.callTool({ name: "whoami", arguments: {} }));
    expect(me.body.registration).toMatch(/^[0-9a-f]{32}$/);
    for (const [name, args] of [
      ["run_sql", { sql: "SHOW DATABASES" }],
      ["list_objects", { kind: "database" }],
      ["describe_object", { kind: "database", name: ["SALES"] }],
      ["explain", { sql: "SELECT 1" }],
      ["query_history", {}],
    ] as const) {
      const result = toolJson(await mcp.callTool({ name, arguments: args }));
      expect(result.isError).toBe(true);
      expect(result.body.code).toBe("OBJECT_NOT_FOUND");
    }
  });
});

describe("MCPのセッションの使い回し", () => {
  it("同じ鍵でも、持ち主が今の外部IDの利用者でなければ使い回さず、開き直す", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const bob = await linkedUser(h, admin, "BOB");
    const as = (subject: string) => ({ issuer: authIssuer(BASE_URL), subject });
    const first = h.account.login("mcp-key", as(bob.id), null);
    expect(first).toMatchObject({ kind: "session", session: { user: "BOB" } });
    // 同じ鍵で別の外部IDが来た（外部IDの付け替えの後と同じ状況）: BOBのセッションは使わない。
    const other = h.account.login("mcp-key", as("someone-else"), null);
    expect(other.kind).toBe("registration");
    expect(() => h.account.sessionInfo("mcp-key")).toThrow();
    // 持ち主が合えば、使い回す（記録は増えない）。
    h.account.login("mcp-key-2", as(bob.id), null);
    const before = h.log.head();
    expect(h.account.login("mcp-key-2", as(bob.id), null).kind).toBe("session");
    expect(h.log.head()).toBe(before);
  });
});
