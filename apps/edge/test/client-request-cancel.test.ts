import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { getMigrations } from "better-auth/db/migration";
import { describe, expect, it } from "vitest";
import { AccountService, MemoryLog, type PhysicalTables } from "../src/account/service";
import { MemoryPatStore } from "../src/account/pat-store";
import { type AccountApi, createApp } from "../src/app";
import { externalIdOf, authIssuer, createAuth, mcpResource } from "../src/auth/auth";
import { newToken, sessionKey } from "../src/auth/token";
import type {
  InstanceGrant,
  PendingTable,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
  WarehouseRequest,
} from "../src/core/types";
import { CoreWasm, edgeError } from "../src/core/wasm";
import { createNodeEdge } from "../src/node/runtime";
import { type AccountPort, type EnginePort, WarehouseGate } from "../src/warehouse/gate";
import { type Outcome, capture, errorResponse, gateResponse } from "../src/wire";

const BASE_URL = "http://localhost:8799";
const AUTH_SECRET = "test-secret-test-secret-test-secret-0123";
const coreModule = new WebAssembly.Module(readFileSync(new URL("../wasm/core.wasm", import.meta.url)));
const bearer = (token: string) => ({ authorization: "Bearer " + token });

class HoldEngine implements EnginePort {
  readonly received: WarehouseRequest[] = [];
  readonly cancelled: string[] = [];
  private readonly running = new Set<string>();
  private readonly waiters = new Map<string, () => void>();

  async ensureRunning(size: string): Promise<void> {
    this.running.add(size);
  }

  async stop(size: string): Promise<void> {
    this.running.delete(size);
  }

  execute(size: string, request: WarehouseRequest): Promise<Response> {
    if (!this.running.has(size)) return Promise.resolve(errorResponse(edgeError("WAREHOUSE_SUSPENDED", "not running")));
    this.received.push(structuredClone(request));
    const queryId = request.query_id ?? "";
    return new Promise<Response>((resolve) => {
      const cancelled = () => resolve(Response.json({
        code: "QUERY_CANCELLED",
        sqlstate: "57014",
        message: "The statement was cancelled.",
        query_id: queryId,
      }, { status: 499 }));
      if (this.cancelled.includes(queryId)) {
        cancelled();
        return;
      }
      this.waiters.set(queryId, cancelled);
    });
  }

  async cancel(_size: string, queryId: string): Promise<void> {
    this.cancelled.push(queryId);
    this.waiters.get(queryId)?.();
    this.waiters.delete(queryId);
  }

  async checkMappingPins(): Promise<boolean> {
    return true;
  }
}

interface DeviceRow {
  origin: string;
  scope: string;
  auth_user: string;
  user_id: string;
  identity_hash: string;
  expires_at: number;
}

interface ActiveAi {
  queryId: string;
  userId: string;
  warehouseId: string;
  tag: string;
  abort: AbortController;
}

interface IssuedPat {
  token: string;
  id: string;
  role: string;
}

