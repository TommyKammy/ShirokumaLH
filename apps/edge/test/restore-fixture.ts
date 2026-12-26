// Dedicated 3B-04 fixture: real core.wasm AccountService backed by the same
// SQLite account tables as the native edge, plus the existing account transfer
// API. Physical warehouse behavior is supplied by the test's Harness fixture
// and is not a real Iceberg/R2 restoration.
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import type { AuditEvent } from "../src/audit";
import type { Entry } from "../src/core/types";
import { migrateAccount } from "../src/account/schema";
import { CheckpointLog } from "../src/account/checkpoint";
import { AuditStore } from "../src/account/audit-store";
import { Harness, type HarnessOptions } from "./harness";
import {
  appendNativeRestoreInvalidation,
  destinationSummary,
  exportBackup,
  exportTransfer,
  FIXTURE_STOP_CONFIRMATION,
  importAccountBackup,
  importAccountParts,
  invalidateRestoredSessions,
  sqliteStorage,
  type AccountStorage,
} from "./restore-storage";

export {
  appendNativeRestoreInvalidation,
  destinationSummary,
  FIXTURE_STOP_CONFIRMATION,
  invalidateRestoredSessions,
};

export interface RestorableOptions extends Omit<HarnessOptions, "ai"> {
  /** Existing database (restored destination) or a path. Default: in-memory. */
  db?: DatabaseSync;
  dbPath?: string;
  namespace?: string;
  ai?: Omit<NonNullable<HarnessOptions["ai"]>, "storage">;
}

export interface Restorable {
  h: Harness;
  db: DatabaseSync;
  storage: AccountStorage;
  namespace: string;
  log: CheckpointLog;
  outbox: AuditStore;
  auditEvents: AuditEvent[];
  flushAudit(): Promise<void>;
  close(): void;
}

export function newNamespace(seed: string): string {
  return "audit_" + createHash("sha256").update(seed).digest("hex").slice(0, 32);
}

/**
 * Synthetic physical correspondence for the in-process fixture. In the real
 * flow this comes from restore_iceberg.py's stage/index.json.
 */
