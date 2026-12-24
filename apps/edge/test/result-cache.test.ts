import { afterEach, describe, expect, it, vi } from "vitest";
import { tableFromArrays, tableToIPC } from "apache-arrow";
import { attachResults, firstPage, loadCachedResult, publishCacheHit, readPage, rememberCachedResult, missingPage, type PageObjects } from "../src/query/store";
import { resultCacheKey, resultFingerprint } from "../src/query/authorization";
import type { GateResult, WarehouseGate } from "../src/warehouse/gate";
import { gateResponse } from "../src/wire";
import { sessionKey } from "../src/app";
import { deferred, Harness, standardSetup } from "./harness";

const TTL = 86_400_000;
const queryId = "01234567-89ab-4def-8123-456789abcdef";
const nextId = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

function arrowBytes(): ArrayBuffer {
  const encoded = new Uint8Array(tableToIPC(tableFromArrays({ ID: Int32Array.from([1, 2]) }), "stream"));
  return encoded.buffer.slice(encoded.byteOffset, encoded.byteOffset + encoded.byteLength) as ArrayBuffer;
}

function result(sql = "SELECT 1", body: BodyInit = arrowBytes(), id = queryId, pinned?: string): Extract<GateResult, { kind: "engine" }> {
  return {
    kind: "engine",
    queryId: id,
    version: 1,
    request: {
      sql,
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
        time_dependent_policy: false,
      },
      result_cache: { enabled: true, eligible: true, tables: [], params: { TIMEZONE: "UTC" } },
    },
    response: new Response(body, {
      headers: {
        "x-shirokuma-internal-mapping-pins": "[]",
        "x-shirokuma-internal-profile": JSON.stringify({ nodes: [], truncated: false, access: { direct: [{ objectName: "T", columns: [{ columnName: "ID" }] }], base: [], modified: [] } }),
        ...(pinned === undefined ? {} : { "x-shirokuma-pinned": pinned }),
      },
    }),
  };
}

function fixture() {
  const data = new Map<string, Uint8Array>();
  const store: PageObjects & { data: Map<string, Uint8Array> } = {
    data,
    async put(key, bytes) {
      data.set(key, bytes);
    },
    async get(key) {
      return data.get(key) ?? null;
    },
  };
  return { data, store };
}

async function consume(response: Response) {
  return new Uint8Array(await response.arrayBuffer());
}

async function expectation(sql: string, request: Extract<GateResult, { kind: "engine" }>["request"]) {
  const fingerprint = await resultFingerprint(request);
  if (!fingerprint) throw new Error("missing result fingerprint");
  return { sql, fingerprint };
}

