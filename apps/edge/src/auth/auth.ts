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
import { verifyOAuthQueryParams } from "@better-auth/oauth-provider";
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

/** ログインの画面に出す方法。OIDCのIdPが設定された配備はOIDC専用、なければ既存のメールとパスワード。 */
export interface LoginMethods {
  oidc: boolean;
  emailPassword: boolean;
}

export function loginMethods(auth: Auth): LoginMethods {
  const config = configOf(auth);
  return { oidc: config.oidc !== undefined, emailPassword: config.oidc === undefined };
}

function configOf(auth: Auth): AuthConfig {
  const config = configs.get(auth);
  if (config === undefined) throw new Error("unknown auth instance");
  return config;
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

/** 認証の発行者（`<baseURL>/api/auth`）。認証インスタンスから引く。 */
export function authIssuerOf(auth: Auth): string {
  return authIssuer(configOf(auth).baseURL);
}

/** サインインの方法。同意画面では、実際に結び付いたアカウントから決める。 */
export interface LoginIdentity {
  method: "email" | "oidc";
  email?: string;
  issuer?: string;
  subject?: string;
}

/** 同意画面に出す、検証済みの登録クライアントと認証済みの利用者の情報。 */
export interface ConsentDetails {
  /** 自己登録されたアプリ名。登録がなければ null（クライアントIDを名前として扱わない）。 */
  appName: string | null;
  clientId: string;
  /** 署名済みの認可要求で指定された resource。省略時は空。 */
  requestedResources: string[];
  /** resource 省略時にこの構成の既定audienceとして実際に発行される保護リソース。確認できなければ null。 */
  defaultAudience: string | null;
  /** 登録済みの候補 resource。要求先ではないため requestedResources と区別する。 */
  candidateResources: string[];
  scopes: string[];
  identity: LoginIdentity;
}

const OAUTH_SCOPES: readonly string[] = ["openid", "profile", "email", "offline_access", ...SQL_SCOPES];

interface ConsentAdapter {
  findOne(input: { model: string; where: { field: string; value: unknown }[] }): Promise<Record<string, unknown> | null>;
  findMany(input: { model: string; where: { field: string; value: unknown }[] }): Promise<Record<string, unknown>[]>;
}

function stringList(value: unknown): string[] | null {
  if (Array.isArray(value)) return value.filter((item): item is string => typeof item === "string");
  if (typeof value === "string") {
    try {
      const parsed: unknown = JSON.parse(value);
      if (Array.isArray(parsed)) return parsed.filter((item): item is string => typeof item === "string");
    } catch {
      return null;
    }
  }
  return null;
}

function isLoopbackHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return host === "localhost" || host === "[::1]" || /^127(?:\.\d{1,3}){3}$/.test(host);
}

