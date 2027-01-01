import { auditProfile } from "./query/timing";
// SQL文を1つ実行する（`POST /v1/sql` とMCPの `run_sql` で同じ経路を使う）。
//
// 振り分け（計画11、仕様書 §9）: エッジのcore.wasmでパースし、制御プレーンの文（SHOW・DESCRIBE・USE・管理系の
// DDL・DCL）はAccount DOへ、ウェアハウスの文はセッションのウェアハウスのDOへ送る。エッジは構文の誤りを早く
// 断るだけで、許可の判定はしない（最終的な許可はDOの中のcore.wasm。ADR-0001 §3）。トークンのスコープが許す
// 能力（`allowed`）も、DOの中で文の必要な能力と照らし合わせる（計画08）。
import { rememberQuery, rememberShow } from "./query/store";
import { Table, Utf8, makeData, makeVector, tableFromArrays, tableToIPC } from "apache-arrow";
import { type ExecuteResult, type UploadAdmission, type UploadResult, isOperationId, operationIdsForWarehouse } from "./account/service";
import type {
  PatAccess,
  PatCreateRequest,
  PatIssued,
  PatRevokeResult,
} from "./account/pat-store";
import { base64ToBytes } from "./account/export";
import { type AuditEvent, type AuditRoute, auditCommand, auditEvent, auditSession, auditStatement, audited, beginAudit } from "./audit";
import type { ExternalId } from "./auth/auth";
import type { AssistantRequest, AssistantStatus } from "./ai/assistant";
import type { Capability, SessionIdentity, SessionInfo, WorkbenchSession } from "./core/types";
import { type CoreWasm, type StatementActor, edgeError, uuid7 } from "./core/wasm";
import { checkDeadline, deadlineError, expiredDeadline } from "./mcp/deadline";
import { ARROW_STREAM, type Outcome, decodeHeaderName, encodeActiveQueryScope, encodeGateSubmitSession, encodeHeaderName, isLowerUuidV4, rowsResponse, unwrap } from "./wire";

/** Construct the single non-null UTF-8 status without Arrow's dynamic builder on Workers. */
function statusTable(status: string): Table {
  const bytes = new TextEncoder().encode(status);
  const data = makeData({ type: new Utf8(), length: 1, valueOffsets: Int32Array.of(0, bytes.length), data: bytes });
  return new Table({ status: makeVector(data) });
}

/** Account DOに読むだけの問い合わせをするときに待つ時間（ウェアハウスのDOの照合と同じ）。 */
export const ACCOUNT_LOOKUP_TIMEOUT_MS = 5_000;

/** Account DOの入口（RPC）。 */
export interface AccountApi {
  /** テスト用の簡易アダプタだけが省略する。 */
  beginAudit?(event: AuditEvent): Promise<Outcome<null>>;
  audit?(events: AuditEvent[]): Promise<Outcome<null>>;
  queryTargets?(session: string, actor?: StatementActor, cancel?: string): Promise<Outcome<import("./core/types").QueryTargets>>;
  openSession(session: string, user: string): Promise<Outcome<SessionInfo>>;
  devCreateUser(
    session: string,
    user: { name: string; subject: string; defaultRole?: string; noSecondaryRoles?: boolean },
  ): Promise<Outcome<null>>;
  ownsSession(session: string, id: ExternalId, userId: string): Promise<Outcome<boolean>>;
  /** 対話セッションの本人が固定ロールの PAT を発行する。 */
  patCreate?(session: string, request: PatCreateRequest): Promise<Outcome<PatIssued>>;
  /** PAT の要約を今の時刻・権限で確認し、使えるセッションを返す。 */
  patAccess?(tokenHash: string): Promise<Outcome<PatAccess | null>>;
  /** 本人の PAT を失効させる。 */
  patRevoke?(session: string, id: string): Promise<Outcome<PatRevokeResult>>;
  workbenchSession(session: string): Promise<Outcome<WorkbenchSession>>;
  sessionInfo(session: string): Promise<Outcome<SessionInfo>>;
  /** 隔離観測用のセッション検証（本人・外部ID・固定ロールか）。 */
  sessionIdentity?(session: string): Promise<Outcome<SessionIdentity>>;
  upload(session: string, request: UploadAdmission): Promise<Outcome<UploadResult>>;
  execute(session: string, sql: string, allowed?: Capability[], operationId?: string, actor?: StatementActor, queryId?: string, expectedVersion?: number, caller?: "SQL" | "WORKBENCH" | "CLI" | "MCP", deadlineMs?: number): Promise<Outcome<ExecuteResult>>;
  /** 認証済みの外部IDでセッションを開く（同じ鍵のセッションがあればそれを使う）。 */
  login(
    session: string,
    id: ExternalId,
    displayName: string | null,
  ): Promise<
    Outcome<
      | { kind: "session"; session: SessionInfo }
      | { kind: "registration"; registration: string }
      | { kind: "rejected"; reason: string }
    >
  >;
  /** セットアップ用の資格情報を示した人を最初の管理者にする（資格情報の検証はエッジで済ませる）。 */
  completeSetup(name: string, id: ExternalId, credential: string): Promise<Outcome<{ recovered: boolean }>>;
  /** 測定用。何もせずに返す。 */
  ping(): Promise<Outcome<null>>;
  /** ワークベンチのアシスタント状態（テスト用の簡易アダプタだけが省略する）。 */
  assistantStatus?(session: string): Promise<Outcome<AssistantStatus>>;
  /** ワークベンチのアシスタント呼び出し。汎用 invokeAi は公開せず、固定機能の専用入口にする。 */
  invokeAssistant?(session: string, request: AssistantRequest): Promise<Outcome<string>>;
}

