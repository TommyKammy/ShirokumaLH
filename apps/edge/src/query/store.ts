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
interface Manifest { access: SavedQueryAccess; count: number; expires: number }

export const missingPage = () => edgeError("OBJECT_NOT_FOUND", "Query result not found.");

export function pageLink(warehouse: string, id: string, index: number): string {
  return `/v1/query-results/${warehouse}/${id}/pages/${index}`;
}

function prefix(warehouse: string, id: string): string {
  return `query-results/${warehouse}/${id}/`;
}

export async function firstPage(objects: PageObjects, warehouse: string, sql: string, result: GateResult, rows?: number): Promise<Response> {
  if (!rows || result.kind !== "engine") return gateResponse(result);
  const access = await savedQueryAccess(sql, result.request, result.response);
  if (!access) return gateResponse(result);
  const expires = Date.now() + RESULT_TTL_MS;
  const path = prefix(warehouse, result.queryId);
  const response = gateResponse(result);
  const { first, count } = await writePages(response, rows, (i, bytes) => objects.put(path + i, bytes, expires));
  const manifest: Manifest = { access, count, expires };
  await objects.put(path + "manifest", new TextEncoder().encode(JSON.stringify(manifest)), expires);
  const headers = new Headers(response.headers);
  headers.delete("content-length");
  headers.set("cache-control", "private, no-store");
  // 1ページでも再取得できることを伝える。時刻依存の結果は保存せず、このURLを出さない。
  headers.set("x-shirokuma-first-page", pageLink(warehouse, result.queryId, 0));
  if (count > 1) headers.set("x-shirokuma-next-page", pageLink(warehouse, result.queryId, 1));
  return new Response(new Uint8Array(first), { headers });
}

export async function readPage(objects: PageObjects, gate: WarehouseGate, session: string, id: string, index: number): Promise<Response> {
  const path = prefix(gate.warehouse, id);
  const raw = await objects.get(path + "manifest");
  if (!raw) throw missingPage();
  const manifest = JSON.parse(new TextDecoder().decode(raw)) as Manifest;
  if (manifest.expires <= Date.now() || index >= manifest.count) throw missingPage();
  const bytes = await objects.get(path + index);
  if (!bytes) throw missingPage();
  await gate.authorizePage(session, manifest.access);
  if (manifest.expires <= Date.now()) throw missingPage();
  const headers = new Headers({ "content-type": ARROW_STREAM, "cache-control": "private, no-store", "x-shirokuma-query-id": id });
  if (index + 1 < manifest.count) headers.set("x-shirokuma-next-page", pageLink(gate.warehouse, id, index + 1));
  return new Response(new Uint8Array(bytes), { headers });
}
