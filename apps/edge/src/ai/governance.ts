// AI 呼び出しの境界（ai-governance §4.4）。認可・予算・送信・監査を一つの流れにまとめる。
// 設定と台帳は初回利用時にだけ作り、本文・秘密・生の例外文を記録や応答へ出さない。
import { createAiAdapter, type AiAdapter, type AiFetcher, type AiPreparedRequest } from "./adapter";
import { isAssistantErrorCode, isAssistantShape } from "./assistant-fields";
import {
  AiLedger,
  type AiCaller,
  type AiErrorCode,
  type AiHistoryEntry,
  type AiLedgerSql,
  type AiLedgerTransaction,
  type AiMeta,
  type AiPurpose,
  type AiSettleResult,
} from "./ledger";
import type { AiContext, AiModelRegistration, Capability, ResultSet } from "../core/types";
import { CoreFailure, codedFailure, uuid7 } from "../core/wasm";

export interface AiEnvSettings {
  AI_ROUTE_JSON?: string | undefined;
  AI_API_TOKEN?: string | undefined;
  AI_DAILY_BUDGET_MICROS?: string | undefined;
  AI_DEFAULT_MODELS_JSON?: string | undefined;
}

export interface AiStorage {
  sql: AiLedgerSql;
  transaction: AiLedgerTransaction;
  sync?: (() => Promise<void>) | undefined;
}

export interface AiAccountConfig {
  env: () => AiEnvSettings;
  storage?: AiStorage | undefined;
  adapterFactory?: ((env: object, fetcher?: AiFetcher) => AiAdapter) | undefined;
  ledgerFactory?:
    | ((sql: AiLedgerSql, transaction: AiLedgerTransaction) => AiLedgerLike)
    | undefined;
  fetcher?: AiFetcher | undefined;
}

export interface AiLedgerLike {
  reserve(meta: AiMeta, amount: number, dailyLimit: number): boolean;
  reject(meta: AiMeta, code: string): void;
  settle(attemptId: string, result: AiSettleResult): void;
  history(userId: string, monitorUsage: boolean): AiHistoryEntry[];
}

export interface AiGovernanceDeps {
  env: () => AiEnvSettings;
  context: (query: { session: string; model?: string; table?: string }) => AiContext;
  adapter: (env: object) => AiAdapter;
  ledger: () => AiLedgerLike;
  sync?: (() => Promise<void>) | undefined;
  now: () => number;
  newId?: (() => string) | undefined;
}

export interface AiInvokeRequest {
  model: string;
  purpose: AiPurpose;
  caller: AiCaller;
  queryId?: string | undefined;
  allowed?: Capability[] | undefined;
  table?: string | undefined;
  text?: string | undefined;
  errorCode?: string | undefined;
  queryShape?: string[] | undefined;
  deadlineMs: number;
  signal?: AbortSignal | undefined;
}

interface FrozenRequest {
  model: string;
  purpose: AiPurpose;
  caller: AiCaller;
  queryId: string | undefined;
  allowed: Capability[] | undefined;
  table: string | undefined;
  text: string | undefined;
  errorCode: string | undefined;
  queryShape: readonly string[] | undefined;
  deadlineMs: number;
  signal: AbortSignal | undefined;
}

interface NormalizedModel {
  model_id: string;
  name: string;
  purposes: string[];
  dimension: number | null;
}

interface NormalizedTable {
  table_id: string;
  metadata: { objectName: string; columnNames: string[]; columnTypes: string[] };
}

interface NormalizedContext {
  user_id: string;
  primary_role_id: string;
  roles: string[];
  monitor_usage: boolean;
  enabled: boolean;
  scope: "METADATA_ONLY" | "MASKED_DATA";
  model: NormalizedModel | null;
  table: NormalizedTable | null;
}

interface PlanSnapshot {
  context: NormalizedContext;
  contextKey: string;
  routeJson: string | undefined;
  routeId: string;
  routeVersion: string;
  timeoutMs: number;
  dailyLimit: number;
  reservedMicros: number;
}

interface BuiltPlan {
  context: NormalizedContext;
  prepared: AiPreparedRequest;
  snapshot: PlanSnapshot;
}

interface SqlBatchInvocation {
  valid: (reply: string) => boolean;
}

type PlanOutcome =
  | { ok: true; plan: BuiltPlan }
  | {
      ok: false;
      code: string;
      context: NormalizedContext | null;
      route: string | null;
      pricing: string | null;
    };

interface Settings {
  env: object;
  routeJson: string | undefined;
  dailyLimit: number;
}

interface ValidatedResult {
  status: "ok" | "retry" | "failed" | "unknown";
  text: string | undefined;
  code: string | undefined;
  inputTokens: number | null;
  outputTokens: number | null;
  neurons: number | null;
  estimatedMicros: number | null;
}

interface AttemptResult {
  kind: "ok";
  text: string;
}

interface RetryResult {
  kind: "retry";
  baseline: PlanSnapshot;
}

const ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const HEX32 = /^[0-9a-f]{32}$/;
const DEPLOY_ID = /^[A-Za-z0-9._-]{1,128}$/;
const DAY_MS = 86_400_000;
const REQUEST_KEYS: ReadonlySet<string> = new Set([
  "model", "purpose", "caller", "queryId", "allowed", "table", "text", "errorCode",
  "queryShape", "deadlineMs", "signal",
]);
const ASSISTANT_QUESTION_MAX_CHARS = 1000;
const ASSISTANT_RESPONSE_MAX_BYTES = 32 * 1024;
const ASSISTANT_MAX_DEADLINE_MS = 30_000;
const CAPABILITIES: ReadonlySet<string> = new Set(["read", "write", "admin", "egress"]);
const PURPOSES: ReadonlySet<string> = new Set([
  "COMPLETE", "CLASSIFY", "EXTRACT", "SUMMARIZE", "SENTIMENT", "TRANSLATE", "EMBED", "ASSISTANT",
]);
const CALLERS: ReadonlySet<string> = new Set(["SQL", "WORKBENCH", "CLI", "MCP"]);
const LEDGER_ERRORS: ReadonlySet<string> = new Set<AiErrorCode>([
  "AI_UNAVAILABLE", "AI_DATA_SCOPE_VIOLATION", "AI_RESPONSE_INVALID", "OBJECT_NOT_FOUND",
  "INSUFFICIENT_PRIVILEGES", "RESOURCE_LIMIT_EXCEEDED", "AUTHORIZATION_UNAVAILABLE",
  "INVALID_PARAMETER_VALUE", "INTERNAL_ERROR",
]);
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
const EXTRA_CORE_ERRORS: Readonly<Record<string, { sqlstate: string; status: number }>> = {
  VECTOR_DIMENSION_MISMATCH: { sqlstate: "22023", status: 400 },
  INVALID_VALUE_FOR_TYPE: { sqlstate: "22018", status: 400 },
};
const HISTORY_COLUMNS: ResultSet["columns"] = [
  { name: "ATTEMPT_ID", type: "text" },
  { name: "REQUEST_ID", type: "text" },
  { name: "QUERY_ID", type: "text" },
  { name: "USER_ID", type: "text" },
  { name: "PRIMARY_ROLE_ID", type: "text" },
  { name: "CALLER", type: "text" },
  { name: "MODEL_ID", type: "text" },
  { name: "PURPOSE", type: "text" },
  { name: "ROUTE", type: "text" },
  { name: "AT", type: "timestamp" },
  { name: "STATE", type: "text" },
  { name: "INPUT_TOKENS", type: "int" },
  { name: "OUTPUT_TOKENS", type: "int" },
  { name: "NEURONS_USED", type: "int" },
  { name: "RESERVED_MICROS", type: "int" },
  { name: "ESTIMATED_MICROS", type: "int" },
  { name: "PRICING_VERSION", type: "text" },
  { name: "ERROR_CODE", type: "text" },
];