export interface WarehouseOptions {
  actor?: StatementActor;
  pageRows?: number;
  redirected?: boolean;
  probe?: "with" | "without";
  allowed?: Capability[];
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。 */
  deadlineMs?: number;
}

/** 文を実行するのに要るもの。 */
export interface StatementDeps {
  transaction?: ReturnType<typeof import("./node/transactions").transactions>;
  results?: import("./query/store").PageObjects;
  core: CoreWasm;
  account: AccountApi;
  activeQueries?(warehouse: string, user: string, operate: boolean, cancel?: string): Promise<Response>;
  resultPage?(warehouse: string, session: string, id: string, index: number): Promise<Response>;
  /** ウェアハウスのDO（オブジェクトIDで引く）に文を送る。応答は wire.ts の gateResponse の形。 */
  warehouse(id: string, session: string, sql: string, options?: WarehouseOptions): Promise<Response>;
  /** 大きすぎて応答ヘッダーに載らない内部プロファイルを、同じ文の query_id で取り出す。 */
  profile?(warehouse: string, queryId: string, session: string): Promise<string | null>;
  /** Account DOへの読むだけの問い合わせの待ち時間（既定 5秒）。 */
  accountLookupTimeoutMs?: number;
}

/**
 * Account DOの応答を値にする。通信に失敗したら AUTHORIZATION_UNAVAILABLE（推測で進めない。仕様書 §4.3の13）。
 * `timeoutMs` は読むだけの問い合わせにだけ付ける（状態を変える文は、打ち切っても結果が分からなくなるだけなので待つ）。
 */
export async function fromAccount<T>(
  call: () => Promise<Outcome<T>>,
  timeoutMs?: number,
  deadlineMs?: number,
): Promise<T> {
  if (deadlineMs !== undefined && Date.now() >= deadlineMs) throw deadlineError();
  let outcome: Outcome<T>;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let byDeadline = false;
  let deadlineTimedOut = false;
  let waitMs = timeoutMs;
  if (deadlineMs !== undefined) {
    const left = deadlineMs - Date.now();
    if (waitMs === undefined || left < waitMs) {
      waitMs = left;
      byDeadline = true;
    }
  }
  try {
    const p = call();
    outcome =
      waitMs === undefined
        ? await p
        : await Promise.race([
            p,
            new Promise<never>((_, reject) => {
              timer = setTimeout(() => {
                if (byDeadline) deadlineTimedOut = true;
                reject(new Error(byDeadline ? "MCP deadline reached" : `no answer in ${waitMs} ms`));
              }, waitMs);
            }),
          ]);
  } catch (e) {
    if (deadlineTimedOut) throw deadlineError();
    throw edgeError(
      "AUTHORIZATION_UNAVAILABLE",
      `The authorization source (Account DO) is unavailable: ${e instanceof Error ? e.message : String(e)}`,
    );
  } finally {
    clearTimeout(timer);
  }
  return unwrap(outcome);
}

