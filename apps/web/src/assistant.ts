import "./assistant.css";
import { ApiError, type AssistantStatus } from "./client";
import type { Session, View } from "./shared";
import {
  ASSISTANT_PURPOSES,
  assistantColumns,
  assistantRequest,
  assistantTables,
  isAssistantErrorCode,
  queryShape,
  type AssistantColumn,
  type AssistantErrorCode,
  type AssistantPurpose,
  type AssistantShapeTerm,
  type AssistantTable,
} from "./assistant-shape";
import { el } from "./ui";

export interface AssistantOptions {
  getSql(): string;
}

export interface AssistantHandle {
  root: HTMLElement;
  toggle: HTMLButtonElement;
  invalidate(): void;
  editorChanged(): void;
  sheetChanged(): void;
  setErrorCode(code: string | null): void;
  sessionChanged(session: Session): void;
  dispose(): void;
}

const NS = "http://www.w3.org/2000/svg";
const sparkPaths = [
  "M12 3l1.7 4.8L18.5 9.5l-4.8 1.7L12 16l-1.7-4.8L5.5 9.5l4.8-1.7L12 3z",
  "M18.5 15.5l.7 2 2 .7-2 .7-.7 2-.7-2-2-.7 2-.7.7-2z",
];
const lockPaths = ["M4 11h16v9H4z", "M8 11V8a4 4 0 0 1 8 0v3"];
const copyPaths = ["M9 9h10v10H9z", "M5 15V7a2 2 0 0 1 2-2h8"];
const closePaths = ["M6 6l12 12M18 6L6 18"];
const infoPaths = ["M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18z", "M12 11v5M12 8h.01"];

