// Local Miniflare state only. A copied directory is not an export of a remote DO.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { cpSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
process.chdir(fileURLToPath(new URL("../../apps/edge/", import.meta.url)));
const root = mkdtempSync(resolve("../../target/worker-state-"));
const temp = createServer().listen(0, "127.0.0.1");
await once(temp, "listening");
const port = temp.address().port;
await new Promise((done) => temp.close(done));
const base = "http://127.0.0.1:" + port;
const epoch = randomBytes(16).toString("hex");
const secret = randomBytes(32).toString("hex");
writeFileSync(root + "/empty.env", "");
async function run(restored, test, frozen = false) {
  const worker = spawn(
    process.execPath,
    [
      "node_modules/wrangler/bin/wrangler.js",
      "dev",
      "--local",
      "--env",
      "dev",
      "--env-file",
      root + "/empty.env",
      "--port",
      String(port),
      "--inspector-port",
      "0",
      "--persist-to",
      root + (restored ? "/copy" : "/original"),
      "--var",
      "PUBLIC_URL:" + base,
      "--var",
      "BETTER_AUTH_SECRET:" + secret,
      "--var",
      "ENGINE_URL:http://127.0.0.1:1",
      ...(frozen ? ["--var", "ACCOUNT_MAINTENANCE_FROZEN:1"] : []),
      ...(restored ? ["--var", "ACCOUNT_RESTORE_ID:" + epoch] : []),
    ],
    { stdio: "ignore", env: { ...process.env, WRANGLER_SEND_METRICS: "false", CI: "true" } },
  );
  const exited = once(worker, "exit");
  try {
    for (let i = 0; i < 120 && worker.exitCode === null; i++) {
      if (
        await fetch(base + "/healthz").then(
          (r) => r.ok,
          () => false,
        )
      )
        return await test();
      await delay(250);
    }
    throw Error("local Wrangler failed to start");
  } finally {
    worker.kill("SIGTERM");
    await exited;
  }
}
async function login() {
  const r = await fetch(base + "/v1/sessions", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ user: "ADMIN" }),
  });
  assert.equal(r.status, 201);
  return (await r.json()).token;
}
async function session(token, status) {
  const r = await fetch(base + "/v1/session", { headers: { authorization: "Bearer " + token } });
  assert.equal(r.status, status);
  if (status === 404) assert.equal((await r.json()).code, "OBJECT_NOT_FOUND");
}
try {
  execFileSync(
    process.execPath,
    [
      "node_modules/wrangler/bin/wrangler.js",
      "d1",
      "migrations",
      "apply",
      "DB",
      "--local",
      "--env",
      "dev",
      "--persist-to",
      root + "/original",
    ],
    { stdio: "ignore", env: { ...process.env, WRANGLER_SEND_METRICS: "false", CI: "true" } },
  );
  const old = await run(false, async () => {
    const token = await login();
    await session(token, 200);
    return token;
  });
  cpSync(root + "/original", root + "/copy", { recursive: true });
  const fresh = await run(true, async () => {
    await session(old, 404);
    return login();
  });
  await run(true, async () => {
    await session(old, 404);
    await session(fresh, 200);
  });
  await run(false, async () => {
    const health = await fetch(base + "/healthz");
    assert.equal(health.status, 200);
    const blocked = await fetch(base + "/v1/sessions", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ user: "ADMIN" }),
    });
    assert.equal(blocked.status, 503);
    const body = await blocked.json();
    assert.equal(body.code, "ACCOUNT_MAINTENANCE_FROZEN");
    assert.equal(body.sqlstate, "57P03");
    const oldSession = await fetch(base + "/v1/session", {
      headers: { authorization: "Bearer " + old },
    });
    assert.equal(oldSession.status, 503);
  }, true);
  console.log("OK Wrangler local Account DO restore revoked old session exactly once and froze new work");
} finally {
  rmSync(root, { recursive: true, force: true });
}
