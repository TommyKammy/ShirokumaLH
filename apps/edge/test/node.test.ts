// ネイティブ版のエッジ（計画09）。記録と認証はSQLiteのファイルに残り、プロセスを作り直しても同じ状態に戻る。
import { existsSync, mkdtempSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { NO_LIMITS } from "../src/account/service";
import type { Limits } from "../src/core/types";
import { createNodeEdge } from "../src/node/runtime";
import * as collector from "../src/node/gc";
import { HttpEngine } from "../src/engine/http";

const engineServer = new URL("../../../target/debug/shirokuma-server", import.meta.url).pathname;

function edge(
  dataDir: string,
  extra: { engineUrl?: string; secondMs?: number; engineCommand?: string; gcCommand?: string; limits?: Limits } = {},
) {
  return createNodeEdge({
    ...(extra.secondMs === undefined ? {} : { gate: { autoSuspendUnitMs: extra.secondMs } }),
    ...(extra.engineCommand === undefined ? {} : { engineCommand: extra.engineCommand }),
    ...(extra.limits === undefined ? {} : { limits: extra.limits }),
    ...(extra.gcCommand === undefined ? {} : { gcCommand: extra.gcCommand, engineEnv: {} }),
    dataDir,
    coreWasmPath: new URL("../wasm/core.wasm", import.meta.url).pathname,
    authMigrationPath: new URL("../migrations/0001_better_auth.sql", import.meta.url).pathname,
    // 制御プレーンの文だけを流すので、エンジンには届かない。
    engineUrl: extra.engineUrl ?? "http://127.0.0.1:9",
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

describe("ネイティブ版のウェアハウスの再起動", () => {
  it("再起動の後も、動いていたウェアハウスは自動停止する（計画1A-03）", async () => {
    const server = createServer((_, res) => res.writeHead(200).end("ok"));
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    const engineUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    try {
      const dir = mkdtempSync(join(tmpdir(), "shirokuma-edge-"));
      const a = edge(dir, { engineUrl });
      const admin = (await json(a.app, "/v1/sessions", { user: "ADMIN" })).body.token as string;
      const sql = async (e: ReturnType<typeof edge>, q: string) => json(e.app, "/v1/sql", { sql: q }, { authorization: `Bearer ${admin}` });
      expect((await sql(a, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
      expect((await sql(a, "CREATE WAREHOUSE w AUTO_SUSPEND = 60")).status).toBe(200);
      const state = async (e: ReturnType<typeof edge>) => {
        const r = await sql(e, "SHOW WAREHOUSES LIKE 'W'");
        const i = (r.body.columns as { name: string }[]).findIndex((c) => c.name === "state");
        return (r.body.rows as unknown[][])[0]?.[i];
      };
      expect(await state(a)).toBe("STARTED");
      a.close();
      // 再起動（AUTO_SUSPEND の1秒を1ミリ秒に縮める）。記録から STARTED に戻り、タイマーを入れ直して止める。
      const b = edge(dir, { engineUrl, secondMs: 1 });
      const until = Date.now() + 2_000;
      while ((await state(b)) !== "SUSPENDED") {
        if (Date.now() > until) throw new Error("the warehouse did not auto-suspend after the restart");
        await new Promise((r) => setTimeout(r, 10));
      }
      b.close();
    } finally {
      server.close();
    }
  });
});

describe.skipIf(!existsSync(engineServer))("読み取り応答の喪失と実体の停止", () => {
  it.each([true, false])("管理対象の実体の停止だけで回収を再開する (managed=%s)", async (managed) => {
    // Drive the collector manually, using a real child for the managed case.
    const timer = vi.spyOn(collector, "startCollector").mockReturnValue(() => {});
    const lost = vi.spyOn(HttpEngine.prototype, "execute").mockRejectedValueOnce(Error("reply lost"));
    const health = managed ? undefined : vi.spyOn(HttpEngine.prototype, "ensureRunning").mockResolvedValue(undefined);
    const a = edge(":memory:", { gcCommand: engineServer, ...(managed ? { engineCommand: engineServer } : {}) });
    try {
      const admin = (await json(a.app, "/v1/sessions", { user: "ADMIN" })).body.token;
      const sql = (q: string) => json(a.app, "/v1/sql", { sql: q }, { authorization: `Bearer ${admin}` });
      const collect = () => a.account.collect(async () => ({
        storage_bytes: "0", expired: 0, deleted: 0, unregistered: 0, deferred: 0, roots: [],
      }));
      expect((await sql("USE ROLE ACCOUNTADMIN")).status).toBe(200);
      expect((await sql("CREATE WAREHOUSE w AUTO_SUSPEND = 0")).status).toBe(200);
      expect((await sql("SELECT 1")).status).toBe(500);
      expect(lost).toHaveBeenCalledOnce();
      expect(await collect()).toEqual({ busy: true });
      expect((await sql("ALTER WAREHOUSE w SUSPEND")).status).toBe(200);
      if (managed) await vi.waitFor(async () => expect(await collect()).toHaveProperty("deleted", 0), { timeout: 5000 });
      else expect(await collect()).toEqual({ busy: true });
    } finally {
      a.close();
      health?.mockRestore();
      lost.mockRestore();
      timer.mockRestore();
    }
  }, 30_000);
});

describe.skipIf(!existsSync(engineServer))("ネイティブ版の終了と費用の上限", () => {
  it("終了で止めたエンジンのプロセスの稼働を閉じ、止まっていた時間を1日の実行時間に数えない", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-edge-"));
    const limits = { ...NO_LIMITS, daily_run_seconds: 1 };
    const a = edge(dir, { engineCommand: engineServer, limits });
    const admin = (await json(a.app, "/v1/sessions", { user: "ADMIN" })).body.token as string;
    const sql = async (e: ReturnType<typeof edge>, q: string) => json(e.app, "/v1/sql", { sql: q }, { authorization: `Bearer ${admin}` });
    expect((await sql(a, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
    expect((await sql(a, "CREATE WAREHOUSE w AUTO_SUSPEND = 60")).status).toBe(200);
    const daily = async (e: ReturnType<typeof edge>) => {
      const r = await sql(e, "SHOW LIMITS");
      return (r.body.rows as unknown[][]).find((row) => row[0] === "daily_run_time")?.[2];
    };
    const running = async (e: ReturnType<typeof edge>) => {
      const r = await sql(e, "SHOW LIMITS");
      return (r.body.rows as unknown[][]).find((row) => row[0] === "running_instances")?.[2];
    };
    expect(await running(a)).toBe(1);
    a.close();
    // 止まっている間（1日の上限より長い）は数えない。
    await new Promise((r) => setTimeout(r, 1_500));
    const b = edge(dir, { limits });
    expect(await daily(b)).toBe(0);
    b.close();
  }, 30_000);
});

describe.skipIf(!existsSync(engineServer))("ネイティブ版の待機プール", () => {
  it("待機中のプロセスを先に起動し、ウェアハウスの起動で引き取って補充する。終了で止めて稼働を閉じる", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-edge-"));
    const limits = { ...NO_LIMITS, max_instances: 3, warm_pool: 1 };
    const a = edge(dir, { engineCommand: engineServer, limits });
    const admin = (await json(a.app, "/v1/sessions", { user: "ADMIN" })).body.token as string;
    const sql = async (e: ReturnType<typeof edge>, q: string) => json(e.app, "/v1/sql", { sql: q }, { authorization: `Bearer ${admin}` });
    const used = async (e: ReturnType<typeof edge>, name: string) => {
      const r = await sql(e, "SHOW LIMITS");
      return (r.body.rows as unknown[][]).find((row) => row[0] === name)?.[2];
    };
    const until = async (cond: () => boolean | Promise<boolean>) => {
      const deadline = Date.now() + 20_000;
      while (!(await cond())) {
        if (Date.now() > deadline) throw new Error("timed out");
        await new Promise((r) => setTimeout(r, 20));
      }
    };
    const logged: string[] = [];
    const spy = vi.spyOn(console, "error").mockImplementation((line: unknown) => {
      logged.push(String(line));
    });
    try {
      expect((await sql(a, "USE ROLE ACCOUNTADMIN")).status).toBe(200);
      await until(() => a.pool?.readyCount() === 1);
      expect(await used(a, "warm_pool")).toBe(1);
      expect(await used(a, "running_instances")).toBe(1);
      // 起動するウェアハウスが待機中のプロセスを引き取る（稼働は付け替えるので2つにならない）。
      expect((await sql(a, "CREATE WAREHOUSE w")).status).toBe(200);
      await until(() => logged.some((line) => line.includes('"event":"engine_process_adopted"') && line.includes('"slot":"pool-1"')));
      // 補充する。
      await until(async () => (await used(a, "warm_pool")) === 1 && (await used(a, "running_instances")) === 2);
    } finally {
      a.close();
      spy.mockRestore();
    }
    const b = edge(dir, { limits: { ...limits, warm_pool: 0 } });
    expect(await used(b, "running_instances")).toBe(0);
    b.close();
  }, 60_000);
});

describe("ネイティブ版の門", () => {
  it("知らないセッションや、セッションのものでないウェアハウスの名前では門を作らない", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-edge-"));
    const e = edge(dir);
    for (let i = 0; i < 20; i++) {
      const r = await json(e.app, "/v1/sql", { sql: "SELECT 1", warehouse: `forged_${i}` }, { authorization: "Bearer nope" });
      expect(r.body.code).toBe("OBJECT_NOT_FOUND");
    }
    expect(e.gateCount()).toBe(0);
    const admin = (await json(e.app, "/v1/sessions", { user: "ADMIN" })).body.token as string;
    await json(e.app, "/v1/sql", { sql: "USE ROLE ACCOUNTADMIN" }, { authorization: `Bearer ${admin}` });
    await json(e.app, "/v1/sql", { sql: "CREATE WAREHOUSE real_wh" }, { authorization: `Bearer ${admin}` });
    for (let i = 0; i < 5; i++) {
      await json(e.app, "/v1/sql", { sql: "SELECT 1", warehouse: `other_${i}` }, { authorization: `Bearer ${admin}` });
    }
    // 送り直された先（セッションのウェアハウス）の門だけができる。
    expect(e.gateCount()).toBe(1);
    e.close();
  });
});
