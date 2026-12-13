import type { Result } from "../../web/src/client";

function string(value: unknown) {
  return typeof value === "object" && value !== null ? JSON.stringify(value) : String(value);
}

function field(value: unknown) {
  if (value == null) return "";
  const text = string(value);
  return text === "" || /[",\n\r]/.test(text) ? '"' + text.replaceAll('"', '""') + '"' : text;
}

export function csv(result: Result) {
  return [result.columns, ...result.rows].map((row) => row.map(field).join(",") + "\r\n").join("");
}

export function json(result: Result) {
  return { columns: result.columns, rows: result.rows, query_id: result.queryId, operation_id: result.operationId };
}

// 表では制御文字を可視化する。CSV と JSON は値を端末向けに変換しない。
function printable(value: unknown) {
  if (value == null) return "NULL";
  return string(value).replace(/[\p{Cc}\p{Bidi_Control}]/gu, (c) =>
    c === "\n" ? "\\n" : c === "\r" ? "\\r" : c === "\t" ? "\\t" : "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0"),
  );
}

function width(text: string) {
  let n = 0;
  for (const c of text) {
    if (/\p{Mark}/u.test(c)) continue;
    n += /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}\p{Emoji_Presentation}\u3000-\u303f\uff01-\uff60]/u.test(c) ? 2 : 1;
  }
  return n;
}

export function table(result: Result) {
  if (!result.columns.length) return "OK\n";
  const rows = [result.columns, ...result.rows].map((row) => row.map(printable));
  const widths = result.columns.map(() => 0);
  for (const row of rows) row.forEach((cell, i) => (widths[i] = Math.max(widths[i]!, width(cell))));
  const lines = rows.map((row) =>
    row.map((cell, i) => cell + " ".repeat(widths[i]! - width(cell))).join(" | ").trimEnd(),
  );
  lines.splice(1, 0, widths.map((w) => "-".repeat(w)).join("-+-"));
  return lines.join("\n") + "\n";
}
