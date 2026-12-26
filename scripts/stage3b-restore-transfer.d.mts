export const TRANSFER_API: string;
export const FROZEN_ENV: Readonly<{ ACCOUNT_MAINTENANCE_FROZEN: string }>;
export const FIXTURE_STOP_CONFIRMATION: Readonly<{
  quiescent: true;
  unsettled: 0;
  runningInstances: 0;
  tasksFrozen: true;
  pipesFrozen: true;
  gcFrozen: true;
  auditPending: 0;
}>;

export function exportBackup(
  storage: unknown,
  namespace: string,
  options?: { env?: Record<string, string> },
): {
  schema: 1 | 2;
  ns: string;
  rows: { version: number; entry: string }[];
  ai_ledger?: Record<string, unknown>[];
  ai_ledger_day?: Record<string, unknown>[];
};

export function exportTransfer(
  storage: unknown,
  namespace: string,
  options?: {
    env?: Record<string, string>;
    confirmation?: unknown;
    rowsPerPart?: number;
    physical?: unknown;
  },
): { manifest: Record<string, unknown>; parts: Record<string, unknown>[] };

export function validateTransfer(
  manifest: unknown,
  parts: unknown[],
): { manifest: Record<string, unknown>; backup: Record<string, unknown> };

export function importTransfer(
  storage: unknown,
  namespace: string,
  manifest: unknown,
  parts: unknown[],
  options?: {
    env?: Record<string, string>;
    confirmation?: unknown;
    prepare?: (storage: unknown, backup: unknown) => void;
  },
): {
  api: string;
  schema: 1 | 2;
  rows: number;
  aiLedgerRows: number;
  parts: number;
  stopPoint: unknown;
};

export function importBackup(
  storage: unknown,
  namespace: string,
  backup: unknown,
  options?: {
    env?: Record<string, string>;
    confirmation?: unknown;
    prepare?: (storage: unknown, backup: unknown) => void;
  },
): { api: string; schema: 1 | 2; rows: number; aiLedgerRows: number };

export function serializePart(part: unknown): string;

export function destinationSummary(storage: unknown): {
  accountSchema: number;
  logRows: number;
  firstVersion: number | null;
  lastVersion: number | null;
  namespace: string | null;
  restoreIds: string[];
  aiRows: number;
  aiDays: number;
};
