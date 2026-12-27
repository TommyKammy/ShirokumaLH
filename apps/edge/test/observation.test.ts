// 段階3E-01B-0: 隔離した観測専用の認可遅延・配置API。既定無効、通常ログインの観測用SQLセッションだけで動き、
// PAT/CLI・古い開発セッション・逸脱を拒否する。
import { describe, expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { authIssuer, externalIdOf } from "../src/auth/auth";
import { newToken, sessionKey } from "../src/auth/token";
import type { Entry } from "../src/core/types";
import {
  OBSERVATION_MAX_TTL_MS,
  OBSERVATION_SESSION_TTL_MS,
  observationConfigFromEnv,
} from "../src/observation";
import { BASE_URL, Harness, type HarnessOptions } from "./harness";
import { type Fetch, signIn } from "./oauth";

const SETUP_TOKEN = "observation-setup-token-0123456789";
const fetchOf = (h: Harness): Fetch => (request) => h.app.request(request);
const bearer = (token: string) => ({ authorization: `Bearer ${token}` });

async function postJson(h: Harness, path: string, token: string | undefined, body: unknown): Promise<Response> {
  return h.app.request(BASE_URL + path, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      ...(token === undefined ? {} : bearer(token)),
    },
    body: JSON.stringify(body),
  });
}

function makeLhoToken(issuedAt = Date.now()): string {
  return `lho.${issuedAt}.${newToken()}`;
}

interface World {
  h: Harness;
  observation: NonNullable<HarnessOptions["observation"]>;
  events: AuditEvent[];
  placementCalls: (string | undefined)[];
  token: string;
  plainToken: string;
  cookie: string;
  authUserId: string;
  userId: string;
  whId: string;
  wh2Id: string;
}

async function world(): Promise<World> {
  const observation = {
    enabled: true,
    expiresAt: Date.now() + 60_000,
    userId: "",
    warehouseId: "",
  };
  const events: AuditEvent[] = [];
  const placementCalls: (string | undefined)[] = [];
  const h = new Harness({
    allowDevSessions: false,
    setupCredential: true,
    setupToken: SETUP_TOKEN,
    observation,
    audit: async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    },
    placement: async (warehouseId) => {
      placementCalls.push(warehouseId);
      return {
        edge: { colo: "NRT", loc: "JP" },
        account: { instance: "account", hint: null, region: "apac", colo: "NRT", loc: "JP" },
        gate: { hint: "apac", colo: "NRT", loc: "JP" },
      };
    },
  });
  const signup = await h.auth.api.signUpEmail({
    body: { email: "owner@example.com", password: "owner password 1234", name: "Owner" },
  });
  const cookie = await signIn(fetchOf(h), "owner@example.com", "owner password 1234");
  const setup = await h.app.request("/v1/setup", {
    method: "POST",
    headers: { cookie },
    body: JSON.stringify({ token: SETUP_TOKEN, name: "OWNER" }),
  });
  expect(setup.status).toBe(201);
  const opened = await h.app.request("/v1/sessions", { method: "POST", headers: { cookie } });
  expect(opened.status).toBe(201);
  const plainToken = ((await opened.json()) as { token: string }).token;
  await h.all(plainToken, "CREATE WAREHOUSE wh; CREATE WAREHOUSE wh2; USE WAREHOUSE wh");
  const key = await sessionKey(plainToken);
  const userId = h.account.sessionInfo(key).user_id!;
  const whId = h.id("WH");
  const wh2Id = h.id("WH2");
  observation.userId = userId;
  observation.warehouseId = whId;
  observation.expiresAt = Date.now() + 60_000;

  const observed = await h.app.request("/v1/sessions", {
    method: "POST",
    headers: { cookie, "x-shirokuma-observation": "1" },
  });
  expect(observed.status).toBe(201);
  const token = ((await observed.json()) as { token: string }).token;
  expect(token).toMatch(/^lho\.[0-9]+\.[A-Za-z0-9_-]{43}$/);
  await h.all(token, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh");
  return {
    h, observation, events, placementCalls, token, plainToken, cookie,
    authUserId: signup.user.id, userId, whId, wh2Id,
  };
}

