import { ApiError } from "./client";
import { el, type Child } from "./ui";
import {
  formatLimitValue,
  formatPercent,
  limitLabel,
  limitRowRatio,
  limitStatus,
  type LimitRow,
} from "./overview-model";

const SVG = "http://www.w3.org/2000/svg";

export function icon(paths: string[], size = 16) {
  const node = document.createElementNS(SVG, "svg");
  node.setAttribute("viewBox", "0 0 24 24");
  node.setAttribute("width", String(size));
  node.setAttribute("height", String(size));
  node.setAttribute("fill", "none");
  node.setAttribute("stroke", "currentColor");
  node.setAttribute("stroke-width", "1.8");
  node.setAttribute("stroke-linecap", "round");
  node.setAttribute("stroke-linejoin", "round");
  node.setAttribute("aria-hidden", "true");
  node.setAttribute("focusable", "false");
  for (const d of paths) {
    const path = document.createElementNS(SVG, "path");
    path.setAttribute("d", d);
    node.append(path);
  }
  return node;
}

export function badge(label: string, tone = "") {
  return el("span", "ov-badge" + (tone ? " " + tone : ""), label);
}

export function kv(items: [string, Child][]) {
  const list = el("dl", "ov-kv");
  for (const [label, value] of items) {
    list.append(el("dt", "", label), el("dd", "", value));
  }
  return list;
}

export function errorText(error: unknown) {
  if (error instanceof ApiError) {
    return error.code + (error.message ? " — " + error.message : "");
  }
  if (error instanceof Error) return error.message;
  return String(error);
}

export function linkedAbort(signal: AbortSignal) {
  const controller = new AbortController();
  const abort = () => controller.abort(signal.reason);
  if (signal.aborted) abort();
  else signal.addEventListener("abort", abort, { once: true });
  return {
    controller,
    dispose: () => signal.removeEventListener("abort", abort),
  };
}

export function controls(...items: Child[]) {
  const row = el("div", "ov-actions", ...items);
  return row;
}

export function page(title: string, subtitle: string, headerActions: Child[] = []) {
  const root = el("div", "ov-page");
  const surface = el("div", "ov-surface");
  const head = el(
    "div",
    "ov-page-head",
    el("div", "", el("p", "ov-page-title", title), el("p", "ov-sub", subtitle)),
    headerActions.length ? el("div", "ov-actions", ...headerActions) : null,
  );
  root.append(surface);
  surface.append(head);
  return { root, surface, head };
}

export function card(title: string, ...content: Child[]) {
  const section = el("section", "ov-card", el("h2", "", title), ...content);
  return section;
}

export function limitsStatusBadge(rows: LimitRow[]) {
  const status = limitStatus(rows);
  if (status === "reached") return badge("上限到達", "ov-red");
  if (status === "within") return badge("上限内", "ov-blue");
  return badge("上限なし", "");
}

export function limitsList(rows: LimitRow[]) {
  if (!rows.length) return el("p", "ov-muted", "SHOW LIMITS の行がありません。");
  const list = el("ul", "ov-cost-list");
  for (const row of rows) {
    const label = limitLabel(row.name);
    const ratio = limitRowRatio(row);
    const percent = formatPercent(ratio);
    const used = formatLimitValue(row.used, row.unit, row.name);
    const limit = row.limit === null ? "上限なし" : "/ 上限 " + formatLimitValue(row.limit, row.unit, row.name);
    const meta = el(
      "div",
      "ov-cost-meta",
      el("span", "ov-cost-label", el("i", "ov-dot " + dotTone(row.name)), label),
      el("b", "", used + (row.limit === null ? "" : " " + limit), ratio !== null ? el("small", "", percent) : null),
    );
    const item = el("li", "ov-cost-row", meta);
    if (row.limit !== null && row.limit > 0 && row.used !== null) {
      const fill = el("span", "ov-cost-fill " + fillTone(row.name));
      fill.style.width = Math.min(100, Math.max(0, (ratio ?? 0) * 100)).toFixed(1) + "%";
      const track = el("div", "ov-cost-track", fill);
      track.setAttribute("role", "img");
      track.setAttribute("aria-label", `${label} ${used}、上限 ${formatLimitValue(row.limit, row.unit, row.name)}（${percent}）`);
      item.append(track);
    }
    list.append(item);
  }
  return list;
}

function dotTone(name: string) {
  if (name === "daily_run_time" || name === "running_instances") return "ov-tone-o";
  if (name === "storage" || name === "quarantined_storage") return "ov-tone-p";
  return "ov-tone-b";
}

function fillTone(name: string) {
  if (name === "daily_run_time" || name === "running_instances") return "ov-fill-o";
  if (name === "storage" || name === "quarantined_storage") return "ov-fill-p";
  return "ov-fill-b";
}
