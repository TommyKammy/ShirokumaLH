// AI SQL 文の実行（ai-sql.md §3.4）。正本の束縛を固定し、読み取りと各送信の前後で再照合する。
import { base64ToBytes, bytesToBase64 } from "../account/export";
import type { AiContext, Capability, QueryResult, SessionInfo, WarehouseRequest } from "../core/types";
import { CoreFailure, edgeError, uuid7, type StatementActor } from "../core/wasm";
import { invokeSqlBatch, preflightAiSql, type AiGovernanceDeps, type AiInvokeRequest } from "./governance";
import type { AiCaller, AiMeta } from "./ledger";
import { aiSourceProof } from "./source-proof";
import { evaluateAiSql, type AiSqlPlan, type AiSqlPurpose } from "./sql-batch";

export interface AiSqlHost {
  clock(): number;
  verifyState(): void;
  sessionInfo(session: string): SessionInfo;
  assertActor(session: string, actor: StatementActor | undefined): void;
  checkScope(session: string, sql: string, allowed: Capability[] | undefined): { route: string; capabilities: Capability[] };
  context(query: { session: string; model?: string; table?: string }): AiContext;
  usableWarehouse(session: string): string;
  bind(session: string, sql: string, startedMs: number, allowed: Capability[] | undefined): WarehouseRequest | null;
  executeRead(
    session: string,
    sql: string,
    queryId: string,
    warehouse: string,
    options: {
      allowed?: Capability[] | undefined;
      actor?: StatementActor | undefined;
      startedMs: number;
      deadlineMs?: number | undefined;
    },
  ): Promise<{ result: Extract<QueryResult, { kind: "arrow" }>; warehouse: string }>;
}

export interface AiSqlRunInput {
  session: string;
  sql: string;
  plan: AiSqlPlan;
  allowed: Capability[] | undefined;
  actor: StatementActor | undefined;
  queryId: string;
  caller: "SQL" | "WORKBENCH" | "CLI" | "MCP";
  signal?: AbortSignal | undefined;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。文の制限より短ければ優先する。 */
  deadlineMs?: number | undefined;
}

export interface AiSqlRunResult {
  arrow: string;
  executedOn: string;
  profile?: string;
}

type DefaultPurpose = "CLASSIFY" | "EXTRACT" | "SUMMARIZE" | "SENTIMENT" | "TRANSLATE";

interface EnvSnapshot {
  routeJson: string | undefined;
  defaultModelsJson: string | undefined;
  budgetMicros: string | undefined;
  defaults: Map<DefaultPurpose, string>;
}

interface BaseSnapshot {
  user_id: string;
  primary_role_id: string;
  roles: string[];
  enabled: boolean;
  scope: "METADATA_ONLY" | "MASKED_DATA";
}

interface ModelSnapshot {
  base: BaseSnapshot;
  model_id: string;
  name: string;
  purposes: string[];
  dimension: number | null;
}

interface BindingMetadata {
  proof: string;
  authorization: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function unavailable(): CoreFailure {
  return edgeError("AI_UNAVAILABLE", "AI is unavailable.");
}

function unsupported(): CoreFailure {
  return edgeError("FEATURE_NOT_SUPPORTED", "This AI SQL statement is not supported.");
}

function changed(): CoreFailure {
  return edgeError("CATALOG_VERSION_CHANGED", "The AI SQL authorization changed.");
}

function cancelled(): CoreFailure {
  return edgeError("QUERY_CANCELLED", "The query was cancelled.");
}

function invalidPlan(): never {
  throw edgeError("INVALID_PARAMETER_VALUE", "Invalid AI SQL plan.");
}

class MissingDefaultModel extends Error {
  readonly purpose: AiSqlPurpose;

