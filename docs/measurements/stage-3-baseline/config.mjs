// Run only inside the throwaway workspace created by run.sh.
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import assert from "node:assert/strict";

if (existsSync(".git") || !existsSync("deploy/cloudflare/probe.mjs")) {
  throw Error("Run via stage-3-baseline/run.sh in a disposable copy");
}
for (const mode of ["default", "https", "vpc", "restore"]) {
  const env = {};
  if (mode === "https") env.SHIROKUMA_GC_ENGINE_URL = "https://maintenance.example.org";
  if (mode === "vpc") {
    env.SHIROKUMA_GC_ENGINE_URL = "http://127.0.0.1:18775";
    env.SHIROKUMA_GC_VPC_SERVICE_ID = "11111111-1111-4111-8111-111111111111";
  }
  if (mode === "restore") env.ACCOUNT_RESTORE_ID = "a".repeat(32);
  execFileSync(
    process.execPath,
    ["deploy/cloudflare/config.mjs", "deploy/cloudflare/example.json", "--check"],
    { env },
  );
  const cfg = JSON.parse(readFileSync("apps/edge/wrangler.check.json", "utf8"));
  const gc = cfg.workflows.some((w) => w.binding === "GC_WORKFLOW");
  const vpc = !!cfg.vpc_services?.length;
  const crons = cfg.triggers.crons;
  assert.equal(gc, mode === "https" || mode === "vpc");
  assert.equal(vpc, mode === "vpc");
  assert.ok(crons.includes("* * * * *"));
  console.log({ mode, gc, vpc, crons });
}
