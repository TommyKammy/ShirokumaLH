// 段階3E-01B-0: 隔離した観測専用の計測API。
// 既定では無効。ALLOW_DEV_SESSIONS=0、短い期限、許可した1人と1つのウェアハウスを明示したときだけ動く。
// 通常ログインの有効なSQLセッション・ACCOUNTADMIN・対象ウェアハウスの利用権限を毎回確かめ、PAT/CLIは拒否する。
// 経路(2)の計測は既存の /v1/dev/authz-probe と同じ形で、SQLは固定の "SELECT 1" だけ。文は実行しない。
import { PAT_TOKEN_PREFIX } from "./account/pat-store";
import { auditEvent, type AuditEvent } from "./audit";
import type { EdgeDeps } from "./app";
import { isNormalLoginIdentity } from "./auth/auth";
import { newToken, sessionKey } from "./auth/token";
import type { SessionIdentity, WorkbenchSession } from "./core/types";
import { CoreFailure } from "./core/wasm";
import { ACCOUNT_LOOKUP_TIMEOUT_MS, fromAccount, isWarehouseId } from "./statement";

export const OBSERVATION_ENABLED_ENV = "OBSERVATION_ENABLED" as const;
export const OBSERVATION_EXPIRES_AT_ENV = "OBSERVATION_EXPIRES_AT" as const;
export const OBSERVATION_USER_ID_ENV = "OBSERVATION_USER_ID" as const;
export const OBSERVATION_WAREHOUSE_ID_ENV = "OBSERVATION_WAREHOUSE_ID" as const;

/** 期限の上限（短い窓だけを許す）。 */
export const OBSERVATION_MAX_TTL_MS = 24 * 60 * 60 * 1000;
/** 観測用SQLセッションの発行から使える時間。 */
export const OBSERVATION_SESSION_TTL_MS = 30 * 60 * 1000;
export const OBSERVATION_TOKEN_PREFIX = "lho.";
export const OBSERVATION_PROBE_SQL = "SELECT 1";

const CLI_TOKEN_PREFIX = "lhc.";
const USER_ID_PATTERN = /^[0-9a-f]{32}$/;
const OBSERVATION_TOKEN_PATTERN = /^lho\.(0|[1-9][0-9]*)\.([A-Za-z0-9_-]{43})$/;
const MAX_BODY_BYTES = 4096;

export interface ObservationConfig {
  enabled: boolean;
  /** Unix ミリ秒。明示必須で、今から 24 時間以内。 */
  expiresAt: number;
  /** 許可する1人の SQL ユーザーID（32桁の16進）。 */
  userId: string;
  /** 許可する1つのウェアハウスのオブジェクトID（32桁の16進）。 */
  warehouseId: string;
}

export function observationConfigFromEnv(env: {
  OBSERVATION_ENABLED?: string;
  OBSERVATION_EXPIRES_AT?: string;
  OBSERVATION_USER_ID?: string;
  OBSERVATION_WAREHOUSE_ID?: string;
  ALLOW_DEV_SESSIONS?: string;
}): ObservationConfig | undefined {
  // ALLOW_DEV_SESSIONS 未指定は無効設定として閉じる（明示的な "0" だけを許す）。
  if (env.OBSERVATION_ENABLED !== "1" || env.ALLOW_DEV_SESSIONS !== "0") return undefined;
  const raw = env.OBSERVATION_EXPIRES_AT?.trim() ?? "";
  const parsed = /^(0|[1-9][0-9]*)$/.test(raw) ? Number(raw) : Number.NaN;
  const expiresAt = Number.isSafeInteger(parsed) && parsed > 0 ? parsed : Number.NaN;
  return {
    enabled: true,
    expiresAt,
    userId: env.OBSERVATION_USER_ID ?? "",
    warehouseId: env.OBSERVATION_WAREHOUSE_ID ?? "",
  };
}

function jsonError(status: number, error: string): Response {
  return Response.json(
    { error },
    { status, headers: { "cache-control": "no-store", pragma: "no-cache" } },
  );
}

