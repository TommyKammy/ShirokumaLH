// scripts/mock-idp.sh から実行する。IdP、Node、Wrangler はすべてループバック限定。
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { unlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { chromium } from "playwright";

const work = resolve(process.argv[2]);
const edge = resolve(work, "edge");
const host = "127.0.0.1";
const secret = () => randomBytes(32).toString("hex");
const apiToken = secret();
const env = { PATH: process.env.PATH, HOME: work, TMPDIR: work, WRANGLER_SEND_METRICS: "false" };
const children = new Set();

// 中断時にも自分が起動したサーバーだけを停止する。
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.once(signal, async () => {
    await Promise.all([...children].map(stop));
    process.exit(signal === "SIGINT" ? 130 : 143);
  });
}

async function freePort() {
  const server = createServer().listen(0, host);
  await once(server, "listening");
  const { port } = server.address();
  server.close();
  await once(server, "close");
  return port;
}

async function start(name, command, args, options, health) {
  // コールバックのクエリやトークンをログに出さない。
  const child = spawn(command, args, { ...options, stdio: "ignore" });
  await once(child, "spawn");
  children.add(child);
  child.once("exit", () => children.delete(child));
  for (let i = 0; i < 240; i++) {
    if (!children.has(child)) throw Error(name + " exited before startup (" + child.exitCode + ")");
    const res = await fetch(health, { redirect: "error", signal: AbortSignal.timeout(1000) }).catch(() => null);
    await res?.body?.cancel();
    if (res?.ok) return child;
    await delay(250);
  }
  throw Error(name + " startup timeout");
}

async function stop(child) {
  if (!children.has(child)) return;
  const exited = once(child, "exit");
  child.kill();
  const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
  await exited;
  clearTimeout(timer);
}

