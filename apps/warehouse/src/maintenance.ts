// 管理用のオンデマンドContainer（ADR-0003、3B-01）。
//
// SQL実行用のWarehouse DO・エンジンとは別のDO/イメージで、内部のサービスバインディングから
// `Authorization: Bearer <GC_TOKEN>` の付いた `POST /gc` だけを受け付ける。Containerは
// `--gc-http`（既存の保守プロトコル: clone / plan / sweep）で起動し、起動・処理・停止のたびに
// Budget DOの `management` 稼働として台帳に記録する。秘密の値や要求本文はログに出さない。
import type { InstanceType } from "./budget";
import type { StartResult, StoredLease } from "./controller";
import { catalogFromEnv, engineEnv } from "./engine-env";
import type { Env } from "./env";

/** Budget DOの台帳で管理用を識別する名前（通常のウェアハウス名は `...@size`、これはルートから作れない形）。 */
export const MAINTENANCE_IDENTITY = "account-maintenance";
/** 管理用のDOの名前（名前空間の中で1つだけ。idFromNameで固定する）。 */
export const MAINTENANCE_DO_NAME = "account-maintenance";
/** wrangler.jsonc の管理用Containerのイメージのキー。 */
export const MAINTENANCE_IMAGE = "maintenance";
/** 管理用Containerの待受ポート（Dockerfile.maintenance の SHIROKUMA_GC_LISTEN と一致させる）。 */
export const MAINTENANCE_PORT = 18085;
export const MAINTENANCE_PATH = "/gc";
export const MAINTENANCE_INSTANCE_TYPE: InstanceType = "lite";
export const MAINTENANCE_READY_TIMEOUT_MS = 60_000;
/** DOが作り直されたときに、古いContainerを放置しないための上限（ミリ秒）。 */
export const MAINTENANCE_INACTIVITY_TIMEOUT_MS = 20 * 60_000;

const encoder = new TextEncoder();

/** 管理用の認証。秘密が未設定・短すぎる場合も含めて fail closed。 */
export async function maintenanceAuthorized(request: Request, token: string | undefined): Promise<boolean> {
  if (typeof token !== "string" || token.length < 32) return false;
  const header = request.headers.get("authorization") ?? "";
  const given = header.startsWith("Bearer ") ? header.slice(7) : "";
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", encoder.encode(given)),
    crypto.subtle.digest("SHA-256", encoder.encode(token)),
  ]);
  const x = new Uint8Array(a);
  const y = new Uint8Array(b);
  let diff = 0;
  for (let i = 0; i < x.length; i++) diff |= x[i]! ^ y[i]!;
  return diff === 0;
}

export type MaintenanceConfigFailure = "token" | "catalog" | "bucket" | "storage";

export interface MaintenanceSettings {
  token: string;
  bucket: string;
  containerEnv: Record<string, string>;
}

export type MaintenanceSettingsResult =
  | { ok: true; settings: MaintenanceSettings }
  | { ok: false; reason: MaintenanceConfigFailure };

/**
 * 管理用Containerに渡す設定をWorkerの環境から作る。足りない設定ではContainerを起動せず拒否する。
 * GC（crates/engine/src/gc.rs）は専用バケットと明示的なS3の資格情報を要求するので、カタログの設定だけでは足りない。
 */
