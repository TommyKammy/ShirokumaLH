import { expect, it } from "vitest";
import { compare } from "../src/compare";
import { elapsedNs, planNodes, matchesHistory, timing } from "../src/diagnostics";
import { historySql } from "../src/history";

it("searches displayed history fields with AND tokens without searching hidden metadata", () => {
  const row = {
    query_text: "SELECT 日付",
    query_id: "ABC-123",
    query_tag: "sales",
    error_code: "BAD",
    profile: "private",
  };
  expect(matchesHistory(row, "  abc   日付 SALES bad ")).toBe(true);
  expect(matchesHistory(row, "private")).toBe(false);
  expect(historySql(false, "QUERY_HISTORY", "ADMIN", false)).toContain("QUERY_PLAN, PROFILE");
  expect(historySql(true, "LOGIN_HISTORY", "ADMIN", false)).not.toContain("PROFILE");
});
it("distinguishes a measured zero from absent or invalid timing", () => {
  const raw = (lookup_ms: unknown) => JSON.stringify({ edge: { source: "result_cache", lookup_ms } });
  expect(timing(raw(0))?.data[0]?.ms).toBe(0);
  for (const v of [raw(null), raw(-1), raw("1"), "broken", null, '{"edge":{"source":"engine"}}'])
    expect(timing(v)).toBeUndefined();
});
it("compares columns by position including repeated labels, NULL, missing rows and precise decimals", () => {
  const a = {
    columns: ["v", "v"],
    rows: [
      [null, "9007199254740993"],
      [1, 2],
    ],
  };
  const b = { columns: ["v", "w"], rows: [["NULL", "9007199254740992"]] };
  expect(compare(a, a).count).toBe(0);
  expect(compare(a, b).count).toBe(4);
  expect(compare(a, b).changes[1]?.slice(2)).toEqual(["NULL", '"NULL"']);
});
it("never claims complete equality or deletion beyond fetched rows", () => {
  const a = { columns: ["v"], rows: [[0]], next: "later" };
  const b = { columns: ["v"], rows: [[0], [1]] };
  expect(compare(a, b)).toMatchObject({ partial: true, count: 0, end: 1 });
  expect(compare(b, a)).toMatchObject({ partial: true, count: 0, end: 1 });
  const many = { columns: ["v"], rows: Array.from({ length: 201 }, () => [9]) };
  const result = compare(many, b);
  expect(result.partial).toBe(true);
  expect(result.end).toBe(200);
  expect(result.changes).toHaveLength(100);
});

it("uses displayed values for signed zero and numbers decoded as text", () => {
  const a = { columns: ["a", "b"], rows: [[-0, 42]] };
  expect(compare(a, { columns: a.columns, rows: [[0, "42"]] }).count).toBe(0);
});
it("accepts Arrow integers and rejects invalid durations before scaling bars", () => {
  for (const v of [0, 999, 1000, "987654321"]) expect(elapsedNs(v)).toBe(Number(v));
  for (const v of [null, "", "  ", "NaN", Infinity, -5, NaN, false, 0.5]) expect(elapsedNs(v)).toBeUndefined();
});
it("rejects invalid plan nodes before choosing a fallback", () => {
  expect(planNodes('{"nodes":[null,{"bad":true},{"op":"A","depth":-1}]}')).toEqual([]);
  expect(planNodes('{"nodes":[{"op":"AggregateExec","depth":0}]}')).toHaveLength(1);
});
