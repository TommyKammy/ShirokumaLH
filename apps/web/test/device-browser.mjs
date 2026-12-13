// 実際の両エッジで OIDC ログイン、本人の承認、CLI トークンの交換と権限の上限を確かめる。
import assert from "node:assert/strict";

export async function decide(page, url, user, code, scopes, approve, signIn = false) {
  await page.goto(url + "/?device=1");
  const button = (name) => page.getByRole("button", { name, exact: true });
  if (signIn) await button("IDプロバイダでログイン").click();
  const input = page.getByLabel("CLIに表示されたコード", { exact: true });
  await input.fill(code.toLowerCase().replace("-", ""));
  await input.press("Enter");
  const heading = page.getByRole("heading", { name: "CLIログインの確認" });
  await heading.waitFor();
  assert.equal(new URL(page.url()).search, "?device=1");
  assert.ok(await heading.evaluate((el) => el === document.activeElement));
  assert.equal(await page.locator(".device-account bdi").innerText(), user);
  assert.equal(await page.locator(".device-preview").innerText(), code);
  assert.deepEqual(await page.locator(".device-scopes code").allTextContents(), scopes.split(" "));
  await button(approve ? "承認する" : "拒否する").press("Enter");
  await page.getByRole("heading", { name: approve ? "CLIログインを承認しました" : "CLIログインを拒否しました" }).waitFor();
}

export async function deviceBrowser(page, url, user) {
  const form = (path, data) => fetch(url + "/v1/cli/" + path, {
    method: "POST", body: new URLSearchParams({ client_id: "shirokumalh-cli", ...data }),
  });
  for (const approve of [false, true]) {
    const response = await form("device", { scope: "sql:read" });
    assert.equal(response.status, 200);
    const device = await response.json();
    assert.equal(device.verification_uri, url + "/?device=1");
    await decide(page, url, user, device.user_code, "sql:read", approve, !approve);
    const exchange = () => form("token", {
      grant_type: "urn:ietf:params:oauth:grant-type:device_code", device_code: device.device_code,
    });
    const result = await exchange();
    if (!approve) {
      assert.equal((await result.json()).error, "access_denied");
      continue;
    }
    assert.equal(result.status, 200);
    const { access_token, scope } = await result.json();
    assert.equal(scope, "sql:read");
    assert.equal((await exchange()).status, 400);
    const headers = { authorization: "Bearer " + access_token, "content-type": "application/json" };
    const session = () => fetch(url + "/v1/session", { headers });
    assert.equal((await (await session()).json()).user, user);
    const sql = (sql) => fetch(url + "/v1/sql", { method: "POST", headers, body: JSON.stringify({ sql }) });
    assert.equal((await sql("USE ROLE ACCOUNTADMIN")).status, 200);
    assert.equal((await sql("SHOW ROLES")).status, 200);
    assert.equal((await sql("CREATE ROLE BLOCKED")).status, 403);
    assert.equal((await fetch(url + "/v1/cli/logout", { method: "POST", headers })).status, 204);
    assert.equal((await session()).status, 401);
  }
  console.log("OK", url, "OIDC device denial, approval, one-time exchange, read-only scope and revocation");
}
