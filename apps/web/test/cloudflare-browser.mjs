// 1A-11 の使い捨て検証環境専用。通常の E2E からは接続しない。
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { tableFromIPC } from "apache-arrow";

export async function cloudflareTrial(env) {
  const url = env.SHIROKUMA_EDGE_URL;
  assert.match(url, /^https:\/\/lhwb-[0-9a-f]{6}-edge\.[a-z0-9-]+\.workers\.dev$/);
  assert.equal(new URL(url).host, env.SHIROKUMA_TEST_HOST);
  for (const name of ["CF_ACCESS_CLIENT_ID", "CF_ACCESS_CLIENT_SECRET", "SHIROKUMA_SQL_TOKEN",
    "SHIROKUMA_TEST_EMAIL", "SHIROKUMA_TEST_PASSWORD"]) assert.ok(env[name], name);
  const access = {
    "CF-Access-Client-Id": env.CF_ACCESS_CLIENT_ID,
    "CF-Access-Client-Secret": env.CF_ACCESS_CLIENT_SECRET,
  };
  for (const path of ["/", "/v1/session"]) {
    assert.equal((await fetch(url + path, { redirect: "manual" })).status, 401, "check Access");
  }

  async function sql(sql) {
    const res = await fetch(url + "/v1/sql", {
      method: "POST",
      redirect: "error",
      headers: { ...access, authorization: "Bearer " + env.SHIROKUMA_SQL_TOKEN, "content-type": "application/json" },
      body: JSON.stringify({ sql }),
      signal: AbortSignal.timeout(90000),
    });
    if (!res.ok) throw Error(sql.split(" ")[0] + " " + res.status + " " + (await res.json()).code);
    if (res.headers.get("content-type")?.includes("json")) return (await res.json()).rows;
    return tableFromIPC(new Uint8Array(await res.arrayBuffer())).toArray().map((r) => r.toArray());
  }

  async function limits() {
    const rows = await sql("SHOW LIMITS");
    const data = Object.fromEntries(rows.map(([name, cap, used]) => [name, { cap, used }]));
    assert.equal(data.running_instances.cap, 1);
    assert.equal(data.warm_pool.cap, 0);
    assert.ok(data.storage.cap > 0 && data.storage.cap <= 1073741824);
    assert.ok(data.daily_run_time.cap > 0 && data.daily_run_time.cap <= 900);
    console.log("Cloudflare limits", rows.slice(0, 5));
    return data;
  }

  // 認証ヘッダーを別ホストやリダイレクト先に渡さない。
  async function request(route) {
    const req = route.request();
    assert.equal(new URL(req.url()).origin, url);
    return route.fetch({ headers: { ...req.headers(), ...access }, maxRedirects: 0, timeout: 90000 });
  }

  async function connect(context) {
    await context.route("**/*", async (route) => {
      if (new URL(route.request().url()).origin !== url) return route.abort();
      const response = await request(route);
      if (response.status() >= 300 && response.status() < 400) return route.abort();
      await route.fulfill({ response });
    });
  }

  async function login(page) {
    await page.getByText("メールアドレスでログイン", { exact: true }).click();
    await page.getByLabel("メールアドレス", { exact: true }).fill(env.SHIROKUMA_TEST_EMAIL);
    await page.getByLabel("パスワード", { exact: true }).fill(env.SHIROKUMA_TEST_PASSWORD);
    await page.getByRole("button", { name: "ログイン", exact: true }).click();
    await page.locator(".cm-content").waitFor();
  }

  async function delivered(condition, count = 1) {
    const start = Date.now();
    while (Date.now() - start < 210000) {
      const rows = await sql("SELECT QUERY_ID FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE ROUTE='WEB' AND " + condition);
      if (rows.length >= count) {
        console.log("WEB audit visible after", Date.now() - start, "ms");
        return;
      }
      await delay(8000);
    }
    throw Error("WEB audit delivery timeout");
  }
  return { url, sql, limits, request, connect, login, delivered };
}