  constructor(purpose: AiSqlPurpose) {
    super("AI_UNAVAILABLE");
    this.purpose = purpose;
  }
}

function parseCaller(value: unknown): AiCaller | null {
  switch (value) {
    case "SQL":
    case "WORKBENCH":
    case "CLI":
    case "MCP":
      return value;
    default:
      return null;
  }
}

function parsePurpose(value: unknown): AiSqlPurpose | null {
  switch (value) {
    case "COMPLETE":
    case "CLASSIFY":
    case "EXTRACT":
    case "SUMMARIZE":
    case "SENTIMENT":
    case "TRANSLATE":
    case "EMBED":
      return value;
    default:
      return null;
  }
}

function parseDefaultPurpose(key: string): DefaultPurpose | null {
  switch (key) {
    case "CLASSIFY":
    case "EXTRACT":
    case "SUMMARIZE":
    case "SENTIMENT":
    case "TRANSLATE":
      return key;
    default:
      return null;
  }
}

function parseDefaultModels(raw: string | undefined): Map<DefaultPurpose, string> {
  const defaults = new Map<DefaultPurpose, string>();
  if (raw === undefined || raw.trim() === "") return defaults;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw unavailable();
  }
  if (!isRecord(parsed)) throw unavailable();
  for (const key of Object.keys(parsed)) {
    const purpose = parseDefaultPurpose(key);
    if (purpose === null) throw unavailable();
    const value = parsed[key];
    if (typeof value !== "string" || value.length === 0 || value.length > 1024 || value.includes("\0")) {
      throw unavailable();
    }
    defaults.set(purpose, value);
  }
  return defaults;
}

function readOptionalString(raw: Record<string, unknown>, key: string): string | undefined {
  if (!Object.hasOwn(raw, key)) return undefined;
  const value = raw[key];
  if (value === undefined) return undefined;
  if (typeof value !== "string") throw unavailable();
  return value;
}

function readEnvSnapshot(deps: AiGovernanceDeps): EnvSnapshot {
  let raw: unknown;
  try {
    raw = deps.env();
  } catch {
    throw unavailable();
  }
  if (!isRecord(raw)) throw unavailable();
  const routeJson = readOptionalString(raw, "AI_ROUTE_JSON");
  const budgetMicros = readOptionalString(raw, "AI_DAILY_BUDGET_MICROS");
  const defaultModelsJson = readOptionalString(raw, "AI_DEFAULT_MODELS_JSON");
  return {
    routeJson,
    defaultModelsJson,
    budgetMicros,
    defaults: parseDefaultModels(defaultModelsJson),
  };
}

function sameEnv(a: EnvSnapshot, b: EnvSnapshot): boolean {
  return a.routeJson === b.routeJson &&
    a.defaultModelsJson === b.defaultModelsJson &&
    a.budgetMicros === b.budgetMicros;
}

