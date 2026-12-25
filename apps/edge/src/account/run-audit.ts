import { redactSql, type AuditEvent } from "../audit";
import type { PipeRunInfo, RunInfo, TaskRunInfo } from "../core/types";
import { edgeError } from "../core/wasm";

/** Task 実行 ID の32桁小文字16進（セッションの鍵と wasm の U128 に使う）。 */
export function normalizeRunId(id: string): string {
  const hex = id.replaceAll("-", "").toLowerCase();
  if (!/^[0-9a-f]{32}$/.test(hex)) throw edgeError("INTERNAL_ERROR", "Invalid task run ID.");
  return hex;
}

function runAuditEventId(runId: string, mask: number): string {
  const hex = normalizeRunId(runId);
  const mixed = [...hex].map((c) => ((parseInt(c, 16) ^ mask) & 0xf).toString(16)).join("");
  return `${mixed.slice(0, 8)}-${mixed.slice(8, 12)}-${mixed.slice(12, 16)}-${mixed.slice(16, 20)}-${mixed.slice(20)}`;
}

/** 同じ実行の監査イベントは、再送・再起動でも同じ event_id で一つに畳まれる。 */
export function pipeAuditEventId(runId: string): string {
  return runAuditEventId(runId, 0x5);
}

/** Task 実行の監査イベントID（Pipe と混ざらないよう別の変換を使う）。 */
function taskAuditEventId(runId: string): string {
  return runAuditEventId(runId, 0x6);
}

const ERROR_CODE = /^[A-Z][A-Z0-9_]{0,63}$/;

type TerminalAuditFields = Pick<
  AuditEvent,
  "event_id" | "query_id" | "operation_id" | "query_text" | "profile" | "start_time" | "end_time"
>;

function terminalQueryAudit(info: RunInfo, fields: TerminalAuditFields): AuditEvent {
  const status = info.state === "SUCCEEDED" ? "SUCCESS" : "FAIL";
  const code = status === "FAIL"
    ? (typeof info.error_code === "string" && ERROR_CODE.test(info.error_code)
      ? info.error_code : "COMMIT_CONFLICT")
    : "";
  return {
    event_id: fields.event_id,
    event_type: "QUERY",
    route: "SQL",
    query_id: fields.query_id,
    operation_id: fields.operation_id,
    user_id: info.owner ?? "",
    user_name: info.owner_name ?? "",
    role_name: info.owner_name ?? "",
    warehouse_id: info.warehouse ?? "",
    warehouse_name: info.warehouse_name ?? "",
    query_tag: "",
    query_text: fields.query_text,
    execution_status: status,
    error_code: code,
    object_name: "",
    grantee_name: "",
    privilege: "",
    profile: fields.profile,
    start_time: fields.start_time,
    end_time: fields.end_time,
    bytes_scanned: -1,
  };
}

/** 終端の Pipe 実行の監査イベント。保存した終了時刻を使う。 */
export function pipeTerminalAudit(info: PipeRunInfo, runId: string, start: number, profile: string): AuditEvent {
  const end = typeof info.end_time_ms === "number" && Number.isFinite(info.end_time_ms)
    ? Math.max(start, info.end_time_ms)
    : start;
  return terminalQueryAudit(info, {
    event_id: pipeAuditEventId(info.run_id ?? runId),
    query_id: info.query_id,
    operation_id: info.run_id,
    query_text: redactSql(info.body ?? "").slice(0, 8192),
    profile,
    start_time: start,
    end_time: end,
  });
}

/** 終端の Task 実行の監査イベント。終了時刻は送信時点の時計で決める。 */
export function taskTerminalAudit(info: TaskRunInfo, runId: string, now: number): AuditEvent {
  const start = typeof info.start_time_ms === "number" && Number.isFinite(info.start_time_ms)
    ? info.start_time_ms
    : now;
  return terminalQueryAudit(info, {
    event_id: taskAuditEventId(info.run_id ?? runId),
    query_id: typeof info.query_id === "string" ? info.query_id : "",
    operation_id: info.run_id ?? runId,
    query_text: redactSql(info.body ?? ""),
    profile: typeof info.profile === "string" ? info.profile : JSON.stringify({ route: "warehouse" }),
    start_time: start,
    end_time: Math.max(start, now),
  });
}
