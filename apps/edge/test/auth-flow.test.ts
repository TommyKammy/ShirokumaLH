// 3A-02。MCPのログインと同意（R3-03）。メールとOIDC専用の両構成で、認可の開始からログイン・同意・拒否・
// キャンセル・再ログインまでをHTTPの境界で通し、要求した範囲と発行されたトークンの範囲、画面の埋め込み制御と
// キャッシュ制御、通常のWebログインの回帰を確かめる。
import { createHash, createSign, generateKeyPairSync, randomBytes } from "node:crypto";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import { authIssuer } from "../src/auth/auth";
import { createNodeEdge } from "../src/node/runtime";
import { BASE_URL, Harness, standardSetup } from "./harness";
import { type Fetch, OAuthClient, mcpClient, toolJson } from "./oauth";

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

function fetchOf(app: { request(request: Request): Response | Promise<Response> }): Fetch {
  return (request) => app.request(request);
}

function mergeCookies(cookie: string, res: Response): string {
  const jar = new Map(cookie.split("; ").filter((c) => c !== "").map((c) => [c.split("=")[0]!, c] as const));
  for (const set of res.headers.getSetCookie()) {
    const pair = set.split(";")[0]!;
    jar.set(pair.split("=")[0]!, pair);
  }
  return [...jar.values()].join("; ");
}

async function locationOf(res: Response): Promise<string> {
  const location = res.headers.get("location");
  if (location !== null) return location;
  const body = (await res.json().catch(() => null)) as { url?: string; redirect?: string } | null;
  const url = body?.url ?? body?.redirect;
  if (typeof url !== "string") throw new Error(`no redirect (${res.status})`);
  return url;
}

function expectProtectedPage(res: Response): void {
  expect(res.headers.get("cache-control")).toContain("no-store");
  expect(res.headers.get("pragma")).toContain("no-cache");
  expect(res.headers.get("x-frame-options")).toBe("DENY");
  expect(res.headers.get("x-content-type-options")).toBe("nosniff");
  const csp = res.headers.get("content-security-policy") ?? "";
  expect(csp).toContain("frame-ancestors 'none'");
  expect(csp).toMatch(/script-src 'nonce-[^']+'/);
}

interface Pkce {
  verifier: string;
  challenge: string;
  state: string;
}

async function pkce(): Promise<Pkce> {
  const verifier = randomString();
  return { verifier, challenge: await sha256(verifier), state: randomString() };
}

function authorizeRequest(client: OAuthClient, scope: string, p: Pkce, cookie = "", prompt?: string): Request {
  const q = new URLSearchParams({
    response_type: "code",
    client_id: client.clientId,
    redirect_uri: client.redirectUri,
    scope,
    state: p.state,
    code_challenge: p.challenge,
    code_challenge_method: "S256",
    resource: client.resource,
    ...(prompt === undefined ? {} : { prompt }),
  });
  return new Request(`${BASE_URL}/api/auth/oauth2/authorize?${q}`, {
    headers: { accept: "text/html", ...(cookie === "" ? {} : { cookie }) },
    redirect: "manual",
  });
}

async function loginEmail(fetch: Fetch, email: string, password: string, oauthQuery: string, cookie = ""): Promise<{ res: Response; location: string; cookie: string }> {
  const res = await fetch(new Request(`${BASE_URL}/api/auth/sign-in/email`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      accept: "application/json",
      origin: BASE_URL,
      ...(cookie === "" ? {} : { cookie }),
    },
    body: JSON.stringify({ email, password, oauth_query: oauthQuery }),
  }));
  return { res, location: await locationOf(res), cookie: mergeCookies(cookie, res) };
}

async function approveOrDeny(
  fetch: Fetch,
  consentQuery: string,
  cookie: string,
  accept: boolean,
  scope?: string,
): Promise<{ res: Response; location: string }> {
  const body: { accept: boolean; oauth_query: string; scope?: string } = { accept, oauth_query: consentQuery };
  if (accept && scope !== undefined) body.scope = scope;
  const res = await fetch(new Request(`${BASE_URL}/api/auth/oauth2/consent`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: BASE_URL, cookie },
    body: JSON.stringify(body),
  }));
  return { res, location: await locationOf(res) };
}

async function exchangeCode(fetch: Fetch, client: OAuthClient, code: string, verifier: string): Promise<{ scope?: string; access_token: string; token_type: string }> {
  const res = await fetch(new Request(`${BASE_URL}/api/auth/oauth2/token`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      client_id: client.clientId,
      grant_type: "authorization_code",
      code,
      redirect_uri: client.redirectUri,
      code_verifier: verifier,
      resource: client.resource,
    }),
  }));
  expect(res.status).toBe(200);
  return (await res.json()) as { scope?: string; access_token: string; token_type: string };
}

function signedQueryFrom(url: URL): string {
  return url.search.slice(1);
}

/** 画面のスクリプトと同じ規則で、署名の対象のパラメータだけを取り出す。 */
function signedQueryFromLocation(search: string): string {
  const raw = search.startsWith("?") ? search.slice(1) : search;
  const params = new URLSearchParams(raw);
  if (!params.has("sig")) return raw;
  const names = new Set(params.getAll("ba_param"));
  if (names.size === 0) return raw;
  const signed = new URLSearchParams();
  for (const [key, value] of params) {
    if (key === "sig" || key === "ba_param" || names.has(key)) signed.append(key, value);
  }
  return signed.toString();
}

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

function scopesOf(scope: string | undefined): string[] {
  return (scope ?? "").split(" ").filter((s) => s !== "").sort();
}

