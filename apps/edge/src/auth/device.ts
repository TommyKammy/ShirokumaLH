// RFC 8628 の固定公開クライアント。Web の Cookie や MCP のアクセストークンは発行しない。
// 認証は Better Auth、許可の状態と一回限りの交換は同じ認証 DB の条件付き更新で扱う。
import type { EdgeDeps } from "../app";
import { auditEvent, auditFailure, auditSession, audited } from "../audit";
import { PAT_TOKEN_PREFIX } from "../account/pat-store";
import type { Capability } from "../core/types";
import { CoreFailure, edgeError } from "../core/wasm";
import { fromAccount } from "../statement";
import { externalIdOf, OidcIdentityError } from "./auth";
import { capabilitiesOf, SCOPE_CAPABILITY } from "./scopes";
import { newToken, sessionKey } from "./token";

export type DeviceDB = (sql: string, ...args: (string | number)[]) => Promise<Record<string, unknown> | null>;
const CLIENT = "shirokumalh-cli";
const GRANT = "urn:ietf:params:oauth:grant-type:device_code";
const INTERVAL = 3;
const LIFETIME = 600;
const TOKEN_SECONDS = 3600;
const PREFIX = "lhc.";
const noStore = { "cache-control": "no-store", pragma: "no-cache" };

function error(error: string, status = 400) {
  return Response.json({ error }, { status, headers: noStore });
}

/** SQL API が PAT の無効・失効・期限切れに返す共通のエラー（クライアントは code を解釈する）。 */
function invalidPatToken() {
  return Response.json(
    {
      code: "INVALID_TOKEN",
      sqlstate: "28000",
      message: "Invalid or expired token.",
      error: "invalid_token",
      query_id: null,
    },
    { status: 401, headers: noStore },
  );
}

function origin(d: EdgeDeps) {
  // Host ヘッダーから承認先を決めない。MCP と CLI は同じ公開オリジンに配信する。
  return new URL(d.resource).origin;
}

function accessToken(req: Request) {
  return req.headers.get("authorization")?.match(/^Bearer\s+(\S+)$/i)?.[1];
}

function scopes(value: string) {
  const names = [...new Set(value.split(" "))];
  return names.length && names.every((s) => Object.hasOwn(SCOPE_CAPABILITY, s)) ? names : null;
}

async function identity(d: EdgeDeps, authUser: string) {
  try {
    return await externalIdOf(d.auth, authUser);
  } catch (e) {
    if (e instanceof OidcIdentityError) return null;
    throw e;
  }
}

// 1 分ごとに更新する。発行はアカウント全体、コードの照会と決定はログイン利用者ごと。
async function limit(db: DeviceDB, bucket: string, max: number) {
  const now = Date.now();
  const r = await db(
    "INSERT INTO cli_attempts(bucket,expires_at,attempts) VALUES(?,?,1) ON CONFLICT(bucket) DO UPDATE SET " +
    "attempts=CASE WHEN expires_at<=? THEN 1 ELSE attempts+1 END," +
    "expires_at=CASE WHEN expires_at<=? THEN excluded.expires_at ELSE expires_at END RETURNING attempts",
    bucket, now + 60000, now, now,
  );
  return r && Number(r.attempts) <= max;
}

async function issue(d: EdgeDeps, form: URLSearchParams) {
  const db = d.deviceDB;
  const names = scopes(form.get("scope") ?? "sql:read");
  if (!names) return error("invalid_scope");
  if (!await limit(db, "issue", 120)) return error("slow_down", 429);
  const now = Date.now();
  await db("DELETE FROM cli_attempts WHERE expires_at<=?", now);
  await db("DELETE FROM cli_device WHERE expires_at<=?", now);
  // 32文字から一様に8桁。紛らわしい 0/O と 1/I は使わない。
  const alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
  for (let i = 0; i < 3; i++) {
    const raw = Array.from(crypto.getRandomValues(new Uint8Array(8)), (v) => alphabet[v & 31]).join("");
    const code = raw.slice(0, 4) + "-" + raw.slice(4);
    const device = newToken();
    const ok = await db(
      "INSERT INTO cli_device(device_hash,code_hash,origin,scope,expires_at,poll_ms) VALUES(?,?,?,?,?,?) " +
      "ON CONFLICT DO NOTHING RETURNING status",
      await sessionKey(device), await sessionKey(code), origin(d), names.join(" "), now + LIFETIME * 1000, INTERVAL * 1000,
    );
    if (ok) return Response.json({
      device_code: device, user_code: code, verification_uri: origin(d) + "/?device=1",
      expires_in: LIFETIME, interval: INTERVAL,
    }, { headers: noStore });
  }
  return error("temporarily_unavailable", 503);
}

