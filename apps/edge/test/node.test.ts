// ネイティブ版のエッジ（計画09）。記録と認証はSQLiteのファイルに残り、プロセスを作り直しても同じ状態に戻る。
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { createNodeEdge } from "../src/node/runtime";

function edge(dataDir: string) {
  return createNodeEdge({
    dataDir,
    coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
    authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
    // 制御プレーンの文だけを流すので、エンジンには届かない。
    engineUrl: "http://127.0.0.1:9",
    publicUrl: "http://localhost:8798",
    secret: "node-test-secret-node-test-secret-0123",
    allowSignUp: true,
    allowDevSessions: true,
    firstAdmin: "dev",
    accountName: "ACME",
    adminUser: "ADMIN",
  });
}

async function json(app: ReturnType<typeof edge>["app"], path: string, body: unknown, headers: Record<string, string> = {}) {
  const res = await app.request(`http://localhost:8798${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: "http://localhost:8798", ...headers },
    body: JSON.stringify(body),
  });
  return { status: res.status, body: (await res.json()) as Record<string, unknown> };
}

describe("ネイティブ版のエッジ", () => {
  it("記録と認証はSQLiteに残り、作り直しても同じ状態に戻る", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-edge-"));
    const a = edge(dir);
    const admin = (await json(a.app, "/v1/sessions", { user: "ADMIN" })).body.token as string;
    for (const sql of ["USE ROLE ACCOUNTADMIN", "CREATE DATABASE kept", "CREATE ROLE kept_role"]) {
      expect((await json(a.app, "/v1/sql", { sql }, { authorization: `Bearer ${admin}` })).status).toBe(200);
    }
    expect((await json(a.app, "/api/auth/sign-up/email", { email: "n@example.com", password: "node password 123", name: "N" })).status).toBe(200);
    a.close();

    const b = edge(dir);
    // 前のプロセスのセッションも記録から戻る。
    const show = await json(b.app, "/v1/sql", { sql: "SHOW DATABASES" }, { authorization: `Bearer ${admin}` });
    expect(show.status).toBe(200);
    expect((show.body.rows as unknown[][]).map((r) => r[1])).toContain("KEPT");
    expect((await json(b.app, "/api/auth/sign-in/email", { email: "n@example.com", password: "node password 123" })).status).toBe(200);
    // エンジンに届かないウェアハウスの文は、起こせないとして断る。
    await json(b.app, "/v1/sql", { sql: "CREATE WAREHOUSE w" }, { authorization: `Bearer ${admin}` });
    const res = await json(b.app, "/v1/sql", { sql: "SELECT 1" }, { authorization: `Bearer ${admin}` });
    expect(res.body.code).toBe("WAREHOUSE_SUSPENDED");
    b.close();
  });
});
