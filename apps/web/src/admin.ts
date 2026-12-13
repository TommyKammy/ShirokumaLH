import { literal, quote } from "./client";
import { menu } from "./access";
import type { View } from "./shared";
import { button, el, field, grid, input, select } from "./ui";
import {
  action,
  bar,
  command,
  details,
  editor,
  panel,
  read,
  singleName,
  value,
  type AdminPage,
  type Row,
} from "./admin-common";
import { roles, users } from "./admin-roles";
import { policies } from "./admin-policies";

export async function admin(v: View, page: AdminPage) {
  const allowed = menu(v.session);
  if (!allowed.includes(page)) throw new Error("この画面に必要な権限がありません。");
  const main = el("div", "adm");
  if (allowed.includes("roles") && allowed.includes("users") && (page === "roles" || page === "users")) {
    const tabs = bar();
    for (const [key, title] of [
      ["roles", "ロール"],
      ["users", "ユーザー"],
    ] as const) {
      const tab = button(title, () => v.go(key), "adm-tab");
      if (key === page) tab.setAttribute("aria-current", "page");
      tabs.append(tab);
    }
    main.append(tabs);
  }
  v.root.replaceChildren(main);
  await { warehouses, roles, users, policies }[page](v, main);
}

function numberField(n: string, min: number) {
  const box = input("", n);
  box.type = "number";
  box.min = String(min);
  box.required = true;
  return box;
}

function settings(v: View, item?: Row, params: Row[] = []) {
  const name = input("ANALYST_WH");
  name.required = true;
  const sizes = ["XSMALL", "SMALL", "MEDIUM"];
  const currentSize = item ? value(item, "size") : "XSMALL";
  if (!sizes.includes(currentSize)) sizes.push(currentSize);
  const size = select(sizes, currentSize);
  const suspend = numberField(String(item ? (item.auto_suspend ?? 0) : 60), 0);
  const limit = numberField(String(item?.max_concurrency_level ?? 8), 1);
  const resume = select(["TRUE", "FALSE"], item?.auto_resume === false ? "FALSE" : "TRUE");
  const fields = [
    !item && field("名前", name),
    field("サイズ", size),
    field("自動停止（秒）", suspend),
    field("同時実行の上限", limit),
    field("自動起動", resume),
  ];
  const controls = [
    ["WAREHOUSE_SIZE", size],
    ["AUTO_RESUME", resume],
    ["AUTO_SUSPEND", suspend],
    ["MAX_CONCURRENCY_LEVEL", limit],
  ] as const;
  const timeouts: [string, HTMLInputElement][] = [];
  for (const [key, label] of [
    ["STATEMENT_TIMEOUT_IN_SECONDS", "文のタイムアウト（秒）"],
    ["STATEMENT_QUEUED_TIMEOUT_IN_SECONDS", "キュー待ちの上限（秒）"],
  ] as const) {
    const param = params.find((p) => p.key === key);
    if (!param) continue;
    const box = numberField(String(param?.value ?? 0), 0);
    fields.push(field(label, box));
    timeouts.push([key, box]);
  }
  const all = [...controls, ...timeouts];
  const before = new Map(all.map(([k, f]) => [k, f.value]));
  return editor(v, "warehouses", item ? "変更を適用" : "ウェアハウスを作成", fields, () => {
    const prefix = item
      ? "ALTER WAREHOUSE " + quote(value(item, "name")) + " SET "
      : "CREATE WAREHOUSE " + singleName(name.value) + " WITH INITIALLY_SUSPENDED = TRUE ";
    const changes = all.filter(([k, f]) =>
      item ? before.get(k) !== f.value : !k.startsWith("STATEMENT_") || f.value !== "0",
    );
    if (!changes.length) throw new Error("変更した項目の SQL が表示されます。");
    if (suspend.valueAsNumber > 0 && suspend.valueAsNumber < 60)
      throw new Error("自動停止は60秒以上、または0秒で無効にします。");
    return [prefix + changes.map(([k, f]) => k + " = " + f.value).join(" ")];
  });
}

