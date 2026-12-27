// エッジのHTTP入口（Hono）。WorkersとNodeの両方で動かす（ADR-0001 §4）。
//
// | メソッドとパス | 内容 |
// |---|---|
// | `GET /healthz` | 生存確認 |
// | `* /api/auth/*` | Better Authの入口（ログイン、OAuth 2.1の認可・トークン・登録・同意、JWKS） |
// | `GET /.well-known/oauth-authorization-server/api/auth`、`/.well-known/openid-configuration/api/auth` | 認可サーバーのメタデータ（RFC 8414） |
// | `GET /.well-known/oauth-protected-resource/mcp` | MCPの保護リソースのメタデータ（RFC 9728） |
// | `GET /login`、`GET /consent` | ログインと同意の画面（OIDCと既存のメールの構成で切り替える） |
// | `GET /login/cancel` | 認可の要求をキャンセルし、登録済みの転送先へ `access_denied` を返す |
// | `POST /mcp` | MCP（2026-07-28）。OAuthのアクセストークン（Bearer か DPoP）が要る |
// | `POST /v1/setup`（本文 `{"token","name"}`、ログイン済み） | セットアップ用の資格情報で最初の管理者になる（仕様書 §4.1） |
// | `POST /v1/cli/{device,verify,decision,token,logout}` | 専用 CLI のコード発行、確認、許可、交換、失効 |
// | `POST /v1/pats`（本文 `{"role","expires_at","purpose":"read"}`、対話 SQL セッションの Bearer） | 固定ロール・読み取り専用の PAT を発行する |
// | `DELETE /v1/pats/:id`（対話 SQL セッションの Bearer） | 本人の PAT を失効させる |
// | `GET /v1/session` | 本人の SQL セッションの文脈と表示に使う現在の権限（読み取りのみ） |
// | `POST /v1/sessions` | SQLのセッションを開く。ログイン済みなら本人のセッション、開発用（`ALLOW_DEV_SESSIONS=1`）なら本文 `{"user"}` の利用者 |
// | `POST /v1/dev/users`（本文 `{"name","subject"?,"default_role"?,"no_secondary_roles"?}`） | 利用者を作る（開発用） |
// | `POST /v1/uploads` | テーブル ID を照合して取り込みデータを一括で書き込む |
// | `POST /v1/sql/classify` | 操作 ID の要否を実行前に確認する |
// | `POST /v1/sql`（本文 `{"sql","warehouse_id"?,"client_request_id"?}`、`Authorization: Bearer <token>`） | SQL文を1つ実行する（`warehouse_id` は前の応答のもの） |
// | `POST /v1/dev/authz-probe`（本文 `{"path":1|2,"check":bool,"sql","warehouse_id"?}`） | 認可の遅延の測定（開発用。docs/plans/stage-0.md「計画07の測定方法」） |
// | `POST /v1/dev/placement`（本文 `{"warehouse_id"?}`） | エッジ・Account DO・ウェアハウスのDOの実際の場所（開発用。計画07【本番】） |
// | `POST /v1/observation/authz-probe`（本文 `{"check":bool,"warehouse_id"}`） | 隔離した観測専用の認可遅延の測定（既定無効。段階3E-01B-0） |
// | `POST /v1/observation/placement`（本文 `{"warehouse_id"}`） | 隔離した観測専用の配置の記録（既定無効。段階3E-01B-0） |
import { oauthProviderAuthServerMetadata, oauthProviderOpenIdConfigMetadata } from "@better-auth/oauth-provider";
import { Hono } from "hono";
import { bodyLimit } from "hono/body-limit";
import { AUTH_BASE_PATH, type Auth, type ExternalId, MCP_PATH, OidcIdentityError, authIssuerOf, consentDetailsOf, externalIdOf, loginMethods, verifiedOAuthQuery } from "./auth/auth";
import { auditEvent, auditFailure, auditSession, audited, clientRoute } from "./audit";
import { credentialDigest } from "./account/service";
import { PAT_TOKEN_PREFIX } from "./account/pat-store";
import { newToken, sessionKey } from "./auth/token";
import { type DeviceDB, checkPageScope, deviceRequest, interactiveSqlAccess, sqlAccess } from "./auth/device";
import { pageHeaders, renderConsentPage, renderErrorPage, renderLoginPage } from "./auth/pages";
import { edgeError } from "./core/wasm";
import { createMcpRoute } from "./mcp/server";
import { type ObservationConfig, observationAuditEvent, observationAuthzProbe, observationPlacement, observationSessionToken } from "./observation";
import { ACCOUNT_LOOKUP_TIMEOUT_MS, type AccountApi, type StatementDeps, fromAccount, isWarehouseId, queryControl, runStatement } from "./statement";
import {
  ASSISTANT_MAX_BODY_BYTES,
  assistantFailureResponse,
  isValidAssistantSuggestion,
  normalizeAssistantStatus,
  parseAssistantRequest,
  withNoStore,
} from "./ai/assistant";
import { upload } from "./upload";
import { errorResponse, isLowerUuidV4 } from "./wire";

