// ML 時系列モデルの学習・推論の実行経路（docs/spec/ml-timeseries.md）。
// コアの ml_plan と通常の bind を前後で照合し、学習時だけエンジンの成果物を
// 不透明な publish_ml 記録へ渡す。成果物や学習入力は応答・ログ・キャッシュへ出さない。
import { base64ToBytes, bytesToBase64 } from "../account/export";
import { aiSourceProof } from "../ai/source-proof";
import type {
  Capability,
  MlAction,
  MlPlan,
  QueryResult,
  ResultSet,
  SessionInfo,
  WarehouseRequest,
} from "../core/types";
import { CoreFailure, edgeError, random128, uuid7, type StatementActor } from "../core/wasm";
import { ML_ARTIFACT_MAX_BYTES, parseMlPlan, sameMlAction } from "./contracts";

export type MlMode = "train" | "infer";
export type ArrowQueryResult = Extract<QueryResult, { kind: "arrow" }>;

export interface MlSqlHost {
  clock(): number;
  verifyState(): void;
  sessionInfo(session: string): SessionInfo;
  assertActor(session: string, actor: StatementActor | undefined): void;
  checkScope(
    session: string,
    sql: string,
    allowed: Capability[] | undefined,
  ): { route: string; capabilities: Capability[] };
  checkSelection(): void;
  mlPlan(session: string, sql: string): unknown;
  bind(
    session: string,
    sql: string,
    startedMs: number,
    allowed: Capability[] | undefined,
  ): WarehouseRequest | null;
  usableWarehouse(session: string): string;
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
      ml: MlAction;
    },
  ): Promise<{ result: ArrowQueryResult; warehouse: string }>;
  publish(input: {
    session: string;
    sql: string;
    proof: string;
    artifact: string;
    operation: string;
    seed: string;
    now: number;
  }): ResultSet;
}

export interface MlSqlRunInput {
  session: string;
  sql: string;
  mode: MlMode;
  allowed?: Capability[] | undefined;
  actor?: StatementActor | undefined;
  queryId: string;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。文の期限より短ければ優先する。 */
  deadlineMs?: number | undefined;
}

export type MlSqlRunResult =
  | { kind: "rows"; rows: ResultSet; executedOn: string; profile?: string }
  | { kind: "arrow"; arrow: string; executedOn: string; profile?: string };

interface BindingMetadata {
  proof: string;
  authorization: string;
}

function unsupported(): CoreFailure {
  return edgeError("FEATURE_NOT_SUPPORTED", "This ML statement is not supported.");
}

function unavailable(): CoreFailure {
  return edgeError("INTERNAL_ERROR", "The ML statement could not be completed.");
}

function changed(mode: MlMode): CoreFailure {
  return mode === "infer"
    ? edgeError("OBJECT_NOT_FOUND", "The ML model is not available under the current scope.")
    : edgeError("CATALOG_VERSION_CHANGED", "The ML statement authorization changed.");
}

function checkDeadlineError(): CoreFailure {
  return edgeError("STATEMENT_TIMEOUT", "The ML statement exceeded its deadline.");
}

function inspectBinding(request: WarehouseRequest, ml: MlAction): BindingMetadata {
  const authorization = request.result_authorization;
  if (authorization === undefined || authorization.time_dependent_policy !== false) throw unsupported();
  if (request.operation_id !== null) throw unsupported();
  if ((request.stages?.length ?? 0) > 0 || (request.streams?.length ?? 0) > 0) throw unsupported();
  const sequences = request.security.sequences;
  if ((sequences !== undefined && Object.keys(sequences).length > 0) || request.security.ranges !== undefined) {
    throw unsupported();
  }
  const proof = aiSourceProof({ ...request, ml });
  if (typeof proof !== "string" || proof.length === 0) throw unsupported();
  return { proof, authorization: JSON.stringify(authorization) };
}

function isTrainingAction(action: MlAction["action"]): boolean {
  return action === "train" || action === "train_classification";
}

