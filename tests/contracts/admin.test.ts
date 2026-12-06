// 管理者を0人にしない規則と管理者の復旧の契約テスト（段階1Aの1A-01）。Workers版とネイティブ版のエッジに同じ手順を
// 流す（scripts/contracts.sh）。
//
//   SHIROKUMA_CONTRACT_URL=http://localhost:8799 SHIROKUMA_CONTRACT_SETUP_TOKEN=<エッジの SETUP_TOKEN> \
//     pnpm --filter @shirokumalh/contracts test
//
// 前提: エッジは開発用の設定（ALLOW_SIGNUP=1、ALLOW_DEV_SESSIONS=1、FIRST_ADMIN=dev）で、ADMIN がログインできる唯一の
// ACCOUNTADMIN であること。資格情報は一度だけ使えるので、エッジごとに新しい SETUP_TOKEN を与える。資格情報がなければ
// 飛ばす（本番の契約テスト、scripts/contracts-prod.sh では流さない）。
// SHIROKUMA_CONTRACT_ADMIN_OUT を与えると、手順ごとの結果をJSONで書く。
import { writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const BASE = process.env.SHIROKUMA_CONTRACT_URL;
const TOKEN = process.env.SHIROKUMA_CONTRACT_SETUP_TOKEN;
const OUT = process.env.SHIROKUMA_CONTRACT_ADMIN_OUT;
const RUN = Date.now().toString(36).toUpperCase();

interface Step {
  step: string;
  status: number;
  code?: string;
  recovered?: boolean;
}

const transcript: Step[] = [];

async function post(path: string, body: unknown, headers: Record<string, string> = {}): Promise<Response> {
  return fetch(`${BASE}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: BASE ?? "", ...headers },
    body: JSON.stringify(body),
  });
}

async function sql(token: string, step: string, text: string): Promise<Step> {
  const res = await post("/v1/sql", { sql: text }, { authorization: `Bearer ${token}` });
  const body = (await res.json().catch(() => ({}))) as { code?: string };
  const s: Step = body.code === undefined ? { step, status: res.status } : { step, status: res.status, code: body.code };
  transcript.push(s);
  return s;
}

async function signUp(name: string): Promise<string> {
  const email = `${name.toLowerCase()}@example.com`;
  const password = "contract test password";
  expect((await post("/api/auth/sign-up/email", { email, password, name })).status).toBe(200);
  const res = await post("/api/auth/sign-in/email", { email, password });
  expect(res.status).toBe(200);
  return res.headers.getSetCookie().map((c) => c.split(";")[0]).join("; ");
}

async function setup(step: string, cookie: string, token: string, name: string): Promise<Step> {
  const res = await post("/v1/setup", { token, name }, { cookie });
  const body = (await res.json().catch(() => ({}))) as { recovered?: boolean };
  const s: Step = { step, status: res.status };
  if (body.recovered !== undefined) s.recovered = body.recovered;
  transcript.push(s);
  return s;
}

async function openSession(step: string, cookie: string) {
  const res = await fetch(`${BASE}/v1/sessions`, { method: "POST", headers: { cookie, origin: BASE ?? "" } });
  const body = (await res.json().catch(() => ({}))) as { token?: string; session?: Record<string, unknown> };
  transcript.push({ step, status: res.status });
  return { status: res.status, ...body };
}

describe.skipIf(BASE === undefined || TOKEN === undefined)("最初の管理者と管理者の復旧（1A-01）", () => {
  it("最後の管理者は外せず、新しい資格情報で管理者を復旧できる", { timeout: 120_000 }, async () => {
    const adminRes = await post("/v1/sessions", { user: "ADMIN" });
    expect(adminRes.status).toBe(201);
    const admin = ((await adminRes.json()) as { token: string }).token;
    expect((await sql(admin, "use role", "USE ROLE ACCOUNTADMIN")).status).toBe(200);

    // ADMIN はログインできる唯一のACCOUNTADMIN。外す・無効にする・消す文は、すべて拒否する。
    for (const [step, text] of [
      ["revoke the last admin", "REVOKE ROLE ACCOUNTADMIN FROM USER ADMIN"],
      ["disable the last admin", "ALTER USER ADMIN SET DISABLED = TRUE"],
      ["drop the last admin", "DROP USER ADMIN"],
      ["reassign the last admin", "ALTER USER ADMIN SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'someone-else')"],
    ] as const) {
      expect(await sql(admin, step, text)).toMatchObject({ status: 409, code: "LAST_ACCOUNTADMIN" });
    }
    expect(await sql(admin, "drop unknown user", `DROP USER NOBODY_${RUN}`)).toMatchObject({ status: 404 });
    expect((await sql(admin, "drop unknown user if exists", `DROP USER IF EXISTS NOBODY_${RUN}`)).status).toBe(200);

    // デプロイの所有者の資格情報（SETUP_TOKEN）で、管理者を復旧する。誤った資格情報は断る。
    const name = `RESCUE_${RUN}`;
    const rescuer = await signUp(name);
    expect((await setup("setup with a wrong credential", rescuer, `${TOKEN}-wrong`, name)).status).toBe(403);
    expect(await setup("recover an admin", rescuer, TOKEN ?? "", name)).toMatchObject({ status: 201, recovered: true });
    // 同じ資格情報は二度と使えない。
    const other = await signUp(`OTHER_${RUN}`);
    expect((await setup("reuse the credential", other, TOKEN ?? "", `OTHER_${RUN}`)).status).toBe(409);
    const rescued = await openSession("rescued admin session", rescuer);
    expect(rescued.status).toBe(201);
    expect(rescued.session).toMatchObject({ user: name, role: "ACCOUNTADMIN" });

    // 管理者が2人なら、片方を無効にし、外部IDを付け替え、消せる（後片付けで、ADMIN が唯一の管理者に戻る）。
    expect((await sql(admin, "disable the second admin", `ALTER USER ${name} SET DISABLED = TRUE`)).status).toBe(200);
    expect((await openSession("disabled admin session", rescuer)).status).toBe(403);
    expect((await sql(admin, "enable the second admin", `ALTER USER ${name} SET DISABLED = FALSE`)).status).toBe(200);
    // 外部IDを付け替えると、前の外部IDの人の開いていたセッションは終わり、そのログインは登録待ちになる。
    expect(
      (await sql(admin, "reassign the second admin", `ALTER USER ${name} SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'rescue-${RUN.toLowerCase()}')`)).status,
    ).toBe(200);
    expect(await sql(rescued.token ?? "", "old session after reassignment", "SHOW OPERATIONS")).toMatchObject({ status: 404 });
    expect((await openSession("old login after reassignment", rescuer)).status).toBe(202);
    expect((await sql(admin, "drop the second admin", `DROP USER ${name}`)).status).toBe(200);
    expect(await sql(admin, "the last admin again", "DROP USER ADMIN")).toMatchObject({ status: 409, code: "LAST_ACCOUNTADMIN" });

    if (OUT !== undefined) writeFileSync(OUT, `${JSON.stringify(transcript, null, 2)}\n`);
  });
});
