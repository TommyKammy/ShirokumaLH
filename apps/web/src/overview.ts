import { ApiError } from "./client";
import { menu } from "./access";
import { records, type View } from "./shared";
import { button, el } from "./ui";
import {
  LIMITS_SQL,
  PIPES_SQL,
  TASKS_SQL,
  buildRunTrend,
  canViewLimits,
  formatLimitValue,
  formatPercent,
  formatTimestamp,
  lastStateLabel,
  limitLabel,
  mergeRunCounts,
  nextOperationAction,
  operationSql,
  parseLimits,
  parseOperationRows,
  parseRunCountsResult,
  stateLabel,
  summarizeLimits,
  summarizeOperations,
  taskHistorySql,
  warehouseReadiness,
  type AccountItem,
  type LimitRow,
  type OperationAction,
  type Row,
  type TimestampValue,
} from "./overview-model";
import {
  badge,
  errorText,
  icon,
  kv,
  limitsList,
  limitsStatusBadge,
  linkedAbort,
  page,
} from "./overview-ui";

type LimitsState =
  | { status: "idle" }
  | { status: "loading" }
  | { status: "ready"; rows: LimitRow[] }
  | { status: "forbidden"; message: string }
  | { status: "error"; message: string };

type HistoryState =
  | { key: string | null; status: "idle"; rows: Row[]; message: null }
  | { key: string; status: "loading"; rows: Row[]; message: null }
  | { key: string; status: "ready"; rows: Row[]; message: null }
  | { key: string; status: "error"; rows: Row[]; message: string };

type RunCountsState =
  | { status: "loading" }
  | { status: "ready"; counts: Map<string, number> }
  | { status: "error"; message: string };

function timeText(value: TimestampValue) {
  return formatTimestamp(value);
}

const SVG_NS = "http://www.w3.org/2000/svg";

function svgNode(name: string, attributes: Record<string, string | number> = {}) {
  const node = document.createElementNS(SVG_NS, name);
  for (const [key, value] of Object.entries(attributes)) {
    node.setAttribute(key, String(value));
  }
  return node;
}

function smoothPath(points: [number, number][]) {
  if (!points.length) return "";
  let path = `M${points[0]![0].toFixed(2)} ${points[0]![1].toFixed(2)}`;
  for (let index = 0; index < points.length - 1; index++) {
    const p0 = points[Math.max(0, index - 1)]!;
    const p1 = points[index]!;
    const p2 = points[index + 1]!;
    const p3 = points[Math.min(points.length - 1, index + 2)]!;
    const c1x = p1[0] + (p2[0] - p0[0]) / 6;
    const c1y = p1[1] + (p2[1] - p0[1]) / 6;
    const c2x = p2[0] - (p3[0] - p1[0]) / 6;
    const c2y = p2[1] - (p3[1] - p1[1]) / 6;
    path += ` C${c1x.toFixed(2)} ${c1y.toFixed(2)}, ${c2x.toFixed(2)} ${c2y.toFixed(2)}, ${p2[0].toFixed(2)} ${p2[1].toFixed(2)}`;
  }
  return path;
}

function niceStep(raw: number) {
  if (!Number.isFinite(raw) || raw <= 1) return 1;
  const power = 10 ** Math.floor(Math.log10(raw));
  const normalized = raw / power;
  const step = normalized <= 1 ? 1 : normalized <= 2 ? 2 : normalized <= 5 ? 5 : 10;
  return step * power;
}

const trendX = (index: number, count: number) => 3 + (index * 94) / Math.max(1, count - 1);
const trendY = (value: number, max: number) => 96 - (value / max) * 92;

function fillTicks(container: HTMLElement, ratio: number, tone: string) {
  const count = Math.max(0, Math.min(48, Math.round(Math.max(0, Math.min(1, ratio)) * 48)));
  Array.from(container.children).forEach((child, index) => {
    child.className = index < count ? tone : "";
  });
}

function makeTicks() {
  const ticks = el("div", "ov-ticks");
  ticks.setAttribute("aria-hidden", "true");
  for (let index = 0; index < 48; index++) ticks.append(el("span"));
  return ticks;
}

function limitKpiText(state: LimitsState, session: View["session"]) {
  if (state.status === "forbidden") {
    return {
      value: "—",
      note: session.available_roles.includes("ACCOUNTADMIN")
        ? "上部のロール選択で ACCOUNTADMIN に切り替えると表示"
        : "ACCOUNTADMIN ロールが必要",
      ratio: 0,
    };
  }
  if (state.status === "error") {
    return { value: "—", note: "費用上限・使用量を取得できませんでした", ratio: 0 };
  }
  if (state.status === "ready") {
    const summary = summarizeLimits(state.rows);
    if (!summary.primary) {
      return { value: "上限なし", note: "上限が設定された費用項目はありません", ratio: 0 };
    }
    return {
      value: formatPercent(summary.primary.ratio),
      note:
        limitLabel(summary.primary.row.name) +
        " " +
        formatLimitValue(summary.primary.row.used, summary.primary.row.unit, summary.primary.row.name) +
        " ／ 上限 " +
        formatLimitValue(summary.primary.row.limit, summary.primary.row.unit, summary.primary.row.name),
      ratio: Math.min(1, summary.primary.ratio),
    };
  }
  return { value: "…", note: "費用上限・使用量を確認中", ratio: 0 };
}

