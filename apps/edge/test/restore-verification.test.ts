// Stage 3B-04 post-restore verification regressions.
//
// Uses the real core.wasm AccountService and the existing SQLite account
// storage/transfer API. Warehouse/catalog/object-store behavior is a dedicated
// fixture; the live native/Workers run is scripts/stage3b-restore-verify.mjs.
import { afterEach, describe, expect, it, vi } from "vitest";
import { sessionKey } from "../src/auth/token";
import { DatabaseSync } from "node:sqlite";
import { Readers } from "../src/account/gc";
import { uuid7 } from "../src/core/wasm";
import { Harness, errorCode, standardSetup } from "./harness";
import {
  destinationSummary,
  exportTransfer,
  FIXTURE_STOP_CONFIRMATION,
  importAccountParts,
  invalidateRestoredSessions,
  prepareEmptyDestination,
  sqliteStorage,
  validateTransfer,
} from "./restore-storage";
import {
  createRestorable,
  exportRestoredTransfer,
  importRestoredTransfer,
  injectSql,
  journalDigest,
  journalEntries,
  restartRestorable,
  type RestorableOptions,
} from "./restore-fixture";
import {
  createPhysicalFixture,
  createStageFetch,
  registerCreatedTable,
} from "./restore-physical-fixture";

function stageConfig(overrides: Record<string, string> = {}) {
  return {
    STAGE_ENDPOINT: "https://storage.test",
    STAGE_BUCKET: "demo",
    STAGE_ACCESS_KEY_ID: "internal",
    STAGE_SECRET_ACCESS_KEY: "local-test",
    STAGE_ENCRYPTION_KEY: "2a".repeat(32),
    ...overrides,
  };
}

function fakeAi() {
  const state = {
    sends: 0,
    modes: ["ok", "unknown"] as ("ok" | "unknown")[],
  };
  const adapterFactory = () => ({
    id: "r3b04-route",
    version: "fixture-v1",
    timeoutMs: 1000,
    checkModel(name: string, purposes: string[], dimension: number | null) {
      if (name !== "fixture-model" || !purposes.includes("COMPLETE") || dimension !== null) {
        const error = new Error("disallowed") as Error & { code: string };
        error.code = "AI_DATA_SCOPE_VIOLATION";
        throw error;
      }
    },
    prepare() {
      return {
        reservedMicros: 10,
        async send() {
          state.sends++;
          const mode = state.modes.shift() ?? "ok";
          if (mode === "unknown") return { status: "unknown" as const, code: "AI_UNAVAILABLE" };
          return {
            status: "ok" as const,
            text: "fixture reply",
            inputTokens: 3,
            outputTokens: 2,
            estimatedMicros: 5,
          };
        },
      };
    },
  });
  return { state, adapterFactory };
}

function aiEnv(
  budget: string,
  token: string | undefined = "fixture-ai-token",
  withRoute = true,
) {
  return {
    ...(withRoute
      ? {
          AI_ROUTE_JSON: JSON.stringify({
            id: "r3b04-route",
            version: "fixture-v1",
            provider: "openai",
            logsDisabled: true,
            cacheDisabled: true,
            retriesDisabled: true,
            timeoutMs: 1000,
            origin: "http://127.0.0.1:1",
            models: [
              {
                name: "fixture-model",
                purposes: ["COMPLETE"],
                fields: ["text"],
                inputTokenLimit: 100,
                maxTokens: 100,
                inputMicrosPerMillion: 1000,
                outputMicrosPerMillion: 1000,
              },
            ],
          }),
        }
      : {}),
    ...(token === undefined ? {} : { AI_API_TOKEN: token }),
    AI_DAILY_BUDGET_MICROS: budget,
  };
}

function withOp(h: Harness, token: string, sql: string, operation_id: string) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
    body: JSON.stringify({ sql, operation_id }),
  });
}

