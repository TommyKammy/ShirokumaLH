import { ApiError, literal, quote } from "./client";
import type { View } from "./shared";
import { button, el, field, grid, input, select } from "./ui";
import {
  action,
  bar,
  command,
  details,
  editor,
  finish,
  nameParts,
  owns,
  panel,
  read,
  singleName,
  value,
  type Row,
} from "./admin-common";

const targets: Record<string, string[]> = {
  TABLE: ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES"],
  VIEW: ["SELECT", "REFERENCES"],
  DATABASE: ["USAGE", "CREATE SCHEMA", "MODIFY", "MONITOR"],
  SCHEMA: ["USAGE", "CREATE TABLE", "CREATE VIEW", "CREATE MASKING POLICY", "CREATE ROW ACCESS POLICY"],
  WAREHOUSE: ["USAGE", "MODIFY", "OPERATE", "MONITOR"],
  ACCOUNT: [
    "CREATE USER",
    "CREATE ROLE",
    "CREATE WAREHOUSE",
    "CREATE DATABASE",
    "MANAGE GRANTS",
    "APPLY MASKING POLICY",
    "APPLY ROW ACCESS POLICY",
    "MONITOR EXECUTION",
    "MONITOR USAGE",
  ],
  "MASKING POLICY": ["APPLY"],
  "ROW ACCESS POLICY": ["APPLY"],
  USER: ["MONITOR"],
};

function grants(v: View) {
  return v.session.account_privileges.includes("MANAGE GRANTS");
}

function grantPrivilege(v: View, role: string) {
  const kind = select(Object.keys(targets));
  const privilege = select(targets.TABLE!);
  const scope = select(["個別", "今後作られるもの（スキーマ）", "今後作られるもの（データベース）"]);
  const name = input("DB.SCHEMA.NAME");
  const option = input();
  option.type = "checkbox";
  kind.oninput = () => {
    privilege.replaceChildren(...targets[kind.value]!.map((p) => new Option(p, p)));
    scope.disabled = !["TABLE", "VIEW"].includes(kind.value);
    scope.selectedIndex = 0;
    name.disabled = kind.value === "ACCOUNT";
  };
  return editor(
    v,
    "roles",
    "権限を付与",
    [
      field("種類", kind),
      field("権限", privilege),
      field("対象", scope),
      field("オブジェクト名または範囲", name),
      field("再付与を許可", option),
    ],
    () => {
      const target =
        scope.selectedIndex === 0
          ? kind.value
          : "FUTURE " + kind.value + "S IN " + (scope.selectedIndex === 1 ? "SCHEMA" : "DATABASE");
      const suffix = target === "ACCOUNT" ? "" : " " + nameParts(name.value).map(quote).join(".");
      return [
        "GRANT " +
          privilege.value +
          " ON " +
          target +
          suffix +
          " TO ROLE " +
          role +
          (option.checked ? " WITH GRANT OPTION" : ""),
      ];
    },
  );
}

export function revokeText(row: Row, role: string, future: boolean) {
  const type = value(row, future ? "grant_on" : "granted_on");
  const name = value(row, "name");
  const priv = value(row, "privilege");
  if (!Object.hasOwn(targets, type) || !targets[type]?.includes(priv)) return;
  let object = type;
  if (future) {
    if (!["TABLE", "VIEW"].includes(type) || !name.endsWith(".<" + type + ">")) return;
    const path = nameParts(name.slice(0, -type.length - 3));
    if (path.length > 2) return;
    object = "FUTURE " + type + "S IN " + (path.length === 1 ? "DATABASE" : "SCHEMA") + " " + path.map(quote).join(".");
  } else if (type !== "ACCOUNT") {
    object += " " + nameParts(name).map(quote).join(".");
  }
  return "REVOKE " + priv + " ON " + object + " FROM ROLE " + quote(role);
}

// SHOW GRANTS TO ROLE には、そのロールが所有するロールも含まれる。
// 権限を継承するのは GRANT ROLE で付与されたものだけ。
export function splitRoleGrants(rows: Row[]) {
  const inherited: Row[] = [];
  const privileges: Row[] = [];
  for (const row of rows) {
    if (row.granted_on === "ROLE" && row.privilege === "USAGE") inherited.push(row);
    else privileges.push(row);
  }
  return { inherited, privileges };
}

