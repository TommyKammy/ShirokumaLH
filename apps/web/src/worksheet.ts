import { compareButton } from "./compare";
import { basicSetup } from "codemirror";
import { sql } from "@codemirror/lang-sql";
import { HighlightStyle, defaultHighlightStyle, syntaxHighlighting } from "@codemirror/language";
import { EditorState, Prec } from "@codemirror/state";
import { EditorView, keymap, placeholder } from "@codemirror/view";
import { ApiError, type Client, type Result, quote } from "./client";
import { assistant } from "./assistant";
import { assistantErrorCode } from "./assistant-shape";
import { records, type Session, type Target, type View } from "./shared";
import { button, el, grid, input } from "./ui";

interface Sheet {
  baseline?: string;
  text: string;
  resume?: string;
  waiting?: string;
  busy?: boolean;
}
interface Book {
  sheets: Sheet[];
  index: number;
  finished?: (tab: Sheet, update: boolean, moved: boolean) => Promise<void>;
}

// 既定の強調色 #e40 は淡い背景でコントラスト不足になるため、同じタグ構成のまま濃い色へ差し替える。
const worksheetHighlightStyle = HighlightStyle.define(
  defaultHighlightStyle.specs.map((spec) => (spec.color === "#e40" ? { ...spec, color: "#b43500" } : spec)),
);

// エディタは同じログインの画面遷移だけをまたぐ。結果・SQL・資格情報はブラウザに永続化しない。
const books = new WeakMap<Client, Book>();
const opened = new WeakSet<View["params"]>();
const pageSize = 200;

function csvRow(row: unknown[]): string {
  return (
    row
      .map((cell) => {
        if (cell == null) return "";
        const raw = String(cell);
        // 引用符だけでは表計算ソフトが数式を実行しうる。負の数値は維持する。
        const unsafe = /^[\t\r\n]|^\s*[=+@\-＝＋＠－]/u.test(raw) && !/^-\d+(?:\.\d+)?(?:e[+-]?\d+)?$/i.test(raw);
        return '"' + (unsafe ? "'" : "") + raw.replaceAll('"', '""') + '"';
      })
      .join(",") + "\r\n"
  );
}

export async function csvBlob(client: Pick<Client, "page">, result: Result, signal: AbortSignal): Promise<Blob> {
  const parts: string[] = ["\ufeff", csvRow(result.columns)];
  let link = result.first;
  do {
    signal.throwIfAborted();
    // 1ページの結果を含めて先頭から再認可する。保存されなかった結果だけ初回を使う。
    const page = link ? await client.page(link) : result;
    if (
      page.queryId !== result.queryId ||
      page.columns.length !== result.columns.length ||
      page.columns.some((name, i) => name !== result.columns[i])
    )
      throw new Error("結果の列が一致しません。");
    parts.push(page.rows.map(csvRow).join(""));
    link = page.next;
  } while (link);
  signal.throwIfAborted();
  return new Blob(parts, { type: "text/csv;charset=utf-8" });
}

