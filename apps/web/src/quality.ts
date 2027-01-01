import type { View } from "./shared";
import { button, el, field, grid, select } from "./ui";
import { queryDialog } from "./inspect";

type Edge = { column: string; kind: string; inputs: string[]; queryId: string };
type Rule = {
  target: string;
  key: string;
  reference?: string;
  kind: string;
  count: number;
  queryId: string;
  bounds?: number[];
};
type Report = { version: number; sources: string[]; nodes: Edge[]; rules: Rule[] };
function check(ok: unknown) {
  if (!ok) throw Error("品質レポートの形式または依存関係が不正です。");
}
export function parseReport(text: string) {
  const d: Report = JSON.parse(text);
  for (const list of [d.sources, d.nodes, d.rules]) check(Array.isArray(list) && list.length <= 256);
  check(d.version === 1 && d.rules.length > 0);
  const all = [...d.sources, ...d.nodes.map((n) => n.column)];
  const known = new Set(all);
  check(
    known.size === all.length &&
      all.every((s) => typeof s === "string" && /^(?:[A-Z_][A-Z0-9_]{0,127}\.){3}[A-Z_][A-Z0-9_]{0,127}$/.test(s)),
  );
  for (const item of [...d.nodes, ...d.rules])
    check(typeof item.queryId === "string" && /^[\w-]{1,128}$/.test(item.queryId));
  const done = new Set(d.sources);
  for (const n of d.nodes) {
    check(
      ["VIEW", "CTAS", "dbt", "DYNAMIC"].includes(n.kind) &&
        Array.isArray(n.inputs) &&
        n.inputs.length > 0 &&
        n.inputs.length <= 32 &&
        new Set(n.inputs).size === n.inputs.length &&
        n.inputs.every((s) => done.has(s)),
    );
    done.add(n.column);
  }
  for (const r of d.rules) {
    check(
      known.has(r.target) &&
        known.has(r.key) &&
        r.key.slice(0, r.key.lastIndexOf(".")) === r.target.slice(0, r.target.lastIndexOf(".")) &&
        Number.isSafeInteger(r.count) &&
        r.count >= 0 &&
        ["required", "unique", "reference", "range"].includes(r.kind),
    );
    check(r.kind === "reference" ? known.has(r.reference!) : r.reference === undefined);
    if (r.kind !== "range") check(r.bounds === undefined);
    if (r.kind === "range")
      check(
        Array.isArray(r.bounds) &&
          r.bounds.length === 2 &&
          r.bounds.every(Number.isSafeInteger) &&
          r.bounds[0]! <= r.bounds[1]!,
      );
  }
  return d;
}

