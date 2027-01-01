import { elapsedNs } from "./diagnostics";
import { ApiError, literal, type Result } from "./client";
import { records, type View } from "./shared";
import { button, el, grid } from "./ui";

export function sqlBlock(sql: string, label = "実行する SQL") {
  const preview = el("pre", "sql", el("code", "", sql));
  preview.tabIndex = 0;
  preview.setAttribute("role", "region");
  preview.setAttribute("aria-label", label);
  return preview;
}

export function modal(v: View, title: string, ...content: HTMLElement[]) {
  const heading = el("h1", "", title);
  heading.id = "inspect-heading";
  const close = el("button", "btn", "閉じる");
  close.autofocus = true;
  const form = el("form", "", close);
  form.method = "dialog";
  const dialog = el("dialog", "inspect-dialog", el("div", "td-heading-row", heading, form), ...content);
  dialog.setAttribute("aria-labelledby", heading.id);
  const dismiss = () => dialog.close();
  v.signal.addEventListener("abort", dismiss, { once: true });
  dialog.onclose = () => {
    v.signal.removeEventListener("abort", dismiss);
    dialog.remove();
  };
  document.body.append(dialog);
  dialog.showModal();
  return dialog;
}

export function warehouseNote(v: View) {
  return v.session.warehouse
    ? v.session.warehouse + " を使用します。停止中の場合は起動することがあります。"
    : "上部のメニューでウェアハウスを選択してください。";
}

export function worksheetLink(v: View, sql: string) {
  return button("ワークシートで開く", () => v.go("worksheet", { sql }));
}

function profile(result: Result) {
  const metric = (value: unknown, unit = "") => (value == null ? "—" : String(value) + unit);
  const nodes = records(result);
  const max = nodes.reduce((n, row) => Math.max(n, elapsedNs(row.elapsed_ns) ?? 0), 1);
  const time = (raw: unknown) => {
    const ns = elapsedNs(raw);
    if (ns === undefined) return "—";
    const bar = el("span");
    bar.style.width = (100 * ns) / max + "%";
    const label =
      ns > 0 && ns < 1000 ? ns + " ns" : (ns / 1e6).toLocaleString("ja-JP", { maximumFractionDigits: 3 }) + " ms";
    return el("div", "operator-time", label, el("div", "rail", bar));
  };
  return grid(
    "演算子ごとの統計",
    ["ID", "親 ID", "演算子", "出力行", "スキャン量", "時間", "スピル"],
    nodes.map((r) => [
      metric(r.operator_id),
      metric(r.parent_id),
      String(r.operator_type),
      metric(r.output_rows),
      metric(r.bytes_scanned, " B"),
      time(r.elapsed_ns),
      metric(r.spill_bytes, " B"),
    ]),
  );
}