export async function roles(v: View, main: HTMLElement) {
  const rows = await read(v, "SHOW ROLES");
  if (v.session.create_privileges.includes("CREATE ROLE")) {
    const name = input("ANALYST");
    main.append(
      details(
        "＋ ロールを作成",
        editor(v, "roles", "ロールを作成", [field("ロール名", name)], () => ["CREATE ROLE " + singleName(name.value)]),
      ),
    );
  }
  const list = el("div", "adm-nav");
  const info = el("div", "adm-stack");
  const inspectable = (r: Row) => grants(v) || owns(v, r) || v.session.active_roles.includes(value(r, "name"));
  const items = new Map<Row, HTMLButtonElement>();
  let generation = 0;
  async function show(row: Row) {
    for (const [key, b] of items) {
      if (key === row) b.setAttribute("aria-current", "true");
      else b.removeAttribute("aria-current");
    }
    const n = ++generation;
    const name = value(row, "name");
    const role = quote(name);
    const canGrantRole = grants(v) || owns(v, row);
    info.replaceChildren();
    const [direct, parents, future] = await Promise.all([
      read(v, "SHOW GRANTS TO ROLE " + role),
      read(v, "SHOW GRANTS OF ROLE " + role),
      read(v, "SHOW FUTURE GRANTS TO ROLE " + role),
    ]);
    if (n !== generation) return;
    const heading = panel(
      name,
      el(
        "p",
        "muted",
        "所有者 " + value(row, "owner") + " ・ 付与されたユーザー " + value(row, "assigned_to_users") + " 人",
      ),
      row.in_sysadmin_hierarchy === "N" && el("p", "adm-warn", "SYSADMIN の階層外にあるロールです。"),
    );
    if (canGrantRole) {
      const type = select(["USER", "ROLE"]);
      const target = input("付与先の名前");
      heading.append(
        details(
          "ロールを付与",
          editor(v, "roles", "ロールを付与", [field("付与先の種類", type), field("付与先", target)], () => [
            "GRANT ROLE " + role + " TO " + type.value + " " + singleName(target.value),
          ]),
        ),
      );
    }
    if (grants(v)) heading.append(details("権限を付与", grantPrivilege(v, role)));
    const table = (rows: Row[], future: boolean) =>
      grid(
        future ? "将来の付与" : "権限",
        ["権限", "種類", "オブジェクト", "再付与", "付与者", "操作"],
        rows.map((r) => {
          const sql = grants(v) && revokeText(r, name, future);
          return [
            value(r, "privilege"),
            value(r, future ? "grant_on" : "granted_on"),
            value(r, "name"),
            r.grant_option ? "可" : "—",
            value(r, "granted_by") || "—",
            sql ? command(v, "roles", "取り消す", sql, "adm-link") : "—",
          ];
        }),
      );
    const { inherited, privileges } = splitRoleGrants(direct);
    const hierarchy = panel(
      "継承元のロール",
      grid(
        "継承元のロール",
        ["ロール", "付与者"],
        inherited.map((r) => [value(r, "name"), value(r, "granted_by")]),
      ),
    );
    if (inherited.length) {
      const inheritedGrants = el("div");
      hierarchy.append(
        action(
          v,
          "継承した権限も表示",
          async () => {
            const seen = new Set([name]);
            const queue = inherited.slice();
            const found: string[][] = [];
            while (queue.length) {
              const [source] = nameParts(value(queue.pop()!, "name"));
              if (!source || seen.has(source) || !rows.some((r) => r.name === source && inspectable(r))) continue;
              seen.add(source);
              const permissions = await read(v, "SHOW GRANTS TO ROLE " + quote(source));
              if (n !== generation) return;
              const next = splitRoleGrants(permissions);
              for (const role of next.inherited) queue.push(role);
              for (const grant of next.privileges) {
                found.push([source, value(grant, "privilege"), value(grant, "granted_on"), value(grant, "name")]);
              }
            }
            inheritedGrants.replaceChildren(grid("閲覧できた継承元の権限", ["継承元", "権限", "種類", "対象"], found));
          },
          "adm-link",
        ),
        inheritedGrants,
      );
    }
    info.append(
      heading,
      hierarchy,
      panel("権限", table(privileges, false)),
      panel("将来の付与", table(future, true)),
      panel(
        "付与先のユーザーと上位ロール",
        grid(
          "付与先",
          ["種類", "名前", "付与者", "操作"],
          parents.map((r) => {
            const type = r.granted_to === "USER" ? "USER" : "ROLE";
            return [
              type,
              value(r, "grantee_name"),
              value(r, "granted_by"),
              canGrantRole
                ? command(
                    v,
                    "roles",
                    "外す",
                    "REVOKE ROLE " + role + " FROM " + type + " " + quote(value(r, "grantee_name")),
                    "adm-link",
                  )
                : "—",
            ];
          }),
        ),
      ),
    );
  }
  for (const r of rows) {
    const name = value(r, "name");
    const role = action(v, name, () => show(r), "adm-item");
    items.set(r, role);
    role.disabled = !inspectable(r);
    if (r.in_sysadmin_hierarchy === "N") role.append(el("small", "adm-warn", "階層外"));
    list.append(role);
  }
  main.append(el("div", "adm-split", panel("ロールの階層", list), info));
  const first = rows.find((r) => inspectable(r) && r.in_sysadmin_hierarchy !== null) ?? rows.find(inspectable);
  if (first) await show(first);
}

