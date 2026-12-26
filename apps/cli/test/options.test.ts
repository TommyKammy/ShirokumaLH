import { expect, it } from "vitest";
import { options } from "../src/options";
import { split } from "../src/sql";
import { csv, json, table } from "../src/output";

const id = "019c7714-3b77-74d1-9866-e1f484aae2ab";

it("接続先はオリジンだけを許し、HTTP はループバックに限定する", () => {
  for (const s of ["http://example.com", "http://localhost.example.com", "https://alice@service.test", "https://service.test/path", "ftp://localhost/", "https://service.test/?key=1"])
    expect(() => options(["--url", s])).toThrow(/HTTPS/);
  for (const s of ["http://localhost:8799", "http://127.0.0.1", "http://[::1]", "https://service.test"])
    expect(options(["--url", s + "/"])?.origin).toBe(s);
});

it("省略時に書き込みや SQL のページ保存を要求しない", () => {
  expect(options(["login"])).toMatchObject({ scope: "sql:read" });
  expect(options(["login", "--scope", "sql:write,sql:admin"])?.scope).toBe("sql:write sql:admin");
  const script = "-- ; comment\nSELECT 1";
  expect(options(["-e", script])?.execute).toBe(script);
  const o = options(["-f", "-"]);
  expect(o).toMatchObject({ command: "sql", file: "-", format: "table" });
  expect(o).not.toHaveProperty("pageSize");
  expect(options(["resume", id.toUpperCase(), "--execute", "INSERT", "--page-size", "12"]))
    .toMatchObject({ command: "resume", operationId: id, execute: "INSERT", pageSize: 12 });
  for (const invalid of [["--scope", "sql:read"], ["login", "--scope", "admin"], ["--format", "yaml"], ["--page-size", "65537"],
    ["--page-size", "0"], ["resume"], ["--operation-id", ""], ["status", id.replace("-74d", "-44d")],
    ["status", id, "-f", "script"], ["-f", "a", "-e", "b"], ["-e", "a", "-e", "b"], ["logout", "extra"]])
    expect(() => options(invalid)).toThrow();
});

const patExpiry = 1893456000000;
const patId = "019c7714-3b77-74d1-9866-e1f484aae2ab";

it("PAT 発行は固定ロールと必須期限と新規出力先を要求し、失効は ID を位置引数で受け取る", () => {
  expect(options(["pat", "issue", "--role", "ANALYST", "--expires-at", String(patExpiry), "--out", "/tmp/pat.json"]))
    .toMatchObject({ command: "pat-issue", patRole: "ANALYST", patExpiresAt: patExpiry, patOut: "/tmp/pat.json" });
  expect(options(["pat", "issue", "--role", "ANALYST", "--expires-in", "60", "-o", "/tmp/pat.json"]))
    .toMatchObject({ command: "pat-issue", patRole: "ANALYST", patOut: "/tmp/pat.json" });
  expect(options(["pat", "revoke", patId])).toMatchObject({ command: "pat-revoke", patId });
  for (const invalid of [
    ["pat"], ["pat", "unknown"], ["pat", "issue"], ["pat", "issue", "--role", "ANALYST", "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", String(patExpiry)],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", String(patExpiry), "--out", "-"],
    ["pat", "issue", "--role", " ANALYST", "--expires-at", String(patExpiry), "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", "0", "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", "1.5", "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-in", "0", "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", String(patExpiry), "--expires-in", "60", "--out", "/tmp/x"],
    ["pat", "issue", "--role", "ANALYST", "--expires-at", String(patExpiry), "--out", "/tmp/x", "--format", "json"],
    ["pat", "revoke"], ["pat", "revoke", ".."], ["pat", "revoke", patId, "extra"],
    ["--role", "ANALYST", "-e", "SELECT 1"],
    ["--expires-at", String(patExpiry), "-e", "SELECT 1"],
    ["--out", "/tmp/x", "-e", "SELECT 1"],
  ]) expect(() => options(invalid)).toThrow();
});

it("字句解析器の引用符・バックスラッシュ・コメントをまたいで分割しない", () => {
  const sql = ["SELECT 'a;''b', 'text\\';text', \"x\"\";y\"", "SELECT $$--;\n/* abc */'$$", "SELECT SYSTEM$F(1)",
    "// ; -- \n SELECT /* ; */ 4", "SELECT foo$$bar -- ;\n + 5", "SELECT 𠮷$$bar"];
  expect(split(sql.join(";\n") + ";; -- ignore").statements).toEqual(sql);
  expect(split("SELECT 1; /* ...\n", true)).toEqual({ statements: ["SELECT 1"], rest: " /* ...\n" });
  expect(split("SELECT 'first;\n", true).rest).toBe("SELECT 'first;\n");
  expect(split("\n; /*x*/ ;\n// ;\n;;").statements).toEqual([]);
  for (const incomplete of ["SELECT 'a", "/*", 'SELECT "b', "SELECT $$abc"]) expect(() => split(incomplete)).toThrow();
});

it("表の制御文字を無害化し、CSV と JSON は引用符・改行・同名列・NULL・長整数を保持する", () => {
  const result = { columns: ["値", "値", "ID"], rows: [['猫,"\n', "", "9007199254740993"], [null, "x", "1"]] };
  expect(csv(result)).toBe('値,値,ID\r\n"猫,""\n","",9007199254740993\r\n,x,1\r\n');
  expect(json(result)).toMatchObject(result);
  expect(table(result)).toContain("NULL");
  expect(table({ columns: ["ID"], rows: [["\x1b[2J\x07"]] })).toContain("\\u001b[2J");
});
