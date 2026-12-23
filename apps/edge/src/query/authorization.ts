import type { WarehouseRequest } from "../core/types";

async function digestText(text: string): Promise<string> {
  const bytes = new TextEncoder().encode(text);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
}

/** 実行時と再取得時の束縛を同じ形で比較する。SQLやポリシーの定義を公開用のトークンに入れない。 */
export async function resultFingerprint(request: WarehouseRequest): Promise<string | null> {
  const proof = request.result_authorization;
  if (!proof || proof.time_dependent_policy || request.operation_id !== null) return null;
  return digestText(JSON.stringify([
    proof, request.sql, request.security, request.bindings, request.views,
  ]));
}

/**
 * 結果キャッシュの索引キー。SQL・識別子・束縛をそのまま保存先のキーに出さず、
 * それらの完全な束縛と依存データの版からSHA-256を作る。
 */
export async function resultCacheKey(
  warehouse: string,
  sql: string,
  request: WarehouseRequest,
): Promise<string | null> {
  const cache = request.result_cache;
  if (!cache?.eligible || !request.result_authorization || request.result_authorization.time_dependent_policy) {
    return null;
  }
  return digestText(JSON.stringify({
    version: 1,
    warehouse,
    sql,
    bound_sql: request.sql,
    bindings: request.bindings,
    views: request.views,
    security: request.security,
    rows_per_resultset: request.rows_per_resultset ?? 0,
    result_authorization: request.result_authorization,
    tables: cache.tables,
    params: cache.params ?? {},
    database_id: cache.database_id ?? null,
    schema_id: cache.schema_id ?? null,
  }));
}

/** 内部の記録。マッピングテーブルの64ビットの版はエンジンで照合するまで文字列として保つ。 */
export interface SavedQueryAccess {
  /** 再認可時も OFFSET と保持期間は結果を作った文の開始時刻を基準にする。 */
  startedMs?: number;
  sql: string;
  fingerprint: string;
  mappingPins: string | null;
}

/** 版の情報がない旧エンジンや時刻依存ポリシーの応答は、初回ストリームだけを渡す。 */
export async function savedQueryAccess(sql: string, request: WarehouseRequest, response: Response): Promise<SavedQueryAccess | null> {
  const pins = response.headers.get("x-shirokuma-internal-mapping-pins");
  if (pins === null || !response.ok) return null;
  const fingerprint = await resultFingerprint(request);
  if (!fingerprint) return null;
  const access: SavedQueryAccess = { sql, fingerprint, mappingPins: pins === "[]" ? null : pins };
  for (const binding of request.bindings) {
    const started = (binding as {history?: {started_ms: number}}).history?.started_ms;
    if (started !== undefined) {
      access.startedMs = started;
      break;
    }
  }
  return access;
}
