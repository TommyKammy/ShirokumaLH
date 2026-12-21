import { action, nameParts, read } from "./admin-common";
import { literal, quote } from "./client";
import { stamp } from "./history";
import { modal, queryDialog, sqlBlock, warehouseNote } from "./inspect";
import { records, type Target, type View } from "./shared";
import { button, el, field, grid, input } from "./ui";

export const tableName = (target: Target) => target.map(quote).join(".");
export function cloneCommand(source: Target, destination: string) {
  const parts = nameParts(destination);
  if (parts.length !== 1) throw new Error("同じスキーマに作成するテーブル名を1つ指定してください。");
  const target: Target = [source[0], source[1], parts[0]!];
  if (target[2] === source[2]) throw new Error("複製元と異なるテーブル名を指定してください。");
  return { target, sql: "CREATE TABLE " + tableName(target) + " CLONE " + tableName(source) };
}

export const snapshotSql = (name: string) =>
  "SELECT COMMITTED_AT, OPERATION, USER_NAME, QUERY_ID\nFROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS(" +
  literal(name) +
  "))\nORDER BY COMMITTED_AT DESC, QUERY_ID DESC LIMIT 100";

function clone(v: View, source: Target, check: () => Promise<number>) {
  const name = input("複製先のテーブル名", source[2] + "_COPY");
  name.required = true;
  const preview = sqlBlock("");
  const create = el("button", "btn pri", "複製する");
  const form = el("form", "stack", field("複製先のテーブル名", name), preview, el("div", "line end", create));
  const dialog = modal(
    v,
    "テーブルを複製",
    el("p", "muted", "同じスキーマに現在のデータを複製します。既存のテーブルは上書きしません。"),
    form,
  );
  name.focus();
  name.select();
  function update() {
    try {
      const cmd = cloneCommand(source, name.value);
      preview.textContent = cmd.sql;
      create.disabled = false;
      return cmd;
    } catch (e) {
      preview.textContent = (e as Error).message;
      create.disabled = true;
      return null;
    }
  }
  name.addEventListener("input", update);
  update();
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const cmd = update();
    if (!cmd || !dialog.open) return;
    dialog.close();
    void change(v, cmd.sql, cmd.target, check, "テーブルを複製しました。").catch(v.error);
  });
}

async function change(v: View, sql: string, target: Target | undefined, check: () => Promise<number>, message: string) {
  const expectedVersion = await check();
  await v.client.sql(sql, { signal: v.signal, expected: v.session, expectedVersion });
  if (v.signal.aborted) return;
  v.go("table", target ? { target } : {});
  v.notice(message);
}