describe("メールの構成のログインと同意", () => {
  it("ログイン画面と同意画面を保護し、同意・拒否・キャンセル・再ログインとWebログインを通す", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const bob = await linkedUser(h, admin, "BOB");
    await h.all(admin, "GRANT ROLE analyst TO USER bob");
    const fetch = fetchOf(h.app);

    // 画面のヘッダー（埋め込み禁止とキャッシュ禁止）と、メール構成のログイン画面。
    const loginPage = await fetch(new Request(`${BASE_URL}/login`, { headers: { accept: "text/html" } }));
    expect(loginPage.status).toBe(200);
    expectProtectedPage(loginPage);
    const loginHtml = await loginPage.text();
    expect(loginHtml).toContain('type="email"');
    expect(loginHtml).toContain('type="password"');
    expect(loginHtml).not.toContain('id="oidc"');
    const nonce = loginPage.headers.get("content-security-policy")?.match(/nonce-([^']+)/)?.[1];
    expect(nonce).toBeTruthy();
    expect(loginHtml).toContain(`nonce="${nonce}"`);

    const consentPage = await fetch(new Request(`${BASE_URL}/consent`, { headers: { accept: "text/html" } }));
    expect(consentPage.status).toBe(200);
    expectProtectedPage(consentPage);

    // 認可の開始 → ログイン画面 → メールでログイン → 同意画面 → 許可 → トークン。
    const client = new OAuthClient(fetch, RESOURCE);
    const appName = "分析ボード MCP クライアント";
    await client.register(appName);
    const requested = "openid sql:read";
    const p = await pkce();
    const start = await fetch(authorizeRequest(client, requested, p));
    expect(start.status).toBe(302);
    const loginUrl = new URL(await locationOf(start), BASE_URL);
    expect(loginUrl.pathname).toBe("/login");
    const loginQuery = loginUrl.search.slice(1);
    expect(loginQuery).toContain("sig=");
    const pageWithQuery = await fetch(new Request(loginUrl.toString(), { headers: { accept: "text/html" } }));
    expectProtectedPage(pageWithQuery);
    expect(await pageWithQuery.text()).toContain('id="cancel"');

    const signIn = await loginEmail(fetch, bob.email, bob.password, loginQuery);
    expect(signIn.res.status).toBe(200);
    expect(signIn.cookie).toContain("better-auth.session_token=");
    const consentUrl = new URL(signIn.location, BASE_URL);
    expect(consentUrl.pathname).toBe("/consent");
    const consentQuery = signedQueryFrom(consentUrl);

    const renderedConsent = await fetch(new Request(consentUrl.toString(), { headers: { accept: "text/html", cookie: signIn.cookie } }));
    expect(renderedConsent.status).toBe(200);
    expectProtectedPage(renderedConsent);
    const consentHtml = await renderedConsent.text();
    expect(consentHtml).toContain(`<strong>${appName}</strong>`);
    expect(consentHtml).toContain(RESOURCE);
    expect(consentHtml).toContain(client.clientId);
    expect(consentHtml).toContain("認証（メール）");
    expect(consentHtml).toContain(bob.email);
    expect(consentHtml).toContain('<span class="mono">openid</span>');
    expect(consentHtml).toContain('<span class="mono">sql:read</span>');
    expect(consentHtml).not.toContain("sql:admin");
    expect(consentHtml).toContain('id="allow"');
    expect(consentHtml).toContain('id="deny"');
    expect(consentHtml).toContain('id="cancel"');
    expect(consentHtml).toContain("/login/cancel?");
    expect(consentHtml).not.toContain("#consent");
    expect(consentHtml).toContain("自己登録名");
    expect(consentHtml).toContain("公式な認定ではありません");

    // 偽装の追加パラメータは署名対象外として捨て、登録と要求の値だけを出す。
    const spoofed = new URL(consentUrl.toString());
    spoofed.searchParams.set("client_name", "偽装アプリ");
    spoofed.searchParams.set("app_name", "偽装アプリ");
    spoofed.searchParams.set("auth_method", "oidc");
    const spoofedPage = await fetch(new Request(spoofed.toString(), { headers: { accept: "text/html", cookie: signIn.cookie } }));
    expect(spoofedPage.status).toBe(200);
    const spoofedHtml = await spoofedPage.text();
    expect(spoofedHtml).toContain(`<strong>${appName}</strong>`);
    expect(spoofedHtml).not.toContain("偽装アプリ");
    expect(spoofedHtml).toContain("認証（メール）");
    expect(spoofedHtml).not.toContain("認証（OIDC）");

    // 署名対象の値を書き換えた要求は表示しない。
    const tampered = new URL(consentUrl.toString());
    tampered.searchParams.set("scope", "openid sql:admin");
    const tamperedPage = await fetch(new Request(tampered.toString(), { headers: { accept: "text/html", cookie: signIn.cookie } }));
    expect(tamperedPage.status).toBe(400);
    expectProtectedPage(tamperedPage);
    const tamperedHtml = await tamperedPage.text();
    expect(tamperedHtml).not.toContain(appName);
    expect(tamperedHtml).not.toContain(client.clientId);
    expect(tamperedHtml).not.toContain("sql:admin");

    // ログインしていない要求には登録内容を見せず、ログインへ戻す。
    const unauthenticated = await fetch(new Request(consentUrl.toString(), { headers: { accept: "text/html" }, redirect: "manual" }));
    expect(unauthenticated.status).toBe(302);
    expect(unauthenticated.headers.get("location")).toMatch(/^\/login\?/);
    expectProtectedPage(unauthenticated);
    expect(await unauthenticated.text()).not.toContain(appName);

    const approved = await approveOrDeny(fetch, consentQuery, signIn.cookie, true, requested);
    expect(approved.res.status).toBe(200);
    const callback = new URL(approved.location);
    expect(callback.origin + callback.pathname).toBe(client.redirectUri);
    expect(callback.searchParams.get("state")).toBe(p.state);
    const code = callback.searchParams.get("code");
    expect(code).toBeTruthy();
    const tokens = await exchangeCode(fetch, client, code!, p.verifier);
    expect(scopesOf(tokens.scope)).toEqual(["openid", "sql:read"]);
    const stored = h.db.prepare("SELECT scopes FROM oauthConsent WHERE clientId = ?").get(client.clientId) as { scopes: string } | undefined;
    expect(stored).toBeDefined();
    expect(JSON.parse(stored!.scopes).sort()).toEqual(["openid", "sql:read"]);

    // 拒否: 新しいクライアントで同意を拒否すると access_denied が転送先に返り、同意は保存されない。
    const denyClient = new OAuthClient(fetch, RESOURCE);
    await denyClient.register();
    const dp = await pkce();
    const denyStart = await fetch(authorizeRequest(denyClient, requested, dp, signIn.cookie));
    expect(denyStart.status).toBe(302);
    const denyConsentUrl = new URL(await locationOf(denyStart), BASE_URL);
    expect(denyConsentUrl.pathname).toBe("/consent");
    const denied = await approveOrDeny(fetch, signedQueryFrom(denyConsentUrl), signIn.cookie, false);
    const deniedCallback = new URL(denied.location);
    expect(deniedCallback.origin + deniedCallback.pathname).toBe(denyClient.redirectUri);
    expect(deniedCallback.searchParams.get("error")).toBe("access_denied");
    expect(deniedCallback.searchParams.get("error_description")).toBe("User denied access");
    expect(deniedCallback.searchParams.get("state")).toBe(dp.state);
    expect(deniedCallback.searchParams.get("code")).toBeNull();
    const denyCount = h.db.prepare("SELECT COUNT(*) AS n FROM oauthConsent WHERE clientId = ?").get(denyClient.clientId) as { n: number };
    expect(Number(denyCount.n)).toBe(0);

    // ログイン画面からのキャンセル: 署名を確かめたうえで転送先へ access_denied を返す。
    const cancelClient = new OAuthClient(fetch, RESOURCE);
    await cancelClient.register();
    const cp = await pkce();
    const cancelStart = await fetch(authorizeRequest(cancelClient, requested, cp));
    const cancelLoginUrl = new URL(await locationOf(cancelStart), BASE_URL);
    expect(cancelLoginUrl.pathname).toBe("/login");
    const cancelled = await fetch(new Request(`${BASE_URL}/login/cancel?${cancelLoginUrl.search.slice(1)}`, {
      headers: { accept: "text/html" },
      redirect: "manual",
    }));
    expect(cancelled.status).toBe(302);
    const cancelledUrl = new URL(cancelled.headers.get("location")!);
    expect(cancelledUrl.origin + cancelledUrl.pathname).toBe(cancelClient.redirectUri);
    expect(cancelledUrl.searchParams.get("error")).toBe("access_denied");
    expect(cancelledUrl.searchParams.get("state")).toBe(cp.state);
    expect(cancelledUrl.searchParams.get("iss")).toBe(authIssuer(BASE_URL));
    expect(cancelledUrl.searchParams.get("code")).toBeNull();

    // キャンセルの後に再ログインして同意まで完了できる。
    const reloginStart = await fetch(authorizeRequest(cancelClient, requested, cp));
    expect(new URL(await locationOf(reloginStart), BASE_URL).pathname).toBe("/login");
    const relogin = await loginEmail(fetch, bob.email, bob.password, cancelLoginUrl.search.slice(1));
    const reloginConsent = new URL(relogin.location, BASE_URL);
    expect(reloginConsent.pathname).toBe("/consent");
    const approvedAgain = await approveOrDeny(fetch, signedQueryFrom(reloginConsent), relogin.cookie, true, requested);
    const codeAgain = new URL(approvedAgain.location).searchParams.get("code");
    expect(codeAgain).toBeTruthy();
    expect(scopesOf((await exchangeCode(fetch, cancelClient, codeAgain!, cp.verifier)).scope)).toEqual(["openid", "sql:read"]);

    // 同意画面からのキャンセル（拒否とは別の /login/cancel 経路）は access_denied を返し、同意を保存しない。
    const consentCancelClient = new OAuthClient(fetch, RESOURCE);
    await consentCancelClient.register("中止テスト");
    const ccp = await pkce();
    const consentCancelStart = await fetch(authorizeRequest(consentCancelClient, requested, ccp, signIn.cookie));
    const consentCancelUrl = new URL(await locationOf(consentCancelStart), BASE_URL);
    expect(consentCancelUrl.pathname).toBe("/consent");
    const consentCancelled = await fetch(new Request(`${BASE_URL}/login/cancel?${signedQueryFrom(consentCancelUrl)}`, {
      headers: { accept: "text/html" },
      redirect: "manual",
    }));
    expect(consentCancelled.status).toBe(302);
    const consentCancelledUrl = new URL(consentCancelled.headers.get("location")!);
    expect(consentCancelledUrl.searchParams.get("error")).toBe("access_denied");
    expect(consentCancelledUrl.searchParams.get("error_description")).toBe("User cancelled access");
    expect(consentCancelledUrl.searchParams.get("state")).toBe(ccp.state);
    expect(consentCancelledUrl.searchParams.get("code")).toBeNull();
    const consentCancelCount = h.db.prepare("SELECT COUNT(*) AS n FROM oauthConsent WHERE clientId = ?").get(consentCancelClient.clientId) as { n: number };
    expect(Number(consentCancelCount.n)).toBe(0);
    const retryStart = await fetch(authorizeRequest(consentCancelClient, requested, ccp, signIn.cookie));
    expect(new URL(await locationOf(retryStart), BASE_URL).pathname).toBe("/consent");

    // 登録が無効になったクライアントの要求は同意画面に表示しない。
    const disabledClient = new OAuthClient(fetch, RESOURCE);
    await disabledClient.register("無効クライアント");
    const dp2 = await pkce();
    const disabledStart = await fetch(authorizeRequest(disabledClient, requested, dp2, signIn.cookie));
    const disabledUrl = new URL(await locationOf(disabledStart), BASE_URL);
    expect(disabledUrl.pathname).toBe("/consent");
    h.db.prepare("UPDATE oauthClient SET disabled = 1 WHERE clientId = ?").run(disabledClient.clientId);
    const disabledPage = await fetch(new Request(disabledUrl.toString(), { headers: { accept: "text/html", cookie: signIn.cookie } }));
    expect(disabledPage.status).toBe(400);
    const disabledHtml = await disabledPage.text();
    expect(disabledHtml).not.toContain("無効クライアント");
    expect(disabledHtml).not.toContain(disabledClient.clientId);

    // prompt=login: ログイン済みでも再ログインし、同じクライアントでトークンを得る。
    const reauthPkce = await pkce();
    const reauthStart = await fetch(authorizeRequest(client, requested, reauthPkce, signIn.cookie, "login"));
    expect(reauthStart.status).toBe(302);
    const reauthLoginUrl = new URL(await locationOf(reauthStart), BASE_URL);
    expect(reauthLoginUrl.pathname).toBe("/login");
    const reauthSignIn = await loginEmail(fetch, bob.email, bob.password, reauthLoginUrl.search.slice(1), signIn.cookie);
    let reauthLocation = new URL(reauthSignIn.location, BASE_URL);
    if (reauthLocation.pathname === "/consent") {
      const reauthApproved = await approveOrDeny(fetch, signedQueryFrom(reauthLocation), reauthSignIn.cookie, true, requested);
      reauthLocation = new URL(reauthApproved.location);
    }
    expect(reauthLocation.searchParams.get("state")).toBe(reauthPkce.state);
    const reauthCode = reauthLocation.searchParams.get("code");
    expect(reauthCode).toBeTruthy();
    expect(scopesOf((await exchangeCode(fetch, client, reauthCode!, reauthPkce.verifier)).scope)).toEqual(["openid", "sql:read"]);

    // 通常のWebログイン（oauth_queryなし）も回帰確認する。
    const web = await fetch(new Request(`${BASE_URL}/api/auth/sign-in/email`, {
      method: "POST",
      headers: { "content-type": "application/json", origin: BASE_URL },
      body: JSON.stringify({ email: bob.email, password: bob.password }),
    }));
    expect(web.status).toBe(200);
    const webCookie = mergeCookies("", web);
    expect(webCookie).toContain("better-auth.session_token=");
    const session = await fetch(new Request(`${BASE_URL}/v1/sessions`, { method: "POST", headers: { cookie: webCookie } }));
    expect(session.status).toBe(201);
    expect(((await session.json()) as { session: { user: string } }).session.user).toBe("BOB");
  });
});

describe("MCP同意のresource省略と登録名なし", () => {
  it("resource省略時は未指定・既定audience・登録済み候補を区別し、発行トークンのaudと表示を照合する", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const bob = await linkedUser(h, admin, "BOB");
    const fetch = fetchOf(h.app);
    const client = new OAuthClient(fetch, RESOURCE);
    await client.register("resource省略クライアント");

    // 既定の保護リソースに加えて、登録済み候補をもう1件用意する。
    const extra = `${BASE_URL}/mcp-extra`;
    h.db.prepare("INSERT INTO oauthResource(id, identifier, name) VALUES (?, ?, ?)")
      .run(crypto.randomUUID(), extra, "extra");
    h.db.prepare("INSERT INTO oauthClientResource(id, clientId, resourceId) VALUES (?, ?, ?)")
      .run(crypto.randomUUID(), client.clientId, extra);

    const p = await pkce();
    const q = new URLSearchParams({
      response_type: "code",
      client_id: client.clientId,
      redirect_uri: client.redirectUri,
      scope: "openid sql:read",
      state: p.state,
      code_challenge: p.challenge,
      code_challenge_method: "S256",
    });
    const start = await fetch(new Request(`${BASE_URL}/api/auth/oauth2/authorize?${q}`, {
      headers: { accept: "text/html" },
      redirect: "manual",
    }));
    expect(start.status).toBe(302);
    const loginUrl = new URL(await locationOf(start), BASE_URL);
    expect(loginUrl.pathname).toBe("/login");
    const signIn = await loginEmail(fetch, bob.email, bob.password, loginUrl.search.slice(1));
    const consentUrl = new URL(signIn.location, BASE_URL);
    expect(consentUrl.pathname).toBe("/consent");
    expect(new URLSearchParams(signedQueryFrom(consentUrl)).getAll("resource")).toEqual([]);

    const page = await fetch(new Request(consentUrl.toString(), {
      headers: { accept: "text/html", cookie: signIn.cookie },
    }));
    expect(page.status).toBe(200);
    expectProtectedPage(page);
    const html = await page.text();
    expect(html).toContain("<strong>未指定</strong>");
    expect(html).toContain("既定のaudience");
    expect(html).toContain("登録済み候補");
    expect(html).toContain(extra);
    expect(html).toContain("（未要求）");
    expect(html).not.toContain("#consent");
    const connection = html.match(/<dt>接続先<\/dt><dd>(.*?)<\/dd>/s)?.[1] ?? "";
    expect(connection).toContain("未指定");
    expect(connection).not.toContain(RESOURCE);
    expect(connection).not.toContain(extra);
    const defaultAudience = html.match(/<dt>既定のaudience<\/dt><dd class="mono">(.*?)<\/dd>/s)?.[1] ?? "";
    expect(defaultAudience).toContain(RESOURCE);
    expect(defaultAudience).not.toContain(extra);

    const approved = await approveOrDeny(fetch, signedQueryFrom(consentUrl), signIn.cookie, true, "openid sql:read");
    const code = new URL(approved.location).searchParams.get("code");
    expect(code).toBeTruthy();
    const tokens = await exchangeCode(fetch, client, code!, p.verifier);
    const payload = JSON.parse(Buffer.from(tokens.access_token.split(".")[1]!, "base64url").toString("utf8")) as { aud?: unknown };
    const audiences = Array.isArray(payload.aud) ? payload.aud : [payload.aud];
    expect(audiences).toContain(RESOURCE);
    expect(audiences).not.toContain(extra);
  });

  it("登録名がなければクライアントIDをアプリ名として登録と一致にせず、自己登録名の注記を出す", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const bob = await linkedUser(h, admin, "BOB");
    const fetch = fetchOf(h.app);
    const client = new OAuthClient(fetch, RESOURCE);
    const registered = await fetch(new Request(`${BASE_URL}/api/auth/oauth2/register`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        redirect_uris: [client.redirectUri],
        token_endpoint_auth_method: "none",
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
      }),
    }));
    expect(registered.ok).toBe(true);
    client.clientId = ((await registered.json()) as { client_id: string }).client_id;

    const p = await pkce();
    const start = await fetch(authorizeRequest(client, "openid sql:read", p));
    const loginUrl = new URL(await locationOf(start), BASE_URL);
    const signIn = await loginEmail(fetch, bob.email, bob.password, loginUrl.search.slice(1));
    const consentUrl = new URL(signIn.location, BASE_URL);
    const page = await fetch(new Request(`${BASE_URL}/consent?${signedQueryFrom(consentUrl)}`, {
      headers: { accept: "text/html", cookie: signIn.cookie },
    }));
    expect(page.status).toBe(200);
    const html = await page.text();
    const appRow = html.match(/<dt>アプリ名<\/dt><dd>(.*?)<\/dd>/s)?.[1] ?? "";
    expect(appRow).toContain("登録名なし");
    expect(appRow).not.toContain(client.clientId);
    expect(appRow).not.toContain("登録と一致");
    expect(html).toContain(client.clientId);
    expect(html).toContain("自己登録名");
    expect(html).toContain("公式な認定ではありません");
    expect(html).not.toContain("#consent");
  });
});

