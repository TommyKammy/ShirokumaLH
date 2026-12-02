// wrangler dev（workerd、ローカルのD1とDO）に対して、計画08の流れを本物のHTTPで流す（SHIROKUMA_EDGE_URL のときだけ）。
//
//   cd apps/edge && npx wrangler d1 migrations apply shirokumalh-auth-dev --local --env dev
//   npx wrangler dev --env dev --port 8799
//   SHIROKUMA_EDGE_URL=http://localhost:8799 npx vitest run test/live.test.ts --disableConsoleIntercept
//
// ログイン・トークンの発行・MCPの呼び出しの時間（参考値）も出す。
import { describe, expect, it } from "vitest";
import { BASE_URL } from "./harness";
import { OAuthClient, dpopKey, mcpClient, signIn, toolJson } from "./oauth";

// 本番の設定のエッジ（SHIROKUMA_EDGE_PROD=1）には production.test.ts を流す（開発用の入口がないため）。
const live = process.env.SHIROKUMA_EDGE_PROD === "1" ? undefined : process.env.SHIROKUMA_EDGE_URL;

describe.skipIf(live === undefined)("wrangler dev での認証とMCP（計画08）", () => {
  it("2種類のクライアントで接続・本人確認・拒否が通る", { timeout: 120_000 }, async () => {
    expect(live).toBe(BASE_URL);
    const f = (r: Request) => fetch(r);
    const json = async (path: string, body: unknown, headers: Record<string, string> = {}) => {
      const res = await fetch(`${BASE_URL}${path}`, {
        method: "POST",
        headers: { "content-type": "application/json", origin: BASE_URL, ...headers },
        body: JSON.stringify(body),
      });
      return { status: res.status, body: (await res.json().catch(() => ({}))) as Record<string, unknown> };
    };
    const name = `U${Date.now()}`;
    const email = `${name.toLowerCase()}@example.com`;
    const password = "correct horse battery staple";
    const t0 = performance.now();
    const signUp = await json("/api/auth/sign-up/email", { email, password, name });
    const signUpMs = performance.now() - t0;
    expect(signUp.status, JSON.stringify(signUp.body)).toBe(200);
    const userId = (signUp.body.user as { id: string }).id;

    // 開発用の管理者で、Better Authの利用者をSQLの利用者に結び付け、ロールを付ける。
    const admin = (await json("/v1/sessions", { user: "ADMIN" })).body.token as string;
    const sql = (q: string) => json("/v1/sql", { sql: q }, { authorization: `Bearer ${admin}` });
    for (const q of ["USE ROLE ACCOUNTADMIN", `CREATE ROLE IF NOT EXISTS r_${name}`]) {
      const r = await sql(q);
      expect(r.status, `${q}: ${JSON.stringify(r.body)}`).toBe(200);
    }
    expect(
      (await json("/v1/dev/users", { name, subject: userId, default_role: `R_${name}`, no_secondary_roles: true }, { authorization: `Bearer ${admin}` }))
        .status,
    ).toBe(201);
    const grant = await sql(`GRANT ROLE r_${name} TO USER ${name}`);
    expect(grant.status, JSON.stringify(grant.body)).toBe(200);

    const t1 = performance.now();
    const cookie = await signIn(f, email, password);
    const signInMs = performance.now() - t1;

    // Bearer＋PKCE
    const bearer = new OAuthClient(f, `${BASE_URL}/mcp`);
    const t2 = performance.now();
    const tokens = await bearer.login(cookie, "openid offline_access sql:read");
    const tokenMs = performance.now() - t2;
    const m1 = await mcpClient(f, tokens);
    const t3 = performance.now();
    const me = toolJson(await m1.callTool({ name: "whoami", arguments: {} }));
    const whoamiMs = performance.now() - t3;
    expect(me.body).toMatchObject({ user: name, role: `R_${name}` });

    // DPoP
    const key = await dpopKey();
    const dpop = new OAuthClient(f, `${BASE_URL}/mcp`, key);
    const dt = await dpop.login(cookie, "openid sql:read");
    expect(dt.token_type).toBe("DPoP");
    const m2 = await mcpClient(f, dt, key);
    expect(toolJson(await m2.callTool({ name: "whoami", arguments: {} })).body).toMatchObject({ user: name });
    const proof = await key.proof("POST", `${BASE_URL}/mcp`, dt.access_token);
    const call = () =>
      fetch(`${BASE_URL}/mcp`, {
        method: "POST",
        headers: { authorization: `DPoP ${dt.access_token}`, DPoP: proof, "content-type": "application/json", accept: "application/json, text/event-stream" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: { _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } }),
      });
    // 1回目は認証を通る（本文の検証はMCPの層。ここでは401でないことだけを見る）。2回目は同じ証明なので401。
    expect((await call()).status).not.toBe(401);
    expect((await call()).status).toBe(401);

    // 読取だけのスコープではDDLを拒否する。
    const ddl = toolJson(await m1.callTool({ name: "run_sql", arguments: { sql: `CREATE ROLE r2_${name}` } }));
    expect(ddl.body.code).toBe("INSUFFICIENT_PRIVILEGES");

    console.log(
      JSON.stringify(
        {
          sign_up_ms: Math.round(signUpMs),
          sign_in_ms: Math.round(signInMs),
          register_authorize_consent_token_ms: Math.round(tokenMs),
          whoami_ms: Math.round(whoamiMs),
        },
        null,
        2,
      ),
    );
  });
});