class SendTimeout extends Error {}
class SendCancelled extends Error {}

function normalizeCode(code: string, fallback: string): string {
  return FAILURE_MESSAGES.has(code) ? code : fallback;
}

function fail(code: string, fallback = "AI_UNAVAILABLE", message?: string): CoreFailure {
  const selected = normalizeCode(code, normalizeCode(fallback, "INTERNAL_ERROR"));
  const text = message ?? FAILURE_MESSAGES.get(selected) ?? "The AI request could not be completed.";
  const extra = EXTRA_CORE_ERRORS[selected];
  if (extra !== undefined) {
    return new CoreFailure({ code: selected, message: text, ...extra });
  }
  return codedFailure(selected, text, "INTERNAL_ERROR");
}

function ledgerCode(code: string): AiErrorCode {
  if (code === "VECTOR_DIMENSION_MISMATCH" || code === "INVALID_VALUE_FOR_TYPE") {
    return "AI_RESPONSE_INVALID";
  }
  return LEDGER_ERRORS.has(code) ? (code as AiErrorCode) : "AI_UNAVAILABLE";
}

function errorCodeOf(error: unknown, fallback: string): string {
  if (error instanceof CoreFailure) return error.code;
  if (typeof error === "object" && error !== null) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string") return code;
  }
  return fallback;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  if (!isRecord(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

function safeNow(deps: Pick<AiGovernanceDeps, "now">): number {
  let now: unknown;
  try {
    now = deps.now();
  } catch {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  if (typeof now !== "number" || !Number.isSafeInteger(now) || now < 0) {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  return now;
}

function freshId(deps: Pick<AiGovernanceDeps, "newId">, now: number): string {
  let id: unknown;
  try {
    id = deps.newId === undefined ? uuid7(now) : deps.newId();
  } catch {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  if (typeof id !== "string" || !ID_PATTERN.test(id) || id.includes("..")) {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  return id;
}

function utcDay(at: number): number {
  return Math.floor(at / DAY_MS);
}

function freezeRequest(input: unknown): { ok: true; request: FrozenRequest } | { ok: false } {
  if (!isPlainRecord(input)) return { ok: false };
  for (const key of Reflect.ownKeys(input)) {
    if (typeof key !== "string" || !REQUEST_KEYS.has(key)) return { ok: false };
  }
  const model = input["model"];
  if (typeof model !== "string" || model.length === 0 || model.length > 1024 || model.includes("\0")) {
    return { ok: false };
  }
  const purpose = input["purpose"];
  if (typeof purpose !== "string" || !PURPOSES.has(purpose)) return { ok: false };
  const caller = input["caller"];
  if (typeof caller !== "string" || !CALLERS.has(caller)) return { ok: false };
  let queryId: string | undefined;
  if (Object.hasOwn(input, "queryId") && input["queryId"] !== undefined) {
    const value = input["queryId"];
    if (typeof value !== "string" || !ID_PATTERN.test(value) || value.includes("..")) return { ok: false };
    queryId = value;
  } else if (caller === "SQL") {
    queryId = crypto.randomUUID();
    if (!ID_PATTERN.test(queryId)) return { ok: false };
  }
  let allowed: Capability[] | undefined;
  if (Object.hasOwn(input, "allowed") && input["allowed"] !== undefined) {
    const value = input["allowed"];
    if (!Array.isArray(value)) return { ok: false };
    const copy: Capability[] = [];
    const seen = new Set<string>();
    for (const entry of value) {
      if (typeof entry !== "string" || !CAPABILITIES.has(entry) || seen.has(entry)) return { ok: false };
      seen.add(entry);
      copy.push(entry as Capability);
    }
    allowed = Object.freeze(copy) as Capability[];
  }
  let table: string | undefined;
  if (Object.hasOwn(input, "table") && input["table"] !== undefined) {
    const value = input["table"];
    if (typeof value !== "string" || value.length === 0 || value.length > 2048 || value.includes("\0")) {
      return { ok: false };
    }
    table = value;
  }
  let text: string | undefined;
  if (Object.hasOwn(input, "text") && input["text"] !== undefined) {
    const value = input["text"];
    if (typeof value !== "string") return { ok: false };
    text = value;
  }
  let errorCode: string | undefined;
  if (Object.hasOwn(input, "errorCode") && input["errorCode"] !== undefined) {
    const value = input["errorCode"];
    if (!isAssistantErrorCode(value)) return { ok: false };
    errorCode = value;
  }
  let queryShape: readonly string[] | undefined;
  if (Object.hasOwn(input, "queryShape") && input["queryShape"] !== undefined) {
    const value = input["queryShape"];
    if (!isAssistantShape(value)) return { ok: false };
    queryShape = Object.freeze([...value]);
  }
  const deadlineMs = input["deadlineMs"];
  if (typeof deadlineMs !== "number" || !Number.isSafeInteger(deadlineMs) || deadlineMs < 0) {
    return { ok: false };
  }
  let signal: AbortSignal | undefined;
  if (Object.hasOwn(input, "signal") && input["signal"] !== undefined) {
    const value: unknown = input["signal"];
    if (
      typeof value !== "object" || value === null ||
      typeof (value as { aborted?: unknown }).aborted !== "boolean" ||
      typeof (value as { addEventListener?: unknown }).addEventListener !== "function" ||
      typeof (value as { removeEventListener?: unknown }).removeEventListener !== "function"
    ) {
      return { ok: false };
    }
    signal = value as AbortSignal;
  }
  return {
    ok: true,
    request: {
      model,
      purpose: purpose as AiPurpose,
      caller: caller as AiCaller,
      queryId,
      allowed,
      table,
      text,
      errorCode,
      queryShape,
      deadlineMs,
      signal,
    },
  };
}

function contextQuery(
  session: string,
  model: string | undefined,
  table: string | undefined,
): { session: string; model?: string; table?: string } {
  return {
    session,
    ...(model === undefined ? {} : { model }),
    ...(table === undefined ? {} : { table }),
  };
}

function contextFailure(error: unknown): CoreFailure {
  return fail(errorCodeOf(error, "AUTHORIZATION_UNAVAILABLE"), "AUTHORIZATION_UNAVAILABLE");
}

function normalizeContext(raw: unknown, options: { model: boolean; table: boolean }): NormalizedContext {
  if (!isRecord(raw)) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  const userId = raw["user_id"];
  const primary = raw["primary_role_id"];
  const rolesRaw = raw["roles"];
  const monitor = raw["monitor_usage"];
  const enabled = raw["enabled"];
  const scope = raw["scope"];
  if (typeof userId !== "string" || !HEX32.test(userId)) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  if (typeof primary !== "string" || !HEX32.test(primary)) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  if (!Array.isArray(rolesRaw) || rolesRaw.length === 0) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  const roles: string[] = [];
  const seenRoles = new Set<string>();
  for (const role of rolesRaw) {
    if (typeof role !== "string" || !HEX32.test(role) || seenRoles.has(role)) {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    seenRoles.add(role);
    roles.push(role);
  }
  if (!seenRoles.has(primary)) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  if (typeof monitor !== "boolean" || typeof enabled !== "boolean") {
    throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
  }
  if (scope !== "METADATA_ONLY" && scope !== "MASKED_DATA") {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }

  let model: NormalizedModel | null = null;
  if (options.model) {
    const modelId = raw["model_id"];
    const name = raw["name"];
    const purposesRaw = raw["purposes"];
    if (
      typeof modelId !== "string" || !HEX32.test(modelId) ||
      typeof name !== "string" || name.length === 0 ||
      !Array.isArray(purposesRaw)
    ) {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    const purposes: string[] = [];
    const seenPurposes = new Set<string>();
    for (const purpose of purposesRaw) {
      if (typeof purpose !== "string" || !PURPOSES.has(purpose) || seenPurposes.has(purpose)) {
        throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
      }
      seenPurposes.add(purpose);
      purposes.push(purpose);
    }
    if (purposes.length === 0) throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    const dimensionRaw = raw["dimension"];
    let dimension: number | null;
    if (dimensionRaw === null) {
      dimension = null;
    } else if (
      typeof dimensionRaw === "number" &&
      Number.isSafeInteger(dimensionRaw) &&
      dimensionRaw >= 1 &&
      dimensionRaw <= 4096
    ) {
      dimension = dimensionRaw;
    } else {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    model = { model_id: modelId, name, purposes, dimension };
  }

  let table: NormalizedTable | null = null;
  if (options.table) {
    const tableId = raw["table_id"];
    const metadata = raw["metadata"];
    if (typeof tableId !== "string" || !HEX32.test(tableId) || !isPlainRecord(metadata)) {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    const keys = Reflect.ownKeys(metadata);
    if (
      keys.length !== 3 ||
      !keys.every((key) => key === "objectName" || key === "columnNames" || key === "columnTypes")
    ) {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    const objectName = metadata["objectName"];
    const namesRaw = metadata["columnNames"];
    const typesRaw = metadata["columnTypes"];
    if (
      typeof objectName !== "string" || objectName.length === 0 || objectName.includes("\0") ||
      !Array.isArray(namesRaw) || !Array.isArray(typesRaw) || namesRaw.length !== typesRaw.length
    ) {
      throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
    }
    const columnNames: string[] = [];
    for (const name of namesRaw) {
      if (typeof name !== "string") throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
      columnNames.push(name);
    }
    const columnTypes: string[] = [];
    for (const type of typesRaw) {
      if (typeof type !== "string") throw fail("AUTHORIZATION_UNAVAILABLE", "AUTHORIZATION_UNAVAILABLE");
      columnTypes.push(type);
    }
    table = { table_id: tableId, metadata: { objectName, columnNames, columnTypes } };
  }

  return {
    user_id: userId,
    primary_role_id: primary,
    roles,
    monitor_usage: monitor,
    enabled,
    scope,
    model,
    table,
  };
}

function getContext(
  deps: Pick<AiGovernanceDeps, "context">,
  session: string,
  model: string,
  table: string | undefined,
): NormalizedContext {
  let raw: AiContext;
  try {
    raw = deps.context(contextQuery(session, model, table));
  } catch (error) {
    throw contextFailure(error);
  }
  return normalizeContext(raw, { model: true, table: table !== undefined });
}

function contextKey(context: NormalizedContext): string {
  return JSON.stringify({
    user: context.user_id,
    primary: context.primary_role_id,
    roles: [...context.roles].sort(),
    enabled: context.enabled,
    scope: context.scope,
    model:
      context.model === null
        ? null
        : [
            context.model.model_id,
            context.model.name,
            [...context.model.purposes].sort(),
            context.model.dimension,
          ],
    table:
      context.table === null
        ? null
        : [
            context.table.table_id,
            context.table.metadata.objectName,
            context.table.metadata.columnNames,
            context.table.metadata.columnTypes,
          ],
  });
}

function sameRoles(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  const left = [...a].sort();
  const right = [...b].sort();
  return left.every((role, index) => role === right[index]);
}

function samePrincipal(a: NormalizedContext, b: NormalizedContext): boolean {
  return a.user_id === b.user_id &&
    a.primary_role_id === b.primary_role_id &&
    sameRoles(a.roles, b.roles);
}

function contextDifferenceCode(previous: NormalizedContext, current: NormalizedContext): string {
  if (!samePrincipal(previous, current)) return "AUTHORIZATION_UNAVAILABLE";
  if (!current.enabled) return "AI_UNAVAILABLE";
  if (previous.scope !== current.scope) return "AI_DATA_SCOPE_VIOLATION";
  if (previous.model === null || current.model === null) return "AUTHORIZATION_UNAVAILABLE";
  if (
    previous.model.model_id !== current.model.model_id ||
    previous.model.name !== current.model.name ||
    previous.model.dimension !== current.model.dimension
  ) {
    return "AUTHORIZATION_UNAVAILABLE";
  }
  if (
    previous.model.purposes.length !== current.model.purposes.length ||
    previous.model.purposes.some((purpose) => !current.model!.purposes.includes(purpose))
  ) {
    return "AI_DATA_SCOPE_VIOLATION";
  }
  if ((previous.table === null) !== (current.table === null)) return "AI_DATA_SCOPE_VIOLATION";
  if (previous.table !== null && current.table !== null) {
    if (previous.table.table_id !== current.table.table_id) return "AUTHORIZATION_UNAVAILABLE";
    const left = previous.table.metadata;
    const right = current.table.metadata;
    if (
      left.objectName !== right.objectName ||
      left.columnNames.length !== right.columnNames.length ||
      left.columnTypes.length !== right.columnTypes.length ||
      left.columnNames.some((name, index) => name !== right.columnNames[index]) ||
      left.columnTypes.some((type, index) => type !== right.columnTypes[index])
    ) {
      return "AI_DATA_SCOPE_VIOLATION";
    }
  }
  return "AUTHORIZATION_UNAVAILABLE";
}

function isWorkbenchAssistantRequest(
  request: Pick<FrozenRequest, "purpose" | "caller">,
): boolean {
  return request.purpose === "ASSISTANT" && request.caller === "WORKBENCH";
}

function buildFields(request: FrozenRequest, context: NormalizedContext): Record<string, unknown> {
  const fields: Record<string, unknown> = {};
  const hasText = request.text !== undefined;
  const hasErrorCode = request.errorCode !== undefined;
  const hasQueryShape = request.queryShape !== undefined;
  const extraCount = Number(hasText) + Number(hasErrorCode) + Number(hasQueryShape);
  if (extraCount > 1) {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }
  if ((hasErrorCode || hasQueryShape) && (
    request.purpose !== "ASSISTANT" || context.scope !== "MASKED_DATA"
  )) {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }
  if (hasText && context.scope !== "MASKED_DATA") {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }
  if (isWorkbenchAssistantRequest(request)) {
    if (request.table === undefined || context.table === null) {
      throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
    }
    if (hasText) {
      const question = request.text as string;
      if (question.trim().length === 0 || question.length > ASSISTANT_QUESTION_MAX_CHARS) {
        throw fail("INVALID_PARAMETER_VALUE", "INVALID_PARAMETER_VALUE");
      }
    }
  }
  if (context.table !== null) {
    if (request.purpose !== "ASSISTANT") {
      throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
    }
    fields["objectName"] = context.table.metadata.objectName;
    fields["columnNames"] = [...context.table.metadata.columnNames];
    fields["columnTypes"] = [...context.table.metadata.columnTypes];
  }
  if (hasText) {
    fields["text"] = request.text;
  }
  if (hasErrorCode) {
    fields["errorCode"] = request.errorCode;
  }
  if (hasQueryShape) {
    fields["queryShape"] = Object.freeze([...(request.queryShape as readonly string[])]);
  }
  if (Object.keys(fields).length === 0) {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }
  return fields;
}

function validatePolicy(request: FrozenRequest, context: NormalizedContext): Record<string, unknown> {
  if (!context.enabled) throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  if (request.allowed !== undefined) {
    if (!request.allowed.includes("read") || !request.allowed.includes("egress")) {
      throw fail("INSUFFICIENT_PRIVILEGES", "INSUFFICIENT_PRIVILEGES");
    }
  } else if (request.caller === "CLI" || request.caller === "MCP") {
    throw fail("INSUFFICIENT_PRIVILEGES", "INSUFFICIENT_PRIVILEGES");
  }
  if (context.model === null || !context.model.purposes.includes(request.purpose)) {
    throw fail("AI_DATA_SCOPE_VIOLATION", "AI_DATA_SCOPE_VIOLATION");
  }
  return buildFields(request, context);
}

function parseBudget(raw: unknown): number {
  if (raw === undefined) return 0;
  if (typeof raw !== "string") throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  const value = raw.trim();
  if (value === "") return 0;
  if (!/^\d+$/.test(value)) throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  const parsed = Number(value);
  if (!Number.isSafeInteger(parsed)) throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  return parsed;
}

// 環境全体をアダプターへ直接渡す。ここではトークンに触れない。
function readSettings(deps: Pick<AiGovernanceDeps, "env">): Settings {
  let raw: unknown;
  try {
    raw = deps.env();
  } catch {
    throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  }
  if (!isRecord(raw)) throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  const routeRaw = Object.hasOwn(raw, "AI_ROUTE_JSON") ? raw["AI_ROUTE_JSON"] : undefined;
  if (routeRaw !== undefined && typeof routeRaw !== "string") {
    throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  }
  const budgetRaw = Object.hasOwn(raw, "AI_DAILY_BUDGET_MICROS")
    ? raw["AI_DAILY_BUDGET_MICROS"]
    : undefined;
  const dailyLimit = parseBudget(budgetRaw);
  return { env: raw, routeJson: routeRaw, dailyLimit };
}

function validateAdapter(value: unknown): AiAdapter {
  if (
    !isRecord(value) ||
    typeof value.id !== "string" || !DEPLOY_ID.test(value.id) ||
    typeof value.version !== "string" || !DEPLOY_ID.test(value.version) ||
    typeof value.timeoutMs !== "number" ||
    !Number.isSafeInteger(value.timeoutMs) ||
    value.timeoutMs < 1 || value.timeoutMs > 30000 ||
    typeof value.checkModel !== "function" ||
    typeof value.prepare !== "function"
  ) {
    throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  }
  return value as unknown as AiAdapter;
}

function makeMeta(
  context: NormalizedContext,
  attemptId: string,
  requestId: string,
  request: FrozenRequest,
  route: string | null,
  pricingVersion: string | null,
  at: number,
): AiMeta {
  return {
    attemptId,
    requestId,
    queryId: request.queryId ?? null,
    userId: context.user_id,
    primaryRoleId: context.primary_role_id,
    caller: request.caller,
    modelId: context.model?.model_id ?? null,
    purpose: request.purpose,
    route,
    pricingVersion,
    at,
  };
}

function recordReject(deps: Pick<AiGovernanceDeps, "ledger">, meta: AiMeta, code: string): void {
  try {
    deps.ledger().reject(meta, ledgerCode(code));
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") {
      throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
    }
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

function rejectPreSend(
  deps: Pick<AiGovernanceDeps, "ledger">,
  context: NormalizedContext,
  request: FrozenRequest,
  ids: { attemptId: string; requestId: string; at: number },
  route: string | null,
  pricingVersion: string | null,
  code: string,
): never {
  const meta = makeMeta(context, ids.attemptId, ids.requestId, request, route, pricingVersion, ids.at);
  recordReject(deps, meta, code);
  throw fail(code, code === "INVALID_PARAMETER_VALUE" ? "INVALID_PARAMETER_VALUE" : "AI_UNAVAILABLE");
}

function auditContextFailure(
  deps: Pick<AiGovernanceDeps, "context" | "ledger" | "now" | "newId">,
  session: string,
  request: FrozenRequest,
  ids: { attemptId: string; requestId: string },
  code: string,
): void {
  let identity: NormalizedContext | null = null;
  const attempts: Array<string | undefined> = [request.model, undefined];
  for (const model of attempts) {
    try {
      const raw = deps.context(contextQuery(session, model, undefined));
      identity = normalizeContext(raw, { model: model !== undefined, table: false });
      break;
    } catch {
      // 主体を確定できるまでモデルなしの文脈だけを試す。
    }
  }
  if (identity === null) return;
  let at: number;
  try {
    at = safeNow(deps);
    const requestId = ids.requestId;
    const attemptId = ids.attemptId;
    const meta = makeMeta(identity, attemptId, requestId, request, null, null, at);
    recordReject(deps, meta, code);
  } catch {
    // 元の拒否理由を固定のエラーコードで返す。
  }
}

function auditMalformed(
  deps: Pick<AiGovernanceDeps, "context" | "ledger" | "now" | "newId">,
  session: string,
  input: unknown,
): void {
  if (!isPlainRecord(input)) return;
  const caller = Object.hasOwn(input, "caller") ? input["caller"] : undefined;
  const purpose = Object.hasOwn(input, "purpose") ? input["purpose"] : undefined;
  if (
    typeof caller !== "string" || !CALLERS.has(caller) ||
    typeof purpose !== "string" || !PURPOSES.has(purpose)
  ) {
    return;
  }
  let queryId: string | undefined;
  if (Object.hasOwn(input, "queryId")) {
    const value = input["queryId"];
    if (typeof value === "string" && ID_PATTERN.test(value) && !value.includes("..")) {
      queryId = value;
    }
  }
  let context: NormalizedContext;
  try {
    context = normalizeContext(deps.context({ session }), { model: false, table: false });
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AUTHORIZATION_UNAVAILABLE") throw error;
    return;
  }
  try {
    const at = safeNow(deps);
    const request: FrozenRequest = {
      model: "",
      purpose: purpose as AiPurpose,
      caller: caller as AiCaller,
      queryId,
      allowed: undefined,
      table: undefined,
      text: undefined,
      errorCode: undefined,
      queryShape: undefined,
      deadlineMs: 0,
      signal: undefined,
    };
    const meta = makeMeta(
      context,
      freshId(deps, at),
      freshId(deps, at),
      request,
      null,
      null,
      at,
    );
    recordReject(deps, meta, "INVALID_PARAMETER_VALUE");
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AUTHORIZATION_UNAVAILABLE") throw error;
  }
}

function buildPlan(
  deps: Pick<AiGovernanceDeps, "context" | "env" | "adapter">,
  session: string,
  request: FrozenRequest,
  sqlBatch?: boolean,
): PlanOutcome {
  let context: NormalizedContext;
  try {
    context = getContext(deps, session, request.model, request.table);
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AUTHORIZATION_UNAVAILABLE"), "AUTHORIZATION_UNAVAILABLE"),
      context: null,
      route: null,
      pricing: null,
    };
  }
  let fields: Record<string, unknown>;
  try {
    fields = validatePolicy(request, context);
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AI_DATA_SCOPE_VIOLATION"), "AI_DATA_SCOPE_VIOLATION"),
      context,
      route: null,
      pricing: null,
    };
  }
  let settings: Settings;
  try {
    settings = readSettings(deps);
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AI_UNAVAILABLE"), "AI_UNAVAILABLE"),
      context,
      route: null,
      pricing: null,
    };
  }
  let adapter: AiAdapter;
  try {
    adapter = validateAdapter(deps.adapter(settings.env));
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AI_UNAVAILABLE"), "AI_UNAVAILABLE"),
      context,
      route: null,
      pricing: null,
    };
  }
  const model = context.model;
  if (model === null) {
    return { ok: false, code: "AI_DATA_SCOPE_VIOLATION", context, route: null, pricing: null };
  }
  try {
    adapter.checkModel(model.name, model.purposes, model.dimension);
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AI_DATA_SCOPE_VIOLATION"), "AI_DATA_SCOPE_VIOLATION"),
      context,
      route: adapter.id,
      pricing: adapter.version,
    };
  }
  let prepared: AiPreparedRequest;
  try {
    prepared = sqlBatch === true
      ? adapter.prepare(model.name, request.purpose, fields, context.scope, true)
      : adapter.prepare(model.name, request.purpose, fields, context.scope);
  } catch (error) {
    return {
      ok: false,
      code: normalizeCode(errorCodeOf(error, "AI_DATA_SCOPE_VIOLATION"), "AI_DATA_SCOPE_VIOLATION"),
      context,
      route: adapter.id,
      pricing: adapter.version,
    };
  }
  if (
    !isRecord(prepared) ||
    typeof prepared.reservedMicros !== "number" ||
    !Number.isSafeInteger(prepared.reservedMicros) ||
    prepared.reservedMicros < 0 ||
    typeof prepared.send !== "function"
  ) {
    return {
      ok: false,
      code: "AI_UNAVAILABLE",
      context,
      route: adapter.id,
      pricing: adapter.version,
    };
  }
  return {
    ok: true,
    plan: {
      context,
      prepared,
      snapshot: {
        context,
        contextKey: contextKey(context),
        routeJson: settings.routeJson,
        routeId: adapter.id,
        routeVersion: adapter.version,
        timeoutMs: adapter.timeoutMs,
        dailyLimit: settings.dailyLimit,
        reservedMicros: prepared.reservedMicros,
      },
    },
  };
}

function sameSnapshot(a: PlanSnapshot, b: PlanSnapshot): boolean {
  return a.contextKey === b.contextKey &&
    a.routeJson === b.routeJson &&
    a.routeId === b.routeId &&
    a.routeVersion === b.routeVersion &&
    a.timeoutMs === b.timeoutMs &&
    a.dailyLimit === b.dailyLimit &&
    a.reservedMicros === b.reservedMicros;
}

function getLedger(deps: Pick<AiGovernanceDeps, "ledger">): AiLedgerLike {
  try {
    return deps.ledger();
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") {
      throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
    }
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

function settleOrFail(ledger: AiLedgerLike, attemptId: string, result: AiSettleResult): void {
  try {
    ledger.settle(attemptId, result);
  } catch {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

function settlePending(ledger: AiLedgerLike, attemptId: string, code: string): void {
  settleOrFail(ledger, attemptId, {
    state: "SETTLEMENT_PENDING",
    inputTokens: null,
    outputTokens: null,
    neurons: null,
    estimatedMicros: null,
    errorCode: ledgerCode(code),
  });
}

function settleResult(
  ledger: AiLedgerLike,
  attemptId: string,
  result: ValidatedResult,
  success: boolean,
): void {
  const usage = {
    inputTokens: result.inputTokens,
    outputTokens: result.outputTokens,
    neurons: result.neurons,
  };
  if (success) {
    if (result.estimatedMicros !== null) {
      settleOrFail(ledger, attemptId, {
        state: "SUCCEEDED",
        ...usage,
        estimatedMicros: result.estimatedMicros,
        errorCode: null,
      });
    } else {
      settleOrFail(ledger, attemptId, {
        state: "SETTLEMENT_PENDING",
        ...usage,
        estimatedMicros: null,
        errorCode: null,
      });
    }
    return;
  }
  if (result.status === "unknown") {
    settlePending(ledger, attemptId, result.code ?? "AI_UNAVAILABLE");
    return;
  }
  const errorCode = ledgerCode(result.code ?? "AI_UNAVAILABLE");
  if (result.estimatedMicros !== null) {
    settleOrFail(ledger, attemptId, {
      state: "FAILED",
      ...usage,
      estimatedMicros: result.estimatedMicros,
      errorCode,
    });
  } else {
    settleOrFail(ledger, attemptId, {
      state: "SETTLEMENT_PENDING",
      ...usage,
      estimatedMicros: null,
      errorCode,
    });
  }
}

function failUnsent(ledger: AiLedgerLike, attemptId: string, code: string): never {
  settleOrFail(ledger, attemptId, {
    state: "FAILED",
    inputTokens: null,
    outputTokens: null,
    neurons: null,
    estimatedMicros: 0,
    errorCode: ledgerCode(code),
  });
  throw fail(code, "AI_UNAVAILABLE");
}

function validateResult(raw: unknown): ValidatedResult {
  if (!isRecord(raw)) throw fail("AI_RESPONSE_INVALID", "AI_RESPONSE_INVALID");
  const status = raw["status"];
  if (status !== "ok" && status !== "retry" && status !== "failed" && status !== "unknown") {
    throw fail("AI_RESPONSE_INVALID", "AI_RESPONSE_INVALID");
  }
  const textRaw = raw["text"];
  if (status === "ok" && typeof textRaw !== "string") {
    throw fail("AI_RESPONSE_INVALID", "AI_RESPONSE_INVALID");
  }
  const codeRaw = raw["code"];
  if (codeRaw !== undefined && typeof codeRaw !== "string") {
    throw fail("AI_RESPONSE_INVALID", "AI_RESPONSE_INVALID");
  }
  const optionalInt = (key: string): number | null => {
    const value = raw[key];
    if (value === undefined) return null;
    if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
      throw fail("AI_RESPONSE_INVALID", "AI_RESPONSE_INVALID");
    }
    return value;
  };
  return {
    status,
    text: status === "ok" ? (textRaw as string) : undefined,
    code: codeRaw,
    inputTokens: optionalInt("inputTokens"),
    outputTokens: optionalInt("outputTokens"),
    neurons: optionalInt("neurons"),
    estimatedMicros: optionalInt("estimatedMicros"),
  };
}

function validAssistantReply(text: string): boolean {
  return text.trim().length > 0 &&
    new TextEncoder().encode(text).length <= ASSISTANT_RESPONSE_MAX_BYTES;
}

function verifyAssistantReturn(
  deps: Pick<AiGovernanceDeps, "context" | "now">,
  session: string,
  request: FrozenRequest,
  previous: NormalizedContext,
): void {
  if (safeNow(deps) >= request.deadlineMs) {
    throw fail("STATEMENT_TIMEOUT", "AI_UNAVAILABLE");
  }
  let current: NormalizedContext;
  try {
    current = getContext(deps, session, request.model, request.table);
  } catch (error) {
    const code = normalizeCode(
      errorCodeOf(error, "AUTHORIZATION_UNAVAILABLE"),
      "AUTHORIZATION_UNAVAILABLE",
    );
    throw fail(code, "AUTHORIZATION_UNAVAILABLE");
  }
  if (contextKey(previous) !== contextKey(current)) {
    throw fail(contextDifferenceCode(previous, current), "AUTHORIZATION_UNAVAILABLE");
  }
}

function queryCancelled(): CoreFailure {
  return fail("QUERY_CANCELLED", "AI_UNAVAILABLE");
}

function checkCancelled(signal: AbortSignal | undefined): void {
  if (signal?.aborted) throw queryCancelled();
}

async function waitWithSignal(
  promise: Promise<void>,
  signal: AbortSignal | undefined,
): Promise<void> {
  if (signal === undefined) {
    await promise;
    return;
  }
  let onAbort: (() => void) | undefined;
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(new SendCancelled("cancelled"));
    if (signal.aborted) {
      onAbort();
    } else {
      signal.addEventListener("abort", onAbort, { once: true });
    }
  });
  void aborted.catch(() => undefined);
  try {
    await Promise.race([promise, aborted]);
  } finally {
    if (onAbort !== undefined) signal.removeEventListener("abort", onAbort);
  }
}

function startSend(
  prepared: Pick<AiPreparedRequest, "send">,
  timeoutMs: number,
  signal: AbortSignal | undefined,
): Promise<unknown> {
  let promise: Promise<unknown>;
  try {
    promise = Promise.resolve(prepared.send(timeoutMs, signal));
  } catch (error) {
    return Promise.reject(error);
  }
  return new Promise<unknown>((resolve, reject) => {
    let done = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;
    const cleanup = (): void => {
      if (timer !== undefined) {
        clearTimeout(timer);
        timer = undefined;
      }
      if (signal !== undefined && onAbort !== undefined) {
        signal.removeEventListener("abort", onAbort);
        onAbort = undefined;
      }
    };
    const finish = (fn: () => void): void => {
      if (done) return;
      done = true;
      cleanup();
      fn();
    };
    onAbort = () => finish(() => reject(new SendCancelled("cancelled")));
    if (signal !== undefined) {
      if (signal.aborted) {
        onAbort();
      } else {
        signal.addEventListener("abort", onAbort, { once: true });
      }
    }
    if (!done) {
      timer = setTimeout(() => finish(() => reject(new SendTimeout("timeout"))), timeoutMs);
    }
    promise.then(
      (value) => finish(() => resolve(value)),
      (error) => finish(() => reject(error)),
    );
  });
}

function sqlBatchReplyValid(valid: (reply: string) => boolean, reply: string): boolean {
  try {
    return valid(reply) === true;
  } catch {
    return false;
  }
}

async function runAttempt(
  deps: AiGovernanceDeps,
  session: string,
  request: FrozenRequest,
  requestId: string,
  baseline: PlanSnapshot | null,
  allowRetry: boolean,
  sqlBatch: SqlBatchInvocation | null = null,
): Promise<AttemptResult | RetryResult> {
  checkCancelled(request.signal);
  const at = safeNow(deps);
  const attemptId = freshId(deps, at);
  const ids = { attemptId, requestId, at };
  const outcome = buildPlan(deps, session, request, sqlBatch !== null);
  if (!outcome.ok) {
    if (baseline !== null) {
      if (outcome.context === null || !samePrincipal(baseline.context, outcome.context)) {
        const code = outcome.context === null ? outcome.code : "AUTHORIZATION_UNAVAILABLE";
        rejectPreSend(deps, baseline.context, request, ids, null, null, code);
      }
      rejectPreSend(deps, outcome.context, request, ids, outcome.route, outcome.pricing, outcome.code);
    }
    if (outcome.context === null) {
      auditContextFailure(deps, session, request, ids, outcome.code);
      throw fail(outcome.code, "AUTHORIZATION_UNAVAILABLE");
    }
    rejectPreSend(deps, outcome.context, request, ids, outcome.route, outcome.pricing, outcome.code);
  }
  const plan = outcome.plan;
  if (baseline !== null) {
    if (!samePrincipal(baseline.context, plan.context)) {
      rejectPreSend(deps, baseline.context, request, ids, null, null, "AUTHORIZATION_UNAVAILABLE");
    }
    if (!sameSnapshot(baseline, plan.snapshot)) {
      const code = baseline.contextKey === plan.snapshot.contextKey
        ? "AI_UNAVAILABLE"
        : contextDifferenceCode(baseline.context, plan.context);
      rejectPreSend(
        deps,
        plan.context,
        request,
        ids,
        plan.snapshot.routeId,
        plan.snapshot.routeVersion,
        code,
      );
    }
  }

  const nowBeforeReserve = safeNow(deps);
  if (nowBeforeReserve >= request.deadlineMs) {
    rejectPreSend(
      deps,
      plan.context,
      request,
      ids,
      plan.snapshot.routeId,
      plan.snapshot.routeVersion,
      "STATEMENT_TIMEOUT",
    );
  }
  const meta = makeMeta(
    plan.context,
    attemptId,
    requestId,
    request,
    plan.snapshot.routeId,
    plan.snapshot.routeVersion,
    nowBeforeReserve,
  );
  const ledger = getLedger(deps);
  let reserved: boolean;
  try {
    reserved = ledger.reserve(meta, plan.snapshot.reservedMicros, plan.snapshot.dailyLimit);
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") {
      throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
    }
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  if (reserved !== true) {
    if (reserved === false) throw fail("RESOURCE_LIMIT_EXCEEDED", "RESOURCE_LIMIT_EXCEEDED");
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  if (request.signal?.aborted) {
    return failUnsent(ledger, attemptId, "QUERY_CANCELLED");
  }
  if (deps.sync !== undefined) {
    try {
      await waitWithSignal(deps.sync(), request.signal);
    } catch (error) {
      if (error instanceof SendCancelled || request.signal?.aborted) {
        return failUnsent(ledger, attemptId, "QUERY_CANCELLED");
      }
      // 永続化を確認できない予約は解放しない。送信もしない。
      throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
    }
  }
  if (request.signal?.aborted) {
    return failUnsent(ledger, attemptId, "QUERY_CANCELLED");
  }

  const nowAfterSync = safeNow(deps);
  if (utcDay(nowAfterSync) !== utcDay(meta.at)) {
    return failUnsent(ledger, attemptId, "AI_UNAVAILABLE");
  }
  if (nowAfterSync >= request.deadlineMs) {
    return failUnsent(ledger, attemptId, "STATEMENT_TIMEOUT");
  }
  const freshOutcome = buildPlan(deps, session, request, sqlBatch !== null);
  if (!freshOutcome.ok) {
    return failUnsent(ledger, attemptId, freshOutcome.code);
  }
  const fresh = freshOutcome.plan;
  if (!sameSnapshot(plan.snapshot, fresh.snapshot)) {
    const code = plan.snapshot.contextKey === fresh.snapshot.contextKey
      ? "AI_UNAVAILABLE"
      : contextDifferenceCode(plan.context, fresh.context);
    return failUnsent(ledger, attemptId, code);
  }

  const nowFinal = safeNow(deps);
  if (utcDay(nowFinal) !== utcDay(meta.at)) {
    return failUnsent(ledger, attemptId, "AI_UNAVAILABLE");
  }
  const remaining = request.deadlineMs - nowFinal;
  if (remaining <= 0) return failUnsent(ledger, attemptId, "STATEMENT_TIMEOUT");
  const timeoutMs = Math.min(fresh.snapshot.timeoutMs, remaining);
  if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) {
    return failUnsent(ledger, attemptId, "STATEMENT_TIMEOUT");
  }
  if (request.signal?.aborted) {
    return failUnsent(ledger, attemptId, "QUERY_CANCELLED");
  }

  let rawResult: unknown;
  try {
    // 最終照合から送信呼び出しまでに await を挟まない。
    rawResult = await startSend(fresh.prepared, timeoutMs, request.signal);
  } catch (error) {
    const cancelled = error instanceof SendCancelled ||
      request.signal?.aborted === true ||
      errorCodeOf(error, "") === "QUERY_CANCELLED";
    const code = cancelled
      ? "QUERY_CANCELLED"
      : error instanceof SendTimeout
        ? "STATEMENT_TIMEOUT"
        : normalizeCode(errorCodeOf(error, "AI_UNAVAILABLE"), "AI_UNAVAILABLE");
    settlePending(ledger, attemptId, code);
    throw fail(code, "AI_UNAVAILABLE");
  }

  let result: ValidatedResult;
  try {
    result = validateResult(rawResult);
  } catch (error) {
    const code = request.signal?.aborted
      ? "QUERY_CANCELLED"
      : normalizeCode(errorCodeOf(error, "AI_RESPONSE_INVALID"), "AI_RESPONSE_INVALID");
    settlePending(ledger, attemptId, code);
    throw fail(code, code === "QUERY_CANCELLED" ? "AI_UNAVAILABLE" : "AI_RESPONSE_INVALID");
  }
  if (result.estimatedMicros !== null && result.estimatedMicros > plan.snapshot.reservedMicros) {
    const code = request.signal?.aborted ? "QUERY_CANCELLED" : "AI_RESPONSE_INVALID";
    settlePending(ledger, attemptId, code);
    throw fail(code, code === "QUERY_CANCELLED" ? "AI_UNAVAILABLE" : "AI_RESPONSE_INVALID");
  }

  if (result.status === "ok") {
    const text = result.text as string;
    if (isWorkbenchAssistantRequest(request)) {
      let failureCode: string | null = null;
      if (!validAssistantReply(text)) {
        failureCode = "AI_RESPONSE_INVALID";
      } else {
        try {
          verifyAssistantReturn(deps, session, request, plan.context);
        } catch (error) {
          failureCode = error instanceof CoreFailure ? error.code : "INTERNAL_ERROR";
        }
      }
      if (failureCode !== null) {
        settleResult(ledger, attemptId, {
          status: "failed",
          text: undefined,
          code: failureCode,
          inputTokens: result.inputTokens,
          outputTokens: result.outputTokens,
          neurons: result.neurons,
          estimatedMicros: result.estimatedMicros,
        }, false);
        if (request.signal?.aborted) throw fail("QUERY_CANCELLED", "AI_UNAVAILABLE");
        throw fail(failureCode, failureCode === "INTERNAL_ERROR" ? "INTERNAL_ERROR" : "AI_UNAVAILABLE");
      }
      settleResult(ledger, attemptId, result, true);
    } else if (sqlBatch !== null && !sqlBatchReplyValid(sqlBatch.valid, text)) {
      settleResult(ledger, attemptId, {
        status: "failed",
        text: undefined,
        code: "AI_RESPONSE_INVALID",
        inputTokens: result.inputTokens,
        outputTokens: result.outputTokens,
        neurons: result.neurons,
        estimatedMicros: result.estimatedMicros,
      }, false);
    } else {
      settleResult(ledger, attemptId, result, true);
    }
    if (request.signal?.aborted) throw fail("QUERY_CANCELLED", "AI_UNAVAILABLE");
    return { kind: "ok", text };
  }
  const code = normalizeCode(result.code ?? "AI_UNAVAILABLE", "AI_UNAVAILABLE");
  settleResult(ledger, attemptId, result, false);
  if (request.signal?.aborted) throw fail("QUERY_CANCELLED", "AI_UNAVAILABLE");
  if (result.status === "retry") {
    if (!allowRetry) throw fail(code, "AI_UNAVAILABLE");
    if (safeNow(deps) >= request.deadlineMs) {
      throw fail("STATEMENT_TIMEOUT", "AI_UNAVAILABLE");
    }
    return { kind: "retry", baseline: plan.snapshot };
  }
  if (result.status === "unknown" && code === "RESOURCE_LIMIT_EXCEEDED") {
    throw fail(code, "AI_UNAVAILABLE", "AI usage could not be verified.");
  }
  throw fail(code, "AI_UNAVAILABLE");
}

async function invokeGovernedInternal(
  deps: AiGovernanceDeps,
  session: string,
  input: AiInvokeRequest,
  sqlBatch: SqlBatchInvocation | null,
): Promise<string> {
  try {
    const frozen = freezeRequest(input);
    if (!frozen.ok) {
      auditMalformed(deps, session, input);
      throw fail("INVALID_PARAMETER_VALUE", "INVALID_PARAMETER_VALUE");
    }
    const request = frozen.request;
    checkCancelled(request.signal);
    const now = safeNow(deps);
    const requestId = freshId(deps, now);
    const effective = isWorkbenchAssistantRequest(request) &&
        request.deadlineMs > now + ASSISTANT_MAX_DEADLINE_MS
      ? {
          ...request,
          deadlineMs: Math.min(request.deadlineMs, now + ASSISTANT_MAX_DEADLINE_MS),
        }
      : request;
    const first = await runAttempt(deps, session, effective, requestId, null, true, sqlBatch);
    checkCancelled(effective.signal);
    if (first.kind === "ok") return first.text;
    checkCancelled(effective.signal);
    if (safeNow(deps) >= effective.deadlineMs) {
      throw fail("STATEMENT_TIMEOUT", "AI_UNAVAILABLE");
    }
    const second = await runAttempt(deps, session, effective, requestId, first.baseline, false, sqlBatch);
    checkCancelled(effective.signal);
    if (second.kind === "ok") return second.text;
    throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

export async function invokeGovernedAi(
  deps: AiGovernanceDeps,
  session: string,
  input: AiInvokeRequest,
): Promise<string> {
  return invokeGovernedInternal(deps, session, input, null);
}

export async function invokeSqlBatch(
  deps: AiGovernanceDeps,
  session: string,
  input: AiInvokeRequest,
  valid: (reply: string) => boolean,
): Promise<string> {
  return invokeGovernedInternal(deps, session, input, { valid });
}

export function preflightAiSql(
  deps: AiGovernanceDeps,
  session: string,
  input: AiInvokeRequest,
): void {
  try {
    const frozen = freezeRequest(input);
    if (!frozen.ok) {
      auditMalformed(deps, session, input);
      throw fail("INVALID_PARAMETER_VALUE", "INVALID_PARAMETER_VALUE");
    }
    const request = frozen.request;
    checkCancelled(request.signal);
    const outcome = buildPlan(deps, session, request, true);
    if (outcome.ok) return;
    const at = safeNow(deps);
    const requestId = freshId(deps, at);
    const attemptId = freshId(deps, at);
    const ids = { attemptId, requestId, at };
    if (outcome.context === null) {
      auditContextFailure(deps, session, request, ids, outcome.code);
      throw fail(outcome.code, "AUTHORIZATION_UNAVAILABLE");
    }
    rejectPreSend(deps, outcome.context, request, ids, outcome.route, outcome.pricing, outcome.code);
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

export function validateAiModelRegistration(
  deps: Pick<AiGovernanceDeps, "env" | "adapter">,
  model: AiModelRegistration,
): void {
  if (
    !isRecord(model) ||
    typeof model.name !== "string" || model.name.length === 0 ||
    !Array.isArray(model.purposes) || model.purposes.length === 0 ||
    !model.purposes.every((p) => typeof p === "string" && PURPOSES.has(p)) ||
    !(model.dimension === null ||
      (typeof model.dimension === "number" && Number.isSafeInteger(model.dimension)))
  ) {
    throw fail("INVALID_PARAMETER_VALUE", "INVALID_PARAMETER_VALUE");
  }
  try {
    const settings = readSettings(deps);
    const adapter = validateAdapter(deps.adapter(settings.env));
    adapter.checkModel(model.name, model.purposes, model.dimension);
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") throw error;
    throw fail(
      errorCodeOf(error, "AI_UNAVAILABLE"),
      errorCodeOf(error, "AI_UNAVAILABLE") === "AI_DATA_SCOPE_VIOLATION"
        ? "AI_DATA_SCOPE_VIOLATION"
        : "AI_UNAVAILABLE",
    );
  }
}

function historyString(value: unknown, nullable: boolean): string | null {
  if (value === null && nullable) return null;
  if (typeof value !== "string") throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  return value;
}

function historyInt(value: unknown, nullable: boolean): number | null {
  if (value === null && nullable) return null;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
  return value;
}

function formatHistoryRow(entry: AiHistoryEntry): (string | number | null)[] {
  if (!isRecord(entry)) throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  const at = historyInt(entry.at, false) as number;
  const atMicros = at * 1000;
  if (!Number.isSafeInteger(atMicros)) throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  return [
    historyString(entry.attemptId, false),
    historyString(entry.requestId, false),
    historyString(entry.queryId, true),
    historyString(entry.userId, false),
    historyString(entry.primaryRoleId, false),
    historyString(entry.caller, false),
    historyString(entry.modelId, true),
    historyString(entry.purpose, false),
    historyString(entry.route, true),
    atMicros,
    historyString(entry.state, false),
    historyInt(entry.inputTokens, true),
    historyInt(entry.outputTokens, true),
    historyInt(entry.neurons, true),
    historyInt(entry.reservedMicros, false),
    historyInt(entry.estimatedMicros, true),
    historyString(entry.pricingVersion, true),
    historyString(entry.errorCode, true),
  ];
}

export function readGovernedAiHistory(
  deps: {
    context: AiGovernanceDeps["context"];
    ledger: (() => AiLedgerLike) | null;
  },
  session: string,
): ResultSet {
  try {
    let raw: AiContext;
    try {
      raw = deps.context({ session });
    } catch (error) {
      throw contextFailure(error);
    }
    const context = normalizeContext(raw, { model: false, table: false });
    if (deps.ledger === null) return { columns: [...HISTORY_COLUMNS], rows: [] };
    let entries: AiHistoryEntry[];
    try {
      entries = deps.ledger().history(context.user_id, context.monitor_usage);
    } catch (error) {
      if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") {
        throw fail("AI_UNAVAILABLE", "AI_UNAVAILABLE");
      }
      throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
    }
    if (!Array.isArray(entries)) throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
    return { columns: [...HISTORY_COLUMNS], rows: entries.map(formatHistoryRow) };
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw fail("INTERNAL_ERROR", "INTERNAL_ERROR");
  }
}

export function createAiAdapterFromConfig(
  config: AiAccountConfig,
): (env: object) => AiAdapter {
  return (env) =>
    config.adapterFactory === undefined
      ? createAiAdapter(env, config.fetcher)
      : config.adapterFactory(env, config.fetcher);
}

export function createDefaultAiLedger(
  sql: AiLedgerSql,
  transaction: AiLedgerTransaction,
): AiLedgerLike {
  return new AiLedger(sql, transaction);
}
