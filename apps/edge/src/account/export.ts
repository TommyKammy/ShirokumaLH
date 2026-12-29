import { DataType, Type, tableFromIPC } from "apache-arrow";
import type { ExportOptions } from "../core/types";
import { edgeError } from "../core/wasm";

export const EXPORT_LIMIT_BYTES = 16 * 1024 * 1024;

interface ColumnVector {
  data: { values: ArrayLike<bigint | number> }[];
  isValid(index: number): boolean;
  get(index: number): unknown;
  getChildAt(index: number): ColumnVector | null;
}

type ColumnType = DataType & {
  unit?: number;
  timezone?: string | null;
  scale?: number;
  bitWidth?: number;
};

const unsupported = (message: string) => edgeError("FEATURE_NOT_SUPPORTED", message);

function decimalText(words: Uint32Array, scale: number): string {
  let n = 0n;
  for (let i = words.length - 1; i >= 0; i--) n = (n << 32n) | BigInt(words[i]!);
  const bits = BigInt(words.length * 32);
  if (words.length > 0 && (words[words.length - 1]! & 0x8000_0000) !== 0) n -= 1n << bits;
  const negative = n < 0n;
  let digits = (negative ? -n : n).toString();
  if (scale > 0) {
    digits = digits.padStart(scale + 1, "0");
    digits = `${digits.slice(0, -scale)}.${digits.slice(-scale)}`;
  } else if (scale < 0) {
    digits = n === 0n ? "0" : digits + "0".repeat(-scale);
  }
  return negative ? `-${digits}` : digits;
}

function floorDiv(a: bigint, b: bigint): bigint {
  let q = a / b;
  if (a % b !== 0n && (a < 0n) !== (b < 0n)) q -= 1n;
  return q;
}

function mod(a: bigint, b: bigint): bigint {
  return ((a % b) + b) % b;
}