function resolvePlan(
  plan: unknown,
  defaults: Map<DefaultPurpose, string>,
): { plan: AiSqlPlan; models: string[]; pairs: { model: string; purpose: AiSqlPurpose }[] } {
  if (!isRecord(plan) || typeof plan.sql !== "string" || plan.sql.length === 0 || !Array.isArray(plan.columns)) {
    invalidPlan();
  }
  const columns: AiSqlPlan["columns"] = [];
  const models: string[] = [];
  const pairs: { model: string; purpose: AiSqlPurpose }[] = [];
  const seenPairs = new Set<string>();
  let aiColumns = 0;
  for (const rawColumn of plan.columns) {
    if (!isRecord(rawColumn)) invalidPlan();
    if (rawColumn.kind === "pass") {
      const index = rawColumn.index;
      if (typeof index !== "number" || !Number.isInteger(index) || index < 0) invalidPlan();
      columns.push({ kind: "pass", index });
      continue;
    }
    if (rawColumn.kind !== "ai") invalidPlan();
    const name = rawColumn.name;
    const purpose = parsePurpose(rawColumn.purpose);
    if (typeof name !== "string" || name.length === 0 || purpose === null) invalidPlan();
    let model: string;
    if (purpose === "COMPLETE" || purpose === "EMBED") {
      const rawModel = rawColumn.model;
      if (
        typeof rawModel !== "string" || rawModel.length === 0 || rawModel.length > 1024 || rawModel.includes("\0")
      ) {
        invalidPlan();
      }
      model = rawModel;
    } else {
      if (rawColumn.model !== null) invalidPlan();
      const defaultPurpose = parseDefaultPurpose(purpose);
      if (defaultPurpose === null) invalidPlan();
      const resolved = defaults.get(defaultPurpose);
      if (resolved === undefined) throw new MissingDefaultModel(purpose);
      model = resolved;
    }
    const rawArgs = rawColumn.args;
    if (!Array.isArray(rawArgs)) invalidPlan();
    const args: number[] = [];
    for (const index of rawArgs) {
      if (typeof index !== "number" || !Number.isInteger(index) || index < 0) invalidPlan();
      args.push(index);
    }
    let labels: string[] | undefined;
    if (purpose === "CLASSIFY") {
      const rawLabels = rawColumn.labels;
      if (!Array.isArray(rawLabels) || rawLabels.length === 0) invalidPlan();
      labels = [];
      const seen = new Set<string>();
      for (const label of rawLabels) {
        if (typeof label !== "string" || seen.has(label)) invalidPlan();
        seen.add(label);
        labels.push(label);
      }
    } else if (rawColumn.labels !== undefined) {
      invalidPlan();
    }
    let dimension: number | undefined;
    if (purpose === "EMBED") {
      if (Object.hasOwn(rawColumn, "dimension") && rawColumn.dimension !== undefined) {
        const rawDimension = rawColumn.dimension;
        if (
          typeof rawDimension !== "number" ||
          !Number.isSafeInteger(rawDimension) ||
          rawDimension < 1 ||
          rawDimension > 4096
        ) {
          invalidPlan();
        }
        dimension = rawDimension;
      }
    } else if (rawColumn.dimension !== undefined) {
      invalidPlan();
    }
    columns.push({
      kind: "ai",
      name,
      purpose,
      model,
      args,
      ...(labels === undefined ? {} : { labels }),
      ...(dimension === undefined ? {} : { dimension }),
    });
    aiColumns++;
    if (!models.includes(model)) models.push(model);
    const pairKey = JSON.stringify([model, purpose]);
    if (!seenPairs.has(pairKey)) {
      seenPairs.add(pairKey);
      pairs.push({ model, purpose });
    }
  }
  if (columns.length === 0 || aiColumns === 0) invalidPlan();
  return { plan: { sql: plan.sql, columns }, models, pairs };
}

function firstAiPurpose(plan: unknown): AiSqlPurpose | null {
  if (!isRecord(plan) || !Array.isArray(plan.columns)) return null;
  for (const column of plan.columns) {
    if (!isRecord(column) || column.kind !== "ai") continue;
    const purpose = parsePurpose(column.purpose);
    if (purpose !== null) return purpose;
  }
  return null;
}

function validLedgerId(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(value) && !value.includes("..");
}

function auditRejected(
  deps: AiGovernanceDeps,
  base: BaseSnapshot,
  caller: AiCaller,
  queryId: string,
  purpose: AiSqlPurpose,
): void {
  let at: number;
  try {
    at = deps.now();
  } catch {
    return;
  }
  if (!Number.isSafeInteger(at) || at < 0) return;
  const nextId = (): string | null => {
    try {
      const id = deps.newId === undefined ? uuid7(at) : deps.newId();
      return validLedgerId(id) ? id : null;
    } catch {
      return null;
    }
  };
  const attemptId = nextId();
  const requestId = nextId();
  if (
    attemptId === null || requestId === null ||
    !validLedgerId(base.user_id) || !validLedgerId(base.primary_role_id)
  ) {
    return;
  }
  const meta: AiMeta = {
    attemptId,
    requestId,
    queryId: validLedgerId(queryId) ? queryId : null,
    userId: base.user_id,
    primaryRoleId: base.primary_role_id,
    caller,
    modelId: null,
    purpose,
    route: null,
    pricingVersion: null,
    at,
  };
  try {
    deps.ledger().reject(meta, "AI_UNAVAILABLE");
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") throw unavailable();
    throw edgeError("INTERNAL_ERROR", "The AI request could not be completed.");
  }
}

