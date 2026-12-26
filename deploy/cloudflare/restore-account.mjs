// Maintenance build only. No HTTP handler or entry point in the shipped Worker.
// Caller fences writers and verifies that the operation ledger has settled.
function check(ok, message) {
  if (!ok) throw Error(message);
}

const MAX_SAFE = BigInt(Number.MAX_SAFE_INTEGER);
const DAY_MS = 86_400_000n;
const ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const SCOPE_PATTERN = /^[A-Za-z0-9._-]{1,128}$/;
const AUDIT_NAMESPACE_PATTERN = /^audit_[0-9a-f]{32}$/;
const FREEZE_VARIABLE = "ACCOUNT_MAINTENANCE_FROZEN";
const TRANSFER_FORMAT = "shirokuma-account-transfer";
const PART_FORMAT = "shirokuma-account-part";
const TRANSFER_VERSION = 2;
const LEGACY_TRANSFER_VERSION = 1;
const PART_VERSION = 1;
const DEFAULT_PART_ROWS = 1000;
const MAX_PART_ROWS = 100_000;
const BUCKET_PATTERN = /^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/;
const TABLE_NAME_PATTERN = /^[A-Za-z0-9_]+\/tables\/[A-Za-z0-9_]+$/;
const PART_FILE_PATTERN = /^part-[0-9]{6}\.json$/;
const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const UUID_HEX_PATTERN = /^[0-9a-f]{32}$/;
const HEX64_PATTERN = /^[0-9a-f]{64}$/;
const LOCATION_PATH_PATTERN = /^[A-Za-z0-9_.-]+$/;
const ACCOUNT_ROW_KEYS = new Set(["version", "entry"]);
const ACCOUNT_ROW_COLUMN_COUNT = 2;
const PART_KEYS = new Set(["format", "version", "kind", "index", "rows"]);
const PART_COLUMN_COUNT = 5;
const STOP_POINT_KEYS = new Set([
  "accountSchema", "ledger", "audit", "queues", "gcReaders", "ai", "confirmation", "freeze",
]);
const STOP_CONFIRMATION_KEYS = new Set([
  "quiescent", "unsettled", "runningInstances", "tasksFrozen", "pipesFrozen", "gcFrozen",
  "auditPending",
]);
const STOP_LEDGER_KEYS = new Set(["firstVersion", "lastVersion", "count", "sha256"]);
const STOP_AUDIT_KEYS = new Set(["namespace", "cutoff"]);
const STOP_QUEUE_KEYS = new Set(["outbox", "inflight"]);
const STOP_AI_KEYS = new Set(["ledger", "day"]);
const STOP_COUNT_KEYS = new Set(["count", "sha256"]);
const STOP_FREEZE_KEYS = new Set(["variable", "value"]);
const MANIFEST_KEYS_V1 = new Set(["format", "version", "schema", "ns", "stopPoint", "physical", "parts"]);
const MANIFEST_KEYS_V2 = new Set([
  "format", "version", "schema", "ns", "stopPoint", "physical", "locations", "parts",
]);
const AUTHZ_PART_KEYS = new Set([
  "file", "kind", "index", "count", "firstVersion", "lastVersion", "sha256",
]);
const AI_PART_KEYS = new Set(["file", "kind", "index", "count", "sha256"]);
const ENTRY_TYPES_WITHOUT_PHYSICAL = new Set([
  "reserve_sequences", "invalidate_sessions", "execute_columns", "reject_columns",
  "prepare_clone", "prepare_create", "prepare_stream", "abandon_stream", "task_tick",
  "resource_tick", "task_step", "pipe_tick", "pipe_tick_selected", "pipe_preflight",
  "pipe_step", "prepare_export", "export_ready", "finish_export", "fail_export",
  "set_task_timing", "lease_insert", "wap_write_admit", "wap_audit_admit",
  "wap_audit_result", "wap_publish_admit", "wap_discard_admit", "wap_fail",
  "bootstrap", "complete_setup", "open_session_for", "dev_create_user", "open_session",
  "execute", "publish_table", "abandon_table", "publish_columns", "abandon_columns",
  "warehouse_event", "set_limits", "instance_start", "instance_stop",
  "gate_instance_stop", "storage_added",
]);
const COMMIT_REQUIREMENTS_WITHOUT_UUID = new Set([
  "assert-create", "assert-ref-snapshot-id", "assert-last-assigned-field-id",
  "assert-current-schema-id", "assert-last-assigned-partition-id",
  "assert-default-spec-id", "assert-default-sort-order-id",
]);
const COMMIT_UPDATE_ACTIONS_WITHOUT_REF = new Set([
  "upgrade-format-version", "add-schema", "set-current-schema", "add-spec",
  "set-default-spec", "add-sort-order", "set-default-sort-order", "set-snapshot-ref",
  "remove-snapshots", "remove-snapshot-ref", "remove-properties",
  "remove-partition-specs", "remove-statistics", "remove-partition-statistics",
  "remove-schemas", "add-encryption-key", "remove-encryption-key",
]);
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
const ML_CACHE_TABLES_KEY = "__INTERNAL_ML_RESULT_CACHE_TABLES__";
const ML_ARTIFACT_FINGERPRINT_PATTERN = /^[0-9a-f]{16}$/;
const FNV64_OFFSET_BASIS = 0xcbf29ce484222325n;
const FNV64_PRIME = 0x100000001b3n;
const FNV64_MASK = 0xffffffffffffffffn;
const AI_LEDGER_KEYS = new Set(AI_LEDGER_COLUMNS);
const AI_DAY_KEYS = new Set(AI_DAY_COLUMNS);
const AI_LEDGER_INSERT = `INSERT INTO ai_ledger (${AI_LEDGER_COLUMNS.join(", ")}) VALUES (${AI_LEDGER_COLUMNS.map(() => "?").join(", ")})`;
const AI_DAY_INSERT = `INSERT INTO ai_ledger_day (${AI_DAY_COLUMNS.join(", ")}) VALUES (${AI_DAY_COLUMNS.map(() => "?").join(", ")})`;

const SHA256_K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

function sha256Bytes(bytes) {
  const length = bytes.length;
  const paddedLength = (((length + 9 + 63) >> 6) << 6);
  const padded = new Uint8Array(paddedLength);
  padded.set(bytes);
  padded[length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(paddedLength - 8, Math.floor(length / 0x20000000));
  view.setUint32(paddedLength - 4, (length * 8) >>> 0);
  const h = new Uint32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]);
  const w = new Uint32Array(64);
  for (let offset = 0; offset < paddedLength; offset += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(offset + i * 4);
    for (let i = 16; i < 64; i++) {
      const x = w[i - 15];
      const y = w[i - 2];
      const s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
      const s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
    }
    let a = h[0], b = h[1], c = h[2], d = h[3];
    let e = h[4], f = h[5], g = h[6], hh = h[7];
    for (let i = 0; i < 64; i++) {
      const s1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const ch = (e & f) ^ (~e & g);
      const t1 = (hh + s1 + ch + SHA256_K[i] + w[i]) >>> 0;
      const s0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (s0 + maj) >>> 0;
      hh = g;
      g = f;
      f = e;
      e = (d + t1) >>> 0;
      d = c;
      c = b;
      b = a;
      a = (t1 + t2) >>> 0;
    }
    h[0] = (h[0] + a) >>> 0;
    h[1] = (h[1] + b) >>> 0;
    h[2] = (h[2] + c) >>> 0;
    h[3] = (h[3] + d) >>> 0;
    h[4] = (h[4] + e) >>> 0;
    h[5] = (h[5] + f) >>> 0;
    h[6] = (h[6] + g) >>> 0;
    h[7] = (h[7] + hh) >>> 0;
  }
  return [...h].map((value) => value.toString(16).padStart(8, "0")).join("");
}

function sha256Hex(text) {
  return sha256Bytes(new TextEncoder().encode(text));
}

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

function isUuid(value) {
  return typeof value === "string" && UUID_PATTERN.test(value);
}

function utcDay(at) {
  return Number(BigInt(at) / DAY_MS);
}

function freezeSupplied(options) {
  const opts = isRecord(options) ? options : {};
  if (opts.frozen === false) return false;
  const env = opts.env !== undefined
    ? opts.env
    : (typeof process !== "undefined" ? process.env : undefined);
  return isRecord(env) && env[FREEZE_VARIABLE] === "1";
}

