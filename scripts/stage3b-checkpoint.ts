// 3B-02 ADR-0004 の1,000・5,000・20,000件の合成履歴で、全件再生とチェックポイント再生を比較する。
// scripts/stage3b-checkpoint.sh が esbuild でバンドルし、サイズごとにこのスクリプトを起動する。
import { mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { spawnSync } from "node:child_process";
import type { Entry, PendingTable } from "../apps/edge/src/core/types";
import type { LogStore, PhysicalTables } from "../apps/edge/src/account/service";
import { AccountService } from "../apps/edge/src/account/service";
import { CheckpointLog, type CheckpointSql } from "../apps/edge/src/account/checkpoint";

const CONFIG = {
  account: "ACME",
  adminUser: "ADMIN",
  issuer: "https://issuer.test",
  setupCredential: false,
};

const noPhysical: PhysicalTables = {
  create: async (_warehouse: string, pending: PendingTable) => ({ table_uuid: pending.operation, schema_id: 0 }),
  findCreated: async () => null,
  alterColumns: async (_warehouse, pending) => ({
    table_uuid: pending.physical,
    schema_id: 1,
    added_field_id: null,
    base_schema_id: 0,
  }),
  insertStep: async () => {
    throw new Error("unexpected insertStep");
  },
  reconcileData: async () => {
    throw new Error("unexpected reconcileData");
  },
};

function createOldSchema(db: DatabaseSync): void {
  db.exec(
    "CREATE TABLE authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL);" +
    "CREATE TABLE account_schema (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL);" +
    "INSERT INTO account_schema (id, version) VALUES (1, 1);",
  );
}

class PlainLog implements LogStore {
  constructor(private readonly db: DatabaseSync) {}
  head(): number {
    return Number((this.db.prepare("SELECT COALESCE(MAX(version), 0) AS v FROM authz_log").get() as { v: number }).v);
  }
  append(version: number, entry: Entry): void {
    this.db.prepare("INSERT INTO authz_log (version, entry) VALUES (?, ?)").run(version, JSON.stringify(entry));
  }
  read(after: number, limit: number): Entry[] {
    return (this.db.prepare("SELECT entry FROM authz_log WHERE version > ? ORDER BY version LIMIT ?").all(after, limit) as { entry: string }[])
      .map((row) => JSON.parse(row.entry) as Entry);
  }
}

function sqlAdapter(db: DatabaseSync): CheckpointSql {
  return (statement, ...args) => db.prepare(statement).all(...args) as Record<string, unknown>[];
}

function transaction(db: DatabaseSync) {
  return <T>(work: () => T): T => {
    db.exec("BEGIN IMMEDIATE");
    try {
      const result = work();
      db.exec("COMMIT");
      return result;
    } catch (error) {
      try { db.exec("ROLLBACK"); } catch { /* 元の失敗を返す。 */ }
      throw error;
    }
  };
}

async function grants(service: AccountService) {
  const result = await service.execute("admin", "SHOW GRANTS TO ROLE bulk_role");
  if (result.kind !== "rows") throw new Error("Expected grant rows");
  return result.rows.rows;
}

async function generate(entries: number) {
  const db = new DatabaseSync(":memory:");
  createOldSchema(db);
  const log = new PlainLog(db);
  const coreModule = new WebAssembly.Module(
    new Uint8Array(readFileSync(process.env.SHIROKUMA_CORE_WASM ?? new URL("../apps/edge/wasm/core.wasm", import.meta.url).pathname)),
  );
  const service = new AccountService(coreModule, log, noPhysical, CONFIG, () => 1_800_000_000_000);
  const t0 = performance.now();
  service.openSession("admin", "ADMIN");
  for (const sql of ["USE ROLE ACCOUNTADMIN", "CREATE WAREHOUSE audit_wh", "CREATE DATABASE audit_db", "CREATE ROLE bulk_role"]) {
    await service.execute("admin", sql);
  }
  let grant = true;
  while (log.head() < entries) {
    const sql = grant
      ? "GRANT USAGE ON DATABASE audit_db TO ROLE bulk_role"
      : "REVOKE USAGE ON DATABASE audit_db FROM ROLE bulk_role";
    await service.execute("admin", sql);
    grant = !grant;
  }
  if (log.head() !== entries) throw new Error(`expected ${entries} entries, got ${log.head()}`);
  const generationMs = performance.now() - t0;
  return { db, generationMs, expectedGrants: await grants(service) };
}

function copyCanonical(source: DatabaseSync, target: DatabaseSync): void {
  createOldSchema(target);
  const insert = target.prepare("INSERT INTO authz_log (version, entry) VALUES (?, ?)");
  const rows = source.prepare("SELECT version, entry FROM authz_log ORDER BY version").all() as { version: number; entry: string }[];
  target.exec("BEGIN IMMEDIATE");
  try {
    for (const row of rows) insert.run(row.version, row.entry);
    target.exec("COMMIT");
  } catch (error) {
    try { target.exec("ROLLBACK"); } catch { /* 元の失敗を返す。 */ }
    throw error;
  }
}

async function replayWorker(mode: string, dbPath: string, expected: number, coreWasmPath: string) {
  const db = new DatabaseSync(dbPath);
  const coreModule = new WebAssembly.Module(new Uint8Array(readFileSync(coreWasmPath)));
  const log = mode === "full"
    ? new PlainLog(db)
    : new CheckpointLog(sqlAdapter(db), transaction(db), { enabled: true });
  const service = new AccountService(coreModule, log, noPhysical, CONFIG, () => 1_800_000_000_000);
  (globalThis as { gc?: () => void }).gc?.();
  const before = process.memoryUsage();
  const cpu0 = process.cpuUsage();
  const t0 = performance.now();
  const version = service.version();
  const t1 = performance.now();
  const cpu1 = process.cpuUsage(cpu0);
  const after = process.memoryUsage();
  (globalThis as { gc?: () => void }).gc?.();
  const afterGc = process.memoryUsage();
  if (version !== expected) throw new Error(`replayed version ${version} != ${expected}`);
  // Replay restores the original admin session and role. Opening it again
  // would fail with "duplicate session key" and hide session loss.
  const restoredGrants = await grants(service);
  db.close();
  return {
    mode,
    restoredGrants,
    version,
    replay_ms: Number((t1 - t0).toFixed(3)),
    cpu_user_ms: Number((cpu1.user / 1000).toFixed(3)),
    cpu_system_ms: Number((cpu1.system / 1000).toFixed(3)),
    heap_used_delta_bytes: after.heapUsed - before.heapUsed,
    rss_delta_bytes: after.rss - before.rss,
    heap_used_after_gc_delta_bytes: afterGc.heapUsed - before.heapUsed,
    rss_after_gc_delta_bytes: afterGc.rss - before.rss,
    rss_bytes: after.rss,
  };
}

async function measure(entries: number, coreWasmPath: string): Promise<Record<string, unknown>> {
  const work = mkdtempSync(join(tmpdir(), "shirokuma-checkpoint-"));
  try {
    const { db: memoryDb, generationMs, expectedGrants } = await generate(entries);
    const plainPath = join(work, "plain.sqlite");
    const checkpointPath = join(work, "checkpoint.sqlite");
    const plain = new DatabaseSync(plainPath);
    copyCanonical(memoryDb, plain);
    const source = new DatabaseSync(checkpointPath);
    copyCanonical(memoryDb, source);
    const canonical = memoryDb.prepare(
      "SELECT COUNT(*) AS n, SUM(length(CAST(entry AS BLOB))) AS bytes FROM authz_log",
    ).get() as { n: number; bytes: number };
    memoryDb.close();
    plain.close();

    const checkpoints = new CheckpointLog(sqlAdapter(source), transaction(source), { enabled: true });
    const rebuildStart = performance.now();
    const rebuilt = checkpoints.rebuildCheckpoints();
    const rebuildMs = performance.now() - rebuildStart;
    const storage = source.prepare(
      "SELECT COUNT(*) AS segments, COALESCE(SUM(bytes), 0) AS bytes, COALESCE(SUM(length(CAST(entries AS BLOB))), 0) AS text_bytes FROM account_checkpoint_segments",
    ).get() as { segments: number; bytes: number; text_bytes: number };
    if (rebuilt.confirmed !== entries) throw new Error(`checkpoint confirmed ${rebuilt.confirmed} != ${entries}`);
    source.close();

    const plainFileBytes = statSync(plainPath).size;
    const checkpointFileBytes = statSync(checkpointPath).size;
    const run = (mode: string) => {
      const result = spawnSync(
        process.execPath,
        ["--expose-gc", process.argv[1]!, "worker", mode, mode === "full" ? plainPath : checkpointPath, String(entries), coreWasmPath],
        { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
      );
      if (result.status !== 0) {
        throw new Error(`${mode} worker failed (${result.status}): ${result.stderr}`);
      }
      const lines = result.stdout.trim().split("\n");
      return JSON.parse(lines[lines.length - 1]!) as Record<string, unknown>;
    };
    const full = run("full");
    const checkpoint = run("checkpoint");
    for (const replay of [full, checkpoint]) {
      if (JSON.stringify(replay.restoredGrants) !== JSON.stringify(expectedGrants)) {
        throw new Error("Restored grants differ from the original account");
      }
    }
    return {
      entries,
      generation_ms: Number(generationMs.toFixed(1)),
      checkpoint_rebuild_ms: Number(rebuildMs.toFixed(1)),
      segments: storage.segments,
      storage: {
        canonical_payload_bytes: canonical.bytes,
        canonical_only_file_bytes: plainFileBytes,
        checkpoint_payload_bytes: storage.bytes,
        checkpoint_entries_text_bytes: storage.text_bytes,
        with_checkpoints_file_bytes: checkpointFileBytes,
      },
      full_replay: full,
      checkpoint_replay: checkpoint,
    };
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

const args = process.argv.slice(2);
if (args[0] === "worker") {
  const [, mode, dbPath, expected, coreWasmPath] = args;
  const result = await replayWorker(mode!, dbPath!, Number(expected), coreWasmPath!);
  console.log(JSON.stringify(result));
} else if (args[0] === "measure") {
  const entries = Number(args[1]);
  const coreWasmPath = args[2] ?? new URL("../apps/edge/wasm/core.wasm", import.meta.url).pathname;
  process.env.SHIROKUMA_CORE_WASM = coreWasmPath;
  const result = await measure(entries, coreWasmPath);
  console.log(JSON.stringify(result, null, 2));
} else {
  console.error("usage: stage3b-checkpoint <measure <entries> <core.wasm> | worker ...>");
  process.exit(2);
}
