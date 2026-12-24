// Local-only native contract test entry using the real AccountService + SQLite.
import { serve } from "@hono/node-server";
import { createNodeEdge } from "../../src/node/runtime";
import { runAiContract, type AiContractAction } from "./suite";

const env = process.env;
const port = Number(new URL(env.PUBLIC_URL!).port);
const edge = createNodeEdge({
  dataDir: env.SHIROKUMA_EDGE_DATA!,
  coreWasmPath: "wasm/core.wasm",
  authMigrationPath: "migrations/0001_better_auth.sql",
  engineUrl: env.ENGINE_URL!,
  publicUrl: env.PUBLIC_URL!,
  secret: env.BETTER_AUTH_SECRET!,
  allowSignUp: true,
  allowDevSessions: true,
  firstAdmin: "dev",
  accountName: "SHIROKUMA",
  adminUser: "ADMIN",
});

function readAction(value: unknown): AiContractAction | null {
  if (typeof value !== "object" || value === null || !("action" in value)) return null;
  return value.action === "run" || value.action === "afterRestart" ? value.action : null;
}

const key = env.AI_CONTRACT_KEY ?? "";
const apiToken = env.AI_API_TOKEN ?? "";
const server = serve({
  hostname: "127.0.0.1",
  port,
  fetch: async (request) => {
    if (new URL(request.url).pathname !== "/__ai_contract") return edge.app.fetch(request);
    if (!key || request.headers.get("x-contract-key") !== key) return new Response(null, { status: 403 });
    if (request.method !== "POST") return new Response(null, { status: 405 });
    let action: AiContractAction | null;
    try {
      action = readAction(await request.json());
    } catch {
      return new Response(null, { status: 400 });
    }
    if (action === null) return new Response(null, { status: 400 });
    try {
      return Response.json(await runAiContract(edge.account, action, apiToken));
    } catch (error) {
      console.error("AI contract probe failed", error);
      return Response.json({ error: "AI contract probe failed" }, { status: 500 });
    }
  },
});

function shutdown() {
  server.close(() => {
    edge.close();
    process.exit(0);
  });
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