export function assertMaintenanceFrozen(options = {}) {
  check(
    freezeSupplied(options),
    `maintenance freeze not confirmed (${FREEZE_VARIABLE}=1)`,
  );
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

function validateAccountRow(row, expectedVersion) {
  check(hasExactKeys(row, ACCOUNT_ROW_KEYS, ACCOUNT_ROW_COLUMN_COUNT), "invalid account log");
  check(row.version === expectedVersion && typeof row.entry === "string", "invalid account log");
  let parsed;
  try {
    parsed = JSON.parse(row.entry);
  } catch {
    throw Error("invalid account log");
  }
  check(isRecord(parsed) && typeof parsed.type === "string", "invalid account log");
}

function validate(backup, namespace) {
  check(isRecord(backup), "invalid backup");
  const { schema, ns, rows } = backup;
  check(
    (schema === 1 || schema === 2)
      && typeof ns === "string"
      && AUDIT_NAMESPACE_PATTERN.test(ns)
      && ns === namespace,
    "wrong account schema or audit namespace",
  );
  check(Array.isArray(rows) && rows.length > 0, "invalid account log");
  for (const [i, row] of rows.entries()) {
    validateAccountRow(row, i + 1);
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

function readGcReaders(sql) {
  const exists = sql("SELECT 1 AS present FROM sqlite_master WHERE type='table' AND name='gc_readers'").length;
  if (!exists) return 0;
  return Number(sql("SELECT COUNT(*) AS n FROM gc_readers")[0]?.n ?? 0);
}

function tableHasRows(sql, name) {
  const exists = sql("SELECT 1 AS present FROM sqlite_master WHERE type='table' AND name=?", name).length;
  return exists > 0 && sql(`SELECT 1 FROM ${name} LIMIT 1`).length > 0;
}

function readAudit(sql, namespace) {
  const sink = sql("SELECT namespace, cutoff FROM audit_sink WHERE id=1")[0];
  check(
    sink !== undefined
      && typeof sink.namespace === "string"
      && AUDIT_NAMESPACE_PATTERN.test(sink.namespace)
      && sink.namespace === namespace,
    "wrong account schema or audit namespace",
  );
  check(isSafeNonNegativeInt(sink.cutoff), "invalid audit cutoff");
  const outbox = Number(sql("SELECT COUNT(*) AS n FROM audit_outbox")[0]?.n ?? 0);
  const inflight = Number(sql("SELECT COUNT(*) AS n FROM audit_inflight")[0]?.n ?? 0);
  check(outbox === 0 && inflight === 0, "audit pending");
  return { namespace: sink.namespace, cutoff: sink.cutoff, outbox, inflight };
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

function readAccountStorage(storage, namespace, options = {}) {
  const sql = ready(storage);
  const audit = readAudit(sql, namespace);
  const rows = sql("SELECT version, entry FROM authz_log ORDER BY version")
    .map((row) => ({ version: row.version, entry: row.entry }));
  const hasAi = aiTables(sql);
  const ai = hasAi ? exportAi(sql) : null;
  const backup = { schema: hasAi ? 2 : 1, ns: audit.namespace, rows };
  if (hasAi) {
    backup.ai_ledger = ai.ai_ledger;
    backup.ai_ledger_day = ai.ai_ledger_day;
  }
  validate(backup, namespace);
  const gcReaders = readGcReaders(sql);
  if (options.requireGcIdle !== false) check(gcReaders === 0, "GC readers pending");
  return { backup, audit, gcReaders };
}

function stringMap(value, label) {
  check(isRecord(value), `invalid ${label}`);
  const own = Reflect.ownKeys(value);
  check(own.every((key) => typeof key === "string"), `invalid ${label}`);
  const out = {};
  for (const key of own) {
    check(key !== "__proto__" && key !== "constructor" && key !== "prototype", `invalid ${label} key`);
    const item = value[key];
    check(typeof item === "string", `invalid ${label} value`);
    out[key] = item;
  }
  return out;
}

export function validatePhysicalMapping(physical) {
  if (physical === null) return null;
  check(isRecord(physical), "invalid physical mapping");
  check(
    typeof physical.bucket === "string" && BUCKET_PATTERN.test(physical.bucket),
    "invalid physical bucket",
  );
  const bucket = physical.bucket;
  const tableInput = stringMap(physical.tables, "physical tables");
  const uuidInput = stringMap(physical.uuids, "physical uuids");
  const tableKeys = Object.keys(tableInput);
  const uuidKeys = Object.keys(uuidInput);
  check(
    tableKeys.length > 0 && tableKeys.length === uuidKeys.length,
    "invalid physical mapping counts",
  );
  const tables = {};
  const locations = new Set();
  const prefix = `s3://${bucket}/`;
  for (const key of tableKeys) {
    check(TABLE_NAME_PATTERN.test(key), "invalid physical table name");
    const value = tableInput[key];
    check(value.startsWith(prefix) && value.endsWith(".metadata.json"), "invalid physical location");
    const path = value.slice(prefix.length);
    check(
      path.split("/").every((part) =>
        part.length > 0
        && part !== "."
        && part !== ".."
        && LOCATION_PATH_PATTERN.test(part)),
      "invalid physical location",
    );
    check(!locations.has(value), "duplicate physical location");
    locations.add(value);
    tables[key] = value;
  }
  const uuids = {};
  const targets = new Set();
  const oldKeys = new Set(uuidKeys);
  for (const key of uuidKeys) {
    const value = uuidInput[key];
    check(isUuid(key) && isUuid(value), "invalid physical UUID");
    check(key !== value, "self physical UUID mapping");
    check(!oldKeys.has(value), "chained physical UUID mapping");
    check(!targets.has(value), "duplicate physical UUID target");
    targets.add(value);
    uuids[key] = value;
  }
  return { bucket, tables, uuids };
}

function hasOwnKey(value, key) {
  return Object.prototype.hasOwnProperty.call(value, key);
}

function createMappingContext(physical) {
  const normalized = validatePhysicalMapping(physical);
  check(normalized !== null, "invalid physical mapping");
  const uuidByHex = new Map();
  for (const [from, to] of Object.entries(normalized.uuids)) {
    uuidByHex.set(from.replaceAll("-", ""), { from, to, toHex: to.replaceAll("-", "") });
  }
  return {
    physical: normalized,
    targetBucket: normalized.bucket,
    sourceBucket: null,
    locations: {},
    uuidByHex,
    mlModels: new Map(),
    stats: { uuids: 0, locations: 0 },
  };
}

function mapUuidReference(value, ctx, label, options = {}) {
  if (typeof value !== "string") throw Error(`invalid physical UUID in ${label}`);
  if (value === "") {
    if (options.allowEmpty) return "";
    throw Error(`physical mapping required for ${label}`);
  }
  let hex;
  let dashed;
  if (UUID_PATTERN.test(value)) {
    hex = value.replaceAll("-", "");
    dashed = true;
  } else if (UUID_HEX_PATTERN.test(value)) {
    hex = value;
    dashed = false;
  } else {
    throw Error(`invalid physical UUID in ${label}`);
  }
  if (ctx === null) throw Error(`physical mapping required for ${label}`);
  const mapped = ctx.uuidByHex.get(hex);
  if (mapped === undefined) {
    throw Error(`missing physical UUID mapping for ${label}: ${value}`);
  }
  ctx.stats.uuids++;
  return dashed ? mapped.to : mapped.toHex;
}

function parseS3Location(value, label) {
  if (typeof value !== "string" || !value.startsWith("s3://")) {
    throw Error(`unsupported physical location in ${label}`);
  }
  const rest = value.slice(5);
  const slash = rest.indexOf("/");
  if (slash <= 0) throw Error(`invalid physical location in ${label}`);
  const bucket = rest.slice(0, slash);
  const key = rest.slice(slash + 1);
  if (!BUCKET_PATTERN.test(bucket) || key.length === 0) {
    throw Error(`invalid physical location in ${label}`);
  }
  const body = key.endsWith("/") ? key.slice(0, -1) : key;
  if (
    body.length === 0
    || body.split("/").some((part) =>
      part.length === 0 || part === "." || part === ".." || !LOCATION_PATH_PATTERN.test(part))
  ) {
    throw Error(`invalid physical location in ${label}`);
  }
  return { bucket, key };
}

function mapLocationReference(value, ctx, label) {
  const parsed = parseS3Location(value, label);
  if (ctx === null) throw Error(`physical mapping required for ${label}`);
  if (parsed.bucket === ctx.targetBucket) return value;
  if (ctx.sourceBucket === null) {
    ctx.sourceBucket = parsed.bucket;
    ctx.locations[parsed.bucket] = ctx.targetBucket;
  } else if (ctx.sourceBucket !== parsed.bucket) {
    throw Error(`unknown physical location mapping for ${label}: ${parsed.bucket}`);
  }
  ctx.stats.locations++;
  return `s3://${ctx.targetBucket}/${parsed.key}`;
}

function sortedLocations(locations) {
  const out = {};
  for (const key of Object.keys(locations).sort()) out[key] = locations[key];
  return out;
}

function sameLocations(left, right) {
  const leftKeys = Object.keys(left).sort();
  const rightKeys = Object.keys(right).sort();
  return leftKeys.length === rightKeys.length
    && leftKeys.every((key, i) => key === rightKeys[i] && left[key] === right[key]);
}

function validateManifestLocations(locations, physical) {
  check(isRecord(locations), "invalid transfer locations");
  const own = Reflect.ownKeys(locations);
  check(own.every((key) => typeof key === "string"), "invalid transfer locations");
  check(own.length <= 1, "invalid transfer locations");
  const out = {};
  for (const key of own.map(String).sort()) {
    const value = locations[key];
    check(
      BUCKET_PATTERN.test(key)
        && typeof value === "string"
        && BUCKET_PATTERN.test(value),
      "invalid transfer locations",
    );
    check(physical !== null && value === physical.bucket, "invalid transfer locations");
    out[key] = value;
  }
  return out;
}

// Lossless JSON token tree: only changed string tokens are replaced, so numbers,
// text ordering, whitespace and all non-physical bytes stay exactly as written.
function parseLosslessJson(text, message) {
  if (typeof text !== "string") throw Error(message);
  let pos = 0;
  const fail = () => {
    throw Error(message);
  };
  const skipWhitespace = () => {
    while (pos < text.length) {
      const code = text.charCodeAt(pos);
      if (code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d) pos++;
      else break;
    }
  };
  const parseStringNode = () => {
    if (text[pos] !== '"') fail();
    const start = pos++;
    let value = "";
    while (pos < text.length) {
      const code = text.charCodeAt(pos++);
      if (code === 0x22) {
        return { kind: "string", value, start, end: pos };
      }
      if (code === 0x5c) {
        if (pos >= text.length) fail();
        const escaped = text[pos++];
        if (escaped === '"' || escaped === "\\" || escaped === "/") value += escaped;
        else if (escaped === "b") value += "\b";
        else if (escaped === "f") value += "\f";
        else if (escaped === "n") value += "\n";
        else if (escaped === "r") value += "\r";
        else if (escaped === "t") value += "\t";
        else if (escaped === "u") {
          const hex = text.slice(pos, pos + 4);
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) fail();
          value += String.fromCharCode(parseInt(hex, 16));
          pos += 4;
        } else {
          fail();
        }
      } else if (code < 0x20) {
        fail();
      } else {
        value += String.fromCharCode(code);
      }
    }
    fail();
  };
  const parseValue = (depth) => {
    if (depth > 512) fail();
    skipWhitespace();
    if (pos >= text.length) fail();
    const ch = text[pos];
    if (ch === "{") return parseObject(depth + 1);
    if (ch === "[") return parseArray(depth + 1);
    if (ch === '"') return parseStringNode();
    if (ch === "-" || (ch >= "0" && ch <= "9")) {
      const start = pos;
      if (text[pos] === "-") pos++;
      if (text[pos] === "0") {
        pos++;
      } else if (text[pos] >= "1" && text[pos] <= "9") {
        pos++;
        while (text[pos] >= "0" && text[pos] <= "9") pos++;
      } else {
        fail();
      }
      if (text[pos] === ".") {
        pos++;
        if (!(text[pos] >= "0" && text[pos] <= "9")) fail();
        while (text[pos] >= "0" && text[pos] <= "9") pos++;
      }
      if (text[pos] === "e" || text[pos] === "E") {
        pos++;
        if (text[pos] === "+" || text[pos] === "-") pos++;
        if (!(text[pos] >= "0" && text[pos] <= "9")) fail();
        while (text[pos] >= "0" && text[pos] <= "9") pos++;
      }
      return { kind: "number", raw: text.slice(start, pos), start, end: pos };
    }
    for (const literal of ["true", "false", "null"]) {
      if (text.startsWith(literal, pos)) {
        const start = pos;
        pos += literal.length;
        return { kind: "literal", raw: literal, start, end: pos };
      }
    }
    fail();
  };
  const parseObject = (depth) => {
    const start = pos++;
    const entries = [];
    const keys = new Set();
    skipWhitespace();
    if (text[pos] === "}") {
      pos++;
      return { kind: "object", entries, start, end: pos };
    }
    for (;;) {
      skipWhitespace();
      const key = parseStringNode();
      if (keys.has(key.value)) fail();
      keys.add(key.value);
      skipWhitespace();
      if (text[pos] !== ":") fail();
      pos++;
      const value = parseValue(depth);
      entries.push({ key: key.value, value });
      skipWhitespace();
      if (text[pos] === ",") {
        pos++;
        continue;
      }
      if (text[pos] === "}") {
        pos++;
        return { kind: "object", entries, start, end: pos };
      }
      fail();
    }
  };
  const parseArray = (depth) => {
    const start = pos++;
    const items = [];
    skipWhitespace();
    if (text[pos] === "]") {
      pos++;
      return { kind: "array", items, start, end: pos };
    }
    for (;;) {
      items.push(parseValue(depth));
      skipWhitespace();
      if (text[pos] === ",") {
        pos++;
        continue;
      }
      if (text[pos] === "]") {
        pos++;
        return { kind: "array", items, start, end: pos };
      }
      fail();
    }
  };
  const root = parseValue(0);
  skipWhitespace();
  if (pos !== text.length) fail();
  return { text, root, edits: [] };
}

function jsonObjectNode(node, label) {
  check(node !== undefined && node.kind === "object", `invalid ${label}`);
  return node;
}

function jsonArrayItems(node, label) {
  check(node !== undefined && node.kind === "array", `invalid ${label}`);
  return node.items;
}

function jsonStringValue(node, label) {
  check(node !== undefined && node.kind === "string", `invalid ${label}`);
  return node.value;
}

function jsonField(node, key, label) {
  const object = jsonObjectNode(node, label);
  const found = object.entries.find((entry) => entry.key === key);
  return found === undefined ? undefined : found.value;
}

function jsonHasField(node, key, label) {
  return jsonField(node, key, label) !== undefined;
}

function jsonIsNull(node) {
  return node !== undefined && node.kind === "literal" && node.raw === "null";
}

function jsonIsTrue(node) {
  return node !== undefined && node.kind === "literal" && node.raw === "true";
}

function jsonNumberEquals(node, expected, label) {
  check(node !== undefined && node.kind === "number", `invalid ${label}`);
  check(Number(node.raw) === expected, `invalid ${label}`);
}

function setJsonString(doc, node, value, label) {
  check(node !== undefined && node.kind === "string", `invalid ${label}`);
  if (node.value === value) return false;
  if (node.editIndex !== undefined) {
    doc.edits[node.editIndex].text = JSON.stringify(value);
  } else {
    node.editIndex = doc.edits.length;
    doc.edits.push({ start: node.start, end: node.end, text: JSON.stringify(value) });
  }
  node.value = value;
  return true;
}

function renderLosslessJson(doc) {
  if (doc.edits.length === 0) return doc.text;
  const edits = doc.edits.slice().sort((left, right) => left.start - right.start);
  let output = "";
  let cursor = 0;
  for (const edit of edits) {
    check(edit.start >= cursor && edit.end >= edit.start && edit.end <= doc.text.length, "invalid JSON edit");
    output += doc.text.slice(cursor, edit.start) + edit.text;
    cursor = edit.end;
  }
  return output + doc.text.slice(cursor);
}

const BASE64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function base64Value(code) {
  if (code >= 65 && code <= 90) return code - 65;
  if (code >= 97 && code <= 122) return code - 97 + 26;
  if (code >= 48 && code <= 57) return code - 48 + 52;
  if (code === 43) return 62;
  if (code === 47) return 63;
  return -1;
}

function decodeBase64Strict(text) {
  if (typeof text !== "string" || text.length === 0 || text.length % 4 !== 0) return null;
  const padding = text.endsWith("==") ? 2 : (text.endsWith("=") ? 1 : 0);
  const output = new Uint8Array((text.length / 4) * 3 - padding);
  let out = 0;
  for (let offset = 0; offset < text.length; offset += 4) {
    const last = offset + 4 === text.length;
    const c0 = text.charCodeAt(offset);
    const c1 = text.charCodeAt(offset + 1);
    const c2 = text.charCodeAt(offset + 2);
    const c3 = text.charCodeAt(offset + 3);
    const v0 = base64Value(c0);
    const v1 = base64Value(c1);
    if (v0 < 0 || v1 < 0) return null;
    if (c2 === 61) {
      if (!last || c3 !== 61 || padding !== 2 || (v1 & 0x0f) !== 0) return null;
      output[out++] = (v0 << 2) | (v1 >> 4);
    } else {
      const v2 = base64Value(c2);
      if (v2 < 0) return null;
      if (c3 === 61) {
        if (!last || padding !== 1 || (v2 & 0x03) !== 0) return null;
        output[out++] = (v0 << 2) | (v1 >> 4);
        output[out++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
      } else {
        if (last && padding !== 0) return null;
        const v3 = base64Value(c3);
        if (v3 < 0) return null;
        output[out++] = (v0 << 2) | (v1 >> 4);
        output[out++] = ((v1 & 0x0f) << 4) | (v2 >> 2);
        output[out++] = ((v2 & 0x03) << 6) | v3;
      }
    }
  }
  return out === output.length ? output : null;
}

function encodeBase64(bytes) {
  let output = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    const triple = (b0 << 16) | (b1 << 8) | b2;
    output += BASE64_ALPHABET[(triple >>> 18) & 63]
      + BASE64_ALPHABET[(triple >>> 12) & 63]
      + (i + 1 < bytes.length ? BASE64_ALPHABET[(triple >>> 6) & 63] : "=")
      + (i + 2 < bytes.length ? BASE64_ALPHABET[triple & 63] : "=");
  }
  return output;
}

function mapUuidNode(doc, node, ctx, label, options = {}) {
  if (node === undefined) {
    if (options.allowMissing) return false;
    throw Error(`invalid ${label}`);
  }
  if (jsonIsNull(node)) {
    if (options.allowNull) return false;
    throw Error(`invalid ${label}`);
  }
  if (node.kind !== "string") throw Error(`invalid ${label}`);
  if (node.value === "" && options.allowEmpty) return false;
  const after = mapUuidReference(node.value, ctx, label, options);
  return setJsonString(doc, node, after, label);
}

function mapLocationNode(doc, node, ctx, label) {
  if (node === undefined || node.kind !== "string") throw Error(`invalid ${label}`);
  const after = mapLocationReference(node.value, ctx, label);
  return setJsonString(doc, node, after, label);
}

function mapUuidFieldNode(doc, object, field, ctx, label, options = {}) {
  const node = jsonField(object, field, label);
  if (node === undefined) throw Error(`invalid ${label}.${field}`);
  return mapUuidNode(doc, node, ctx, `${label}.${field}`, options);
}

function mapLocationFieldNode(doc, object, field, ctx, label) {
  const node = jsonField(object, field, label);
  if (node === undefined) throw Error(`invalid ${label}.${field}`);
  return mapLocationNode(doc, node, ctx, `${label}.${field}`);
}

function nestedJsonString(doc, object, field, transform, ctx, label) {
  const node = jsonField(object, field, label);
  if (node === undefined || node.kind !== "string") throw Error(`invalid ${label}.${field}`);
  const after = transform(node.value, ctx, `${label}.${field}`);
  return setJsonString(doc, node, after, `${label}.${field}`);
}

function transformColumnPlanObject(doc, planNode, ctx, label) {
  if (planNode === undefined || jsonIsNull(planNode)) return;
  const plan = jsonObjectNode(planNode, label);
  const uuidNode = jsonField(plan, "table_uuid", label);
  if (uuidNode === undefined || uuidNode.kind !== "string") {
    throw Error(`invalid ${label}.table_uuid`);
  }
  if (uuidNode.value === "") {
    const needs = jsonField(plan, "legacy_needs_uuid", label);
    const orphan = jsonField(plan, "legacy_orphan", label);
    check(
      jsonIsTrue(needs) || jsonIsTrue(orphan),
      `physical mapping required for ${label}.table_uuid`,
    );
    return;
  }
  const after = mapUuidReference(uuidNode.value, ctx, `${label}.table_uuid`);
  setJsonString(doc, uuidNode, after, `${label}.table_uuid`);
}

function transformCreateProofObject(doc, proofNode, ctx, label) {
  if (proofNode === undefined || jsonIsNull(proofNode)) return;
  const proof = jsonObjectNode(proofNode, label);
  mapUuidFieldNode(doc, proof, "table_uuid", ctx, label);
}

function transformStreamSourceObject(doc, sourceNode, ctx, label) {
  const source = jsonObjectNode(sourceNode, label);
  mapUuidFieldNode(doc, source, "table_uuid", ctx, label);
}

function transformCtasInputObject(doc, inputNode, ctx, label) {
  const input = jsonObjectNode(inputNode, label);
  const previous = jsonField(input, "previous", label);
  if (previous !== undefined && !jsonIsNull(previous)) {
    transformInsertPinObject(doc, previous, ctx, `${label}.previous`);
  }
  for (const field of ["request", "plan"]) {
    const fieldNode = jsonField(input, field, label);
    if (fieldNode === undefined || fieldNode.kind !== "string") {
      throw Error(`invalid ${label}.${field}`);
    }
    const before = fieldNode.value;
    const after = field === "request"
      ? transformWarehouseRequestString(before, ctx, `${label}.${field}`)
      : transformCtasPlanString(before, ctx, `${label}.${field}`);
    if (after !== before) setJsonString(doc, fieldNode, after, `${label}.${field}`);
  }
}

function transformWapEnginePinObject(doc, pinNode, ctx, label) {
  const pin = jsonObjectNode(pinNode, label);
  mapUuidFieldNode(doc, pin, "table_uuid", ctx, label);
  const prefixesNode = jsonField(pin, "prefixes", label);
  const prefixes = jsonArrayItems(prefixesNode, `${label}.prefixes`);
  for (let i = 0; i < prefixes.length; i++) {
    mapLocationNode(doc, prefixes[i], ctx, `${label}.prefixes[${i}]`);
  }
}

function transformInsertPinObject(doc, pinNode, ctx, label) {
  const pin = jsonObjectNode(pinNode, label);
  mapUuidFieldNode(doc, pin, "table_uuid", ctx, label);
  const prefixesNode = jsonField(pin, "prefixes", label);
  const prefixes = jsonArrayItems(prefixesNode, `${label}.prefixes`);
  for (let i = 0; i < prefixes.length; i++) {
    mapLocationNode(doc, prefixes[i], ctx, `${label}.prefixes[${i}]`);
  }
  const inputNode = jsonField(pin, "input", label);
  if (inputNode !== undefined && !jsonIsNull(inputNode)) {
    const input = jsonObjectNode(inputNode, `${label}.input`);
    for (const [field, transform] of [
      ["request", transformWarehouseRequestString],
      ["plan", transformCtasPlanString],
    ]) {
      const fieldNode = jsonField(input, field, `${label}.input`);
      if (fieldNode === undefined || fieldNode.kind !== "string") {
        throw Error(`invalid ${label}.input.${field}`);
      }
      const before = fieldNode.value;
      const after = transform(before, ctx, `${label}.input.${field}`);
      if (after !== before) setJsonString(doc, fieldNode, after, `${label}.input.${field}`);
    }
    // input.copy holds stage file locations, not table storage locations; leave untouched.
  }
}

function transformDataIntentObject(doc, intentNode, ctx, label) {
  const intent = jsonObjectNode(intentNode, label);
  mapUuidFieldNode(doc, intent, "table_uuid", ctx, label);
  const prefixesNode = jsonField(intent, "prefixes", label);
  const prefixes = jsonArrayItems(prefixesNode, `${label}.prefixes`);
  for (let i = 0; i < prefixes.length; i++) {
    mapLocationNode(doc, prefixes[i], ctx, `${label}.prefixes[${i}]`);
  }
  const bodyNode = jsonField(intent, "body", label);
  if (bodyNode === undefined || bodyNode.kind !== "string") {
    throw Error(`invalid ${label}.body`);
  }
  const before = bodyNode.value;
  const after = transformCommitBodyString(before, ctx, `${label}.body`);
  if (after !== before) setJsonString(doc, bodyNode, after, `${label}.body`);
}

function transformInsertActionObject(doc, actionNode, ctx, label) {
  const action = jsonObjectNode(actionNode, label);
  const stage = jsonStringValue(jsonField(action, "stage", label), label);
  switch (stage) {
    case "prepared":
    case "prepared_status": {
      const bodyNode = jsonField(action, "body", label);
      if (bodyNode !== undefined && !jsonIsNull(bodyNode)) {
        if (bodyNode.kind !== "string") throw Error(`invalid ${label}.body`);
        const before = bodyNode.value;
        const after = transformCommitBodyString(before, ctx, `${label}.body`);
        if (after !== before) setJsonString(doc, bodyNode, after, `${label}.body`);
      }
      return;
    }
    case "proof": {
      const proofNode = jsonField(action, "proof", label);
      if (proofNode === undefined || proofNode.kind !== "string") {
        throw Error(`invalid ${label}.proof`);
      }
      const before = proofNode.value;
      const after = transformCatalogProofString(before, ctx, `${label}.proof`);
      if (after !== before) setJsonString(doc, proofNode, after, `${label}.proof`);
      return;
    }
    case "claim":
    case "fail":
    case "task_profile":
    case "pipe_profile":
    case "task_audit_ack":
    case "pipe_audit_ack":
      return;
    default:
      throw Error(`unsupported insert action: ${stage}`);
  }
}

function transformStepCtasObject(doc, stepNode, ctx, label) {
  const step = jsonObjectNode(stepNode, label);
  const stage = jsonStringValue(jsonField(step, "stage", label), label);
  switch (stage) {
    case "claim_create":
    case "unknown":
      return;
    case "created": {
      const pinNode = jsonField(step, "pin", label);
      if (pinNode === undefined) throw Error(`invalid ${label}.pin`);
      transformInsertPinObject(doc, pinNode, ctx, `${label}.pin`);
      return;
    }
    case "prepared": {
      const bodyNode = jsonField(step, "body", label);
      if (bodyNode === undefined || bodyNode.kind !== "string") {
        throw Error(`invalid ${label}.body`);
      }
      const before = bodyNode.value;
      const after = transformCommitBodyString(before, ctx, `${label}.body`);
      if (after !== before) setJsonString(doc, bodyNode, after, `${label}.body`);
      return;
    }
    case "finish": {
      const proofNode = jsonField(step, "proof", label);
      if (proofNode === undefined || proofNode.kind !== "string") {
        throw Error(`invalid ${label}.proof`);
      }
      const before = proofNode.value;
      const after = transformCatalogProofString(before, ctx, `${label}.proof`);
      if (after !== before) setJsonString(doc, proofNode, after, `${label}.proof`);
      const previous = jsonField(step, "previous", label);
      if (previous !== undefined && !jsonIsNull(previous)) {
        transformInsertPinObject(doc, previous, ctx, `${label}.previous`);
      }
      return;
    }
    case "abandon": {
      const createdNode = jsonField(step, "created_uuid", label);
      if (createdNode === undefined || jsonIsNull(createdNode)) return;
      mapUuidNode(doc, createdNode, ctx, `${label}.created_uuid`);
      return;
    }
    default:
      throw Error(`unsupported step_ctas stage: ${stage}`);
  }
}

function transformClonePlanObject(doc, planNode, ctx, label) {
  const plan = jsonObjectNode(planNode, label);
  for (const field of ["source_uuid", "uuid"]) {
    mapUuidFieldNode(doc, plan, field, ctx, label);
  }
  for (const field of ["metadata", "root"]) {
    mapLocationFieldNode(doc, plan, field, ctx, label);
  }
}

function transformCloneActionObject(doc, actionNode, ctx, label) {
  const action = jsonObjectNode(actionNode, label);
  const stage = jsonStringValue(jsonField(action, "stage", label), label);
  switch (stage) {
    case "planned": {
      const plansNode = jsonField(action, "plans", label);
      const plans = jsonArrayItems(plansNode, `${label}.plans`);
      for (let i = 0; i < plans.length; i++) {
        transformClonePlanObject(doc, plans[i], ctx, `${label}.plans[${i}]`);
      }
      return;
    }
    case "failed":
    case "proof":
      return;
    default:
      throw Error(`unsupported step_clone stage: ${stage}`);
  }
}

function transformTableBindingObject(doc, bindingNode, ctx, label) {
  const binding = jsonObjectNode(bindingNode, label);
  const historyNode = jsonField(binding, "history", label);
  if (historyNode !== undefined && !jsonIsNull(historyNode)) {
    const history = jsonObjectNode(historyNode, `${label}.history`);
    const pointNode = jsonField(history, "point", `${label}.history`);
    if (pointNode !== undefined && !jsonIsNull(pointNode)) {
      const point = jsonObjectNode(pointNode, `${label}.history.point`);
      const kind = jsonStringValue(jsonField(point, "kind", `${label}.history.point`), `${label}.history.point`);
      if (kind === "statement") {
        mapUuidFieldNode(doc, point, "table_uuid", ctx, `${label}.history.point`);
      } else if (kind !== "offset" && kind !== "timestamp") {
        throw Error(`unsupported ${label} history point: ${kind}`);
      }
    }
  }
  const frozenNode = jsonField(binding, "frozen", label);
  if (frozenNode !== undefined && !jsonIsNull(frozenNode)) {
    const frozen = jsonObjectNode(frozenNode, `${label}.frozen`);
    mapUuidFieldNode(doc, frozen, "table_uuid", ctx, `${label}.frozen`);
  }
  const policiesNode = jsonField(binding, "policies", label);
  if (policiesNode !== undefined && !jsonIsNull(policiesNode)) {
    const policies = jsonObjectNode(policiesNode, `${label}.policies`);
    const mappingNode = jsonField(policies, "mapping", `${label}.policies`);
    if (mappingNode !== undefined && !jsonIsNull(mappingNode)) {
      const mapping = jsonArrayItems(mappingNode, `${label}.policies.mapping`);
      for (let i = 0; i < mapping.length; i++) {
        transformTableBindingObject(doc, mapping[i], ctx, `${label}.policies.mapping[${i}]`);
      }
    }
  }
}

function transformViewBindingObject(doc, viewNode, ctx, label) {
  const view = jsonObjectNode(viewNode, label);
  for (const field of ["bindings", "row_access_mapping"]) {
    const fieldNode = jsonField(view, field, label);
    if (fieldNode === undefined || jsonIsNull(fieldNode)) continue;
    const items = jsonArrayItems(fieldNode, `${label}.${field}`);
    for (let i = 0; i < items.length; i++) {
      transformTableBindingObject(doc, items[i], ctx, `${label}.${field}[${i}]`);
    }
  }
  const viewsNode = jsonField(view, "views", label);
  if (viewsNode !== undefined && !jsonIsNull(viewsNode)) {
    const views = jsonArrayItems(viewsNode, `${label}.views`);
    for (let i = 0; i < views.length; i++) {
      transformViewBindingObject(doc, views[i], ctx, `${label}.views[${i}]`);
    }
  }
}

function transformStreamBindingObject(doc, streamNode, ctx, label) {
  const stream = jsonObjectNode(streamNode, label);
  const sourceUuidNode = jsonField(stream, "source_table_uuid", label);
  if (sourceUuidNode === undefined) throw Error(`invalid ${label}.source_table_uuid`);
  mapUuidNode(doc, sourceUuidNode, ctx, `${label}.source_table_uuid`, { allowEmpty: true });
  const sourceNode = jsonField(stream, "source", label);
  if (sourceNode !== undefined && !jsonIsNull(sourceNode)) {
    transformTableBindingObject(doc, sourceNode, ctx, `${label}.source`);
  }
}

function transformResultCacheObject(doc, cacheNode, ctx, label) {
  const cache = jsonObjectNode(cacheNode, label);
  const tablesNode = jsonField(cache, "tables", label);
  if (tablesNode !== undefined && !jsonIsNull(tablesNode)) {
    const tables = jsonArrayItems(tablesNode, `${label}.tables`);
    for (let i = 0; i < tables.length; i++) {
      const tableNode = tables[i];
      const table = jsonObjectNode(tableNode, `${label}.tables[${i}]`);
      mapUuidFieldNode(doc, table, "table_uuid", ctx, `${label}.tables[${i}]`);
    }
  }
}

function transformRequestScopeObject(doc, scopeNode, ctx, label) {
  const scope = jsonObjectNode(scopeNode, label);
  for (const field of ["bindings", "streams", "views"]) {
    const fieldNode = jsonField(scope, field, label);
    if (fieldNode === undefined || jsonIsNull(fieldNode)) continue;
    const items = jsonArrayItems(fieldNode, `${label}.${field}`);
    for (let i = 0; i < items.length; i++) {
      const itemLabel = `${label}.${field}[${i}]`;
      const item = items[i];
      if (field === "bindings") transformTableBindingObject(doc, item, ctx, itemLabel);
      else if (field === "streams") transformStreamBindingObject(doc, item, ctx, itemLabel);
      else transformViewBindingObject(doc, item, ctx, itemLabel);
    }
  }
  const cacheNode = jsonField(scope, "result_cache", label);
  if (cacheNode !== undefined && !jsonIsNull(cacheNode)) {
    transformResultCacheObject(doc, cacheNode, ctx, `${label}.result_cache`);
  }
}

function transformWarehouseRequestString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const root = jsonObjectNode(doc.root, label);
  transformRequestScopeObject(doc, root, ctx, label);
  return renderLosslessJson(doc);
}

function transformCtasPlanString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const root = jsonObjectNode(doc.root, label);
  const scopeNode = jsonField(root, "scope", label);
  if (scopeNode === undefined) throw Error(`invalid ${label}.scope`);
  jsonObjectNode(scopeNode, `${label}.scope`);
  transformRequestScopeObject(doc, scopeNode, ctx, `${label}.scope`);
  return renderLosslessJson(doc);
}

function transformMlCacheTablesString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const items = jsonArrayItems(doc.root, label);
  for (let i = 0; i < items.length; i++) {
    const item = jsonObjectNode(items[i], `${label}[${i}]`);
    mapUuidFieldNode(doc, item, "table_uuid", ctx, `${label}[${i}]`);
  }
  return renderLosslessJson(doc);
}

