// 文の結果（HTTPの応答）をMCPの結果にする。行数・列数・本文のUTF-8バイト数を上限で切る（docs/spec/mcp-safeguards.md）。
import { DataType, type Timestamp, Type, tableFromIPC, type Vector } from "apache-arrow";
import { ARROW_STREAM } from "../wire";

export const MCP_MAX_ROWS = 1000;
export const MCP_MAX_COLUMNS = 64;
export const MCP_MAX_BYTES = 262144;
const encoder = new TextEncoder();

/** Arrowのdecimal（32ビットの語を下位から並べた2の補数）を、scaleを当てた正確な10進の文字列にする。 */
export function decimalString(words: Uint32Array, scale: number): string {
  let n = 0n;
  for (let i = words.length - 1; i >= 0; i--) n = (n << 32n) | BigInt(words[i]!);
  if (words.length > 0 && (words[words.length - 1]! & 0x8000_0000) !== 0) n -= 1n << BigInt(words.length * 32);
  const negative = n < 0n;
  let digits = (negative ? -n : n).toString();
  if (scale > 0) {
    const padded = digits.padStart(scale + 1, "0");
    digits = `${padded.slice(0, -scale)}.${padded.slice(-scale)}`;
  } else if (scale < 0 && n !== 0n) digits += "0".repeat(-scale);
  return negative ? `-${digits}` : digits;
}

const TIMESTAMP_DIGITS = [0, 3, 6, 9] as const;

/** ArrowのTimestampを、Webの結果表示（apps/web/src/client.ts）と同じ形式で秒未満の整数を保って表す。 */
function offsetPair(t: DataType) {
  if (!DataType.isStruct(t) || t.children.length !== 2) return null;
  const [utc, zone] = t.children;
  return utc?.name === "__lh_utc_us" && DataType.isTimestamp(utc.type) && utc.type.unit === 2 && utc.type.timezone &&
    zone?.name === "__lh_offset_minutes" && DataType.isInt(zone.type) && zone.type.isSigned && [16, 32].includes(zone.type.bitWidth)
    ? timestampText(utc.type) : null;
}

function timestampText(type: Timestamp): (raw: bigint, minutes?: number) => string {
  const digits = TIMESTAMP_DIGITS[type.unit]!;
  const unit = 10n ** BigInt(digits);
  // TZはUTC、LTZは実行時のTIMEZONEがArrowに付く。NTZは時差を付けない。
  const zone = type.timezone && type.timezone !== "UTC"
    ? new Intl.DateTimeFormat("en-US", { timeZone: type.timezone, timeZoneName: "longOffset" })
    : null;
  return (raw: bigint, minutes?: number) => {
    const remainder = ((raw % unit) + unit) % unit;
    const ms = Number((raw - remainder) / unit) * 1000;
    const fraction = digits ? "." + String(remainder).padStart(digits, "0") : "";
    // 夏時間を含めて、その行の時点の時差を使う。longOffsetはGMTまたはGMT±hh:mm。
    if (minutes !== undefined) {
      if (!Number.isInteger(minutes) || Math.abs(minutes) >= 1440) throw new Error("Invalid timestamp offset");
      const n = Math.abs(minutes);
      const suffix = (minutes < 0 ? "-" : "+") + String(Math.floor(n / 60)).padStart(2, "0") + String(n % 60).padStart(2, "0");
      return new Date(ms + minutes * 60000).toISOString().slice(0, -5).replace("T", " ") + fraction + " " + suffix;
    }
    const offset =
      zone?.formatToParts(ms).find((part) => part.type === "timeZoneName")?.value.slice(3) || "+00:00";
    const [h, m, s = 0] = offset.slice(1).split(":").map(Number);
    const shift = (h! * 3600 + m! * 60 + s) * (offset.startsWith("-") ? -1000 : 1000);
    const local = new Date(ms + shift).toISOString().slice(0, -5).replace("T", " ");
    return local + fraction + (type.timezone ? " " + offset.replaceAll(":", "") : "");
  };
}

/** Timestampの生の64ビット値を、列ベクタのチャンクをまたいで位置から読む。 */
function rawTimestamp(vector: Vector | null | undefined, index: number): bigint | null {
  if (!vector || !vector.isValid(index)) return null;
  let offset = index;
  for (const chunk of vector.data) {
    if (offset < chunk.length) {
      const value = (chunk.values as ArrayLike<bigint | number>)[offset];
      if (value === null || value === undefined) return null;
      return typeof value === "bigint" ? value : BigInt(value);
    }
    offset -= chunk.length;
  }
  return null;
}