function loadPlan(host: MlSqlHost, session: string, sql: string, mode: MlMode): MlPlan {
  let raw: unknown;
  try {
    raw = host.mlPlan(session, sql);
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw unavailable();
  }
  const plan = parseMlPlan(raw);
  if (plan === null) throw unsupported();
  if (mode === "train" ? !isTrainingAction(plan.ml.action) : isTrainingAction(plan.ml.action)) {
    throw unsupported();
  }
  return plan;
}

function requireWarehouse(host: MlSqlHost, session: string): string {
  try {
    return host.usableWarehouse(session);
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw unavailable();
  }
}

function assertScope(
  host: MlSqlHost,
  session: string,
  sql: string,
  allowed: Capability[] | undefined,
  mode: MlMode,
): void {
  const analysis = host.checkScope(session, sql, allowed);
  if (mode === "train") {
    if (analysis.route !== "control") throw unavailable();
    if (!analysis.capabilities.includes("admin") || !analysis.capabilities.includes("read")) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "ML training requires admin and read capabilities.");
    }
    if (allowed !== undefined && (!allowed.includes("admin") || !allowed.includes("read"))) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "ML training requires admin and read capabilities.");
    }
    return;
  }
  if (analysis.route !== "warehouse") throw unavailable();
  if (!analysis.capabilities.includes("read")) {
    throw edgeError("INSUFFICIENT_PRIVILEGES", "ML inference requires read capability.");
  }
  if (allowed !== undefined && !allowed.includes("read")) {
    throw edgeError("INSUFFICIENT_PRIVILEGES", "ML inference requires read capability.");
  }
}

function exactMediaType(value: string | null | undefined, expected: string): boolean {
  return typeof value === "string" && value.trim().toLowerCase() === expected;
}

/**
 * ローリング更新中の旧エンジンは ml を無視して元の SELECT を Arrow で返す。
 * 成功として受け入れるのは、契約した内部マーカーと厳密な Content-Type の両方が
 * 一致するときだけにする。
 */
function requireMlResponse(result: ArrowQueryResult, expected: "train" | "infer"): void {
  if (result.mlMarker !== expected) throw unavailable();
  const contentType = expected === "train" ? "application/octet-stream" : "application/vnd.apache.arrow.stream";
  if (!exactMediaType(result.contentType, contentType)) throw unavailable();
}

/** 学習成功時にエンジンが返す生の成果物（1〜32768バイト）を標準base64で返す。 */
function extractArtifact(result: ArrowQueryResult): string {
  requireMlResponse(result, "train");
  if (typeof result.arrow !== "string" || result.arrow.length === 0) throw unavailable();
  if (result.arrow.length > Math.ceil(ML_ARTIFACT_MAX_BYTES / 3) * 4) {
    throw edgeError("RESOURCE_LIMIT_EXCEEDED", "The ML model artifact exceeds the size limit.");
  }
  if (result.arrow.length % 4 !== 0) throw unavailable();
  let bytes: Uint8Array;
  try {
    bytes = base64ToBytes(result.arrow);
  } catch {
    throw unavailable();
  }
  if (bytes.length < 1) throw unavailable();
  if (bytes.length > ML_ARTIFACT_MAX_BYTES) {
    throw edgeError("RESOURCE_LIMIT_EXCEEDED", "The ML model artifact exceeds the size limit.");
  }
  const canonical = bytesToBase64(bytes);
  if (canonical !== result.arrow) throw unavailable();
  return canonical;
}

function validateInferenceResult(result: ArrowQueryResult): void {
  requireMlResponse(result, "infer");
  if (typeof result.arrow !== "string" || result.arrow.length === 0) throw unavailable();
}

