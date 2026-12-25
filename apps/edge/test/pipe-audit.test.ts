import { afterEach, describe, expect, it, vi } from "vitest";
import type { AuditEvent } from "../src/audit";
import type { Entry, InsertEngineRequest } from "../src/core/types";
import { Harness, standardSetup } from "./harness";

const PROFILE = JSON.stringify({
  route: "warehouse",
  access: {
    direct: [],
    base: [],
    modified: [{ objectDomain: "TABLE", objectName: "SALES.RAW.DST", columns: [{ columnName: "ID" }] }],
  },
});

const stage = {
  STAGE_ENDPOINT: "https://storage.test",
  STAGE_BUCKET: "demo",
  STAGE_ACCESS_KEY_ID: "internal",
  STAGE_SECRET_ACCESS_KEY: "local-test",
  STAGE_ENCRYPTION_KEY: "2a".repeat(32),
};

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function stageListing(hasFile: boolean) {
  return vi.fn(async (input: RequestInfo | URL) => {
    const request = input instanceof Request ? input : new Request(String(input));
    const prefix = new URL(request.url).searchParams.get("prefix") ?? "";
    const item = hasFile
      ? `<Contents><Key>${prefix}a.csv</Key><Size>3</Size><ETag>"etag"</ETag>` +
        "<LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>"
      : "";
    return new Response(`<ListBucketResult><IsTruncated>false</IsTruncated>${item}</ListBucketResult>`);
  });
}

function pipeEngine(onSend?: () => void) {
  const state = { sends: 0, reconciles: 0, prepares: 0, outcome: "committed" as "committed" | "unknown" };
  const tableUuid = "00000000-0000-0000-0000-000000000117";
  const snapshotId = 7;
  const insert = {
    insertStep: async (_warehouse: string, request: InsertEngineRequest) => {
      if (request.stage === "inspect") {
        const bound = JSON.parse(request.request ?? "{}") as { bindings?: { schema_id?: number; snapshot_id?: string | number | null }[] };
        const binding = bound.bindings?.[0] ?? {};
        return JSON.stringify({
          namespace: request.namespace,
          table: request.table,
          table_uuid: tableUuid,
          schema_id: binding.schema_id ?? 0,
          snapshot_id: binding.snapshot_id == null ? null : String(binding.snapshot_id),
          prefixes: ["warehouse/data/pipe-audit"],
          input: { request: request.request, plan: "{}" },
        });
      }
      if (request.stage === "prepare") {
        state.prepares++;
        const files = (request.copy?.sources ?? []).map((source) => source.file);
        const report = JSON.stringify(
          files.map((file) => ({ file, status: "LOADED", parsed: 1, loaded: 1, errors: 0 })),
        );
        const operation = request.operation.replaceAll("-", "").toLowerCase();
        const body = JSON.stringify({
          updates: [{
            action: "add-snapshot",
            snapshot: {
              "snapshot-id": snapshotId,
              "parent-snapshot-id": null,
              "schema-id": 0,
              "timestamp-ms": 1700000000000,
              summary: {
                [`shirokuma.op.${operation}.0`]: "copy",
                "added-files-size": "123",
                "shirokuma.copy.files": report,
                "added-records": String(files.length),
              },
            },
          }],
        });
        return JSON.stringify({ body, rows: report, profile: PROFILE });
      }
      if (request.stage === "check_ctas_mappings") return "true";
      if (request.stage === "send") {
        state.sends++;
        onSend?.();
        return state.outcome === "unknown"
          ? '{"kind":"unknown"}'
          : JSON.stringify({ kind: "committed", version: { table_uuid: tableUuid, schema_id: 0, snapshot_id: snapshotId } });
      }
      throw new Error(`Unexpected Pipe insert stage: ${request.stage}`);
    },
    reconcileData: async () => {
      state.reconciles++;
      return JSON.stringify({ kind: "committed", version: { table_uuid: tableUuid, schema_id: 0, snapshot_id: snapshotId } });
    },
  };
  return { insert, state };
}

