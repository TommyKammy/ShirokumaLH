import { describe, expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { sessionKey } from "../src/auth/token";
import type { InsertEngineRequest, InsertExecution } from "../src/core/types";
import { CoreFailure, uuid7 } from "../src/core/wasm";
import { deferred, errorCode, Harness, standardSetup } from "./harness";

const TABLE_UUID = "00000000-0000-4000-8000-000000000001";

function withOp(h: Harness, token: string, sql: string, operation_id: string) {
  return h.app.request("/v1/sql", {
    method: "POST",
    headers: { authorization: `Bearer ${token}` },
    body: JSON.stringify({ sql, operation_id }),
  });
}

async function eventually(cond: () => boolean | Promise<boolean>, ms = 3_000): Promise<void> {
  const until = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > until) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 5));
  }
}

function wapMock() {
  let tableUuid = TABLE_UUID;
  let columns = ["ID", "REGION", "EMAIL"];
  let mainSnapshot: number | null = null;
  let candidateSnapshot: number | null = null;
  let branch: string | null = null;
  let nextSnapshot = 100;
  let auditRows = 3;
  let failPrepare = false;
  let sendUnknown = false;
  let sendKindOverride: string | null = null;
  let sendError: unknown = null;
  let reconcileError: unknown = null;
  let reconcileInvalid = false;
  let prepareHold: Promise<void> | null = null;
  let auditHold: Promise<void> | null = null;
  let hold: { stage: string; promise: Promise<void> } | null = null;
  let pendingWrite: { snapshot: number } | null = null;
  let pendingPublish: { candidate: number; snapshot: number; timestamp_ms: number } | null = null;
  let lastPublished: { candidate: number; snapshot: number; timestamp_ms: number } | null = null;
  let pendingDiscard: { candidate: number } | null = null;
  let lastDiscarded: { candidate: number } | null = null;
  const requests: InsertEngineRequest[] = [];
  const warehouses: string[] = [];
  const sendKinds: string[] = [];
  const preparedBodies: { operation: string; stage: string; body: string }[] = [];
  const executions: { stage: string; queryId: string; queuedMs: number; ranMs: number; deadlineMs: number | undefined }[] = [];
  const usage = new Map<string, { queueUsedMs?: number; runUsedMs?: number }>();

  const prefixes = (operation: string) => [
    `fixture/data/${operation.replaceAll("-", "")}`,
    `fixture/metadata/${operation.replaceAll("-", "")}`,
  ];

  const insertStep = async (warehouse: string, request: InsertEngineRequest): Promise<string> => {
    requests.push(request);
    warehouses.push(warehouse);
    if (hold !== null && hold.stage === request.stage) await hold.promise;
    switch (request.stage) {
      case "inspect":
        return JSON.stringify({
          namespace: request.namespace,
          table: request.table,
          table_uuid: tableUuid,
          schema_id: 0,
          snapshot_id: mainSnapshot === null ? null : String(mainSnapshot),
          prefixes: prefixes(request.operation),
        });
      case "prepare_wap_write": {
        if (prepareHold) await prepareHold;
        if (failPrepare) {
          throw new CoreFailure({
            code: "CATALOG_VERSION_CHANGED",
            sqlstate: "40001",
            status: 409,
            message: "injected prepare failure",
          });
        }
        const snapshot = ++nextSnapshot;
        pendingWrite = { snapshot };
        const base = request.pin.snapshot_id === null ? null : Number(request.pin.snapshot_id);
        const key = `shirokuma.op.${request.operation.replaceAll("-", "")}.0`;
        const body = JSON.stringify({
          requirements: [
            { type: "assert-table-uuid", uuid: tableUuid },
            { type: "assert-ref-snapshot-id", ref: "main", "snapshot-id": base },
            { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": null },
          ],
          updates: [
            {
              action: "add-snapshot",
              snapshot: {
                "snapshot-id": snapshot,
                "parent-snapshot-id": base,
                "schema-id": 0,
                "timestamp-ms": 1000,
                summary: { [key]: "wap", operation: "append", "added-files-size": "512" },
              },
            },
            { action: "set-snapshot-ref", "ref-name": request.branch, "snapshot-id": snapshot },
          ],
        });
        preparedBodies.push({ operation: request.operation, stage: request.stage, body });
        return JSON.stringify({
          body,
          snapshot_id: String(snapshot),
          rows: "3",
          columns: columns.slice(),
        });
      }
      case "prepare_wap_publish": {
        const snapshot = ++nextSnapshot;
        const base = request.base_snapshot === null ? null : Number(request.base_snapshot);
        const candidate = Number(request.candidate_snapshot);
        const key = `shirokuma.op.${request.operation.replaceAll("-", "")}.0`;
        const timestamp_ms = 5000;
        const body = JSON.stringify({
          requirements: [
            { type: "assert-table-uuid", uuid: request.table_uuid },
            { type: "assert-current-schema-id", "current-schema-id": request.schema_id },
            { type: "assert-ref-snapshot-id", ref: "main", "snapshot-id": base },
            { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": candidate },
          ],
          updates: [
            {
              action: "add-snapshot",
              snapshot: {
                "snapshot-id": snapshot,
                "parent-snapshot-id": base,
                "schema-id": request.schema_id,
                "timestamp-ms": timestamp_ms,
                summary: { [key]: "wap-publish", operation: "append", "added-files-size": "0" },
              },
            },
            { action: "set-snapshot-ref", "ref-name": "main", "snapshot-id": snapshot },
            { action: "remove-snapshot-ref", "ref-name": request.branch },
            { action: "remove-snapshots", "snapshot-ids": [candidate] },
          ],
        });
        preparedBodies.push({ operation: request.operation, stage: request.stage, body });
        pendingPublish = { candidate, snapshot, timestamp_ms };
        return JSON.stringify({ body, snapshot_id: String(snapshot), timestamp_ms });
      }
      case "prepare_wap_discard": {
        const candidate = Number(request.candidate_snapshot);
        const body = JSON.stringify({
          requirements: [
            { type: "assert-table-uuid", uuid: request.table_uuid },
            { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": candidate },
          ],
          updates: [
            { action: "remove-snapshot-ref", "ref-name": request.branch },
            { action: "remove-snapshots", "snapshot-ids": [candidate] },
          ],
        });
        preparedBodies.push({ operation: request.operation, stage: request.stage, body });
        pendingDiscard = { candidate };
        return JSON.stringify({ body });
      }
      case "audit_wap":
        if (auditHold) await auditHold;
        return JSON.stringify({ rows: String(auditRows) });
      case "send_wap": {
        sendKinds.push(request.kind);
        if (sendKindOverride === "rejected") return JSON.stringify({ kind: "rejected" });
        if (request.kind === "write") {
          if (pendingWrite === null) throw new Error("missing pending write");
          branch = request.branch;
          candidateSnapshot = pendingWrite.snapshot;
          pendingWrite = null;
        } else if (request.kind === "publish") {
          if (pendingPublish === null) throw new Error("missing pending publish");
          mainSnapshot = pendingPublish.snapshot;
          branch = null;
          candidateSnapshot = null;
          lastPublished = pendingPublish;
          pendingPublish = null;
        } else if (request.kind === "discard") {
          if (pendingDiscard === null) throw new Error("missing pending discard");
          branch = null;
          candidateSnapshot = null;
          lastDiscarded = pendingDiscard;
          pendingDiscard = null;
        } else {
          throw new Error("unexpected WAP send kind");
        }
        if (sendError !== null) throw sendError;
        return JSON.stringify({ kind: sendKindOverride ?? (sendUnknown ? "unknown" : "committed") });
      }
      case "reconcile_wap": {
        if (reconcileError !== null) throw reconcileError;
        if (reconcileInvalid) return JSON.stringify({ proof: 42 });
        if (request.kind === "write" && branch !== null && candidateSnapshot !== null) {
          return JSON.stringify({
            proof: JSON.stringify({
              kind: "committed",
              version: {
                table_uuid: tableUuid,
                snapshot_id: String(candidateSnapshot),
                schema_id: 0,
                timestamp_ms: 1000,
              },
            }),
          });
        }
        if (
          request.kind === "publish"
          && lastPublished !== null
          && request.candidate_snapshot !== undefined
          && Number(request.candidate_snapshot) === lastPublished.candidate
        ) {
          return JSON.stringify({
            proof: JSON.stringify({
              kind: "committed",
              version: {
                table_uuid: tableUuid,
                snapshot_id: String(lastPublished.snapshot),
                schema_id: 0,
                timestamp_ms: lastPublished.timestamp_ms,
              },
            }),
          });
        }
        if (
          request.kind === "discard"
          && lastDiscarded !== null
          && request.candidate_snapshot !== undefined
          && Number(request.candidate_snapshot) === lastDiscarded.candidate
        ) {
          return JSON.stringify({
            proof: JSON.stringify({
              kind: "committed",
              version: { table_uuid: tableUuid, snapshot_id: null, schema_id: 0 },
            }),
          });
        }
        return JSON.stringify({ proof: JSON.stringify({ kind: "unknown" }) });
      }
      default:
        throw new Error(`unexpected stage ${request.stage}`);
    }
  };

  return {
    insertStep: async (warehouse: string, request: InsertEngineRequest, execution?: InsertExecution): Promise<string> => {
      if (execution) {
        executions.push({
          stage: request.stage,
          queryId: execution.queryId,
          queuedMs: execution.queuedMs,
          ranMs: execution.ranMs,
          deadlineMs: execution.deadlineMs,
        });
      }
      const raw = await insertStep(warehouse, request);
      const timing = usage.get(request.stage);
      return timing === undefined ? raw : JSON.stringify({ ...JSON.parse(raw), ...timing });
    },
    reconcileData: async (): Promise<string> => {
      throw new Error("Unexpected data reconciliation");
    },
    requests,
    warehouses,
    sendKinds,
    preparedBodies,
    executions,
    usage,
    state: {
      get tableUuid() { return tableUuid; },
      set tableUuid(value: string) { tableUuid = value; },
      get columns() { return columns; },
      set columns(value: string[]) { columns = value; },
      get mainSnapshot() { return mainSnapshot; },
      get candidateSnapshot() { return candidateSnapshot; },
      get branch() { return branch; },
      get auditRows() { return auditRows; },
      set auditRows(value: number) { auditRows = value; },
      set failPrepare(value: boolean) { failPrepare = value; },
      set sendUnknown(value: boolean) { sendUnknown = value; },
      set sendKindOverride(value: string | null) { sendKindOverride = value; },
      set sendError(value: unknown) { sendError = value; },
      set reconcileError(value: unknown) { reconcileError = value; },
      set reconcileInvalid(value: boolean) { reconcileInvalid = value; },
      set prepareHold(value: Promise<void> | null) { prepareHold = value; },
      set auditHold(value: Promise<void> | null) { auditHold = value; },
      set hold(value: { stage: string; promise: Promise<void> } | null) { hold = value; },
    },
  };
}

async function waps(h: Harness, admin: string, table = "sales.raw.orders"): Promise<Record<string, string>> {
  const body = (await (await h.ok(admin, `SHOW WAPS ON ${table}`)).json()) as { rows: unknown[][] };
  return Object.fromEntries(body.rows.map(([name, state]) => [String(name), String(state)]));
}

async function setupWap() {
  const mock = wapMock();
  const events: AuditEvent[] = [];
  const h = new Harness({
    insert: mock,
    audit: async (items) => {
      events.push(...structuredClone(items));
      return { ok: null };
    },
  });
  const { admin, alice } = await standardSetup(h);
  const orders = h.created.find((table) => table.qualified === "SALES.RAW.ORDERS" || table.display === "ORDERS");
  if (orders === undefined) throw new Error("missing created ORDERS table");
  mock.state.tableUuid = orders.operation;
  return { mock, h, admin, alice, events };
}

function setStorageLimit(h: Harness, storageBytes: number | null) {
  h.account["apply"]({
    type: "set_limits",
    max_instances: null,
    daily_run_seconds: null,
    storage_bytes: storageBytes,
    warm_pool: 0,
  });
}

function access(profile: string) {
  const parsed = JSON.parse(profile) as {
    route?: string;
    access?: {
      direct: { objectDomain: string; objectName: string; columns: { columnName: string }[] }[];
      base: { objectDomain: string; objectName: string; columns: { columnName: string }[] }[];
      modified: { objectDomain: string; objectName: string; columns: { columnName: string }[] }[];
    };
  };
  if (parsed.access === undefined) throw new Error(`missing access profile: ${profile}`);
  return parsed;
}

function executeWap(h: Harness, session: string, sql: string, operation: string, deadlineMs?: number) {
  return h.account.execute(session, sql, undefined, operation, undefined, undefined, undefined, undefined, deadlineMs);
}

type WapOperationKind = "write" | "publish" | "discard";

async function setupReadyWapOperation(kind: WapOperationKind) {
  const { mock, h, admin } = await setupWap();
  if (kind !== "write") {
    expect((await withOp(h, admin, "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')", uuid7())).status).toBe(200);
    expect((await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7())).status).toBe(200);
  }
  const before = await waps(h, admin);
  const operation = uuid7();
  const sql = kind === "write"
    ? "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')"
    : kind === "publish"
      ? "PUBLISH WAP batch1 ON sales.raw.orders"
      : "DISCARD WAP batch1 ON sales.raw.orders";
  const expected = kind === "write"
    ? { BATCH1: "WRITTEN" }
    : kind === "publish"
      ? { BATCH1: "PUBLISHED" }
      : { BATCH1: "DISCARDED" };
  return { mock, h, admin, operation, sql, before, expected };
}

function wapProofs(h: Harness, start: number): string[] {
  const proofs: string[] = [];
  for (const entry of h.log.entries.slice(start)) {
    if (entry.type === "wap_proof") proofs.push(entry.proof);
  }
  return proofs;
}

describe("WAP", () => {
  it("accumulates engine queue and run time on the shared execution and strips transport fields", async () => {
    const { mock, h, admin } = await setupWap();
    mock.usage.set("inspect", { queueUsedMs: 3, runUsedMs: 5 });
    mock.usage.set("prepare_wap_write", { queueUsedMs: 7, runUsedMs: 11 });
    const write = await withOp(h, admin, "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')", uuid7());
    expect(write.status).toBe(200);
    expect(mock.executions.map(({ stage, queuedMs, ranMs }) => [stage, queuedMs, ranMs])).toEqual([
      ["inspect", 0, 0],
      ["prepare_wap_write", 3, 5],
      ["send_wap", 10, 16],
    ]);
    expect(new Set(mock.executions.map((e) => e.queryId)).size).toBe(1);
  });

  it("defaults missing engine timing fields to zero without disturbing subsequent stages", async () => {
    const { mock, h, admin } = await setupWap();
    mock.usage.set("inspect", { queueUsedMs: 4 });
    mock.usage.set("prepare_wap_write", { runUsedMs: 6 });
    const write = await withOp(h, admin, "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')", uuid7());
    expect(write.status).toBe(200);
    expect(mock.executions.map(({ stage, queuedMs, ranMs }) => [stage, queuedMs, ranMs])).toEqual([
      ["inspect", 0, 0],
      ["prepare_wap_write", 4, 0],
      ["send_wap", 4, 6],
    ]);
  });

  it("writes to a private branch, audits, publishes once and survives replay", async () => {
    const { mock, h, admin } = await setupWap();
    const writeOp = uuid7();
    const writeSql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')";
    const write = await withOp(h, admin, writeSql, writeOp);
    expect(write.status).toBe(200);
    expect(write.headers.get("x-shirokuma-query-id")).toBeTruthy();
    expect(write.headers.get("x-shirokuma-operation-id")).toBe(writeOp);
    expect(mock.requests.map((r) => r.stage)).toEqual([
      "inspect",
      "prepare_wap_write",
      "send_wap",
    ]);
    expect(mock.state.mainSnapshot).toBeNull();
    expect(mock.state.candidateSnapshot).toBe(101);
    expect(mock.state.branch).toBe(`wap_${writeOp.replaceAll("-", "")}`);
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });
    await expect(errorCode(await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7()))).resolves.toBe("INVALID_STATE");
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });

    await expect(errorCode(await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 4", uuid7()))).resolves.toBe("POLICY_VIOLATION");
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });
    const audit = await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7());
    expect(audit.status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "AUDITED" });

    const publish = await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7());
    expect(publish.status).toBe(200);
    expect(publish.headers.get("x-shirokuma-query-id")).toBeTruthy();
    expect(mock.state.mainSnapshot).toBe(102);
    expect(mock.state.branch).toBeNull();
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED" });
    expect(mock.sendKinds).toEqual(["write", "publish"]);

    await expect(errorCode(await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7()))).resolves.toBe("INVALID_STATE");
    await expect(errorCode(await withOp(h, admin, "DISCARD WAP batch1 ON sales.raw.orders", uuid7()))).resolves.toBe("INVALID_STATE");
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED" });

    const head = h.log.head();
    h.restartAccount();
    expect(h.log.head()).toBe(head);
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED" });
    const requests = mock.requests.length;
    const replayed = await withOp(h, admin, writeSql, writeOp);
    expect(replayed.status).toBe(200);
    expect(mock.requests.length).toBe(requests);
    expect(h.log.head()).toBe(head);
  });

  it("records ACCESS_HISTORY profiles only for successful write/audit/publish", async () => {
    const { mock, h, admin, events } = await setupWap();
    mock.state.columns = ["ID", "REGION"];
    const writeOp = uuid7();
    const writeSql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders (id, region) VALUES (3, 'west')";
    const write = await withOp(h, admin, writeSql, writeOp);
    expect(write.status).toBe(200);
    const writeQuery = write.headers.get("x-shirokuma-query-id");
    expect(writeQuery).toBeTruthy();
    const writeEvent = events.find((event) => event.query_id === writeQuery);
    expect(writeEvent?.execution_status).toBe("SUCCESS");
    const writeAccess = access(writeEvent?.profile ?? "");
    expect(writeAccess.route).toBe("warehouse");
    expect(writeAccess.access?.direct).toEqual([]);
    expect(writeAccess.access?.base).toEqual([]);
    expect(writeAccess.access?.modified.map((o) => o.objectName)).toEqual(["SALES.RAW.ORDERS"]);
    expect(writeAccess.access?.modified[0]?.columns.map((c) => c.columnName)).toEqual(["ID", "REGION"]);
    expect(writeEvent?.profile).not.toContain("WRITE WAP");
    expect(writeEvent?.profile).not.toContain("west");

    const failedAuditOp = uuid7();
    expect(
      await errorCode(await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 4", failedAuditOp)),
    ).toBe("POLICY_VIOLATION");
    const failedAudit = events.find((event) => event.operation_id === failedAuditOp);
    expect(failedAudit?.execution_status).toBe("FAIL");
    expect(failedAudit?.error_code).toBe("POLICY_VIOLATION");
    expect(failedAudit?.profile ?? "").not.toContain("SALES.RAW.ORDERS");
    expect(() => access(failedAudit?.profile ?? "")).toThrow();

    const audit = await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7());
    expect(audit.status).toBe(200);
    const auditEvent = events.find((event) => event.query_id === audit.headers.get("x-shirokuma-query-id"));
    const auditAccess = access(auditEvent?.profile ?? "");
    expect(auditAccess.access?.modified).toEqual([]);
    expect(auditAccess.access?.direct[0]?.objectName).toBe("SALES.RAW.ORDERS");
    expect(auditAccess.access?.direct[0]?.columns).toEqual([]);
    expect(auditAccess.access?.base[0]?.objectName).toBe("SALES.RAW.ORDERS");
    expect(auditAccess.access?.base[0]?.columns).toEqual([]);

    const publish = await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7());
    expect(publish.status).toBe(200);
    const publishEvent = events.find((event) => event.query_id === publish.headers.get("x-shirokuma-query-id"));
    const publishAccess = access(publishEvent?.profile ?? "");
    expect(publishAccess.access?.modified.map((o) => o.objectName)).toEqual(["SALES.RAW.ORDERS"]);
    expect(publishAccess.access?.modified[0]?.columns.map((c) => c.columnName)).toEqual(["ID", "REGION"]);
    expect(publishAccess.access?.direct).toEqual([]);
    expect(publishEvent?.profile).not.toContain("PUBLISH WAP");

    const deniedOp = uuid7();
    await expect(errorCode(await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", deniedOp))).resolves.toBe("INVALID_STATE");
    const failedPublish = events.find((event) => event.operation_id === deniedOp);
    expect(failedPublish?.execution_status).toBe("FAIL");
    expect(failedPublish?.profile ?? "").not.toContain("SALES.RAW.ORDERS");

    // DISCARD and SHOW are metadata operations without data access profiles.
    const lateDiscard = uuid7();
    await expect(errorCode(await withOp(h, admin, "DISCARD WAP batch1 ON sales.raw.orders", lateDiscard))).resolves.toBe("INVALID_STATE");
    const failedDiscard = events.find((event) => event.operation_id === lateDiscard);
    expect(failedDiscard?.execution_status).toBe("FAIL");
    expect(failedDiscard?.profile ?? "").not.toContain("SALES.RAW.ORDERS");
    const show = await h.ok(admin, "SHOW WAPS ON sales.raw.orders");
    const showEvent = events.find((event) => event.query_id === show.headers.get("x-shirokuma-query-id"));
    expect(showEvent?.profile ?? "").not.toContain("SALES.RAW.ORDERS");
  });

  it("keeps an unknown send pinned, reconciles without a second send, and survives restart", async () => {
    const { mock, h, admin } = await setupWap();
    mock.state.sendUnknown = true;
    const writeOp = uuid7();
    const sql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')";
    await expect(errorCode(await withOp(h, admin, sql, writeOp))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
    expect(await waps(h, admin)).toEqual({});
    expect(mock.sendKinds).toEqual(["write"]);
    const head = h.log.head();

    const requests = mock.requests.length;
    await expect(errorCode(await withOp(h, admin, "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')", uuid7()))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
    expect(mock.requests.length).toBe(requests);

    const reconciled = await withOp(h, admin, sql, writeOp);
    expect(reconciled.status).toBe(200);
    expect(mock.sendKinds).toEqual(["write"]);
    const reconcileIndex = mock.requests.findIndex((r) => r.stage === "reconcile_wap");
    expect(reconcileIndex).toBeGreaterThanOrEqual(0);
    expect(mock.warehouses[reconcileIndex]).toBe(h.id("WH"));
    expect(mock.requests.filter((r) => r.stage === "send_wap")).toHaveLength(1);
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });
    expect(h.log.head()).toBeGreaterThan(head);

    h.restartAccount();
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });
    const requestsAfter = mock.requests.length;
    const retry = await withOp(h, admin, sql, writeOp);
    expect(retry.status).toBe(200);
    expect(mock.requests.length).toBe(requestsAfter);
  });

  it("reconciles unknown publish and discard with the usable warehouse and without resending", async () => {
    const { mock, h, admin } = await setupWap();
    const write = await withOp(h, admin, "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')", uuid7());
    expect(write.status).toBe(200);
    expect((await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7())).status).toBe(200);

    mock.state.sendUnknown = true;
    const publishOp = uuid7();
    const publishSql = "PUBLISH WAP batch1 ON sales.raw.orders";
    await expect(errorCode(await withOp(h, admin, publishSql, publishOp))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
    expect(await waps(h, admin)).toEqual({ BATCH1: "AUDITED" });
    const sendsBeforePublish = mock.sendKinds.filter((kind) => kind === "publish").length;
    expect(sendsBeforePublish).toBe(1);
    const retriedPublish = await withOp(h, admin, publishSql, publishOp);
    expect(retriedPublish.status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED" });
    expect(mock.sendKinds.filter((kind) => kind === "publish")).toHaveLength(1);
    const publishReconcile = mock.requests.findLastIndex((r) => r.stage === "reconcile_wap" && r.kind === "publish");
    expect(publishReconcile).toBeGreaterThanOrEqual(0);
    expect(mock.warehouses[publishReconcile]).toBe(h.id("WH"));

    mock.state.sendUnknown = false;
    expect((await withOp(h, admin, "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')", uuid7())).status).toBe(200);
    expect((await withOp(h, admin, "AUDIT WAP batch2 ON sales.raw.orders EXPECT ROWS = 3", uuid7())).status).toBe(200);
    mock.state.sendUnknown = true;
    const discardOp = uuid7();
    const discardSql = "DISCARD WAP batch2 ON sales.raw.orders";
    await expect(errorCode(await withOp(h, admin, discardSql, discardOp))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED", BATCH2: "AUDITED" });
    const sendsBeforeDiscard = mock.sendKinds.filter((kind) => kind === "discard").length;
    expect(sendsBeforeDiscard).toBe(1);
    const retriedDiscard = await withOp(h, admin, discardSql, discardOp);
    expect(retriedDiscard.status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED", BATCH2: "DISCARDED" });
    expect(mock.sendKinds.filter((kind) => kind === "discard")).toHaveLength(1);
    const discardReconcile = mock.requests.findLastIndex((r) => r.stage === "reconcile_wap" && r.kind === "discard");
    expect(discardReconcile).toBeGreaterThanOrEqual(0);
    expect(mock.warehouses[discardReconcile]).toBe(h.id("WH"));
    h.restartAccount();
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED", BATCH2: "DISCARDED" });
  });

  it("stops new write/audit/publish at the storage limit while keeping discard, replay, reconcile and pre-confirmation checks", async () => {
    const { mock, h, admin } = await setupWap();
    const writeOp = uuid7();
    const writeSql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')";
    expect((await withOp(h, admin, writeSql, writeOp)).status).toBe(200);
    const auditOp = uuid7();
    const auditSql = "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3";
    expect((await withOp(h, admin, auditSql, auditOp)).status).toBe(200);
    setStorageLimit(h, 1);

    const before = mock.requests.length;
    await expect(errorCode(await withOp(h, admin, "WRITE WAP batch9 AS INSERT INTO sales.raw.orders VALUES (9, 'x', 'y')", uuid7()))).resolves.toBe("RESOURCE_LIMIT_EXCEEDED");
    await expect(errorCode(await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7()))).resolves.toBe("RESOURCE_LIMIT_EXCEEDED");
    await expect(errorCode(await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7()))).resolves.toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(mock.requests.length).toBe(before);
    expect(await waps(h, admin)).toEqual({ BATCH1: "AUDITED" });

    const head = h.log.head();
    expect((await withOp(h, admin, writeSql, writeOp)).status).toBe(200);
    expect((await withOp(h, admin, auditSql, auditOp)).status).toBe(200);
    expect(mock.requests.length).toBe(before);
    expect(h.log.head()).toBe(head);

    expect((await withOp(h, admin, "DISCARD WAP batch1 ON sales.raw.orders", uuid7())).status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED" });

    // A prepared write fails at confirmation when the limit is reached, releasing the reservation.
    setStorageLimit(h, null);
    const prepareGate = deferred();
    const priorPrepares = mock.requests.filter((r) => r.stage === "prepare_wap_write").length;
    mock.state.prepareHold = prepareGate.promise;
    const heldOp = uuid7();
    const heldPromise = withOp(h, admin, "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')", heldOp);
    await eventually(() => mock.requests.filter((r) => r.stage === "prepare_wap_write").length > priorPrepares);
    setStorageLimit(h, 1);
    mock.state.prepareHold = null;
    prepareGate.resolve();
    await expect(errorCode(await heldPromise)).resolves.toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED" });

    setStorageLimit(h, null);
    expect((await withOp(h, admin, "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')", uuid7())).status).toBe(200);
    // An admitted AUDIT fails at result confirmation when the limit is reached.
    const auditGate = deferred();
    const priorAudits = mock.requests.filter((r) => r.stage === "audit_wap").length;
    mock.state.auditHold = auditGate.promise;
    const heldAudit = withOp(h, admin, "AUDIT WAP batch2 ON sales.raw.orders EXPECT ROWS = 3", uuid7());
    await eventually(() => mock.requests.filter((r) => r.stage === "audit_wap").length > priorAudits);
    setStorageLimit(h, 1);
    mock.state.auditHold = null;
    auditGate.resolve();
    await expect(errorCode(await heldAudit)).resolves.toBe("RESOURCE_LIMIT_EXCEEDED");
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED", BATCH2: "WRITTEN" });
    expect((await withOp(h, admin, "DISCARD WAP batch2 ON sales.raw.orders", uuid7())).status).toBe(200);

    // A sent-but-unknown write reconciles even while the limit is active.
    setStorageLimit(h, null);
    mock.state.sendUnknown = true;
    const unknownOp = uuid7();
    const unknownSql = "WRITE WAP batch3 AS INSERT INTO sales.raw.orders VALUES (5, 'sa', 'e@x')";
    await expect(errorCode(await withOp(h, admin, unknownSql, unknownOp))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
    setStorageLimit(h, 1);
    expect((await withOp(h, admin, unknownSql, unknownOp)).status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED", BATCH2: "DISCARDED", BATCH3: "WRITTEN" });
    h.restartAccount();
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED", BATCH2: "DISCARDED", BATCH3: "WRITTEN" });
  });

  it("fails before send, releases the candidate reservation, and enforces authorization and policies", async () => {
    const { mock, h, admin, alice, events } = await setupWap();
    const sql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')";
    const deniedOp = uuid7();
    await expect(errorCode(await withOp(h, alice, sql, deniedOp))).resolves.toBe("INSUFFICIENT_PRIVILEGES");
    const deniedEvent = events.find((event) => event.operation_id === deniedOp);
    expect(deniedEvent?.execution_status).toBe("FAIL");
    expect(deniedEvent?.profile ?? "").not.toContain("SALES.RAW.ORDERS");
    expect((await h.sql(alice, "SHOW WAPS ON sales.raw.orders")).status).toBe(403);

    mock.state.failPrepare = true;
    const failedOp = uuid7();
    await expect(errorCode(await withOp(h, admin, sql, failedOp))).resolves.toBe("CATALOG_VERSION_CHANGED");
    expect(await waps(h, admin)).toEqual({});
    expect(h.log.entries.some((entry) => entry.type === "wap_fail")).toBe(true);
    mock.state.failPrepare = false;
    const retry = await withOp(h, admin, sql, uuid7());
    expect(retry.status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "WRITTEN" });

    // Policies added later leave DISCARD available but reject WRITE/AUDIT/PUBLISH.
    await h.ok(admin, "CREATE ROW ACCESS POLICY rap AS (arg NUMBER) RETURNS BOOLEAN -> arg > 0");
    await h.ok(admin, "ALTER TABLE sales.raw.orders ADD ROW ACCESS POLICY rap ON (id)");
    await expect(errorCode(await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7()))).resolves.toBe("FEATURE_NOT_SUPPORTED");
    await expect(errorCode(await withOp(h, admin, "PUBLISH WAP batch1 ON sales.raw.orders", uuid7()))).resolves.toBe("FEATURE_NOT_SUPPORTED");
    await expect(errorCode(await withOp(h, admin, "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')", uuid7()))).resolves.toBe("FEATURE_NOT_SUPPORTED");
    const discard = await withOp(h, admin, "DISCARD WAP batch1 ON sales.raw.orders", uuid7());
    expect(discard.status).toBe(200);
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED" });
    h.restartAccount();
    expect(await waps(h, admin)).toEqual({ BATCH1: "DISCARDED" });
  });

  it("passes execute deadlineMs unchanged to all four WAP engine paths", async () => {
    const { mock, h, admin } = await setupWap();
    const session = await sessionKey(admin);
    const writeSql = "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')";
    const auditSql = "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3";
    const publishSql = "PUBLISH WAP batch1 ON sales.raw.orders";
    const base = Date.now() + 60_000;

    let start = mock.executions.length;
    await executeWap(h, session, writeSql, uuid7(), base);
    const writeExecutions = mock.executions.slice(start);
    expect(writeExecutions.some((execution) => execution.stage === "prepare_wap_write")).toBe(true);
    expect(writeExecutions.every((execution) => execution.deadlineMs === base)).toBe(true);

    start = mock.executions.length;
    await executeWap(h, session, auditSql, uuid7(), base + 1);
    const auditExecutions = mock.executions.slice(start);
    expect(auditExecutions.some((execution) => execution.stage === "audit_wap")).toBe(true);
    expect(auditExecutions.every((execution) => execution.deadlineMs === base + 1)).toBe(true);

    start = mock.executions.length;
    await executeWap(h, session, publishSql, uuid7(), base + 2);
    const publishExecutions = mock.executions.slice(start);
    expect(publishExecutions.some((execution) => execution.stage === "prepare_wap_publish")).toBe(true);
    expect(publishExecutions.every((execution) => execution.deadlineMs === base + 2)).toBe(true);

    await executeWap(
      h,
      session,
      "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')",
      uuid7(),
      base + 3,
    );
    start = mock.executions.length;
    await executeWap(h, session, "DISCARD WAP batch2 ON sales.raw.orders", uuid7(), base + 4);
    const discardExecutions = mock.executions.slice(start);
    expect(discardExecutions.some((execution) => execution.stage === "prepare_wap_discard")).toBe(true);
    expect(discardExecutions.every((execution) => execution.deadlineMs === base + 4)).toBe(true);
  });

  it.each([
    ["write", "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')", "prepare_wap_write"],
    ["audit", "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", "audit_wap"],
    ["publish", "PUBLISH WAP batch1 ON sales.raw.orders", "prepare_wap_publish"],
    ["discard", "DISCARD WAP batch1 ON sales.raw.orders", "prepare_wap_discard"],
  ] as const)(
    "does not start %s after deadline expires while waiting for the same operation",
    async (route, sql, holdStage) => {
      const { mock, h, admin } = await setupWap();
      const session = await sessionKey(admin);
      if (route === "audit" || route === "publish" || route === "discard") {
        await executeWap(
          h,
          session,
          "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')",
          uuid7(),
        );
      }
      if (route === "publish") {
        await executeWap(h, session, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7());
      }
      const operation = uuid7();
      const gate = deferred();
      mock.state.hold = { stage: holdStage, promise: gate.promise };
      const first = executeWap(h, session, sql, operation);
      await eventually(() => mock.requests.some((request) => request.stage === holdStage));

      const deadlineMs = Date.now() + 20;
      const waiting = executeWap(h, session, sql, operation, deadlineMs);
      const rejection = expect(waiting).rejects.toMatchObject({ code: "STATEMENT_TIMEOUT" });
      while (Date.now() < deadlineMs) await new Promise((resolve) => setTimeout(resolve, 1));
      mock.state.hold = null;
      gate.resolve();
      await first;
      const requestsAfterFirst = mock.requests.length;
      const sendsAfterFirst = mock.sendKinds.length;
      await rejection;
      expect(mock.requests.length).toBe(requestsAfterFirst);
      expect(mock.sendKinds.length).toBe(sendsAfterFirst);
    },
  );

  it.each([
    ["write", "exception"],
    ["write", "unknown kind"],
    ["publish", "exception"],
    ["publish", "unknown kind"],
    ["discard", "exception"],
    ["discard", "unknown kind"],
  ] as const)(
    "normalizes a %s send %s to unknown and reconciles without resending",
    async (kind, failure) => {
      const { mock, h, admin, operation, sql, before, expected } = await setupReadyWapOperation(kind);
      if (failure === "exception") mock.state.sendError = new Error("injected WAP send failure");
      else mock.state.sendKindOverride = "accepted";
      const logStart = h.log.entries.length;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
      expect(await waps(h, admin)).toEqual(before);
      expect(mock.sendKinds.filter((sent) => sent === kind)).toHaveLength(1);
      expect(wapProofs(h, logStart)).toEqual(['{"kind":"unknown"}']);
      const retryStart = mock.requests.length;
      mock.state.sendError = null;
      mock.state.sendKindOverride = null;
      const reconciled = await withOp(h, admin, sql, operation);
      expect(reconciled.status).toBe(200);
      expect(await waps(h, admin)).toEqual(expected);
      expect(mock.requests.slice(retryStart).map((request) => request.stage)).toEqual(["reconcile_wap"]);
      expect(mock.sendKinds.filter((sent) => sent === kind)).toHaveLength(1);
    },
  );

  it.each(["write", "publish", "discard"] as const)(
    "keeps %s unknown across reconciliation failures, then reconciles after restart and replays without resending or recommitting",
    async (kind) => {
      const { mock, h, admin, operation, sql, before, expected } = await setupReadyWapOperation(kind);
      mock.state.sendUnknown = true;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
      mock.state.sendUnknown = false;
      expect(await waps(h, admin)).toEqual(before);
      const sends = mock.sendKinds.length;
      const reconciles = () => mock.requests.filter((request) => request.stage === "reconcile_wap").length;
      const reconcilesBefore = reconciles();

      mock.state.reconcileError = new Error("injected WAP reconcile failure");
      let logStart = h.log.entries.length;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
      expect(wapProofs(h, logStart)).toEqual(['{"kind":"unknown"}']);
      expect(reconciles()).toBe(reconcilesBefore + 1);
      expect(mock.sendKinds).toHaveLength(sends);
      expect(await waps(h, admin)).toEqual(before);

      mock.state.reconcileError = null;
      mock.state.reconcileInvalid = true;
      logStart = h.log.entries.length;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
      expect(wapProofs(h, logStart)).toEqual(['{"kind":"unknown"}']);
      expect(reconciles()).toBe(reconcilesBefore + 2);
      expect(mock.sendKinds).toHaveLength(sends);
      expect(await waps(h, admin)).toEqual(before);

      mock.state.reconcileInvalid = false;
      h.restartAccount();
      const retryStart = mock.requests.length;
      const reconciled = await withOp(h, admin, sql, operation);
      expect(reconciled.status).toBe(200);
      expect(await waps(h, admin)).toEqual(expected);
      expect(mock.requests.slice(retryStart).map((request) => request.stage)).toEqual(["reconcile_wap"]);
      expect(mock.sendKinds).toHaveLength(sends);
      expect(reconciles()).toBe(reconcilesBefore + 3);

      const head = h.log.head();
      const decidedRequests = mock.requests.length;
      h.restartAccount();
      const replay = await withOp(h, admin, sql, operation);
      expect(replay.status).toBe(200);
      expect(mock.requests.length).toBe(decidedRequests);
      expect(mock.sendKinds).toHaveLength(sends);
      expect(h.log.head()).toBe(head);
      expect(await waps(h, admin)).toEqual(expected);
    },
  );

  it.each(["write", "publish", "discard"] as const)(
    "records a rejected %s send without treating it as unknown or resending",
    async (kind) => {
      const { mock, h, admin, operation, sql, before } = await setupReadyWapOperation(kind);
      const warehouseState = () => ({
        branch: mock.state.branch,
        mainSnapshot: mock.state.mainSnapshot,
        candidateSnapshot: mock.state.candidateSnapshot,
      });
      const beforeState = warehouseState();
      mock.state.sendKindOverride = "rejected";
      const logStart = h.log.entries.length;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("COMMIT_CONFLICT");
      expect(wapProofs(h, logStart)).toEqual(['{"kind":"rejected"}']);
      expect(mock.sendKinds.filter((sent) => sent === kind)).toHaveLength(1);
      expect(mock.requests.some((request) => request.stage === "reconcile_wap")).toBe(false);
      expect(await waps(h, admin)).toEqual(before);
      expect(warehouseState()).toEqual(beforeState);
      const headAfterRejection = h.log.head();
      const rejectedRequests = mock.requests.length;
      h.restartAccount();
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("COMMIT_CONFLICT");
      expect(mock.requests.length).toBe(rejectedRequests);
      expect(mock.sendKinds.filter((sent) => sent === kind)).toHaveLength(1);
      expect(warehouseState()).toEqual(beforeState);
      expect(h.log.head()).toBe(headAfterRejection);
      expect(await waps(h, admin)).toEqual(before);
    },
  );

  it("sends distinct stage requests and exact reconcile keys for write, publish and discard", async () => {
    const { mock, h, admin } = await setupWap();
    const sendKeys = ["stage", "operation", "kind", "namespace", "table", "table_uuid", "branch", "body"];
    const reconcileBaseKeys = ["stage", "operation", "kind", "namespace", "table", "table_uuid", "branch"];
    const expectKeys = (request: object, keys: string[]) => {
      expect(Object.keys(request).sort()).toEqual([...keys].sort());
    };
    async function runUnknown(
      sql: string,
      operation: string,
      kind: WapOperationKind,
      prepareStage: string,
      reconcileKeys: string[],
    ) {
      const preparedStart = mock.preparedBodies.length;
      const start = mock.requests.length;
      mock.state.sendUnknown = true;
      await expect(errorCode(await withOp(h, admin, sql, operation))).resolves.toBe("OPERATION_OUTCOME_UNKNOWN");
      mock.state.sendUnknown = false;
      const sendIndex = mock.requests.findIndex((request, index) => index >= start && request.stage === "send_wap");
      const send = mock.requests[sendIndex];
      if (send === undefined || send.stage !== "send_wap") throw new Error("missing send_wap request");
      const prepared = mock.preparedBodies.slice(preparedStart).find((item) => item.stage === prepareStage);
      if (prepared === undefined) throw new Error("missing prepared body");
      expect(send.body).toBe(prepared.body);
      expectKeys(send, sendKeys);
      expect(send.kind).toBe(kind);
      expect(send.operation).toBe(operation);
      expect(send.namespace).toBeTruthy();
      expect(send.table).toBeTruthy();
      expect(send.table_uuid).toBe(mock.state.tableUuid);
      expect(send.branch).toBeTruthy();
      const retryStart = mock.requests.length;
      const result = await withOp(h, admin, sql, operation);
      expect(result.status).toBe(200);
      expect(mock.requests.slice(retryStart).map((request) => request.stage)).toEqual(["reconcile_wap"]);
      const reconcile = mock.requests[retryStart];
      if (reconcile === undefined || reconcile.stage !== "reconcile_wap") throw new Error("missing reconcile_wap request");
      expectKeys(reconcile, reconcileKeys);
      expect(reconcile.kind).toBe(kind);
      expect(reconcile.operation).toBe(operation);
      expect(reconcile.namespace).toBe(send.namespace);
      expect(reconcile.table).toBe(send.table);
      expect(reconcile.table_uuid).toBe(send.table_uuid);
      expect(reconcile.branch).toBe(send.branch);
      expect(mock.warehouses[sendIndex]).toBe(h.id("WH"));
      expect(mock.warehouses[retryStart]).toBe(h.id("WH"));
      return { send, reconcile };
    }

    const write1 = await runUnknown(
      "WRITE WAP batch1 AS INSERT INTO sales.raw.orders VALUES (3, 'ap', 'c@x')",
      uuid7(),
      "write",
      "prepare_wap_write",
      [...reconcileBaseKeys, "base_snapshot"],
    );
    expect(write1.reconcile.base_snapshot).toBeNull();
    expect(Object.hasOwn(write1.reconcile, "candidate_snapshot")).toBe(false);

    expect((await withOp(h, admin, "AUDIT WAP batch1 ON sales.raw.orders EXPECT ROWS = 3", uuid7())).status).toBe(200);
    const candidate1 = mock.state.candidateSnapshot;
    if (candidate1 === null) throw new Error("missing candidate snapshot");
    const publish1 = await runUnknown(
      "PUBLISH WAP batch1 ON sales.raw.orders",
      uuid7(),
      "publish",
      "prepare_wap_publish",
      [...reconcileBaseKeys, "base_snapshot", "candidate_snapshot"],
    );
    expect(publish1.reconcile.base_snapshot).toBeNull();
    expect(publish1.reconcile.candidate_snapshot).toBe(String(candidate1));

    const base2 = mock.state.mainSnapshot;
    if (base2 === null) throw new Error("missing main snapshot");
    const write2 = await runUnknown(
      "WRITE WAP batch2 AS INSERT INTO sales.raw.orders VALUES (4, 'eu', 'd@x')",
      uuid7(),
      "write",
      "prepare_wap_write",
      [...reconcileBaseKeys, "base_snapshot"],
    );
    expect(write2.reconcile.base_snapshot).toBe(String(base2));
    expect(Object.hasOwn(write2.reconcile, "candidate_snapshot")).toBe(false);

    expect((await withOp(h, admin, "AUDIT WAP batch2 ON sales.raw.orders EXPECT ROWS = 3", uuid7())).status).toBe(200);
    const candidate2 = mock.state.candidateSnapshot;
    if (candidate2 === null) throw new Error("missing candidate snapshot");
    const discard2 = await runUnknown(
      "DISCARD WAP batch2 ON sales.raw.orders",
      uuid7(),
      "discard",
      "prepare_wap_discard",
      [...reconcileBaseKeys, "candidate_snapshot"],
    );
    expect(discard2.reconcile.candidate_snapshot).toBe(String(candidate2));
    expect(Object.hasOwn(discard2.reconcile, "base_snapshot")).toBe(false);
    expect(await waps(h, admin)).toEqual({ BATCH1: "PUBLISHED", BATCH2: "DISCARDED" });
  });
});
