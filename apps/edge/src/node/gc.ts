import type { AccountService } from "../account/service";
import type { GCReport } from "../account/gc";
import { type RestartOptions, startWorkerSupervisor } from "./supervisor";

// Both scheduling and storage operations live in the Rust worker. Only
// anonymous pipes connect it to the owning account; there is no HTTP route.
export function startCollector(
  account: AccountService,
  command: string,
  env: NodeJS.ProcessEnv,
  restart: RestartOptions = {},
): () => void {
  return startWorkerSupervisor({
    name: "gc",
    command,
    args: ["--gc-worker"],
    env,
    ...restart,
    async onTick(worker) {
      try {
        const result = await account.collect(async (input) => {
          worker.child.stdin.write(JSON.stringify(input) + "\n");
          const next = await worker.lines.next();
          if (next.done) throw Error("GC worker stopped");
          const reply: unknown = JSON.parse(next.value);
          if (typeof reply !== "object" || reply === null) throw Error("Invalid GC reply");
          if ("error" in reply && reply.error) throw Error("GC rescan required");
          return reply as GCReport | { roots: string[] };
        });
        if ("deleted" in result) console.info("GC completed", result.expired, result.unregistered, result.deleted);
      } catch {
        console.warn("GC deferred; check the maintenance worker and journal");
      }
    },
  });
}