async function rows(h: Harness, token: string, sql: string): Promise<unknown[][]> {
  const res = await h.sql(token, sql);
  if (res.status !== 200) throw new Error(`${sql}: ${res.status} ${await res.text()}`);
  const body = (await res.json()) as { rows?: unknown[][] };
  return body.rows ?? [];
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("3B-04 fixture: catalog, control ledger, audit and auth restore", () => {
  it("restores counts, privileges, operation IDs, resend results, invalidates sessions and re-transfers", async () => {
    const options: RestorableOptions = {};
    const source = createRestorable(options);
    try {
      const { admin, alice } = await standardSetup(source.h);
      const op = uuid7(Date.now());
      const sql = "CREATE ROLE restored_op_role";
      const first = await withOp(source.h, admin, sql, op);
      expect(first.status, await first.clone().text()).toBe(200);
      const firstBody = (await first.json()) as { operation?: string };
      expect(firstBody.operation).toBe(op);
      const headAfterFirst = source.log.head();
      const resend = await withOp(source.h, admin, sql, op);
      expect(resend.status).toBe(200);
      expect(((await resend.json()) as { operation?: string }).operation).toBe(op);
      expect(source.log.head()).toBe(headAfterFirst);
      const conflict = await withOp(source.h, admin, "CREATE ROLE other_role", op);
      expect(conflict.status).toBe(409);
      expect(((await conflict.json()) as { code: string }).code).toBe("OPERATION_ID_CONFLICT");

      await source.h.ok(admin, "CREATE ROLE extra_role");
      await source.h.ok(admin, "GRANT ROLE extra_role TO ROLE analyst");
      await source.h.all(admin, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE DATABASE sales; USE SCHEMA sales.raw");
      const beforeCounts = {
        databases: await rows(source.h, admin, "SHOW DATABASES"),
        schemas: await rows(source.h, admin, "SHOW SCHEMAS IN DATABASE sales"),
        tables: await rows(source.h, admin, "SHOW TABLES IN SCHEMA sales.raw"),
        grants: await rows(source.h, admin, "SHOW GRANTS TO ROLE analyst"),
        ops: await rows(source.h, admin, `SHOW OPERATIONS ID = '${op}'`),
      };
      expect((await source.h.sql(alice, "SELECT 1")).status).toBe(200);
      const aliceDeniedBefore = await errorCode(await source.h.sql(alice, "CREATE ROLE denied_role"));
      expect(aliceDeniedBefore).toBe("INSUFFICIENT_PRIVILEGES");

      const exported = await exportRestoredTransfer(source, { rowsPerPart: 8 });
      expect(exported.manifest.schema).toBe(1);
      expect(exported.manifest.ns).toBe(source.namespace);
      expect((exported.manifest.parts as unknown[]).length).toBeGreaterThan(1);
      expect(exported.manifest.stopPoint).toMatchObject({
        accountSchema: 1,
        audit: { namespace: source.namespace },
        queues: { outbox: 0, inflight: 0 },
        gcReaders: 0,
        freeze: { variable: "ACCOUNT_MAINTENANCE_FROZEN", value: "1" },
      });
      expect(exported.manifest.physical).toMatchObject({ bucket: "fixture-target" });
      expect(JSON.stringify(exported)).not.toContain("fixture-secret");
      const sourceDigest = journalDigest(source.db);

      const destination = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "b".repeat(32),
      });
      try {
        expect(destination.summary).toMatchObject({
          accountSchema: 1,
          logRows: destination.log.head(),
          firstVersion: 1,
          namespace: source.namespace,
          restoreIds: ["b".repeat(32)],
        });
        expect(destination.log.head()).toBe(source.log.head() + 1);
        expect(destination.importResult.parts).toBe((exported.manifest.parts as unknown[]).length);
        // Old sessions are invalid.
        expect((await destination.h.sql(admin, "SELECT 1")).status).toBe(404);
        expect((await destination.h.sql(alice, "SELECT 1")).status).toBe(404);
        expect(
          (await destination.h.app.request("/v1/session", {
            headers: { authorization: `Bearer ${admin}` },
          })).status,
        ).toBe(404);

        const admin2 = await destination.h.open("ADMIN");
        const alice2 = await destination.h.open("ALICE");
        await destination.h.all(admin2, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE DATABASE sales; USE SCHEMA sales.raw");
        await destination.h.all(alice2, "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw");
        const afterCounts = {
          databases: await rows(destination.h, admin2, "SHOW DATABASES"),
          schemas: await rows(destination.h, admin2, "SHOW SCHEMAS IN DATABASE sales"),
          tables: await rows(destination.h, admin2, "SHOW TABLES IN SCHEMA sales.raw"),
          grants: await rows(destination.h, admin2, "SHOW GRANTS TO ROLE analyst"),
          ops: await rows(destination.h, admin2, `SHOW OPERATIONS ID = '${op}'`),
        };
        expect(afterCounts).toEqual(beforeCounts);
        expect((await destination.h.sql(alice2, "SELECT 1")).status).toBe(200);
        expect(await errorCode(await destination.h.sql(alice2, "CREATE ROLE denied_role"))).toBe(aliceDeniedBefore);

        // Operation replay results are identical and do not append a new entry.
        const head = destination.log.head();
        expect((await withOp(destination.h, admin2, sql, op)).status).toBe(200);
        expect(
          ((await (await withOp(destination.h, admin2, "CREATE ROLE other_role", op)).json()) as {
            code: string;
          }).code,
        ).toBe("OPERATION_ID_CONFLICT");
        expect(destination.log.head()).toBe(head);

        // Destination writes stay in the destination; source journal is unchanged.
        const destNewOp = uuid7(Date.now());
        expect((await withOp(destination.h, admin2, "CREATE ROLE restored_new_role", destNewOp)).status).toBe(200);
        expect(destination.log.head()).toBe(head + 1);
        expect(journalDigest(source.db)).toBe(sourceDigest);

        // Re-transfer from the restored destination to a third empty destination.
        const exportedAgain = await exportRestoredTransfer(destination, { rowsPerPart: 8 });
        const third = importRestoredTransfer({
          manifest: exportedAgain.manifest,
          parts: exportedAgain.parts,
          namespace: exportedAgain.namespace,
          restoreId: "c".repeat(32),
        });
        try {
          expect((await third.h.sql(admin2, "SELECT 1")).status).toBe(404);
          const admin3 = await third.h.open("ADMIN");
          expect(await rows(third.h, admin3, "SHOW ROLES LIKE 'RESTORED_NEW_ROLE'")).toHaveLength(1);
          const ops = await rows(third.h, admin3, `SHOW OPERATIONS ID = '${destNewOp}'`);
          expect(ops[0]?.[1]).toBe("CREATE ROLE");
          expect(ops[0]?.[2]).toBe("COMMITTED");
          expect((await withOp(third.h, admin3, "CREATE ROLE restored_new_role", destNewOp)).status).toBe(200);
        } finally {
          third.close();
        }
      } finally {
        destination.close();
      }
    } finally {
      source.close();
    }
  });
});

describe("3B-04 fixture: CLONE, Time Travel, Stream, WAP and GC restore", () => {
  it("preserves clone, time-travel bindings, stream, WAP state and GC checkpoints across transfer and restart", async () => {
    const physical = createPhysicalFixture();
    const source = createRestorable({
      insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
    });
    physical.attachAccount(source.h.account);
    try {
      const { admin } = await standardSetup(source.h);
      registerCreatedTable(physical, source.h.created as never, "orders");
      registerCreatedTable(physical, source.h.created as never, "regions");

      const cloneOp = uuid7(Date.now());
      const clone = await withOp(
        source.h,
        admin,
        "CREATE TABLE sales.raw.cloned CLONE sales.raw.orders",
        cloneOp,
      );
      expect(clone.status, await clone.clone().text()).toBe(200);
      expect(await rows(source.h, admin, `SHOW OPERATIONS ID = '${cloneOp}'`)).toMatchObject([
        expect.arrayContaining([cloneOp, "CREATE TABLE CLONE", "COMMITTED"]),
      ]);
      expect(physical.state.cloneRegistrations).toHaveLength(1);
      expect(physical.state.cloneRegistrations[0]).toMatch(/^t_/);

      const insertOp = uuid7(Date.now());
      const inserted = await withOp(
        source.h,
        admin,
        "INSERT INTO sales.raw.orders (id, region, email) VALUES (7, 'east', 'synthetic@example.test')",
        insertOp,
      );
      expect(inserted.status, await inserted.clone().text()).toBe(200);
      const insertQuery = inserted.headers.get("x-shirokuma-query-id");
      expect(insertQuery).toBeTruthy();
      const timeTravelSql = `SELECT id FROM sales.raw.orders AT(STATEMENT => '${insertQuery}') ORDER BY id`;
      const travelSource = await source.h.ok(admin, timeTravelSql);
      const sourceRequest = source.h.engine("WH").received.at(-1);
      expect(sourceRequest?.bindings).toBeDefined();
      const sourceBindings = JSON.parse(JSON.stringify(sourceRequest?.bindings ?? [])) as {
        history?: { point?: unknown };
        name?: string;
        table?: string;
        snapshot_id?: string | null;
      }[];
      expect(sourceBindings).not.toHaveLength(0);
      expect(sourceBindings[0]?.history?.point).toMatchObject({
        kind: "statement",
        snapshot_id: "100",
        table_uuid: expect.any(String),
      });

      const stream = await source.h.ok(admin, "CREATE STREAM sales.raw.changes ON TABLE sales.raw.orders");
      expect(stream.status).toBe(200);
      const streamEntry = journalEntries(source.db).find((entry) => entry.type === "publish_stream");
      expect(streamEntry).toBeDefined();
      if (streamEntry?.type !== "publish_stream") throw new Error("missing publish_stream");

      const wapWriteOp = uuid7(Date.now());
      const wapSql =
        "WRITE WAP batch1 AS INSERT INTO sales.raw.orders (id, region, email) VALUES (3, 'west', 'c@example.test')";
      const wapWrite = await withOp(source.h, admin, wapSql, wapWriteOp);
      expect(wapWrite.status, await wapWrite.clone().text()).toBe(200);
      const wapsSource = await rows(source.h, admin, "SHOW WAPS ON sales.raw.orders");
      expect(wapsSource).toEqual([["BATCH1", "WRITTEN"]]);
      const wapSendsBefore = physical.state.wapSends.length;

      // GC: run one real Maintenance plan/sweep against the fixture engine and
      // persist checkpoints into the account journal.
      source.h.account.enableCollection(
        new Readers((statement, ...args) => source.db.prepare(statement).all(...args) as Record<string, unknown>[]),
      );
      const gc = await source.h.account.collect(async (request) => {
        if (request.stage === "plan") return { roots: ["s3://warehouse/fixture/shared-root"] };
        return {
          storage_bytes: "4096",
          expired: 1,
          unregistered: 0,
          deleted: 1,
          deferred: 0,
          roots: ["s3://warehouse/fixture/shared-root"],
        };
      });
      expect(gc).toMatchObject({ deleted: 1, storage_bytes: "4096", roots: ["s3://warehouse/fixture/shared-root"] });
      expect(journalEntries(source.db).some((entry) => entry.type === "gc_checkpoint")).toBe(true);
      const limitsSource = await rows(source.h, admin, "SHOW LIMITS");
      const storageSource = limitsSource.find((row) => row[0] === "storage");
      expect(storageSource).toBeDefined();

      const exported = await exportRestoredTransfer(source, { rowsPerPart: 16 });
      expect(exported.manifest.stopPoint).toMatchObject({ gcReaders: 0 });
      const mapping = exported.manifest.physical as {
        bucket: string;
        uuids: Record<string, string>;
      };
      expect(mapping.bucket).toBe("fixture-target");
      expect(Object.keys(mapping.uuids).length).toBeGreaterThan(0);
      physical.remapUuids(mapping.uuids);

      const destination = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "d".repeat(32),
        options: { insert: physical as unknown as NonNullable<RestorableOptions["insert"]> },
      });
      physical.attachAccount(destination.h.account);
      try {
        let admin2 = await destination.h.open("ADMIN");
        await destination.h.all(admin2, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw");
        await source.h.all(admin, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw");
        expect(await rows(destination.h, admin2, "SHOW TABLES IN SCHEMA sales.raw")).toEqual(
          await rows(source.h, admin, "SHOW TABLES IN SCHEMA sales.raw"),
        );
        expect(physical.state.cloneRegistrations).toHaveLength(1);

        // Time travel with the original statement ID binds the same snapshot
        // and returns the same rows from the restored state.
        const travelDestination = await destination.h.ok(admin2, timeTravelSql);
        expect(travelDestination.status).toBe(200);
        expect(new Uint8Array(await travelDestination.arrayBuffer())).toEqual(
          new Uint8Array(await travelSource.clone().arrayBuffer()),
        );
        const destRequest = destination.h.engine("WH").received.at(-1);
        const destBindings = JSON.parse(JSON.stringify(destRequest?.bindings ?? [])) as typeof sourceBindings & {
          history?: { point?: { table_uuid?: string } };
        }[];
        const sourcePoint = (sourceBindings[0]?.history?.point ?? {}) as { table_uuid?: string };
        const destPoint = (destBindings[0]?.history?.point ?? {}) as { table_uuid?: string };
        expect({ ...destPoint, table_uuid: undefined }).toEqual({ ...sourcePoint, table_uuid: undefined });
        expect(destPoint.table_uuid).toBe(mapping.uuids[sourcePoint.table_uuid ?? ""]);
        expect(destBindings[0]?.name).toBe(sourceBindings[0]?.name);
        expect(destBindings[0]?.table).toBe(sourceBindings[0]?.table);

        // Stream still exists with its published source snapshot.
        const destStreamEntry = journalEntries(destination.db).find(
          (entry) => entry.type === "publish_stream",
        );
        expect(destStreamEntry?.type).toBe("publish_stream");
        if (destStreamEntry?.type !== "publish_stream") throw new Error("missing restored stream");
        expect(destStreamEntry.source.snapshot_id).toBe(streamEntry.source.snapshot_id);
        expect(destStreamEntry.source.table_uuid).toBe(mapping.uuids[streamEntry.source.table_uuid]);
        const conflict = await destination.h.sql(admin2, "CREATE STREAM sales.raw.changes ON TABLE sales.raw.orders");
        expect(conflict.status).toBe(409);

        // WAP state before and after publication is retained, the same write
        // operation does not send twice, and a re-transfer keeps the state.
        expect(await rows(destination.h, admin2, "SHOW WAPS ON sales.raw.orders")).toEqual(wapsSource);
        const resend = await withOp(destination.h, admin2, wapSql, wapWriteOp);
        expect(resend.status, await resend.clone().text()).toBe(200);
        expect(physical.state.wapSends).toHaveLength(wapSendsBefore);
        expect((await destination.h.ok(admin2, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3")).status).toBe(200);
        expect((await destination.h.ok(admin2, "PUBLISH WAP batch1 ON sales.raw.orders")).status).toBe(200);
        expect(await rows(destination.h, admin2, "SHOW WAPS ON sales.raw.orders")).toEqual([["BATCH1", "PUBLISHED"]]);
        restartRestorable(destination);
        physical.attachAccount(destination.h.account);
        admin2 = await destination.h.open("ADMIN");
        expect(await rows(destination.h, admin2, "SHOW WAPS ON sales.raw.orders")).toEqual([["BATCH1", "PUBLISHED"]]);

        // GC checkpoint state survives; the restored account can checkpoint again.
        const limitsDestination = await rows(destination.h, admin2, "SHOW LIMITS");
        expect(limitsDestination.find((row) => row[0] === "storage")).toEqual(storageSource);
        destination.h.account.enableCollection(
          new Readers((statement, ...args) => destination.db.prepare(statement).all(...args) as Record<string, unknown>[]),
        );
        const gcAgain = await destination.h.account.collect(async () => ({
          storage_bytes: "4096",
          expired: 0,
          unregistered: 0,
          deleted: 0,
          deferred: 0,
          roots: ["s3://warehouse/fixture/shared-root"],
        }));
        expect(gcAgain).toMatchObject({ deleted: 0, roots: ["s3://warehouse/fixture/shared-root"] });

        // Second transfer from restored destination succeeds.
        const again = await exportRestoredTransfer(destination, { rowsPerPart: 16 });
        const third = importRestoredTransfer({
          manifest: again.manifest,
          parts: again.parts,
          namespace: again.namespace,
          restoreId: "e".repeat(32),
          options: { insert: physical as unknown as NonNullable<RestorableOptions["insert"]> },
        });
        physical.attachAccount(third.h.account);
        try {
          const admin3 = await third.h.open("ADMIN");
          expect(await rows(third.h, admin3, "SHOW WAPS ON sales.raw.orders")).toEqual([["BATCH1", "PUBLISHED"]]);
        } finally {
          third.close();
        }
      } finally {
        destination.close();
      }

      // Explicit restoration boundary: the account transfer preserves catalog
      // history, roots and checkpoints, but carries only journal references,
      // never deleted physical files or object bytes.
      expect(JSON.stringify(exported)).toContain("fixture/data/");
      expect(exported.manifest.physical).not.toBeNull();
      expect(journalDigest(source.db)).not.toBe("");
    } finally {
      source.close();
    }
  });
});

describe("3B-04 fixture: stage, Pipe and Task restore", () => {
  it("keeps sealed stage credentials portable only with the separately stored key, pauses Pipe/Task runs and resumes without duplicate work", async () => {
    let now = 1_800_000_000_000;
    const stageFetch = createStageFetch();
    vi.stubGlobal("fetch", stageFetch.fetch);
    const physical = createPhysicalFixture();
    const source = createRestorable({
      clock: () => now,
      stage: stageConfig(),
      insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
    });
    physical.attachAccount(source.h.account);
    try {
      const { admin } = await standardSetup(source.h);
      await source.h.all(
        admin,
        `CREATE TABLE sales.raw.stage_dst (id NUMBER, email VARCHAR);
         CREATE STAGE internal_stage;
         CREATE STAGE external_stage URL='s3://warehouse/external/' CREDENTIALS=(AWS_KEY_ID='fixture-key-id' AWS_SECRET_KEY='fixture-secret-value')`,
      );
      registerCreatedTable(physical, source.h.created as never, "stage_dst");
      const text = JSON.stringify(journalEntries(source.db));
      expect(text).toContain("AWS_KEY_ID='v1:");
      expect(text).not.toContain("fixture-secret-value");
      expect(text).not.toContain("fixture-key-id");

      const callsBeforeExternal = stageFetch.state.calls;
      expect((await source.h.ok(admin, "LIST @external_stage")).status).toBe(200);
      expect(stageFetch.state.calls).toBeGreaterThan(callsBeforeExternal);
      expect(stageFetch.state.lastAuthorization).toContain("Credential=fixture-key-id/");
      expect((await source.h.ok(admin, "LIST @internal_stage")).status).toBe(200);
      expect(stageFetch.state.calls).toBeGreaterThan(callsBeforeExternal + 1);

      // Pipe: pause before any tick, keep a file visible while paused, and
      // show that ticks never start Copy work until an explicit resume.
      await source.h.all(
        admin,
        `CREATE TABLE sales.raw.pipe_dst (id NUMBER, email VARCHAR);
         CREATE STAGE pipe_stage;
         CREATE PIPE p AUTO_INGEST=TRUE AS COPY INTO sales.raw.pipe_dst FROM @pipe_stage/in/;
         ALTER PIPE p SET PIPE_EXECUTION_PAUSED = TRUE;
         CREATE TABLE sales.raw.task_dst (n NUMBER);
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '1 MINUTE' AS INSERT INTO sales.raw.task_dst VALUES (1)`,
      );
      registerCreatedTable(physical, source.h.created as never, "pipe_dst");
      registerCreatedTable(physical, source.h.created as never, "task_dst");
      const pipesSource = await rows(source.h, admin, "SHOW PIPES");
      expect(pipesSource.some((row) => row[7] === true || row[7] === "true")).toBe(true);
      const sourceHeadBeforePaused = source.log.head();
      const insertsBeforePaused = physical.state.inserts;
      for (let i = 0; i < 2; i++) {
        now += 60_000;
        await source.h.account.taskTick();
      }
      expect(physical.state.inserts).toBe(insertsBeforePaused);
      const pausedEntries = journalEntries(source.db).slice(sourceHeadBeforePaused);
      expect(
        pausedEntries.some(
          (entry) =>
            entry.type === "task_step" ||
            entry.type === "pipe_step" ||
            (entry.type === "insert_step" && entry.action.stage === "prepared"),
        ),
      ).toBe(false);
      const taskDefinition = (db: typeof source.db) =>
        journalEntries(db).filter((entry) => entry.type === "execute" && entry.sql.includes("CREATE TASK t")).length;
      expect(taskDefinition(source.db)).toBe(1);

      const exported = await exportRestoredTransfer(source, { rowsPerPart: 16 });
      expect(JSON.stringify(exported)).not.toContain("fixture-secret-value");
      expect(JSON.stringify(exported)).not.toContain("fixture-key-id");
      physical.remapUuids(
        (exported.manifest.physical as { uuids: Record<string, string> }).uuids,
      );

      // Wrong separately stored encryption key: external stage cannot decrypt
      // sealed credentials, and no network call is attempted.
      const wrongKey = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "f".repeat(32),
        options: {
          clock: () => now,
          stage: stageConfig({ STAGE_ENCRYPTION_KEY: "ab".repeat(32) }),
          insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
        },
      });
      physical.attachAccount(wrongKey.h.account);
      try {
        const wrongAdmin = await wrongKey.h.open("ADMIN");
        await wrongKey.h.all(
          wrongAdmin,
          "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw",
        );
        const calls = stageFetch.state.calls;
        expect(await errorCode(await wrongKey.h.sql(wrongAdmin, "LIST @external_stage"))).toBe("INTERNAL_ERROR");
        expect(stageFetch.state.calls).toBe(calls);
        // Internal file bytes are a separate object-store artifact: until the
        // separately stored files are restored the stage listing is empty.
        stageFetch.state.restored = false;
        const before = stageFetch.state.calls;
        const internalWithoutFiles = await wrongKey.h.ok(wrongAdmin, "LIST @internal_stage");
        expect(stageFetch.state.calls).toBeGreaterThan(before);
        expect(((await internalWithoutFiles.json()) as { rows?: unknown[] }).rows).toEqual([]);
      } finally {
        wrongKey.close();
      }
      expect(journalDigest(source.db)).not.toBe("");

      // Retry the same transfer into a fresh destination with the original
      // separately stored encryption key and restored internal files.
      stageFetch.state.restored = true;
      const destination = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "9".repeat(32),
        options: {
          clock: () => now,
          stage: stageConfig(),
          insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
        },
      });
      physical.attachAccount(destination.h.account);
      try {
        const admin2 = await destination.h.open("ADMIN");
        await destination.h.all(admin2, "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw");
        expect(await errorCode(await destination.h.sql(admin2, "LIST @external_stage"))).toBeUndefined();
        expect((await destination.h.ok(admin2, "LIST @external_stage")).status).toBe(200);
        expect(stageFetch.state.lastAuthorization).toContain("Credential=fixture-key-id/");
        expect((await destination.h.ok(admin2, "LIST @internal_stage")).status).toBe(200);

        // Pipe and Task remain paused/suspended after restore: ticks do no work.
        expect(await rows(destination.h, admin2, "SHOW PIPES")).toEqual(pipesSource);
        expect(taskDefinition(destination.db)).toBe(1);
        const headPaused = destination.log.head();
        const insertsPaused = physical.state.inserts;
        for (let i = 0; i < 2; i++) {
          now += 60_000;
          await destination.h.account.taskTick();
        }
        expect(physical.state.inserts).toBe(insertsPaused);
        expect(
          journalEntries(destination.db)
            .slice(headPaused)
            .some((entry) =>
              entry.type === "task_step" ||
              entry.type === "pipe_step" ||
              (entry.type === "insert_step" && entry.action.stage === "prepared"),
            ),
        ).toBe(false);

        // Resume both after verification. Each does exactly one task/Copy run
        // for the scheduled slot, and repeated ticks/restart do not duplicate it.
        await destination.h.all(
          admin2,
          `ALTER PIPE p SET PIPE_EXECUTION_PAUSED = FALSE;
           ALTER TASK t RESUME`,
        );
        now += 60_000;
        await destination.h.account.taskTick();
        const insertSqls = journalEntries(destination.db)
          .filter((entry) => entry.type === "admit_insert")
          .map((entry) => entry.sql);
        expect(insertSqls.filter((sql) => sql.toUpperCase().includes("PIPE_DST")).length).toBe(1);
        expect(insertSqls.filter((sql) => sql.toUpperCase().includes("TASK_DST")).length).toBe(1);
        const insertsAfterResume = physical.state.inserts;
        await destination.h.account.taskTick();
        expect(physical.state.inserts).toBe(insertsAfterResume);
        restartRestorable(destination);
        physical.attachAccount(destination.h.account);
        await destination.h.account.taskTick();
        expect(physical.state.inserts).toBe(insertsAfterResume);
        const insertsAfterRestart = journalEntries(destination.db).filter(
          (entry) => entry.type === "admit_insert",
        );
        expect(insertsAfterRestart.filter((entry) => entry.sql.toUpperCase().includes("PIPE_DST"))).toHaveLength(1);
        expect(insertsAfterRestart.filter((entry) => entry.sql.toUpperCase().includes("TASK_DST"))).toHaveLength(1);

        // Re-transfer preserves definitions and the resumed history.
        const again = await exportRestoredTransfer(destination, { rowsPerPart: 16 });
        const third = importRestoredTransfer({
          manifest: again.manifest,
          parts: again.parts,
          namespace: again.namespace,
          restoreId: "8".repeat(32),
          options: {
            clock: () => now,
            stage: stageConfig(),
            insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
          },
        });
        physical.attachAccount(third.h.account);
        try {
          const admin3 = await third.h.open("ADMIN");
          expect(await rows(third.h, admin3, "SHOW PIPES")).toHaveLength(1);
          expect(taskDefinition(third.db)).toBe(1);
          const inserted = journalEntries(third.db).filter((entry) => entry.type === "admit_insert");
          expect(inserted.filter((entry) => entry.sql.toUpperCase().includes("PIPE_DST"))).toHaveLength(1);
          expect(inserted.filter((entry) => entry.sql.toUpperCase().includes("TASK_DST"))).toHaveLength(1);
        } finally {
          third.close();
        }
      } finally {
        destination.close();
      }
    } finally {
      source.close();
    }
  });
});