function configProblem(config: ObservationConfig | undefined, now: number): string | null {
  if (config === undefined || config.enabled !== true) return "observation endpoints are disabled";
  if (
    typeof config.userId !== "string" || !USER_ID_PATTERN.test(config.userId) ||
    !isWarehouseId(config.warehouseId) ||
    !Number.isSafeInteger(config.expiresAt) || config.expiresAt <= 0
  ) {
    return "observation configuration is invalid";
  }
  if (config.expiresAt <= now) return "observation window has expired";
  if (config.expiresAt - now > OBSERVATION_MAX_TTL_MS) return "observation expiry is too far away";
  return null;
}

/** 観測API専用のSQLセッショントークン。明示ヘッダー・設定有効・dev無効のときだけ発行する。 */
export function observationSessionToken(
  d: EdgeDeps,
  requested: boolean,
  now = Date.now(),
): string | undefined {
  if (!requested || d.allowDevSessions || configProblem(d.observation, now) !== null) return undefined;
  return `${OBSERVATION_TOKEN_PREFIX}${now}.${newToken()}`;
}

export function observationTokenIssuedAt(token: string): number | null {
  const match = OBSERVATION_TOKEN_PATTERN.exec(token);
  if (match === null) return null;
  const issuedAt = Number(match[1]);
  return Number.isSafeInteger(issuedAt) && issuedAt > 0 ? issuedAt : null;
}

export function observationTokenTimeProblem(issuedAt: number, now: number): string | null {
  if (!Number.isSafeInteger(issuedAt) || issuedAt <= 0) return "observation session token is invalid";
  if (issuedAt > now) return "observation session token was issued in the future";
  if (now - issuedAt >= OBSERVATION_SESSION_TTL_MS) return "observation session has expired";
  return null;
}

interface ObservationAccess {
  key: string;
  issuedAt: number;
  userId: string;
  warehouseId: string;
}

function stateProblem(d: EdgeDeps, issuedAt: number, now: number): string | null {
  if (d.allowDevSessions) return "observation requires development sessions to be disabled";
  const problem = configProblem(d.observation, now);
  if (problem !== null) return problem;
  return observationTokenTimeProblem(issuedAt, now);
}

function accessProblem(d: EdgeDeps, access: ObservationAccess, now: number): string | null {
  const problem = stateProblem(d, access.issuedAt, now);
  if (problem !== null) return problem;
  const config = d.observation;
  if (
    config === undefined ||
    config.userId !== access.userId ||
    config.warehouseId !== access.warehouseId
  ) {
    return "observation configuration changed";
  }
  return null;
}

function validWorkbench(
  workbench: WorkbenchSession,
  identity: SessionIdentity,
  warehouseId: string,
): boolean {
  if (
    workbench.user_id !== identity.user_id ||
    workbench.role !== "ACCOUNTADMIN" ||
    !Array.isArray(workbench.active_roles) ||
    !workbench.active_roles.includes("ACCOUNTADMIN") ||
    workbench.warehouse_id !== warehouseId ||
    typeof workbench.warehouse !== "string" || workbench.warehouse === "" ||
    !Array.isArray(workbench.warehouses)
  ) {
    return false;
  }
  const target = workbench.warehouses.find((warehouse) => warehouse.warehouse_id === warehouseId);
  return target !== undefined &&
    target.name === workbench.warehouse &&
    Array.isArray(target.privileges) &&
    target.privileges.includes("USAGE");
}

/**
 * 認証・認可を済ませる。失敗は応答で返し、例外には秘密や内部の詳細を載せない。
 * ここで確かめた後だけ、計測の時間を数え始める。
 */
