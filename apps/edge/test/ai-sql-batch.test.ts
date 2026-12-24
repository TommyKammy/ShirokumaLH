import {
  Field,
  Float64,
  Int64,
  Null,
  RecordBatch,
  Schema,
  Struct,
  Table,
  Type,
  Utf8,
  makeData,
  tableFromArrays,
  tableFromIPC,
  tableToIPC,
  vectorFromArray,
  type Data,
  type Vector,
} from "apache-arrow";
import { describe, expect, it } from "vitest";
import {
  evaluateAiSql,
  type AiBatchInvoke,
  type AiSqlPlan,
  type AiSqlPurpose,
} from "../src/ai/sql-batch";
import { CoreFailure, edgeError } from "../src/core/wasm";

const encoder = new TextEncoder();

type DecodedTable = Omit<Table, "getChildAt"> & {
  getChildAt(index: number): Vector;
};

function decode(bytes: Uint8Array): DecodedTable {
  return tableFromIPC(bytes) as unknown as DecodedTable;
}

function utf8Data(values: (string | null)[]): Data {
  const count = values.length;
  const offsets = new Int32Array(count + 1);
  const encoded: (Uint8Array | null)[] = new Array<Uint8Array | null>(count);
  let total = 0;
  let nulls = 0;
  for (let i = 0; i < count; i++) {
    const value = values[i]!;
    if (value === null) {
      nulls++;
      offsets[i + 1] = total;
    } else {
      const bytes = encoder.encode(value);
      encoded[i] = bytes;
      total += bytes.length;
      offsets[i + 1] = total;
    }
  }
  const data = new Uint8Array(total);
  const bitmap = nulls > 0 ? new Uint8Array((count + 7) >> 3) : undefined;
  let pos = 0;
  for (let i = 0; i < count; i++) {
    const bytes = encoded[i];
    if (bytes === null || bytes === undefined) continue;
    data.set(bytes, pos);
    pos += bytes.length;
    if (bitmap) bitmap[i >> 3]! |= 1 << (i & 7);
  }
  if (nulls > 0) {
    return makeData<Utf8>({
      type: new Utf8(),
      length: count,
      valueOffsets: offsets,
      data,
      nullBitmap: bitmap!,
      nullCount: nulls,
    });
  }
  return makeData<Utf8>({ type: new Utf8(), length: count, valueOffsets: offsets, data });
}

function int64Data(values: (bigint | null)[]): Data {
  const count = values.length;
  const data = new BigInt64Array(count);
  let nulls = 0;
  const bitmap = new Uint8Array((count + 7) >> 3);
  for (let i = 0; i < count; i++) {
    const value = values[i]!;
    if (value === null) {
      nulls++;
      continue;
    }
    data[i] = value;
    bitmap[i >> 3]! |= 1 << (i & 7);
  }
  if (nulls > 0) {
    return makeData<Int64>({
      type: new Int64(),
      length: count,
      data,
      nullBitmap: bitmap,
      nullCount: nulls,
    });
  }
  return makeData<Int64>({ type: new Int64(), length: count, data });
}

function encode(schema: Schema, batches: Data[][]): Uint8Array {
  const records = batches.map((children) => {
    const length = children[0]?.length ?? 0;
    return new RecordBatch(
      schema,
      makeData({ type: new Struct(schema.fields), length, children }),
    );
  });
  return new Uint8Array(tableToIPC(new Table(schema, records), "stream"));
}

function input(
  fields: Field[],
  batches: Data[][],
  metadata?: Map<string, string>,
): Uint8Array {
  return encode(new Schema(fields, metadata ?? null), batches);
}

function pass(index: number): AiSqlPlan["columns"][number] {
  return { kind: "pass", index };
}

function ai(
  name: string,
  purpose: AiSqlPurpose,
  model: string | null,
  args: number[],
  labels?: string[],
): AiSqlPlan["columns"][number] {
  return labels === undefined
    ? { kind: "ai", name, purpose, model, args }
    : { kind: "ai", name, purpose, model, args, labels };
}

function plan(columns: AiSqlPlan["columns"]): AiSqlPlan {
  return { sql: "SELECT ...", columns };
}

type RequestRow = { id: number; args: (string | string[])[] };
interface CapturedCall {
  model: string;
  purpose: AiSqlPurpose;
  text: string;
  request: { purpose: AiSqlPurpose; rows: RequestRow[] };
}

function parseRequest(text: string): { purpose: AiSqlPurpose; rows: RequestRow[] } {
  return JSON.parse(text) as { purpose: AiSqlPurpose; rows: RequestRow[] };
}

function defaultValue(
  purpose: AiSqlPurpose,
  args: (string | string[])[],
): string | number | number[] {
  switch (purpose) {
    case "SENTIMENT": {
      const text = args[0] as string;
      return text === "hello" ? -0.25 : text === "" ? 0.5 : 1;
    }
    case "CLASSIFY": {
      const text = args[0] as string;
      const labels = args[1] as string[];
      return text === "" ? labels[labels.length - 1]! : labels[0]!;
    }
    case "COMPLETE":
      return `out:${args[0] as string}`;
    case "EXTRACT":
      return `ex:${args[0] as string}:${args[1] as string}`;
    case "SUMMARIZE":
      return `sum:${args[0] as string}`;
    case "TRANSLATE":
      return `tr:${(args as string[]).join("|")}`;
    case "EMBED":
      return [1, 0, 0];
  }
}

function echoInvoke(calls: CapturedCall[], shuffle = true): AiBatchInvoke {
  return async (model, purpose, text, valid) => {
    const request = parseRequest(text);
    calls.push({ model, purpose, text, request });
    const rows = request.rows.map((row) => ({
      id: row.id,
      value: defaultValue(purpose, row.args),
    }));
    if (shuffle) rows.reverse();
    const reply = JSON.stringify({ rows });
    expect(valid(reply)).toBe(true);
    return reply;
  };
}

function singleTextInput(values: (string | null)[]): Uint8Array {
  return input([new Field("TEXT", new Utf8(), true)], [[utf8Data(values)]]);
}

async function expectFailure(promise: Promise<unknown>, code: string): Promise<CoreFailure> {
  try {
    await promise;
  } catch (error) {
    expect(error).toBeInstanceOf(CoreFailure);
    expect((error as CoreFailure).code).toBe(code);
    return error as CoreFailure;
  }
  throw new Error(`expected ${code}`);
}

function byteLength(value: string): number {
  return encoder.encode(value).length;
}

