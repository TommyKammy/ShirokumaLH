// D1のマイグレーション（migrations/0001_better_auth.sql）が、Better Authの今の設定の表と同じであること。
// 設定やBetter Authの版を変えて表が変わったら、このテストが落ちる。SHIROKUMA_WRITE_AUTH_SCHEMA=1 で書き直す。
import { readFileSync, writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { AUTH_SCHEMA_SQL } from "./harness";

const PATH = new URL("../migrations/0001_better_auth.sql", import.meta.url);
const HEADER = "-- Better Auth の表（計画08）。test/auth-schema.test.ts が、今の設定の表と同じであることを確かめる。\n";

describe("D1のマイグレーション", () => {
  it("Better Authの表と一致する", () => {
    const expected = `${HEADER}${AUTH_SCHEMA_SQL.trim()}\n`;
    if (process.env.SHIROKUMA_WRITE_AUTH_SCHEMA === "1") writeFileSync(PATH, expected);
    expect(readFileSync(PATH, "utf8")).toBe(expected);
  });
});
