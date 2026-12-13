// D1のマイグレーション（migrations/0001_better_auth.sql）が、Better Authの今の設定の表と同じであること。
// 設定やBetter Authの版を変えて表が変わったら、このテストが落ちる。SHIROKUMA_WRITE_AUTH_SCHEMA=1 で書き直す。
import { readFileSync, writeFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { AUTH_SCHEMA_SQL } from "./harness";

const PATH = new URL("../migrations/0001_better_auth.sql", import.meta.url);
const HEADER = "-- Better Auth の表（計画08）。test/auth-schema.test.ts が、今の設定の表と同じであることを確かめる。\n";

describe("D1のマイグレーション", () => {
  it("Better Authの表と一致する", () => {
    const expected = `${HEADER}${AUTH_SCHEMA_SQL.trim()}\n`;
    if (process.env.SHIROKUMA_WRITE_AUTH_SCHEMA === "1") writeFileSync(PATH, expected);
    expect(readFileSync(PATH, "utf8")).toBe(expected);
  });
});

it("端末認可の追加マイグレーションを繰り返しても既存ユーザーと許可が残る", async () => {
  const { DatabaseSync } = await import("node:sqlite");
  const { deviceDB } = await import("../src/node/device-db");
  const db = new DatabaseSync(":memory:");
  try {
    db.exec(readFileSync(PATH, "utf8"));
    db.exec("INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES('1','ALICE','a@example.org',1,0,0)");
    const store = deviceDB(db, PATH.pathname);
    await store("INSERT INTO cli_device(device_hash,code_hash,origin,scope,expires_at,poll_ms,auth_user) " +
      "VALUES('a','b','https://example.org','sql:read',100,3000,'1')");
    const again = deviceDB(db, PATH.pathname);
    expect(await again("SELECT name,scope FROM user JOIN cli_device ON user.id=cli_device.auth_user"))
      .toMatchObject({ name: "ALICE", scope: "sql:read" });
  } finally {
    db.close();
  }
});