class TestOidcIssuer {
  private readonly keys = generateKeyPairSync("rsa", { modulusLength: 2048 });
  private readonly kid = randomBytes(8).toString("hex");
  private readonly codes = new Map<string, {
    subject: string;
    nonce: string | null;
    redirect: string;
    challenge: string;
    scope: string;
    expires: number;
  }>();
  private server: Server | undefined;
  issuer = "";
  cancelNext = false;
  readonly subject = "oidc-alice";
  readonly clientId = "edge-oidc-client";
  readonly clientSecret = "oidc-test-secret";

  async start(): Promise<void> {
    this.server = createServer((req, res) => {
      void this.handle(req, res).catch((error: unknown) => {
        this.json(res, 500, { error: "server_error", error_description: String(error) });
      });
    });
    await new Promise<void>((resolve) => this.server!.listen(0, "127.0.0.1", resolve));
    const port = (this.server.address() as AddressInfo).port;
    this.issuer = `http://127.0.0.1:${port}`;
  }

  async close(): Promise<void> {
    if (this.server === undefined) return;
    this.server.closeAllConnections();
    await new Promise<void>((resolve) => this.server!.close(() => resolve()));
  }

  reset(): void {
    this.cancelNext = false;
  }

  private json(res: ServerResponse, status: number, value: unknown): void {
    res.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" });
    res.end(JSON.stringify(value));
  }

