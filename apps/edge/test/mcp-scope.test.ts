// 2-25。OAuth認可でscopeを省略したときの既定はsql:readだけにする。
// 動的登録したクライアントの一覧を暗黙の許可に使わず、明示したscopeは従来どおり許可する。
import { describe, expect, it } from "vitest";
import { BASE_URL, Harness, standardSetup } from "./harness";
import { type Fetch, OAuthClient, mcpClient, signIn, toolJson } from "./oauth";

const RESOURCE = `${BASE_URL}/mcp`;
const enc = new TextEncoder();

function b64url(bytes: Uint8Array): string {
  return btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

async function sha256(text: string): Promise<string> {
  return b64url(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(text))));
}

function randomString(): string {
  const b = new Uint8Array(32);
  crypto.getRandomValues(b);
  return b64url(b);
}

function fetchOf(h: Harness): Fetch {
  return (request) => h.app.request(request);
}

/** Better Authの利用者を作り、Account DOの利用者（同じ外部ID）に結び付ける。 */
async function linkedUser(h: Harness, admin: string, name: string): Promise<{ email: string; password: string }> {
  const email = `${name.toLowerCase()}@example.com`;
  const password = "correct horse battery staple";
  const r = await h.auth.api.signUpEmail({ body: { email, password, name } });
  const res = await h.app.request("/v1/dev/users", {
    method: "POST",
    headers: { authorization: `Bearer ${admin}` },
    body: JSON.stringify({ name, subject: r.user.id, no_secondary_roles: true, default_role: "ANALYST" }),
  });
  if (res.status !== 201) throw new Error(`link ${name}: ${res.status} ${await res.text()}`);
  return { email, password };
}

async function locationOf(res: Response): Promise<string> {
  const location = res.headers.get("location");
  if (location !== null) return location;
  const body = (await res.json().catch(() => null)) as { url?: string; redirect?: string } | null;
  const url = body?.url ?? body?.redirect;
  if (typeof url !== "string") throw new Error(`no redirect (${res.status})`);
  return url;
}

/**
 * 実際の /api/auth/oauth2/authorize からscopeパラメータを省いて認可し、同意まで進める。
 * 同意画面へ渡ったクエリのscopeも返す（署名付きクエリのため、そのまま同意へ送る）。
 */
async function authorizeWithoutScope(
  fetch: Fetch,
  client: OAuthClient,
  cookie: string,
  method: "GET" | "POST" = "GET",
): Promise<{ code: string; verifier: string; requestedScope: string | null }> {
  const verifier = randomString();
  const challenge = await sha256(verifier);
  const q = new URLSearchParams({
    response_type: "code",
    client_id: client.clientId,
    redirect_uri: client.redirectUri,
    state: randomString(),
    code_challenge: challenge,
    code_challenge_method: "S256",
    resource: client.resource,
  });
  let res = await fetch(
    method === "GET"
      ? new Request(`${BASE_URL}/api/auth/oauth2/authorize?${q}`, { headers: { cookie }, redirect: "manual" })
      : new Request(`${BASE_URL}/api/auth/oauth2/authorize`, {
          method: "POST",
          headers: { "content-type": "application/x-www-form-urlencoded", cookie, origin: BASE_URL },
          body: q.toString(),
          redirect: "manual",
        }),
  );
  let location = await locationOf(res);
  let requestedScope: string | null = null;
  if (new URL(location, BASE_URL).pathname === "/consent") {
    const oauthQuery = new URL(location, BASE_URL).search.slice(1);
    requestedScope = new URLSearchParams(oauthQuery).get("scope");
    res = await fetch(
      new Request(`${BASE_URL}/api/auth/oauth2/consent`, {
        method: "POST",
        headers: { "content-type": "application/json", cookie, origin: BASE_URL },
        body: JSON.stringify({ accept: true, oauth_query: oauthQuery }),
      }),
    );
    if (!res.ok) throw new Error(`consent: ${res.status}`);
    const body = (await res.json()) as { url?: string; redirect_uri?: string };
    location = body.url ?? body.redirect_uri ?? "";
  }
  const code = new URL(location).searchParams.get("code");
  if (code === null) throw new Error("no authorization code in redirect");
  return { code, verifier, requestedScope };
}

