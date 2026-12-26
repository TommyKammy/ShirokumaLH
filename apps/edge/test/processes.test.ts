// ネイティブ版の、サイズごとのエンジンのプロセス（計画1A-03のステップ3）と常駐する Task・GC のプロセス。
// `cargo build -p shirokuma-server` で作った target/debug/shirokuma-server がなければエンジンの試験だけを飛ばす
// （カタログの変数を渡さないので、エンジンは /healthz だけに答える待機の状態で起動する）。
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Readers } from "../src/account/gc";
import { startCollector } from "../src/node/gc";
import { EngineProcesses, engineEnvFrom, sizeEnv } from "../src/node/processes";
import { startTaskScheduler } from "../src/node/task";
import { Harness, standardSetup } from "./harness";

const server = new URL("../../../target/debug/shirokuma-server", import.meta.url).pathname;

describe("サイズごとのCPUとメモリの上限", () => {
  it("サイズの上限を環境変数にし、エッジの秘密はエンジンに渡さない", () => {
    expect(sizeEnv("XSMALL")).toEqual({ SHIROKUMA_MEMORY_LIMIT: "1365M", SHIROKUMA_TARGET_PARTITIONS: "1" });
    expect(sizeEnv("MEDIUM")).toEqual({ SHIROKUMA_MEMORY_LIMIT: "5461M", SHIROKUMA_TARGET_PARTITIONS: "4" });
    expect(() => sizeEnv("LARGE")).toThrow(/not available/);
    expect(
      engineEnvFrom({
        PATH: "/bin",
        SHIROKUMA_CATALOG_URI: "http://catalog",
        SHIROKUMA_EDGE_LISTEN: "127.0.0.1:1",
        BETTER_AUTH_SECRET: "secret",
        OIDC_CLIENT_SECRET: "secret",
        SETUP_TOKEN: "secret",
      }),
    ).toEqual({ PATH: "/bin", SHIROKUMA_CATALOG_URI: "http://catalog" });
  });
});

describe.skipIf(!existsSync(server))("エンジンのプロセスの起動・停止", () => {
  it("起動中に終了すると確保済みのサイズを返し、終了後に子プロセスを起動しない", async () => {
    const p = new EngineProcesses("WH", { command: server, env: engineEnvFrom(process.env) });
    const start = p.ensureRunning("XSMALL");
    expect(p.kill()).toEqual(["XSMALL"]);
    await expect(start).rejects.toMatchObject({ code: "WAREHOUSE_SUSPENDED" });
    expect(p.sizes()).toEqual([]);
  });
  it("サイズごとにプロセスを起動し、2つが同時に動き、止めたら答えなくなる", async () => {
    const p = new EngineProcesses("WH", { command: server, env: engineEnvFrom(process.env) });
    try {
      await p.ensureRunning("XSMALL");
      await p.ensureRunning("SMALL");
      expect(p.sizes().sort()).toEqual(["SMALL", "XSMALL"]);
      const small = p.engine("SMALL");
      await small.ensureRunning();
      await p.stop("XSMALL");
      expect(p.sizes()).toEqual(["SMALL"]);
      expect(() => p.engine("XSMALL")).toThrow(/not running/);
      // 止まっているサイズの中断は何もしない。
      await p.cancel("XSMALL", "q");
      await p.stop("SMALL");
      await expect(small.ensureRunning()).rejects.toThrow(/not reachable/);
      // 止めた後は、もう一度起動できる。
      await p.ensureRunning("XSMALL");
      expect(p.sizes()).toEqual(["XSMALL"]);
    } finally {
      await p.stop("XSMALL");
      await p.stop("SMALL");
    }
  }, 60_000);
});

const tempDirs: string[] = [];
const stops: (() => void)[] = [];

afterEach(() => {
  for (const stop of stops.splice(0)) stop();
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  vi.restoreAllMocks();
});

function writeWorker(dir: string, name: string, source: string): string {
  const path = join(dir, name);
  writeFileSync(path, source, { mode: 0o755 });
  chmodSync(path, 0o755);
  return path;
}

function readLog<T>(path: string): T[] {
  if (!existsSync(path)) return [];
  return readFileSync(path, "utf8")
    .split("\n")
    .filter((line) => line !== "")
    .map((line) => JSON.parse(line) as T);
}

