// ネイティブ版の、サイズごとのエンジンのプロセス（計画1A-03のステップ3）。実際のエンジンサーバー（crates/server）を
// 起動・停止する。`cargo build -p shirokuma-server` で作った target/debug/shirokuma-server がなければ飛ばす
// （カタログの変数を渡さないので、エンジンは /healthz だけに答える待機の状態で起動する）。
import { existsSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { EngineProcesses, engineEnvFrom, sizeEnv } from "../src/node/processes";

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