async function createWorld() {
  const db = new DatabaseSync(":memory:");
  const auth = createAuth({ database: db, baseURL: BASE_URL, secret: AUTH_SECRET, allowSignUp: true });
  const { compileMigrations } = await getMigrations(auth.options);
  db.exec(await compileMigrations());

  const log = new MemoryLog();
  const patStore = new MemoryPatStore();
  const created: PendingTable[] = [];
  const engines = new Map<string, HoldEngine>();
  const gates = new Map<string, WarehouseGate>();
  const devices = new Map<string, DeviceRow>();
  let account!: AccountService;

  const physical: PhysicalTables = {
    findCreated: async (_warehouse, pending) => created.some((table) =>
      table.operation === pending.operation && table.physical === pending.physical &&
      table.namespace === pending.namespace)
      ? { table_uuid: pending.operation, schema_id: 0 }
      : null,
    create: async (_warehouse, pending) => {
      created.push(pending);
      return 0;
    },
    alterColumns: async (_warehouse, pending) => ({
      table_uuid: pending.physical,
      schema_id: (pending.expected_schema_id ?? 0) + 1,
      added_field_id: pending.change.kind === "add" ? 1001 : null,
      base_schema_id: pending.expected_schema_id ?? 0,
    }),
  };

  const link = (): AccountPort => ({
    sync: async (after: number, limit: number): Promise<SyncPage> => account.sync(after, limit),
    warehouse: async (id: string): Promise<WarehouseInfo | null> => account.warehouse(id),
    warehouseEvent: async (id: string, event: WarehouseReport, gate: string): Promise<WarehouseInfo> =>
      account.warehouseEvent(id, event, gate),
    instanceStart: async (instance: string, size: string, replaces?: string): Promise<InstanceGrant> =>
      account.instanceStart(instance, size, replaces),
    instanceStop: async (instance: string): Promise<void> => { account.instanceStop(instance); },
    gateInstanceStop: async (gate: string, size: string): Promise<void> => { account.gateInstanceStop(gate, size); },
    instanceRenew: async (): Promise<InstanceGrant> => account.instanceRenew(),
    storageAdded: async (bytes: number): Promise<void> => { account.storageAdded(bytes); },
  });

  const warehouseId = (nameOrId: string): string => {
    if (/^[0-9a-f]{32}$/.test(nameOrId)) return nameOrId;
    const id = account.warehouseId(nameOrId);
    if (id === null) throw new Error(`unknown warehouse ${nameOrId}`);
    return id;
  };

  const gateFor = (nameOrId: string): WarehouseGate => {
    const id = warehouseId(nameOrId);
    let gate = gates.get(id);
    if (gate === undefined) {
      let engine = engines.get(id);
      if (engine === undefined) {
        engine = new HoldEngine();
        engines.set(id, engine);
      }
      gate = new WarehouseGate(coreModule, id, link(), engine, {
        maxConcurrent: 4,
        pageSize: 500,
        syncTimeoutMs: 200,
      });
      gates.set(id, gate);
    }
    return gate;
  };

  const accountApi: AccountApi = {
    beginAudit: async (): Promise<Outcome<null>> => ({ ok: null }),
    audit: async (): Promise<Outcome<null>> => ({ ok: null }),
    openSession: (session, user) => capture(() => account.openSession(session, user)),
    devCreateUser: (session, user) => capture(() => {
      account.devCreateUser(session, user);
      return null;
    }),
    queryTargets: (session, actor, cancel) => capture(() => account.queryTargets(session, actor, cancel)),
    ownsSession: (session, id, userId) => capture(() => account.ownsSession(session, id, userId)),
    patCreate: (session, request) => capture(() => account.patCreate(session, request)),
    patAccess: (hash) => capture(() => account.patAccess(hash)),
    patRevoke: (session, id) => capture(() => account.patRevoke(session, id)),
    workbenchSession: (session) => capture(() => account.workbenchSession(session)),
    sessionInfo: (session) => capture(() => account.sessionInfo(session)),
    upload: () => capture(() => { throw edgeError("FEATURE_NOT_SUPPORTED", "Uploads are not used in this test."); }),
    execute: (session, sql, allowed, operationId, actor, queryId, expectedVersion, caller, deadlineMs) =>
      capture(() => account.execute(session, sql, allowed, operationId, actor, queryId, expectedVersion, caller, deadlineMs)),
    login: (session, id, name) => capture(() => account.login(session, id, name)),
    completeSetup: (name, id, credential) => capture(() => account.completeSetup(name, id, credential)),
    ping: async (): Promise<Outcome<null>> => ({ ok: null }),
  };

  account = new AccountService(
    coreModule,
    log,
    physical,
    {
      account: "ACME",
      adminUser: "ADMIN",
      issuer: authIssuer(BASE_URL),
      setupCredential: false,
      pats: patStore,
    },
  );

  const app = createApp(() => ({
    core: new CoreWasm(coreModule),
    account: accountApi,
    deviceDB: async (sql, ...args) => {
      if (!sql.includes("FROM cli_device WHERE token_hash=?")) return null;
      const [hash, origin, now] = args;
      const row = devices.get(String(hash));
      if (row === undefined || row.origin !== origin || row.expires_at <= Number(now)) return null;
      return {
        scope: row.scope,
        auth_user: row.auth_user,
        user_id: row.user_id,
        identity_hash: row.identity_hash,
      };
    },
    activeQueries: async (warehouse, user, operate, cancel) =>
      gateFor(warehouse).activeQueries(user, operate, cancel),
    warehouse: async (name, session, sql, options) => {
      try {
        if (options?.probe !== undefined) {
          return Response.json({ version: await gateFor(name).probe(session, sql, options.probe === "with") });
        }
        return gateResponse(await gateFor(name).submit(
          session, sql, options?.redirected === true, options?.allowed, options?.actor,
          undefined, options?.pageRows, options?.deadlineMs,
        ));
      } catch (e) {
        return errorResponse(e);
      }
    },
    auth,
    resource: mcpResource(BASE_URL),
    allowDevSessions: false,
    accountLookupTimeoutMs: 200,
  }));

  const adminToken = newToken();
  const adminSession = await sessionKey(adminToken);
  account.openSession(adminSession, "ADMIN");
  const aliceToken = newToken();
  const aliceSession = await sessionKey(aliceToken);

  const world = {
    app,
    account,
    db,
    auth,
    devices,
    adminToken,
    aliceToken,
    aliceSession,
    engineFor: (nameOrId: string): HoldEngine => {
      gateFor(nameOrId);
      return engines.get(warehouseId(nameOrId))!;
    },
    warehouseId,
    sql: (token: string, sql: string) => Promise.resolve(app.request(BASE_URL + "/v1/sql", {
      method: "POST",
      headers: bearer(token),
      body: JSON.stringify({ sql }),
    })),
    sqlBody: (token: string, body: Record<string, unknown>) => Promise.resolve(app.request(BASE_URL + "/v1/sql", {
      method: "POST",
      headers: bearer(token),
      body: JSON.stringify(body),
    })),
    active: (token: string) => Promise.resolve(app.request(BASE_URL + "/v1/queries/active", {
      headers: bearer(token),
    })),
    async ok(token: string, sql: string): Promise<Response> {
      const res = await this.sql(token, sql);
      if (res.status !== 200) throw new Error(`${sql}: ${res.status} ${await res.clone().text()}`);
      return res;
    },
    async all(token: string, script: string): Promise<void> {
      for (const s of script.split(";").map((x) => x.trim()).filter((x) => x !== "")) await this.ok(token, s);
    },
    async activeJson(token: string): Promise<{ queries: Record<string, unknown>[] }> {
      const res = await this.active(token);
      expect(res.status, await res.clone().text()).toBe(200);
      return await res.json() as { queries: Record<string, unknown>[] };
    },
    async issuePat(token: string, role: string): Promise<IssuedPat> {
      const res = await app.request(BASE_URL + "/v1/pats", {
        method: "POST",
        headers: { ...bearer(token), "content-type": "application/json" },
        body: JSON.stringify({ role, expires_at: Date.now() + 60_000, purpose: "read" }),
      });
      expect(res.status, await res.clone().text()).toBe(201);
      const body = await res.json() as { token: string; id: string; role: string };
      return { token: body.token, id: body.id, role: body.role };
    },
    async issueDevice(admin: string, name: string, scope: string): Promise<{
      token: string; hash: string; userId: string;
    }> {
      const email = `${name.toLowerCase()}@example.com`;
      const { user } = await auth.api.signUpEmail({
        body: { name, email, password: "correct horse battery staple" },
      });
      const id = await externalIdOf(auth, user.id);
      const token = "lhc." + newToken();
      const hash = await sessionKey(token);
      const key = "cli:" + hash;
      let login = account.login(key, id, null);
      if (login.kind === "registration") {
        await world.ok(admin, `CREATE USER ${name} FROM REGISTRATION '${login.registration.replaceAll("'", "''")}'`);
        login = account.login(key, id, null);
      }
      if (login.kind !== "session" || typeof login.session.user_id !== "string") {
        throw new Error("device session was not created");
      }
      devices.set(hash, {
        origin: new URL(BASE_URL).origin,
        scope,
        auth_user: user.id,
        user_id: login.session.user_id,
        identity_hash: await sessionKey(JSON.stringify([id.issuer, id.subject])),
        expires_at: Date.now() + 60_000,
      });
      return { token, hash, userId: login.session.user_id };
    },
    async standardSetup(): Promise<void> {
      await world.all(adminToken, `
        USE ROLE ACCOUNTADMIN;
        CREATE WAREHOUSE wh;
        CREATE WAREHOUSE wh2;
        USE WAREHOUSE wh;
        CREATE DATABASE sales;
        CREATE SCHEMA raw;
        CREATE TABLE orders (id NUMBER, region VARCHAR, email VARCHAR);
        CREATE TABLE regions (region VARCHAR, role_name VARCHAR);
        CREATE ROLE analyst;
        GRANT USAGE ON WAREHOUSE wh TO ROLE analyst;
        GRANT USAGE ON WAREHOUSE wh2 TO ROLE analyst;
        GRANT USAGE ON DATABASE sales TO ROLE analyst;
        GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst;
        GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst
      `);
      account.devCreateUser(adminSession, { name: "ALICE", subject: "alice", noSecondaryRoles: true });
      await world.ok(adminToken, "GRANT ROLE analyst TO USER alice");
      account.openSession(aliceSession, "ALICE");
      await world.all(aliceToken, "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw");
    },
    async startSlow(
      token: string,
      sql: string,
      clientRequestId?: string,
    ): Promise<{ running: Promise<Response>; queryId: string; request: WarehouseRequest; index: number }> {
      const engine = world.engineFor("WH");
      const index = engine.received.length;
      const body: Record<string, unknown> = { sql, ...(clientRequestId === undefined ? {} : { client_request_id: clientRequestId }) };
      const running = world.sqlBody(token, body);
      const started = Date.now();
      while (engine.received.length <= index) {
        if (Date.now() - started > 2000) throw new Error("statement did not reach the engine");
        await new Promise((resolve) => setTimeout(resolve, 5));
      }
      const request = engine.received[index]!;
      return { running, queryId: request.query_id!, request, index };
    },
    async cancel(token: string, queryId: string): Promise<Response> {
      return world.sqlBody(token, { sql: `SELECT SYSTEM$CANCEL_QUERY('${queryId}')` });
    },
  };

  // Wait for the world's account state to exist after bootstrap.
  account.sessionInfo(adminSession);
  return world;
}

