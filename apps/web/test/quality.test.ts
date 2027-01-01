import { it, expect } from "vitest";
import { impact, parseReport } from "../src/quality";
import { historySql } from "../src/history";
const report = {
  version: 1,
  sources: ["D.S.T.A", "D.S.T.B", "D.S.P.ID"],
  nodes: ["A", "B"].map((c) => ({ column: "D.S.V." + c, kind: "VIEW", queryId: "view", inputs: ["D.S.T." + c] })),
  rules: [{ target: "D.S.V.B", key: "D.S.V.B", kind: "reference", reference: "D.S.P.ID", queryId: "check", count: 3 }],
};
it("distinguishes value dependence, view binding and reference checks", () => {
  const d = parseReport(JSON.stringify(report));
  expect(impact(d, "D.S.T.A").rules).toHaveLength(0);
  expect(impact(d, "D.S.T.A").indirect).toHaveLength(1);
  expect(impact(d, "D.S.P.ID").rules).toHaveLength(1);
  expect(impact(d, "D.S.V.B").upstream).toEqual(new Set(["D.S.V.B", "D.S.T.B"]));
});
it("rejects bad links, IDs, counts and cycles", () => {
  for (const [from, to] of [
    ['"check"', '"bad id"'],
    ['"count":3', '"count":-1'],
    ['"reference":"D.S.P.ID"', '"reference":"D.S.P.NO"'],
    ['"inputs":["D.S.T.A"]', '"inputs":["D.S.V.A"]'],
  ] as const)
    expect(() => parseReport(JSON.stringify(report).replace(from, to))).toThrow();
});
it("selects the caller and ID before the history limit", () => {
  expect(historySql(false, "QUERY_HISTORY", "ME", false, "abc")).toContain(
    "USER_NAME => 'ME', QUERY_ID => 'abc', RESULT_LIMIT",
  );
});
