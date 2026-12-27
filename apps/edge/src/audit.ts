// 監査用の値は入口で組み立てる。要求・セッション・SQLの原文や例外の本文を保存先に渡さない。
import { isOperationId } from "./account/service";
import type { GrantAudit, SessionInfo } from "./core/types";
import { CoreFailure, edgeError } from "./core/wasm";
import type { AccountApi } from "./statement";
import { decodeHeaderName } from "./wire";

export type AuditRoute = "SQL" | "WEB" | "CLI" | "MCP";

export interface AuditEvent {
  event_id: string;
  event_type: "QUERY" | "UPLOAD" | "LOGIN" | "SETUP" | "ADMIN_RECOVERED" | "GRANT_ROLE" | "GRANT_USER" | "REVOKE_ROLE" | "REVOKE_USER" | "RECONCILE" | "PAT_ISSUE" | "PAT_REVOKE" | "OBSERVATION";
  route: AuditRoute;
  query_id: string;
  operation_id: string;
  user_id: string;
  user_name: string;
  role_name: string;
  warehouse_id: string;
  warehouse_name: string;
  query_tag: string;
  query_text: string;
  execution_status: "SUCCESS" | "FAIL" | "UNKNOWN" | "CANCELLED";
  error_code: string;
  object_name: string;
  grantee_name: string;
  privilege: string;
  profile: string;
  start_time: number;
  end_time: number;
  bytes_scanned: number;
}

export function auditEvent(type: "QUERY" | "LOGIN" | "SETUP" | "PAT_ISSUE" | "PAT_REVOKE" | "OBSERVATION", route: AuditRoute): AuditEvent {
  const event_id = crypto.randomUUID();
  return {
    event_id, event_type: type, route, query_id: type === "QUERY" ? event_id : "", operation_id: "",
    user_id: "", user_name: "", role_name: "", warehouse_id: "", warehouse_name: "",
    query_tag: "", query_text: "", execution_status: "SUCCESS", error_code: "",
    object_name: "", grantee_name: "", privilege: "", profile: "",
    start_time: Date.now(), end_time: 0, bytes_scanned: -1,
  };
}

// 自己申告のクライアント種別は監査の参考情報だけ。MCPは保護された別の入口で判定する。
export function clientRoute(header: string | undefined, fallback: AuditRoute = "SQL"): AuditRoute {
  const route = header?.toUpperCase();
  return route === "WEB" || route === "CLI" ? route : fallback;
}

const secret = /credential|password|passwd|secret|bearer|token|access[_ -]?key|private[_ -]?key|api[_ -]?key|aws_|azure_sas|external_id|authorization|signature|:\/\/|(?:AKIA|ASIA)[A-Z0-9]{16}|eyJ[\w-]+\./i;
const masked = "[REDACTED]";

function safeTag(value: string | null | undefined): string {
  if (!value) return "";
  return value.length <= 128 && /^[\p{L}\p{N} ._:/-]+$/u.test(value) && !secret.test(value) &&
    !/[a-zA-Z0-9_-]{32,}/.test(value) ? value : masked;
}

export function auditSession(event: AuditEvent, session: SessionInfo): void {
  event.user_id = session.user_id ?? "";
  event.user_name = session.user ?? "";
  event.role_name = session.role ?? "";
  // 選択中のウェアハウスだけで監視者に開示しない。実行経路が確定した後にだけ設定する。
  if (event.query_id) event.query_tag = safeTag(session.query_tag);
}