async function review(d: EdgeDeps, req: Request, decide: boolean) {
  if (req.headers.get("origin") !== origin(d) || !/^application\/json(?:;|$)/i.test(req.headers.get("content-type") ?? "")) {
    return error("access_denied", 403);
  }
  const bearer = accessToken(req);
  if (!bearer || bearer.startsWith(PREFIX)) return error("invalid_token", 401);
  const login = await d.auth.api.getSession({ headers: req.headers });
  if (!login) return error("invalid_token", 401);
  const db = d.deviceDB;
  if (!await limit(db, "review:" + login.user.id, 20)) return error("slow_down", 429);
  const data = await req.json().catch(() => null) as Record<string, unknown> | null;
  const code = data?.user_code;
  if (typeof code !== "string" || !/^[A-Z2-9]{4}-[A-Z2-9]{4}$/.test(code) || typeof data?.user_id !== "string") {
    return error("invalid_request");
  }
  const id = await identity(d, login.user.id);
  const session = await sessionKey(bearer);
  const user = data.user_id;
  if (!id || !await fromAccount(() => d.account.ownsSession(session, id, user))) return error("access_denied", 403);
  const external = await sessionKey(JSON.stringify([id.issuer, id.subject]));
  const reviewer = await sessionKey(JSON.stringify([login.session.id, login.user.id, external, user]));
  const key = await sessionKey(code);
  if (!decide) {
    const grant = await db(
      "UPDATE cli_device SET reviewer=?, auth_user=?, user_id=?, identity_hash=? " +
      "WHERE code_hash=? AND origin=? AND expires_at>? AND status='pending' AND (reviewer IS NULL OR reviewer=?) RETURNING scope",
      reviewer, login.user.id, user, external, key, origin(d), Date.now(), reviewer,
    );
    return grant ? Response.json({ user_code: code, scope: grant.scope, client_id: CLIENT }, { headers: noStore })
      : error("invalid_grant");
  }
  if (typeof data.approve !== "boolean" || typeof data.scope !== "string") return error("invalid_request");
  const status = data.approve ? "approved" : "denied";
  const result = await db(
    "UPDATE cli_device SET status=? WHERE code_hash=? AND origin=? AND expires_at>? AND status='pending' " +
    "AND reviewer=? AND scope=? RETURNING status",
    status, key, origin(d), Date.now(), reviewer, data.scope,
  );
  if (!result) return error("invalid_grant");
  if (status === "denied") {
    const event = auditEvent("LOGIN", "CLI");
    auditSession(event, await fromAccount(() => d.account.sessionInfo(session)));
    auditFailure(event, "ACCESS_DENIED");
    return audited(d.account, event, async () => Response.json({ status }, { headers: noStore }));
  }
  return Response.json({ status }, { headers: noStore });
}

// 許可済みの回答が競合しても、実際にセッションを発行できるのは条件付き更新に成功した1件だけ。
async function poll(d: EdgeDeps, form: URLSearchParams) {
  if (form.get("grant_type") !== GRANT) return error("unsupported_grant_type");
  const device = form.get("device_code");
  if (!device || !/^[\w-]{43}$/.test(device)) return error("invalid_grant");
  const db = d.deviceDB;
  const key = await sessionKey(device);
  const now = Date.now();
  const record = await db(
    "UPDATE cli_device SET early=(next_poll>?), " +
    "poll_ms=poll_ms+CASE WHEN next_poll>? THEN 5000 ELSE 0 END, " +
    "next_poll=?+poll_ms+CASE WHEN next_poll>? THEN 5000 ELSE 0 END " +
    "WHERE device_hash=? AND origin=? AND status!='issued' RETURNING status,expires_at,early",
    now, now, now, now, key, origin(d),
  );
  if (!record) return error("invalid_grant");
  if (Number(record.expires_at) <= now) return error("expired_token");
  if (record.status === "denied") return error("access_denied");
  if (record.early) return error("slow_down");
  if (record.status !== "approved") return error("authorization_pending");
  const token = PREFIX + newToken();
  const hash = await sessionKey(token);
  const grant = await db(
    "UPDATE cli_device SET status='issued',token_hash=?,expires_at=? " +
    "WHERE device_hash=? AND origin=? AND status='approved' AND expires_at>? RETURNING auth_user,user_id,identity_hash,scope",
    hash, now + TOKEN_SECONDS * 1000, key, origin(d), Date.now(),
  );
  if (!grant || typeof grant.auth_user !== "string" || typeof grant.user_id !== "string") return error("invalid_grant");
  const event = auditEvent("LOGIN", "CLI");
  return audited(d.account, event, async () => {
    const id = await identity(d, String(grant.auth_user));
    if (!id || await sessionKey(JSON.stringify([id.issuer, id.subject])) !== grant.identity_hash) return error("access_denied");
    const login = await fromAccount(() => d.account.login("cli:" + hash, id, null));
    if (login.kind !== "session" || login.session.user_id !== grant.user_id) return error("access_denied");
    auditSession(event, login.session);
    return Response.json({
      access_token: token, scope: grant.scope, token_type: "Bearer", expires_in: TOKEN_SECONDS,
    }, { headers: noStore });
  });
}