const idpPort = await freePort();
const idp = `http://${host}:${idpPort}`;
async function api(tenant, path, method = "GET", body) {
  const res = await fetch(`${idp}/api/tenants/${tenant}/${path}`, {
    method, redirect: "error", signal: AbortSignal.timeout(10000),
    headers: { authorization: "Bearer " + apiToken, "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  assert.ok(res.ok, `mock-idp ${method} ${path} ${res.status}`);
  return res.json();
}

async function run(browser, tenant, target) {
  const port = await freePort();
  const base = "http://localhost:" + port;
  const issuer = idp + "/t/" + tenant;
  const callback = base + "/api/auth/callback/oidc";
  const app = await api(tenant, "apps", "POST", {
    type: "oidc", name: "ShirokumaLH " + target, requirePkce: true, redirectUris: [callback],
  });
  assert.ok(app.clientId && app.clientSecret && app.requirePkce);
  const users = await api(tenant, "users");
  const admin = users.find((u) => u.givenName === "Alice");
  const member = users.find((u) => u.givenName === (tenant === "entra" ? "Dave" : "Bob"));
  if (tenant === "entra") assert.ok(!member.email);
  // mock-idp providers.go の subject。Entra の sub はアプリごとに異なる。
  const sub = (u) => tenant === "entra"
    ? createHash("sha256").update(app.clientId + "|" + u.id).digest("base64url")
    : u.id;
  const vars = {
    PUBLIC_URL: base, OIDC_ISSUER: issuer, OIDC_CLIENT_ID: app.clientId, OIDC_CLIENT_SECRET: app.clientSecret,
    BETTER_AUTH_SECRET: secret(), FIRST_ADMIN: "setup", FIRST_ADMIN_SUBJECT: sub(admin),
    ALLOW_SIGNUP: "0", ALLOW_DEV_SESSIONS: "0",
  };
  const health = base + "/healthz";
  let server;
  if (target === "Node") {
    server = await start(target, process.execPath, ["apps/edge/dist/node-server.mjs"], {
      env: { ...env, ...vars, SHIROKUMA_EDGE_LISTEN: host + ":" + port, SHIROKUMA_EDGE_DATA: ":memory:" },
    }, health);
  } else {
    const wrangler = "node_modules/wrangler/bin/wrangler.js";
    const local = ["--local", "--env", "dev", "--persist-to", resolve(work, tenant)];
    const options = { cwd: edge, env };
    const bindings = Object.entries(vars).map(([k, v]) => k + "=" + JSON.stringify(v));
    writeFileSync(resolve(edge, ".dev.vars"), bindings.join("\n"), { mode: 0o600, flag: "wx" });
    execFileSync(process.execPath, [wrangler, "d1", "migrations", "apply", "shirokumalh-auth-dev", ...local],
      { ...options, stdio: "ignore", timeout: 60000 });
    server = await start(target, process.execPath, [wrangler, "dev", ...local, "--ip", host, "--port", String(port),
      "--inspector-port", String(await freePort()), "--assets", resolve("apps/web/dist")], options, health);
  }
  try {
    await check(browser, { base, issuer, callback, tenant, admin, member, subject: sub(member) });
  } finally {
    await stop(server);
    if (target === "Wrangler") unlinkSync(resolve(edge, ".dev.vars"));
  }
}

async function check(browser, { base, issuer, callback, tenant, admin, member, subject }) {
  const page = await browser.newPage({ locale: "ja-JP" });
  const authorize = issuer + "/authorize";
  const isSession = (r) => r.url() === base + "/v1/sessions" && r.request().method() === "POST";

  async function begin(p) {
    await p.goto(base);
    await p.getByRole("button", { name: "IDプロバイダでログイン" }).click();
  }

  async function session(p, action, status) {
    const [res] = await Promise.all([p.waitForResponse(isSession), action()]);
    assert.equal(res.status(), status);
    if (status === 201) await p.locator(".cm-content").first().waitFor();
    else await p.getByText(/登録待ちです/).waitFor();
    return res.json();
  }

  async function login(p, user, status) {
    const [auth] = await Promise.all([
      p.waitForResponse((r) => r.url().startsWith(authorize + "?")), begin(p),
    ]);
    const params = new URL(auth.url()).searchParams;
    assert.equal(auth.status(), 302);
    assert.equal(params.get("redirect_uri"), callback);
    assert.equal(params.get("response_type"), "code");
    assert.equal(params.get("code_challenge_method"), "S256");
    assert.ok(params.get("code_challenge"));
    const pick = p.locator('button[name="user"]').filter({ hasText: user.displayName });
    const [redirect, result] = await Promise.all([
      p.waitForResponse((r) => r.url().startsWith(callback + "?")),
      session(p, () => pick.click(), status),
    ]);
    assert.equal(redirect.status(), 302);
    return result;
  }

  async function sql(token, statement) {
    const res = await fetch(base + "/v1/sql", {
      method: "POST", redirect: "error", signal: AbortSignal.timeout(20000),
      headers: { origin: base, authorization: "Bearer " + token, "content-type": "application/json" },
      body: JSON.stringify({ sql: statement }),
    });
    assert.equal(res.status, 200, statement.split(" ")[0] + " HTTP " + res.status);
    return (await res.json()).rows;
  }

  // 登録待ちの利用者と管理者を異なるブラウザコンテキストに分ける。
  const dev = await page.request.post(base + "/v1/sessions", { data: { user: "ADMIN" }, maxRedirects: 0 });
  assert.equal(dev.status(), 401, "開発用セッションは無効");
  const pending = await login(page, member, 202);
  assert.ok(!pending.token);
  assert.match(pending.registration, /^[a-f0-9]{32}$/);
  const adminPage = await browser.newPage({ locale: "ja-JP" });
  const owner = await login(adminPage, admin, 201);
  assert.equal(owner.session.user, "ADMIN");
  await sql(owner.token, "USE ROLE ACCOUNTADMIN");
  const rows = await sql(owner.token, "SHOW REGISTRATIONS");
  const row = rows.find(([id]) => id === pending.registration);
  assert.deepEqual(row?.slice(2, 4), [issuer, subject]);
  await sql(owner.token, `CREATE USER LOCALTEST FROM REGISTRATION '${pending.registration}'`);
  await adminPage.close();
  const linked = await session(page, () => page.getByRole("button", { name: "登録状況を確認" }).click(), 201);
  assert.equal(linked.session.user, "LOCALTEST");
  await page.close();

  // 認可時だけ一度 503 にする。応答はブラウザで合成せず IdP 自身が返す。
  const retry = await browser.newPage({ locale: "ja-JP" });
  let callbacks = 0;
  let opened = 0;
  retry.on("response", (r) => {
    if (r.url().startsWith(callback + "?")) callbacks++;
    if (isSession(r) && r.status() === 201) opened++;
  });
  await retry.route(authorize + "?**", async (route) => {
    await api(tenant, "simulations", "PATCH", { httpStatus: 503, once: true });
    await route.continue();
  }, { times: 1 });
  const [failed] = await Promise.all([
    retry.waitForResponse((r) => r.url().startsWith(authorize + "?")), begin(retry),
  ]);
  assert.equal(failed.status(), 503);
  await retry.waitForURL(authorize + "?**");
  assert.equal(callbacks, 0);
  assert.equal(opened, 0);
  const anonymous = await retry.request.post(base + "/v1/sessions", { data: {}, maxRedirects: 0 });
  assert.equal(anonymous.status(), 401, "認可失敗後は未ログイン");
  const again = await login(retry, member, 201);
  assert.equal(again.session.user, "LOCALTEST");
  assert.equal(callbacks, 1);
  assert.equal(opened, 1);
  await sql(again.token, "SHOW PARAMETERS");
  await retry.close();
}

let browser;
try {
  browser = await chromium.launch(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {});
  console.log("mock-idp browser", browser.version());
  await start("mock-idp", resolve(work, "mock-idp"), ["-addr", host + ":" + idpPort, "-base-url", idp, "-data", ""],
    { env: { ...env, MOCKIDP_API_TOKEN: apiToken } }, idp + "/t/okta/.well-known/openid-configuration");
  for (const tenant of ["okta", "entra"]) {
    for (const target of ["Node", "Wrangler"]) {
      console.log("==", tenant, target);
      await run(browser, tenant, target);
      console.log("OK", tenant, target, "registration, admin, iss/sub, approval, 503 recovery, SQL");
    }
  }
} finally {
  await Promise.all([...children].map(stop));
  await browser?.close();
}