export async function overview(v: View) {
  const { client, root, signal } = v;
  let listGeneration = 0;
  let limitsGeneration = 0;
  let historyGeneration = 0;
  let listController: AbortController | null = null;
  let limitsController: AbortController | null = null;
  let historyController: AbortController | null = null;
  let tasks: AccountItem[] = [];
  let pipes: AccountItem[] = [];
  let errors: { TASK: string | null; PIPE: string | null } = { TASK: null, PIPE: null };
  let selectedKey: string | null = null;
  let loading = false;
  let refreshing = false;
  let actionBusy = false;
  let historyLoading = false;
  let runCountsState: RunCountsState = { status: "loading" };
  let chartAbort: AbortController | null = null;
  signal.addEventListener("abort", () => chartAbort?.abort(), { once: true });
  let limitsState: LimitsState = canViewLimits(v.session)
    ? { status: "loading" }
    : { status: "forbidden", message: "費用上限と使用量は ACCOUNTADMIN の有効なロールでのみ表示できます。" };
  let historyState: HistoryState = { key: null, status: "idle", rows: [], message: null };

  const allItems = () => [...tasks, ...pipes];
  const selected = () => allItems().find((item) => item.key === selectedKey) ?? null;
  const historyKey = (item: AccountItem) =>
    item.kind === "TASK" ? item.key + ":" + (item.taskId ?? "") : item.key;

  const refreshButton = button(
    "更新",
    () => {
      void refresh().catch((e) => {
        if (!signal.aborted) v.error(e);
      });
    },
    "ov-btn",
  );
  const jumpButton = button(
    "一覧へ",
    () => {
      listSection.scrollIntoView?.({
        behavior: window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ? "auto" : "smooth",
        block: "start",
      });
      tableRegion.focus({ preventScroll: true });
    },
    "ov-btn pri",
  );
  jumpButton.append(icon(["M12 4v15M5.5 12.5 12 19l6.5-6.5"]));

  const { root: pageRoot, surface } = page(
    "運用概要",
    "Task・Pipe の稼働状況、実行件数、費用上限の実測値をメタデータから確認できます。",
    [refreshButton, jumpButton],
  );

  const feedback = el("div", "ov-feedback");
  feedback.hidden = true;
  feedback.setAttribute("role", "status");

  const kpiGrid = el("div", "ov-kpis");
  kpiGrid.setAttribute("role", "group");
  kpiGrid.setAttribute("aria-label", "運用サマリー");

  function kpiCard(
    title: string,
    iconPaths: string[],
    tone: string,
    small = false,
  ) {
    const value = el("strong", "ov-kpi-num" + (small ? " sm" : ""), "…");
    const ticks = makeTicks();
    const note = el("p", "ov-kpi-note", "—");
    const article = el(
      "article",
      "ov-kpi",
      el("div", "ov-kpi-top", icon(iconPaths), el("span", "", title)),
      el("div", "ov-kpi-vbox", value),
      ticks,
      note,
    );
    ticks.dataset.tone = tone;
    kpiGrid.append(article);
    return { value, ticks, note, tone };
  }

  const kpiRun = kpiCard("稼働中", ["M3 12h4l2.5-7 4 14 2.5-7h5"], "o");
  const kpiStop = kpiCard("停止中", ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z", "M10 9v6M14 9v6"], "b");
  const kpiSuccess = kpiCard(
    "最終成功",
    ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z", "m8.5 12.2 2.4 2.4 4.6-5"],
    "g",
    true,
  );
  const kpiCost = kpiCard(
    "費用消化率",
    ["M5 19v-6M11 19V7M17 19v-9", "M3 19h18"],
    "p",
  );

  const chartPanel = el("section", "ov-panel");
  const chartTitle = el("h2", "ov-panel-title", "実行件数推移");
  const chartHeadingId = "ov-trend-title";
  chartTitle.id = chartHeadingId;
  chartPanel.setAttribute("aria-labelledby", chartHeadingId);
  const chartHost = el("div", "ov-chart-host");
  chartPanel.append(
    el(
      "div",
      "ov-panel-head",
      el(
        "div",
        "",
        chartTitle,
        el("p", "ov-panel-sub", "直近14日・前14日間との比較（Task / Pipe・UTC 予定日）"),
      ),
      el(
        "div",
        "ov-legend",
        el("span", "", el("i", "ov-lg-line"), "直近14日"),
        el("span", "", el("i", "ov-lg-line prev"), "前14日間"),
      ),
    ),
    chartHost,
  );

  const costPanel = el("section", "ov-panel ov-cost-panel");
  const costTitleId = "ov-cost-title";
  const costTitle = el("h2", "ov-panel-title", "費用上限と使用量");
  costTitle.id = costTitleId;
  costPanel.setAttribute("aria-labelledby", costTitleId);
  const costBadge = el("span");
  const costBody = el("div", "ov-cost-body");
  const costFoot = el(
    "div",
    "ov-cost-foot",
    el("span", "", "出典: SHOW LIMITS（上限・使用量）"),
    el("span", "", "請求額ではありません"),
  );
  costPanel.append(
    el(
      "div",
      "ov-panel-head",
      el(
        "div",
        "",
        costTitle,
        el("p", "ov-panel-sub", "SHOW LIMITS の実測値。金額の請求内訳は請求管理で確認してください。"),
      ),
      costBadge,
    ),
    costBody,
    costFoot,
  );

  const dash = el("div", "ov-dash", chartPanel, costPanel);

  const listTitleId = "ov-list-title";
  const listSection = el("section", "ov-list-section");
  listSection.id = "listSection";
  listSection.setAttribute("aria-labelledby", listTitleId);
  const listCount = el("span", "ov-hint", "");
  const listHead = el(
    "div",
    "ov-list-head",
    el("div", "", el("h2", "", "Task・Pipe 一覧"), listCount),
    el("span", "ov-hint", "行を選ぶと右に詳細と履歴を表示"),
  );
  const listTitle = listHead.querySelector("h2");
  if (listTitle) listTitle.id = listTitleId;

  function headCell(label: string) {
    const cell = el("th", "", label);
    cell.scope = "col";
    return cell;
  }

  const tableBody = el("tbody");
  const table = el(
    "table",
    "ov-tbl",
    el(
      "thead",
      "",
      el(
        "tr",
        "",
        headCell("種別・名前"),
        headCell("複製元 → 複製先"),
        headCell("状態"),
        headCell("次回予定"),
        headCell("最終結果"),
      ),
    ),
    tableBody,
  );
  table.setAttribute("aria-label", "Task・Pipe 一覧");
  const tableRegion = el("div", "ov-scroll", table);
  tableRegion.tabIndex = 0;
  tableRegion.setAttribute("role", "region");
  tableRegion.setAttribute("aria-label", "Task・Pipe一覧");
  tableBody.addEventListener("click", (event) => {
    const row = (event.target as HTMLElement | null)?.closest<HTMLTableRowElement>("tr[data-key]");
    if (row?.dataset.key) selectItem(row.dataset.key);
  });

  const inspector = el("aside", "ov-inspector");
  inspector.setAttribute("aria-label", "選択項目の詳細");
  const split = el("div", "ov-split", el("div", "ov-grow", tableRegion), inspector);
  listSection.append(
    listHead,
    split,
    el(
      "p",
      "ov-hint",
      "Task・Pipe の一覧・詳細はメタデータから表示しており、閲覧だけではウェアハウスを起動しません。Task の実行履歴は照会ボタンを押した場合だけウェアハウスを使用します。",
    ),
  );

  surface.append(feedback, kpiGrid, dash, listSection);
  root.replaceChildren(pageRoot);

  function clearHistory() {
    historyGeneration++;
    historyController?.abort();
    historyController = null;
    historyLoading = false;
    historyState = { key: null, status: "idle", rows: [], message: null };
  }

  function selectItem(key: string) {
    if (key === selectedKey) return;
    if (!allItems().some((item) => item.key === key)) return;
    selectedKey = key;
    clearHistory();
    renderTable();
    renderInspector();
  }

  function renderFeedback() {
    const messages: string[] = [];
    if (errors.TASK) {
      messages.push(
        "Task 一覧の取得に失敗しました: " + errors.TASK + (tasks.length ? "（前回の取得結果を表示しています）" : ""),
      );
    }
    if (errors.PIPE) {
      messages.push(
        "Pipe 一覧の取得に失敗しました: " + errors.PIPE + (pipes.length ? "（前回の取得結果を表示しています）" : ""),
      );
    }
    feedback.hidden = messages.length === 0;
    feedback.replaceChildren(...messages.map((message) => el("p", "", message)));
  }

  function renderKpis() {
    const list = allItems();
    const summary = summarizeOperations(list);
    const total = summary.total;
    const waiting = loading && total === 0;
    const unavailable = Boolean(errors.TASK || errors.PIPE);
    const missingAll = unavailable && total === 0;
    kpiRun.value.textContent = waiting ? "…" : missingAll ? "—" : summary.running + " 件";
    kpiStop.value.textContent = waiting ? "…" : missingAll ? "—" : summary.stopped + " 件";
    kpiRun.note.textContent = waiting
      ? "一覧を取得中"
      : total
        ? `取得できた ${total} 件中 ${summary.running} 件が稼働` + (unavailable ? "（一部取得失敗）" : "")
        : missingAll
          ? "Task・Pipe 一覧を取得できません"
          : "Task・Pipe はありません";
    kpiStop.note.textContent = waiting
      ? "一覧を取得中"
      : total
        ? "停止中の項目（次回予定なし）" + (unavailable ? "（一部取得失敗）" : "")
        : missingAll
          ? "Task・Pipe 一覧を取得できません"
          : "停止中の項目はありません";
    fillTicks(kpiRun.ticks, total ? summary.running / total : 0, "o");
    fillTicks(kpiStop.ticks, total ? summary.stopped / total : 0, "b");

    kpiSuccess.value.textContent = waiting
      ? "…"
      : missingAll
        ? "—"
        : summary.latestSuccessTime !== null
          ? timeText(summary.latestSuccessTime)
          : "—";
    const stateParts = [`成功 ${summary.success} 件`, `失敗 ${summary.failed} 件`];
    if (summary.skipped) stateParts.push(`スキップ ${summary.skipped} 件`);
    if (summary.other) stateParts.push(`その他 ${summary.other} 件`);
    kpiSuccess.note.textContent = waiting
      ? "一覧を取得中"
      : total
        ? summary.success > 0
          ? `最終結果が成功の項目中の最新予定時刻（${stateParts.join("・")}）` +
            (summary.latestSuccessTime === null ? "・予定時刻なし" : "") +
            (unavailable ? "（一部取得失敗）" : "")
          : `最終結果が成功の項目はありません（${stateParts.join("・")}）` +
            (unavailable ? "（一部取得失敗）" : "")
        : missingAll
          ? "Task・Pipe 一覧を取得できません"
          : "最終実行の記録はありません";
    fillTicks(
      kpiSuccess.ticks,
      total
        ? summary.success + summary.failed + summary.skipped + summary.other > 0
          ? summary.success / (summary.success + summary.failed + summary.skipped + summary.other)
          : 0
        : 0,
      "g",
    );

    const cost = limitKpiText(limitsState, v.session);
    kpiCost.value.textContent = cost.value;
    kpiCost.note.textContent = cost.note;
    fillTicks(kpiCost.ticks, cost.ratio, "p");
  }

  function renderCost() {
    costBody.replaceChildren();
    costBadge.replaceChildren();
    if (limitsState.status === "forbidden") {
      costBadge.append(badge("取得不可", ""));
      costBody.append(el("p", "ov-muted", limitsState.message));
      if (v.session.available_roles.includes("ACCOUNTADMIN")) {
        costBody.append(el("p", "ov-hint", "上部のロール選択で ACCOUNTADMIN に切り替えると費用上限と使用量を表示できます。"));
      } else if (menu(v.session).includes("roles")) {
        costBody.append(
          el(
            "div",
            "ov-actions",
            button("ロールとユーザーを開く", () => v.go("roles"), "ov-btn sm"),
          ),
        );
      }
      return;
    }
    if (limitsState.status === "error") {
      costBadge.append(badge("取得失敗", "ov-red"));
      costBody.append(el("p", "ov-danger", limitsState.message));
      return;
    }
    if (limitsState.status === "loading" || limitsState.status === "idle") {
      costBadge.append(badge("確認中", ""));
      costBody.append(el("p", "ov-muted", "費用上限と使用量を読み込んでいます…"));
      return;
    }
    const rows = limitsState.rows;
    costBadge.append(limitsStatusBadge(rows));
    costBody.append(limitsList(rows));
  }

  function renderTable() {
    tableBody.replaceChildren();
    const list = allItems();
    tableRegion.setAttribute("aria-busy", String(loading));
    listCount.textContent = list.length ? `全 ${list.length} 件` : "";
    if (!list.length) {
      const message = loading
        ? "Task・Pipe を読み込んでいます…"
        : errors.TASK || errors.PIPE
          ? "取得できた Task・Pipe はありません。上部のエラーを確認してください。"
          : "Task・Pipe は登録されていません。";
      tableBody.append(
        el("tr", "", el("td", "ov-empty", message)),
      );
      const cell = tableBody.querySelector("td");
      if (cell) cell.colSpan = 5;
      return;
    }
    for (const item of list) {
      const row = el("tr");
      row.dataset.key = item.key;
      row.setAttribute("aria-selected", String(item.key === selectedKey));
      const nameButton = button(item.displayName, () => selectItem(item.key), "ov-linkbtn");
      nameButton.prepend(badge(item.kind === "TASK" ? "Task" : "Pipe", item.kind === "TASK" ? "ov-blue" : "ov-green"));
      const nextText = item.started
        ? item.nextScheduledTime !== null
          ? timeText(item.nextScheduledTime) + (item.kind === "PIPE" ? " 以降に確認" : "")
          : "予定なし"
        : item.suspended
          ? "なし（停止中）"
          : item.nextScheduledTime !== null
            ? timeText(item.nextScheduledTime)
            : "予定なし";
      const resultCell = el("td");
      if (item.lastState || item.lastScheduledTime !== null || item.lastErrorCode) {
        resultCell.append(
          badge(
            lastStateLabel(item.lastState),
            item.lastState === "SUCCEEDED" || item.lastState === "SUCCESS"
              ? "ov-green"
              : item.lastState === "FAILED" || item.lastState === "FAIL"
                ? "ov-red"
                : "ov-amber",
          ),
          el("span", "ov-hint", " " + timeText(item.lastScheduledTime)),
        );
        if (item.lastErrorCode) resultCell.append(el("div", "ov-hint", item.lastErrorCode));
      } else {
        resultCell.append(el("span", "ov-muted", "記録なし"));
      }
      const route = el(
        "div",
        "ov-route",
        el("span", "ov-node", el("b", "", "元"), item.cloneSource ?? "なし"),
        el("span", "", "→"),
        el("span", "ov-node dest", el("b", "", "先"), item.displayName),
      );
      row.append(
        el(
          "td",
          "",
          nameButton,
          el("div", "ov-hint", "担当 " + (item.owner ?? "—")),
        ),
        el("td", "", route),
        el(
          "td",
          "",
          badge(stateLabel(item.state), item.started ? "ov-blue" : item.suspended ? "ov-amber" : ""),
        ),
        el("td", "ov-mono", nextText),
        resultCell,
      );
      tableBody.append(row);
    }
  }

  function renderInspector() {
    inspector.replaceChildren();
    const item = selected();
    if (!item) {
      inspector.append(
        el("h3", "", "詳細"),
        el("p", "ov-muted", loading ? "Task・Pipe を読み込んでいます…" : "表示できる Task・Pipe がありません。"),
      );
      return;
    }
    const kind = item.kind === "TASK" ? "Task" : "Pipe";
    const action = nextOperationAction(item);
    const stateTone = item.started ? "ov-blue" : item.suspended ? "ov-amber" : "";
    const pipeStarted = item.kind === "PIPE" && item.started;
    const nextLabel = pipeStarted ? "次回確認の目安" : "次回予定";
    const nextValue = pipeStarted
      ? item.nextScheduledTime !== null
        ? el(
            "span",
            "",
            timeText(item.nextScheduledTime),
            el(
              "div",
              "ov-hint",
              "この時刻以降に新着を確認します。新着がないと過去の時刻のままになることがあります。",
            ),
          )
        : "予定なし"
      : item.started
        ? item.nextScheduledTime !== null
          ? timeText(item.nextScheduledTime)
          : "予定なし"
        : item.suspended
          ? "なし（停止中）"
          : timeText(item.nextScheduledTime);
    inspector.append(
      el("h3", "", kind + " 詳細"),
      el(
        "div",
        "ov-between",
        el("strong", "ov-mono ov-wrap", item.displayName),
        badge(stateLabel(item.state), stateTone),
      ),
      kv([
        ["複製元", item.cloneSource ?? "なし"],
        ["複製先", el("span", "ov-mono", item.displayName)],
        ["所有者", item.owner ?? "—"],
        [nextLabel, nextValue],
        [
          "最終結果",
          item.lastState || item.lastScheduledTime !== null || item.lastErrorCode
            ? el(
                "span",
                "",
                badge(
                  lastStateLabel(item.lastState),
                  item.lastState === "SUCCEEDED" || item.lastState === "SUCCESS"
                    ? "ov-green"
                    : item.lastState === "FAILED" || item.lastState === "FAIL"
                      ? "ov-red"
                      : "ov-amber",
                ),
                " " + timeText(item.lastScheduledTime),
                item.lastErrorCode ? el("div", "ov-hint", "エラーコード: " + item.lastErrorCode) : null,
              )
            : "最終実行の記録はありません",
        ],
        ["実行ウェアハウス", "この一覧では表示していません。実行時のウェアハウスはクエリ履歴で確認できます。"],
        [
          "操作権限",
          item.canOperate ? "あり（can_operate = true）" : "なし（can_operate = false）",
        ],
      ]),
    );

    const actionRow = el("div", "ov-actions");
    if (action) {
      const label = action === "SUSPEND" ? "停止する" : "再開する";
      const actionButton = button(
        label,
        () => {
          void toggleItem(item, action).catch((e) => {
            if (!signal.aborted) v.error(e);
          });
        },
        "ov-btn " + (action === "SUSPEND" ? "danger" : "pri"),
      );
      actionButton.disabled = !item.canOperate || actionBusy || loading || refreshing;
      actionRow.append(
        actionButton,
        el(
          "span",
          "ov-hint",
          !item.canOperate
            ? "この項目を操作する権限がありません（閲覧のみ）。"
            : action === "SUSPEND"
              ? "停止すると次回予定を解除します。"
              : "再開すると次回予定を再設定します。",
        ),
      );
    } else {
      actionRow.append(el("span", "ov-hint", "状態を確認できないため停止・再開できません。"));
    }
    inspector.append(actionRow, el("hr", "ov-sep"));

    const historyBlock = el("div", "ov-history-block");
    historyBlock.append(el("h3", "", "履歴"));
    const lastItem = el("ol", "ov-history");
    const lastEntry = el("li");
    lastEntry.append(el("time", "", timeText(item.lastScheduledTime)));
    lastEntry.append(
      "最終実行: " +
        lastStateLabel(item.lastState) +
        (item.lastErrorCode ? " — " + item.lastErrorCode : ""),
    );
    lastItem.append(lastEntry);
    historyBlock.append(lastItem);

    const historyLinks = el("div", "ov-actions");
    historyLinks.append(button("クエリ履歴を開く", () => v.go("history"), "ov-btn sm"));
    if (menu(v.session).includes("audit")) {
      historyLinks.append(button("監査ログを開く", () => v.go("audit"), "ov-btn sm"));
    }
    historyBlock.append(historyLinks);

    if (item.kind === "TASK") {
      historyBlock.append(
        el(
          "p",
          "ov-hint",
          "Task の実行履歴は、選択中のウェアハウスを使って照会します。照会ボタンを押すまでウェアハウスは起動しません。",
        ),
      );
      const state = historyState.key === historyKey(item) ? historyState : null;
      if (state?.status === "ready") {
        const rows = state.rows;
        if (rows.length) {
          const historyTable = el(
            "table",
            "ov-tbl ov-history-tbl",
            el(
              "thead",
              "",
              el(
                "tr",
                "",
                headCell("予定時刻"),
                headCell("状態"),
                headCell("エラーコード"),
                headCell("実行 ID"),
              ),
            ),
            el(
              "tbody",
              "",
              ...rows.map((entry) =>
                el(
                  "tr",
                  "",
                  el("td", "ov-mono", timeText(entry.scheduled_time as TimestampValue)),
                  el("td", "", String(entry.state ?? "—")),
                  el("td", "ov-mono", entry.error_code == null ? "—" : String(entry.error_code)),
                  el("td", "ov-mono", String(entry.run_id ?? "—")),
                ),
              ),
            ),
          );
          const region = el("div", "ov-scroll ov-history-scroll", historyTable);
          region.tabIndex = 0;
          region.setAttribute("role", "region");
          region.setAttribute("aria-label", "Task の実行履歴");
          historyTable.setAttribute("aria-label", "Task の実行履歴");
          historyBlock.append(region);
        } else {
          historyBlock.append(el("p", "ov-muted", "一致する実行履歴はありません。"));
        }
        historyBlock.append(
          button(
            "Task 実行履歴を再照会",
            () => {
              void loadTaskHistory(item).catch((e) => {
                if (!signal.aborted) v.error(e);
              });
            },
            "ov-btn sm",
          ),
        );
      } else if (state?.status === "error") {
        historyBlock.append(el("p", "ov-danger", state.message));
        historyBlock.append(
          button(
            "Task 実行履歴を再照会",
            () => {
              void loadTaskHistory(item).catch((e) => {
                if (!signal.aborted) v.error(e);
              });
            },
            "ov-btn sm",
          ),
        );
      } else {
        const historyButton = button(
          state?.status === "loading" ? "実行履歴を照会中…" : "Task 実行履歴を照会",
          () => {
            void loadTaskHistory(item).catch((e) => {
              if (!signal.aborted) v.error(e);
            });
          },
          "ov-btn sm",
        );
        historyButton.disabled = state?.status === "loading" || actionBusy || loading || refreshing;
        historyBlock.append(historyButton);
      }
    } else {
      historyBlock.append(
        el(
          "p",
          "ov-hint",
          "Pipe の最終実行は一覧の「最終結果」に表示しています。過去の実行はクエリ履歴または監査ログで確認してください。",
        ),
      );
    }
    inspector.append(historyBlock);
  }

  function renderControls() {
    refreshButton.disabled = refreshing || actionBusy;
    refreshButton.textContent = refreshing ? "更新中…" : "更新";
    jumpButton.disabled = !allItems().length;
  }

  function renderChart() {
    chartAbort?.abort();
    const abort = new AbortController();
    chartAbort = abort;
    chartHost.replaceChildren();
    if (runCountsState.status === "loading") {
      chartHost.append(
        el(
          "div",
          "ov-chart-empty",
          el("p", "", el("strong", "", "実行件数を集計しています…")),
          el("p", "ov-hint", "Task・Pipe の一覧から UTC 予定日ごとの実行件数を読み込んでいます。"),
        ),
      );
      return;
    }
    if (runCountsState.status === "error") {
      const box = el(
        "div",
        "ov-chart-empty ov-chart-error",
        el("p", "", el("strong", "", "実行件数推移を表示できません")),
        el("p", "ov-muted", runCountsState.message),
        el(
          "p",
          "ov-hint",
          "Task・Pipe 両方の実行件数がそろって取得できた場合だけ集計します。取得できなかった値を件数なしとして扱ったり、一部だけで集計したりすることはありません。",
        ),
      );
      box.append(
        el(
          "div",
          "ov-actions",
          button(
            "実行件数を再取得",
            () => {
              void refresh().catch((e) => {
                if (!signal.aborted) v.error(e);
              });
            },
            "ov-btn sm",
          ),
        ),
      );
      chartHost.append(box);
      return;
    }
    const trend = buildRunTrend(runCountsState.counts);
    const step = niceStep(trend.max / 4);
    const yMax = step * 4;
    const ticks = [4, 3, 2, 1, 0].map((multiple) => multiple * step);
    const chart = el("div", "ov-chart");
    chart.setAttribute("role", "group");
    chart.setAttribute(
      "aria-label",
      `実行件数推移。Task・Pipe の UTC 予定日ごとの保持中かつ可視の実行件数。今日（UTC）${trend.todayUtc} を含む直近14日と前14日間の比較。各日の点をホバーまたはフォーカスで詳細を表示`,
    );
    const body = el("div", "ov-chart-body");
    const yAxis = el("div", "ov-y-axis");
    yAxis.setAttribute("aria-hidden", "true");
    for (const tick of ticks) {
      const label = el(
        "span",
        "",
        Number.isInteger(tick)
          ? tick.toLocaleString("ja-JP")
          : tick.toLocaleString("ja-JP", { maximumFractionDigits: 1 }),
      );
      label.style.top = trendY(tick, yMax).toFixed(2) + "%";
      yAxis.append(label);
    }
    const plot = el("div", "ov-plot");
    const svg = svgNode("svg", {
      class: "ov-plot-svg",
      viewBox: "0 0 100 100",
      preserveAspectRatio: "none",
      "aria-hidden": "true",
    });
    const defs = svgNode("defs");
    const gradient = svgNode("linearGradient", {
      id: "ovTrendFill",
      x1: "0",
      y1: "0",
      x2: "0",
      y2: "1",
    });
    gradient.append(
      svgNode("stop", { offset: "0", "stop-color": "#fc4b23", "stop-opacity": ".22" }),
      svgNode("stop", { offset: ".65", "stop-color": "#fc4b23", "stop-opacity": ".06" }),
      svgNode("stop", { offset: "1", "stop-color": "#fc4b23", "stop-opacity": "0" }),
    );
    defs.append(gradient);
    svg.append(defs);
    const grid = svgNode("g");
    for (const tick of ticks) {
      const y = trendY(tick, yMax).toFixed(2);
      grid.append(
        svgNode("line", {
          x1: "0",
          y1: y,
          x2: "100",
          y2: y,
          class: "ov-grid-line" + (tick === 0 ? " ov-grid-base" : ""),
          "vector-effect": "non-scaling-stroke",
        }),
      );
    }
    svg.append(grid);
    const xAt = (index: number) => trendX(index, trend.days.length);
    const nowPoints = trend.days.map(
      (day, index) => [xAt(index), trendY(day.current, yMax)] as [number, number],
    );
    const previousPoints = trend.days.map(
      (day, index) => [xAt(index), trendY(day.previous, yMax)] as [number, number],
    );
    if (nowPoints.length) {
      const first = nowPoints[0]!;
      const last = nowPoints[nowPoints.length - 1]!;
      svg.append(
        svgNode("path", {
          fill: "url(#ovTrendFill)",
          d: `${smoothPath(nowPoints)} L${last[0].toFixed(2)} 96 L${first[0].toFixed(2)} 96 Z`,
        }),
        svgNode("path", { class: "ov-line-prev", d: smoothPath(previousPoints) }),
        svgNode("path", { class: "ov-line-now", d: smoothPath(nowPoints) }),
      );
    }
    const guide = el("div", "ov-guide");
    guide.hidden = true;
    const pointsHost = el("div", "ov-pts");
    const tip = el("div", "ov-tip");
    tip.hidden = true;
    tip.setAttribute("role", "status");
    tip.setAttribute("aria-live", "polite");
    const pointButtons: HTMLButtonElement[] = [];
    trend.days.forEach((day, index) => {
      const point = el("button", "ov-pt");
      point.type = "button";
      point.dataset.i = String(index);
      point.dataset.index = String(index);
      point.style.left = xAt(index).toFixed(2) + "%";
      point.style.top = trendY(day.current, yMax).toFixed(2) + "%";
      const diff = day.diff > 0 ? "+" + day.diff : String(day.diff);
      point.setAttribute(
        "aria-label",
        `${day.date}（UTC）実行件数 ${day.current} 件、前14日間 ${day.previousDate}（UTC） ${day.previous} 件（差 ${diff} 件）`,
      );
      pointsHost.append(point);
      pointButtons.push(point);
    });
    const xAxis = el("div", "ov-x-axis");
    xAxis.setAttribute("aria-hidden", "true");
    const labelIndexes = Array.from(new Set([0, 3, 6, 9, trend.days.length - 1])).filter(
      (index) => index >= 0 && index < trend.days.length,
    );
    for (const index of labelIndexes) {
      const day = trend.days[index]!;
      const label = el("span", "", day.label);
      label.style.left = xAt(index).toFixed(2) + "%";
      xAxis.append(label);
    }
    plot.append(svg, guide, pointsHost, tip);
    body.append(yAxis, plot, xAxis);
    const note = el(
      "p",
      "ov-hint ov-chart-note",
      `対象: Task・Pipe（両方の一覧を合算） / 日付: UTC 予定日 / 集計: 保持中かつ可視の実行件数 / 保持範囲: 保持中の実行履歴のみで、保持期間は環境の保持設定に従い、保持範囲外の実行は含まれません。記録のない日は 0 件として表示します。期間: 今日（UTC）${trend.todayUtc} を含む直近14日（${trend.firstUtc}〜${trend.todayUtc}）と前14日間。`,
    );
    chart.append(body, note);
    if (!trend.hasRecords) {
      chart.append(el("p", "ov-hint", "表示期間内に記録のある実行はありません（両値とも 0 件）。"));
    }

    let pinned: number | null = null;
    const tooltipRow = (label: string, value: string, dotClass = "") => {
      const row = el("div", "ov-tip-row");
      row.append(el("i", "ov-tip-dot" + dotClass), el("span", "", label), el("b", "", value));
      return row;
    };
    function showTip(index: number) {
      const day = trend.days[index];
      if (!day) return;
      const diff = day.diff > 0 ? "+" + day.diff : String(day.diff);
      const percent =
        day.previous > 0
          ? `（${((day.diff / day.previous) * 100).toFixed(1)}%）`
          : "";
      tip.replaceChildren(
        el("div", "ov-tip-day", day.date + "（UTC）"),
        tooltipRow("実行件数", day.current + " 件"),
        tooltipRow(`前14日間（${day.previousDate} UTC）`, day.previous + " 件", " prev"),
        tooltipRow("前14日間比", diff + " 件" + percent),
      );
      const x = xAt(index);
      const y = trendY(day.current, yMax);
      guide.style.left = x.toFixed(2) + "%";
      guide.hidden = false;
      tip.hidden = false;
      const width = plot.clientWidth || 1;
      const height = plot.clientHeight || 1;
      const tipWidth = tip.offsetWidth || 160;
      const tipHeight = tip.offsetHeight || 84;
      const cx = (x / 100) * width;
      let left = cx;
      if (width > tipWidth + 6) {
        left = Math.min(width - tipWidth / 2 - 2, Math.max(tipWidth / 2 + 2, cx));
      } else {
        left = width / 2;
      }
      const cy = (y / 100) * height;
      const below = cy < tipHeight + 16;
      const top = below ? Math.min(Math.max(0, height - tipHeight - 2), cy + 14) : cy - 12;
      tip.style.left = left + "px";
      tip.style.top = top + "px";
      tip.style.transform = below ? "translate(-50%, 0)" : "translate(-50%, -100%)";
      tip.classList.toggle("below", below);
      pointButtons.forEach((point, pointIndex) => {
        point.classList.toggle("active", pointIndex === index);
      });
    }
    function hideTip() {
      tip.hidden = true;
      guide.hidden = true;
      for (const point of pointButtons) point.classList.remove("active");
    }
    function pointFromEvent(event: Event) {
      const target = event.target as Element | null;
      const point = target?.closest<HTMLButtonElement>(".ov-pt") ?? null;
      if (!point || !pointsHost.contains(point)) return null;
      const index = Number(point.dataset.index);
      return Number.isInteger(index) && index >= 0 && index < trend.days.length
        ? { point, index }
        : null;
    }
    pointsHost.addEventListener("mouseover", (event) => {
      const target = pointFromEvent(event);
      if (target) showTip(target.index);
    });
    pointsHost.addEventListener("mouseleave", () => {
      if (pinned === null && !plot.contains(document.activeElement)) hideTip();
    });
    pointsHost.addEventListener("focusin", (event) => {
      const target = pointFromEvent(event);
      if (target) showTip(target.index);
    });
    pointsHost.addEventListener("focusout", (event) => {
      if (!pointsHost.contains(event.relatedTarget as Node | null) && pinned === null) hideTip();
    });
    pointsHost.addEventListener("click", (event) => {
      const target = pointFromEvent(event);
      if (!target) return;
      pinned = pinned === target.index ? null : target.index;
      if (pinned === null) {
        if (!target.point.matches(":hover")) hideTip();
      } else {
        showTip(target.index);
      }
    });
    pointsHost.addEventListener("keydown", (event) => {
      const target = pointFromEvent(event);
      if (!target) return;
      if (event.key === "Escape") {
        pinned = null;
        hideTip();
        return;
      }
      let next: number | null = null;
      if (event.key === "ArrowRight") next = Math.min(pointButtons.length - 1, target.index + 1);
      else if (event.key === "ArrowLeft") next = Math.max(0, target.index - 1);
      else if (event.key === "Home") next = 0;
      else if (event.key === "End") next = pointButtons.length - 1;
      if (next !== null) {
        event.preventDefault();
        pointButtons[next]?.focus();
      }
    });
    document.addEventListener(
      "click",
      (event) => {
        if (!plot.contains(event.target as Node)) {
          pinned = null;
          hideTip();
        }
      },
      { signal: abort.signal },
    );
    window.addEventListener(
      "resize",
      () => {
        const active = pointsHost.querySelector<HTMLButtonElement>(".ov-pt.active");
        if (active) showTip(Number(active.dataset.index));
      },
      { signal: abort.signal },
    );
    chartHost.append(chart);
  }

  function render() {
    renderFeedback();
    renderKpis();
    renderChart();
    renderCost();
    renderTable();
    renderInspector();
    renderControls();
  }

  async function loadList() {
    const generation = ++listGeneration;
    listController?.abort();
    const linked = linkedAbort(signal);
    listController = linked.controller;
    loading = true;
    runCountsState = { status: "loading" };
    renderFeedback();
    renderChart();
    renderControls();
    const [taskResult, pipeResult] = await Promise.allSettled([
      client.sql(TASKS_SQL, { signal: linked.controller.signal }),
      client.sql(PIPES_SQL, { signal: linked.controller.signal }),
    ]);
    if (
      generation !== listGeneration ||
      linked.controller.signal.aborted ||
      signal.aborted
    ) {
      linked.dispose();
      return;
    }
    loading = false;
    const nextErrors: { TASK: string | null; PIPE: string | null } = { TASK: null, PIPE: null };
    let taskRows: Row[] | null = null;
    let pipeRows: Row[] | null = null;
    if (taskResult.status === "fulfilled") {
      taskRows = records(taskResult.value);
      try {
        tasks = parseOperationRows("TASK", taskRows);
      } catch (e) {
        nextErrors.TASK = errorText(e);
      }
    } else {
      nextErrors.TASK = errorText(taskResult.reason);
    }
    if (pipeResult.status === "fulfilled") {
      pipeRows = records(pipeResult.value);
      try {
        pipes = parseOperationRows("PIPE", pipeRows);
      } catch (e) {
        nextErrors.PIPE = errorText(e);
      }
    } else {
      nextErrors.PIPE = errorText(pipeResult.reason);
    }
    errors = nextErrors;
    if (
      taskResult.status === "fulfilled" &&
      pipeResult.status === "fulfilled" &&
      taskRows &&
      pipeRows
    ) {
      try {
        const taskCounts = parseRunCountsResult(
          { columns: taskResult.value.columns, rows: taskRows },
          TASKS_SQL,
        );
        const pipeCounts = parseRunCountsResult(
          { columns: pipeResult.value.columns, rows: pipeRows },
          PIPES_SQL,
        );
        runCountsState = { status: "ready", counts: mergeRunCounts(taskCounts, pipeCounts) };
      } catch {
        runCountsState = {
          status: "error",
          message:
            "Task・Pipe 両方の実行件数を確認できないため、比較グラフを表示していません。一覧を更新して再取得してください。",
        };
      }
    } else {
      const failed = [
        taskResult.status === "rejected" ? "Task" : null,
        pipeResult.status === "rejected" ? "Pipe" : null,
      ]
        .filter(Boolean)
        .join("・");
      runCountsState = {
        status: "error",
        message: `${failed || "Task・Pipe"} の一覧を取得できなかったため、実行件数を集計していません。一覧を更新して再取得してください。`,
      };
    }
    if (!selectedKey || !allItems().some((item) => item.key === selectedKey)) {
      selectedKey = allItems()[0]?.key ?? null;
      clearHistory();
    }
    linked.dispose();
    render();
  }

  async function loadLimits() {
    const generation = ++limitsGeneration;
    limitsController?.abort();
    if (!canViewLimits(v.session)) {
      limitsState = {
        status: "forbidden",
        message: "費用上限と使用量は ACCOUNTADMIN の有効なロールでのみ表示できます。",
      };
      renderKpis();
      renderCost();
      renderControls();
      return;
    }
    const linked = linkedAbort(signal);
    limitsController = linked.controller;
    limitsState = { status: "loading" };
    renderKpis();
    renderCost();
    try {
      const rows = parseLimits(records(await client.sql(LIMITS_SQL, { signal: linked.controller.signal })));
      if (
        generation !== limitsGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted
      ) {
        linked.dispose();
        return;
      }
      limitsState = { status: "ready", rows };
    } catch (e) {
      if (
        generation !== limitsGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted
      ) {
        linked.dispose();
        return;
      }
      const message = errorText(e);
      limitsState =
        e instanceof ApiError && e.code === "INSUFFICIENT_PRIVILEGES"
          ? { status: "forbidden", message }
          : { status: "error", message: "費用上限と使用量を取得できませんでした: " + message };
    }
    linked.dispose();
    renderKpis();
    renderCost();
    renderControls();
  }

  async function refresh() {
    if (refreshing || actionBusy) return;
    refreshing = true;
    renderControls();
    try {
      await Promise.all([loadList(), loadLimits()]);
    } finally {
      refreshing = false;
      if (!signal.aborted) {
        renderKpis();
        renderTable();
        renderInspector();
        renderControls();
      }
    }
  }

  async function toggleItem(item: AccountItem, action: OperationAction) {
    if (actionBusy || loading || refreshing || signal.aborted) return;
    if (!item.canOperate) {
      v.error(new Error("この項目を操作する権限がありません。"));
      return;
    }
    const sql = operationSql(item, action);
    const kind = item.kind === "TASK" ? "Task" : "Pipe";
    const title =
      action === "SUSPEND" ? `${kind} を停止しますか？` : `${kind} を再開しますか？`;
    const note =
      action === "SUSPEND"
        ? "次回予定を解除し、一覧を最新のメタデータで更新します。実行中の処理の決着は続けます。"
        : "次回予定を再設定し、一覧を最新のメタデータで更新します。";
    if (!(await v.confirm(sql, title, note))) return;
    if (signal.aborted) return;
    actionBusy = true;
    renderInspector();
    renderControls();
    try {
      await client.sql(sql, { signal });
      if (signal.aborted) return;
      await loadList();
      if (signal.aborted) return;
      v.notice(
        `${item.displayName} を${action === "SUSPEND" ? "停止" : "再開"}しました。最新の一覧を取得しました。実行履歴は必要に応じて再照会してください。`,
      );
    } catch (e) {
      if (!signal.aborted) v.error(e);
    } finally {
      actionBusy = false;
      if (!signal.aborted) {
        renderInspector();
        renderControls();
      }
    }
  }

  async function loadTaskHistory(item: AccountItem) {
    if (historyLoading || actionBusy || signal.aborted) return;
    const key = item.key;
    const stateKey = historyKey(item);
    const generation = ++historyGeneration;
    historyController?.abort();
    historyController = null;
    let sql: string;
    try {
      sql = taskHistorySql(item);
    } catch (e) {
      historyLoading = false;
      historyState = { key: stateKey, status: "error", rows: [], message: errorText(e) };
      renderInspector();
      return;
    }
    const linked = linkedAbort(signal);
    historyController = linked.controller;
    historyLoading = true;
    historyState = { key: stateKey, status: "loading", rows: [], message: null };
    renderInspector();
    try {
      const warehouses = records(await client.sql("SHOW WAREHOUSES", { signal: linked.controller.signal }));
      if (
        generation !== historyGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted ||
        selectedKey !== key
      ) {
        return;
      }
      const readiness = warehouseReadiness(v.session, warehouses);
      if (!readiness.allowed) {
        historyState = {
          key: stateKey,
          status: "error",
          rows: [],
          message: readiness.reason ?? "ウェアハウスを使用できません。",
        };
        return;
      }
      if (readiness.needsResume && readiness.resumeSql) {
        const confirmed = await v.confirm(
          readiness.resumeSql,
          "ウェアハウスを起動して照会しますか？",
          sql,
        );
        if (!confirmed || generation !== historyGeneration || linked.controller.signal.aborted) {
          if (generation === historyGeneration && !linked.controller.signal.aborted) {
            historyState = { key: stateKey, status: "idle", rows: [], message: null };
          }
          return;
        }
        await client.sql(readiness.resumeSql, { signal: linked.controller.signal });
      }
      if (
        generation !== historyGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted ||
        selectedKey !== key
      ) {
        return;
      }
      const result = await client.sql(sql, { signal: linked.controller.signal });
      if (
        generation !== historyGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted ||
        selectedKey !== key
      ) {
        return;
      }
      historyState = { key: stateKey, status: "ready", rows: records(result), message: null };
    } catch (e) {
      if (
        generation !== historyGeneration ||
        linked.controller.signal.aborted ||
        signal.aborted ||
        selectedKey !== key
      ) {
        return;
      }
      historyState = { key: stateKey, status: "error", rows: [], message: errorText(e) };
    } finally {
      linked.dispose();
      if (generation === historyGeneration && !signal.aborted) {
        historyLoading = false;
        renderInspector();
      }
    }
  }

  loading = true;
  render();
  await refresh();
  // 初回読み込み後に上限の状態が変わっている可能性があるため、表示を最新にする。
  if (!signal.aborted) {
    renderKpis();
    renderCost();
    renderControls();
  }
}
