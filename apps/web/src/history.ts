import { diagnostic, matchesHistory } from "./diagnostics";
import { formatTimestamp } from "./time";
import { historyActions } from "./inspect";
import { literal, quote } from "./client";
import { records, type View } from "./shared";
import { button, el, field, grid, input, select } from "./ui";

const sources = ["QUERY_HISTORY", "LOGIN_HISTORY", "GRANTS_TO_ROLES", "GRANTS_TO_USERS"] as const;
const states = ["すべて", "SUCCESS", "FAIL", "CANCELLED", "UNKNOWN"];
type Row = Record<string, unknown>;

export function historySql(audit: boolean, name: string, user: string, day: boolean, exact?: string) {
  const source = sources.find((s) => s === name);
  if (!source) throw new Error("照会先が不正です。");
  // 監視権限のある利用者でも、本人の絞り込みを表関数の RESULT_LIMIT より先に行う。
  const from = audit
    ? "SHIROKUMA.ACCOUNT_USAGE." + source
    : "TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => " +
      literal(user) +
      (exact ? ", QUERY_ID => " + literal(exact) : "") +
      ", RESULT_LIMIT => 100))";
  return (
    "SELECT EVENT_ID, QUERY_ID, OPERATION_ID, USER_NAME, ROLE_NAME, WAREHOUSE_NAME, QUERY_TAG, START_TIME, END_TIME, " +
    "EVENT_TYPE, ROUTE, EXECUTION_STATUS, ERROR_CODE, ERROR_MESSAGE, OBJECT_NAME, GRANTEE_NAME, PRIVILEGE, QUERY_TEXT, BYTES_SCANNED, QUERY_PLAN" +
    (audit ? "" : ", PROFILE") +
    "\nFROM " +
    from +
    "\nWHERE START_TIME >= CURRENT_TIMESTAMP - INTERVAL '" +
    (day ? "1 day" : "7 days") +
    "'\nORDER BY START_TIME DESC LIMIT 100"
  );
}

// 履歴の時刻は端末のローカル時刻で表示する。数値・数字列は epoch として解釈する。
export function stamp(value: unknown) {
  return formatTimestamp(value);
}

function details(v: View, row: Row, audit: boolean) {
  const list = el("dl", "pairs");
  for (const [key, label] of Object.entries({
    query_id: "クエリ ID",
    operation_id: "操作 ID",
    event_id: "イベント ID",
    user_name: "ユーザー",
    role_name: "ロール",
    warehouse_name: "ウェアハウス",
    route: "経路",
    query_tag: "タグ",
    object_name: "対象",
    privilege: "権限",
    grantee_name: "付与先",
    bytes_scanned: "スキャン量 (B)",
    error_code: "エラーコード",
    error_message: "エラー",
  })) {
    if (row[key] != null) list.append(el("dt", "muted", label), el("dd", "mono", String(row[key])));
  }
  return el(
    "div",
    "history-detail",
    el(
      "div",
      "stack",
      el("h2", "", "詳細"),
      list,
      row.query_text != null && el("pre", "sql", String(row.query_text)),
      !audit && historyActions(v, row),
    ),
    (!audit || row.event_type === "QUERY") && diagnostic(row, !audit),
  );
}

