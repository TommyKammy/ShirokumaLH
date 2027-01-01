import "./style.css";
import "./worksheet.css";
import "./table.css";
import "./admin.css";
import "./overview.css";
import { Client, ApiError, quote } from "./client";
import { brand, login, signOut } from "./login";
import { records, type View, type Page, type Params, type Session } from "./shared";
import { button, el, field, select } from "./ui";
import { menu } from "./access";
import { historyView } from "./history";
import { operations, restore } from "./operations";
import { overview } from "./overview";
import { connections } from "./connections";
import { trace } from "./trace";

const titles: Record<Page, string> = {
  overview: "運用概要",
  connections: "接続と復旧",
  trace: "クエリ追跡",
  worksheet: "ワークシート",
  quality: "品質とリネージュ",
  history: "クエリ履歴",
  operations: "操作の確認",
  table: "データ",
  upload: "ファイルの取り込み",
  warehouses: "ウェアハウス",
  roles: "ロールとユーザー",
  users: "ユーザー",
  policies: "ポリシー",
  audit: "監査ログ",
};
const icons: Record<string, string> = {
  overview: "M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z",
  connections:
    "M9.5 14.5 14.5 9.5M7.2 12.3 5.6 13.9a3.5 3.5 0 0 0 4.9 4.9l1.6-1.6M16.8 11.7l1.6-1.6a3.5 3.5 0 0 0-4.9-4.9l-1.6 1.6",
  trace: "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zM11 8.5v5M8.5 11h5",
  worksheet: "M4 5h16v14H4zM8 9l3 3-3 3m5 0h3",
  quality: "M4 4h16v16H4zM7 12l3 3 7-7",
  history: "M12 8v4l3 2M20 12a8 8 0 1 1-16 0 8 8 0 1 1 16 0",
  operations: "M5 3h14v18H5zM9 8h6m-6 6 2 2 5-5",
  table: "M5 6c0-4 14-4 14 0s-14 4-14 0v12c0 4 14 4 14 0V6M5 12c0 4 14 4 14 0",
  warehouses: "M4 4h16v6H4zM4 14h16v6H4zM7 7h2m-2 10h2",
  roles: "M9 4a4 4 0 1 1 0 8 4 4 0 1 1 0-8M2 21a7 7 0 0 1 14 0M16 5q7 3 0 7m2 3q4 1 4 6",
  users: "M12 4a4 4 0 1 1 0 8 4 4 0 1 1 0-8M4 21a8 8 0 0 1 16 0",
  policies: "M12 3l7 3v5c0 5-3 8-7 10-4-2-7-5-7-10V6zM9 11l2 2 4-4",
  audit: "M6 3h9l4 4v14H6zM9 12h7M9 16h7M9 8h3",
};

function confirmation(signal: AbortSignal, sql: string, title = "この SQL を実行しますか？", note?: string) {
  if (signal.aborted) return Promise.resolve(false);
  const heading = el("h1", "", title);
  heading.id = "confirm-title";
  const cancel = el("button", "btn", "キャンセル");
  cancel.autofocus = true;
  const submit = el("button", "btn pri", sql.startsWith("ALTER OPERATION ") ? "再照合する" : "実行する");
  submit.value = "run";
  const form = el("form", "line end", cancel, submit);
  form.method = "dialog";
  const preview = el("pre", "sql", sql);
  preview.tabIndex = 0;
  preview.setAttribute("role", "region");
  preview.setAttribute("aria-label", "実行する SQL");
  const modal = el("dialog", "", heading, note && el("p", "muted", note), preview, form);
  modal.setAttribute("aria-labelledby", heading.id);
  document.body.append(modal);
  return new Promise<boolean>((resolve) => {
    const close = () => modal.close();
    signal.addEventListener("abort", close, { once: true });
    modal.onclose = () => {
      signal.removeEventListener("abort", close);
      modal.remove();
      resolve(!signal.aborted && modal.returnValue === "run");
    };
    modal.showModal();
  });
}

