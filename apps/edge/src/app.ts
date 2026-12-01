// エッジのHTTP入口（Hono）。WorkersとNodeの両方で動かす（ADR-0001 §4）。
//
// | メソッドとパス | 内容 |
// |---|---|
// | `GET /healthz` | 生存確認 |
// | `POST /v1/sessions`（本文 `{"user"}`） | セッションを開く（開発用。`ALLOW_DEV_SESSIONS=1` のときだけ。計画08で認証に置き換える） |
// | `POST /v1/dev/users`（本文 `{"name","subject"?,"default_role"?,"no_secondary_roles"?}`） | 利用者を作る（開発用。同上） |
// | `POST /v1/sql`（本文 `{"sql","warehouse"?}`、`Authorization: Bearer <token>`） | SQL文を1つ実行する |
// | `POST /v1/dev/authz-probe`（本文 `{"path":1|2,"check":bool,"sql","warehouse"?}`） | 認可の遅延の測定（開発用。docs/plans/stage-0.md「計画07の測定方法」） |
//
// 振り分け（計画11、仕様書 §9）: エッジのcore.wasmでパースし、制御プレーンの文（SHOW・DESCRIBE・USE・管理系の
// DDL・DCL）はAccount DOへ、ウェアハウスの文はセッションのウェアハウスのDOへ送る。エッジは構文の誤りを早く
// 断るだけで、許可の判定はしない（最終的な許可はDOの中のcore.wasm。ADR-0001 §3）。
import { Hono } from "hono";
import type { CoreWasm } from "./core/wasm";
import { edgeError } from "./core/wasm";
import type { SessionInfo } from "./core/types";
import type { ExecuteResult } from "./account/service";
import { type Outcome, decodeHeaderName, errorResponse, rowsResponse, unwrap } from "./wire";

/** Account DOに読むだけの問い合わせをするときに待つ時間（ウェアハウスのDOの照合と同じ）。 */
const ACCOUNT_LOOKUP_TIMEOUT_MS = 5_000;

/**
 * Account DOの応答を値にする。通信に失敗したら AUTHORIZATION_UNAVAILABLE（推測で進めない。仕様書 §4.3の13）。
 * `timeoutMs` は読むだけの問い合わせにだけ付ける（状態を変える文は、打ち切っても結果が分からなくなるだけなので待つ）。
 */
async function fromAccount<T>(call: () => Promise<Outcome<T>>, timeoutMs?: number): Promise<T> {
  let outcome: Outcome<T>;
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const p = call();
    outcome =
      timeoutMs === undefined
        ? await p
        : await Promise.race([
            p,
            new Promise<never>((_, reject) => {
              timer = setTimeout(() => reject(new Error(`no answer in ${timeoutMs} ms`)), timeoutMs);
            }),
          ]);
  } catch (e) {
    throw edgeError(
      "AUTHORIZATION_UNAVAILABLE",
      `The authorization source (Account DO) is unavailable: ${e instanceof Error ? e.message : String(e)}`,
    );
  } finally {
    clearTimeout(timer);
  }
  return unwrap(outcome);
}

/** Account DOの入口（RPC）。 */
export interface AccountApi {
  openSession(session: string, user: string): Promise<Outcome<SessionInfo>>;
  devCreateUser(
    session: string,
    user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean },
  ): Promise<Outcome<null>>;
  sessionInfo(session: string): Promise<Outcome<SessionInfo>>;
  execute(session: string, sql: string): Promise<Outcome<ExecuteResult>>;
  /** 測定用。何もせずに返す。 */
  ping(): Promise<Outcome<null>>;
}

export interface EdgeDeps {
  /** 状態を持たないcore.wasm（パースと振り分けだけに使う）。 */
  core: CoreWasm;
  account: AccountApi;
  /**
   * ウェアハウスのDOに文を送る。応答は wire.ts の gateResponse の形。`redirected` は送り直しの文、
   * `probe` は測定用（gate.ts の submit・probe）。
   */
  warehouse(
    name: string,
    session: string,
    sql: string,
    options?: { redirected?: boolean; probe?: "with" | "without" },
  ): Promise<Response>;
  allowDevSessions: boolean;
  /** Account DOへの読むだけの問い合わせの待ち時間（既定 5秒）。 */
  accountLookupTimeoutMs?: number;
}