export interface UserInput {
  name: string;
  role: string;
  warehouse: string;
  identity: { registration: string } | { issuer: string; subject: string; display: string; email: string };
}

export function userStatements(data: UserInput): string[] {
  const user = singleName(data.name);
  const identity = data.identity;
  let sql = "CREATE USER " + user;
  if (data.role) sql += " DEFAULT_ROLE = " + quote(data.role);
  if (data.warehouse) sql += " DEFAULT_WAREHOUSE = " + quote(data.warehouse);
  if ("registration" in identity) {
    if (!/^[0-9a-f]{32}$/.test(identity.registration)) throw new Error("登録待ちの行を選んでください。");
    sql += " FROM REGISTRATION " + literal(identity.registration);
  } else {
    if (!identity.issuer.trim() || !identity.subject.trim()) throw new Error("発行者と識別子を入力してください。");
    if (identity.display) sql += " DISPLAY_NAME = " + literal(identity.display);
    if (identity.email) sql += " EMAIL = " + literal(identity.email);
    sql += " EXTERNAL_ID = (ISSUER = " + literal(identity.issuer) + " SUBJECT = " + literal(identity.subject) + ")";
  }
  return data.role ? [sql, "GRANT ROLE " + quote(data.role) + " TO USER " + user] : [sql];
}

async function externalId(v: View, user: string) {
  const fields = await read(v, "DESCRIBE USER " + user);
  const key = (k: string) => fields.find((f) => f.property === "EXTERNAL_ID_" + k)?.value;
  return { issuer: key("ISSUER"), subject: key("SUBJECT") };
}

// 作成と付与は別の文。再開時を含め、同名の別人に置き換わっていたら送信しない。
export async function grantToUser(
  v: View,
  expected: { user: string; issuer: string; subject: string },
  grant: string,
  operationId?: string,
) {
  const current = await externalId(v, expected.user);
  if (current.issuer !== expected.issuer || current.subject !== expected.subject) {
    throw new Error("ユーザーの外部 ID が一致しないため、ロールの付与を中止しました。");
  }
  await v.client.sql(grant, { signal: v.signal, ...(operationId && { operationId }) });
}

