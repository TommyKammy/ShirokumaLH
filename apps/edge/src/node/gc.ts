import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { AccountService } from "../account/service";

// Both scheduling and storage operations live in the Rust worker. Only
// anonymous pipes connect it to the owning account; there is no HTTP route.
export function startCollector(account: AccountService, command: string, env: NodeJS.ProcessEnv) {
  const worker = spawn(command, ["--gc-worker"], { env, stdio: ["pipe", "pipe", "inherit"] });
  const lines = createInterface({ input: worker.stdout })[Symbol.asyncIterator]();
  const run = async () => {
    for (;;) {
      const tick = await lines.next();
      if (tick.done) return;
      if (tick.value !== "tick") throw Error("Invalid GC tick");
      try {
        const result = await account.collect(async (input) => {
          worker.stdin.write(JSON.stringify(input) + "\n");
          const next = await lines.next();
          if (next.done) throw Error("GC worker stopped");
          const reply = JSON.parse(next.value);
          if (reply.error) throw Error("GC rescan required");
          return reply;
        });
        if ("deleted" in result) console.info("GC completed", result.expired, result.unregistered, result.deleted);
      } catch {
        console.warn("GC deferred; check the maintenance worker and journal");
      }
      if (worker.stdin.destroyed) return;
      worker.stdin.write("done\n");
    }
  };
  worker.on("error", () => console.warn("GC worker unavailable"));
  worker.stdin.on("error", () => worker.kill());
  void run().catch(() => worker.kill());
  return () => {
    worker.kill();
  };
}
