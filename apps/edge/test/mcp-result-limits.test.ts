// MCP の結果のバイト上限（docs/spec/mcp-safeguards.md）。
import {
  Binary,
  Field,
  Int32,
  RecordBatch,
  Schema,
  Struct,
  Table,
  Utf8,
  makeData,
  makeVector,
  tableToIPC,
} from "apache-arrow";
import { describe, expect, it } from "vitest";
import {
  MCP_MAX_BYTES,
  MCP_MAX_COLUMNS,
  MCP_MAX_ROWS,
  decodeResult,
  encodeMcpText,
} from "../src/mcp/result";
import { ARROW_STREAM } from "../src/wire";

const encoder = new TextEncoder();
const bytes = (value: string): number => encoder.encode(value).length;
const jsonBytes = (value: unknown): number => bytes(JSON.stringify(value));

function ipc(table: Table, queryId?: string): Response {
  return new Response(new Uint8Array(tableToIPC(table, "stream")), {
    headers: {
      "content-type": ARROW_STREAM,
      ...(queryId === undefined ? {} : { "x-shirokuma-query-id": queryId }),
    },
  });
}

function utf8Vector(values: string[]) {
  const encoded = values.map((value) => encoder.encode(value));
  const offsets = new Int32Array(values.length + 1);
  let total = 0;
  for (let i = 0; i < encoded.length; i++) {
    offsets[i] = total;
    total += encoded[i]!.length;
  }
  offsets[values.length] = total;
  const data = new Uint8Array(total);
  let offset = 0;
  for (const value of encoded) {
    data.set(value, offset);
    offset += value.length;
  }
  return makeVector(makeData({ type: new Utf8(), length: values.length, valueOffsets: offsets, data }));
}

function binaryVector(values: Uint8Array[]) {
  const offsets = new Int32Array(values.length + 1);
  let total = 0;
  for (let i = 0; i < values.length; i++) {
    offsets[i] = total;
    total += values[i]!.length;
  }
  offsets[values.length] = total;
  const data = new Uint8Array(total);
  let offset = 0;
  for (const value of values) {
    data.set(value, offset);
    offset += value.length;
  }
  return makeVector(makeData({ type: new Binary(), length: values.length, valueOffsets: offsets, data }));
}

function assertWithinLimit(result: unknown): string {
  const serialized = JSON.stringify(result);
  expect(bytes(serialized)).toBeLessThanOrEqual(MCP_MAX_BYTES);
  return serialized;
}

function maxPrefix(result: Record<string, unknown>, allRows: unknown[][]): number {
  let count = 0;
  for (let n = 1; n <= allRows.length; n++) {
    const candidate = { ...result, rows: allRows.slice(0, n) };
    if (jsonBytes(candidate) <= MCP_MAX_BYTES) count = n;
    else break;
  }
  return count;
}

