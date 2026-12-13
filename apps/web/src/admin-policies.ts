import { quote } from "./client";
import type { View } from "./shared";
import { el, field, grid, input, select } from "./ui";
import {
  action,
  bar,
  command,
  details,
  editor,
  nameOf,
  nameParts,
  owns,
  panel,
  read,
  singleName,
  value,
  type Row,
} from "./admin-common";

type Kind = "MASKING POLICY" | "ROW ACCESS POLICY";
const kinds: Kind[] = ["MASKING POLICY", "ROW ACCESS POLICY"];
const title = (kind: Kind) => (kind === "MASKING POLICY" ? "マスキングポリシー" : "行アクセスポリシー");

function expression(area: HTMLTextAreaElement) {
  const body = area.value.trim();
  if (!body) throw new Error("本体の式を入力してください。");
  return body;
}

function area(text: string) {
  const node = el("textarea", "inp adm-code");
  node.rows = 4;
  node.value = text;
  return node;
}

function create(v: View, kind: Kind) {
  const schemas = v.session.policy_schemas.filter((s) => s.privileges.includes("CREATE " + kind));
  if (!schemas.length) return;
  const schema = select(schemas.map((s) => quote(s.database) + "." + quote(s.schema)));
  const name = input("POLICY_NAME");
  const args = input("値と型", "val VARCHAR");
  const masking = kind === "MASKING POLICY";
  const type = select(masking ? ["VARCHAR", "NUMBER", "BOOLEAN", "DATE", "DOUBLE", "BINARY"] : ["BOOLEAN"]);
  const body = area(masking ? "'***'" : "FALSE");
  return details(
    "＋ " + title(kind),
    editor(
      v,
      "policies",
      title(kind) + "を作成",
      [
        field("スキーマ", schema),
        field("名前", name),
        field("引数と型（SQL）", args),
        field("戻り値の型", type),
        field("本体の式（SQL）", body),
      ],
      () => {
        if (!args.value.trim()) throw new Error("引数と型を入力してください。");
        return [
          "CREATE " +
            kind +
            " " +
            schema.value +
            "." +
            singleName(name.value) +
            " AS (" +
            args.value.trim() +
            ") RETURNS " +
            type.value +
            " -> " +
            expression(body),
        ];
      },
    ),
  );
}

export function assignPolicy(kind: Kind, policy: string, target: string, columns: string, unset: boolean) {
  const fields = nameParts(columns, ",").map(quote);
  const table = "ALTER TABLE " + target;
  if (kind === "ROW ACCESS POLICY") {
    return (
      table +
      (unset ? " DROP ROW ACCESS POLICY " + policy : " ADD ROW ACCESS POLICY " + policy + " ON (" + fields.join(", ") + ")")
    );
  }
  const column = " MODIFY COLUMN " + fields[0];
  if (unset) return table + column + " UNSET MASKING POLICY";
  return table + column + " SET MASKING POLICY " + policy + (fields.length > 1 ? " USING (" + fields.join(", ") + ")" : "");
}

function attach(v: View, kind: Kind, policy: string, tables: Row[]) {
  if (!tables.length) return el("p", "muted", "割り当てに必要な OWNERSHIP を持つテーブルがありません。");
  const target = select(tables.map(nameOf));
  const columns = input(kind === "MASKING POLICY" ? "EMAIL" : "REGION");
  return details(
    "＋ 列に割り当てる",
    editor(
      v,
      "policies",
      "割り当てる",
      [field("テーブル", target), field("対象列（追加の引数はカンマ区切り）", columns)],
      () => [assignPolicy(kind, policy, target.value, columns.value, false)],
    ),
  );
}

function detach(v: View, kind: Kind, policy: string, ref: Row, tables: Row[]) {
  if (ref.ref_entity_domain !== "TABLE" || !ref.ref_entity_name || ref.releasable_after != null) return "—";
  const table = nameParts(value(ref, "ref_entity_name")).map(quote).join(".");
  if (!tables.some((t) => nameOf(t) === table)) return "—";
  const sql =
    kind === "MASKING POLICY"
      ? assignPolicy(kind, policy, table, quote(value(ref, "ref_column_name")), true)
      : "ALTER TABLE " + table + " DROP ROW ACCESS POLICY " + policy;
  return command(v, "policies", "解除", sql, "adm-link");
}

