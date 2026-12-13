// 実サーバーの開発用アカウントで試験する。ログイン自体はブラウザから OIDC を通す。
import { cliBrowser } from "./cli-browser.mjs";
import { deviceBrowser } from "./device-browser.mjs";
import { chromium } from "playwright";
import AxeBuilder from "@axe-core/playwright";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { randomBytes } from "node:crypto";

const browser = await chromium.launch(process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : {});
try {
  const ports = process.argv.slice(2);
  assert.ok(ports.length);
  for (const port of ports) {
    assert.match(port, /^[0-9]+$/);
    await check("http://localhost:" + port, port === ports[0] ? "Wrangler" : "native");
  }
} finally {
  await browser.close();
}

async function check(url, target) {
  const context = await browser.newContext({ locale: "ja-JP", viewport: { width: 1440, height: 900 } });
  const page = await context.newPage();
  page.setDefaultTimeout(25000);
  const suffix = randomBytes(4).toString("hex").toUpperCase();
  // 引用符・バックスラッシュのある名前でも、履歴の件数制限より前に本人を絞り込む。
  const user = "BROWSER_O'\\TEAM_" + suffix,
    wh = "BWH_" + suffix,
    db = "BDB_" + suffix,
    table = "T_" + suffix;
  const subject = "browser-" + suffix;
  const admin = await fetch(url + "/v1/sessions", {
    method: "POST",
    body: JSON.stringify({ user: "ADMIN" }),
    headers: { "content-type": "application/json" },
  });
  assert.equal(admin.status, 201);
  const { token } = await admin.json();
  const sql = async (sql) => {
    const res = await fetch(url + "/v1/sql", {
      method: "POST",
      headers: { authorization: "Bearer " + token, "content-type": "application/json" },
      body: JSON.stringify({ sql }),
    });
    const data = await res.json();
    assert.ok(res.ok, sql + " " + data.code + " " + data.message);
    return data.rows;
  };
  const statements = [];
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("request", (req) => {
    if (req.url() === url + "/v1/sql") statements.push(req.postDataJSON());
  });
  // 契約試験用 IdP は本人の選択に login_hint を使う。認証、コールバックと SQL は実際の応答を使用。
  await page.route(/^http:\/\/localhost:\d+\/authorize\?/, (route) => {
    const link = new URL(route.request().url());
    link.searchParams.set("login_hint", subject);
    return route.continue({ url: link.href });
  });
  const btn = (name) => page.getByRole("button", { name, exact: true });
  const nav = async (name) => {
    await btn(name).click();
    await page.getByRole("heading", { level: 1, name, exact: true }).waitFor();
  };
  const choose = async (name, value) => {
    const picker = page.getByRole("combobox", { name, exact: true });
    await picker.selectOption({ value });
    await page.waitForFunction(
      ({ name, value }) => {
        const el = Array.from(document.querySelectorAll(".context select")).find(
          (e) => e.getAttribute("aria-label") === name,
        );
        return el && !el.disabled && el.value === value;
      },
      { name, value },
    );
  };
  try {
    await sql("USE ROLE ACCOUNTADMIN");
    await page.goto(url);
    const waiting = page.waitForResponse((r) => r.url() === url + "/v1/sessions" && r.status() === 202);
    await btn("IDプロバイダでログイン").press("Enter");
    const { registration } = await (await waiting).json();
    await page.getByText(/登録待ちです/).waitFor();
    assert.match(registration, /^[0-9a-f-]+$/i);
    await sql('CREATE USER "' + user + '" FROM REGISTRATION \'' + registration + "'");
    await sql('GRANT ROLE ACCOUNTADMIN TO USER "' + user + '"');
    await sql("CREATE WAREHOUSE " + wh + " INITIALLY_SUSPENDED = TRUE AUTO_SUSPEND = 600");
    await sql("USE WAREHOUSE " + wh);
    await sql("CREATE DATABASE " + db);
    await sql("CREATE SCHEMA " + db + ".S");
    await sql("CREATE TABLE " + db + ".S." + table + " (ID BIGINT NOT NULL, TITLE VARCHAR)");
    await sql("ALTER WAREHOUSE " + wh + " SUSPEND");
    await btn("登録状況を確認").click();
    await choose("ロール", "ACCOUNTADMIN");
    await choose("ウェアハウス", wh);
    await page.locator(".cm-content").waitFor();
    console.log("OK", url, "OIDC enrollment and session");
    if (process.env.SCREEN_DIR) await page.screenshot({ path: process.env.SCREEN_DIR + "/ws.png" });
    await nav("データ");
    await btn(table).click();
    await btn("ファイルを取り込む").waitFor();
    await inspect("detail");
    await nav("監査ログ");
    await btn("照会する").waitFor();
    await nav("クエリ履歴");
    await btn("照会する").waitFor();
    await inspect("history-entry");
    assert.ok(
      statements.every((r) => /^(SHOW|USE|DESCRIBE) /.test(r.sql)),
      "implicit execution",
    );
    assert.ok((await sql("SHOW WAREHOUSES")).some((row) => row.includes(wh) && row.includes("SUSPENDED")));
    console.log("OK", url, "browsing kept warehouse suspended");
    await btn("照会する").click();
    await page.getByRole("table", { name: "クエリの一覧" }).waitFor();
    assert.ok(statements.some((r) => r.sql.includes("QUERY_HISTORY_BY_USER(USER_NAME => 'BROWSER_O''\\\\TEAM_")));
    await nav("ワークシート");
    const edit = page.locator(".cm-content");
    const execute = async (text) => {
      await edit.click();
      await edit.press("ControlOrMeta+a");
      await page.keyboard.insertText(text);
      await edit.press("ControlOrMeta+Enter");
      await page.locator(".ws-status .b-green").waitFor();
    };
    await execute("SELECT 42 AS ANSWER");
    await page.locator(".ws-output").getByText("42", { exact: true }).waitFor();
    const download = page.waitForEvent("download");
    await btn("CSVで保存").click();
    assert.equal(await (await download).failure(), null);
    await nav("クエリ履歴");
    await btn("照会する").click();
    await page
      .getByRole("table", { name: "クエリの一覧" })
      .getByText(/ANSWER/)
      .first()
      .waitFor();
    const entry = page.getByRole("row").filter({ hasText: "ANSWER" }).first();
    await entry.getByRole("button").click();
    await page.locator(".inspector .plan li").first().waitFor();
    await inspect("history");
    await nav("監査ログ");
    await btn("照会する").click();
    await page.getByRole("table", { name: "監査イベント" }).waitFor();
    await inspect("audit");
    await page.getByRole("combobox", { name: "照会先" }).selectOption("LOGIN_HISTORY");
    await btn("照会する").click();
    const login = page.getByRole("row").filter({ hasText: user }).filter({ hasText: "SUCCESS" }).first();
    await login.getByRole("button").click();
    await page.locator(".inspector").getByText("WEB", { exact: true }).waitFor();
    await nav("操作の確認");
    await page.getByRole("table", { name: "操作の一覧" }).waitFor();
    if (process.env.SHIROKUMA_BROWSER_FIXTURES) {
      const file = process.env.SHIROKUMA_BROWSER_FIXTURES + "/age-" + target + ".json";
      const { operation } = JSON.parse(await readFile(file, "utf8"));
      const row = page.getByRole("row").filter({ hasText: operation });
      await row.getByText("結果不明", { exact: true }).waitFor();
      await page.locator(".metrics").getByText(/秒/).waitFor();
      await inspect("operations");
      await row.getByText("再照合を確認").click();
      const dialog = page.getByRole("dialog");
      const reconcile = "ALTER OPERATION '" + operation + "' RECONCILE";
      assert.equal(await dialog.locator("pre").textContent(), reconcile);
      await dialog.getByText("再照合する").click();
      await row.getByText("確定済み").waitFor();
      await page.locator(".metrics").getByText("該当なし").waitFor();
      assert.equal(statements.filter((r) => r.sql === reconcile).length, 1);
      assert.equal((await sql("SHOW OPERATIONS ID = '" + operation + "'"))[0][2], "COMMITTED");
      console.log("OK", url, "admin reconciled UNKNOWN after restart and cleared age");
    } else await inspect("operations");
    console.log("OK", url, "SELECT, CSV, query and audit history, operation list");
    await nav("データ");
    await btn(table).click();
    await btn("ファイルを取り込む").click();
    await page
      .locator('input[type="file"]')
      .setInputFiles({ name: "orders.csv", mimeType: "text/csv", buffer: Buffer.from("ID,TITLE\n10,Alpha\n11,Beta\n") });
    await page.getByRole("table", { name: "ファイルのプレビュー" }).waitFor();
    await inspect("upload");
    await btn(db + ".S." + table + " に取り込む").click();
    await page.getByText(/2 行取り込みました/).waitFor();
    await btn("ファイルを取り込む").click();
    await page.locator('input[type="file"]').setInputFiles({
      name: "numbers.json",
      mimeType: "application/json",
      buffer: Buffer.from('[{"ID":9007199254740993,"TITLE":"precise"}]'),
    });
    await page.getByRole("table", { name: "ファイルのプレビュー" }).getByText("9007199254740993").waitFor();
    const upload = page.waitForResponse((r) => r.url() === url + "/v1/uploads");
    await btn(db + ".S." + table + " に取り込む").click();
    const receipt = await (await upload).json();
    await page.getByText(/1 行取り込みました/).waitFor();
    await nav("ワークシート");
    await execute("SELECT ID,TITLE FROM " + db + ".S." + table + " ORDER BY ID");
    await page.locator(".ws-output").getByText("Beta", { exact: true }).waitFor();
    await page.locator(".ws-output").getByText("9007199254740993", { exact: true }).waitFor();
    await edit.press("Escape");
    console.log("OK", url, "CSV and lossless JSON upload to pinned table");
    async function inspect(name) {
      const result = await new AxeBuilder({ page })
        .withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"])
        .analyze();
      for (const issue of result.violations)
        console.log(
          "axe",
          name,
          issue.id,
          issue.nodes.slice(0, 2).map((n) => n.target),
        );
      assert.deepEqual(
        result.violations.map((issue) => issue.id),
        [],
        name + " accessibility",
      );
      if (process.env.SCREEN_DIR) await page.screenshot({ path: process.env.SCREEN_DIR + "/" + name + ".png" });
      await page.setViewportSize({ width: 390, height: 844 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name + " overflows");
      await page.setViewportSize({ width: 1440, height: 900 });
    }
    await inspect("result");
    await nav("ウェアハウス");
    await page.getByRole("table", { name: "ウェアハウス", exact: true }).waitFor();
    await inspect("warehouses");
    await nav("ユーザー");
    await page.getByRole("table", { name: "ユーザー一覧" }).waitFor();
    await inspect("users");
    await nav("ポリシー");
    await page.locator(".adm-split").waitFor();
    await inspect("policies");
    await nav("ロールとユーザー");
    await page.getByText("＋ ロールを作成", { exact: true }).click();
    const role = "NEW_" + suffix;
    await page.getByLabel("ロール名", { exact: true }).fill(role);
    await btn("ロールを作成").click();
    const dialog = page.getByRole("dialog");
    const preview = await dialog.locator("pre").textContent();
    assert.equal(preview, 'CREATE ROLE "' + role + '"');
    assert.match(await dialog.ariaSnapshot(), /キャンセル/);
    assert.ok(await btn("キャンセル").evaluate((el) => el === document.activeElement));
    await page.keyboard.press("Escape");
    await page.locator("dialog").waitFor({ state: "detached" });
    assert.ok(await btn("ロールを作成").evaluate((el) => el === document.activeElement));
    assert.ok(!statements.some((q) => q.sql === preview));
    await btn("ロールを作成").click();
    await dialog.getByText("実行する").click();
    await page.locator(".adm-nav").getByText(role).waitFor();
    assert.equal(statements.filter((q) => q.sql === preview && q.operation_id).length, 1);
    await inspect("roles");
    console.log("OK", url, "admin views, confirmation, Escape and executed SQL match");
    const created = statements.find((q) => q.sql === preview);
    await nav("ワークシート");
    await execute(
      "SELECT OPERATION_ID,OBJECT_NAME,QUERY_TEXT,USER_NAME FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY " +
        "WHERE EXECUTION_STATUS='SUCCESS' AND ROUTE='WEB' " +
        "AND OPERATION_ID IN ('" +
        receipt.operation_id +
        "','" +
        created.operation_id +
        "')",
    );
    const output = page.locator(".ws-output");
    const auditRow = (id) => output.getByRole("row").filter({ hasText: id }).getByRole("cell").allTextContents();
    assert.deepEqual(await auditRow(receipt.operation_id), [receipt.operation_id, receipt.object_id, "NULL", user]);
    assert.equal((await auditRow(created.operation_id))[2], preview);
    console.log("OK", url, "WEB login, admin statement and upload audit without data");
    const insert = "INSERT INTO " + db + ".S." + table + " VALUES (12,'once')";
    let lostId;
    await page.route("**/v1/sql", async (route) => {
      const request = route.request().postDataJSON();
      if (request.sql !== insert || lostId) return route.continue();
      lostId = request.operation_id;
      assert.ok(lostId);
      const saved = await page.evaluate((id) => Object.keys(localStorage).some((k) => k.endsWith(id)), lostId);
      assert.ok(saved, "ID before send");
      const response = await route.fetch();
      assert.ok(response.ok(), "commit before losing response");
      await route.abort("failed");
    });
    await edit.click();
    await edit.press("ControlOrMeta+a");
    await page.keyboard.insertText(insert);
    await edit.press("ControlOrMeta+Enter");
    await page
      .locator(".feedback")
      .getByText(/操作 ID/)
      .waitFor();
    assert.ok(lostId);
    const local = await page.evaluate(() => JSON.stringify({ ...localStorage, ...sessionStorage }));
    assert.ok(local.includes(lostId) && !local.includes("once") && !local.includes("token"));
    await page.reload();
    await page
      .locator(".feedback")
      .getByText(/COMMITTED/)
      .waitFor();
    assert.ok(statements.some((r) => r.sql === "SHOW OPERATIONS ID = '" + lostId + "'"));
    assert.equal(statements.filter((r) => r.sql === insert).length, 1);
    assert.equal(await page.evaluate((id) => Object.keys(localStorage).some((k) => k.endsWith(id)), lostId), false);
    console.log("OK", url, "lost write response, reload and recovery without replay");
    // エッジが受け付ける前に切断した場合も、自動再送せず再入力・確認した同じ ID だけを使用。
    await choose("ロール", "ACCOUNTADMIN");
    await choose("ウェアハウス", wh);
    const format = "ALTER SESSION SET BINARY_INPUT_FORMAT = 'BASE64'";
    await execute(format);
    const again = "INSERT INTO " + db + ".S." + table + " VALUES (13, TO_CHAR(TO_BINARY('4142')))";
    let before;
    await page.route("**/v1/sql", async (route) => {
      const r = route.request().postDataJSON();
      if (r.sql !== again || before) return route.fallback();
      before = r.operation_id;
      return route.abort("failed");
    });
    await edit.click();
    await edit.press("ControlOrMeta+a");
    await page.keyboard.insertText(again);
    await edit.press("ControlOrMeta+Enter");
    await page
      .locator(".feedback")
      .getByText(/操作 ID/)
      .waitFor();
    assert.ok(before);
    await btn("ログアウト").click();
    await btn("IDプロバイダでログイン").click();
    await page
      .locator(".feedback")
      .getByText(/MISSING/)
      .waitFor();
    await choose("ロール", "ACCOUNTADMIN");
    await choose("ウェアハウス", wh);
    await nav("操作の確認");
    const row = page.getByRole("row").filter({ hasText: before });
    await row.getByText("同じ ID で再開").click();
    await edit.click();
    await page.keyboard.insertText(again);
    const retry = page.getByRole("button", { name: /同じ操作 ID で再開/ });
    await retry.press("Enter");
    await dialog.waitFor();
    await page.keyboard.press("Escape");
    await page.locator("dialog").waitFor({ state: "detached" });
    assert.ok(await retry.evaluate((el) => el === document.activeElement));
    await retry.press("Enter");
    await dialog.getByText("実行する").click();
    // 再ログイン後は HEX に戻る。同じ SQL でも値が変わるので、送信前に拒否する。
    await page.locator(".feedback").getByText(/OPERATION_ID_CONFLICT/).waitFor();
    assert.equal(statements.filter((q) => q.sql === again).length, 1);
    const resumeTab = await page.getByRole("tab", { selected: true }).innerText();
    await btn("ワークシートを追加").click();
    await execute(format);
    await page.getByRole("tab", { name: resumeTab, exact: true }).click();
    await retry.press("Enter");
    await dialog.getByText("実行する").click();
    await page.locator(".ws-status .b-green").waitFor();
    assert.deepEqual(
      statements.filter((q) => q.sql === again).map((q) => q.operation_id),
      [before, before],
    );
    await execute("SELECT TITLE FROM " + db + ".S." + table + " WHERE ID = 13");
    await output.getByRole("cell", { name: "E35E36", exact: true }).waitFor();
    console.log("OK", url, "relogin blocked HEX, explicit retry with original ID and BASE64 value");
    const confirmAdmin = async (name) => {
      const old = await page.locator(".feedback").textContent();
      await btn(name).click();
      const dialog = page.getByRole("dialog");
      await dialog.getByText("実行する").click();
      await page.waitForFunction((old) => {
        const msg = document.querySelector(".feedback")?.textContent;
        return msg && msg !== old;
      }, old);
      assert.equal(await page.locator(".feedback .danger").count(), 0);
    };
    await nav("ウェアハウス");
    await page.getByText("＋ ウェアハウスを作成", { exact: true }).click();
    await page.getByLabel("名前", { exact: true }).fill("EXTRA_" + suffix);
    await confirmAdmin("ウェアハウスを作成");
    assert.ok((await sql("SHOW WAREHOUSES")).some((row) => row.includes("EXTRA_" + suffix) && row.includes("SUSPENDED")));
    console.log("OK", url, "created suspended WH");
    await page.locator(".side").getByText("ユーザー", { exact: true }).click();
    await btn("外部IDを直接入力").click();
    await page.getByLabel("ログイン名", { exact: true }).fill("USER_" + suffix);
    await page.getByLabel("発行者（iss）", { exact: true }).fill("https://example.invalid");
    await page.getByLabel("識別子（sub）", { exact: true }).fill("subject-" + suffix);
    await page.getByRole("combobox", { name: "既定のロール", exact: true }).selectOption(role);
    await confirmAdmin("ユーザーを作成");
    assert.ok((await sql("SHOW GRANTS OF ROLE " + role)).some((row) => row.includes("USER_" + suffix)));
    console.log("OK", url, "created external user with role");
    await nav("ポリシー");
    await page.getByText("＋ マスキングポリシー", { exact: true }).click();
    const form = page.locator("details[open] form").first();
    await form.getByLabel("名前", { exact: true }).fill("MASK_" + suffix);
    await form.getByRole("combobox", { name: "スキーマ", exact: true }).selectOption('"' + db + '"."S"');
    await confirmAdmin("マスキングポリシーを作成");
    await page.getByText("＋ 列に割り当てる", { exact: true }).click();
    await page.getByRole("combobox", { name: "テーブル", exact: true }).selectOption('"' + db + '"."S"."' + table + '"');
    await page.getByLabel(/対象列/).fill("TITLE");
    await confirmAdmin("割り当てる");
    assert.ok(JSON.stringify(await sql("DESCRIBE TABLE " + db + ".S." + table)).includes("MASK_" + suffix));
    await confirmAdmin("解除");
    assert.ok(!JSON.stringify(await sql("DESCRIBE TABLE " + db + ".S." + table)).includes("MASK_" + suffix));
    console.log("OK", url, "created, attached, detached masking policy");
    await choose("セカンダリ", "NONE");
    await choose("ロール", "PUBLIC");
    assert.equal(await btn("監査ログ").count(), 0);
    const other = await context.newPage();
    await other.goto(url);
    await other.locator(".cm-content").waitFor();
    await btn("ログアウト").click();
    await btn("IDプロバイダでログイン").waitFor();
    await other.getByRole("button", { name: "IDプロバイダでログイン" }).waitFor();
    await other.close();
    await inspect("login");
    console.log("OK", url, "reduced privileges and logout");
    await deviceBrowser(page, url, user);
    await cliBrowser(page, url, user, suffix);
    assert.deepEqual(errors, []);
  } catch (e) {
    console.error("browser", url, errors, (await page.locator("body").innerText()).slice(-700));
    throw e;
  } finally {
    await context.close();
  }
}