function context(v: View, page: Page) {
  const s = v.session;
  const group = el("div", "line context");
  async function change(sql: string) {
    await v.client.sql(sql, { signal: v.signal });
    if (!v.signal.aborted) v.go(page, v.params);
  }
  function add(kind: string, label: string, values: string[], value: string | null) {
    const choosing = select(values);
    const initial = value ? values.indexOf(value) : -1;
    if (initial < 0) {
      const hint = new Option(value ?? "未選択", "");
      hint.disabled = true;
      choosing.add(hint, 0);
      choosing.selectedIndex = 0;
    } else choosing.selectedIndex = initial;
    choosing.setAttribute("aria-label", label);
    choosing.onchange = () => {
      const previous = initial < 0 ? 0 : initial;
      const name = choosing.value;
      const sql =
        kind === "SECONDARY ROLES"
          ? name
          : kind === "SCHEMA" && s.database
            ? quote(s.database) + "." + quote(name)
            : quote(name);
      choosing.disabled = true;
      void change("USE " + kind + " " + sql).catch((e) => {
        choosing.selectedIndex = previous;
        choosing.disabled = false;
        v.error(e);
      });
    };
    group.append(el("label", "chip", label, choosing));
  }
  add("ROLE", "ロール", s.available_roles, s.role);
  add(
    "SECONDARY ROLES",
    "セカンダリ",
    ["ALL", "NONE"],
    Array.isArray(s.secondary_roles) ? s.secondary_roles.join(", ") : s.secondary_roles,
  );
  add(
    "WAREHOUSE",
    "ウェアハウス",
    s.warehouses.filter((w) => w.privileges.includes("USAGE")).map((w) => w.name),
    s.warehouse,
  );
  if (page === "worksheet" || page === "table" || page === "roles" || page === "policies") {
    async function more() {
      const read = async (sql: string) =>
        records(await v.client.sql(sql, { signal: v.signal })).map((row) => String(row.name));
      add("DATABASE", "データベース", await read("SHOW DATABASES"), s.database);
      if (s.database) add("SCHEMA", "スキーマ", await read("SHOW SCHEMAS IN DATABASE " + quote(s.database)), s.schema);
    }
    void more().catch(v.error);
  }
  return group;
}