function mlModelId(node, label) {
  if (node === undefined || node.kind !== "string" || !UUID_HEX_PATTERN.test(node.value)) {
    throw Error(`invalid ${label}`);
  }
  return node.value;
}

function mlArtifactFingerprint(bytes) {
  let hash = FNV64_OFFSET_BASIS;
  for (let i = 0; i < bytes.length; i++) {
    hash ^= BigInt(bytes[i]);
    hash = (hash * FNV64_PRIME) & FNV64_MASK;
  }
  hash ^= 0xffn;
  hash = (hash * FNV64_PRIME) & FNV64_MASK;
  return hash.toString(16).padStart(16, "0");
}

function unchangedMlArtifact(value, bytes) {
  const fingerprint = mlArtifactFingerprint(bytes);
  return { value, beforeFingerprint: fingerprint, afterFingerprint: fingerprint };
}

function transformMlProofString(value, ctx, mlModels, label) {
  if (typeof value !== "string" || !value.startsWith("ml1:")) {
    throw Error(`unsupported ML proof format in ${label}`);
  }
  const inner = value.slice(4);
  const doc = parseLosslessJson(inner, `unsupported ML proof format in ${label}`);
  const root = jsonObjectNode(doc.root, label);
  const versionNode = jsonField(root, "version", label);
  if (versionNode === undefined || versionNode.kind !== "number" || Number(versionNode.raw) !== 1) {
    throw Error(`unsupported ML proof format in ${label}`);
  }
  const opNode = jsonField(root, "op", label);
  if (
    opNode === undefined
    || opNode.kind !== "string"
    || (opNode.value !== "create" && opNode.value !== "retrain")
  ) {
    throw Error(`unsupported ML proof op in ${label}`);
  }
  const op = opNode.value;
  const bindingNode = jsonField(root, "binding", label);
  if (bindingNode === undefined || bindingNode.kind !== "object") {
    throw Error(`unsupported ML proof format in ${label}`);
  }
  transformRequestScopeObject(doc, bindingNode, ctx, `${label}.binding`);
  const scopeNode = jsonField(root, "scope", label);
  if (scopeNode === undefined || scopeNode.kind !== "object") {
    throw Error(`unsupported ML proof format in ${label}`);
  }
  const scope = jsonObjectNode(scopeNode, `${label}.scope`);
  const sessionValuesNode = jsonField(scope, "session_values", `${label}.scope`);
  if (sessionValuesNode === undefined || sessionValuesNode.kind !== "object") {
    throw Error(`unsupported ML proof format in ${label}`);
  }
  const sessionValues = jsonObjectNode(sessionValuesNode, `${label}.scope.session_values`);
  if (jsonHasField(sessionValues, ML_CACHE_TABLES_KEY, `${label}.scope.session_values`)) {
    const cacheNode = jsonField(sessionValues, ML_CACHE_TABLES_KEY, `${label}.scope.session_values`);
    if (cacheNode === undefined || cacheNode.kind !== "string") {
      throw Error(`invalid ${label}.scope.session_values.${ML_CACHE_TABLES_KEY}`);
    }
    const before = cacheNode.value;
    const after = transformMlCacheTablesString(
      before,
      ctx,
      `${label}.scope.session_values.${ML_CACHE_TABLES_KEY}`,
    );
    if (after !== before) {
      setJsonString(
        doc,
        cacheNode,
        after,
        `${label}.scope.session_values.${ML_CACHE_TABLES_KEY}`,
      );
    }
  }
  let modelId = null;
  if (op === "retrain") {
    const extraNode = jsonField(root, "extra", label);
    if (extraNode === undefined || extraNode.kind !== "object") {
      throw Error(`invalid ${label}.extra`);
    }
    const extra = jsonObjectNode(extraNode, `${label}.extra`);
    modelId = mlModelId(
      jsonField(extra, "model_id", `${label}.extra`),
      `${label}.extra.model_id`,
    );
    const fingerprintNode = jsonField(extra, "artifact_fingerprint", `${label}.extra`);
    if (
      fingerprintNode === undefined
      || fingerprintNode.kind !== "string"
      || !ML_ARTIFACT_FINGERPRINT_PATTERN.test(fingerprintNode.value)
    ) {
      throw Error(`invalid ${label}.extra.artifact_fingerprint`);
    }
    const tracked = mlModels.get(modelId);
    if (tracked === undefined) {
      throw Error(`ML artifact fingerprint mismatch for ${label}: unknown model ${modelId}`);
    }
    if (fingerprintNode.value !== tracked.sourceFingerprint) {
      throw Error(`ML artifact fingerprint mismatch for ${label}`);
    }
    if (fingerprintNode.value !== tracked.targetFingerprint) {
      setJsonString(
        doc,
        fingerprintNode,
        tracked.targetFingerprint,
        `${label}.extra.artifact_fingerprint`,
      );
    }
  }
  const rendered = renderLosslessJson(doc);
  return {
    value: rendered === inner ? value : "ml1:" + rendered,
    op,
    modelId,
  };
}

