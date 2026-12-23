import { edgeError } from "../core/wasm";
import type { WarehouseGate, GateResult } from "../warehouse/gate";
import { ARROW_STREAM, gateResponse } from "../wire";
import { resultCacheKey, savedQueryAccess, type SavedQueryAccess } from "./authorization";
import { writePages } from "./pages";

export interface PageObjects {
  put(key: string, bytes: Uint8Array, expires: number): Promise<void>;
  get(key: string): Promise<Uint8Array | null>;
}

export const RESULT_TTL_MS = 86_400_000;
interface Manifest {
  profile?: string;
  access: SavedQueryAccess;
  count: number;
  expires: number;
  /** キャッシュヒットの新IDが、元の結果のページを参照するための内部ID。 */
  dataId?: string;
  /** 元の結果を作ったときのキャッシュ索引キー。ヒット元の照合に必須。 */
  cacheKey?: string;
  /** 1ページの元バイト列のSHA-256。破損・取り違えの検知に使う。 */
  bytesSha256?: string;
  /** 検証済みの直接参照表の版ヘッダー。JSONとして再構築せず文字列のまま保持する。 */
  pinned?: string;
}

/** 結果キャッシュの索引。SQL・識別子・結果は保存しない（元の結果IDへの参照だけ）。 */
interface CacheEntry {
  resultId: string;
  expires: number;
}

export interface CachedResult {
  resultId: string;
  expires: number;
  access: SavedQueryAccess;
  profile?: string;
  pinned?: string;
  bytes: Uint8Array;
}

const MAX_CACHE_ENTRY_BYTES = 4096;
const MAX_MANIFEST_BYTES = 1024 * 1024;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export const missingPage = () => edgeError("OBJECT_NOT_FOUND", "Query result not found.");

export function pageLink(warehouse: string, id: string, index: number): string {
  return `/v1/query-results/${warehouse}/${id}/pages/${index}`;
}

function prefix(warehouse: string, id: string): string {
  return `query-results/${warehouse}/${id}/`;
}

function cachePath(warehouse: string, key: string): string {
  return `query-results/cache/${warehouse}/${key}`;
}

function validAccess(access: unknown): access is SavedQueryAccess {
  if (!access || typeof access !== "object") return false;
  const a = access as Partial<SavedQueryAccess>;
  return typeof a.sql === "string"
    && typeof a.fingerprint === "string"
    && (a.mappingPins === null || typeof a.mappingPins === "string")
    && (a.startedMs === undefined || Number.isFinite(a.startedMs));
}

function validPinnedHeader(value: unknown): value is string {
  return typeof value === "string"
    && value.length > 0
    && value.length <= MAX_MANIFEST_BYTES
    && /^[\x20-\x7E]+$/.test(value);
}

async function readCacheEntry(
  objects: PageObjects,
  warehouse: string,
  key: string,
  now: number,
): Promise<CacheEntry | null> {
  if (!/^[0-9a-f]{64}$/.test(key)) return null;
  const raw = await objects.get(cachePath(warehouse, key));
  if (!raw || raw.byteLength > MAX_CACHE_ENTRY_BYTES) return null;
  let value: unknown;
  try {
    value = JSON.parse(new TextDecoder().decode(raw));
  } catch {
    return null;
  }
  if (!value || typeof value !== "object") return null;
  const entry = value as Partial<CacheEntry>;
  if (typeof entry.resultId !== "string" || !UUID.test(entry.resultId)) return null;
  if (!Number.isSafeInteger(entry.expires) || entry.expires! <= now) return null;
  return { resultId: entry.resultId, expires: entry.expires! };
}

/** 元の結果を指すキャッシュ索引を保存する。既存の有効な索引より期限を延ばさない。 */
export async function rememberCachedResult(
  objects: PageObjects,
  warehouse: string,
  key: string,
  resultId: string,
  expires: number,
  now = Date.now(),
): Promise<void> {
  if (!/^[0-9a-f]{64}$/.test(key) || !UUID.test(resultId) || !Number.isSafeInteger(expires) || expires <= now) return;
  const existing = await readCacheEntry(objects, warehouse, key, now).catch(() => null);
  const effective = existing === null ? expires : Math.min(existing.expires, expires);
  if (effective <= now) return;
  await objects.put(cachePath(warehouse, key), encode({ resultId, expires: effective }), effective);
}

export interface CacheExpectation {
  sql: string;
  fingerprint: string;
}