/** ウェアハウスのオブジェクトID（32桁の16進）。ほかの値でウェアハウスのDOを作らない。 */
export function isWarehouseId(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{32}$/.test(value);
}

interface StatementOptions {
  warehouseId?: string | null;
  allowed?: Capability[];
  operationId?: string | undefined;
  pageRows?: number;
  expectedVersion?: number;
  route?: AuditRoute;
  /** MCPの認証直後は取得済みのセッションを使う。 */
  session?: SessionInfo;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。通常のHTTP SQLでは未指定。 */
  deadlineMs?: number;
  /** クライアントが文ごとに付ける照合補助ID（小文字のUUIDv4）。 */
  clientRequestId?: string;
}

/**
 * 文を1つ実行し、HTTPの応答を返す（制御プレーンの結果はJSON、エンジンの結果はArrow IPC）。
 * `warehouseId` は利用者が前の応答で知ったウェアハウスのオブジェクトID（なければAccount DOに聞く）。
 */
export async function runStatement(
  d: StatementDeps,
  key: string,
  sql: string,
  options: StatementOptions = {},
): Promise<Response> {
  if (!d.account.audit) return stripProfile(await executeStatement(d, key, sql, options));
  const event = auditEvent("QUERY", options.route ?? "SQL");
  return audited(d.account, event, async () => {
    // USE ROLE や ALTER SESSION による変更の前に、実行者とセッションの文脈を確定する。
    const session = options.session ?? await fromAccount(
      () => d.account.sessionInfo(key), d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS, options.deadlineMs,
    );
    auditSession(event, session);
    auditStatement(event, sql, options.operationId);
    const execute = (text: string, operationId?: string) => executeStatement(d, key, text, { ...options, session, operationId }, event);
    // Every internal source read needs a distinct audit/query ID and the
    // complete bounded result, independent of the caller's response paging.
    const readInput = (text: string) => {
      const child = auditEvent("QUERY", options.route ?? "SQL");
      auditSession(child, session);
      auditStatement(child, text, undefined);
      const input = { ...options, session };
      delete input.operationId;
      delete input.pageRows;
      delete input.clientRequestId;
      return audited(d.account, child, async () =>
        stripProfile(await executeStatement(d, key, text, input, child), child));
    };
    const res = stripProfile(await (d.transaction
      ? d.transaction(d.core,key,sql,session,options.operationId,execute,options.allowed,auditActor(event),readInput)
      : execute(sql,options.operationId)), event);
    if (d.results && res.ok && !expiredDeadline(options.deadlineMs)) {
      // A failed session bookmark must not turn a committed DML into a retry.
      try {
        await rememberQuery(d.results, key, res.headers.get("x-shirokuma-query-id") ?? event.query_id);
      } catch {
        console.warn("Could not persist LAST_QUERY_ID");
      }
    }
    if (res.headers.has("x-shirokuma-query-id")) return res;
    const response = new Response(res.body, res);
    response.headers.set("x-shirokuma-query-id", event.query_id);
    return response;
  });
}

// 門からの内部ヘッダーには境界ごとの所有ロール ID と未開示の統計がある。
// 公開応答（MCP、ページングの初回を含む）に転送しない。
export function stripProfile(res: Response, event?: AuditEvent): Response {
  const header = "x-shirokuma-internal-profile";
  const ref = "x-shirokuma-profile-ref";
  const value = res.headers.get(header);
  if (event) event.profile = auditProfile(res, value ?? event.profile);
  if (value === null && !res.headers.has(ref)) return res;
  const headers = new Headers(res.headers);
  headers.delete(header);
  headers.delete(ref);
  return new Response(res.body, { status: res.status, statusText: res.statusText, headers });
}

function auditActor(event?: AuditEvent): StatementActor | undefined {
  return event?.user_id ? { userId: event.user_id, role: event.role_name } : undefined;
}