const bytes = (value: string): number => encoder.encode(value).length;
const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);
const hasOwn = (value: object, key: PropertyKey): boolean => Object.prototype.hasOwnProperty.call(value, key);
const jsonBytes = (value: unknown): number => { const text = JSON.stringify(value); return text === undefined ? 0 : bytes(text); };
const setOwn = (target: Record<string, unknown>, key: string, value: unknown): void => {
  Object.defineProperty(target, key, { value, enumerable: true, configurable: true, writable: true });
};
const CRITICAL_KEYS = new Set([
  "code", "sqlstate", "query_id", "route", "warehouse_id", "warehouse", "operation", "operation_id",
  "version", "user", "role", "database", "schema", "user_id", "client_id", "registration", "reason",
  "ok", "success", "isError", "status", "error", "id",
]);
interface Entry { key: string; value: unknown; cost: number; order: number }

/** 項目を実際のJSON.stringifyとUTF-8長で計量する（costは区切りのカンマを含む）。 */
function prepareEntries(obj: Record<string, unknown>, skip: Set<string>): Entry[] {
  const entries: Entry[] = [];
  let order = 0;
  for (const key of Object.keys(obj)) {
    if (skip.has(key)) continue;
    const value = obj[key];
    if (value === undefined || typeof value === "function" || typeof value === "symbol") continue;
    let cost: number;
    if (typeof value === "string" && value.length > MCP_MAX_BYTES) cost = Number.POSITIVE_INFINITY;
    else {
      const serialized = JSON.stringify(Object.fromEntries([[key, value]]));
      if (serialized === "{}") continue;
      cost = bytes(serialized) - 1;
    }
    entries.push({ key, value, cost, order: order++ });
  }
  return entries;
}

/** 成否・コード・ID・小さい値を優先し、予算に入らない項目は落とす。 */
function selectEntries(entries: Entry[], budget: number): { keys: Set<string>; droppedCritical: boolean } {
  const keys = new Set<string>();
  let remaining = Math.max(0, budget);
  let droppedCritical = false;
  const ordered = entries.slice().sort((a, b) =>
    (CRITICAL_KEYS.has(a.key) ? 0 : 1) - (CRITICAL_KEYS.has(b.key) ? 0 : 1) ||
    a.cost - b.cost || a.order - b.order);
  for (const entry of ordered) {
    if (entry.cost <= remaining) { keys.add(entry.key); remaining -= entry.cost; }
    else if (CRITICAL_KEYS.has(entry.key)) droppedCritical = true;
  }
  return { keys, droppedCritical };
}

/** 元のキー順を保って結果を組み立てる。__proto__ も自前のプロパティとして扱う。 */
function assemble(keys: string[], meta: Map<string, unknown>, hasColumns: boolean, columnsValue: unknown,
  hasRows: boolean, rowsValue: unknown, truncated: boolean): Record<string, unknown> {
  const result: Record<string, unknown> = {};
  for (const key of keys) {
    if (key === "truncated") setOwn(result, key, truncated);
    else if (key === "columns" && hasColumns) setOwn(result, key, columnsValue);
    else if (key === "rows" && hasRows) setOwn(result, key, rowsValue);
    else if (meta.has(key)) setOwn(result, key, meta.get(key));
  }
  if (!hasOwn(result, "truncated")) setOwn(result, "truncated", truncated);
  return result;
}

/** 1行のJSONのUTF-8バイト数。巨大な文字列・配列はstringifyの前に明らかな超過を弾く。 */
function rowBytes(row: unknown, limit: number): number | null {
  if (Array.isArray(row)) {
    if ((row.length === 0 ? 2 : 2 * row.length + 1) > limit) return null;
    let lower = 2;
    for (const item of row) {
      if (typeof item !== "string") continue;
      lower += item.length + 2;
      if (lower > limit) return null;
    }
  }
  const text = JSON.stringify(row);
  if (text === undefined) return null;
  const length = bytes(text);
  return length <= limit ? length : null;
}
const TOO_LARGE = Symbol("too large");

