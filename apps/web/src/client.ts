import { DataType, tableFromIPC, type Timestamp, type Vector } from "apache-arrow";
import type { Session } from "./shared";

export interface Result {
  columns: string[];
  rows: unknown[][];
  queryId?: string;
  operationId?: string;
  route?: string;
  objectId?: string;
  version?: number;
  first?: string;
  next?: string;
}

export interface AssistantStatus {
  enabled: boolean;
  scope: "METADATA_ONLY" | "MASKED_DATA";
}

export type AssistantRequest =
  | { model: string; table: string; action: "generate"; question: string }
  | { model: string; table: string; action: "diagnose"; errorCode: string }
  | { model: string; table: string; action: "explain"; shape: string[] }
  | { model: string; table: string; action: "comment" };

interface Upload {
  table: string[];
  object_id: string;
  columns: string[];
  rows: unknown[][];
}

interface Uploaded {
  rows: number;
  operation_id: string;
  object_id: string;
}

interface ActiveQuery {
  query_id: string;
  warehouse_id: string;
  query_tag: string;
}

// 同じ 429 でも同時起動・日次・保存量では対処が異なる。既知の理由だけを訳す。
function limitMessage(message: string): string {
  const reason = message.replace(/^the warehouse could not start: /, "");
  if (reason.startsWith("The account has reached its limit on running warehouse instances."))
    return "ウェアハウスの同時起動数が上限に達しました。ほかのウェアハウスを停止してから再実行してください。";
  if (reason.startsWith("The account has used up its daily warehouse run time."))
    return "本日のウェアハウスの実行時間を使い切りました。次の UTC 00:00 以降に再実行してください。";
  if (reason.startsWith("The account has reached its storage limit."))
    return "保存量が上限に達したため、書き込めません。管理者に空き容量の確保または上限の変更を依頼してください。";
  return message;
}

export class ApiError extends Error {
  operationId?: string;
  queryId?: string;
  sqlstate?: string;
  constructor(
    public code: string,
    message: string,
    public status = 0,
  ) {
    super(code === "RESOURCE_LIMIT_EXCEEDED" ? limitMessage(message) : message);
    this.name = "ApiError";
  }
}

export function quote(name: string): string {
  return '"' + name.replaceAll('"', '""') + '"';
}

export function literal(text: string): string {
  // 制御文の字句解析器は引用符の重複とバックスラッシュの両方を解釈する。
  return "'" + text.replaceAll("\\", "\\\\").replaceAll("'", "''") + "'";
}

// 初回の受付前に拒否、または確定失敗が明らかなものだけを除外する。
// 競合や再送での失敗、通信切断については元の操作の決着を台帳で確かめる。
const rejected = new Set([
  "STALE_TABLE_SELECTION",
  "OBJECT_ALREADY_EXISTS",
  "ROLE_GRANT_CYCLE",
  "DEPENDENT_GRANTS_EXIST",
  "CURRENT_GRANTS_EXIST",
  "OBJECT_HAS_DEPENDENTS",
  "LAST_ACCOUNTADMIN",
  "SYSTEM_OBJECT_PROTECTED",
  "OPERATION_ID_EXPIRED",
  "OPERATION_ID_CLOCK_SKEW",
  "FEATURE_NOT_SUPPORTED",
  "WAREHOUSE_SIZE_NOT_AVAILABLE",
]);
const operation = /^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/;
const pagePath =
  /^\/v1\/query-results\/[\da-f]{32}\/([\da-f]{8}-[\da-f]{4}-4[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12})\/pages\/(0|[1-9]\d{0,9})$/;

export function uuid7(): string {
  const ms = Date.now().toString(16).padStart(12, "0");
  const uuid = crypto.randomUUID();
  return ms.slice(0, 8) + "-" + ms.slice(8) + "-7" + uuid.slice(15);
}

// Arrow の Decimal は符号付きの32ビット語列。Number を経由させずに小数点を置く。
function value(cell: unknown, type: DataType): unknown {
  if (cell == null) return null;
  if (DataType.isDecimal(type) && cell instanceof Uint32Array) {
    let n = 0n;
    for (let i = cell.length - 1; i >= 0; i--) n = (n << 32n) | BigInt(cell[i]!);
    n = BigInt.asIntN(cell.byteLength * 8, n);
    const digits = (n < 0n ? -n : n).toString().padStart(type.scale + 1, "0");
    const body =
      type.scale > 0
        ? digits.slice(0, -type.scale) + "." + digits.slice(-type.scale)
        : digits + (n ? "0".repeat(-type.scale) : "");
    return (n < 0n ? "-" : "") + body;
  }
  if (typeof cell === "bigint") return cell.toString();
  if (cell instanceof Uint8Array) return "0x" + Array.from(cell, (b) => b.toString(16).padStart(2, "0")).join("");
  if (DataType.isDate(type)) return new Date(Number(cell)).toISOString().slice(0, 10);
  return cell;
}

