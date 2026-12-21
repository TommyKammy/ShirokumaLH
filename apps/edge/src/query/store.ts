import { edgeError } from "../core/wasm";
import type { WarehouseGate, GateResult } from "../warehouse/gate";
import { ARROW_STREAM, gateResponse } from "../wire";
import { savedQueryAccess, type SavedQueryAccess } from "./authorization";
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
}

export const missingPage = () => edgeError("OBJECT_NOT_FOUND", "Query result not found.");

export function pageLink(warehouse: string, id: string, index: number): string {
  return `/v1/query-results/${warehouse}/${id}/pages/${index}`;
}

function prefix(warehouse: string, id: string): string {
  return `query-results/${warehouse}/${id}/`;
}

export async function firstPage(
  objects: PageObjects,
  warehouse: string,
  sql: string,
  result: GateResult,
  rows?: number,
): Promise<Response> {
  if (result.kind !== "engine") return gateResponse(result);
  const access = await savedQueryAccess(sql, result.request, result.response);
  if (!access) return gateResponse(result);
  const expires = Date.now() + RESULT_TTL_MS;
  const path = prefix(warehouse, result.queryId);
  const response = gateResponse(result);
  const profile = response.headers.get("x-shirokuma-internal-profile");
  const publish = async (count: number) => {
    const manifest: Manifest = { access, count, expires, ...(profile && { profile }) };
    await objects.put(path + "manifest", encode(manifest), expires);
  };
  if (!rows) return saveStream(response, objects, path, expires, publish);
  const { first, count } = await writePages(response, rows, (i, bytes) => objects.put(path + i, bytes, expires));
  await publish(count);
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
  const bytes = await objects.get(path + index);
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
  publish: (count: number) => Promise<void>,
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
            await publish(1);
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
    const pages: string[] = [];
    for (let i = 0; i < manifest.count; i++) {
      const bytes = await objects.get(path + i);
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
