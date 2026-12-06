// 最初の管理者と管理者の復旧（段階1Aの1A-01、仕様書 §4.1）。
import { afterEach, describe, expect, it, vi } from "vitest";
import { authIssuer } from "../src/auth/auth";
import { BASE_URL, Harness } from "./harness";
import { type Fetch, signIn } from "./oauth";

const fetchOf = (h: Harness): Fetch => (request) => h.app.request(request);

async function person(h: Harness, name: string) {
  const email = `${name.toLowerCase()}@example.com`;
  const password = `${name} password 1234`;
  const r = await h.auth.api.signUpEmail({ body: { email, password, name } });
  return { id: r.user.id, cookie: await signIn(fetchOf(h), email, password) };
}

const sessionOf = (h: Harness, cookie: string) => h.app.request("/v1/sessions", { method: "POST", headers: { cookie } });

const setup = (h: Harness, cookie: string, token: string, name: string) =>
  h.app.request("/v1/setup", { method: "POST", headers: { cookie }, body: JSON.stringify({ token, name }) });

async function tokenOf(res: Response): Promise<string> {
  expect(res.status).toBe(201);
  return ((await res.json()) as { token: string }).token;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("最初の管理者", () => {
  it("設定した外部IDの人だけが管理者になる（空のアカウントに2人が同時に初めてログインしても）", async () => {
    const h = new Harness();
    const owner = await person(h, "Owner");
    const other = await person(h, "Other");
    h.configureFirstAdmin({ issuer: authIssuer(BASE_URL), subject: owner.id });
    const [a, b] = await Promise.all([sessionOf(h, other.cookie), sessionOf(h, owner.cookie)]);
    expect(a.status).toBe(202);
    expect(b.status).toBe(201);
    expect(((await b.json()) as { session: unknown }).session).toMatchObject({ user: "ADMIN", role: "ACCOUNTADMIN" });
    // 記録の最初は、設定した外部IDの管理者を置く bootstrap。
    expect(h.log.entries[0]).toMatchObject({ type: "bootstrap", setup_credential: false, admin_subject: owner.id });
  });
});

describe("管理者の復旧", () => {
  it("資格情報は一度だけ使え、新しい資格情報で管理者を復旧でき、記録に残る", async () => {
    const h = new Harness({ setupCredential: true, setupToken: "first-token-0123456789" });
    const owner = await person(h, "Owner");
    const rescuer = await person(h, "Rescuer");
    const first = await setup(h, owner.cookie, "first-token-0123456789", "OWNER");
    expect(first.status).toBe(201);
    expect(await first.json()).toEqual({ admin: "OWNER", recovered: false });
    // 同じ資格情報は、もう使えない（復旧にも）。
    expect((await setup(h, rescuer.cookie, "first-token-0123456789", "RESCUER")).status).toBe(409);

    // 管理者を失った（OWNER を無効にした）状態を作るには2人目が要るので、先に復旧の経路で RESCUER を足す。
    // デプロイの所有者が資格情報を変える → 新しい資格情報は使える（復旧）。
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    h.rotateSetupToken("second-token-0123456789");
    const rescue = await setup(h, rescuer.cookie, "second-token-0123456789", "RESCUER");
    expect(rescue.status).toBe(201);
    expect(await rescue.json()).toEqual({ admin: "RESCUER", recovered: true });
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('"event":"admin_recovered"'));
    const rescuerToken = await tokenOf(await sessionOf(h, rescuer.cookie));
    expect((await h.sql(rescuerToken, "USE ROLE ACCOUNTADMIN")).status).toBe(200);

    // RESCUER が OWNER を無効にした。OWNER はログインできない。
    expect((await h.sql(rescuerToken, "ALTER USER OWNER SET DISABLED = TRUE")).status).toBe(200);
    expect((await sessionOf(h, owner.cookie)).status).toBe(403);
    // 最後の管理者（RESCUER）は自分を無効にできない。
    const last = await h.sql(rescuerToken, "ALTER USER RESCUER SET DISABLED = TRUE");
    expect(last.status).toBe(409);
    expect(((await last.json()) as { code: string }).code).toBe("LAST_ACCOUNTADMIN");

    // 次の資格情報で、OWNER が自分の名前で戻る（有効にし、ACCOUNTADMINを付け直す）。別の名前では戻れない。
    h.rotateSetupToken("third-token-0123456789");
    expect((await setup(h, owner.cookie, "third-token-0123456789", "SOMEONE")).status).toBe(409);
    const back = await setup(h, owner.cookie, "third-token-0123456789", "OWNER");
    expect(await back.json()).toEqual({ admin: "OWNER", recovered: true });
    const ownerSession = await sessionOf(h, owner.cookie);
    expect(((await ownerSession.json()) as { session: unknown }).session).toMatchObject({ user: "OWNER", role: "ACCOUNTADMIN" });

    // 記録（監査の記録）には、資格情報そのものではなく要約を残す。記録から作り直しても同じ状態になる。
    const setups = h.log.entries.filter((e) => e.type === "complete_setup");
    expect(setups).toHaveLength(3);
    for (const e of setups) expect(e).toMatchObject({ credential: expect.stringMatching(/^[0-9a-f]{64}$/) });
    expect(JSON.stringify(h.log.entries)).not.toContain("token-0123456789");
    h.restartAccount();
    expect((await setup(h, rescuer.cookie, "third-token-0123456789", "RESCUER")).status).toBe(409);
  });
});