async function authorizeObservation(
  d: EdgeDeps,
  request: Request,
  event: AuditEvent,
): Promise<ObservationAccess | Response> {
  if (d.allowDevSessions) return jsonError(403, "observation requires development sessions to be disabled");
  const config = d.observation;
  const now = Date.now();
  const problem = configProblem(config, now);
  if (problem !== null || config === undefined) return jsonError(403, problem ?? "observation endpoints are disabled");

  const token = request.headers.get("authorization")?.match(/^Bearer\s+(\S+)$/i)?.[1];
  if (token === undefined || token.length === 0 || token.length > 512) return jsonError(401, "unauthorized");
  if (token.startsWith(PAT_TOKEN_PREFIX) || token.startsWith(CLI_TOKEN_PREFIX)) {
    return jsonError(403, "this token type is not allowed");
  }
  if (!token.startsWith(OBSERVATION_TOKEN_PREFIX)) {
    return jsonError(403, "observation session token is required");
  }
  const issuedAt = observationTokenIssuedAt(token);
  if (issuedAt === null) return jsonError(401, "unauthorized");
  const timeProblem = observationTokenTimeProblem(issuedAt, now);
  if (timeProblem !== null) return jsonError(403, timeProblem);
  if (d.account.sessionIdentity === undefined) {
    return jsonError(403, "observation authorization is not available");
  }

  const key = await sessionKey(token);
  const timeout = d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS;
  let identity: SessionIdentity;
  try {
    identity = await fromAccount(() => d.account.sessionIdentity!(key), timeout);
  } catch (error) {
    if (error instanceof CoreFailure &&
        (error.code === "OBJECT_NOT_FOUND" || error.code === "INVALID_STATE" || error.code === "INSUFFICIENT_PRIVILEGES")) {
      return jsonError(401, "unauthorized");
    }
    throw error;
  }
  // 監査には認証済みの利用者だけを載せ、トークンや要求本文は決して載せない。
  event.user_id = identity.user_id;
  event.user_name = identity.user_name;
  event.role_name = identity.role;

  if (identity.fixed_role || identity.read_only) {
    return jsonError(403, "personal access tokens and read-only sessions are not allowed");
  }
  if (
    identity.user_id !== config.userId ||
    identity.role !== "ACCOUNTADMIN" ||
    identity.warehouse_id !== config.warehouseId
  ) {
    return jsonError(403, "not permitted");
  }

  let owned = false;
  try {
    owned = await fromAccount(
      () => d.account.ownsSession(key, { issuer: identity.issuer, subject: identity.subject }, identity.user_id),
      timeout,
    );
  } catch (error) {
    if (error instanceof CoreFailure &&
        (error.code === "OBJECT_NOT_FOUND" || error.code === "INVALID_STATE" || error.code === "INSUFFICIENT_PRIVILEGES")) {
      return jsonError(403, "not permitted");
    }
    throw error;
  }
  if (!owned) return jsonError(403, "not permitted");

  let normalLogin = false;
  try {
    normalLogin = await isNormalLoginIdentity(d.auth, { issuer: identity.issuer, subject: identity.subject });
  } catch {
    return jsonError(503, "observation authorization is unavailable");
  }
  if (!normalLogin) return jsonError(403, "not permitted");

  let workbench: WorkbenchSession;
  try {
    workbench = await fromAccount(() => d.account.workbenchSession(key), timeout);
  } catch (error) {
    if (error instanceof CoreFailure &&
        (error.code === "OBJECT_NOT_FOUND" || error.code === "INVALID_STATE" || error.code === "INSUFFICIENT_PRIVILEGES")) {
      return jsonError(403, "not permitted");
    }
    throw error;
  }
  if (!validWorkbench(workbench, identity, config.warehouseId)) return jsonError(403, "not permitted");

  event.user_name = identity.user_name;
  event.role_name = workbench.role ?? identity.role;
  event.warehouse_id = config.warehouseId;
  event.warehouse_name = workbench.warehouse ?? "";
  const access: ObservationAccess = {
    key,
    issuedAt,
    userId: config.userId,
    warehouseId: config.warehouseId,
  };
  const lateProblem = accessProblem(d, access, Date.now());
  if (lateProblem !== null) return jsonError(403, lateProblem);
  return access;
}

