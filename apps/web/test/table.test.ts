import { describe, expect, it } from "vitest";
import { preview } from "../src/table";

const cols = [
  { name: "ID", required: true },
  { name: "NAME", required: false },
];
const file = (text: string) => new File([text], "input");
const csv = (text: string, header = true) => preview(file(text), "CSV", header, cols);
const json = (text: string) => preview(file(text), "JSON", false, cols);

const parquet = (data: string) =>
  preview(new File([Uint8Array.from(atob(data), (char) => char.charCodeAt(0))], "test.parquet"), "Parquet", false, cols);

describe("取り込みのプレビュー", () => {
  it("列名の対応を維持し、見出しなしの場合だけ表の列順を使う", async () => {
    expect(await csv('\ufeffname,id\r\n"東京,大阪",003\r\n"二""重",004\r\n')).toEqual({
      headers: ["name", "id"],
      columns: ["NAME", "ID"],
      rows: [
        ["東京,大阪", "003"],
        ['二"重', "004"],
      ],
    });
    expect((await csv('1,"a\nb"\n2,', false)).rows).toEqual([
      ["1", "a\nb"],
      ["2", ""],
    ]);
    expect((await csv("id\n100\n")).columns).toEqual(["ID"]);
  });
  it("改行の混在でCSVの行を連結せず、引用されたセル内の改行は保つ", async () => {
    await expect(csv("id\r\n1\r\n2\n3\n")).rejects.toThrow("改行");
    await expect(csv("id\n1\r2\n")).rejects.toThrow("改行");
    expect((await csv('id\r\n"a\nb"\r\n')).rows).toEqual([["a\nb"]]);
  });
  it("表にない列や重複、NOT NULL 列の欠落、不揃いな行は拒否する", async () => {
    for (const bad of ["id,id\n1,2", "id,ID\n1,2", "name\na", "id,bad\n1,a", "id,name\n1", 'id\n"1']) {
      await expect(csv(bad)).rejects.toThrow();
    }
  });
  it("先頭5行だけでなく全行を検査し、1,000行を超えても切り捨てない", async () => {
    const full = "id\n" + "1\n".repeat(1000);
    expect((await csv(full)).rows).toHaveLength(1000);
    await expect(csv(full + "2\n")).rejects.toThrow("1,000");
    await expect(csv("id\n" + "1\n".repeat(20) + "a,b")).rejects.toThrow("列数");
  });
  it("JSON の長整数や固定小数点の値を丸めず、各行で列順が違っても対応する", async () => {
    expect((await json('[{"id":9007199254740993,"name":"a\\\"1"},{"name":null,"id":1.2000000000000001}]')).rows).toEqual([
      ["9007199254740993", 'a"1'],
      ["1.2000000000000001", null],
    ]);
    for (const bad of ['[{"id":1,"id":2}]', '[{"id":1},{"id":2,"name":"x"}]', '[{"id":[1]}]', '[{"id":1,}]']) {
      await expect(json(bad)).rejects.toThrow();
    }
  });
  it("ファイル、セル展開、送信量の上限をプレビュー段階で検査する", async () => {
    await expect(csv("x".repeat(8 * 1024 * 1024 + 1))).rejects.toThrow("8 MiB");
    await expect(csv("id\n" + "漢".repeat(90000))).rejects.toThrow("256 KiB");
    await expect(json(JSON.stringify([{ id: "\n".repeat(140000) }]))).rejects.toThrow("256 KiB");
    // 168 BのParquet。辞書の264文字を1,000行に展開するとJSONは269,001 Bになる。
    const repeated =
      "UEFSMRUEFZgEFSxMFQIVAAAAjAIQCAEAAHj+AQD+AQD+AQD+AQANARUGFQwVEFwV0A8VABXQDxUQFQYVAAAA0A8BAwgA0A8VBBksSARyb290FQIAFQwlAhgCaWQlAAAW0A8ZHBkcJggcFQwZJQAQGRgCaWQVAhbQDxbuBBaGASZQJggAABbuBBbQDzaGAQAoCWh5cGFycXVldBkcHAAAAFkAAABQQVIx";
    await expect(parquet(repeated)).rejects.toThrow("256 KiB");
  });
  it("Parquet の前方一致によるサイズ増幅は展開前に拒否する", async () => {
    const delta =
      "UEFSMRUGFfYSFcoBXBXQDxUAFdAPFQ4VBhUAAADQDwG4CTCAAQToBwAABQAAABAA0gEABUIsIh8FBQUFAEIIIYQQ/gUAGQWKkAAAeDoBAAQwMf4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAP4CAJYCABUEGSxIBHJvb3QVAgAVDCUCGAJpZCUAABbQDxkcGRwmCBwVDBkVDhkYAmlkFQIW0A8WqBMW/AEmCAAAFqgTFtAPNvwBACgJaHlwYXJxdWV0GRwcAAAAVgAAAFBBUjE=";
    await expect(parquet(delta)).rejects.toThrow("DELTA_BYTE_ARRAY");
  });
  it("Parquet のセル先頭の U+FEFF を残し、JSON 型の長整数は丸めずに拒否する", async () => {
    const bom =
      "UEFSMRUGFRQVGFwVAhUAFQIVABUEFQAAAAMBCBwEAAAA77u/WRUEGSxIBHJvb3QVAgAVDCUCGAJpZCUAABYCGRwZHCYIHBUMGRUAGRgCaWQVAhYCFj4WQiYIAAAWPhYCNkIAKAloeXBhcnF1ZXQZHBwAAABPAAAAUEFSMQ==";
    const unsafe =
      "UEFSMRUGFSwVMFwVAhUAFQIVABUEFQAAAAMBFEwQAAAAOTAwNzE5OTI1NDc0MDk5MxUEGSxIBHJvb3QVAgAVDCUCGAJpZCUmABYCGRwZHCYIHBUMGRUAGRgCaWQVAhYCFlYWWiYIAAAWVhYCNloAKAloeXBhcnF1ZXQZHBwAAABPAAAAUEFSMQ==";
    expect((await parquet(bom)).rows).toEqual([["\ufeffY"]]);
    await expect(parquet(unsafe)).rejects.toThrow("JSON");
  });
  it("Parquet の固定小数点を符号付き整数とバイト配列のどちらからも正確に復元する", async () => {
    const data =
      "UEFSMRUGFSAVJFwVBBUAFQQVABUAFQAAABA8aAAAAAAAgAz//////////xUGFSQVIlwVBBUCFQQVABUEFQAAAAMBEAD/CQEgvRLtw/F0fdbeFQQZPEgEcm9vdBUEABUEJQAYAmlkJQoVBBUkABUOFSAVAhgEbmFtZSUKFQgVSAAWBBkcGSwmCBwVBBkVABkYAmlkFQIWBBZKFk4mCDw2ACgIaAAAAAAAgAwYCP//////////ABkcFQYVABUCAAAAJlYcFQ4ZFQAZGARuYW1lFQIWBBZOFkwmVjw2AigQ/////////70S7cPxdH3W3hgQ/////////70S7cPxdH3W3gAZHBUGFQAVAgAAABaYARYENpoBACgJaHlwYXJxdWV0GSwcAAAcAAAA2AAAAFBBUjE=";
    expect((await parquet(data)).rows).toEqual([
      ["9007199254740993.04", "-123456789123456789.1234"],
      ["-0.01", null],
    ]);
  });
  it("Parquet の INT64 と日本語、NULL を読み取る", async () => {
    // hyparquet-writer で生成した、ID と NAME の2列だけを持つ Snappy 圧縮データ。
    const data =
      "UEFSMRUGFSQVKFwVBBUAFQQVABUEFQAAAAMDEDwBAAAAAAAgACwAAAAAAAAAFQYVGBUcXBUEFQIVBBUAFQQVAAAAAwEKJAYAAADlsbHnlLAVBBk8SARyb290FQQAFQQlAhgCaWQAFQwlAhgEbmFtZSUAABYEGRwZLCYIHBUEGRUAGRgCaWQVAhYEFk4WUiYIPDYAKAgBAAAAAAAgABgILAAAAAAAAAAAGRwVBhUAFQIAAAAmWhwVDBkVABkYBG5hbWUVAhYEFkIWRiZaPDYCKAblsbHnlLAYBuWxseeUsAAZHBUGFQAVAgAAABaQARYENpgBACgJaHlwYXJxdWV0GSwcAAAcAAAAuAAAAFBBUjE=";
    expect((await parquet(data)).rows).toEqual([
      ["9007199254740993", "山田"],
      ["44", null],
    ]);
  });
});
