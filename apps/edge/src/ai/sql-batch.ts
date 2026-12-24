// AI SQL 関数の行評価（仕様書 ai-sql.md §3.2）。純粋で、外部送信は invoke にだけ行う。
import {
  Field,
  Float64,
  RecordBatch,
  Schema,
  Struct,
  Table,
  Type,
  Utf8,
  makeData,
  tableFromIPC,
  tableToIPC,
  type Data,
  type DataType,
  type Dictionary,
} from "apache-arrow";
import { CoreFailure, edgeError } from "../core/wasm";

export type AiSqlPurpose = "COMPLETE" | "CLASSIFY" | "EXTRACT" | "SUMMARIZE" | "SENTIMENT" | "TRANSLATE";

export interface AiSqlPlan {
  sql: string;
  columns: (
    | { kind: "pass"; index: number }
    | {
        kind: "ai";
        name: string;
        purpose: AiSqlPurpose;
        model: string | null;
        args: number[];
        labels?: string[];
      }
  )[];
}

export type AiBatchInvoke = (
  model: string,
  purpose: AiSqlPurpose,
  text: string,
  valid: (reply: string) => boolean,
) => Promise<string>;

const MAX_BATCH_ROWS = 128;
const MAX_ROWS = 100_000;
const MAX_BATCHES = 1_024;
const MAX_BATCH_JSON_BYTES = 48 * 1_024;
const MAX_ADAPTER_INPUT_JSON_BYTES = 64 * 1_024;
const MAX_AGGREGATE_ARG_BYTES = 16 * 1_024 * 1_024;
const MAX_AI_OUTPUT_BYTES = 16 * 1_024 * 1_024;
const MAX_OUTPUT_IPC_BYTES = 16 * 1_024 * 1_024;
const MAX_MAPPING_BYTES = 16 * 1_024 * 1_024;
const MAX_UNIQUE_ENTRIES = MAX_BATCHES * MAX_BATCH_ROWS;

const ARITY: Record<AiSqlPurpose, number> = {
  COMPLETE: 1,
  CLASSIFY: 1,
  EXTRACT: 2,
  SUMMARIZE: 1,
  SENTIMENT: 1,
  TRANSLATE: 3,
};

const LOGICAL_TYPE_METADATA_KEY = "shirokuma.logical_type";
const SEMI_STRUCTURED_LOGICAL_TYPES = new Set(["VARIANT", "OBJECT", "ARRAY"]);

const encoder = new TextEncoder();
const ROW_PREFIX = '{"id":';
const ROW_MIDDLE = ',"args":';
const ROW_SUFFIX = "}";
const STREAM_SUFFIX = "]}";

function utf8ByteLength(value: string): number {
  return encoder.encode(value).byteLength;
}

/** JSON.stringify(value) の外側引用符の中身が占める UTF-8 バイト数。 */
function jsonStringContentBytes(value: string): number {
  const encoded = JSON.stringify(value);
  if (encoded === undefined) {
    throw edgeError("INTERNAL_ERROR", "AI SQL encoding failed.");
  }
  return utf8ByteLength(encoded) - 2;
}

// Adapter serializes the request fields as {"text":<JSON.stringify(text)>}.
const ADAPTER_TEXT_FIELD_BYTES = utf8ByteLength('{"text":}');
const JSON_STRING_QUOTES_BYTES = 2;
const OUTER_ENVELOPE_BYTES = ADAPTER_TEXT_FIELD_BYTES + JSON_STRING_QUOTES_BYTES;

const ROW_INNER_FIXED =
  utf8ByteLength(ROW_PREFIX) + utf8ByteLength(ROW_MIDDLE) + utf8ByteLength(ROW_SUFFIX);
const ROW_OUTER_FIXED =
  jsonStringContentBytes(ROW_PREFIX) +
  jsonStringContentBytes(ROW_MIDDLE) +
  jsonStringContentBytes(ROW_SUFFIX);
const STREAM_SUFFIX_BYTES = utf8ByteLength(STREAM_SUFFIX);

interface BatchBase {
  text: string;
  inner: number;
  outer: number;
}

