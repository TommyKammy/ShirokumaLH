import { menu } from "./access";
import { records, type View } from "./shared";
import { el } from "./ui";
import {
  formatBytes,
  formatTimestamp,
  normalizeQueryId,
  queryIdFromRows,
  timestampMs,
  traceQuerySql,
  warehouseReadiness,
  type Row,
  type WarehouseReadiness,
} from "./overview-model";
import {
  badge,
  card,
  kv,
  linkedAbort,
  page,
} from "./overview-ui";

function timeText(value: unknown) {
  return formatTimestamp(value);
}

function elapsedTime(start: unknown, end: unknown) {
  if (start == null || end == null) return "—";
  const startMs = timestampMs(start);
  const endMs = timestampMs(end);
  if (startMs === null || endMs === null) return "—";
  const ms = endMs - startMs;
  if (ms < 0) return "—";
  if (ms < 1000) return ms.toLocaleString("ja-JP") + " ms";
  return (ms / 1000).toLocaleString("ja-JP", { maximumFractionDigits: 2 }) + " 秒";
}

function statusPresentation(row: Row) {
  const status = String(row.execution_status ?? "").toUpperCase();
  if (status === "SUCCESS") return { label: "成功", tone: "ov-green" };
  if (status === "FAIL") return { label: "失敗", tone: "ov-red" };
  if (status === "CANCELLED") return { label: "中断", tone: "ov-amber" };
  if (status === "UNKNOWN") return { label: "結果不明", tone: "ov-amber" };
  return { label: status || "状態不明", tone: "ov-amber" };
}

