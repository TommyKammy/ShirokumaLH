import { WorkflowEntrypoint, type WorkflowStep, type WorkflowEvent } from "cloudflare:workers";
import type { Env } from "./env";
import { accountStub } from "./placement";

export class CollectionWorkflow extends WorkflowEntrypoint<Env, unknown> {
  async run(_event: WorkflowEvent<unknown>, step: WorkflowStep) {
    await step.do("collect", { retries: { limit: 3, delay: "1 minute", backoff: "exponential" } }, async () => {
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

export async function scheduled(_event: ScheduledController, env: Env) {
  if (env.GC_ENGINE_URL && env.GC_WORKFLOW) await env.GC_WORKFLOW.create();
}