function icon(paths: string[], size = 14): SVGSVGElement {
  const svg = document.createElementNS(NS, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.8");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  for (const d of paths) {
    const path = document.createElementNS(NS, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

type Failure = { code: string; message: string };

function failureOf(error: unknown, fallback: string): Failure {
  if (error instanceof ApiError)
    return { code: error.code || "AI_UNAVAILABLE", message: error.message.trim() || fallback };
  return { code: "AI_UNAVAILABLE", message: fallback };
}

const proposalInfo: Record<AssistantPurpose, { title: string; badge: string; note: string }> = {
  generate: {
    title: "SQL提案",
    badge: "SQL",
    note: "SQLは自動実行されません。内容を確認し、ご自身でエディタに貼り付けて実行してください。",
  },
  diagnose: {
    title: "解説と修正案",
    badge: "解説",
    note: "修正案は自動実行されません。内容を確認してから、ご自身でエディタを修正して実行してください。",
  },
  explain: {
    title: "クエリの説明",
    badge: "説明",
    note: "提案は自動実行されません。内容を確認してから、ご自身で活用してください。",
  },
  comment: {
    title: "コメント案",
    badge: "コメント",
    note: "コメントは自動保存されません。内容を確認してから、ご自身で登録してください。",
  },
};

const defaultNote = "提案は未検証です。内容を確認し、実行や保存はご自身で行ってください。";
const disabledText =
  "AIが無効、または接続先を利用できないため、提案を取得できません。ワークシートの編集・実行・結果はそのまま利用できます。";

export function assistant(v: View, options: AssistantOptions): AssistantHandle {
  let disposed = false;
  let open = false;
  let mode: "loading" | "enabled" | "disabled" = "loading";
  let status: AssistantStatus | null = null;
  let purpose: AssistantPurpose = "generate";
  let errorCode: AssistantErrorCode | null = null;
  let shape: AssistantShapeTerm[] | null = null;
  let tables: AssistantTable[] = [];
  let tableState: "idle" | "loading" | "ready" | "error" = "idle";
  let selected: AssistantTable | null = null;
  let columns: AssistantColumn[] | null = null;
  let columnsState: "idle" | "loading" | "ready" | "error" = "idle";
  let columnsTable: string | null = null;
  let columnsFailure: Failure | null = null;
  let suggestion = "";
  let busy = false;
  let openEpoch = 0;
  let describeEpoch = 0;
  let suggestEpoch = 0;
  let panelController: AbortController | null = null;
  let tableController: AbortController | null = null;
  let suggestController: AbortController | null = null;
  let sessionSignature = JSON.stringify(v.session);

  const title = el("h2", "ai-title", "AIアシスタント");
  const badge = el("span", "badge b-amber", "停止中");
  badge.hidden = true;
  const sub = el("p", "ai-sub", "提案は自動実行されません");
  const closeBtn = el("button", "close-btn");
  closeBtn.id = "ai-close";
  closeBtn.type = "button";
  closeBtn.title = "閉じる（Esc）";
  closeBtn.append("閉じる", icon(closePaths, 12));
  const head = el(
    "div",
    "ai-head",
    el("span", "ai-mark", icon(sparkPaths, 16)),
    el("div", "ai-heading", el("div", "ai-title-row", title, badge), sub),
    closeBtn,
  );

  // 状態確認中
  const loadingView = el("div", "ai-loading-view", el("p", "ai-loading", "AIアシスタントの状態を確認しています…"));
  loadingView.setAttribute("role", "status");

  // 停止・利用不可
  const disabledTitle = el("h3", "", "AIアシスタントは停止中です");
  const disabledBody = el("p", "", disabledText);
  const disabledDetail = el("p", "disabled-detail");
  disabledDetail.hidden = true;
  const disabledCode = el("code", "", "AI_UNAVAILABLE");
  const disabledCard = el(
    "div",
    "disabled-card",
    el("span", "disabled-icon", icon([...sparkPaths, "M5 19L19 5"], 20)),
    disabledTitle,
    disabledBody,
    disabledDetail,
    el("div", "disabled-code", el("span", "", "エラーコード"), disabledCode),
  );
  const disabledNote = el(
    "div",
    "disabled-note",
    icon(lockPaths, 14),
    el(
      "p",
      "",
      el("strong", "", "何も送信されません。"),
      "停止中は、表・列名・型、質問、エラーコードを含むすべての項目を外部へ送信しません。",
    ),
  );
  const disabledView = el("div", "ai-disabled-view", el("div", "ai-disabled-body", disabledCard, disabledNote));

  // 用途
  const radios = new Map<AssistantPurpose, HTMLInputElement>();
  const purposeLabel = el("div", "field-label", "用途");
  purposeLabel.id = "purpose-label";
  const purposeGrid = el("div", "purpose-grid");
  purposeGrid.setAttribute("role", "radiogroup");
  purposeGrid.setAttribute("aria-labelledby", purposeLabel.id);
  for (const item of ASSISTANT_PURPOSES) {
    const input = el("input");
    input.type = "radio";
    input.name = "purpose";
    input.value = item.value;
    input.checked = item.value === purpose;
    input.addEventListener("change", () => {
      if (!input.checked) return;
      purpose = item.value;
      invalidate();
      showFormMessage("");
      if (purpose === "explain" && open && mode === "enabled") {
        shape = queryShape(options.getSql());
        renderVocabulary();
      }
      renderPurposeFields();
      renderScopeExtra();
    });
    radios.set(item.value, input);
    purposeGrid.append(el("label", "purpose-option", input, el("span", "", item.label)));
  }
  const purposeField = el("div", "ai-field", purposeLabel, purposeGrid);

  // モデル名
  const modelLabel = el("label", "field-label", "モデル名");
  modelLabel.htmlFor = "ai-model";
  const modelInput = el("input", "model-input");
  modelInput.id = "ai-model";
  modelInput.type = "text";
  modelInput.name = "model";
  modelInput.autocomplete = "off";
  modelInput.spellcheck = false;
  modelInput.placeholder = "登録済みモデルの SQL 名";
  modelInput.addEventListener("input", () => {
    invalidate();
    showFormMessage("");
  });
  const modelHint = el(
    "p",
    "hint",
    "登録済みモデルの SQL 名を、大文字小文字を区別してそのまま入力してください。",
  );
  modelHint.id = "ai-model-hint";
  modelInput.setAttribute("aria-describedby", modelHint.id);
  const modelField = el("div", "ai-field", modelLabel, modelInput, modelHint);

  // 対象テーブル
  const tableLabel = el("label", "field-label", "対象テーブル");
  tableLabel.htmlFor = "ai-table";
  const tableSelect = el("select");
  tableSelect.id = "ai-table";
  tableSelect.name = "table";
  tableSelect.disabled = true;
  const tableHint = el("p", "hint", "候補は開いたときに SHOW TABLES IN ACCOUNT から取得します。");
  tableHint.id = "ai-table-hint";
  tableSelect.setAttribute("aria-describedby", tableHint.id);
  tableSelect.addEventListener("change", () => {
    const next = tables.find((table) => table.qualified === tableSelect.value) ?? null;
    if (!next) return;
    selected = next;
    invalidate();
    showFormMessage("");
    renderScopeTable();
    renderScopeExtra();
    renderCommentField();
    void describeTable(next);
  });
  const tableField = el("div", "ai-field", tableLabel, el("div", "select-wrap", tableSelect), tableHint);

  // 質問
  const questionLabel = el("label", "field-label", "質問");
  questionLabel.htmlFor = "ai-question";
  const questionInput = el("textarea");
  questionInput.id = "ai-question";
  questionInput.name = "question";
  questionInput.rows = 3;
  questionInput.value = "";
  questionInput.placeholder = "例: 2026年10月1日以降に作成された顧客を、作成日時の新しい順に最大100件表示する SQL";
  questionInput.addEventListener("input", () => {
    invalidate();
    showFormMessage("");
    renderScopeExtra();
  });
  const questionHint = el(
    "p",
    "hint",
    "入力した文は「明示した質問」として送信されます。秘密や個人情報は入力しないでください。",
  );
  questionHint.id = "ai-question-hint";
  questionInput.setAttribute("aria-describedby", questionHint.id);
  const generateField = el("div", "purpose-field", questionLabel, questionInput, questionHint);
  generateField.dataset.purposeField = "generate";

  // 定型エラーコード
  const errorCodeValue = el("span", "mono");
  const errorCodeMeta = el("span", "readonly-meta", "未取得");
  const errorCodeBox = el("div", "readonly-box", errorCodeValue, errorCodeMeta);
  const errorCodeLabel = el("div", "field-label", "定型エラーコード");
  errorCodeLabel.id = "ai-error-label";
  errorCodeBox.setAttribute("aria-labelledby", errorCodeLabel.id);
  const errorCodeHint = el(
    "p",
    "hint",
    "直近の SQL 実行が失敗したときの許可済みコードだけを送信します。エラー本文は送信しません。",
  );
  const diagnoseField = el("div", "purpose-field", errorCodeLabel, errorCodeBox, errorCodeHint);
  diagnoseField.dataset.purposeField = "diagnose";

  // クエリ構造
  const vocabLabel = el("div", "field-label", "クエリ構造（固定語彙）");
  vocabLabel.id = "vocab-label";
  const vocabBox = el("div", "vocab-box");
  vocabBox.setAttribute("role", "group");
  vocabBox.setAttribute("aria-labelledby", vocabLabel.id);
  const explainHint = el(
    "p",
    "hint",
    "SQL 本文や値ではなく、文字列・コメント・引用識別子を除いて判定できた固定語彙だけを送信します。",
  );
  const explainField = el("div", "purpose-field", vocabLabel, vocabBox, explainHint);
  explainField.dataset.purposeField = "explain";

  // コメント案の対象
  const commentTarget = el("span", "mono", "未選択");
  commentTarget.id = "comment-target";
  const commentMeta = el("span", "readonly-meta", "未取得");
  commentMeta.id = "comment-count";
  const commentBox = el("div", "readonly-box", commentTarget, commentMeta);
  const commentLabel = el("div", "field-label", "コメント案の対象");
  commentLabel.id = "ai-comment-label";
  commentBox.setAttribute("aria-labelledby", commentLabel.id);
  const commentHint = el(
    "p",
    "hint",
    "既存のコメントは送信しません。表・列名・型だけをもとに、日本語のコメント案を作成します。",
  );
  const commentField = el("div", "purpose-field", commentLabel, commentBox, commentHint);
  commentField.dataset.purposeField = "comment";

  const submit = el("button", "btn pri ai-submit", icon(sparkPaths, 14), el("span", "", "提案を取得"));
  submit.id = "ai-submit";
  submit.type = "button";
  const formMessage = el("p", "ai-form-message");
  formMessage.setAttribute("role", "alert");
  formMessage.hidden = true;
  const form = el(
    "form",
    "ai-form-col",
    purposeField,
    modelField,
    tableField,
    generateField,
    diagnoseField,
    explainField,
    commentField,
    submit,
    formMessage,
  );
  form.id = "ai-form";
  form.noValidate = true;
  form.addEventListener("submit", (event) => {
    event.preventDefault();
  });
  submit.addEventListener("click", () => {
    void submitForm();
  });

  // 送信範囲
  const scopeTitle = el("h3", "scope-title", icon(lockPaths, 13), "送信範囲");
  scopeTitle.id = "scope-title";
  const scopeBadge = el("span", "badge b-blue", "確認中");
  const scopeHead = el("div", "scope-head", scopeTitle, scopeBadge);
  const scopeNote = el("p", "scope-note", "METADATA_ONLY では「コメント案」のみ取得できます。");
  scopeNote.hidden = true;
  const scopeTable = el("div", "table-name", "未選択");
  scopeTable.id = "scope-table";
  const scopeColumns = el("div", "type-list");
  scopeColumns.id = "scope-columns";
  const columnsNote = el("p", "hint", "選択した表の列名と型は DESCRIBE TABLE で確認して表示します。");
  const tableBlock = el(
    "div",
    "scope-block",
    el("div", "scope-label", "表・列名・型", el("span", "note", "現在のロールで見える範囲")),
    scopeTable,
    scopeColumns,
    columnsNote,
  );
  const extraLabel = el("div", "scope-label");
  extraLabel.id = "scope-extra-label";
  const extraValue = el("div", "extra-value");
  extraValue.id = "scope-extra-value";
  extraValue.setAttribute("aria-labelledby", extraLabel.id);
  const extraBlock = el("div", "scope-block", extraLabel, extraValue);
  const notSent = ["コメント", "SQL本文・値", "結果の行", "エラー本文", "履歴"];
  const notSentList = el("div", "not-sent-list");
  notSentList.setAttribute("aria-label", "送信しないもの");
  for (const item of notSent) notSentList.append(el("span", "", item));
  const notSentBlock = el(
    "div",
    "scope-block not-sent",
    el("div", "scope-label", "送信しないもの"),
    notSentList,
  );
  const scopeCard = el(
    "section",
    "scope-card",
    scopeHead,
    scopeNote,
    tableBlock,
    extraBlock,
    notSentBlock,
  );
  scopeCard.setAttribute("aria-labelledby", scopeTitle.id);
  const scopeCol = el("div", "ai-scope-col", scopeCard);

  // 提案
  const proposalTitle = el("h3", "proposal-title", "AIの提案");
  proposalTitle.id = "proposal-title";
  const proposalBadge = el("span", "badge b-blue", "未検証");
  proposalBadge.id = "proposal-badge";
  const copyBtn = el("button", "copy-btn", icon(copyPaths, 13), el("span", "", "コピー"));
  copyBtn.id = "copy-btn";
  copyBtn.type = "button";
  copyBtn.disabled = true;
  copyBtn.addEventListener("click", () => {
    void copySuggestion();
  });
  const proposalHead = el(
    "div",
    "proposal-head",
    el("div", "proposal-heading", proposalTitle, proposalBadge),
    copyBtn,
  );
  const placeholder = el(
    "p",
    "proposal-placeholder",
    "まだ提案はありません。「提案を取得」を押すと、ここに表示します。",
  );
  const proposalBody = el("div", "proposal-body", placeholder);
  proposalBody.id = "proposal-body";
  const proposalNote = el("p", "", defaultNote);
  proposalNote.id = "proposal-note";
  const proposalFoot = el("div", "proposal-foot", icon(infoPaths, 13), proposalNote);
  const copyStatus = el("p", "copy-status");
  copyStatus.id = "copy-status";
  copyStatus.setAttribute("role", "status");
  copyStatus.setAttribute("aria-live", "polite");
  const proposal = el(
    "section",
    "proposal",
    proposalHead,
    proposalBody,
    proposalFoot,
    copyStatus,
  );
  proposal.id = "proposal";
  proposal.setAttribute("aria-labelledby", proposalTitle.id);
  const resultError = el("div", "ai-result-error");
  resultError.setAttribute("role", "alert");
  resultError.hidden = true;
  const requestStatus = el("p", "ai-request-status");
  requestStatus.setAttribute("role", "status");
  requestStatus.setAttribute("aria-live", "polite");
  const foot = el("div", "ai-foot", el("span", "", el("kbd", "kbd", "Esc"), " で閉じる"));
  const resultCol = el("div", "ai-result-col", requestStatus, resultError, proposal, foot);

  const body = el("div", "ai-body", form, scopeCol, resultCol);
  const enabledView = el("div", "ai-enabled-view", body);

  const root = el("aside", "assistant", head, loadingView, enabledView, disabledView);
  root.id = "ai-panel";
  root.setAttribute("aria-label", "AIアシスタント");
  root.hidden = true;

  const toggle = el("button", "btn ai-toggle");
  toggle.id = "ai-toggle";
  toggle.type = "button";
  toggle.setAttribute("aria-controls", root.id);
  toggle.setAttribute("aria-expanded", "false");
  toggle.append(el("span", "ai-spark", icon(sparkPaths, 14)), "AIアシスタント");
  toggle.addEventListener("click", () => {
    if (open) closePanel(true);
    else openPanel();
  });

  function setMode(next: "loading" | "enabled" | "disabled") {
    mode = next;
    loadingView.hidden = next !== "loading";
    enabledView.hidden = next !== "enabled";
    disabledView.hidden = next !== "disabled";
    badge.hidden = next !== "disabled";
    sub.textContent =
      next === "enabled"
        ? "提案は自動実行されません"
        : next === "disabled"
          ? "現在は利用できません"
          : "状態を確認しています";
    syncSubmit();
  }

  function setDisabledView(next: { title: string; text: string; detail?: string; code: string }) {
    disabledTitle.textContent = next.title;
    disabledBody.textContent = next.text;
    disabledDetail.textContent = next.detail ?? "";
    disabledDetail.hidden = !next.detail;
    disabledCode.textContent = next.code;
  }

  function showFormMessage(message: string) {
    formMessage.textContent = message;
    formMessage.hidden = !message;
  }

  function clearResultError() {
    resultError.replaceChildren();
    resultError.hidden = true;
  }

  function clearSuggestion() {
    suggestion = "";
    requestStatus.textContent = "";
    placeholder.textContent = "まだ提案はありません。「提案を取得」を押すと、ここに表示します。";
    proposalBody.replaceChildren(placeholder);
    proposalTitle.textContent = "AIの提案";
    proposalBadge.textContent = "未検証";
    proposalNote.textContent = defaultNote;
    copyBtn.disabled = true;
    copyStatus.textContent = "";
  }

  function setBusy(next: boolean) {
    busy = next;
    if (next) submit.setAttribute("aria-busy", "true");
    else submit.removeAttribute("aria-busy");
    if (next) requestStatus.textContent = "提案を取得しています…";
    else if (requestStatus.textContent === "提案を取得しています…") requestStatus.textContent = "";
    syncSubmit();
  }

  function submitReady() {
    if (!open || disposed || mode !== "enabled" || !status) return false;
    if (purpose !== "comment" && status.scope !== "MASKED_DATA") return false;
    if (tableState !== "ready" || !selected || tableSelect.value !== selected.qualified) return false;
    if (columnsState !== "ready" || !columns || columnsTable !== selected.qualified) return false;
    return true;
  }

  function syncSubmit() {
    submit.disabled = busy || !submitReady();
  }

  function abortAll() {
    panelController?.abort();
    panelController = null;
    tableController?.abort();
    tableController = null;
    suggestController?.abort();
    suggestController = null;
  }

  function invalidate() {
    suggestEpoch++;
    suggestController?.abort();
    suggestController = null;
    if (!open || mode !== "enabled") {
      busy = false;
      suggestion = "";
      return;
    }
    if (busy) setBusy(false);
    requestStatus.textContent = "";
    clearSuggestion();
    clearResultError();
  }

  function renderPurposeFields() {
    for (const field of [generateField, diagnoseField, explainField, commentField])
      field.hidden = field.dataset.purposeField !== purpose;
    syncSubmit();
  }

  function renderErrorCodeField() {
    errorCodeValue.textContent = errorCode ?? "未取得";
    errorCodeValue.classList.toggle("muted", !errorCode);
    errorCodeMeta.textContent = errorCode ? "直近の失敗" : "対象外・未取得";
  }

  function renderVocabulary() {
    vocabBox.replaceChildren();
    if (!shape) {
      vocabBox.append(el("span", "vocab-empty muted", "単一の SELECT 文から構造を判定できません。SQL を確認してください。"));
      return;
    }
    for (const term of shape) vocabBox.append(el("span", "vocab-chip", term));
  }

  function renderTableOptions() {
    tableSelect.replaceChildren();
    if (tableState === "idle" || tableState === "loading") {
      const option = new Option("読み込み中…", "");
      option.disabled = true;
      option.selected = true;
      tableSelect.add(option);
      tableSelect.disabled = true;
      tableHint.textContent = "対象テーブルの候補を取得しています…";
      syncSubmit();
      return;
    }
    if (tableState === "error" || !tables.length) {
      const option = new Option("候補を取得できません", "");
      option.disabled = true;
      option.selected = true;
      tableSelect.add(option);
      tableSelect.disabled = true;
      if (!tableHint.textContent || tableHint.textContent === "対象テーブルの候補を取得しています…")
        tableHint.textContent = "対象テーブルの候補を取得できないため送信できません。";
      syncSubmit();
      return;
    }
    for (const table of tables) tableSelect.add(new Option(table.display, table.qualified));
    tableSelect.disabled = false;
    if (selected) tableSelect.value = selected.qualified;
    tableHint.textContent = "候補は SHOW TABLES IN ACCOUNT から取得します。表は各部分を引用した 3 部名で送信します。";
    syncSubmit();
  }

  function renderScopeBadge() {
    scopeBadge.textContent = status?.scope ?? "確認中";
    scopeNote.hidden = status?.scope !== "METADATA_ONLY";
  }

  function renderScopeTable() {
    scopeTable.textContent = selected?.display ?? "未選択";
    scopeTable.title = selected?.qualified ?? "";
  }

  function renderColumns() {
    scopeColumns.replaceChildren();
    if (columnsState === "loading") {
      scopeColumns.append(el("span", "muted", "列情報を取得しています…"));
    } else if (columnsState === "error") {
      const code = columnsFailure ? "（" + columnsFailure.code + "）" : "";
      scopeColumns.append(el("span", "error-text", "列情報を取得できません" + code));
    } else if (columnsState === "ready" && columns) {
      for (const column of columns)
        scopeColumns.append(el("span", "col-pair", el("b", "", column.name), column.type));
    } else {
      scopeColumns.append(el("span", "muted", "未取得"));
    }
    columnsNote.textContent =
      columnsState === "loading"
        ? "選択した表の列名と型を DESCRIBE TABLE で確認しています…"
        : columnsState === "ready" && columns
          ? "表 + " + columns.length + " 列（列名と型のみ表示し、コメント等は使いません）"
          : columnsState === "error"
            ? "列名と型を取得できないため送信できません。"
            : "選択した表の列名と型は DESCRIBE TABLE で確認して表示します。";
    syncSubmit();
  }

  function renderCommentField() {
    commentTarget.textContent = selected?.display ?? "未選択";
    commentMeta.textContent =
      columnsState === "ready" && columns
        ? "表 + " + columns.length + " 列"
        : columnsState === "loading"
          ? "読み込み中"
          : "未取得";
  }

  function renderScopeExtra() {
    extraValue.classList.remove("empty");
    extraValue.replaceChildren();
    if (purpose === "generate") {
      const question = questionInput.value.trim();
      extraLabel.textContent = "明示した質問";
      if (question) {
        const quote = el("span", "quote");
        quote.textContent = "「" + question + "」";
        extraValue.append(quote);
      } else {
        extraValue.textContent = "（未入力：質問は送信されません）";
        extraValue.classList.add("empty");
      }
      return;
    }
    if (purpose === "diagnose") {
      extraLabel.textContent = "定型エラーコード";
      if (errorCode) {
        const code = el("code");
        code.textContent = errorCode;
        extraValue.append(code);
      } else {
        extraValue.textContent = "（直前の許可されたエラーコードなし：送信されません）";
        extraValue.classList.add("empty");
      }
      return;
    }
    if (purpose === "explain") {
      extraLabel.textContent = "クエリ構造（固定語彙）";
      if (shape) {
        const inline = el("div", "vocab-inline");
        for (const term of shape) inline.append(el("span", "", term));
        extraValue.append(inline);
      } else {
        extraValue.textContent = "（単一の SELECT 文を判定できないため送信されません）";
        extraValue.classList.add("empty");
      }
      return;
    }
    extraLabel.textContent = "コメント案の対象";
    if (columnsState === "ready" && columns) {
      extraValue.textContent = "表コメント + " + columns.length + " 列の列コメント";
    } else if (columnsState === "loading") {
      extraValue.textContent = "列情報を取得しています…";
      extraValue.classList.add("empty");
    } else {
      extraValue.textContent = "（列情報を取得できないため送信できません）";
      extraValue.classList.add("empty");
    }
  }

  function currentOpen(epoch: number, controller: AbortController) {
    return (
      open &&
      !disposed &&
      epoch === openEpoch &&
      !controller.signal.aborted &&
      !v.signal.aborted
    );
  }

  async function loadStatus() {
    const epoch = ++openEpoch;
    const previous = selected?.qualified;
    panelController?.abort();
    const controller = new AbortController();
    panelController = controller;
    describeEpoch++;
    tableController?.abort();
    tableController = null;
    status = null;
    tableState = "loading";
    tables = [];
    selected = null;
    columns = null;
    columnsTable = null;
    columnsState = "idle";
    columnsFailure = null;
    renderScopeBadge();
    renderTableOptions();
    renderScopeTable();
    renderColumns();
    renderCommentField();
    renderErrorCodeField();
    renderScopeExtra();
    setMode("loading");
    try {
      const next = await v.client.assistantStatus(controller.signal);
      if (!currentOpen(epoch, controller)) return;
      status = next;
      renderScopeBadge();
      if (!next.enabled) {
        setDisabledView({
          title: "AIアシスタントは停止中です",
          text: disabledText,
          code: "AI_UNAVAILABLE",
        });
        setMode("disabled");
        return;
      }
      if (purpose === "explain") {
        shape = queryShape(options.getSql());
        renderVocabulary();
      }
      setMode("enabled");
      renderTableOptions();
      renderScopeTable();
      renderColumns();
      renderScopeExtra();
      let listed;
      try {
        const result = await v.client.sql("SHOW TABLES IN ACCOUNT", { signal: controller.signal });
        if (!currentOpen(epoch, controller)) return;
        listed = assistantTables(result);
      } catch (error) {
        if (!currentOpen(epoch, controller)) return;
        tableState = "error";
        tables = [];
        selected = null;
        renderTableOptions();
        const failure = failureOf(error, "対象テーブルの候補を取得できませんでした。");
        tableHint.textContent =
          "候補を取得できないため送信できません（" + failure.code + "）。" + failure.message;
        renderScopeTable();
        renderScopeExtra();
        return;
      }
      if (!listed.length) {
        tableState = "error";
        tables = [];
        selected = null;
        renderTableOptions();
        tableHint.textContent = "対象テーブルの候補がないため送信できません。";
        renderScopeTable();
        renderScopeExtra();
        return;
      }
      tables = listed;
      selected = (previous && listed.find((table) => table.qualified === previous)) || listed[0]!;
      tableState = "ready";
      renderTableOptions();
      renderScopeTable();
      renderScopeExtra();
      renderCommentField();
      void describeTable(selected);
    } catch (error) {
      if (!currentOpen(epoch, controller)) return;
      const failure = failureOf(error, "AIアシスタントの状態を確認できませんでした。");
      setDisabledView({
        title: "AIアシスタントを利用できません",
        text: "AIアシスタントの状態を確認できませんでした。ワークシートの編集・実行・結果はそのまま利用できます。",
        detail: failure.message,
        code: failure.code,
      });
      setMode("disabled");
    }
  }

  async function describeTable(table: AssistantTable) {
    const epoch = ++describeEpoch;
    tableController?.abort();
    const controller = new AbortController();
    tableController = controller;
    columns = null;
    columnsTable = null;
    columnsState = "loading";
    columnsFailure = null;
    renderColumns();
    renderScopeExtra();
    renderCommentField();
    try {
      const result = await v.client.sql("DESCRIBE TABLE " + table.qualified, { signal: controller.signal });
      if (
        !open ||
        disposed ||
        epoch !== describeEpoch ||
        controller.signal.aborted ||
        v.signal.aborted ||
        selected?.qualified !== table.qualified
      )
        return;
      const listed = assistantColumns(result);
      if (!listed.length) {
        columns = null;
        columnsState = "error";
        columnsFailure = { code: "INVALID_RESPONSE", message: "列情報を取得できませんでした。" };
        renderColumns();
        renderScopeExtra();
        renderCommentField();
        tableHint.textContent = "列情報を取得できないため送信できません（INVALID_RESPONSE）。";
        return;
      }
      columns = listed;
      columnsTable = table.qualified;
      columnsState = "ready";
      tableHint.textContent = "候補は SHOW TABLES IN ACCOUNT から取得します。表は各部分を引用した 3 部名で送信します。";
      renderColumns();
      renderScopeExtra();
      renderCommentField();
    } catch (error) {
      if (
        !open ||
        disposed ||
        epoch !== describeEpoch ||
        controller.signal.aborted ||
        v.signal.aborted
      )
        return;
      columns = null;
      columnsTable = null;
      columnsState = "error";
      columnsFailure = failureOf(error, "対象テーブルの列情報を取得できませんでした。");
      renderColumns();
      renderScopeExtra();
      renderCommentField();
      tableHint.textContent =
        "列情報を取得できないため送信できません（" +
        columnsFailure.code +
        "）。" +
        columnsFailure.message;
    }
  }

  function currentSuggestion(epoch: number, controller: AbortController) {
    return (
      open &&
      mode === "enabled" &&
      !disposed &&
      epoch === suggestEpoch &&
      !controller.signal.aborted &&
      !v.signal.aborted
    );
  }

  function focusInAssistant() {
    const active = document.activeElement;
    return (
      active === null ||
      active === document.body ||
      active === document.documentElement ||
      root.contains(active)
    );
  }

  function showResultError(error: unknown) {
    const failure = failureOf(error, "提案を取得できませんでした。時間をおいて再度お試しください。");
    resultError.replaceChildren(
      el("span", "badge b-red", "失敗"),
      el("code", "mono", failure.code),
      el("p", "", failure.message),
    );
    resultError.hidden = false;
  }

  function renderSuggestion(action: AssistantPurpose, text: string) {
    const info = proposalInfo[action];
    const pre = el("pre", "proposal-text");
    pre.textContent = text;
    proposalBody.replaceChildren(pre);
    proposalTitle.textContent = info.title;
    proposalBadge.textContent = info.badge;
    proposalNote.textContent = info.note;
    copyBtn.disabled = false;
    copyStatus.textContent = "";
  }

  async function submitForm() {
    if (busy || !open || disposed) return;
    if (mode !== "enabled" || !status) {
      showFormMessage("AIアシスタントの状態を確認しています。完了してから送信してください。");
      return;
    }
    const model = modelInput.value.trim();
    if (!model) {
      showFormMessage("モデル名を入力してください。");
      modelInput.focus();
      return;
    }
    if (tableState !== "ready" || !selected || tableSelect.value !== selected.qualified) {
      showFormMessage(
        tableState === "loading"
          ? "対象テーブルの候補を取得しています。完了してから送信してください。"
          : "対象テーブルの候補を取得できないため送信できません。",
      );
      if (!tableSelect.disabled) tableSelect.focus();
      return;
    }
    if (columnsState !== "ready" || !columns || columnsTable !== selected.qualified) {
      showFormMessage(
        columnsState === "loading"
          ? "対象テーブルの列情報を確認しています。完了してから送信してください。"
          : "対象テーブルの列情報を取得できないため送信できません。",
      );
      return;
    }
    const purposeInfo = ASSISTANT_PURPOSES.find((item) => item.value === purpose)!;
    if (purposeInfo.scope === "MASKED_DATA" && status.scope !== "MASKED_DATA") {
      showFormMessage(
        "「" + purposeInfo.label + "」には MASKED_DATA の許可が必要です。現在の範囲は " + status.scope + " です。",
      );
      return;
    }
    if (purpose === "explain") {
      shape = queryShape(options.getSql());
      renderVocabulary();
      renderScopeExtra();
    }
    if (purpose === "generate") {
      const question = questionInput.value.trim();
      if (!question) {
        showFormMessage("質問を入力してください。");
        questionInput.focus();
        return;
      }
      if (question.length > 1000) {
        showFormMessage("質問は 1000 文字以内で入力してください。");
        questionInput.focus();
        return;
      }
    } else if (purpose === "diagnose" && !errorCode) {
      showFormMessage(
        "直近の許可されたエラーコードがないため送信できません。SQL を実行して失敗したあとに利用してください。",
      );
      return;
    } else if (purpose === "explain" && !shape) {
      showFormMessage("単一の SELECT 文からクエリ構造を判定できないため送信できません。SQL を確認してください。");
      return;
    }
    const request = assistantRequest({
      purpose,
      model,
      table: selected.qualified,
      question: questionInput.value,
      errorCode,
      shape,
    });
    if (!request) {
      showFormMessage("入力内容を確認してください。送信は行いませんでした。");
      return;
    }
    showFormMessage("");
    clearResultError();
    clearSuggestion();
    suggestEpoch++;
    const epoch = suggestEpoch;
    suggestController?.abort();
    const controller = new AbortController();
    suggestController = controller;
    setBusy(true);
    const submittedPurpose = purpose;
    try {
      const result = await v.client.assistantSuggest(request, controller.signal);
      if (!currentSuggestion(epoch, controller)) return;
      suggestion = result;
      renderSuggestion(submittedPurpose, result);
      requestStatus.textContent = "提案を取得しました。";
      if (focusInAssistant()) proposal.scrollIntoView({ block: "nearest" });
    } catch (error) {
      if (!currentSuggestion(epoch, controller)) return;
      clearSuggestion();
      showResultError(error);
      if (focusInAssistant()) resultError.scrollIntoView({ block: "nearest" });
    } finally {
      if (epoch === suggestEpoch) {
        if (suggestController === controller) suggestController = null;
        if (busy) setBusy(false);
      }
    }
  }

  async function copySuggestion() {
    if (!suggestion) return;
    const text = suggestion;
    const clipboard = navigator.clipboard;
    if (!clipboard?.writeText) {
      copyStatus.textContent =
        "クリップボードを利用できないためコピーできません。提案を選択して手動でコピーしてください。";
      return;
    }
    try {
      await clipboard.writeText(text);
      if (open && suggestion === text) copyStatus.textContent = "コピーしました。";
    } catch {
      if (open && suggestion === text)
        copyStatus.textContent =
          "コピーできませんでした。提案を選択して手動でコピーしてください。";
    }
  }

  function openPanel() {
    if (disposed || open) return;
    open = true;
    root.hidden = false;
    toggle.setAttribute("aria-expanded", "true");
    toggle.classList.add("is-open");
    suggestEpoch++;
    describeEpoch++;
    abortAll();
    setBusy(false);
    clearSuggestion();
    clearResultError();
    showFormMessage("");
    requestStatus.textContent = "";
    renderPurposeFields();
    renderErrorCodeField();
    renderCommentField();
    renderScopeExtra();
    void loadStatus();
    closeBtn.focus();
    closeBtn.scrollIntoView({ block: "nearest" });
  }

  function closePanel(focusToggle: boolean) {
    if (!open) return;
    open = false;
    openEpoch++;
    describeEpoch++;
    suggestEpoch++;
    abortAll();
    if (busy) setBusy(false);
    requestStatus.textContent = "";
    clearSuggestion();
    clearResultError();
    showFormMessage("");
    root.hidden = true;
    toggle.setAttribute("aria-expanded", "false");
    toggle.classList.remove("is-open");
    syncSubmit();
    if (focusToggle) toggle.focus();
  }

  function editorChanged() {
    if (!open || mode !== "enabled") return;
    invalidate();
    showFormMessage("");
    if (purpose !== "explain") return;
    shape = queryShape(options.getSql());
    renderVocabulary();
    renderScopeExtra();
  }

  function sheetChanged() {
    if (!open || mode !== "enabled") return;
    invalidate();
    showFormMessage("");
    if (purpose === "explain") {
      shape = queryShape(options.getSql());
      renderVocabulary();
    }
    renderErrorCodeField();
    renderCommentField();
    renderScopeExtra();
  }

  function setErrorCode(code: string | null) {
    errorCode = code && isAssistantErrorCode(code) ? code : null;
    if (!open || mode !== "enabled") return;
    renderErrorCodeField();
    renderScopeExtra();
  }

  function sessionChanged(session: Session) {
    if (disposed) return;
    const next = JSON.stringify(session);
    if (next === sessionSignature) return;
    sessionSignature = next;
    errorCode = null;
    suggestEpoch++;
    describeEpoch++;
    abortAll();
    if (busy) setBusy(false);
    suggestion = "";
    if (!open) return;
    if (mode === "enabled") {
      renderErrorCodeField();
      requestStatus.textContent = "";
      clearSuggestion();
      clearResultError();
      showFormMessage("");
      renderScopeExtra();
    }
    void loadStatus();
  }

  function onKeyDown(event: KeyboardEvent) {
    if (event.defaultPrevented || event.isComposing || event.key !== "Escape" || !open) return;
    if (document.querySelector("dialog[open]")) return;
    event.preventDefault();
    closePanel(true);
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    open = false;
    openEpoch++;
    describeEpoch++;
    suggestEpoch++;
    abortAll();
    document.removeEventListener("keydown", onKeyDown);
    v.signal.removeEventListener("abort", dispose);
    root.hidden = true;
    toggle.setAttribute("aria-expanded", "false");
    toggle.classList.remove("is-open");
  }

  closeBtn.addEventListener("click", () => closePanel(true));
  document.addEventListener("keydown", onKeyDown);
  v.signal.addEventListener("abort", dispose, { once: true });

  // 初期状態（閉じている間は通信しない）
  setMode("loading");
  renderPurposeFields();
  renderErrorCodeField();
  renderVocabulary();
  renderTableOptions();
  renderScopeBadge();
  renderScopeTable();
  renderColumns();
  renderCommentField();
  renderScopeExtra();
  clearSuggestion();

  return {
    root,
    toggle,
    invalidate() {
      invalidate();
    },
    editorChanged,
    sheetChanged,
    setErrorCode,
    sessionChanged,
    dispose,
  };
}
