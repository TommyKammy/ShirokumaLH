// 3B-02/03: ネイティブ版の ACCOUNT_RESTORE_ID、旧セッション失効、同一ID再起動、別ID再移送、
// および ACCOUNT_CHECKPOINT_ENABLED の明示 opt-in。
import { mkdtempSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createNodeEdge } from "../src/node/runtime";

function nodeConfig(dataDir: string, extra: Record<string, unknown> = {}) {
  return {
    dataDir,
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
    ...extra,
  };
}

async function json(
  app: ReturnType<typeof createNodeEdge>["app"],
  path: string,
  body: unknown,
  token?: string,
) {
  const res = await app.request(`http://localhost:8798${path}`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      ...(token === undefined ? {} : { authorization: `Bearer ${token}` }),
    },
    body: JSON.stringify(body),
  });
  return { status: res.status, body: (await res.json()) as Record<string, unknown> };
}

async function openSession(app: ReturnType<typeof createNodeEdge>["app"]): Promise<string> {
  const res = await json(app, "/v1/sessions", { user: "ADMIN" });
  expect(res.status).toBe(201);
  return res.body.token as string;
}

async function sql(app: ReturnType<typeof createNodeEdge>["app"], token: string, statement: string) {
  return json(app, "/v1/sql", { sql: statement }, token);
}

function readLog(dir: string): { version: number; entry: string }[] {
  const db = new DatabaseSync(join(dir, "account.sqlite"));
  try {
    return db.prepare("SELECT version, entry FROM authz_log ORDER BY version").all() as {
      version: number;
      entry: string;
    }[];
  } finally {
    db.close();
  }
}

function readRestores(dir: string): string[] {
  const db = new DatabaseSync(join(dir, "account.sqlite"));
  try {
    const exists = db.prepare(
      "SELECT 1 FROM sqlite_master WHERE type='table' AND name='account_restores'",
    ).get();
    if (exists === undefined) return [];
    return (db.prepare("SELECT id FROM account_restores ORDER BY id").all() as { id: string }[])
      .map((row) => row.id);
  } finally {
    db.close();
  }
}

const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

afterEach(() => {
  vi.unstubAllEnvs();
});