/** baseBytes（rowsは空配列）から、収まる先頭の完全な行だけを線形に選ぶ。 */
function fitRows(baseBytes: number, total: number,
  getRow: (index: number, limit: number) => unknown | typeof TOO_LARGE): { rows: unknown[]; complete: boolean } {
  const rows: unknown[] = [];
  let used = baseBytes;
  if (used <= MCP_MAX_BYTES) {
    for (let i = 0; i < total; i++) {
      const separator = rows.length === 0 ? 0 : 1;
      const limit = MCP_MAX_BYTES - used - separator;
      if (limit < 2) break;
      const row = getRow(i, limit);
      if (row === TOO_LARGE) break;
      const length = rowBytes(row, limit);
      if (length === null) break;
      rows.push(row);
      used += separator + length;
    }
  }
  return { rows, complete: used <= MCP_MAX_BYTES && rows.length === total };
}

/** バイト上限を超えた結果をtruncated=trueで組み立てる。false→trueだけで収まる場合も末尾行か付加情報を省く。 */
function trimResult(input: Record<string, unknown>, hasColumns: boolean, hasRows: boolean, shapeOmitted: boolean,
  totalRows: number, getRow: (index: number, limit: number) => unknown | typeof TOO_LARGE): SqlResult {
  const keys = Object.keys(input);
  const skip = new Set(["truncated"]);
  if (hasColumns) skip.add("columns");
  if (hasRows) skip.add("rows");
  const entries = prepareEntries(input, skip);
  const columnsValue = hasColumns ? (input.columns as unknown[]) : undefined;
  const fixedKeep = assemble(keys, new Map(), hasColumns, columnsValue, hasRows, [], true);
  const fixedEmpty = hasColumns ? assemble(keys, new Map(), true, [], hasRows, [], true) : fixedKeep;
  const keepBytes = jsonBytes(fixedKeep);
  const emptyBytes = jsonBytes(fixedEmpty);
  let keepColumns = hasColumns;
  let columnsFinal = columnsValue;
  let dropRows = false;
  let selection: ReturnType<typeof selectEntries>;
  if (!hasColumns) selection = selectEntries(entries, MCP_MAX_BYTES - keepBytes);
  else if (keepBytes > MCP_MAX_BYTES) {
    keepColumns = false; dropRows = true; columnsFinal = [];
    selection = selectEntries(entries, MCP_MAX_BYTES - emptyBytes);
  } else {
    const keep = selectEntries(entries, MCP_MAX_BYTES - keepBytes);
    const empty = keep.droppedCritical ? selectEntries(entries, MCP_MAX_BYTES - emptyBytes) : undefined;
    if (keep.droppedCritical && empty && !empty.droppedCritical) {
      keepColumns = false; dropRows = true; columnsFinal = []; selection = empty;
    } else selection = keep;
  }
  let meta = new Map<string, unknown>();
  for (const entry of entries) if (selection.keys.has(entry.key)) meta.set(entry.key, entry.value);
  const base = assemble(keys, meta, hasColumns, keepColumns ? columnsFinal : [], hasRows, [], true);
  let rows = hasRows && !dropRows ? fitRows(jsonBytes(base), totalRows, getRow).rows : [];
  const omitted = shapeOmitted || selection.keys.size < entries.length ||
    (hasColumns && !keepColumns && (input.columns as unknown[]).length > 0) ||
    (hasRows && (rows.length < totalRows || (dropRows && totalRows > 0)));
  if (!omitted) {
    if (hasRows && rows.length > 0) rows = rows.slice(0, -1);
    else if (hasColumns && keepColumns && Array.isArray(columnsFinal) && columnsFinal.length > 0) {
      keepColumns = false; columnsFinal = []; rows = [];
    } else if (meta.size > 0) {
      const copy = new Map(meta);
      let fallback: string | undefined;
      let nonCritical: string | undefined;
      for (const key of keys) {
        if (!copy.has(key)) continue;
        fallback = key;
        if (!CRITICAL_KEYS.has(key)) nonCritical = key;
      }
      const remove = nonCritical ?? fallback;
      if (remove !== undefined) copy.delete(remove);
      meta = copy;
    }
  }
  return assemble(keys, meta, hasColumns, keepColumns ? columnsFinal : [], hasRows, rows, true) as SqlResult;
}

