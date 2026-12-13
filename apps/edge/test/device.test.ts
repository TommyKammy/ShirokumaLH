// 1A-08。Web のログインと SQL のセッションを実際に開き、CLI の権限と寿命を HTTP の境界で検査する。
import { describe, expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { authIssuer } from "../src/auth/auth";
import { BASE_URL, Harness, errorCode } from "./harness";
import { signIn } from "./oauth";

const client_id = "shirokumalh-cli";
const grant_type = "urn:ietf:params:oauth:grant-type:device_code";
const password = "correct horse battery staple";
const bearer = (token: string) => ({ authorization: "Bearer " + token });

function form(h: Harness, path: string, fields: Record<string, string>) {
  return h.app.request(BASE_URL + "/v1/cli/" + path, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams(fields).toString(),
  });
}

async function start(h: Harness, scope = "sql:read") {
  const res = await form(h, "device", { client_id, scope });
  expect(res.status).toBe(200);
  expect(res.headers.get("cache-control")).toContain("no-store");
  const body = (await res.json()) as {
    device_code: string; user_code: string; verification_uri: string; expires_in: number; interval: number;
  };
  expect(body.device_code.length).toBeGreaterThanOrEqual(32);
  expect(body.user_code).toMatch(/^[A-Z0-9]{4}-[A-Z0-9]{4}$/);
  expect(body.verification_uri).toBe(BASE_URL + "/?device=1");
  expect(body.expires_in).toBeGreaterThan(body.interval);
  expect(body.interval).toBeGreaterThan(0);
  return { ...body, scope };
}

type Device = Awaited<ReturnType<typeof start>>;
type Browser = { cookie: string; token: string; user_id: string };

async function browser(h: Harness, admin?: string): Promise<Browser> {
  const name = admin ? "BOB" : "ADMIN";
  const email = name.toLowerCase() + "@example.com";
  const { user } = await h.auth.api.signUpEmail({ body: { name, email, password } });
  if (!admin) h.configureFirstAdmin({ issuer: authIssuer(BASE_URL), subject: user.id });
  const cookie = await signIn((req) => h.app.request(req), email, password);
  const open = () => h.app.request(BASE_URL + "/v1/sessions", { method: "POST", headers: { cookie } });
  if (admin) {
    const pending = await open();
    expect(pending.status).toBe(202);
    const { registration } = (await pending.json()) as { registration: string };
    await h.ok(admin, "CREATE USER BOB FROM REGISTRATION '" + registration + "'");
  }
  const session = await open();
  expect(session.status).toBe(201);
  const data = (await session.json()) as { token: string; session: { user_id: string } };
  return { cookie, token: data.token, user_id: data.session.user_id };
}

function web(h: Harness, b: Browser, d: Device, approve?: boolean, origin = BASE_URL) {
  const path = approve === undefined ? "verify" : "decision";
  const headers = new Headers({ "content-type": "application/json" });
  if (origin) headers.set("origin", origin);
  if (b.token) headers.set("authorization", "Bearer " + b.token);
  if (b.cookie) headers.set("cookie", b.cookie);
  return h.app.request(BASE_URL + "/v1/cli/" + path, {
    method: "POST", headers,
    body: JSON.stringify({
      user_id: b.user_id, user_code: d.user_code,
      ...(approve === undefined ? {} : { scope: d.scope, approve }),
    }),
  });
}

async function approve(h: Harness, b: Browser, d: Device) {
  const review = await web(h, b, d);
  expect(review.status).toBe(200);
  expect(await review.json()).toMatchObject({ client_id, user_code: d.user_code, scope: d.scope });
  const decision = await web(h, b, d, true);
  expect(decision.status).toBe(200);
  expect(await decision.json()).toEqual({ status: "approved" });
}

const poll = (h: Harness, d: Device) => form(h, "token", { client_id, grant_type, device_code: d.device_code });
const session = (h: Harness, token: string) => h.app.request(BASE_URL + "/v1/session", { headers: bearer(token) });

async function exchange(h: Harness, d: Device) {
  const res = await poll(h, d);
  expect(res.status).toBe(200);
  expect(res.headers.get("cache-control")).toContain("no-store");
  const data = (await res.json()) as { access_token: string; expires_in: number };
  expect(data).toMatchObject({ token_type: "Bearer", scope: d.scope });
  expect(data.expires_in).toBeGreaterThan(0);
  return data.access_token;
}