// Arrow の Timestamp は秒・ミリ秒・マイクロ秒・ナノ秒。Vector.get() では
// ミリ秒の浮動小数になるので、符号付き整数を直接読み、秒未満は整数で保持する。
function offsetPair(t: DataType) {
  if (!DataType.isStruct(t) || t.children.length !== 2) return null;
  const [utc, zone] = t.children;
  return utc?.name === "__lh_utc_us" && DataType.isTimestamp(utc.type) && utc.type.unit === 2 && utc.type.timezone &&
    zone?.name === "__lh_offset_minutes" && DataType.isInt(zone.type) && zone.type.isSigned && [16, 32].includes(zone.type.bitWidth)
    ? timestampText(utc.type) : null;
}

function timestampText(type: Timestamp) {
  const digits = [0, 3, 6, 9][type.unit]!;
  const unit = 10n ** BigInt(digits);
  // TZ は UTC、LTZ は実行時の TIMEZONE が Arrow に付く。NTZ は時差を付けない。
  const zone =
    type.timezone && type.timezone !== "UTC"
      ? new Intl.DateTimeFormat("en-US", { timeZone: type.timezone, timeZoneName: "longOffset" })
      : null;
  return (raw: bigint, minutes?: number) => {
    const remainder = ((raw % unit) + unit) % unit;
    const ms = Number((raw - remainder) / unit) * 1000;
    const fraction = digits ? "." + String(remainder).padStart(digits, "0") : "";
    // 夏時間を含めて、その行の時点の時差を使う。longOffset は GMT または GMT±hh:mm。
    if (minutes !== undefined) {
      if (!Number.isInteger(minutes) || Math.abs(minutes) >= 1440) throw new Error("Invalid timestamp offset");
      const n = Math.abs(minutes);
      const suffix = (minutes < 0 ? "-" : "+") + String(Math.floor(n / 60)).padStart(2, "0") + String(n % 60).padStart(2, "0");
      return new Date(ms + minutes * 60000).toISOString().slice(0, -5).replace("T", " ") + fraction + " " + suffix;
    }
    const offset =
      zone
        ?.formatToParts(ms)
        .find((p) => p.type === "timeZoneName")
        ?.value.slice(3) || "+00:00";
    const [h, m, s = 0] = offset.slice(1).split(":").map(Number);
    const shift = (h! * 3600 + m! * 60 + s) * (offset.startsWith("-") ? -1000 : 1000);
    const local = new Date(ms + shift).toISOString().slice(0, -5).replace("T", " ");
    return local + fraction + (type.timezone ? " " + offset.replaceAll(":", "") : "");
  };
}

// まだ台帳に届いていない要求も、別の名前解決先・実行ロールで再開させない。
export function executionContext(s: Session, upload = false): string {
  const secondary = Array.isArray(s.secondary_roles) ? [...s.secondary_roles].sort() : s.secondary_roles;
  // TO_BINARY の入力だけでなく TO_CHAR の出力も書き込み値になり得る。旧版の応答では送信しない。
  const required = [
    "TIMEZONE",
    "DATE_INPUT_FORMAT",
    "DATE_OUTPUT_FORMAT",
    "TIMESTAMP_INPUT_FORMAT",
    "TIMESTAMP_OUTPUT_FORMAT",
    "BINARY_INPUT_FORMAT",
    "BINARY_OUTPUT_FORMAT",
  ];
  if (required.some((key) => typeof s.formats?.[key] !== "string"))
    throw new ApiError("INVALID_RESPONSE", "日時・バイナリの変換設定を確認できないため、送信を中止しました。");
  const formats = Object.keys(s.formats).sort().map((key) => [key, s.formats[key]]);
  // 取り込み先は完全修飾名と表 ID で固定済み。SQL の名前解決には現在の DB とスキーマも必要。
  return JSON.stringify([
    s.user_id, s.user, s.role, secondary, [...s.active_roles].sort(), s.warehouse_id, formats,
    ...(upload ? [] : [s.database, s.schema]),
  ]);
}

function invalidPage(): never {
  throw new ApiError("INVALID_PAGE", "結果ページの参照先を確認できません。");
}

