import { afterEach, describe, expect, it, vi } from "vitest";
import type { AuditEvent } from "../src/audit";
import type { Entry, InsertEngineRequest, PipePreflightEntry } from "../src/core/types";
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

interface ListedFile {
  name: string;
  etag: string;
  size: number;
}

function stageStorage() {
  const state = {
    lists: 0,
    fail: false,
    files: [] as ListedFile[],
    byPath: {} as Record<string, ListedFile[]>,
    pathLists: {} as Record<string, number>,
  };
  const fetch = vi.fn(async (input: RequestInfo | URL) => {
    state.lists++;
    if (state.fail) return new Response("unavailable", { status: 500 });
    const request = input instanceof Request ? input : new Request(String(input));
    const prefix = new URL(request.url).searchParams.get("prefix") ?? "";
    const relative = prefix.replace(/^stages\/[^/]+\//, "");
    state.pathLists[relative] = (state.pathLists[relative] ?? 0) + 1;
    const files = Object.keys(state.byPath).length > 0 ? (state.byPath[relative] ?? []) : state.files;
    const items = files
      .map((file) =>
        `<Contents><Key>${prefix}${file.name}</Key><Size>${file.size}</Size>` +
        `<ETag>${file.etag}</ETag><LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>`)
      .join("");
    return new Response(`<ListBucketResult><IsTruncated>false</IsTruncated>${items}</ListBucketResult>`);
  });
  const setFile = (name: string, etag = "v1", size = 3) => {
    state.files = state.files.filter((file) => file.name !== name);
    state.files.push({ name, etag, size });
  };
  const clearFiles = () => {
    state.files = [];
  };
  const setPathFile = (path: string, name: string, etag = "v1", size = 3) => {
    const files = state.byPath[path] ?? [];
    state.byPath[path] = files.filter((file) => file.name !== name);
    state.byPath[path].push({ name, etag, size });
  };
  return { state, fetch, setFile, clearFiles, setPathFile };
}

function pipeEngine() {
  const state = {
    inspects: 0,
    prepares: 0,
    sends: 0,
    reconciles: 0,
    outcome: "committed" as "committed" | "unknown",
    prepared: [] as string[][],
  };
  const tableUuid = "00000000-0000-0000-0000-000000000117";
  const snapshotId = 7;
  const insert = {
    insertStep: async (_warehouse: string, request: InsertEngineRequest) => {
      if (request.stage === "inspect") {
        state.inspects++;
        const bound = JSON.parse(request.request ?? "{}") as {
          bindings?: { schema_id?: number; snapshot_id?: string | number | null }[];
        };
        const binding = bound.bindings?.[0] ?? {};
        return JSON.stringify({
          namespace: request.namespace,
          table: request.table,
          table_uuid: tableUuid,
          schema_id: binding.schema_id ?? 0,
          snapshot_id: binding.snapshot_id == null ? null : String(binding.snapshot_id),
          prefixes: ["warehouse/data/pipe-idle"],
          input: { request: request.request, plan: "{}" },
        });
      }
      if (request.stage === "prepare") {
        state.prepares++;
        const files = (request.copy?.sources ?? []).map((source) => source.file);
        state.prepared.push(files.map((file) => `${file.name}:${file.etag}:${file.size}`));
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
  const audit = (event: AuditEvent) => {
    events.push(structuredClone(event));
  };
  return { audit, events };
}

function pending(h: Harness): { runs: string[]; audits?: string[] } {
  return h.account["state"]().call({ op: "pipe_pending" });
}

function preflight(h: Harness, now: number): PipePreflightEntry[] {
  const reply = h.account["state"]().call({ op: "apply", entry: { type: "pipe_preflight", now } }) as {
    reply: { kind: string; pipes?: PipePreflightEntry[] };
  };
  expect(reply.reply.kind).toBe("pipe_preflight");
  return reply.reply.pipes ?? [];
}

function pipeTickCount(h: Harness): number {
  return h.log.entries.filter((entry: Entry) =>
    entry.type === "pipe_tick" || entry.type === "pipe_tick_selected").length;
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

async function createPipes(h: Harness, pipes: { name: string; table: string; path: string }[]): Promise<void> {
  const { admin } = await standardSetup(h);
  const sql = [
    ...pipes.map((pipe) => `CREATE TABLE ${pipe.table} (id NUMBER, email VARCHAR)`),
    "CREATE STAGE ST",
    ...pipes.map((pipe) =>
      `CREATE PIPE ${pipe.name} AUTO_INGEST=TRUE AS COPY INTO ${pipe.table} FROM @ST/${pipe.path}`),
  ].join("; ");
  await h.all(admin, sql);
}

function tick(h: Harness, clock: { now: number }): Promise<void> {
  clock.now += 60_000;
  return h.account.taskTick();
}

describe("Pipe preflight", () => {
  it("does not start the engine or write the journal for 1,500 empty cycles", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);
    const start = h.log.head();

    for (let i = 0; i < 1_500; i++) await tick(h, clock);

    expect(storage.state.lists).toBe(1_500);
    expect(engine.state.inspects).toBe(0);
    expect(engine.state.prepares).toBe(0);
    expect(engine.state.sends).toBe(0);
    expect(h.log.head()).toBe(start);
    expect(sink.events).toEqual([]);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
  }, 120_000);

  it("does not start the engine or write the journal for 1,500 already-ingested cycles", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    storage.setFile("a.csv", "v1", 3);
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);

    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["SUCCESS"]);
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toEqual([]);
    const head = h.log.head();
    const lists = storage.state.lists;
    const counts = { ...engine.state };

    for (let i = 0; i < 1_500; i++) await tick(h, clock);

    expect(storage.state.lists - lists).toBe(1_500);
    expect(engine.state.inspects).toBe(counts.inspects);
    expect(engine.state.prepares).toBe(counts.prepares);
    expect(engine.state.sends).toBe(counts.sends);
    expect(h.log.head()).toBe(head);
    expect(sink.events).toHaveLength(1);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
  }, 120_000);

  it("distinguishes new arrival, redelivery and same-name update and applies each target once", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);
    const start = h.log.head();

    await tick(h, clock);
    await tick(h, clock);
    expect(engine.state.inspects).toBe(0);
    expect(engine.state.sends).toBe(0);
    expect(h.log.head()).toBe(start);

    // New arrival: one engine call and one applied file.
    storage.setFile("a.csv", "v1", 3);
    await tick(h, clock);
    expect(engine.state.inspects).toBe(1);
    expect(engine.state.prepares).toBe(1);
    expect(engine.state.sends).toBe(1);
    expect(engine.state.prepared).toEqual([["in/a.csv:v1:3"]]);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["SUCCESS"]);
    const loadedHead = h.log.head();

    // Redelivery of the same name, ETag and size is not applied again.
    await tick(h, clock);
    expect(engine.state.inspects).toBe(1);
    expect(engine.state.sends).toBe(1);
    expect(h.log.head()).toBe(loadedHead);

    // Same-name update (new ETag and size) is a new target and applies once.
    storage.setFile("a.csv", "v2", 5);
    await tick(h, clock);
    expect(engine.state.prepares).toBe(2);
    expect(engine.state.sends).toBe(2);
    expect(engine.state.prepared.at(-1)).toEqual(["in/a.csv:v2:5"]);
    expect(sink.events).toHaveLength(2);
    const updatedHead = h.log.head();

    await tick(h, clock);
    expect(engine.state.sends).toBe(2);
    expect(h.log.head()).toBe(updatedHead);

    // A new file next to an already-ingested one applies only the new file.
    storage.setFile("b.csv", "b1", 7);
    await tick(h, clock);
    expect(engine.state.sends).toBe(3);
    expect(engine.state.prepared.at(-1)).toEqual(["in/b.csv:b1:7"]);
    expect(sink.events).toHaveLength(3);
    const bothHead = h.log.head();

    // Both files reappearing after an empty listing are still deduplicated.
    storage.clearFiles();
    await tick(h, clock);
    expect(engine.state.sends).toBe(3);
    expect(h.log.head()).toBe(bothHead);
    storage.setFile("a.csv", "v2", 5);
    storage.setFile("b.csv", "b1", 7);
    await tick(h, clock);
    expect(engine.state.sends).toBe(3);
    expect(h.log.head()).toBe(bothHead);
    expect(sink.events).toHaveLength(3);
  });

  it("records and audits a listing failure instead of treating it as empty", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);

    await tick(h, clock);
    expect(engine.state.inspects).toBe(0);
    expect(sink.events).toEqual([]);
    const beforeFailure = h.log.head();

    storage.state.fail = true;
    await tick(h, clock);
    expect(h.log.head()).toBeGreaterThan(beforeFailure);
    expect(sink.events).toHaveLength(1);
    expect(sink.events[0]).toMatchObject({
      execution_status: "FAIL",
      error_code: "INTERNAL_ERROR",
      profile: JSON.stringify({ route: "warehouse" }),
    });
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toEqual([]);
    const failedHead = h.log.head();

    // Recovering the listing with a file present retries and applies it once.
    storage.state.fail = false;
    storage.setFile("a.csv", "v1", 3);
    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["FAIL", "SUCCESS"]);
    expect(pending(h).runs).toEqual([]);
    expect(pending(h).audits).toEqual([]);
    const loadedHead = h.log.head();
    expect(loadedHead).toBeGreaterThan(failedHead);

    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(h.log.head()).toBe(loadedHead);
    expect(sink.events).toHaveLength(2);
  });

  it("continues reconciling an unfinished run without creating a new tick", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    storage.setFile("a.csv", "v1", 3);
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    engine.state.outcome = "unknown";
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipe(h);

    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(pending(h).runs).toHaveLength(1);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["UNKNOWN"]);
    const tickEntries = pipeTickCount(h);

    engine.state.outcome = "committed";
    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(engine.state.reconciles).toBe(1);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
    expect(sink.events.map((event) => event.execution_status)).toEqual(["UNKNOWN", "SUCCESS"]);
    expect(pipeTickCount(h)).toBe(tickEntries);

    const head = h.log.head();
    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(h.log.head()).toBe(head);
    expect(sink.events).toHaveLength(2);
  });

  it("launches only the arriving Pipe when another due Pipe is empty", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    storage.setPathFile("in/", "a.csv", "v1", 3);
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipes(h, [
      { name: "p_empty", table: "dst_empty", path: "empty/" },
      { name: "p_in", table: "dst_in", path: "in/" },
    ]);
    const beforePreflight = h.log.head();
    const due = preflight(h, clock.now);
    expect(h.log.head()).toBe(beforePreflight);
    expect(due).toHaveLength(2);
    const emptyId = due.find((entry) => entry.plan?.path === "empty/")!.pipe;
    const inId = due.find((entry) => entry.plan?.path === "in/")!.pipe;
    const start = h.log.head();

    await tick(h, clock);

    expect(engine.state.inspects).toBe(1);
    expect(engine.state.prepares).toBe(1);
    expect(engine.state.sends).toBe(1);
    expect(engine.state.prepared).toEqual([["in/a.csv:v1:3"]]);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["SUCCESS"]);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
    const entries = h.log.entries.slice(start);
    const selected = entries.filter((entry: Entry) => entry.type === "pipe_tick_selected");
    expect(selected).toHaveLength(1);
    expect(selected[0]).toMatchObject({ pipes: [inId] });
    expect(selected[0]?.type === "pipe_tick_selected" && selected[0].pipes).not.toContain(emptyId);
    expect(entries.some((entry: Entry) => entry.type === "pipe_tick")).toBe(false);
    h.restartAccount();
    expect(pending(h)).toEqual({ runs: [], audits: [] });
    expect(sink.events).toHaveLength(1);

    const head = h.log.head();
    await tick(h, clock);
    expect(engine.state.inspects).toBe(1);
    expect(engine.state.prepares).toBe(1);
    expect(engine.state.sends).toBe(1);
    expect(h.log.head()).toBe(head);
    expect(storage.state.pathLists["empty/"]).toBe(2);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
  });

  it("launches only the arriving Pipe when another due Pipe has only ingested files", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    storage.setPathFile("loaded/", "old.csv", "old1", 4);
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipes(h, [
      { name: "p_loaded", table: "dst_loaded", path: "loaded/" },
      { name: "p_in", table: "dst_in", path: "in/" },
    ]);
    const due = preflight(h, clock.now);
    expect(due).toHaveLength(2);
    const loadedId = due.find((entry) => entry.plan?.path === "loaded/")!.pipe;
    const inId = due.find((entry) => entry.plan?.path === "in/")!.pipe;

    const start = h.log.head();
    await tick(h, clock);
    expect(engine.state.sends).toBe(1);
    expect(engine.state.prepared).toEqual([["loaded/old.csv:old1:4"]]);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["SUCCESS"]);
    const first = h.log.entries.slice(start).filter((entry: Entry) => entry.type === "pipe_tick_selected");
    expect(first).toHaveLength(1);
    expect(first[0]).toMatchObject({ pipes: [loadedId] });

    storage.setPathFile("in/", "new.csv", "new1", 6);
    const loadedHead = h.log.head();
    await tick(h, clock);
    expect(engine.state.sends).toBe(2);
    expect(engine.state.prepared.at(-1)).toEqual(["in/new.csv:new1:6"]);
    expect(sink.events.map((event) => event.execution_status)).toEqual(["SUCCESS", "SUCCESS"]);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
    const second = h.log.entries.slice(loadedHead).filter((entry: Entry) => entry.type === "pipe_tick_selected");
    expect(second).toHaveLength(1);
    expect(second[0]).toMatchObject({ pipes: [inId] });
    expect(second[0]?.type === "pipe_tick_selected" && second[0].pipes).not.toContain(loadedId);

    const head = h.log.head();
    await tick(h, clock);
    expect(engine.state.sends).toBe(2);
    expect(engine.state.inspects).toBe(2);
    expect(h.log.head()).toBe(head);
    expect(pending(h)).toEqual({ runs: [], audits: [] });
  });

  it("replays a legacy pipe_tick entry without a selection by launching all due Pipes", async () => {
    const clock = { now: 1_700_000_000_000 };
    const storage = stageStorage();
    vi.stubGlobal("fetch", storage.fetch);
    const engine = pipeEngine();
    const sink = auditSink();
    const h = new Harness({ stage, insert: engine.insert, clock: () => clock.now, auditPipe: sink.audit });
    await createPipes(h, [
      { name: "p_one", table: "dst_one", path: "one/" },
      { name: "p_two", table: "dst_two", path: "two/" },
    ]);
    const start = h.log.head();

    h.account["apply"]({ type: "pipe_tick", now: clock.now });

    const runs = pending(h).runs;
    expect(runs).toHaveLength(2);
    const entries = h.log.entries.slice(start);
    expect(entries.filter((entry: Entry) => entry.type === "pipe_tick")).toHaveLength(1);
    expect(entries.some((entry: Entry) => entry.type === "pipe_tick_selected")).toBe(false);

    h.restartAccount();
    expect(pending(h).runs).toEqual(runs);
    expect(engine.state.inspects).toBe(0);
    expect(engine.state.sends).toBe(0);
  });
});
