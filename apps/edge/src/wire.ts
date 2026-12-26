// DO間・エッジとDOの間の受け渡し。DOのRPCはErrorのcodeなどを運ばないので、エラーも値で返す。
import { CoreFailure, edgeError, errorBody } from "./core/wasm";
import type { CoreError, ResultSet } from "./core/types";
import type { GateResult } from "./warehouse/gate";

export type Outcome<T> = { ok: T } | { error: CoreError };

export async function capture<T>(f: () => T | Promise<T>): Promise<Outcome<T>> {
  try {
    return { ok: await f() };
  } catch (e) {
    const { status, body } = errorBody(e);
    return { error: { ...body, status } };
  }
}

export function unwrap<T>(o: Outcome<T>): T {
  if ("error" in o) throw new CoreFailure(o.error);
  return o.ok;
}

/**
 * ヘッダーに入れる名前（ウェアハウス名など）。引用符付きの識別子は日本語なども使えるが、ヘッダーの値は
 * ByteStringでなければならないので、パーセント符号化して入れ、読む側で戻す。
 */
export function encodeHeaderName(name: string): string {
  return encodeURIComponent(name);
}

export function decodeHeaderName(value: string | null): string | null {
  if (value === null) return null;
  try {
    return decodeURIComponent(value);
  } catch {
    return null;
  }
}

export const ARROW_STREAM = "application/vnd.apache.arrow.stream";

/** 文ごとの照合補助ID（小文字のUUIDv4）。クエリIDや権限判定には使わない。 */
export const LOWER_UUID_V4_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

export function isLowerUuidV4(value: unknown): value is string {
  return typeof value === "string" && LOWER_UUID_V4_PATTERN.test(value);
}

const GATE_SUBMIT_PREFIX = "shirokuma-gate-submit:1:";
const ACTIVE_SCOPE_PREFIX = "shirokuma-active-scope:1:";

/** 通常SQLの発行元セッションと照合補助IDを門へ内部で運ぶ。公開応答・監査には出さない。 */
export interface GateSubmitSession {
  session: string;
  clientRequestId?: string;
}

export function encodeGateSubmitSession(session: string, clientRequestId: string | undefined): string {
  if (clientRequestId === undefined) return session;
  return GATE_SUBMIT_PREFIX + JSON.stringify({ session, client_request_id: clientRequestId });
}

export function decodeGateSubmitSession(value: string): GateSubmitSession {
  if (!value.startsWith(GATE_SUBMIT_PREFIX)) return { session: value };
  let parsed: unknown;
  try {
    parsed = JSON.parse(value.slice(GATE_SUBMIT_PREFIX.length));
  } catch {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid internal gate session.");
  }
  if (typeof parsed !== "object" || parsed === null) {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid internal gate session.");
  }
  const { session, client_request_id: clientRequestId } = parsed as { session?: unknown; client_request_id?: unknown };
  if (typeof session !== "string" || session.length === 0 || !isLowerUuidV4(clientRequestId)) {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid internal gate session.");
  }
  return { session, clientRequestId };
}

/** 限定スコープの照会を、認証済みセッション自身が発行した通常SQLだけに絞る内部の目印。 */
export interface ActiveQueryScope {
  user: string;
  session: string;
}

export function encodeActiveQueryScope(user: string, session: string): string {
  return ACTIVE_SCOPE_PREFIX + JSON.stringify({ user, session });
}

export function decodeActiveQueryScope(value: string): ActiveQueryScope | null {
  if (!value.startsWith(ACTIVE_SCOPE_PREFIX)) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(value.slice(ACTIVE_SCOPE_PREFIX.length));
  } catch {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid active query scope.");
  }
  if (typeof parsed !== "object" || parsed === null) {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid active query scope.");
  }
  const { user, session } = parsed as { user?: unknown; session?: unknown };
  if (typeof user !== "string" || user.length === 0 || typeof session !== "string" || session.length === 0) {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid active query scope.");
  }
  return { user, session };
}

/** 文の後のセッションのウェアハウス（名前と、ウェアハウスのDOを引くオブジェクトID）。 */
export interface SessionWarehouse {
  name: string | null;
  id: string | null;
}

export function rowsResponse(
  route: "control" | "warehouse",
  rows: ResultSet,
  version: number,
  warehouse?: SessionWarehouse,
  operation?: string,
): Response {
  const headers: Record<string, string> = { "x-shirokuma-route": route, "x-shirokuma-authz-version": String(version) };
  const body: Record<string, unknown> = { route, version, columns: rows.columns, rows: rows.rows };
  // 状態を変えた制御プレーンの文の操作ID（SHOW OPERATIONS で状態を照会できる。仕様書 §3.6）。
  if (operation !== undefined) body.operation = operation;
  if (rows.object_id) headers["x-shirokuma-object-id"] = rows.object_id;
  if (warehouse !== undefined) {
    // セッションの今のウェアハウスの名前と、次のウェアハウスの文で `warehouse_id` として知らせる値（オブジェクトID。
    // 改名の後も同じ）。
    body.warehouse = warehouse.name;
    body.warehouse_id = warehouse.id;
    if (warehouse.name !== null) headers["x-shirokuma-warehouse"] = encodeHeaderName(warehouse.name);
    if (warehouse.id !== null) headers["x-shirokuma-warehouse-id"] = warehouse.id;
  }
  return Response.json(body, { headers });
}

export function errorResponse(e: unknown): Response {
  const { status, body } = errorBody(e);
  return Response.json(body, { status });
}

/** 門の結果をHTTPの応答にする（ウェアハウスのDOの fetch と、テストで使う）。 */
export function gateResponse(r: GateResult): Response {
  switch (r.kind) {
    case "rows":
      return rowsResponse("warehouse", r.rows, r.version);
    case "redirect":
      return Response.json({ redirect: r.warehouse }, { status: 307, headers: { "x-shirokuma-redirect": encodeHeaderName(r.warehouse) } });
    case "engine": {
      const headers = new Headers(r.response.headers);
      headers.delete("x-shirokuma-internal-mapping-pins");
      headers.delete("x-shirokuma-profile-ref");
      headers.delete("x-shirokuma-internal-ml");
      // エンジンは直接参照した表の版を返す。更新中の旧エンジンから内部の版も届いた場合だけ伏せる。
      // snapshot_id は64ビットなので、検査後にJSONを再構築しない。
      const pins = headers.get("x-shirokuma-pinned");
      if (pins !== null) {
        const tables = new Set(r.request.bindings.map(b => (b as {name: string}).name));
        try {
          const entries: unknown = JSON.parse(pins);
          if (!Array.isArray(entries) || !entries.every(p => typeof p?.name === "string" && tables.has(p.name))) {
            headers.delete("x-shirokuma-pinned");
          }
        } catch {
          headers.delete("x-shirokuma-pinned");
        }
      }
      if (!r.response.ok && r.request.profile_owners) {
        const owners = [...new Set(Object.values(r.request.profile_owners).flat())];
        // 上限超過は誰にも開示しない。エラーの本文は保存しない。
        headers.set("x-shirokuma-internal-profile", JSON.stringify({ error_owners: owners.length <= 80 ? owners : [] }));
      }
      headers.set("x-shirokuma-route", "warehouse");
      headers.set("x-shirokuma-query-id", r.queryId);
      if (r.request.query_tag) headers.set("x-shirokuma-query-tag", encodeHeaderName(r.request.query_tag));
      headers.set("x-shirokuma-authz-version", String(r.version));
      return new Response(r.response.body, { status: r.response.status, headers });
    }
  }
}