async function readJsonObject(request: Request): Promise<Record<string, unknown> | null> {
  const text = await request.text().catch(() => null);
  if (text === null || new TextEncoder().encode(text).byteLength > MAX_BODY_BYTES) return null;
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return null;
  }
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

async function parseProbeBody(request: Request, warehouseId: string): Promise<{ check: boolean } | Response> {
  const body = await readJsonObject(request);
  if (body === null) return jsonError(400, "invalid request");
  const fields = new Set(["path", "sql", "check", "warehouse_id"]);
  if (Object.keys(body).some((key) => !fields.has(key))) return jsonError(400, "invalid request");
  if (body.path !== undefined && body.path !== 2) return jsonError(400, "path is fixed to 2");
  if (body.sql !== undefined && body.sql !== OBSERVATION_PROBE_SQL) return jsonError(400, "sql is fixed");
  if (typeof body.check !== "boolean") return jsonError(400, "check must be a boolean");
  if (!isWarehouseId(body.warehouse_id)) return jsonError(400, "warehouse_id is required");
  if (body.warehouse_id !== warehouseId) return jsonError(403, "not permitted");
  return { check: body.check };
}

async function parsePlacementBody(request: Request, warehouseId: string): Promise<true | Response> {
  const body = await readJsonObject(request);
  if (body === null) return jsonError(400, "invalid request");
  const keys = Object.keys(body);
  if (keys.length !== 1 || keys[0] !== "warehouse_id") return jsonError(400, "warehouse_id only");
  if (!isWarehouseId(body.warehouse_id)) return jsonError(400, "warehouse_id is required");
  if (body.warehouse_id !== warehouseId) return jsonError(403, "not permitted");
  return true;
}

export async function observationAuthzProbe(
  d: EdgeDeps,
  request: Request,
  event: AuditEvent,
): Promise<Response> {
  const access = await authorizeObservation(d, request, event);
  if (access instanceof Response) return access;
  const body = await parseProbeBody(request, access.warehouseId);
  if (body instanceof Response) return body;
  // 本文の読み取りなどの待ちの後も、設定と期限・発行時刻を確かめ直す。
  const beforeProbe = accessProblem(d, access, Date.now());
  if (beforeProbe !== null) return jsonError(403, beforeProbe);

  // 既存の /v1/dev/authz-probe の経路(2)と同じ計測とヘッダー（認証後から数える）。
  const started = performance.now();
  const res = await d.warehouse(
    access.warehouseId,
    access.key,
    OBSERVATION_PROBE_SQL,
    { probe: body.check ? "with" : "without" },
  );
  const elapsed = (performance.now() - started).toFixed(3);
  const afterProbe = accessProblem(d, access, Date.now());
  if (afterProbe !== null) {
    await res.body?.cancel().catch(() => {});
    return jsonError(403, afterProbe);
  }
  const timed = new Response(res.body, res);
  timed.headers.set("x-shirokuma-server-ms", elapsed);
  return timed;
}

export async function observationPlacement(
  d: EdgeDeps,
  request: Request,
  event: AuditEvent,
): Promise<Response> {
  const access = await authorizeObservation(d, request, event);
  if (access instanceof Response) return access;
  const body = await parsePlacementBody(request, access.warehouseId);
  if (body instanceof Response) return body;
  const beforePlacement = accessProblem(d, access, Date.now());
  if (beforePlacement !== null) return jsonError(403, beforePlacement);
  if (d.placement === undefined) return jsonError(404, "placement is not available here");
  const cf = (request as Request & { cf?: { colo?: string } }).cf;
  const placement = (await d.placement(access.warehouseId)) as object;
  const afterPlacement = accessProblem(d, access, Date.now());
  if (afterPlacement !== null) return jsonError(403, afterPlacement);
  return Response.json({ request_colo: cf?.colo ?? null, ...placement });
}

export function observationAuditEvent(endpoint: "AUTHZ_PROBE" | "PLACEMENT"): AuditEvent {
  const event = auditEvent("OBSERVATION", "SQL");
  event.object_name = endpoint;
  return event;
}
