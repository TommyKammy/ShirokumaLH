#!/usr/bin/env node
// 計画07の測定方法（docs/plans/stage-0.md「計画07の測定方法」）のクライアント。
// 判定と版の照合を入れた要求（with）と外した要求（without）を対にして送り、対にした差のp50・p95・p99を出す。
// 対の中の順番は毎回ランダムにする（先に送る側の有利・不利を打ち消す）。
//
//   node scripts/authz-probe.mjs <base-url> [--pairs 1000] [--warmup 100] [--path 1|2|both] [--sql "SELECT 1"]
//
// エッジは ALLOW_DEV_SESSIONS=1（wrangler dev --env dev）で動かす。経路(2)の文の対象は `--setup` の文で作る。
const args = process.argv.slice(2);
const base = args[0];
if (base === undefined || base.startsWith("--")) {
  console.error("usage: authz-probe.mjs <base-url> [--pairs N] [--warmup N] [--path 1|2|both] [--sql SQL]");
  process.exit(2);
}
const opt = (name, def) => {
  const i = args.indexOf(`--${name}`);
  return i >= 0 ? args[i + 1] : def;
};
const pairs = Number(opt("pairs", "1000"));
const warmup = Number(opt("warmup", "100"));
const which = opt("path", "both");
const path2Sql = opt("sql", "SELECT 1");
const path1Sql = opt("show", "SHOW DATABASES");

async function post(path, body, token) {
  const headers = { "content-type": "application/json" };
  if (token !== undefined) headers.authorization = `Bearer ${token}`;
  const res = await fetch(new URL(path, base), { method: "POST", headers, body: JSON.stringify(body) });
  const text = await res.text();
  if (!res.ok) throw new Error(`${path} ${res.status}: ${text}`);
  return JSON.parse(text);
}

const { token } = await post("/v1/sessions", { user: opt("user", "ADMIN") });
const warehouse = opt("warehouse", `BENCH_${Date.now()}`);
for (const sql of ["USE ROLE ACCOUNTADMIN", `CREATE WAREHOUSE IF NOT EXISTS ${warehouse}`, `USE WAREHOUSE ${warehouse}`]) {
  await post("/v1/sql", { sql }, token);
}

function percentile(sorted, p) {
  if (sorted.length === 0) return NaN;
  const i = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[i];
}

async function timed(body) {
  const t0 = performance.now();
  await post("/v1/dev/authz-probe", body, token);
  return performance.now() - t0;
}

async function measure(path) {
  const sql = path === 1 ? path1Sql : path2Sql;
  const req = (check) => ({ path, check, sql, warehouse });
  const diffs = [];
  const withT = [];
  const withoutT = [];
  for (let i = 0; i < warmup + pairs; i++) {
    let a;
    let b;
    if (Math.random() < 0.5) {
      a = await timed(req(true));
      b = await timed(req(false));
    } else {
      b = await timed(req(false));
      a = await timed(req(true));
    }
    if (i < warmup) continue;
    diffs.push(a - b);
    withT.push(a);
    withoutT.push(b);
  }
  const s = (xs) => [...xs].sort((x, y) => x - y);
  const d = s(diffs);
  const fmt = (x) => x.toFixed(2);
  return {
    path,
    sql,
    pairs,
    added_ms: { p50: fmt(percentile(d, 50)), p95: fmt(percentile(d, 95)), p99: fmt(percentile(d, 99)) },
    with_p50_ms: fmt(percentile(s(withT), 50)),
    without_p50_ms: fmt(percentile(s(withoutT), 50)),
  };
}

const results = [];
if (which === "1" || which === "both") results.push(await measure(1));
if (which === "2" || which === "both") results.push(await measure(2));
console.log(JSON.stringify({ base, at: new Date().toISOString(), results }, null, 2));