export function physicalMappingFromJournal(db: DatabaseSync) {
  const text = JSON.stringify(
    (db.prepare("SELECT entry FROM authz_log ORDER BY version").all() as { entry: string }[])
      .map((row) => row.entry),
  );
  const old = new Set<string>();
  for (const match of text.matchAll(
    /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi,
  )) {
    old.add(match[0].toLowerCase());
  }
  if (old.size === 0) old.add("00000000-0000-4000-8000-000000000001");
  const bucket = "fixture-target";
  const tables: Record<string, string> = {};
  const uuids: Record<string, string> = {};
  const usedTargets = new Set<string>();
  let index = 0;
  for (const from of [...old].sort()) {
    let salt = 0;
    let to: string;
    do {
      const hex = createHash("sha256").update(`target:${from}:${salt++}`).digest("hex").slice(0, 32);
      to = `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
    } while (old.has(to) || usedTargets.has(to));
    usedTargets.add(to);
    uuids[from] = to;
    const key = `fixture/tables/t${index++}`;
    tables[key] = `s3://${bucket}/${key}.metadata.json`;
  }
  return { bucket, tables, uuids };
}

export function openSql(db: DatabaseSync) {
  return (statement: string, ...args: (string | number | null)[]) =>
    db.prepare(statement).all(...args) as Record<string, unknown>[];
}

function makeTransaction(db: DatabaseSync) {
  return <T>(work: () => T): T => {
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
  };
}

/** Attaches a real core.wasm AccountService/Harness to a SQLite account journal. */
export function createRestorable(options: RestorableOptions = {}): Restorable {
  const db = options.db ?? new DatabaseSync(options.dbPath ?? ":memory:");
  const sql = openSql(db);
  const storage = sqliteStorage(db);
  // migrateAccount is idempotent and preserves an imported version-1 account.
  migrateAccount(sql);
  const namespace = options.namespace ?? newNamespace("stage3b04-fixture");
  const auditEvents: AuditEvent[] = [];
  const outbox = new AuditStore(sql, {
    namespace,
    pipeline: {
      send: async (events) => {
        auditEvents.push(...structuredClone(events));
      },
    },
  });
  const transaction = makeTransaction(db);
  const log = new CheckpointLog(sql, transaction);
  const ai =
    options.ai === undefined
      ? undefined
      : {
          ...options.ai,
          storage: { sql, transaction },
        };
  const { db: _db, dbPath: _dbPath, namespace: _namespace, ai: _ai, ...harness } = options;
  const h = new Harness({
    resourceTimer: false,
    ...harness,
    ...(ai === undefined ? {} : { ai }),
    beginAudit:
      harness.beginAudit ??
      (async (event) => {
        outbox.begin(event);
        return { ok: null };
      }),
    audit:
      harness.audit ??
      (async (events) => {
        outbox.enqueue(events);
        return { ok: null };
      }),
    auditPipe: (event) => {
      outbox.enqueue([event]);
    },
  });
  // Swap the in-memory log for the real SQLite account journal before setup,
  // then rebuild the real core.wasm state from that journal.
  Object.assign(h, { log });
  h.restartAccount();
  return {
    h,
    db,
    storage,
    namespace,
    log,
    outbox,
    auditEvents,
    async flushAudit() {
      await outbox.flush();
    },
    close() {
      if (db.isOpen) db.close();
    },
  };
}

/** Rebuilds the WASM/AccountService state from the existing SQLite journal. */
export function restartRestorable(restorable: Restorable): void {
  const sql = openSql(restorable.db);
  const log = new CheckpointLog(sql, makeTransaction(restorable.db));
  Object.assign(restorable, { log });
  Object.assign(restorable.h, { log });
  restorable.h.restartAccount();
}

/** Exports the split transfer (manifest + parts) after draining the fixture sink. */
export async function exportRestoredTransfer(
  restorable: Restorable,
  options: { rowsPerPart?: number; physical?: unknown } = {},
) {
  await restorable.flushAudit();
  const transfer = exportTransfer(restorable.storage, restorable.namespace, {
    confirmation: FIXTURE_STOP_CONFIRMATION,
    rowsPerPart: options.rowsPerPart ?? 32,
    physical: options.physical ?? physicalMappingFromJournal(restorable.db),
  });
  return { namespace: restorable.namespace, ...transfer };
}

/** Exports the direct backup (legacy single-record API). */
export async function exportRestoredAccount(restorable: Restorable) {
  await restorable.flushAudit();
  return {
    namespace: restorable.namespace,
    backup: exportBackup(restorable.storage, restorable.namespace),
  };
}

/** Imports split parts into a fresh isolated destination, invalidates and attaches it. */
export function importRestoredTransfer(input: {
  manifest: Record<string, unknown>;
  parts: Record<string, unknown>[];
  namespace: string;
  options?: RestorableOptions;
  restoreId?: string;
  nativeInvalidation?: boolean;
}): Restorable & {
  summary: ReturnType<typeof destinationSummary>;
  importResult: ReturnType<typeof importAccountParts>;
} {
  const db = input.options?.db ?? new DatabaseSync(input.options?.dbPath ?? ":memory:");
  const storage = sqliteStorage(db);
  const importResult = importAccountParts(
    storage,
    input.namespace,
    input.manifest,
    input.parts,
  );
  if (input.restoreId !== undefined) {
    if (input.nativeInvalidation === true) appendNativeRestoreInvalidation(storage);
    else invalidateRestoredSessions(storage, input.restoreId);
  }
  const restored = createRestorable({
    ...input.options,
    db,
    namespace: input.namespace,
  });
  return { ...restored, importResult, summary: destinationSummary(storage) };
}



/** Imports a direct backup into a fresh isolated destination. */
export function importRestoredAccount(input: {
  backup: unknown;
  namespace: string;
  options?: RestorableOptions;
  restoreId?: string;
  nativeInvalidation?: boolean;
}): Restorable & { summary: ReturnType<typeof destinationSummary> } {
  const db = input.options?.db ?? new DatabaseSync(input.options?.dbPath ?? ":memory:");
  const storage = sqliteStorage(db);
  importAccountBackup(storage, input.namespace, input.backup);
  if (input.restoreId !== undefined) {
    if (input.nativeInvalidation === true) appendNativeRestoreInvalidation(storage);
    else invalidateRestoredSessions(storage, input.restoreId);
  }
  const restored = createRestorable({
    ...input.options,
    db,
    namespace: input.namespace,
  });
  return { ...restored, summary: destinationSummary(storage) };
}

export function journalDigest(db: DatabaseSync): string {
  const rows = db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all() as {
    version: number;
    entry: string;
  }[];
  return createHash("sha256").update(JSON.stringify(rows)).digest("hex");
}

export function journalEntries(db: DatabaseSync): Entry[] {
  return (db.prepare("SELECT entry FROM authz_log ORDER BY version").all() as { entry: string }[])
    .map((row) => JSON.parse(row.entry) as Entry);
}

export function tableCount(db: DatabaseSync, table: string): number {
  return Number((db.prepare(`SELECT COUNT(*) AS n FROM ${table}`).get() as { n: number }).n);
}

export function injectSql(db: DatabaseSync, statement: string, ...args: (string | number | null)[]) {
  return db.prepare(statement).run(...args);
}

export function logHeadFromDb(db: DatabaseSync): number {
  return Number((db.prepare("SELECT COALESCE(MAX(version), 0) AS n FROM authz_log").get() as { n: number }).n);
}