/** キャッシュ候補を読む。欠損・破損・期限切れはすべて不一致として通常実行へ戻す。 */
export async function loadCachedResult(
  objects: PageObjects,
  warehouse: string,
  key: string,
  expected: CacheExpectation,
  now = Date.now(),
): Promise<CachedResult | null> {
  try {
    const entry = await readCacheEntry(objects, warehouse, key, now);
    if (!entry) return null;
    const path = prefix(warehouse, entry.resultId);
    const raw = await objects.get(path + "manifest");
    if (!raw || raw.byteLength > MAX_MANIFEST_BYTES) return null;
    let manifest: Manifest;
    try {
      manifest = JSON.parse(new TextDecoder().decode(raw)) as Manifest;
    } catch {
      return null;
    }
    if (!Number.isSafeInteger(manifest?.expires) || manifest.expires <= now || manifest.count !== 1) return null;
    if (!validAccess(manifest.access) || manifest.dataId !== undefined) return null;
    if (typeof manifest.cacheKey !== "string" || manifest.cacheKey !== key) return null;
    if (manifest.access.sql !== expected.sql || manifest.access.fingerprint !== expected.fingerprint) return null;
    if (typeof manifest.bytesSha256 !== "string" || !/^[0-9a-f]{64}$/.test(manifest.bytesSha256)) return null;
    const expires = Math.min(entry.expires, manifest.expires);
    if (expires <= now) return null;
    const bytes = await objects.get(path + "0");
    if (!(bytes instanceof Uint8Array) || bytes.byteLength === 0 || bytes.byteLength > MAX_SCAN_BYTES) return null;
    if (await digestBytes(bytes) !== manifest.bytesSha256) return null;
    const pinned = validPinnedHeader(manifest.pinned) ? manifest.pinned : undefined;
    return {
      resultId: entry.resultId,
      expires,
      access: manifest.access,
      ...(typeof manifest.profile === "string" ? { profile: manifest.profile } : {}),
      ...(pinned === undefined ? {} : { pinned }),
      bytes,
    };
  } catch {
    return null;
  }
}

/** ヒットした結果を新しいクエリIDでも再取得できるように、期限を延ばさず索引を書く。 */
export async function publishCacheHit(
  objects: PageObjects,
  warehouse: string,
  queryId: string,
  cache: { access: SavedQueryAccess; expires: number; dataId: string; profile?: string },
): Promise<void> {
  const manifest: Manifest = {
    access: cache.access,
    count: 1,
    expires: cache.expires,
    dataId: cache.dataId,
    ...(cache.profile === undefined ? {} : { profile: cache.profile }),
  };
  await objects.put(prefix(warehouse, queryId) + "manifest", encode(manifest), cache.expires);
}

function manifestDataPrefix(warehouse: string, id: string, manifest: Manifest): string {
  if (manifest.dataId === undefined) return prefix(warehouse, id);
  if (typeof manifest.dataId !== "string" || !UUID.test(manifest.dataId)) throw missingPage();
  return prefix(warehouse, manifest.dataId);
}

export async function firstPage(
  objects: PageObjects,
  warehouse: string,
  sql: string,
  result: GateResult,
  rows?: number,
): Promise<Response> {
  if (result.kind !== "engine") return gateResponse(result);
  if (result.cache) {
    const response = gateResponse(result);
    const headers = new Headers(response.headers);
    headers.delete("content-length");
    headers.set("cache-control", "private, no-store");
    headers.set("x-shirokuma-result-cache", "HIT");
    // 1本のbodyをそのまま流す。16MiBの結果をここで複製しない。
    return new Response(response.body, {
      status: response.status,
      statusText: response.statusText,
      headers,
    });
  }
  const access = await savedQueryAccess(sql, result.request, result.response);
  if (!access) return gateResponse(result);
  const expires = Date.now() + RESULT_TTL_MS;
  const path = prefix(warehouse, result.queryId);
  const response = gateResponse(result);
  const profile = result.profile ?? response.headers.get("x-shirokuma-internal-profile");
  const pinned = response.headers.get("x-shirokuma-pinned");
  const cacheKey = !rows && result.request.result_cache?.enabled && result.request.result_cache.eligible
    ? await resultCacheKey(warehouse, sql, result.request).catch(() => null)
    : null;
  const publish = async (count: number, resultBytes?: Uint8Array) => {
    const bytesSha256 = cacheKey && count === 1 && resultBytes ? await digestBytes(resultBytes) : undefined;
    const manifest: Manifest = {
      access,
      count,
      expires,
      ...(profile && { profile }),
      ...(pinned !== null ? { pinned } : {}),
      ...(cacheKey && bytesSha256 ? { cacheKey, bytesSha256 } : {}),
    };
    await objects.put(path + "manifest", encode(manifest), expires);
    if (cacheKey && bytesSha256) {
      try {
        await rememberCachedResult(objects, warehouse, cacheKey, result.queryId, expires);
      } catch {
        console.warn("Could not persist result cache entry");
      }
    }
  };
  if (!rows) return saveStream(response, objects, path, expires, publish);
  const { first, count } = await writePages(response, rows, (i, bytes) => objects.put(path + i, bytes, expires));
  await publish(count, first);
  const headers = new Headers(response.headers);
  headers.delete("content-length");
  headers.set("cache-control", "private, no-store");
  // 1ページでも再取得できることを伝える。時刻依存の結果は保存せず、このURLを出さない。
  headers.set("x-shirokuma-first-page", pageLink(warehouse, result.queryId, 0));
  if (count > 1) headers.set("x-shirokuma-next-page", pageLink(warehouse, result.queryId, 1));
  return new Response(new Uint8Array(first), { headers });
}