async function executeStatement(
  d: StatementDeps, key: string, sql: string, options: StatementOptions, event?: AuditEvent,
): Promise<Response> {
  const { operationId } = options;
  checkDeadline(options.deadlineMs);
  if (operationId !== undefined && !isOperationId(operationId)) {
    throw edgeError("INVALID_PARAMETER_VALUE", "The operation ID must be a UUID (UUIDv7).");
  }
  // 早期の振り分けと拒否（構文の誤りはDOに送らない）。
  const command = d.core.call({ op: "classify", sql });
  const { route, cancel_query, insert_values, insert_select, simple_delete, simple_update, truncate, ctas, ai_sql, ml } = command;
  const aiSql = ai_sql !== undefined && ai_sql !== null;
  const mlStatement = ml !== undefined && ml !== null;
  const maintenance = command.maintenance === true;
  // An omitted operation ID still needs durable admission: without the original
  // query ID in the journal a lost commit reply cannot be indexed on recovery.
  const dataWrite = command.merge || command.overwrite || command.copy_into || command.copy_export || insert_values || insert_select || simple_delete || simple_update || truncate || maintenance || command.wap_write || command.wap_audit || command.wap_publish || command.wap_discard;
  const operation = operationId ?? (dataWrite || ctas ? uuid7() : undefined);
  if (event) {
    if (operation) event.operation_id = operation.toLowerCase();
    auditCommand(event, command);
    await beginAudit(d.account, event);
    // 遅い監査開始から戻っても、期限切れなら新しい実行を始めない。
    checkDeadline(options.deadlineMs);
  }
  if (options.expectedVersion !== undefined && !command.clone_object && !/^\s*(?:UN)?DROP\s+TABLE\s/i.test(sql)) {
    throw edgeError("INVALID_PARAMETER_VALUE", "expected_version is only supported for CLONE, DROP TABLE and UNDROP TABLE.");
  }
  if ((command.files === "Put" || command.files === "Get") && options.route !== "CLI") {
    throw edgeError("FEATURE_NOT_SUPPORTED", "PUT and GET require the CLI.");
  }
  if ((command.stage_select || aiSql || mlStatement) && operationId !== undefined) throw operationIdsForWarehouse();
  if (cancel_query !== undefined) {
    if (operationId !== undefined) throw operationIdsForWarehouse();
    const allowed = options.allowed;
    const broad = allowed === undefined || (allowed.includes("admin") && allowed.includes("read"));
    // PAT とデバイスの sql:read は、自分の認証済みセッションが発行した
    // client_request_id 付き通常SQLだけを中止できる。admin+read の現行権限は変えない。
    if (allowed !== undefined && !broad && (!allowed.includes("read") || allowed.includes("admin"))) {
      throw edgeError("INSUFFICIENT_PRIVILEGES", "Administrative scope is required.");
    }
    checkDeadline(options.deadlineMs);
    return queryControl(d, key, cancel_query, auditActor(event), allowed);
  }
  if (ctas || route === "control" || dataWrite || command.stage_select || aiSql || mlStatement) {
    checkDeadline(options.deadlineMs);
    const queryId = event?.query_id ?? crypto.randomUUID();
    const caller = options.route === "WEB" ? "WORKBENCH" : options.route ?? "SQL";
    const r = await fromAccount(() => aiSql || mlStatement
      ? d.account.execute(key, sql, options.allowed, operation, auditActor(event), queryId, options.expectedVersion, caller, options.deadlineMs)
      : d.account.execute(key, sql, options.allowed, operation, auditActor(event), queryId, options.expectedVersion, undefined, options.deadlineMs));
    if (event && r.profile) event.profile = r.profile;
    if (event && r.executedOn) {
      event.warehouse_id = r.executedOn;
      if (options.session?.warehouse_id === r.executedOn) event.warehouse_name = options.session.warehouse ?? "";
    }
    if (r.kind === "stage_arrow") {
      const headers = new Headers({
        "cache-control": "no-store",
        "content-type": ARROW_STREAM,
        "x-shirokuma-route": "warehouse",
        "x-shirokuma-authz-version": String(r.version),
        "x-shirokuma-query-id": queryId,
      });
      return new Response(base64ToBytes(r.arrow) as unknown as BodyInit, { headers });
    }
    if (r.kind === "merge" || r.kind === "insert" || r.kind === "delete" || r.kind === "update" || r.kind === "truncate" || r.kind === "maintenance") {
      const headers = new Headers({
        "content-type": ARROW_STREAM,
        "x-shirokuma-route": "warehouse",
        "x-shirokuma-authz-version": String(r.version),
        "x-shirokuma-operation-id": r.operation,
        "x-shirokuma-query-id": r.queryId,
      });
      if (r.queryTag) headers.set("x-shirokuma-query-tag", encodeHeaderName(r.queryTag));
      if (r.kind === "truncate" && r.missing) {
        headers.set("content-type", "application/json");
        return Response.json({route: "warehouse", version: r.version, columns: [{name: "status", type: "text"}], rows: [[r.status]]}, {headers});
      }
      const table = r.kind === "truncate" || r.kind === "maintenance" ? statusTable(r.status)
        : r.kind === "merge" ? tableFromArrays({
          "number of rows inserted": BigInt64Array.of(BigInt(r.counts[0]!)),
          "number of rows updated": BigInt64Array.of(BigInt(r.counts[1]!)),
          "number of rows deleted": BigInt64Array.of(BigInt(r.counts[2]!)),
        })
        : tableFromArrays({ [r.kind === "update" ? "number of rows updated"
          : r.kind === "delete" ? "number of rows deleted" : "number of rows inserted"]: BigInt64Array.of(BigInt(r.rows)) });
      return new Response(new Uint8Array(tableToIPC(table, "stream")), { headers });
    }
    if (r.kind === "rows") {
      if (r.ticket) return Response.json({ transfer: r.ticket }, { headers: {
        "cache-control": "no-store", "x-shirokuma-route": "control", "x-shirokuma-transfer": "1",
      } });
      if (event?.event_type === "RECONCILE") {
        const state = r.rows.rows[0]?.[1];
        if (typeof state === "string" && /^[A-Z_]{1,32}$/.test(state)) {
          event.profile = JSON.stringify({ route: "control", operation_state: state });
        }
      }
      if (d.results && r.show) await rememberShow(d.results, queryId, sql, r.show);
      const response = rowsResponse(route, r.rows, r.version, { name: r.warehouse, id: r.warehouse_id }, r.operation);
      if (r.operation) response.headers.set("x-shirokuma-operation-id", r.operation);
      if (ctas || command.copy_into || command.copy_export || command.wap_write || command.wap_audit || command.wap_publish || command.wap_discard) response.headers.set("x-shirokuma-query-id", queryId);
      return response;
    }
    if (operationId !== undefined) throw operationIdsForWarehouse();
    checkDeadline(options.deadlineMs);
    return runOnWarehouse(d, key, sql, r.warehouse_id, options.allowed, options.pageRows, event, options.session, options.deadlineMs, options.clientRequestId);
  }
  if (operationId !== undefined) throw operationIdsForWarehouse();
  // ウェアハウスのDOが写しのセッションと照らし合わせ、違えば正しいウェアハウスを返す。
  let warehouse = isWarehouseId(options.warehouseId) ? options.warehouseId : null;
  warehouse ??= (options.session ??
    await fromAccount(
      () => d.account.sessionInfo(key), d.accountLookupTimeoutMs ?? ACCOUNT_LOOKUP_TIMEOUT_MS, options.deadlineMs,
    )
  ).warehouse_id;
  checkDeadline(options.deadlineMs);
  return runOnWarehouse(d, key, sql, warehouse, options.allowed, options.pageRows, event, options.session, options.deadlineMs, options.clientRequestId);
}

