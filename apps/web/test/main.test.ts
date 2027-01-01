import { expect, it, vi } from "vitest";
import { menu } from "../src/access";
import { ApiError, type Client } from "../src/client";
import { historySql, stamp } from "../src/history";
import { elapsed, restore } from "../src/operations";
import type { Session } from "../src/shared";

it("カスタムロールの管理権限がある項目だけを表示する", () => {
  const base = {
    active_roles: ["ANALYST"],
    account_privileges: [],
    create_privileges: [],
    warehouses: [],
    policy_schemas: [],
  } as unknown as Session;
  const pages = menu(base);
  expect(pages).toEqual([
    "overview",
    "connections",
    "trace",
    "worksheet",
    "history",
    "quality",
    "operations",
    "table",
  ]);
  expect(
    menu({
      ...base,
      account_privileges: ["MANAGE GRANTS"],
      warehouses: [{ name: "WH", warehouse_id: "1", privileges: ["MODIFY"] }],
    }),
  ).toEqual([...pages, "warehouses", "roles"]);
  expect(menu({ ...base, create_privileges: ["CREATE USER"] })).toEqual([...pages, "users"]);
  expect(menu({ ...base, active_roles: ["ACCOUNTADMIN"] })).toContain("audit");
});

it("履歴の対象を本人に絞り、監査の照会先を固定する", () => {
  expect(historySql(false, "QUERY_HISTORY", "ALICE", true)).toContain("USER_NAME => 'ALICE'");
  const special = historySql(false, "QUERY_HISTORY", "O'HARA\\team", false);
  expect(special).toContain(
    "TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => 'O''HARA\\\\team', RESULT_LIMIT => 100))",
  );
  expect(special).not.toContain("WHERE USER_NAME");
  expect(historySql(true, "LOGIN_HISTORY", "ALICE", false)).toContain("SHIROKUMA.ACCOUNT_USAGE.LOGIN_HISTORY");
  expect(() => historySql(true, "BAD", "ALICE", false)).toThrow();
});

it("未決着がないときはゼロ秒と区別する", () => {
  expect(elapsed(null)).toBe("該当なし");
  expect(elapsed(0)).toBe("0 秒");
  expect(elapsed("3661")).toBe("1 時間 1 分 1 秒");
});

it("再ログイン時は結果不明や未受理のIDを消さず、確定分だけ忘れる", async () => {
  const ids = [1, 2, 3].map((n) => "00000000-0000-7000-8000-00000000000" + n);
  const sql = vi
    .fn()
    .mockResolvedValueOnce({ columns: ["ID", "STATE"], rows: [[ids[0], "UNKNOWN"]] })
    .mockRejectedValueOnce(new ApiError("OBJECT_NOT_FOUND", ""))
    .mockResolvedValueOnce({ columns: ["ID", "STATE"], rows: [[ids[2], "COMMITTED"]] });
  const forget = vi.fn();
  const client = { pending: () => ids, sql, forget } as unknown as Client;
  expect((await restore(client)).map((r) => r.state)).toEqual(["UNKNOWN", "MISSING", "COMMITTED"]);
  expect(sql.mock.calls).toEqual(ids.map((id) => ["SHOW OPERATIONS ID = '" + id + "'"]));
  expect(forget.mock.calls).toEqual([[ids[2]]]);
});

it("UTC の履歴時刻を端末のローカル時刻として二重変換しない", () => {
  const epoch = new Date(0).toLocaleString("ja-JP");
  expect(stamp("1970-01-01 00:00:00.000")).toBe(epoch);
  expect(stamp("1970-01-01 09:00:00.000 +0900")).toBe(epoch);
  expect(stamp("1798295799168000")).toBe(new Date(1798295799168).toLocaleString("ja-JP"));
  expect(stamp(null)).toBe("—");
});