  private signJwt(claims: Record<string, unknown>): string {
    const header = b64url(Buffer.from(JSON.stringify({ alg: "RS256", typ: "JWT", kid: this.kid })));
    const body = b64url(Buffer.from(JSON.stringify(claims)));
    const signer = createSign("RSA-SHA256");
    signer.update(`${header}.${body}`);
    return `${header}.${body}.${b64url(signer.sign(this.keys.privateKey))}`;
  }

  private clientOf(req: IncomingMessage, params: URLSearchParams): { id: string; secret: string } {
    const auth = req.headers.authorization ?? "";
    if (auth.startsWith("Basic ")) {
      const [id, secret] = Buffer.from(auth.slice(6), "base64").toString().split(":").map(decodeURIComponent);
      return { id: id ?? "", secret: secret ?? "" };
    }
    return { id: params.get("client_id") ?? "", secret: params.get("client_secret") ?? "" };
  }

  private async body(req: IncomingMessage): Promise<string> {
    let raw = "";
    for await (const chunk of req) raw += String(chunk);
    return raw;
  }

  private async handle(req: IncomingMessage, res: ServerResponse): Promise<void> {
    const url = new URL(req.url ?? "/", this.issuer);
    if (req.method === "GET" && url.pathname === "/.well-known/openid-configuration") {
      return this.json(res, 200, {
        issuer: this.issuer,
        authorization_endpoint: `${this.issuer}/authorize`,
        token_endpoint: `${this.issuer}/token`,
        userinfo_endpoint: `${this.issuer}/userinfo`,
        jwks_uri: `${this.issuer}/jwks`,
        response_types_supported: ["code"],
        subject_types_supported: ["public"],
        id_token_signing_alg_values_supported: ["RS256"],
        code_challenge_methods_supported: ["S256"],
        scopes_supported: ["openid", "profile", "email"],
        token_endpoint_auth_methods_supported: ["client_secret_basic", "client_secret_post"],
      });
    }
    if (req.method === "GET" && url.pathname === "/jwks") {
      const jwk = { ...this.keys.publicKey.export({ format: "jwk" }), kid: this.kid, alg: "RS256", use: "sig" };
      return this.json(res, 200, { keys: [jwk] });
    }
    if (req.method === "GET" && url.pathname === "/authorize") {
      const q = url.searchParams;
      const redirect = q.get("redirect_uri") ?? "";
      if (q.get("client_id") !== this.clientId) return this.json(res, 400, { error: "unauthorized_client" });
      if (q.get("response_type") !== "code") return this.json(res, 400, { error: "unsupported_response_type" });
      if (q.get("code_challenge_method") !== "S256" || !q.get("code_challenge")) {
        return this.json(res, 400, { error: "invalid_request", error_description: "PKCE (S256) is required" });
      }
      const state = q.get("state");
      if (this.cancelNext) {
        this.cancelNext = false;
        const to = new URL(redirect);
        to.searchParams.set("error", "access_denied");
        to.searchParams.set("error_description", "User cancelled at IdP");
        if (state !== null) to.searchParams.set("state", state);
        to.searchParams.set("iss", this.issuer);
        res.writeHead(302, { location: to.toString() });
        return void res.end();
      }
      const code = randomBytes(24).toString("base64url");
      this.codes.set(code, {
        subject: this.subject,
        nonce: q.get("nonce"),
        redirect,
        challenge: q.get("code_challenge") ?? "",
        scope: q.get("scope") ?? "openid",
        expires: Date.now() + 60_000,
      });
      const to = new URL(redirect);
      to.searchParams.set("code", code);
      if (state !== null) to.searchParams.set("state", state);
      to.searchParams.set("iss", this.issuer);
      res.writeHead(302, { location: to.toString() });
      return void res.end();
    }
    if (req.method === "POST" && url.pathname === "/token") {
      const params = new URLSearchParams(await this.body(req));
      const client = this.clientOf(req, params);
      if (client.id !== this.clientId || client.secret !== this.clientSecret) return this.json(res, 401, { error: "invalid_client" });
      if (params.get("grant_type") !== "authorization_code") return this.json(res, 400, { error: "unsupported_grant_type" });
      const code = params.get("code") ?? "";
      const grant = this.codes.get(code);
      this.codes.delete(code);
      if (grant === undefined || grant.expires < Date.now()) return this.json(res, 400, { error: "invalid_grant" });
      if (params.get("redirect_uri") !== grant.redirect) return this.json(res, 400, { error: "invalid_grant" });
      const verifier = params.get("code_verifier") ?? "";
      if (createHash("sha256").update(verifier).digest("base64url") !== grant.challenge) {
        return this.json(res, 400, { error: "invalid_grant", error_description: "PKCE verification failed" });
      }
      const now = Math.floor(Date.now() / 1000);
      const idToken = this.signJwt({
        iss: this.issuer,
        sub: grant.subject,
        aud: this.clientId,
        iat: now,
        exp: now + 300,
        name: "OIDC Alice",
        email: "alice@oidc.example",
        email_verified: true,
        ...(grant.nonce === null ? {} : { nonce: grant.nonce }),
      });
      return this.json(res, 200, {
        access_token: randomBytes(24).toString("base64url"),
        token_type: "Bearer",
        expires_in: 300,
        scope: grant.scope,
        id_token: idToken,
      });
    }
    this.json(res, 404, { error: "not_found" });
  }
}