function objectBrowser(v: View, open: (text: string) => void) {
  const search = input("名前で絞り込む");
  search.id = "ws-filter";
  search.type = "search";
  const label = el("label", "muted", "オブジェクト");
  label.htmlFor = search.id;
  const tree = el("div", "ws-tree");
  const root = el("aside", "ws-browser", label, search, tree);
  root.setAttribute("aria-label", "オブジェクトブラウザ");
  let revision = 0;
  async function refresh(session: Session) {
    const current = ++revision;
    search.oninput = null;
    tree.replaceChildren(el("span", "muted", "読み込み中…"));
    try {
      const [dbs, schemas, tables, views] = await Promise.all(
        ["SHOW DATABASES", "SHOW SCHEMAS IN ACCOUNT", "SHOW TABLES IN ACCOUNT", "SHOW VIEWS IN ACCOUNT"].map(
          async (q) => records(await v.client.sql(q, { signal: v.signal })),
        ),
      );
      if (v.signal.aborted || current !== revision) return;
      function draw() {
        const filter = search.value.trim().toUpperCase();
        const match = (s: string) => s.toUpperCase().includes(filter);
        tree.replaceChildren();
        for (const { name: db } of dbs!) {
          const database = String(db);
          const branch = el("details", "ws-db", el("summary", "", database));
          branch.open = !!filter || session.database === database;
          for (const s of schemas!.filter((row) => row.database_name === db)) {
            const schema = String(s.name);
            const group = el("details", "", el("summary", "", schema));
            group.open = !!filter || (session.database === database && session.schema === schema);
            const matchParent = match(database) || match(schema);
            for (const [title, list] of [
              ["テーブル", tables!],
              ["ビュー", views!],
            ] as const) {
              const visible = list.filter(
                (t) => t.database_name === db && t.schema_name === schema && (matchParent || match(String(t.name))),
              );
              if (!visible.length) continue;
              group.append(el("div", "ws-group muted", title));
              for (const t of visible) {
                const target: Target = [database, schema, String(t.name)];
                const isTable = title === "テーブル";
                const item = button(
                  target[2],
                  () => {
                    if (isTable) v.go("table", { target });
                    else open("SELECT * FROM " + target.map(quote).join(".") + " LIMIT 100;");
                  },
                  "ws-item",
                );
                if (t.is_secure) item.append(el("span", "badge", "SECURE"));
                item.title = target.map(quote).join(".");
                group.append(item);
              }
            }
            if (matchParent || group.childElementCount > 1) branch.append(group);
          }
          if (match(database) || branch.childElementCount > 1) tree.append(branch);
        }
        if (!tree.childElementCount) tree.append(el("p", "muted", "表示できるオブジェクトがありません。"));
      }
      search.oninput = draw;
      draw();
    } catch (e) {
      if (v.signal.aborted || current !== revision) return;
      tree.replaceChildren(button("再読み込み", () => refresh(session)));
      v.error(e);
    }
  }
  return { root, refresh };
}