export async function decode(response: Response, path?: string): Promise<Result> {
  const queryId = response.headers.get("x-shirokuma-query-id");
  const route = response.headers.get("x-shirokuma-route");
  const objectId = response.headers.get("x-shirokuma-object-id");
  const operationId = response.headers.get("x-shirokuma-operation-id");
  const version = response.headers.get("x-shirokuma-authz-version");
  const metadata = {
    ...(version && /^\d+$/.test(version) && { version: Number(version) }),
    ...(route && { route }),
    ...(queryId && { queryId }),
    ...(objectId && { objectId }),
    ...(operationId && { operationId }),
  };
  if (!response.headers.get("content-type")?.startsWith("application/vnd.apache.arrow.stream")) {
    if (path) invalidPage();
    const body = (await response.json()) as { columns: { name: string }[]; rows: unknown[][] };
    return { columns: body.columns.map((c) => c.name), rows: body.rows, ...metadata };
  }
  const first = response.headers.get("x-shirokuma-first-page");
  const next = response.headers.get("x-shirokuma-next-page");
  const current = path ?? first;
  if (current) {
    const parts = pagePath.exec(current);
    if (!parts || parts[1] !== queryId || (!path && parts[2] !== "0")) invalidPage();
    if (next && next !== current.replace(/\d+$/, String(Number(parts[2]) + 1))) invalidPage();
  } else if (next) invalidPage();
  try {
    const bytes = new Uint8Array(await response.arrayBuffer());
    // Edge とエンジンは末尾に IPC の終端を付ける。途中で切れたバッチを全件と扱わない。
    const end = new DataView(bytes.buffer, bytes.byteOffset + bytes.byteLength - 8, 8);
    if (end.getInt32(0) !== -1 || end.getInt32(4) !== 0) throw new Error("Missing stream terminator");
    const table = tableFromIPC(bytes);
    // 同名の列も保持するため、名前ではなく位置で読む。
    const fields = table.schema.fields;
    const arrayPairs = fields.map((f) => DataType.isList(f.type) ? offsetPair(f.type.valueType) : null);
    const pairs = fields.map((f) => offsetPair(f.type));
    const times = fields.map((f) => (DataType.isTimestamp(f.type) ? timestampText(f.type) : null));
    const rows: unknown[][] = [];
    for (const batch of table.batches) {
      const vectors = fields.map((_, i) => batch.getChildAt(i)!);
      for (let i = 0; i < batch.numRows; i++) {
        rows.push(
          vectors.map((vector, j) => {
            const arrayPair = arrayPairs[j];
            if (arrayPair) {
              const entries = vector.get(i) as Vector | null;
              if (!entries) return null;
              const utc = entries.getChildAt(0)!;
              const zone = entries.getChildAt(1)!;
              return Array.from({ length: entries.length }, (_, k) =>
                entries.isValid(k) && utc.isValid(k) ? arrayPair(utc.data[0]!.values[k], zone.get(k)) : null);
            }
            const pair = pairs[j];
            if (pair) {
              if (!vector.isValid(i)) return null;
              const utc = vector.getChildAt(0)!;
              return utc.isValid(i) ? pair(utc.data[0]!.values[i], vector.getChildAt(1)!.get(i)) : null;
            }
            const format = times[j];
            if (!format) return value(vector.get(i), fields[j]!.type);
            return vector.isValid(i) ? format(vector.data[0]!.values[i]) : null;
          }),
        );
      }
    }
    return { ...metadata, columns: fields.map((f) => f.name), rows, ...(first && { first }), ...(next && { next }) };
  } catch {
    throw new ApiError(
      "INCOMPLETE_RESULT",
      path || first
        ? "結果が途切れました。もう一度取得してください。"
        : "結果が途切れました。再取得できない照会結果は再実行が必要です。",
    );
  }
}

export class Client {
  readonly #token: string;
  readonly #prefix: string;
  readonly #closed = new AbortController();
  constructor(
    token: string,
    userId: string,
    private onExpired?: () => void,
  ) {
    this.#token = token;
    this.#prefix = "shirokuma.pending." + userId + ".";
  }

  close(): void {
    this.#closed.abort();
  }