describe("CLI の端末認可", () => {
  it("未登録のクライアントと未知のスコープを拒み、承認待ち・短すぎる間隔・期限切れを区別する", async () => {
    const h = new Harness();
    for (const fields of [
      { client_id: "other", scope: "sql:read" },
      { client_id, scope: "sql:read sql:other" },
      { client_id, scope: "openid" },
    ]) {
      expect((await form(h, "device", fields)).status).toBe(400);
    }
    expect((await form(h, "device", { client_id, scope: "sql:read ".repeat(600) })).status).toBe(413);
    const d = await start(h);
    const fields = { client_id, grant_type, device_code: d.device_code };
    expect((await form(h, "token", { ...fields, client_id: "other" })).ok).toBe(false);
    expect((await form(h, "token", { ...fields, grant_type: "password" })).ok).toBe(false);
    expect(await (await poll(h, d)).json()).toMatchObject({ error: "authorization_pending" });
    expect(await (await poll(h, d)).json()).toMatchObject({ error: "slow_down" });
    expect(h.db.prepare("SELECT poll_ms FROM cli_device").get()?.poll_ms).toBe((d.interval + 5) * 1000);
    h.db.exec("UPDATE cli_device SET expires_at = 0, next_poll = 0");
    expect(await (await poll(h, d)).json()).toMatchObject({ error: "expired_token" });
  });

  it("確認コードの試行回数を制限し、いったん確認したコードも期限後には承認できない", async () => {
    const h = new Harness();
    const b = await browser(h);
    const d = await start(h);
    expect((await web(h, b, d)).status).toBe(200);
    h.db.exec("UPDATE cli_device SET expires_at = 0");
    expect((await web(h, b, d, true)).status).toBe(400);
    expect((await web(h, b, d)).status).toBe(400);
    for (let i = 3; i < 20; i++) expect((await web(h, b, d)).status).toBe(400);
    expect((await web(h, b, d)).status).toBe(429);
    h.db.exec("UPDATE cli_attempts SET expires_at = 0");
    expect((await web(h, b, d)).status).toBe(400);
    expect(h.warehouseCalls).toBe(0);
  });

  it("Web の Cookie、SQL セッション、利用者、Origin、提示した権限を照合し、拒否後は決定を変えられない", async () => {
    const h = new Harness();
    const b = await browser(h);
    const other = await browser(h, b.token);
    const d = await start(h);
    for (const wrong of [
      { ...b, cookie: "" }, { ...b, token: "" }, { ...b, cookie: other.cookie },
      { ...b, token: other.token }, { ...b, user_id: other.user_id },
    ]) {
      expect([400, 401, 403]).toContain((await web(h, wrong, d)).status);
    }
    for (const origin of ["", "https://other.example"]) {
      expect((await web(h, b, d, undefined, origin)).status).toBe(403);
    }
    expect((await web(h, b, d, true)).ok).toBe(false);
    expect((await web(h, b, d)).status).toBe(200);
    const newCookie = await signIn((req) => h.app.request(req), "admin@example.com", password);
    expect((await web(h, { ...b, cookie: newCookie }, d, true)).ok).toBe(false);
    expect((await web(h, other, d)).ok).toBe(false);
    expect((await web(h, other, d, true)).ok).toBe(false);
    expect((await web(h, b, d, true, "https://other.example")).status).toBe(403);
    expect((await web(h, b, { ...d, scope: "sql:read sql:admin" }, true)).ok).toBe(false);
    expect(await (await web(h, b, d, false)).json()).toEqual({ status: "denied" });
    expect((await web(h, b, d, true)).ok).toBe(false);
    expect(await (await poll(h, d)).json()).toMatchObject({ error: "access_denied" });
  });

  it("並行して交換しても成功は一度だけ。ログアウト後は Web だけを引き続き使える", async () => {
    const h = new Harness();
    const b = await browser(h);
    const d = await start(h);
    await approve(h, b, d);
    const results = await Promise.all([poll(h, d), poll(h, d)]);
    expect(results.filter((r) => r.ok)).toHaveLength(1);
    const { access_token } = (await results.find((r) => r.ok)!.json()) as { access_token: string };
    expect(await (await poll(h, d)).json()).toMatchObject({ error: "invalid_grant" });
    h.restartAccount();
    expect(await (await session(h, access_token)).json()).toMatchObject({ user_id: b.user_id, role: "ACCOUNTADMIN" });
    expect((await h.app.request(BASE_URL + "/v1/cli/logout", { method: "POST", headers: bearer(access_token) })).status).toBe(204);
    expect((await session(h, access_token)).status).toBe(401);
    expect((await h.sql(access_token, "SHOW ROLES")).status).toBe(401);
    expect((await session(h, b.token)).status).toBe(200);
    expect((await poll(h, d)).ok).toBe(false);
  });

  it("承認と拒否は片方だけが確定し、端末が得る結果もその決定に一致する", async () => {
    const h = new Harness();
    const b = await browser(h);
    const d = await start(h);
    expect((await web(h, b, d)).status).toBe(200);
    const decisions = await Promise.all([web(h, b, d, true), web(h, b, d, false)]);
    expect(decisions.filter((r) => r.ok)).toHaveLength(1);
    const result = await poll(h, d);
    expect(result.ok).toBe(decisions[0]!.ok);
    if (!result.ok) expect(await result.json()).toMatchObject({ error: "access_denied" });
  });

  it("アクセストークンの期限と利用者の無効化を発行後にも確認する", async () => {
    const h = new Harness();
    const admin = await browser(h);
    const b = await browser(h, admin.token);
    const first = await start(h);
    await approve(h, b, first);
    const expired = await exchange(h, first);
    h.db.exec("UPDATE cli_device SET expires_at = 0");
    expect((await session(h, expired)).status).toBe(401);
    const second = await start(h);
    await approve(h, b, second);
    const token = await exchange(h, second);
    expect((await session(h, token)).status).toBe(200);
    await h.ok(admin.token, "ALTER USER BOB SET DISABLED = TRUE");
    expect((await session(h, token)).status).toBe(401);
    expect((await h.sql(token, "SHOW ROLES")).status).toBe(401);
  });

  it("CLI と Web の SQL セッションを分離し、読取スコープなしではページの取得も拒む", async () => {
    const h = new Harness();
    const b = await browser(h);
    const d = await start(h, "sql:admin");
    await approve(h, b, d);
    const token = await exchange(h, d);
    await h.ok(b.token, "CREATE WAREHOUSE independent");
    await h.ok(b.token, "USE WAREHOUSE independent");
    expect(await (await session(h, token)).json()).toMatchObject({ warehouse_id: null });
    const url = "/v1/query-results/" + h.id("INDEPENDENT") + "/" + crypto.randomUUID() + "/pages/0";
    expect(await errorCode(await h.app.request(url, { headers: bearer(token) }))).toBe("INSUFFICIENT_PRIVILEGES");
    const res = await h.app.request("/v1/uploads", { method: "POST", headers: bearer(token), body: "{}" });
    expect([401, 403, 404]).toContain(res.status);
    const second = await start(h);
    expect((await web(h, { ...b, token }, second)).status).toBe(401);
  });

  it("管理者でも読取専用 CLI から DDL は実行できず、経路の自己申告で権限や監査を変更できない", async () => {
    const events: AuditEvent[] = [];
    const h = new Harness({ audit: async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    } });
    const b = await browser(h);
    const d = await start(h);
    await approve(h, b, d);
    const token = await exchange(h, d);
    expect(events).toContainEqual(expect.objectContaining({
      event_type: "LOGIN", user_id: b.user_id, route: "CLI", execution_status: "SUCCESS",
    }));
    await h.ok(token, "SHOW ROLES");
    const sql = "CREATE ROLE restricted";
    const classify = await h.app.request("/v1/sql/classify", {
      method: "POST", headers: bearer(token), body: JSON.stringify({ sql }),
    });
    expect(await classify.json()).toEqual({ operation_id_required: true });
    expect(await errorCode(await h.sql(token, sql))).toBe("INSUFFICIENT_PRIVILEGES");
    const spoofed = await h.app.request("/v1/sql", {
      method: "POST", headers: { ...bearer(token), "x-shirokuma-client": "WEB" }, body: JSON.stringify({ sql }),
    });
    expect(await errorCode(spoofed)).toBe("INSUFFICIENT_PRIVILEGES");
    expect(events.at(-1)).toMatchObject({ user_id: b.user_id, route: "CLI", execution_status: "FAIL" });
    expect((await h.app.request("/mcp", {
      method: "POST", headers: { ...bearer(token), "content-type": "application/json" }, body: "{}",
    })).status).toBe(401);
    expect((await h.app.request("/v1/dev/users", {
      method: "POST", headers: bearer(token), body: JSON.stringify({ name: "UNEXPECTED" }),
    })).ok).toBe(false);
    const records = h.db.prepare("SELECT * FROM cli_device").all();
    expect(records).toHaveLength(1);
    const audit = JSON.stringify([events, h.log.entries, records]);
    for (const secret of [d.user_code, d.device_code, token]) expect(audit).not.toContain(secret);
    await h.app.request(BASE_URL + "/v1/cli/logout", { method: "POST", headers: bearer(token) });
    expect((await h.sql(token, "SHOW ROLES")).status).toBe(401);
    expect(events.at(-1)).toMatchObject({ event_type: "LOGIN", route: "CLI", execution_status: "FAIL" });
    const elevated = await start(h, "sql:read sql:admin");
    await approve(h, b, elevated);
    await h.ok(await exchange(h, elevated), sql);
  });
});