function captureBase(raw: AiContext): BaseSnapshot {
  const rolesRaw: unknown = raw.roles;
  if (
    typeof raw.user_id !== "string" ||
    typeof raw.primary_role_id !== "string" ||
    !Array.isArray(rolesRaw) ||
    typeof raw.enabled !== "boolean" ||
    (raw.scope !== "METADATA_ONLY" && raw.scope !== "MASKED_DATA")
  ) {
    throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL authorization is invalid.");
  }
  const roles: string[] = [];
  for (const role of rolesRaw) {
    if (typeof role !== "string") throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL authorization is invalid.");
    roles.push(role);
  }
  roles.sort();
  return {
    user_id: raw.user_id,
    primary_role_id: raw.primary_role_id,
    roles,
    enabled: raw.enabled,
    scope: raw.scope,
  };
}

function sameStrings(a: string[], b: string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

function compareBase(previous: BaseSnapshot, current: BaseSnapshot): void {
  if (
    previous.user_id !== current.user_id ||
    previous.primary_role_id !== current.primary_role_id ||
    !sameStrings(previous.roles, current.roles)
  ) {
    throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL authorization changed.");
  }
  if (!previous.enabled || !current.enabled) throw unavailable();
  if (previous.scope !== current.scope) {
    throw edgeError("AI_DATA_SCOPE_VIOLATION", "The AI data scope changed.");
  }
}

function captureModel(raw: AiContext): ModelSnapshot {
  const base = captureBase(raw);
  const id: unknown = raw.model_id;
  const name: unknown = raw.name;
  const purposesRaw: unknown = raw.purposes;
  const dimension: unknown = raw.dimension;
  if (
    typeof id !== "string" || id.length === 0 ||
    typeof name !== "string" || name.length === 0 ||
    !Array.isArray(purposesRaw) || purposesRaw.length === 0 ||
    !(dimension === null || (typeof dimension === "number" && Number.isSafeInteger(dimension)))
  ) {
    throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL authorization is invalid.");
  }
  const purposes: string[] = [];
  for (const purpose of purposesRaw) {
    if (typeof purpose !== "string") throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL authorization is invalid.");
    purposes.push(purpose);
  }
  purposes.sort();
  return { base, model_id: id, name, purposes, dimension };
}

function compareModel(previous: ModelSnapshot, current: ModelSnapshot): void {
  compareBase(previous.base, current.base);
  if (
    previous.model_id !== current.model_id ||
    previous.name !== current.name ||
    previous.dimension !== current.dimension
  ) {
    throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI model authorization changed.");
  }
  if (!sameStrings(previous.purposes, current.purposes)) {
    throw edgeError("AI_DATA_SCOPE_VIOLATION", "The AI model authorization changed.");
  }
}

function inspectBinding(request: WarehouseRequest): BindingMetadata {
  const authorization = request.result_authorization;
  if (authorization === undefined || authorization.time_dependent_policy !== false) throw unsupported();
  if (request.operation_id !== null) throw unsupported();
  if ((request.stages?.length ?? 0) > 0 || (request.streams?.length ?? 0) > 0) throw unsupported();
  const sequences = request.security.sequences;
  if ((sequences !== undefined && Object.keys(sequences).length > 0) || request.security.ranges !== undefined) {
    throw unsupported();
  }
  const proof = aiSourceProof(request);
  if (typeof proof !== "string" || proof.length === 0) throw unsupported();
  return { proof, authorization: JSON.stringify(authorization) };
}

function requestFor(
  model: string,
  purpose: AiSqlPurpose,
  caller: AiCaller,
  queryId: string,
  allowed: Capability[] | undefined,
  text: string,
  deadlineMs: number,
  signal?: AbortSignal,
): AiInvokeRequest {
  return {
    model,
    purpose,
    caller,
    queryId,
    ...(allowed === undefined ? {} : { allowed: [...allowed] }),
    text,
    deadlineMs,
    ...(signal === undefined ? {} : { signal }),
  };
}

export async function runAiSql(
  host: AiSqlHost,
  deps: AiGovernanceDeps | undefined,
  input: AiSqlRunInput,
): Promise<AiSqlRunResult> {
  const signal = input.signal;
  const throwIfCancelled = (): void => {
    if (signal?.aborted) throw cancelled();
  };
  throwIfCancelled();
  const session = input.session;
  const originalSql = input.sql;
  const allowed = input.allowed === undefined ? undefined : [...input.allowed];
  const actor = input.actor === undefined ? undefined : { userId: input.actor.userId, role: input.actor.role };
  const caller = parseCaller(input.caller);
  if (caller === null) throw edgeError("INVALID_PARAMETER_VALUE", "Invalid AI caller.");

  host.assertActor(session, actor);
  host.verifyState();
  const assertOriginalScope = (): void => {
    const analysis = host.checkScope(session, originalSql, allowed);
    if (analysis.route !== "warehouse") {
      throw edgeError("INTERNAL_ERROR", "AI SQL must use the warehouse route.");
    }
    if (!analysis.capabilities.includes("read") || !analysis.capabilities.includes("egress")) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "AI SQL requires read and egress capabilities.");
    }
    if (allowed !== undefined && (!allowed.includes("read") || !allowed.includes("egress"))) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "AI SQL requires read and egress capabilities.");
    }
  };
  assertOriginalScope();

  if (deps === undefined) throw unavailable();
  const startedMs = host.clock();
  if (!Number.isSafeInteger(startedMs) || startedMs < 0) {
    throw edgeError("INTERNAL_ERROR", "Invalid statement clock.");
  }
  const info = host.sessionInfo(session);
  const timeoutSeconds = info.statement_timeout_in_seconds;
  if (!Number.isSafeInteger(timeoutSeconds) || timeoutSeconds < 0) {
    throw edgeError("INTERNAL_ERROR", "Invalid statement timeout.");
  }
  const statementDeadlineMs = timeoutSeconds === 0 ? undefined : startedMs + timeoutSeconds * 1000;
  if (statementDeadlineMs !== undefined && (!Number.isSafeInteger(statementDeadlineMs) || statementDeadlineMs < 0)) {
    throw edgeError("INTERNAL_ERROR", "Invalid statement timeout.");
  }
  const toolDeadlineMs = input.deadlineMs;
  if (toolDeadlineMs !== undefined && (!Number.isSafeInteger(toolDeadlineMs) || toolDeadlineMs < 0)) {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid statement deadline.");
  }
  const deadlineMs = statementDeadlineMs === undefined
    ? (toolDeadlineMs ?? Number.MAX_SAFE_INTEGER)
    : (toolDeadlineMs === undefined ? statementDeadlineMs : Math.min(statementDeadlineMs, toolDeadlineMs));
  if (!Number.isSafeInteger(deadlineMs) || deadlineMs < 0) {
    throw edgeError("INTERNAL_ERROR", "Invalid statement timeout.");
  }
  const hasDeadline = statementDeadlineMs !== undefined || toolDeadlineMs !== undefined;
  const checkDeadline = (): void => {
    const now = host.clock();
    if (!Number.isSafeInteger(now) || now < 0) {
      throw edgeError("INTERNAL_ERROR", "Invalid statement clock.");
    }
    if (hasDeadline && now >= deadlineMs) {
      throw edgeError("STATEMENT_TIMEOUT", "The AI request exceeded its deadline.");
    }
  };
  // 期限切れのまま受付や読み取り、AI呼び出しを始めない。
  checkDeadline();

  const baseContext = host.context({ session });
  const baseSnapshot = captureBase(baseContext);
  const rowErrorMode = baseContext.row_error_mode;
  if (rowErrorMode !== undefined && rowErrorMode !== "ERROR" && rowErrorMode !== "NULL") {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid AI row error mode.");
  }
  const mode: "ERROR" | "NULL" = rowErrorMode === "NULL" ? "NULL" : "ERROR";
  if (!baseContext.enabled) {
    const purpose = firstAiPurpose(input.plan);
    if (purpose !== null) auditRejected(deps, baseSnapshot, caller, input.queryId, purpose);
    throw unavailable();
  }

  let initialEnv: EnvSnapshot;
  try {
    initialEnv = readEnvSnapshot(deps);
  } catch (error) {
    if (error instanceof CoreFailure && error.code === "AI_UNAVAILABLE") {
      const purpose = firstAiPurpose(input.plan);
      if (purpose !== null) auditRejected(deps, baseSnapshot, caller, input.queryId, purpose);
    }
    throw error;
  }
  let resolved: ReturnType<typeof resolvePlan>;
  try {
    resolved = resolvePlan(input.plan, initialEnv.defaults);
  } catch (error) {
    if (error instanceof MissingDefaultModel) {
      auditRejected(deps, baseSnapshot, caller, input.queryId, error.purpose);
      throw unavailable();
    }
    throw error;
  }
  let resolvedPlan = resolved.plan;

  const preRequest = host.bind(session, resolvedPlan.sql, startedMs, allowed);
  if (preRequest === null) throw unsupported();
  const preMeta = inspectBinding(preRequest);

  for (const pair of resolved.pairs) {
    throwIfCancelled();
    checkDeadline();
    preflightAiSql(
      deps,
      session,
      requestFor(pair.model, pair.purpose, caller, input.queryId, allowed, "", deadlineMs, signal),
    );
  }

  const models = new Map<string, ModelSnapshot>();
  for (const model of resolved.models) {
    const snapshot = captureModel(host.context({ session, model }));
    compareBase(baseSnapshot, snapshot.base);
    models.set(model, snapshot);
  }
  const embeddingDimensions = new Map<string, number>();
  for (const pair of resolved.pairs) {
    if (pair.purpose !== "EMBED") continue;
    const snapshot = models.get(pair.model);
    const dimension = snapshot?.dimension;
    if (
      snapshot === undefined ||
      typeof dimension !== "number" ||
      !Number.isSafeInteger(dimension) ||
      dimension < 1 ||
      dimension > 4096
    ) {
      throw edgeError("AI_DATA_SCOPE_VIOLATION", "The embedding model dimension is invalid.");
    }
    embeddingDimensions.set(pair.model, dimension);
  }
  if (embeddingDimensions.size > 0) {
    resolvedPlan = {
      sql: resolvedPlan.sql,
      columns: resolvedPlan.columns.map((column) => {
        if (column.kind !== "ai" || column.purpose !== "EMBED") return column;
        const dimension = embeddingDimensions.get(column.model as string);
        if (dimension === undefined) {
          throw edgeError("AI_DATA_SCOPE_VIOLATION", "The embedding model dimension is invalid.");
        }
        if (column.dimension !== undefined && column.dimension !== dimension) {
          throw new CoreFailure({
            code: "VECTOR_DIMENSION_MISMATCH",
            sqlstate: "22023",
            status: 400,
            message: "The embedding dimension does not match the registered model.",
          });
        }
        return { ...column, dimension };
      }),
    };
  }

  let originalWarehouse: string;
  try {
    originalWarehouse = host.usableWarehouse(session);
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw edgeError("INTERNAL_ERROR", "The AI SQL statement could not be completed.");
  }

  let issuedProof: string | undefined;
  const checkAuthority = (): void => {
    host.assertActor(session, actor);
    host.verifyState();
    assertOriginalScope();
    if (!sameEnv(initialEnv, readEnvSnapshot(deps))) throw unavailable();
    let currentWarehouse: string;
    try {
      currentWarehouse = host.usableWarehouse(session);
    } catch (error) {
      if (error instanceof CoreFailure) throw error;
      throw edgeError("INTERNAL_ERROR", "The AI SQL statement could not be completed.");
    }
    if (currentWarehouse !== originalWarehouse) throw changed();
    const rebound = host.bind(session, resolvedPlan.sql, startedMs, allowed);
    if (rebound === null) throw changed();
    const meta = inspectBinding(rebound);
    if (meta.proof !== preMeta.proof || meta.authorization !== preMeta.authorization) throw changed();
    if (issuedProof !== undefined && meta.proof !== issuedProof) throw changed();
  };
  const verifyContext = (model: string | undefined, raw: AiContext): void => {
    if (model === undefined) {
      compareBase(baseSnapshot, captureBase(raw));
      return;
    }
    const expected = models.get(model);
    if (expected === undefined) throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI model authorization changed.");
    compareModel(expected, captureModel(raw));
  };
  const validateAll = (): void => {
    throwIfCancelled();
    checkDeadline();
    checkAuthority();
    verifyContext(undefined, host.context({ session }));
    for (const model of models.keys()) {
      verifyContext(model, host.context({ session, model }));
    }
  };

  const wrappedDeps: AiGovernanceDeps = {
    ...deps,
    context: (query) => {
      if (query.session !== session) {
        throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI SQL session changed.");
      }
      if (query.table !== undefined) {
        throw edgeError("AI_DATA_SCOPE_VIOLATION", "AI SQL does not send table metadata.");
      }
      const model = query.model;
      if (model !== undefined) {
        if (typeof model !== "string" || !models.has(model)) {
          throw edgeError("AUTHORIZATION_UNAVAILABLE", "The AI model authorization changed.");
        }
      }
      checkAuthority();
      const fresh = deps.context(query);
      verifyContext(model, fresh);
      return fresh;
    },
  };

  throwIfCancelled();
  checkDeadline();
  let executed: Awaited<ReturnType<AiSqlHost["executeRead"]>>;
  try {
    executed = await host.executeRead(session, resolvedPlan.sql, input.queryId, originalWarehouse, {
      ...(allowed === undefined ? {} : { allowed }),
      ...(actor === undefined ? {} : { actor }),
      startedMs,
      ...(toolDeadlineMs !== undefined ? { deadlineMs } : {}),
    });
  } catch (error) {
    if (signal?.aborted) throw cancelled();
    if (error instanceof CoreFailure) throw error;
    throw edgeError("INTERNAL_ERROR", "The AI SQL statement could not be completed.");
  }
  throwIfCancelled();
  checkDeadline();
  if (executed.warehouse !== originalWarehouse) throw changed();
  const result = executed.result;
  if (typeof result.aiProof !== "string" || result.aiProof.length === 0 || result.aiProof !== preMeta.proof) {
    throw changed();
  }
  if (result.mappingPins !== "[]") throw unsupported();
  if (typeof result.authorization !== "string" || result.authorization !== preMeta.authorization) {
    throw changed();
  }
  issuedProof = result.aiProof;
  validateAll();

  const invoke = async (
    model: string,
    purpose: AiSqlPurpose,
    text: string,
    valid: (reply: string) => boolean,
  ): Promise<string> => {
    throwIfCancelled();
    const reply = await invokeSqlBatch(
      wrappedDeps,
      session,
      requestFor(model, purpose, caller, input.queryId, allowed, text, deadlineMs, signal),
      valid,
    );
    throwIfCancelled();
    return reply;
  };

  let output: Uint8Array;
  try {
    output = await evaluateAiSql(resolvedPlan, base64ToBytes(result.arrow), mode, invoke);
  } catch (error) {
    if (signal?.aborted) throw cancelled();
    if (error instanceof CoreFailure) throw error;
    throw edgeError("INTERNAL_ERROR", "The AI SQL statement could not be completed.");
  }
  throwIfCancelled();
  checkDeadline();
  validateAll();
  throwIfCancelled();

  return {
    arrow: bytesToBase64(output),
    executedOn: executed.warehouse,
    ...(result.profile === undefined ? {} : { profile: result.profile }),
  };
}
