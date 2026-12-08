import { describe, expect, it } from "vitest";
import { Table, tableFromArrays, tableFromIPC, tableToIPC } from "apache-arrow";
import { resultPages } from "../src/query/pages";

describe("Arrowの結果ページ", () => {
  it("100万行を異なるバッチ境界とページ境界で欠落・重複なく読める", async () => {
    const chunks = Array.from({ length: 100 }, (_, i) =>
      tableFromArrays({ id: Int32Array.from({ length: 10_000 }, (_, j) => i * 10_000 + j) }).batches[0]!,
    );
    const input = new Response(new Uint8Array(tableToIPC(new Table(chunks))));
    let offset = 0;
    let pages = 0;
    for await (const bytes of resultPages(input, 8192)) {
      const page = tableFromIPC(bytes);
      const ids = page.getChild("id")!;
      expect(ids.length).toBe(Math.min(8192, 1_000_000 - offset));
      for (const id of ids) {
        if (id !== offset++) throw new Error("unexpected row at " + (offset - 1));
      }
      pages++;
    }
    expect(offset).toBe(1_000_000);
    expect(pages).toBe(Math.ceil(1_000_000 / 8192));
  });

  it("0行でも列の型と名前を持つページを1つ返す", async () => {
    const input = new Response(new Uint8Array(tableToIPC(tableFromArrays({ id: new Int32Array() }))));
    const pages = [];
    for await (const bytes of resultPages(input, 10)) pages.push(tableFromIPC(bytes));
    expect(pages).toHaveLength(1);
    expect(pages[0]!.schema.fields.map(f => [f.name, String(f.type)])).toEqual([["id", "Int32"]]);
    expect(pages[0]!.numRows).toBe(0);
  });
});
