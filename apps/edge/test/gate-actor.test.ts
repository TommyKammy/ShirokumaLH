import { describe, expect, it } from "vitest";
import { sessionKey } from "../src/app";
import { Harness, deferred, standardSetup } from "./harness";

describe("ウェアハウスの実行直前の監査主体", () => {
  it("同じロールでも別人の受付なら送らない", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const session = await sessionKey(alice);
    const userId = h.account.sessionInfo(await sessionKey(admin)).user_id!;
    const gate = h.gate("WH");
    await expect(gate.submit(session, "SELECT 1", true, ["read"], { userId, role: "ANALYST" }))
      .rejects.toMatchObject({ code: "AUTHORIZATION_UNAVAILABLE" });
    expect(h.engine("WH").received).toHaveLength(0);
    const result = await gate.submit(session, "SELECT 1", false, ["read"],
      { userId: h.account.sessionInfo(session).user_id!, role: "ANALYST" });
    expect(result.kind).toBe("engine");
    expect(h.engine("WH").received).toHaveLength(1);
  });

  it.each([false,true])("監査配信中のロール変更を送信前に検出 local=%s", async (local) => {
    const h = new Harness();
    const { admin } = await standardSetup(h);
    await h.ok(admin, "GRANT ROLE analyst TO USER admin");
    const session = await sessionKey(admin);
    const actor = { userId: h.account.sessionInfo(session).user_id!, role: "ACCOUNTADMIN" };
    if (local) Object.assign(h.link("WH"), { localReader: { call: h.account.localRead.bind(h.account) } });
    const flushing = deferred();
    const release = deferred<string>();
    Object.assign(h.link("WH"), { auditNamespace: () => {
      flushing.resolve();
      return release.promise;
    } });
    const pending = h.gate("WH").submit(session, "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY())", false, ["read"], actor);
    await flushing.promise;
    await h.ok(admin, "USE ROLE analyst");
    release.resolve("audit_" + "0".repeat(32));
    await expect(pending).rejects.toMatchObject({ code: "AUTHORIZATION_UNAVAILABLE" });
    expect(h.engine("WH").received).toHaveLength(0);
  });
});
