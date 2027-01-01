import { ApiError, literal, type Result } from "./client";
import { modal } from "./inspect";
import type { View } from "./shared";
import { button, el, grid } from "./ui";

const limit = 200;
const display = (v: unknown) => (v === null ? "NULL" : typeof v === "string" ? JSON.stringify(v) : String(v));

function cell(row: unknown[], column: number) {
  if (column >= row.length) return undefined;
  return row[column] === null ? null : String(row[column]);
}

export function compare(a: Result, b: Result) {
  const changes: string[][] = [];
  let count = 0;
  function diff(pos: string, name: string, before: string, after: string) {
    count++;
    if (changes.length < 100) changes.push([pos, name, before, after]);
  }
  const cols = Math.max(a.columns.length, b.columns.length);
  for (let j = 0; j < cols; j++) {
    if (a.columns[j] !== b.columns[j]) diff("列名", String(j + 1), a.columns[j] ?? "列なし", b.columns[j] ?? "列なし");
  }
  const partial = !!(a.next || b.next || a.rows.length > limit || b.rows.length > limit);
  // An unrequested page is not evidence of a missing row.
  const end = Math.min(
    limit,
    Math.max(a.rows.length, b.rows.length),
    a.next ? a.rows.length : limit,
    b.next ? b.rows.length : limit,
  );
  for (let i = 0; i < end; i++) {
    const x = a.rows[i],
      y = b.rows[i];
    if (!x || !y) {
      diff(String(i + 1), "行", x ? "あり" : "なし", y ? "あり" : "なし");
      continue;
    }
    for (let j = 0; j < cols; j++) {
      if (cell(x, j) !== cell(y, j))
        diff(
          String(i + 1),
          j + 1 + " · " + (b.columns[j] ?? a.columns[j]),
          j < x.length ? display(x[j]) : "列なし",
          j < y.length ? display(y[j]) : "列なし",
        );
    }
  }
  return { changes, count, end, partial };
}

export function compareButton(v: View, id: string, latest: Result, current: () => boolean) {
  const open = button("元の結果と比較", async () => {
    const status = el("strong", "", "保存結果を照会中…");
    status.setAttribute("role", "status");
    const output = el("div", "stack");
    const dialog = modal(
      v,
      "結果の比較",
      el("p", "mono", "元の ID　" + id),
      el("p", "mono", "再実行 ID　" + latest.queryId),
      status,
      output,
    );
    const closed = new AbortController();
    dialog.addEventListener("close", () => closed.abort(), { once: true });
    try {
      const saved = await v.client.sql("SELECT * FROM TABLE(RESULT_SCAN(" + literal(id) + "))", {
        signal: AbortSignal.any([v.signal, closed.signal]),
        expected: v.session,
        pageSize: limit,
      });
      if (!dialog.open || !current()) return;
      const { changes, count, end, partial } = compare(saved, latest);
      status.textContent = (partial ? "部分比較" : "比較") + " · " + end + " 行 · 差分 " + count + " 件";
      output.replaceChildren(
        el(
          "div",
          "stack",
          el(
            "p",
            "muted",
            "列名と表示値を行・列の順に比較します。型は比較しません。順序を揃えるには ORDER BY を指定してください。",
          ),
          partial && el("p", "note", "先頭ページの最大200行のみです。後続行は未比較です。"),
          count > 100 && el("p", "muted", "先頭100件の差分を表示します。"),
          count > 0 && grid("結果の差分", ["位置", "列", "元の結果", "再実行"], changes),
        ),
      );
    } catch (e) {
      if (!dialog.open || !current()) return;
      const message =
        e instanceof ApiError && e.code === "OBJECT_NOT_FOUND"
          ? "保存結果を取得できません。保存期限・ロール・ウェアハウスを確認してください。"
          : e instanceof Error
            ? e.message
            : "保存結果の照会に失敗しました。";
      status.textContent = "保存結果を照会できませんでした。";
      const alert = el("p", "note danger", message);
      alert.setAttribute("role", "alert");
      output.replaceChildren(alert);
    }
  });
  open.title = "比較元のクエリ ID　" + id;
  return open;
}