function transformMlArtifactString(value, ctx, label) {
  const beforeBytes = decodeBase64Strict(value);
  if (beforeBytes === null) throw Error(`invalid ${label}`);
  let text;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(beforeBytes);
  } catch {
    return unchangedMlArtifact(value, beforeBytes);
  }
  let doc;
  try {
    doc = parseLosslessJson(text, `invalid ${label}`);
  } catch {
    // Existing synthetic opaque artifacts may be arbitrary bytes; keep them unchanged.
    return unchangedMlArtifact(value, beforeBytes);
  }
  if (doc.root === undefined || doc.root.kind !== "object") {
    return unchangedMlArtifact(value, beforeBytes);
  }
  const root = doc.root;
  const formatNode = jsonField(root, "format", label);
  if (
    formatNode === undefined
    || formatNode.kind !== "string"
    || !formatNode.value.startsWith("shirokuma-ml-")
  ) {
    return unchangedMlArtifact(value, beforeBytes);
  }
  for (const field of ["pinned", "mapping_pins"]) {
    const fieldNode = jsonField(root, field, label);
    if (fieldNode === undefined) {
      throw Error(`invalid ${label}: missing ML artifact ${field}`);
    }
    const items = jsonArrayItems(fieldNode, `${label}.${field}`);
    for (let i = 0; i < items.length; i++) {
      const item = jsonObjectNode(items[i], `${label}.${field}[${i}]`);
      mapUuidFieldNode(doc, item, "table_uuid", ctx, `${label}.${field}[${i}]`);
    }
  }
  const rendered = renderLosslessJson(doc);
  if (rendered === text) return unchangedMlArtifact(value, beforeBytes);
  const afterBytes = new TextEncoder().encode(rendered);
  return {
    value: encodeBase64(afterBytes),
    beforeFingerprint: mlArtifactFingerprint(beforeBytes),
    afterFingerprint: mlArtifactFingerprint(afterBytes),
  };
}

