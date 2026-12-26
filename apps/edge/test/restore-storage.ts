// Shared 3B-04 restoration storage helpers.
//
// This fixture uses the existing product schema/AI ledger/audit constructors so
// both the Node tests and the local Workers maintenance fixture initialize and
// invalidate restored accounts through the same code paths as the product.
import type { DatabaseSync } from "node:sqlite";
import { invalidateAfterRestore, migrateAccount } from "../src/account/schema";
import { AuditStore } from "../src/account/audit-store";
import { AiLedger } from "../src/ai/ledger";
import {
  FIXTURE_STOP_CONFIRMATION,
  FROZEN_ENV,
  TRANSFER_API,
  destinationSummary,
  exportBackup,
  exportTransfer,
  importBackup,
  importTransfer,
  serializePart,
  validateTransfer,
} from "../../../scripts/stage3b-restore-transfer.mjs";
// The deployment maintenance module is plain JavaScript without a .d.ts.
// @ts-ignore no bundled declarations for this product JS module
import { importAccountParts as importProductParts } from "../../../deploy/cloudflare/restore-account.mjs";

export {
  FIXTURE_STOP_CONFIRMATION,
  FROZEN_ENV,
  TRANSFER_API,
  destinationSummary,
  exportBackup,
  exportTransfer,
  importBackup,
  importTransfer,
  serializePart,
  validateTransfer,
};

export interface AccountStorage {
  sql: {
    exec(statement: string, ...args: (string | number | null)[]): {
      toArray(): Record<string, unknown>[];
    };
  };
  transactionSync<T>(work: () => T): T;
}

/** Wraps a node:sqlite DatabaseSync in the Account DO storage shape. */
export function sqliteStorage(db: DatabaseSync): AccountStorage {
  return {
    sql: {
      exec(statement, ...args) {
        return { toArray: () => db.prepare(statement).all(...args) as Record<string, unknown>[] };
      },
    },
    transactionSync(work) {
      db.exec("BEGIN IMMEDIATE");
      try {
        const result = work();
        db.exec("COMMIT");
        return result;
      } catch (error) {
        try {
          db.exec("ROLLBACK");
        } catch {
          // Return the original failure.
        }
        throw error;
      }
    },
  };
}

/** Creates the empty account schema/audit tables required before importAccount. */
export function prepareEmptyDestination(storage: AccountStorage, backup: unknown): void {
  const sql = (statement: string, ...args: (string | number | null)[]) =>
    storage.sql.exec(statement, ...args).toArray();
  migrateAccount(sql);
  new AuditStore(sql, {
    namespace: "audit_" + "0".repeat(32),
    pipeline: { send: async () => {} },
  });
  if (
    typeof backup === "object" &&
    backup !== null &&
    (backup as { schema?: unknown }).schema === 2
  ) {
    const tables = sql(
      "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('ai_ledger', 'ai_ledger_day')",
    );
    if (tables.length === 0) {
      new AiLedger(sql, (work) => storage.transactionSync(work));
    }
  }
}

/** Imports an existing-API split transfer into an isolated empty destination. */
export function importAccountParts(
  storage: AccountStorage,
  namespace: string,
  manifest: unknown,
  parts: unknown[],
) {
  return importTransfer(storage, namespace, manifest, parts, {
    env: FROZEN_ENV,
    prepare: (target, backup) => prepareEmptyDestination(target as AccountStorage, backup),
  });
}

/** Imports a direct backup into an isolated empty destination. */
export function importAccountBackup(
  storage: AccountStorage,
  namespace: string,
  backup: unknown,
) {
  return importBackup(storage, namespace, backup, {
    env: FROZEN_ENV,
    prepare: (target, value) => prepareEmptyDestination(target as AccountStorage, value),
  });
}

/** Runs the product split import after the fixture has installed fault hooks. */
export function importValidatedParts(
  storage: AccountStorage,
  namespace: string,
  manifest: unknown,
  parts: unknown[],
  confirmation: unknown = FIXTURE_STOP_CONFIRMATION,
) {
  return importProductParts(storage, namespace, manifest, parts, {
    env: FROZEN_ENV,
    confirmation,
  });
}

/** Restore-time invalidation for the Account DO and local restore fixture. */
export function invalidateRestoredSessions(storage: AccountStorage, restoreId: string): void {
  const sql = (statement: string, ...args: (string | number | null)[]) =>
    storage.sql.exec(statement, ...args).toArray();
  storage.transactionSync(() => invalidateAfterRestore(sql, restoreId));
}

/** Matches deploy/native/reset.mjs: append one invalidation entry to the journal. */
export function appendNativeRestoreInvalidation(storage: AccountStorage): void {
  const sql = (statement: string, ...args: (string | number | null)[]) =>
    storage.sql.exec(statement, ...args).toArray();
  storage.transactionSync(() => {
    const state = sql("SELECT COUNT(*) AS n, MIN(version) AS first, MAX(version) AS last FROM authz_log")[0];
    const n = Number(state?.n ?? 0);
    if (!n || Number(state?.first) !== 1 || Number(state?.last) !== n) {
      throw new Error("incomplete account log");
    }
    sql(
      "INSERT INTO authz_log(version, entry) VALUES(?, ?)",
      n + 1,
      JSON.stringify({ type: "invalidate_sessions" }),
    );
  });
}
