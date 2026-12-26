// 3B-02 ADR-0004: authz_log の再生用チェックポイント、旧版互換、中断再開、実WASMでの同等性。
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CheckpointLog, isCheckpointEnabled, sha256HexSync } from "../src/account/checkpoint";
import { migrateAccount } from "../src/account/schema";
import { AccountService, MemoryLog, type LogStore, type PhysicalTables } from "../src/account/service";
import type { Entry, PendingTable, ResultSet } from "../src/core/types";
import { CoreWasm, uuid7 } from "../src/core/wasm";
import { SqliteLog } from "../src/node/runtime";
import { WarehouseGate, type AccountPort, type EnginePort } from "../src/warehouse/gate";

const coreModule = new WebAssembly.Module(
  new Uint8Array(readFileSync(new URL("../wasm/core.wasm", import.meta.url))),
);

afterEach(() => {
  vi.restoreAllMocks();
});

function createPhysical() {
  const created: PendingTable[] = [];
  const physical: PhysicalTables = {
    create: async (_warehouse, pending) => {
      created.push(pending);
      return { table_uuid: pending.operation, schema_id: 0 };
    },
    findCreated: async (_warehouse, pending) =>
      created.some((table) => table.operation === pending.operation)
        ? { table_uuid: pending.operation, schema_id: 0 }
        : null,
    alterColumns: async (_warehouse, pending) => ({
      table_uuid: pending.physical,
      schema_id: 1,
      added_field_id: 1,
      base_schema_id: 0,
    }),
    insertStep: async () => {
      throw new Error("unexpected insertStep");
    },
    reconcileData: async () => {
      throw new Error("unexpected reconcileData");
    },
  };
  return physical;
}

interface AccountOptions {
  clock?: () => number;
  log?: LogStore;
  physical?: PhysicalTables;
  audit?: (event: import("../src/audit").AuditEvent) => void;
  checkpoints?: boolean;
}

function makeAccount(db: DatabaseSync, options: AccountOptions = {}) {
  const log = options.log ?? new SqliteLog(db, { checkpoints: options.checkpoints ?? true });
  const service = new AccountService(
    coreModule,
    log,
    options.physical ?? createPhysical(),
    {
      account: "ACME",
      adminUser: "ADMIN",
      issuer: "https://issuer.test",
      setupCredential: false,
    },
    options.clock ?? Date.now,
    undefined,
    undefined,
    options.audit,
  );
  return { service, log };
}

function canonicalRows(db: DatabaseSync): { version: number; entry: string }[] {
  return db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all() as {
    version: number;
    entry: string;
  }[];
}

function entriesFrom(db: DatabaseSync): Entry[] {
  return canonicalRows(db).map((row) => JSON.parse(row.entry) as Entry);
}

function accountFromEntries(entries: Entry[], options: AccountOptions = {}) {
  const log = new MemoryLog();
  for (const [index, entry] of entries.entries()) log.append(index + 1, entry);
  return makeAccount(new DatabaseSync(":memory:"), { ...options, log });
}

function freshCanonicalDb(entries: { version: number; entry: string }[]): DatabaseSync {
  const db = new DatabaseSync(":memory:");
  migrateAccount((statement) => db.prepare(statement).all() as Record<string, unknown>[]);
  const insert = db.prepare("INSERT INTO authz_log(version, entry) VALUES (?, ?)");
  for (const row of entries) insert.run(row.version, row.entry);
  return db;
}

async function sqlRows(
  service: AccountService,
  session: string,
  sql: string,
  operationId?: string,
): Promise<ResultSet["rows"]> {
  const result = await service.execute(session, sql, undefined, operationId);
  if (result.kind !== "rows") throw new Error(`${sql}: unexpected result ${result.kind}`);
  return result.rows.rows;
}