export async function deviceRequest(d: EdgeDeps, req: Request, action: string): Promise<Response> {
  if (action === "logout") {
    const token = accessToken(req);
    if (!token?.startsWith(PREFIX)) return error("invalid_token", 401);
    const found = await d.deviceDB(
      "DELETE FROM cli_device WHERE token_hash=? AND origin=? AND status='issued' RETURNING status",
      await sessionKey(token), origin(d),
    );
    return found ? new Response(null, { status: 204, headers: noStore }) : error("invalid_token", 401);
  }
  if (action === "verify" || action === "decision") return review(d, req, action === "decision");
  if (action !== "device" && action !== "token") return error("invalid_request", 404);
  if (!/^application\/x-www-form-urlencoded(?:;|$)/i.test(req.headers.get("content-type") ?? "")) return error("invalid_request");
  const form = new URLSearchParams(await req.text());
  const fields = action === "device" ? ["client_id", "scope"] : ["client_id", "device_code", "grant_type"];
  for (const key of form.keys()) if (!fields.includes(key) || form.getAll(key).length !== 1) return error("invalid_request");
  if (form.get("client_id") !== CLIENT) return error("invalid_client");
  return action === "device" ? issue(d, form) : poll(d, form);
}

// CLI のセッション鍵は通常の SHA-256 の16進表記と異なる名前空間に置く。
// SQL の経路ヘッダー、アップロード用の入口などからスコープ検査を回避できないようにする。
export type SqlAccess =
  | { key: string; allowed?: Capability[]; pat?: { id: string; role: string; user_id: string } }
  | Response;

export async function sqlAccess(d: EdgeDeps, token: string): Promise<SqlAccess> {
  if (token.startsWith(PAT_TOKEN_PREFIX)) {
    if (d.account.patAccess === undefined) return invalidPatToken();
    const hash = await sessionKey(token);
    const access = await fromAccount(() => d.account.patAccess!(hash));
    if (access === null) return invalidPatToken();
    return {
      key: access.key,
      allowed: ["read"],
      pat: { id: access.id, role: access.role, user_id: access.user_id },
    };
  }
  const hash = await sessionKey(token);
  if (!token.startsWith(PREFIX)) return { key: hash };
  const row = await d.deviceDB(
    "SELECT scope,auth_user,user_id,identity_hash FROM cli_device WHERE token_hash=? AND origin=? AND status='issued' AND expires_at>?",
    hash, origin(d), Date.now(),
  );
  if (!row || typeof row.auth_user !== "string" || typeof row.user_id !== "string") return error("invalid_token", 401);
  const names = scopes(String(row.scope));
  const key = "cli:" + hash;
  const user = row.user_id;
  const id = await identity(d, row.auth_user);
  if (!id || !names || await sessionKey(JSON.stringify([id.issuer, id.subject])) !== row.identity_hash ||
    !await fromAccount(() => d.account.ownsSession(key, id, user))) return error("invalid_token", 401);
  return { key, allowed: capabilitiesOf(names) };
}

/** PAT と CLI のトークンを発行・失効の入口に使わない（既存の対話 SQL セッションだけ）。 */
export async function interactiveSqlAccess(d: EdgeDeps, token: string): Promise<{ key: string } | Response> {
  if (token.startsWith(PAT_TOKEN_PREFIX) || token.startsWith(PREFIX)) {
    return invalidPatToken();
  }
  const access = await sqlAccess(d, token);
  if (access instanceof Response) return access;
  if (access.allowed !== undefined || access.pat !== undefined || access.key.startsWith("cli:")) {
    return invalidPatToken();
  }
  try {
    await fromAccount(
      () => d.account.sessionInfo(access.key),
      d.accountLookupTimeoutMs ?? 5_000,
    );
  } catch (e) {
    if (e instanceof CoreFailure && (e.code === "OBJECT_NOT_FOUND" || e.code === "INVALID_STATE")) {
      return invalidPatToken();
    }
    throw e;
  }
  return { key: access.key };
}

export function checkPageScope(allowed?: Capability[]) {
  if (allowed && !allowed.includes("read")) throw edgeError("INSUFFICIENT_PRIVILEGES", "Read scope is required.");
}
