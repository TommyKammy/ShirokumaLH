// Maintenance build only. No HTTP handler or entry point in the shipped Worker.
// Caller fences writers and verifies that the operation ledger has settled.
function check(ok, message) {
  if (!ok) throw Error(message);
}

const MAX_SAFE = BigInt(Number.MAX_SAFE_INTEGER);
const DAY_MS = 86_400_000n;
const ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const SCOPE_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;
const CALLERS = new Set(["SQL", "WORKBENCH", "CLI", "MCP"]);
const PURPOSES = new Set([
  "COMPLETE", "CLASSIFY", "EXTRACT", "SUMMARIZE", "SENTIMENT", "TRANSLATE", "EMBED", "ASSISTANT",
]);
const STATES = new Set(["REJECTED", "RESERVED", "SUCCEEDED", "FAILED", "SETTLEMENT_PENDING"]);
const ERROR_CODES = new Set([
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

const AI_LEDGER_COLUMNS = [
  "attempt_id", "request_id", "query_id", "user_id", "primary_role_id",
  "caller", "model_id", "purpose", "route", "pricing_version", "at",
  "utc_day", "state", "reserved_micros", "input_tokens", "output_tokens",
  "neurons", "estimated_micros", "error_code",
];
const AI_DAY_COLUMNS = ["utc_day", "settled_micros", "held_micros"];
const AI_LEDGER_KEYS = new Set(AI_LEDGER_COLUMNS);
const AI_DAY_KEYS = new Set(AI_DAY_COLUMNS);
const AI_LEDGER_INSERT = `INSERT INTO ai_ledger (${AI_LEDGER_COLUMNS.join(", ")}) VALUES (${AI_LEDGER_COLUMNS.map(() => "?").join(", ")})`;
const AI_DAY_INSERT = `INSERT INTO ai_ledger_day (${AI_DAY_COLUMNS.join(", ")}) VALUES (${AI_DAY_COLUMNS.map(() => "?").join(", ")})`;

function isRecord(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function hasExactKeys(value, keys, expectedLength) {
  if (!isRecord(value)) return false;
  const own = Reflect.ownKeys(value);
  return own.length === expectedLength && own.every((key) => typeof key === "string" && keys.has(key));
}

function isSafeNonNegativeInt(value) {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isNullableSafeNonNegativeInt(value) {
  return value === null || isSafeNonNegativeInt(value);
}

function isId(value) {
  return typeof value === "string" && ID_PATTERN.test(value) && !value.includes("..");
}

function isScopeId(value) {
  return typeof value === "string" && SCOPE_PATTERN.test(value);
}

function utcDay(at) {
  return Number(BigInt(at) / DAY_MS);
}

function aiTables(sql) {
  const names = new Set(
    sql("SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('ai_ledger', 'ai_ledger_day')")
      .map((row) => row.name),
  );
  const hasLedger = names.has("ai_ledger");
  const hasDay = names.has("ai_ledger_day");
  check(hasLedger === hasDay, "incomplete AI ledger tables");
  return hasLedger;
}

function validateAiLedgerRow(row) {
  check(hasExactKeys(row, AI_LEDGER_KEYS, AI_LEDGER_COLUMNS.length), "invalid AI ledger row columns");
  const {
    attempt_id: attemptId,
    request_id: requestId,
    query_id: queryId,
    user_id: userId,
    primary_role_id: primaryRoleId,
    caller,
    model_id: modelId,
    purpose,
    route,
    pricing_version: pricingVersion,
    at,
    utc_day: day,
    state,
    reserved_micros: reservedMicros,
    input_tokens: inputTokens,
    output_tokens: outputTokens,
    neurons,
    estimated_micros: estimatedMicros,
    error_code: errorCode,
  } = row;
  check(
    isId(attemptId)
      && isId(requestId)
      && (queryId === null || isId(queryId))
      && isId(userId)
      && isId(primaryRoleId)
      && typeof caller === "string"
      && CALLERS.has(caller)
      && (modelId === null || isId(modelId))
      && typeof purpose === "string"
      && PURPOSES.has(purpose)
      && (route === null || isScopeId(route))
      && (pricingVersion === null || isScopeId(pricingVersion))
      && isSafeNonNegativeInt(at),
    "invalid AI ledger row",
  );
  check(isSafeNonNegativeInt(day) && day === utcDay(at), "invalid AI ledger day");
  check(typeof state === "string" && STATES.has(state), "invalid AI ledger state");
  check(
    isSafeNonNegativeInt(reservedMicros)
      && isNullableSafeNonNegativeInt(inputTokens)
      && isNullableSafeNonNegativeInt(outputTokens)
      && isNullableSafeNonNegativeInt(neurons)
      && isNullableSafeNonNegativeInt(estimatedMicros),
    "invalid AI ledger amount",
  );
  check(
    errorCode === null || (typeof errorCode === "string" && ERROR_CODES.has(errorCode)),
    "invalid AI ledger error code",
  );
  if (state === "REJECTED") {
    check(
      reservedMicros === 0
        && inputTokens === null
        && outputTokens === null
        && neurons === null
        && estimatedMicros === 0
        && errorCode !== null,
      "invalid AI ledger state",
    );
  } else {
    check(reservedMicros > 0, "invalid AI ledger state");
    if (state === "RESERVED") {
      check(
        inputTokens === null
          && outputTokens === null
          && neurons === null
          && estimatedMicros === null
          && errorCode === null,
        "invalid AI ledger state",
      );
    } else if (state === "SETTLEMENT_PENDING") {
      check(estimatedMicros === null, "invalid AI ledger state");
    } else if (state === "SUCCEEDED") {
      check(
        estimatedMicros !== null && errorCode === null && estimatedMicros <= reservedMicros,
        "invalid AI ledger state",
      );
    } else if (state === "FAILED") {
      check(
        estimatedMicros !== null && errorCode !== null && estimatedMicros <= reservedMicros,
        "invalid AI ledger state",
      );
    }
  }
  return { attemptId, day, state, reservedMicros, estimatedMicros };
}

function validateAiBackup(backup) {
  check(
    Array.isArray(backup.ai_ledger) && Array.isArray(backup.ai_ledger_day),
    "invalid AI ledger tables",
  );

  const expected = new Map();
  const attempts = new Set();
  let previousAttempt = null;
  for (const row of backup.ai_ledger) {
    const parsed = validateAiLedgerRow(row);
    check(!attempts.has(parsed.attemptId), "duplicate AI ledger attempt");
    attempts.add(parsed.attemptId);
    check(previousAttempt === null || previousAttempt < parsed.attemptId, "unordered AI ledger rows");
    previousAttempt = parsed.attemptId;

    const current = expected.get(parsed.day) ?? { held: 0n, settled: 0n };
    const heldDelta = parsed.state === "RESERVED" || parsed.state === "SETTLEMENT_PENDING"
      ? BigInt(parsed.reservedMicros)
      : 0n;
    const settledDelta = parsed.state === "SUCCEEDED" || parsed.state === "FAILED"
      ? BigInt(parsed.estimatedMicros)
      : 0n;
    const nextHeld = current.held + heldDelta;
    const nextSettled = current.settled + settledDelta;
    check(
      nextHeld <= MAX_SAFE && nextSettled <= MAX_SAFE && nextHeld + nextSettled <= MAX_SAFE,
      "unsafe AI ledger total",
    );
    if (nextHeld !== 0n || nextSettled !== 0n) {
      expected.set(parsed.day, { held: nextHeld, settled: nextSettled });
    }
  }

  const days = new Map();
  let previousDay = null;
  for (const row of backup.ai_ledger_day) {
    check(hasExactKeys(row, AI_DAY_KEYS, AI_DAY_COLUMNS.length), "invalid AI ledger day row");
    const { utc_day: day, settled_micros: settled, held_micros: held } = row;
    check(
      isSafeNonNegativeInt(day) && isSafeNonNegativeInt(settled) && isSafeNonNegativeInt(held),
      "invalid AI ledger day amount",
    );
    check(BigInt(settled) + BigInt(held) <= MAX_SAFE, "unsafe AI ledger day total");
    check(!days.has(day), "duplicate AI ledger day");
    check(previousDay === null || previousDay < day, "unordered AI ledger day rows");
    previousDay = day;
    days.set(day, { settled: BigInt(settled), held: BigInt(held) });
  }

  for (const [day, totals] of expected) {
    const row = days.get(day);
    check(row !== undefined, "missing AI ledger day total");
    check(row.held === totals.held && row.settled === totals.settled, "AI ledger day total mismatch");
  }
  for (const [day, row] of days) {
    const totals = expected.get(day) ?? { held: 0n, settled: 0n };
    check(row.held === totals.held && row.settled === totals.settled, "AI ledger day total mismatch");
  }
  return true;
}

function validate(backup, namespace) {
  check(isRecord(backup), "invalid backup");
  const { schema, ns, rows } = backup;
  check(
    (schema === 1 || schema === 2)
      && /^audit_[0-9a-f]{32}$/.test(ns)
      && ns === namespace,
    "wrong account schema or audit namespace",
  );
  check(Array.isArray(rows) && rows.length > 0 && rows.length < 3000, "expected a small account log");
  for (const [i, row] of rows.entries()) {
    check(row.version === i + 1 && typeof JSON.parse(row.entry).type === "string", "invalid account log");
  }
  const hasLedger = Object.prototype.hasOwnProperty.call(backup, "ai_ledger");
  const hasDay = Object.prototype.hasOwnProperty.call(backup, "ai_ledger_day");
  if (schema === 1) {
    check(!hasLedger && !hasDay, "AI ledger fields not allowed in schema 1");
    return false;
  }
  check(hasLedger && hasDay, "missing AI ledger tables");
  validateAiBackup(backup);
  return true;
}

function ready(storage) {
  const sql = (statement, ...args) => storage.sql.exec(statement, ...args).toArray();
  check(sql("SELECT version FROM account_schema WHERE id=1")[0]?.version === 1, "unsupported schema");
  check(!sql("SELECT 1 FROM audit_inflight LIMIT 1").length &&
        !sql("SELECT 1 FROM audit_outbox LIMIT 1").length, "audit pending");
  return sql;
}

function exportAi(sql) {
  if (!aiTables(sql)) return null;
  const aiLedger = sql(
    `SELECT ${AI_LEDGER_COLUMNS.join(", ")} FROM ai_ledger ORDER BY attempt_id`,
  ).map((row) => Object.fromEntries(AI_LEDGER_COLUMNS.map((column) => [column, row[column]])));
  const aiLedgerDay = sql(
    `SELECT ${AI_DAY_COLUMNS.join(", ")} FROM ai_ledger_day ORDER BY utc_day`,
  ).map((row) => Object.fromEntries(AI_DAY_COLUMNS.map((column) => [column, row[column]])));
  return { ai_ledger: aiLedger, ai_ledger_day: aiLedgerDay };
}

function sameAiRows(actual, expected, columns) {
  return Array.isArray(actual)
    && actual.length === expected.length
    && actual.every((row, i) => columns.every((column) => row[column] === expected[i][column]));
}

function sameAiBackup(actual, backup) {
  return sameAiRows(actual.ai_ledger, backup.ai_ledger, AI_LEDGER_COLUMNS)
    && sameAiRows(actual.ai_ledger_day, backup.ai_ledger_day, AI_DAY_COLUMNS);
}

export function exportAccount(storage, namespace) {
  const sql = ready(storage);
  const ai = exportAi(sql);
  const backup = {
    schema: ai ? 2 : 1,
    ns: sql("SELECT namespace FROM audit_sink WHERE id=1")[0]?.namespace,
    rows: sql("SELECT version, entry FROM authz_log ORDER BY version"),
  };
  if (ai) {
    backup.ai_ledger = ai.ai_ledger;
    backup.ai_ledger_day = ai.ai_ledger_day;
  }
  validate(backup, namespace);
  return backup;
}

// Invoke only in the isolated destination, before enabling ACCOUNT_RESTORE_ID.
// Restart with the normal Worker and a fresh restore ID before serving requests.
// For schema 2 backups, initialize the empty destination ledger tables with the
// existing AiLedger constructor first. Schema 2 requires both empty AI tables and
// is never merged into preexisting rows. Schema 1 keeps the original account-schema
// shape without AI fields (account_schema itself stays version 1).
export function importAccount(storage, namespace, backup) {
  const hasAi = validate(backup, namespace);
  storage.transactionSync(() => {
    const sql = ready(storage);
    const initializedAi = aiTables(sql);
    check(!sql("SELECT 1 FROM authz_log LIMIT 1").length &&
          !sql("SELECT 1 FROM audit_sink LIMIT 1").length &&
          !sql("SELECT 1 FROM sqlite_master WHERE name='account_restores'").length,
          "destination not empty");
    if (initializedAi) {
      check(!sql("SELECT 1 FROM ai_ledger LIMIT 1").length &&
            !sql("SELECT 1 FROM ai_ledger_day LIMIT 1").length,
            "destination not empty");
    }
    if (hasAi) {
      check(initializedAi, "AI ledger not initialized");
    }
    for (const { version, entry } of backup.rows) {
      sql("INSERT INTO authz_log(version, entry) VALUES(?, ?)", version, entry);
    }
    // The new empty outbox starts its own sequence.
    sql("INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
    if (hasAi) {
      for (const row of backup.ai_ledger) {
        sql(AI_LEDGER_INSERT, ...AI_LEDGER_COLUMNS.map((column) => row[column]));
      }
      for (const row of backup.ai_ledger_day) {
        sql(AI_DAY_INSERT, ...AI_DAY_COLUMNS.map((column) => row[column]));
      }
    }
    const actual = exportAccount(storage, namespace);
    check(actual.rows.length === backup.rows.length &&
          actual.rows.every((r, i) => r.version === backup.rows[i].version &&
                                     r.entry === backup.rows[i].entry), "account readback mismatch");
    if (hasAi) {
      check(actual.schema === 2 && sameAiBackup(actual, backup), "AI ledger readback mismatch");
    } else if (initializedAi) {
      check(actual.schema === 2 &&
            actual.ai_ledger.length === 0 &&
            actual.ai_ledger_day.length === 0, "AI ledger readback mismatch");
    } else {
      check(actual.schema === 1 &&
            !Object.prototype.hasOwnProperty.call(actual, "ai_ledger") &&
            !Object.prototype.hasOwnProperty.call(actual, "ai_ledger_day"),
            "AI ledger readback mismatch");
    }
  });
}