const gcWorker = `#!/usr/bin/env node
const fs = require("node:fs");
const readline = require("node:readline");
const dir = process.env.WORKER_TEST_DIR;
const log = (value) => fs.appendFileSync(dir + "/gc.log", JSON.stringify(value) + "\\n");
const crashed = dir + "/crashed";
const generation = fs.existsSync(crashed) ? 2 : 1;
log({ event: "start", generation, pid: process.pid });
console.log("tick");
const lines = readline.createInterface({ input: process.stdin })[Symbol.asyncIterator]();
(async () => {
  for (;;) {
    const next = await lines.next();
    if (next.done) break;
    const line = next.value.trim();
    if (line === "done") continue;
    const request = JSON.parse(line);
    log({
      event: "request",
      generation,
      stage: request.stage,
      plan: request.plan,
      locked: request.inventory && request.inventory.locked,
    });
    if (request.stage === "plan") {
      console.log(JSON.stringify({ roots: [generation === 1 ? "old-root" : "fresh-root"] }));
    } else if (request.stage === "sweep") {
      if (generation === 1) {
        fs.writeFileSync(crashed, "1");
        process.exit(1);
      }
      console.log(JSON.stringify({
        storage_bytes: "0",
        expired: 0,
        unregistered: 0,
        deleted: 0,
        deferred: 0,
        roots: ["fresh-root"],
      }));
    }
  }
})();
`;

const taskWorker = `#!/usr/bin/env node
const fs = require("node:fs");
const readline = require("node:readline");
const dir = process.env.WORKER_TEST_DIR;
const log = (value) => fs.appendFileSync(dir + "/task.log", JSON.stringify(value) + "\\n");
const crashed = dir + "/crashed";
const generation = fs.existsSync(crashed) ? 2 : 1;
log({ event: "start", generation, pid: process.pid });
console.log("tick");
const lines = readline.createInterface({ input: process.stdin })[Symbol.asyncIterator]();
(async () => {
  for (;;) {
    const next = await lines.next();
    if (next.done) break;
    if (next.value.trim() !== "done") continue;
    log({ event: "done", generation });
    if (generation === 1) {
      fs.writeFileSync(crashed, "1");
      process.exit(1);
    }
  }
})();
`;

describe("ネイティブ版の常駐プロセス", () => {
  it("異常終了したGCプロセスを検知して再起動し、再計画した回収を1回だけ完了する", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-gc-worker-"));
    tempDirs.push(dir);
    const warnings: string[] = [];
    const infos: unknown[][] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => {
      warnings.push(args.map(String).join(" "));
    });
    vi.spyOn(console, "info").mockImplementation((...args) => {
      infos.push(args);
    });
    const script = writeWorker(dir, "gc-worker.cjs", gcWorker);
    const h = new Harness();
    h.account.enableCollection(new Readers((sql, ...args) => h.db.prepare(sql).all(...args)));
    const stop = startCollector(h.account, script, { PATH: process.env.PATH ?? "", WORKER_TEST_DIR: dir }, {
      restartDelayMs: 10,
      maxRestartDelayMs: 40,
    });
    stops.push(stop);
    await vi.waitFor(() => {
      const entries = readLog<Record<string, unknown>>(join(dir, "gc.log"));
      expect(entries.filter((e) => e.event === "request" && e.generation === 2).map((e) => e.stage)).toEqual(["plan", "sweep"]);
      expect(infos.some((args) => args[0] === "GC completed")).toBe(true);
    }, { timeout: 5000 });
    const entries = readLog<Record<string, unknown>>(join(dir, "gc.log"));
    expect(entries.filter((e) => e.event === "start").map((e) => e.generation)).toEqual([1, 2]);
    const first = entries.filter((e) => e.event === "request" && e.generation === 1);
    expect(first.map((e) => e.stage)).toEqual(["plan", "sweep"]);
    const second = entries.filter((e) => e.event === "request" && e.generation === 2);
    expect(second).toHaveLength(2);
    expect(second[0]).toMatchObject({ stage: "plan", locked: true });
    expect(second[1]).toMatchObject({ stage: "sweep", plan: { roots: ["fresh-root"] } });
    expect(warnings.some((line) => line.includes('"event":"gc_worker_exited"') && line.includes('"code":1'))).toBe(true);
    expect(infos.filter((args) => args[0] === "GC completed")).toHaveLength(1);
    stop();
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(readLog<Record<string, unknown>>(join(dir, "gc.log")).filter((e) => e.event === "start")).toHaveLength(2);
  }, 15_000);

  it("異常終了したTaskプロセスを検知して再起動し、同じ予定処理を重複させない", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-task-worker-"));
    tempDirs.push(dir);
    const warnings: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => {
      warnings.push(args.map(String).join(" "));
    });
    let now = 1_700_000_000_000;
    const h = new Harness({ clock: () => now });
    const { admin } = await standardSetup(h);
    await h.all(
      admin,
      `CREATE TABLE sales.raw.dst (id NUMBER);
       CREATE TASK task_restart WAREHOUSE = wh SCHEDULE = '1 MINUTES' AS INSERT INTO sales.raw.dst VALUES (1);
       DROP TABLE sales.raw.dst;
       ALTER TASK task_restart RESUME`,
    );
    now += 60_000;
    const script = writeWorker(dir, "task-worker.cjs", taskWorker);
    const stop = startTaskScheduler(h.account, script, { PATH: process.env.PATH ?? "", WORKER_TEST_DIR: dir }, {
      restartDelayMs: 10,
      maxRestartDelayMs: 40,
    });
    stops.push(stop);
    await vi.waitFor(() => {
      const entries = readLog<Record<string, unknown>>(join(dir, "task.log"));
      expect(entries.filter((e) => e.event === "start").map((e) => e.generation)).toEqual([1, 2]);
      expect(entries.filter((e) => e.event === "done").map((e) => e.generation)).toEqual([1, 2]);
    }, { timeout: 5000 });
    const taskSteps = h.log.entries.filter((e) => e.type === "task_step");
    expect(taskSteps).toHaveLength(1);
    expect(taskSteps[0]).toMatchObject({ action: { stage: "fail" } });
    expect(warnings.some((line) => line.includes('"event":"task_worker_exited"') && line.includes('"code":1'))).toBe(true);
    stop();
  }, 15_000);

  it("CIのTypeScriptジョブがNode・プロセス試験の前にエンジンサーバーを構築する", () => {
    const workflow = readFileSync(new URL("../../../.github/workflows/ci.yml", import.meta.url), "utf8");
    const lines = workflow.split("\n");
    const start = lines.findIndex((line) => line === "  typescript:");
    expect(start).toBeGreaterThanOrEqual(0);
    let end = lines.length;
    for (let i = start + 1; i < lines.length; i++) {
      if (/^ {2}[A-Za-z0-9_-]+:\s*$/.test(lines[i] ?? "")) {
        end = i;
        break;
      }
    }
    const job = lines.slice(start, end).join("\n");
    const build = job.indexOf("cargo build -p shirokuma-server");
    const test = job.indexOf("run: pnpm test");
    expect(build).toBeGreaterThanOrEqual(0);
    expect(test).toBeGreaterThan(build);
  });
});

