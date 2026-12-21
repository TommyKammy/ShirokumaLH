import { quote } from "./client";
import { records, type View } from "./shared";
import { el, button, type Child } from "./ui";

export type AdminPage = "warehouses" | "roles" | "users" | "policies";
export type Row = Record<string, unknown>;

export function value(row: Row, key: string) {
  return String(row[key] ?? "");
}

export function owns(v: View, item: Row) {
  return v.session.active_roles.includes(value(item, "owner"));
}

export function nameOf(item: Row) {
  return ["database_name", "schema_name", "name"].map((k) => quote(value(item, k))).join(".");
}

// SHOW GRANTS と SHOW POLICY REFERENCES の修飾名を安全に再構成する。
// 引用符に含まれるピリオドや二重引用符も1つの識別子の一部。
export function nameParts(text: string, separator = "."): string[] {
  const names = [];
  for (let rest = text.trim(); ; ) {
    const part = /^(?:"((?:[^"]|"")+)"|([a-z_][\w$]*))/i.exec(rest);
    if (!part || names.length >= (separator === "." ? 3 : 128)) throw new Error("識別子の指定を確認してください。");
    names.push(part[1]?.replaceAll('""', '"') ?? part[2]!.toUpperCase());
    rest = rest.slice(part[0].length).trimStart();
    if (!rest) return names;
    if (!rest.startsWith(separator)) throw new Error("識別子の指定を確認してください。");
    rest = rest.slice(separator.length).trimStart();
  }
}

export function singleName(text: string) {
  const parts = nameParts(text);
  if (parts.length !== 1) throw new Error("名前を1つ指定してください。");
  return quote(parts[0]!);
}

export function panel(title: string, ...content: Child[]) {
  return el("section", "adm-panel", el("h2", "", title), ...content);
}

export function bar(...items: Child[]) {
  return el("div", "adm-bar", ...items);
}

export function details(label: string, ...content: Child[]) {
  const summary = el("summary", "", label);
  const section = el("details", "adm-more", summary, ...content);
  section.addEventListener("keydown", (event) => {
    // 変換の取り消しや子要素が処理した Esc では、入力中のフォームを閉じない。
    if (event.key !== "Escape" || event.isComposing || event.defaultPrevented || !section.open) return;
    event.preventDefault();
    section.open = false;
    summary.focus();
  });
  return section;
}

export async function read(v: View, sql: string) {
  const result = records(await v.client.sql(sql, { signal: v.signal }));
  v.signal.throwIfAborted();
  return result;
}

export function action(v: View, label: string, job: () => Promise<void>, cls = "btn") {
  const b = button(
    label,
    async () => {
      if (b.disabled || b.ariaDisabled === "true" || v.signal.aborted) return;
      // 確認ダイアログを Esc で閉じた時に起点のボタンにフォーカスを戻す。
      b.ariaDisabled = "true";
      try {
        await job();
      } catch (e) {
        if (!v.signal.aborted) v.error(e);
      } finally {
        b.ariaDisabled = null;
      }
    },
    cls,
  );
  return b;
}

// 遷移は旧画面の通知を消去する。新しい見出しと通知欄を設置してから表示する。
export function finish(v: View, page: AdminPage, message: string) {
  if (v.signal.aborted) return;
  v.go(page);
  v.notice(message);
}

export async function execute(v: View, page: AdminPage, label: string, sql: string) {
  if (!(await v.confirm(sql, label)) || v.signal.aborted) return;
  await v.client.sql(sql, { signal: v.signal });
  finish(v, page, "「" + label + "」を実行しました。");
}

export function command(v: View, page: AdminPage, label: string, sql: string, cls = "btn") {
  const button = action(v, label, () => execute(v, page, label, sql), cls);
  button.setAttribute("aria-description", sql);
  return button;
}

// 確認画面へ進んだ時点の配列を固定する。複数の文は文ごとに認可・監査される。
export function editor(
  v: View,
  page: AdminPage,
  label: string,
  fields: Child[],
  build: () => string[],
  run?: (sql: string[]) => Promise<void>,
) {
  const preview = el("pre", "adm-sql");
  preview.tabIndex = 0;
  preview.setAttribute("role", "region");
  preview.setAttribute("aria-label", "実行される SQL");
  const submit = el("button", "btn pri", label);
  const form = el(
    "form",
    "adm-form",
    el("div", "adm-fields", ...fields),
    el("div", "adm-caption", "実行されるSQL"),
    preview,
    bar(submit),
  );
  let busy = false;
  function update() {
    try {
      preview.textContent = build().join(";\n");
      submit.disabled = false;
    } catch (e) {
      preview.textContent = e instanceof Error ? e.message : "入力内容を確認してください。";
      submit.disabled = true;
    }
  }
  form.oninput = update;
  form.onchange = update;
  form.onsubmit = async (e) => {
    e.preventDefault();
    if (busy || v.signal.aborted) return;
    busy = true;
    submit.ariaDisabled = "true";
    try {
      const sql = build();
      if (run) await run(sql);
      else await execute(v, page, label, sql[0]!);
    } catch (error) {
      if (!v.signal.aborted) v.error(error);
    } finally {
      busy = false;
      submit.ariaDisabled = null;
      update();
    }
  };
  update();
  return form;
}
