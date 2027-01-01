// Disposable local Native stack only. Use the development session instead of OIDC.
import AxeBuilder from "@axe-core/playwright";
import { chromium } from "playwright";
import assert from "node:assert/strict";

const port = process.argv[2];
assert.match(port, /^\d+$/);
const url = "http://localhost:" + port;
const browser = await chromium.launch(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {});
const context = await browser.newContext({ locale: "ja-JP", viewport: { width: 1440, height: 900 } });
const page = await context.newPage();
page.setDefaultTimeout(15000);
async function inspect(name) {
  const report = await new AxeBuilder({ page })
    .withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"])
    .analyze();
  assert.deepEqual(
    report.violations.map((x) => [x.id, x.nodes[0].target]),
    [],
    name,
  );
  if (process.env.SCREEN_DIR) await page.screenshot({ path: process.env.SCREEN_DIR + "/" + name + ".png" });
  await page.setViewportSize({ width: 390, height: 844 });
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name + " overflows");
  await page.setViewportSize({ width: 1440, height: 900 });
}
const errors = [];
page.on("pageerror", (err) => errors.push(err.message));
const btn = (name) => page.getByRole("button", { name, exact: true });
const dialog = page.getByRole("dialog");
try {
  const dev = await fetch(url + "/v1/sessions", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ user: "ADMIN" }),
  });
  assert.equal(dev.status, 201);
  const login = await dev.json();
  async function sql(sql) {
    const r = await fetch(url + "/v1/sql", {
      method: "POST",
      headers: { authorization: "Bearer " + login.token, "content-type": "application/json" },
      body: JSON.stringify({ sql }),
    });
    if (!r.ok) throw Error(sql + " " + (await r.text()));
    return r.headers.get("x-shirokuma-query-id");
  }
  await sql("USE ROLE ACCOUNTADMIN");
  const wh = "DIAG" + Date.now();
  await sql("CREATE WAREHOUSE " + wh);
  await sql("USE WAREHOUSE " + wh);
  await sql("CREATE DATABASE " + wh);
  await sql("CREATE SCHEMA " + wh + ".S");
  await sql("USE SCHEMA " + wh + ".S");
  await sql("CREATE TABLE sales(id BIGINT,amount BIGINT)");
  await sql("INSERT INTO sales VALUES (1,10),(2,20)");
  await sql("ALTER SESSION SET USE_CACHED_RESULT=TRUE");
  for (let i = 0; i < 100; i++) await sql("SELECT " + i + " AS SEED");
  await page.route(url + "/api/auth/get-session", (r) => r.fulfill({ json: { user: {} } }));
  await page.route(url + "/v1/sessions", (r) => r.fulfill({ json: login, status: 201 }));
  await page.goto(url);
  const edit = page.locator(".cm-content");
  async function execute(n) {
    await edit.click();
    await edit.press("ControlOrMeta+a");
    await page.keyboard.insertText("SELECT SUM(amount)+" + (n - 30) + " AS ANSWER FROM sales");
    await edit.press("ControlOrMeta+Enter");
    await page.locator(".ws-output").getByText(String(n), { exact: true }).waitFor();
    return page.locator(".ws-status .mono").innerText();
  }
  const original = await execute(42);
  await btn("クエリ履歴で開く").click();
  const search = page.getByLabel("履歴を検索");
  assert.equal(await search.inputValue(), original);
  const start = performance.now();
  await btn("照会する").click();
  await page.locator(".inspector .plan li").first().waitFor();
  console.log("history ms", performance.now() - start);
  const timings = await search.evaluate(async (input) => {
    const trials = [];
    for (let i = 0; i < 12; i++) {
      const t = performance.now();
      input.value = i % 2 ? "answer" : "";
      input.dispatchEvent(new Event("input", { bubbles: true }));
      await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)));
      trials.push([document.querySelectorAll(".split tbody tr").length, Math.round(performance.now() - t)]);
    }
    return trials;
  });
  console.log("filter rows/ms", JSON.stringify(timings));
  assert(timings.every(([rows], i) => (i % 2 ? rows >= 1 : rows === 100)));
  await search.fill("absent-sql");
  await page.getByText(/該当する履歴/).waitFor();
  await search.fill(original);
  await page.getByText("エンジン応答待ち", { exact: false }).first().waitFor();
  const status = page.getByRole("combobox", { name: "状態", exact: true });
  await status.selectOption("FAIL");
  await page.getByText(/該当する履歴/).waitFor();
  await status.selectOption("SUCCESS");
  const rails = await page
    .locator(".phase .rail")
    .evaluateAll((items) => items.map((el) => [el.getBoundingClientRect().left, el.clientWidth]));
  assert.equal(rails.length, 5);
  assert(rails.every(([left, width]) => left === rails[0][0] && width === rails[0][1] && width > 0));
  await inspect("query-history");
  const profileStart = performance.now();
  await btn("プロファイル").click();
  await dialog.getByRole("table", { name: "演算子ごとの統計" }).locator("tbody tr").first().waitFor();
  assert((await dialog.innerText()).includes(original));
  console.log("operator stats ms", performance.now() - profileStart);
  assert.equal(await dialog.getByRole("columnheader").count(), 7);
  await dialog.locator(".operator-time .rail span").first().waitFor({ state: "attached" });
  await inspect("operators");
  await page.keyboard.press("Escape");
  await btn("ワークシートで開く").click();
  assert.match(await edit.innerText(), /SELECT SUM\(amount\)\s*\+\s*\? AS ANSWER/i);
  const updated = await execute(43);
  const diffStart = performance.now();
  await btn("元の結果と比較").click();
  await dialog.getByText(/差分 1 件/).waitFor();
  console.log("diff ms", performance.now() - diffStart);
  assert.notEqual(updated, original);
  assert((await dialog.innerText()).includes(original));
  assert((await dialog.innerText()).includes(updated));
  const cells = await dialog.getByRole("cell").allTextContents();
  assert.deepEqual(
    cells.slice(-2).map((x) => JSON.parse(x).toString()),
    ["42", "43"],
  );
  assert.equal(await dialog.getByRole("status").innerText(), "比較 · 1 行 · 差分 1 件");
  assert.equal(await dialog.getByRole("status").getByRole("table").count(), 0);
  await inspect("diff");
  await page.keyboard.press("Escape");
  await execute(42);
  await btn("元の結果と比較").click();
  await dialog.getByText(/差分 0 件/).waitFor();
  await page.keyboard.press("Escape");
  await sql("SELECT SUM(amount) FROM sales");
  const cached = await sql("SELECT SUM(amount) FROM sales");
  assert.ok(cached);
  await btn("クエリ履歴で開く").click();
  await search.fill(cached);
  await btn("照会する").click();
  await page.getByText("結果キャッシュ命中").waitFor();
  await sql("CREATE TABLE page_data(id BIGINT)");
  await sql("INSERT INTO page_data VALUES " + Array.from({ length: 201 }, (_, i) => "(" + i + ")").join(","));
  const large = await sql("SELECT id FROM page_data ORDER BY id");
  assert.ok(large);
  await search.fill(large);
  await btn("照会する").click();
  await btn("ワークシートで開く").click();
  await edit.press("ControlOrMeta+Enter");
  await btn("元の結果と比較").click();
  await dialog.getByText(/部分比較 · 200 行 · 差分 0 件/).waitFor();
  await page.keyboard.press("Escape");
  // Simulate only the expired saved result. All successful comparisons use Native.
  await page.route(url + "/v1/sql", async (route) => {
    if (route.request().postDataJSON()?.sql?.includes("RESULT_SCAN(")) {
      await route.fulfill({ status: 404, json: { code: "OBJECT_NOT_FOUND", message: "Expired result" } });
    } else await route.continue();
  });
  await btn("元の結果と比較").click();
  await dialog.getByRole("alert").filter({ hasText: "保存期限" }).waitFor();
  assert.equal(await dialog.getByRole("status").innerText(), "保存結果を照会できませんでした。");
  await page.keyboard.press("Escape");
  await page.unroute(url + "/v1/sql");
  await sql("USE WAREHOUSE " + wh);
  await btn("監査ログ").click();
  await btn("照会する").click();
  await page.getByRole("table", { name: "監査イベント" }).waitFor();
  await page.locator(".inspector pre").waitFor();
  assert.equal(await page.locator(".diagnostics:empty").count(), 0);
  assert.deepEqual(errors, []);
  console.log("PASS", browser.version());
} catch (e) {
  console.error((await page.locator("body").innerText()).slice(-900), errors);
  throw e;
} finally {
  await browser.close();
}