function transformCommitBodyString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const root = jsonObjectNode(doc.root, label);
  const requirementsNode = jsonField(root, "requirements", label);
  const updatesNode = jsonField(root, "updates", label);
  if (requirementsNode === undefined || updatesNode === undefined) {
    throw Error(`invalid commit body in ${label}`);
  }
  const requirements = jsonArrayItems(requirementsNode, `${label}.requirements`);
  const updates = jsonArrayItems(updatesNode, `${label}.updates`);
  for (let i = 0; i < requirements.length; i++) {
    const requirement = jsonObjectNode(requirements[i], `${label}.requirements[${i}]`);
    const itemLabel = `${label}.requirements[${i}]`;
    const typeNode = jsonField(requirement, "type", itemLabel);
    if (typeNode === undefined || typeNode.kind !== "string") throw Error(`invalid ${itemLabel}`);
    const type = typeNode.value;
    if (type === "assert-table-uuid") {
      mapUuidFieldNode(doc, requirement, "uuid", ctx, itemLabel);
    } else if (!COMMIT_REQUIREMENTS_WITHOUT_UUID.has(type)) {
      throw Error(`unsupported ${itemLabel} type: ${type}`);
    }
  }
  for (let i = 0; i < updates.length; i++) {
    const update = jsonObjectNode(updates[i], `${label}.updates[${i}]`);
    const itemLabel = `${label}.updates[${i}]`;
    const actionNode = jsonField(update, "action", itemLabel);
    if (actionNode === undefined || actionNode.kind !== "string") throw Error(`invalid ${itemLabel}`);
    const action = actionNode.value;
    if (action === "add-snapshot") {
      const snapshotNode = jsonField(update, "snapshot", itemLabel);
      if (snapshotNode === undefined) throw Error(`invalid ${itemLabel}.snapshot`);
      const snapshot = jsonObjectNode(snapshotNode, `${itemLabel}.snapshot`);
      mapLocationFieldNode(doc, snapshot, "manifest-list", ctx, `${itemLabel}.snapshot`);
    } else if (action === "set-location") {
      mapLocationFieldNode(doc, update, "location", ctx, itemLabel);
    } else if (action === "assign-uuid") {
      mapUuidFieldNode(doc, update, "uuid", ctx, itemLabel);
    } else if (action === "set-properties") {
      const propertiesNode = jsonField(update, "updates", itemLabel);
      if (propertiesNode === undefined) throw Error(`invalid ${itemLabel}.updates`);
      const properties = jsonObjectNode(propertiesNode, `${itemLabel}.updates`);
      for (const key of ["write.data.path", "write.metadata.path"]) {
        if (jsonHasField(properties, key, `${itemLabel}.updates`)) {
          const valueNode = jsonField(properties, key, `${itemLabel}.updates`);
          mapLocationNode(doc, valueNode, ctx, `${itemLabel}.updates.${key}`);
        }
      }
    } else if (action === "set-statistics" || action === "set-partition-statistics") {
      const field = action === "set-statistics" ? "statistics" : "partition-statistics";
      const nested = jsonField(update, field, itemLabel);
      const holder = nested !== undefined && nested.kind === "object" ? nested : update;
      const holderLabel = holder === update ? itemLabel : `${itemLabel}.${field}`;
      if (jsonHasField(holder, "statistics-path", holderLabel)) {
        const pathNode = jsonField(holder, "statistics-path", holderLabel);
        mapLocationNode(doc, pathNode, ctx, `${holderLabel}.statistics-path`);
      }
    } else if (!COMMIT_UPDATE_ACTIONS_WITHOUT_REF.has(action)) {
      throw Error(`unsupported ${itemLabel} action: ${action}`);
    }
  }
  return renderLosslessJson(doc);
}

