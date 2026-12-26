import { WorkflowEntrypoint, type WorkflowStep, type WorkflowEvent } from "cloudflare:workers";
import type { Env } from "./env";
import { accountStub } from "./placement";

export class CollectionWorkflow extends WorkflowEntrypoint<Env, unknown> {
  async run(_event: WorkflowEvent<unknown>, step: WorkflowStep) {
    if (this.env.ACCOUNT_MAINTENANCE_FROZEN === "1") return { skipped: "ACCOUNT_MAINTENANCE_FROZEN" };
    await step.do("collect", { retries: { limit: 3, delay: "1 minute", backoff: "exponential" } }, async () => {
      // 再試行の開始時に凍結されていたら、Account の回収を呼ばずに終える（3B-03 / ADR-0003）。
      if (this.env.ACCOUNT_MAINTENANCE_FROZEN === "1") return { skipped: "ACCOUNT_MAINTENANCE_FROZEN" };
      const report = await accountStub(this.env).collect();
      if ("busy" in report) throw Error("Waiting for active leases");
      console.info("GC completed", report.expired, report.unregistered, report.deleted);
      return {
        expired: report.expired,
        unregistered: report.unregistered,
        deleted: report.deleted,
        deferred: report.deferred,
      };
    });
  }
}

export async function scheduled(event: ScheduledController, env: Env) {
  // ADR-0003 / 3B-03: 凍結中は新しい GC・Task の Workflow を起動しない（停止移送と経路切替のため）。
  if (env.ACCOUNT_MAINTENANCE_FROZEN === "1") return;
  // GC の起動周期と Task の起動周期を分ける（仕様書 §9.13.2）。GC の cron は従来のまま。
  if ((event as { cron?: string }).cron === "17 18 * * *") {
    if (env.GC_ENGINE_URL && env.GC_WORKFLOW) await env.GC_WORKFLOW.create();
    return;
  }
  if (env.TASK_WORKFLOW) await env.TASK_WORKFLOW.create();
}
