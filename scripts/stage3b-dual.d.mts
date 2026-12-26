import type { DatabaseSync } from "node:sqlite";

export const CLEAR_AUTH_SQL_PATH: string;
export const FROZEN_ENV: Readonly<{ ACCOUNT_MAINTENANCE_FROZEN: "1" }>;
export const STOP_CONFIRMATION: Readonly<{
  quiescent: true;
  unsettled: 0;
  runningInstances: 0;
  tasksFrozen: true;
  pipesFrozen: true;
  gcFrozen: true;
  auditPending: 0;
}>;
export const FROZEN_ERROR: Readonly<{
  code: "ACCOUNT_MAINTENANCE_FROZEN";
  sqlstate: "57P03";
  message: string;
}>;

export function openEmptyAccountDb(
  path: string,
  options?: { miniflare?: boolean },
): DatabaseSync;

export function sqliteAccountStorage(db: DatabaseSync): {
  sql: {
    exec(statement: string, ...args: unknown[]): { toArray(): Record<string, unknown>[] };
  };
  transactionSync<T>(work: () => T): T;
};

export function applyClearAuthSql(db: DatabaseSync, sqlPath?: string): void;

export function copySqliteByVacuum(sourcePath: string, destPath: string): void;

export function splitTransferAccount(options: {
  sourceAccountDbPath: string;
  destAccountDbPath: string;
  namespace: string;
  rowsPerPart?: number;
  miniflare?: boolean;
  requireMultipleParts?: boolean;
}): {
  mode: string;
  parts: number;
  rowsPerPart: number;
  rows: number;
  ledgerSha256: string;
  stopPoint: {
    accountSchema: number;
    audit: { namespace: string; cutoff: number };
    queues: { outbox: number; inflight: number };
    gcReaders: number;
    freeze: { variable: string; value: string };
  };
};

export function runDualTransferCheck(options?: { target?: string }): Promise<unknown>;
