// 計画08【本番】: 本番と同じ設定（開発用の入口なし、最初の管理者はセットアップ用の資格情報）のエッジに、
// 計画08の流れを本物のHTTPで流す。SHIROKUMA_EDGE_PROD=1 のときだけ動く（apps/edge/scripts/verify-auth.sh が流す。
// 手順は docs/ops/production-08-auth.md）。
//
// 環境変数（verify-auth.sh が ~/.config/shirokumalh/edge.env から渡す。値は表示しない）:
//   SHIROKUMA_EDGE_URL           エッジの公開のURL（harness.ts の BASE_URL になる）
//   SHIROKUMA_ACCESS_TOKEN       Cloudflare Access のトークン（`cf-access-token` で送る。Accessの後ろでなければ空）
//   CF_ACCESS_CLIENT_ID・CF_ACCESS_CLIENT_SECRET  Access のサービス用資格情報（上記の代わり）
//   SETUP_TOKEN                  セットアップ用の資格情報（最初の管理者を作るときだけ使う）
//   SHIROKUMA_ADMIN_EMAIL・SHIROKUMA_ADMIN_PASSWORD  最初の管理者にするBetter Authの利用者
//   LIVE_REPEAT                  ログインとトークンの発行を順に繰り返す回数（CPU時間の標本。既定3）
//   LIVE_CONCURRENCY             同時に流すログイン → トークン → whoami の本数（D1の同時実行。既定8、0で省く）
//   LIVE_REPORT                  時間と結果を書くJSONのパス（任意）
//
// 管理者のログインは、登録が開いていれば最初の回に登録する（`deploy-auth.sh` は登録を開けてデプロイする）。
// SQLで外部IDを結び付ける文（`CREATE USER ... EXTERNAL_ID`）はまだないので、結び付いた利用者は最初の管理者だけ。
// もう1人は結び付けずに、登録待ちになることを確かめる。
import { writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { BASE_URL } from "./harness";
import { type Fetch, OAuthClient, dpopKey, mcpClient, signIn, toolJson } from "./oauth";

const env = process.env;
const enabled = env.SHIROKUMA_EDGE_PROD === "1";
const ADMIN = "ADMIN";

/** Cloudflare Access のトークンを付けて送る。 */
const f: Fetch = (r: Request) => {
  const access = env.SHIROKUMA_ACCESS_TOKEN;
  const client = env.CF_ACCESS_CLIENT_ID;
  const secret = env.CF_ACCESS_CLIENT_SECRET;
  if (!access && !client && !secret) return fetch(r);
  if (new URL(r.url).origin !== BASE_URL || !BASE_URL.startsWith("https://")) {
    throw Error("unexpected Access destination");
  }
  const headers = new Headers(r.headers);
  // Access が Cookie を付加する構成でも、同一オリジンの POST として送る。
  if (r.method === "POST" && !headers.has("origin")) headers.set("origin", BASE_URL);
  if (access) headers.set("cf-access-token", access);
  else {
    if (!client || !secret) throw Error("incomplete Access service token");
    headers.set("CF-Access-Client-Id", client);
    headers.set("CF-Access-Client-Secret", secret);
  }
  return fetch(new Request(r, { headers, redirect: "manual" }));
};

async function post(path: string, body: unknown, headers: Record<string, string> = {}) {
  const res = await f(
    new Request(`${BASE_URL}${path}`, {
      method: "POST",
      headers: { "content-type": "application/json", origin: BASE_URL, ...headers },
      body: JSON.stringify(body),
    }),
  );
  return { status: res.status, body: (await res.json().catch(() => ({}))) as Record<string, unknown> };
}

async function timed<T>(samples: number[], run: () => Promise<T>): Promise<T> {
  const t = performance.now();
  const out = await run();
  samples.push(Math.round(performance.now() - t));
  return out;
}

function stats(xs: number[]) {
  const s = [...xs].sort((a, b) => a - b);
  const q = (p: number) => (s.length === 0 ? null : s[Math.min(s.length - 1, Math.floor(p * s.length))]);
  return { n: s.length, p50: q(0.5), p95: q(0.95), max: s.at(-1) ?? null };
}

/** 管理者でログインする。まだいなければ登録してからログインする（登録が開いているときだけできる）。 */
async function adminCookie(): Promise<string> {
  const email = env.SHIROKUMA_ADMIN_EMAIL ?? "";
  const password = env.SHIROKUMA_ADMIN_PASSWORD ?? "";
  expect(email, "SHIROKUMA_ADMIN_EMAIL").not.toBe("");
  try {
    return await signIn(f, email, password);
  } catch {
    const up = await post("/api/auth/sign-up/email", { email, password, name: ADMIN });
    expect(up.status, `sign up the administrator: ${JSON.stringify(up.body)}`).toBe(200);
    return signIn(f, email, password);
  }
}

describe.skipIf(!enabled)("本番の認証とMCP（計画08【本番】）", () => {
  it("最初の管理者・2種類のクライアント・拒否が通り、同時のログインも失敗しない", { timeout: 600_000 }, async () => {
    const report: Record<string, unknown> = { url: BASE_URL, at: new Date().toISOString() };
    const ms = { sign_up: [] as number[], sign_in: [] as number[], token: [] as number[], whoami: [] as number[] };

    // ---- 最初の管理者（仕様書 §4.1） ----
    const admin = await adminCookie();
    let opened = await post("/v1/sessions", {}, { cookie: admin });
    if (opened.status === 403) {
      // 管理者がいない（このAccount DOで最初の回）。間違った資格情報は拒否し、正しい資格情報で管理者になる。
      expect((await post("/v1/setup", { token: "wrong", name: ADMIN }, { cookie: admin })).status).toBe(403);
      const setup = await post("/v1/setup", { token: env.SETUP_TOKEN ?? "", name: ADMIN }, { cookie: admin });
      expect(setup.status, JSON.stringify(setup.body)).toBe(201);
      report.setup = "created";
      opened = await post("/v1/sessions", {}, { cookie: admin });
    } else {
      report.setup = "already done";
    }
    expect(opened.status, JSON.stringify(opened.body)).toBe(201);
    expect(opened.body.session).toMatchObject({ user: ADMIN, role: "ACCOUNTADMIN" });
    // 2回目のセットアップはできない。
    expect((await post("/v1/setup", { token: env.SETUP_TOKEN ?? "", name: "SECOND" }, { cookie: admin })).status).toBeGreaterThanOrEqual(400);
    // 開発用の入口は閉じている。
    expect((await post("/v1/sessions", { user: ADMIN })).status).toBe(401);
    expect((await post("/v1/dev/users", { name: "X" })).status).toBe(403);

    // ---- ログインとトークンの発行（CPU時間の標本） ----
    const repeat = Number(env.LIVE_REPEAT ?? "3");
    let cookie = admin;
    for (let i = 0; i < repeat; i++) {
      cookie = await timed(ms.sign_in, () => signIn(f, env.SHIROKUMA_ADMIN_EMAIL ?? "", env.SHIROKUMA_ADMIN_PASSWORD ?? ""));
      await timed(ms.token, () => new OAuthClient(f, `${BASE_URL}/mcp`).login(cookie, "openid offline_access sql:read"));
    }

    // ---- Bearer＋PKCE ----
    const bearer = new OAuthClient(f, `${BASE_URL}/mcp`);
    const tokens = await timed(ms.token, () => bearer.login(cookie, "openid offline_access sql:read"));
    const m1 = await mcpClient(f, tokens);
    const me = toolJson(await timed(ms.whoami, () => m1.callTool({ name: "whoami", arguments: {} })));
    expect(me.body).toMatchObject({ user: ADMIN, role: "ACCOUNTADMIN" });
    // 読取だけのスコープでは、管理者でもDDLを拒否する（仕様書 §9）。
    const ddl = toolJson(await m1.callTool({ name: "run_sql", arguments: { sql: `CREATE ROLE r_prod_${Date.now()}` } }));
    expect(ddl.body.code).toBe("INSUFFICIENT_PRIVILEGES");
    expect(toolJson(await m1.callTool({ name: "run_sql", arguments: { sql: "SHOW DATABASES" } })).isError).toBe(false);
    // リフレッシュ（1本ずつ）。
    const refreshed = await bearer.refresh(tokens.refresh_token ?? "");
    expect(refreshed.status).toBe(200);

    // ---- DPoP ----
    const key = await dpopKey();
    const dt = await new OAuthClient(f, `${BASE_URL}/mcp`, key).login(cookie, "openid sql:read");
    expect(dt.token_type).toBe("DPoP");
    const m2 = await mcpClient(f, dt, key);
    expect(toolJson(await m2.callTool({ name: "whoami", arguments: {} })).body).toMatchObject({ user: ADMIN });
    const proof = await key.proof("POST", `${BASE_URL}/mcp`, dt.access_token);
    const call = () =>
      f(
        new Request(`${BASE_URL}/mcp`, {
          method: "POST",
          headers: { authorization: `DPoP ${dt.access_token}`, DPoP: proof, "content-type": "application/json", accept: "application/json, text/event-stream" },
          body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: { _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28" } } }),
        }),
      );
    expect((await call()).status).not.toBe(401);
    expect((await call()).status, "DPoP replay").toBe(401);
    // DPoPに結び付いたトークンをBearerとしては使えない。
    const asBearer = await f(new Request(`${BASE_URL}/mcp`, { method: "POST", headers: { authorization: `Bearer ${dt.access_token}`, "content-type": "application/json" }, body: "{}" }));
    expect(asBearer.status).toBe(401);

    // ---- トークンの拒否 ----
    const none = await f(new Request(`${BASE_URL}/mcp`, { method: "POST", headers: { "content-type": "application/json" }, body: "{}" }));
    expect(none.status).toBe(401);
    expect(none.headers.get("www-authenticate") ?? "").toContain("resource_metadata");
    const noSql = await new OAuthClient(f, `${BASE_URL}/mcp`).login(cookie, "openid offline_access");
    const scoped = await f(new Request(`${BASE_URL}/mcp`, { method: "POST", headers: { authorization: `Bearer ${noSql.access_token}`, "content-type": "application/json" }, body: "{}" }));
    expect(scoped.status).toBe(403);
    expect(scoped.headers.get("www-authenticate") ?? "").toContain("insufficient_scope");

    // ---- 結び付いていない人は登録待ち ----
    const guestEmail = `guest-${Date.now()}@shirokumalh.invalid`;
    const guestPassword = crypto.randomUUID();
    const up = await timed(ms.sign_up, () => post("/api/auth/sign-up/email", { email: guestEmail, password: guestPassword, name: "Guest" }));
    expect(up.status, JSON.stringify(up.body)).toBe(200);
    const guest = await signIn(f, guestEmail, guestPassword);
    expect((await post("/v1/sessions", {}, { cookie: guest })).status).toBe(202);
    const gm = await mcpClient(f, await new OAuthClient(f, `${BASE_URL}/mcp`).login(guest, "openid sql:read"));
    expect(toolJson(await gm.callTool({ name: "whoami", arguments: {} })).body.registration).toMatch(/^[0-9a-f]{32}$/);
    expect(toolJson(await gm.callTool({ name: "run_sql", arguments: { sql: "SHOW DATABASES" } })).isError).toBe(true);

    // ---- 同時のログイン → トークン → whoami（D1の同時実行） ----
    const concurrency = Number(env.LIVE_CONCURRENCY ?? "8");
    const failures: string[] = [];
    if (concurrency > 0) {
      const t = performance.now();
      await Promise.all(
        Array.from({ length: concurrency }, async () => {
          try {
            const c = await signIn(f, env.SHIROKUMA_ADMIN_EMAIL ?? "", env.SHIROKUMA_ADMIN_PASSWORD ?? "");
            const m = await mcpClient(f, await new OAuthClient(f, `${BASE_URL}/mcp`).login(c, "openid offline_access sql:read"));
            const w = toolJson(await m.callTool({ name: "whoami", arguments: {} }));
            if (w.body.user !== ADMIN) failures.push(`whoami: ${JSON.stringify(w.body)}`);
          } catch (e) {
            failures.push(String(e).slice(0, 300));
          }
        }),
      );
      report.concurrent = { clients: concurrency, seconds: Math.round(performance.now() - t) / 1000, failures };
    }

    report.client_ms = Object.fromEntries(Object.entries(ms).map(([k, v]) => [k, stats(v)]));
    console.log(JSON.stringify(report, null, 2));
    if (env.LIVE_REPORT) writeFileSync(env.LIVE_REPORT, `${JSON.stringify(report, null, 2)}\n`);
    expect(failures, "concurrent sign-in → token → whoami").toEqual([]);
  });
});