function civilDate(epochDays: bigint): string {
  let z = Number(epochDays) + 719468;
  if (!Number.isSafeInteger(z)) throw unsupported("DATE value is out of range for CSV export.");
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor(
    (doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365,
  );
  let year = yoe + era * 400;
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const day = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const month = mp + (mp < 10 ? 3 : -9);
  year += month <= 2 ? 1 : 0;
  const pad = (n: number, width = 2) => String(n).padStart(width, "0");
  const yearText = year < 0 ? `-${pad(-year, 4)}` : pad(year, 4);
  return `${yearText}-${pad(month)}-${pad(day)}`;
}

const UNIT_DIGITS = [0, 3, 6, 9];

function rawValue(vector: ColumnVector, row: number): bigint | number {
  const value = vector.data[0]?.values[row];
  if (value === undefined) throw unsupported("Unsupported Arrow vector layout for CSV export.");
  return value;
}

function dateText(vector: ColumnVector, row: number, type: ColumnType): string {
  if (type.unit === 0) return civilDate(BigInt(rawValue(vector, row)));
  if (type.unit === 1) return civilDate(floorDiv(BigInt(rawValue(vector, row)), 86_400_000n));
  throw unsupported("Unsupported DATE unit for CSV export.");
}

function timestampText(vector: ColumnVector, row: number, type: ColumnType, offset = 0): string {
  const digits = UNIT_DIGITS[type.unit ?? -1];
  if (digits === undefined) throw unsupported("Unsupported TIMESTAMP unit for CSV export.");
  const raw = BigInt(rawValue(vector, row));
  const unit = 10n ** BigInt(digits);
  const fraction = mod(raw, unit);
  const seconds = floorDiv(raw, unit) + BigInt(offset) * 60n;
  const days = floorDiv(seconds, 86_400n);
  const daySeconds = mod(seconds, 86_400n);
  const hh = String(Number(daySeconds / 3600n)).padStart(2, "0");
  const mm = String(Number((daySeconds % 3600n) / 60n)).padStart(2, "0");
  const ss = String(Number(daySeconds % 60n)).padStart(2, "0");
  const fractionText = digits > 0 ? "." + fraction.toString().padStart(digits, "0") : "";
  const date = civilDate(days);
  if (offset !== 0) {
    const minutes = Math.abs(offset);
    const zone = (offset < 0 ? "-" : "+") + String(Math.floor(minutes / 60)).padStart(2, "0") +
      ":" + String(minutes % 60).padStart(2, "0");
    return `${date}T${hh}:${mm}:${ss}${fractionText}${zone}`;
  }
  if (type.timezone) return `${date}T${hh}:${mm}:${ss}${fractionText}Z`;
  return `${date} ${hh}:${mm}:${ss}${fractionText}`;
}

function timeText(vector: ColumnVector, row: number, type: ColumnType): string {
  const digits = UNIT_DIGITS[type.unit ?? -1];
  if (digits === undefined) throw unsupported("Unsupported TIME unit for CSV export.");
  const raw = BigInt(rawValue(vector, row));
  if (raw < 0n) throw unsupported("Negative TIME values are not supported for CSV export.");
  const unit = 10n ** BigInt(digits);
  const seconds = raw / unit;
  if (seconds >= 86_400n) throw unsupported("TIME value is out of range for CSV export.");
  const fraction = raw % unit;
  const hh = String(Number(seconds / 3600n)).padStart(2, "0");
  const mm = String(Number((seconds % 3600n) / 60n)).padStart(2, "0");
  const ss = String(Number(seconds % 60n)).padStart(2, "0");
  const fractionText = digits > 0 ? "." + fraction.toString().padStart(digits, "0") : "";
  return `${hh}:${mm}:${ss}${fractionText}`;
}

function columnFormatter(type: DataType): (vector: ColumnVector, row: number) => string | null {
  const t = type as ColumnType;
  switch (t.typeId) {
    case Type.Null:
      return () => null;
    case Type.Bool:
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const value = vector.get(row);
        if (typeof value !== "boolean") throw unsupported("Invalid BOOLEAN value for CSV export.");
        return value ? "true" : "false";
      };
    case Type.Int:
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const value = vector.get(row);
        if (typeof value === "bigint") return value.toString();
        if (typeof value === "number" && Number.isInteger(value)) return String(value);
        throw unsupported("Invalid integer value for CSV export.");
      };
    case Type.Float:
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const value = vector.get(row);
        if (typeof value !== "number" || !Number.isFinite(value)) {
          throw unsupported("Non-finite floating point values are not supported for CSV export.");
        }
        return String(value);
      };
    case Type.Utf8:
    case Type.LargeUtf8:
    case Type.Utf8View:
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const value = vector.get(row);
        if (typeof value !== "string") throw unsupported("Invalid string value for CSV export.");
        return value;
      };
    case Type.Decimal:
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const value = vector.get(row);
        if (!(value instanceof Uint32Array)) throw unsupported("Invalid DECIMAL value for CSV export.");
        return decimalText(value, t.scale ?? 0);
      };
    case Type.Date:
      return (vector, row) => (vector.isValid(row) ? dateText(vector, row, t) : null);
    case Type.Struct: {
      const [utc, zone] = type.children;
      if (type.children.length !== 2 || utc?.name !== "__lh_utc_us" ||
          !DataType.isTimestamp(utc.type) || utc.type.unit !== 2 || !utc.type.timezone ||
          zone?.name !== "__lh_offset_minutes" || !DataType.isInt(zone.type) ||
          !zone.type.isSigned || ![16, 32].includes(zone.type.bitWidth)) {
        throw unsupported("Unsupported struct for CSV export.");
      }
      return (vector, row) => {
        if (!vector.isValid(row)) return null;
        const instant = vector.getChildAt(0);
        const offset = vector.getChildAt(1)?.get(row);
        if (!instant?.isValid(row) || typeof offset !== "number" ||
            !Number.isInteger(offset) || Math.abs(offset) >= 1440) {
          throw unsupported("Invalid TIMESTAMP_TZ value for CSV export.");
        }
        return timestampText(instant, row, utc.type, offset);
      };
    }
    case Type.Timestamp:
      return (vector, row) => (vector.isValid(row) ? timestampText(vector, row, t) : null);
    case Type.Time:
      return (vector, row) => (vector.isValid(row) ? timeText(vector, row, t) : null);
    case Type.Binary:
    case Type.LargeBinary:
    case Type.BinaryView:
    case Type.FixedSizeBinary:
      throw unsupported("BINARY values cannot be exported to CSV; cast the value to VARCHAR explicitly.");
    default:
      throw unsupported(`Arrow type ${String(type)} cannot be exported to CSV.`);
  }
}