export interface SqlResult {
  query_id?: string;
  route?: string;
  columns?: { name: string; type?: string }[];
  rows?: unknown[][];
  truncated?: boolean;
  code?: string;
  sqlstate?: string;
  message?: string;
}

function fitSqlResult(input: Record<string, unknown>): SqlResult {
  const hasColumns = Array.isArray(input.columns);
  const hasRows = Array.isArray(input.rows);
  let columns = input.columns;
  let columnsChanged = false;
  if (hasColumns && (columns as unknown[]).length > MCP_MAX_COLUMNS) {
    columns = (columns as unknown[]).slice(0, MCP_MAX_COLUMNS);
    columnsChanged = true;
  }
  let rows = input.rows;
  let rowsChanged = false;
  if (hasRows) {
    let source = input.rows as unknown[];
    if (source.length > MCP_MAX_ROWS) { source = source.slice(0, MCP_MAX_ROWS); rowsChanged = true; }
    const width = hasColumns ? (columns as unknown[]).length : MCP_MAX_COLUMNS;
    let cropped = false;
    const target = source.map((row) => {
      if (Array.isArray(row) && row.length > width) { cropped = true; return row.slice(0, width); }
      return row;
    });
    rows = cropped ? target : source;
    rowsChanged = rowsChanged || cropped;
  }
  const normalized: Record<string, unknown> = { ...input };
  if (hasColumns) setOwn(normalized, "columns", columns);
  if (hasRows) setOwn(normalized, "rows", rows);
  if (columnsChanged || rowsChanged) setOwn(normalized, "truncated", true);
  // 全行を一括でstringifyせず、rows:[]の骨組みと各行の実測を足して線形に判定する。
  const skeleton: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(normalized)) setOwn(skeleton, key, key === "rows" && hasRows ? [] : value);
  const sourceRows = hasRows ? (normalized.rows as unknown[]) : [];
  const full = fitRows(jsonBytes(skeleton), sourceRows.length, (i) => sourceRows[i]);
  if (full.complete) return normalized as SqlResult;
  return trimResult(normalized, hasColumns, hasRows, columnsChanged || rowsChanged, sourceRows.length, (i) => sourceRows[i]);
}

/** ツールの本文をJSON文字列にする。上限超過時は先頭の完全な行だけ残し、説明を省いてtruncated=trueを付ける。 */
export function encodeMcpText(value: unknown): string {
  if (isRecord(value) && (Array.isArray(value.rows) || Array.isArray(value.columns))) {
    const text = JSON.stringify(fitSqlResult(value));
    return text !== undefined && bytes(text) <= MCP_MAX_BYTES ? text : JSON.stringify({ truncated: true });
  }
  if (isRecord(value)) {
    const full = JSON.stringify(value);
    if (full !== undefined && bytes(full) <= MCP_MAX_BYTES) return full;
    const text = JSON.stringify(trimResult(value, false, false, false, 0, () => TOO_LARGE));
    return text !== undefined && bytes(text) <= MCP_MAX_BYTES ? text : JSON.stringify({ truncated: true });
  }
  // ツールは常にトップレベルがオブジェクト。オブジェクト以外は縮退できないので小さなJSONを返す。
  const full = JSON.stringify(value);
  return full !== undefined && bytes(full) <= MCP_MAX_BYTES ? full : JSON.stringify({ truncated: true });
}

function hexString(data: Uint8Array): string {
  const digits = "0123456789abcdef";
  const parts: string[] = ["0x"];
  for (let offset = 0; offset < data.length; offset += 1024) {
    const end = Math.min(offset + 1024, data.length);
    let chunk = "";
    for (let i = offset; i < end; i++) {
      const byte = data[i]!;
      chunk += digits[byte >> 4]! + digits[byte & 15]!;
    }
    parts.push(chunk);
  }
  return parts.join("");
}