/** 登録済み転送先との照合。非Webクライアントのループバックhttpはポートだけを変えられる。 */
function stripLoopbackPort(raw: string): string | null {
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" || !isLoopbackHost(parsed.hostname)) return null;
  const schemeSeparator = raw.indexOf("://");
  const authorityStart = schemeSeparator + 3;
  const authorityEndOffset = raw.slice(authorityStart).search(/[/?#]/);
  const authorityEnd = authorityEndOffset < 0 ? raw.length : authorityStart + authorityEndOffset;
  const authority = raw.slice(authorityStart, authorityEnd);
  let portStart: number;
  if (authority.startsWith("[")) {
    const closingBracket = authority.indexOf("]");
    if (closingBracket < 0) return null;
    if (authority[closingBracket + 1] !== ":") return raw;
    portStart = closingBracket + 1;
  } else {
    portStart = authority.lastIndexOf(":");
    if (portStart < 0) return raw;
  }
  const port = authority.slice(portStart + 1);
  if (!/^\d*$/.test(port)) return null;
  return `${raw.slice(0, authorityStart + portStart)}${raw.slice(authorityEnd)}`;
}

function registeredRedirectUri(registered: readonly string[], requested: string, isWeb: boolean): boolean {
  let parsed: URL;
  try {
    parsed = new URL(requested);
  } catch {
    return false;
  }
  if (requested.includes("#") || parsed.username !== "" || parsed.password !== "") return false;
  if (parsed.protocol === "http:" && (isWeb || !isLoopbackHost(parsed.hostname))) return false;
  if (registered.includes(requested)) return true;
  if (isWeb) return false;
  const requestedWithoutPort = stripLoopbackPort(requested);
  return requestedWithoutPort !== null &&
    registered.some((candidate) => stripLoopbackPort(candidate) === requestedWithoutPort);
}

async function loginIdentityOf(auth: Auth, user: { id: string; email: string }): Promise<LoginIdentity | null> {
  const config = configOf(auth);
  const accounts = await (await auth.$context).internalAdapter.findAccounts(user.id);
  const oidc = accounts.find((account) => account.providerId === OIDC_PROVIDER_ID);
  if (oidc !== undefined) {
    const iss = oidc.idToken ? jwtClaims(oidc.idToken)?.iss : undefined;
    if (config.oidc === undefined || typeof iss !== "string" || iss !== config.oidc.issuer) return null;
    if (typeof oidc.accountId !== "string" || oidc.accountId === "") return null;
    return { method: "oidc", issuer: iss, subject: oidc.accountId };
  }
  if (typeof user.email !== "string" || user.email === "") return null;
  return { method: "email", email: user.email };
}

/**
 * 同意画面の表示内容を、署名済みの認可要求と認証DBの登録から解決する。
 * クライアントIDは登録と要求で一致させ、名前は登録だけから、resource・scopeは登録に結び付いた
 * 要求だけを使う。URLの追加パラメータや表示名は使わない。resource 省略時は、登録済み候補を
 * 要求先にせず、この構成の既定audience（保護リソース）と候補を分けて返す。
 */
export async function consentDetailsOf(
  auth: Auth,
  user: { id: string; email: string },
  query: URLSearchParams,
): Promise<ConsentDetails | null> {
  const clientId = query.get("client_id");
  const redirectUri = query.get("redirect_uri");
  if (clientId === null || clientId === "" || redirectUri === null) return null;
  const adapter = (await auth.$context).adapter as unknown as ConsentAdapter;
  const client = await adapter.findOne({ model: "oauthClient", where: [{ field: "clientId", value: clientId }] });
  if (client === null || client.disabled === true || client.clientId !== clientId) return null;
  const redirectUris = stringList(client.redirectUris);
  if (redirectUris === null || !registeredRedirectUri(redirectUris, redirectUri, client.applicationType === "web")) {
    return null;
  }
  const scopes = [...new Set((query.get("scope") ?? "").split(" ").filter((scope) => scope !== ""))];
  const allowedScopes = stringList(client.scopes) ?? [...OAUTH_SCOPES];
  if (!scopes.every((scope) => allowedScopes.includes(scope))) return null;
  const links = await adapter.findMany({
    model: "oauthClientResource",
    where: [{ field: "clientId", value: clientId }],
  });
  const linked = [...new Set(links
    .map((link) => link.resourceId)
    .filter((resource): resource is string => typeof resource === "string" && resource !== ""))];
  const candidateResources: string[] = [];
  for (const resource of linked) {
    const row = await adapter.findOne({ model: "oauthResource", where: [{ field: "identifier", value: resource }] });
    if (row !== null && row.disabled !== true) candidateResources.push(resource);
  }
  const requestedResources = [...new Set(query.getAll("resource").filter((resource) => resource !== ""))];
  if (!requestedResources.every((resource) => candidateResources.includes(resource))) return null;
  const config = configOf(auth);
  const configuredAudience = config.resource ?? mcpResource(config.baseURL);
  const defaultAudience = requestedResources.length === 0 && candidateResources.includes(configuredAudience)
    ? configuredAudience
    : null;
  const identity = await loginIdentityOf(auth, user);
  if (identity === null) return null;
  const appName = typeof client.name === "string" && client.name.trim() !== "" ? client.name.trim() : null;
  return { appName, clientId, requestedResources, defaultAudience, candidateResources, scopes, identity };
}

/** 署名付きの認可の問い合わせから、署名の対象になったパラメータだけを取り出す。 */
function signedOAuthQuery(rawQuery: string): string | null {
  const params = new URLSearchParams(rawQuery);
  if (!params.has("sig")) return null;
  const names = new Set(params.getAll("ba_param"));
  if (names.size === 0) return null;
  const signed = new URLSearchParams();
  for (const [key, value] of params) {
    if (key === "sig" || key === "ba_param" || names.has(key)) signed.append(key, value);
  }
  return signed.toString();
}

/**
 * 署名と期限を確かめた認可の問い合わせ。画面や認可のキャンセルで使う。
 * 署名の対象でない付加的なパラメータ（IdPのキャンセル後に付く error など）は除く。
 */
export async function verifiedOAuthQuery(auth: Auth, rawQuery: string): Promise<URLSearchParams | null> {
  const config = configOf(auth);
  const signed = signedOAuthQuery(rawQuery);
  if (signed === null) return null;
  if (!(await verifyOAuthQueryParams(signed, config.secret))) return null;
  return new URLSearchParams(signed);
}

/**
 * Better Authの利用者の外部ID。OIDCでログインした人は IdP の `(iss, sub)`（`iss` はログインの時に検証して保存した
 * IDトークンのもの。設定の発行者と違えば拒む）。それ以外（メールとパスワード）は `(<baseURL>/api/auth, 利用者のID)`。
 */
export async function externalIdOf(auth: Auth, userId: string): Promise<ExternalId> {
  const config = configOf(auth);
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

/**
 * 外部IDが今の認証DBの通常ログイン（メールとパスワード、または設定したOIDC）に結び付いているか。
 * 隔離観測のAPIで、開発用に作った利用者のセッションを利用者として認めないために使う。
 */
export async function isNormalLoginIdentity(auth: Auth, id: ExternalId): Promise<boolean> {
  try {
    const config = configOf(auth);
    const context = await auth.$context;
    let userId: string | null = null;
    if (id.issuer === authIssuer(config.baseURL)) {
      const user = await context.internalAdapter.findUserById(id.subject);
      if (user !== null && user !== undefined) userId = user.id;
    } else if (config.oidc !== undefined && id.issuer === config.oidc.issuer) {
      const adapter = context.adapter as unknown as ConsentAdapter;
      const account = await adapter.findOne({
        model: "account",
        where: [
          { field: "providerId", value: OIDC_PROVIDER_ID },
          { field: "accountId", value: id.subject },
        ],
      });
      if (account !== null && typeof account.userId === "string") userId = account.userId;
    } else {
      return false;
    }
    if (userId === null) return false;
    const user = await context.internalAdapter.findUserById(userId);
    if (user === null || user === undefined) return false;
    const expected = await externalIdOf(auth, userId);
    return expected.issuer === id.issuer && expected.subject === id.subject;
  } catch (error) {
    if (error instanceof OidcIdentityError) return false;
    throw error;
  }
}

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
        scopes: [...OAUTH_SCOPES],
        allowDynamicClientRegistration: true,
        allowUnauthenticatedClientRegistration: true,
        clientRegistrationDefaultApplicationType: "infer",
        ...(config.accessTokenExpiresIn === undefined ? {} : { accessTokenExpiresIn: config.accessTokenExpiresIn }),
      }),
    ],
  });
}

export type Auth = ReturnType<typeof buildAuth>;
