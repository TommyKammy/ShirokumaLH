// エッジのHTTP入口（Hono）。WorkersとNodeの両方で動かす（ADR-0001 §4）。
//
// | メソッドとパス | 内容 |
// |---|---|
// | `GET /healthz` | 生存確認 |
// | `* /api/auth/*` | Better Authの入口（ログイン、OAuth 2.1の認可・トークン・登録・同意、JWKS） |
// | `GET /.well-known/oauth-authorization-server/api/auth`、`/.well-known/openid-configuration/api/auth` | 認可サーバーのメタデータ（RFC 8414） |
// | `GET /.well-known/oauth-protected-resource/mcp` | MCPの保護リソースのメタデータ（RFC 9728） |
// | `GET /login`、`GET /consent` | ログインと同意の画面（段階0の最小のもの） |
// | `POST /mcp` | MCP（2026-07-28）。OAuthのアクセストークン（Bearer か DPoP）が要る |
// | `POST /v1/setup`（本文 `{"token","name"}`、ログイン済み） | セットアップ用の資格情報で最初の管理者になる（仕様書 §4.1） |
// | `POST /v1/cli/{device,verify,decision,token,logout}` | 専用 CLI のコード発行、確認、許可、交換、失効 |
// | `GET /v1/session` | 本人の SQL セッションの文脈と表示に使う現在の権限（読み取りのみ） |
// | `POST /v1/sessions` | SQLのセッションを開く。ログイン済みなら本人のセッション、開発用（`ALLOW_DEV_SESSIONS=1`）なら本文 `{"user"}` の利用者 |
// | `POST /v1/dev/users`（本文 `{"name","subject"?,"default_role"?,"no_secondary_roles"?}`） | 利用者を作る（開発用） |
// | `POST /v1/uploads` | テーブル ID を照合して取り込みデータを一括で書き込む |
// | `POST /v1/sql/classify` | 操作 ID の要否を実行前に確認する |
// | `POST /v1/sql`（本文 `{"sql","warehouse_id"?}`、`Authorization: Bearer <token>`） | SQL文を1つ実行する（`warehouse_id` は前の応答のもの） |
// | `POST /v1/dev/authz-probe`（本文 `{"path":1|2,"check":bool,"sql","warehouse_id"?}`） | 認可の遅延の測定（開発用。docs/plans/stage-0.md「計画07の測定方法」） |
// | `POST /v1/dev/placement`（本文 `{"warehouse_id"?}`） | エッジ・Account DO・ウェアハウスのDOの実際の場所（開発用。計画07【本番】） |
import { oauthProviderAuthServerMetadata, oauthProviderOpenIdConfigMetadata } from "@better-auth/oauth-provider";
import { Hono } from "hono";
import { bodyLimit } from "hono/body-limit";
import { AUTH_BASE_PATH, type Auth, type ExternalId, MCP_PATH, OidcIdentityError, externalIdOf } from "./auth/auth";
import { auditEvent, auditFailure, auditSession, audited, clientRoute } from "./audit";
import { credentialDigest } from "./account/service";
import { newToken, sessionKey } from "./auth/token";
import { type DeviceDB, checkPageScope, deviceRequest, sqlAccess } from "./auth/device";
import { CONSENT_PAGE, LOGIN_PAGE } from "./auth/pages";
import { edgeError } from "./core/wasm";
import { createMcpRoute } from "./mcp/server";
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
import { errorResponse } from "./wire";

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
}

export { sessionKey } from "./auth/token";

function bearer(header: string | undefined): string {
  const m = header?.match(/^Bearer\s+(\S+)$/i);
  if (m === null || m === undefined) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
  return m[1]!;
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
    if (/^\/sign-in\/(?:social|oauth2)\/?$/.test(path)) {
      const event = auditEvent("LOGIN", "WEB");
      const res = await d.auth.handler(c.req.raw);
      return res.status < 400 ? res : audited(d.account, event, async () => res);
    }
    if (!/^\/(?:sign-(?:in|up)\/email|(?:oauth2\/)?callback\/[^/]+)\/?$/.test(path)) return d.auth.handler(c.req.raw);
    return audited(d.account, auditEvent("LOGIN", "WEB"), () => d.auth.handler(c.req.raw));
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
  app.get("/login", (c) => c.html(LOGIN_PAGE));
  app.get("/consent", (c) => c.html(CONSENT_PAGE));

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
      const token = newToken();
      const id = await sessionKey(token);
      const signedIn = await d.auth.api.getSession({ headers: c.req.raw.headers });
      event.route = clientRoute(client, signedIn ? "WEB" : "SQL");
      if (signedIn !== null) {
        const who = await identity(d, signedIn.user.id);
        if (who === null) return c.json({ error: "login rejected", reason: OIDC_MISMATCH }, 403);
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

  app.get("/v1/queries/active", async (c) =>
    queryControl(deps(c.env), await sessionKey(bearer(c.req.header("authorization")))));

  // 一つの表への一括取り込み。クライアントから SQL やステージのパスは受け取らない。
  app.post("/v1/uploads", (c) =>
    upload(deps(c.env), c.req.raw, () => sessionKey(bearer(c.req.header("authorization")))));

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
    let access;
    try {
      access = await sqlAccess(d, bearer(c.req.header("authorization")));
      if (access instanceof Response) {
        const denied = access;
        return audited(d.account, auditEvent("LOGIN", "CLI"), async () => denied);
      }
      if (access.allowed) route = "CLI";
    } catch (e) {
      return audited(d.account, auditEvent("LOGIN", route), async () => { throw e; });
    }
    const invalid = (error: string) => audited(d.account, auditEvent("QUERY", route), async () => c.json({ error }, 400));
    const body = (await c.req.json().catch(() => null)) as {
      sql?: unknown;
      warehouse_id?: unknown;
      operation_id?: unknown;
      page_size?: unknown;
      expected_version?: unknown;
    } | null;
    if (typeof body?.sql !== "string") return invalid("sql must be a string");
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
    });
  });

  return app;
}
