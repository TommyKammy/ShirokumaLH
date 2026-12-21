import { describe, expect, it } from "vitest";
import { cloneCommand, droppedTables, snapshotSql, tableName } from "../src/table-history";
import type { Target } from "../src/shared";

describe("テーブルの履歴操作", () => {
  const source: Target = ["My DB", "Mixed", "T"];
  it("複製先は複製元と同じスキーマで引用し、引用した名前の大文字小文字を保つ", () => {
    expect(cloneCommand(source, "orders_copy")).toEqual({
      target: ["My DB", "Mixed", "ORDERS_COPY"],
      sql: 'CREATE TABLE "My DB"."Mixed"."ORDERS_COPY" CLONE "My DB"."Mixed"."T"',
    });
    expect(cloneCommand(source, '"Order""s"').target[2]).toBe('Order"s');
  });
  it("同じ名前、別スキーマ、複数の文は送らない", () => {
    for (const input of ["", " t ", "S.T", "x;DROP TABLE T", "x --", "foo bar"])
      expect(() => cloneCommand(source, input)).toThrow();
  });
  it("識別子と文字列リテラルの引用を分離する", () => {
    const name = tableName(["D", "S", "a\"b'c"]);
    expect(name).toBe('"D"."S"."a""b\'c"');
    expect(snapshotSql(name)).toContain('TABLE_SNAPSHOTS(\'"D"."S"."a""b\'\'c"\')');
  });
  it("同名の削除は最新の一件を示し、使用中の名前と別スキーマを区別する", () => {
    const old = { name: "T", database_name: "D", schema_name: "S", dropped_on: 1 };
    const newer = { ...old, dropped_on: 3 };
    const other = { ...old, schema_name: "OTHER" };
    expect(droppedTables([newer, other, old, { ...old, dropped_on: null }])).toEqual([
      { row: newer, blocked: true },
      { row: other, blocked: false },
    ]);
  });
});
