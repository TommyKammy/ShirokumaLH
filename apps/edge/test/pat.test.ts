// 3C-02 非対話認証: PAT の発行・固定ロール・読み取り専用・期限・本人失効・再判定・監査・非記録・復元・凍結。
import { mkdtempSync, readdirSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { describe, expect, it } from "vitest";
import type { AuditEvent } from "../src/audit";
import { invalidateAfterRestore, migrateAccount } from "../src/account/schema";
import { createNodeEdge } from "../src/node/runtime";
import { BASE_URL, Harness, errorCode, standardSetup } from "./harness";

const bearer = (token: string) => ({ authorization: `Bearer ${token}` });

async function issue(
  h: Harness,
  token: string,
  body: Record<string, unknown>,
): Promise<Response> {
  return h.app.request(BASE_URL + "/v1/pats", {
    method: "POST",
    headers: { ...bearer(token), "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

async function issuePat(
  h: Harness,
  token: string,
  role: string,
  expiresAt = Date.now() + 60_000,
): Promise<{ token: string; id: string; role: string }> {
  const res = await issue(h, token, { role, expires_at: expiresAt, purpose: "read" });
  expect(res.status, await res.clone().text()).toBe(201);
  const body = (await res.json()) as { token: string; id: string; role: string; purpose: string };
  expect(body.purpose).toBe("read");
  expect(res.headers.get("cache-control")).toContain("no-store");
  expect(body.token.startsWith("lhp.")).toBe(true);
  expect(body.id).toMatch(/^[0-9a-f-]{36}$/);
  return body;
}

function revoke(h: Harness, token: string, id: string): Promise<Response> {
  return Promise.resolve(h.app.request(`${BASE_URL}/v1/pats/${id}`, {
    method: "DELETE",
    headers: bearer(token),
  }));
}

describe("3C-02 PAT の共通管理", () => {
  it("対話 SQL セッションの本人が固定ロール・読み取り専用の PAT を発行し、本人だけが失効できる", async () => {
    const events: AuditEvent[] = [];
    const h = new Harness({
      audit: async (items) => {
        events.push(...structuredClone(items));
        return { ok: null };
      },
    });
    const { admin, alice } = await standardSetup(h);
    await h.createUser(admin, "BOB");
    const bob = await h.open("BOB");

    const issued = await issuePat(h, alice, "analyst");
    expect(issued.role).toBe("ANALYST");
    expect(await (await h.app.request(BASE_URL + "/v1/session", { headers: bearer(issued.token) })).json())
      .toMatchObject({ user: "ALICE", role: "ANALYST" });
    expect(await errorCode(await h.sql(issued.token, "USE ROLE ACCOUNTADMIN"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(issued.token, "USE SECONDARY ROLES ALL"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(issued.token, "CREATE ROLE should_not_exist"))).toBe("INSUFFICIENT_PRIVILEGES");
    // 発行元の会話の現在のウェアハウス・スキーマは、固定ロールで使える範囲で引き継ぐ。
    expect((await h.sql(issued.token, "SELECT id FROM orders")).status).toBe(200);
    await h.all(issued.token, "USE WAREHOUSE wh; USE SCHEMA sales.raw");
    expect((await h.sql(issued.token, "SELECT id FROM orders")).status).toBe(200);

    // 他人の PAT は失効できない。本人の PAT は残る。
    const denied = await revoke(h, bob, issued.id);
    expect(denied.status).toBe(403);
    expect(await errorCode(denied)).toBe("INSUFFICIENT_PRIVILEGES");
    expect((await h.sql(issued.token, "SHOW ROLES")).status).toBe(200);

    const ended = await revoke(h, alice, issued.id);
    expect(ended.status).toBe(204);
    expect(ended.headers.get("cache-control")).toContain("no-store");
    expect((await revoke(h, alice, issued.id)).status).toBe(404);
    const deniedUse = await h.sql(issued.token, "SHOW ROLES");
    expect(deniedUse.status).toBe(401);
    expect(await deniedUse.json()).toMatchObject({ code: "INVALID_TOKEN", sqlstate: "28000" });
    // 保存結果のページ取得も無効化後は拒否する。
    const page = await h.app.request(
      `${BASE_URL}/v1/query-results/${h.id("WH")}/00000000-0000-4000-8000-000000000001/pages/0`,
      { headers: bearer(issued.token) },
    );
    expect(page.status).toBe(401);

    // PAT 自身は新しい PAT を発行できない。
    expect((await issue(h, issued.token, {
      role: "ANALYST", expires_at: Date.now() + 60_000, purpose: "read",
    })).status).toBe(401);
    // PAT 自身は管理操作（失効）に使えない。
    const self = await issuePat(h, alice, "analyst");
    expect((await revoke(h, self.token, self.id)).status).toBe(401);
    expect((await h.sql(self.token, "SHOW ROLES")).status).toBe(200);
    // 発行・失効の監査が残り、秘密値は監査にも台帳にも入らない。
    expect(events).toContainEqual(expect.objectContaining({
      event_type: "PAT_ISSUE", user_name: "ALICE", role_name: "ANALYST",
      object_name: issued.id, grantee_name: "ANALYST", privilege: "READ", execution_status: "SUCCESS",
    }));
    expect(events).toContainEqual(expect.objectContaining({
      event_type: "PAT_REVOKE", user_name: "ALICE", role_name: "ANALYST",
      object_name: issued.id, grantee_name: "ANALYST", privilege: "REVOKE", execution_status: "SUCCESS",
    }));
    expect(events.some((event) => event.event_type === "QUERY" && event.user_name === "ALICE" &&
      event.role_name === "ANALYST")).toBe(true);
    const stored = JSON.stringify([events, h.log.entries]);
    expect(stored).not.toContain(issued.token);
    expect(stored).not.toContain("lhp.");
  });

  it("読み取り専用は管理ロールでも維持し、権限変更・ロール取消し・利用者無効化を毎回再判定する", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    const issued = await issuePat(h, admin, "ACCOUNTADMIN");
    expect((await h.sql(issued.token, "SHOW ROLES")).status).toBe(200);
    expect(await errorCode(await h.sql(issued.token, "CREATE ROLE forbidden_pat_role"))).toBe("INSUFFICIENT_PRIVILEGES");
    expect(await errorCode(await h.sql(issued.token, "ALTER ACCOUNT SET TIMEZONE = 'UTC'"))).toBe("INSUFFICIENT_PRIVILEGES");

    const alicePat = await issuePat(h, alice, "analyst");
    await h.all(alicePat.token, "USE WAREHOUSE wh; USE SCHEMA sales.raw");
    expect((await h.sql(alicePat.token, "SELECT id FROM orders")).status).toBe(200);
    await h.ok(admin, "REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE analyst");
    expect(await errorCode(await h.sql(alicePat.token, "SELECT id FROM orders"))).toBe("OBJECT_NOT_FOUND");
    await h.ok(admin, "GRANT SELECT ON TABLE sales.raw.orders TO ROLE analyst");
    expect((await h.sql(alicePat.token, "SELECT id FROM orders")).status).toBe(200);

    await h.ok(admin, "REVOKE ROLE analyst FROM USER alice");
    expect((await h.sql(alicePat.token, "SHOW ROLES")).status).toBe(401);
    await h.ok(admin, "GRANT ROLE analyst TO USER alice");
    expect((await h.sql(alicePat.token, "SHOW ROLES")).status).toBe(200);
    await h.ok(admin, "GRANT ROLE ACCOUNTADMIN TO USER alice");
    expect(await errorCode(await h.sql(alicePat.token, "USE ROLE ACCOUNTADMIN"))).toBe("INSUFFICIENT_PRIVILEGES");

    await h.ok(admin, "ALTER USER ALICE SET DISABLED = TRUE");
    expect((await h.sql(alicePat.token, "SHOW ROLES")).status).toBe(401);
  });

  it("期限は必須で、期限切れの後は文も保存結果の取得も拒否する", async () => {
    let now = 1_800_000_000_000;
    const h = new Harness({ clock: () => now });
    const { admin } = await standardSetup(h);
    const res = await issue(h, admin, { role: "ACCOUNTADMIN", expires_at: now + 1000, purpose: "read" });
    expect(res.status).toBe(201);
    const { token, id } = (await res.json()) as { token: string; id: string };
    expect((await h.sql(token, "SHOW ROLES")).status).toBe(200);
    now += 1000;
    expect((await h.sql(token, "SHOW ROLES")).status).toBe(401);
    const page = await h.app.request(
      `${BASE_URL}/v1/query-results/${h.id("WH")}/00000000-0000-4000-8000-000000000001/pages/0`,
      { headers: bearer(token) },
    );
    expect(page.status).toBe(401);
    // 期限切れでも本人は失効を記録できる。
    expect((await revoke(h, admin, id)).status).toBe(204);
  });

  it("発行の入力・ロール・発行元を検証する", async () => {
    const h = new Harness();
    const { admin, alice } = await standardSetup(h);
    for (const body of [
      {},
      { role: "analyst", expires_at: Date.now() + 60_000 },
      { role: "analyst", expires_at: Date.now() + 60_000, purpose: "write" },
      { role: "", expires_at: Date.now() + 60_000, purpose: "read" },
      { role: "analyst", expires_at: Date.now() - 1, purpose: "read" },
      { role: "analyst", expires_at: 1.5, purpose: "read" },
    ]) {
      expect((await issue(h, admin, body)).status).toBeGreaterThanOrEqual(400);
    }
    expect((await issue(h, admin, {
      role: "NO_SUCH_ROLE", expires_at: Date.now() + 60_000, purpose: "read",
    })).status).toBeGreaterThanOrEqual(400);
    // ALICE は ACCOUNTADMIN を持たない。
    expect((await issue(h, alice, {
      role: "ACCOUNTADMIN", expires_at: Date.now() + 60_000, purpose: "read",
    })).status).toBeGreaterThanOrEqual(400);
    // Bearer なし・CLI の非対話トークン・未知のトークンでは発行できない。
    expect((await h.app.request(BASE_URL + "/v1/pats", {
      method: "POST", body: JSON.stringify({ role: "analyst", expires_at: Date.now() + 60_000, purpose: "read" }),
    })).status).toBe(401);
    for (const token of ["lhc.not-a-session", "not-a-session"]) {
      expect((await issue(h, token, {
        role: "analyst", expires_at: Date.now() + 60_000, purpose: "read",
      })).status).toBe(401);
    }
    const cli = await h.app.request(BASE_URL + "/v1/cli/device", {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({ client_id: "shirokumalh-cli", scope: "sql:read" }).toString(),
    });
    expect(cli.status).toBe(200);
  });

  it("再起動後も有効で、移送（台帳だけの複製）では PAT が復活しない", async () => {
    const source = new Harness();
    const { admin } = await standardSetup(source);
    const issued = await issuePat(source, admin, "ACCOUNTADMIN");
    expect(source.log.entries.some((entry) =>
      entry.type === "open_session_for" && "fixed_role" in entry && entry.fixed_role === "ACCOUNTADMIN")).toBe(true);
    source.restartAccount();
    expect((await source.sql(issued.token, "SHOW ROLES")).status).toBe(200);

    // 移送先は authz_log だけを複製し、PAT の管理表は持たない。台帳にセッションがあっても古いトークンは通らない。
    const destination = new Harness();
    destination.log.entries.push(...structuredClone(source.log.entries));
    destination.restartAccount();
    expect((await destination.sql(issued.token, "SHOW ROLES")).status).toBe(401);
    expect(destination.log.entries.some((entry) =>
      entry.type === "open_session_for" && "fixed_role" in entry)).toBe(true);
  });

  it("復元時は PAT 管理表を消し、会話も無効化する", () => {
    const db = new DatabaseSync(":memory:");
    const sql = (statement: string, ...values: (string | number)[]) =>
      db.prepare(statement).all(...values) as Record<string, unknown>[];
    migrateAccount(sql);
    sql("INSERT INTO authz_log(version, entry) VALUES(1, ?)", JSON.stringify({ type: "invalidate_sessions" }));
    sql(
      `INSERT INTO account_pats
       (id, token_hash, user_id, user_name, role_name, purpose, expires_at, created_at, revoked_at)
       VALUES(?, ?, ?, ?, ?, 'read', ?, ?, NULL)`,
      "11111111-1111-4111-8111-111111111111",
      "a".repeat(64),
      "u1",
      "ALICE",
      "ANALYST",
      1000,
      1,
    );
    expect(sql("SELECT COUNT(*) AS n FROM account_pats")[0]?.n).toBe(1);
    invalidateAfterRestore(sql, "b".repeat(32));
    expect(sql("SELECT COUNT(*) AS n FROM account_pats")[0]?.n).toBe(0);
    expect(sql("SELECT entry FROM authz_log WHERE version=2")[0]?.entry)
      .toBe(JSON.stringify({ type: "invalidate_sessions" }));
    db.close();
  });

  it("既存の版1アカウントに管理表を追加し、同じ復元境界では追加の PAT を消さない", () => {
    const db = new DatabaseSync(":memory:");
    const sql = (statement: string, ...values: (string | number)[]) =>
      db.prepare(statement).all(...values) as Record<string, unknown>[];
    db.exec("CREATE TABLE authz_log (version INTEGER PRIMARY KEY, entry TEXT NOT NULL)");
    db.exec("CREATE TABLE account_schema (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)");
    db.exec("INSERT INTO account_schema (id, version) VALUES (1, 1)");
    db.exec("INSERT INTO authz_log (version, entry) VALUES (1, '{}')");
    migrateAccount(sql);
    expect(sql("SELECT name FROM sqlite_master WHERE type='table' AND name='account_pats'")).toHaveLength(1);
    expect(sql("SELECT version FROM account_schema")).toEqual([{ version: 1 }]);
    const insert = (id: string) => sql(
      `INSERT INTO account_pats
       (id, token_hash, user_id, user_name, role_name, purpose, expires_at, created_at, revoked_at)
       VALUES(?, ?, 'u1', 'ALICE', 'ANALYST', 'read', 1000, 1, NULL)`,
      id,
      id.replaceAll("-", "").padEnd(64, "a").slice(0, 64),
    );
    insert("11111111-1111-4111-8111-111111111111");
    invalidateAfterRestore(sql, "c".repeat(32));
    expect(sql("SELECT COUNT(*) AS n FROM account_pats")[0]?.n).toBe(0);
    insert("22222222-2222-4222-8222-222222222222");
    invalidateAfterRestore(sql, "c".repeat(32));
    expect(sql("SELECT COUNT(*) AS n FROM account_pats")[0]?.n).toBe(1);
    db.close();
  });

  it("凍結中は PAT の発行・利用・失効を拒否する", async () => {
    let frozen = false;
    const h = new Harness({ maintenanceFrozen: () => frozen });
    const { admin } = await standardSetup(h);
    const issued = await issuePat(h, admin, "ACCOUNTADMIN");
    expect((await h.sql(issued.token, "SHOW ROLES")).status).toBe(200);
    frozen = true;
    expect((await h.sql(issued.token, "SHOW ROLES")).status).toBe(503);
    expect((await issue(h, admin, {
      role: "ACCOUNTADMIN", expires_at: Date.now() + 60_000, purpose: "read",
    })).status).toBe(503);
    expect((await revoke(h, admin, issued.id)).status).toBe(503);
    frozen = false;
    expect((await h.sql(issued.token, "SHOW ROLES")).status).toBe(200);
  });

  it("ネイティブ版の SQLite でも再起動をまたいで秘密値を残さず PAT を管理する", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-pat-"));
    const options = {
      dataDir: dir,
      coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
      authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
      engineUrl: "http://127.0.0.1:9",
      publicUrl: "http://localhost:8798",
      secret: "node-test-secret-node-test-secret-0123",
      allowSignUp: true,
      allowDevSessions: true,
      firstAdmin: "dev" as const,
      accountName: "ACME",
      adminUser: "ADMIN",
    };
    const first = createNodeEdge(options);
    let token = "";
    let patToken = "";
    let patId = "";
    try {
      const open = await first.app.request("http://localhost:8798/v1/sessions", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ user: "ADMIN" }),
      });
      token = ((await open.json()) as { token: string }).token;
      const issued = await first.app.request("http://localhost:8798/v1/pats", {
        method: "POST",
        headers: { ...bearer(token), "content-type": "application/json" },
        body: JSON.stringify({ role: "ACCOUNTADMIN", expires_at: Date.now() + 60_000, purpose: "read" }),
      });
      expect(issued.status).toBe(201);
      const body = (await issued.json()) as { token: string; id: string };
      patToken = body.token;
      patId = body.id;
      expect(["token", "id"].every((key) => key in body)).toBe(true);
      const use = await first.app.request("http://localhost:8798/v1/sql", {
        method: "POST",
        headers: { ...bearer(patToken), "content-type": "application/json" },
        body: JSON.stringify({ sql: "SHOW ROLES" }),
      });
      expect(use.status).toBe(200);
    } finally {
      first.close();
    }
    for (const name of readdirSync(dir)) {
      expect(readFileSync(join(dir, name)).includes(Buffer.from(patToken, "utf8"))).toBe(false);
    }
    const db = new DatabaseSync(join(dir, "account.sqlite"));
    const row = db.prepare("SELECT token_hash, role_name FROM account_pats WHERE id = ?").get(patId) as
      | { token_hash: string; role_name: string }
      | undefined;
    expect(row?.role_name).toBe("ACCOUNTADMIN");
    expect(row?.token_hash).toMatch(/^[0-9a-f]{64}$/);
    expect(row?.token_hash).not.toBe(patToken);
    db.close();

    const second = createNodeEdge(options);
    try {
      const use = await second.app.request("http://localhost:8798/v1/sql", {
        method: "POST",
        headers: { ...bearer(patToken), "content-type": "application/json" },
        body: JSON.stringify({ sql: "SHOW ROLES" }),
      });
      expect(use.status).toBe(200);
      const ended = await second.app.request(`http://localhost:8798/v1/pats/${patId}`, {
        method: "DELETE",
        headers: bearer(token),
      });
      expect(ended.status).toBe(204);
    } finally {
      second.close();
    }
  });
});
