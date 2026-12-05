// OIDCの利用者の外部ID（段階1Aの1A-01）。IdPとの往復は契約テスト（tests/contracts/oidc.test.ts）で確かめる。
import { DatabaseSync } from "node:sqlite";
import { describe, expect, it } from "vitest";
import { OidcIdentityError, authIssuer, createAuth, externalIdOf, oidcFromEnv } from "../src/auth/auth";
import { AUTH_SCHEMA_SQL, AUTH_SECRET, BASE_URL } from "./harness";

const ISSUER = "http://127.0.0.1:9";

function idToken(claims: Record<string, unknown>): string {
  const part = (v: unknown) => Buffer.from(JSON.stringify(v)).toString("base64url");
  return `${part({ alg: "none" })}.${part(claims)}.`;
}

async function setup() {
  const db = new DatabaseSync(":memory:");
  db.exec(AUTH_SCHEMA_SQL);
  // 発行者には届かない（ディスカバリに失敗し、ログインの入口は使えない）。保存済みのアカウントの読み替えだけを見る。
  const auth = createAuth({ database: db, baseURL: BASE_URL, secret: AUTH_SECRET, allowSignUp: true, oidc: { issuer: ISSUER, clientId: "c" } });
  const ctx = await auth.$context;
  const user = async (email: string) => (await ctx.internalAdapter.createUser({ email, name: email, emailVerified: false }, { method: "email-password" })).id;
  const link = (userId: string, sub: string, iss: string | null) =>
    ctx.internalAdapter.createAccount({ userId, providerId: "oidc", accountId: sub, ...(iss === null ? {} : { idToken: idToken({ iss, sub }) }) });
  return { auth, user, link };
}

describe("OIDCの利用者の外部ID", () => {
  it("OIDCでログインした人は IdP の (iss, sub)、それ以外はエッジの発行者と利用者のID", async () => {
    const { auth, user, link } = await setup();
    const alice = await user("alice@oidc.invalid");
    await link(alice, "sub-alice", ISSUER);
    expect(await externalIdOf(auth, alice)).toEqual({ issuer: ISSUER, subject: "sub-alice" });
    const bob = await user("bob@example.com");
    expect(await externalIdOf(auth, bob)).toEqual({ issuer: authIssuer(BASE_URL), subject: bob });
  });

  it("保存したIDトークンの発行者が設定と違う（IdPの設定が変わった）か、IDトークンがなければ拒む", async () => {
    const { auth, user, link } = await setup();
    const carol = await user("carol@oidc.invalid");
    await link(carol, "sub-carol", "http://other.example");
    await expect(externalIdOf(auth, carol)).rejects.toBeInstanceOf(OidcIdentityError);
    const dave = await user("dave@oidc.invalid");
    await link(dave, "sub-dave", null);
    await expect(externalIdOf(auth, dave)).rejects.toBeInstanceOf(OidcIdentityError);
  });

  it("環境変数: 発行者がなければ無し、クライアントIDがなければ起動しない", () => {
    expect(oidcFromEnv({})).toBeUndefined();
    expect(oidcFromEnv({ OIDC_ISSUER: ISSUER, OIDC_CLIENT_ID: "c" })).toEqual({ issuer: ISSUER, clientId: "c" });
    expect(oidcFromEnv({ OIDC_ISSUER: ISSUER, OIDC_CLIENT_ID: "c", OIDC_CLIENT_SECRET: "s" })).toEqual({ issuer: ISSUER, clientId: "c", clientSecret: "s" });
    expect(() => oidcFromEnv({ OIDC_ISSUER: ISSUER })).toThrow(/OIDC_CLIENT_ID/);
    expect(() => oidcFromEnv({ OIDC_ISSUER: "not a url", OIDC_CLIENT_ID: "c" })).toThrow();
  });
});
