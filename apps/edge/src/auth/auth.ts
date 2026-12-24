// 認証（段階0の計画08）。Better Auth 1.7 を、MCPのためのOAuth 2.1の認可サーバー兼保護リソースとして使う。
//
// - ログイン: メールとパスワード（`emailAndPassword`）と、汎用のOIDC（段階1Aの1A-01。`genericOAuth`、発行者と
//   クライアントIDは設定で与える）。OIDCでログインした人の外部IDは、IdPの `(iss, sub)` の組（仕様書 §4.1）。
//   メールの一致でのアカウントの結び付けはしない（`accountLinking` を切り、OIDCの利用者のメールは `(iss, sub)` から
//   作る、届かない宛先にする）。
// - OAuth: `@better-auth/mcp` の `mcp()`（中身は `@better-auth/oauth-provider`）。アクセストークンは
//   `jwt()` の鍵で署名したJWTで、audienceはMCPの保護リソース（`resource`）に固定される。
// - スコープ: `sql:read`・`sql:write`・`sql:admin`・`sql:egress` が文の能力（仕様書 §9）に対応する。
//   文の必要な能力がトークンのスコープにすべて含まれなければ拒否する（scopes.ts）。
//   認可要求でscopeを省略した場合はsql:readだけを既定にし、登録scope全体へはフォールバックしない。
// - 保存先: CloudflareではD1、NodeではSQLite（`node:sqlite`）。どちらもBetter AuthのSQLiteの方言で扱う。
//   DPoPの使用済みの記録は、`requireMcpAuth` の既定どおり同じ認証DBに置く（強整合。メモリには置かない）。
// - クライアントの登録: MCPのクライアントは動的に登録する（DCR。`allowUnauthenticatedClientRegistration`）。
//   登録したクライアントはMCPの保護リソースに結び付き、PKCE（S256）が必須。
import { mcp } from "@better-auth/mcp";
import { betterAuth } from "better-auth";
import { createAuthMiddleware } from "better-auth/api";
import { genericOAuth, jwt } from "better-auth/plugins";
import { SQL_SCOPES } from "./scopes";

/** Better Authに渡す保存先（D1のバインディングか、node:sqlite の DatabaseSync）。 */
export type AuthDatabase = object;

export interface AuthConfig {
  database: AuthDatabase;
  /** 公開のURL（`https://edge.example.com`。ローカルでは `http://localhost:8799`）。発行者（iss）になる。 */
  baseURL: string;
  /** Better Authの秘密（Workersでは `wrangler secret put BETTER_AUTH_SECRET`）。 */
  secret: string;
  /** 新しい利用者のメールとパスワードでの登録を許すか（段階0の開発用。本番はSSO）。 */
  allowSignUp: boolean;
  /** アクセストークンの有効期間（秒）。テストで短くする。 */
  accessTokenExpiresIn?: number;
  /** 保護リソースの識別子（既定は `<baseURL>/mcp`。テストで別のaudienceのトークンを作るときに変える）。 */
  resource?: string;
  /** 汎用のOIDCのIdP（なければOIDCでのログインはできない）。 */
  oidc?: OidcConfig;
}

export interface OidcConfig {
  /** 発行者（`iss`）。`<issuer>/.well-known/openid-configuration` の `issuer` と一致しなければならない。 */
  issuer: string;
  clientId: string;
  /** 公開クライアント（PKCEだけ）なら与えない。 */
  clientSecret?: string;
}

/** 環境変数（`OIDC_ISSUER`・`OIDC_CLIENT_ID`・`OIDC_CLIENT_SECRET`）からIdPの設定を作る。発行者がなければ無し。 */
export function oidcFromEnv(env: {
  OIDC_ISSUER?: string | undefined;
  OIDC_CLIENT_ID?: string | undefined;
  OIDC_CLIENT_SECRET?: string | undefined;
}): OidcConfig | undefined {
  const issuer = env.OIDC_ISSUER ?? "";
  if (issuer === "") return undefined;
  const clientId = env.OIDC_CLIENT_ID ?? "";
  if (clientId === "") throw new Error("OIDC_CLIENT_ID must be set with OIDC_ISSUER");
  new URL(issuer); // 発行者はURL
  return { issuer, clientId, ...(env.OIDC_CLIENT_SECRET ? { clientSecret: env.OIDC_CLIENT_SECRET } : {}) };
}

/** OIDCのIdPのプロバイダーID（`POST /api/auth/sign-in/oauth2` の `providerId`）。 */
export const OIDC_PROVIDER_ID = "oidc";

/** 外部ID（仕様書 §4.1）。 */
export interface ExternalId {
  issuer: string;
  subject: string;
}

/** 認証の経路の接頭辞。 */
export const AUTH_BASE_PATH = "/api/auth";

/** MCPの入口のパス。 */
export const MCP_PATH = "/mcp";

/** MCPの保護リソースの識別子（RFC 8707・RFC 9728。アクセストークンのaudience）。 */
export function mcpResource(baseURL: string): string {
  return new URL(MCP_PATH, baseURL).toString();
}

/** 外部ID（`(iss, sub)`。仕様書 §4.1）の発行者。 */
export function authIssuer(baseURL: string): string {
  return new URL(AUTH_BASE_PATH, baseURL).toString();
}

