// ネイティブ版の、ウェアハウスのサイズごとのエンジンのプロセス（計画1A-03のステップ3。仕様書 §6.2）。
//
// Workers版がサイズごとのContainerを起動・停止するのと同じく、ウェアハウスとサイズの組ごとにエンジンサーバー
// （crates/server）のプロセスを起動・停止する。サイズの変更中は、前のサイズのプロセスが実行中の文を終えるまで、
// 2つのプロセスが同時に動く（gate.ts）。
//
// CPUとメモリの上限（NATIVE_SIZES）:
//   - CPU: 文を実行するスレッドの数と並列度（`SHIROKUMA_TARGET_PARTITIONS`。crates/server の running.rs）。
//   - メモリ: クエリが使うメモリの上限（`SHIROKUMA_MEMORY_LIMIT`。超えた分はディスクへ退避する。crates/engine の
//     runtime.rs）。Containerと同じく、割り当ての2/3にする。OSの上限（cgroupなど）は掛けない。
//
// プロセスはエッジのプロセスの子で、エッジが終わるときに止める（close）。待ち受けのポートは空いているものを選ぶ。
import { type ChildProcess, spawn } from "node:child_process";
import { createServer } from "node:net";
import type { WarehouseRequest } from "../core/types";
import { edgeError } from "../core/wasm";
import { HttpEngine } from "../engine/http";
import type { EnginePort } from "../warehouse/gate";

/** サイズごとのCPUとメモリ（Snowflakeと同じく、1つ大きいサイズで倍にする）。 */
export const NATIVE_SIZES: Readonly<Record<string, { cpus: number; memoryGiB: number }>> = {
  XSMALL: { cpus: 1, memoryGiB: 2 },
  SMALL: { cpus: 2, memoryGiB: 4 },
  MEDIUM: { cpus: 4, memoryGiB: 8 },
};

/** サイズのCPUとメモリの上限を、エンジンの環境変数にする。 */
export function sizeEnv(size: string): Record<string, string> {
  const spec = NATIVE_SIZES[size];
  if (spec === undefined) throw edgeError("WAREHOUSE_SIZE_NOT_AVAILABLE", `Warehouse size ${size} is not available.`);
  return {
    SHIROKUMA_MEMORY_LIMIT: `${Math.floor((spec.memoryGiB * 1024 * 2) / 3)}M`,
    SHIROKUMA_TARGET_PARTITIONS: String(spec.cpus),
  };
}

/** エンジンに渡す、OSとRustの実行の変数。 */
const PASS_THROUGH = new Set(["PATH", "HOME", "TMPDIR", "TMP", "TEMP", "LANG", "RUST_LOG", "RUST_BACKTRACE"]);

/**
 * エッジの環境変数のうち、エンジンに渡すもの（`SHIROKUMA_` で始まるもの。エッジだけの `SHIROKUMA_EDGE_` は除く）。
 * エッジの秘密（`BETTER_AUTH_SECRET`・`OIDC_CLIENT_SECRET`・`SETUP_TOKEN` など）はエンジンに渡さない。
 */
export function engineEnvFrom(env: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const out: NodeJS.ProcessEnv = {};
  for (const [k, v] of Object.entries(env)) {
    if (v === undefined) continue;
    if ((k.startsWith("SHIROKUMA_") && !k.startsWith("SHIROKUMA_EDGE_")) || PASS_THROUGH.has(k)) out[k] = v;
  }
  return out;
}

export interface ProcessConfig {
  /** エンジンサーバーの実行ファイル（`shirokuma-server`）。 */
  command: string;
  /** 子のプロセスに渡す環境変数（カタログの接続など。サイズの上限と待ち受けは上書きする）。 */
  env: NodeJS.ProcessEnv;
  /** 待ち受けを始めるまで待つ時間（ミリ秒）。 */
  readyTimeoutMs?: number;
  /** 待機プールのスロットのプロセス（adopt で引き取る。引き取ったらプールから外す）。 */
  pool?: (slot: string) => EngineProcesses | undefined;
}

const READY_TIMEOUT_MS = 60_000;
const STOP_TIMEOUT_MS = 10_000;

export interface Running {
  child: ChildProcess;
  engine: HttpEngine;
  /** 待ち受けを始めた（失敗したら拒否）。 */
  ready: Promise<void>;
  exited: Promise<void>;
}

/** 空いているポート。 */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.unref();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      const port = typeof address === "object" && address !== null ? address.port : 0;
      server.close(() => resolve(port));
    });
  });
}

/** 1つのウェアハウスの、サイズごとのエンジンのプロセス。 */
export class EngineProcesses implements EnginePort {
  private closed = false;
  private readonly running = new Map<string, Running>();
  /** 起動・停止をサイズごとに1つずつ行う。 */
  private readonly busy = new Map<string, Promise<unknown>>();

  constructor(
    /** ログに出すウェアハウスの名前。 */
    private readonly warehouse: string,
    private readonly config: ProcessConfig,
  ) {}

  /** 動いているサイズ（テスト・ログ用）。 */
  sizes(): string[] {
    return [...this.running.keys()];
  }

  private serial<T>(size: string, f: () => Promise<T>): Promise<T> {
    const run = (this.busy.get(size) ?? Promise.resolve()).catch(() => undefined).then(f);
    const settled = run.catch(() => undefined);
    this.busy.set(size, settled);
    void settled.then(() => {
      if (this.busy.get(size) === settled) this.busy.delete(size);
    });
    return run;
  }