describe("3B-04 fixture: ML model, AI ledger and external-send stop restore", () => {
  it("preserves ML dependencies/inference, AI usage and unsettled hold, sets destination budget 0 and excludes credentials", async () => {
    const physical = createPhysicalFixture();
    const sourceAi = fakeAi();
    const source = createRestorable({
      insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
      ai: {
        env: () => aiEnv("20", "fixture-ai-token"),
        adapterFactory: sourceAi.adapterFactory as never,
      },
    });
    physical.attachAccount(source.h.account);
    try {
      const { admin } = await standardSetup(source.h);
      await source.h.all(
        admin,
        `GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN;
         CREATE TABLE sales.raw.class_samples (f1 DOUBLE, f2 DOUBLE, label NUMBER(38,0));
         CREATE AI MODEL MY_AI MODEL_NAME = 'fixture-model' PURPOSES = (COMPLETE)`,
      );
      registerCreatedTable(physical, source.h.created as never, "class_samples");
      expect(
        (
          await withOp(
            source.h,
            admin,
            "INSERT INTO sales.raw.class_samples VALUES (1.0, 2.0, 0), (2.0, 1.0, 1)",
            uuid7(Date.now()),
          )
        ).status,
      ).toBe(200);

      const mlCreate = await source.h.sql(
        admin,
        "CREATE ML MODEL sales.raw.classifier TYPE = CLASSIFICATION AS SELECT f1, f2, label FROM sales.raw.class_samples",
      );
      expect(mlCreate.status, await mlCreate.clone().text()).toBe(200);
      const mlShowSource = JSON.stringify(
        await (await source.h.ok(admin, "SHOW ML MODELS IN SCHEMA sales.raw")).json(),
      );
      expect(mlShowSource).toContain("CLASSIFIER");
      const inferSql =
        "SELECT * FROM TABLE(CLASSIFICATION(sales.raw.classifier, '[1.0,2.0]'))";
      const inferSource = await source.h.sql(admin, inferSql);
      expect(inferSource.status, await inferSource.clone().text()).toBe(200);
      const inferSourceBytes = Buffer.from(await inferSource.arrayBuffer()).toString("hex");
      expect(inferSourceBytes.length).toBeGreaterThan(0);

      await source.h.all(admin, "ALTER ACCOUNT SET AI_ENABLED = TRUE");
      await source.h.all(admin, "ALTER ACCOUNT SET AI_DATA_SCOPE = 'MASKED_DATA'");
      const sourceSession = await sessionKey(admin);
      const ask = () => ({
        model: "MY_AI",
        purpose: "COMPLETE" as const,
        caller: "SQL" as const,
        text: "fixture input",
        deadlineMs: Date.now() + 10_000,
      });
      expect(await source.h.account.invokeAi(sourceSession, ask())).toBe("fixture reply");
      await expect(source.h.account.invokeAi(sourceSession, ask())).rejects.toMatchObject({
        code: "AI_UNAVAILABLE",
      });
      await expect(source.h.account.invokeAi(sourceSession, ask())).rejects.toMatchObject({
        code: "RESOURCE_LIMIT_EXCEEDED",
      });
      expect(sourceAi.state.sends).toBe(2);

      const ledgerSql =
        "SELECT attempt_id, state, reserved_micros, estimated_micros, input_tokens, output_tokens, error_code FROM ai_ledger ORDER BY attempt_id";
      const daySql =
        "SELECT utc_day, settled_micros, held_micros FROM ai_ledger_day ORDER BY utc_day";
      const sourceLedger = source.db.prepare(ledgerSql).all();
      const sourceDays = source.db.prepare(daySql).all();
      expect(sourceLedger.map((row) => (row as { state: string }).state).sort()).toEqual([
        "REJECTED",
        "SETTLEMENT_PENDING",
        "SUCCEEDED",
      ]);
      expect(sourceDays).toEqual([
        expect.objectContaining({ settled_micros: 5, held_micros: 10 }),
      ]);

      const exported = await exportRestoredTransfer(source, { rowsPerPart: 16 });
      expect(exported.manifest.schema).toBe(2);
      const exportedText = JSON.stringify(exported);
      expect(exportedText).not.toContain("fixture-ai-token");
      expect(exportedText).toContain("SETTLEMENT_PENDING");

      physical.remapUuids(
        (exported.manifest.physical as { uuids: Record<string, string> }).uuids,
      );
      const destinationAi = fakeAi();
      const destination = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "7".repeat(32),
        options: {
          insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
          ai: {
            // Restored deployment has no provider credential and a zero budget.
            env: () => aiEnv("0", undefined, false),
            adapterFactory: destinationAi.adapterFactory as never,
          },
        },
      });
      physical.attachAccount(destination.h.account);
      try {
        expect(destination.summary).toMatchObject({ accountSchema: 1, aiRows: 3, aiDays: 1 });
        expect(destination.db.prepare(ledgerSql).all()).toEqual(sourceLedger);
        expect(destination.db.prepare(daySql).all()).toEqual(sourceDays);

        const admin2 = await destination.h.open("ADMIN");
        await destination.h.all(
          admin2,
          "USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw",
        );
        const mlShowDestination = JSON.stringify(
          await (await destination.h.ok(admin2, "SHOW ML MODELS IN SCHEMA sales.raw")).json(),
        );
        expect(mlShowDestination).toContain("CLASSIFIER");
        const retrain = await destination.h.sql(
          admin2,
          "ALTER ML MODEL sales.raw.classifier RETRAIN",
        );
        expect(retrain.status, await retrain.clone().text()).toBe(200);
        const inferDestination = await destination.h.sql(admin2, inferSql);
        expect(inferDestination.status).toBe(200);
        expect(Buffer.from(await inferDestination.arrayBuffer()).toString("hex")).toBe(inferSourceBytes);

        expect(JSON.stringify(await (await destination.h.ok(admin2, "SHOW AI MODELS")).json()))
          .toContain("MY_AI");
        const destinationSession = await sessionKey(admin2);
        await expect(destination.h.account.invokeAi(destinationSession, ask())).rejects.toMatchObject({
          code: "RESOURCE_LIMIT_EXCEEDED",
        });
        // External send remained stopped: no adapter call was made.
        expect(destinationAi.state.sends).toBe(0);
        expect(destination.db.prepare(daySql).all()).toEqual(sourceDays);
        const destinationLedger = destination.db.prepare(ledgerSql).all() as {
          state: string;
        }[];
        expect(destinationLedger).toHaveLength(4);
        expect(destinationLedger.filter((row) => row.state === "SETTLEMENT_PENDING")).toHaveLength(1);

        // Re-transfer keeps the old unsettled row and the destination rejection.
        const again = await exportRestoredTransfer(destination, { rowsPerPart: 16 });
        expect(JSON.stringify(again)).not.toContain("fixture-ai-token");
        const third = importRestoredTransfer({
          manifest: again.manifest,
          parts: again.parts,
          namespace: again.namespace,
          restoreId: "6".repeat(32),
          options: {
            insert: physical as unknown as NonNullable<RestorableOptions["insert"]>,
            ai: {
              env: () => aiEnv("0", undefined, false),
              adapterFactory: destinationAi.adapterFactory as never,
            },
          },
        });
        physical.attachAccount(third.h.account);
        try {
          expect(third.db.prepare(daySql).all()).toEqual(sourceDays);
          expect(third.db.prepare(ledgerSql).all()).toHaveLength(4);
        } finally {
          third.close();
        }
      } finally {
        destination.close();
      }
      expect(journalDigest(source.db)).not.toBe("");
    } finally {
      source.close();
    }
  });
});