  private async request(path: string, body?: unknown, signal?: AbortSignal): Promise<Response> {
    const abortReason = () => signal?.reason ?? new DOMException("The operation was aborted.", "AbortError");
    if (signal?.aborted) throw abortReason();
    if (this.#closed.signal.aborted)
      throw new ApiError("NETWORK_ERROR", "サーバーからの応答を確認できません。");
    const combined = signal ? AbortSignal.any([this.#closed.signal, signal]) : this.#closed.signal;
    let res: Response;
    try {
      res = await fetch(path, {
        headers: {
          authorization: "Bearer " + this.#token,
          "x-shirokuma-client": "WEB",
          ...(body !== undefined && { "content-type": "application/json" }),
        },
        ...(body !== undefined && { method: "POST", body: JSON.stringify(body) }),
        signal: combined,
        redirect: "error",
        cache: "no-store",
        mode: "same-origin",
      });
    } catch {
      if (signal?.aborted) throw abortReason();
      throw new ApiError("NETWORK_ERROR", "サーバーからの応答を確認できません。");
    }
    if (signal?.aborted) throw abortReason();
    if (this.#closed.signal.aborted)
      throw new ApiError("NETWORK_ERROR", "サーバーからの応答を確認できません。");
    if (res.ok) return res;
    const error = (await res.json().catch(() => null)) as {
      code?: string;
      message?: string;
      error?: string;
      sqlstate?: string;
    } | null;
    const expired =
      res.status === 401 ||
      (error?.code === "OBJECT_NOT_FOUND" && (path === "/v1/session" || error.message === "Session does not exist."));
    if (expired) {
      if (!this.#closed.signal.aborted) {
        this.close();
        this.onExpired?.();
      }
      throw new ApiError("SESSION_EXPIRED", "セッションが切れました。もう一度ログインしてください。", res.status);
    }
    const failure = new ApiError(
      error?.code ?? "HTTP_ERROR",
      error?.message ?? error?.error ?? "HTTP " + res.status,
      res.status,
    );
    const queryId = res.headers.get("x-shirokuma-query-id");
    if (queryId) failure.queryId = queryId;
    if (error?.sqlstate) failure.sqlstate = error.sqlstate;
    throw failure;
  }

  async session(): Promise<Session> {
    return (await this.request("/v1/session")).json();
  }

  async assistantStatus(signal?: AbortSignal): Promise<AssistantStatus> {
    const response = await this.request("/v1/assistant", undefined, signal);
    const data = (await response.json().catch(() => null)) as unknown;
    if (signal?.aborted) throw signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
    if (!data || typeof data !== "object" || Array.isArray(data))
      throw new ApiError("INVALID_RESPONSE", "AIアシスタントの状態を確認できません。");
    const { enabled, scope } = data as Record<string, unknown>;
    if (typeof enabled !== "boolean" || (scope !== "METADATA_ONLY" && scope !== "MASKED_DATA"))
      throw new ApiError("INVALID_RESPONSE", "AIアシスタントの状態を確認できません。");
    return { enabled, scope };
  }

  async assistantSuggest(request: AssistantRequest, signal?: AbortSignal): Promise<string> {
    if (new TextEncoder().encode(JSON.stringify(request)).byteLength > 16 * 1024)
      throw new ApiError("INVALID_PARAMETER_VALUE", "送信内容が大きすぎます。");
    const response = await this.request("/v1/assistant", request, signal);
    const data = (await response.json().catch(() => null)) as unknown;
    if (signal?.aborted) throw signal.reason ?? new DOMException("The operation was aborted.", "AbortError");
    if (!data || typeof data !== "object" || Array.isArray(data))
      throw new ApiError("INVALID_RESPONSE", "AIアシスタントの応答を確認できません。");
    const suggestion = (data as Record<string, unknown>).suggestion;
    if (
      typeof suggestion !== "string" ||
      !suggestion.trim() ||
      new TextEncoder().encode(suggestion).byteLength > 32 * 1024
    )
      throw new ApiError("INVALID_RESPONSE", "AIアシスタントの応答を確認できません。");
    return suggestion;
  }

  async active(): Promise<ActiveQuery[]> {
    return ((await (await this.request("/v1/queries/active")).json()) as { queries: ActiveQuery[] }).queries;
  }

  async page(link: string): Promise<Result> {
    if (!pagePath.test(link)) invalidPage();
    return decode(await this.request(link), link);
  }

  // 要求ごとに独立したキーを使う。複数タブの競合でも他の要求を上書きしない。
  private key(id: string, upload: boolean): string {
    return this.#prefix + (upload ? "upload." : "sql.") + id;
  }

  pending(): string[] {
    try {
      return Object.keys(localStorage)
        .filter((k) => k.startsWith(this.#prefix))
        .map((k) => k.slice(this.#prefix.length).replace(/^(upload|sql)\./, ""))
        .filter((id) => operation.test(id))
        .sort();
    } catch {
      return [];
    }
  }

  isUpload(id: string): boolean {
    return this.uploadTarget(id) !== null;
  }

  uploadTarget(id: string): string | null {
    if (!operation.test(id)) return null;
    try {
      return localStorage.getItem(this.key(id, true))?.split(".")[0] ?? null;
    } catch {
      return null;
    }
  }

  forget(id: string): void {
    if (!operation.test(id)) return;
    try {
      localStorage.removeItem(this.key(id, true));
      localStorage.removeItem(this.key(id, false));
    } catch {
      // 既に確定した操作は再送しない。次回の照会で掃除できる。
    }
  }

  private async write<T>(
    resume: string | undefined,
    data: string | Upload,
    send: (id: string) => Promise<T>,
    signal?: AbortSignal,
    expected?: Session,
  ): Promise<T> {
    const id = resume ?? uuid7();
    if (!operation.test(id)) throw new ApiError("INVALID_OPERATION_ID", "操作 ID が不正です。");
    const upload = typeof data !== "string";
    const key = this.key(id, upload);
    // 生データやファイル名は保存しない。未送信のまま止まった要求でも、別の表・内容にすり替えない。
    signal?.throwIfAborted();
    const context = executionContext(await this.session(), upload);
    if (expected && executionContext(expected, upload) !== context) {
      throw new ApiError(
        "CONTEXT_CHANGED",
        "実行条件が変わりました。ロール・ウェアハウス・データベース・スキーマ・タイムゾーン・書式を確認してください。",
      );
    }
    const payload = JSON.stringify(upload ? [id, data.table, data.columns, data.rows, context] : [id, data, context]);
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(payload));
    const marker =
      (upload ? data.object_id + "." : "") +
      Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
    signal?.throwIfAborted();
    if (this.#closed.signal.aborted) throw new ApiError("SESSION_EXPIRED", "セッションが切れました。");
    try {
      if (resume && localStorage.getItem(key) !== marker) {
        throw new ApiError(
          "OPERATION_ID_CONFLICT",
          upload
            ? "最初と同じロール・セカンダリ・ウェアハウス・タイムゾーン・書式・取り込み先・内容で再開してください。"
            : "最初と同じロール・セカンダリ・ウェアハウス・データベース・スキーマ・タイムゾーン・書式を設定し、空白・改行を含めて同じ SQL を入力してください。",
        );
      }
      localStorage.setItem(key, marker);
    } catch (e) {
      if (e instanceof ApiError) throw e;
      throw new ApiError("STORAGE_UNAVAILABLE", "操作 ID をブラウザに保存できないため、送信を中止しました。");
    }
    try {
      const result = await send(id);
      this.forget(id);
      return result;
    } catch (e) {
      const error = e instanceof ApiError ? e : new ApiError("INVALID_RESPONSE", "確定結果を確認できません。");
      // 再送時の権限不足・競合は、初回操作の不成立を証明しない。
      if (!resume && ([400, 401, 403, 404, 422].includes(error.status) || rejected.has(error.code))) this.forget(id);
      else error.operationId = id;
      throw error;
    }
  }

  async sql(
    sql: string,
    options: {
      expectedVersion?: number;
      pageSize?: number;
      operationId?: string;
      signal?: AbortSignal;
      expected?: Session;
    } = {},
  ): Promise<Result> {
    options.signal?.throwIfAborted();
    const info = (await (await this.request("/v1/sql/classify", { sql })).json()) as { operation_id_required?: boolean };
    options.signal?.throwIfAborted();
    const send = async (operation_id?: string) => {
      const result = await decode(
        await this.request("/v1/sql", {
          sql,
          page_size: options.pageSize,
          expected_version: options.expectedVersion,
          operation_id,
        }),
      );
      if (operation_id && operation_id !== result.operationId) {
        throw new ApiError("INVALID_RESPONSE", "書き込み結果の操作 ID を確認できません。");
      }
      return result;
    };
    if (info.operation_id_required === true)
      return this.write(options.operationId, sql, send, options.signal, options.expected);
    if (info.operation_id_required !== false) throw new ApiError("INVALID_RESPONSE", "操作 ID の要否を確認できません。");
    if (options.operationId !== undefined)
      throw new ApiError("INVALID_OPERATION_ID", "再開する書き込みの SQL を入力してください。");
    return send();
  }

  async upload(data: Upload, operationId?: string, signal?: AbortSignal, expected?: Session): Promise<Uploaded> {
    return this.write(
      operationId,
      data,
      async (operation_id) => {
        const response = await this.request("/v1/uploads", { ...data, operation_id });
        const result = (await response.json()) as Uploaded;
        if (result.operation_id !== operation_id || result.object_id !== data.object_id) {
          throw new ApiError("INVALID_RESPONSE", "取り込み先と操作 ID を確認できません。");
        }
        return result;
      },
      signal,
      expected,
    );
  }
}