async function manualOwnerLhoSession(w: World, issuedAt: number): Promise<string> {
  const token = makeLhoToken(issuedAt);
  const id = await externalIdOf(w.h.auth, w.authUserId);
  const result = w.h.account.login(await sessionKey(token), id, "Owner");
  expect(result.kind).toBe("session");
  await w.h.all(token, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh");
  return token;
}

describe("隔離した観測API（段階3E-01B-0）", () => {
  it("既定は無効で、ALLOW_DEV_SESSIONS未指定/1では設定を閉じる", async () => {
    const disabled = new Harness({ allowDevSessions: false });
    for (const [path, body] of [
      ["/v1/observation/authz-probe", { check: true, warehouse_id: "0".repeat(32) }],
      ["/v1/observation/placement", { warehouse_id: "0".repeat(32) }],
    ] as const) {
      const res = await postJson(disabled, path, "x", body);
      expect(res.status).toBe(403);
      expect(await res.json()).toMatchObject({ error: expect.stringContaining("disabled") });
    }

    const observation = {
      enabled: true,
      expiresAt: Date.now() + 60_000,
      userId: "0".repeat(32),
      warehouseId: "1".repeat(32),
    };
    const dev = new Harness({ allowDevSessions: true, observation });
    const probe = await postJson(dev, "/v1/observation/authz-probe", "x", {
      check: true,
      warehouse_id: observation.warehouseId,
    });
    expect(probe.status).toBe(403);
    expect(await probe.json()).toMatchObject({ error: expect.stringContaining("development sessions") });

    const env = {
      OBSERVATION_ENABLED: "1",
      OBSERVATION_EXPIRES_AT: "1800000000000",
      OBSERVATION_USER_ID: "a".repeat(32),
      OBSERVATION_WAREHOUSE_ID: "b".repeat(32),
    };
    expect(observationConfigFromEnv({})).toBeUndefined();
    expect(observationConfigFromEnv({ OBSERVATION_ENABLED: "0", ALLOW_DEV_SESSIONS: "0" })).toBeUndefined();
    expect(observationConfigFromEnv(env)).toBeUndefined();
    expect(observationConfigFromEnv({ ...env, ALLOW_DEV_SESSIONS: "1" })).toBeUndefined();
    expect(observationConfigFromEnv({ ...env, ALLOW_DEV_SESSIONS: "0" })).toEqual({
      enabled: true,
      expiresAt: 1_800_000_000_000,
      userId: "a".repeat(32),
      warehouseId: "b".repeat(32),
    });
  });

  it("明示ヘッダーの正規ログインだけでlhoセッションを発行し、通常発行はそのまま", async () => {
    const w = await world();
    expect(w.plainToken.startsWith("lho.")).toBe(false);
    expect((await w.h.sql(w.plainToken, "SHOW WAREHOUSES")).status).toBe(200);
    expect(w.token.startsWith("lho.")).toBe(true);
    const issuedAt = Number(w.token.split(".")[1]);
    expect(Number.isSafeInteger(issuedAt)).toBe(true);
    expect(Math.abs(Date.now() - issuedAt)).toBeLessThan(10_000);

    // 明示ヘッダーのない通常発行は従来どおり非lho。
    const ordinary = await w.h.app.request("/v1/sessions", { method: "POST", headers: { cookie: w.cookie } });
    expect(ordinary.status).toBe(201);
    const ordinaryToken = ((await ordinary.json()) as { token: string }).token;
    expect(ordinaryToken.startsWith("lho.")).toBe(false);
    expect((await w.h.sql(ordinaryToken, "SHOW WAREHOUSES")).status).toBe(200);

    // 観測設定が無効なら、明示ヘッダーがあっても通常発行のまま。
    w.observation.enabled = false;
    const whenDisabled = await w.h.app.request("/v1/sessions", {
      method: "POST",
      headers: { cookie: w.cookie, "x-shirokuma-observation": "1" },
    });
    expect(whenDisabled.status).toBe(201);
    expect(((await whenDisabled.json()) as { token: string }).token.startsWith("lho.")).toBe(false);
    w.observation.enabled = true;

    // 通常セッションは観測APIで拒否し、prefixを足しただけの偽物も通らない。
    const body = { check: true, warehouse_id: w.whId };
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, body)).status).toBe(200);
    const plainDenied = await postJson(w.h, "/v1/observation/authz-probe", w.plainToken, body);
    expect(plainDenied.status).toBe(403);
    expect(await plainDenied.json()).toMatchObject({ error: expect.stringContaining("observation session token") });
    const prefixed = `lho.${Date.now()}.${newToken()}`;
    const prefixedDenied = await postJson(w.h, "/v1/observation/authz-probe", prefixed, body);
    expect(prefixedDenied.status).toBe(401);
  });

  it("通常ログインの有効なSQLセッションでだけ、固定SQLの経路2と配置を測り、監査に秘密を残さない", async () => {
    const w = await world();
    const engine = w.h.engine("WH");
    const probe = await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      path: 2,
      sql: "SELECT 1",
      check: true,
      warehouse_id: w.whId,
    });
    expect(probe.status).toBe(200);
    expect(await probe.json()).toEqual({ version: w.h.log.head() });
    const serverMs = Number(probe.headers.get("x-shirokuma-server-ms"));
    expect(Number.isFinite(serverMs) && serverMs >= 0).toBe(true);
    expect(engine.received).toHaveLength(0);
    expect(engine.starts).toBe(0);

    // path/sql を省いた本文も同じ固定値で動く。check=false は照合を外す既存経路2と同じ。
    const without = await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      check: false,
      warehouse_id: w.whId,
    });
    expect(without.status).toBe(200);
    expect(typeof ((await without.json()) as { version: unknown }).version).toBe("number");
    expect(engine.received).toHaveLength(0);

    const placement = await postJson(w.h, "/v1/observation/placement", w.token, { warehouse_id: w.whId });
    expect(placement.status).toBe(200);
    expect(await placement.json()).toMatchObject({
      request_colo: null,
      edge: { colo: "NRT" },
      gate: { colo: "NRT" },
    });
    expect(w.placementCalls).toEqual([w.whId]);

    const audits = w.events.filter((event) => event.event_type === "OBSERVATION");
    expect(audits).toContainEqual(expect.objectContaining({
      object_name: "AUTHZ_PROBE", user_name: "OWNER", role_name: "ACCOUNTADMIN",
      warehouse_id: w.whId, warehouse_name: "WH", execution_status: "SUCCESS",
    }));
    expect(audits).toContainEqual(expect.objectContaining({
      object_name: "PLACEMENT", user_name: "OWNER", role_name: "ACCOUNTADMIN",
      warehouse_id: w.whId, warehouse_name: "WH", execution_status: "SUCCESS",
    }));
    const serialized = JSON.stringify(audits);
    expect(serialized).not.toContain(w.token);
    expect(serialized).not.toContain("Bearer");
    expect(serialized).not.toContain("lhp.");
    // 任意SQLや追加の項目は受け付けない。
    for (const [path, body] of [
      ["/v1/observation/authz-probe", { check: true, sql: "SELECT 2", warehouse_id: w.whId }],
      ["/v1/observation/authz-probe", { path: 1, check: true, warehouse_id: w.whId }],
      ["/v1/observation/authz-probe", { check: true, warehouse_id: w.whId, extra: true }],
      ["/v1/observation/authz-probe", { check: "yes", warehouse_id: w.whId }],
      ["/v1/observation/placement", { warehouse_id: w.whId, check: true }],
    ] as const) {
      expect((await postJson(w.h, path, w.token, body)).status).toBe(400);
    }
    expect(engine.received).toHaveLength(0);
    expect(w.placementCalls).toEqual([w.whId]);
  });

  it("PAT・ロール/WH/利用者の逸脱・同一利用者の過去の開発セッションを拒否し、失効も拒否する", async () => {
    const w = await world();
    const engine = w.h.engine("WH");

    // PAT（固定ロール・読み取り専用）は不可。
    const patRes = await postJson(w.h, "/v1/pats", w.token, {
      role: "ACCOUNTADMIN", expires_at: Date.now() + 60_000, purpose: "read",
    });
    expect(patRes.status).toBe(201);
    const pat = ((await patRes.json()) as { token: string }).token;
    const patProbe = await postJson(w.h, "/v1/observation/authz-probe", pat, { check: true, warehouse_id: w.whId });
    expect(patProbe.status).toBe(403);
    expect(await patProbe.json()).toMatchObject({ error: expect.stringContaining("not allowed") });

    // 現在のロールが ACCOUNTADMIN でなければ拒否。
    expect((await w.h.sql(w.token, "USE ROLE PUBLIC")).status).toBe(200);
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(403);
    expect((await w.h.sql(w.token, "USE ROLE ACCOUNTADMIN")).status).toBe(200);

    // セッションのWH・要求のWH・許可したWHが一致しなければ拒否。
    expect((await w.h.sql(w.token, "USE WAREHOUSE wh2")).status).toBe(200);
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(403);
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      check: true, warehouse_id: w.wh2Id,
    })).status).toBe(403);
    expect((await w.h.sql(w.token, "USE WAREHOUSE wh")).status).toBe(200);
    expect((await postJson(w.h, "/v1/observation/placement", w.token, {
      warehouse_id: w.wh2Id,
    })).status).toBe(403);

    // 同じ利用者の過去の開発セッション（通常ログイン本人・同じロールとWHでも非lho）は拒否。
    const oldDevToken = "past-dev-session-token";
    const oldDevKey = await sessionKey(oldDevToken);
    w.h.account.openSession(oldDevKey, "OWNER");
    expect(w.h.account.sessionInfo(oldDevKey).user_id).toBe(w.userId);
    await w.h.all(oldDevToken, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh");
    const oldDev = await postJson(w.h, "/v1/observation/authz-probe", oldDevToken, {
      check: true, warehouse_id: w.whId,
    });
    expect(oldDev.status).toBe(403);
    expect(await oldDev.json()).toMatchObject({ error: expect.stringContaining("observation session token") });

    // 許可した1人以外（通常ログインの別の ACCOUNTADMIN）は拒否。
    await w.h.auth.api.signUpEmail({
      body: { email: "bob@example.com", password: "bob password 1234", name: "Bob" },
    });
    const bobCookie = await signIn(fetchOf(w.h), "bob@example.com", "bob password 1234");
    const pending = await w.h.app.request("/v1/sessions", { method: "POST", headers: { cookie: bobCookie } });
    expect(pending.status).toBe(202);
    const registration = ((await pending.json()) as { registration: string }).registration;
    await w.h.ok(w.token, `CREATE USER BOB FROM REGISTRATION '${registration}'`);
    await w.h.ok(w.token, "GRANT ROLE ACCOUNTADMIN TO USER BOB");
    const bobOpened = await w.h.app.request("/v1/sessions", {
      method: "POST",
      headers: { cookie: bobCookie, "x-shirokuma-observation": "1" },
    });
    expect(bobOpened.status).toBe(201);
    const bob = ((await bobOpened.json()) as { token: string }).token;
    expect(bob.startsWith("lho.")).toBe(true);
    await w.h.all(bob, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh");
    expect((await postJson(w.h, "/v1/observation/authz-probe", bob, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(403);
    // 許可した利用者を無効化すると、そのセッションも拒否される。
    w.observation.userId = w.h.account.sessionInfo(await sessionKey(bob)).user_id!;
    expect((await postJson(w.h, "/v1/observation/authz-probe", bob, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(200);
    await w.h.ok(w.token, "ALTER USER BOB SET DISABLED = TRUE");
    expect((await postJson(w.h, "/v1/observation/authz-probe", bob, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(401);
    w.observation.userId = w.userId;

    // 開発用に作った利用者（通常ログインの外部IDでない）は、lho型セッションでも拒否する。
    const devKey = await sessionKey(w.token);
    w.h.account.devCreateUser(devKey, {
      name: "DEVUSER", subject: "devuser", defaultRole: "ACCOUNTADMIN", noSecondaryRoles: true,
    });
    await w.h.ok(w.token, "GRANT ROLE ACCOUNTADMIN TO USER DEVUSER");
    const devToken = makeLhoToken();
    const devLogin = w.h.account.login(
      await sessionKey(devToken),
      { issuer: authIssuer(BASE_URL), subject: "devuser" },
      null,
    );
    expect(devLogin.kind).toBe("session");
    await w.h.all(devToken, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh");
    const devSessionKey = await sessionKey(devToken);
    w.observation.userId = w.h.account.sessionInfo(devSessionKey).user_id!;
    expect((await postJson(w.h, "/v1/observation/authz-probe", devToken, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(403);
    w.observation.userId = w.userId;

    // 監査は失敗も残し、トークンを含まない。
    const audits = w.events.filter((event) => event.event_type === "OBSERVATION");
    expect(audits.some((event) => event.execution_status === "FAIL")).toBe(true);
    expect(JSON.stringify(audits)).not.toContain(w.token);
    expect(JSON.stringify(audits)).not.toContain(pat);
    expect(JSON.stringify(audits)).not.toContain(devToken);
    expect(JSON.stringify(audits)).not.toContain("Bearer");
    expect(engine.received).toHaveLength(0);
  });

  it("期限切れ・未来発行・30分超の観測セッション・不正な設定と失効を拒否する", async () => {
    const w = await world();
    const body = { check: true, warehouse_id: w.whId };

    // 実際にログインしたセッションでも、発行時刻が未来・30分超なら拒否。
    const futureToken = await manualOwnerLhoSession(w, Date.now() + 60_000);
    const future = await postJson(w.h, "/v1/observation/authz-probe", futureToken, body);
    expect(future.status).toBe(403);
    expect(await future.json()).toMatchObject({ error: expect.stringContaining("future") });
    const oldToken = await manualOwnerLhoSession(w, Date.now() - OBSERVATION_SESSION_TTL_MS - 1_000);
    const old = await postJson(w.h, "/v1/observation/authz-probe", oldToken, body);
    expect(old.status).toBe(403);
    expect(await old.json()).toMatchObject({ error: expect.stringContaining("expired") });

    w.observation.expiresAt = Date.now() - 1;
    const expired = await postJson(w.h, "/v1/observation/authz-probe", w.token, body);
    expect(expired.status).toBe(403);
    expect(await expired.json()).toMatchObject({ error: expect.stringContaining("expired") });
    expect((await postJson(w.h, "/v1/observation/placement", w.token, {
      warehouse_id: w.whId,
    })).status).toBe(403);

    w.observation.expiresAt = Date.now() + OBSERVATION_MAX_TTL_MS + 60_000;
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, body)).status).toBe(403);
    w.observation.expiresAt = Date.now() + 60_000;

    const userId = w.observation.userId;
    w.observation.userId = "not-a-user-id";
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, body)).status).toBe(403);
    w.observation.userId = userId;

    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, body)).status).toBe(200);
    // 復元時の旧セッション失効と同じく、無効化したセッションは拒否する。
    w.h.log.append(w.h.log.head() + 1, { type: "invalidate_sessions" } as Entry);
    w.h.restartAccount();
    const revoked = await postJson(w.h, "/v1/observation/authz-probe", w.token, body);
    expect(revoked.status).toBe(401);
    expect(await revoked.json()).toMatchObject({ error: "unauthorized" });
  });

  it("本文の読み取り待ちの後も設定と時刻を確かめ直す", async () => {
    const w = await world();
    const engine = w.h.engine("WH");
    const delayed = async (mutate: () => void): Promise<Response> => {
      let release!: () => void;
      const gate = new Promise<void>((resolve) => { release = resolve; });
      const payload = new TextEncoder().encode(JSON.stringify({ check: true, warehouse_id: w.whId }));
      const stream = new ReadableStream<Uint8Array>({
        async start(controller) {
          await gate;
          controller.enqueue(payload);
          controller.close();
        },
      });
      const request = new Request(`${BASE_URL}/v1/observation/authz-probe`, {
        method: "POST",
        headers: { "content-type": "application/json", ...bearer(w.token) },
        body: stream,
        duplex: "half",
      } as RequestInit);
      const pending = w.h.app.request(request);
      // 認証・認可の非同期処理が進んで本文の読み取りで待つまで進める。
      await new Promise((resolve) => setTimeout(resolve, 10));
      mutate();
      release();
      return pending;
    };

    const expires = await delayed(() => { w.observation.expiresAt = Date.now() - 1; });
    expect(expires.status).toBe(403);
    expect(await expires.json()).toMatchObject({ error: expect.stringContaining("expired") });
    w.observation.expiresAt = Date.now() + 60_000;

    const disabled = await delayed(() => { w.observation.enabled = false; });
    expect(disabled.status).toBe(403);
    expect(await disabled.json()).toMatchObject({ error: expect.stringContaining("disabled") });
    w.observation.enabled = true;

    expect(engine.received).toHaveLength(0);
    expect((await postJson(w.h, "/v1/observation/authz-probe", w.token, {
      check: true, warehouse_id: w.whId,
    })).status).toBe(200);
  });
});