/**
 * Resolve the active ID across warehouses; visibility and cancellation use the same current actor.
 * 限定スコープ（allowed が admin+read ではない）は、自セッションが発行した照合補助ID付き通常SQLだけを
 * 照会・中止の対象にする。返す値にセッション鍵を含めない。
 */
export async function queryControl(
  d: StatementDeps,
  session: string,
  cancel?: string,
  expected?: StatementActor,
  allowed?: Capability[],
): Promise<Response> {
  if (!d.account.queryTargets || !d.activeQueries) throw edgeError("INTERNAL_ERROR", "Query control unavailable.");
  if (cancel !== undefined && !isLowerUuidV4(cancel)) throw edgeError("OBJECT_NOT_FOUND", "Active query not found.");
  const broad = allowed === undefined || (allowed.includes("admin") && allowed.includes("read"));
  const scoped = !broad;
  if (scoped && cancel !== undefined && allowed !== undefined &&
      (!allowed.includes("read") || allowed.includes("admin"))) {
    throw edgeError("INSUFFICIENT_PRIVILEGES", "Administrative scope is required.");
  }
  // AI は限定スコープの対象外。cancel を渡して AI だけを先に止めない。
  const actor = await fromAccount(
    () => d.account.queryTargets!(session, expected, scoped ? undefined : cancel),
    ACCOUNT_LOOKUP_TIMEOUT_MS,
  );
  const targets = [...actor.targets];
  const aiQueries = scoped ? [] : actor.ai ?? [];
  if (cancel !== undefined) {
    // The AI query may still be reading on a warehouse not listed for this actor; cancel the gate read as well.
    for (const query of aiQueries) {
      if (query.query_id.toLowerCase() !== cancel.toLowerCase()) continue;
      if (!targets.some((target) => target.warehouse.toLowerCase() === query.warehouse_id.toLowerCase())) {
        targets.push({ warehouse: query.warehouse_id, operate: false });
      }
    }
  }
  // 限定スコープの目印は内部の照会だけに使い、応答にはセッション鍵を出さない。
  const activeUser = scoped ? encodeActiveQueryScope(actor.user, session) : actor.user;
  const queries: unknown[] = [];
  const seen = new Set<string>();
  const add = (query: unknown): void => {
    const id = typeof query === "object" && query !== null && typeof (query as { query_id?: unknown }).query_id === "string"
      ? (query as { query_id: string }).query_id.toLowerCase()
      : null;
    if (id !== null) {
      if (seen.has(id)) return;
      seen.add(id);
    }
    queries.push(query);
  };
  for (const {warehouse, operate} of targets) {
    const response = await d.activeQueries(warehouse, activeUser, operate, cancel);
    if (cancel !== undefined && response.status === 404) continue;
    if (cancel !== undefined || !response.ok) return response;
    const body = await response.json() as {queries?: unknown[]};
    for (const query of body.queries ?? []) add(query);
  }
  if (cancel !== undefined) {
    if (!scoped && actor.cancelled === true) {
      return Response.json({
        route: "control",
        columns: [{ name: "SYSTEM$CANCEL_QUERY", type: "VARCHAR" }],
        rows: [[cancel]],
      });
    }
    throw edgeError("OBJECT_NOT_FOUND", "Active query not found.");
  }
  for (const query of aiQueries) add(query);
  return Response.json({queries}, {headers: {"cache-control": "no-store"}});
}