describe("ネイティブ版の復元失効とチェックポイントopt-in", () => {
  it("ACCOUNT_RESTORE_ID で旧セッションを一度だけ失効し、同一ID再起動と別ID再移送を扱う", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-native-restore-"));
    const id1 = "a".repeat(32);
    const id2 = "b".repeat(32);
    const id3 = "c".repeat(32);

    const initial = createNodeEdge(nodeConfig(dir));
    const oldToken1 = await openSession(initial.app);
    const oldToken2 = await openSession(initial.app);
    expect((await sql(initial.app, oldToken1, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    expect((await sql(initial.app, oldToken1, "CREATE DATABASE kept")).status).toBe(200);
    await wait(20);
    initial.close();
    const base = readLog(dir);
    const baseCount = base.length;
    expect(baseCount).toBeGreaterThan(0);
    expect(readRestores(dir)).toEqual([]);

    // 1回目: config の accountRestoreId で失効し、古いセッションは無効になる。
    const first = createNodeEdge(nodeConfig(dir, { accountRestoreId: id1 }));
    expect(readLog(dir)).toHaveLength(baseCount + 1);
    expect(JSON.parse(readLog(dir)[baseCount]!.entry)).toEqual({ type: "invalidate_sessions" });
    expect(readRestores(dir)).toEqual([id1]);
    expect((await sql(first.app, oldToken1, "SHOW DATABASES")).status).toBe(404);
    expect((await sql(first.app, oldToken2, "SHOW DATABASES")).status).toBe(404);
    const newToken = await openSession(first.app);
    const shown = await sql(first.app, newToken, "SHOW DATABASES");
    expect(shown.status).toBe(200);
    expect(JSON.stringify(shown.body.rows)).toContain("KEPT");
    await wait(20);
    first.close();
    expect(readLog(dir)).toHaveLength(baseCount + 2);

    // 同じ復元IDでの再起動は追記せず、再ログインしたセッションを維持する。
    const same = createNodeEdge(nodeConfig(dir, { restoreId: id1 }));
    expect(readLog(dir)).toHaveLength(baseCount + 2);
    expect((await sql(same.app, newToken, "SHOW DATABASES")).status).toBe(200);
    await wait(20);
    same.close();
    expect(readLog(dir)).toHaveLength(baseCount + 2);
    expect(readRestores(dir)).toEqual([id1]);

    // 別IDへの再移送は、前一回の復元後に作ったセッションも含めて失効させる。
    vi.stubEnv("ACCOUNT_RESTORE_ID", id2);
    const second = createNodeEdge(nodeConfig(dir));
    expect(readLog(dir)).toHaveLength(baseCount + 3);
    expect(JSON.parse(readLog(dir)[baseCount + 2]!.entry)).toEqual({ type: "invalidate_sessions" });
    expect((await sql(second.app, newToken, "SHOW DATABASES")).status).toBe(404);
    const secondToken = await openSession(second.app);
    expect((await sql(second.app, secondToken, "SHOW DATABASES")).status).toBe(200);
    await wait(20);
    second.close();
    vi.unstubAllEnvs();
    expect(readLog(dir)).toHaveLength(baseCount + 4);
    expect(readRestores(dir)).toEqual([id1, id2].sort());

    // 凍結中は新しい復元IDでも失効を実行しない。解除後の起動で一度だけ実行する。
    const frozen = createNodeEdge(nodeConfig(dir, { maintenanceFrozen: true, accountRestoreId: id3 }));
    frozen.close();
    expect(readLog(dir)).toHaveLength(baseCount + 4);
    expect(readRestores(dir)).toEqual([id1, id2].sort());

    const third = createNodeEdge(nodeConfig(dir, { accountRestoreId: id3 }));
    expect(readLog(dir)).toHaveLength(baseCount + 5);
    expect(JSON.parse(readLog(dir)[baseCount + 4]!.entry)).toEqual({ type: "invalidate_sessions" });
    expect((await sql(third.app, secondToken, "SHOW DATABASES")).status).toBe(404);
    const thirdToken = await openSession(third.app);
    expect((await sql(third.app, thirdToken, "SHOW DATABASES")).status).toBe(200);
    await wait(20);
    third.close();
    expect(readLog(dir)).toHaveLength(baseCount + 6);
    expect(readRestores(dir)).toEqual([id1, id2, id3].sort());
  });

  it("復元時の失効追記はトランザクションで、途中失敗時に正本と account_restores を残さない", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-native-restore-tx-"));
    const initial = createNodeEdge(nodeConfig(dir));
    await openSession(initial.app);
    await wait(20);
    initial.close();
    const before = readLog(dir).length;

    const db = new DatabaseSync(join(dir, "account.sqlite"));
    db.exec(`CREATE TRIGGER fail_restore BEFORE INSERT ON authz_log
      WHEN NEW.entry = '{"type":"invalidate_sessions"}'
      BEGIN SELECT RAISE(ABORT, 'restore interrupted'); END`);
    db.close();
    expect(() => createNodeEdge(nodeConfig(dir, { accountRestoreId: "d".repeat(32) }))).toThrow(/restore interrupted/);
    expect(readLog(dir)).toHaveLength(before);
    expect(readRestores(dir)).toEqual([]);

    const after = new DatabaseSync(join(dir, "account.sqlite"));
    after.exec("DROP TRIGGER fail_restore");
    after.close();
    const retried = createNodeEdge(nodeConfig(dir, { accountRestoreId: "d".repeat(32) }));
    await wait(20);
    retried.close();
    expect(readLog(dir)).toHaveLength(before + 1);
    expect(readRestores(dir)).toEqual(["d".repeat(32)]);
  });

  it("ノード既定では正本のみで、ACCOUNT_CHECKPOINT_ENABLED=1 のときだけチェックポイントを作成する", async () => {
    const plainDir = mkdtempSync(join(tmpdir(), "shirokuma-native-checkpoint-off-"));
    const plain = createNodeEdge(nodeConfig(plainDir));
    const plainToken = await openSession(plain.app);
    expect((await sql(plain.app, plainToken, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    expect((await sql(plain.app, plainToken, "CREATE DATABASE plain_kept")).status).toBe(200);
    await wait(20);
    plain.close();
    const plainDb = new DatabaseSync(join(plainDir, "account.sqlite"));
    expect(plainDb.prepare(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'",
    ).all()).toEqual([]);
    plainDb.close();

    vi.stubEnv("ACCOUNT_CHECKPOINT_ENABLED", "1");
    const optInDir = mkdtempSync(join(tmpdir(), "shirokuma-native-checkpoint-on-"));
    const optIn = createNodeEdge(nodeConfig(optInDir));
    const token = await openSession(optIn.app);
    expect((await sql(optIn.app, token, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    expect((await sql(optIn.app, token, "CREATE DATABASE opt_in")).status).toBe(200);
    for (let i = 0; i < 66; i++) {
      const res = await sql(optIn.app, token, `CREATE ROLE r_${i}`);
      expect(res.status).toBe(200);
    }
    await wait(20);
    optIn.close();
    vi.unstubAllEnvs();
    const optInDb = new DatabaseSync(join(optInDir, "account.sqlite"));
    expect(optInDb.prepare(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='account_checkpoint_segments'",
    ).all()).toHaveLength(1);
    const rows = optInDb.prepare("SELECT COUNT(*) AS n FROM account_checkpoint_segments").get() as { n: number };
    expect(Number(rows.n)).toBeGreaterThan(0);
    optInDb.close();
  });
});
