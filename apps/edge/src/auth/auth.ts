// 認証（段階0の計画08）。Better Auth 1.7 を、MCPのためのOAuth 2.1の認可サーバー兼保護リソースとして使う。
//
// - ログイン: 段階0はメールとパスワード（`emailAndPassword`）。SSO（OIDC）は段階1で足す。
// - OAuth: `@better-auth/mcp` の `mcp()`（中身は `@better-auth/oauth-provider`）。アクセストークンは
//   `jwt()` の鍵で署名したJWTで、audienceはMCPの保護リソース（`resource`）に固定される。
// - スコープ: `sql:read`・`sql:write`・`sql:admin`・`sql:egress` が文の能力（仕様書 §9）に対応する。
//   文の必要な能力がトークンのスコープにすべて含まれなければ拒否する（scopes.ts）。
// - 保存先: CloudflareではD1、NodeではSQLite（`node:sqlite`）。どちらもBetter AuthのSQLiteの方言で扱う。
//   DPoPの使用済みの記録は、`requireMcpAuth` の既定どおり同じ認証DBに置く（強整合。メモリには置かない）。
// - クライアントの登録: MCPのクライアントは動的に登録する（DCR。`allowUnauthenticatedClientRegistration`）。
//   登録したクライアントはMCPの保護リソースに結び付き、PKCE（S256）が必須。
import { mcp } from "@better-auth/mcp";
import { betterAuth } from "better-auth";
import { jwt } from "better-auth/plugins";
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

export function createAuth(config: AuthConfig) {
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
    plugins: [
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

export type Auth = ReturnType<typeof createAuth>;