/** トークンのハッシュをセッションの鍵にする（DOの記録にトークンそのものを残さない）。 */
export async function sessionKey(token: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(token));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function newToken(): string {
  const b = new Uint8Array(32);
  crypto.getRandomValues(b);
  return btoa(String.fromCharCode(...b)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

function bearer(header: string | undefined): string {
  const m = header?.match(/^Bearer\s+(\S+)$/i);
  if (m === null || m === undefined) throw edgeError("OBJECT_NOT_FOUND", "Session does not exist.");
  return m[1]!;
}

export function createApp<E extends object = object>(deps: (env: E) => EdgeDeps): Hono<{ Bindings: E }> {
  const app = new Hono<{ Bindings: E }>();

  app.get("/healthz", (c) => c.json({ status: "ok", service: "shirokumalh-edge" }));

  app.onError((err) => errorResponse(err));

  app.post("/v1/sessions", async (c) => {
    const d = deps(c.env);
    if (!d.allowDevSessions) return c.json({ error: "development sessions are disabled" }, 403);
    const body = (await c.req.json().catch(() => null)) as { user?: unknown } | null;
    if (typeof body?.user !== "string") return c.json({ error: "user must be a string" }, 400);
    const user = body.user;
    const token = newToken();
    const id = await sessionKey(token);
    const session = await fromAccount(() => d.account.openSession(id, user));
    return c.json({ token, session }, 201);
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
      warehouse?: unknown;
    } | null;
    if ((body?.path !== 1 && body?.path !== 2) || typeof body.check !== "boolean" || typeof body.sql !== "string") {
      return c.json({ error: "path (1|2), check (boolean) and sql are required" }, 400);
    }
    if (body.path === 1) {
      if (body.check) {
        const sql = body.sql;
        const r = await fromAccount(() => d.account.execute(key, sql));
        return c.json({ version: r.kind === "rows" ? r.version : null });
      }
      await fromAccount(() => d.account.ping());
      return c.json({ version: null });
    }
    if (typeof body.warehouse !== "string") return c.json({ error: "warehouse is required for path 2" }, 400);
    return d.warehouse(body.warehouse, key, body.sql, { probe: body.check ? "with" : "without" });
  });

  app.post("/v1/sql", async (c) => {
    const d = deps(c.env);
    const key = await sessionKey(bearer(c.req.header("authorization")));
    const body = (await c.req.json().catch(() => null)) as { sql?: unknown; warehouse?: unknown } | null;
    if (typeof body?.sql !== "string") return c.json({ error: "sql must be a string" }, 400);
    const sql = body.sql;
    // 早期の振り分けと拒否（構文の誤りはDOに送らない）。
    const { route } = d.core.call({ op: "classify", sql });
    if (route === "control") {
      const r = await fromAccount(() => d.account.execute(key, sql));
      if (r.kind === "rows") return rowsResponse("control", r.rows, r.version, r.warehouse);
      return runOnWarehouse(d, key, sql, r.warehouse);
    }
    // ウェアハウスの名前は、利用者が前の応答で知った値（`warehouse`）を使い、なければAccount DOに聞く。
    // ウェアハウスのDOが写しのセッションと照らし合わせ、違えば正しいウェアハウスを返す（1回だけ従う）。
    let warehouse = typeof body.warehouse === "string" ? body.warehouse : null;
    warehouse ??= (
      await fromAccount(() => d.account.sessionInfo(key), d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS)
    ).warehouse;
    return runOnWarehouse(d, key, sql, warehouse);
  });

  return app;
}

async function runOnWarehouse(d: EdgeDeps, key: string, sql: string, warehouse: string | null): Promise<Response> {
  if (warehouse === null) throw edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session.");
  // 送り直しには2回まで従う（手元の写しでの早い送り直しが古かった場合に、照合した側がもう一度送り直す）。
  let res = await d.warehouse(warehouse, key, sql);
  for (let i = 0; i < 2; i++) {
    const redirect = decodeHeaderName(res.headers.get("x-shirokuma-redirect"));
    if (res.status !== 307 || redirect === null) break;
    res = await d.warehouse(redirect, key, sql, { redirected: true });
  }
  return res;
}
