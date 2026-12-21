import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { statSync, unlinkSync } from "node:fs";
import { fileURLToPath } from "node:url";

const counts = {
  region: 5, nation: 25, supplier: 10000, part: 200000, customer: 150000,
  partsupp: 800000, orders: 1500000, lineitem: 6001215,
};

const duck = (sql) => execFileSync("duckdb", ["-batch", "-json", ":memory:", "-c", sql], { encoding: "utf8" });
const literal = (s) => "'" + s.replaceAll("'", "''") + "'";
const elapsed = (start) => Math.round(performance.now() - start);

// Use an empty, disposable account and a newly created SQL session.
// Keep only one compressed CSV in the stage. Generation is outside PUT and COPY timings.
export async function loadSF1({ query, cli, home, target }) {
  const plan = [];
  for (const [name, count] of Object.entries(counts)) {
    const path = fileURLToPath(new URL("../../../target/tpch/sf1/" + name + ".parquet", import.meta.url));
    const from = "read_parquet(" + literal(path) + ")";
    const columns = JSON.parse(duck("DESCRIBE SELECT * FROM " + from));
    const ddl = columns.map(({ column_name: col, column_type: type }) => {
      assert.match(col, /^[a-z][a-z0-9_]*$/i);
      assert.match(type, /^(BIGINT|INTEGER|VARCHAR|DATE|DECIMAL\(15,2\))$/);
      return col + " " + type;
    }).join(", ");
    const key = columns[0].column_name;
    const [ref] = JSON.parse(duck("SELECT count(*) AS n, sum(" + key + ")::BIGINT AS total FROM " + from));
    assert.equal(ref.n, count);
    assert.ok(Number.isSafeInteger(ref.total));
    plan.push({ name, count, path, ddl, key, total: ref.total });
  }
  await query("USE ROLE ACCOUNTADMIN");
  const sizeClause = target === "cloudflare" ? " WAREHOUSE_SIZE=SMALL" : "";
  await query("CREATE WAREHOUSE SF1_WH INITIALLY_SUSPENDED=TRUE AUTO_SUSPEND=60" + sizeClause);
  try {
    await query("USE WAREHOUSE SF1_WH");
    await query("CREATE DATABASE SF1");
    await query("CREATE SCHEMA SF1.S");
    await query("USE SCHEMA SF1.S");
    await query("CREATE STAGE ST");
    const metrics = { files: 0, bytes: 0, rows: 0, putMs: 0, copyMs: 0, selectMs: 0 };
    const start = performance.now();
    for (const { name, count, path, ddl, key, total } of plan) {
      await query("CREATE TABLE " + name + " (" + ddl + ")");
      const chunk = 500000;
      for (let i = 0; i < count; i += chunk) {
        const n = Math.min(count - i, chunk);
        const file = name + "_" + i + ".csv.gz";
        const dest = home + "/" + file;
        duck("COPY (SELECT * EXCLUDE (file_row_number) FROM read_parquet(" + literal(path) +
          ", file_row_number=true) WHERE file_row_number >= " + i + " AND file_row_number < " + (i+n) +
          ") TO " + literal(dest) + " (FORMAT CSV, HEADER false, COMPRESSION gzip)");
        const size = statSync(dest).size;
        const put = performance.now();
        assert.deepEqual(await cli("PUT file://" + dest + " @ST/sf1 AUTO_COMPRESS=FALSE"), [[file, size, "UPLOADED"]]);
        metrics.putMs += elapsed(put);
        unlinkSync(dest);
        const copy = performance.now();
        const result = await query("COPY INTO " + name + " FROM @ST/sf1 FILES=('" + file + "') FILE_FORMAT=(TYPE=CSV COMPRESSION=GZIP)");
        metrics.copyMs += elapsed(copy);
        assert.deepEqual(result.rows, [["sf1/" + file, "LOADED", n, n, 0]]);
        await query("REMOVE @ST/sf1/" + file);
        metrics.files++;
        metrics.bytes += size;
        metrics.rows += n;
      }
      const read = performance.now();
      const check = await query("SELECT COUNT(*), SUM(" + key + ") FROM " + name);
      metrics.selectMs += elapsed(read);
      assert.deepEqual(check.rows.map(row => row.map(String)), [[String(count), String(total)]]);
      console.log("OK", target, name, count, total);
    }
    assert.deepEqual((await query("LIST @ST")).rows, []);
    console.log(JSON.stringify({ target, ...metrics, elapsedMs: elapsed(start) }));
  } finally {
    await query("ALTER WAREHOUSE SF1_WH SUSPEND");
  }
}