  ensureRunning(size: string): Promise<void> {
    const r = this.running.get(size);
    if (r !== undefined && r.child.exitCode === null && r.child.signalCode === null) return r.ready;
    return this.serial(size, async () => {
      const again = this.running.get(size);
      if (again !== undefined && again.child.exitCode === null && again.child.signalCode === null) return again.ready;
      await this.start(size);
    });
  }

  private async start(size: string): Promise<void> {
    const limits = sizeEnv(size);
    const port = await freePort();
    if (this.closed) throw edgeError("WAREHOUSE_SUSPENDED", "The edge is shutting down.");
    const child = spawn(this.config.command, [], {
      env: { ...this.config.env, ...limits, SHIROKUMA_LISTEN: `127.0.0.1:${port}` },
      stdio: ["ignore", "inherit", "inherit"],
    });
    const exited = new Promise<void>((resolve) => {
      child.once("exit", () => resolve());
      child.once("error", () => resolve());
    });
    const engine = new HttpEngine(`http://127.0.0.1:${port}`);
    const ready = (async () => {
      const deadline = Date.now() + (this.config.readyTimeoutMs ?? READY_TIMEOUT_MS);
      for (;;) {
        if (child.exitCode !== null || child.signalCode !== null) {
          throw edgeError("WAREHOUSE_SUSPENDED", `the engine for ${this.warehouse} (${size}) exited before it became ready`);
        }
        try {
          await engine.ensureRunning();
          return;
        } catch {
          // まだ待ち受けていない
        }
        if (Date.now() > deadline) {
          child.kill("SIGKILL");
          throw edgeError("WAREHOUSE_SUSPENDED", `the engine for ${this.warehouse} (${size}) did not become ready in time`);
        }
        await new Promise((r) => setTimeout(r, 100));
      }
    })();
    const entry: Running = { child, engine, ready, exited };
    this.running.set(size, entry);
    // 止めていないのに終わったら、動いていない扱いにする（次の ensureRunning で起動し直す）。
    void exited.then(() => {
      if (this.running.get(size) === entry) this.running.delete(size);
    });
    try {
      await ready;
    } catch (e) {
      if (this.running.get(size) === entry) this.running.delete(size);
      throw e;
    }
    console.error(JSON.stringify({ event: "engine_process_started", warehouse: this.warehouse, size, pid: child.pid, port }));
  }

  stop(size: string): Promise<void> {
    return this.serial(size, async () => {
      const r = this.running.get(size);
      if (r === undefined) return;
      this.running.delete(size);
      if (r.child.exitCode === null && r.child.signalCode === null) {
        r.child.kill("SIGTERM");
        const timer = setTimeout(() => r.child.kill("SIGKILL"), STOP_TIMEOUT_MS);
        await r.exited;
        clearTimeout(timer);
      }
      console.error(JSON.stringify({ event: "engine_process_stopped", warehouse: this.warehouse, size, pid: r.child.pid }));
    });
  }

  /** 動いているそのサイズのエンジン。止まっていれば WAREHOUSE_SUSPENDED。 */
  engine(size: string): HttpEngine {
    const r = this.running.get(size);
    if (r === undefined) throw edgeError("WAREHOUSE_SUSPENDED", `the engine for ${this.warehouse} (${size}) is not running`);
    return r.engine;
  }

  execute(size: string, request: WarehouseRequest): Promise<Response> {
    try {
      return this.engine(size).execute(size, request);
    } catch (e) {
      return Promise.reject(e);
    }
  }

  checkMappingPins(size: string, pins: string): Promise<boolean> {
    return this.engine(size).checkMappingPins(size, pins);
  }

  profile(size: string, queryId: string): Promise<string | null> {
    try {
      return this.engine(size).profile(size, queryId);
    } catch {
      return Promise.resolve(null);
    }
  }

  async cancel(size: string, queryId: string, reason?: "abort" | "monitor"): Promise<void> {
    // 動いていなければ、実行中の文はない。
    const r = this.running.get(size);
    if (r !== undefined) await r.engine.cancel(size, queryId, reason);
  }

  /** そのサイズのプロセスが動いているか。 */
  async isRunning(size: string): Promise<boolean> {
    const r = this.running.get(size);
    return r !== undefined && r.child.exitCode === null && r.child.signalCode === null;
  }

  /** 動いているそのサイズのプロセスを渡す（待機プールから門へ）。渡したプロセスは、ここでは止めない。 */
  take(size: string): Running | undefined {
    const r = this.running.get(size);
    if (r === undefined || r.child.exitCode !== null || r.child.signalCode !== null) return undefined;
    this.running.delete(size);
    return r;
  }

  /**
   * 待機プールのスロット `slot` のプロセスを、このウェアハウスのそのサイズのプロセスにする（仕様書 §6.3）。もう止まって
   * いれば何もしない（次の ensureRunning で起動する）。
   */
  async adopt(size: string, slot: string): Promise<void> {
    await this.serial(size, async () => {
      if (this.closed) return;
      const r = this.config.pool?.(slot)?.take(size);
      if (r === undefined || this.running.has(size)) {
        r?.child.kill("SIGTERM");
        return;
      }
      this.running.set(size, r);
      void r.exited.then(() => {
        if (this.running.get(size) === r) this.running.delete(size);
      });
      console.error(JSON.stringify({ event: "engine_process_adopted", warehouse: this.warehouse, size, slot, pid: r.child.pid }));
    });
  }

  /** 起動枠の確保から spawn までの間や停止報告の前に終了しても、稼働を閉じる。 */
  kill(): string[] {
    this.closed = true;
    const sizes = [...new Set([...this.running.keys(), ...this.busy.keys()])];
    for (const r of this.running.values()) r.child.kill("SIGTERM");
    this.running.clear();
    return sizes;
  }
}
