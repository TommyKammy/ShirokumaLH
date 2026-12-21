// Internal metadata operations. No path or registration proof comes from the SQL client.
import type { ApplyReply, Entry } from "../core/types";
import { CoreFailure, edgeError } from "../core/wasm";

type Table = { namespace: string; table: string; target_namespace: string; target: string; evidence: string };
type Plan = {
  uuid: string;
  root: string;
  snapshot: string | null;
  schema_id: number;
  source_uuid: string;
  metadata: string;
};
export type CloneReply =
  | { kind: "plan_clone"; operation: string; tables: Table[] }
  | {
      kind: "clone_step";
      operation: string;
      actor: string | null;
      child: number;
      table: Table;
      plan: Plan;
      send: boolean;
    };
export type CloneAction =
  | { stage: "planned"; plans: Plan[] }
  | { stage: "failed"; code: string }
  | { stage: "proof"; child: number; confirmed: boolean; rejected: boolean };
type Step = { stage: "plan"; table: Table } | { stage: "register" | "inspect"; table: Table; plan: Plan };
type ResponseBody = { failure?: string; rejected?: boolean; confirmed?: boolean; plan?: Plan };
export type CloneTransport = (step: Step) => Promise<ResponseBody>;

export function cloneHttp(base: string, token?: string, send: typeof fetch = fetch): CloneTransport {
  const url = new URL(token ? "/gc" : "/v1/clone", base);
  if (token && (token.length < 32 || (url.protocol !== "https:" && url.hostname !== "127.0.0.1")))
    throw Error("Invalid catalog endpoint");
  return async (step) => {
    const res = await send(url, {
      method: "POST",
      redirect: "manual",
      headers: { "content-type": "application/json", ...(token ? { authorization: "Bearer " + token } : {}) },
      body: JSON.stringify(token ? { stage: "clone", step } : step),
    });
    if (!res.ok) throw Error("Catalog unavailable");
    return res.json() as Promise<ResponseBody>;
  };
}

export async function resumeClone(
  session: string,
  initial: ApplyReply,
  transport: CloneTransport | undefined,
  apply: (entry: Entry) => ApplyReply,
  clock: () => number,
) {
  let state = initial;
  while (!("error" in state) && (state.kind === "plan_clone" || state.kind === "clone_step")) {
    const { operation } = state;
    const actor = state.kind === "clone_step" ? state.actor : null;
    let action: CloneAction;
    if (state.kind === "plan_clone") {
      const plans: Plan[] = [];
      action = { stage: "planned", plans };
      for (const table of state.tables) {
        const result = await transport?.({ stage: "plan", table }).catch(() => undefined);
        if (!result?.plan) {
          action = { stage: "failed", code: result?.failure ?? "INTERNAL_ERROR" };
          break;
        }
        plans.push(result.plan);
      }
    } else {
      const { table, plan, child, send } = state;
      let rejected = false;
      if (send) {
        const response = await transport?.({ stage: "register", table, plan }).catch(() => undefined);
        // Only the original send can prove non-registration. A transport
        // failure, or a table not yet visible to inspect, proves nothing.
        rejected = response?.rejected === true || !!response?.failure;
      }
      const evidence = !rejected && (await transport?.({ stage: "inspect", table, plan }).catch(() => undefined));
      action = { stage: "proof", child, rejected, confirmed: !!evidence && evidence.confirmed === true };
    }
    state = apply({ type: "step_clone", session, operation, actor, action, now: clock() });
  }
  if ("error" in state) throw new CoreFailure(state.error);
  if (state.kind !== "done") throw edgeError("INTERNAL_ERROR", "Unexpected CLONE result.");
  return state;
}
