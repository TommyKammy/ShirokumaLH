// AI 入力の引数列 SELECT を実行したときの元データの束縛を、再照合できる形で返す。
// 揮発する問い合わせ ID・タグ・時間上限は含めず、保存結果・システムビュー・ステージ・ストリーム・シーケンスは対象外にする。
import type { ResultAuthorization, WarehouseRequest } from "../core/types";
import { parseMlAction } from "../ml/contracts";

interface ViewLike {
  name?: unknown;
  metadata?: unknown;
  bindings?: unknown;
  views?: unknown;
  saved?: unknown;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.length > 0;
}

function isNonNegativeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function validAuthorization(value: unknown): value is ResultAuthorization {
  if (!isRecord(value)) return false;
  if (value.time_dependent_policy !== false) return false;
  if (!isNonEmptyString(value.user_id) || !isNonEmptyString(value.primary_role_id)) return false;
  if (!isNonNegativeInteger(value.grants_version)) return false;
  if (
    !Array.isArray(value.effective_role_ids) ||
    value.effective_role_ids.length === 0 ||
    value.effective_role_ids.some(role => !isNonEmptyString(role))
  ) return false;
  if (!Array.isArray(value.object_versions)) return false;
  for (const entry of value.object_versions) {
    if (
      !Array.isArray(entry) ||
      entry.length !== 2 ||
      !isNonEmptyString(entry[0]) ||
      !isNonNegativeInteger(entry[1])
    ) return false;
  }
  return true;
}

function validSecurity(value: unknown): value is WarehouseRequest["security"] {
  if (!isRecord(value)) return false;
  if (!isNonEmptyString(value.user) || !isNonEmptyString(value.role)) return false;
  if (!Array.isArray(value.roles) || value.roles.length === 0 || value.roles.some(role => !isNonEmptyString(role))) return false;
  if (value.sequences !== undefined) {
    if (!isRecord(value.sequences) || Object.values(value.sequences).some(version => !isNonNegativeInteger(version))) return false;
  }
  if (value.ranges !== undefined && !isRecord(value.ranges)) return false;
  if (value.functions !== undefined && !isRecord(value.functions)) return false;
  return true;
}

function hasNamespace(value: unknown, namespace: string): boolean {
  return typeof value === "object" && value !== null && (value as { namespace?: unknown }).namespace === namespace;
}

function isUnsupportedView(view: unknown): boolean {
  if (typeof view !== "object" || view === null) return true;
  const v = view as ViewLike;
  if (v.saved !== undefined && v.saved !== null) return true;
  const name = typeof v.name === "string" ? v.name : "";
  // 保存結果のビュー。
  if (/^SHIROKUMA\.HISTORY_INTERNAL\.(?:RESULT_SCAN|GET_QUERY_OPERATOR_STATS|LAST_QUERY_ID)_(?:LAST|[0-9A-F]{32})$/.test(name)) return true;
  // 制御プレーンが行を埋めたメタデータビュー。
  if (v.metadata !== undefined && v.metadata !== null) return true;
  const isolatedFunction = name.startsWith("SHIROKUMA.FUNCTION_INTERNAL.F") &&
    /^[0-9]+$/.test(name.slice("SHIROKUMA.FUNCTION_INTERNAL.F".length));
  if (!isolatedFunction && name.startsWith("SHIROKUMA.")) return true;
  if (Array.isArray(v.bindings) && v.bindings.some(binding => hasNamespace(binding, "__audit__"))) return true;
  if (Array.isArray(v.views) && v.views.some(isUnsupportedView)) return true;
  return false;
}

export function aiSourceProof(request: WarehouseRequest): string | null {
  if (!isRecord(request)) return null;
  const authorization = request.result_authorization;
  if (!validAuthorization(authorization)) return null;
  if (typeof request.sql !== "string" || request.sql.trim().length === 0) return null;
  if (!validSecurity(request.security)) return null;
  if (request.operation_id != null) return null;
  if (request.stages !== undefined && !Array.isArray(request.stages)) return null;
  if (request.streams !== undefined && !Array.isArray(request.streams)) return null;
  if ((request.stages?.length ?? 0) > 0 || (request.streams?.length ?? 0) > 0) return null;
  if (request.security.sequences && Object.keys(request.security.sequences).length > 0) return null;
  if (!Array.isArray(request.bindings) || !Array.isArray(request.views)) return null;
  if (request.bindings.some(binding => hasNamespace(binding, "__audit__"))) return null;
  if (request.views.some(isUnsupportedView)) return null;
  let ml: ReturnType<typeof parseMlAction> | undefined;
  if (request.ml !== undefined) {
    ml = parseMlAction(request.ml);
    if (ml === null) return null;
  }
  const cache = request.result_cache;
  return JSON.stringify([
    request.sql,
    authorization,
    request.bindings,
    request.views,
    request.security,
    cache?.tables ?? [],
    cache?.params ?? {},
    cache?.database_id ?? null,
    cache?.schema_id ?? null,
    ...(ml === undefined ? [] : [ml]),
  ]);
}
