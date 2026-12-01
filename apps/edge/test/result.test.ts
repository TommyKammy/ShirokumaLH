// run_sql の結果の変換（Arrow IPC → JSONの行）。
import { Field, Int32, Schema, Table, Type, Decimal, makeData, makeVector, tableToIPC, RecordBatch, Struct } from "apache-arrow";
import { describe, expect, it } from "vitest";
import { decimalString, decodeResult } from "../src/mcp/result";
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