describe("evaluateAiSql", () => {
  it("evaluates every purpose with all dynamic args, nulls, empty strings, and multiple record batches", async () => {
    const fields = [
      new Field("ID", new Int64(), true),
      new Field("TEXT", new Utf8(), true),
      new Field("QUESTION", new Utf8(), true),
      new Field("FROM_LANG", new Utf8(), true),
      new Field("TO_LANG", new Utf8(), true),
      new Field("PROMPT", new Utf8(), true),
    ];
    const ids: (bigint | null)[] = [1n, 2n, 3n, 4n];
    const texts: (string | null)[] = ["hello", null, "", "world"];
    const questions: (string | null)[] = ["q1", "q2", null, "q4"];
    const from: (string | null)[] = ["en", null, "", "fr"];
    const to: (string | null)[] = ["ja", "ja", "ja", null];
    const prompts: (string | null)[] = ["p0", "p1", "p2", "p3"];
    const data = input(fields, [
      [
        int64Data(ids.slice(0, 2)),
        utf8Data(texts.slice(0, 2)),
        utf8Data(questions.slice(0, 2)),
        utf8Data(from.slice(0, 2)),
        utf8Data(to.slice(0, 2)),
        utf8Data(prompts.slice(0, 2)),
      ],
      [
        int64Data(ids.slice(2)),
        utf8Data(texts.slice(2)),
        utf8Data(questions.slice(2)),
        utf8Data(from.slice(2)),
        utf8Data(to.slice(2)),
        utf8Data(prompts.slice(2)),
      ],
    ]);

    const columns = plan([
      pass(0),
      ai("COMPLETE_OUT", "COMPLETE", "COMPLETE_MODEL", [5]),
      ai("CLASSIFY_OUT", "CLASSIFY", "CLASSIFY_MODEL", [1], ["yes", "no"]),
      ai("EXTRACT_OUT", "EXTRACT", "EXTRACT_MODEL", [1, 2]),
      ai("SUMMARIZE_OUT", "SUMMARIZE", "SUMMARIZE_MODEL", [1]),
      ai("SENTIMENT_OUT", "SENTIMENT", "SENTIMENT_MODEL", [1]),
      ai("TRANSLATE_OUT", "TRANSLATE", "TRANSLATE_MODEL", [1, 3, 4]),
      pass(1),
    ]);

    const calls: CapturedCall[] = [];
    const output = await evaluateAiSql(
      columns,
      data,
      "ERROR",
      echoInvoke(calls),
    );
    const decoded = decode(output);

    expect(decoded.schema.fields.map((field) => field.name)).toEqual([
      "ID",
      "COMPLETE_OUT",
      "CLASSIFY_OUT",
      "EXTRACT_OUT",
      "SUMMARIZE_OUT",
      "SENTIMENT_OUT",
      "TRANSLATE_OUT",
      "TEXT",
    ]);
    expect(decoded.schema.fields[0]!.type.toString()).toBe("Int64");
    expect(decoded.schema.fields[5]!.type.toString()).toBe("Float64");
    expect(decoded.batches.map((batch) => batch.numRows)).toEqual([2, 2]);
    expect([...decoded.getChildAt(0)]).toEqual([1n, 2n, 3n, 4n]);
    expect([...decoded.getChildAt(1)]).toEqual(["out:p0", "out:p1", "out:p2", "out:p3"]);
    expect([...decoded.getChildAt(2)]).toEqual(["yes", null, "no", "yes"]);
    expect([...decoded.getChildAt(3)]).toEqual(["ex:hello:q1", null, null, "ex:world:q4"]);
    expect([...decoded.getChildAt(4)]).toEqual(["sum:hello", null, "sum:", "sum:world"]);
    expect([...decoded.getChildAt(5)]).toEqual([-0.25, null, 0.5, 1]);
    expect([...decoded.getChildAt(6)]).toEqual(["tr:hello|en|ja", null, "tr:||ja", null]);
    expect([...decoded.getChildAt(7)]).toEqual(["hello", null, "", "world"]);

    expect(calls).toHaveLength(6);
    const byPurpose = new Map(calls.map((call) => [call.purpose, call]));
    expect(byPurpose.get("COMPLETE")).toMatchObject({ model: "COMPLETE_MODEL" });
    expect(byPurpose.get("COMPLETE")!.request).toEqual({
      purpose: "COMPLETE",
      rows: [
        { id: 0, args: ["p0"] },
        { id: 1, args: ["p1"] },
        { id: 2, args: ["p2"] },
        { id: 3, args: ["p3"] },
      ],
    });
    expect(byPurpose.get("CLASSIFY")!.request).toEqual({
      purpose: "CLASSIFY",
      rows: [
        { id: 0, args: ["hello", ["yes", "no"]] },
        { id: 1, args: ["", ["yes", "no"]] },
        { id: 2, args: ["world", ["yes", "no"]] },
      ],
    });
    expect(byPurpose.get("EXTRACT")!.request.rows).toEqual([
      { id: 0, args: ["hello", "q1"] },
      { id: 1, args: ["world", "q4"] },
    ]);
    expect(byPurpose.get("SUMMARIZE")!.request.rows).toEqual([
      { id: 0, args: ["hello"] },
      { id: 1, args: [""] },
      { id: 2, args: ["world"] },
    ]);
    expect(byPurpose.get("SENTIMENT")!.request.rows).toEqual([
      { id: 0, args: ["hello"] },
      { id: 1, args: [""] },
      { id: 2, args: ["world"] },
    ]);
    expect(byPurpose.get("TRANSLATE")!.request.rows).toEqual([
      { id: 0, args: ["hello", "en", "ja"] },
      { id: 1, args: ["", "", "ja"] },
    ]);
    for (const call of calls) {
      const request = parseRequest(call.text);
      expect(Object.keys(request)).toEqual(["purpose", "rows"]);
      expect(request.rows.every((row) => typeof row.id === "number" && Array.isArray(row.args))).toBe(
        true,
      );
    }
  });

  it("reuses results across columns only for identical model, purpose, labels, and all args", async () => {
    const data = input(
      [
        new Field("TEXT", new Utf8(), true),
        new Field("Q", new Utf8(), true),
      ],
      [[utf8Data(["a", "b", null, "a"]), utf8Data(["q", "q2", "q", "q"])]],
    );
    const columns = plan([
      ai("c1", "COMPLETE", "M1", [0]),
      ai("c2", "COMPLETE", "M1", [0]),
      ai("c3", "COMPLETE", "M2", [0]),
      ai("s1", "SUMMARIZE", "M1", [0]),
      ai("s2", "SUMMARIZE", "M1", [0]),
      ai("e1", "EXTRACT", "M1", [0, 1]),
      ai("cl1", "CLASSIFY", "M1", [0], ["x", "y"]),
      ai("cl2", "CLASSIFY", "M1", [0], ["x", "z"]),
      ai("cl3", "CLASSIFY", "M1", [0], ["x", "y"]),
      ai("tr1", "TRANSLATE", "M1", [0, 1, 1]),
      ai("tr2", "TRANSLATE", "M1", [0, 1, 1]),
      ai("tr3", "TRANSLATE", "M1", [0, 1, 1]),
    ]);
    const calls: CapturedCall[] = [];
    const output = await evaluateAiSql(columns, data, "ERROR", echoInvoke(calls));
    const decoded = decode(output);

    const byKey = new Map(calls.map((call) => [`${call.model}:${call.purpose}`, call]));
    expect(calls).toHaveLength(6);
    expect(byKey.get("M1:COMPLETE")!.request.rows.map((row) => row.args)).toEqual([
      ["a"],
      ["b"],
    ]);
    expect(byKey.get("M2:COMPLETE")!.request.rows.map((row) => row.args)).toEqual([
      ["a"],
      ["b"],
    ]);
    expect(byKey.get("M1:SUMMARIZE")!.request.rows.map((row) => row.args)).toEqual([
      ["a"],
      ["b"],
    ]);
    expect(byKey.get("M1:EXTRACT")!.request.rows.map((row) => row.args)).toEqual([
      ["a", "q"],
      ["b", "q2"],
    ]);
    const classifyArgs = byKey.get("M1:CLASSIFY")!.request.rows.map((row) => row.args);
    expect(classifyArgs).toEqual([
      ["a", ["x", "y"]],
      ["a", ["x", "z"]],
      ["b", ["x", "y"]],
      ["b", ["x", "z"]],
    ]);
    expect(byKey.get("M1:TRANSLATE")!.request.rows.map((row) => row.args)).toEqual([
      ["a", "q", "q"],
      ["b", "q2", "q2"],
    ]);

    expect([...decoded.getChildAt(0)]).toEqual(["out:a", "out:b", null, "out:a"]);
    expect([...decoded.getChildAt(1)]).toEqual(["out:a", "out:b", null, "out:a"]);
    expect([...decoded.getChildAt(2)]).toEqual(["out:a", "out:b", null, "out:a"]);
    expect([...decoded.getChildAt(3)]).toEqual(["sum:a", "sum:b", null, "sum:a"]);
    expect([...decoded.getChildAt(4)]).toEqual(["sum:a", "sum:b", null, "sum:a"]);
    expect([...decoded.getChildAt(5)]).toEqual(["ex:a:q", "ex:b:q2", null, "ex:a:q"]);
    expect([...decoded.getChildAt(6)]).toEqual(["x", "x", null, "x"]);
    expect([...decoded.getChildAt(7)]).toEqual(["x", "x", null, "x"]);
    expect([...decoded.getChildAt(8)]).toEqual(["x", "x", null, "x"]);
    expect([...decoded.getChildAt(9)]).toEqual(["tr:a|q|q", "tr:b|q2|q2", null, "tr:a|q|q"]);
    expect([...decoded.getChildAt(10)]).toEqual(["tr:a|q|q", "tr:b|q2|q2", null, "tr:a|q|q"]);
    expect([...decoded.getChildAt(11)]).toEqual(["tr:a|q|q", "tr:b|q2|q2", null, "tr:a|q|q"]);
  });

  it("preserves pass-through Int64 values, precision-bearing types, chunking, and strips metadata and hidden columns", async () => {
    const fields = [
      new Field("ROW_ID", new Int64(), true, new Map([["hidden", "field"]])),
      new Field("INTERNAL_TEXT", new Utf8(), true),
      new Field("RATIO", new Float64(), true),
    ];
    const schema = new Schema(fields, new Map([["hidden", "schema"]]));
    const data = new Uint8Array(
      tableToIPC(
        new Table(schema, [
          new RecordBatch(
            schema,
            makeData({
              type: new Struct(schema.fields),
              length: 3,
              children: [
                int64Data([1n, null, 3n]),
                utf8Data(["a", "b", null]),
                makeData<Float64>({
                  type: new Float64(),
                  length: 3,
                  data: Float64Array.of(0.5, 1.5, 2.5),
                }),
              ],
            }),
          ),
          new RecordBatch(
            schema,
            makeData({
              type: new Struct(schema.fields),
              length: 2,
              children: [
                int64Data([4n, 5n]),
                utf8Data(["c", "a"]),
                makeData<Float64>({
                  type: new Float64(),
                  length: 2,
                  data: Float64Array.of(3.5, 4.5),
                }),
              ],
            }),
          ),
        ]),
        "stream",
      ),
    );
    const output = await evaluateAiSql(
      plan([pass(0), pass(2), ai("SUMMARY", "SUMMARIZE", "M", [1])]),
      data,
      "ERROR",
      echoInvoke([]),
    );
    const decoded = decode(output);
    expect(decoded.schema.fields.map((field) => field.name)).toEqual([
      "ROW_ID",
      "RATIO",
      "SUMMARY",
    ]);
    expect(decoded.schema.fields.map((field) => field.type.toString())).toEqual([
      "Int64",
      "Float64",
      "Utf8",
    ]);
    expect(decoded.schema.metadata.size).toBe(0);
    for (const field of decoded.schema.fields) expect(field.metadata.size).toBe(0);
    expect(decoded.schema.fields[0]!.nullable).toBe(true);
    expect(decoded.batches.map((batch) => batch.numRows)).toEqual([3, 2]);
    expect([...decoded.getChildAt(0)]).toEqual([1n, null, 3n, 4n, 5n]);
    expect([...decoded.getChildAt(1)]).toEqual([0.5, 1.5, 2.5, 3.5, 4.5]);
    expect([...decoded.getChildAt(2)]).toEqual([
      "sum:a",
      "sum:b",
      null,
      "sum:c",
      "sum:a",
    ]);
    expect(decoded.batches[0]!.schema.fields[0]!.metadata.size).toBe(0);
  });

  it("accepts untyped Arrow Null arguments as SQL NULL while keeping empty strings distinct", async () => {
    const table = new Table({
      NULL_TEXT: vectorFromArray([null], new Null()),
      EMPTY_TEXT: vectorFromArray([""], new Utf8()),
    });
    const data = new Uint8Array(tableToIPC(table, "stream"));
    const calls: CapturedCall[] = [];
    const output = decode(
      await evaluateAiSql(
        plan([
          pass(0),
          pass(1),
          ai("S_NULL", "SUMMARIZE", "M", [0]),
          ai("S_EMPTY", "SUMMARIZE", "M", [1]),
          ai("E_NULL", "EXTRACT", "M", [0, 1]),
          ai("SE_NULL", "SENTIMENT", "M", [0]),
          ai("C_NULL", "CLASSIFY", "M", [0], ["a", "b"]),
          ai("T_NULL", "TRANSLATE", "M", [0, 1, 1]),
          ai("CO_NULL", "COMPLETE", "M", [0]),
        ]),
        data,
        "ERROR",
        echoInvoke(calls),
      ),
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]!.purpose).toBe("SUMMARIZE");
    expect(calls[0]!.request.rows).toEqual([{ id: 0, args: [""] }]);
    expect(output.schema.fields.map((field) => field.type.toString())).toEqual([
      "Null",
      "Utf8",
      "Utf8",
      "Utf8",
      "Utf8",
      "Float64",
      "Utf8",
      "Utf8",
      "Utf8",
    ]);
    expect([...output.getChildAt(0)]).toEqual([null]);
    expect([...output.getChildAt(1)]).toEqual([""]);
    expect([...output.getChildAt(2)]).toEqual([null]);
    expect([...output.getChildAt(3)]).toEqual(["sum:"]);
    expect([...output.getChildAt(4)]).toEqual([null]);
    expect([...output.getChildAt(5)]).toEqual([null]);
    expect([...output.getChildAt(6)]).toEqual([null]);
    expect([...output.getChildAt(7)]).toEqual([null]);
    expect([...output.getChildAt(8)]).toEqual([null]);
  });

  it("accepts CLASSIFY with a second Arrow Null argument column as always NULL and sends nothing", async () => {
    const table = new Table({
      TEXT: vectorFromArray(["apple", "banana"], new Utf8()),
      NULL_LABELS: vectorFromArray([null, null], new Null()),
    });
    const data = new Uint8Array(tableToIPC(table, "stream"));
    let calls = 0;
    const output = tableFromIPC(
      await evaluateAiSql(
        plan([
          pass(0),
          ai("CL", "CLASSIFY", "M", [0, 1], ["dummy", "other"]),
        ]),
        data,
        "ERROR",
        async () => {
          calls++;
          return '{"rows":[]}';
        },
      ),
    ) as Table;
    expect(calls).toBe(0);
    expect([...output.getChildAt(0)!]).toEqual(["apple", "banana"]);
    expect([...output.getChildAt(1)!]).toEqual([null, null]);
    expect(output.getChildAt(1)!.nullCount).toBe(2);
  });

  it("accepts dictionary-encoded string arguments and preserves dictionary pass-through types", async () => {
    const table = tableFromArrays({ TEXT: ["a", null, "b"] });
    const data = new Uint8Array(tableToIPC(table, "stream"));
    const calls: CapturedCall[] = [];
    const output = decode(
      await evaluateAiSql(
        plan([pass(0), ai("SU", "SUMMARIZE", "M", [0])]),
        data,
        "ERROR",
        echoInvoke(calls),
      ),
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]!.request.rows).toEqual([
      { id: 0, args: ["a"] },
      { id: 1, args: ["b"] },
    ]);
    expect(output.schema.fields.map((field) => field.type.toString())).toEqual([
      "Dictionary<Int32, Utf8>",
      "Utf8",
    ]);
    expect([...output.getChildAt(0)]).toEqual(["a", null, "b"]);
    expect([...output.getChildAt(1)]).toEqual(["sum:a", null, "sum:b"]);
  });

  it("handles zero rows and all-null inputs without invoking the adapter", async () => {
    const fields = [new Field("ID", new Int64(), true), new Field("TEXT", new Utf8(), true)];
    const empty = input(fields, [[int64Data([]), utf8Data([])]]);
    const allNull = input(
      fields,
      [[int64Data([1n, 2n]), utf8Data([null, null])]],
    );
    const allNullColumns = plan([
      pass(0),
      ai("C", "COMPLETE", "M", [1]),
      ai("CL", "CLASSIFY", "M", [1], ["a", "b"]),
      ai("EX", "EXTRACT", "M", [1, 1]),
      ai("SU", "SUMMARIZE", "M", [1]),
      ai("SE", "SENTIMENT", "M", [1]),
      ai("TR", "TRANSLATE", "M", [1, 1, 1]),
    ]);

    let calls = 0;
    const invoke: AiBatchInvoke = async () => {
      calls++;
      throw new Error("must not be called");
    };
    const emptyOutput = decode(
      await evaluateAiSql(
        plan([pass(0), ai("SU", "SUMMARIZE", "M", [1])]),
        empty,
        "ERROR",
        invoke,
      ),
    );
    expect(emptyOutput.numRows).toBe(0);
    expect(emptyOutput.schema.fields.map((field) => field.name)).toEqual(["ID", "SU"]);
    expect(emptyOutput.schema.fields[0]!.type.toString()).toBe("Int64");
    expect(emptyOutput.schema.fields[1]!.type.typeId).toBe(Type.Utf8);

    const nullOutput = decode(
      await evaluateAiSql(allNullColumns, allNull, "NULL", invoke),
    );
    expect(calls).toBe(0);
    expect([...nullOutput.getChildAt(0)]).toEqual([1n, 2n]);
    for (let i = 1; i < nullOutput.numCols; i++) {
      expect([...nullOutput.getChildAt(i)]).toEqual([null, null]);
      expect(nullOutput.getChildAt(i).nullCount).toBe(2);
    }
  });

  it("uses strict response validation and treats valid as a pure predicate", async () => {
    const data = singleTextInput(["a", "b"]);
    const forgedReplies = [
      "not json",
      "null",
      "[]",
      '{"rows":[],"extra":1}',
      '{"rows":"x"}',
      '{"rows":[{"id":0,"value":"x","extra":1},{"id":1,"value":"y"}]}',
      '{"rows":[{"id":0,"value":"x"}]}',
      '{"rows":[{"id":0,"value":"x"},{"id":0,"value":"y"},{"id":1,"value":"z"}]}',
      '{"rows":[{"id":0,"value":"x"},{"id":1,"value":"y"},{"id":2,"value":"z"}]}',
      '{"rows":[{"id":"0","value":"x"},{"id":1,"value":"y"}]}',
      '{"rows":[42,{"id":0,"value":"x"}]}',
      '{"rows":[{"id":0,"value":2},{"id":1,"value":"y"}]}',
    ];
    for (const forged of forgedReplies) {
      const calls: CapturedCall[] = [];
      let callbackCalls = 0;
      const invoke: AiBatchInvoke = async (model, purpose, text, valid) => {
        calls.push({ model, purpose, text, request: parseRequest(text) });
        const good = JSON.stringify({
          rows: [
            { id: 1, value: "sum:b" },
            { id: 0, value: "sum:a" },
          ],
        });
        expect(valid(good)).toBe(true);
        expect(valid(good)).toBe(true);
        expect(valid(forged)).toBe(false);
        expect(valid(forged)).toBe(false);
        callbackCalls++;
        return forged;
      };
      await expectFailure(
        evaluateAiSql(
          plan([ai("SU", "SUMMARIZE", "M", [0])]),
          data,
          "ERROR",
          invoke,
        ),
        "AI_RESPONSE_INVALID",
      );
      expect(calls).toHaveLength(1);
      expect(callbackCalls).toBe(1);
      const nullOutput = decode(
        await evaluateAiSql(
          plan([ai("SU", "SUMMARIZE", "M", [0])]),
          data,
          "NULL",
          invoke,
        ),
      );
      expect(nullOutput.numRows).toBe(2);
      expect(calls).toHaveLength(2);
    }
  });

  it("handles row-level and whole-batch response errors in ERROR and NULL modes without resending", async () => {
    const data = singleTextInput(["a", "b", "c"]);
    const okReply = (rows: Record<string, unknown>[]) => JSON.stringify({ rows });
    const cases: {
      name: string;
      reply: string;
      nullValues: (string | null)[];
    }[] = [
      {
        name: "malformed JSON",
        reply: "not json",
        nullValues: [null, null, null],
      },
      {
        name: "extra top-level key",
        reply: JSON.stringify({
          rows: [
            { id: 0, value: "A" },
            { id: 1, value: "B" },
            { id: 2, value: "C" },
          ],
          extra: true,
        }),
        nullValues: [null, null, null],
      },
      {
        name: "missing rows array",
        reply: '{"rows":{}}',
        nullValues: [null, null, null],
      },
      {
        name: "missing id",
        reply: okReply([
          { id: 2, value: "C" },
          { id: 0, value: "A" },
        ]),
        nullValues: ["A", null, "C"],
      },
      {
        name: "duplicate id",
        reply: okReply([
          { id: 0, value: "A" },
          { id: 0, value: "B" },
          { id: 1, value: "B" },
          { id: 2, value: "C" },
        ]),
        nullValues: [null, "B", "C"],
      },
      {
        name: "out-of-range id",
        reply: okReply([
          { id: 0, value: "A" },
          { id: 1, value: "B" },
          { id: 2, value: "C" },
          { id: 3, value: "D" },
        ]),
        nullValues: [null, null, null],
      },
      {
        name: "invalid id type",
        reply: okReply([
          { id: 0, value: "A" },
          { id: "1", value: "B" },
          { id: 2, value: "C" },
        ]),
        nullValues: [null, null, null],
      },
      {
        name: "extra row key",
        reply: okReply([
          { id: 0, value: "A" },
          { id: 1, value: "B", extra: 1 },
          { id: 2, value: "C" },
        ]),
        nullValues: ["A", null, "C"],
      },
      {
        name: "wrong value type",
        reply: okReply([
          { id: 0, value: "A" },
          { id: 1, value: 2 },
          { id: 2, value: "C" },
        ]),
        nullValues: ["A", null, "C"],
      },
      {
        name: "non-object row",
        reply: JSON.stringify({
          rows: [{ id: 0, value: "A" }, 42, { id: 2, value: "C" }],
        }),
        nullValues: [null, null, null],
      },
      {
        name: "empty rows",
        reply: '{"rows":[]}',
        nullValues: [null, null, null],
      },
    ];

    for (const testCase of cases) {
      let errorCalls = 0;
      await expectFailure(
        evaluateAiSql(
          plan([ai("SU", "SUMMARIZE", "M", [0])]),
          data,
          "ERROR",
          async () => {
            errorCalls++;
            return testCase.reply;
          },
        ),
        "AI_RESPONSE_INVALID",
      );
      expect(errorCalls).toBe(1);

      let nullCalls = 0;
      const output = decode(
        await evaluateAiSql(
          plan([ai("SU", "SUMMARIZE", "M", [0])]),
          data,
          "NULL",
          async () => {
            nullCalls++;
            return testCase.reply;
          },
        ),
      );
      expect(nullCalls, testCase.name).toBe(1);
      expect([...output.getChildAt(0)], testCase.name).toEqual(testCase.nullValues);
    }
  });

  it("enforces finite score range and classify label membership", async () => {
    const sentimentData = singleTextInput(["a", "b", "c", "d", "e"]);
    const sentimentCases: { reply: string; expected: (number | null)[] }[] = [
      {
        reply: JSON.stringify({
          rows: [
            { id: 0, value: -1 },
            { id: 1, value: 1 },
            { id: 2, value: 0 },
            { id: 3, value: 1.0001 },
            { id: 4, value: -1.0001 },
          ],
        }),
        expected: [-1, 1, 0, null, null],
      },
      {
        reply: JSON.stringify({
          rows: [
            { id: 0, value: "0.5" },
            { id: 1, value: true },
            { id: 2, value: null },
            { id: 3, value: 0.25 },
            { id: 4, value: 0.75 },
          ],
        }),
        expected: [null, null, null, 0.25, 0.75],
      },
      {
        reply:
          '{"rows":[{"id":0,"value":1e400},{"id":1,"value":0},{"id":2,"value":0},{"id":3,"value":0},{"id":4,"value":0}]}',
        expected: [null, 0, 0, 0, 0],
      },
    ];
    for (const testCase of sentimentCases) {
      await expectFailure(
        evaluateAiSql(
          plan([ai("SE", "SENTIMENT", "M", [0])]),
          sentimentData,
          "ERROR",
          async () => testCase.reply,
        ),
        "AI_RESPONSE_INVALID",
      );
      const output = decode(
        await evaluateAiSql(
          plan([ai("SE", "SENTIMENT", "M", [0])]),
          sentimentData,
          "NULL",
          async () => testCase.reply,
        ),
      );
      expect(output.schema.fields[0]!.type.toString()).toBe("Float64");
      expect([...output.getChildAt(0)]).toEqual(testCase.expected);
    }

    const classifyData = singleTextInput(["apple", "banana"]);
    const validReply = JSON.stringify({
      rows: [
        { id: 0, value: "fruit" },
        { id: 1, value: "other" },
      ],
    });
    const validOut = decode(
      await evaluateAiSql(
        plan([ai("CL", "CLASSIFY", "M", [0], ["fruit", "other"])]),
        classifyData,
        "ERROR",
        async () => validReply,
      ),
    );
    expect([...validOut.getChildAt(0)]).toEqual(["fruit", "other"]);
    for (const wrong of ["Fruit", "vegetable", 1]) {
      const reply = JSON.stringify({
        rows: [
          { id: 0, value: "fruit" },
          { id: 1, value: wrong },
        ],
      });
      await expectFailure(
        evaluateAiSql(
          plan([ai("CL", "CLASSIFY", "M", [0], ["fruit", "other"])]),
          classifyData,
          "ERROR",
          async () => reply,
        ),
        "AI_RESPONSE_INVALID",
      );
      const output = decode(
        await evaluateAiSql(
          plan([ai("CL", "CLASSIFY", "M", [0], ["fruit", "other"])]),
          classifyData,
          "NULL",
          async () => reply,
        ),
      );
      expect([...output.getChildAt(0)]).toEqual(["fruit", null]);
    }
  });

  it("propagates invoke failures and only converts AI_RESPONSE_INVALID to NULL in NULL mode", async () => {
    const data = singleTextInput(["a", "b"]);
    let calls = 0;
    const failInvalid: AiBatchInvoke = async () => {
      calls++;
      throw edgeError("AI_RESPONSE_INVALID", "The AI response is invalid.");
    };
    await expectFailure(
      evaluateAiSql(plan([ai("SU", "SUMMARIZE", "M", [0])]), data, "ERROR", failInvalid),
      "AI_RESPONSE_INVALID",
    );
    expect(calls).toBe(1);
    calls = 0;
    const nullOutput = decode(
      await evaluateAiSql(plan([ai("SU", "SUMMARIZE", "M", [0])]), data, "NULL", failInvalid),
    );
    expect(calls).toBe(1);
    expect([...nullOutput.getChildAt(0)]).toEqual([null, null]);

    for (const code of ["AI_UNAVAILABLE", "RESOURCE_LIMIT_EXCEEDED", "AI_DATA_SCOPE_VIOLATION"]) {
      for (const mode of ["ERROR", "NULL"] as const) {
        let count = 0;
        await expectFailure(
          evaluateAiSql(
            plan([ai("SU", "SUMMARIZE", "M", [0])]),
            data,
            mode,
            async () => {
              count++;
              throw edgeError(code as "AI_UNAVAILABLE", "failed");
            },
          ),
          code,
        );
        expect(count).toBe(1);
      }
    }

    // Multiple batches: only the failing batch becomes NULL in NULL mode.
    const multiPlan = plan([
      ai("A", "SUMMARIZE", "MA", [0]),
      ai("B", "SUMMARIZE", "MB", [0]),
    ]);
    const multiCalls: string[] = [];
    const multiInvoke: AiBatchInvoke = async (model, _purpose, text) => {
      multiCalls.push(model);
      if (model === "MB") throw edgeError("AI_RESPONSE_INVALID", "invalid");
      const request = parseRequest(text);
      return JSON.stringify({
        rows: request.rows.map((row) => ({ id: row.id, value: "ok" })),
      });
    };
    const multiOutput = decode(
      await evaluateAiSql(multiPlan, data, "NULL", multiInvoke),
    );
    expect(multiCalls).toEqual(["MA", "MB"]);
    expect([...multiOutput.getChildAt(0)]).toEqual(["ok", "ok"]);
    expect([...multiOutput.getChildAt(1)]).toEqual([null, null]);
  });

  it("propagates QUERY_CANCELLED as fatal in ERROR and NULL modes without later batches", async () => {
    const data = singleTextInput(["a", "b"]);
    for (const mode of ["ERROR", "NULL"] as const) {
      const calls: string[] = [];
      await expectFailure(
        evaluateAiSql(
          plan([
            ai("A", "SUMMARIZE", "MA", [0]),
            ai("B", "SUMMARIZE", "MB", [0]),
          ]),
          data,
          mode,
          async (model) => {
            calls.push(model);
            if (model === "MA") throw edgeError("QUERY_CANCELLED", "The query was cancelled.");
            return '{"rows":[{"id":0,"value":"ok"}]}';
          },
        ),
        "QUERY_CANCELLED",
      );
      expect(calls, mode).toEqual(["MA"]);
    }
  });

  it("rejects invalid plans, argument types, and malformed input before sending", async () => {
    const data = input(
      [
        new Field("N", new Int64(), true),
        new Field("TEXT", new Utf8(), true),
      ],
      [[int64Data([1n]), utf8Data(["a"])]],
    );
    const bad: [AiSqlPlan, string][] = [
      [plan([ai("X", "SUMMARIZE", "M", [0, 0])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "EXTRACT", "M", [0])]), "INVALID_PARAMETER_VALUE"],
      [plan([pass(4)]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "SUMMARIZE", "M", [9])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "SUMMARIZE", "M", [0])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "SUMMARIZE", null, [1])]), "AI_UNAVAILABLE"],
      [plan([ai("X", "CLASSIFY", "M", [1], [])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [1], ["a", "a"])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [1, 0], ["a"])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [1, 1], ["a"])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [1, 9], ["a"])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [1, 1, 1], ["a"])]), "INVALID_PARAMETER_VALUE"],
      [plan([ai("X", "CLASSIFY", "M", [], ["a"])]), "INVALID_PARAMETER_VALUE"],
      [
        { sql: "x", columns: [{ kind: "ai", name: "X", purpose: "SUMMARIZE", model: "M", args: [1], labels: ["a"] }] },
        "INVALID_PARAMETER_VALUE",
      ],
    ];
    for (const [badPlan, code] of bad) {
      let calls = 0;
      await expectFailure(
        evaluateAiSql(badPlan, data, "ERROR", async () => {
          calls++;
          return '{"rows":[]}';
        }),
        code,
      );
      expect(calls).toBe(0);
    }
    let calls = 0;
    await expectFailure(
      evaluateAiSql(
        plan([pass(0)]),
        new Uint8Array([1, 2, 3, 4]),
        "ERROR",
        async () => {
          calls++;
          return "";
        },
      ),
      "INVALID_PARAMETER_VALUE",
    );
    expect(calls).toBe(0);
  });

  it("rejects semi-structured logical-type arguments before sending while preserving string metadata-free fields", async () => {
    const key = "shirokuma.logical_type";
    const fields = [
      new Field("TEXT_ALIAS", new Utf8(), true, new Map([[key, "VARIANT"]])),
      new Field("OBJECT_ALIAS", new Utf8(), true, new Map([[key, "OBJECT"]])),
      new Field("ARRAY_ALIAS", new Utf8(), true, new Map([[key, "ARRAY"]])),
      new Field("PLAIN_JSON_LOOKALIKE", new Utf8(), true),
      new Field("CONVERTED", new Utf8(), true, new Map([[key, "VARCHAR"]])),
    ];
    const values = [
      '{"variant":1}',
      '{"object":1}',
      "[1,2]",
      '{"plain":1}',
      '{"converted":1}',
    ];
    const data = input(fields, [[
      utf8Data([values[0]!]),
      utf8Data([values[1]!]),
      utf8Data([values[2]!]),
      utf8Data([values[3]!]),
      utf8Data([values[4]!]),
    ]]);
    const badPlans: AiSqlPlan[] = [
      plan([ai("S", "SUMMARIZE", "M", [0])]),
      plan([ai("S", "SUMMARIZE", "M", [1])]),
      plan([ai("S", "SUMMARIZE", "M", [2])]),
      plan([ai("S", "EXTRACT", "M", [3, 0])]),
      plan([ai("S", "TRANSLATE", "M", [3, 1, 2])]),
      plan([ai("S", "SUMMARIZE", "M", [3]), ai("V", "SUMMARIZE", "M", [0])]),
      plan([ai("X", "CLASSIFY", "M", [2], ["a"])]),
    ];
    for (const badPlan of badPlans) {
      let calls = 0;
      await expectFailure(
        evaluateAiSql(badPlan, data, "ERROR", async () => {
          calls++;
          return '{"rows":[{"id":0,"value":"ok"}]}';
        }),
        "INVALID_PARAMETER_VALUE",
      );
      expect(calls).toBe(0);
    }

    const calls: CapturedCall[] = [];
    const output = decode(
      await evaluateAiSql(
        plan([
          pass(0),
          pass(3),
          ai("P", "SUMMARIZE", "M", [3]),
          ai("C", "SUMMARIZE", "M", [4]),
        ]),
        data,
        "ERROR",
        echoInvoke(calls),
      ),
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]!.request.rows).toEqual([
      { id: 0, args: ['{"plain":1}'] },
      { id: 1, args: ['{"converted":1}'] },
    ]);
    expect([...output.getChildAt(0)]).toEqual(['{"variant":1}']);
    expect([...output.getChildAt(1)]).toEqual(['{"plain":1}']);
    expect([...output.getChildAt(2)]).toEqual(['sum:{"plain":1}']);
    expect([...output.getChildAt(3)]).toEqual(['sum:{"converted":1}']);
    expect(output.schema.fields.every((field) => field.metadata.size === 0)).toBe(true);
  });

  it("packs at most 128 rows per batch and splits requests at exact UTF-8 limits", async () => {
    const unique129 = Array.from({ length: 129 }, (_, i) => `v${i}`);
    const calls129: CapturedCall[] = [];
    const output129 = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput(unique129),
        "ERROR",
        echoInvoke(calls129),
      ),
    );
    expect(calls129.map((call) => call.request.rows.length)).toEqual([128, 1]);
    expect(calls129[0]!.request.rows[127]).toEqual({ id: 127, args: ["v127"] });
    expect(calls129[1]!.request.rows[0]).toEqual({ id: 0, args: ["v128"] });
    expect(calls129.every((call) => call.text.length > 0)).toBe(true);
    expect(output129.numRows).toBe(129);
    expect(output129.getChildAt(0)!.get(128)).toBe("sum:v128");

    // Exact inner 48 KiB boundary: one row fits exactly, the next starts a new batch.
    const base = '{"purpose":"SUMMARIZE","rows":[';
    const rowOverhead = '{"id":0,"args":[""]}'.length;
    const exactInner = 48 * 1024;
    const valueLength = exactInner - (byteLength(base) + rowOverhead + 2);
    const exactValue = "a".repeat(valueLength);
    const exactCalls: CapturedCall[] = [];
    const shortInvoke: AiBatchInvoke = async (model, purpose, text, valid) => {
      const request = parseRequest(text);
      exactCalls.push({ model, purpose, text, request });
      const reply = JSON.stringify({
        rows: request.rows.map((row) => ({ id: row.id, value: "ok" })),
      });
      expect(valid(reply)).toBe(true);
      return reply;
    };
    const exactOutput = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput([exactValue, `${exactValue.slice(0, -1)}b`]),
        "ERROR",
        shortInvoke,
      ),
    );
    expect(exactCalls).toHaveLength(2);
    expect(exactCalls.map((call) => byteLength(call.text))).toEqual([exactInner, exactInner]);
    expect(exactOutput.numRows).toBe(2);
    expect([...exactOutput.getChildAt(0)]).toEqual(["ok", "ok"]);

    let oversizeCalls = 0;
    await expectFailure(
      evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput(["a".repeat(exactInner - 20)]),
        "ERROR",
        async () => {
          oversizeCalls++;
          return "";
        },
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(oversizeCalls).toBe(0);

    // Adapter wraps text as {"text":...}; double encoding can hit 64 KiB under 48 KiB inner.
    const singleText = (value: string) =>
      `{"purpose":"SUMMARIZE","rows":[{"id":0,"args":${JSON.stringify([value])}}]}`;
    const outerBytes = (value: string) =>
      byteLength(JSON.stringify({ text: singleText(value) }));
    const innerBytes = (value: string) => byteLength(singleText(value));
    let lo = 1;
    let hi = 30_000;
    while (lo < hi) {
      const mid = Math.ceil((lo + hi) / 2);
      if (outerBytes('"'.repeat(mid)) <= 64 * 1024) lo = mid;
      else hi = mid - 1;
    }
    let fits = '"'.repeat(lo);
    while (outerBytes(fits) < 64 * 1024) fits += "a";
    expect(outerBytes(fits)).toBe(64 * 1024);
    expect(outerBytes(fits) - byteLength(JSON.stringify(singleText(fits)))).toBe(9);
    expect(innerBytes(fits)).toBeLessThanOrEqual(48 * 1024);
    const outerCalls: CapturedCall[] = [];
    const outerOutput = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput([fits]),
        "ERROR",
        async (model, purpose, text, _valid) => {
          outerCalls.push({ model, purpose, text, request: parseRequest(text) });
          return '{"rows":[{"id":0,"value":"ok"}]}';
        },
      ),
    );
    expect(outerCalls).toHaveLength(1);
    expect(byteLength(JSON.stringify({ text: outerCalls[0]!.text }))).toBe(64 * 1024);
    expect(byteLength(outerCalls[0]!.text)).toBeLessThanOrEqual(48 * 1024);
    expect(outerOutput.getChildAt(0)!.get(0)).toBe("ok");

    const overOuter = `${fits}a`;
    expect(outerBytes(overOuter)).toBe(64 * 1024 + 1);
    expect(innerBytes(overOuter)).toBeLessThanOrEqual(48 * 1024);
    let overOuterCalls = 0;
    await expectFailure(
      evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput([overOuter]),
        "ERROR",
        async () => {
          overOuterCalls++;
          return "";
        },
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(overOuterCalls).toBe(0);

    // Multi-byte UTF-8 lengths use bytes, not UTF-16 code units.
    const multibyte = "あ".repeat(16_000);
    let mbCalls = 0;
    let mbText = "";
    const mbOutput = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput([multibyte, `${multibyte.slice(0, -1)}い`]),
        "ERROR",
        async (model, purpose, text) => {
          mbCalls++;
          mbText = text;
          const request = parseRequest(text);
          return JSON.stringify({
            rows: request.rows.map((row) => ({ id: row.id, value: "ok" })),
          });
        },
      ),
    );
    expect(mbCalls).toBe(2);
    expect(byteLength(mbText)).toBeLessThanOrEqual(48 * 1024);
    expect(mbOutput.numRows).toBe(2);
  });

  it("rejects aggregate unique argument JSON over 16 MiB before sending", async () => {
    const values = Array.from(
      { length: 700 },
      (_, i) => `${String(i).padStart(4, "0")}${'"'.repeat(11_996)}`,
    );
    let calls = 0;
    await expectFailure(
      evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput(values),
        "ERROR",
        async () => {
          calls++;
          return '{"rows":[{"id":0,"value":"ok"}]}';
        },
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);
  }, 15_000);

  it("rejects broadcast AI output over 16 MiB including cross-column reuse before output allocation", async () => {
    const big = "y".repeat(20 * 1024);
    const replyFor = (text: string): string => {
      const request = parseRequest(text);
      return JSON.stringify({
        rows: request.rows.map((row) => ({ id: row.id, value: big })),
      });
    };
    let calls = 0;
    const broadcast: AiBatchInvoke = async (_model, _purpose, text, valid) => {
      calls++;
      const reply = replyFor(text);
      expect(valid(reply)).toBe(true);
      return reply;
    };
    await expectFailure(
      evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        singleTextInput(new Array<string>(3_000).fill("same")),
        "ERROR",
        broadcast,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(1);

    calls = 0;
    const crossInput = input(
      [new Field("TEXT", new Utf8(), true)],
      [
        [utf8Data(new Array<string>(250).fill("same"))],
        [utf8Data(new Array<string>(250).fill("same"))],
      ],
    );
    await expectFailure(
      evaluateAiSql(
        plan([
          ai("A", "SUMMARIZE", "M", [0]),
          ai("B", "SUMMARIZE", "M", [0]),
        ]),
        crossInput,
        "NULL",
        broadcast,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(1);
  }, 15_000);

  it("enforces final Arrow IPC size and early mapping and unique-entry limits", async () => {
    let calls = 0;
    const invoke: AiBatchInvoke = async () => {
      calls++;
      return "";
    };
    const huge = "a".repeat(17 * 1024 * 1024);
    await expectFailure(
      evaluateAiSql(plan([pass(0)]), singleTextInput([huge]), "ERROR", invoke),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);

    const rows = Array.from({ length: 100_000 }, (_, i) => `v${i}`);
    const data = singleTextInput(rows);
    const manyColumns: AiSqlPlan["columns"] = Array.from({ length: 42 }, (_, i) =>
      ai(`C${i}`, "SUMMARIZE", "M", [0]),
    );
    await expectFailure(
      evaluateAiSql(plan(manyColumns), data, "ERROR", invoke),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);

    await expectFailure(
      evaluateAiSql(
        plan([
          ai("A", "SUMMARIZE", "M", [0]),
          ai("B", "COMPLETE", "M", [0]),
        ]),
        data,
        "ERROR",
        invoke,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);
  }, 15_000);

  it("fails before any send when a later batch is oversized or limits are exceeded", async () => {
    const smallAndHuge = input(
      [
        new Field("SMALL", new Utf8(), true),
        new Field("HUGE", new Utf8(), true),
      ],
      [[utf8Data(["ok"]), utf8Data(['"'.repeat(20_000)])]],
    );
    let calls = 0;
    const invoke: AiBatchInvoke = async () => {
      calls++;
      return '{"rows":[{"id":0,"value":"ok"}]}';
    };
    await expectFailure(
      evaluateAiSql(
        plan([
          ai("S", "SUMMARIZE", "M1", [0]),
          ai("H", "COMPLETE", "M2", [1]),
        ]),
        smallAndHuge,
        "ERROR",
        invoke,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);

    // >1,024 batches even with one row: distinct models force distinct groups.
    const manyColumns: AiSqlPlan["columns"] = Array.from({ length: 1_025 }, (_, i) =>
      ai(`C${i}`, "COMPLETE", `M${i}`, [0]),
    );
    await expectFailure(
      evaluateAiSql(
        plan(manyColumns),
        singleTextInput(["x"]),
        "NULL",
        invoke,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);

    // 100,001 input rows.
    const tooMany = singleTextInput(new Array<string>(100_001).fill("x"));
    await expectFailure(
      evaluateAiSql(
        plan([ai("S", "SUMMARIZE", "M", [0])]),
        tooMany,
        "NULL",
        invoke,
      ),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);
  });

  it("evaluates AI_EMBED as FixedSizeList<Float32> with fixed dimension, nulls, reuse, zero rows, and all-null inputs", async () => {
    const embedValue = (text: string): number[] => [
      text === "" ? 0 : text.length,
      text === "" ? 0 : 1,
      0.5,
    ];
    const data = input(
      [
        new Field("ID", new Int64(), true),
        new Field("TEXT", new Utf8(), true),
      ],
      [
        [int64Data([1n, 2n]), utf8Data(["a", null])],
        [int64Data([3n, 4n]), utf8Data(["", "a"])],
      ],
    );
    const columns: AiSqlPlan = {
      sql: "SELECT ...",
      columns: [
        pass(0),
        { kind: "ai", name: "EMBEDDING", purpose: "EMBED", model: "M", args: [1], dimension: 3 },
        { kind: "ai", name: "EMBEDDING_AGAIN", purpose: "EMBED", model: "M", args: [1], dimension: 3 },
      ],
    };
    const calls: CapturedCall[] = [];
    const invoke: AiBatchInvoke = async (model, purpose, text, valid) => {
      const request = parseRequest(text) as unknown as {
        purpose: AiSqlPurpose;
        rows: RequestRow[];
      };
      calls.push({
        model,
        purpose,
        text,
        request: request as unknown as CapturedCall["request"],
      });
      const rows = request.rows.map((row) => ({
        id: row.id,
        value: embedValue(row.args[0] as string),
      }));
      const reply = JSON.stringify({ rows: rows.reverse() });
      expect(valid(reply)).toBe(true);
      return reply;
    };
    const output = decode(
      await evaluateAiSql(columns, data, "ERROR", invoke),
    );
    expect(output.schema.fields.map((field) => field.name)).toEqual([
      "ID",
      "EMBEDDING",
      "EMBEDDING_AGAIN",
    ]);
    expect(output.schema.fields[1]!.type.toString()).toBe("FixedSizeList[3]<Float32>");
    expect(output.schema.fields[1]!.type.typeId).toBe(Type.FixedSizeList);
    expect((output.schema.fields[1]!.type as unknown as { listSize: number }).listSize).toBe(3);
    expect(output.batches.map((batch) => batch.numRows)).toEqual([2, 2]);
    expect(calls).toHaveLength(1);
    expect(calls[0]!.purpose).toBe("EMBED");
    expect(calls[0]!.model).toBe("M");
    expect(calls[0]!.request.rows).toEqual([
      { id: 0, args: ["a"] },
      { id: 1, args: [""] },
    ]);
    const first = output.getChildAt(1);
    const second = output.getChildAt(2);
    expect(Array.from(first.get(0) as unknown as ArrayLike<number>)).toEqual([1, 1, 0.5]);
    expect(first.get(1)).toBeNull();
    expect(Array.from(first.get(2) as unknown as ArrayLike<number>)).toEqual([0, 0, 0.5]);
    expect(Array.from(first.get(3) as unknown as ArrayLike<number>)).toEqual([1, 1, 0.5]);
    expect(Array.from(second.get(0) as unknown as ArrayLike<number>)).toEqual([1, 1, 0.5]);
    expect(second.get(1)).toBeNull();
    expect([...output.getChildAt(0)]).toEqual([1n, 2n, 3n, 4n]);

    const emptyData = input(
      [new Field("ID", new Int64(), true), new Field("TEXT", new Utf8(), true)],
      [[int64Data([]), utf8Data([])]],
    );
    let noCalls = 0;
    const emptyPlan: AiSqlPlan = {
      sql: "SELECT ...",
      columns: [
        pass(0),
        { kind: "ai", name: "EMBEDDING", purpose: "EMBED", model: "M", args: [1], dimension: 4 },
      ],
    };
    const emptyOutput = decode(
      await evaluateAiSql(emptyPlan, emptyData, "ERROR", async () => {
        noCalls++;
        return '{"rows":[]}';
      }),
    );
    expect(emptyOutput.numRows).toBe(0);
    expect(emptyOutput.schema.fields[1]!.type.toString()).toBe("FixedSizeList[4]<Float32>");
    const allNullData = input(
      [new Field("ID", new Int64(), true), new Field("TEXT", new Utf8(), true)],
      [[int64Data([1n, 2n]), utf8Data([null, null])]],
    );
    const allNullOutput = decode(
      await evaluateAiSql(emptyPlan, allNullData, "NULL", async () => {
        noCalls++;
        return '{"rows":[]}';
      }),
    );
    expect(noCalls).toBe(0);
    expect(allNullOutput.schema.fields[1]!.type.toString()).toBe("FixedSizeList[4]<Float32>");
    expect([...allNullOutput.getChildAt(1)]).toEqual([null, null]);
    expect([...allNullOutput.getChildAt(0)]).toEqual([1n, 2n]);
  });

  it("splits AI_EMBED batches by dimension and rejects pre-known oversized output before sending", async () => {
    const dimension = 4096;
    const values = Array.from({ length: 8 }, (_, index) => `v${index}`);
    const data = singleTextInput(values);
    const plan: AiSqlPlan = {
      sql: "SELECT ...",
      columns: [
        {
          kind: "ai",
          name: "EMBEDDING",
          purpose: "EMBED",
          model: "M",
          args: [0],
          dimension,
        },
      ],
    };
    const batchRows: number[] = [];
    const vector = (value: number): number[] => Array.from({ length: dimension }, () => value);
    const output = decode(
      await evaluateAiSql(plan, data, "ERROR", async (_model, purpose, text, valid) => {
        expect(purpose).toBe("EMBED");
        const request = parseRequest(text) as unknown as {
          purpose: AiSqlPurpose;
          rows: RequestRow[];
        };
        batchRows.push(request.rows.length);
        expect(request.rows.length).toBeLessThanOrEqual(128);
        const reply = JSON.stringify({
          rows: request.rows.map((row) => ({
            id: row.id,
            value: vector(row.args[0] === "v0" ? 1 : 2),
          })),
        });
        expect(byteLength(reply)).toBeLessThanOrEqual(1024 * 1024);
        expect(valid(reply)).toBe(true);
        return reply;
      }),
    );
    expect(batchRows.length).toBeGreaterThan(1);
    expect(batchRows.every((count) => count <= 128 && count > 0)).toBe(true);
    expect(output.numRows).toBe(8);
    expect(
      Array.from(output.getChildAt(0)!.get(0) as unknown as ArrayLike<number>).slice(0, 3),
    ).toEqual([1, 1, 1]);
    expect(output.schema.fields[0]!.type.toString()).toBe(
      `FixedSizeList[${dimension}]<Float32>`,
    );

    const tooMany = singleTextInput(
      Array.from({ length: 1024 }, (_, index) => `row${index}`),
    );
    let calls = 0;
    await expectFailure(
      evaluateAiSql(plan, tooMany, "ERROR", async () => {
        calls++;
        return '{"rows":[]}';
      }),
      "RESOURCE_LIMIT_EXCEEDED",
    );
    expect(calls).toBe(0);
  });

  it("treats embedding dimension violations as fatal in ERROR and NULL modes while keeping row-level response errors", async () => {
    const data = singleTextInput(["a", "b", "c"]);
    const plan: AiSqlPlan = {
      sql: "SELECT ...",
      columns: [
        {
          kind: "ai",
          name: "EMBEDDING",
          purpose: "EMBED",
          model: "M",
          args: [0],
          dimension: 3,
        },
      ],
    };
    const wrongDimension = JSON.stringify({
      rows: [
        { id: 0, value: [1, 2, 3] },
        { id: 1, value: [1, 2] },
        { id: 2, value: [1, 2, 3] },
      ],
    });
    for (const mode of ["ERROR", "NULL"] as const) {
      let calls = 0;
      await expectFailure(
        evaluateAiSql(plan, data, mode, async (_model, _purpose, _text, valid) => {
          calls++;
          expect(valid(wrongDimension)).toBe(false);
          return wrongDimension;
        }),
        "VECTOR_DIMENSION_MISMATCH",
      );
      expect(calls, mode).toBe(1);
    }
    for (const mode of ["ERROR", "NULL"] as const) {
      await expectFailure(
        evaluateAiSql(plan, data, mode, async () => {
          throw new CoreFailure({
            code: "VECTOR_DIMENSION_MISMATCH",
            sqlstate: "22023",
            status: 400,
            message: "bad",
          });
        }),
        "VECTOR_DIMENSION_MISMATCH",
      );
    }

    const rowInvalid = JSON.stringify({
      rows: [
        { id: 0, value: [1, 2, 3] },
        { id: 0, value: [1, 2, 3] },
        { id: 1, value: [1, 2, 3] },
        { id: 2, value: [1, "2", 3] },
      ],
    });
    await expectFailure(
      evaluateAiSql(plan, data, "ERROR", async () => rowInvalid),
      "AI_RESPONSE_INVALID",
    );
    const nullOutput = decode(
      await evaluateAiSql(plan, data, "NULL", async () => rowInvalid),
    );
    const nullVector = nullOutput.getChildAt(0)!;
    expect(nullVector.get(0)).toBeNull();
    expect(Array.from(nullVector.get(1) as unknown as ArrayLike<number>)).toEqual([1, 2, 3]);
    expect(nullVector.get(2)).toBeNull();

    const missingAndBad = JSON.stringify({
      rows: [
        { id: 0, value: [1, 2, 3] },
        { id: 2, value: null },
      ],
    });
    const nullMissing = decode(
      await evaluateAiSql(plan, data, "NULL", async () => missingAndBad),
    );
    const missingVector = nullMissing.getChildAt(0)!;
    expect(Array.from(missingVector.get(0) as unknown as ArrayLike<number>)).toEqual([1, 2, 3]);
    expect(missingVector.get(1)).toBeNull();
    expect(missingVector.get(2)).toBeNull();
  });

  it("rejects invalid AI_EMBED plans and dimensions before sending", async () => {
    const data = singleTextInput(["a"]);
    const bad: [AiSqlPlan, string][] = [
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: "M", args: [0] },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: "M", args: [0], dimension: 0 },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: "M", args: [0], dimension: 4097 },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: null, args: [0], dimension: 3 },
          ],
        },
        "AI_UNAVAILABLE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: "M", args: [0, 0], dimension: 3 },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "EMBED", model: "M", args: [0], dimension: 3, labels: ["x"] },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
      [
        {
          sql: "x",
          columns: [
            { kind: "ai", name: "E", purpose: "SUMMARIZE", model: "M", args: [0], dimension: 3 },
          ],
        },
        "INVALID_PARAMETER_VALUE",
      ],
    ];
    for (const [badPlan, code] of bad) {
      let calls = 0;
      await expectFailure(
        evaluateAiSql(badPlan, data, "ERROR", async () => {
          calls++;
          return '{"rows":[]}';
        }),
        code,
      );
      expect(calls).toBe(0);
    }
  });

  it("handles 100,000 repeated rows with 100 distinct inputs in one batch call", async () => {
    const distinct = Array.from({ length: 100 }, (_, i) => `value-${i}`);
    const values = Array.from({ length: 100_000 }, (_, i) => distinct[i % 100]!);
    const data = input(
      [new Field("TEXT", new Utf8(), true)],
      [
        [utf8Data(values.slice(0, 50_000))],
        [utf8Data(values.slice(50_000))],
      ],
    );
    const calls: CapturedCall[] = [];
    const start = performance.now();
    const output = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        data,
        "ERROR",
        echoInvoke(calls),
      ),
    );
    const elapsed = performance.now() - start;
    expect(calls).toHaveLength(1);
    expect(calls[0]!.request.rows).toHaveLength(100);
    expect(new Set(calls[0]!.request.rows.map((row) => row.args[0])).size).toBe(100);
    expect(calls[0]!.request.rows.map((row) => row.args[0])).toEqual(distinct);
    expect(output.numRows).toBe(100_000);
    expect(output.batches.map((batch) => batch.numRows)).toEqual([50_000, 50_000]);
    expect(output.batches[0]!.getChildAt(0)!.get(0)).toBe("sum:value-0");
    expect(output.batches[0]!.getChildAt(0)!.get(99)).toBe("sum:value-99");
    expect(output.batches[0]!.getChildAt(0)!.get(50_000 - 1)).toBe("sum:value-99");
    expect(output.batches[1]!.getChildAt(0)!.get(0)).toBe("sum:value-0");
    expect(output.batches[1]!.getChildAt(0)!.get(49_999)).toBe("sum:value-99");
    console.info(`100000 repeated (100 distinct): ${elapsed.toFixed(1)} ms`);
  }, 30_000);

  it("handles 100,000 unique rows in 782 batches with linear packing time", async () => {
    const values = Array.from({ length: 100_000 }, (_, i) => `v${i}`);
    const data = singleTextInput(values);
    let calls = 0;
    let sentRows = 0;
    let maxBatchRows = 0;
    let maxInnerBytes = 0;
    let maxOuterBytes = 0;
    const invoke: AiBatchInvoke = async (model, purpose, text, valid) => {
      expect(model).toBe("M");
      expect(purpose).toBe("SUMMARIZE");
      calls++;
      const inner = byteLength(text);
      const outer = byteLength(JSON.stringify(text));
      expect(inner).toBeLessThanOrEqual(48 * 1024);
      expect(outer).toBeLessThanOrEqual(64 * 1024);
      maxInnerBytes = Math.max(maxInnerBytes, inner);
      maxOuterBytes = Math.max(maxOuterBytes, outer);
      const request = parseRequest(text);
      const rows = request.rows;
      sentRows += rows.length;
      maxBatchRows = Math.max(maxBatchRows, rows.length);
      expect(rows.map((row) => row.id)).toEqual(rows.map((_, index) => index));
      const reply = JSON.stringify({
        rows: rows.map((row) => ({ id: row.id, value: `ok:${row.args[0] as string}` })),
      });
      if (!valid(reply)) throw new Error("invalid test reply");
      return reply;
    };

    const start = performance.now();
    const output = decode(
      await evaluateAiSql(
        plan([ai("SU", "SUMMARIZE", "M", [0])]),
        data,
        "ERROR",
        invoke,
      ),
    );
    const elapsed = performance.now() - start;

    expect(calls).toBe(782);
    expect(sentRows).toBe(100_000);
    expect(maxBatchRows).toBeLessThanOrEqual(128);
    expect(maxInnerBytes).toBeLessThanOrEqual(48 * 1024);
    expect(maxOuterBytes).toBeLessThanOrEqual(64 * 1024);
    expect(output.numRows).toBe(100_000);
    const column = output.getChildAt(0)!;
    expect(column.get(0)).toBe("ok:v0");
    expect(column.get(54_321)).toBe("ok:v54321");
    expect(column.get(99_999)).toBe("ok:v99999");
    expect(elapsed).toBeLessThan(10_000);
    console.info(`100000 unique evaluation: ${elapsed.toFixed(1)} ms`);
  }, 30_000);
});
