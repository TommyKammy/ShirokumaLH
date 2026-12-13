import { expect, it } from "vitest";
import { Harness, standardSetup } from "./harness";

it("本人のセッションの最新の表示権限だけをウェアハウスを使わずに返す", async () => {
  const h = new Harness();
  const { admin, alice } = await standardSetup(h);
  const read = (token: string) => h.app.request("/v1/session", {
    headers: { authorization: "Bearer " + token },
  });
  expect((await h.app.request("/v1/session")).status).toBe(404);
  expect((await read("invalid")).status).toBe(404);
  await h.all(admin, "CREATE ROLE creator; GRANT CREATE USER ON ACCOUNT TO ROLE creator; GRANT ROLE creator TO USER alice");
  await h.ok(alice, "USE SECONDARY ROLES ALL");
  const calls = h.warehouseCalls;
  const initial = await read(alice);
  expect(initial.status).toBe(200);
  expect(initial.headers.get("cache-control")).toBe("no-store");
  expect(await initial.json()).toMatchObject({
    user: "ALICE", role: "ANALYST", secondary_roles: "ALL",
    formats: { TIMEZONE: "UTC", BINARY_INPUT_FORMAT: "HEX", DATE_INPUT_FORMAT: "AUTO" },
    active_roles: ["ANALYST", "CREATOR", "PUBLIC"],
    create_privileges: [], account_privileges: ["CREATE USER"],
  });
  await h.ok(admin, "REVOKE ROLE creator FROM USER alice");
  await h.ok(admin, "ALTER USER alice SET TIMEZONE = 'Asia/Tokyo' BINARY_INPUT_FORMAT = 'UTF-8'");
  await h.ok(alice, "ALTER SESSION SET BINARY_INPUT_FORMAT = 'BASE64'");
  expect(await (await read(alice)).json()).toMatchObject({
    formats: { TIMEZONE: "Asia/Tokyo", BINARY_INPUT_FORMAT: "BASE64", BINARY_OUTPUT_FORMAT: "HEX" },
    active_roles: ["ANALYST", "PUBLIC"], available_roles: ["ANALYST", "PUBLIC"],
    create_privileges: [], account_privileges: [],
  });
  expect(h.warehouseCalls).toBe(calls);
});
