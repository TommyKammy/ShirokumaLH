// 個人アクセストークン（PAT）の管理表（account_pats）。秘密値は生のトークンを保存せず、SHA-256 の要約だけを持つ。
// 会話の権限は core.wasm の固定ロール・読み取り専用セッションで判定し、この表は発行・失効と期限を持つ。
export const PAT_TOKEN_PREFIX = "lhp.";

export const PAT_SCHEMA_SQL = `CREATE TABLE IF NOT EXISTS account_pats (
  id TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  user_id TEXT NOT NULL,
  user_name TEXT NOT NULL,
  role_name TEXT NOT NULL,
  purpose TEXT NOT NULL CHECK (purpose = 'read'),
  expires_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  revoked_at INTEGER
)`;

export interface PatRecord {
  id: string;
  token_hash: string;
  user_id: string;
  user_name: string;
  role_name: string;
  purpose: "read";
  expires_at: number;
  created_at: number;
  revoked_at: number | null;
}

export interface PatCreateRequest {
  id: string;
  tokenHash: string;
  role: string;
  expiresAt: number;
  purpose: "read";
}

export interface PatIssued {
  id: string;
  role: string;
  user: string;
  user_id: string;
  expires_at: number;
  purpose: "read";
  created_at: number;
}

export interface PatAccess {
  id: string;
  key: string;
  role: string;
  user: string;
  user_id: string;
  expires_at: number;
}

export interface PatRevokeResult {
  id: string;
  role: string;
  user: string;
  user_id: string;
  revoked_at: number;
  already_revoked: boolean;
}

export interface PatStore {
  insert(record: PatRecord): void;
  findByHash(tokenHash: string): PatRecord | null;
  findById(id: string): PatRecord | null;
  revoke(id: string, userId: string, now: number): { record: PatRecord; already: boolean } | null;
}

export type PatSql = (sql: string, ...args: (string | number | null)[]) => Record<string, unknown>[];

const COLUMNS = "id, token_hash, user_id, user_name, role_name, purpose, expires_at, created_at, revoked_at";
const INSERT = `INSERT INTO account_pats (${COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`;

function parseRow(raw: Record<string, unknown> | undefined): PatRecord | null {
  if (raw === undefined) return null;
  const {
    id, token_hash, user_id, user_name, role_name, purpose, expires_at, created_at, revoked_at,
  } = raw;
  const expiresAt = Number(expires_at);
  const createdAt = Number(created_at);
  const revokedAt = revoked_at === null || revoked_at === undefined ? null : Number(revoked_at);
  if (
    typeof id !== "string" || typeof token_hash !== "string" || typeof user_id !== "string" ||
    typeof user_name !== "string" || typeof role_name !== "string" ||
    (purpose !== "read" && purpose !== "READ") ||
    !Number.isSafeInteger(expiresAt) || !Number.isSafeInteger(createdAt) ||
    (revokedAt !== null && !Number.isSafeInteger(revokedAt))
  ) {
    return null;
  }
  return {
    id, token_hash, user_id, user_name, role_name, purpose: "read", expires_at: expiresAt,
    created_at: createdAt, revoked_at: revokedAt,
  };
}

function clone(record: PatRecord): PatRecord {
  return { ...record };
}

/** Account DO の SQLite とネイティブ版の SQLite で共通の管理表。 */
export function createSqlPatStore(sql: PatSql): PatStore {
  const readById = (id: string): PatRecord | null =>
    parseRow(sql(`SELECT ${COLUMNS} FROM account_pats WHERE id = ?`, id)[0]);
  return {
    insert(record) {
      sql(
        INSERT,
        record.id,
        record.token_hash,
        record.user_id,
        record.user_name,
        record.role_name,
        record.purpose,
        record.expires_at,
        record.created_at,
        record.revoked_at,
      );
    },
    findByHash(tokenHash) {
      return parseRow(sql(`SELECT ${COLUMNS} FROM account_pats WHERE token_hash = ?`, tokenHash)[0]);
    },
    findById(id) {
      return readById(id);
    },
    revoke(id, userId, now) {
      const existing = readById(id);
      if (existing === null || existing.user_id !== userId) return null;
      const already = existing.revoked_at !== null;
      if (!already) {
        sql(
          "UPDATE account_pats SET revoked_at = ? WHERE id = ? AND user_id = ? AND revoked_at IS NULL",
          now,
          id,
          userId,
        );
      }
      return { record: already ? existing : { ...existing, revoked_at: now }, already };
    },
  };
}

/** テストなど、SQLite を持たない AccountService 用の管理表。 */
export class MemoryPatStore implements PatStore {
  private readonly rows = new Map<string, PatRecord>();

  insert(record: PatRecord): void {
    if (this.rows.has(record.id)) throw new Error("duplicate PAT id");
    for (const row of this.rows.values()) {
      if (row.token_hash === record.token_hash) throw new Error("duplicate PAT token hash");
    }
    this.rows.set(record.id, clone(record));
  }

  findByHash(tokenHash: string): PatRecord | null {
    for (const row of this.rows.values()) {
      if (row.token_hash === tokenHash) return clone(row);
    }
    return null;
  }

  findById(id: string): PatRecord | null {
    const row = this.rows.get(id);
    return row === undefined ? null : clone(row);
  }

  revoke(id: string, userId: string, now: number): { record: PatRecord; already: boolean } | null {
    const row = this.rows.get(id);
    if (row === undefined || row.user_id !== userId) return null;
    const already = row.revoked_at !== null;
    if (!already) row.revoked_at = now;
    return { record: clone(row), already };
  }
}