const baseCache = new Map<AiSqlPurpose, BatchBase>();

function batchBase(purpose: AiSqlPurpose): BatchBase {
  let base = baseCache.get(purpose);
  if (base === undefined) {
    const text = `{"purpose":${JSON.stringify(purpose)},"rows":[`;
    base = { text, inner: utf8ByteLength(text), outer: jsonStringContentBytes(text) };
    baseCache.set(purpose, base);
  }
  return base;
}

function digitCount(value: number): number {
  return value < 10 ? 1 : value < 100 ? 2 : 3;
}

interface Entry {
  index: number;
  model: string;
  purpose: AiSqlPurpose;
  labelsSet: Set<string> | undefined;
  argsJson: string;
  innerArgsBytes: number;
  outerArgsBytes: number;
  multiplicity: number;
}

interface Group {
  model: string;
  purpose: AiSqlPurpose;
  entries: Entry[];
  byArgs: Map<string, Entry>;
}

interface AiColumn {
  kind: "ai";
  purpose: AiSqlPurpose;
  model: string;
  argIndices: number[];
  labels: string[] | undefined;
  labelsSet: Set<string> | undefined;
  groupKey: string;
  group: Group | undefined;
  mapping: Int32Array;
}

interface PassColumn {
  kind: "pass";
  index: number;
}

interface Batch {
  model: string;
  purpose: AiSqlPurpose;
  entries: Entry[];
  text: string;
}

interface ReplyAnalysis {
  valid: boolean;
  fatal: boolean;
  values: (string | number | null)[];
}

function invalidPlan(message = "Invalid AI SQL plan."): never {
  throw edgeError("INVALID_PARAMETER_VALUE", message);
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isStringType(type: DataType): boolean {
  const typeId = type.typeId;
  if (typeId === Type.Null) return true;
  if (typeId === Type.Utf8 || typeId === Type.LargeUtf8 || typeId === Type.Utf8View) return true;
  if (typeId === Type.Dictionary) return isStringType((type as Dictionary).dictionary);
  return false;
}

function isSemiStructuredField(field: Field): boolean {
  const logicalType = field.metadata?.get(LOGICAL_TYPE_METADATA_KEY);
  if (typeof logicalType !== "string") return false;
  return SEMI_STRUCTURED_LOGICAL_TYPES.has(logicalType.trim().toUpperCase());
}

function validReplyValue(value: unknown, purpose: AiSqlPurpose, entry: Entry): boolean {
  if (purpose === "SENTIMENT") {
    return typeof value === "number" && Number.isFinite(value) && value >= -1 && value <= 1;
  }
  if (typeof value !== "string") return false;
  if (purpose === "CLASSIFY") return entry.labelsSet?.has(value) === true;
  return true;
}

/** 応答を検査する。ERROR では valid=false を失敗に、NULL では fatal/行単位の値を返す。 */
function analyzeReply(raw: unknown, purpose: AiSqlPurpose, entries: Entry[]): ReplyAnalysis {
  const count = entries.length;
  const values: (string | number | null)[] = new Array<string | number | null>(count).fill(null);
  if (typeof raw !== "string") return { valid: false, fatal: true, values };
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return { valid: false, fatal: true, values };
  }
  if (!isPlainObject(parsed)) return { valid: false, fatal: true, values };
  const keys = Object.keys(parsed);
  if (keys.length !== 1 || !Object.hasOwn(parsed, "rows")) {
    return { valid: false, fatal: true, values };
  }
  const rows = parsed["rows"];
  if (!Array.isArray(rows)) return { valid: false, fatal: true, values };

  const seen = new Uint8Array(count);
  const bad = new Uint8Array(count);
  let invalid = false;

  for (const row of rows) {
    if (!isPlainObject(row)) return { valid: false, fatal: true, values };
    const id = row["id"];
    if (typeof id !== "number" || !Number.isInteger(id) || id < 0 || id >= count) {
      return { valid: false, fatal: true, values };
    }
    const rowKeys = Object.keys(row);
    let rowBad =
      rowKeys.length !== 2 || !Object.hasOwn(row, "id") || !Object.hasOwn(row, "value");
    const value = row["value"];
    if (!rowBad && !validReplyValue(value, purpose, entries[id]!)) rowBad = true;
    if (seen[id] === 1) {
      bad[id] = 1;
      values[id] = null;
      invalid = true;
      continue;
    }
    seen[id] = 1;
    if (rowBad) {
      bad[id] = 1;
      values[id] = null;
      invalid = true;
    } else {
      values[id] = value as string | number;
    }
  }

  for (let id = 0; id < count; id++) {
    if (seen[id] === 0) {
      bad[id] = 1;
      values[id] = null;
      invalid = true;
    } else if (bad[id] === 1) {
      values[id] = null;
      invalid = true;
    }
  }

  return { valid: !invalid, fatal: false, values };
}

