import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { AccountService } from "../account/service";

// Native task scheduling uses the Rust tokio timer (--task-worker). The timer only emits ticks;
// every launch claim and state change happens in the account journal, separate from GC.
export function startTaskScheduler(account: AccountService, command: string, env: NodeJS.ProcessEnv) {
  const worker = spawn(command, ["--task-worker"], { env, stdio: ["pipe", "pipe", "inherit"] });
  const lines = createInterface({ input: worker.stdout })[Symbol.asyncIterator]();
  const run = async () => {
    for (;;) {
      const tick = await lines.next();
      if (tick.done) return;
      if (tick.value !== "tick") throw Error("Invalid task tick");
      try {
        await account.taskTick();
      } catch (e) {
        console.warn(JSON.stringify({ event: "task_tick_deferred", error: String(e) }));
      }
      if (worker.stdin.destroyed) return;
      worker.stdin.write("done\n");
    }
  };
  worker.on("error", () => console.warn("Task worker unavailable"));
  worker.stdin.on("error", () => worker.kill());
  void run().catch(() => worker.kill());
  return () => {
    worker.kill();
  };
}
