// 3B-02/03 保守停止: Account DO とネイティブ runtime が alarm・書き込み・裏処理を止める。
import { mkdtempSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Env } from "../src/env";
import type { AuditEvent } from "../src/audit";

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
import { NO_LIMITS } from "../src/account/service";
import { createNodeEdge } from "../src/node/runtime";
import * as collector from "../src/node/gc";
import * as task from "../src/node/task";

function fakeSqlStorage(db: DatabaseSync): SqlStorage {
  return {
    exec(query: string, ...bindings: unknown[]) {
      const trimmed = query.trimStart();
      const statement = db.prepare(query);
      const reader = /^(SELECT|PRAGMA|WITH)\b/i.test(trimmed);
      let rows: unknown[] = [];
      if (reader) {
        rows = statement.all(...(bindings as never[]));
      } else {
        statement.run(...(bindings as never[]));
      }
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
  readonly alarms: number[] = [];
  alarmDeletes = 0;
  readonly values = new Map<string, unknown>();

  transactionSync<T>(work: () => T): T {
    this.db.exec("BEGIN IMMEDIATE");
    try {
      const result = work();
      this.db.exec("COMMIT");
      return result;
    } catch (error) {
      try {
        this.db.exec("ROLLBACK");
      } catch {
        // 元の失敗を返す。
      }
      throw error;
    }
  }

  async get<T>(key: string): Promise<T | undefined> {
    return this.values.get(key) as T | undefined;
  }
  async put(key: string, value: unknown): Promise<void> {
    this.values.set(key, value);
  }
  async delete(key: string): Promise<boolean> {
    return this.values.delete(key);
  }
  async getAlarm(): Promise<number | null> {
    return this.alarms.length === 0 ? null : this.alarms[this.alarms.length - 1]!;
  }
  async setAlarm(at: number): Promise<void> {
    this.alarms.push(at);
  }
  async deleteAlarm(): Promise<void> {
    this.alarms.pop();
    this.alarmDeletes++;
  }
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
    get blocked() {
      return blocked;
    },
  };
}

function fakeEnv(extra: Record<string, unknown> = {}): Env {
  return {
    ACCOUNT_NAME: "ACME",
    ADMIN_USER: "ADMIN",
    PUBLIC_URL: "http://localhost:8799",
    ...extra,
  } as unknown as Env;
}

function count(db: DatabaseSync, table: string): number {
  return Number((db.prepare(`SELECT COUNT(*) AS n FROM ${table}`).get() as { n: number }).n);
}

function auditEvent(): AuditEvent {
  return {
    event_id: "00000000-0000-4000-8000-000000000001",
    event_type: "QUERY",
    route: "SQL",
    query_id: "00000000-0000-4000-8000-000000000001",
    operation_id: "",
    user_id: "",
    user_name: "ADMIN",
    role_name: "ACCOUNTADMIN",
    warehouse_id: "",
    warehouse_name: "",
    query_tag: "",
    query_text: "SELECT 1",
    execution_status: "SUCCESS",
    error_code: "",
    object_name: "",
    grantee_name: "",
    privilege: "",
    profile: "",
    start_time: 1,
    end_time: 2,
    bytes_scanned: 0,
  };
}

afterEach(() => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
});