const idp = new TestOidcIssuer();

beforeAll(async () => {
  await idp.start();
});

afterAll(async () => {
  await idp.close();
});

beforeEach(() => {
  idp.reset();
});

function oidcEdge() {
  return createNodeEdge({
    dataDir: ":memory:",
    coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
    authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
    engineUrl: "http://127.0.0.1:9",
    publicUrl: BASE_URL,
    secret: "oidc-flow-test-secret-oidc-flow-012345",
    allowSignUp: false,
    oidc: { issuer: idp.issuer, clientId: idp.clientId, clientSecret: idp.clientSecret },
    allowDevSessions: false,
    firstAdmin: { issuer: idp.issuer, subject: idp.subject },
    accountName: "ACME",
    adminUser: "ADMIN",
  });
}

async function oidcLogin(
  fetch: Fetch,
  loginQuery: string,
  errorCallbackURL: string,
): Promise<{ res: Response; cookie: string; location: string }> {
  const start = await fetch(new Request(`${BASE_URL}/api/auth/sign-in/social`, {
    method: "POST",
    headers: { "content-type": "application/json", accept: "application/json", origin: BASE_URL },
    body: JSON.stringify({
      provider: "oidc",
      callbackURL: "/",
      errorCallbackURL,
      oauth_query: loginQuery,
    }),
  }));
  expect(start.status).toBe(200);
  const url = await locationOf(start);
  expect(url.startsWith(`${idp.issuer}/authorize?`)).toBe(true);
  let cookie = mergeCookies("", start);
  const authorize = await globalThis.fetch(new Request(url, { redirect: "manual" }));
  expect(authorize.status).toBe(302);
  const callback = authorize.headers.get("location") ?? "";
  expect(callback.startsWith(`${BASE_URL}/api/auth/callback/oidc?`)).toBe(true);
  const done = await fetch(new Request(callback, {
    headers: { accept: "text/html", "sec-fetch-mode": "navigate", ...(cookie === "" ? {} : { cookie }) },
    redirect: "manual",
  }));
  cookie = mergeCookies(cookie, done);
  return { res: done, cookie, location: await locationOf(done) };
}