export type { AccountApi } from "./statement";

export interface EdgeDeps extends StatementDeps {
  account: AccountApi;
  deviceDB: DeviceDB;
  /** Better Auth（ログインとOAuth）。 */
  auth: Auth;
  /** MCPの保護リソースの識別子。 */
  resource: string;
  /** 開発用のセッションと利用者の作成を許すか。 */
  allowDevSessions: boolean;
  /** セットアップ用の資格情報（最初の管理者を作るための、デプロイ時の秘密）。なければセットアップできない。 */
  setupToken?: string;
  /** 測定用（計画07【本番】）: エッジ・Account DO・ウェアハウスのDOの実際の場所。Workersでだけ与える。 */
  placement?: (warehouseId?: string) => Promise<unknown>;
  /** 隔離観測用APIの設定（段階3E-01B-0）。なければ無効。 */
  observation?: ObservationConfig;
}

export { sessionKey } from "./auth/token";

function bearer(header: string | undefined): string {
  const m = header?.match(/^Bearer\s+(\S+)$/i);
  if (m === null || m === undefined) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
  return m[1]!;
}

function optionalBearer(header: string | undefined): string | null {
  return header?.match(/^Bearer\s+(\S+)$/i)?.[1] ?? null;
}

const PAT_NO_STORE = { "cache-control": "no-store", pragma: "no-cache" };

function parsePatIssue(value: unknown): { role: string; expiresAt: number; purpose: "read" } | null {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return null;
  if (Object.keys(value).length !== 3) return null;
  const body = value as { role?: unknown; expires_at?: unknown; purpose?: unknown };
  if (
    typeof body.role !== "string" || body.role.length === 0 || body.role.length > 512 ||
    /[\0\r\n]/.test(body.role)
  ) {
    return null;
  }
  if (
    typeof body.expires_at !== "number" || !Number.isSafeInteger(body.expires_at) || body.expires_at <= 0
  ) {
    return null;
  }
  if (body.purpose !== "read") return null;
  return { role: body.role, expiresAt: body.expires_at, purpose: "read" };
}

function patUnauthorized(): Response {
  return Response.json(
    {
      code: "INVALID_TOKEN",
      sqlstate: "28000",
      message: "Invalid or expired token.",
      error: "invalid_token",
      query_id: null,
    },
    { status: 401, headers: PAT_NO_STORE },
  );
}

async function assistantAuthFailure(d: EdgeDeps, error: unknown): Promise<Response> {
  let failure = error;
  try {
    await audited(d.account, auditEvent("LOGIN", "WEB"), async () => {
      throw error;
    });
  } catch (recorded) {
    failure = recorded;
  }
  return assistantFailureResponse(failure);
}

async function assistantAccess(d: EdgeDeps, request: Request): Promise<{ key: string } | { response: Response }> {
  let access;
  try {
    access = await sqlAccess(d, bearer(request.headers.get("authorization") ?? undefined));
  } catch (error) {
    return { response: await assistantAuthFailure(d, error) };
  }
  if (access instanceof Response) {
    try {
      return { response: withNoStore(await audited(d.account, auditEvent("LOGIN", "WEB"), async () => access)) };
    } catch (error) {
      return { response: assistantFailureResponse(error) };
    }
  }
  if (access.allowed !== undefined || access.key.startsWith("cli:")) {
    return {
      response: await assistantAuthFailure(
        d,
        edgeError("INSUFFICIENT_PRIVILEGES", "The request is not allowed."),
      ),
    };
  }
  return { key: access.key };
}

const OIDC_MISMATCH = "OIDC_ISSUER_MISMATCH";

/** ログインした人の外部ID。OIDCのIdPの設定と合わなければ null（拒む）。 */
async function identity(d: EdgeDeps, userId: string): Promise<ExternalId | null> {
  try {
    return await externalIdOf(d.auth, userId);
  } catch (e) {
    if (e instanceof OidcIdentityError) return null;
    throw e;
  }
}

