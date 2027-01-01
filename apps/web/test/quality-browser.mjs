// Disposable local Native stack only. Use the development session instead of OIDC.
import AxeBuilder from "@axe-core/playwright";
import { chromium } from "playwright";
import { readFileSync } from "node:fs";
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
  await sql("USE WAREHOUSE WH");
  await sql("USE SCHEMA GD.S");
  await page.route(url + "/api/auth/get-session", (r) => r.fulfill({ json: { user: {} } }));
  await page.route(url + "/v1/sessions", (r) => r.fulfill({ json: login, status: 201 }));
  await page.goto(url);
  await btn("品質とリネージュ").click();
  const f = page.locator("input[type=file]");
  const report = JSON.parse(readFileSync(process.argv[3], "utf8"));
  const bad = structuredClone(report);
  bad.rules[0].bounds = 1;
  await f.setInputFiles({
    name: "invalid.json",
    mimeType: "application/json",
    buffer: Buffer.from(JSON.stringify(bad)),
  });
  await page.getByText(/レポートを読み込めません/).waitFor();
  await f.setInputFiles(process.argv[3]);
  await page.getByText("要確認 5 / 6 検査").waitFor();
  await inspect("quality");
  const col = page.getByLabel("分析する列");
  assert.equal(await btn("生成SQL").count(), 3);
  await col.selectOption("GD.S.ORDER_COPY.QTY");
  await page.getByText("下流 1 列 ｜ 検査 2 件").waitFor();
  await page.getByText(/追加で停止し得る検査 2 件/).waitFor();
  for (const i of [0, 4]) {
    await btn("違反例").nth(i).click();
    await dialog.getByText("OBSERVED", { exact: true }).waitFor();
    assert.equal(await dialog.locator("tbody tr").count(), i === 0 ? 1 : 13);
    await page.keyboard.press("Escape");
  }
  await btn("検査SQL").first().click();
  await btn("照会する").click();
  await btn("プロファイル").click();
  await dialog.locator("tbody tr").first().waitFor();
  await page.keyboard.press("Escape");
  await btn("品質とリネージュ").click();
  await btn("生成SQL").last().click();
  await btn("照会する").click();
  await page.locator(".inspector").waitFor();
  await btn("全履歴に戻る").click();
  await btn("全履歴に戻る").waitFor({ state: "hidden" });
  // Last step on this disposable stack. The whole dbt view fails to bind.
  await sql("ALTER TABLE GD.S.ORDER_COPY RENAME COLUMN qty TO qty_old");
  for (const column of ["quantity", "product_id"])
    await assert.rejects(sql("SELECT " + column + " FROM GD.S.QA_SALES LIMIT 1"), /No field named .*QTY/i);
  assert.deepEqual(errors, []);
  console.log("PASS quality Chrome");
} catch (e) {
  console.log((await page.locator("body").innerText()).slice(-650), errors);
  throw e;
} finally {
  await browser.close();
}
