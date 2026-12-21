import assert from "node:assert/strict";

// Correlate the actual HTTP response IDs with the warehouse audit rows.
export function metadataBrowser({ page, url, btn, nav, inspect, execute, executeWithId, db, table, user }) {
  const expected = new Map();
  const dialog = page.getByRole("dialog");
  const capture = async (pattern, click) => {
    const pending = page.waitForResponse(
      (r) => r.url() === url + "/v1/sql" && pattern.test(r.request().postDataJSON()?.sql),
    );
    await click();
    const response = await pending;
    const command = response.request().postDataJSON();
    if (!response.ok()) throw Error(command.sql + " " + (await response.text()));
    const id = response.headers()["x-shirokuma-query-id"];
    assert.match(id, /^[0-9a-f-]{36}$/);
    expected.set(id, command.sql.replace(/'(?:[^']|'')*'|\b\d+\b/g, "?"));
    return command;
  };
  const close = async () => {
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "detached" });
  };
  const confirm = async (pattern) => {
    const preview = await page.getByRole("region", { name: "実行する SQL", exact: true }).innerText();
    const sent = await capture(pattern, () => btn("実行する").click());
    assert.equal(sent.sql, preview);
  };
  async function saved() {
    await capture(/TABLE\(RESULT_SCAN\(/, () => btn("結果を開く").click());
    await dialog.getByRole("cell", { name: "42", exact: true }).waitFor();
    await inspect("saved-result");
    await close();
    assert(await btn("結果を開く").evaluate((e) => e === document.activeElement));
    await capture(/GET_QUERY_OPERATOR_STATS/, () => btn("プロファイル").click());
    await dialog.getByRole("table", { name: "演算子ごとの統計" }).locator("tbody tr").first().waitFor();
    await inspect("operator-stats");
    await close();
    console.log("OK", url, "RESULT_SCAN and operator stats for own SQL");
  }
  async function lifecycle() {
    const copy = table + "_COPY";
    const name = db + ".S." + copy;
    await nav("データ");
    await btn(table).click();
    await capture(/GET_DDL/, () => btn("DDLを表示").click());
    await dialog
      .getByRole("region", { name: "テーブルの DDL" })
      .getByText(/CREATE TABLE.*BIGINT/)
      .waitFor();
    await inspect("table-ddl");
    await close();
    await btn("CLONE").click();
    await inspect("clone");
    assert.match(await dialog.locator("pre").innerText(), new RegExp(copy + '".*CLONE'));
    const clone = await capture(/^CREATE TABLE .* CLONE /, () => btn("複製する").click());
    assert(clone.operation_id);
    await page.getByRole("heading", { name: copy, exact: true }).waitFor();
    await nav("ワークシート");
    const first = await executeWithId("INSERT INTO " + name + " VALUES (21,'first')");
    await execute("INSERT INTO " + name + " VALUES (22,'later')");
    await nav("データ");
    await btn(copy).click();
    await btn("Time Travel").click();
    await capture(/TABLE_SNAPSHOTS/, () => btn("変更を照会").click());
    const row = page.getByRole("table", { name: "直近の変更" }).getByRole("row").filter({ hasText: first });
    await row.getByText("INSERT", { exact: true }).waitFor();
    await inspect("time-travel");
    const at = await capture(/ AT\(STATEMENT/, () => row.getByRole("button", { name: "この時点を照会" }).click());
    assert(at.sql.includes(first));
    await dialog.getByRole("cell", { name: "first", exact: true }).waitFor();
    assert.equal(await dialog.getByText("later", { exact: true }).count(), 0);
    await inspect("historical-rows");
    await close();
    await btn("DROP").click();
    assert(await btn("キャンセル").evaluate((e) => e === document.activeElement));
    await close();
    assert(await btn("DROP").evaluate((e) => e === document.activeElement));
    await btn("DROP").click();
    await confirm(/^DROP TABLE /);
    await btn("削除済み").click();
    await inspect("dropped");
    await dialog.getByRole("row").filter({ hasText: copy }).getByRole("button", { name: "UNDROP" }).click();
    await confirm(/^UNDROP TABLE /);
    await page.getByRole("heading", { name: copy, exact: true }).waitFor();
    await nav("ワークシート");
    await execute("SELECT TITLE FROM " + name + " WHERE ID=22");
    const output = page.locator(".ws-output");
    await output.getByRole("cell", { name: "later", exact: true }).waitFor();
    assert.equal(expected.size, 8);
    await execute(
      "SELECT QUERY_ID,QUERY_TEXT,USER_NAME FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY WHERE EXECUTION_STATUS='SUCCESS' AND ROUTE='WEB' AND QUERY_ID IN (" +
        [...expected.keys()].map((id) => "'" + id + "'").join(",") +
        ")",
    );
    for (const [id, text] of expected) {
      const audit = output.getByRole("row").filter({ hasText: id });
      await audit.waitFor();
      assert.deepEqual(await audit.getByRole("cell").allTextContents(), [id, text, user]);
    }
    console.log("OK", url, "1B-09 DDL, CLONE, historical rows, DROP, UNDROP and 8 matching WEB audit records");
  }
  async function stale(sql, maskedId) {
    // Removing the policy invalidates the saved masked result, even for its creator.
    await nav("クエリ履歴");
    await btn("照会する").click();
    await page
      .getByRole("row")
      .filter({ hasText: "SELECT TITLE FROM " + db + ".S." + table + " WHERE ID=" })
      .first()
      .getByRole("button")
      .click();
    await page.locator(".inspector").getByText(maskedId, { exact: true }).waitFor();
    await btn("結果を開く").click();
    await dialog.getByRole("alert").waitFor();
    assert.equal(await dialog.getByRole("table").count(), 0);
    await close();

    // Replace the selected table after the final DESCRIBE, before DROP reaches the account.
    const copy = table + "_COPY",
      name = db + ".S." + copy;
    await nav("データ");
    await btn(copy).click();
    await btn("DROP").click();
    const replace = async (route) => {
      if (route.request().postDataJSON()?.sql.startsWith("DROP TABLE ")) {
        await sql("DROP TABLE " + name);
        await sql("CREATE TABLE " + name + " (REPLACED BIGINT)");
      }
      await route.continue();
    };
    await page.route(url + "/v1/sql", replace);
    try {
      await btn("実行する").click();
      await page
        .locator(".feedback")
        .getByText(/STALE_TABLE_SELECTION/)
        .waitFor();
      assert((await sql("DESCRIBE TABLE " + name)).some((row) => row[0] === "REPLACED"));
    } finally {
      await page.unroute(url + "/v1/sql", replace);
    }
    console.log("OK", url, "1B-09 revoked result hidden, stale DROP refused after same-name replacement");
  }
  return { saved, lifecycle, stale };
}