export async function policies(v: View, main: HTMLElement) {
  const nav = el("div", "adm-nav");
  const info = el("div", "adm-stack");
  const list = await Promise.all(kinds.map((kind) => read(v, "SHOW " + kind.slice(0, -1) + "IES IN ACCOUNT")));
  const tables = (await read(v, "SHOW TABLES IN ACCOUNT")).filter((r) => owns(v, r));
  const forms = el("div", "adm-stack", ...kinds.map((kind) => create(v, kind)));
  if (forms.childElementCount) main.append(forms);
  const items = new Map<Row, HTMLButtonElement>();
  let generation = 0;
  async function show(kind: Kind, item: Row) {
    for (const [key, b] of items) {
      if (key === item) b.setAttribute("aria-current", "true");
      else b.removeAttribute("aria-current");
    }
    const n = ++generation;
    const policy = nameOf(item);
    const owner = owns(v, item);
    info.replaceChildren();
    const [description, refs] = await Promise.all([
      read(v, "DESCRIBE " + kind + " " + policy),
      owner ? read(v, "SHOW POLICY REFERENCES FOR POLICY " + policy) : [],
    ]);
    if (n !== generation) return;
    const row = description[0];
    if (!row) return;
    const matches = refs.filter((r) => r.policy_kind === kind);
    const body = value(row, "body");
    const heading = panel(
      value(item, "name"),
      el("p", "muted", title(kind) + " ・ 所有者 " + value(item, "owner")),
      el("p", "adm-path", policy),
      el("h3", "", "本体"),
      el(
        "pre",
        "adm-sql",
        value(row, "signature") + " → " + value(row, "return_type") + "\n" + (body || "本体は所有者だけが閲覧できます。"),
      ),
    );
    if (owner && body) {
      const code = area(body);
      heading.append(
        details(
          "本体を編集",
          editor(v, "policies", "変更を適用", [field("本体の式（SQL）", code)], () => [
            "ALTER " + kind + " " + policy + " SET BODY -> " + expression(code),
          ]),
        ),
      );
      if (!matches.length)
        heading.append(bar(command(v, "policies", "DROP", "DROP " + kind + " " + policy, "btn adm-danger")));
      else heading.append(el("p", "muted", "削除するには先にすべての割り当てを解除してください。"));
    }
    const assigned = panel("割り当て", attach(v, kind, policy, tables));
    if (owner)
      assigned.append(
        grid(
          "ポリシーの割り当て",
          ["対象", "列", "条件に使う列", "理由", "解除可能日時", "操作"],
          matches.map((r) => [
            value(r, "ref_entity_name") || value(r, "ref_entity_id"),
            value(r, "ref_column_name") || "—",
            value(r, "ref_arg_column_names") || "—",
            value(r, "reason"),
            r.releasable_after ? new Date(Number(r.releasable_after) / 1000).toLocaleString("ja-JP") : "—",
            detach(v, kind, policy, r, tables),
          ]),
        ),
      );
    else assigned.append(el("p", "muted", "割り当て一覧は所有者だけが閲覧できます。"));
    info.append(heading, assigned);
  }
  for (const [i, kind] of kinds.entries()) {
    nav.append(el("h2", "", title(kind)));
    if (!list[i]?.length) nav.append(el("p", "muted", "表示できるポリシーはありません。"));
    for (const item of list[i]!) {
      const b = action(v, value(item, "name"), () => show(kind, item), "adm-item");
      b.append(el("small", "muted", value(item, "database_name") + "." + value(item, "schema_name")));
      nav.append(b);
      items.set(item, b);
    }
  }
  main.append(el("div", "adm-split", nav, info));
  const first = list.findIndex((rows) => rows.length > 0);
  if (first !== -1) await show(kinds[first]!, list[first]![0]!);
}
