// ワークベンチの AI アシスタント（2-24）。固定機能の入力検査と安全な応答だけを扱う。
// 任意の接続先・権限・配備モデル名・列一覧・目的を受け取らず、AI の呼び出しは AccountService.invokeAi に任せる。
import { CoreFailure } from "../core/wasm";
import { isAssistantErrorCode, isAssistantShape } from "./assistant-fields";

export const ASSISTANT_MAX_BODY_BYTES = 16 * 1024;
export const ASSISTANT_DEADLINE_MS = 30_000;
export const ASSISTANT_MAX_SUGGESTION_BYTES = 32 * 1024;
export const ASSISTANT_MAX_MODEL_LENGTH = 1024;
export const ASSISTANT_MAX_TABLE_LENGTH = 2048;
export const ASSISTANT_MAX_QUESTION_CHARS = 1000;

export type AssistantScope = "METADATA_ONLY" | "MASKED_DATA";

export interface AssistantStatus {
  enabled: boolean;
  scope: AssistantScope;
}

export type AssistantRequest =
  | { action: "generate"; model: string; table: string; question: string }
  | { action: "diagnose"; model: string; table: string; errorCode: string }
  | { action: "explain"; model: string; table: string; shape: string[] }
  | { action: "comment"; model: string; table: string };

const FAILURE_MESSAGES: ReadonlyMap<string, string> = new Map([
  ["AI_UNAVAILABLE", "The AI service is unavailable."],
  ["AI_DATA_SCOPE_VIOLATION", "The AI request is outside the allowed data scope."],
  ["AI_RESPONSE_INVALID", "The AI response is invalid."],
  ["OBJECT_NOT_FOUND", "The requested AI object is not visible."],
  ["INSUFFICIENT_PRIVILEGES", "The request is not allowed."],
  ["RESOURCE_LIMIT_EXCEEDED", "The AI daily budget is exhausted."],
  ["AUTHORIZATION_UNAVAILABLE", "The AI authorization is unavailable."],
  ["INVALID_PARAMETER_VALUE", "The AI request is invalid."],
  ["INTERNAL_ERROR", "The AI request could not be completed."],
  ["FEATURE_NOT_SUPPORTED", "This AI request is not supported."],
  ["STATEMENT_TIMEOUT", "The AI request exceeded its deadline."],
  ["OPERATION_OUTCOME_UNKNOWN", "The AI request outcome is unknown."],
  ["QUERY_CANCELLED", "The query was cancelled."],
  ["VECTOR_DIMENSION_MISMATCH", "The embedding dimension does not match the registered model."],
  ["INVALID_VALUE_FOR_TYPE", "The AI value does not match the expected type."],
]);

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function hasControlOrLoneSurrogate(value: string): boolean {
  return /[\x00-\x1f\x7f]|[\ud800-\udfff]/u.test(value);
}

function parseModel(value: unknown): string | null {
  if (typeof value !== "string") return null;
  if (value.length === 0 || value.length > ASSISTANT_MAX_MODEL_LENGTH) return null;
  if (value.trim().length === 0 || value.trim() !== value) return null;
  if (hasControlOrLoneSurrogate(value)) return null;
  return value;
}

function quotePart(part: string): string {
  return '"' + part.replaceAll('"', '""') + '"';
}

// 3 部名を引用符付きの正規形にする。引用符なしの部分は SQL と同じく大文字に正規化する。
function parseTable(value: unknown): string | null {
  if (typeof value !== "string" || value.length === 0 || value.length > ASSISTANT_MAX_TABLE_LENGTH) return null;
  if (hasControlOrLoneSurrogate(value)) return null;
  const parts: string[] = [];
  let i = 0;
  for (let part = 0; part < 3; part++) {
    if (i >= value.length) return null;
    if (value[i] === '"') {
      i++;
      let text = "";
      let closed = false;
      while (i < value.length) {
        const ch = value[i]!;
        if (ch === '"') {
          if (value[i + 1] === '"') {
            text += '"';
            i += 2;
            continue;
          }
          i++;
          closed = true;
          break;
        }
        text += ch;
        i++;
      }
      if (!closed || text.length === 0) return null;
      parts.push(text);
    } else {
      const start = i;
      while (i < value.length && value[i] !== ".") i++;
      const ident = value.slice(start, i);
      if (!/^[A-Za-z_][A-Za-z0-9_$]*$/.test(ident)) return null;
      parts.push(ident.toUpperCase());
    }
    if (part < 2) {
      if (value[i] !== ".") return null;
      i++;
    } else if (i !== value.length) {
      return null;
    }
  }
  if (parts.length !== 3) return null;
  const quoted = parts.map(quotePart).join(".");
  return quoted.length <= ASSISTANT_MAX_TABLE_LENGTH ? quoted : null;
}