export function impact(d: Report, column: string) {
  const upstream = new Set([column]),
    downstream = new Set([column]);
  for (const n of [...d.nodes].reverse()) if (upstream.has(n.column)) for (const input of n.inputs) upstream.add(input);
  for (const n of d.nodes) if (n.inputs.some((i) => downstream.has(i))) downstream.add(n.column);
  const rules = d.rules.filter(
    (r) => downstream.has(r.key) || downstream.has(r.target) || (r.reference && downstream.has(r.reference)),
  );
  // A view can fail to bind even when only an unrelated output is requested.
  const table = (s: string) => s.slice(0, s.lastIndexOf("."));
  const affected = new Set<string>();
  for (const n of d.nodes)
    if (n.inputs.some((i) => i === column || affected.has(table(i)))) affected.add(table(n.column));
  const indirect = d.rules.filter(
    (r) => !rules.includes(r) && (affected.has(table(r.target)) || (r.reference && affected.has(table(r.reference)))),
  );
  return { upstream, downstream, rules, affected, indirect };
}
const reports = new WeakMap<View["client"], { scope: string; data: Report }>();
export function qualityView(v: View) {
  const { user, role, active_roles, warehouse } = v.session;
  const scope = JSON.stringify([user, role, active_roles, warehouse]);
  const file = el("input", "");
  file.type = "file";
  file.accept = ".json";
  const body = el("div", "stack");
  v.root.replaceChildren(
    el(
      "div",
      "panel stack",
      el("h2", "", "品質とリネージュ"),
      field("品質レポートを開く", file),
      el(
        "p",
        "muted",
        "信頼できるローカルの quality.json を選択。件数は検査時点の記録です。違反例は本人の保存結果から最大20件を照会します。期限切れや権限変更後は取得できない場合があります。",
      ),
    ),
    body,
  );
  const saved = reports.get(v.client);
  if (saved?.scope === scope) render(saved.data);
  let seq = 0;
  file.onchange = async () => {
    const id = ++seq;
    reports.delete(v.client);
    body.replaceChildren();
    try {
      const f = file.files?.[0];
      if (!f) return;
      check(f.size <= 1048576);
      const d = parseReport(await f.text());
      if (id !== seq || v.signal.aborted) return;
      render(d);
      reports.set(v.client, { scope, data: d });
    } catch {
      if (id === seq) {
        const e = el("p", "", "レポートを読み込めません。形式・列の依存順・容量（1 MB以内）を確認してください。");
        e.role = "alert";
        body.replaceChildren(e);
      }
    }
  };
  function render(d: Report) {
    const trace = (label: string, id: string) => button(label, () => v.go("history", { historyId: id }));
    const selector = select([...d.sources, ...d.nodes.map((n) => n.column)], d.rules[0]!.target);
    const detail = el("div", "stack");
    const link = (c: string) =>
      button(c, () => {
        selector.value = c;
        draw();
        selector.focus();
      });
    const label = (r: Rule) =>
      ({
        required: "必須",
        unique: "一意",
        reference: "参照先 " + r.reference,
        range: "範囲 " + r.bounds?.join(" 〜 "),
      })[r.kind]!;
    function draw() {
      const { upstream, downstream, rules, affected, indirect } = impact(d, selector.value);
      const edges = d.nodes.filter((n) => upstream.has(n.column) || downstream.has(n.column));
      detail.replaceChildren(
        el("h3", "", "列の依存関係"),
        edges.length
          ? grid(
              "列の依存関係",
              ["入力列", "生成方法", "出力列", "履歴"],
              edges.map((n) => [
                el("div", "stack", ...n.inputs.map(link)),
                n.kind + " →",
                link(n.column),
                trace("生成SQL", n.queryId),
              ]),
            )
          : el("p", "muted", "登録された変換なし"),
        el("h3", "", "改名・削除・型変更の影響候補"),
        el("p", "muted", "登録済みの列依存のみ。CTASは再作成時、検査は行キー・参照先も含みます。"),
        el("p", "", "下流 " + (downstream.size - 1) + " 列 ｜ 検査 " + rules.length + " 件"),
        ...[...downstream].slice(1).map((c) => el("div", "mono", c)),
        ...rules.map((r) => el("div", "", r.target + " ・ " + label(r))),
        affected.size > 0
          ? el(
              "p",
              "muted",
              "定義全体が無効になる可能性 ｜ " +
                [...affected].join("、") +
                " ｜ 追加で停止し得る検査 " +
                indirect.length +
                " 件",
            )
          : "",
        ...indirect.map((r) => el("div", "", r.target + " ・ " + label(r))),
      );
    }
    selector.onchange = draw;
    draw();
    body.replaceChildren(
      el(
        "div",
        "panel stack",
        el("h2", "", "要確認 " + d.rules.filter((r) => r.count).length + " / " + d.rules.length + " 検査"),
        grid(
          "検査結果",
          ["対象列", "検査", "該当行", "保存結果", "履歴"],
          d.rules.map((r) => [
            link(r.target),
            label(r),
            String(r.count),
            r.count
              ? button("違反例", () =>
                  queryDialog(
                    v,
                    "違反例 ・ " + r.target,
                    "SELECT ROW_KEY, OBSERVED, VIOLATIONS FROM TABLE(RESULT_SCAN('" + r.queryId + "')) LIMIT 20",
                    "data",
                  ),
                )
              : "—",
            trace("検査SQL", r.queryId),
          ]),
        ),
      ),
      el("div", "panel stack", field("分析する列", selector), detail),
    );
  }
}