export async function runMlSql(host: MlSqlHost, input: MlSqlRunInput): Promise<MlSqlRunResult> {
  const session = input.session;
  const originalSql = input.sql;
  const mode = input.mode;
  if (mode !== "train" && mode !== "infer") throw unsupported();
  const allowed = input.allowed === undefined ? undefined : [...input.allowed];
  const actor = input.actor === undefined ? undefined : { userId: input.actor.userId, role: input.actor.role };

  host.assertActor(session, actor);
  host.verifyState();
  host.checkSelection();
  assertScope(host, session, originalSql, allowed, mode);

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
  if (
    statementDeadlineMs !== undefined &&
    (!Number.isSafeInteger(statementDeadlineMs) || statementDeadlineMs < 0)
  ) {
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
    if (hasDeadline && now >= deadlineMs) throw checkDeadlineError();
  };
  checkDeadline();

  const plan = loadPlan(host, session, originalSql, mode);
  checkDeadline();
  const preRequest = host.bind(session, plan.select_sql, startedMs, allowed);
  if (preRequest === null) throw unsupported();
  const preMeta = inspectBinding(preRequest, plan.ml);
  const originalWarehouse = requireWarehouse(host, session);
  checkDeadline();

  let issuedProof: string | undefined;
  const checkAuthority = (): void => {
    checkDeadline();
    host.assertActor(session, actor);
    host.verifyState();
    host.checkSelection();
    assertScope(host, session, originalSql, allowed, mode);
    const currentPlan = loadPlan(host, session, originalSql, mode);
    if (
      currentPlan.proof !== plan.proof ||
      currentPlan.select_sql !== plan.select_sql ||
      !sameMlAction(currentPlan.ml, plan.ml)
    ) {
      throw changed(mode);
    }
    if (requireWarehouse(host, session) !== originalWarehouse) throw changed(mode);
    const rebound = host.bind(session, plan.select_sql, startedMs, allowed);
    if (rebound === null) throw changed(mode);
    const meta = inspectBinding(rebound, plan.ml);
    if (meta.proof !== preMeta.proof || meta.authorization !== preMeta.authorization) throw changed(mode);
    if (issuedProof !== undefined && meta.proof !== issuedProof) throw changed(mode);
  };

  let executed: { result: ArrowQueryResult; warehouse: string };
  try {
    executed = await host.executeRead(session, plan.select_sql, input.queryId, originalWarehouse, {
      ...(allowed === undefined ? {} : { allowed }),
      ...(actor === undefined ? {} : { actor }),
      startedMs,
      ...(toolDeadlineMs === undefined ? {} : { deadlineMs: toolDeadlineMs }),
      ml: plan.ml,
    });
  } catch (error) {
    if (error instanceof CoreFailure) throw error;
    throw unavailable();
  }
  checkDeadline();
  if (executed.warehouse !== originalWarehouse) throw changed(mode);
  const result = executed.result;
  if (typeof result.aiProof !== "string" || result.aiProof.length === 0 || result.aiProof !== preMeta.proof) {
    throw changed(mode);
  }
  if (typeof result.authorization !== "string" || result.authorization !== preMeta.authorization) {
    throw changed(mode);
  }
  issuedProof = result.aiProof;

  if (mode === "train") {
    const artifact = extractArtifact(result);
    checkAuthority();
    const now = host.clock();
    if (!Number.isSafeInteger(now) || now < 0) {
      throw edgeError("INTERNAL_ERROR", "Invalid statement clock.");
    }
    checkDeadline();
    const operation = uuid7(now);
    const seed = random128();
    const rows = host.publish({
      session,
      sql: originalSql,
      proof: plan.proof,
      artifact,
      operation,
      seed,
      now,
    });
    return {
      kind: "rows",
      rows,
      executedOn: executed.warehouse,
      ...(result.profile === undefined ? {} : { profile: result.profile }),
    };
  }

  validateInferenceResult(result);
  checkAuthority();
  checkDeadline();
  return {
    kind: "arrow",
    arrow: result.arrow,
    executedOn: executed.warehouse,
    ...(result.profile === undefined ? {} : { profile: result.profile }),
  };
}