/** 長さが違っても時間の差を作らない比較（セットアップ用の資格情報）。 */
async function sameSecret(a: string, b: string): Promise<boolean> {
  const enc = new TextEncoder();
  const [x, y] = await Promise.all([
    crypto.subtle.digest("SHA-256", enc.encode(a)),
    crypto.subtle.digest("SHA-256", enc.encode(b)),
  ]);
  const p = new Uint8Array(x);
  const q = new Uint8Array(y);
  let diff = 0;
  for (let i = 0; i < p.length; i++) diff |= p[i]! ^ q[i]!;
  return diff === 0;
}

function pageNonce(): string {
  return crypto.randomUUID().replaceAll("-", "");
}

function htmlPage(html: string, nonce: string, status = 200): Response {
  return new Response(html, {
    status,
    headers: { "content-type": "text/html; charset=utf-8", ...pageHeaders(nonce) },
  });
}

/** Better Authが返すHTMLの画面（エラーなど）にも、埋め込み禁止とキャッシュ禁止のヘッダーを付ける。 */
function secureHtmlResponse(res: Response): Response {
  const contentType = res.headers.get("content-type");
  if (contentType === null || !contentType.toLowerCase().includes("text/html")) return res;
  const headers = new Headers(res.headers);
  headers.set("cache-control", "no-store");
  headers.set("pragma", "no-cache");
  headers.set("x-frame-options", "DENY");
  headers.set("x-content-type-options", "nosniff");
  headers.set("referrer-policy", "no-referrer");
  const csp = headers.get("content-security-policy");
  if (csp === null) headers.set("content-security-policy", "frame-ancestors 'none'");
  else if (!/frame-ancestors/i.test(csp)) headers.set("content-security-policy", `${csp}; frame-ancestors 'none'`);
  return new Response(res.body, { status: res.status, statusText: res.statusText, headers });
}

async function cancelAuthorization(d: EdgeDeps, rawQuery: string): Promise<Response> {
  const nonce = pageNonce();
  const query = await verifiedOAuthQuery(d.auth, rawQuery);
  if (query === null) return htmlPage(renderErrorPage("認可の要求が無効か、期限切れです。", nonce), nonce, 400);
  const redirectUri = query.get("redirect_uri");
  if (redirectUri === null) return htmlPage(renderErrorPage("認可の要求が無効か、期限切れです。", nonce), nonce, 400);
  let target: URL;
  try {
    target = new URL(redirectUri);
  } catch {
    return htmlPage(renderErrorPage("認可の要求が無効か、期限切れです。", nonce), nonce, 400);
  }
  if (target.protocol !== "https:" && target.protocol !== "http:") {
    return htmlPage(renderErrorPage("認可の要求が無効か、期限切れです。", nonce), nonce, 400);
  }
  target.searchParams.set("error", "access_denied");
  target.searchParams.set("error_description", "User cancelled access");
  const state = query.get("state");
  if (state !== null) target.searchParams.set("state", state);
  target.searchParams.set("iss", authIssuerOf(d.auth));
  return new Response(null, {
    status: 302,
    headers: { location: target.toString(), "cache-control": "no-store", pragma: "no-cache" },
  });
}