async function bobWithScopes(h: Harness): Promise<{ admin: string; cookie: string }> {
  const { admin } = await standardSetup(h);
  const bob = await linkedUser(h, admin, "BOB");
  await h.all(
    admin,
    `GRANT ROLE analyst TO USER bob;
     GRANT INSERT ON TABLE sales.raw.orders TO ROLE analyst;
     GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst`,
  );
  const cookie = await signIn(fetchOf(h), bob.email, bob.password);
  return { admin, cookie };
}

describe("OAuth認可のscope省略（2-25 MCPの安全装置）", () => {
  it.each(["GET", "POST"] as const)("%sでscopeを省略した認可はsql:readだけを既定とし、whoamiの能力をreadに限って書込・管理・egressを拒否する", async (method) => {
    const unexpected = async () => { throw new Error("Read-only scope reached write transport"); };
    const h = new Harness({ insert: { insertStep: unexpected, reconcileData: unexpected } });
    const { cookie } = await bobWithScopes(h);
    const fetch = fetchOf(h);
    const client = new OAuthClient(fetch, RESOURCE);
    await client.register();
    const { code, verifier, requestedScope } = await authorizeWithoutScope(fetch, client, cookie, method);
    expect(requestedScope).toBe("sql:read");
    const tokens = await client.token(code, verifier);
    expect(tokens.scope).toBe("sql:read");
    const mcp = await mcpClient(fetch, tokens);
    const me = toolJson(await mcp.callTool({ name: "whoami", arguments: {} }));
    expect(me.isError, JSON.stringify(me.body)).toBe(false);
    expect(me.body).toMatchObject({
      user: "BOB",
      role: "ANALYST",
      scopes: ["sql:read"],
      capabilities: ["read"],
    });

    const run = async (sql: string) => toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql } }));
    expect((await run("USE WAREHOUSE wh")).isError).toBe(false);
    const read = await run("SELECT id FROM sales.raw.orders");
    expect(read.isError, JSON.stringify(read.body)).toBe(false);
    const received = h.engine("WH").received.length;
    for (const sql of [
      "INSERT INTO sales.raw.orders (id) VALUES (1)",
      "CREATE TABLE sales.raw.scope_denied (x INT)",
      "GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
    ]) {
      const denied = await run(sql);
      expect(denied.isError, JSON.stringify(denied.body)).toBe(true);
      expect(denied.body.code, JSON.stringify(denied.body)).toBe("INSUFFICIENT_PRIVILEGES");
    }
    const egress = await run("SELECT AI_SUMMARIZE(region) FROM sales.raw.orders");
    expect(egress.isError, JSON.stringify(egress.body)).toBe(true);
    expect(egress.body.code, JSON.stringify(egress.body)).toBe("INSUFFICIENT_PRIVILEGES");
    expect(h.engine("WH").received).toHaveLength(received);
  });

  it("scopeなしで登録したクライアントでも、明示したwrite・admin・egressを認可して使える", async () => {
    const h = new Harness();
    const { cookie } = await bobWithScopes(h);
    const fetch = fetchOf(h);
    const client = new OAuthClient(fetch, RESOURCE);
    await client.register();
    const tokens = await client.login(cookie, "openid sql:read sql:write sql:admin sql:egress");
    expect(new Set((tokens.scope ?? "").split(" "))).toEqual(
      new Set(["openid", "sql:read", "sql:write", "sql:admin", "sql:egress"]),
    );
    const mcp = await mcpClient(fetch, tokens);
    const me = toolJson(await mcp.callTool({ name: "whoami", arguments: {} }));
    expect(me.isError, JSON.stringify(me.body)).toBe(false);
    expect(me.body.scopes).toEqual(expect.arrayContaining(["sql:read", "sql:write", "sql:admin", "sql:egress"]));
    expect(me.body.capabilities).toEqual(["read", "write", "admin", "egress"]);
    const run = async (sql: string) => toolJson(await mcp.callTool({ name: "run_sql", arguments: { sql } }));
    expect((await run("USE WAREHOUSE wh")).isError).toBe(false);
    const created = await run("CREATE TABLE sales.raw.scope_explicit (x INT)");
    expect(created.isError, JSON.stringify(created.body)).toBe(false);
    const ai = await run("SELECT AI_SUMMARIZE(region) FROM sales.raw.orders");
    expect(ai.isError, JSON.stringify(ai.body)).toBe(true);
    expect(ai.body.code, JSON.stringify(ai.body)).toBe("AI_UNAVAILABLE");
  });
});