describe("OIDC専用の構成のログインと同意", () => {
  it("OIDC画面を出し、同意・拒否・IdPでのキャンセル・再ログイン・Webログインを通す", async () => {
    const edge = oidcEdge();
    try {
      const fetch = fetchOf(edge.app);

      const loginPage = await fetch(new Request(`${BASE_URL}/login`, { headers: { accept: "text/html" } }));
      expect(loginPage.status).toBe(200);
      expectProtectedPage(loginPage);
      const loginHtml = await loginPage.text();
      expect(loginHtml).toContain('id="oidc"');
      expect(loginHtml).toContain("IDプロバイダでログイン");
      expect(loginHtml).not.toContain('type="password"');
      expect(loginHtml).not.toContain('type="email"');
      expect(loginHtml).toContain('id="cancel"');

      const consentPage = await fetch(new Request(`${BASE_URL}/consent`, { headers: { accept: "text/html" } }));
      expect(consentPage.status).toBe(200);
      expectProtectedPage(consentPage);

      const appName = "OIDC 分析ボード MCP";
      const client = new OAuthClient(fetch, RESOURCE);
      await client.register(appName);
      const requested = "openid sql:read";
      const p = await pkce();
      const authorizeResponse = await fetch(authorizeRequest(client, requested, p));
      expect(authorizeResponse.status).toBe(302);
      const loginUrl = new URL(await locationOf(authorizeResponse), BASE_URL);
      expect(loginUrl.pathname).toBe("/login");
      const loginQuery = loginUrl.search.slice(1);

      const pageWithQuery = await fetch(new Request(loginUrl.toString(), { headers: { accept: "text/html" } }));
      expectProtectedPage(pageWithQuery);
      expect(await pageWithQuery.text()).toContain('id="oidc"');

      const signedIn = await oidcLogin(fetch, loginQuery, `/login?${loginQuery}`);
      expect(signedIn.res.status).toBe(302);
      const consentUrl = new URL(signedIn.location, BASE_URL);
      expect(consentUrl.pathname).toBe("/consent");
      const consentQuery = signedQueryFrom(consentUrl);

      const renderedConsent = await fetch(new Request(consentUrl.toString(), {
        headers: { accept: "text/html", cookie: signedIn.cookie },
      }));
      expectProtectedPage(renderedConsent);
      const consentHtml = await renderedConsent.text();
      expect(consentHtml).toContain(`<strong>${appName}</strong>`);
      expect(consentHtml).toContain(RESOURCE);
      expect(consentHtml).toContain(client.clientId);
      expect(consentHtml).toContain("認証（OIDC）");
      expect(consentHtml).toContain(`issuer: ${idp.issuer}`);
      expect(consentHtml).toContain(`subject: ${idp.subject}`);
      expect(consentHtml).not.toContain("認証（メール）");
      expect(consentHtml).toContain('<span class="mono">openid</span>');
      expect(consentHtml).toContain('<span class="mono">sql:read</span>');
      expect(consentHtml).not.toContain("sql:admin");
      expect(consentHtml).not.toContain("#consent");
      expect(consentHtml).toContain("自己登録名");
      expect(consentHtml).toContain('id="allow"');
      expect(consentHtml).toContain('id="deny"');
      expect(consentHtml).toContain('id="cancel"');

      // 偽装の追加パラメータは表示に使わない。
      const spoofed = new URL(consentUrl.toString());
      spoofed.searchParams.set("client_name", "偽装 OIDC アプリ");
      spoofed.searchParams.set("issuer", "https://evil.example");
      const spoofedPage = await fetch(new Request(spoofed.toString(), {
        headers: { accept: "text/html", cookie: signedIn.cookie },
      }));
      expect(spoofedPage.status).toBe(200);
      const spoofedHtml = await spoofedPage.text();
      expect(spoofedHtml).toContain(`<strong>${appName}</strong>`);
      expect(spoofedHtml).not.toContain("偽装 OIDC アプリ");
      expect(spoofedHtml).not.toContain("https://evil.example");
      expect(spoofedHtml).toContain("認証（OIDC）");

      const approved = await approveOrDeny(fetch, consentQuery, signedIn.cookie, true, requested);
      const callback = new URL(approved.location);
      expect(callback.origin + callback.pathname).toBe(client.redirectUri);
      expect(callback.searchParams.get("state")).toBe(p.state);
      const code = callback.searchParams.get("code");
      expect(code).toBeTruthy();
      const tokens = await exchangeCode(fetch, client, code!, p.verifier);
      expect(scopesOf(tokens.scope)).toEqual(["openid", "sql:read"]);

      // 発行したトークンでMCPの本人確認まで進める（OIDCのIDが最初の管理者に一致する）。
      const mcp = await mcpClient(fetch, tokens);
      const me = toolJson(await mcp.callTool({ name: "whoami", arguments: {} }));
      expect(me.isError, JSON.stringify(me.body)).toBe(false);
      expect(me.body).toMatchObject({ user: "ADMIN", capabilities: ["read"] });
      expect((me.body.scopes as string[]).slice().sort()).toEqual(["openid", "sql:read"]);

      // 拒否: OIDCのセッションでも、同意を拒否すると access_denied を返し、同意は保存されない。
      const denyClient = new OAuthClient(fetch, RESOURCE);
      await denyClient.register();
      const dp = await pkce();
      const denyStart = await fetch(authorizeRequest(denyClient, requested, dp, signedIn.cookie));
      const denyConsentUrl = new URL(await locationOf(denyStart), BASE_URL);
      expect(denyConsentUrl.pathname).toBe("/consent");
      const denied = await approveOrDeny(fetch, signedQueryFrom(denyConsentUrl), signedIn.cookie, false);
      const deniedCallback = new URL(denied.location);
      expect(deniedCallback.searchParams.get("error")).toBe("access_denied");
      expect(deniedCallback.searchParams.get("error_description")).toBe("User denied access");
      expect(deniedCallback.searchParams.get("state")).toBe(dp.state);
      expect(deniedCallback.searchParams.get("code")).toBeNull();
      const retryDeny = await fetch(authorizeRequest(denyClient, requested, dp, signedIn.cookie));
      expect(new URL(await locationOf(retryDeny), BASE_URL).pathname).toBe("/consent");

      // OIDCのセッションでも、同意画面の中止は /login/cancel 経由で付与せず access_denied を返す。
      const consentCancelClient = new OAuthClient(fetch, RESOURCE);
      await consentCancelClient.register("OIDC 中止テスト");
      const ccp = await pkce();
      const consentCancelStart = await fetch(authorizeRequest(consentCancelClient, requested, ccp, signedIn.cookie));
      const consentCancelUrl = new URL(await locationOf(consentCancelStart), BASE_URL);
      expect(consentCancelUrl.pathname).toBe("/consent");
      const consentCancelled = await fetch(new Request(`${BASE_URL}/login/cancel?${signedQueryFrom(consentCancelUrl)}`, {
        headers: { accept: "text/html" },
        redirect: "manual",
      }));
      expect(consentCancelled.status).toBe(302);
      const consentCancelledUrl = new URL(consentCancelled.headers.get("location")!);
      expect(consentCancelledUrl.searchParams.get("error")).toBe("access_denied");
      expect(consentCancelledUrl.searchParams.get("error_description")).toBe("User cancelled access");
      expect(consentCancelledUrl.searchParams.get("state")).toBe(ccp.state);
      expect(consentCancelledUrl.searchParams.get("code")).toBeNull();
      const retryConsentCancel = await fetch(authorizeRequest(consentCancelClient, requested, ccp, signedIn.cookie));
      expect(new URL(await locationOf(retryConsentCancel), BASE_URL).pathname).toBe("/consent");

      // IdPでのキャンセル: エラー付きでログイン画面に戻り、セッションを作らず、再ログインで完了できる。
      const cancelClient = new OAuthClient(fetch, RESOURCE);
      await cancelClient.register();
      const cp = await pkce();
      const cancelStart = await fetch(authorizeRequest(cancelClient, requested, cp));
      const cancelLoginUrl = new URL(await locationOf(cancelStart), BASE_URL);
      expect(cancelLoginUrl.pathname).toBe("/login");
      idp.cancelNext = true;
      const cancelled = await oidcLogin(fetch, cancelLoginUrl.search.slice(1), `/login?${cancelLoginUrl.search.slice(1)}`);
      expect(cancelled.res.status).toBe(302);
      expect(cancelled.res.headers.getSetCookie().some((c) => c.startsWith("better-auth.session_token="))).toBe(false);
      const cancelledLocation = new URL(cancelled.location, BASE_URL);
      expect(cancelledLocation.pathname).toBe("/login");
      expect(cancelledLocation.searchParams.get("error")).toBe("access_denied");
      // 画面のスクリプトは署名の対象のba_paramだけを使って元の問い合わせを取り出す。
      const cancelledLoginPage = await fetch(new Request(cancelledLocation.toString(), { headers: { accept: "text/html" } }));
      expect(cancelledLoginPage.status).toBe(200);
      const cancelledLoginHtml = await cancelledLoginPage.text();
      expect(cancelledLoginHtml).toContain('<p id="error" role="alert">ログインがキャンセルされました。もう一度お試しください。</p>');
      const signedAfterCancel = signedQueryFromLocation(cancelledLocation.search.slice(1));
      expect(new URLSearchParams(signedAfterCancel).get("sig")).toBe(new URLSearchParams(cancelLoginUrl.search.slice(1)).get("sig"));

      const retried = await oidcLogin(fetch, signedAfterCancel, `/login?${signedAfterCancel}`);
      const retryConsentUrl = new URL(retried.location, BASE_URL);
      expect(retryConsentUrl.pathname).toBe("/consent");
      const retryApproved = await approveOrDeny(fetch, signedQueryFrom(retryConsentUrl), retried.cookie, true, requested);
      const retryCode = new URL(retryApproved.location).searchParams.get("code");
      expect(retryCode).toBeTruthy();
      expect(scopesOf((await exchangeCode(fetch, cancelClient, retryCode!, cp.verifier)).scope)).toEqual(["openid", "sql:read"]);

      // 再ログイン（prompt=login）: セッションがあってもOIDCで認証し直し、トークンを得る。
      const rp = await pkce();
      const reauthStart = await fetch(authorizeRequest(client, requested, rp, signedIn.cookie, "login"));
      expect(reauthStart.status).toBe(302);
      const reauthLoginUrl = new URL(await locationOf(reauthStart), BASE_URL);
      expect(reauthLoginUrl.pathname).toBe("/login");
      const reauth = await oidcLogin(fetch, reauthLoginUrl.search.slice(1), `/login?${reauthLoginUrl.search.slice(1)}`);
      let reauthLocation = new URL(reauth.location, BASE_URL);
      if (reauthLocation.pathname === "/consent") {
        const reauthApproved = await approveOrDeny(fetch, signedQueryFrom(reauthLocation), reauth.cookie, true, requested);
        reauthLocation = new URL(reauthApproved.location);
      }
      expect(reauthLocation.searchParams.get("state")).toBe(rp.state);
      const reauthCode = reauthLocation.searchParams.get("code");
      expect(reauthCode).toBeTruthy();
      expect(scopesOf((await exchangeCode(fetch, client, reauthCode!, rp.verifier)).scope)).toEqual(["openid", "sql:read"]);

      // 通常のWebログイン（oauth_queryなし）もOIDCで回帰確認する。
      const webStart = await fetch(new Request(`${BASE_URL}/api/auth/sign-in/social`, {
        method: "POST",
        headers: { "content-type": "application/json", accept: "application/json", origin: BASE_URL },
        body: JSON.stringify({ provider: "oidc", callbackURL: "/", errorCallbackURL: "/login" }),
      }));
      expect(webStart.status).toBe(200);
      let webCookie = mergeCookies("", webStart);
      const webAuthorize = await globalThis.fetch(new Request(await locationOf(webStart), { redirect: "manual" }));
      expect(webAuthorize.status).toBe(302);
      expect(webAuthorize.headers.get("location")?.startsWith(`${BASE_URL}/api/auth/callback/oidc?`)).toBe(true);
      const webCallback = await fetch(new Request(webAuthorize.headers.get("location")!, {
        headers: { accept: "text/html", "sec-fetch-mode": "navigate", ...(webCookie === "" ? {} : { cookie: webCookie }) },
        redirect: "manual",
      }));
      webCookie = mergeCookies(webCookie, webCallback);
      expect(webCallback.status).toBe(302);
      expect(webCallback.headers.get("location")).toBe("/");
      const session = await fetch(new Request(`${BASE_URL}/v1/sessions`, { method: "POST", headers: { cookie: webCookie } }));
      expect(session.status).toBe(201);
      expect(((await session.json()) as { session: { user: string } }).session.user).toBe("ADMIN");
    } finally {
      edge.close();
    }
  });
});
