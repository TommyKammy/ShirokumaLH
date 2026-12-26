// Stage 3B-04 transfer adapter.
//
// The Cloudflare maintenance transfer API is owned by the 3B-03 implementation
// in deploy/cloudflare/restore-account.mjs. This adapter references its
// split-part transfer API (exportAccountParts / assembleAccountParts /
// importAccountParts) and the direct export/import functions. Keeping the
// integration boundary here lets later 3B-03 API updates be applied without
// changing the 3B-04 verification scenarios.
import {
  assembleAccountParts,
  exportAccount,
  exportAccountParts,
  importAccount,
  importAccountParts,
} from "../deploy/cloudflare/restore-account.mjs";

/** Identifier of the transfer API currently referenced by this adapter. */
export const TRANSFER_API =
  "deploy/cloudflare/restore-account.mjs:exportAccountParts/importAccountParts (3B-03)";

/** Local maintenance freeze used by transfer tests (never a deployment secret). */
export const FROZEN_ENV = Object.freeze({ ACCOUNT_MAINTENANCE_FROZEN: "1" });

/** Stop-time confirmation for an isolated fixture/verification source. */
export const FIXTURE_STOP_CONFIRMATION = Object.freeze({
  quiescent: true,
  unsettled: 0,
  runningInstances: 0,
  tasksFrozen: true,
  pipesFrozen: true,
  gcFrozen: true,
  auditPending: 0,
});

function checkStorage(storage) {
  if (
    typeof storage !== "object" ||
    storage === null ||
    typeof storage.sql !== "object" ||
    storage.sql === null ||
    typeof storage.sql.exec !== "function" ||
    typeof storage.transactionSync !== "function"
  ) {
    throw new Error("invalid account storage");
  }
}

/** Reads the account journal, audit namespace and AI ledger through the existing API. */
export function exportBackup(storage, namespace, options = {}) {
  checkStorage(storage);
  return exportAccount(storage, namespace, {
    env: options.env ?? FROZEN_ENV,
    ...options,
  });
}

/** Exports split transfer parts and a manifest with stop point. */
export function exportTransfer(storage, namespace, options = {}) {
  checkStorage(storage);
  return exportAccountParts(storage, namespace, {
    env: options.env ?? FROZEN_ENV,
    confirmation: options.confirmation ?? FIXTURE_STOP_CONFIRMATION,
    rowsPerPart: options.rowsPerPart ?? 128,
    ...(options.physical === undefined ? {} : { physical: options.physical }),
  });
}

/** Validates transfer parts/manifest before touching any destination storage. */
export function validateTransfer(manifest, parts) {
  return assembleAccountParts(manifest, parts);
}

/**
 * Imports into an isolated empty destination.
 *
 * `prepare` initializes the empty destination schema/audit tables (and, when a
 * schema 2 backup is imported, the lazily-created AI ledger tables) using the
 * product code in apps/edge. It runs after transfer validation and before the
 * transactional importAccount read-back check.
 */
export function importTransfer(storage, namespace, manifest, parts, options = {}) {
  checkStorage(storage);
  const assembled = validateTransfer(manifest, parts);
  if (typeof options.prepare === "function") options.prepare(storage, assembled.backup);
  importAccountParts(storage, namespace, manifest, parts, {
    env: options.env ?? FROZEN_ENV,
    ...(options.confirmation === undefined ? {} : { confirmation: options.confirmation }),
  });
  return {
    api: TRANSFER_API,
    schema: assembled.backup.schema,
    rows: assembled.backup.rows.length,
    aiLedgerRows: Array.isArray(assembled.backup.ai_ledger) ? assembled.backup.ai_ledger.length : 0,
    parts: manifest.parts.length,
    stopPoint: manifest.stopPoint,
  };
}

/** Direct backup import used for legacy single-record transfer checks. */
export function importBackup(storage, namespace, backup, options = {}) {
  checkStorage(storage);
  if (typeof options.prepare === "function") options.prepare(storage, backup);
  importAccount(storage, namespace, backup, {
    env: options.env ?? FROZEN_ENV,
    ...(options.confirmation === undefined ? {} : { confirmation: options.confirmation }),
  });
  return {
    api: TRANSFER_API,
    schema: backup.schema,
    rows: backup.rows.length,
    aiLedgerRows: Array.isArray(backup.ai_ledger) ? backup.ai_ledger.length : 0,
  };
}

/** Serializes one transfer part deterministically (same format as 3B-03). */
export function serializePart(part) {
  return JSON.stringify({
    format: part.format,
    version: part.version,
    kind: part.kind,
    index: part.index,
    rows: part.rows,
  });
}

/** Summary of an isolated destination used by verification scripts and tests. */
export function destinationSummary(storage) {
  checkStorage(storage);
  const sql = (statement, ...args) => storage.sql.exec(statement, ...args).toArray();
  const schema = sql("SELECT version FROM account_schema WHERE id = 1")[0];
  const rows = sql("SELECT COUNT(*) AS n, MIN(version) AS first, MAX(version) AS last FROM authz_log")[0];
  const sink = sql("SELECT namespace FROM audit_sink WHERE id = 1")[0];
  const hasRestores =
    sql("SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = 'account_restores'").length > 0;
  const restoreIds = hasRestores
    ? sql("SELECT id FROM account_restores ORDER BY id").map((row) => String(row.id))
    : [];
  let aiRows = 0;
  let aiDays = 0;
  try {
    aiRows = Number(sql("SELECT COUNT(*) AS n FROM ai_ledger")[0]?.n ?? 0);
    aiDays = Number(sql("SELECT COUNT(*) AS n FROM ai_ledger_day")[0]?.n ?? 0);
  } catch {
    // Schema 1 without initialized AI ledger tables.
  }
  return {
    accountSchema: Number(schema?.version ?? 0),
    logRows: Number(rows?.n ?? 0),
    firstVersion: rows?.first === null || rows?.first === undefined ? null : Number(rows.first),
    lastVersion: rows?.last === null || rows?.last === undefined ? null : Number(rows.last),
    namespace: typeof sink?.namespace === "string" ? sink.namespace : null,
    restoreIds,
    aiRows,
    aiDays,
  };
}