async function runOnWarehouse(
  d: StatementDeps,
  key: string,
  sql: string,
  warehouse: string | null,
  allowed: Capability[] | undefined,
  pageRows?: number,
  event?: AuditEvent,
  session?: SessionInfo,
  deadlineMs?: number,
  clientRequestId?: string,
): Promise<Response> {
  if (warehouse === null) throw edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session.");
  const actor = auditActor(event);
  const base = {
    ...(actor && { actor }),
    ...(allowed === undefined ? {} : { allowed }),
    ...(pageRows === undefined ? {} : { pageRows }),
    ...(deadlineMs === undefined ? {} : { deadlineMs }),
  };
  // 照合補助IDは通常SQLの門へだけ渡す（監査・QUERY_TAG・クエリIDには使わない）。
  const gateSession = encodeGateSubmitSession(key, clientRequestId);
  // 送り直しには2回まで従う（手元の写しでの早い送り直しが古かった場合に、照合した側がもう一度送り直す）。
  checkDeadline(deadlineMs);
  let res = await d.warehouse(warehouse, gateSession, sql, base);
  for (let i = 0; i < 2; i++) {
    const redirect = decodeHeaderName(res.headers.get("x-shirokuma-redirect"));
    if (res.status !== 307 || !isWarehouseId(redirect)) break;
    // 期限切れの後に、送り直し先で新しい実行を始めない。
    checkDeadline(deadlineMs);
    warehouse = redirect;
    res = await d.warehouse(redirect, gateSession, sql, { ...base, redirected: true });
  }
  if (event && warehouse !== null && res.headers.get("x-shirokuma-internal-profile") === null && d.profile && !expiredDeadline(deadlineMs)) {
    const queryId = res.headers.get("x-shirokuma-query-id");
    if (queryId) {
      try {
        const profile = await d.profile(warehouse, queryId, key);
        if (profile) event.profile = profile;
      } catch {
        // The statement result is unchanged; recordResponse falls back to the route-only profile.
      }
    }
  }
  if (event && res.headers.get("x-shirokuma-route") === "warehouse") {
    event.warehouse_id = warehouse;
    if (session?.warehouse_id === warehouse) event.warehouse_name = session.warehouse ?? "";
  }
  return res;
}