export async function readPage(
  objects: PageObjects,
  gate: WarehouseGate,
  session: string,
  id: string,
  index: number,
): Promise<Response> {
  const path = prefix(gate.warehouse, id);
  const raw = await objects.get(path + "manifest");
  if (!raw) throw missingPage();
  const manifest = JSON.parse(new TextDecoder().decode(raw)) as Manifest;
  if (manifest.expires <= Date.now() || index >= manifest.count) throw missingPage();
  const data = manifestDataPrefix(gate.warehouse, id, manifest);
  const bytes = await objects.get(data + index);
  if (!bytes) throw missingPage();
  await gate.authorizePage(session, manifest.access);
  if (manifest.expires <= Date.now()) throw missingPage();
  const headers = new Headers({
    "content-type": ARROW_STREAM,
    "cache-control": "private, no-store",
    "x-shirokuma-query-id": id,
  });
  if (index + 1 < manifest.count) headers.set("x-shirokuma-next-page", pageLink(gate.warehouse, id, index + 1));
  return new Response(new Uint8Array(bytes), { headers });
}

const MAX_SCAN_BYTES = 16 * 1024 * 1024;
const encode = (value: unknown) => new TextEncoder().encode(JSON.stringify(value));
async function digest(text: string) {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, "0")).join("");
}
async function digestBytes(bytes: Uint8Array) {
  const hash = await crypto.subtle.digest("SHA-256", bytes as unknown as BufferSource);
  return Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, "0")).join("");
}

export async function rememberQuery(objects: PageObjects, session: string, id: string) {
  const expires = Date.now() + RESULT_TTL_MS;
  await objects.put("query-results/last/" + (await digest(session)), encode({ id, expires }), expires);
}

export async function rememberShow(objects: PageObjects, id: string, sql: string, proof: string) {
  const expires = Date.now() + RESULT_TTL_MS;
  await objects.put("query-results/show/" + id, encode({ sql, fingerprint: await digest(proof), expires }), expires);
}

// Preserve the initial stream exactly. A failed or cancelled stream never
// publishes a manifest. The initial stream has no RESULT_SCAN size limit.
function saveStream(
  response: Response,
  objects: PageObjects,
  path: string,
  expires: number,
  publish: (count: number, bytes?: Uint8Array) => Promise<void>,
) {
  if (!response.body) return response;
  const reader = response.body.getReader();
  let parts: Uint8Array[] = [];
  let size = 0;
  const headers = new Headers(response.headers);
  // The client must see EOF only after the manifest is committed.
  headers.delete("content-length");
  headers.set("cache-control", "private, no-store");
  return new Response(
    new ReadableStream<Uint8Array>({
      async pull(controller) {
        const chunk = await reader.read();
        if (!chunk.done) {
          size += chunk.value.byteLength;
          if (size <= MAX_SCAN_BYTES) parts.push(chunk.value.slice());
          else parts = [];
          controller.enqueue(chunk.value);
          return;
        }
        if (size > 0 && size <= MAX_SCAN_BYTES) {
          const bytes = new Uint8Array(size);
          let offset = 0;
          for (const part of parts) {
            bytes.set(part, offset);
            offset += part.length;
          }
          parts = [];
          try {
            await objects.put(path + "0", bytes, expires);
            await publish(1, bytes);
          } catch {
            // An optional copy must not truncate a successful live query.
            console.warn("Could not persist query result");
          }
        }
        controller.close();
      },
      cancel: (reason) => reader.cancel(reason),
    }),
    { headers, status: response.status, statusText: response.statusText },
  );
}