function transformCatalogProofString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const root = jsonObjectNode(doc.root, label);
  const kind = jsonStringValue(jsonField(root, "kind", label), label);
  if (kind === "committed") {
    const versionNode = jsonField(root, "version", label);
    if (versionNode === undefined) throw Error(`invalid ${label}.version`);
    const version = jsonObjectNode(versionNode, `${label}.version`);
    mapUuidFieldNode(doc, version, "table_uuid", ctx, `${label}.version`);
    return renderLosslessJson(doc);
  }
  if (kind === "invalidated" || kind === "unknown") return value;
  throw Error(`unsupported ${label} kind: ${kind}`);
}

function transformWapProofString(value, ctx, label) {
  if (typeof value !== "string") throw Error(`invalid ${label}`);
  const doc = parseLosslessJson(value, `invalid ${label}`);
  const root = jsonObjectNode(doc.root, label);
  const kind = jsonStringValue(jsonField(root, "kind", label), label);
  if (kind === "committed") {
    const versionNode = jsonField(root, "version", label);
    if (versionNode === undefined || jsonIsNull(versionNode)) return value;
    const version = jsonObjectNode(versionNode, `${label}.version`);
    mapUuidFieldNode(doc, version, "table_uuid", ctx, `${label}.version`);
    return renderLosslessJson(doc);
  }
  if (kind === "rejected" || kind === "invalidated" || kind === "unknown") return value;
  throw Error(`unsupported ${label} kind: ${kind}`);
}

function transformAuthzEntry(entry, ctx, mlModels) {
  const doc = parseLosslessJson(entry, "invalid account log");
  const root = jsonObjectNode(doc.root, "account log");
  const typeNode = jsonField(root, "type", "account log");
  if (typeNode === undefined || typeNode.kind !== "string") {
    throw Error("invalid account log");
  }
  const type = typeNode.value;
  if (ENTRY_TYPES_WITHOUT_PHYSICAL.has(type)) return entry;
  switch (type) {
    case "claim_columns":
      transformColumnPlanObject(doc, jsonField(root, "plan", type), ctx, `${type}.plan`);
      break;
    case "column_proof":
      transformColumnPlanObject(doc, jsonField(root, "proof", type), ctx, `${type}.proof`);
      break;
    case "step_ctas": {
      const stepNode = jsonField(root, "step", type);
      if (stepNode === undefined) throw Error(`invalid ${type}.step`);
      transformStepCtasObject(doc, stepNode, ctx, `${type}.step`);
      break;
    }
    case "admit_ctas": {
      const inputNode = jsonField(root, "input", type);
      if (inputNode !== undefined && !jsonIsNull(inputNode)) {
        transformCtasInputObject(doc, inputNode, ctx, `${type}.input`);
      }
      break;
    }
    case "step_clone": {
      const actionNode = jsonField(root, "action", type);
      if (actionNode === undefined) throw Error(`invalid ${type}.action`);
      transformCloneActionObject(doc, actionNode, ctx, `${type}.action`);
      break;
    }
    case "publish_stream": {
      const sourceNode = jsonField(root, "source", type);
      if (sourceNode === undefined) throw Error(`invalid ${type}.source`);
      transformStreamSourceObject(doc, sourceNode, ctx, `${type}.source`);
      break;
    }
    case "publish_ml": {
      const proofNode = jsonField(root, "proof", type);
      if (proofNode === undefined || proofNode.kind !== "string") {
        throw Error(`invalid ${type}.proof`);
      }
      const beforeProof = proofNode.value;
      const proof = transformMlProofString(beforeProof, ctx, mlModels, `${type}.proof`);
      if (proof.value !== beforeProof) {
        setJsonString(doc, proofNode, proof.value, `${type}.proof`);
      }
      let modelId = proof.modelId;
      if (proof.op === "create") {
        modelId = mlModelId(jsonField(root, "seed", type), `${type}.seed`);
      }
      const artifactNode = jsonField(root, "artifact", type);
      if (artifactNode === undefined || artifactNode.kind !== "string") {
        throw Error(`invalid ${type}.artifact`);
      }
      const beforeArtifact = artifactNode.value;
      const artifact = transformMlArtifactString(
        beforeArtifact,
        ctx,
        `${type}.artifact`,
      );
      if (artifact.value !== beforeArtifact) {
        setJsonString(doc, artifactNode, artifact.value, `${type}.artifact`);
      }
      mlModels.set(modelId, {
        sourceFingerprint: artifact.beforeFingerprint,
        targetFingerprint: artifact.afterFingerprint,
      });
      break;
    }
    case "admin_create_proof":
    case "finish_create": {
      const proofNode = jsonField(root, "proof", type);
      transformCreateProofObject(doc, proofNode, ctx, `${type}.proof`);
      break;
    }
    case "insert_step": {
      const actionNode = jsonField(root, "action", type);
      if (actionNode === undefined) throw Error(`invalid ${type}.action`);
      transformInsertActionObject(doc, actionNode, ctx, `${type}.action`);
      break;
    }
    case "admit_insert":
    case "admit_upload": {
      const pinNode = jsonField(root, "pin", type);
      if (pinNode !== undefined && !jsonIsNull(pinNode)) {
        transformInsertPinObject(doc, pinNode, ctx, `${type}.pin`);
      }
      break;
    }
    case "claim_data_intent": {
      const intentNode = jsonField(root, "intent", type);
      if (intentNode === undefined) throw Error(`invalid ${type}.intent`);
      transformDataIntentObject(doc, intentNode, ctx, `${type}.intent`);
      break;
    }
    case "data_proof": {
      const proofNode = jsonField(root, "proof", type);
      if (proofNode === undefined || proofNode.kind !== "string") {
        throw Error(`invalid ${type}.proof`);
      }
      const before = proofNode.value;
      const after = transformCatalogProofString(before, ctx, `${type}.proof`);
      if (after !== before) setJsonString(doc, proofNode, after, `${type}.proof`);
      break;
    }
    case "wap_write_pin":
    case "wap_publish_pin": {
      const pinNode = jsonField(root, "pin", type);
      if (pinNode === undefined) throw Error(`invalid ${type}.pin`);
      transformWapEnginePinObject(doc, pinNode, ctx, `${type}.pin`);
      break;
    }
    case "wap_write_prepared":
    case "wap_publish_prepared":
    case "wap_discard_prepared": {
      const bodyNode = jsonField(root, "body", type);
      if (bodyNode === undefined || bodyNode.kind !== "string") {
        throw Error(`invalid ${type}.body`);
      }
      const before = bodyNode.value;
      const after = transformCommitBodyString(before, ctx, `${type}.body`);
      if (after !== before) setJsonString(doc, bodyNode, after, `${type}.body`);
      break;
    }
    case "wap_proof": {
      const proofNode = jsonField(root, "proof", type);
      if (proofNode === undefined || proofNode.kind !== "string") {
        throw Error(`invalid ${type}.proof`);
      }
      const before = proofNode.value;
      const after = transformWapProofString(before, ctx, `${type}.proof`);
      if (after !== before) setJsonString(doc, proofNode, after, `${type}.proof`);
      break;
    }
    case "register_table_data":
      mapUuidFieldNode(doc, root, "table_uuid", ctx, type);
      break;
    case "gc_checkpoint": {
      const rootsNode = jsonField(root, "roots", type);
      if (rootsNode === undefined) throw Error("invalid gc_checkpoint.roots");
      const roots = jsonArrayItems(rootsNode, "gc_checkpoint.roots");
      for (let i = 0; i < roots.length; i++) {
        mapLocationNode(doc, roots[i], ctx, `gc_checkpoint.roots[${i}]`);
      }
      break;
    }
    default:
      throw Error(`unsupported account log entry type: ${type}`);
  }
  return renderLosslessJson(doc);
}

function transformAuthzRows(rows, ctx) {
  const out = [];
  const mlModels = ctx === null ? new Map() : ctx.mlModels;
  for (const row of rows) {
    check(isRecord(row) && typeof row.entry === "string", "invalid account log");
    const entry = transformAuthzEntry(row.entry, ctx, mlModels);
    out.push(entry === row.entry ? { version: row.version, entry: row.entry } : { version: row.version, entry });
  }
  return out;
}

export function applyPhysicalMapping(backup, physical) {
  validate(backup, backup?.ns);
  const ctx = createMappingContext(physical);
  const rows = transformAuthzRows(backup.rows, ctx);
  return { ...backup, rows };
}

