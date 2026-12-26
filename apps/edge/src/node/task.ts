import type { AccountService } from "../account/service";
import { type RestartOptions, startWorkerSupervisor } from "./supervisor";

// Native task scheduling uses the Rust tokio timer (--task-worker). The timer only emits ticks;
// every launch claim and state change happens in the account journal, separate from GC.
export function startTaskScheduler(
  account: AccountService,
  command: string,
  env: NodeJS.ProcessEnv,
  restart: RestartOptions = {},
): () => void {
  return startWorkerSupervisor({
    name: "task",
    command,
    args: ["--task-worker"],
    env,
    ...restart,
    async onTick() {
      try {
        await account.taskTick();
      } catch (e) {
        console.warn(JSON.stringify({ event: "task_tick_deferred", error: String(e) }));
      }
    },
  });
}