function validateOptions(options: ExportOptions) {
  const delimiter = options.delimiter;
  const quote = options.quote;
  const nullStrings = options.null_strings?.length ? options.null_strings : [options.null_string];
  if (
    [...delimiter].length !== 1 ||
    [...quote].length !== 1 ||
    delimiter === quote ||
    /[\r\n\0]/.test(delimiter) ||
    /[\r\n\0]/.test(quote)
  ) {
    throw unsupported("The CSV delimiter and quote must be distinct single characters.");
  }
  for (const token of nullStrings) {
    if (!token || token.includes(delimiter) || token.includes(quote) || /[\r\n\0]/.test(token)) {
      throw unsupported("NULL_IF cannot be represented unambiguously in CSV export.");
    }
  }
  return { delimiter, quote, nullStrings, nullText: nullStrings[0]! };
}

export function arrowToCsv(
  bytes: Uint8Array,
  options: ExportOptions,
): { csv: Uint8Array; rows: number; bytes: number } {
  const { delimiter, quote, nullStrings, nullText } = validateOptions(options);
  const table = tableFromIPC(bytes);
  const fields = table.schema.fields;
  const formatters = fields.map((field) => columnFormatter(field.type));
  const nullTokens = new Set(nullStrings);
  const escape = (text: string) => {
    if (
      text === "" ||
      nullTokens.has(text) ||
      text.includes(delimiter) ||
      text.includes(quote) ||
      text.includes("\n") ||
      text.includes("\r")
    ) {
      return quote + text.split(quote).join(quote + quote) + quote;
    }
    return text;
  };
  const encoder = new TextEncoder();
  const parts: Uint8Array[] = [];
  let total = 0;
  let rows = 0;
  for (const batch of table.batches) {
    const vectors = fields.map((_, j) => batch.getChildAt(j) as unknown as ColumnVector);
    for (let r = 0; r < batch.numRows; r++) {
      const values: string[] = [];
      for (let j = 0; j < fields.length; j++) {
        const value = formatters[j]!(vectors[j]!, r);
        values.push(value === null ? nullText : escape(value));
      }
      const encoded = encoder.encode(values.join(delimiter) + "\n");
      total += encoded.byteLength;
      if (total > EXPORT_LIMIT_BYTES) {
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "COPY INTO @stage exceeds the export size limit.");
      }
      parts.push(encoded);
      rows++;
    }
  }
  const csv = new Uint8Array(total);
  let offset = 0;
  for (const part of parts) {
    csv.set(part, offset);
    offset += part.byteLength;
  }
  return { csv, rows, bytes: total };
}

export async function sha256Hex(bytes: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", bytes as unknown as BufferSource);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

export function bytesToBase64(bytes: Uint8Array): string {
  let result = "";
  for (let start = 0; start < bytes.length; start += 24576) {
    result += btoa(String.fromCharCode(...bytes.subarray(start, start + 24576)));
  }
  return result;
}

export function base64ToBytes(text: string): Uint8Array {
  const binary = atob(text);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
  return out;
}