describe("MCP の本文のバイト上限", () => {
  it("上限は262,144バイトで、小さいJSONはそのまま返す", () => {
    expect(MCP_MAX_BYTES).toBe(262144);
    const value = { query_id: "q", rows: [[1, null, "雪"]], truncated: false };
    expect(encodeMcpText(value)).toBe(JSON.stringify(value));
  });

  it("上限ちょうどでは削らず、1バイト超えると縮退してtruncated=trueを付ける", async () => {
    const base = { code: "TEST_ERROR", message: "" };
    const padding = MCP_MAX_BYTES - jsonBytes(base);
    const exact = { code: "TEST_ERROR", message: "a".repeat(padding) };
    expect(jsonBytes(exact)).toBe(MCP_MAX_BYTES);
    expect(encodeMcpText(exact)).toBe(JSON.stringify(exact));
    expect(JSON.parse(encodeMcpText(exact)).truncated).toBeUndefined();

    const over = { code: "TEST_ERROR", message: "a".repeat(padding + 1) };
    expect(jsonBytes(over)).toBe(MCP_MAX_BYTES + 1);
    const encoded = encodeMcpText(over);
    expect(bytes(encoded)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    const parsed = JSON.parse(encoded) as Record<string, unknown>;
    expect(parsed).toMatchObject({ code: "TEST_ERROR", truncated: true });

    // decodeResult 単独でも同じ上限を満たす。
    const decodedExact = await decodeResult(Response.json(exact));
    expect(jsonBytes(decodedExact)).toBe(MCP_MAX_BYTES);
    expect(decodedExact.truncated).toBeUndefined();
    expect(decodedExact.code).toBe("TEST_ERROR");

    const decodedOver = await decodeResult(Response.json(over));
    expect(jsonBytes(decodedOver)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(decodedOver).toMatchObject({ code: "TEST_ERROR", truncated: true });
  });

  it("エスケープとマルチバイトを含むJSONでもUTF-8のJSON文字列の実バイト数で判定する", async () => {
    const mix = '雪"\\\n\t\u0001🙂';
    const unitBytes = bytes(JSON.stringify(mix)) - 2;
    const base = { code: "ESCAPE", message: "" };
    const fixed = jsonBytes(base);
    const repeats = Math.floor((MCP_MAX_BYTES - fixed) / unitBytes);
    const remainder = MCP_MAX_BYTES - fixed - repeats * unitBytes;
    const exact = { code: "ESCAPE", message: mix.repeat(repeats) + "a".repeat(remainder) };
    expect(jsonBytes(exact)).toBe(MCP_MAX_BYTES);
    expect(bytes(encodeMcpText(exact))).toBe(MCP_MAX_BYTES);
    expect(encodeMcpText(exact)).toBe(JSON.stringify(exact));

    const over = { code: "ESCAPE", message: exact.message + "a" };
    expect(jsonBytes(over)).toBe(MCP_MAX_BYTES + 1);
    const encoded = encodeMcpText(over);
    expect(bytes(encoded)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(JSON.parse(encoded)).toMatchObject({ code: "ESCAPE", truncated: true });

    // ツールは常にオブジェクトを返す。オブジェクト以外の巨大な値も上限内のtruncatedなJSONにする。
    const raw = encodeMcpText("🙂".repeat(MCP_MAX_BYTES));
    expect(bytes(raw)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(JSON.parse(raw)).toEqual({ truncated: true });
    const rawArray = encodeMcpText(Array(MCP_MAX_BYTES).fill("🙂"));
    expect(bytes(rawArray)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(JSON.parse(rawArray)).toEqual({ truncated: true });

    // 行の中のマルチバイト・エスケープでも decodeResult の境界が正確。
    const rowBase = { columns: [{ name: "C" }], rows: [[""]] };
    const rowFixed = jsonBytes(rowBase);
    const rowRepeats = Math.floor((MCP_MAX_BYTES - rowFixed) / unitBytes);
    const rowRemainder = MCP_MAX_BYTES - rowFixed - rowRepeats * unitBytes;
    const rowValue = mix.repeat(rowRepeats) + "a".repeat(rowRemainder);
    const rowBody = { columns: [{ name: "C" }], rows: [[rowValue]] };
    expect(jsonBytes(rowBody)).toBe(MCP_MAX_BYTES);
    const rowDecoded = await decodeResult(Response.json(rowBody));
    expect(jsonBytes(rowDecoded)).toBe(MCP_MAX_BYTES);
    expect(rowDecoded.rows).toEqual([[rowValue]]);
    expect(rowDecoded.truncated).toBeUndefined();

    const rowOver = await decodeResult(Response.json({
      columns: [{ name: "C" }],
      rows: [[rowValue + "a"]],
    }));
    expect(jsonBytes(rowOver)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(rowOver.rows).toEqual([]);
    expect(rowOver.truncated).toBe(true);
  });

  it("元がtruncated:falseで1バイト超過しても、trueへの変更だけで済ませず末尾の行を省く", async () => {
    const columns = [{ name: "C" }];
    const base = { columns, rows: [["first"], [""]], warehouse_id: "wh", truncated: false };
    const padding = MCP_MAX_BYTES + 1 - jsonBytes(base);
    expect(padding).toBeGreaterThan(0);
    const body = { columns, rows: [["first"], ["a".repeat(padding)]], warehouse_id: "wh", truncated: false };
    expect(jsonBytes(body)).toBe(MCP_MAX_BYTES + 1);
    expect(jsonBytes({ ...body, truncated: true })).toBe(MCP_MAX_BYTES);
    const result = await decodeResult(Response.json(body));
    expect(result).toMatchObject({ warehouse_id: "wh", truncated: true });
    expect(result.columns).toEqual(columns);
    expect(result.rows).toEqual([["first"]]);
    assertWithinLimit(result);
  });

  it("制御プレーンJSONの行は先頭から完全な行だけを残し、途中の行を飛び越えない", async () => {
    const columns = [{ name: "C" }];
    const allRows = Array.from({ length: 14 }, (_, i) => [`${i}:` + "x".repeat(25000)]);
    const body = { warehouse_id: "wh", operation: "op", columns, rows: allRows };
    const result = await decodeResult(Response.json(body, { headers: { "x-shirokuma-query-id": "qid" } }));
    expect(result).toMatchObject({ warehouse_id: "wh", operation: "op", query_id: "qid", truncated: true });
    expect(result.columns).toEqual(columns);
    expect(result.rows?.length).toBeGreaterThan(0);
    expect(result.rows?.length).toBeLessThan(allRows.length);
    expect(result.rows).toEqual(allRows.slice(0, result.rows?.length));
    assertWithinLimit(result);
    const expected = maxPrefix(result as unknown as Record<string, unknown>, allRows);
    expect(result.rows?.length).toBe(expected);

    // 先頭行が大きすぎると空。後ろの小さい行は飛び越さない。
    const firstTooBig = await decodeResult(Response.json({
      columns,
      rows: [["x".repeat(MCP_MAX_BYTES)], ["small"]],
    }));
    expect(firstTooBig.columns).toEqual(columns);
    expect(firstTooBig.rows).toEqual([]);
    expect(firstTooBig.truncated).toBe(true);
    assertWithinLimit(firstTooBig);

    const middleTooBig = await decodeResult(Response.json({
      columns,
      rows: [["first"], ["x".repeat(MCP_MAX_BYTES)], ["third"]],
    }));
    expect(middleTooBig.rows).toEqual([["first"]]);
    expect(middleTooBig.truncated).toBe(true);
    assertWithinLimit(middleTooBig);
  });

  it("行・列の上限を超えても切り詰め、truncated=trueを返す", async () => {
    const columns = Array.from({ length: 70 }, (_, i) => ({ name: `C${i}` }));
    const rows = Array.from({ length: 1005 }, () => [1]);
    const result = await decodeResult(Response.json({ columns, rows }));
    expect(result.columns).toHaveLength(MCP_MAX_COLUMNS);
    expect(result.rows?.length).toBeGreaterThan(0);
    expect(result.rows?.length).toBeLessThanOrEqual(MCP_MAX_ROWS);
    expect(result.truncated).toBe(true);
    assertWithinLimit(result);
  });

  it("列定義が大きすぎると列と行を空にし、メタデータの識別子は残す", async () => {
    const columns = Array.from({ length: 64 }, (_, i) => ({ name: `C${i}` + "x".repeat(6000) }));
    const result = await decodeResult(Response.json({
      warehouse_id: "wh",
      operation: "op",
      columns,
      rows: [[1], [2]],
    }, { headers: { "x-shirokuma-query-id": "qid" } }));
    expect(result).toMatchObject({
      warehouse_id: "wh",
      operation: "op",
      query_id: "qid",
      columns: [],
      rows: [],
      truncated: true,
    });
    assertWithinLimit(result);
  });

  it("巨大なメタデータは識別子を残して省き、行は先頭から残す", async () => {
    const result = await decodeResult(Response.json({
      warehouse_id: "wh",
      operation: "op",
      query_id: "body-qid",
      extra: "x".repeat(MCP_MAX_BYTES * 2),
      columns: [{ name: "C" }],
      rows: [["v1"], ["v2"]],
    }, { headers: { "x-shirokuma-query-id": "header-qid" } }));
    expect(result).toMatchObject({
      warehouse_id: "wh",
      operation: "op",
      query_id: "header-qid",
      rows: [["v1"], ["v2"]],
      truncated: true,
    });
    expect(result.columns).toEqual([{ name: "C" }]);
    expect((result as unknown as Record<string, unknown>).extra).toBeUndefined();
    assertWithinLimit(result);

    const direct = encodeMcpText({ query_id: "q", warehouse_id: "wh", metadata: "y".repeat(MCP_MAX_BYTES * 2) });
    expect(bytes(direct)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(JSON.parse(direct)).toMatchObject({ query_id: "q", warehouse_id: "wh", truncated: true });

    const hugeIdentifier = await decodeResult(Response.json({
      query_id: "q".repeat(MCP_MAX_BYTES * 2),
      columns: [{ name: "C" }],
      rows: [["v"]],
    }));
    expect(hugeIdentifier.columns).toEqual([{ name: "C" }]);
    expect(hugeIdentifier.rows).toEqual([["v"]]);
    expect(hugeIdentifier.truncated).toBe(true);
    expect(hugeIdentifier.query_id).toBeUndefined();
    assertWithinLimit(hugeIdentifier);
  });

  it("巨大なエラーとwhoamiも成否の情報・識別子を残して縮退する", async () => {
    const operationId = "01936e7a-7e2a-7000-8000-000000000001";
    const hugeError = {
      code: "STATEMENT_ERROR",
      sqlstate: "42000",
      operation_id: operationId,
      message: "x".repeat(MCP_MAX_BYTES * 2),
    };
    const errorText = encodeMcpText(hugeError);
    expect(bytes(errorText)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    const parsedError = JSON.parse(errorText) as Record<string, unknown>;
    expect(parsedError).toMatchObject({
      code: "STATEMENT_ERROR",
      sqlstate: "42000",
      operation_id: operationId,
      truncated: true,
    });
    expect(parsedError.message).toBeUndefined();

    const decodedError = await decodeResult(Response.json(hugeError, { status: 400 }));
    expect(decodedError).toMatchObject({
      code: "STATEMENT_ERROR",
      sqlstate: "42000",
      operation_id: operationId,
      truncated: true,
    });
    expect((decodedError as unknown as Record<string, unknown>).operation_id).toBe(operationId);
    assertWithinLimit(decodedError);

    const whoami = {
      user: "BOB",
      role: "ANALYST",
      warehouse: "WH",
      warehouse_id: "wid",
      client_id: "client",
      capabilities: ["read"],
      scopes: ["sql:read"],
      query_tag: "z".repeat(MCP_MAX_BYTES * 2),
      session_id: "s".repeat(MCP_MAX_BYTES * 2),
    };
    const whoamiText = encodeMcpText(whoami);
    expect(bytes(whoamiText)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    const parsedWhoami = JSON.parse(whoamiText) as Record<string, unknown>;
    expect(parsedWhoami).toMatchObject({
      user: "BOB",
      role: "ANALYST",
      warehouse: "WH",
      warehouse_id: "wid",
      client_id: "client",
      capabilities: ["read"],
      scopes: ["sql:read"],
      truncated: true,
    });
    expect(parsedWhoami.query_tag).toBeUndefined();

    const hugeScopes = {
      user: "BOB",
      role: "ANALYST",
      scopes: Array.from({ length: 100_000 }, (_, i) => `scope:${i}`),
      ok: true,
    };
    const scopesText = encodeMcpText(hugeScopes);
    expect(bytes(scopesText)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    expect(JSON.parse(scopesText)).toMatchObject({ user: "BOB", role: "ANALYST", ok: true, truncated: true });

    // __proto__ は通常のデータプロパティとして扱い、プロトタイプを汚さない。
    const protoValue = JSON.parse(
      `{"code":"OK","__proto__":{"safe":true},"message":"${"x".repeat(MCP_MAX_BYTES * 2)}"}`,
    ) as Record<string, unknown>;
    const protoText = encodeMcpText(protoValue);
    expect(bytes(protoText)).toBeLessThanOrEqual(MCP_MAX_BYTES);
    const parsedProto = JSON.parse(protoText) as Record<string, unknown>;
    expect(parsedProto).toMatchObject({ code: "OK", truncated: true });
    expect(Object.prototype.hasOwnProperty.call(parsedProto, "__proto__")).toBe(true);
    expect(parsedProto.__proto__).toEqual({ safe: true });
    expect(({} as { safe?: boolean }).safe).toBeUndefined();

    const bodyWithProto = JSON.parse(
      `{"columns":[{"name":"C"}],"rows":[["v"]],"__proto__":{"safe":true},"message":"${"x".repeat(MCP_MAX_BYTES * 2)}"}`,
    ) as Record<string, unknown>;
    const decodedProto = await decodeResult(Response.json(bodyWithProto));
    expect(decodedProto.rows).toEqual([["v"]]);
    expect(decodedProto.truncated).toBe(true);
    expect(Object.prototype.hasOwnProperty.call(decodedProto, "__proto__")).toBe(true);
    expect((decodedProto as unknown as Record<string, unknown>).__proto__).toEqual({ safe: true });
    expect(({} as { safe?: boolean }).safe).toBeUndefined();
  });
});

describe("Arrowのバイト上限", () => {
  it("巨大な値では先頭から収まる完全な行だけを返し、後続の行を展開しない", async () => {
    const values = Array.from({ length: 60 }, (_, i) => `${i}:` + "雪".repeat(3000));
    const numbers = Array.from({ length: values.length }, (_, i) => i);
    const table = new Table({
      S: utf8Vector(values),
      N: makeVector(makeData({ type: new Int32(), length: numbers.length, data: Int32Array.from(numbers) })),
    });
    const result = await decodeResult(ipc(table, "arrow-qid"));
    expect(result.query_id).toBe("arrow-qid");
    expect(result.route).toBe("warehouse");
    expect(result.truncated).toBe(true);
    expect(result.columns?.map((c) => c.name)).toEqual(["S", "N"]);
    const allRows = values.map((value, i) => [value, numbers[i]]);
    expect(result.rows?.length).toBeGreaterThan(0);
    expect(result.rows?.length).toBeLessThan(values.length);
    expect(result.rows).toEqual(allRows.slice(0, result.rows?.length));
    assertWithinLimit(result);
    const expected = maxPrefix(result as unknown as Record<string, unknown>, allRows);
    expect(result.rows?.length).toBe(expected);
  });

  it("Arrowの上限ちょうどでは削らず、1行が大きすぎる場合は空の行集合にする", async () => {
    const type = String(new Utf8());
    const base = {
      route: "warehouse",
      columns: [{ name: "S", type }],
      rows: [[""]],
      truncated: false,
    };
    const length = MCP_MAX_BYTES - jsonBytes(base);
    const value = "a".repeat(length);
    const exactResult = await decodeResult(ipc(new Table({ S: utf8Vector([value]) })));
    expect(exactResult).toMatchObject({ rows: [[value]], truncated: false });
    expect(jsonBytes(exactResult)).toBe(MCP_MAX_BYTES);

    const tooBig = await decodeResult(ipc(new Table({ S: utf8Vector(["a".repeat(MCP_MAX_BYTES)]) })));
    expect(tooBig.columns).toEqual([{ name: "S", type }]);
    expect(tooBig.rows).toEqual([]);
    expect(tooBig.truncated).toBe(true);
    assertWithinLimit(tooBig);
  });

  it("Arrowでも元がtruncated:falseで1バイト超過なら、trueへの変更だけで済ませず末尾の行を省く", async () => {
    const type = String(new Utf8());
    const base = {
      route: "warehouse",
      columns: [{ name: "S", type }],
      rows: [["first"], [""]],
      truncated: false,
    };
    const padding = MCP_MAX_BYTES + 1 - jsonBytes(base);
    expect(padding).toBeGreaterThan(0);
    const table = new Table({ S: utf8Vector(["first", "a".repeat(padding)]) });
    const result = await decodeResult(ipc(table));
    expect(result.truncated).toBe(true);
    expect(result.columns).toEqual([{ name: "S", type }]);
    expect(result.rows).toEqual([["first"]]);
    assertWithinLimit(result);
  });

  it("Arrowのバイナリは小さければ正確な16進文字列、大きければ展開せず止める", async () => {
    const small = new Uint8Array([0, 1, 15, 16, 254, 255]);
    const smallResult = await decodeResult(ipc(new Table({ B: binaryVector([small]) })));
    expect(smallResult.rows).toEqual([["0x00010f10feff"]]);
    expect(smallResult.truncated).toBe(false);

    const huge = new Uint8Array(150_000).fill(0xab);
    const hugeResult = await decodeResult(ipc(new Table({
      B: binaryVector([new Uint8Array([1, 2]), huge]),
    })));
    expect(hugeResult.columns?.map((c) => c.name)).toEqual(["B"]);
    expect(hugeResult.rows).toEqual([["0x0102"]]);
    expect(hugeResult.truncated).toBe(true);
    assertWithinLimit(hugeResult);
  });

  it("Arrowでも精度の必要な数・NULL・重複列を位置ごと保持する", async () => {
    const fields = [new Field("ID", new Int32(), true), new Field("ID", new Int32(), true)];
    const schema = new Schema(fields);
    const a = makeData({ type: new Int32(), length: 3, data: Int32Array.from([1, 2, 3]) });
    const b = makeData({
      type: new Int32(),
      length: 3,
      nullCount: 1,
      nullBitmap: Uint8Array.from([0b0000_0101]),
      data: Int32Array.from([10, 0, 30]),
    });
    const batch = new RecordBatch(schema, makeData({ type: new Struct(schema.fields), length: 3, children: [a, b] }));
    const duplicate = await decodeResult(ipc(new Table([batch])));
    expect(duplicate.columns?.map((c) => c.name)).toEqual(["ID", "ID"]);
    expect(duplicate.rows).toEqual([[1, 10], [2, null], [3, 30]]);
    expect(duplicate.truncated).toBe(false);
  });
});
