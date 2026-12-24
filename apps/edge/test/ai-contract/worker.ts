// Local-only contract test entry. Never deployed; gated by an ephemeral key.
import app, { AccountDO as ProductionAccount } from "../../src/index";
import { accountStub } from "../../src/placement";
import type { Env } from "../../src/env";
import { runAiContract, type AiContractAction } from "./suite";

type ContractEnv = Env & {
  AI_CONTRACT_KEY?: string;
  AI_API_TOKEN?: string;
  AI_ROUTE_JSON?: string;
  AI_DAILY_BUDGET_MICROS?: string;
};

export class AccountDO extends ProductionAccount {
  aiContract(action: AiContractAction) {
    const env = this.env as ContractEnv;
    return runAiContract(this.service, action, env.AI_API_TOKEN ?? "");
  }
}

function readAction(value: unknown): AiContractAction | null {
  if (typeof value !== "object" || value === null) return null;
  const action = (value as { action?: unknown }).action;
  return action === "run" || action === "afterRestart" ? action : null;
}

export default {
  async fetch(request: Request, env: ContractEnv, ctx: ExecutionContext) {
    if (new URL(request.url).pathname !== "/__ai_contract") return app.fetch(request, env, ctx);
    if (!env.AI_CONTRACT_KEY || request.headers.get("x-contract-key") !== env.AI_CONTRACT_KEY) {
      return new Response(null, { status: 403 });
    }
    if (request.method !== "POST") return new Response(null, { status: 405 });
    let action: AiContractAction | null;
    try {
      action = readAction(await request.json());
    } catch {
      return new Response(null, { status: 400 });
    }
    if (action === null) return new Response(null, { status: 400 });
    try {
      const account = accountStub(env) as unknown as Pick<AccountDO, "aiContract">;
      return Response.json(await account.aiContract(action));
    } catch (error) {
      console.error("AI contract probe failed", error);
      return Response.json({ error: "AI contract probe failed" }, { status: 500 });
    }
  },
};