class Workbench extends HTMLElement {
  private client?: Client;
  private active = new AbortController();
  private userMenu = el("nav", "side");
  private main = el("main", "main");
  private status = el("div", "feedback");
  connectedCallback() {
    this.start();
  }
  disconnectedCallback() {
    this.stop();
  }
  private stop() {
    this.active.abort();
    this.client?.close();
  }
  private start(message = "") {
    this.stop();
    document.title = "ログイン — ShirokumaLH";
    login(
      this,
      async (token, userId) => {
        const client = new Client(token, userId, () =>
          this.start("セッションが切れました。もう一度ログインしてください。"),
        );
        this.client = client;
        this.userMenu.setAttribute("aria-label", "メインメニュー");
        this.status.setAttribute("role", "status");
        this.userMenu.replaceChildren();
        this.main.replaceChildren();
        this.status.replaceChildren();
        this.replaceChildren(el("div", "shell", this.userMenu, this.main));
        await this.open("worksheet");
        if (client.pending().length) {
          try {
            const rows = await restore(client);
            if (this.client === client && this.main.isConnected) {
              this.status.replaceChildren(
                "前回の操作を確認しました。",
                button("操作の確認", () => this.open("operations"), "link"),
              );
              for (const row of rows) this.status.append(el("p", "mono", String(row.id) + "　" + String(row.state)));
            }
          } catch (e) {
            if (this.client === client) this.failure(e);
          }
        }
      },
      message,
    );
  }
  private failure(e: unknown) {
    const error = e instanceof ApiError ? e : null;
    const text =
      error?.code === "STALE_TABLE_SELECTION"
        ? "確認後にアカウントの状態が変わったため、操作を中止しました。最新の一覧から選び直してください。"
        : error?.code === "OPERATION_ID_CLOCK_SKEW"
          ? "端末の時計が進んでいます。日付と時刻を確認してください。"
          : error?.code === "OPERATION_ID_EXPIRED"
            ? "操作 ID の受付期限が過ぎました。再実行する前に操作の状態を確認してください。"
            : error?.code === "OBJECT_NOT_FOUND"
              ? "対象が存在しないか、アクセス権限がありません。"
              : error?.code === "POLICY_VIOLATION"
                ? "ポリシーにより書き込めません。入力と現在のロールを確認してください。"
                : error?.code === "WAREHOUSE_SUSPENDED"
                  ? "ウェアハウスが停止中です。起動するか、使用できるウェアハウスに切り替えてください。"
                  : error?.code === "INSUFFICIENT_PRIVILEGES"
                    ? "権限がありません。現在のロールを確認してください。"
                    : e instanceof Error
                      ? e.message
                      : "操作できませんでした。";
    this.status.replaceChildren(el("span", "danger", (error ? error.code + "　" : "") + text));
    const id = error?.operationId;
    if (id)
      this.status.append(
        el("p", "mono", "操作 ID　" + id),
        button("状態を確認", () => this.open("operations", { operationId: id }), "link"),
      );
    const queryId = error?.queryId;
    if (queryId)
      this.status.append(
        el("p", "mono", "クエリ ID　" + queryId),
        button("クエリ追跡", () => this.open("trace", { queryId }), "link"),
      );
  }
  private nav(session: Session, page: Page) {
    const nav = this.userMenu;
    const ops = el("div", "nav"),
      group = el("div", "nav"),
      management = el("div", "nav");
    for (const name of menu(session)) {
      const item = button(titles[name], () => this.open(name), "nav-item");
      const icon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      icon.setAttribute("viewBox", "0 0 24 24");
      icon.setAttribute("aria-hidden", "true");
      const path = document.createElementNS(icon.namespaceURI, "path");
      path.setAttribute("d", icons[name] ?? "");
      icon.append(path);
      item.prepend(icon);
      if (page === name || (page === "upload" && name === "table")) item.setAttribute("aria-current", "page");
      (["overview", "connections", "trace"].includes(name)
        ? ops
        : ["worksheet", "history", "quality", "operations", "table"].includes(name)
          ? group
          : management
      ).append(item);
    }
    const logout = button("ログアウト", () => signOut().catch((e) => this.failure(e)), "link");
    nav.replaceChildren(
      brand(),
      el("div", "", el("p", "navh", "運用"), ops),
      el("div", "", el("p", "navh", "ワークベンチ"), group),
    );
    if (management.childElementCount) nav.append(el("div", "", el("p", "navh", "管理"), management));
    const user = el("strong", "", session.user);
    user.title = session.user;
    nav.append(el("div", "me", el("span", "av", session.user.slice(0, 2)), el("div", "", user, logout)));
  }
  private async open(page: Page, params: Params = {}) {
    const client = this.client;
    if (!client) return;
    this.active.abort();
    this.active = new AbortController();
    const signal = this.active.signal;
    this.status.replaceChildren();
    const root = el("div", "content");
    const heading = el("h1", "", titles[page]);
    heading.tabIndex = -1;
    const top = el("header", "top", heading);
    const error = (e: unknown) => {
      if (!signal.aborted) this.failure(e);
    };
    this.main.replaceChildren(top, this.status, root);
    this.userMenu.replaceChildren(brand());
    document.title = titles[page] + " — ShirokumaLH";
    try {
      const session = await client.session();
      if (signal.aborted) return;
      if (page !== "upload" && !menu(session).includes(page)) {
        await this.open("worksheet");
        this.failure(new Error("権限が変わったため元の画面を閉じました。"));
        return;
      }
      const v: View = {
        session,
        root,
        client,
        signal,
        params,
        error,
        notice: (message) => {
          if (this.client === client) this.status.textContent = message;
        },
        go: (name, p) => {
          if (!signal.aborted) void this.open(name, p);
        },
        confirm: (sql, title, note) => confirmation(signal, sql, title, note),
        refresh: async () => {
          const updated = await client.session();
          signal.throwIfAborted();
          v.session = updated;
          this.nav(updated, page);
          top.replaceChildren(heading, context(v, page));
          return updated;
        },
      };
      this.nav(session, page);
      top.append(context(v, page));
      heading.focus();
      switch (page) {
        case "overview":
          return await overview(v);
        case "connections":
          return await connections(v);
        case "trace":
          return await trace(v);
        case "worksheet":
          return await (await import("./worksheet")).worksheet(v);
        case "quality":
          return (await import("./quality")).qualityView(v);
        case "history":
        case "audit":
          return await historyView(v, page === "audit");
        case "operations":
          return await operations(v);
        case "table":
        case "upload":
          return await (await import("./table"))[page](v);
        default:
          return await (await import("./admin")).admin(v, page);
      }
    } catch (e) {
      if (!signal.aborted && !this.userMenu.querySelector("button")) {
        this.userMenu.append(
          button("再接続", () => this.open("worksheet")),
          button("ログアウト", () => signOut().catch(error)),
        );
      }
      error(e);
    }
  }
}
customElements.define("shirokuma-workbench", Workbench);
