// OIDCでのログインの契約テスト（段階1Aの1A-01）。手元の試験用のOIDCの発行者（oidc-issuer.mjs）で、Workers版と
// ネイティブ版のエッジに同じ手順を流す（scripts/contracts.sh）。
//
//   SHIROKUMA_CONTRACT_URL=http://localhost:8799 SHIROKUMA_CONTRACT_OIDC_ISSUER=http://localhost:18090 \
//     pnpm --filter @shirokumalh/contracts test
//
// 前提: エッジは開発用の設定（ALLOW_SIGNUP=1、ALLOW_DEV_SESSIONS=1、FIRST_ADMIN=dev）で、`OIDC_ISSUER` に同じ発行者を
// 与えていること。発行者がなければ飛ばす（本番の契約テスト、scripts/contracts-prod.sh では流さない）。
// SHIROKUMA_CONTRACT_OIDC_OUT を与えると、手順ごとの結果をJSONで書く。
import { writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const BASE = process.env.SHIROKUMA_CONTRACT_URL;
const ISSUER = process.env.SHIROKUMA_CONTRACT_OIDC_ISSUER;
const OUT = process.env.SHIROKUMA_CONTRACT_OIDC_OUT;
const RUN = Date.now().toString(36).toUpperCase();

interface Step {
  step: string;
  status: number;
  code?: string;
  rows?: unknown[][];
}

const transcript: Step[] = [];

function record(step: string, status: number, extra: Omit<Step, "step" | "status"> = {}): void {
  transcript.push({ step, status, ...extra });
}

/** Set-Cookie を、次の要求の Cookie にまとめる（同じ名前は後のものを使う）。 */
function mergeCookies(cookie: string, res: Response): string {
  const jar = new Map(cookie.split("; ").filter((c) => c !== "").map((c) => [c.split("=")[0]!, c] as const));
  for (const set of res.headers.getSetCookie()) {
    const pair = set.split(";")[0]!;
    jar.set(pair.split("=")[0]!, pair);
  }
  return [...jar.values()].join("; ");
}

async function post(path: string, body: unknown, headers: Record<string, string> = {}): Promise<Response> {
  return fetch(`${BASE}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: BASE ?? "", ...headers },
    body: JSON.stringify(body),
  });
}

async function sql(token: string, step: string, text: string): Promise<{ status: number; code?: string; rows?: unknown[][] }> {
  const res = await post("/v1/sql", { sql: text }, { authorization: `Bearer ${token}` });
  const body = (await res.json().catch(() => ({}))) as { code?: string; rows?: unknown[][] };
  record(step, res.status, body.code === undefined ? {} : { code: body.code });
  return { status: res.status, ...body };
}

/**
 * IdPでログインし、Better Authのセッションのクッキーを返す。ブラウザの代わりに、リダイレクトを1つずつたどる:
 * エッジの sign-in → IdPの認可（`login_hint` の主体で即座に許可）→ エッジのコールバック。
 */
async function oidcSignIn(step: string, subject: string): Promise<string> {
  const start = await post("/api/auth/sign-in/social", { provider: "oidc", callbackURL: "/", loginHint: subject });
  record(`${step}: sign-in`, start.status);
  expect(start.status).toBe(200);
  const { url } = (await start.json()) as { url: string };
  expect(url.startsWith(`${ISSUER}/authorize?`)).toBe(true);
  let cookie = mergeCookies("", start);

  const authorize = await fetch(url, { redirect: "manual" });
  record(`${step}: authorize`, authorize.status);
  expect(authorize.status).toBe(302);
  const callback = authorize.headers.get("location") ?? "";
  expect(callback.startsWith(`${BASE}/api/auth/callback/oidc?`)).toBe(true);

  const done = await fetch(callback, { redirect: "manual", headers: { cookie } });
  record(`${step}: callback`, done.status);
  expect(done.status).toBe(302);
  expect(done.headers.get("location") ?? "").not.toContain("error");
  cookie = mergeCookies(cookie, done);
  return cookie;
}

async function openSession(step: string, cookie: string) {
  const res = await fetch(`${BASE}/v1/sessions`, { method: "POST", headers: { cookie, origin: BASE ?? "" } });
  const body = (await res.json().catch(() => ({}))) as {
    token?: string;
    session?: Record<string, unknown>;
    registration?: string;
  };
  record(step, res.status);
  return { status: res.status, ...body };
}

describe.skipIf(BASE === undefined || ISSUER === undefined)("OIDCでのログイン（1A-01）", () => {
  it("IdPの (iss, sub) で登録待ち → 結び付け → ログイン", { timeout: 120_000 }, async () => {
    const subject = `sub-${RUN.toLowerCase()}`;
    const name = `O${RUN}`;

    // IdPが返すメールと同じメールで、先にメールとパスワードの利用者を作っておく。メールの一致では結び付けない
    // （OIDCの利用者は、IdPの (iss, sub) の別の人になる）。
    const squatter = await post("/api/auth/sign-up/email", {
      email: `${subject}@oidc.example`,
      password: "contract test password",
      name: "Squatter",
    });
    record("password user with the IdP's email", squatter.status);
    expect(squatter.status).toBe(200);

    const adminRes = await post("/v1/sessions", { user: "ADMIN" });
    expect(adminRes.status).toBe(201);
    const admin = ((await adminRes.json()) as { token: string }).token;
    expect((await sql(admin, "use role", "USE ROLE ACCOUNTADMIN")).status).toBe(200);

    // 1回目: 利用者がいないので登録待ち。外部IDは IdP の発行者と sub。
    const cookie = await oidcSignIn("first sign-in", subject);
    const pending = await openSession("first session", cookie);
    expect(pending.status).toBe(202);
    const registration = pending.registration ?? "";
    expect(registration).toMatch(/^[0-9a-f]{32}$/);

    const regs = await sql(admin, "show registrations", "SHOW REGISTRATIONS");
    expect(regs.status).toBe(200);
    const row = regs.rows?.find((r) => r[0] === registration);
    expect(row?.slice(1, 4)).toEqual([`User ${subject}`, ISSUER, subject]);

    expect((await sql(admin, "create user from registration", `CREATE USER ${name} FROM REGISTRATION '${registration}'`)).status).toBe(200);

    // 結び付けた後: 同じBetter Authのセッションでも、IdPでログインし直しても、同じ利用者のセッションになる。
    const opened = await openSession("session after link", cookie);
    expect(opened.status).toBe(201);
    expect(opened.session).toMatchObject({ user: name });
    const again = await openSession("session after second sign-in", await oidcSignIn("second sign-in", subject));
    expect(again.status).toBe(201);
    expect(again.session).toMatchObject({ user: name });
    expect((await sql(opened.token ?? "", "user runs SQL", "SHOW PARAMETERS")).status).toBe(200);

    // 別の sub は別の人（登録待ち）。
    const other = await openSession("other subject", await oidcSignIn("other sign-in", `${subject}-other`));
    expect(other.status).toBe(202);
    expect(other.registration).not.toBe(registration);

    // IdPの許可のない（でたらめな）コールバックは、セッションを作らない。
    const forged = await fetch(`${BASE}/api/auth/callback/oidc?code=forged&state=forged`, { redirect: "manual" });
    record("forged callback", forged.status);
    expect(forged.headers.getSetCookie().some((c) => c.startsWith("better-auth.session_token="))).toBe(false);

    if (OUT !== undefined) writeFileSync(OUT, `${JSON.stringify(transcript, null, 2)}\n`);
  });
});