export function validateStopConfirmation(value) {
  check(
    hasExactKeys(value, STOP_CONFIRMATION_KEYS, STOP_CONFIRMATION_KEYS.size),
    "invalid stop confirmation",
  );
  check(value.quiescent === true, "source not quiescent");
  check(value.unsettled === 0, "unsettled operations");
  check(value.runningInstances === 0, "running warehouse instances");
  check(value.tasksFrozen === true, "Task maintenance not frozen");
  check(value.pipesFrozen === true, "Pipe maintenance not frozen");
  check(value.gcFrozen === true, "GC maintenance not frozen");
  check(value.auditPending === 0, "audit delivery pending");
  return {
    quiescent: true,
    unsettled: 0,
    runningInstances: 0,
    tasksFrozen: true,
    pipesFrozen: true,
    gcFrozen: true,
    auditPending: 0,
  };
}

function ledgerSummary(rows) {
  return {
    firstVersion: 1,
    lastVersion: rows.length,
    count: rows.length,
    sha256: sha256Hex(JSON.stringify(rows)),
  };
}

function aiSummary(rows) {
  return { count: rows.length, sha256: sha256Hex(JSON.stringify(rows)) };
}

function buildStopPoint(backup, audit, gcReaders, confirmation) {
  return {
    accountSchema: 1,
    ledger: ledgerSummary(backup.rows),
    audit: { namespace: audit.namespace, cutoff: audit.cutoff },
    queues: { outbox: audit.outbox, inflight: audit.inflight },
    gcReaders,
    ai: backup.schema === 2
      ? {
        ledger: aiSummary(backup.ai_ledger),
        day: aiSummary(backup.ai_ledger_day),
      }
      : null,
    confirmation: validateStopConfirmation(confirmation),
    freeze: { variable: FREEZE_VARIABLE, value: "1" },
  };
}

export function validateStopPoint(stopPoint, backup = null, namespace = undefined) {
  check(
    hasExactKeys(stopPoint, STOP_POINT_KEYS, STOP_POINT_KEYS.size),
    "invalid stop point",
  );
  check(stopPoint.accountSchema === 1, "invalid stop point schema");
  check(
    hasExactKeys(stopPoint.ledger, STOP_LEDGER_KEYS, STOP_LEDGER_KEYS.size),
    "invalid stop point ledger",
  );
  const { firstVersion, lastVersion, count, sha256 } = stopPoint.ledger;
  check(
    isSafeNonNegativeInt(firstVersion)
      && firstVersion === 1
      && isSafeNonNegativeInt(lastVersion)
      && isSafeNonNegativeInt(count)
      && count > 0
      && lastVersion === count
      && typeof sha256 === "string"
      && HEX64_PATTERN.test(sha256),
    "invalid stop point ledger",
  );
  check(
    hasExactKeys(stopPoint.audit, STOP_AUDIT_KEYS, STOP_AUDIT_KEYS.size),
    "invalid stop point audit",
  );
  const { namespace: auditNamespace, cutoff } = stopPoint.audit;
  check(
    typeof auditNamespace === "string"
      && AUDIT_NAMESPACE_PATTERN.test(auditNamespace)
      && isSafeNonNegativeInt(cutoff),
    "invalid stop point audit",
  );
  check(
    hasExactKeys(stopPoint.queues, STOP_QUEUE_KEYS, STOP_QUEUE_KEYS.size)
      && stopPoint.queues.outbox === 0
      && stopPoint.queues.inflight === 0,
    "audit pending in stop point",
  );
  check(stopPoint.gcReaders === 0, "GC readers pending in stop point");
  let ai = null;
  if (stopPoint.ai !== null) {
    check(
      hasExactKeys(stopPoint.ai, STOP_AI_KEYS, STOP_AI_KEYS.size),
      "invalid stop point AI summary",
    );
    for (const key of ["ledger", "day"]) {
      const summary = stopPoint.ai[key];
      check(
        hasExactKeys(summary, STOP_COUNT_KEYS, STOP_COUNT_KEYS.size)
          && isSafeNonNegativeInt(summary.count)
          && typeof summary.sha256 === "string"
          && HEX64_PATTERN.test(summary.sha256),
        "invalid stop point AI summary",
      );
    }
    ai = {
      ledger: { count: stopPoint.ai.ledger.count, sha256: stopPoint.ai.ledger.sha256 },
      day: { count: stopPoint.ai.day.count, sha256: stopPoint.ai.day.sha256 },
    };
  }
  const confirmation = validateStopConfirmation(stopPoint.confirmation);
  check(
    hasExactKeys(stopPoint.freeze, STOP_FREEZE_KEYS, STOP_FREEZE_KEYS.size)
      && stopPoint.freeze.variable === FREEZE_VARIABLE
      && stopPoint.freeze.value === "1",
    "invalid stop point freeze",
  );
  if (backup !== null) {
    const schema = backup.schema;
    check(schema === 1 || schema === 2, "invalid stop point schema");
    check(
      (schema === 1 && ai === null) || (schema === 2 && ai !== null),
      "stop point schema mismatch",
    );
    check(backup.ns === auditNamespace, "stop point namespace mismatch");
    if (namespace !== undefined) check(namespace === auditNamespace, "stop point namespace mismatch");
    const expectedLedger = ledgerSummary(backup.rows);
    check(
      expectedLedger.firstVersion === firstVersion
        && expectedLedger.lastVersion === lastVersion
        && expectedLedger.count === count
        && expectedLedger.sha256 === sha256,
      "stop point ledger mismatch",
    );
    if (schema === 2) {
      const expectedAi = {
        ledger: aiSummary(backup.ai_ledger),
        day: aiSummary(backup.ai_ledger_day),
      };
      check(
        expectedAi.ledger.count === ai.ledger.count
          && expectedAi.ledger.sha256 === ai.ledger.sha256
          && expectedAi.day.count === ai.day.count
          && expectedAi.day.sha256 === ai.day.sha256,
        "stop point AI mismatch",
      );
    }
  }
  return {
    accountSchema: 1,
    ledger: { firstVersion, lastVersion, count, sha256 },
    audit: { namespace: auditNamespace, cutoff },
    queues: { outbox: 0, inflight: 0 },
    gcReaders: 0,
    ai,
    confirmation,
    freeze: { variable: FREEZE_VARIABLE, value: "1" },
  };
}

export function captureStopPoint(storage, namespace, options = {}) {
  assertMaintenanceFrozen(options);
  const confirmation = validateStopConfirmation(options.confirmation);
  const { backup, audit, gcReaders } = readAccountStorage(storage, namespace);
  return buildStopPoint(backup, audit, gcReaders, confirmation);
}

export function exportAccount(storage, namespace, options = {}) {
  assertMaintenanceFrozen(options);
  const confirmation = validateStopConfirmation(options.confirmation);
  const physical = options.physical === undefined || options.physical === null
    ? null
    : validatePhysicalMapping(options.physical);
  const { backup, audit, gcReaders } = readAccountStorage(storage, namespace);
  const ctx = physical === null ? null : createMappingContext(physical);
  transformAuthzRows(backup.rows, ctx);
  const stopPoint = buildStopPoint(backup, audit, gcReaders, confirmation);
  const result = { ...backup, stopPoint };
  if (physical !== null) {
    result.physical = physical;
    result.locations = sortedLocations(ctx.locations);
  }
  return result;
}

export function serializeAccountPart(part) {
  return JSON.stringify({
    format: part.format,
    version: part.version,
    kind: part.kind,
    index: part.index,
    rows: part.rows,
  });
}

export function validateTransferManifest(manifest) {
  check(isRecord(manifest), "invalid transfer manifest");
  const version = manifest.version;
  check(
    version === LEGACY_TRANSFER_VERSION || version === TRANSFER_VERSION,
    "invalid transfer manifest",
  );
  const manifestKeys = version === LEGACY_TRANSFER_VERSION ? MANIFEST_KEYS_V1 : MANIFEST_KEYS_V2;
  check(hasExactKeys(manifest, manifestKeys, manifestKeys.size), "invalid transfer manifest");
  check(
    manifest.format === TRANSFER_FORMAT
      && (manifest.schema === 1 || manifest.schema === 2)
      && typeof manifest.ns === "string"
      && AUDIT_NAMESPACE_PATTERN.test(manifest.ns),
    "invalid transfer manifest",
  );
  const stopPoint = validateStopPoint(manifest.stopPoint);
  check(
    (manifest.schema === 1 && stopPoint.ai === null)
      || (manifest.schema === 2 && stopPoint.ai !== null),
    "stop point schema mismatch",
  );
  check(stopPoint.audit.namespace === manifest.ns, "stop point namespace mismatch");
  const physical = manifest.physical === null ? null : validatePhysicalMapping(manifest.physical);
  const locations = version === LEGACY_TRANSFER_VERSION
    ? null
    : validateManifestLocations(manifest.locations, physical);
  check(Array.isArray(manifest.parts) && manifest.parts.length > 0, "invalid transfer parts");
  const kinds = manifest.schema === 1 ? ["authz_log"] : ["authz_log", "ai_ledger", "ai_ledger_day"];
  const files = new Set();
  const perKind = new Map();
  const countsByKind = new Map();
  let stage = 0;
  let lastAuthz = 0;
  const parts = [];
  for (const descriptor of manifest.parts) {
    check(isRecord(descriptor) && typeof descriptor.kind === "string", "invalid transfer part");
    const kindOrder = kinds.indexOf(descriptor.kind);
    check(kindOrder >= 0, "invalid transfer part kind");
    const keys = descriptor.kind === "authz_log" ? AUTHZ_PART_KEYS : AI_PART_KEYS;
    check(hasExactKeys(descriptor, keys, keys.size), "invalid transfer part");
    check(
      typeof descriptor.file === "string"
        && PART_FILE_PATTERN.test(descriptor.file)
        && !files.has(descriptor.file),
      "invalid transfer part file",
    );
    files.add(descriptor.file);
    check(
      isSafeNonNegativeInt(descriptor.index)
        && descriptor.index >= 1
        && isSafeNonNegativeInt(descriptor.count)
        && descriptor.count > 0
        && descriptor.count <= MAX_PART_ROWS
        && typeof descriptor.sha256 === "string"
        && HEX64_PATTERN.test(descriptor.sha256),
      "invalid transfer part",
    );
    check(kindOrder >= stage, "unordered transfer parts");
    stage = kindOrder;
    const expectedIndex = (perKind.get(descriptor.kind) ?? 0) + 1;
    check(descriptor.index === expectedIndex, "unordered transfer parts");
    perKind.set(descriptor.kind, expectedIndex);
    if (descriptor.kind === "authz_log") {
      check(
        isSafeNonNegativeInt(descriptor.firstVersion)
          && descriptor.firstVersion >= 1
          && isSafeNonNegativeInt(descriptor.lastVersion)
          && descriptor.lastVersion >= descriptor.firstVersion
          && descriptor.count === descriptor.lastVersion - descriptor.firstVersion + 1
          && descriptor.firstVersion === lastAuthz + 1,
        "non-contiguous transfer parts",
      );
      lastAuthz = descriptor.lastVersion;
    }
    countsByKind.set(descriptor.kind, (countsByKind.get(descriptor.kind) ?? 0) + descriptor.count);
    parts.push({ ...descriptor });
  }
  const authzCount = countsByKind.get("authz_log") ?? 0;
  check(
    stopPoint.ledger.count === authzCount
      && stopPoint.ledger.firstVersion === 1
      && stopPoint.ledger.lastVersion === lastAuthz,
    "transfer stop point mismatch",
  );
  const aiLedgerCount = countsByKind.get("ai_ledger") ?? 0;
  const aiDayCount = countsByKind.get("ai_ledger_day") ?? 0;
  if (manifest.schema === 2) {
    check(
      stopPoint.ai.ledger.count === aiLedgerCount
        && stopPoint.ai.day.count === aiDayCount,
      "transfer stop point mismatch",
    );
  } else {
    check(aiLedgerCount === 0 && aiDayCount === 0, "transfer stop point mismatch");
  }
  return {
    format: manifest.format,
    version,
    schema: manifest.schema,
    ns: manifest.ns,
    stopPoint,
    physical,
    ...(version === TRANSFER_VERSION ? { locations } : {}),
    parts,
  };
}

