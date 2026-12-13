import { ApiError, literal, type Client } from "./client";
import { records, type View } from "./shared";
import { button, el, field, grid, input } from "./ui";

type Row = Record<string, unknown>;
const terminal = new Set(["COMMITTED", "FAILED", "ENDED_UNPUBLISHED"]);
const labels: Record<string, string> = {
  UNKNOWN: "結果不明",
  RUNNING: "実行中",
  PUBLISH_PENDING: "公開待ち",
  CHANGED_UNPUBLISHED: "変更済み・未公開",
  COMMITTED: "確定済み",
  FAILED: "失敗",
  ENDED_UNPUBLISHED: "未公開で終了",
  MISSING: "受付未確認",
};
const instructions: Record<string, string> = {
  RESEND: "同じ ID で再開",
  WAIT: "照合を待つ",
  ASK_ADMIN: "管理者へ確認",
  RETRY_WITH_NEW_ID: "再試行時は新しい ID",
  NONE: "完了",
};
const validId = /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
export function elapsed(value: unknown) {
  if (value == null) return "該当なし";
  const seconds = Number(value);
  return [Math.floor(seconds / 3600) + " 時間", (Math.floor(seconds / 60) % 60) + " 分", (seconds % 60) + " 秒"]
    .slice(seconds >= 3600 ? 0 : seconds >= 60 ? 1 : 2)
    .join(" ");
}

async function lookup(client: Client, id: string) {
  if (!validId.test(id)) throw new Error("UUIDv7 の操作 ID を入力してください。");
  const row = records(await client.sql("SHOW OPERATIONS ID = " + literal(id)))[0];
  if (!row || row.id !== id) throw new Error("操作の状態を確認できません。");
  if (terminal.has(String(row.state))) client.forget(id);
  return row;
}

// ブラウザを再起動したときに自動で行うのは、本人の ID に対する読み取りだけ。
export async function restore(client: Client) {
  const found: Row[] = [];
  for (const id of client.pending()) {
    try {
      found.push(await lookup(client, id));
    } catch (e) {
      if (!(e instanceof ApiError) || e.code !== "OBJECT_NOT_FOUND") throw e;
      found.push({ id, state: "MISSING" });
    }
  }
  return found;
}

export async function operations(v: View) {
  const { client, root, signal } = v;
  const admin = v.session.active_roles.includes("ACCOUNTADMIN");
  const find = input("UUIDv7", v.params.operationId);
  const list = el("div");
  const rows = records(await client.sql("SHOW OPERATIONS")).reverse();
  // 一覧の表示条件で確定行が隠れる場合も、結果を確認した本人の保留を解く。
  const states = new Map(rows.map((row) => [String(row.id), String(row.state)]));
  const missing: string[] = [];
  for (const id of client.pending()) {
    const state = states.get(id);
    if (!state) missing.push(id);
    else if (terminal.has(state)) client.forget(id);
  }
  for (const id of missing) {
    try {
      rows.unshift(await lookup(client, id));
    } catch (e) {
      if (!(e instanceof ApiError) || e.code !== "OBJECT_NOT_FOUND") throw e;
      rows.unshift({ id, state: "MISSING" });
    }
  }
  const metrics = el("div", "metrics");
  function metric(title: string, value: string) {
    metrics.append(el("div", "muted", title, el("strong", "", value)));
  }
  metric("未決着の操作", rows.filter((r) => !terminal.has(String(r.state))).length + " 件");
  if (admin) {
    const usage = records(await client.sql("SHOW LIMITS"));
    const amount = (name: string) => usage.find((r) => r.name === name)?.used;
    const bytes = amount("quarantined_storage");
    metric("回収を保留中", bytes == null ? "—" : Number(bytes).toLocaleString("ja-JP") + " バイト");
    metric("最も古い結果不明の操作", elapsed(amount("oldest_unsettled_operation")));
  }
  if (signal.aborted) return;
  const all = el("input");
  all.type = "checkbox";
  function resume(id: string) {
    const objectId = client.uploadTarget(id);
    if (objectId) v.go("table", { operationId: id, objectId });
    else v.go("worksheet", { operationId: id });
  }
  let checking = false;
  async function reconcile(id: string) {
    if (checking || signal.aborted) return;
    const sql = "ALTER OPERATION " + literal(id) + " RECONCILE";
    const wh = v.session.warehouse;
    if (!wh) throw new Error("再照合に使用するウェアハウスを選択してください。");
    if (
      !(await v.confirm(
        sql,
        "書き込み結果を再照合しますか？",
        wh + " で台帳の対象を確認します。停止中なら起動することがあります。",
      ))
    )
      return;
    checking = true;
    v.notice("照合中…　" + id);
    let result;
    try {
      result = await client.sql(sql, { signal });
    } finally {
      checking = false;
    }
    if (signal.aborted) return;
    v.go("operations", { operationId: id });
    v.notice("照合結果　" + String(result.rows[0]?.[1] ?? "状態を確認してください。"));
  }
  function display(data: Row[]) {
    const mine = new Set(client.pending());
    const cells = data.map((row) => {
      const id = String(row.id);
      const state = String(row.state);
      const next = String(row.next_action);
      const done = terminal.has(state);
      const action = el("div", "line", instructions[next] ?? "状態を再確認");
      if (validId.test(id)) {
        if ((next === "RESEND" || state === "MISSING") && mine.has(id)) {
          action.replaceChildren(button("同じ ID で再開", () => resume(id)));
        }
        if (admin && !done && state !== "MISSING") {
          action.append(button("再照合を確認", () => reconcile(id).catch(v.error), "btn pri"));
        }
      }
      return [
        el("span", "mono", id),
        String(row.kind ?? "—"),
        el("span", "badge " + (state === "COMMITTED" ? "b-green" : done ? "" : "b-amber"), labels[state] ?? state),
        row.accepted_on == null ? "—" : new Date(Number(row.accepted_on) / 1000).toLocaleString("ja-JP"),
        action,
      ];
    });
    list.replaceChildren(grid("操作の一覧", ["操作 ID", "種類", "状態", "受付", "次の操作"], cells));
  }
  const show = () => display(rows.filter((row) => all.checked || !terminal.has(String(row.state))));
  all.onchange = () => {
    serial++;
    find.value = "";
    show();
  };
  const form = el(
    "form",
    "line",
    field("操作 ID", find),
    el("button", "btn", "状態を確認"),
    el("label", "line", all, "決着済みも表示"),
    button("更新", () => v.go("operations")),
  );
  let serial = 0;
  async function check() {
    const id = find.value.trim().toLowerCase();
    const attempt = ++serial;
    if (!id) {
      show();
      return;
    }
    list.replaceChildren();
    try {
      const row = await lookup(client, id);
      if (attempt === serial) display([row]);
    } catch (e) {
      if (attempt !== serial) return;
      if (e instanceof ApiError && e.code === "OBJECT_NOT_FOUND" && client.pending().includes(id)) {
        display([{ id, state: "MISSING" }]);
      } else throw e;
    }
  }
  form.onsubmit = (e) => {
    e.preventDefault();
    void check().catch(v.error);
  };
  root.append(
    metrics,
    el(
      "section",
      "panel stack",
      el("h2", "", "未決着の操作"),
      el("p", "muted", "結果が不明な間は、新しい操作 ID で同じ書き込みを実行しないでください。"),
      form,
      list,
      el("p", "hint", "一覧と状態の確認でウェアハウスは起動しません。再開には元の SQL またはファイルを用意してください。"),
    ),
  );
  await check();
}