export function createApp<E extends object = object>(deps: (env: E) => EdgeDeps): Hono<{ Bindings: E }> {
  const app = new Hono<{ Bindings: E }>();
  // MCPの入口はBetter Authの設定ごとに1つ作る。要求ごとの依存は呼び出しの引数で渡す（mcp/server.ts）。
  const mcpRoutes = new WeakMap<Auth, (request: Request, deps: EdgeDeps) => Promise<Response>>();

  app.get("/healthz", (c) => c.json({ status: "ok", service: "shirokumalh-edge" }));

  app.onError((err) => errorResponse(err));

  // ---- 認証（Better Auth） ----

  app.on(["GET", "POST"], `${AUTH_BASE_PATH}/*`, async (c) => {
    const d = deps(c.env);
    // OAuth開始時のリダイレクトを成功に数えず、IdPのコールバックを記録する。
    const path = c.req.path.slice(AUTH_BASE_PATH.length);
    let res: Response;
    if (/^\/sign-in\/(?:social|oauth2)\/?$/.test(path)) {
      const event = auditEvent("LOGIN", "WEB");
      const raw = await d.auth.handler(c.req.raw);
      res = raw.status < 400 ? raw : await audited(d.account, event, async () => raw);
    } else if (!/^\/(?:sign-(?:in|up)\/email|(?:oauth2\/)?callback\/[^/]+)\/?$/.test(path)) {
      res = await d.auth.handler(c.req.raw);
    } else {
      res = await audited(d.account, auditEvent("LOGIN", "WEB"), () => d.auth.handler(c.req.raw));
    }
    return secureHtmlResponse(res);
  });
  app.get(`/.well-known/oauth-authorization-server${AUTH_BASE_PATH}`, (c) =>
    oauthProviderAuthServerMetadata(deps(c.env).auth)(c.req.raw),
  );
  app.get(`/.well-known/openid-configuration${AUTH_BASE_PATH}`, (c) =>
    oauthProviderOpenIdConfigMetadata(deps(c.env).auth)(c.req.raw),
  );
  // RFC 9728の保護リソースのメタデータは、mcp() のプラグインが答える。
  app.get("/.well-known/oauth-protected-resource/*", (c) => deps(c.env).auth.handler(c.req.raw));
  app.get("/.well-known/oauth-protected-resource", (c) => deps(c.env).auth.handler(c.req.raw));
  app.get("/login", (c) => {
    const d = deps(c.env);
    const nonce = pageNonce();
    const url = new URL(c.req.url);
    const code = url.searchParams.get("error");
    const description = url.searchParams.get("error_description");
    const error = code === "access_denied" ? code : description ?? code ?? undefined;
    return htmlPage(renderLoginPage({
      ...loginMethods(d.auth),
      nonce,
      ...(error === undefined ? {} : { error }),
    }), nonce);
  });
  app.get("/login/cancel", (c) => {
    const d = deps(c.env);
    return cancelAuthorization(d, new URL(c.req.url).search.slice(1));
  });
  app.get("/consent", async (c) => {
    const d = deps(c.env);
    const nonce = pageNonce();
    const rawQuery = new URL(c.req.url).search.slice(1);
    if (rawQuery === "") return htmlPage(renderConsentPage(null, nonce), nonce);
    const query = await verifiedOAuthQuery(d.auth, rawQuery);
    if (query === null) return htmlPage(renderErrorPage("認可の要求が無効か、期限切れです。", nonce), nonce, 400);
    const session = await d.auth.api.getSession({ headers: c.req.raw.headers });
    if (session === null) {
      return new Response(null, {
        status: 302,
        headers: { location: `/login?${query.toString()}`, ...pageHeaders(nonce) },
      });
    }
    const details = await consentDetailsOf(d.auth, session.user, query);
    if (details === null) return htmlPage(renderErrorPage("認可の要求を確認できませんでした。", nonce), nonce, 400);
    return htmlPage(renderConsentPage(details, nonce), nonce);
  });

  // ---- MCP ----

  app.post(MCP_PATH, async (c) => {
    const d = deps(c.env);
    let route = mcpRoutes.get(d.auth);
    if (route === undefined) {
      route = createMcpRoute(d.auth, d.resource);
      mcpRoutes.set(d.auth, route);
    }
    const event = auditEvent("LOGIN", "MCP");
    const res = await route(c.req.raw, d);
    return res.status === 401 || res.status === 403 ? audited(d.account, event, async () => res) : res;
  });

  app.use("/v1/cli/*", bodyLimit({
    maxSize: 4096,
    onError: (c) => c.json({ error: "invalid_request" }, 413),
  }));
  app.post("/v1/cli/:action", (c) => deviceRequest(deps(c.env), c.req.raw, c.req.param("action")));

  // ---- PAT ----

  for (const path of ["/v1/pats", "/v1/pats/*"]) {
    app.use(path, async (c, next) => {
      await next();
      c.res.headers.set("cache-control", "no-store");
      c.res.headers.set("pragma", "no-cache");
    });
  }

  app.post("/v1/pats", async (c) => {
    const d = deps(c.env);
    const event = auditEvent("PAT_ISSUE", "SQL");
    return audited(d.account, event, async () => {
      const token = optionalBearer(c.req.header("authorization"));
      if (token === null) return patUnauthorized();
      const access = await interactiveSqlAccess(d, token);
      if (access instanceof Response) return access;
      const raw = await c.req.text().catch(() => null);
      if (raw === null) throw edgeError("INVALID_PARAMETER_VALUE", "Invalid PAT request.");
      if (new TextEncoder().encode(raw).byteLength > 4096) {
        throw edgeError("INVALID_PARAMETER_VALUE", "Invalid PAT request.");
      }
      let body: unknown;
      try {
        body = JSON.parse(raw);
      } catch {
        throw edgeError("INVALID_PARAMETER_VALUE", "Invalid PAT request.");
      }
      const input = parsePatIssue(body);
      if (input === null) throw edgeError("INVALID_PARAMETER_VALUE", "Invalid PAT request.");
      if (d.account.patCreate === undefined) {
        throw edgeError("FEATURE_NOT_SUPPORTED", "Personal access tokens are not available.");
      }
      const id = crypto.randomUUID();
      const patToken = PAT_TOKEN_PREFIX + newToken();
      const tokenHash = await sessionKey(patToken);
      const issued = await fromAccount(() => d.account.patCreate!(access.key, {
        id,
        tokenHash,
        role: input.role,
        expiresAt: input.expiresAt,
        purpose: input.purpose,
      }));
      event.user_id = issued.user_id;
      event.user_name = issued.user;
      event.role_name = issued.role;
      event.object_name = issued.id;
      event.grantee_name = issued.role;
      event.privilege = "READ";
      return c.json({
        token: patToken,
        id: issued.id,
        role: issued.role,
        user: issued.user,
        user_id: issued.user_id,
        expires_at: issued.expires_at,
        purpose: issued.purpose,
        created_at: issued.created_at,
      }, 201, PAT_NO_STORE);
    });
  });

  app.delete("/v1/pats/:id", async (c) => {
    const d = deps(c.env);
    const event = auditEvent("PAT_REVOKE", "SQL");
    return audited(d.account, event, async () => {
      const token = optionalBearer(c.req.header("authorization"));
      if (token === null) return patUnauthorized();
      const access = await interactiveSqlAccess(d, token);
      if (access instanceof Response) return access;
      const id = c.req.param("id");
      if (d.account.patRevoke === undefined) {
        throw edgeError("FEATURE_NOT_SUPPORTED", "Personal access tokens are not available.");
      }
      const revoked = await fromAccount(() => d.account.patRevoke!(access.key, id));
      event.user_id = revoked.user_id;
      event.user_name = revoked.user;
      event.role_name = revoked.role;
      event.object_name = revoked.id;
      event.grantee_name = revoked.role;
      event.privilege = "REVOKE";
      return new Response(null, { status: 204, headers: PAT_NO_STORE });
    });
  });

  // ---- SQL ----

  app.post("/v1/setup", async (c) => {
    const d = deps(c.env);
    const event = auditEvent("SETUP", "WEB");
    return audited(d.account, event, async () => {
      const session = await d.auth.api.getSession({ headers: c.req.raw.headers });
      if (session === null) return c.json({ error: "sign in first" }, 401);
      const body = (await c.req.json().catch(() => null)) as { token?: unknown; name?: unknown } | null;
      if (typeof body?.token !== "string" || typeof body.name !== "string") {
        return c.json({ error: "token and name are required" }, 400);
      }
      if (d.setupToken === undefined || d.setupToken === "" || !(await sameSecret(body.token, d.setupToken))) {
        return c.json({ error: "invalid setup credential" }, 403);
      }
      const name = body.name;
      const id = await identity(d, session.user.id);
      if (id === null) return c.json({ error: "login rejected", reason: OIDC_MISMATCH }, 403);
      const credential = await credentialDigest(body.token);
      const r = await fromAccount(() => d.account.completeSetup(name, id, credential));
      event.user_name = name;
      if (r.recovered) event.event_type = "ADMIN_RECOVERED";
      return c.json({ admin: name, recovered: r.recovered }, 201);
    });
  });

  app.post("/v1/sessions", async (c) => {
    const d = deps(c.env);
    // 受付時点の経路は参考値。Cookie や外部 ID は保存しない。
    const client = c.req.header("x-shirokuma-client");
    const event = auditEvent("LOGIN", clientRoute(client, c.req.header("cookie") ? "WEB" : "SQL"));
    return audited(d.account, event, async () => {
      const signedIn = await d.auth.api.getSession({ headers: c.req.raw.headers });
      event.route = clientRoute(client, signedIn ? "WEB" : "SQL");
      if (signedIn !== null) {
        const who = await identity(d, signedIn.user.id);
        if (who === null) return c.json({ error: "login rejected", reason: OIDC_MISMATCH }, 403);
        // 隔離観測用のSQLセッションは、設定有効・dev無効・正規ログインかつ明示ヘッダーのときだけ発行する。
        // 通常の発行（ヘッダーなし）は従来どおり。全体のトークンを sessionKey にして login する。
        const observationToken = observationSessionToken(
          d,
          c.req.header("x-shirokuma-observation") === "1",
          Date.now(),
        );
        const token = observationToken ?? newToken();
        const id = await sessionKey(token);
        const r = await fromAccount(() => d.account.login(id, who, signedIn.user.name ?? null));
        if (r.kind === "session") {
          auditSession(event, r.session);
          return c.json({ token, session: r.session }, 201);
        }
        if (r.kind === "registration") {
          auditFailure(event, "REGISTRATION_PENDING");
          return c.json({ registration: r.registration, message: "Registration is pending. Ask an administrator." }, 202);
        }
        return c.json({ error: "login rejected", reason: r.reason }, 403);
      }
      if (!d.allowDevSessions) return c.json({ error: "sign in first" }, 401);
      const body = (await c.req.json().catch(() => null)) as { user?: unknown } | null;
      if (typeof body?.user !== "string") return c.json({ error: "user must be a string" }, 400);
      const user = body.user;
      const token = newToken();
      const id = await sessionKey(token);
      const session = await fromAccount(() => d.account.openSession(id, user));
      auditSession(event, session);
      return c.json({ token, session }, 201);
    });
  });

  app.post("/v1/dev/users", async (c) => {
    const d = deps(c.env);
    if (!d.allowDevSessions) return c.json({ error: "development sessions are disabled" }, 403);
    const key = await sessionKey(bearer(c.req.header("authorization")));
    const body = (await c.req.json().catch(() => null)) as {
      name?: unknown;
      subject?: unknown;
      default_role?: unknown;
      no_secondary_roles?: unknown;
    } | null;
    if (typeof body?.name !== "string") return c.json({ error: "name must be a string" }, 400);
    const user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean } = {
      name: body.name,
      subject: typeof body.subject === "string" ? body.subject : body.name.toLowerCase(),
      noSecondaryRoles: body.no_secondary_roles === true,
    };
    if (typeof body.default_role === "string") user.defaultRole = body.default_role;
    await fromAccount(() => d.account.devCreateUser(key, user));
    return c.json({ created: body.name }, 201);
  });

  // 計画07の測定方法: 判定と版の照合を入れた要求（check=true）と外した要求（false）を交互に送り、対にした差を取る。
  // 経路(1) エッジ → Account DOで完結する文。経路(2) エッジ → ウェアハウスのDO → Account DOでの照合 → 実行開始の直前。
  app.post("/v1/dev/authz-probe", async (c) => {
    const d = deps(c.env);
    if (!d.allowDevSessions) return c.json({ error: "development sessions are disabled" }, 403);
    const key = await sessionKey(bearer(c.req.header("authorization")));
    const body = (await c.req.json().catch(() => null)) as {
      path?: unknown;
      check?: unknown;
      sql?: unknown;
      warehouse_id?: unknown;
    } | null;
    if ((body?.path !== 1 && body?.path !== 2) || typeof body.check !== "boolean" || typeof body.sql !== "string") {
      return c.json({ error: "path (1|2), check (boolean) and sql are required" }, 400);
    }
    // エッジの中で、DOへの呼び出しの時間を測って `x-shirokuma-server-ms` で返す（手元とエッジの間の往復を含めない。
    // docs/measurements/README.md）。Workersの時計はI/Oの後にしか進まないが、DOの呼び出しはI/Oなので測れる。
    const started = performance.now();
    const timed = (res: Response) => {
      const out = new Response(res.body, res);
      out.headers.set("x-shirokuma-server-ms", (performance.now() - started).toFixed(3));
      return out;
    };
    if (body.path === 1) {
      if (body.check) {
        const sql = body.sql;
        const r = await fromAccount(() => d.account.execute(key, sql));
        return timed(c.json({ version: r.kind === "rows" ? r.version : null }));
      }
      await fromAccount(() => d.account.ping());
      return timed(c.json({ version: null }));
    }
    if (!isWarehouseId(body.warehouse_id)) return c.json({ error: "warehouse_id is required for path 2" }, 400);
    return timed(await d.warehouse(body.warehouse_id, key, body.sql, { probe: body.check ? "with" : "without" }));
  });

  // 計画07【本番】: DOの配置のヒントはベストエフォートなので、実際の場所（colo）を記録する。
  app.post("/v1/dev/placement", async (c) => {
    const d = deps(c.env);
    if (!d.allowDevSessions) return c.json({ error: "development sessions are disabled" }, 403);
    if (d.placement === undefined) return c.json({ error: "placement is not available here" }, 404);
    const body = (await c.req.json().catch(() => null)) as { warehouse_id?: unknown } | null;
    const id = body?.warehouse_id;
    const warehouse = isWarehouseId(id) ? id : undefined;
    const cf = (c.req.raw as Request & { cf?: { colo?: string } }).cf;
    return c.json({ request_colo: cf?.colo ?? null, ...((await d.placement(warehouse)) as object) });
  });

  app.post("/v1/observation/authz-probe", async (c) => {
    const d = deps(c.env);
    if (d.observation?.enabled !== true) {
      return c.json({ error: "observation endpoints are disabled" }, 403);
    }
    const event = observationAuditEvent("AUTHZ_PROBE");
    return audited(d.account, event, () => observationAuthzProbe(d, c.req.raw, event));
  });

  app.post("/v1/observation/placement", async (c) => {
    const d = deps(c.env);
    if (d.observation?.enabled !== true) {
      return c.json({ error: "observation endpoints are disabled" }, 403);
    }
    const event = observationAuditEvent("PLACEMENT");
    return audited(d.account, event, () => observationPlacement(d, c.req.raw, event));
  });

  app.get("/v1/session", async (c) => {
    const d = deps(c.env);
    const access = await sqlAccess(d, bearer(c.req.header("authorization")));
    if (access instanceof Response) return access;
    const { key } = access;
    const session = await fromAccount(() => d.account.workbenchSession(key),
      d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS);
    return Response.json(session, { headers: { "cache-control": "no-store" } });
  });

  app.use("/v1/assistant", bodyLimit({
    maxSize: ASSISTANT_MAX_BODY_BYTES,
    onError: () =>
      assistantFailureResponse(
        edgeError("INVALID_PARAMETER_VALUE", "The AI request is invalid."),
        413,
      ),
  }));

  app.get("/v1/assistant", async (c) => {
    const d = deps(c.env);
    try {
      const access = await assistantAccess(d, c.req.raw);
      if ("response" in access) return access.response;
      if (d.account.assistantStatus === undefined) {
        return assistantFailureResponse(edgeError("AI_UNAVAILABLE", "The AI service is unavailable."));
      }
      const status = await fromAccount(
        () => d.account.assistantStatus!(access.key),
        d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS,
      );
      const normalized = normalizeAssistantStatus(status);
      if (normalized === null) {
        return assistantFailureResponse(edgeError("INTERNAL_ERROR", "The AI request could not be completed."));
      }
      return Response.json(normalized, {
        headers: { "cache-control": "no-store", pragma: "no-cache" },
      });
    } catch (error) {
      return assistantFailureResponse(error);
    }
  });

  app.post("/v1/assistant", async (c) => {
    const d = deps(c.env);
    try {
      const access = await assistantAccess(d, c.req.raw);
      if ("response" in access) return access.response;
      let body: unknown;
      try {
        const text = await c.req.text();
        if (new TextEncoder().encode(text).byteLength > ASSISTANT_MAX_BODY_BYTES) {
          return assistantFailureResponse(
            edgeError("INVALID_PARAMETER_VALUE", "The AI request is invalid."),
            413,
          );
        }
        body = JSON.parse(text);
      } catch {
        return assistantFailureResponse(edgeError("INVALID_PARAMETER_VALUE", "The AI request is invalid."));
      }
      const request = parseAssistantRequest(body);
      if (request === null) {
        return assistantFailureResponse(edgeError("INVALID_PARAMETER_VALUE", "The AI request is invalid."));
      }
      if (d.account.invokeAssistant === undefined) {
        return assistantFailureResponse(edgeError("AI_UNAVAILABLE", "The AI service is unavailable."));
      }
      const suggestion = await fromAccount(() => d.account.invokeAssistant!(access.key, request));
      if (!isValidAssistantSuggestion(suggestion)) {
        return assistantFailureResponse(edgeError("AI_RESPONSE_INVALID", "The AI response is invalid."));
      }
      return Response.json({ suggestion }, {
        headers: { "cache-control": "no-store", pragma: "no-cache" },
      });
    } catch (error) {
      return assistantFailureResponse(error);
    }
  });

  app.get("/v1/queries/active", async (c) => {
    const d = deps(c.env);
    const access = await sqlAccess(d, bearer(c.req.header("authorization")));
    if (access instanceof Response) return access;
    return queryControl(d, access.key, undefined, undefined, access.allowed);
  });

  // 一つの表への一括取り込み。クライアントから SQL やステージのパスは受け取らない。
  app.post("/v1/uploads", (c) => upload(deps(c.env), c.req.raw, async () => {
    const token = bearer(c.req.header("authorization"));
    if (token.startsWith(PAT_TOKEN_PREFIX)) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "A personal access token cannot upload data.");
    }
    return sessionKey(token);
  }));

  app.get("/v1/query-results/:warehouse/:id/pages/:index", async (c) => {
    const d = deps(c.env);
    const { warehouse, id, index } = c.req.param();
    const access = await sqlAccess(d, bearer(c.req.header("authorization")));
    if (access instanceof Response) return access;
    const { key } = access;
    checkPageScope(access.allowed);
    if (!isWarehouseId(warehouse) || !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id) ||
        !/^(0|[1-9][0-9]{0,9})$/.test(index) || !d.resultPage) throw edgeError("OBJECT_NOT_FOUND", "Query result not found.");
    const info = await fromAccount(() => d.account.sessionInfo(key));
    if (info.warehouse_id !== warehouse) throw edgeError("OBJECT_NOT_FOUND", "Query result not found.");
    return d.resultPage(warehouse, key, id, Number(index));
  });

  // 送信前に UUIDv7 を永続化する必要がある文かだけを返す。実行と監査は /v1/sql に集約する。
  app.post("/v1/sql/classify", async (c) => {
    const d = deps(c.env);
    const access = await sqlAccess(d, bearer(c.req.header("authorization")));
    if (access instanceof Response) return access;
    const { key } = access;
    await fromAccount(() => d.account.sessionInfo(key), d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS);
    const body = await c.req.json().catch(() => null) as { sql?: unknown } | null;
    if (typeof body?.sql !== "string") return c.json({ error: "sql must be a string" }, 400);
    const { operation_id_required } = d.core.call({ op: "classify_operation", sql: body.sql });
    return c.json({ operation_id_required });
  });

  app.post("/v1/sql", async (c) => {
    const d = deps(c.env);
    let route = clientRoute(c.req.header("x-shirokuma-client"));
    const patToken = /^Bearer\s+lhp\./i.test(c.req.header("authorization") ?? "");
    let access;
    try {
      access = await sqlAccess(d, bearer(c.req.header("authorization")));
      if (access instanceof Response) {
        const denied = access;
        return audited(d.account, auditEvent("LOGIN", patToken ? "SQL" : "CLI"), async () => denied);
      }
      if (access.pat !== undefined) route = "SQL";
      else if (access.key.startsWith("cli:")) route = "CLI";
    } catch (e) {
      return audited(d.account, auditEvent("LOGIN", patToken ? "SQL" : route), async () => { throw e; });
    }
    const invalid = (error: string) => audited(d.account, auditEvent("QUERY", route), async () => c.json({ error }, 400));
    const body = (await c.req.json().catch(() => null)) as {
      sql?: unknown;
      warehouse_id?: unknown;
      operation_id?: unknown;
      page_size?: unknown;
      expected_version?: unknown;
      client_request_id?: unknown;
    } | null;
    if (typeof body?.sql !== "string") return invalid("sql must be a string");
    if (body.client_request_id !== undefined && !isLowerUuidV4(body.client_request_id)) {
      return invalid("client_request_id must be a lowercase UUIDv4");
    }
    if (body.operation_id !== undefined && typeof body.operation_id !== "string") {
      return invalid("operation_id must be a string");
    }
    const version = body.expected_version;
    if (version !== undefined && (typeof version !== "number" || !Number.isSafeInteger(version) || version < 0)) {
      return invalid("expected_version must be a non-negative integer");
    }
    const pageRows = body.page_size;
    if (pageRows !== undefined && (typeof pageRows !== "number" || !Number.isSafeInteger(pageRows) || pageRows < 1 || pageRows > 65536)) {
      return invalid("page_size must be an integer between 1 and 65536");
    }
    return runStatement(d, access.key, body.sql, {
      route,
      ...(access.allowed && { allowed: access.allowed }),
      ...(pageRows === undefined ? {} : { pageRows }),
      ...(version === undefined ? {} : { expectedVersion: version }),
      ...(typeof body.warehouse_id === "string" ? { warehouseId: body.warehouse_id } : {}),
      ...(typeof body.operation_id === "string" ? { operationId: body.operation_id } : {}),
      ...(typeof body.client_request_id === "string" ? { clientRequestId: body.client_request_id } : {}),
    });
  });

  return app;
}