export function maintenanceSettings(env: Env): MaintenanceSettingsResult {
  const token = env.GC_TOKEN;
  if (typeof token !== "string" || token.length < 32) return { ok: false, reason: "token" };
  const catalog = catalogFromEnv(env);
  if (catalog === null) return { ok: false, reason: "catalog" };
  const bucket = env.SHIROKUMA_GC_BUCKET?.trim();
  if (!bucket || bucket.includes("/")) return { ok: false, reason: "bucket" };
  const access = env.SHIROKUMA_S3_ACCESS_KEY_ID;
  const secret = env.SHIROKUMA_S3_SECRET_ACCESS_KEY;
  if (!access || !access.trim() || !secret || !secret.trim()) return { ok: false, reason: "storage" };
  const containerEnv: Record<string, string> = {
    ...engineEnv(MAINTENANCE_INSTANCE_TYPE, catalog, 1),
    SHIROKUMA_GC_BUCKET: bucket,
    SHIROKUMA_GC_TOKEN: token,
    SHIROKUMA_GC_LISTEN: `0.0.0.0:${MAINTENANCE_PORT}`,
    SHIROKUMA_S3_ACCESS_KEY_ID: access,
    SHIROKUMA_S3_SECRET_ACCESS_KEY: secret,
  };
  const region = env.SHIROKUMA_S3_REGION?.trim();
  if (region) containerEnv.SHIROKUMA_S3_REGION = region;
  const endpoint = env.SHIROKUMA_S3_ENDPOINT?.trim();
  if (endpoint) containerEnv.SHIROKUMA_S3_ENDPOINT = endpoint;
  const pathStyle = env.SHIROKUMA_S3_PATH_STYLE?.trim();
  if (pathStyle) containerEnv.SHIROKUMA_S3_PATH_STYLE = pathStyle;
  return { ok: true, settings: { token, bucket, containerEnv } };
}

export type MaintenanceStage = "clone" | "plan" | "sweep";

/** 既存の保守プロトコルの3段階だけを通す。ほかのJSONや段階はContainerに転送しない。 */
export function parseMaintenanceStage(body: string):
  | { ok: true; stage: MaintenanceStage }
  | { ok: false } {
  let value: unknown;
  try {
    value = JSON.parse(body);
  } catch {
    return { ok: false };
  }
  if (typeof value !== "object" || value === null || Array.isArray(value)) return { ok: false };
  const stage = (value as { stage?: unknown }).stage;
  if (stage !== "clone" && stage !== "plan" && stage !== "sweep") return { ok: false };
  return { ok: true, stage };
}

export function maintenanceJson(body: unknown, status = 200, headers?: Record<string, string>): Response {
  return Response.json(body, {
    status,
    headers: { "cache-control": "no-store", ...(headers ?? {}) },
  });
}

/**
 * Warehouse Workerの内部入口。既存のAccountと同じ `GC_SERVICE` サービスバインディングから呼ばれ、
 * 認証・設定・本文の段階を確認してから固定のDO（1つ）へ渡す。認証前にDOやContainerに触れない。
 */