function makeUtf8Data(
  mapping: Int32Array,
  offset: number,
  count: number,
  encodedResults: readonly (Uint8Array | null)[],
): Data<Utf8> {
  const offsets = new Int32Array(count + 1);
  let totalBytes = 0;
  let nullCount = 0;
  for (let i = 0; i < count; i++) {
    const index = mapping[offset + i]!;
    const bytes = index < 0 ? null : encodedResults[index]!;
    if (bytes === null) {
      nullCount++;
    } else {
      totalBytes += bytes.byteLength;
      if (totalBytes > 0x7fff_ffff) {
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL output exceeds the size limit.");
      }
    }
    offsets[i + 1] = totalBytes;
  }
  const data = new Uint8Array(totalBytes);
  const bitmap = nullCount > 0 ? new Uint8Array((count + 7) >> 3) : undefined;
  for (let i = 0; i < count; i++) {
    const index = mapping[offset + i]!;
    const bytes = index < 0 ? null : encodedResults[index]!;
    if (bytes === null) continue;
    data.set(bytes, offsets[i]!);
    if (bitmap !== undefined) bitmap[i >> 3]! |= 1 << (i & 7);
  }
  if (bitmap !== undefined) {
    return makeData<Utf8>({
      type: new Utf8(),
      length: count,
      valueOffsets: offsets,
      data,
      nullBitmap: bitmap,
      nullCount,
    });
  }
  return makeData<Utf8>({ type: new Utf8(), length: count, valueOffsets: offsets, data });
}

function makeFloat64Data(
  mapping: Int32Array,
  offset: number,
  count: number,
  results: readonly (string | number | null)[],
): Data<Float64> {
  const data = new Float64Array(count);
  const bitmap = new Uint8Array((count + 7) >> 3);
  let nullCount = 0;
  for (let i = 0; i < count; i++) {
    const index = mapping[offset + i]!;
    const value = index < 0 ? null : results[index]!;
    if (value === null) {
      nullCount++;
      continue;
    }
    if (typeof value !== "number" || !Number.isFinite(value)) {
      throw edgeError("INTERNAL_ERROR", "Invalid AI SQL result value.");
    }
    data[i] = value;
    bitmap[i >> 3]! |= 1 << (i & 7);
  }
  if (nullCount > 0) {
    return makeData<Float64>({
      type: new Float64(),
      length: count,
      data,
      nullBitmap: bitmap,
      nullCount,
    });
  }
  return makeData<Float64>({ type: new Float64(), length: count, data });
}

function batchText(purpose: AiSqlPurpose, entries: Entry[]): string {
  const rows = new Array<string>(entries.length);
  for (let i = 0; i < entries.length; i++) {
    rows[i] = `${ROW_PREFIX}${i}${ROW_MIDDLE}${entries[i]!.argsJson}${ROW_SUFFIX}`;
  }
  return `${batchBase(purpose).text}${rows.join(",")}${STREAM_SUFFIX}`;
}

