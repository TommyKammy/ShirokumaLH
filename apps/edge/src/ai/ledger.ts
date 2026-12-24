// Account SQLite の AI 予算・利用量台帳。保存するのは固定列だけで、本文は扱わない。

export type AiLedgerSql = (sql: string, ...args: (string | number | null)[]) => Record<string, unknown>[];
export type AiLedgerTransaction = <T>(work: () => T) => T;

export type AiCaller = "SQL" | "WORKBENCH" | "CLI" | "MCP";
export type AiPurpose =
  | "COMPLETE"
  | "CLASSIFY"
  | "EXTRACT"
  | "SUMMARIZE"
  | "SENTIMENT"
  | "TRANSLATE"
  | "EMBED"
  | "ASSISTANT";
export type AiErrorCode =
  | "AI_UNAVAILABLE"
  | "AI_DATA_SCOPE_VIOLATION"
  | "AI_RESPONSE_INVALID"
  | "OBJECT_NOT_FOUND"
  | "INSUFFICIENT_PRIVILEGES"
  | "RESOURCE_LIMIT_EXCEEDED"
  | "AUTHORIZATION_UNAVAILABLE"
  | "INVALID_PARAMETER_VALUE"
  | "INTERNAL_ERROR";
export type AiLedgerState = "REJECTED" | "RESERVED" | "SUCCEEDED" | "FAILED" | "SETTLEMENT_PENDING";
export type AiSettlementState = "SUCCEEDED" | "FAILED" | "SETTLEMENT_PENDING";

export interface AiMeta {
  attemptId: string;
  requestId: string;
  queryId: string | null;
  userId: string;
  primaryRoleId: string;
  caller: AiCaller;
  modelId: string | null;
  purpose: AiPurpose;
  route: string | null;
  pricingVersion: string | null;
  at: number;
}

export interface AiSettleResult {
  state: AiSettlementState;
  inputTokens: number | null;
  outputTokens: number | null;
  neurons: number | null;
  estimatedMicros: number | null;
  errorCode: AiErrorCode | null;
}

export interface AiHistoryEntry extends AiMeta {
  state: AiLedgerState;
  reservedMicros: number;
  inputTokens: number | null;
  outputTokens: number | null;
  neurons: number | null;
  estimatedMicros: number | null;
  errorCode: AiErrorCode | null;
}

const CALLERS: ReadonlySet<string> = new Set(["SQL", "WORKBENCH", "CLI", "MCP"]);
const PURPOSES: ReadonlySet<string> = new Set([
  "COMPLETE", "CLASSIFY", "EXTRACT", "SUMMARIZE", "SENTIMENT", "TRANSLATE", "EMBED", "ASSISTANT",
]);
const ERROR_CODES: ReadonlySet<string> = new Set([
  "AI_UNAVAILABLE",
  "AI_DATA_SCOPE_VIOLATION",
  "AI_RESPONSE_INVALID",
  "OBJECT_NOT_FOUND",
  "INSUFFICIENT_PRIVILEGES",
  "RESOURCE_LIMIT_EXCEEDED",
  "AUTHORIZATION_UNAVAILABLE",
  "INVALID_PARAMETER_VALUE",
  "INTERNAL_ERROR",
]);
const STATES: ReadonlySet<string> = new Set(["REJECTED", "RESERVED", "SUCCEEDED", "FAILED", "SETTLEMENT_PENDING"]);

const META_KEYS: ReadonlySet<string> = new Set([
  "attemptId", "requestId", "queryId", "userId", "primaryRoleId", "caller",
  "modelId", "purpose", "route", "pricingVersion", "at",
]);
const SETTLE_KEYS: ReadonlySet<string> = new Set([
  "state", "inputTokens", "outputTokens", "neurons", "estimatedMicros", "errorCode",
]);

const ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const SCOPE_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;
const DAY_MS_BIGINT = 86_400_000n;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

const COLUMNS = `attempt_id, request_id, query_id, user_id, primary_role_id, caller, model_id,
  purpose, route, pricing_version, at, utc_day, state, reserved_micros, input_tokens,
  output_tokens, neurons, estimated_micros, error_code`;