export async function historyView(v: View, audit: boolean) {
  const { client, session, root, signal } = v;
  const wh = session.warehouse;
  const source = select([...sources]);
  const period = select(["過去7日間", "過去24時間"]);
  const status = select(states),
    tag = input("タグで絞り込む");
  const warehouse = select(["すべて", ...session.warehouses.map((w) => w.name)]);
  const find = input("SQL・ID・エラー", audit ? "" : (v.params.queryId ?? ""));
  find.type = "search";
  find.classList.add("history-search");
  const filters = el(
    "div",
    "line bar",
    audit && field("照会先", source),
    !audit && field("履歴を検索", find),
    field("期間", period),
    field("状態", status),
    field("ウェアハウス", warehouse),
    field("QUERY_TAG", tag),
  );
  if (!audit && v.params.historyId)
    filters.append(
      el("span", "mono", v.params.historyId),
      button("全履歴に戻る", () => v.go("history")),
    );
  const outputs = el("div", "panel stack");
  let rows: Row[] = [];
  const current = () =>
    historySql(audit, source.value, session.user, period.selectedIndex === 1, audit ? undefined : v.params.historyId);
  const whInfo = records(await client.sql("SHOW WAREHOUSES")).find((row) => row.name === wh);
  const stopped =
    whInfo?.state === "SUSPENDED" && ["false", "no", "n"].includes(String(whInfo.auto_resume).toLowerCase());
  const permissions = session.warehouses.find((w) => w.warehouse_id === session.warehouse_id)?.privileges ?? [];
  let needsStart = stopped;
  const allowed = wh && permissions.includes("USAGE") && (!needsStart || permissions.includes("OPERATE"));
  const sql = el("pre", "sql");
  const action = button(needsStart ? "起動して照会する" : "照会する", () => void query().catch(v.error), "btn pri");
  const info = el("div", "stack history-intro");
  function initial() {
    rows = [];
    info.replaceChildren(
      el("h2", "", audit ? "監査ログを照会" : "自分のクエリを照会"),
      el(
        "p",
        "muted",
        !wh
          ? "上部のメニューでウェアハウスを選択してください。"
          : wh +
              " を使用します。" +
              (needsStart ? "自動起動がオフで停止中です。" : "停止中の場合は起動することがあります。") +
              (!allowed ? " 権限のあるウェアハウスに切り替えてください。" : ""),
      ),
      sql,
      action,
    );
    outputs.replaceChildren(info);
    sql.textContent = current();
    action.disabled = !allowed;
  }
  function render(focusResults = false) {
    const results = rows.filter(
      (r) =>
        (audit || !find.value || matchesHistory(r, find.value)) &&
        (!status.selectedIndex || r.execution_status === status.value) &&
        (!warehouse.selectedIndex || r.warehouse_name === warehouse.value) &&
        (!tag.value ||
          String(r.query_tag ?? "")
            .toLowerCase()
            .includes(tag.value.toLowerCase())),
    );
    const detail = el("aside", "inspector");
    if (results[0]) detail.append(details(v, results[0], audit));
    const table = grid(
      audit ? "監査イベント" : "クエリの一覧",
      ["開始", "状態", "利用者", "種類", "タグ", audit ? "対象" : "SQL"],
      results.map((row, index) => [
        button(
          stamp(row.start_time),
          () => {
            highlight(index);
            detail.replaceChildren(details(v, row, audit));
            detail.tabIndex = -1;
            detail.focus();
          },
          "link",
        ),
        el(
          "span",
          "badge " + (row.execution_status === "SUCCESS" ? "b-green" : "b-amber"),
          String(row.execution_status),
        ),
        String(row.user_name ?? "—"),
        String(row.event_type),
        String(row.query_tag ?? "—"),
        String((audit ? row.object_name : row.query_text) ?? "—").slice(0, 75),
      ]),
    );
    function highlight(index: number) {
      table.querySelector("[aria-current]")?.removeAttribute("aria-current");
      table.querySelectorAll("tbody button")[index]?.setAttribute("aria-current", "true");
    }
    highlight(0);
    const total = el("strong", "", results.length + " 件");
    total.setAttribute("role", "status");
    outputs.replaceChildren(
      el("div", "line", total, el("span", "muted", "照会結果の先頭100件から絞り込み"), action),
      ...(!results.length ? [el("p", "muted", "該当する履歴はありません。検索条件を変更してください。")] : []),
      el("div", results.length === 1 ? "split single-history" : "split", table, results.length > 0 && detail),
    );
    if (focusResults && !signal.aborted) table.focus();
  }
  async function query() {
    const queryText = current();
    const resume = wh && needsStart ? "ALTER WAREHOUSE " + quote(wh) + " RESUME" : "";
    if (resume && !(await v.confirm(resume, "ウェアハウスを起動して照会しますか？", queryText))) return;
    action.disabled = source.disabled = period.disabled = true;
    outputs.replaceChildren(el("p", "muted", "照会中…"));
    try {
      if (resume) {
        await client.sql(resume, { signal });
        needsStart = false;
        action.textContent = "照会する";
      }
      rows = records(await client.sql(queryText, { signal }));
      render(true);
    } catch (e) {
      initial();
      throw e;
    } finally {
      action.disabled = source.disabled = period.disabled = false;
    }
  }
  source.onchange = period.onchange = initial;
  status.onchange =
    warehouse.onchange =
    find.oninput =
    tag.oninput =
      () => {
        if (!info.isConnected && !action.disabled) render();
      };
  root.append(filters, outputs);
  initial();
  if (!audit) {
    const active = el("section", "panel");
    async function refresh() {
      const queries = await client.active();
      active.replaceChildren(
        el(
          "div",
          "line",
          el("h2", "", "実行中のクエリ"),
          button("更新", () => refresh().catch(v.error)),
        ),
      );
      if (queries.length)
        active.append(
          grid(
            "実行中",
            ["クエリ ID", "タグ", "操作"],
            queries.map((q) => [q.query_id, q.query_tag, button("中断", () => void cancel(q.query_id).catch(v.error))]),
          ),
        );
      else active.append(el("p", "hint", "実行中のクエリはありません。"));
    }
    async function cancel(id: string) {
      const command = "SELECT SYSTEM$CANCEL_QUERY(" + literal(id) + ")";
      if (await v.confirm(command, "クエリを中断しますか？")) {
        await client.sql(command, { signal });
        await refresh();
      }
    }
    root.append(active);
    await refresh();
  }
}