describe("Account DO の保守停止", () => {
  it("凍結中は alarm を予約・実行せず、書き込み RPC と監査・GC・裏処理を止める", async () => {
    const storage = new FakeStorage();
    const ctx = fakeContext(storage);
    const account = new AccountDO(ctx as never, fakeEnv({ ACCOUNT_MAINTENANCE_FROZEN: "1" }));
    await ctx.blocked;
    expect(storage.alarms).toEqual([]);
    expect(storage.alarmDeletes).toBeGreaterThanOrEqual(1);
    expect(count(storage.db, "authz_log")).toBe(0);
    expect(storage.db.prepare(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'",
    ).all()).toEqual([]);

    await account.alarm();
    expect(storage.alarms).toEqual([]);
    const frozen = { error: expect.objectContaining({ code: "ACCOUNT_MAINTENANCE_FROZEN", status: 503 }) };
    expect(await account.openSession("s", "ADMIN")).toEqual(frozen);
    expect(await account.devCreateUser("s", { name: "U", subject: "u" })).toEqual(frozen);
    expect(await account.execute("s", "CREATE ROLE r")).toEqual(frozen);
    expect(await account.upload("s", {} as never)).toEqual(frozen);
    expect(await account.login("s", { issuer: "i", subject: "s" }, null)).toEqual(frozen);
    expect(await account.completeSetup("ADMIN", { issuer: "i", subject: "s" }, "c")).toEqual(frozen);
    expect(await account.taskTick()).toEqual(frozen);
    expect(await account.reserveSequences({ a: 1 })).toEqual(frozen);
    expect(await account.warehouseEvent("w", "query_arrived", "g")).toEqual(frozen);
    expect(await account.instanceStart("i", "XSMALL")).toEqual({
      ok: expect.objectContaining({ granted: false, limit: "resource_monitor" }),
    });
    expect(await account.readLease("q", true)).toEqual(frozen);
    expect(await account.beginAudit(auditEvent())).toEqual(frozen);
    expect(await account.audit([auditEvent()])).toEqual(frozen);
    await expect(account.auditNamespace()).rejects.toMatchObject({ code: "ACCOUNT_MAINTENANCE_FROZEN" });
    await expect(account.collect()).rejects.toMatchObject({ code: "ACCOUNT_MAINTENANCE_FROZEN" });
    expect(count(storage.db, "authz_log")).toBe(0);
    expect(count(storage.db, "audit_outbox")).toBe(0);
    expect(count(storage.db, "audit_inflight")).toBe(0);
    expect(storage.alarms).toEqual([]);
  });

  it("凍結ではない文字列では通常どおり起動し、書き込める（既定は正本のみ）", async () => {
    const storage = new FakeStorage();
    const ctx = fakeContext(storage);
    const account = new AccountDO(ctx as never, fakeEnv({ ACCOUNT_MAINTENANCE_FROZEN: "0", FIRST_ADMIN: "dev" }));
    await ctx.blocked;
    const session = await account.openSession("s", "ADMIN");
    expect("ok" in session).toBe(true);
    expect(count(storage.db, "authz_log")).toBeGreaterThan(0);
    expect(storage.db.prepare(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'",
    ).all()).toEqual([]);
  });

  it("ACCOUNT_CHECKPOINT_ENABLED=1 のときだけ Account DO がチェックポイント表を有効にする", async () => {
    const storage = new FakeStorage();
    const ctx = fakeContext(storage);
    const account = new AccountDO(ctx as never, fakeEnv({
      ACCOUNT_MAINTENANCE_FROZEN: "0",
      ACCOUNT_CHECKPOINT_ENABLED: "1",
      FIRST_ADMIN: "dev",
    }));
    await ctx.blocked;
    expect("ok" in await account.openSession("s", "ADMIN")).toBe(true);
    expect(storage.db.prepare(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'",
    ).all()).toHaveLength(1);
  });

  it("凍結中も初期化済みアカウントの停止通知・費用の記録は受け付け、新しい書き込みは止める", async () => {
    const storage = new FakeStorage();
    const normalCtx = fakeContext(storage);
    const normal = new AccountDO(normalCtx as never, fakeEnv({
      ACCOUNT_MAINTENANCE_FROZEN: "0",
      FIRST_ADMIN: "dev",
    }));
    await normalCtx.blocked;
    expect("ok" in await normal.openSession("s", "ADMIN")).toBe(true);
    const before = count(storage.db, "authz_log");

    const frozenCtx = fakeContext(storage);
    const frozen = new AccountDO(frozenCtx as never, fakeEnv({ ACCOUNT_MAINTENANCE_FROZEN: "1" }));
    await frozenCtx.blocked;
    expect(count(storage.db, "authz_log")).toBe(before);
    expect(storage.alarms).toEqual([]);
    expect(await frozen.execute("s", "CREATE ROLE blocked")).toEqual({
      error: expect.objectContaining({ code: "ACCOUNT_MAINTENANCE_FROZEN" }),
    });
    expect(await frozen.instanceStop("not-running")).toEqual({ ok: null });
    expect(await frozen.gateInstanceStop("gate", "XSMALL")).toEqual({ ok: null });
    expect(await frozen.instanceRenew()).toEqual({
      ok: expect.objectContaining({ granted: expect.any(Boolean) }),
    });
    expect(await frozen.storageAdded(10)).toEqual({ ok: null });
    const entries = storage.db.prepare("SELECT entry FROM authz_log ORDER BY version").all() as { entry: string }[];
    expect(entries).toHaveLength(before + 1);
    expect(JSON.parse(entries[entries.length - 1]!.entry).type).toBe("storage_added");
    expect(storage.alarms).toEqual([]);
  });
});