function cell(v: unknown, type: DataType, limit: number): unknown {
  if (v === null || v === undefined) return null;
  let converted: unknown;
  if (type.typeId === Type.Decimal && v instanceof Uint32Array) {
    converted = decimalString(v, (type as unknown as { scale: number }).scale);
  } else if (typeof v === "bigint") {
    const number = Number(v);
    converted = Number.isSafeInteger(number) ? number : v.toString();
  } else if (DataType.isDate(type)) {
    converted = new Date(Number(v)).toISOString().slice(0, 10);
  } else if (v instanceof Date) converted = v.toISOString();
  else if (v instanceof Uint8Array) {
    if (4 + 2 * v.length > limit) return TOO_LARGE;
    converted = hexString(v);
  } else if (v !== null && typeof v === "object" && "toJSON" in v && typeof v.toJSON === "function") {
    converted = v.toJSON();
  } else converted = v;
  return typeof converted === "string" && converted.length + 2 > limit ? TOO_LARGE : converted;
}

export async function decodeResult(res: Response): Promise<SqlResult> {
  const queryId = res.headers.get("x-shirokuma-query-id");
  const metadata = queryId ? { query_id: queryId } : {};
  const type = res.headers.get("content-type") ?? "";
  if (res.ok && type.startsWith(ARROW_STREAM)) {
    const table = tableFromIPC(new Uint8Array(await res.arrayBuffer()));
    const fields = table.schema.fields.slice(0, MCP_MAX_COLUMNS);
    const columns = fields.map((f) => ({ name: f.name, type: String(f.type) }));
    // 列は位置で読む（同じ名前の列が2つあっても取り違えない）。
    const vectors = fields.map((_, j) => table.getChildAt(j));
    const arrayPairs = fields.map((f) => DataType.isList(f.type) ? offsetPair(f.type.valueType) : null);
    const pairs = fields.map((f) => offsetPair(f.type));
    const timestamps = fields.map((f) => (DataType.isTimestamp(f.type) ? timestampText(f.type) : null));
    const arrowInput: Record<string, unknown> = {
      ...(queryId ? { query_id: queryId } : {}),
      route: "warehouse", columns, rows: [],
    };
    const arrowMeta = new Map(Object.entries(arrowInput).filter(([key]) => key !== "columns" && key !== "rows"));
    const arrowKeys = [...Object.keys(arrowInput), "truncated"];
    const shapeOmitted = table.numRows > MCP_MAX_ROWS || table.numCols > MCP_MAX_COLUMNS;
    const count = Math.min(table.numRows, MCP_MAX_ROWS);
    const minRowBytes = fields.length === 0 ? 2 : 2 * fields.length + 1;
    const getRow = (index: number, limit: number): unknown => {
      if (limit < minRowBytes) return TOO_LARGE;
      const row: unknown[] = [];
      for (let j = 0; j < fields.length; j++) {
        const format = timestamps[j];
        let value: unknown;
        const pair = pairs[j];
        const arrayPair = arrayPairs[j];
        if (arrayPair) {
          const entries = vectors[j]?.get(index) as Vector | null;
          if (entries && entries.length > limit) return TOO_LARGE;
          const utc = entries?.getChildAt(0);
          const zones = entries?.getChildAt(1);
          value = entries ? Array.from({ length: entries.length }, (_, k) => {
            const raw = entries.isValid(k) ? rawTimestamp(utc, k) : null;
            return raw === null ? null : arrayPair(raw, zones!.get(k));
          }) : null;
        } else if (pair) {
          const v = vectors[j];
          const raw = v?.isValid(index) ? rawTimestamp(v.getChildAt(0), index) : null;
          value = cell(raw === null ? null : pair(raw, v!.getChildAt(1)!.get(index)), fields[j]!.type, limit);
        } else if (format) {
          const raw = rawTimestamp(vectors[j], index);
          value = cell(raw === null ? null : format(raw), fields[j]!.type, limit);
        } else {
          value = cell(vectors[j]?.get(index), fields[j]!.type, limit);
        }
        if (value === TOO_LARGE) return TOO_LARGE;
        row.push(value);
      }
      return row;
    };
    const skeletonBytes = jsonBytes(assemble(arrowKeys, arrowMeta, true, columns, true, [], shapeOmitted));
    const full = fitRows(skeletonBytes, count, getRow);
    if (full.complete) return assemble(arrowKeys, arrowMeta, true, columns, true, full.rows, shapeOmitted) as SqlResult;
    return trimResult(arrowInput, true, true, shapeOmitted, count, getRow);
  }
  const parsed = await res.json().catch(() => ({ code: "INTERNAL_ERROR", message: `HTTP ${res.status}` }));
  const body = isRecord(parsed) ? parsed : {};
  return fitSqlResult({ ...body, ...metadata });
}
