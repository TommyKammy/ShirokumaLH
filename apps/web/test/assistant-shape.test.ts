import { describe, expect, it } from "vitest";
import { queryShape } from "../src/assistant-shape";

describe("クエリ構造のローカル検査", () => {
  it("固定語彙を決められた順で各1回だけ返す", () => {
    const sql = [
      "SELECT DISTINCT count(*), sum(x), avg(x), min(x), max(x)",
      "FROM t LEFT JOIN u ON t.id = u.id",
      "WHERE t.a = 1",
      "GROUP BY t.a",
      "HAVING count(*) > 1",
      "QUALIFY row_number() OVER () = 1",
      "ORDER BY t.a",
      "LIMIT 10",
    ].join("\n");
    expect(queryShape(sql)).toEqual([
      "SELECT",
      "DISTINCT",
      "FROM",
      "JOIN",
      "WHERE",
      "GROUP BY",
      "HAVING",
      "QUALIFY",
      "ORDER BY",
      "LIMIT",
      "COUNT",
      "SUM",
      "AVG",
      "MIN",
      "MAX",
    ]);
  });

  it("文字列・引用識別子・コメントの中の語を拾わない", () => {
    const sql =
      'SELECT "WHERE" AS "JOIN", \'FROM -- LIMIT /* GROUP BY */\' AS x FROM "group" -- ORDER BY\n' +
      "WHERE x = 'it''s SELECT' /* HAVING COUNT(*) */";
    expect(queryShape(sql)).toEqual(["SELECT", "FROM", "WHERE"]);
  });

  it("ドル引用とバックスラッシュで逃がした文字列の中を拾わない", () => {
    expect(queryShape("SELECT $$JOIN WHERE$$ AS a, $t1$SELECT SUM(x) FROM$t1$ AS b FROM t")).toEqual([
      "SELECT",
      "FROM",
    ]);
    expect(queryShape("SELECT 'a\\' JOIN' AS x FROM t")).toEqual(["SELECT", "FROM"]);
    expect(queryShape("SELECT $tag$unclosed FROM t")).toBeNull();
    expect(queryShape("SELECT $1 FROM t")).toBeNull();
  });

  it("複数文・非 SELECT・入れ子の SELECT を拒否する", () => {
    for (const sql of [
      "SELECT 1; SELECT 2",
      "SELECT 1;;",
      "INSERT INTO t VALUES (1)",
      "UPDATE t SET a = 1",
      "CREATE TABLE t (id INT)",
      "WITH x AS (SELECT 1) SELECT * FROM x",
      "EXPLAIN SELECT 1",
      "(SELECT 1)",
      "SELECT (SELECT 1) AS x FROM t",
    ])
      expect(queryShape(sql)).toBeNull();
  });

  it("末尾のセミコロンと後続コメントだけを許す", () => {
    expect(queryShape("SELECT 1;")).toEqual(["SELECT"]);
    expect(queryShape("SELECT 1; -- 終わり")).toEqual(["SELECT"]);
    expect(queryShape("SELECT 1; /* 終わり */")).toEqual(["SELECT"]);
  });

  it("空・不完全・未閉じの入力と括弧の不均衡を拒否する", () => {
    for (const sql of [
      "",
      "   ",
      "-- コメントだけ",
      "SELECT",
      "SELECT;",
      "SELECT 'abc",
      'SELECT "abc',
      "SELECT 1 /* 未閉じ",
      "SELECT $$未閉じ",
      "SELECT $tag$未閉じ$other$",
      "SELECT (1 FROM t",
      "SELECT 1) FROM t",
      "SELECT 1 /* 外 /* 内 */ 外 */",
    ])
      expect(queryShape(sql)).toBeNull();
  });

  it("集計は関数呼び出しの形だけを拾い、GROUP BY と ORDER BY は語の並びで拾う", () => {
    expect(queryShape("SELECT count, max, summary FROM t")).toEqual(["SELECT", "FROM"]);
    expect(queryShape("SELECT COUNT(*), SUMMARIZE(x), MIN(x) FROM t")).toEqual(["SELECT", "FROM", "COUNT", "MIN"]);
    expect(queryShape("select a from t group /* c */ by a order\nby a limit 5")).toEqual([
      "SELECT",
      "FROM",
      "GROUP BY",
      "ORDER BY",
      "LIMIT",
    ]);
  });
});