describe("3B-04 fixture: interruption, update failure and recovery", () => {
  it("rejects pending audit export, rolls back a failed import, rejects a failed update schema, resumes and re-transfers", async () => {
    const source = createRestorable();
    try {
      const { admin } = await standardSetup(source.h);
      await source.h.ok(admin, "CREATE ROLE interrupted_role");
      // Pending audit delivery blocks export until the queue drains.
      expect(() =>
        exportTransfer(source.storage, source.namespace, {
          confirmation: FIXTURE_STOP_CONFIRMATION,
          rowsPerPart: 16,
        }),
      ).toThrow(/audit pending/);
      await source.flushAudit();
      const exported = await exportRestoredTransfer(source, { rowsPerPart: 8 });
      const sourceDigest = journalDigest(source.db);

      // A failed split part checksum is rejected before touching a destination.
      const tampered = structuredClone(exported.parts);
      const tamperedRow = (tampered[0] as { rows: { entry: string }[] }).rows[0]!;
      tamperedRow.entry = tamperedRow.entry.replace("bootstrap", "bootstraP");
      expect(() => validateTransfer(exported.manifest, tampered)).toThrow(/checksum mismatch/);
      const badManifest = structuredClone(exported.manifest) as {
        stopPoint: { ledger: { count: number } };
      };
      badManifest.stopPoint.ledger.count += 1;
      expect(() => validateTransfer(badManifest, exported.parts)).toThrow(/stop point|ledger|manifest/);

      // Interrupted import at version 2: the transaction rolls back all rows
      // and the same transfer parts can be retried after removing the fault.
      const targetDb = new DatabaseSync(":memory:");
      const targetStorage = sqliteStorage(targetDb);
      const assembled = validateTransfer(exported.manifest, exported.parts);
      prepareEmptyDestination(targetStorage, assembled.backup);
      targetDb.exec(
        "CREATE TRIGGER fail_import BEFORE INSERT ON authz_log WHEN NEW.version = 2 " +
          "BEGIN SELECT RAISE(ABORT, 'injected transfer failure'); END",
      );
      expect(() =>
        importAccountParts(targetStorage, exported.namespace, exported.manifest, exported.parts),
      ).toThrow(/injected transfer failure/);
      for (const table of ["authz_log", "audit_sink"]) {
        expect(tableCountDb(targetDb, table)).toBe(0);
      }
      if (tableCountDb(targetDb, "sqlite_master", "WHERE name='account_checkpoint_segments'") > 0) {
        expect(tableCountDb(targetDb, "account_checkpoint_segments")).toBe(0);
      }
      expect(tableCountDb(targetDb, "sqlite_master", "WHERE name='account_restores'")).toBe(0);
      targetDb.exec("DROP TRIGGER fail_import");
      const stopPoint = exported.manifest.stopPoint as { ledger: { count: number } };
      importAccountParts(targetStorage, exported.namespace, exported.manifest, exported.parts);
      expect(destinationSummary(targetStorage)).toMatchObject({
        accountSchema: 1,
        logRows: stopPoint.ledger.count,
        firstVersion: 1,
        namespace: exported.namespace,
      });
      invalidateRestoredSessions(targetStorage, "2".repeat(32));
      const target = createRestorable({ db: targetDb, namespace: exported.namespace });
      try {
        expect((await target.h.sql(admin, "SELECT 1")).status).toBe(404);
        const admin2 = await target.h.open("ADMIN");
        expect((await target.h.ok(admin2, "SHOW ROLES LIKE 'INTERRUPTED_ROLE'")).status).toBe(200);
      } finally {
        target.close();
      }

      // A newer/partial update schema is rejected without changing the
      // destination; recovery uses a fresh destination with the same transfer.
      const updateDb = new DatabaseSync(":memory:");
      const updateStorage = sqliteStorage(updateDb);
      prepareEmptyDestination(updateStorage, assembled.backup);
      injectSql(updateDb, "UPDATE account_schema SET version = 2");
      expect(() =>
        importAccountParts(updateStorage, exported.namespace, exported.manifest, exported.parts),
      ).toThrow(/unsupported schema|incompatible account storage/);
      expect(tableCountDb(updateDb, "authz_log")).toBe(0);
      expect(tableCountDb(updateDb, "audit_sink")).toBe(0);
      expect(() => createRestorable({ db: updateDb })).toThrow(/incompatible/);
      updateDb.close();

      const resumed = importRestoredTransfer({
        manifest: exported.manifest,
        parts: exported.parts,
        namespace: exported.namespace,
        restoreId: "3".repeat(32),
      });
      try {
        const admin3 = await resumed.h.open("ADMIN");
        await resumed.h.ok(admin3, "CREATE ROLE after_resume_role");
        const headBefore = resumed.log.head();
        invalidateRestoredSessions(resumed.storage, "3".repeat(32));
        expect(resumed.log.head()).toBe(headBefore);
        invalidateRestoredSessions(resumed.storage, "4".repeat(32));
        expect(resumed.log.head()).toBe(headBefore + 1);
        expect((await resumed.h.sql(admin, "SELECT 1")).status).toBe(404);
        restartRestorable(resumed);
        expect(resumed.log.head()).toBe(headBefore + 1);

        const again = await exportRestoredTransfer(resumed, { rowsPerPart: 8 });
        const third = importRestoredTransfer({
          manifest: again.manifest,
          parts: again.parts,
          namespace: again.namespace,
          restoreId: "5".repeat(32),
        });
        try {
          const admin4 = await third.h.open("ADMIN");
          expect(await rows(third.h, admin4, "SHOW ROLES LIKE 'AFTER_RESUME_ROLE'")).toHaveLength(1);
          expect(await rows(third.h, admin4, "SHOW OPERATIONS")).not.toHaveLength(0);
        } finally {
          third.close();
        }
      } finally {
        resumed.close();
      }
      expect(journalDigest(source.db)).toBe(sourceDigest);
    } finally {
      source.close();
    }
  });
});

function tableCountDb(db: DatabaseSync, from: string, where = ""): number {
  return Number(
    (db.prepare(`SELECT COUNT(*) AS n FROM ${from} ${where}`).get() as { n: number }).n,
  );
}