export function queryDialog(
  v: View,
  title: string,
  sql: string,
  mode: "data" | "ddl" | "profile",
  check?: () => Promise<unknown>,
) {
  const status = el("p", "muted", "照会中…");
  status.setAttribute("role", "status");
  const output = el("div", "stack");
  const dialog = modal(
    v,
    title,
    el("div", "line", el("span", "badge", v.session.warehouse ?? "未選択"), status),
    sqlBlock(sql, "実行 SQL"),
    output,
  );
  const run = async () => {
    await check?.();
    if (!dialog.open || v.signal.aborted) return;
    const result = await v.client.sql(sql, { signal: v.signal });
    if (!dialog.open || v.signal.aborted) return;
    status.textContent = (mode === "profile" ? "統計照会の ID  " : "クエリ ID  ") + (result.queryId ?? "—");
    if (mode === "ddl") {
      const ddl = result.rows[0]?.[0];
      if (typeof ddl !== "string") throw new Error("DDL を取得できませんでした。");
      output.append(sqlBlock(ddl, "テーブルの DDL"), el("div", "line", worksheetLink(v, ddl)));
      return;
    }
    if (mode === "profile") {
      const target = records(result)[0]?.query_id;
      if (target) output.append(el("p", "mono", "対象クエリ ID　" + String(target)));
      output.append(
        profile(result),
        el(
          "p",
          "hint",
          "時間の棒は最長の演算子が基準です。並列処理のため時間の合計は経過時間と異なります。Iceberg のスキャン量は Arrow バッチのメモリ量です。保護された演算子の詳細は表示されません。測定値がない欄は — で示します。",
        ),
      );
      return;
    }
    // Only render one window of the returned stream, preserving duplicate column names.
    function display(offset: number) {
      const rows = result.rows.slice(offset, offset + 100);
      const back = button("前のページ", () => display(offset - 100));
      const next = button("次のページ", () => display(offset + 100));
      back.disabled = !offset;
      next.disabled = offset + 100 >= result.rows.length;
      const region = grid(
        title,
        result.columns,
        rows.map((row) => row.map((value) => (value == null ? null : String(value)))),
      );
      output.replaceChildren(
        region,
        el(
          "div",
          "line",
          el(
            "span",
            "muted",
            result.rows.length > 100
              ? offset + 1 + "–" + (offset + rows.length) + " / " + result.rows.length + " 行"
              : rows.length + " 行",
          ),
          result.rows.length > 100 && back,
          result.rows.length > 100 && next,
          worksheetLink(v, sql),
        ),
      );
      if (result.rows.length > 100) region.focus();
    }
    display(0);
  };
  void run().catch((e) => {
    if (!dialog.open || v.signal.aborted) return;
    status.textContent = "照会できませんでした";
    const message =
      e instanceof ApiError && e.code === "OBJECT_NOT_FOUND"
        ? "対象が存在しないか、権限が変わったか、保存期間が過ぎています。実行時のウェアハウスとロールも確認してください。"
        : e instanceof ApiError && e.code === "TIME_TRAVEL_DATA_NOT_AVAILABLE"
          ? "この時点のデータは保持されていません。変更一覧を更新してください。"
          : e instanceof Error
            ? e.message
            : "照会に失敗しました。";
    const error = el("p", "note danger", message);
    error.setAttribute("role", "alert");
    output.replaceChildren(error);
  });
}

export function historyActions(v: View, row: Record<string, unknown>) {
  const actions = el("div", "line");
  const text = row.query_text;
  if (typeof text === "string" && text) {
    const queryId = row.query_id;
    if (
      row.execution_status === "SUCCESS" &&
      row.user_name === v.session.user &&
      typeof queryId === "string" &&
      queryId &&
      row.warehouse_name === v.session.warehouse
    ) {
      actions.append(button("ワークシートで開く", () => v.go("worksheet", { sql: text, queryId })));
    } else actions.append(worksheetLink(v, text));
  }
  if (row.execution_status !== "SUCCESS" || typeof row.query_id !== "string" || row.user_name !== v.session.user)
    return actions;
  const id = literal(row.query_id);
  const result = button(
    "結果を開く",
    () => queryDialog(v, "保存した結果", "SELECT * FROM TABLE(RESULT_SCAN(" + id + "))", "data"),
    "btn pri",
  );
  const stats = button("プロファイル", () =>
    queryDialog(
      v,
      "プロファイル（演算子ごと）",
      "SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS(" + id + ")) ORDER BY OPERATOR_ID",
      "profile",
    ),
  );
  const wrongWarehouse = !!row.warehouse_name && row.warehouse_name !== v.session.warehouse;
  result.disabled = wrongWarehouse;
  stats.disabled = wrongWarehouse || !row.query_plan;
  actions.append(result, stats);
  return el(
    "div",
    "stack",
    actions,
    el(
      "p",
      "hint",
      wrongWarehouse
        ? "実行時の " + row.warehouse_name + " に切り替えてください。"
        : "保存結果と統計の閲覧は実行者本人のみ、24時間以内です。閲覧時に再認可します。",
    ),
  );
}
