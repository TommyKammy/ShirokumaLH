// run_sql の結果の変換（Arrow IPC → JSONの行）。
import { Field, Int32, Schema, Table, Type, Decimal, makeData, makeVector, tableToIPC, RecordBatch, Struct } from "apache-arrow";
import { describe, expect, it } from "vitest";
import { decimalString, decodeResult, MCP_MAX_BYTES } from "../src/mcp/result";
import { ARROW_STREAM } from "../src/wire";

function ipc(table: Table): Response {
  return new Response(new Uint8Array(tableToIPC(table, "stream")), { headers: { "content-type": ARROW_STREAM } });
}

describe("run_sql の結果", () => {
  it("同じ名前の列も位置で読む", async () => {
    const a = makeData({ type: new Int32(), length: 2, data: Int32Array.from([1, 2]) });
    const b = makeData({ type: new Int32(), length: 2, data: Int32Array.from([10, 20]) });
    const schema = new Schema([new Field("ID", new Int32(), true), new Field("ID", new Int32(), true)]);
    const batch = new RecordBatch(schema, makeData({ type: new Struct(schema.fields), length: 2, children: [a, b] }));
    const r = await decodeResult(ipc(new Table([batch])));
    expect(r.columns?.map((c) => c.name)).toEqual(["ID", "ID"]);
    expect(r.rows).toEqual([
      [1, 10],
      [2, 20],
    ]);
  });

  it("decimalは scale を当てた正確な文字列にする", async () => {
    const words = new Uint32Array([12345, 0, 0, 0, 0xffff_ff9d, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff]);
    const v = makeVector(makeData({ type: new Decimal(2, 38, 128), length: 2, data: words }));
    expect(v.type.typeId).toBe(Type.Decimal);
    const r = await decodeResult(ipc(new Table({ AMOUNT: v })));
    expect(r.rows).toEqual([["123.45"], ["-0.99"]]);
    // 整数の SUM（scale 0）と、38桁の大きな値。
    expect(decimalString(new Uint32Array([0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0x7fff_ffff]), 0)).toBe(
      ((1n << 127n) - 1n).toString(),
    );
    expect(decimalString(new Uint32Array([5, 0, 0, 0]), 3)).toBe("0.005");
  });
});

describe("MCP の応答上限", () => {
  it.each([[1000, 64, false], [1001, 1, true], [1, 65, true], [1001, 65, true], [0, 65, true]] as const)(
    "制御プレーンの %i 行 %i 列で行・列定義・値を一緒に制限する",
    async (height, width, truncated) => {
      const columns = Array.from({ length: width }, (_, i) => ({ name: "N" + i }));
      const rows = Array.from({ length: height }, (_, i) => columns.map((_, j) => (i * width + j) % 100));
      const r = await decodeResult(Response.json({ columns, rows, warehouse_id: "wh", operation: "op" },
        { headers: { "x-shirokuma-query-id": "qid" } }));
      expect(r).toMatchObject({ warehouse_id: "wh", operation: "op", query_id: "qid" });
      expect(r.truncated ?? false).toBe(truncated);
      expect(r.columns).toEqual(columns.slice(0, 64));
      expect(r.rows).toEqual(rows.slice(0, 1000).map(row => row.slice(0, 64)));
    },
  );

  it("1000行64列の大きな連番は、UTF-8のJSONで収まる最大の先頭行数だけ返す", async () => {
    const columns = Array.from({ length: 64 }, (_, i) => ({ name: "N" + i }));
    const rows = Array.from({ length: 1000 }, (_, i) => columns.map((_, j) => i * 64 + j));
    const r = await decodeResult(Response.json({ columns, rows, warehouse_id: "wh", operation: "op" },
      { headers: { "x-shirokuma-query-id": "qid" } }));
    const skeleton = { columns, rows: [] as unknown[][], warehouse_id: "wh", operation: "op", query_id: "qid", truncated: true };
    const encoder = new TextEncoder();
    let used = encoder.encode(JSON.stringify(skeleton)).length;
    let expected = 0;
    for (const row of rows) {
      const rowSize = encoder.encode(JSON.stringify(row)).length;
      const separator = expected === 0 ? 0 : 1;
      if (used + separator + rowSize > MCP_MAX_BYTES) break;
      used += separator + rowSize;
      expected++;
    }
    expect(r).toMatchObject({ warehouse_id: "wh", operation: "op", query_id: "qid", truncated: true });
    expect(r.columns).toEqual(columns);
    expect(expected).toBeGreaterThan(0);
    expect(expected).toBeLessThan(rows.length);
    expect(r.rows).toHaveLength(expected);
    expect(r.rows).toEqual(rows.slice(0, expected));
    expect(encoder.encode(JSON.stringify(r)).length).toBeLessThanOrEqual(MCP_MAX_BYTES);
  });

  it("列定義がなくても JSON の行と値に上限を適用する", async () => {
    const r = await decodeResult(Response.json({ rows: Array(1001).fill(Array(65).fill(1)) }));
    expect(r.truncated).toBe(true);
    expect(r.rows).toHaveLength(1000);
    expect(r.rows?.[0]).toHaveLength(64);
  });

  it("Arrow で列が上限を超えた場合、行がなくても列名を制限する", async () => {
    const fields = Array.from({ length: 65 }, (_, i) => new Field("N" + i, new Int32(), true));
    const result = await decodeResult(ipc(new Table(new Schema(fields))));
    expect(result.truncated).toBe(true);
    expect(result.columns?.map(c => c.name)).toEqual(fields.slice(0, 64).map(f => f.name));
    expect(result.rows).toEqual([]);
  });
});