function nodeConfig(dataDir: string, extra: Record<string, unknown> = {}) {
  return {
    dataDir,
    coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
    authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
    engineUrl: "http://127.0.0.1:9",
    publicUrl: "http://localhost:8798",
    secret: "node-test-secret-node-test-secret-0123",
    allowSignUp: true,
    allowDevSessions: true,
    firstAdmin: "dev" as const,
    accountName: "ACME",
    adminUser: "ADMIN",
    ...extra,
  };
}

describe("ネイティブ runtime の保守停止", () => {
  it("凍結中は collector・task・ページ期限・待機プールを開始せず、入口と書き込みを止める", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-freeze-"));
    const collectorSpy = vi.spyOn(collector, "startCollector");
    const taskSpy = vi.spyOn(task, "startTaskScheduler");
    vi.stubEnv("ACCOUNT_MAINTENANCE_FROZEN", "1");
    const edge = createNodeEdge(nodeConfig(dir, {
      gcCommand: "/bin/true",
      taskCommand: "/bin/true",
      engineCommand: "/bin/true",
      limits: { ...NO_LIMITS, warm_pool: 1 },
      engineEnv: {},
    }));
    try {
      expect(collectorSpy).not.toHaveBeenCalled();
      expect(taskSpy).not.toHaveBeenCalled();
      expect(edge.pool).toBeUndefined();
      expect(edge.gateCount()).toBe(0);
      await expect(edge.account.taskTick()).rejects.toMatchObject({ code: "ACCOUNT_MAINTENANCE_FROZEN" });
      expect(() => edge.account.collect(async () => ({
        storage_bytes: "0", expired: 0, deleted: 0, unregistered: 0, deferred: 0, roots: [],
      }))).toThrow(/frozen for maintenance/);
      await expect(edge.account.execute("s", "SHOW ROLES")).rejects.toMatchObject({
        code: "ACCOUNT_MAINTENANCE_FROZEN",
      });
      const blocked = await edge.app.request("http://localhost:8798/v1/sql", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ sql: "SELECT 1" }),
      });
      expect(blocked.status).toBe(503);
      expect(await blocked.json()).toMatchObject({ code: "ACCOUNT_MAINTENANCE_FROZEN" });
      const health = await edge.app.request("http://localhost:8798/healthz");
      expect(health.status).toBe(200);
    } finally {
      edge.close();
    }
  });

  it("凍結中に再起動しても既存の正本を書き換えず、完了ページの削除も走らせない", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-freeze-existing-"));
    const normal = createNodeEdge(nodeConfig(dir));
    const opened = await normal.app.request("http://localhost:8798/v1/sessions", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ user: "ADMIN" }),
    });
    expect(opened.status).toBe(201);
    normal.close();

    const db = new DatabaseSync(join(dir, "account.sqlite"));
    const before = count(db, "authz_log");
    db.close();
    const results = new DatabaseSync(join(dir, "query-results.sqlite"));
    results.prepare("INSERT OR REPLACE INTO pages(key, bytes, expires) VALUES ('old', x'01', 0)").run();
    results.close();

    const frozen = createNodeEdge(nodeConfig(dir, { maintenanceFrozen: true }));
    try {
      await expect(frozen.account.taskTick()).rejects.toMatchObject({ code: "ACCOUNT_MAINTENANCE_FROZEN" });
      expect(() => frozen.account.login("s", { issuer: "i", subject: "ADMIN" }, null)).toThrow(/frozen for maintenance/);
    } finally {
      frozen.close();
    }
    // 再起動後も正本の行数は変わらない。
    const afterDb = new DatabaseSync(join(dir, "account.sqlite"));
    expect(count(afterDb, "authz_log")).toBe(before);
    afterDb.close();
    // 凍結中はページ期限切れの裏処理も走らせない（既存の期限切れ行は残る）。
    const afterResults = new DatabaseSync(join(dir, "query-results.sqlite"));
    expect(count(afterResults, "pages")).toBe(1);
    afterResults.close();
  });
});