describe.skipIf(!existsSync(server))("ネイティブ版のTaskワーカーの異常終了", () => {
  it("実プロセスを強制終了しても検知して再起動し、tick を続ける", async () => {
    const dir = mkdtempSync(join(tmpdir(), "shirokuma-real-task-worker-"));
    tempDirs.push(dir);
    const pidLog = join(dir, "pids.log");
    const wrapper = join(dir, "task-worker.sh");
    writeFileSync(wrapper, `#!/bin/sh\necho $$ >> "$WORKER_PID_LOG"\nexec "$REAL_SERVER" "$@"\n`, { mode: 0o755 });
    chmodSync(wrapper, 0o755);
    const warnings: string[] = [];
    vi.spyOn(console, "warn").mockImplementation((...args) => {
      warnings.push(args.map(String).join(" "));
    });
    let ticks = 0;
    const account = {
      taskTick: async () => {
        ticks++;
      },
    } as unknown as Parameters<typeof startTaskScheduler>[0];
    const stop = startTaskScheduler(
      account,
      wrapper,
      {
        PATH: process.env.PATH ?? "",
        WORKER_PID_LOG: pidLog,
        REAL_SERVER: server,
        SHIROKUMA_TASK_INTERVAL_SECONDS: "1",
      },
      { restartDelayMs: 20, maxRestartDelayMs: 40 },
    );
    stops.push(stop);
    const pids = () => (existsSync(pidLog) ? readFileSync(pidLog, "utf8").trim().split("\n").filter(Boolean) : []);
    await vi.waitFor(() => {
      expect(pids()).toHaveLength(1);
      expect(ticks).toBeGreaterThanOrEqual(1);
    }, { timeout: 5000 });
    process.kill(Number(pids()[0]), "SIGKILL");
    await vi.waitFor(() => {
      expect(pids().length).toBeGreaterThanOrEqual(2);
      expect(ticks).toBeGreaterThanOrEqual(2);
    }, { timeout: 5000 });
    expect(warnings.some((line) => line.includes('"event":"task_worker_exited"') && line.includes('"signal":"SIGKILL"'))).toBe(true);
    stop();
  }, 15_000);
});