export async function handleMaintenanceRequest(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  if (url.pathname !== MAINTENANCE_PATH || url.search !== "") return maintenanceJson({ error: "not_found" }, 404);
  if (request.method !== "POST") return maintenanceJson({ error: "method_not_allowed" }, 405, { allow: "POST" });
  if (env.ACCOUNT_MAINTENANCE_FROZEN === "1") return maintenanceJson({ error: "maintenance_frozen" }, 503);
  const config = maintenanceSettings(env);
  if (!config.ok) return maintenanceJson({ error: "maintenance_unavailable" }, 503);
  if (!(await maintenanceAuthorized(request, config.settings.token))) {
    return maintenanceJson({ error: "unauthorized" }, 401);
  }
  const body = await request.text();
  const parsed = parseMaintenanceStage(body);
  if (!parsed.ok) return maintenanceJson({ error: "invalid_request" }, 400);
  const namespace = env.MAINTENANCE;
  if (!namespace) return maintenanceJson({ error: "maintenance_unavailable" }, 503);
  const stub = namespace.get(namespace.idFromName(MAINTENANCE_DO_NAME));
  try {
    return await stub.fetch(
      new Request(`https://${MAINTENANCE_DO_NAME}${MAINTENANCE_PATH}`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${config.settings.token}`,
        },
        body,
      }),
    );
  } catch {
    return maintenanceJson({ error: "maintenance_unavailable" }, 503);
  }
}

export interface MaintenanceReply {
  status: number;
  body: string;
  contentType: string | null;
}

export interface MaintenanceControllerPort {
  start(instanceType: InstanceType, source: "image"): Promise<StartResult>;
  enforceMaxRun(leaseId: string): Promise<boolean>;
}

export interface MaintenanceRunDeps {
  settings: MaintenanceSettings;
  body: string;
  stage: MaintenanceStage;
  controller: MaintenanceControllerPort;
  storedLease: () => Promise<StoredLease | undefined>;
  forward: (body: string, token: string) => Promise<MaintenanceReply>;
  log: (event: Record<string, unknown>) => void;
}

async function stopAndConfirm(
  deps: MaintenanceRunDeps,
  leaseId: string,
  stage: MaintenanceStage,
  recovered: boolean,
): Promise<boolean> {
  try {
    await deps.controller.enforceMaxRun(leaseId);
  } catch {
    // 下の保存状態の確認で未確認として扱う。
  }
  let remaining: StoredLease | undefined;
  let readable = false;
  try {
    remaining = await deps.storedLease();
    readable = true;
  } catch {
    readable = false;
  }
  const stopped = readable && remaining === undefined;
  deps.log({
    event: stopped ? "maintenance_stopped" : "maintenance_stop_failed",
    lease: leaseId,
    stage,
    ...(recovered ? { recovered: true } : {}),
  });
  return stopped;
}

/**
 * 管理用の1要求を処理する（DOが直列に呼ぶ）。前の要求の停止が未確認なら先に確認し、できなければ
 * 新しいContainerを起動しない。起動はBudget DOのmanagement許可（上限・期限・停止スイッチ）を受けて行い、
 * 成功・失敗・転送失敗のどの経路でも、応答を返す前に停止と台帳の記録を試みる。
 */
export async function runMaintenanceRequest(deps: MaintenanceRunDeps): Promise<Response> {
  let pending: StoredLease | undefined;
  try {
    pending = await deps.storedLease();
  } catch {
    return maintenanceJson({ error: "maintenance_unavailable" }, 503);
  }
  if (pending !== undefined) {
    if (!(await stopAndConfirm(deps, pending.id, deps.stage, true))) {
      deps.log({ event: "maintenance_stop_pending", lease: pending.id, stage: deps.stage });
      return maintenanceJson({ error: "maintenance_stop_pending" }, 503);
    }
  }
  let started: StartResult;
  try {
    started = await deps.controller.start(MAINTENANCE_INSTANCE_TYPE, "image");
  } catch {
    deps.log({ event: "maintenance_start_failed", stage: deps.stage, reason: "controller_unavailable" });
    return maintenanceJson({ error: "maintenance_unavailable" }, 503);
  }
  if (!started.ok) {
    deps.log({ event: "maintenance_start_failed", stage: deps.stage, reason: started.reason });
    return maintenanceJson(
      { error: "maintenance_unavailable", reason: started.reason },
      started.reason === "start_failed" ? 502 : 503,
    );
  }
  const leaseId = started.lease.id;
  deps.log({
    event: "maintenance_started",
    lease: leaseId,
    stage: deps.stage,
    instance_type: MAINTENANCE_INSTANCE_TYPE,
    already_running: started.alreadyRunning,
  });
  let reply: MaintenanceReply;
  try {
    reply = await deps.forward(deps.body, deps.settings.token);
  } catch (e) {
    deps.log({
      event: "maintenance_failed",
      lease: leaseId,
      stage: deps.stage,
      error: e instanceof Error ? e.name : "unknown",
    });
    await stopAndConfirm(deps, leaseId, deps.stage, false);
    return maintenanceJson({ error: "maintenance_failed" }, 502);
  }
  deps.log({
    event: "maintenance_request",
    lease: leaseId,
    stage: deps.stage,
    status: reply.status,
  });
  await stopAndConfirm(deps, leaseId, deps.stage, false);
  const headers = new Headers();
  if (reply.contentType !== null) headers.set("content-type", reply.contentType);
  const noBody = reply.status === 204 || reply.status === 205 || reply.status === 304;
  return new Response(noBody ? null : reply.body, { status: reply.status, headers });
}