function auditSink() {
  const events: AuditEvent[] = [];
  const saved = new Map<string, AuditEvent>();
  const fail = { remaining: 0, status: undefined as AuditEvent["execution_status"] | undefined };
  const audit = (event: AuditEvent) => {
    events.push(structuredClone(event));
    if (fail.remaining > 0 && (fail.status === undefined || fail.status === event.execution_status)) {
      fail.remaining--;
      throw new Error("audit sink unavailable: secret-detail");
    }
    saved.set(event.event_id, structuredClone(event));
  };
  return { audit, fail, events, saved };
}

function pending(h: Harness): { runs: string[]; audits?: string[] } {
  return h.account["state"]().call({ op: "pipe_pending" });
}

async function createPipe(h: Harness): Promise<void> {
  const { admin } = await standardSetup(h);
  await h.all(
    admin,
    `CREATE TABLE dst (id NUMBER, email VARCHAR);
     CREATE STAGE ST;
     CREATE PIPE p AUTO_INGEST=TRUE AS COPY INTO dst FROM @ST/in/`,
  );
}

describe("Pipe audit delivery", () => {
  it("retries a failed success audit after restart with the same ID and profile without re-running COPY", async () => {
    const warns: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => warns.push(args.map(String).join(" ")));
    vi.stubGlobal("fetch", stageListing(true));
    const clock = { now: Date.now() };
    const startedAt = clock.now + 500;
    const finishedAt = startedAt + 1_500;
    const resentAt = finishedAt + 2_500;
    const engine = pipeEngine(() => { clock.now = finishedAt; });
    const sink = auditSink();
    sink.fail.remaining = 1;
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);
    clock.now = startedAt;

    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]!.start_time).toBe(startedAt);
    expect(sink.events[0]!.end_time).toBe(finishedAt);
    expect(sink.saved.size).toBe(0);
    expect(pending(h).runs).toEqual([]);
    const audits = pending(h).audits ?? [];
    expect(audits).toHaveLength(1);
    const runId = audits[0]!;
    expect(warns.some((line) => line.includes("pipe_audit_deferred"))).toBe(true);
    expect(warns.join("\n")).not.toContain("secret-detail");

    // 再起動後、次の tick を待たず最初の state 読み込みで本来の同期コールバックへ再送し ack する。
    const headBeforeRestart = h.log.head();
    clock.now = resentAt;
    h.restartAccount();
    expect(pending(h).audits).toEqual([]);
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(2);
    expect(sink.events[1]!.event_id).toBe(sink.events[0]!.event_id);
    expect(sink.events[1]!.execution_status).toBe("SUCCESS");
    expect(sink.events[1]!.profile).toBe(PROFILE);
    expect(sink.events[1]!.operation_id).toBe(runId);
    expect(sink.events[1]!.query_id).not.toBe(runId);
    expect(sink.events[1]!.start_time).toBe(startedAt);
    expect(sink.events[1]!.end_time).toBe(finishedAt);
    expect(sink.events[1]!.end_time).not.toBe(resentAt);
    expect(sink.saved.size).toBe(1);
    expect(sink.saved.get(sink.events[1]!.event_id)?.end_time).toBe(finishedAt);
    expect(h.log.head()).toBe(headBeforeRestart + 1);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "pipe_audit_ack" },
    });

    clock.now = resentAt + 500;
    await h.account.taskTick();
    expect(sink.events).toHaveLength(2);
    expect(engine.state.sends).toBe(1);
  });

  it("retries a reconciled success audit after restart with the same ID and profile without re-sending COPY", async () => {
    const warns: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => warns.push(args.map(String).join(" ")));
    vi.stubGlobal("fetch", stageListing(true));
    const clock = { now: Date.now() };
    const startedAt = clock.now + 500;
    const finishedAt = startedAt + 1_500;
    const resentAt = finishedAt + 2_500;
    const engine = pipeEngine();
    engine.state.outcome = "unknown";
    const sink = auditSink();
    sink.fail.status = "SUCCESS";
    sink.fail.remaining = 1;
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);
    clock.now = startedAt;

    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(engine.state.reconciles).toBe(0);
    expect(pending(h).runs).toHaveLength(1);
    expect(pending(h).audits).toEqual([]);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]!.execution_status).toBe("UNKNOWN");

    // The next tick reconciles the dispatched operation; only the terminal audit save fails.
    engine.state.outcome = "committed";
    clock.now = finishedAt;
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(engine.state.reconciles).toBe(1);
    expect(pending(h).runs).toEqual([]);
    const audits = pending(h).audits ?? [];
    expect(audits).toHaveLength(1);
    expect(sink.events).toHaveLength(2);
    expect(sink.events[1]!.execution_status).toBe("SUCCESS");
    expect(sink.events[1]!.start_time).toBe(startedAt);
    expect(sink.events[1]!.end_time).toBe(finishedAt);
    expect(sink.saved.get(sink.events[1]!.event_id)?.execution_status).toBe("UNKNOWN");
    expect(warns.join("\n")).not.toContain("secret-detail");

    // 再起動後、次の tick を待たず最初の state 読み込みで照合済み監査を再送し ack する。
    const headBeforeRestart = h.log.head();
    clock.now = resentAt;
    h.restartAccount();
    expect(engine.state.sends).toBe(1);
    expect(engine.state.reconciles).toBe(1);
    expect(pending(h).audits).toEqual([]);
    expect(sink.events).toHaveLength(3);
    expect(new Set(sink.events.map((event) => event.event_id)).size).toBe(1);
    expect(sink.events[2]!.start_time).toBe(startedAt);
    expect(sink.events[2]!.end_time).toBe(finishedAt);
    expect(sink.events[2]!.end_time).not.toBe(resentAt);
    const final = sink.saved.get(sink.events[0]!.event_id);
    expect(final?.execution_status).toBe("SUCCESS");
    expect(final?.profile).toBe(PROFILE);
    expect(final?.start_time).toBe(startedAt);
    expect(final?.end_time).toBe(finishedAt);
    expect(sink.saved.size).toBe(1);
    expect(h.log.head()).toBe(headBeforeRestart + 1);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "pipe_audit_ack" },
    });

    clock.now = resentAt + 500;
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(engine.state.reconciles).toBe(1);
    expect(pending(h).audits).toEqual([]);
    expect(sink.events).toHaveLength(3);
  });

  it("resends the same event ID when only the ack fails after the audit was saved", async () => {
    const warns: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => warns.push(args.map(String).join(" ")));
    vi.stubGlobal("fetch", stageListing(true));
    const clock = { now: Date.now() };
    const startedAt = clock.now + 500;
    const finishedAt = startedAt + 1_500;
    const resentAt = finishedAt + 2_500;
    const engine = pipeEngine(() => { clock.now = finishedAt; });
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);

    // 監査保存（コールバック）は成功し、その後の ack のジャーナル保存だけを失敗させる。
    const originalAppend = h.log.append.bind(h.log);
    let failAck = true;
    h.log.append = (version: number, entry: Entry) => {
      if (failAck && entry.type === "insert_step" && entry.action.stage === "pipe_audit_ack") {
        failAck = false;
        throw new Error("ack-only failure secret");
      }
      originalAppend(version, entry);
    };

    clock.now = startedAt;
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]!.start_time).toBe(startedAt);
    expect(sink.events[0]!.end_time).toBe(finishedAt);
    expect(sink.saved.size).toBe(1);
    expect(sink.saved.get(sink.events[0]!.event_id)?.end_time).toBe(finishedAt);
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toHaveLength(1);
    expect(warns.some((line) => line.includes("pipe_audit_ack_failed"))).toBe(true);
    expect(warns.join("\n")).not.toContain("ack-only failure secret");

    clock.now = resentAt;
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(2);
    expect(sink.events[1]!.event_id).toBe(sink.events[0]!.event_id);
    expect(sink.events[1]!.profile).toBe(PROFILE);
    expect(sink.events[1]!.start_time).toBe(startedAt);
    expect(sink.events[1]!.end_time).toBe(finishedAt);
    expect(sink.events[1]!.end_time).not.toBe(resentAt);
    expect(sink.saved.size).toBe(1);
    expect(sink.saved.get(sink.events[1]!.event_id)?.end_time).toBe(finishedAt);
    expect(pending(h).audits).toEqual([]);

    clock.now = resentAt + 500;
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(2);
  });

  it("does not audit a periodic run with no input files", async () => {
    vi.stubGlobal("fetch", stageListing(false));
    const engine = pipeEngine();
    const now = Date.now();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => now, auditPipe: sink.audit });
    await createPipe(h);
    const before = h.log.head();

    await h.account.taskTick();
    expect(engine.state.sends).toBe(0);
    expect(engine.state.prepares).toBe(0);
    expect(sink.events).toEqual([]);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
    expect(h.log.entries.slice(before).some((entry) =>
      entry.type === "insert_step" &&
      (entry.action.stage === "pipe_profile" || entry.action.stage === "pipe_audit_ack"))).toBe(false);

    await h.account.taskTick();
    expect(sink.events).toEqual([]);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
  });

  it("audits a failed Pipe once with the error code and fallback profile", async () => {
    vi.stubGlobal("fetch", stageListing(true));
    const engine = pipeEngine();
    const sink = auditSink();
    const clock = { now: Date.now() };
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE dst (id NUMBER, email VARCHAR);
       CREATE STAGE ST;
       CREATE PIPE p AUTO_INGEST=TRUE AS COPY INTO dst FROM @ST/in/`,
    );
    await h.ok(admin, "DROP TABLE dst");
    clock.now += 500;

    await h.account.taskTick();
    expect(engine.state.sends).toBe(0);
    expect(engine.state.prepares).toBe(0);
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toEqual([]);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]).toMatchObject({
      execution_status: "FAIL",
      error_code: "OBJECT_NOT_FOUND",
      profile: JSON.stringify({ route: "warehouse" }),
      user_name: "ACCOUNTADMIN",
      role_name: "ACCOUNTADMIN",
    });
    expect(sink.events[0]!.query_text).toContain("COPY INTO dst");
    expect(sink.events[0]!.end_time).toBeGreaterThanOrEqual(sink.events[0]!.start_time);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "pipe_audit_ack" },
    });
    const head = h.log.head();
    await h.account.taskTick();
    expect(sink.events).toHaveLength(1);
    expect(h.log.head()).toBe(head);
  });

  it("truncates the Pipe audit query text to 8192 characters", async () => {
    vi.stubGlobal("fetch", stageListing(true));
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, auditPipe: sink.audit });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE dst (id NUMBER, email VARCHAR);
       CREATE STAGE ST;
       CREATE PIPE p AUTO_INGEST=TRUE AS COPY${" ".repeat(9000)}INTO dst FROM @ST/in/`,
    );

    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]!.execution_status).toBe("SUCCESS");
    expect(sink.events[0]!.query_text).toHaveLength(8192);
    expect(sink.events[0]!.query_text.startsWith("COPY")).toBe(true);
  });

  it("leaves a Pipe audit pending and unacked when no audit sink is attached", async () => {
    vi.stubGlobal("fetch", stageListing(true));
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, auditPipe: sink.audit });
    await createPipe(h);
    Reflect.deleteProperty(h.account, "auditPipe");

    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toEqual([]);
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toHaveLength(1);
    expect(h.log.entries.some((entry) =>
      entry.type === "insert_step" && entry.action.stage === "pipe_audit_ack")).toBe(false);

    // Attaching the sink later delivers the deferred audit without re-running COPY.
    Object.defineProperty(h.account, "auditPipe", { value: sink.audit, configurable: true, writable: true });
    await h.account.taskTick();
    expect(engine.state.sends).toBe(1);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]!.execution_status).toBe("SUCCESS");
    expect(pending(h).audits).toEqual([]);
    expect(h.log.entries.at(-1)).toMatchObject({
      type: "insert_step",
      action: { stage: "pipe_audit_ack" },
    });
  });
});
