// ブラウザでプレビューした行を一括で取り込む。ファイル名、パス、SQL の指定は受け取らない。
import { isOperationId } from "./account/service";
import { auditEvent, auditSession, audited, beginAudit } from "./audit";
import { CoreFailure, edgeError } from "./core/wasm";
import { ACCOUNT_LOOKUP_TIMEOUT_MS, type StatementDeps, fromAccount } from "./statement";

const MAX_BYTES = 256 * 1024;
const MAX_ROWS = 1000;
const invalid = () => edgeError("INVALID_PARAMETER_VALUE", "Invalid upload. Check the target, columns and values.");

// Content-Length がない場合も、制御プレーンのメモリを使い切る前に拒否する。
async function readUpload(request: Request): Promise<Record<string, unknown>> {
  const reader = request.body?.getReader();
  if (!reader) throw invalid();
  const data = new Uint8Array(MAX_BYTES);
  let pos = 0;
  for (;;) {
    const chunk = await reader.read();
    if (chunk.done) break;
    if (pos + chunk.value.byteLength > MAX_BYTES) {
      await reader.cancel().catch(() => {});
      throw edgeError("INVALID_PARAMETER_VALUE", "Upload exceeds the 256 KiB request limit.");
    }
    data.set(chunk.value, pos);
    pos += chunk.value.byteLength;
  }
  try {
    const value: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(data.subarray(0, pos)));
    if (value && typeof value === "object" && !Array.isArray(value)) return value as Record<string, unknown>;
  } catch {
    // JSON の解析エラーには取り込み値の断片が含まれることがある。
  }
  throw invalid();
}

// 引用した識別子の一部を再解釈しない。SQL の再構築で意味が変わり得る名前は受け取らない。
function identifier(name: unknown): string {
  if (typeof name !== "string" || !name || /[\x00-\x1f\\\ud800-\udfff]|""/u.test(name)) throw invalid();
  return '"' + name.replaceAll('"', '""') + '"';
}

function cell(value: unknown): string {
  if (value === null) return "NULL";
  if (typeof value === "boolean") return value ? "TRUE" : "FALSE";
  // JSON の数値はデコード時点で丸められ得る。数値は元の十進表現を文字列で受け取る。
  if (typeof value !== "string" || /[\x00\ud800-\udfff]/u.test(value)) throw invalid();
  // 値はデータに限定。方言の違いや AST の再出力で引用符・エスケープが変わらないよう、
  // それらを含む文字列は UTF-8 の16進表現にしてエンジンで復号する。
  if (!/['\\]/.test(value)) return "'" + value + "'";
  const hex = Array.from(new TextEncoder().encode(value), byte => byte.toString(16).padStart(2, "0")).join("");
  return "CAST(decode('" + hex + "', 'hex') AS VARCHAR)";
}

function statement({ table, columns, rows }: Record<string, unknown>): string {
  if (!Array.isArray(table) || table.length !== 3 ||
      !Array.isArray(columns) || !columns.length || new Set(columns).size !== columns.length ||
      !Array.isArray(rows) || !rows.length || rows.length > MAX_ROWS) throw invalid();
  const names = table.map(identifier).join(".");
  const fields = columns.map(identifier).join(",");
  const values = rows.map((row: unknown) => {
    if (!Array.isArray(row) || row.length !== columns.length) throw invalid();
    return "(" + row.map(cell).join(",") + ")";
  });
  return "INSERT INTO " + names + " (" + fields + ") VALUES " + values.join(",");
}

export function upload(d: StatementDeps, request: Request, authenticate: () => Promise<string>): Promise<Response> {
  const event = auditEvent("QUERY", "WEB");
  event.event_type = "UPLOAD";
  return audited(d.account, event, async () => {
    const session = await authenticate();
    const info = await fromAccount(() => d.account.sessionInfo(session), d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS);
    if (!info.user_id) throw edgeError("AUTHORIZATION_UNAVAILABLE", "Upload session unavailable.");
    auditSession(event, info);
    const data = await readUpload(request);
    const { object_id, operation_id } = data;
    if (typeof operation_id !== "string" || !isOperationId(operation_id)) throw invalid();
    event.operation_id = operation_id.toLowerCase();
    if (typeof object_id !== "string" || !/^[0-9a-f]{32}$/.test(object_id)) throw invalid();
    event.object_name = object_id;
    const sql = statement(data);
    // 監査には対象 ID と操作 ID だけを渡し、値や内部の INSERT をコピーしない。
    await beginAudit(d.account, event);
    const { outcome, executedOn } = await fromAccount(() => d.account.upload(session, {
      operation: event.operation_id, objectId: object_id, queryId: event.query_id, sql,
      actor: { userId: event.user_id, role: event.role_name },
    }));
    if (executedOn) {
      event.warehouse_id = executedOn;
      if (info.warehouse_id === executedOn) event.warehouse_name = info.warehouse ?? "";
    }
    if (outcome.state === "FAILED") throw new CoreFailure(outcome.error);
    if (outcome.state === "UNKNOWN" || !("rows" in outcome) || outcome.rows === null ||
        !Number.isSafeInteger(Number(outcome.rows))) {
      throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Check the upload with the original operation ID.");
    }
    if (outcome.profile) event.profile = outcome.profile;
    return Response.json({ object_id, operation_id: event.operation_id, rows: Number(outcome.rows) }, {
      headers: { "x-shirokuma-query-id": event.query_id, "x-shirokuma-operation-id": event.operation_id,
        "x-shirokuma-route": "warehouse", "cache-control": "no-store" },
    });
  });
}