export async function trace(v: View) {
  const { client, root, signal, session } = v;
  const { root: pageRoot, surface } = page(
    "クエリ追跡",
    "CLI と MCP のエラーに含まれる query_id から、同じ実行情報を照会します。",
    [badge("本人の履歴・直近7日・ID指定", "ov-blue")],
  );

  const cliCard = card(
    "CLI のエラーから",
    el("pre", "ov-pre", "エラー表示:\n<CODE> (HTTP <状態>) query_id: <UUID>"),
    el("p", "ov-hint", "成功時の JSON 出力にも query_id が含まれます。表示された UUID をそのまま入力してください。"),
  );
  const mcpCard = card(
    "MCP の結果から",
    el("p", "ov-muted", "MCP のエラー結果は code・query_id・summary などを含みます。query_id をそのまま入力してください。"),
    el("p", "ov-hint", "同じ query_id は CLI 起点でも MCP 起点でも同じ履歴に一致します。"),
  );
  const sourceGrid = el("div", "ov-cards ov-trace-grid", cliCard, mcpCard);

  const input = el("input", "ov-input ov-mono");
  input.type = "text";
  input.placeholder = "クエリ ID（UUID）";
  input.spellcheck = false;
  input.autocomplete = "off";
  input.value = v.params.queryId ?? "";
  const runButton = el("button", "ov-btn pri", "追跡");
  runButton.type = "submit";
  runButton.disabled = true;
  const warehouseNote = el("p", "ov-hint", "ウェアハウスの権限を確認しています…");
  const form = el(
    "form",
    "ov-tracebar",
    el("label", "ov-field", el("span", "", "クエリ ID"), input),
    runButton,
    warehouseNote,
  );
  form.noValidate = true;

  const resultHost = el("div", "ov-trace-result");
  resultHost.setAttribute("aria-live", "polite");
  resultHost.append(el("p", "ov-muted", "クエリ ID を入力して「追跡」を押します。"));

  surface.append(sourceGrid, form, resultHost);
  root.replaceChildren(pageRoot);

  let readiness: WarehouseReadiness;
  const wh = session.warehouse;
  if (wh) {
    const warehouses = records(await client.sql("SHOW WAREHOUSES", { signal }));
    if (signal.aborted) return;
    readiness = warehouseReadiness(session, warehouses);
  } else {
    readiness = warehouseReadiness(session, []);
  }

  function updateWarehouseUi() {
    warehouseNote.replaceChildren(readiness.note);
    if (!readiness.allowed && readiness.reason) {
      warehouseNote.textContent = readiness.reason + " " + readiness.note;
    }
    runButton.disabled = !readiness.allowed;
    runButton.textContent = readiness.needsResume ? "起動して追跡" : "追跡";
  }
  updateWarehouseUi();

  let traceSerial = 0;
  let traceController: AbortController | null = null;

  function historyActions() {
    const actions = el("div", "ov-actions");
    actions.append(
      el("button", "ov-btn sm", "クエリ履歴を開く"),
    );
    const historyButton = actions.firstElementChild as HTMLButtonElement;
    historyButton.type = "button";
    historyButton.addEventListener("click", () => v.go("history"));
    if (menu(session).includes("audit")) {
      const audit = el("button", "ov-btn sm", "監査ログを開く");
      audit.type = "button";
      audit.addEventListener("click", () => v.go("audit"));
      actions.append(audit);
    }
    return actions;
  }

  function renderMissing(id: string) {
    resultHost.replaceChildren();
    const body = el(
      "div",
      "ov-card",
      el(
        "div",
        "ov-between",
        el("h2", "", "追跡結果"),
        badge("記録なし", "ov-amber"),
      ),
      el("p", "ov-mono ov-wrap", id),
      el(
        "p",
        "ov-muted",
        "指定したクエリ ID は、本人の直近7日間の履歴に一致しませんでした。実行直後は履歴への反映待ちの可能性があります。",
      ),
      kv([
        ["クエリ ID", el("span", "ov-mono", id)],
        ["照会範囲", "本人のクエリ履歴（直近7日・指定したクエリ ID）"],
      ]),
      el(
        "p",
        "ov-hint",
        "起点が CLI・MCP のどちらでも、同じ query_id を入力して照合できます。権限外の他ユーザーの履歴は表示しません。",
      ),
      historyActions(),
    );
    resultHost.append(body);
  }

  function renderFound(id: string, row: Row) {
    const status = statusPresentation(row);
    const queryText = row.query_text == null ? null : String(row.query_text);
    const rawErrorCode = row.error_code == null ? "" : String(row.error_code).trim();
    const rawErrorMessage = row.error_message == null ? "" : String(row.error_message).trim();
    const errorCode = rawErrorCode || null;
    const errorMessage = rawErrorMessage || null;
    const route = row.route == null ? "—" : String(row.route);
    const statusValue = String(row.execution_status ?? "").toUpperCase();
    const summary =
      errorMessage ??
      (errorCode
        ? "エラーコード: " + errorCode
        : statusValue === "SUCCESS"
          ? "実行履歴に成功として記録されています。"
          : "実行状態: " + (statusValue || "不明"));
    const details = kv([
      ["クエリ ID", el("span", "ov-mono", String(row.query_id ?? id))],
      ["状態", badge(status.label, status.tone)],
      ["実行者", String(row.user_name ?? "—")],
      ["ロール", String(row.role_name ?? "—")],
      ["起点", route],
      ["実行ウェアハウス", row.warehouse_name == null ? "履歴に記録なし" : String(row.warehouse_name)],
      ["タグ", row.query_tag == null ? "—" : String(row.query_tag)],
      ["開始", timeText(row.start_time)],
      ["終了", timeText(row.end_time)],
      ["所要時間", elapsedTime(row.start_time, row.end_time)],
      [
        "スキャン量",
        row.bytes_scanned == null || Number(row.bytes_scanned) < 0
          ? "履歴に記録なし"
          : formatBytes(Number(row.bytes_scanned)),
      ],
      ["操作 ID", row.operation_id == null ? "—" : el("span", "ov-mono", String(row.operation_id))],
      ["エラーコード", errorCode ?? "—"],
      ["エラー", errorMessage ?? "—"],
    ]);
    const timeline = el("ol", "ov-history");
    const startLine = el("li");
    startLine.append(el("time", "", timeText(row.start_time)));
    startLine.append("開始 — 起点 " + route);
    const endLine = el("li");
    endLine.append(el("time", "", timeText(row.end_time)));
    endLine.append("終了 — " + status.label + (errorCode ? "（" + errorCode + "）" : ""));
    timeline.append(startLine, endLine);

    const result = el(
      "div",
      "ov-card",
      el(
        "div",
        "ov-between",
        el("h2", "", "追跡結果"),
        badge(status.label, status.tone),
      ),
      el("p", "ov-muted", summary),
      details,
      queryText !== null ? el("h3", "ov-subhead", "SQL") : null,
      queryText !== null ? el("pre", "ov-pre", queryText) : null,
      el("h3", "ov-subhead", "タイムライン"),
      timeline,
      el(
        "p",
        "ov-hint",
        "タイムラインは履歴の開始・終了時刻です。行数・費用はクエリ履歴の対象外です。必要な場合はワークシートや操作の確認を利用してください。",
      ),
      historyActions(),
    );
    resultHost.replaceChildren(result);
  }

  function showProblem(message: string) {
    const alert = el("p", "ov-danger", message);
    alert.setAttribute("role", "alert");
    resultHost.replaceChildren(alert);
  }

  async function runTrace() {
    const id = normalizeQueryId(input.value);
    if (!id) {
      showProblem("クエリ ID は UUID 形式（8-4-4-4-12 の16進）で入力してください。");
      input.focus();
      return;
    }
    if (!readiness.allowed) {
      showProblem(readiness.reason ?? "ウェアハウスを使用できません。");
      return;
    }
    const serial = ++traceSerial;
    traceController?.abort();
    const linked = linkedAbort(signal);
    traceController = linked.controller;
    const controller = linked.controller;
    runButton.disabled = true;
    input.setAttribute("aria-busy", "true");
    resultHost.setAttribute("aria-busy", "true");
    resultHost.replaceChildren(el("p", "ov-muted", "追跡中…"));
    try {
      const sql = traceQuerySql(session.user ?? "", id);
      if (readiness.needsResume && readiness.resumeSql) {
        const confirmed = await v.confirm(
          readiness.resumeSql,
          "ウェアハウスを起動して追跡しますか？",
          sql,
        );
        if (!confirmed || serial !== traceSerial || controller.signal.aborted) {
          if (serial === traceSerial && !controller.signal.aborted) {
            resultHost.replaceChildren(el("p", "ov-muted", "追跡をキャンセルしました。"));
          }
          return;
        }
        await client.sql(readiness.resumeSql, { signal: controller.signal });
        if (serial !== traceSerial || controller.signal.aborted || signal.aborted) return;
        readiness = {
          ...readiness,
          stopped: false,
          needsResume: false,
          resumeSql: null,
          note: (session.warehouse ?? "") + " を使用します。",
        };
      }
      const rows = records(await client.sql(sql, { signal: controller.signal }));
      if (serial !== traceSerial || controller.signal.aborted || signal.aborted) return;
      const row = queryIdFromRows(rows, id);
      if (row) renderFound(id, row);
      else renderMissing(id);
    } catch (e) {
      if (serial !== traceSerial || controller.signal.aborted || signal.aborted) return;
      showProblem("クエリ履歴を取得できませんでした。時間をおいて再度お試しください。");
      v.error(e);
    } finally {
      linked.dispose();
      if (serial === traceSerial && !signal.aborted) {
        input.removeAttribute("aria-busy");
        resultHost.removeAttribute("aria-busy");
        updateWarehouseUi();
      }
    }
  }

  form.addEventListener("submit", (event) => {
    event.preventDefault();
    void runTrace();
  });
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      void runTrace();
    }
  });

  if (v.params.queryId) {
    const initial = normalizeQueryId(v.params.queryId);
    if (initial) input.value = initial;
  }
}