// パースに失敗する入力にも適用する。リテラルとコメントの内容は一切コピーしない。
// 資格情報の節、方言で解釈の違うエスケープや閉じていない引用符は文全体を伏せる。
export function redactSql(sql: string): string {
  if (sql.length > 128 * 1024 || /[\\\x00\x60]|\$[\w]*\$/.test(sql)) return masked;
  const token = /(?:--|\/\/)[^\n]*|\/\*|\*\/|'(?:[^']|'')*'|"(?:[^"]|"")*"|[a-zA-Z_][a-zA-Z_0-9$]*|0x[0-9a-fA-F]+|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?|\s+|./gy;
  let out = "";
  while (token.lastIndex < sql.length) {
    const part = token.exec(sql)?.[0];
    if (part === undefined || part === "'" || part === '"' || part === "$" || part === "*/") return masked;
    if (part === "/*") {
      const end = sql.indexOf("*/", token.lastIndex);
      if (end < 0 || sql.slice(token.lastIndex, end).includes("/*")) return masked;
      token.lastIndex = end + 2;
      out += " ";
    } else if (part.startsWith("--") || part.startsWith("//")) {
      out += " ";
    } else if (/^['\d]|^\.\d/.test(part)) {
      out += "?";
    } else {
      out += part;
    }
  }
  // 定義中の参照先や条件は、履歴の閲覧者が所有しているとは限らない。
  if (/^\s*(?:CREATE|ALTER)\b/i.test(out) && /\b(?:VIEW|POLICY|FUNCTION)\b/i.test(out)) return masked;
  return secret.test(out) ? masked : out.trim().slice(0, 8192);
}

export function auditStatement(event: AuditEvent, sql: string, operation?: string): void {
  if (operation && isOperationId(operation)) event.operation_id = operation.toLowerCase();
  event.query_text = redactSql(sql);
}

// DCLもクエリと同じ一つのイベントにする。対象は原文ではなくパーサから受け取る。
export function auditCommand(event: AuditEvent, command: { grant?: GrantAudit; reconcile_operation?: string }): void {
  const { grant, reconcile_operation: id } = command;
  if (id !== undefined) {
    event.event_type = "RECONCILE";
    event.operation_id = isOperationId(id) ? id.toLowerCase() : "";
    return;
  }
  if (grant) {
    event.event_type = grant.revoke ? (grant.user ? "REVOKE_USER" : "REVOKE_ROLE")
      : (grant.user ? "GRANT_USER" : "GRANT_ROLE");
    // 発行に失敗する文もあるので、文全体を伏せた場合は識別子の別欄からも漏らさない。
    if (event.query_text !== masked) {
      event.grantee_name = grant.grantee_name;
      event.object_name = grant.object_name;
      event.privilege = grant.privilege.slice(0, 8192);
    }
    return;
  }
  // 古い core.wasm では DCL の対象がない。除去済みの文からだけ補う。
  const text = event.query_text;
  if (!/^(GRANT|REVOKE)\b/i.test(text)) return;
  const tokens = (text.match(/"(?:[^"]|"")*"|[\p{L}\p{N}_$]+|[^\s]/gu) ?? [])
    .map((t) => t.startsWith('"') ? t : t.toUpperCase());
  const verb = tokens[0] === "GRANT" ? "GRANT" : "REVOKE";
  const to = tokens.indexOf(verb === "GRANT" ? "TO" : "FROM");
  if (to < 3) return;
  const role = tokens[1] === "ROLE";
  const kind = role && tokens[to + 1] === "USER" ? "USER" : "ROLE";
  event.event_type = verb === "GRANT" ? (kind === "USER" ? "GRANT_USER" : "GRANT_ROLE")
    : (kind === "USER" ? "REVOKE_USER" : "REVOKE_ROLE");
  const name = (s: string | undefined) => s?.startsWith('"') ? s.slice(1, -1).replaceAll('""', '"') : s ?? "";
  event.grantee_name = name(tokens[to + (tokens[to + 1] === kind ? 2 : 1)]);
  if (role) {
    event.privilege = "ROLE";
    event.object_name = name(tokens[2]);
  } else {
    const on = tokens.indexOf("ON");
    if (on < 2 || on >= to) return;
    event.privilege = tokens.slice(1, on).join(" ").replace(/ ,/g, ",");
    const target = tokens.slice(on + 1, to);
    if (target.length > 1 && target[0] !== "ALL" && target[0] !== "FUTURE") target.shift();
    event.object_name = target.map(name).join(" ").replaceAll(" . ", ".");
  }
}

