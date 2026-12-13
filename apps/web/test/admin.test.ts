import { describe, expect, it } from "vitest";
import type { View } from "../src/shared";
import { execute, nameParts, singleName } from "../src/admin-common";
import { assignPolicy } from "../src/admin-policies";
import { resizeOverlap } from "../src/admin";
import { grantToUser, revokeText, splitRoleGrants, userStatements } from "../src/admin-roles";

describe("管理画面の表示", () => {
  it("ロールを所有するだけでは権限を継承せず、同じロールを付与した後も所有権を区別する", () => {
    const owner = { name: "CHILD", granted_on: "ROLE", privilege: "OWNERSHIP" };
    const edge = { ...owner, privilege: "USAGE" };
    const usage = { name: "DB", granted_on: "DATABASE", privilege: "USAGE" };
    expect(splitRoleGrants([owner])).toEqual({ inherited: [], privileges: [owner] });
    expect(splitRoleGrants([owner, edge, usage])).toEqual({ inherited: [edge], privileges: [owner, usage] });
  });

  it("サイズ変更での同時稼働の開始時刻と前回の時間を区別し、0 ms も表示する", () => {
    const since = Date.UTC(2026, 11, 13, 12, 34, 56);
    expect(resizeOverlap({ resize_overlap_since: since * 1000, last_resize_overlap_ms: 0 })).toEqual([
      new Date(since).toLocaleString("ja-JP"),
      "0 ms",
    ]);
    expect(resizeOverlap({ resize_overlap_since: null, last_resize_overlap_ms: 1234 })).toEqual(["—", "1,234 ms"]);
    expect(resizeOverlap({ resize_overlap_since: null, last_resize_overlap_ms: null })).toEqual(["—", "—"]);
  });
});

describe("管理画面から送るSQL", () => {
  it("修飾名の引用符内のドットと、列名の中のカンマを維持する", () => {
    expect(nameParts('db."my.schema"."table""name"')).toEqual(["DB", "my.schema", 'table"name']);
    expect(nameParts('abc, "d,e"', ",")).toEqual(["ABC", "d,e"]);
    expect(singleName('"a""b"')).toBe('"a""b"');
    for (const text of ["", "db..tbl", "t.", '"t', "t; DROP ROLE x", "x) --"]) {
      expect(() => nameParts(text)).toThrow();
    }
    expect(() => singleName("user.name")).toThrow();
  });

  it("登録待ちの ID だけを送って、付与は独立した1文にする", () => {
    const registration = "a".repeat(32);
    const data = { name: "new_user", role: 'Team"A', warehouse: "Team WH", identity: { registration } };
    expect(userStatements(data)).toEqual([
      `CREATE USER "NEW_USER" DEFAULT_ROLE = "Team""A" DEFAULT_WAREHOUSE = "Team WH" FROM REGISTRATION '${registration}'`,
      'GRANT ROLE "Team""A" TO USER "NEW_USER"',
    ]);
    expect(() => userStatements({ ...data, identity: { registration: "not-valid" } })).toThrow();
  });

  it("直接指定の外部 ID は SQL の文字列としてエスケープし、空の発行者は送らない", () => {
    const identity = { issuer: "https://issuer", subject: "O'Brien", display: "Alice", email: "" };
    const data = { name: "alice", role: "", warehouse: "", identity };
    expect(userStatements(data)).toEqual([
      `CREATE USER "ALICE" DISPLAY_NAME = 'Alice' EXTERNAL_ID = (ISSUER = 'https://issuer' SUBJECT = 'O''Brien')`,
    ]);
    expect(() => userStatements({ ...data, identity: { ...identity, issuer: "" } })).toThrow();
  });

  it("通常の付与と将来の付与を区別し、OWNERSHIP を REVOKE しない", () => {
    expect(revokeText({ privilege: "SELECT", granted_on: "TABLE", name: 'DB.S."a.b"' }, "ROLE", false)).toBe(
      'REVOKE SELECT ON TABLE "DB"."S"."a.b" FROM ROLE "ROLE"',
    );
    expect(revokeText({ privilege: "SELECT", grant_on: "VIEW", name: '"a.b".<VIEW>' }, "ROLE", true)).toBe(
      'REVOKE SELECT ON FUTURE VIEWS IN DATABASE "a.b" FROM ROLE "ROLE"',
    );
    expect(revokeText({ privilege: "INSERT", grant_on: "TABLE", name: 'DB."p.s".<TABLE>' }, "ROLE", true)).toBe(
      'REVOKE INSERT ON FUTURE TABLES IN SCHEMA "DB"."p.s" FROM ROLE "ROLE"',
    );
    expect(revokeText({ privilege: "OWNERSHIP", granted_on: "TABLE", name: "DB.S.T" }, "ROLE", false)).toBeUndefined();
  });

  it("マスキングには対象列、行アクセスにはすべての引数を渡す", () => {
    expect(assignPolicy("MASKING POLICY", "P", "T", 'email,"a,b"', false)).toBe(
      'ALTER TABLE T MODIFY COLUMN "EMAIL" SET MASKING POLICY P USING ("EMAIL", "a,b")',
    );
    expect(assignPolicy("MASKING POLICY", "P", "T", "email", true)).toBe(
      'ALTER TABLE T MODIFY COLUMN "EMAIL" UNSET MASKING POLICY',
    );
    expect(assignPolicy("ROW ACCESS POLICY", "P", "T", "region,type", false)).toBe(
      'ALTER TABLE T ADD ROW ACCESS POLICY P ON ("REGION", "TYPE")',
    );
  });
});

describe("管理操作の確定", () => {
  it("権限を読み直す画面へ移った後に通知し、別画面へ移動済みなら何もしない", async () => {
    const controller = new AbortController();
    const events: string[] = [];
    const view = {
      signal: controller.signal,
      confirm: async () => true,
      client: { sql: async (sql: string) => events.push(sql) },
      go: (page: string) => {
        controller.abort();
        events.push(page);
      },
      notice: (message: string) => events.push(message),
    } as unknown as View;
    await execute(view, "roles", "権限の付与", "GRANT USAGE ON DATABASE D TO ROLE R");
    await execute(view, "roles", "ロールの作成", "CREATE ROLE R");
    expect(events).toEqual(["GRANT USAGE ON DATABASE D TO ROLE R", "roles", "「権限の付与」を実行しました。"]);
  });

  it("付与の再開前にも外部 ID を照合し、異なる場合は付与しない", async () => {
    const expected = { user: '"USER"', issuer: "ISS", subject: "SUB" };
    const calls: [string, string | undefined][] = [];
    const view = {
      signal: new AbortController().signal,
      client: {
        sql: async (sql: string, options: { operationId?: string }) => {
          calls.push([sql, options.operationId]);
          return {
            columns: ["property", "value"],
            rows: [
              ["EXTERNAL_ID_ISSUER", "ISS"],
              ["EXTERNAL_ID_SUBJECT", "SUB"],
            ],
          };
        },
      },
    } as unknown as View;
    const grant = 'GRANT ROLE "TEAM" TO USER "USER"';
    await expect(grantToUser(view, { ...expected, issuer: "OTHER" }, grant)).rejects.toThrow("外部 ID");
    await expect(grantToUser(view, { ...expected, subject: "OTHER" }, grant, "resume")).rejects.toThrow("外部 ID");
    await grantToUser(view, expected, grant, "resume");
    const check = ['DESCRIBE USER "USER"', undefined];
    expect(calls).toEqual([check, check, check, [grant, "resume"]]);
  });
});