export function exportAccountParts(storage, namespace, options = {}) {
  assertMaintenanceFrozen(options);
  const confirmation = validateStopConfirmation(options.confirmation);
  const rowsPerPart = options.rowsPerPart ?? DEFAULT_PART_ROWS;
  check(
    Number.isSafeInteger(rowsPerPart) && rowsPerPart >= 1 && rowsPerPart <= MAX_PART_ROWS,
    "invalid rows per part",
  );
  const physical = options.physical === undefined || options.physical === null
    ? null
    : validatePhysicalMapping(options.physical);
  const { backup, audit, gcReaders } = readAccountStorage(storage, namespace, { requireGcIdle: false });
  check(gcReaders === 0, "GC readers pending");
  const ctx = physical === null ? null : createMappingContext(physical);
  transformAuthzRows(backup.rows, ctx);
  const locations = physical === null ? {} : sortedLocations(ctx.locations);
  const stopPoint = buildStopPoint(backup, audit, gcReaders, confirmation);
  const parts = [];
  const descriptors = [];
  const addParts = (kind, rows, versioned) => {
    for (let offset = 0, index = 1; offset < rows.length; offset += rowsPerPart, index++) {
      const chunk = rows.slice(offset, offset + rowsPerPart);
      const payload = {
        format: PART_FORMAT,
        version: PART_VERSION,
        kind,
        index,
        rows: chunk,
      };
      const file = `part-${String(parts.length + 1).padStart(6, "0")}.json`;
      const descriptor = {
        file,
        kind,
        index,
        count: chunk.length,
        ...(versioned
          ? { firstVersion: chunk[0].version, lastVersion: chunk[chunk.length - 1].version }
          : {}),
        sha256: sha256Hex(serializeAccountPart(payload)),
      };
      parts.push(payload);
      descriptors.push(descriptor);
    }
  };
  addParts("authz_log", backup.rows, true);
  if (backup.schema === 2) {
    addParts("ai_ledger", backup.ai_ledger, false);
    addParts("ai_ledger_day", backup.ai_ledger_day, false);
  }
  const manifest = {
    format: TRANSFER_FORMAT,
    version: TRANSFER_VERSION,
    schema: backup.schema,
    ns: namespace,
    stopPoint,
    physical,
    locations,
    parts: descriptors,
  };
  validateTransferManifest(manifest);
  return { manifest, parts };
}

export function assembleAccountParts(manifest, parts) {
  const normalized = validateTransferManifest(manifest);
  check(Array.isArray(parts) && parts.length === normalized.parts.length, "invalid transfer parts");
  const rows = [];
  const aiLedger = [];
  const aiDay = [];
  for (let i = 0; i < parts.length; i++) {
    const descriptor = normalized.parts[i];
    const payload = parts[i];
    check(
      hasExactKeys(payload, PART_KEYS, PART_COLUMN_COUNT)
        && payload.format === PART_FORMAT
        && payload.version === PART_VERSION
        && payload.kind === descriptor.kind
        && payload.index === descriptor.index
        && Array.isArray(payload.rows),
      "invalid transfer part",
    );
    check(payload.rows.length === descriptor.count, "transfer part count mismatch");
    check(
      sha256Hex(serializeAccountPart(payload)) === descriptor.sha256,
      "transfer part checksum mismatch",
    );
    if (descriptor.kind === "authz_log") {
      for (const [j, row] of payload.rows.entries()) {
        validateAccountRow(row, descriptor.firstVersion + j);
        rows.push({ version: row.version, entry: row.entry });
      }
      check(rows.at(-1).version === descriptor.lastVersion, "transfer part version mismatch");
    } else if (descriptor.kind === "ai_ledger") {
      for (const row of payload.rows) {
        check(isRecord(row), "invalid transfer part");
        aiLedger.push(row);
      }
    } else {
      for (const row of payload.rows) {
        check(isRecord(row), "invalid transfer part");
        aiDay.push(row);
      }
    }
  }
  const backup = { schema: normalized.schema, ns: normalized.ns, rows };
  if (normalized.schema === 2) {
    backup.ai_ledger = aiLedger;
    backup.ai_ledger_day = aiDay;
  }
  validate(backup, normalized.ns);
  validateStopPoint(normalized.stopPoint, backup, normalized.ns);
  return { manifest: normalized, backup };
}

export function importAccount(storage, namespace, backup, options = {}) {
  assertMaintenanceFrozen(options);
  check(isRecord(backup), "invalid backup");
  const { physical, stopPoint, locations, ...coreInput } = backup;
  const hasStop = hasOwnKey(backup, "stopPoint");
  const hasPhysical = hasOwnKey(backup, "physical") && physical !== null;
  const hasLocations = hasOwnKey(backup, "locations");
  if (hasLocations && !hasPhysical) throw Error("physical locations without mapping");
  if (hasPhysical && !hasStop) throw Error("stop point required for physical mapping");
  const hasAi = validate(coreInput, namespace);
  if (hasStop) validateStopPoint(stopPoint, coreInput, namespace);
  let expected = coreInput;
  if (hasPhysical) {
    const physicalMapping = validatePhysicalMapping(physical);
    const ctx = createMappingContext(physicalMapping);
    const rows = transformAuthzRows(coreInput.rows, ctx);
    if (!hasLocations) throw Error("missing physical locations");
    const providedLocations = validateManifestLocations(locations, physicalMapping);
    check(
      sameLocations(providedLocations, sortedLocations(ctx.locations)),
      "physical location mapping mismatch",
    );
    expected = { ...coreInput, rows };
  } else if (hasStop) {
    // New-format backups without a mapping must still not contain unmapped physical refs.
    transformAuthzRows(coreInput.rows, null);
  }
  storage.transactionSync(() => {
    const sql = ready(storage);
    const initializedAi = aiTables(sql);
    check(!sql("SELECT 1 FROM authz_log LIMIT 1").length &&
          !sql("SELECT 1 FROM audit_sink LIMIT 1").length &&
          !sql("SELECT 1 FROM sqlite_master WHERE name='account_restores'").length,
          "destination not empty");
    if (readGcReaders(sql) !== 0) check(false, "destination not empty");
    if (tableHasRows(sql, "account_checkpoint_segments")) check(false, "destination not empty");
    if (initializedAi) {
      check(!sql("SELECT 1 FROM ai_ledger LIMIT 1").length &&
            !sql("SELECT 1 FROM ai_ledger_day LIMIT 1").length,
            "destination not empty");
    }
    if (hasAi) {
      check(initializedAi, "AI ledger not initialized");
    }
    for (const { version, entry } of expected.rows) {
      sql("INSERT INTO authz_log(version, entry) VALUES(?, ?)", version, entry);
    }
    // The new empty outbox starts its own sequence.
    sql("INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)", namespace);
    if (hasAi) {
      for (const row of expected.ai_ledger) {
        sql(AI_LEDGER_INSERT, ...AI_LEDGER_COLUMNS.map((column) => row[column]));
      }
      for (const row of expected.ai_ledger_day) {
        sql(AI_DAY_INSERT, ...AI_DAY_COLUMNS.map((column) => row[column]));
      }
    }
    const actual = readAccountStorage(storage, namespace).backup;
    check(actual.rows.length === expected.rows.length &&
          actual.rows.every((r, i) => r.version === expected.rows[i].version &&
                                     r.entry === expected.rows[i].entry), "account readback mismatch");
    if (hasAi) {
      check(actual.schema === 2 && sameAiBackup(actual, expected), "AI ledger readback mismatch");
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

export function importAccountParts(storage, namespace, manifest, parts, options = {}) {
  assertMaintenanceFrozen(options);
  const normalized = validateTransferManifest(manifest);
  check(normalized.ns === namespace, "wrong account namespace");
  const { backup } = assembleAccountParts(normalized, parts);
  let expected = backup;
  if (normalized.version === TRANSFER_VERSION) {
    if (normalized.physical === null) {
      transformAuthzRows(backup.rows, null);
    } else {
      const ctx = createMappingContext(normalized.physical);
      const rows = transformAuthzRows(backup.rows, ctx);
      check(
        sameLocations(normalized.locations, sortedLocations(ctx.locations)),
        "physical location mapping mismatch",
      );
      expected = { ...backup, rows };
    }
  } else if (normalized.physical !== null) {
    // Version 1 manifests predate persisted location correspondence; still apply typed mapping.
    const ctx = createMappingContext(normalized.physical);
    const rows = transformAuthzRows(backup.rows, ctx);
    expected = { ...backup, rows };
  }
  importAccount(storage, namespace, expected, options);
}