export async function evaluateAiSql(
  plan: AiSqlPlan,
  input: Uint8Array,
  mode: "ERROR" | "NULL",
  invoke: AiBatchInvoke,
): Promise<Uint8Array> {
  if (mode !== "ERROR" && mode !== "NULL") invalidPlan("Invalid AI row error mode.");
  let table: Table;
  try {
    table = tableFromIPC(input);
  } catch {
    throw edgeError("INVALID_PARAMETER_VALUE", "Invalid AI SQL input.");
  }
  if (plan === null || typeof plan !== "object" || !Array.isArray(plan.columns)) invalidPlan();

  const inputFields = table.schema.fields;
  let totalRows = 0;
  for (const batch of table.batches) totalRows += batch.numRows;
  if (totalRows > MAX_ROWS) {
    throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL input exceeds the row limit.");
  }

  const outputs: (PassColumn | AiColumn)[] = [];
  const aiColumns: AiColumn[] = [];
  const fields: Field[] = [];
  let mappingBytes = 0;

  for (const raw of plan.columns) {
    if (raw === null || typeof raw !== "object") invalidPlan();
    if (raw.kind === "pass") {
      if (!Number.isInteger(raw.index) || raw.index < 0 || raw.index >= inputFields.length) {
        invalidPlan();
      }
      const field = inputFields[raw.index]!;
      fields.push(new Field(field.name, field.type, field.nullable));
      outputs.push({ kind: "pass", index: raw.index });
      continue;
    }
    if (raw.kind !== "ai") invalidPlan();
    if (typeof raw.name !== "string" || raw.name.length === 0) invalidPlan();
    if (
      typeof raw.purpose !== "string" ||
      !Object.hasOwn(ARITY, raw.purpose) ||
      !Object.hasOwn(raw, "args")
    ) {
      invalidPlan();
    }
    const purpose = raw.purpose as AiSqlPurpose;
    if (typeof raw.model !== "string" || raw.model.length === 0) {
      throw edgeError("AI_UNAVAILABLE", "An AI model is not configured for this purpose.");
    }
    if (!Array.isArray(raw.args)) invalidPlan();
    const nullLabels = purpose === "CLASSIFY" && raw.args.length === 2;
    if (raw.args.length !== ARITY[purpose] && !nullLabels) invalidPlan();
    const argIndices: number[] = [];
    for (const index of raw.args) {
      if (!Number.isInteger(index) || index < 0 || index >= inputFields.length) invalidPlan();
      const field = inputFields[index]!;
      if (!isStringType(field.type) || isSemiStructuredField(field)) {
        throw edgeError("INVALID_PARAMETER_VALUE", "AI SQL arguments must be strings.");
      }
      argIndices.push(index);
    }
    if (nullLabels && inputFields[argIndices[1]!]!.type.typeId !== Type.Null) {
      invalidPlan();
    }
    let labels: string[] | undefined;
    let labelsSet: Set<string> | undefined;
    if (purpose === "CLASSIFY") {
      if (!Array.isArray(raw.labels) || raw.labels.length === 0) invalidPlan();
      labels = [];
      labelsSet = new Set<string>();
      for (const label of raw.labels) {
        if (typeof label !== "string" || labelsSet.has(label)) invalidPlan();
        labelsSet.add(label);
        labels.push(label);
      }
    } else if (raw.labels !== undefined) {
      invalidPlan();
    }
    const mappingSize = totalRows * Int32Array.BYTES_PER_ELEMENT;
    if (mappingSize > MAX_MAPPING_BYTES - mappingBytes) {
      throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL plan exceeds the row mapping limit.");
    }
    mappingBytes += mappingSize;
    const mapping = new Int32Array(totalRows);
    mapping.fill(-1);
    const column: AiColumn = {
      kind: "ai",
      purpose,
      model: raw.model,
      argIndices,
      labels,
      labelsSet,
      groupKey: JSON.stringify([raw.model, purpose]),
      group: undefined,
      mapping,
    };
    fields.push(new Field(raw.name, purpose === "SENTIMENT" ? new Float64() : new Utf8(), true));
    outputs.push(column);
    aiColumns.push(column);
  }

  const schema = new Schema(fields);
  const groups = new Map<string, Group>();
  const entries: Entry[] = [];
  let aggregateArgBytes = 0;

  let offset = 0;
  for (const inputBatch of table.batches) {
    const argVectors = aiColumns.map((column) =>
      column.argIndices.map((index) => inputBatch.getChildAt(index)!),
    );
    const rows = inputBatch.numRows;
    for (let row = 0; row < rows; row++) {
      const flat = offset + row;
      for (let c = 0; c < aiColumns.length; c++) {
        const column = aiColumns[c]!;
        const vectors = argVectors[c]!;
        const values = new Array<string>(vectors.length);
        let isNull = false;
        for (let a = 0; a < vectors.length; a++) {
          const vector = vectors[a]!;
          if (vector.type.typeId === Type.Null || !vector.isValid(row)) {
            isNull = true;
            break;
          }
          const value = vector.get(row);
          if (typeof value !== "string") {
            throw edgeError("INVALID_PARAMETER_VALUE", "AI SQL arguments must be strings.");
          }
          values[a] = value;
        }
        if (isNull) continue;
        const requestArgs: (string | string[])[] =
          column.purpose === "CLASSIFY" ? [...values, column.labels!] : values;
        const encoded = JSON.stringify(requestArgs);
        if (encoded === undefined) {
          throw edgeError("INTERNAL_ERROR", "AI SQL argument encoding failed.");
        }
        const argsJson = encoded;
        let group = column.group;
        if (group === undefined) {
          group = groups.get(column.groupKey);
          if (group === undefined) {
            group = { model: column.model, purpose: column.purpose, entries: [], byArgs: new Map() };
            groups.set(column.groupKey, group);
          }
          column.group = group;
        }
        let entry = group.byArgs.get(argsJson);
        if (entry === undefined) {
          if (entries.length >= MAX_UNIQUE_ENTRIES) {
            throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL input exceeds the unique row limit.");
          }
          if (argsJson.length > MAX_BATCH_JSON_BYTES) {
            throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL batch exceeds the size limit.");
          }
          if (argsJson.length > MAX_AGGREGATE_ARG_BYTES - aggregateArgBytes) {
            throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL arguments exceed the size limit.");
          }
          const innerArgsBytes = utf8ByteLength(argsJson);
          if (innerArgsBytes > MAX_AGGREGATE_ARG_BYTES - aggregateArgBytes) {
            throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL arguments exceed the size limit.");
          }
          aggregateArgBytes += innerArgsBytes;
          entry = {
            index: entries.length,
            model: column.model,
            purpose: column.purpose,
            labelsSet: column.labelsSet,
            argsJson,
            innerArgsBytes,
            outerArgsBytes: jsonStringContentBytes(argsJson),
            multiplicity: 0,
          };
          group.byArgs.set(argsJson, entry);
          group.entries.push(entry);
          entries.push(entry);
        }
        column.mapping[flat] = entry.index;
        entry.multiplicity++;
      }
    }
    offset += rows;
  }

  const batches: Batch[] = [];
  for (const group of groups.values()) {
    const base = batchBase(group.purpose);
    let currentEntries: Entry[] = [];
    let currentInner = 0;
    let currentOuter = 0;
    const finalize = (): void => {
      if (currentEntries.length === 0) return;
      if (batches.length >= MAX_BATCHES) {
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL request exceeds the batch limit.");
      }
      batches.push({
        model: group.model,
        purpose: group.purpose,
        entries: currentEntries,
        text: batchText(group.purpose, currentEntries),
      });
      currentEntries = [];
      currentInner = 0;
      currentOuter = 0;
    };

    for (const entry of group.entries) {
      if (currentEntries.length >= MAX_BATCH_ROWS) finalize();
      if (currentEntries.length > 0) {
        const id = currentEntries.length;
        const digits = digitCount(id);
        const nextInner = currentInner + 1 + ROW_INNER_FIXED + digits + entry.innerArgsBytes;
        const nextOuter = currentOuter + 1 + ROW_OUTER_FIXED + digits + entry.outerArgsBytes;
        if (nextInner <= MAX_BATCH_JSON_BYTES && nextOuter <= MAX_ADAPTER_INPUT_JSON_BYTES) {
          currentEntries.push(entry);
          currentInner = nextInner;
          currentOuter = nextOuter;
          continue;
        }
        finalize();
      }
      const inner = base.inner + STREAM_SUFFIX_BYTES + ROW_INNER_FIXED + 1 + entry.innerArgsBytes;
      const outer =
        OUTER_ENVELOPE_BYTES +
        base.outer +
        STREAM_SUFFIX_BYTES +
        ROW_OUTER_FIXED +
        1 +
        entry.outerArgsBytes;
      if (inner > MAX_BATCH_JSON_BYTES || outer > MAX_ADAPTER_INPUT_JSON_BYTES) {
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL batch exceeds the size limit.");
      }
      currentEntries = [entry];
      currentInner = inner;
      currentOuter = outer;
    }
    finalize();
  }

  const results: (string | number | null)[] = new Array<string | number | null>(entries.length).fill(null);
  const encodedResults: (Uint8Array | null)[] = new Array<Uint8Array | null>(entries.length).fill(null);
  let aiOutputBytes = 0;
  const recordResult = (index: number, value: string | number | null): void => {
    const entry = entries[index]!;
    results[index] = value;
    encodedResults[index] = null;
    if (value === null) return;
    let bytes: Uint8Array | null = null;
    let byteCost: number;
    if (typeof value === "string") {
      bytes = encoder.encode(value);
      byteCost = bytes.byteLength;
    } else {
      if (!Number.isFinite(value)) {
        throw edgeError("INTERNAL_ERROR", "Invalid AI SQL result value.");
      }
      byteCost = 8;
    }
    if (byteCost > 0) {
      const remaining = MAX_AI_OUTPUT_BYTES - aiOutputBytes;
      if (entry.multiplicity > Math.floor(remaining / byteCost)) {
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL output exceeds the value size limit.");
      }
      aiOutputBytes += byteCost * entry.multiplicity;
    }
    encodedResults[index] = bytes;
  };

  for (const batch of batches) {
    const valid = (reply: string): boolean =>
      analyzeReply(reply, batch.purpose, batch.entries).valid;
    let reply: string;
    try {
      reply = await invoke(batch.model, batch.purpose, batch.text, valid);
    } catch (error) {
      if (mode === "NULL" && error instanceof CoreFailure && error.code === "AI_RESPONSE_INVALID") {
        for (const entry of batch.entries) {
          results[entry.index] = null;
          encodedResults[entry.index] = null;
        }
        continue;
      }
      throw error;
    }
    const analysis = analyzeReply(reply, batch.purpose, batch.entries);
    if (!analysis.valid && mode === "ERROR") {
      throw edgeError("AI_RESPONSE_INVALID", "The AI response is invalid.");
    }
    if (analysis.fatal) {
      for (const entry of batch.entries) {
        results[entry.index] = null;
        encodedResults[entry.index] = null;
      }
    } else {
      for (let id = 0; id < batch.entries.length; id++) {
        const entry = batch.entries[id]!;
        recordResult(entry.index, analysis.values[id]!);
      }
    }
  }

  const outputBatches: RecordBatch[] = [];
  let rowOffset = 0;
  for (const inputBatch of table.batches) {
    const count = inputBatch.numRows;
    const children: Data[] = [];
    for (const column of outputs) {
      if (column.kind === "pass") {
        const child = inputBatch.data.children[column.index];
        if (child === undefined) {
          throw edgeError("INTERNAL_ERROR", "AI SQL pass-through column is missing.");
        }
        children.push(child);
      } else if (column.purpose === "SENTIMENT") {
        children.push(makeFloat64Data(column.mapping, rowOffset, count, results));
      } else {
        children.push(makeUtf8Data(column.mapping, rowOffset, count, encodedResults));
      }
    }
    outputBatches.push(
      new RecordBatch(
        schema,
        makeData({ type: new Struct(schema.fields), length: count, children }),
      ),
    );
    rowOffset += count;
  }

  const outputBytes = new Uint8Array(tableToIPC(new Table(schema, outputBatches), "stream"));
  if (outputBytes.byteLength > MAX_OUTPUT_IPC_BYTES) {
    throw edgeError("RESOURCE_LIMIT_EXCEEDED", "AI SQL output exceeds the IPC size limit.");
  }
  return outputBytes;
}
