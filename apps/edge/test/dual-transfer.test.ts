// Stage 3B-04 local dual-transfer script regressions.
//
// The live two-target run is scripts/stage3b-dual.mjs. These tests cover the
// SQLite/account transfer helpers it uses without starting Node or Wrangler:
// split-part export/import, the runtime restore invalidation contract,
// clear-auth.sql, and the SQL-based SQLite copy used for the auth database.
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it } from "vitest";
import { invalidateAfterRestore } from "../src/account/schema";
import {
  applyClearAuthSql,
  copySqliteByVacuum,
  openEmptyAccountDb,
  splitTransferAccount,
} from "../../../scripts/stage3b-dual.mjs";

const ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const dirs: string[] = [];

function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "shirokuma-dual-test-"));
  dirs.push(dir);
  return dir;
}

afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function ledgerRows(db: DatabaseSync): { version: number; entry: string }[] {
  return db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all().map((row) => ({
    version: Number(row.version),
    entry: String(row.entry),
  }));
}

function count(db: DatabaseSync, table: string): number {
  return Number(db.prepare(`SELECT COUNT(*) AS n FROM "${table}"`).get()!.n);
}

describe("3B-04 dual-transfer account helpers", () => {
  it("moves split parts from a real SQLite database into a fresh empty destination", () => {
    const dir = tempDir();
    const namespace = "audit_" + "a".repeat(32);
    const sourcePath = join(dir, "source-account.sqlite");
    const source = openEmptyAccountDb(sourcePath);
    const original: { version: number; entry: string }[] = [];
    for (let version = 1; version <= 8; version++) {
      const entry = JSON.stringify({ type: "open_session", key: `key-${version}`, user: "ADMIN" });
      source.prepare("INSERT INTO authz_log(version, entry) VALUES(?, ?)").run(version, entry);
      original.push({ version, entry });
    }
    source.prepare("INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, ?)").run(namespace, 9);
    source.close();

    const destPath = join(dir, "dest-account.sqlite");
    const summary = splitTransferAccount({
      sourceAccountDbPath: sourcePath,
      destAccountDbPath: destPath,
      namespace,
      rowsPerPart: 3,
    });
    expect(summary).toMatchObject({
      mode: "split-parts",
      parts: 3,
      rowsPerPart: 3,
      rows: 8,
      stopPoint: {
        accountSchema: 1,
        audit: { namespace, cutoff: 9 },
        queues: { outbox: 0, inflight: 0 },
        gcReaders: 0,
        freeze: { variable: "ACCOUNT_MAINTENANCE_FROZEN", value: "1" },
      },
    });
    expect(summary.ledgerSha256).toMatch(/^[0-9a-f]{64}$/);

    const dest = new DatabaseSync(destPath, { readOnly: true });
    expect(ledgerRows(dest)).toEqual(original);
    expect(dest.prepare("SELECT namespace, cutoff FROM audit_sink WHERE id = 1").get()).toMatchObject({
      namespace,
      cutoff: 0,
    });
    expect(dest.prepare("SELECT name FROM sqlite_master WHERE name = 'account_restores'").all()).toEqual([]);
    expect(count(dest, "account_checkpoint_segments")).toBe(0);
    expect(count(dest, "audit_outbox")).toBe(0);
    expect(count(dest, "audit_inflight")).toBe(0);
    dest.close();

    // A populated destination is never reused or overwritten.
    expect(() => splitTransferAccount({
      sourceAccountDbPath: sourcePath,
      destAccountDbPath: destPath,
      namespace,
      rowsPerPart: 3,
    })).toThrow(/empty destination already exists/);

    // Export/import is read-only for the source.
    const sourceCheck = new DatabaseSync(sourcePath, { readOnly: true });
    expect(ledgerRows(sourceCheck)).toEqual(original);
    sourceCheck.close();
  });

  it("leaves restore invalidation to the runtime and product applies it once per restore ID", () => {
    const dir = tempDir();
    const namespace = "audit_" + "b".repeat(32);
    const sourcePath = join(dir, "source.sqlite");
    const source = openEmptyAccountDb(sourcePath);
    const original: { version: number; entry: string }[] = [];
    for (let version = 1; version <= 2; version++) {
      const entry = JSON.stringify({ type: "open_session", key: `key-${version}`, user: "ADMIN" });
      source.prepare("INSERT INTO authz_log(version, entry) VALUES(?, ?)").run(version, entry);
      original.push({ version, entry });
    }
    source.prepare("INSERT INTO audit_sink(id, namespace, cutoff) VALUES(1, ?, 0)").run(namespace);
    source.close();

    const destPath = join(dir, "account.sqlite");
    splitTransferAccount({
      sourceAccountDbPath: sourcePath,
      destAccountDbPath: destPath,
      namespace,
      rowsPerPart: 3,
      requireMultipleParts: false,
    });
    const db = new DatabaseSync(destPath);
    expect(ledgerRows(db)).toEqual(original);
    expect(db.prepare("SELECT name FROM sqlite_master WHERE name = 'account_restores'").all()).toEqual([]);

    // The unfrozen runtime calls invalidateAfterRestore once; the transfer
    // step itself must not have applied it. A frozen startup is skipped
    // before this call in the real runtimes (covered by the live script).
    const sql = (statement: string, ...args: string[]) =>
      db.prepare(statement).all(...args) as Record<string, unknown>[];
    const firstId = "a".repeat(32);
    db.exec("BEGIN IMMEDIATE");
    invalidateAfterRestore(sql, firstId);
    db.exec("COMMIT");
    expect(ledgerRows(db)).toEqual([
      ...original,
      { version: 3, entry: JSON.stringify({ type: "invalidate_sessions" }) },
    ]);
    expect(db.prepare("SELECT id FROM account_restores ORDER BY id").all().map((row) => row.id)).toEqual([firstId]);
    db.exec("BEGIN IMMEDIATE");
    invalidateAfterRestore(sql, firstId);
    db.exec("COMMIT");
    expect(count(db, "authz_log")).toBe(3);
    expect(count(db, "account_restores")).toBe(1);
    db.exec("BEGIN IMMEDIATE");
    invalidateAfterRestore(sql, "b".repeat(32));
    db.exec("COMMIT");
    expect(count(db, "authz_log")).toBe(4);
    expect(count(db, "account_restores")).toBe(2);
    db.close();
  });

  it("applies deploy/clear-auth.sql to the auth SQLite schema and keeps users and accounts", () => {
    const dir = tempDir();
    const db = new DatabaseSync(join(dir, "auth.sqlite"));
    db.exec(readFileSync(join(ROOT, "apps/edge/migrations/0001_better_auth.sql"), "utf8"));
    db.exec(readFileSync(join(ROOT, "apps/edge/migrations/0002_cli_device.sql"), "utf8"));
    db.exec(`
      INSERT INTO "user"(id, name, email, emailVerified, createdAt, updatedAt)
        VALUES('u1', 'User One', 'u1@example.test', 0, '2026-01-01', '2026-01-01');
      INSERT INTO "account"(id, accountId, providerId, userId, accessToken, refreshToken, idToken,
        accessTokenExpiresAt, refreshTokenExpiresAt, password, createdAt, updatedAt)
        VALUES('a1', 'u1', 'credential', 'u1', 'at', 'rt', 'idt',
        '2027-01-01', '2027-01-01', 'hash', '2026-01-01', '2026-01-01');
      INSERT INTO "oauthClient"(id, clientId, name, redirectUris)
        VALUES('oc1', 'client1', 'Client', '[]');
      INSERT INTO "session"(id, expiresAt, token, createdAt, updatedAt, userId)
        VALUES('s1', '2027-01-01', 'session-token', '2026-01-01', '2026-01-01', 'u1');
      INSERT INTO "oauthAccessToken"(id, token, clientId, sessionId, userId, expiresAt, createdAt, scopes)
        VALUES('at1', 'access-token', 'client1', 's1', 'u1', '2027-01-01', '2026-01-01', 'sql:read');
      INSERT INTO "oauthRefreshToken"(id, token, clientId, sessionId, userId, expiresAt, createdAt, scopes)
        VALUES('rt1', 'refresh-token', 'client1', 's1', 'u1', '2027-01-01', '2026-01-01', 'sql:read');
      INSERT INTO "verification"(id, identifier, value, expiresAt, createdAt, updatedAt)
        VALUES('v1', 'identifier', 'value', '2027-01-01', '2026-01-01', '2026-01-01');
      INSERT INTO "jwks"(id, publicKey, privateKey, createdAt)
        VALUES('j1', 'public', 'private', '2026-01-01');
      INSERT INTO cli_device(device_hash, code_hash, origin, scope, expires_at, poll_ms)
        VALUES('device', 'code', 'http://127.0.0.1', 'sql:read', 1, 1);
      INSERT INTO cli_attempts(bucket, expires_at, attempts) VALUES('bucket', 1, 1);
    `);
    applyClearAuthSql(db);
    expect(count(db, "user")).toBe(1);
    expect(count(db, "account")).toBe(1);
    for (const table of [
      "session",
      "oauthAccessToken",
      "oauthRefreshToken",
      "verification",
      "jwks",
      "cli_device",
      "cli_attempts",
    ]) {
      expect(count(db, table), table).toBe(0);
    }
    expect(db.prepare(
      `SELECT accessToken, refreshToken, idToken, accessTokenExpiresAt,
              refreshTokenExpiresAt, password FROM account WHERE id = 'a1'`,
    ).get()).toMatchObject({
      accessToken: null,
      refreshToken: null,
      idToken: null,
      accessTokenExpiresAt: null,
      refreshTokenExpiresAt: null,
      password: "hash",
    });
    db.close();
  });

  it("copies a SQLite database with SQLite SQL instead of copying its directory", () => {
    const dir = tempDir();
    const sourcePath = join(dir, "source.sqlite");
    const sibling = join(dir, "unrelated.txt");
    writeFileSync(sibling, "must not be copied");
    const source = new DatabaseSync(sourcePath);
    source.exec("CREATE TABLE sample (id INTEGER PRIMARY KEY, value TEXT); INSERT INTO sample VALUES (1, 'a'), (2, 'b');");
    source.close();
    const before = createHash("sha256").update(readFileSync(sourcePath)).digest("hex");

    const destPath = join(dir, "copy.sqlite");
    copySqliteByVacuum(sourcePath, destPath);
    expect(createHash("sha256").update(readFileSync(sourcePath)).digest("hex")).toBe(before);
    const dest = new DatabaseSync(destPath, { readOnly: true });
    expect(dest.prepare("SELECT id, value FROM sample ORDER BY id").all().map((row) => [row.id, row.value])).toEqual([
      [1, "a"],
      [2, "b"],
    ]);
    dest.close();
    expect(readFileSync(sibling, "utf8")).toBe("must not be copied");
    expect(() => copySqliteByVacuum(sourcePath, destPath)).toThrow(/sqlite destination already exists/);
  });
});