function base64(bytes: Uint8Array) {
  let result = "";
  for (let start = 0; start < bytes.length; start += 24576) {
    result += btoa(String.fromCharCode(...bytes.subarray(start, start + 24576)));
  }
  return result;
}

export function savedView(view: unknown) {
  const v = view as { name?: string; metadata?: unknown };
  return v.metadata && v.name
    ? /^SHIROKUMA\.HISTORY_INTERNAL\.(RESULT_SCAN|GET_QUERY_OPERATOR_STATS|LAST_QUERY_ID)_(LAST|[0-9A-F]{32})$/.exec(
        v.name,
      )
    : null;
}

interface Show {
  sql: string;
  fingerprint: string;
  expires: number;
}

export async function attachResults(
  objects: PageObjects,
  warehouse: string,
  session: string,
  views: unknown[],
  authorize: (access: SavedQueryAccess) => Promise<void>,
  show: (sql: string) => Promise<string | undefined>,
) {
  let remaining = MAX_SCAN_BYTES;
  let deadline = Infinity;
  let last: Promise<{ id: string; expires: number } | null> | undefined;
  const checks: Array<() => Promise<unknown>> = [];
  const lookup = async <T extends { expires: number }>(key: string): Promise<T | null> => {
    const raw = await objects.get(key);
    if (!raw) return null;
    let value: T;
    try {
      value = JSON.parse(new TextDecoder().decode(raw)) as T;
    } catch {
      throw missingPage();
    }
    if (!Number.isSafeInteger(value?.expires) || value.expires <= Date.now()) throw missingPage();
    deadline = Math.min(deadline, value.expires);
    return value;
  };
  for (const view of views) {
    const match = savedView(view);
    if (!match) continue;
    const [, kind, key] = match;
    // All occurrences in one statement refer to a single session bookmark.
    if (key === "LAST" && !last) last = lookup("query-results/last/" + (await digest(session)));
    const id =
      key === "LAST"
        ? (await last)?.id
        : key!.toLowerCase().replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, "$1-$2-$3-$4-$5");
    if (kind === "LAST_QUERY_ID") {
      (view as { metadata: { rows: unknown[][] } }).metadata.rows = [[id ?? null]];
      continue;
    }
    if (!id || !/^[a-f0-9-]{36}$/.test(id)) throw missingPage();
    const path = prefix(warehouse, id);
    const manifest = await lookup<Manifest>(path + "manifest");
    if (!manifest) {
      const record = await lookup<Show>("query-results/show/" + id);
      if (!record || kind !== "RESULT_SCAN") throw missingPage();
      const check = async () => {
        const proof = await show(record.sql);
        if (!proof || (await digest(proof)) !== record.fingerprint) throw missingPage();
        return proof;
      };
      const proof = await check();
      remaining -= new TextEncoder().encode(proof).byteLength;
      if (remaining < 0) throw edgeError("FEATURE_NOT_SUPPORTED", "RESULT_SCAN exceeds the 16 MiB statement limit.");
      checks.push(check);
      Object.assign(view as object, { saved: { kind: "show", proof } });
      continue;
    }
    if (!Number.isSafeInteger(manifest.count) || manifest.count < 1 || !manifest.access) throw missingPage();
    await authorize(manifest.access);
    checks.push(() => authorize(manifest.access));
    if (kind === "GET_QUERY_OPERATOR_STATS") {
      if (!manifest.profile) throw missingPage();
      Object.assign(view as object, { saved: { kind: "profile", id, raw: manifest.profile } });
      continue;
    }
    const data = manifestDataPrefix(warehouse, id, manifest);
    const pages: string[] = [];
    for (let i = 0; i < manifest.count; i++) {
      const bytes = await objects.get(data + i);
      if (!bytes) throw missingPage();
      remaining -= bytes.byteLength;
      if (remaining < 0) throw edgeError("FEATURE_NOT_SUPPORTED", "RESULT_SCAN exceeds the 16 MiB statement limit.");
      pages.push(base64(bytes));
    }
    Object.assign(view as object, { saved: { kind: "arrow", pages } });
  }
  // Storage reads may span an authorization change.
  for (const check of checks) await check();
  if (deadline <= Date.now()) throw missingPage();
  return deadline;
}