export function worksheet(v: View): void {
  if (v.signal.aborted) return;
  const book: Book = books.get(v.client) ?? { sheets: [], index: 0 };
  books.set(v.client, book);
  const { sql: draft, operationId: resume } = opened.has(v.params) ? {} : v.params;
  opened.add(v.params);
  const prior = resume ? book.sheets.findIndex((s) => s.waiting === resume || s.resume === resume) : -1;
  if (prior >= 0) {
    book.index = prior;
    const found = book.sheets[prior]!;
    found.resume = resume!;
    delete found.waiting;
  } else if (!book.sheets.length || draft !== undefined || resume) {
    book.index =
      book.sheets.push({
        text: draft ?? "",
        ...(draft && v.params.queryId && { baseline: v.params.queryId }),
        ...(resume && { resume }),
      }) - 1;
  }

  const tablist = el("div", "ws-tabs");
  tablist.setAttribute("role", "tablist");
  tablist.setAttribute("aria-label", "ワークシート");
  const plus = button("＋", () => add(""), "ws-tab");
  plus.setAttribute("aria-label", "ワークシートを追加");
  const tabbar = el("div", "ws-tabbar", tablist, plus);
  const run = button("実行", () => execute(false), "btn pri");
  run.setAttribute("aria-keyshortcuts", "Meta+Enter Control+Enter");
  const explain = button("EXPLAIN", () => execute(true));
  const context = el("span", "muted ws-context");
  const editorHost = el("div", "ws-editor");
  const status = el("div", "ws-status");
  status.setAttribute("role", "status");
  const output = el("div", "ws-output");
  let editor: EditorView;
  let revision = 0;
  let lastError: string | null = null;
  const sheet = () => book.sheets[book.index]!;
  const ai = assistant(v, { getSql: () => sheet().text });
  const toolbar = el("div", "ws-toolbar", run, explain, ai.toggle, context);
  const panel = el("section", "ws-panel", toolbar, editorHost, status, output);
  panel.id = "ws-panel";
  panel.setAttribute("role", "tabpanel");
  const objects = objectBrowser(v, add);
  v.root.replaceChildren(el("div", "ws", objects.root, el("div", "ws-body", tabbar, panel), ai.root));
  function updateContext(s: Session) {
    context.textContent = [[s.database, s.schema].filter(Boolean).join("."), s.role].filter(Boolean).join(" · ");
    void objects.refresh(s);
  }
  function add(text: string) {
    book.index = book.sheets.push({ text }) - 1;
    show();
    editor.focus();
  }
  function buttons() {
    const tab = sheet();
    run.disabled = explain.disabled = !!(tab.busy || tab.waiting);
    if (tab.resume) explain.disabled = true;
    run.replaceChildren(
      tab.resume ? "同じ操作 ID で再開" : "実行",
      el("kbd", "", /Mac|iPhone|iPad/.test(navigator.platform) ? "⌘↵" : "Ctrl+Enter"),
    );
  }
  function waiting(id: string) {
    status.replaceChildren(
      el("span", "badge b-amber", "結果未確認"),
      el("span", "mono", id),
      "同じ文を新たに実行する前に、操作の状態を確認してください。",
      button("状態を確かめる", () => v.go("operations", { operationId: id })),
    );
  }
  function show() {
    revision++;
    lastError = null;
    ai.setErrorCode(null);
    editor?.destroy();
    output.replaceChildren();
    status.replaceChildren();
    const tab = sheet();
    const selected = book.index;
    if (tab.waiting && !v.client.pending().includes(tab.waiting)) {
      delete tab.waiting;
      delete tab.resume;
    }
    buttons();
    if (tab.waiting) waiting(tab.waiting);
    else if (tab.resume)
      status.append("再開する操作 ID", el("span", "mono", tab.resume), "最初と同じ SQL を入力してください。");
    else if (tab.busy) status.append("実行中…");
    else if (tab.baseline)
      status.append("履歴から編集 · ? は値に置き換えてください。実行後に元の保存結果と比較できます。");
    tablist.replaceChildren(
      ...book.sheets.map((_, i) => {
        const control = button("ワークシート " + (i + 1), () => activate(i), "ws-tab");
        control.setAttribute("role", "tab");
        control.setAttribute("aria-selected", String(i === selected));
        control.setAttribute("aria-controls", panel.id);
        control.id = "ws-tab-" + i;
        control.tabIndex = i === selected ? 0 : -1;
        control.onkeydown = (e) => {
          const count = book.sheets.length;
          const to = { ArrowRight: (i + 1) % count, ArrowLeft: (i + count - 1) % count, Home: 0, End: count - 1 };
          if (Object.hasOwn(to, e.key)) {
            e.preventDefault();
            activate(to[e.key as keyof typeof to]);
          }
        };
        return control;
      }),
    );
    panel.setAttribute("aria-labelledby", "ws-tab-" + selected);
    editor = new EditorView({
      parent: editorHost,
      state: EditorState.create({
        doc: tab.text,
        extensions: [
          basicSetup,
          syntaxHighlighting(worksheetHighlightStyle),
          sql(),
          EditorView.lineWrapping,
          placeholder("SQL を入力して実行します"),
          EditorView.contentAttributes.of({ "aria-label": "SQL エディタ", tabindex: "0" }),
          EditorView.updateListener.of((update) => {
            if (update.docChanged) {
              tab.text = update.state.doc.toString();
              ai.editorChanged();
            }
          }),
          Prec.highest(
            keymap.of([
              {
                key: "Mod-Enter",
                run: () => {
                  void execute(false);
                  return true;
                },
              },
            ]),
          ),
        ],
      }),
    });
    ai.sheetChanged();
  }
  function activate(index: number) {
    if (book.index === index) return;
    book.index = index;
    show();
    (tablist.children[index] as HTMLButtonElement).focus();
  }
  async function execute(plan: boolean) {
    const tab = sheet();
    if (tab.busy || tab.waiting || (plan && tab.resume)) return;
    const { from, to } = editor.state.selection.main;
    const text = from === to ? tab.text : tab.text.slice(from, to);
    if (!text.trim()) {
      v.notice("SQL を入力してください。");
      editor.focus();
      return;
    }
    const request = plan ? "EXPLAIN " + text : text;
    const version = ++revision;
    const current = () => !v.signal.aborted && version === revision;
    tab.busy = true;
    let update = false;
    try {
      if (tab.resume) {
        const s = v.session;
        const note = [
          "操作 ID " + tab.resume,
          "ロール " + s.role,
          "セカンダリ " + s.secondary_roles,
          "ウェアハウス " + (s.warehouse ?? "未選択"),
          "データベース " + (s.database ?? "未選択"),
          "スキーマ " + (s.schema ?? "未選択"),
        ].join(" ／ ");
        if (!(await v.confirm(request, "操作を再開", note)) || !current()) return;
      }
      ai.invalidate();
      lastError = null;
      ai.setErrorCode(null);
      buttons();
      const start = performance.now();
      update = true;
      v.notice("");
      status.replaceChildren("実行中…");
      output.replaceChildren();
      const result = await v.client.sql(request, {
        pageSize,
        signal: v.signal,
        expected: v.session,
        ...(tab.resume && { operationId: tab.resume }),
      });
      delete tab.resume;
      update = result.route !== "warehouse" || result.operationId !== undefined;
      const elapsed = ((performance.now() - start) / 1000).toFixed(2);
      if (current()) showResult(result, elapsed, current, plan ? undefined : tab.baseline);
    } catch (e) {
      if (e instanceof ApiError && e.operationId) tab.waiting = e.operationId;
      if (current()) {
        if (tab.waiting) waiting(tab.waiting);
        else status.replaceChildren(el("span", "badge b-red", "失敗"), e instanceof ApiError ? e.code : "");
        v.error(e);
        lastError = assistantErrorCode(e);
        ai.setErrorCode(lastError);
      }
    } finally {
      delete tab.busy;
      // 送信後に画面を開き直した場合も、現在の画面へ完了と未決着の操作 ID を通知する。
      await book.finished?.(tab, update, !current());
    }
  }
  async function finished(tab: Sheet, update: boolean, moved: boolean) {
    if (v.signal.aborted) return;
    if (tab === sheet()) {
      buttons();
      if (moved) {
        if (tab.waiting) waiting(tab.waiting);
        else status.replaceChildren("別の画面を表示中に実行が終了しました。履歴から状態を確認できます。");
      }
    }
    // USE、権限の変更、DDL はワークシートからも送れる。
    if (update)
      try {
        const fresh = await v.refresh();
        if (!v.signal.aborted) {
          updateContext(fresh);
          ai.sessionChanged(fresh);
        }
      } catch (e) {
        if (!v.signal.aborted) v.error(e);
      }
  }

  function showResult(result: Result, elapsed: string, current: () => boolean, baseline?: string) {
    const history = button("クエリ履歴で開く", () =>
      v.go("history", result.queryId ? { queryId: result.queryId } : {}),
    );
    const save = button("CSVで保存", async () => {
      save.disabled = true;
      try {
        const blob = await csvBlob(v.client, result, v.signal);
        if (!current()) return;
        const link = el("a");
        link.href = URL.createObjectURL(blob);
        link.download = (result.queryId ?? "result") + ".csv";
        link.click();
        setTimeout(() => URL.revokeObjectURL(link.href), 1000);
      } catch (e) {
        if (current()) v.error(e);
      } finally {
        save.disabled = false;
      }
    });
    const count = el("span");
    status.replaceChildren(
      el("span", "badge b-green", "成功"),
      count,
      elapsed + " 秒",
      result.route === "warehouse" && v.session.warehouse ? el("span", "muted", v.session.warehouse) : "",
      el("span", "mono", result.queryId),
      ...(baseline && result.queryId && result.columns.length ? [compareButton(v, baseline, result, current)] : []),
      history,
      save,
    );
    function render(page: Result, seen = 0, offset = 0) {
      if (!current()) return;
      const slice = page.rows.slice(offset, offset + pageSize);
      const end = offset + slice.length;
      const last = seen + slice.length;
      count.textContent = seen || page.next || end < page.rows.length ? seen + 1 + "–" + last + " 行" : last + " 行";
      output.replaceChildren(
        page.columns.length
          ? grid(
              "実行結果",
              page.columns,
              slice.map((row) => row.map((val) => (val == null ? null : String(val)))),
            )
          : el("p", "empty", "文を実行しました。"),
      );
      if (end < page.rows.length || page.next) {
        const more = button("次のページ", async () => {
          more.disabled = true;
          try {
            if (end < page.rows.length) render(page, last, end);
            else if (page.next) render(await v.client.page(page.next), last);
            if (current()) output.querySelector<HTMLElement>(".scroll")?.focus();
          } catch (e) {
            if (current()) v.error(e);
          } finally {
            more.disabled = false;
          }
        });
        output.append(more);
      }
    }
    render(result);
  }
  book.finished = finished;
  v.signal.addEventListener(
    "abort",
    () => {
      if (book.finished === finished) delete book.finished;
      editor.destroy();
      ai.dispose();
    },
    { once: true },
  );
  show();
  updateContext(v.session);
}