async function setupAccount(service: AccountService): Promise<void> {
  service.openSession("admin", "ADMIN");
  for (const sql of [
    "USE ROLE ACCOUNTADMIN",
    "CREATE WAREHOUSE wh",
    "USE WAREHOUSE wh",
    "CREATE DATABASE sales",
    "CREATE SCHEMA sales.raw",
    "CREATE TABLE sales.raw.orders (id NUMBER, email VARCHAR)",
    "CREATE ROLE analyst",
    "GRANT USAGE ON WAREHOUSE wh TO ROLE analyst",
    "GRANT USAGE ON DATABASE sales TO ROLE analyst",
    "GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst",
    "GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst",
  ]) {
    await service.execute("admin", sql);
  }
  service.devCreateUser("admin", { name: "ALICE", subject: "alice", noSecondaryRoles: true });
  await service.execute("admin", "GRANT ROLE analyst TO USER alice");
  service.openSession("alice", "ALICE");
  for (const sql of ["USE ROLE analyst", "USE WAREHOUSE wh", "USE SCHEMA sales.raw"]) {
    await service.execute("alice", sql);
  }
}

async function appendHistory(service: AccountService, count: number, createRole = true): Promise<void> {
  if (createRole) await service.execute("admin", "CREATE ROLE bulk_role");
  for (let i = 0; i < count; i++) {
    const sql =
      i % 2 === 0
        ? "GRANT USAGE ON DATABASE sales TO ROLE bulk_role"
        : "REVOKE USAGE ON DATABASE sales FROM ROLE bulk_role";
    await service.execute("admin", sql);
  }
}

async function stateFingerprint(service: AccountService, _now: () => number): Promise<unknown> {
  const session = service.sessionInfo("admin");
  const alice = service.sessionInfo("alice");
  return {
    version: service.version(),
    session,
    alice,
    roles: await sqlRows(service, "admin", "SHOW ROLES"),
    grantsBulk: await sqlRows(service, "admin", "SHOW GRANTS TO ROLE bulk_role"),
    grantsAnalyst: await sqlRows(service, "admin", "SHOW GRANTS TO ROLE analyst"),
    tables: await sqlRows(service, "admin", "SHOW TABLES"),
    operations: await sqlRows(service, "admin", "SHOW OPERATIONS"),
    limits: await sqlRows(service, "admin", "SHOW LIMITS"),
    aliceOrders: await sqlRows(service, "alice", "SHOW TABLES"),
  };
}

function makeGate(service: AccountService, now: () => number): WarehouseGate {
  const account: AccountPort = {
    sync: async (after, limit) => service.sync(after, limit),
    warehouse: async (id) => service.warehouse(id),
    warehouseEvent: async (id, event, gate) => service.warehouseEvent(id, event, gate),
    instanceStart: async (instance, size, replaces) => service.instanceStart(instance, size, replaces),
    instanceStop: async (instance) => {
      service.instanceStop(instance);
    },
    gateInstanceStop: async (gate, size) => {
      service.gateInstanceStop(gate, size);
    },
    instanceRenew: async () => service.instanceRenew(),
    storageAdded: async (bytes) => {
      service.storageAdded(bytes);
    },
  };
  const engine: EnginePort = {
    ensureRunning: async () => {
      throw new Error("gate probe must not start an instance");
    },
    stop: async () => {},
    execute: async () => {
      throw new Error("gate probe must not execute");
    },
    checkMappingPins: async () => false,
    cancel: async () => {},
  };
  const id = service.warehouseId("WH") ?? service.warehouseId("wh");
  if (id === null) throw new Error("missing warehouse");
  return new WarehouseGate(
    coreModule,
    id,
    account,
    engine,
    { maxConcurrent: 2, pageSize: 1000, syncTimeoutMs: 200 },
    undefined,
    now,
  );
}

