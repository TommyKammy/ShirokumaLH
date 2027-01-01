import { el } from "./ui";

type Row = Record<string, unknown>;

export function matchesHistory(row: Row, term: string) {
  const parts = term.toLowerCase().trim().split(/\s+/);
  const values = ["query_id", "query_text", "operation_id", "error_code", "error_message", "query_tag"].map((key) =>
    String(row[key] ?? "").toLowerCase(),
  );
  return parts.every((part) => values.some((value) => value.includes(part)));
}

function parse(raw: unknown): Row {
  if (typeof raw === "string") {
    try {
      const value = JSON.parse(raw);
      if (value && typeof value === "object") return value;
    } catch {
      /* Old entries can lack a structured profile. */
    }
  }
  return {};
}

const phases = [
  ["preflight_ms", "事前確認"],
  ["queue_ms", "実行枠待ち"],
  ["setup_ms", "起動・準備"],
  ["admission_ms", "最終判定"],
  ["engine_wait_ms", "エンジン応答待ち"],
] as const;

export function timing(raw: unknown) {
  const edge = parse(raw).edge as Row | undefined;
  const cached = edge?.source === "result_cache";
  if (!edge || (!cached && edge.source !== "engine")) return;
  const items = cached ? [["lookup_ms", "照合・再認可"] as const] : phases;
  const data = items.map(([key, label]) => ({ label, ms: edge[key] }));
  if (data.some(({ ms }) => typeof ms !== "number" || !Number.isSafeInteger(ms) || ms < 0)) return;
  return { cached, data: data.map(({ label, ms }) => ({ label, ms: Number(ms) })) };
}

export function elapsedNs(raw: unknown) {
  if (typeof raw !== "number" && !(typeof raw === "string" && /^\d+$/.test(raw))) return;
  const ns = Number(raw);
  return Number.isSafeInteger(ns) && ns >= 0 ? ns : undefined;
}

export function planNodes(raw: unknown) {
  const nodes = parse(raw).nodes;
  if (!Array.isArray(nodes)) return [];
  return nodes.filter(
    (node) => node && typeof node.op === "string" && node.op && Number.isSafeInteger(node.depth) && node.depth >= 0,
  );
}

export function diagnostic(row: Row, includeProfile = true) {
  const box = el("section", "stack diagnostics");
  const t = includeProfile ? timing(row.profile) : undefined;
  if (t) {
    box.append(
      el(
        "div",
        "line",
        el("h3", "", "実行区間"),
        el("span", "badge b-green", t.cached ? "結果キャッシュ命中" : "エンジン実行"),
      ),
    );
    const max = Math.max(1, ...t.data.map((d) => d.ms));
    for (const { label, ms } of t.data) {
      const fill = el("span");
      fill.style.width = (100 * ms) / max + "%";
      box.append(
        el("div", "phase", label, el("div", "rail", fill), el("strong", "", ms.toLocaleString("ja-JP") + " ms")),
      );
    }
    box.append(el("small", "muted", "最長区間を基準に表示。通信・転送を含む応答待ちは CPU 時間と異なります。"));
  } else if (includeProfile) box.append(el("p", "muted", "実行区間・キャッシュ情報なし"));
  const visible = includeProfile ? planNodes(row.profile) : [];
  const nodes = visible.length ? visible : planNodes(row.query_plan);
  if (nodes.length) {
    const list = el("ol", "plan mono");
    for (const node of nodes) {
      const li = el("li", "line", node.op);
      li.style.marginInlineStart = Math.min(10, node.depth) * 10 + "px";
      if (visible.length && Number.isSafeInteger(node.rows) && node.rows >= 0)
        li.append(el("span", "muted", node.rows.toLocaleString("ja-JP") + " 行"));
      list.append(li);
    }
    box.append(el("h3", "", visible.length ? "実行計画と出力行数" : "保存したプラン"), list);
  } else if (includeProfile)
    box.append(
      el(
        "p",
        "muted",
        t?.cached ? "保存結果を再利用したため、新しい実行計画はありません。" : "表示できる保存プランはありません。",
      ),
    );
  return box.childElementCount ? box : false;
}