function parseQuestion(value: unknown): string | null {
  if (typeof value !== "string") return null;
  if (hasControlOrLoneSurrogate(value.replaceAll(/\t|\r?\n/g, ""))) return null;
  if (value.length > ASSISTANT_MAX_QUESTION_CHARS) return null;
  const trimmed = value.trim();
  if (trimmed.length === 0 || trimmed.length > ASSISTANT_MAX_QUESTION_CHARS) return null;
  return trimmed;
}

function exactKeys(record: Record<string, unknown>, expected: readonly string[]): boolean {
  const keys = Reflect.ownKeys(record);
  if (keys.length !== expected.length) return false;
  for (const key of keys) {
    if (typeof key !== "string" || !expected.includes(key)) return false;
  }
  for (const key of expected) {
    if (!Object.hasOwn(record, key)) return false;
  }
  return true;
}

/** HTTP 本文と Account RPC の両方で使う厳密な入力検査。不正なら null。 */
export function parseAssistantRequest(value: unknown): AssistantRequest | null {
  if (!isPlainRecord(value)) return null;
  const action = value["action"];
  if (action !== "generate" && action !== "diagnose" && action !== "explain" && action !== "comment") {
    return null;
  }
  const keys =
    action === "generate"
      ? ["action", "model", "table", "question"]
      : action === "diagnose"
        ? ["action", "model", "table", "errorCode"]
        : action === "explain"
          ? ["action", "model", "table", "shape"]
          : ["action", "model", "table"];
  if (!exactKeys(value, keys)) return null;
  const model = parseModel(value["model"]);
  if (model === null) return null;
  const table = parseTable(value["table"]);
  if (table === null) return null;
  switch (action) {
    case "generate": {
      const question = parseQuestion(value["question"]);
      if (question === null) return null;
      return { action, model, table, question };
    }
    case "diagnose": {
      const errorCode = value["errorCode"];
      if (typeof errorCode !== "string" || !isAssistantErrorCode(errorCode)) return null;
      return { action, model, table, errorCode };
    }
    case "explain": {
      const shape = value["shape"];
      if (!Array.isArray(shape) || !isAssistantShape(shape)) return null;
      return { action, model, table, shape: [...shape] };
    }
    case "comment":
      return { action, model, table };
  }
}

export function normalizeAssistantStatus(value: unknown): AssistantStatus | null {
  if (!isPlainRecord(value) || !exactKeys(value, ["enabled", "scope"])) return null;
  const enabled = value["enabled"];
  const scope = value["scope"];
  if (typeof enabled !== "boolean") return null;
  if (scope !== "METADATA_ONLY" && scope !== "MASKED_DATA") return null;
  return { enabled, scope };
}

export function isValidAssistantSuggestion(value: unknown): value is string {
  if (typeof value !== "string" || value.trim().length === 0) return false;
  return new TextEncoder().encode(value).byteLength <= ASSISTANT_MAX_SUGGESTION_BYTES;
}

/** 既存コードと固定の安全な文言だけを返す。入力や本文を応答に含めない。 */
export function assistantFailureResponse(error: unknown, statusOverride?: number): Response {
  let code = "INTERNAL_ERROR";
  let sqlstate = "XX000";
  let status = 500;
  if (error instanceof CoreFailure && FAILURE_MESSAGES.has(error.code)) {
    code = error.code;
    sqlstate = error.sqlstate;
    status = error.status;
  }
  const message = FAILURE_MESSAGES.get(code) ?? "The AI request could not be completed.";
  const responseStatus = statusOverride ?? status;
  return Response.json(
    { code, sqlstate, message },
    { status: responseStatus, headers: { "cache-control": "no-store", pragma: "no-cache" } },
  );
}

export function withNoStore(response: Response): Response {
  const headers = new Headers(response.headers);
  headers.set("cache-control", "no-store");
  headers.set("pragma", "no-cache");
  return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}