export function tableActions(
  v: View,
  actions: HTMLElement,
  target: Target,
  objectId: string,
  canSelect: boolean,
  canCreate: boolean,
  owner: boolean,
) {
  const name = tableName(target);
  async function check() {
    const fresh = await v.client.sql("DESCRIBE TABLE " + name, { signal: v.signal });
    if (fresh.version === undefined || fresh.objectId !== objectId)
      throw new Error("表示時とテーブルが異なります。一覧から選び直してください。");
    v.signal.throwIfAborted();
    return fresh.version;
  }
  if (canSelect && canCreate) actions.append(button("CLONE", () => clone(v, target, check)));
  const ddl = button("DDLを表示", () =>
    queryDialog(v, "DDLを表示", "SELECT GET_DDL('TABLE', " + literal(name) + ")", "ddl", check),
  );
  ddl.setAttribute("aria-description", warehouseNote(v));
  ddl.disabled = !v.session.warehouse;
  actions.append(ddl);
  if (owner)
    actions.append(
      action(
        v,
        "DROP",
        async () => {
          const sql = "DROP TABLE " + name;
          if (
            await v.confirm(
              sql,
              "テーブルを削除しますか？",
              "保持期間中はデータ一覧の「削除済み」から復元できます。保持期間が0日の場合は復元できません。",
            )
          )
            await change(v, sql, undefined, check, "テーブルを削除しました。");
        },
        "btn danger",
      ),
    );
  const pane = el("section", "stack travel");
  const result = el("div", "stack");
  const command = snapshotSql(name);
  const list = action(
    v,
    "変更を照会",
    async () => {
      result.replaceChildren(el("p", "muted", "照会中…"));
      try {
        await check();
        const rows = await read(v, command);
        const changes = grid(
          "直近の変更",
          ["時刻", "操作", "実行者", "クエリ ID", "照会"],
          rows.map((row) => {
            const id = String(row.query_id);
            const sql = "SELECT * FROM " + name + " AT(STATEMENT => " + literal(id) + ") LIMIT 100";
            const show = button("この時点を照会", () =>
              queryDialog(v, "この時点のデータ（先頭100行）", sql, "data", check),
            );
            show.setAttribute("aria-description", sql);
            const key = el("span", "mono snapshot-id", id);
            return [stamp(row.committed_at), String(row.operation ?? "—"), String(row.user_name ?? "—"), key, show];
          }),
        );
        result.replaceChildren(changes);
        changes.focus();
      } catch (e) {
        result.replaceChildren();
        throw e;
      }
    },
    "btn pri",
  );
  list.disabled = !canSelect || !v.session.warehouse;
  pane.append(
    el("div", "td-heading-row", el("h3", "", "Time Travel（直近の変更）"), list),
    el(
      "p",
      "hint",
      canSelect
        ? "保持期間内の確定済みの変更を最大100件表示します。" + warehouseNote(v)
        : "変更の照会には SELECT 権限が必要です。",
    ),
    el("details", "", el("summary", "", "照会する SQL"), sqlBlock(command)),
    result,
  );
  return pane;
}

type Row = Record<string, unknown>;
const history = "SHOW TABLES HISTORY IN ACCOUNT";
export function droppedTables(rows: Row[]) {
  const groups = new Map<string, Row>();
  const live = new Set<string>();
  for (const row of rows) {
    const key = JSON.stringify([row.database_name, row.schema_name, row.name]);
    if (row.dropped_on == null) live.add(key);
    else if (!groups.has(key) || Number(groups.get(key)?.dropped_on) < Number(row.dropped_on)) groups.set(key, row);
  }
  return Array.from(groups, ([key, row]) => ({ row, blocked: live.has(key) }));
}
export function deletedButton(v: View) {
  return action(v, "削除済み", async () => {
    const snapshot = await v.client.sql(history, { signal: v.signal });
    v.signal.throwIfAborted();
    const version = snapshot.version;
    if (version === undefined) throw new Error("削除履歴の版を確認できません。");
    const rows = droppedTables(records(snapshot));
    const table = grid(
      "削除済みのテーブル",
      ["テーブル", "削除日時", "所有者", "操作"],
      rows.map(({ row, blocked }) => {
        const target: Target = [String(row.database_name), String(row.schema_name), String(row.name)];
        const full = tableName(target);
        const restore = action(v, "UNDROP", async () => {
          const sql = "UNDROP TABLE " + full;
          if (!(await v.confirm(sql, "テーブルを復元しますか？", "同じ名前で最後に削除されたテーブルを復元します。")))
            return;
          dialog.close();
          await change(v, sql, target, async () => version, "テーブルを復元しました。");
        });
        return [
          full,
          new Date(Number(row.dropped_on) / 1000).toLocaleString("ja-JP"),
          String(row.owner ?? "—"),
          blocked
            ? "同名のテーブルがあります"
            : v.session.active_roles.includes(String(row.owner))
              ? restore
              : "所有権が必要です",
        ];
      }),
    );
    const dialog = modal(
      v,
      "削除済みのテーブル",
      el("p", "muted", "保持期間内で、同じ名前の最新の削除を表示します。"),
      table,
    );
  });
}