function createUser(v: View, box: HTMLElement, roles: Row[], reg?: Row) {
  const name = input("LOGIN_NAME");
  const display = input(),
    email = input(),
    issuer = input("https://idp.example.com"),
    subject = input();
  const role = select(["", ...roles.filter((r) => grants(v) || owns(v, r)).map((r) => value(r, "name"))]);
  const warehouse = select(["", ...v.session.warehouses.map((w) => w.name)]);
  role.options[0]!.textContent = warehouse.options[0]!.textContent = "指定しない";
  const form = editor(
    v,
    "users",
    "ユーザーを作成",
    [
      field("ログイン名", name),
      !reg && field("表示名", display),
      !reg && field("メールアドレス", email),
      !reg && field("発行者（iss）", issuer),
      !reg && field("識別子（sub）", subject),
      field("既定のロール", role),
      field("既定のウェアハウス", warehouse),
    ],
    () =>
      userStatements({
        name: name.value,
        role: role.value,
        warehouse: warehouse.value,
        identity: reg
          ? { registration: value(reg, "id") }
          : { issuer: issuer.value, subject: subject.value, display: display.value, email: email.value },
      }),
    async (statements) => {
      const first = statements[0]!;
      const grant = statements[1];
      const expected = {
        user: singleName(name.value),
        issuer: reg ? value(reg, "issuer") : issuer.value,
        subject: reg ? value(reg, "subject") : subject.value,
      };
      if (
        !(await v.confirm(
          statements.join(";\n"),
          "ユーザーを作成",
          grant ? "作成に成功した後、ロールを付与します。" : "",
        )) ||
        v.signal.aborted
      )
        return;
      await v.client.sql(first, { signal: v.signal });
      if (v.signal.aborted) return;
      // 作成が確定した後の再開は、付与の文だけを対象にする。応答喪失時は元の操作 ID を渡す。
      if (grant) {
        try {
          await grantToUser(v, expected, grant);
        } catch (e) {
          if (v.signal.aborted) return;
          let operationId = e instanceof ApiError ? e.operationId : undefined;
          box.replaceChildren(
            el("p", "adm-warn", "作成済み・付与未完了"),
            el("pre", "adm-sql", grant),
            action(
              v,
              "付与から再開",
              async () => {
                if (
                  !(await v.confirm(grant, "付与から再開", "対象のユーザーとロールをもう一度確認してください。")) ||
                  v.signal.aborted
                )
                  return;
                try {
                  await grantToUser(v, expected, grant, operationId);
                } catch (failure) {
                  if (failure instanceof ApiError && failure.operationId) operationId = failure.operationId;
                  throw failure;
                }
                finish(v, "users", "ロールを付与しました。");
              },
              "btn pri",
            ),
          );
          v.error(e);
          box.querySelector("button")?.focus();
          return;
        }
      }
      finish(v, "users", "ユーザーを作成しました。");
    },
  );
  box.replaceChildren(
    el("h2", "", "ユーザーを作成"),
    reg
      ? el("p", "", value(reg, "display_name") + " ・ " + value(reg, "issuer") + " / " + value(reg, "subject"))
      : el("p", "muted", "外部 ID を直接入力します。発行者と、変更されない識別子の組を確認してください。"),
    el("p", "adm-warn", "表示名やメールアドレスだけで判断せず、付与前に本人を確認してください。"),
    form,
  );
  name.focus();
}

export async function users(v: View, main: HTMLElement) {
  const canCreate = v.session.create_privileges.includes("CREATE USER");
  const [users, registrations, roles] = await Promise.all([
    read(v, "SHOW USERS"),
    v.session.account_privileges.includes("CREATE USER") ? read(v, "SHOW REGISTRATIONS") : [],
    canCreate ? read(v, "SHOW ROLES") : [],
  ]);
  const creation = el("section", "adm-panel adm-create");
  const identity = el("div", "adm-stack");
  let generation = 0;
  main.append(
    panel(
      "ユーザー",
      grid(
        "ユーザー一覧",
        ["ユーザー", "外部 ID", "既定のロール", "ウェアハウス", "状態", "操作"],
        users.map((u) => {
          const name = value(u, "name");
          return [
            el("div", "", name, el("div", "muted", value(u, "display_name") || value(u, "email"))),
            action(
              v,
              "確認",
              async () => {
                const n = ++generation;
                identity.replaceChildren();
                const id = await externalId(v, quote(name));
                if (n !== generation) return;
                identity.replaceChildren(
                  panel(
                    name + " の外部 ID",
                    el("p", "", String(id.issuer ?? "—") + " / " + String(id.subject ?? "—")),
                    button("閉じる", () => identity.replaceChildren()),
                  ),
                );
              },
              "adm-link",
            ),
            value(u, "default_role") || "—",
            value(u, "default_warehouse") || "—",
            u.disabled ? "無効" : "有効",
            owns(v, u)
              ? command(
                  v,
                  "users",
                  u.disabled ? "有効にする" : "無効にする",
                  "ALTER USER " + quote(name) + " SET DISABLED = " + (u.disabled ? "FALSE" : "TRUE"),
                  "adm-link",
                )
              : "—",
          ];
        }),
      ),
      el("p", "muted", "最後に残った ACCOUNTADMIN は無効にできません。"),
    ),
    identity,
  );
  if (v.session.account_privileges.includes("CREATE USER")) {
    main.append(
      panel(
        "登録待ち",
        grid(
          "登録待ち",
          ["表示名", "発行者（iss）", "識別子（sub）", "受付日時", "操作"],
          registrations.map((r) => [
            value(r, "display_name"),
            value(r, "issuer"),
            value(r, "subject"),
            new Date(Number(r.created_on) / 1000).toLocaleString("ja-JP"),
            canCreate ? button("この ID でユーザーを作成", () => createUser(v, creation, roles, r), "adm-link") : "—",
          ]),
        ),
        canCreate && button("外部IDを直接入力", () => createUser(v, creation, roles)),
      ),
    );
  }
  if (canCreate) main.append(creation);
}
