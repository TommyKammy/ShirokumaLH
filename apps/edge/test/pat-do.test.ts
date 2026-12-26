// Cloudflare Account DO 経路でも PAT の管理表・固定ロール会話・凍結が同じ契約になること。
import { DatabaseSync } from "node:sqlite";
import { describe, expect, it, vi } from "vitest";
import type { Env } from "../src/env";

vi.mock("cloudflare:workers", () => ({
  DurableObject: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
  WorkflowEntrypoint: class {
    protected ctx: unknown;
    protected env: unknown;
    constructor(ctx: unknown, env: unknown) {
      this.ctx = ctx;
      this.env = env;
    }
  },
}));

vi.mock("../wasm/core.wasm", async () => {
  const { readFileSync } = await import("node:fs");
  const bytes = readFileSync(new URL("../wasm/core.wasm", import.meta.url));
  return { default: new WebAssembly.Module(new Uint8Array(bytes)) };
});

import { AccountDO } from "../src/account/do";
import { createSqlPatStore, type PatRecord } from "../src/account/pat-store";

function fakeSqlStorage(db: DatabaseSync): SqlStorage {
  return {
    exec(query: string, ...bindings: unknown[]) {
      const trimmed = query.trimStart();
      const statement = db.prepare(query);
      const reader = /^(SELECT|PRAGMA|WITH)\b/i.test(trimmed);
      const rows = reader ? statement.all(...(bindings as never[])) : [];
      if (!reader) statement.run(...(bindings as never[]));
      return {
        toArray: () => rows as Record<string, unknown>[],
        one: () => (rows[0] as Record<string, unknown> | undefined) ?? null,
        raw: () => (rows as Record<string, unknown>[]).map((row) => Object.values(row)),
      };
    },
  } as unknown as SqlStorage;
}

class FakeStorage {
  readonly db = new DatabaseSync(":memory:");
  readonly sql = fakeSqlStorage(this.db);
  readonly values = new Map<string, unknown>();
  transactionSync<T>(work: () => T): T {
    this.db.exec("BEGIN IMMEDIATE");
    try {
      const result = work();
      this.db.exec("COMMIT");
      return result;
    } catch (error) {
      try { this.db.exec("ROLLBACK"); } catch { /* original */ }
      throw error;
    }
  }
  async get<T>(key: string): Promise<T | undefined> { return this.values.get(key) as T | undefined; }
  async put(key: string, value: unknown): Promise<void> { this.values.set(key, value); }
  async delete(key: string): Promise<boolean> { return this.values.delete(key); }
  async getAlarm(): Promise<number | null> { return null; }
  async setAlarm(): Promise<void> {}
  async deleteAlarm(): Promise<void> {}
  async sync(): Promise<void> {}
}

function fakeContext(storage: FakeStorage) {
  let blocked: Promise<unknown> | undefined;
  return {
    storage,
    blockConcurrencyWhile<T>(callback: () => Promise<T>): Promise<T> {
      blocked = callback();
      return blocked as Promise<T>;
    },
    waitUntil(): void {},
    id: { toString: () => "account-id" },
    get blocked() { return blocked; },
  };
}

function fakeEnv(extra: Record<string, unknown> = {}): Env {
  return {
    ACCOUNT_NAME: "ACME",
    ADMIN_USER: "ADMIN",
    FIRST_ADMIN: "dev",
    PUBLIC_URL: "http://localhost:8799",
    ...extra,
  } as unknown as Env;
}

function record(id: string, hash: string): PatRecord {
  return {
    id, token_hash: hash, user_id: "u1", user_name: "ADMIN", role_name: "ACCOUNTADMIN",
    purpose: "read", expires_at: Date.now() + 60_000, created_at: Date.now(), revoked_at: null,
  };
}

describe("3C-02 Cloudflare Account DO の PAT", () => {
  it("PAT の管理表に生のトークンを置かず、発行・利用・失効を同じ DO で扱う", async () => {
    const storage = new FakeStorage();
    const ctx = fakeContext(storage);
    const account = new AccountDO(ctx as never, fakeEnv());
    await ctx.blocked;
    const opened = await account.openSession("interactive-session", "ADMIN");
    expect("ok" in opened).toBe(true);
    const id = "11111111-1111-4111-8111-111111111111";
    const hash = "a".repeat(64);
    const issued = await account.patCreate("interactive-session", {
      id, tokenHash: hash, role: "ACCOUNTADMIN",
      expiresAt: Date.now() + 60_000, purpose: "read",
    });
    expect(issued).toMatchObject({ ok: { id, role: "ACCOUNTADMIN", purpose: "read" } });
    const access = await account.patAccess(hash);
    expect(access).toMatchObject({ ok: { id, key: `pat:${id}`, role: "ACCOUNTADMIN" } });
    const rows = storage.db.prepare("SELECT token_hash, role_name FROM account_pats WHERE id=?").all(id);
    expect(rows).toEqual([{ token_hash: hash, role_name: "ACCOUNTADMIN" }]);
    expect(JSON.stringify(rows)).not.toContain("lhp.");
    const revoked = await account.patRevoke("interactive-session", id);
    expect("ok" in revoked).toBe(true);
    expect(await account.patAccess(hash)).toEqual({ ok: null });
  });

  it("凍結中は Account DO の PAT 発行・参照・失効を拒否し、管理表を変えない", async () => {
    const storage = new FakeStorage();
    const ctx = fakeContext(storage);
    const account = new AccountDO(ctx as never, fakeEnv({ ACCOUNT_MAINTENANCE_FROZEN: "1" }));
    await ctx.blocked;
    const store = createSqlPatStore((sql, ...args) =>
      storage.db.prepare(sql).all(...args) as Record<string, unknown>[]);
    const row = record("22222222-2222-4222-8222-222222222222", "b".repeat(64));
    store.insert({ ...row, expires_at: Date.now() + 60_000 });
    const created = await account.patCreate("interactive-session", {
      id: "33333333-3333-4333-8333-333333333333", tokenHash: "c".repeat(64),
      role: "ACCOUNTADMIN", expiresAt: Date.now() + 60_000, purpose: "read",
    });
    expect(created).toMatchObject({ error: { code: "ACCOUNT_MAINTENANCE_FROZEN", status: 503 } });
    expect(await account.patAccess(row.token_hash)).toMatchObject({
      error: { code: "ACCOUNT_MAINTENANCE_FROZEN", status: 503 },
    });
    expect(await account.patRevoke("interactive-session", row.id)).toMatchObject({
      error: { code: "ACCOUNT_MAINTENANCE_FROZEN", status: 503 },
    });
    expect(store.findById(row.id)?.revoked_at).toBeNull();
    expect(storage.db.prepare("SELECT COUNT(*) AS n FROM account_pats").get()).toEqual({ n: 1 });
  });
});