// SHOW WAREHOUSES は開始時刻をマイクロ秒、前回の重複時間をミリ秒で返す。
export function resizeOverlap(w: Row) {
  return [
    w.resize_overlap_since == null ? "—" : new Date(Number(w.resize_overlap_since) / 1000).toLocaleString("ja-JP"),
    w.last_resize_overlap_ms == null ? "—" : Number(w.last_resize_overlap_ms).toLocaleString("ja-JP") + " ms",
  ];
}

async function warehouses(v: View, main: HTMLElement) {
  const list = await read(v, "SHOW WAREHOUSES");
  const privileges = (w: Row) => v.session.warehouses.find((x) => x.name === w.name);
  const selected = el("div", "adm-stack");
  const commands = (w: Row) => {
    const stopped = w.state === "SUSPENDED";
    return command(
      v,
      "warehouses",
      stopped ? "起動" : "一時停止",
      "ALTER WAREHOUSE " + quote(value(w, "name")) + (stopped ? " RESUME" : " SUSPEND"),
    );
  };
  let generation = 0;
  async function show(w: Row) {
    const n = ++generation;
    const name = value(w, "name");
    const target = privileges(w);
    const has = (priv: string) => !!target?.privileges.includes(priv);
    selected.replaceChildren();
    const [params, active] = await Promise.all([
      has("MODIFY") ? read(v, "SHOW PARAMETERS IN WAREHOUSE " + quote(name)) : [],
      has("OPERATE") || has("MONITOR") ? v.client.active() : [],
    ]);
    if (n !== generation || v.signal.aborted) return;
    if (has("OPERATE") || has("MONITOR")) {
      const queries = active.filter((q) => q.warehouse_id === target?.warehouse_id);
      selected.append(
        panel(
          name + " で実行中のクエリ",
          el("p", "muted", "自分のクエリと、OPERATE 権限で中断できるクエリを表示します。"),
          grid(
            "実行中のクエリ",
            ["クエリ ID", "クエリタグ", "操作"],
            queries.map((q) => [
              q.query_id,
              q.query_tag || "—",
              command(v, "warehouses", "中断", "SELECT SYSTEM$CANCEL_QUERY(" + literal(q.query_id) + ")"),
            ]),
          ),
        ),
      );
    }
    if (has("MODIFY") || has("OPERATE")) {
      selected.append(
        panel(
          name + " ・ " + value(w, "state"),
          has("MODIFY") && el("p", "muted", "新しいサイズは次のクエリから適用されます。自動停止は0秒で無効になります。"),
          has("MODIFY") && settings(v, w, params),
          has("OPERATE") &&
            bar(
              commands(w),
              command(
                v,
                "warehouses",
                "すべてのクエリを中断",
                "ALTER WAREHOUSE " + quote(name) + " ABORT ALL QUERIES",
                "btn adm-danger",
              ),
            ),
        ),
      );
    }
  }
  if (v.session.create_privileges.includes("CREATE WAREHOUSE")) {
    main.append(details("＋ ウェアハウスを作成", el("p", "muted", "停止状態で作成します。"), settings(v)));
  }
  const manageable = (w: Row) => privileges(w)?.privileges.some((p) => p !== "USAGE");
  main.append(
    panel(
      "ウェアハウス",
      el("p", "muted", "サイズ変更時に新旧のインスタンスが同時に稼働する間は、両方に費用がかかります。"),
      grid(
        "ウェアハウス",
        [
          "名前",
          "状態",
          "サイズ",
          "自動停止",
          "自動起動",
          "同時実行の上限",
          "同時稼働の開始",
          "前回の同時稼働時間",
          "所有者",
          "操作",
        ],
        list.map((w) => [
          manageable(w) ? action(v, value(w, "name"), () => show(w), "adm-link") : value(w, "name"),
          el("span", w.state === "STARTED" ? "adm-live" : "muted", value(w, "state")),
          value(w, "size"),
          w.auto_suspend ? value(w, "auto_suspend") + " 秒" : "オフ",
          w.auto_resume ? "オン" : "オフ",
          value(w, "max_concurrency_level"),
          ...resizeOverlap(w),
          value(w, "owner"),
          privileges(w)?.privileges.includes("OPERATE") ? commands(w) : "—",
        ]),
      ),
    ),
    selected,
  );
  const first = list.find((w) => manageable(w) && w.name === v.session.warehouse) ?? list.find(manageable);
  if (first) await show(first);
}