// 試験用の上限変更は別作業。反映前に書き込みを試さない。
export async function checkCloudflareGuard(browser, trial, suffix, kind) {
  assert.match(suffix, /^[A-F0-9]{8}$/);
  assert.ok(["storage", "daily_run_time", "revoke"].includes(kind));
  const storage = kind === "storage";
  const wh = "BWH_" + suffix;
  const table = "BDB_" + suffix + ".S.T_" + suffix;
  await trial.sql("USE ROLE ACCOUNTADMIN");
  const before = await trial.limits();
  assert.equal(before.running_instances.used, 0);
  const revoke = kind === "revoke";
  const role = "READ_" + suffix;
  if (revoke) {
    assert.ok(before.daily_run_time.cap - before.daily_run_time.used >= 60);
    for (const s of [
      "CREATE ROLE " + role,
      "GRANT USAGE ON WAREHOUSE " + wh + " TO ROLE " + role,
      "GRANT USAGE ON DATABASE BDB_" + suffix + " TO ROLE " + role,
      "GRANT USAGE ON SCHEMA BDB_" + suffix + ".S TO ROLE " + role,
      "GRANT SELECT ON TABLE " + table + " TO ROLE " + role,
      "GRANT ROLE " + role + " TO USER ADMIN",
    ]) await trial.sql(s);
  } else {
    assert.equal(before[kind].cap, 1);
    assert.ok(before[kind].used > 1);
  }
  const context = await browser.newContext({ locale: "ja-JP", viewport: { width: 1440, height: 900 } });
  try {
    await trial.connect(context);
    const page = await context.newPage();
    page.setDefaultTimeout(60000);
    await page.goto(trial.url);
    await trial.login(page);
    for (const [name, value] of [["セカンダリ", "NONE"], ["ロール", revoke ? role : "ACCOUNTADMIN"], ["ウェアハウス", wh]]) {
      const picker = page.getByRole("combobox", { name, exact: true });
      await picker.selectOption(value);
      await page.waitForFunction(({ name, value }) => {
        const el = document.querySelector('.context select[aria-label="' + name + '"]');
        return el && !el.disabled && el.value === value;
      }, { name, value });
    }
    if (revoke) {
      await checkCsvRevocation(page, trial, table, role);
      return;
    }
    const statement = storage ? "INSERT INTO " + table + " VALUES (99,'refused')" : "SELECT 1 AS OVER_DAILY_LIMIT";
    const edit = page.locator(".cm-content");
    await edit.click();
    await edit.press("ControlOrMeta+a");
    await page.keyboard.insertText(statement);
    const sent = page.waitForResponse((r) =>
      r.url() === trial.url + "/v1/sql" && r.request().postDataJSON()?.sql === statement,
    );
    await edit.press("ControlOrMeta+Enter");
    assert.equal((await sent).status(), 429);
    const alert = page.locator(".feedback .danger");
    await page.locator(".feedback").getByText(/RESOURCE_LIMIT_EXCEEDED/).waitFor();
    assert.match(await alert.innerText(), storage ? /保存量/ : /UTC 00:00/);
    if (process.env.SCREEN_DIR) await page.screenshot({ path: process.env.SCREEN_DIR + "/" + kind + ".png" });
    if (storage) {
      await trial.sql("USE WAREHOUSE " + wh);
      const rows = await trial.sql("SELECT ID FROM " + table + " ORDER BY ID");
      assert.deepEqual(rows.map((r) => r[0]), [10n, 11n, 12n, 13n, 9007199254740993n]);
    }
    console.log("OK", kind, "HTTP 429 and visible reason");
  } finally {
    await context.close();
    if (storage || revoke) await trial.sql("ALTER WAREHOUSE " + wh + " SUSPEND");
    assert.equal((await trial.limits()).running_instances.used, 0);
  }
}

async function checkCsvRevocation(page, trial, table, role) {
  const edit = page.locator(".cm-content");
  await edit.click();
  await edit.press("ControlOrMeta+a");
  await page.keyboard.insertText("SELECT ID FROM " + table + " ORDER BY ID");
  await edit.press("ControlOrMeta+Enter");
  await page.locator(".ws-output").getByText("9007199254740993", { exact: true }).waitFor();
  const save = page.getByRole("button", { name: "CSVで保存", exact: true });
  const downloads = [];
  page.on("download", (file) => downloads.push(file));
  const first = page.waitForEvent("download");
  await save.click();
  assert.equal(await (await first).failure(), null);
  await trial.sql("REVOKE SELECT ON TABLE " + table + " FROM ROLE " + role);
  const reread = page.waitForResponse((r) => r.url().startsWith(trial.url + "/v1/query-results/"));
  await save.click();
  assert.equal((await reread).status(), 404);
  await page.locator(".feedback").getByText(/OBJECT_NOT_FOUND/).waitFor();
  assert.equal(downloads.length, 1);
  if (process.env.SCREEN_DIR) await page.screenshot({ path: process.env.SCREEN_DIR + "/revoke.png" });
  console.log("OK SELECT revoked, CSV re-read refused, no second download");
}