async function codeOf(res: Response): Promise<string | undefined> {
  return ((await res.json()) as { code?: string }).code;
}

describe("client_request_id とクエリキャンセルの統合契約", () => {
  it("UUIDv4を検証し、QUERY_TAG・クエリIDを変えずにactiveへ添付し、通常ログインの互換を保つ", async () => {
    const w = await createWorld();
    await w.standardSetup();
    const engine = w.engineFor("WH");

    for (const invalid of [
      crypto.randomUUID().toUpperCase(),
      "00000000-0000-1000-8000-000000000000",
      "00000000-0000-4000-c000-000000000000",
      42,
      "",
    ]) {
      const res = await w.sqlBody(w.adminToken, { sql: "SELECT 1", client_request_id: invalid });
      expect(res.status).toBe(400);
      expect(((await res.json()) as { error?: string }).error).toContain("client_request_id");
    }
    expect(engine.received).toHaveLength(0);

    await w.ok(w.adminToken, "ALTER SESSION SET QUERY_TAG = 'keep-user-tag'");
    const clientRequestId = crypto.randomUUID();
    const started = await w.startSlow(w.adminToken, "SELECT id FROM orders", clientRequestId);
    expect(started.request.query_id).not.toBe(clientRequestId);
    expect(started.request.query_tag).toBe("keep-user-tag");

    const activeBody = await w.activeJson(w.adminToken);
    const entry = activeBody.queries.find((query) => query.query_id === started.queryId);
    expect(entry).toEqual({
      query_id: started.queryId,
      query_tag: "keep-user-tag",
      warehouse_id: w.warehouseId("WH"),
      client_request_id: clientRequestId,
    });
    const activeRaw = JSON.stringify(activeBody);
    expect(activeRaw).not.toContain(w.adminToken);
    expect(activeRaw).not.toContain(await sessionKey(w.adminToken));

    const cancelled = await w.cancel(w.adminToken, started.queryId);
    expect(cancelled.status).toBe(200);
    expect(((await cancelled.json()) as { rows: unknown[][] }).rows).toEqual([[started.queryId]]);
    const cancelRaw = JSON.stringify(await w.activeJson(w.adminToken));
    expect(cancelRaw).not.toContain(await sessionKey(w.adminToken));
    const done = await started.running;
    expect(done.status).toBe(499);
    expect(await codeOf(done)).toBe("QUERY_CANCELLED");
    expect(done.headers.get("x-shirokuma-query-id")).toBe(started.queryId);

    // 照合補助IDのない従来の文も、通常ログインでは従来どおり照会・中止できる。
    const legacy = await w.startSlow(w.adminToken, "SELECT region FROM regions");
    const legacyActive = await w.activeJson(w.adminToken);
    const legacyEntry = legacyActive.queries.find((query) => query.query_id === legacy.queryId);
    expect(legacyEntry).toBeDefined();
    expect(Object.hasOwn(legacyEntry!, "client_request_id")).toBe(false);
    const legacyCancelled = await w.sqlBody(w.adminToken, {
      sql: `SELECT SYSTEM$CANCEL_QUERY('${legacy.queryId}')`,
      client_request_id: crypto.randomUUID(),
    });
    expect(legacyCancelled.status).toBe(200);
    expect(((await legacyCancelled.json()) as { rows: unknown[][] }).rows).toEqual([[legacy.queryId]]);
    const legacyDone = await legacy.running;
    expect(legacyDone.status).toBe(499);
    expect(await codeOf(legacyDone)).toBe("QUERY_CANCELLED");
  });

  it("PAT は自セッションの client_request_id 付き通常SQLだけを照会・中止し、他セッション・他ユーザー・AIを触れない", async () => {
    const w = await createWorld();
    await w.standardSetup();
    const engine = w.engineFor("WH");
    const patA = await w.issuePat(w.aliceToken, "analyst");
    const patB = await w.issuePat(w.aliceToken, "analyst");
    await w.all(patA.token, "USE WAREHOUSE wh; USE SCHEMA sales.raw");
    await w.all(patB.token, "USE WAREHOUSE wh; USE SCHEMA sales.raw");

    const aliceClientId = crypto.randomUUID();
    const alice = await w.startSlow(w.aliceToken, "SELECT id FROM orders", aliceClientId);
    const patClientId = crypto.randomUUID();
    const own = await w.startSlow(patA.token, "SELECT id FROM orders", patClientId);
    const patBClientId = crypto.randomUUID();
    const otherPat = await w.startSlow(patB.token, "SELECT id FROM orders", patBClientId);
    expect(own.request.query_tag).not.toBe(patClientId);
    expect(own.request.query_id).not.toBe(patClientId);

    const aliceUserId = w.account.sessionInfo(w.aliceSession).user_id!;
    const aiQueryId = crypto.randomUUID();
    const aiAbort = new AbortController();
    const activeAi = (w.account as unknown as { activeAiQueries: Map<string, ActiveAi> }).activeAiQueries;
    activeAi.set(aiQueryId.toLowerCase(), {
      queryId: aiQueryId,
      userId: aliceUserId,
      warehouseId: w.warehouseId("WH"),
      tag: "ai-tag",
      abort: aiAbort,
    });

    const listed = await w.activeJson(patA.token);
    expect(listed.queries).toEqual([{
      query_id: own.queryId,
      query_tag: "",
      warehouse_id: w.warehouseId("WH"),
      client_request_id: patClientId,
    }]);
    expect(listed.queries.some((query) => query.query_id === alice.queryId || query.query_id === otherPat.queryId ||
      query.query_id === aiQueryId)).toBe(false);
    const listedRaw = JSON.stringify(listed);
    for (const secret of [
      patA.token, patB.token, await sessionKey(patA.token), await sessionKey(patB.token),
      `pat:${patA.id}`, `pat:${patB.id}`, w.aliceToken, w.aliceSession,
    ]) expect(listedRaw).not.toContain(secret);
    expect(aiAbort.signal.aborted).toBe(false);

    // 他セッション・他ユーザー・AI の query_id を直接指定しても止められない。
    for (const queryId of [alice.queryId, otherPat.queryId, aiQueryId]) {
      const denied = await w.cancel(patA.token, queryId);
      expect(denied.status).toBe(404);
      expect(await codeOf(denied)).toBe("OBJECT_NOT_FOUND");
      expect(engine.cancelled).not.toContain(queryId);
    }
    expect(aiAbort.signal.aborted).toBe(false);

    // 別 PAT セッション自身の文は、そのセッションだけが中止できる。
    const cancelledB = await w.cancel(patB.token, otherPat.queryId);
    expect(cancelledB.status).toBe(200);
    expect(((await cancelledB.json()) as { rows: unknown[][] }).rows).toEqual([[otherPat.queryId]]);
    const doneB = await otherPat.running;
    expect(doneB.status).toBe(499);
    expect(await codeOf(doneB)).toBe("QUERY_CANCELLED");

    const cancelledA = await w.cancel(patA.token, own.queryId);
    expect(cancelledA.status).toBe(200);
    expect(((await cancelledA.json()) as { rows: unknown[][] }).rows).toEqual([[own.queryId]]);
    const doneA = await own.running;
    expect(doneA.status).toBe(499);
    expect(await codeOf(doneA)).toBe("QUERY_CANCELLED");

    // client_request_id のない同じセッションの通常SQLは限定スコープで中止できない。
    const withoutId = await w.startSlow(patA.token, "SELECT id FROM orders");
    const listedWithout = await w.activeJson(patA.token);
    expect(listedWithout.queries.some((query) => query.query_id === withoutId.queryId)).toBe(false);
    const deniedNoId = await w.cancel(patA.token, withoutId.queryId);
    expect(deniedNoId.status).toBe(404);
    expect(await codeOf(deniedNoId)).toBe("OBJECT_NOT_FOUND");
    expect(engine.cancelled).not.toContain(withoutId.queryId);

    // 後始末: 残した通常ログインの文は管理者が中止する。
    for (const pending of [alice, withoutId]) {
      const cleaned = await w.cancel(w.adminToken, pending.queryId);
      expect(cleaned.status).toBe(200);
      const done = await pending.running;
      expect(done.status).toBe(499);
      expect(await codeOf(done)).toBe("QUERY_CANCELLED");
    }
  });

  it("デバイス sql:read は自セッションの対象だけを扱い、admin+read と通常ログインの権限は弱めない", async () => {
    const w = await createWorld();
    await w.standardSetup();
    const engine = w.engineFor("WH");

    const device = await w.issueDevice(w.adminToken, "DEVICE", "sql:read");
    await w.ok(w.adminToken, "GRANT ROLE analyst TO USER DEVICE");
    await w.all(device.token, "USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw");

    const alice = await w.startSlow(w.aliceToken, "SELECT id FROM orders", crypto.randomUUID());
    const adminQuery = await w.startSlow(w.adminToken, "SELECT region FROM regions", crypto.randomUUID());
    const deviceClientId = crypto.randomUUID();
    const own = await w.startSlow(device.token, "SELECT id FROM orders", deviceClientId);

    const listed = await w.activeJson(device.token);
    expect(listed.queries).toEqual([{
      query_id: own.queryId,
      query_tag: "",
      warehouse_id: w.warehouseId("WH"),
      client_request_id: deviceClientId,
    }]);
    const listedRaw = JSON.stringify(listed);
    for (const secret of [
      device.token, device.hash, "cli:" + device.hash, w.aliceToken, w.adminToken,
      await sessionKey(device.token), await sessionKey(w.adminToken),
    ]) expect(listedRaw).not.toContain(secret);

    for (const queryId of [alice.queryId, adminQuery.queryId]) {
      const denied = await w.cancel(device.token, queryId);
      expect(denied.status).toBe(404);
      expect(await codeOf(denied)).toBe("OBJECT_NOT_FOUND");
      expect(engine.cancelled).not.toContain(queryId);
    }

    const cancelled = await w.cancel(device.token, own.queryId);
    expect(cancelled.status).toBe(200);
    expect(((await cancelled.json()) as { rows: unknown[][] }).rows).toEqual([[own.queryId]]);
    const done = await own.running;
    expect(done.status).toBe(499);
    expect(await codeOf(done)).toBe("QUERY_CANCELLED");

    // 書き込み専用スコープは従来どおり管理権限なしで拒否する。
    const writer = await w.issueDevice(w.adminToken, "WRITER", "sql:write");
    const deniedWriter = await w.cancel(writer.token, adminQuery.queryId);
    expect(deniedWriter.status).toBe(403);
    expect(await codeOf(deniedWriter)).toBe("INSUFFICIENT_PRIVILEGES");
    expect(engine.cancelled).not.toContain(adminQuery.queryId);

    // デバイスの sql:read+sql:admin は従来どおり他利用者の文も中止できる。
    const adminRead = await w.issueDevice(w.adminToken, "ADMINREAD", "sql:read sql:admin");
    await w.ok(w.adminToken, "GRANT ROLE ACCOUNTADMIN TO USER ADMINREAD");
    await w.all(adminRead.token, "USE ROLE ACCOUNTADMIN");
    const broadListed = await w.activeJson(adminRead.token);
    expect(broadListed.queries.map((query) => query.query_id)).toContain(alice.queryId);
    const broadCancel = await w.cancel(adminRead.token, alice.queryId);
    expect(broadCancel.status).toBe(200);
    expect(((await broadCancel.json()) as { rows: unknown[][] }).rows).toEqual([[alice.queryId]]);
    const doneAlice = await alice.running;
    expect(doneAlice.status).toBe(499);
    expect(await codeOf(doneAlice)).toBe("QUERY_CANCELLED");

    // 後始末: 管理者の文は通常ログインの管理者が中止する。
    const cleaned = await w.cancel(w.adminToken, adminQuery.queryId);
    expect(cleaned.status).toBe(200);
    const doneAdmin = await adminQuery.running;
    expect(doneAdmin.status).toBe(499);
    expect(await codeOf(doneAdmin)).toBe("QUERY_CANCELLED");
  });

  it("Native でも client_request_id 付き通常SQLが通り、限定スコープの active と中断が同じ契約で動く", async () => {
    const tempDir = mkdtempSync(join(fileURLToPath(new URL("./", import.meta.url)), ".cancel-native-"));
    const pending = new Map<string, ServerResponse>();
    const requests: WarehouseRequest[] = [];
    const cancelled: string[] = [];
    let edge: ReturnType<typeof createNodeEdge> | undefined;
    let server: ReturnType<typeof createServer> | undefined;
    try {
      // 一時コピーには migrations がないため、Better Auth のスキーマをその場で生成する。
      const schemaDb = new DatabaseSync(":memory:");
      const schemaAuth = createAuth({
        database: schemaDb,
        baseURL: "http://localhost:8798",
        secret: "node-test-secret-node-test-secret-0123",
        allowSignUp: true,
      });
      const { compileMigrations } = await getMigrations(schemaAuth.options);
      writeFileSync(join(tempDir, "0001_better_auth.sql"), await compileMigrations());
      writeFileSync(
        join(tempDir, "0002_cli_device.sql"),
        "CREATE TABLE IF NOT EXISTS cli_device (token_hash TEXT PRIMARY KEY);",
      );
      schemaDb.close();

      // 実エンジンは起動しない。通常SQLを保留し、中断要求で 499 を返すだけのローカル偽エンジン。
      server = createServer((req, res) => {
        const url = new URL(req.url ?? "/", "http://127.0.0.1");
        if (req.method === "GET" && url.pathname === "/healthz") {
          res.writeHead(200, { "content-type": "application/json" });
          res.end("{}");
          return;
        }
        if (req.method === "POST" && url.pathname === "/v1/statements") {
          let raw = "";
          req.setEncoding("utf8");
          req.on("data", (chunk: string) => { raw += chunk; });
          req.on("end", () => {
            const request = JSON.parse(raw) as WarehouseRequest;
            requests.push(request);
            pending.set(request.query_id ?? "", res);
          });
          return;
        }
        const cancel = url.pathname.match(/^\/v1\/statements\/([^/]+)\/cancel$/);
        if (req.method === "POST" && cancel !== null) {
          const queryId = decodeURIComponent(cancel[1]!);
          cancelled.push(queryId);
          const held = pending.get(queryId);
          if (held !== undefined) {
            pending.delete(queryId);
            held.writeHead(499, { "content-type": "application/json" });
            held.end(JSON.stringify({
              code: "QUERY_CANCELLED",
              sqlstate: "57014",
              message: "The statement was cancelled.",
            }));
          }
          res.writeHead(held === undefined ? 409 : 200, { "content-type": "application/json" });
          res.end("{}");
          return;
        }
        res.writeHead(404);
        res.end();
      });
      await new Promise<void>((resolve) => server!.listen(0, "127.0.0.1", resolve));
      const engineUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;

      edge = createNodeEdge({
        dataDir: ":memory:",
        coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
        authMigrationPath: join(tempDir, "0001_better_auth.sql"),
        engineUrl,
        publicUrl: "http://localhost:8798",
        secret: "node-test-secret-node-test-secret-0123",
        allowSignUp: true,
        allowDevSessions: true,
        firstAdmin: "dev",
        accountName: "ACME",
        adminUser: "ADMIN",
      });
      const app = edge.app;
      const post = (path: string, body: unknown, token?: string) => Promise.resolve(app.request(
        `http://localhost:8798${path}`,
        {
          method: "POST",
          headers: { "content-type": "application/json", ...(token === undefined ? {} : bearer(token)) },
          body: JSON.stringify(body),
        },
      ));
      const sql = (token: string, body: Record<string, unknown>) => post("/v1/sql", body, token);
      const okSql = async (token: string, statement: string): Promise<Response> => {
        const res = await sql(token, { sql: statement });
        if (res.status !== 200) throw new Error(`${statement}: ${res.status} ${await res.clone().text()}`);
        return res;
      };
      const open = async (path: string, body: unknown, token?: string): Promise<{ token: string; id: string }> => {
        const res = await post(path, body, token);
        expect(res.status, await res.clone().text()).toBe(201);
        return await res.json() as { token: string; id: string };
      };
      const waitRequests = async (count: number): Promise<void> => {
        const until = Date.now() + 2000;
        while (requests.length < count) {
          if (Date.now() > until) throw new Error("native statement did not reach the engine");
          await new Promise((resolve) => setTimeout(resolve, 5));
        }
      };
      const active = async (token: string): Promise<{ queries: Record<string, unknown>[] }> => {
        const res = await app.request("http://localhost:8798/v1/queries/active", { headers: bearer(token) });
        expect(res.status, await res.clone().text()).toBe(200);
        return await res.json() as { queries: Record<string, unknown>[] };
      };

      const admin = (await open("/v1/sessions", { user: "ADMIN" })).token;
      for (const statement of [
        "USE ROLE ACCOUNTADMIN",
        "CREATE WAREHOUSE wh",
        "USE WAREHOUSE wh",
        "CREATE DATABASE sales",
        "CREATE SCHEMA raw",
        "CREATE ROLE analyst",
        "GRANT USAGE ON WAREHOUSE wh TO ROLE analyst",
      ]) await okSql(admin, statement);
      expect((await post("/v1/dev/users", { name: "ALICE", subject: "alice", no_secondary_roles: true }, admin)).status).toBe(201);
      await okSql(admin, "GRANT ROLE analyst TO USER alice");
      const alice = (await open("/v1/sessions", { user: "ALICE" })).token;
      await okSql(alice, "USE ROLE analyst");
      await okSql(alice, "USE WAREHOUSE wh");
      const issued = await open("/v1/pats", {
        role: "analyst", expires_at: Date.now() + 60_000, purpose: "read",
      }, alice);
      const pat = issued.token;
      await okSql(pat, "USE WAREHOUSE wh");

      const adminClientId = crypto.randomUUID();
      const adminSlow = sql(admin, { sql: "SELECT 1", client_request_id: adminClientId });
      await waitRequests(1);
      const adminRequest = requests[0]!;
      expect(adminRequest.query_id).not.toBe(adminClientId);
      const adminList = await active(admin);
      expect(adminList.queries.find((query) => query.query_id === adminRequest.query_id)).toEqual({
        query_id: adminRequest.query_id,
        query_tag: "",
        warehouse_id: edge.account.warehouseId("WH"),
        client_request_id: adminClientId,
      });

      const patClientId = crypto.randomUUID();
      const patSlow = sql(pat, { sql: "SELECT 1", client_request_id: patClientId });
      await waitRequests(2);
      const patRequest = requests[1]!;
      expect(patRequest.query_id).not.toBe(patClientId);
      const patList = await active(pat);
      expect(patList.queries).toEqual([{
        query_id: patRequest.query_id,
        query_tag: "",
        warehouse_id: edge.account.warehouseId("WH"),
        client_request_id: patClientId,
      }]);
      const patRaw = JSON.stringify(patList);
      expect(patRaw).not.toContain(pat);
      expect(patRaw).not.toContain(await sessionKey(pat));

      // 他セッションの通常SQLは限定スコープの PAT から見えず、中止もできない。
      const denied = await sql(pat, { sql: `SELECT SYSTEM$CANCEL_QUERY('${adminRequest.query_id}')` });
      expect(denied.status).toBe(404);
      expect(await codeOf(denied)).toBe("OBJECT_NOT_FOUND");
      expect(cancelled).not.toContain(adminRequest.query_id);

      const patCancelled = await sql(pat, { sql: `SELECT SYSTEM$CANCEL_QUERY('${patRequest.query_id}')` });
      expect(patCancelled.status).toBe(200);
      expect(((await patCancelled.json()) as { rows: unknown[][] }).rows).toEqual([[patRequest.query_id]]);
      const patDone = await patSlow;
      expect(patDone.status).toBe(499);
      expect(await codeOf(patDone)).toBe("QUERY_CANCELLED");

      const adminCancelled = await sql(admin, { sql: `SELECT SYSTEM$CANCEL_QUERY('${adminRequest.query_id}')` });
      expect(adminCancelled.status).toBe(200);
      expect(((await adminCancelled.json()) as { rows: unknown[][] }).rows).toEqual([[adminRequest.query_id]]);
      const adminDone = await adminSlow;
      expect(adminDone.status).toBe(499);
      expect(await codeOf(adminDone)).toBe("QUERY_CANCELLED");
    } finally {
      edge?.close();
      for (const held of pending.values()) {
        try {
          held.destroy();
        } catch {
          // 接続が既に閉じている。
        }
      }
      pending.clear();
      if (server !== undefined) {
        server.closeAllConnections();
        await new Promise<void>((resolve) => server!.close(() => resolve()));
      }
      rmSync(tempDir, { recursive: true, force: true });
    }
  });
});