describe("結果キャッシュ", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("gate returns a cache hit with a fresh query ID and without starting the warehouse", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const key = await sessionKey(admin);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    const firstResponse = await firstPage(store, gate.warehouse, sql, first);
    const firstBytes = await consume(firstResponse);
    expect(firstResponse.headers.get("x-shirokuma-result-cache")).toBeNull();
    const requests = engine.received.length;
    const ensures = engine.ensures;
    const starts = engine.starts;
    // Inspector: the engine should be untouched by a cache hit.
    const second = await gate.submit(key, sql, false, undefined, undefined, store);
    if (second.kind !== "engine") throw Error("expected cache hit");
    expect(second.cache).toBeDefined();
    expect(second.queryId).not.toBe(first.queryId);
    expect(second.response.headers.get("x-shirokuma-result-cache")).toBe("HIT");
    expect(engine.received.length).toBe(requests);
    expect(engine.ensures).toBe(ensures);
    expect(engine.starts).toBe(starts);
    const hit = await firstPage(store, gate.warehouse, sql, second);
    expect(hit.headers.get("x-shirokuma-result-cache")).toBe("HIT");
    expect(hit.headers.get("x-shirokuma-query-id")).toBe(second.queryId);
    expect(await consume(hit)).toEqual(firstBytes);
    expect(store.data.has(`query-results/${gate.warehouse}/${second.queryId}/manifest`)).toBe(true);

    // The hit's new query ID can be read by RESULT_SCAN with the same expiry.
    const savedAuth = vi.fn(async () => {});
    const view = { name: "SHIROKUMA.HISTORY_INTERNAL.RESULT_SCAN_" + second.queryId.replaceAll("-", "").toUpperCase(), metadata: {} };
    await attachResults(store, gate.warehouse, key, [view], savedAuth, async () => "show");
    expect(savedAuth).toHaveBeenCalledTimes(2);
    expect((view as unknown as { saved: { pages: string[] } }).saved.pages.length).toBe(1);
  });

  it("does not reuse results when the session context or switch changes, and honours page_size", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const key = await sessionKey(admin);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    await consume(await firstPage(store, gate.warehouse, sql, first));

    // A paged query is not eligible for automatic reuse and still saves pages as before.
    const paged = await gate.submit(key, sql, false, undefined, undefined, store, 1);
    if (paged.kind !== "engine") throw Error("expected paged engine result");
    expect(paged.response.headers.get("x-shirokuma-result-cache")).toBeNull();
    const pagedResponse = await firstPage(store, gate.warehouse, sql, paged, 1);
    expect(pagedResponse.headers.get("x-shirokuma-first-page")).toBeTruthy();
    await consume(pagedResponse);

    // The paged query did not destroy the unpaged cache entry.
    await h.ok(admin, "ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'");
    const changed = await gate.submit(key, sql, false, undefined, undefined, store);
    if (changed.kind !== "engine") throw Error("expected engine result");
    expect(changed.cache).toBeUndefined();
    expect(engine.received.length).toBeGreaterThan(1);
    await consume(await firstPage(store, gate.warehouse, sql, changed));

    // Turning USE_CACHED_RESULT off stops both lookup and registration. Use a
    // session context that has never been cached before.
    await h.ok(admin, "ALTER SESSION SET USE_CACHED_RESULT = FALSE");
    await h.ok(admin, "ALTER SESSION SET TIMEZONE = 'America/New_York'");
    const disabled = await gate.submit(key, sql, false, undefined, undefined, store);
    if (disabled.kind !== "engine") throw Error("expected engine result");
    expect(disabled.cache).toBeUndefined();
    await consume(await firstPage(store, gate.warehouse, sql, disabled));
    const disabledAgain = await gate.submit(key, sql, false, undefined, undefined, store);
    if (disabledAgain.kind !== "engine") throw Error("expected engine result");
    expect(disabledAgain.cache).toBeUndefined();

    // Re-enabling does not find a result that was computed while disabled; the
    // first enabled execution registers it and the next one hits.
    await h.ok(admin, "ALTER SESSION UNSET USE_CACHED_RESULT");
    const reenabled = await gate.submit(key, sql, false, undefined, undefined, store);
    if (reenabled.kind !== "engine") throw Error("expected engine result");
    expect(reenabled.cache).toBeUndefined();
    await consume(await firstPage(store, gate.warehouse, sql, reenabled));
    const hit = await gate.submit(key, sql, false, undefined, undefined, store);
    if (hit.kind !== "engine") throw Error("expected cache hit");
    expect(hit.cache).toBeDefined();
    expect(hit.response.headers.get("x-shirokuma-result-cache")).toBe("HIT");
  });

  it("expires at exactly 24h, never extends on hit, and carries the original expiry to a hit query ID", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-01-01T00:00:00Z"));
    const { store } = fixture();
    const source = result();
    const bytes = await consume(await firstPage(store, "w", "SELECT 1", source));
    const key = await resultCacheKey("w", "SELECT 1", source.request);
    expect(key).toBeTruthy();
    const expected = await expectation("SELECT 1", source.request);
    const loaded = await loadCachedResult(store, "w", key!, expected, Date.now());
    expect(loaded?.bytes).toEqual(bytes);
    expect(loaded?.expires).toBe(Date.now() + TTL);

    // A hit manifest keeps the original expiry and does not overwrite the cache entry.
    await publishCacheHit(store, "w", nextId, {
      access: loaded!.access,
      expires: loaded!.expires,
      dataId: loaded!.resultId,
      ...(loaded!.profile === undefined ? {} : { profile: loaded!.profile }),
    });
    const hitManifest = JSON.parse(new TextDecoder().decode(store.data.get(`query-results/w/${nextId}/manifest`)!));
    expect(hitManifest.expires).toBe(Date.now() + TTL);
    expect(hitManifest.dataId).toBe(queryId);

    // Re-registering the same key must not extend the first expiry.
    vi.advanceTimersByTime(1_000);
    await rememberCachedResult(store, "w", key!, queryId, Date.now() + TTL);
    const still = await loadCachedResult(store, "w", key!, expected, Date.now());
    expect(still?.expires).toBe(new Date("2026-01-01T00:00:00Z").getTime() + TTL);

    vi.advanceTimersByTime(TTL - 1_001);
    expect(await loadCachedResult(store, "w", key!, expected, Date.now())).not.toBeNull();
    vi.advanceTimersByTime(1);
    expect(await loadCachedResult(store, "w", key!, expected, Date.now())).toBeNull();
  });

  it("falls back on corrupt, missing, or failed cache entries without truncating the result", async () => {
    const { store } = fixture();
    const source = result();
    const bytes = await consume(await firstPage(store, "w", "SELECT 1", source));
    const key = (await resultCacheKey("w", "SELECT 1", source.request))!;
    const expected = await expectation("SELECT 1", source.request);
    expect(await loadCachedResult(store, "w", key, expected)).not.toBeNull();

    const entry = [...store.data.keys()].find(key => key.includes("/cache/"))!;
    const saved = store.data.get(entry)!;
    store.data.set(entry, new TextEncoder().encode("{broken"));
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    store.data.set(entry, saved);

    const manifest = [...store.data.keys()].find(key => key.endsWith("/manifest"))!;
    const manifestBytes = store.data.get(manifest)!;
    store.data.delete(manifest);
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    store.data.set(manifest, manifestBytes);
    expect(await loadCachedResult(store, "w", key, expected)).not.toBeNull();

    // A failed cache-entry write leaves the normal result intact and simply misses next time.
    const failing: PageObjects = {
      async put(k, v) {
        if (k.includes("/cache/")) throw new Error("disk full");
        store.data.set(k, v);
      },
      async get(k) {
        return store.data.get(k) ?? null;
      },
    };
    const fresh = result("SELECT 2");
    const response = await firstPage(failing, "w", "SELECT 2", fresh);
    expect(await consume(response)).toBeInstanceOf(Uint8Array);
    const freshKey = await resultCacheKey("w", "SELECT 2", fresh.request);
    expect(await loadCachedResult(failing, "w", freshKey!, await expectation("SELECT 2", fresh.request))).toBeNull();
  });

  it("reads a hit page through RESULT_SCAN and rejects with missingPage after deletion", async () => {
    const { store } = fixture();
    const source = result();
    await consume(await firstPage(store, "w", "SELECT 1", source));
    const key = (await resultCacheKey("w", "SELECT 1", source.request))!;
    const loaded = (await loadCachedResult(store, "w", key, await expectation("SELECT 1", source.request)))!;
    await publishCacheHit(store, "w", nextId, {
      access: loaded.access,
      expires: loaded.expires,
      dataId: loaded.resultId,
      ...(loaded.profile === undefined ? {} : { profile: loaded.profile }),
    });
    const view = { name: "SHIROKUMA.HISTORY_INTERNAL.RESULT_SCAN_" + nextId.replaceAll("-", "").toUpperCase(), metadata: {} };
    await attachResults(store, "w", "s", [view], async () => {}, async () => "show");
    expect((view as unknown as { saved: { pages: string[] } }).saved.pages).toHaveLength(1);
    // Remove the underlying source page: the hit manifest must fail closed.
    store.data.delete(`query-results/w/${queryId}/0`);
    await expect(attachResults(store, "w", "s", [{ name: view.name, metadata: {} }], async () => {}, async () => "show"))
      .rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
    expect(missingPage().code).toBe("OBJECT_NOT_FOUND");
  });

  it("includes session database and schema IDs in the cache key", async () => {
    const base = result().request;
    const withContext = (database_id: string | undefined, schema_id: string | undefined) => ({
      ...base,
      result_cache: {
        ...base.result_cache!,
        ...(database_id === undefined ? {} : { database_id }),
        ...(schema_id === undefined ? {} : { schema_id }),
      },
    });
    const key = (await resultCacheKey("w", "SELECT 1", withContext("db1", "schema1")))!;
    expect(await resultCacheKey("w", "SELECT 1", withContext("db1", "schema1"))).toBe(key);
    expect(await resultCacheKey("w", "SELECT 1", withContext("db1", "schema2"))).not.toBe(key);
    expect(await resultCacheKey("w", "SELECT 1", withContext("db2", "schema1"))).not.toBe(key);
    expect(await resultCacheKey("w", "SELECT 1", withContext(undefined, undefined))).not.toBe(key);
  });

  it("rejects cache sources whose key, SQL/fingerprint, or bytes do not match", async () => {
    const { store } = fixture();
    const sql = "SELECT 1";
    const mine = result(sql);
    const expected = await expectation(sql, mine.request);
    const bytes = await consume(await firstPage(store, "w", sql, mine));
    const key = (await resultCacheKey("w", sql, mine.request))!;
    const manifestPath = `query-results/w/${queryId}/manifest`;
    const originalManifest = store.data.get(manifestPath)!;
    const parsed = JSON.parse(new TextDecoder().decode(originalManifest)) as { cacheKey?: string; bytesSha256?: string };
    expect(parsed.cacheKey).toBe(key);
    expect(parsed.bytesSha256).toMatch(/^[0-9a-f]{64}$/);
    expect((await loadCachedResult(store, "w", key, expected))?.bytes).toEqual(bytes);

    // Another user's valid result and another table snapshot are distinct cache sources.
    const other = result(sql, arrowBytes(), nextId);
    other.request.result_authorization = { ...other.request.result_authorization!, user_id: "other" };
    await consume(await firstPage(store, "w", sql, other));
    const otherKey = (await resultCacheKey("w", sql, other.request))!;
    expect(otherKey).not.toBe(key);
    const snapshotId = "bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const snapshot = result(sql, arrowBytes(), snapshotId);
    snapshot.request.result_cache = {
      ...snapshot.request.result_cache!,
      tables: [{
        namespace: "DB.S",
        table: "T",
        table_uuid: "00000000-0000-4000-8000-000000000001",
        snapshot_id: "1",
        generation: 5,
      }],
    };
    await consume(await firstPage(store, "w", sql, snapshot));
    const snapshotKey = (await resultCacheKey("w", sql, snapshot.request))!;
    expect(snapshotKey).not.toBe(key);

    const cacheEntryPath = `query-results/cache/w/${key}`;
    const savedEntry = store.data.get(cacheEntryPath)!;
    const pointTo = (resultId: string) => {
      store.data.set(cacheEntryPath, new TextEncoder().encode(JSON.stringify({ resultId, expires: Date.now() + TTL })));
    };
    pointTo(nextId);
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    pointTo(snapshotId);
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    store.data.set(cacheEntryPath, savedEntry);

    type RawManifest = { access: { sql: string; fingerprint: string }; cacheKey?: string; bytesSha256?: string };
    const editManifest = async (edit: (manifest: RawManifest) => void) => {
      const manifest = JSON.parse(new TextDecoder().decode(originalManifest)) as RawManifest;
      edit(manifest);
      store.data.set(manifestPath, new TextEncoder().encode(JSON.stringify(manifest)));
      return loadCachedResult(store, "w", key, expected);
    };
    expect(await editManifest((manifest) => { manifest.cacheKey = otherKey; })).toBeNull();
    expect(await editManifest((manifest) => { manifest.access.sql = "SELECT 2"; })).toBeNull();
    expect(await editManifest((manifest) => { manifest.access.fingerprint = "different"; })).toBeNull();
    store.data.set(manifestPath, originalManifest);
    store.data.set(`query-results/w/${queryId}/0`, new TextEncoder().encode("corrupt non-empty cached bytes"));
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    store.data.set(`query-results/w/${queryId}/0`, bytes);

    // Older manifests without the new fields remain readable for RESULT_SCAN and explicit pages,
    // but cannot be used as a cache source.
    const legacyManifest = JSON.parse(new TextDecoder().decode(originalManifest)) as RawManifest;
    delete legacyManifest.cacheKey;
    delete legacyManifest.bytesSha256;
    store.data.set(manifestPath, new TextEncoder().encode(JSON.stringify(legacyManifest)));
    expect(await loadCachedResult(store, "w", key, expected)).toBeNull();
    const fakeGate = { warehouse: "w", authorizePage: async () => {} } as unknown as WarehouseGate;
    const page = await readPage(store, fakeGate, "s", queryId, 0);
    expect(await consume(page)).toEqual(bytes);
    const view = { name: "SHIROKUMA.HISTORY_INTERNAL.RESULT_SCAN_" + queryId.replaceAll("-", "").toUpperCase(), metadata: {} };
    await attachResults(store, "w", "s", [view], async () => {}, async () => "show");
    expect((view as unknown as { saved: { pages: string[] } }).saved.pages).toHaveLength(1);
  });

  it("restores the exact validated pinned header on a cache hit and omits invalid or non-direct pins", async () => {
    const { store } = fixture();
    const pinned = '[{"name":"T","version":"9007199254740993"}]';
    const source = result("SELECT 1", arrowBytes(), queryId, pinned);
    source.request.bindings = [{ name: "T" }];
    await consume(await firstPage(store, "w", "SELECT 1", source));
    const manifestPath = `query-results/w/${queryId}/manifest`;
    const original = store.data.get(manifestPath)!;
    const key = (await resultCacheKey("w", "SELECT 1", source.request))!;
    const expected = await expectation("SELECT 1", source.request);
    const loaded = await loadCachedResult(store, "w", key, expected);
    expect(loaded?.pinned).toBe(pinned);
    expect((JSON.parse(new TextDecoder().decode(original)) as { pinned?: string }).pinned).toBe(pinned);

    const hitHeader = (value: string | undefined) => {
      const headers = new Headers({ "content-type": "application/vnd.apache.arrow.stream" });
      if (value !== undefined) headers.set("x-shirokuma-pinned", value);
      return gateResponse({
        kind: "engine",
        queryId: nextId,
        request: source.request,
        response: new Response(new Uint8Array(1), { status: 200, headers }),
        version: 1,
      }).headers.get("x-shirokuma-pinned");
    };
    expect(hitHeader(loaded?.pinned)).toBe(pinned);
    const editPinned = async (value: unknown) => {
      const manifest = JSON.parse(new TextDecoder().decode(original)) as { pinned?: unknown };
      manifest.pinned = value;
      store.data.set(manifestPath, new TextEncoder().encode(JSON.stringify(manifest)));
      return loadCachedResult(store, "w", key, expected);
    };
    expect((await editPinned(undefined))?.pinned).toBeUndefined();
    expect((await editPinned(42))?.pinned).toBeUndefined();
    expect((await editPinned("not-json"))?.pinned).toBe("not-json");
    expect(hitHeader("not-json")).toBeNull();
    expect(hitHeader('[{"name":"MAP","version":"1"}]')).toBeNull();
    store.data.set(manifestPath, original);
  });

  it("falls back to normal execution when cached source bytes are corrupted or the index points elsewhere", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const key = await sessionKey(admin);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    await consume(await firstPage(store, gate.warehouse, sql, first));
    const pageKey = `query-results/${gate.warehouse}/${first.queryId}/0`;
    const original = store.data.get(pageKey)!;
    store.data.set(pageKey, new TextEncoder().encode("broken non-empty cached bytes"));
    const beforeCorrupt = engine.received.length;
    const afterCorrupt = await gate.submit(key, sql, false, undefined, undefined, store);
    if (afterCorrupt.kind !== "engine") throw Error("expected fallback engine result");
    expect(afterCorrupt.cache).toBeUndefined();
    expect(afterCorrupt.response.headers.get("x-shirokuma-result-cache")).toBeNull();
    expect(engine.received.length).toBe(beforeCorrupt + 1);

    store.data.set(pageKey, original);
    const otherSql = "SELECT id FROM orders WHERE id = 1";
    const other = await gate.submit(key, otherSql, false, undefined, undefined, store);
    if (other.kind !== "engine") throw Error("expected other engine result");
    await consume(await firstPage(store, gate.warehouse, otherSql, other));
    const cacheKey = (await resultCacheKey(gate.warehouse, sql, first.request))!;
    store.data.set(
      `query-results/cache/${gate.warehouse}/${cacheKey}`,
      new TextEncoder().encode(JSON.stringify({ resultId: other.queryId, expires: Date.now() + TTL })),
    );
    const beforeSwap = engine.received.length;
    const afterSwap = await gate.submit(key, sql, false, undefined, undefined, store);
    if (afterSwap.kind !== "engine") throw Error("expected fallback engine result");
    expect(afterSwap.cache).toBeUndefined();
    expect(afterSwap.response.headers.get("x-shirokuma-result-cache")).toBeNull();
    expect(engine.received.length).toBe(beforeSwap + 1);
  });

  it("rejects a hit when permissions are revoked while publishing the new query manifest", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const key = await sessionKey(alice);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    await consume(await firstPage(store, gate.warehouse, sql, first));
    const before = engine.received.length;
    const started = deferred<undefined>();
    const release = deferred<undefined>();
    const slow: PageObjects = {
      async put(k, v, expires) {
        if (k.endsWith("/manifest") && new TextDecoder().decode(v).includes('"dataId"')) {
          started.resolve(undefined);
          await release.promise;
        }
        await store.put(k, v, expires);
      },
      get: (k) => store.get(k),
    };
    const pending = gate.submit(key, sql, false, undefined, undefined, slow);
    await started.promise;
    await h.ok(admin, "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst");
    release.resolve(undefined);
    await expect(pending).rejects.toMatchObject({
      code: expect.stringMatching(/^(OBJECT_NOT_FOUND|INSUFFICIENT_PRIVILEGES)$/),
    });
    expect(engine.received.length).toBe(before);
  });

  it("misses when the table changes while publishing the new query manifest", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const key = await sessionKey(alice);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    await consume(await firstPage(store, gate.warehouse, sql, first));
    const before = engine.received.length;
    const started = deferred<undefined>();
    const release = deferred<undefined>();
    const slow: PageObjects = {
      async put(k, v, expires) {
        if (k.endsWith("/manifest") && new TextDecoder().decode(v).includes('"dataId"')) {
          started.resolve(undefined);
          await release.promise;
        }
        await store.put(k, v, expires);
      },
      get: (k) => store.get(k),
    };
    const pending = gate.submit(key, sql, false, undefined, undefined, slow);
    await started.promise;
    await h.ok(admin, "ALTER TABLE sales.raw.orders ADD COLUMN extra BIGINT");
    release.resolve(undefined);
    const second = await pending;
    if (second.kind !== "engine") throw Error("expected fallback engine result");
    expect(second.cache).toBeUndefined();
    expect(second.response.headers.get("x-shirokuma-result-cache")).toBeNull();
    expect(engine.received.length).toBe(before + 1);
    expect(store.data.has(`query-results/${gate.warehouse}/${second.queryId}/manifest`)).toBe(false);
  });

  it("does not leave a hit manifest on the normal query ID when storage fails after writing", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    const key = await sessionKey(admin);
    const gate = h.gate("WH");
    const engine = h.engine("WH");
    const { store } = fixture();
    const sql = "SELECT id FROM orders ORDER BY id";
    const first = await gate.submit(key, sql, false, undefined, undefined, store);
    if (first.kind !== "engine") throw Error("expected engine result");
    await consume(await firstPage(store, gate.warehouse, sql, first));
    const before = engine.received.length;
    let wroteHit = false;
    const failing: PageObjects = {
      async put(k, v, expires) {
        await store.put(k, v, expires);
        if (k.endsWith("/manifest") && new TextDecoder().decode(v).includes('"dataId"')) {
          wroteHit = true;
          throw new Error("write acknowledgement lost");
        }
      },
      get: (k) => store.get(k),
    };
    const second = await gate.submit(key, sql, false, undefined, undefined, failing);
    if (second.kind !== "engine") throw Error("expected fallback engine result");
    expect(wroteHit).toBe(true);
    expect(second.cache).toBeUndefined();
    expect(second.response.headers.get("x-shirokuma-result-cache")).toBeNull();
    expect(engine.received.length).toBe(before + 1);
    expect(store.data.has(`query-results/${gate.warehouse}/${second.queryId}/manifest`)).toBe(false);
  });

  it("misses when the entry expires while publishing the new query manifest", async () => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    let now = Date.now();
    const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
    try {
      const key = await sessionKey(admin);
      const gate = h.gate("WH");
      const engine = h.engine("WH");
      const { store } = fixture();
      const sql = "SELECT id FROM orders ORDER BY id";
      const first = await gate.submit(key, sql, false, undefined, undefined, store);
      if (first.kind !== "engine") throw Error("expected engine result");
      await consume(await firstPage(store, gate.warehouse, sql, first));
      const before = engine.received.length;
      const started = deferred<undefined>();
      const release = deferred<undefined>();
      const slow: PageObjects = {
        async put(k, v, expires) {
          if (k.endsWith("/manifest") && new TextDecoder().decode(v).includes('"dataId"')) {
            now += TTL + 1;
            started.resolve(undefined);
            await release.promise;
          }
          await store.put(k, v, expires);
        },
        get: (k) => store.get(k),
      };
      const pending = gate.submit(key, sql, false, undefined, undefined, slow);
      await started.promise;
      release.resolve(undefined);
      const second = await pending;
      if (second.kind !== "engine") throw Error("expected fallback engine result");
      expect(second.cache).toBeUndefined();
      expect(second.response.headers.get("x-shirokuma-result-cache")).toBeNull();
      expect(engine.received.length).toBe(before + 1);
      expect(store.data.has(`query-results/${gate.warehouse}/${second.queryId}/manifest`)).toBe(false);
    } finally {
      clock.mockRestore();
    }
  });
});
