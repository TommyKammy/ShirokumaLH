import { WorkflowEntrypoint, type WorkflowStep, type WorkflowEvent } from "cloudflare:workers";
import type { Env } from "./env";
import { accountStub } from "./placement";
import { unwrap } from "./wire";

// Cloudflare の Cron Triggers から起動される Task の Workflow（仕様書 §9.13.2）。
// 予定の判定と実行権の確保は Account DO の台帳で行うので、再配信されても同じ実行を二重に起動しない。
export class TaskWorkflow extends WorkflowEntrypoint<Env, unknown> {
  async run(_event: WorkflowEvent<unknown>, step: WorkflowStep) {
    await step.do("task-tick", { retries: { limit: 5, delay: "5 seconds", backoff: "exponential" } }, async () => {
      await unwrap(await accountStub(this.env).taskTick());
      return { ok: true };
    });
  }
}