/** OIDCの利用者のメール（Better Authの利用者に要る。`(iss, sub)` ごとに違い、届かない宛先）。 */
async function oidcEmail(issuer: string, subject: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`${issuer}\n${subject}`));
  const hex = [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 32)}@oidc.invalid`;
}

/** JWTの本体（署名は確かめない。ログインの時に Better Auth が確かめて保存したものだけを読む）。 */
function jwtClaims(token: string): Record<string, unknown> | null {
  const part = token.split(".")[1];
  if (part === undefined) return null;
  try {
    const b64 = part.replaceAll("-", "+").replaceAll("_", "/");
    const json = new TextDecoder().decode(Uint8Array.from(atob(b64), (ch) => ch.charCodeAt(0)));
    const v = JSON.parse(json) as unknown;
    return typeof v === "object" && v !== null ? (v as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

const configs = new WeakMap<object, AuthConfig>();

/**
 * Better Authの利用者の外部ID。OIDCでログインした人は IdP の `(iss, sub)`（`iss` はログインの時に検証して保存した
 * IDトークンのもの。設定の発行者と違えば拒む）。それ以外（メールとパスワード）は `(<baseURL>/api/auth, 利用者のID)`。
 */
export async function externalIdOf(auth: Auth, userId: string): Promise<ExternalId> {
  const config = configs.get(auth);
  if (config === undefined) throw new Error("unknown auth instance");
  const accounts = await (await auth.$context).internalAdapter.findAccounts(userId);
  const oidc = accounts.find((a) => a.providerId === OIDC_PROVIDER_ID);
  if (oidc === undefined) return { issuer: authIssuer(config.baseURL), subject: userId };
  const iss = oidc.idToken ? jwtClaims(oidc.idToken)?.iss : undefined;
  if (config.oidc === undefined || typeof iss !== "string" || iss !== config.oidc.issuer) {
    throw new OidcIdentityError("the OIDC sign-in does not match the configured issuer; sign in again");
  }
  return { issuer: iss, subject: oidc.accountId };
}

/** OIDCの利用者の外部IDが決められない（IdPの設定が変わった、など）。 */
export class OidcIdentityError extends Error {}

export function createAuth(config: AuthConfig) {
  const auth = buildAuth(config);
  configs.set(auth, config);
  return auth;
}

function buildAuth(config: AuthConfig) {
  const oidc = config.oidc;
  return betterAuth({
    baseURL: config.baseURL,
    basePath: AUTH_BASE_PATH,
    secret: config.secret,
    // D1 / node:sqlite（Kyselyの方言はBetter Authが判別する）
    database: config.database as never,
    emailAndPassword: { enabled: true, disableSignUp: !config.allowSignUp },
    // OAuthのトークンの発行は oauth2/token を使う（JWTプラグインの /token は使わない。@better-auth/mcp の推奨）。
    disabledPaths: ["/token"],
    telemetry: { enabled: false },
    // 外部IDは `(iss, sub)`。メールが同じでも別の人として扱う。
    account: { accountLinking: { enabled: false } },
    hooks: {
      before: createAuthMiddleware(async (ctx) => {
        if (ctx.path !== "/oauth2/authorize") return;
        // scopeを省略した認可要求を、登録済みクライアントの全scopeへフォールバックさせない。
        // MCPの入口に必要なsql:readだけを既定にし、明示したscopeは従来どおり検証・同意させる。
        const settings = (ctx as { authorizeSettings?: { isAuthorize?: boolean } }).authorizeSettings ?? { isAuthorize: true };
        const fromBody = ctx.method === "POST" && settings.isAuthorize === true;
        const source = fromBody ? ctx.body : ctx.query;
        if (typeof source !== "object" || source === null || Array.isArray(source)) return;
        const params = source as Record<string, unknown>;
        if (params.scope !== undefined) return;
        const scoped = { ...params, scope: "sql:read" };
        return { context: fromBody ? { body: scoped } : { query: scoped } };
      }),
    },
    plugins: [
      ...(oidc === undefined
        ? []
        : [
            genericOAuth({
              config: [
                {
                  providerId: OIDC_PROVIDER_ID,
                  discoveryUrl: new URL(".well-known/openid-configuration", oidc.issuer.replace(/\/?$/, "/")).toString(),
                  requireIdTokenVerification: true,
                  clientId: oidc.clientId,
                  ...(oidc.clientSecret ? { clientSecret: oidc.clientSecret } : {}),
                  scopes: ["openid", "profile", "email"],
                  pkce: true,
                  mapProfileToUser: async (profile) => ({
                    email: await oidcEmail(oidc.issuer, String(profile.sub ?? profile.id)),
                    emailVerified: false,
                    name: typeof profile.name === "string" ? profile.name : String(profile.sub ?? profile.id),
                  }),
                },
              ],
            }),
          ]),
      jwt({ disableSettingJwtHeader: true, jwt: { issuer: authIssuer(config.baseURL) } }),
      mcp({
        resource: config.resource ?? mcpResource(config.baseURL),
        loginPage: "/login",
        consentPage: "/consent",
        scopes: ["openid", "profile", "email", "offline_access", ...SQL_SCOPES],
        allowDynamicClientRegistration: true,
        allowUnauthenticatedClientRegistration: true,
        clientRegistrationDefaultApplicationType: "infer",
        ...(config.accessTokenExpiresIn === undefined ? {} : { accessTokenExpiresIn: config.accessTokenExpiresIn }),
      }),
    ],
  });
}

export type Auth = ReturnType<typeof buildAuth>;