export function auditFailure(event: AuditEvent, code: string): void {
  event.error_code = /^[A-Z][A-Z0-9_]{0,63}$/.test(code) ? code : "INTERNAL_ERROR";
  event.execution_status = code === "QUERY_CANCELLED" ? "CANCELLED"
    : code === "OPERATION_OUTCOME_UNKNOWN" ? "UNKNOWN" : "FAIL";
}

async function recordResponse(event: AuditEvent, res: Response): Promise<void> {
  if (event.query_id) {
    const query = res.headers.get("x-shirokuma-query-id");
    if (query && /^[0-9a-f-]{36}$/i.test(query)) event.query_id = query;
    const op = res.headers.get("x-shirokuma-operation-id");
    if (op && isOperationId(op)) event.operation_id = op.toLowerCase();
    const tag = decodeHeaderName(res.headers.get("x-shirokuma-query-tag"));
    if (tag !== null) event.query_tag = safeTag(tag);
    if (!res.ok && res.headers.get("content-type")?.includes("application/json")) {
      const body = await res.clone().json().catch(() => null) as {code?: unknown} | null;
      if (typeof body?.code === "string") return auditFailure(event, body.code);
    }
    const actual = event.profile ||
      JSON.stringify({ route: res.headers.get("x-shirokuma-route") === "warehouse" ? "warehouse" : "control" });
    event.profile = actual;
  }
  if (event.event_type === "LOGIN" && res.status >= 300 && res.status < 400) {
    if (/[?&]error=/.test(res.headers.get("location") ?? "")) auditFailure(event, "LOGIN_REJECTED");
  } else if (!res.ok && !event.error_code) auditFailure(event, "HTTP_" + res.status);
}

/** 実行前の受付は結果と区別し、同じ event_id で結び付ける。
 * 更新 RPC なので読み取りのタイムアウトで待機を打ち切らない。 */
export async function beginAudit(account: AccountApi, event: AuditEvent): Promise<void> {
  if (!account.beginAudit) return;
  try {
    const saved = await account.beginAudit({ ...event, execution_status: "UNKNOWN", end_time: 0 });
    if ("ok" in saved && saved.ok === null) return;
  } catch {
    // RPC の例外の本文や接続先は、応答にも監査にも含めない。
  }
  throw edgeError("AUTHORIZATION_UNAVAILABLE", "Audit recording unavailable.");
}

/** 応答の前に監査の終端記録を確かめる。Arrowの本文は読まない。 */
export async function audited<T>(account: AccountApi, event: AuditEvent, run: () => Promise<T>): Promise<T> {
  if (!account.audit) return run();
  try {
    // SQL は認証と構文解析を済ませた時点で受け付ける。ログイン・セットアップ・PAT の発行と失効は副作用の前に待つ。
    if (event.event_type === "LOGIN" || event.event_type === "SETUP" ||
        event.event_type === "PAT_ISSUE" || event.event_type === "PAT_REVOKE") await beginAudit(account, event);
    const result = await run();
    if (result instanceof Response) await recordResponse(event, result);
    return result;
  } catch (e) {
    auditFailure(event, e instanceof CoreFailure ? e.code : "INTERNAL_ERROR");
    throw e;
  } finally {
    event.end_time = Math.max(event.start_time, Date.now());
    const saved = await account.audit([event]).catch(() => null);
    if (!saved || "error" in saved) {
      // 実行後の監査失敗では書き込みの不成立を保証できない。同じ操作IDで確認させる。
      if (event.operation_id && event.execution_status !== "FAIL" && event.execution_status !== "CANCELLED") {
        throw edgeError("OPERATION_OUTCOME_UNKNOWN", "Audit recording unavailable. Check the original operation ID: " + event.operation_id);
      }
      throw edgeError("AUTHORIZATION_UNAVAILABLE", "Audit recording unavailable.");
    }
  }
}
