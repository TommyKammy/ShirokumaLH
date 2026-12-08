import { serve } from "@hono/node-server";
import { createNodeEdge } from "../../src/node/runtime";
import { drive, rowIdentityFixture, type Probe } from "./driver";

const env = process.env;
const port = Number(new URL(env.PUBLIC_URL!).port);
const edge = createNodeEdge({
  rowIdentityOnCreate: rowIdentityFixture,
  dataDir: env.SHIROKUMA_EDGE_DATA!,
  coreWasmPath: "wasm/core.wasm",
  authMigrationPath: "migrations/0001_better_auth.sql",
  engineUrl: env.ENGINE_URL!,
  ...(env.ENGINE_COMMAND ? { engineCommand: env.ENGINE_COMMAND } : {}),
  publicUrl: env.PUBLIC_URL!,
  secret: env.BETTER_AUTH_SECRET!,
  allowSignUp: true,
  allowDevSessions: true,
  firstAdmin: "dev",
  accountName: "SHIROKUMA",
  adminUser: "ADMIN",
});
const server = serve({
  hostname: "127.0.0.1",
  port,
  fetch: async (request) => {
    if (new URL(request.url).pathname !== "/__insert_contract") return edge.app.fetch(request);
    if (!env.INSERT_CONTRACT_KEY || request.headers.get("x-contract-key") !== env.INSERT_CONTRACT_KEY)
      return new Response(null, { status: 403 });
    return Response.json(await drive(edge.account, (await request.json()) as Probe));
  },
});
process.on("SIGTERM", () =>
  server.close(() => {
    edge.close();
    process.exit(0);
  }),
);
