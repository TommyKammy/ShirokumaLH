// Synthetic physical/catalog/stage fixture for the 3B-04 in-process tests.
// The real core.wasm AccountService runs against this fixture; physical files
// and Iceberg metadata are not real artifacts. The live script uses the local
// engine, Lakekeeper and SeaweedFS instead.
import { randomUUID } from "node:crypto";
import { bytesToBase64 } from "../src/account/export";
import { aiSourceProof } from "../src/ai/source-proof";
import type {
  ColumnChangeResult,
  CreateProof,
  InsertEngineRequest,
  PendingColumns,
  PendingStream,
  PendingTable,
  QueryResult,
  StreamSourceProof,
} from "../src/core/types";
import { CoreFailure, random128, uuid7 } from "../src/core/wasm";
import type { CloneTransport } from "../src/account/clone";

export interface SyntheticTablePin {
  tableUuid: string;
  schemaId: number;
  snapshotId: string | null;
}

export interface PhysicalFixtureOptions {
  /** Called by the fixture to record observable engine stage names. */
  onStage?: (stage: string) => void;
  /** Override rows returned by normal SELECT (the live suite uses the real engine). */
  selectRows?: () => Uint8Array;
}

export function createPhysicalFixture(options: PhysicalFixtureOptions = {}) {
  const pins = new Map<string, SyntheticTablePin>();
  let nextSnapshot = 100;
  let nextUuid = 1;
  const state = {
    stages: [] as string[],
    inserts: 0,
    wapSends: [] as string[],
    cloneRegistrations: [] as string[],
    clonePlans: 0,
    streamSources: 0,
    pendingCloneRegistrations: new Set<string>(),
    queryRequests: [] as { sql: string; ml?: string; readAuthorization?: string | null }[],
    createdTables: [] as PendingTable[],
    columnChanges: [] as PendingColumns[],
    upsertKey(namespace: string, table: string, pin: SyntheticTablePin): SyntheticTablePin {
      pins.set(`${namespace.toLowerCase()}.${table.toLowerCase()}`, pin);
      return pin;
    },
    pin(namespace: string, table: string): SyntheticTablePin {
      return (
        pins.get(`${namespace.toLowerCase()}.${table.toLowerCase()}`) ?? {
          tableUuid: "00000000-0000-4000-8000-000000000001",
          schemaId: 0,
          snapshotId: null,
        }
      );
    },
  };

  let prepareWap: {
    snapshot: string;
    body: string;
    rows: string;
  } | null = null;
  let pendingPublish: { candidate: string; snapshot: string; timestamp: number } | null = null;
  let lastPublished: { candidate: string; snapshot: string; timestamp: number } | null = null;
  let pendingDiscard: { candidate: string } | null = null;
  let lastDiscarded: { candidate: string } | null = null;
  let branch: { name: string; snapshot: string } | null = null;

  const record = (stage: string) => {
    state.stages.push(stage);
    options.onStage?.(stage);
  };

  const tablePin = (namespace: string, table: string) => state.pin(namespace, table);

  const insertStep = async (
    _warehouse: string,
    request: InsertEngineRequest,
  ): Promise<string> => {
    record(request.stage);
    if (request.stage === "inspect") {
      const pin = tablePin(request.namespace, request.table);
      if (request.request !== undefined) {
        return JSON.stringify({
          namespace: request.namespace,
          table: request.table,
          table_uuid: pin.tableUuid,
          schema_id: pin.schemaId,
          snapshot_id: pin.snapshotId,
          prefixes: ["s3://warehouse/fixture/data/" + request.operation.replaceAll("-", "")],
          input: { request: request.request, plan: '{"scope":{}}' },
        });
      }
      return JSON.stringify({
        namespace: request.namespace,
        table: request.table,
        table_uuid: pin.tableUuid,
        schema_id: pin.schemaId,
        snapshot_id: pin.snapshotId,
        prefixes: ["s3://warehouse/fixture/data/" + request.operation.replaceAll("-", "")],
      });
    }
    if (request.stage === "prepare") {
      state.inserts++;
      const pin = tablePin(request.pin.namespace, request.pin.table);
      const snapshot = String(nextSnapshot++);
      pin.snapshotId = snapshot;
      const files = (request.copy?.sources ?? []).map((source) => source.file);
      const report = JSON.stringify(
        files.map((file) => ({ file, status: "LOADED", parsed: 1, loaded: 1, errors: 0 })),
      );
      const operation = request.operation.replaceAll("-", "").toLowerCase();
      const copying = request.copy !== undefined;
      const body = JSON.stringify({
        requirements: [],
        updates: [
          {
            action: "add-snapshot",
            snapshot: {
              "snapshot-id": Number(snapshot),
              "parent-snapshot-id": request.pin.snapshot_id === null ? null : Number(request.pin.snapshot_id),
              "schema-id": pin.schemaId,
              "timestamp-ms": Date.now(),
              "manifest-list": `s3://warehouse/fixture/metadata/${snapshot}.avro`,
              summary: {
                [`shirokuma.op.${operation}.0`]: copying ? "copy" : "insert",
                "added-files-size": "64",
                ...(copying
                  ? {
                      "shirokuma.copy.files": report,
                      "added-records": String(files.length),
                    }
                  : {}),
              },
            },
          },
        ],
      });
      return JSON.stringify({
        body,
        rows: files.length ? report : "1",
        profile: JSON.stringify({ route: "warehouse", nodes: [] }),
      });
    }
    if (request.stage === "send") {
      const pin = state.pin(request.namespace, request.table);
      const snapshot = pin.snapshotId ?? String(nextSnapshot++);
      pin.snapshotId = snapshot;
      return JSON.stringify({
        kind: "committed",
        version: { table_uuid: pin.tableUuid, schema_id: pin.schemaId, snapshot_id: Number(snapshot) },
      });
    }
    if (request.stage === "check_ctas_mappings") return "true";
    if (request.stage === "prepare_wap_write") {
      const pin = tablePin(request.pin.namespace, request.pin.table);
      const snapshot = String(nextSnapshot++);
      const operation = request.operation.replaceAll("-", "").toLowerCase();
      const body = JSON.stringify({
        requirements: [
          { type: "assert-table-uuid", uuid: pin.tableUuid },
          { type: "assert-ref-snapshot-id", ref: "main", "snapshot-id": pin.snapshotId === null ? null : Number(pin.snapshotId) },
          { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": null },
        ],
        updates: [
          {
            action: "add-snapshot",
            snapshot: {
              "snapshot-id": Number(snapshot),
              "parent-snapshot-id": pin.snapshotId === null ? null : Number(pin.snapshotId),
              "schema-id": pin.schemaId,
              "timestamp-ms": Date.now(),
              "manifest-list": `s3://warehouse/fixture/metadata/${snapshot}.avro`,
              summary: { [`shirokuma.op.${operation}.0`]: "wap", operation: "append", "added-files-size": "64" },
            },
          },
          { action: "set-snapshot-ref", "ref-name": request.branch, "snapshot-id": Number(snapshot) },
        ],
      });
      prepareWap = { snapshot, body, rows: "3" };
      return JSON.stringify({ body, snapshot_id: snapshot, rows: "3", columns: ["ID"] });
    }
    if (request.stage === "send_wap") {
      const kind = request.kind;
      state.wapSends.push(kind);
      if (kind === "write") {
        if (prepareWap === null) throw new Error("fixture WAP write missing");
        branch = { name: request.branch, snapshot: prepareWap.snapshot };
        prepareWap = null;
      } else if (kind === "publish") {
        if (pendingPublish === null || branch === null) throw new Error("fixture WAP publish missing");
        const pin = tablePin(request.namespace, request.table);
        pin.snapshotId = pendingPublish.snapshot;
        lastPublished = pendingPublish;
        pendingPublish = null;
        branch = null;
      } else if (kind === "discard") {
        if (pendingDiscard === null) throw new Error("fixture WAP discard missing");
        lastDiscarded = pendingDiscard;
        pendingDiscard = null;
        branch = null;
      }
      return JSON.stringify({ kind: "committed" });
    }
    if (request.stage === "prepare_wap_publish") {
      const pin = tablePin(request.namespace, request.table);
      const snapshot = String(nextSnapshot++);
      const candidate = request.candidate_snapshot;
      const operation = request.operation.replaceAll("-", "").toLowerCase();
      const body = JSON.stringify({
        requirements: [
          { type: "assert-table-uuid", uuid: request.table_uuid },
          { type: "assert-current-schema-id", "current-schema-id": request.schema_id },
          {
            type: "assert-ref-snapshot-id",
            ref: "main",
            "snapshot-id": request.base_snapshot === null ? null : Number(request.base_snapshot),
          },
          { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": Number(candidate) },
        ],
        updates: [
          {
            action: "add-snapshot",
            snapshot: {
              "snapshot-id": Number(snapshot),
              "parent-snapshot-id": request.base_snapshot === null ? null : Number(request.base_snapshot),
              "schema-id": request.schema_id,
              "timestamp-ms": Date.now(),
              "manifest-list": `s3://warehouse/fixture/metadata/${snapshot}.avro`,
              summary: { [`shirokuma.op.${operation}.0`]: "wap-publish", operation: "append", "added-files-size": "0" },
            },
          },
          { action: "set-snapshot-ref", "ref-name": "main", "snapshot-id": Number(snapshot) },
          { action: "remove-snapshot-ref", "ref-name": request.branch },
          { action: "remove-snapshots", "snapshot-ids": [Number(candidate)] },
        ],
      });
      pendingPublish = { candidate, snapshot, timestamp: Date.now() };
      // Keep pin current for later queries.
      if (branch !== null) branch.snapshot = snapshot;
      return JSON.stringify({ body, snapshot_id: snapshot, timestamp_ms: Date.now() });
    }
    if (request.stage === "prepare_wap_discard") {
      const candidate = request.candidate_snapshot;
      const body = JSON.stringify({
        requirements: [
          { type: "assert-table-uuid", uuid: request.table_uuid },
          { type: "assert-ref-snapshot-id", ref: request.branch, "snapshot-id": Number(candidate) },
        ],
        updates: [
          { action: "remove-snapshot-ref", "ref-name": request.branch },
          { action: "remove-snapshots", "snapshot-ids": [Number(candidate)] },
        ],
      });
      pendingDiscard = { candidate };
      return JSON.stringify({ body });
    }
    if (request.stage === "audit_wap") {
      return JSON.stringify({ rows: "3" });
    }
    if (request.stage === "reconcile_wap") {
      const pin = tablePin(request.namespace, request.table);
      if (request.kind === "write" && branch !== null) {
        return JSON.stringify({
          proof: JSON.stringify({
            kind: "committed",
            version: {
              table_uuid: pin.tableUuid,
              snapshot_id: branch.snapshot,
              schema_id: pin.schemaId,
              timestamp_ms: Date.now(),
            },
          }),
        });
      }
      if (
        request.kind === "publish" &&
        lastPublished !== null &&
        request.candidate_snapshot !== undefined &&
        Number(request.candidate_snapshot) === Number(lastPublished.candidate)
      ) {
        return JSON.stringify({
          proof: JSON.stringify({
            kind: "committed",
            version: {
              table_uuid: pin.tableUuid,
              snapshot_id: lastPublished.snapshot,
              schema_id: pin.schemaId,
              timestamp_ms: lastPublished.timestamp,
            },
          }),
        });
      }
      if (
        request.kind === "discard" &&
        lastDiscarded !== null &&
        request.candidate_snapshot !== undefined &&
        Number(request.candidate_snapshot) === Number(lastDiscarded.candidate)
      ) {
        return JSON.stringify({
          proof: JSON.stringify({
            kind: "committed",
            version: { table_uuid: pin.tableUuid, snapshot_id: null, schema_id: pin.schemaId },
          }),
        });
      }
      return JSON.stringify({ proof: JSON.stringify({ kind: "unknown" }) });
    }
    throw new Error(`Unexpected fixture insert stage: ${request.stage}`);
  };

  const reconcileData = async (
    _warehouse: string,
    intent: { namespace: string; table: string },
  ): Promise<string> => {
    record("reconcile");
    const pin = tablePin(intent.namespace, intent.table);
    return JSON.stringify({
      kind: "committed",
      version: { table_uuid: pin.tableUuid, schema_id: pin.schemaId, snapshot_id: pin.snapshotId },
    });
  };

  const clone: CloneTransport = async (step) => {
    record("clone:" + step.stage);
    if (step.stage === "plan") {
      state.clonePlans++;
      const uuid = uuid7(Date.now() + nextUuid++);
      return {
        plan: {
          uuid,
          root: "s3://warehouse/fixture/" + uuid,
          metadata: "s3://warehouse/fixture/metadata/" + uuid,
          source_uuid: "00000000-0000-4000-8000-000000000001",
          snapshot: "1",
          schema_id: 0,
        },
      };
    }
    if (step.stage === "register") {
      state.cloneRegistrations.push(step.table.target);
      state.pendingCloneRegistrations.add(step.table.target);
      return { confirmed: false };
    }
    if (step.stage === "inspect") {
      return { confirmed: state.pendingCloneRegistrations.has(step.table.target) };
    }
    return { confirmed: false };
  };

  let accountRef: object | undefined;
  return {
    state,
    insertStep,
    reconcileData,
    clone,
    attachAccount(account: object) {
      accountRef = account;
    },
    streamSource: async (
      _warehouse: string,
      request: { namespace: string; table: string },
    ): Promise<StreamSourceProof> => {
      record("streamSource");
      state.streamSources++;
      const pin = tablePin(request.namespace, request.table);
      return {
        table_uuid: pin.tableUuid,
        snapshot_id: pin.snapshotId,
        schema_id: pin.schemaId,
      };
    },
    create: async (_warehouse: string, pending: PendingTable): Promise<number> => {
      record("create");
      state.createdTables.push(pending);
      state.upsertKey(pending.namespace, pending.table, {
        tableUuid: pending.operation,
        schemaId: 0,
        snapshotId: null,
      });
      return 0;
    },
    findCreated: async (_warehouse: string, pending: PendingTable): Promise<CreateProof | null> => {
      const found = state.createdTables.find(
        (table) => table.operation === pending.operation && table.physical === pending.physical,
      );
      return found === undefined ? null : { table_uuid: found.operation, schema_id: 0 };
    },
    alterColumns: async (
      _warehouse: string,
      pending: PendingColumns,
    ): Promise<ColumnChangeResult> => {
      record("alterColumns");
      state.columnChanges.push(pending);
      return {
        table_uuid: pending.physical,
        schema_id: (pending.expected_schema_id ?? 0) + 1,
        added_field_id: pending.change.kind === "add" ? 1001 : null,
        base_schema_id: pending.expected_schema_id ?? 0,
      };
    },
    streamCreate: async (pending: PendingStream): Promise<number> => {
      record("streamCreate:" + pending.operation);
      return 0;
    },
    remapUuids(uuids: Record<string, string>) {
      const mapping = new Map(
        Object.entries(uuids).map(([from, to]) => [from.toLowerCase(), to]),
      );
      const remapped = new Map<string, SyntheticTablePin>();
      for (const [key, pin] of pins.entries()) {
        const next = mapping.get(pin.tableUuid.toLowerCase());
        const translated = next === undefined ? pin : { ...pin, tableUuid: next };
        if (next !== undefined) pins.set(key, translated);
        remapped.set(key, translated);
      }
      return remapped;
    },
    executeQuery: async (
      _warehouse: string,
      query: {
        session: string;
        sql: string;
        allowed?: string[];
        startedMs?: number;
        ml?: unknown;
      },
    ): Promise<QueryResult> => {
      record("executeQuery");
      state.queryRequests.push({
        sql: query.sql,
        ...(query.ml === undefined ? {} : { ml: JSON.stringify(query.ml) }),
        readAuthorization: null,
      });
      if (query.ml !== undefined && accountRef !== undefined) {
        const bound = (
          accountRef as {
            state(): {
              call(input: unknown): {
                bound?: { kind?: string; request?: Record<string, unknown> };
              };
            };
          }
        ).state().call({
          op: "bind",
          started_ms: query.startedMs ?? Date.now(),
          session: query.session,
          sql: query.sql,
          operation: random128(),
          ...(query.allowed === undefined ? {} : { allowed: query.allowed }),
        });
        const request = bound.bound?.request;
        if (bound.bound?.kind !== "request" || request === undefined) {
          throw new CoreFailure({
            code: "CATALOG_VERSION_CHANGED",
            sqlstate: "40001",
            status: 409,
            message: "fixture bind failed",
          });
        }
        const ml = query.ml as { action: string };
        const proof = aiSourceProof({ ...request, ml } as never);
        const training = ml.action === "train" || ml.action === "train_classification";
        return {
          kind: "arrow",
          arrow: training ? bytesToBase64(new Uint8Array([9, 8, 7, 6])) : bytesToBase64(new Uint8Array([5, 4, 3, 2])),
          authorization:
            request.result_authorization === undefined || request.result_authorization === null
              ? null
              : JSON.stringify(request.result_authorization),
          aiProof: proof,
          contentType: training ? "application/octet-stream" : "application/vnd.apache.arrow.stream",
          mlMarker: training ? "train" : "infer",
          profile: JSON.stringify({ route: "warehouse", nodes: [] }),
        };
      }
      if (options.selectRows !== undefined) {
        return { kind: "arrow", arrow: bytesToBase64(options.selectRows()), profile: JSON.stringify({ route: "warehouse", nodes: [] }) };
      }
      return {
        kind: "arrow",
        arrow: bytesToBase64(new Uint8Array([1, 2])),
        profile: JSON.stringify({ route: "warehouse", nodes: [] }),
      };
    },
  };
}

export type PhysicalFixture = ReturnType<typeof createPhysicalFixture>;

/** Creates SyntheticTablePin for a table created by Harness's default fixture. */
export function registerCreatedTable(
  physical: PhysicalFixture,
  created: {
    operation: string;
    namespace?: string;
    table?: string;
    physical?: string;
    qualified?: string;
    display?: string;
  }[],
  table: string,
  namespace = "sales.raw",
): SyntheticTablePin {
  const name = table.toUpperCase();
  const row = created.find(
    (entry) =>
      entry.operation !== undefined &&
      ((entry.namespace !== undefined && entry.namespace.toUpperCase() === namespace.split(".")[0]!.toUpperCase() &&
        entry.table?.toUpperCase() === name) ||
        entry.qualified?.toUpperCase() === `${namespace}.${name}`.toUpperCase() ||
        entry.display?.toUpperCase() === name),
  );
  if (row === undefined) throw new Error(`fixture table not found: ${namespace}.${table}`);
  const pin = {
    tableUuid: row.operation,
    schemaId: 0,
    snapshotId: null,
  };
  physical.state.upsertKey(namespace, table, pin);
  if (
    typeof row.namespace === "string" &&
    typeof row.physical === "string" &&
    typeof row.table === "string"
  ) {
    physical.state.upsertKey(row.namespace, row.physical, pin);
    physical.state.upsertKey(row.namespace, row.table, pin);
  }
  return pin;
}

/** Simple S3-like in-memory listing fetch for stage fixtures. */
export function createStageFetch() {
  const state = {
    calls: 0,
    fail: false,
    restored: true,
    files: [{ name: "a.csv", etag: "v1", size: 3 }],
    lastAuthorization: "",
    lastUrl: "",
  };
  const fetch = async (input: RequestInfo | URL): Promise<Response> => {
    state.calls++;
    if (state.fail) return new Response("unavailable", { status: 500 });
    const request = input instanceof Request ? input : new Request(String(input));
    state.lastAuthorization = request.headers.get("authorization") ?? "";
    state.lastUrl = request.url;
    const url = new URL(request.url);
    if (request.method === "GET" && url.searchParams.get("list-type") === "2") {
      const prefix = url.searchParams.get("prefix") ?? "";
      const files = state.restored ? state.files : [];
      const items = files
        .map(
          (file) =>
            `<Contents><Key>${prefix}${file.name}</Key><Size>${file.size}</Size>` +
            `<ETag>${file.etag}</ETag><LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>`,
        )
        .join("");
      return new Response(`<ListBucketResult><IsTruncated>false</IsTruncated>${items}</ListBucketResult>`);
    }
    return new Response("not found", { status: 404 });
  };
  return { state, fetch };
}

export function newStageId(): string {
  return randomUUID().replaceAll("-", "");
}
