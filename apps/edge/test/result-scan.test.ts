import { afterEach, describe, expect, it, vi } from "vitest";
import {
  attachResults,
  firstPage,
  rememberQuery,
  rememberShow,
  RESULT_TTL_MS,
  type PageObjects,
} from "../src/query/store";
import type { GateResult } from "../src/warehouse/gate";
import { sessionKey } from "../src/app";
import { Harness, standardSetup } from "./harness";

const queryId = "01234567-89ab-cdef-0123-456789abcdef";
function engine(time = false, body: BodyInit = new Uint8Array([1, 2, 3])): GateResult {
  return {
    kind: "engine",
    queryId,
    version: 1,
    request: {
      sql: "SELECT 1",
      bindings: [],
      views: [],
      operation_id: null,
      child_id: 0,
      security: { user: "ALICE", role: "R", roles: ["R"] },
      result_authorization: {
        user_id: "a",
        primary_role_id: "r",
        effective_role_ids: ["r"],
        grants_version: 1,
        object_versions: [],
        time_dependent_policy: time,
      },
    },
    response: new Response(body, { headers: { "x-shirokuma-internal-mapping-pins": "[]" } }),
  };
}
function fixture() {
  const data = new Map<string, Uint8Array>();
  const store: PageObjects = {
    async put(k, v) {
      data.set(k, v);
    },
    async get(k) {
      return data.get(k) ?? null;
    },
  };
  const auth = vi.fn(async () => {});
  const read = (key = queryId.replaceAll("-", "").toUpperCase(), session = "s") =>
    attachResults(
      store,
      "w",
      session,
      [{ name: "SHIROKUMA.HISTORY_INTERNAL.RESULT_SCAN_" + key, metadata: {} }],
      auth,
      async () => "show",
    );
  return { data, store, auth, read };
}
describe("RESULT_SCAN", () => {
  afterEach(() => {
    vi.useRealTimers();
  });
  it("publishes only complete streams, checks twice, and expires at exactly 24h even if storage retains the bytes", async () => {
    vi.useFakeTimers();
    const { data, store, auth, read } = fixture();
    const response = await firstPage(store, "w", "SELECT 1", engine());
    expect(data.size).toBe(0);
    expect(new Uint8Array(await response.arrayBuffer())).toEqual(new Uint8Array([1, 2, 3]));
    vi.advanceTimersByTime(86_399_999);
    await read();
    expect(auth).toHaveBeenCalledTimes(2);
    vi.advanceTimersByTime(1);
    await expect(read()).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
  });
  it("keeps the initial Time Travel clock when storage delays the final RESULT_SCAN rebind", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const session = await sessionKey(admin);
    const gate = h.gate("WH");
    const { store } = fixture();
    const source = "SELECT 1 AS x";
    const saved = await gate.submit(session, source);
    if (saved.kind !== "engine") throw Error("expected a query");
    saved.response.headers.set("x-shirokuma-internal-mapping-pins", "[]");
    await (await firstPage(store, gate.warehouse, source, saved)).arrayBuffer();

    const started = Date.now();
    const get = store.get;
    store.get = async (key) => {
      vi.setSystemTime(started + 25);
      return get(key);
    };
    const sql = "SELECT o.id FROM orders AT(OFFSET => 0) o CROSS JOIN TABLE(RESULT_SCAN('" + saved.queryId + "')) s";
    const joined = await gate.submit(session, sql, false, undefined, undefined, store);
    if (joined.kind !== "engine") throw Error("expected a join");
    await joined.response.arrayBuffer();
    expect(Date.now()).toBeGreaterThan(started);
    expect(joined.request.bindings[0]).toMatchObject({ history: { started_ms: started } });
  });

  it("rejects expiry during the last authorization check", async () => {
    vi.useFakeTimers();
    const { store, auth, read } = fixture();
    await (await firstPage(store, "w", "SELECT 1", engine())).arrayBuffer();
    auth.mockResolvedValueOnce(undefined).mockImplementationOnce(async () => {
      vi.advanceTimersByTime(RESULT_TTL_MS);
    });
    await expect(read()).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
  });
  it("fails closed if authorization changes during materialization", async () => {
    const { store, auth, read } = fixture();
    await (await firstPage(store, "w", "SELECT 1", engine())).arrayBuffer();
    auth.mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error("revoked"));
    await expect(read()).rejects.toThrow("revoked");
  });
  it("only delivers the original stream on clock-dependent authorization or cancellation", async () => {
    const { store, data } = fixture();
    const response = await firstPage(store, "w", "SELECT 1", engine(true), 1);
    expect(response.headers.has("x-shirokuma-first-page")).toBe(false);
    expect((await response.arrayBuffer()).byteLength).toBe(3);
    const stream = new ReadableStream({
      start(c) {
        c.enqueue(new Uint8Array([1]));
      },
    });
    const reader = (await firstPage(store, "w", "SELECT 1", engine(false, stream))).body!.getReader();
    await reader.read();
    await reader.cancel();
    expect(data.size).toBe(0);
  });
  it("keeps LAST_QUERY_ID session-local and expires SHOW", async () => {
    vi.useFakeTimers();
    const { store, read } = fixture();
    await rememberShow(store, queryId, "SHOW TABLES", "show");
    await rememberQuery(store, "s", queryId);
    await read("LAST");
    await expect(read("LAST", "other")).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
    vi.advanceTimersByTime(RESULT_TTL_MS);
    await expect(read()).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
  });
});
