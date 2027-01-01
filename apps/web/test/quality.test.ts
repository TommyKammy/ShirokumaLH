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
it("distinguishes key-only changes, sibling outputs and malformed graphs", () => {
  const d = structuredClone(report);
  d.rules[0]!.key = "D.S.V.A";
  expect(impact(parseReport(JSON.stringify(d)), "D.S.T.A").rules).toHaveLength(1);
  const bad = (value: unknown) => expect(() => parseReport(JSON.stringify(value))).toThrow();
  for (const opts of [
    { bounds: 1 },
    { kind: "range", reference: undefined, bounds: [2, 1] },
    { key: "D.S.T.A" },
    { queryId: "'" },
  ])
    bad({ ...d, rules: [{ ...d.rules[0], ...opts }] });
  bad({ ...d, nodes: [...d.nodes, d.nodes[0]] });
  bad({ ...d, sources: [...d.sources, "bad"] });
  bad({ ...d, nodes: [{ ...d.nodes[0], inputs: ["D.S.V.B"] }, d.nodes[1]] });
  expect(historySql(true, "QUERY_HISTORY", "ME", false, "abc")).not.toContain("QUERY_ID =>");
});
it("walks both Dynamic Table parents and highlights dependent checks", () => {
  const nodes = report.nodes.map((n) => ({ ...n, kind: "DYNAMIC" }));
  const d = parseReport(
    JSON.stringify({
      ...report,
      nodes: [...nodes, { kind: "DYNAMIC", queryId: "child", column: "D.S.M.C", inputs: ["D.S.V.A", "D.S.V.B"] }],
      rules: [{ target: "D.S.M.C", key: "D.S.M.C", kind: "required", queryId: "check", count: 0 }],
    }),
  );
  expect(impact(d, "D.S.M.C").upstream.size).toBe(5);
  expect(impact(d, "D.S.T.A").rules).toHaveLength(1);
});
