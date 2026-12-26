import { WorkflowEntrypoint, type WorkflowStep, type WorkflowEvent } from "cloudflare:workers";
import type { Env } from "./env";
import { isMaintenanceFrozen } from "./freeze";
import { accountStub } from "./placement";
import { unwrap } from "./wire";

// Cloudflare の Cron Triggers から起動される Task の Workflow（仕様書 §9.13.2）。
// 予定の判定と実行権の確保は Account DO の台帳で行うので、再配信されても同じ実行を二重に起動しない。
// 3B-03: ACCOUNT_MAINTENANCE_FROZEN=1 のときは Task/Pipe の tick を呼ばない。開始時に凍結されていたら
// ステップ自体を作らず、実行中に凍結された再試行もステップの中で確かめ直して止める。
export class TaskWorkflow extends WorkflowEntrypoint<Env, unknown> {
  async run(_event: WorkflowEvent<unknown>, step: WorkflowStep) {
    if (isMaintenanceFrozen(this.env)) return { skipped: "ACCOUNT_MAINTENANCE_FROZEN" };
    await step.do("task-tick", { retries: { limit: 5, delay: "5 seconds", backoff: "exponential" } }, async () => {
      if (isMaintenanceFrozen(this.env)) return { ok: true, skipped: "ACCOUNT_MAINTENANCE_FROZEN" };
      await unwrap(await accountStub(this.env).taskTick());
      return { ok: true };
    });
  }
}