describe("3B-02 ADR-0004 チェックポイント", () => {
  it("同期SHA-256は既知の値と一致する", () => {
    expect(sha256HexSync("abc")).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    expect(sha256HexSync("")).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
  });

  it("ACCOUNT_CHECKPOINT_ENABLED=1だけをopt-inとして扱い、既定は正本のみで欠番検証を維持する", async () => {
    expect(isCheckpointEnabled({ ACCOUNT_CHECKPOINT_ENABLED: "1" })).toBe(true);
    for (const value of [undefined, null, {}, { ACCOUNT_CHECKPOINT_ENABLED: "0" }, { ACCOUNT_CHECKPOINT_ENABLED: "true" }, { ACCOUNT_CHECKPOINT_ENABLED: 1 }]) {
      expect(isCheckpointEnabled(value)).toBe(false);
    }
    let now = 1_800_050_000_000;
    const clock = () => now;
    const db = new DatabaseSync(":memory:");
    const { service, log } = makeAccount(db, { clock, checkpoints: false });
    expect((log as SqliteLog).checkpointEnabled).toBe(false);
    await setupAccount(service);
    await appendHistory(service, 70);
    const head = service.version();
    expect(db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'").all()).toEqual([]);
    expect(service.checkpointStatus()).toEqual({ head, confirmed: 0, segments: 0, bytes: 0 });
    expect(service.sealCheckpoints()).toEqual({ head, confirmed: 0, segments: 0, bytes: 0 });
    expect(service.rebuildCheckpoints()).toEqual({ head, confirmed: 0, segments: 0, bytes: 0 });
    expect(db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'").all()).toEqual([]);
    const restarted = makeAccount(db, { clock, checkpoints: false });
    expect(restarted.service.version()).toBe(head);
    // opt-in が無効でも正本の欠番は拒否する。
    db.exec("DELETE FROM authz_log WHERE version = 20");
    const gap = makeAccount(db, { clock, checkpoints: false });
    expect(() => gap.service.version()).toThrow(/incomplete account log/);
  });

  it("正本の形を変えずに連続区間を確定し、チェックポイント再生と全件再生が実WASMで一致する", async () => {
    let now = 1_800_000_000_000;
    const clock = () => now;
    const db = new DatabaseSync(":memory:");
    const { service } = makeAccount(db, { clock });
    await setupAccount(service);
    await appendHistory(service, 170);
    await service.execute("admin", "CREATE ROLE reader");
    await service.execute("admin", "GRANT USAGE ON WAREHOUSE wh TO ROLE reader");
    await service.execute("admin", "GRANT USAGE ON DATABASE sales TO ROLE reader");
    await service.execute("admin", "GRANT USAGE ON SCHEMA sales.raw TO ROLE reader");
    service.devCreateUser("admin", { name: "BOB", subject: "bob", noSecondaryRoles: true });
    await service.execute("admin", "GRANT ROLE reader TO USER bob");
    service.openSession("bob", "BOB");
    for (const sql of ["USE ROLE reader", "USE WAREHOUSE wh", "USE SCHEMA sales.raw"]) {
      await service.execute("bob", sql);
    }

    const status = service.checkpointStatus();
    expect(status.head).toBeGreaterThan(180);
    expect(status.confirmed).toBeGreaterThanOrEqual(128);
    expect(status.segments).toBeGreaterThanOrEqual(2);
    expect(status.bytes).toBeGreaterThan(0);
    // 確定済みの区間は64件以下の塊で、全量が1行ではない。
    const ranges = db
      .prepare("SELECT first_version, last_version, entry_count FROM account_checkpoint_segments ORDER BY first_version")
      .all() as { first_version: number; last_version: number; entry_count: number }[];
    expect(ranges.length).toBe(status.segments);
    expect(ranges.every((range) => range.entry_count <= 64 && range.entry_count === range.last_version - range.first_version + 1)).toBe(true);
    // 正本 authz_log の形は (version, entry) のまま。
    expect(
      (db.prepare("PRAGMA table_info(authz_log)").all() as { name: string }[]).map((row) => row.name),
    ).toEqual(["version", "entry"]);
    const canonical = canonicalRows(db);
    expect(canonical.map((row) => row.version)).toEqual(
      Array.from({ length: canonical.length }, (_, index) => index + 1),
    );
    expect(canonical.every((row) => typeof JSON.parse(row.entry).type === "string")).toBe(true);

    const full = accountFromEntries(entriesFrom(db), { clock });
    const expected = await stateFingerprint(full.service, clock) as { version: number };

    // 再起動は確定済みチェックポイントと後続差分から再生する。
    let plannedConfirmed = -1;
    let usedCheckpointPrefix = false;
    const originalPlan = CheckpointLog.prototype.replayPlan;
    const replaySpy = vi.spyOn(CheckpointLog.prototype, "replayPlan").mockImplementation(function (this: CheckpointLog) {
      const plan = originalPlan.call(this);
      plannedConfirmed = plan.confirmed;
      return {
        head: plan.head,
        confirmed: plan.confirmed,
        read: (after, limit) => {
          if (after < plan.confirmed) usedCheckpointPrefix = true;
          return plan.read(after, limit);
        },
      };
    });
    const restarted = makeAccount(db, { clock });
    const actual = await stateFingerprint(restarted.service, clock);
    expect(replaySpy).toHaveBeenCalled();
    expect(plannedConfirmed).toBe(status.confirmed);
    expect(plannedConfirmed).toBeGreaterThan(0);
    expect(usedCheckpointPrefix).toBe(true);
    expect(actual).toEqual(expected);
    expect(restarted.service.checkpointStatus().confirmed).toBe(status.confirmed);
    // 写し（Gate）も同じ版で束縛でき、許可・拒否が一致する。
    const fullGate = makeGate(full.service, clock);
    const restoredGate = makeGate(restarted.service, clock);
    expect(await restoredGate.probe("alice", "SELECT id FROM orders", true)).toBe(
      await fullGate.probe("alice", "SELECT id FROM orders", true),
    );
    await expect(restoredGate.probe("alice", "SELECT id FROM orders", true)).resolves.toBe(expected.version);
    const denied = async (gate: WarehouseGate) => {
      try {
        await gate.probe("bob", "SELECT id FROM orders", true);
        return "ok";
      } catch (error) {
        return (error as { code?: string }).code;
      }
    };
    expect(await denied(restoredGate)).toBe(await denied(fullGate));
    expect(await denied(restoredGate)).toBe("OBJECT_NOT_FOUND");
    restoredGate.dispose();
    fullGate.dispose();
  });

  it("旧版のチェックポイント表なしの正本を全件再生し、書き込み後に再構築できる", async () => {
    let now = 1_800_100_000_000;
    const clock = () => now;
    const source = new DatabaseSync(":memory:");
    const sourceAccount = makeAccount(source, { clock });
    await setupAccount(sourceAccount.service);
    await appendHistory(sourceAccount.service, 70);
    const raw = canonicalRows(source);
    const oldDb = freshCanonicalDb(raw);
    expect(oldDb.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'").all()).toEqual([]);
    const oldLog = new SqliteLog(oldDb, { checkpoints: true });
    const old = makeAccount(oldDb, { clock, log: oldLog });
    expect(old.service.checkpointStatus()).toEqual({
      head: raw.length,
      confirmed: 0,
      segments: 0,
      bytes: 0,
    });
    const full = accountFromEntries(raw.map((row) => JSON.parse(row.entry) as Entry), { clock });
    expect(await stateFingerprint(old.service, clock)).toEqual(await stateFingerprint(full.service, clock));
    // 旧版の正本に新しい書き込みを足すと、先頭から区間を確定できる。
    await old.service.execute("admin", "CREATE ROLE after_old");
    expect(old.service.checkpointStatus().segments).toBeGreaterThan(0);
    expect(old.service.checkpointStatus().confirmed).toBeGreaterThanOrEqual(64);
  });

  it("チェックポイント確定の中断と区間欠落から再開し、再構築で回復する", async () => {
    let now = 1_800_200_000_000;
    const clock = () => now;
    const db = new DatabaseSync(":memory:");
    const { service } = makeAccount(db, { clock });
    await setupAccount(service);
    await appendHistory(service, 130);
    const before = service.checkpointStatus();
    expect(before.confirmed).toBeGreaterThanOrEqual(128);
    const warnings: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((value: unknown) => {
      warnings.push(String(value));
    });

    // 区間の INSERT だけを失敗させ、正本には書き込みが続く中断を再現する。
    db.exec(`CREATE TRIGGER interrupt_checkpoint BEFORE INSERT ON account_checkpoint_segments
      BEGIN SELECT RAISE(ABORT, 'checkpoint interrupted'); END`);
    await appendHistory(service, 70, false);
    const interrupted = service.checkpointStatus();
    expect(interrupted.segments).toBe(before.segments);
    expect(interrupted.confirmed).toBe(before.confirmed);
    expect(interrupted.head).toBeGreaterThan(before.head + 64);
    expect(warnings.some((line) => line.includes("account_checkpoint_deferred"))).toBe(true);

    // 中断中も正本は連続し、再起動は旧チェックポイントと正本の差分で同じ状態になる。
    db.exec("DROP TRIGGER interrupt_checkpoint");
    const full = accountFromEntries(entriesFrom(db), { clock });
    const expected = await stateFingerprint(full.service, clock);
    const restarted = makeAccount(db, { clock });
    expect(await stateFingerprint(restarted.service, clock)).toEqual(expected);
    // 再開後は次の区間から確定し、残りも確定できる。
    expect(restarted.service.sealCheckpoints().confirmed).toBe(restarted.service.version());

    // 最終区間だけが存在しない（確定前の切断）状態でも、前の区間＋正本で再生できる。
    db.prepare("DELETE FROM account_checkpoint_segments WHERE last_version = (SELECT MAX(last_version) FROM account_checkpoint_segments)").run();
    const missingLast = makeAccount(db, { clock });
    expect(await stateFingerprint(missingLast.service, clock)).toEqual(expected);
    expect(missingLast.service.sealCheckpoints().confirmed).toBe(missingLast.service.version());

    // 移送先はキャッシュを引き継がず、正本からチェックポイントを再構築する。
    const destDb = freshCanonicalDb(canonicalRows(db));
    const dest = makeAccount(destDb, { clock });
    const rebuilt = dest.service.rebuildCheckpoints();
    expect(rebuilt.confirmed).toBe(rebuilt.head);
    expect(dest.service.checkpointStatus().segments).toBeGreaterThan(0);
    expect(await stateFingerprint(dest.service, clock)).toEqual(expected);
  });

  it("破損したチェックポイントは信頼せず正本へ戻り、正本の欠番・不正な記録は拒否する", async () => {
    let now = 1_800_300_000_000;
    const clock = () => now;
    const db = new DatabaseSync(":memory:");
    const { service } = makeAccount(db, { clock });
    await setupAccount(service);
    await appendHistory(service, 70);
    const expectedEntries = entriesFrom(db);
    const expected = await stateFingerprint(accountFromEntries(expectedEntries, { clock }).service, clock);

    // チェックポイントの内容と digest を壊しても、正本は変わらず再生できる。
    db.prepare("UPDATE account_checkpoint_segments SET entries = ?, digest = ? WHERE first_version = 1").run(
      JSON.stringify([{ type: "invalidate_sessions" }]),
      sha256HexSync(JSON.stringify([{ type: "invalidate_sessions" }])),
    );
    expect(() => service.checkpointStatus()).not.toThrow();
    const fallback = makeAccount(db, { clock });
    expect(await stateFingerprint(fallback.service, clock)).toEqual(expected);
    expect(fallback.service.rebuildCheckpoints().confirmed).toBe(fallback.service.version());

    // 正本の欠番は拒否する。
    const gapDb = freshCanonicalDb(canonicalRows(db));
    gapDb.exec("DELETE FROM authz_log WHERE version = 20");
    const gap = makeAccount(gapDb, { clock });
    expect(() => gap.log.checkpointStatus?.()).toThrow(/incomplete account log/);
    expect(() => gap.service.checkpointStatus()).toThrow(/incomplete account log/);
    await expect(gap.service.execute("admin", "CREATE ROLE nope")).rejects.toThrow(/incomplete account log/);

    // 正本の不正な JSON も拒否する。
    const badDb = freshCanonicalDb(canonicalRows(db));
    const max = canonicalRows(badDb).length;
    badDb.prepare("INSERT INTO authz_log(version, entry) VALUES (?, ?)").run(max + 1, "{not json");
    const bad = makeAccount(badDb, { clock });
    expect(() => bad.service.version()).toThrow(/invalid account log entry/);
  });

  it("復元後も権限・版・再送結果・未決着・履歴・Gate の参照が一致し、旧版の空環境復元と中断再開ができる", async () => {
    let now = 1_800_400_000_000;
    const clock = () => now;
    const physical = createPhysical();
    const db = new DatabaseSync(":memory:");
    const { service } = makeAccount(db, { clock, physical });
    await setupAccount(service);
    // 実行済みの操作IDと、未決着の INSERT を残す。
    const committedOp = uuid7(now);
    const createResult = await service.execute("admin", "CREATE ROLE retry_role", undefined, committedOp);
    expect(createResult.kind).toBe("rows");
    const beforeRetryVersion = service.version();
    const retry = await service.execute("admin", "CREATE ROLE retry_role", undefined, committedOp);
    expect(retry.kind).toBe("rows");
    expect(service.version()).toBe(beforeRetryVersion);
    const pendingOp = uuid7(now);
    await service.withInsertLease(
      "admin",
      "INSERT INTO sales.raw.orders (id) VALUES (1)",
      pendingOp,
      async (target) => ({
        ...target,
        table_uuid: "00000000-0000-0000-0000-000000000001",
        schema_id: 0,
        snapshot_id: null,
        prefixes: ["synthetic/orders"],
      }),
      async (work) => {
        expect(work.kind).toBe("prepare_insert");
      },
    );
    expect((await sqlRows(service, "admin", `SHOW OPERATIONS ID = '${committedOp}'`))[0]?.[2]).toBe("COMMITTED");
    expect((await sqlRows(service, "admin", `SHOW OPERATIONS ID = '${pendingOp}'`))[0]?.[2]).toBe("RUNNING");
    await appendHistory(service, 130);
    const raw = canonicalRows(db);
    const expectedEntries = raw.map((row) => JSON.parse(row.entry) as Entry);
    const full = accountFromEntries(expectedEntries, { clock, physical: createPhysical() });
    const fingerprint = async (target: AccountService) => ({
      state: await stateFingerprint(target, clock),
      operationsById: await sqlRows(target, "admin", `SHOW OPERATIONS ID = '${committedOp}'`),
      pendingById: await sqlRows(target, "admin", `SHOW OPERATIONS ID = '${pendingOp}'`),
      retryRows: (await target.execute("admin", "CREATE ROLE retry_role", undefined, committedOp)) as unknown,
      versionAfterRetry: target.version(),
      grants: await sqlRows(target, "admin", "SHOW GRANTS ON TABLE sales.raw.orders"),
    });
    const expected = await fingerprint(full.service);

    // 移送先（空の正本）へ正本だけを移し、キャッシュを再構築して再起動する。
    const destDb = freshCanonicalDb(raw);
    const destBoot = makeAccount(destDb, { clock, physical: createPhysical() });
    expect(destBoot.service.checkpointStatus().segments).toBe(0);
    destBoot.service.rebuildCheckpoints();
    const dest = makeAccount(destDb, { clock, physical: createPhysical() });
    expect(await fingerprint(dest.service)).toEqual(expected);

    // 復元時の失効記録を足した正本も、全件再生と一致し、旧セッションは無効になる。
    const restoredSource = new DatabaseSync(":memory:");
    migrateAccount((statement) => restoredSource.prepare(statement).all() as Record<string, unknown>[]);
    const insertRows = restoredSource.prepare("INSERT INTO authz_log(version, entry) VALUES (?, ?)");
    for (const row of raw) insertRows.run(row.version, row.entry);
    restoredSource.exec(
      `INSERT INTO authz_log(version,entry)
       SELECT MAX(version)+1, '{"type":"invalidate_sessions"}' FROM authz_log`,
    );
    const invalidated = makeAccount(restoredSource, { clock, physical: createPhysical() });
    invalidated.service.sealCheckpoints();
    const invalidatedRestart = makeAccount(restoredSource, { clock, physical: createPhysical() });
    expect(() => invalidatedRestart.service.sessionInfo("admin")).toThrow();
    expect(() => invalidatedRestart.service.sessionInfo("alice")).toThrow();
    invalidatedRestart.service.openSession("admin2", "ADMIN");
    const allRoles = await sqlRows(invalidatedRestart.service, "admin2", "SHOW ROLES");
    expect(allRoles.length).toBeGreaterThan(0);
    const afterLoginEntries = entriesFrom(restoredSource);
    const fullAfterLogin = accountFromEntries(afterLoginEntries, { clock, physical: createPhysical() });
    expect(await sqlRows(fullAfterLogin.service, "admin2", "SHOW ROLES")).toEqual(allRoles);
    expect((await sqlRows(fullAfterLogin.service, "admin2", "SHOW OPERATIONS")).length).toBe(
      (await sqlRows(invalidatedRestart.service, "admin2", "SHOW OPERATIONS")).length,
    );
  });

  it("保持期間の境界（8日目・31日目）でも全件再生とチェックポイント再生が同じ履歴を返す", async () => {
    let now = 1_800_500_000_000;
    const clock = () => now;
    const db = new DatabaseSync(":memory:");
    const { service } = makeAccount(db, { clock });
    await setupAccount(service);
    const oldOp = uuid7(now);
    await service.execute("admin", "CREATE ROLE history_role", undefined, oldOp);
    await appendHistory(service, 70);
    const raw = canonicalRows(db);
    const full = accountFromEntries(raw.map((row) => JSON.parse(row.entry) as Entry), { clock });
    now += 8 * 86_400_000;
    const restored = makeAccount(db, { clock });
    const compare = async () => ({
      fullOps: await sqlRows(full.service, "admin", "SHOW OPERATIONS"),
      restoredOps: await sqlRows(restored.service, "admin", "SHOW OPERATIONS"),
      fullById: await sqlRows(full.service, "admin", `SHOW OPERATIONS ID = '${oldOp}'`),
      restoredById: await sqlRows(restored.service, "admin", `SHOW OPERATIONS ID = '${oldOp}'`),
    });
    const day8 = await compare();
    expect(day8.restoredOps).toEqual(day8.fullOps);
    expect(day8.restoredById).toEqual(day8.fullById);
    expect(day8.restoredById).toHaveLength(1);
    expect(day8.restoredById[0]?.[2]).toBe("COMMITTED");
    expect(day8.restoredOps.some((row) => row[0] === oldOp)).toBe(false);
    const retryDay8 = {
      full: await full.service.execute("admin", "CREATE ROLE history_role", undefined, oldOp),
      restored: await restored.service.execute("admin", "CREATE ROLE history_role", undefined, oldOp),
    };
    expect(retryDay8.restored).toEqual(retryDay8.full);
    now += 23 * 86_400_000;
    const day31 = await compare();
    expect(day31.restoredOps).toEqual(day31.fullOps);
    expect(day31.restoredById).toEqual(day31.fullById);
  });
});