const ERROR_CODE_SQL = `'AI_UNAVAILABLE', 'AI_DATA_SCOPE_VIOLATION', 'AI_RESPONSE_INVALID',
  'OBJECT_NOT_FOUND', 'INSUFFICIENT_PRIVILEGES', 'RESOURCE_LIMIT_EXCEEDED',
  'AUTHORIZATION_UNAVAILABLE', 'INVALID_PARAMETER_VALUE', 'INTERNAL_ERROR'`;

function invalid(): never {
  throw new Error("Invalid AI ledger input.");
}

function invalidState(): never {
  throw new Error("Invalid AI ledger state.");
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function hasOnlyKeys(value: object, keys: ReadonlySet<string>): boolean {
  for (const key of Reflect.ownKeys(value)) {
    if (typeof key !== "string" || !keys.has(key)) return false;
  }
  return true;
}

function isSafeNonNegativeInt(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isNullableSafeNonNegativeInt(value: unknown): value is number | null {
  return value === null || isSafeNonNegativeInt(value);
}

function isId(value: unknown): value is string {
  return typeof value === "string" && ID_PATTERN.test(value) && !value.includes("..");
}

function isScopeId(value: unknown): value is string {
  return typeof value === "string" && SCOPE_PATTERN.test(value);
}

function isErrorCode(value: unknown): value is AiErrorCode {
  return typeof value === "string" && ERROR_CODES.has(value);
}

function parseMeta(value: unknown): AiMeta {
  if (!isRecord(value) || !hasOnlyKeys(value, META_KEYS)) invalid();
  const {
    attemptId, requestId, queryId, userId, primaryRoleId, caller,
    modelId, purpose, route, pricingVersion, at,
  } = value;
  if (
    !isId(attemptId)
    || !isId(requestId)
    || !(queryId === null || isId(queryId))
    || !isId(userId)
    || !isId(primaryRoleId)
    || typeof caller !== "string"
    || !CALLERS.has(caller)
    || !(modelId === null || isId(modelId))
    || typeof purpose !== "string"
    || !PURPOSES.has(purpose)
    || !(route === null || isScopeId(route))
    || !(pricingVersion === null || isScopeId(pricingVersion))
    || !isSafeNonNegativeInt(at)
  ) invalid();
  return {
    attemptId,
    requestId,
    queryId,
    userId,
    primaryRoleId,
    caller: caller as AiCaller,
    modelId,
    purpose: purpose as AiPurpose,
    route,
    pricingVersion,
    at,
  };
}

function parseSettleResult(value: unknown): AiSettleResult {
  if (!isRecord(value) || !hasOnlyKeys(value, SETTLE_KEYS)) invalid();
  const { state, inputTokens, outputTokens, neurons, estimatedMicros, errorCode } = value;
  if (state !== "SUCCEEDED" && state !== "FAILED" && state !== "SETTLEMENT_PENDING") invalid();
  if (
    !isNullableSafeNonNegativeInt(inputTokens)
    || !isNullableSafeNonNegativeInt(outputTokens)
    || !isNullableSafeNonNegativeInt(neurons)
    || !isNullableSafeNonNegativeInt(estimatedMicros)
    || !(errorCode === null || isErrorCode(errorCode))
  ) invalid();
  if (state === "SETTLEMENT_PENDING" ? estimatedMicros !== null : estimatedMicros === null) invalid();
  if (state === "SUCCEEDED" && errorCode !== null) invalid();
  if (state === "FAILED" && errorCode === null) invalid();
  return { state, inputTokens, outputTokens, neurons, estimatedMicros, errorCode };
}

function storedNonNegativeInt(value: unknown): number {
  if (isSafeNonNegativeInt(value)) return value;
  if (typeof value === "bigint" && value >= 0n && value <= MAX_SAFE_BIGINT) return Number(value);
  return invalidState();
}

function storedNullableInt(value: unknown): number | null {
  return value === null ? null : storedNonNegativeInt(value);
}

function storedString(value: unknown): string {
  if (typeof value !== "string") invalidState();
  return value;
}

function storedNullableString(value: unknown): string | null {
  if (value === null) return null;
  if (typeof value === "string") return value;
  return invalidState();
}

function storedState(value: unknown): AiLedgerState {
  if (typeof value === "string" && STATES.has(value)) return value as AiLedgerState;
  return invalidState();
}

function storedCaller(value: unknown): AiCaller {
  if (typeof value === "string" && CALLERS.has(value)) return value as AiCaller;
  return invalidState();
}

function storedPurpose(value: unknown): AiPurpose {
  if (typeof value === "string" && PURPOSES.has(value)) return value as AiPurpose;
  return invalidState();
}

function storedErrorCode(value: unknown): AiErrorCode | null {
  if (value === null) return null;
  if (isErrorCode(value)) return value;
  return invalidState();
}

function utcDay(at: number): number {
  return Number(BigInt(at) / DAY_MS_BIGINT);
}

export class AiLedger {
  private readonly sql: AiLedgerSql;
  private readonly transaction: AiLedgerTransaction;

  constructor(sql: AiLedgerSql, transaction: AiLedgerTransaction) {
    this.sql = sql;
    this.transaction = transaction;
    this.sql(`CREATE TABLE IF NOT EXISTS ai_ledger (
      attempt_id TEXT PRIMARY KEY,
      request_id TEXT NOT NULL,
      query_id TEXT,
      user_id TEXT NOT NULL,
      primary_role_id TEXT NOT NULL,
      caller TEXT NOT NULL CHECK (caller IN ('SQL', 'WORKBENCH', 'CLI', 'MCP')),
      model_id TEXT,
      purpose TEXT NOT NULL CHECK (purpose IN
        ('COMPLETE', 'CLASSIFY', 'EXTRACT', 'SUMMARIZE', 'SENTIMENT', 'TRANSLATE', 'EMBED', 'ASSISTANT')),
      route TEXT,
      pricing_version TEXT,
      at INTEGER NOT NULL CHECK (at >= 0),
      utc_day INTEGER NOT NULL CHECK (utc_day >= 0),
      state TEXT NOT NULL CHECK (state IN ('REJECTED', 'RESERVED', 'SUCCEEDED', 'FAILED', 'SETTLEMENT_PENDING')),
      reserved_micros INTEGER NOT NULL CHECK (reserved_micros >= 0),
      input_tokens INTEGER CHECK (input_tokens IS NULL OR input_tokens >= 0),
      output_tokens INTEGER CHECK (output_tokens IS NULL OR output_tokens >= 0),
      neurons INTEGER CHECK (neurons IS NULL OR neurons >= 0),
      estimated_micros INTEGER CHECK (estimated_micros IS NULL OR estimated_micros >= 0),
      error_code TEXT CHECK (error_code IS NULL OR error_code IN (${ERROR_CODE_SQL})),
      CHECK (state != 'SETTLEMENT_PENDING' OR estimated_micros IS NULL)
    )`);
    this.sql(`CREATE TABLE IF NOT EXISTS ai_ledger_day (
      utc_day INTEGER PRIMARY KEY,
      settled_micros INTEGER NOT NULL CHECK (settled_micros >= 0),
      held_micros INTEGER NOT NULL CHECK (held_micros >= 0)
    )`);
    this.sql(`CREATE INDEX IF NOT EXISTS ai_ledger_user_at ON ai_ledger (user_id, at DESC, attempt_id DESC)`);
    this.sql(`CREATE INDEX IF NOT EXISTS ai_ledger_at ON ai_ledger (at DESC, attempt_id DESC)`);
  }

  reserve(metaInput: AiMeta, amount: number, dailyLimit: number): boolean {
    const meta = parseMeta(metaInput);
    if (!isSafeNonNegativeInt(amount) || amount === 0 || !isSafeNonNegativeInt(dailyLimit)) invalid();
    const day = utcDay(meta.at);
    return this.transaction(() => {
      this.assertAttemptAbsent(meta.attemptId);
      this.sql(
        "INSERT OR IGNORE INTO ai_ledger_day (utc_day, settled_micros, held_micros) VALUES (?, 0, 0)",
        day,
      );
      const dayRow = this.sql(
        "SELECT settled_micros, held_micros FROM ai_ledger_day WHERE utc_day = ?",
        day,
      )[0];
      if (!dayRow) return invalidState();
      const settled = storedNonNegativeInt(dayRow.settled_micros);
      const held = storedNonNegativeInt(dayRow.held_micros);
      if (BigInt(settled) + BigInt(held) + BigInt(amount) > BigInt(dailyLimit)) {
        this.insertEntry(meta, day, "REJECTED", 0, null, null, null, 0, "RESOURCE_LIMIT_EXCEEDED");
        return false;
      }
      const updated = this.sql(
        `UPDATE ai_ledger_day
         SET held_micros = held_micros + ?
         WHERE utc_day = ? AND held_micros + settled_micros + ? <= ?
         RETURNING held_micros, settled_micros`,
        amount, day, amount, dailyLimit,
      );
      if (updated.length !== 1) {
        this.insertEntry(meta, day, "REJECTED", 0, null, null, null, 0, "RESOURCE_LIMIT_EXCEEDED");
        return false;
      }
      const nextHeld = storedNonNegativeInt(updated[0]?.held_micros);
      storedNonNegativeInt(updated[0]?.settled_micros);
      if (BigInt(nextHeld) !== BigInt(held) + BigInt(amount)) return invalidState();
      this.insertEntry(meta, day, "RESERVED", amount, null, null, null, null, null);
      return true;
    });
  }

  reject(metaInput: AiMeta, codeInput: string): void {
    const meta = parseMeta(metaInput);
    if (!isErrorCode(codeInput)) invalid();
    const day = utcDay(meta.at);
    this.transaction(() => {
      this.assertAttemptAbsent(meta.attemptId);
      this.insertEntry(meta, day, "REJECTED", 0, null, null, null, 0, codeInput);
    });
  }

  settle(attemptIdInput: string, resultInput: AiSettleResult): void {
    if (!isId(attemptIdInput)) invalid();
    const attemptId = attemptIdInput;
    const result = parseSettleResult(resultInput);
    this.transaction(() => {
      const row = this.sql(
        `SELECT state, reserved_micros, input_tokens, output_tokens, neurons,
                estimated_micros, error_code, utc_day
         FROM ai_ledger WHERE attempt_id = ?`,
        attemptId,
      )[0];
      if (!row) throw new Error("AI ledger attempt not found.");
      const state = storedState(row.state);
      if (state === "REJECTED") throw new Error("AI ledger attempt was rejected.");
      if (state === "SUCCEEDED" || state === "FAILED") {
        if (sameSettlement(row, result)) return;
        throw new Error("Conflicting AI ledger settlement.");
      }
      if (state === "SETTLEMENT_PENDING" && result.state === "SETTLEMENT_PENDING") {
        if (sameSettlement(row, result)) return;
        throw new Error("Conflicting AI ledger settlement.");
      }
      if (result.state === "SETTLEMENT_PENDING") {
        this.updateEntry(attemptId, state, result);
        return;
      }
      const estimated = result.estimatedMicros;
      if (estimated === null) return invalid();
      const reserved = storedNonNegativeInt(row.reserved_micros);
      if (BigInt(estimated) > BigInt(reserved)) {
        throw new Error("AI ledger settlement exceeds reservation.");
      }
      const day = storedNonNegativeInt(row.utc_day);
      const dayRow = this.sql(
        "SELECT settled_micros, held_micros FROM ai_ledger_day WHERE utc_day = ?",
        day,
      )[0];
      if (!dayRow) return invalidState();
      const daySettled = storedNonNegativeInt(dayRow.settled_micros);
      const dayHeld = storedNonNegativeInt(dayRow.held_micros);
      const reservedBig = BigInt(reserved);
      if (BigInt(dayHeld) < reservedBig) return invalidState();
      const nextHeldBig = BigInt(dayHeld) - reservedBig;
      const nextSettledBig = BigInt(daySettled) + BigInt(estimated);
      if (nextSettledBig > MAX_SAFE_BIGINT) throw new Error("AI ledger amount overflow.");
      const maxSettledBefore = Number(MAX_SAFE_BIGINT - BigInt(estimated));
      const dayUpdate = this.sql(
        `UPDATE ai_ledger_day
         SET held_micros = held_micros - ?, settled_micros = settled_micros + ?
         WHERE utc_day = ? AND held_micros >= ? AND settled_micros <= ?
         RETURNING held_micros, settled_micros`,
        reserved, estimated, day, reserved, maxSettledBefore,
      );
      if (dayUpdate.length !== 1) return invalidState();
      const nextHeld = storedNonNegativeInt(dayUpdate[0]?.held_micros);
      const nextSettled = storedNonNegativeInt(dayUpdate[0]?.settled_micros);
      if (BigInt(nextHeld) !== nextHeldBig || BigInt(nextSettled) !== nextSettledBig) return invalidState();
      this.updateEntry(attemptId, state, result);
    });
  }

  history(userIdInput: string, monitorUsage: boolean): AiHistoryEntry[] {
    if (!isId(userIdInput)) invalid();
    if (typeof monitorUsage !== "boolean") invalid();
    const rows = monitorUsage
      ? this.sql(`SELECT ${COLUMNS} FROM ai_ledger ORDER BY at DESC, attempt_id DESC LIMIT 1000`)
      : this.sql(
        `SELECT ${COLUMNS} FROM ai_ledger WHERE user_id = ? ORDER BY at DESC, attempt_id DESC LIMIT 1000`,
        userIdInput,
      );
    return rows.map((row) => ({
      attemptId: storedString(row.attempt_id),
      requestId: storedString(row.request_id),
      queryId: storedNullableString(row.query_id),
      userId: storedString(row.user_id),
      primaryRoleId: storedString(row.primary_role_id),
      caller: storedCaller(row.caller),
      modelId: storedNullableString(row.model_id),
      purpose: storedPurpose(row.purpose),
      route: storedNullableString(row.route),
      pricingVersion: storedNullableString(row.pricing_version),
      at: storedNonNegativeInt(row.at),
      state: storedState(row.state),
      reservedMicros: storedNonNegativeInt(row.reserved_micros),
      inputTokens: storedNullableInt(row.input_tokens),
      outputTokens: storedNullableInt(row.output_tokens),
      neurons: storedNullableInt(row.neurons),
      estimatedMicros: storedNullableInt(row.estimated_micros),
      errorCode: storedErrorCode(row.error_code),
    }));
  }

  private assertAttemptAbsent(attemptId: string): void {
    if (this.sql("SELECT 1 FROM ai_ledger WHERE attempt_id = ?", attemptId).length > 0) {
      throw new Error("AI ledger attempt already exists.");
    }
  }

  private insertEntry(
    meta: AiMeta,
    day: number,
    state: AiLedgerState,
    reservedMicros: number,
    inputTokens: number | null,
    outputTokens: number | null,
    neurons: number | null,
    estimatedMicros: number | null,
    errorCode: string | null,
  ): void {
    this.sql(
      `INSERT INTO ai_ledger (${COLUMNS})
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      meta.attemptId,
      meta.requestId,
      meta.queryId,
      meta.userId,
      meta.primaryRoleId,
      meta.caller,
      meta.modelId,
      meta.purpose,
      meta.route,
      meta.pricingVersion,
      meta.at,
      day,
      state,
      reservedMicros,
      inputTokens,
      outputTokens,
      neurons,
      estimatedMicros,
      errorCode,
    );
  }

  private updateEntry(attemptId: string, expectedState: AiLedgerState, result: AiSettleResult): void {
    const changed = this.sql(
      `UPDATE ai_ledger
       SET state = ?, input_tokens = ?, output_tokens = ?, neurons = ?, estimated_micros = ?, error_code = ?
       WHERE attempt_id = ? AND state = ?
       RETURNING attempt_id`,
      result.state,
      result.inputTokens,
      result.outputTokens,
      result.neurons,
      result.estimatedMicros,
      result.errorCode,
      attemptId,
      expectedState,
    );
    if (changed.length !== 1) invalidState();
  }
}

function sameSettlement(row: Record<string, unknown>, result: AiSettleResult): boolean {
  return storedState(row.state) === result.state
    && storedNullableInt(row.input_tokens) === result.inputTokens
    && storedNullableInt(row.output_tokens) === result.outputTokens
    && storedNullableInt(row.neurons) === result.neurons
    && storedNullableInt(row.estimated_micros) === result.estimatedMicros
    && storedNullableString(row.error_code) === result.errorCode;
}
