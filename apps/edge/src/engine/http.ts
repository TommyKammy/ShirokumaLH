// ネイティブ版のエンジンサーバー（crates/server）にHTTPで送る（段階0の計画09）。
//
// ネイティブ版のエッジ（Node）は、いつもこれを使う。Workers版のエッジは、開発用に `ENGINE_URL` を与えたときだけ
// これを使う（ContainerのDOを通らずに、手元のネイティブ版のエンジンにつなぐ。両ターゲットに同じ契約テストを流すため）。
// エンジンは常に動いているプロセスなので、起動の代わりに生存確認だけをする。サイズは区別しない（すべてのサイズを
// 同じエンジンで動かす。サイズごとにプロセスを起動するのは node/processes.ts）。
import type { CreateProof, ColumnChangeResult, PendingColumns, PendingTable, WarehouseRequest } from "../core/types";
import { CoreFailure, edgeError } from "../core/wasm";
import type { EnginePort } from "../warehouse/gate";

export class HttpEngine implements EnginePort {
  constructor(
    private readonly baseUrl: string,
    // 包んで呼ぶ（workerdでは、グローバルの fetch を別のオブジェクトのメソッドとして呼ぶと Illegal invocation になる）。
    private readonly fetchImpl: typeof fetch = (input, init) => fetch(input, init),
  ) {}

  private url(path: string): string {
    return new URL(path, this.baseUrl.endsWith("/") ? this.baseUrl : `${this.baseUrl}/`).toString();
  }

  async ensureRunning(_size?: string): Promise<void> {
    let ok = false;
    try {
      ok = (await this.fetchImpl(this.url("healthz"))).ok;
    } catch {
      ok = false;
    }
    if (!ok) throw edgeError("WAREHOUSE_SUSPENDED", `the engine at ${this.baseUrl} is not reachable`);
  }

  /**
   * エンジンは常に動いているプロセス（開発用の共有のエンジン・ENGINE_URL）なので、止めない。起動・停止は
   * カタログの状態遷移だけになる（Workers版とネイティブ版で同じ遷移）。
   */
  async stop(_size?: string): Promise<void> {}

  execute(_size: string, request: WarehouseRequest): Promise<Response> {
    return this.fetchImpl(this.url("v1/statements"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    });
  }

  async checkMappingPins(_size: string, pins: string): Promise<boolean> {
    return mappingPinsMatch(await this.fetchImpl(this.url("v1/query-results/check-mappings"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: pins,
    }));
  }

  async profile(_size: string, queryId: string): Promise<string | null> {
    const res = await this.fetchImpl(this.url(`v1/profiles/${encodeURIComponent(queryId)}`), { method: "POST" });
    return res.ok ? await res.text() : null;
  }

  /** 送った文の中断（POST /v1/statements/{query_id}/cancel）。 */
  async cancel(_size: string, queryId: string, reason?: "abort" | "monitor"): Promise<void> {
    const query = reason === "monitor" ? "?reason=monitor" : "";
    const res = await this.fetchImpl(this.url(`v1/statements/${encodeURIComponent(queryId)}/cancel${query}`), { method: "POST" });
    if (!res.ok) {
      await res.body?.cancel().catch(() => {});
      throw edgeError("INTERNAL_ERROR", "The engine could not cancel the statement.");
    }
  }

  async insertStep(request: import("../core/types").InsertEngineRequest): Promise<string> {
    return insertReply(await this.fetchImpl(this.url("v1/operations/insert"), {
      method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(request),
    }));
  }

  async reconcileData(intent: import("../core/types").DataIntent): Promise<string> {
    return recoveryProof(await this.fetchImpl(this.url("v1/operations/reconcile"), {
      method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(intent),
    }));
  }

  /** CREATE TABLE のIceberg側の作成（POST /v1/tables）。作ったテーブルの版を返す。 */
  async createTable(pending: PendingTable): Promise<CreateProof | number | undefined> {
    const res = await this.fetchImpl(this.url("v1/tables"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        namespace: pending.namespace,
        table: pending.physical,
        columns: pending.columns,
        row_identity: pending.row_identity,
        operation_id: pending.operation,
        child_id: 0,
      }),
    });
    if (!res.ok) {
      const text = await res.text();
      throw engineFailure(res, text, "The engine could not create the table.");
    }
    const body = await res.json() as { table_uuid?: unknown; schema_id?: unknown } | null;
    if (
      typeof body?.table_uuid === "string" &&
      /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(body.table_uuid) &&
      typeof body.schema_id === "number" &&
      Number.isInteger(body.schema_id) && body.schema_id >= 0
    ) {
      return { table_uuid: body.table_uuid, schema_id: body.schema_id };
    }
    return createdSchemaId(body);
  }

  async findCreated(pending: PendingTable): Promise<CreateProof | null> {
    return createdProof(await this.fetchImpl(this.url("v1/tables/find-created"), {
      method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(createLookup(pending)),
    }));
  }

  /** 列の変更のIcebergへのコミット（POST /v1/tables/{ns}/{table}/columns）。 */
  async alterColumns(pending: PendingColumns): Promise<ColumnChangeResult> {
    const res = await this.fetchImpl(this.url(columnsPath(pending)), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: columnsBody(pending),
    });
    return columnsResult(res);
  }

  /** Stream の元表の確定済みの版（POST /v1/streams/inspect）。 */
  async streamSource(request: { namespace: string; table: string }): Promise<import("../core/types").StreamSourceProof> {
    const res = await this.fetchImpl(this.url("v1/streams/inspect"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    });
    return streamSourceProof(res);
  }
}

export async function streamSourceProof(res: Response): Promise<import("../core/types").StreamSourceProof> {
  const text = await res.text();
  let body: unknown;
  try {
    body = JSON.parse(text);
  } catch {
    body = undefined;
  }
  if (!res.ok) throw engineFailure(res, text, "The engine could not inspect the stream source.");
  const r = body as { table_uuid?: unknown; snapshot_id?: unknown; schema_id?: unknown };
  if (
    typeof r?.table_uuid !== "string" ||
    (r.snapshot_id !== null && typeof r.snapshot_id !== "string") ||
    typeof r?.schema_id !== "number"
  ) {
    throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Invalid stream source version.");
  }
  return { table_uuid: r.table_uuid, snapshot_id: r.snapshot_id as string | null, schema_id: r.schema_id };
}

/** エンジンが明示的に照合できたときだけ保存結果を返す。 */
export async function mappingPinsMatch(response: Response): Promise<boolean> {
  if (response.status === 404) return false;
  if (!response.ok) throw edgeError("AUTHORIZATION_UNAVAILABLE", "Could not verify mapping table versions.");
  return (await response.json()) === true;
}

/** Pass proof JSON to the ledger verbatim, preserving 64-bit Iceberg snapshot IDs. */
export async function recoveryProof(res: Response): Promise<string> {
  if (!res.ok) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Could not inspect the catalog. The operation remains quarantined.");
  return res.text();
}

/** 作成の応答（固定した版）のschema ID。 */
export function createLookup(pending: PendingTable) {
  return { namespace: pending.namespace, table: pending.physical, operation_id: pending.operation };
}

export async function createdProof(response: Response): Promise<CreateProof | null> {
  if (!response.ok) throw edgeError("OPERATION_OUTCOME_UNKNOWN", "The creation evidence is unavailable.");
  const proof = await response.json() as CreateProof | null;
  if (proof === null) return null;
  if (typeof proof.table_uuid !== "string" || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(proof.table_uuid) ||
      !Number.isInteger(proof.schema_id) || proof.schema_id < 0 || proof.schema_id > 2147483647) {
    throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Invalid creation evidence.");
  }
  return proof;
}

export function createdSchemaId(body: unknown): number | undefined {
  const id = (body as { schema_id?: unknown } | null)?.schema_id;
  return typeof id === "number" ? id : undefined;
}

export function columnsPath(pending: PendingColumns): string {
  return `v1/tables/${encodeURIComponent(pending.namespace)}/${encodeURIComponent(pending.physical)}/${pending.mode ? "column-step" : "columns"}`;
}

export function columnsBody(pending: PendingColumns): string {
  return JSON.stringify({
    mode: pending.mode,
    change: pending.change,
    expected_schema_id: pending.expected_schema_id,
    operation_id: pending.operation,
    child_id: 0,
  });
}

/** エンジンのエラー本文を、コードと安全な定型文だけにして返す。生の本文や URL は返さない。 */
export function engineFailure(response: Response, text: string, fallback = "The engine rejected the query."): CoreFailure {
  let body: unknown;
  try {
    body = JSON.parse(text);
  } catch {
    body = undefined;
  }
  const e = body as { code?: unknown; sqlstate?: unknown } | undefined;
  if (
    typeof e?.code === "string" &&
    /^[A-Z][A-Z0-9_]{0,63}$/.test(e.code) &&
    typeof e?.sqlstate === "string" &&
    /^[0-9A-Z]{5}$/.test(e.sqlstate) &&
    Number.isInteger(response.status) &&
    response.status >= 400 &&
    response.status <= 599
  ) {
    const message = e.code === "POLICY_VIOLATION"
      ? "An error occurred while evaluating a protected object."
      : e.code === "SEQUENCE_EXHAUSTED"
        ? "The sequence is exhausted."
        : `The statement failed (${e.code}).`;
    return new CoreFailure({ code: e.code, sqlstate: e.sqlstate, message, status: response.status });
  }
  return edgeError("INTERNAL_ERROR", fallback);
}

/** エンジンの応答を結果にする。エンジンのエラー（`{ code, message }`）はそのコードで返す。 */
export async function columnsResult(res: Response): Promise<ColumnChangeResult> {
  const text = await res.text();
  let body: unknown;
  try {
    body = JSON.parse(text);
  } catch {
    body = undefined;
  }
  if (!res.ok) throw engineFailure(res, text, "The engine could not change the columns.");
  const r = body as { checked_snapshot?:unknown; table_uuid?:unknown; schema_id?: unknown; added_field_id?: unknown; base_schema_id?: unknown };
  if (typeof r?.schema_id !== "number") throw edgeError("INTERNAL_ERROR", `unexpected engine reply: ${text}`);
  return {
    ...(typeof r.checked_snapshot === "string" ? {checked_snapshot:r.checked_snapshot} : {}),
    ...(typeof r.table_uuid === "string" ? {table_uuid:r.table_uuid} : {}),
    schema_id: r.schema_id,
    added_field_id: typeof r.added_field_id === "number" ? r.added_field_id : null,
    base_schema_id: typeof r.base_schema_id === "number" ? r.base_schema_id : null,
  };
}

export async function insertReply(response: Response): Promise<string> {
  if (response.ok) return response.text();
  const text = await response.text();
  throw engineFailure(response, text, "The engine could not execute the statement.");
}
