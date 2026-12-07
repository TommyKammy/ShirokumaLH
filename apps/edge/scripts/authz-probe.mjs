#!/usr/bin/env node
// 計画07の測定方法（docs/plans/stage-0.md「計画07の測定方法」）のクライアント。
// 判定と版の照合を入れた要求（with）と外した要求（without）を対にして送り、対にした差のp50・p95・p99を出す。
// 対の中の順番は毎回ランダムにする（先に送る側の有利・不利を打ち消す）。
//
//   node scripts/authz-probe.mjs <base-url> [--pairs 1000] [--warmup 100] [--path 1|2|both] [--sql "SELECT 1"]
//        [--load N] [--label TEXT] [--out FILE]
//
// - エッジは ALLOW_DEV_SESSIONS=1（ローカルは wrangler dev --env dev、本番は scripts/deploy-measure.sh）で動かす。
// - `--load N`: 測っている間、N本の並行の要求（`SHOW DATABASES` と経路(2)の照合）を別のセッションから流し続ける
//   （「通常の並行負荷」）。
// - 測る前に `POST /v1/dev/placement` でエッジ・Account DO・ウェアハウスのDOの実際の場所（colo）を記録し、
//   新しいウェアハウスのDOの最初の照合（DOの作成とcore.wasmのインスタンス化を含む）の時間を記録する。
// - Cloudflare Accessの後ろでは、`SHIROKUMA_ACCESS_TOKEN` か `cloudflared access token -app=<base-url>` の
//   トークンを `cf-access-token` で送る（トークンは表示しない）。
import { execFileSync } from "node:child_process";
import { writeFileSync } from "node:fs";

const args = process.argv.slice(2);
const base = args[0];
if (base === undefined || base.startsWith("--")) {
  console.error(
    "usage: authz-probe.mjs <base-url> [--pairs N] [--warmup N] [--path 1|2|both] [--sql SQL] [--load N] [--label TEXT] [--out FILE]",
  );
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
const load = Number(opt("load", "0"));
const label = opt("label", "");
const out = opt("out", undefined);

function accessToken() {
  if (process.env.SHIROKUMA_ACCESS_TOKEN) return process.env.SHIROKUMA_ACCESS_TOKEN;
  if (base.startsWith("http://127.0.0.1") || base.startsWith("http://localhost")) return undefined;
  try {
    const t = execFileSync("cloudflared", ["access", "token", `-app=${base}`], {
      stdio: ["ignore", "pipe", "ignore"],
    })
      .toString()
      .trim();
    return t === "" ? undefined : t;
  } catch {
    return undefined;
  }
}
const access = accessToken();
let networkRetries = 0;

async function post(path, body, token) {
  const headers = { "content-type": "application/json" };
  if (token !== undefined) headers.authorization = `Bearer ${token}`;
  if (access !== undefined) headers["cf-access-token"] = access;
  // 接続の切断（HTTP/2のGOAWAYなど）は送り直す。HTTPのエラーは送り直さない。送り直した回数は報告に残す。
  let res;
  for (let attempt = 0; ; attempt++) {
    try {
      res = await fetch(new URL(path, base), { method: "POST", headers, body: JSON.stringify(body), redirect: "manual" });
      break;
    } catch (e) {
      if (attempt >= 3) throw e;
      networkRetries++;
    }
  }
  const text = await res.text();
  if (!res.ok) throw new Error(`${path} ${res.status}: ${text.slice(0, 300)}`);
  const parsed = JSON.parse(text);
  const server = res.headers.get("x-shirokuma-server-ms");
  if (server !== null && parsed !== null && typeof parsed === "object") parsed.__server_ms = Number(server);
  return parsed;
}

async function session() {
  return (await post("/v1/sessions", { user: opt("user", "ADMIN") })).token;
}

const token = await session();
const warehouse = opt("warehouse", `BENCH_${Date.now()}`);
let warehouse_id = null;
for (const sql of ["USE ROLE ACCOUNTADMIN", `CREATE WAREHOUSE IF NOT EXISTS ${warehouse}`, `USE WAREHOUSE ${warehouse}`]) {
  // ウェアハウスのDOはオブジェクトIDで引く（応答の warehouse_id。計画1A-03のステップ5）。
  warehouse_id = (await post("/v1/sql", { sql }, token))?.warehouse_id ?? warehouse_id;
}

function percentile(sorted, p) {
  if (sorted.length === 0) return NaN;
  const i = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[i];
}

async function timedPost(path, body, tok) {
  const t0 = performance.now();
  const r = await post(path, body, tok);
  return [performance.now() - t0, r];
}

async function timed(body, tok = token) {
  return (await timedPost("/v1/dev/authz-probe", body, tok))[0];
}

/** 手元で測った往復と、エッジの中で測ったDOの呼び出しの時間（なければ NaN）。 */
async function timedBoth(body, tok = token) {
  const [client, r] = await timedPost("/v1/dev/authz-probe", body, tok);
  return [client, typeof r?.__server_ms === "number" ? r.__server_ms : NaN];
}

// コールド: 新しいウェアハウスのDOは、最初の照合でDOの作成・core.wasmのインスタンス化・写しの作成を払う。
// 配置の問い合わせもこのDOに触れるので、その前に測る。
const gateFirstProbeMs = await timed({ path: 2, check: true, sql: path2Sql, warehouse_id });
const gateSecondProbeMs = await timed({ path: 2, check: true, sql: path2Sql, warehouse_id });
// 配置（実際の場所）。
const [placementFirstMs, placement] = await timedPost("/v1/dev/placement", { warehouse_id }, token).catch((e) => [
  null,
  { error: String(e) },
]);
const [placementSecondMs] = await timedPost("/v1/dev/placement", { warehouse_id }, token).catch(() => [null]);

// 並行の負荷: 別のセッションから、制御プレーンの文と経路(2)の照合を流し続ける。
let stop = false;
const loadStats = { requests: 0, errors: 0 };
async function loadLoop(i) {
  const tok = await session();
  await post("/v1/sql", { sql: "USE ROLE ACCOUNTADMIN" }, tok);
  await post("/v1/sql", { sql: `USE WAREHOUSE ${warehouse}` }, tok);
  for (let n = 0; !stop; n++) {
    try {
      if ((n + i) % 2 === 0) await post("/v1/sql", { sql: path1Sql }, tok);
      else await post("/v1/dev/authz-probe", { path: 2, check: true, sql: path2Sql, warehouse_id }, tok);
      loadStats.requests++;
    } catch {
      loadStats.errors++;
    }
  }
}
const loaders = Array.from({ length: load }, (_, i) => loadLoop(i));

async function measure(path) {
  const sql = path === 1 ? path1Sql : path2Sql;
  const req = (check) => ({ path, check, sql, warehouse_id });
  const diffs = [];
  const withT = [];
  const withoutT = [];
  const sDiffs = [];
  const sWith = [];
  const sWithout = [];
  const started = Date.now();
  for (let i = 0; i < warmup + pairs; i++) {
    let a;
    let b;
    if (Math.random() < 0.5) {
      a = await timedBoth(req(true));
      b = await timedBoth(req(false));
    } else {
      b = await timedBoth(req(false));
      a = await timedBoth(req(true));
    }
    if (i < warmup) continue;
    diffs.push(a[0] - b[0]);
    withT.push(a[0]);
    withoutT.push(b[0]);
    if (!Number.isNaN(a[1]) && !Number.isNaN(b[1])) {
      sDiffs.push(a[1] - b[1]);
      sWith.push(a[1]);
      sWithout.push(b[1]);
    }
  }
  const s = (xs) => [...xs].sort((x, y) => x - y);
  const fmt = (x) => Number(x.toFixed(2));
  const pct = (xs) => {
    const d = s(xs);
    return { p50: fmt(percentile(d, 50)), p95: fmt(percentile(d, 95)), p99: fmt(percentile(d, 99)) };
  };
  return {
    path,
    sql,
    pairs,
    seconds: Math.round((Date.now() - started) / 1000),
    // エッジの中で測った時間（合否はこちらで見る。手元とエッジの間の往復を含まない）。
    server: sDiffs.length === 0 ? null : { added_ms: pct(sDiffs), with_ms: pct(sWith), without_ms: pct(sWithout) },
    // 手元で測った往復（参考。インターネットのゆらぎを含む）。
    added_ms: pct(diffs),
    with_ms: pct(withT),
    without_ms: pct(withoutT),
  };
}

const results = [];
try {
  if (which === "1" || which === "both") results.push(await measure(1));
  if (which === "2" || which === "both") results.push(await measure(2));
} finally {
  stop = true;
  await Promise.allSettled(loaders);
}
const report = {
  base,
  label,
  at: new Date().toISOString(),
  load,
  load_stats: loadStats,
  network_retries: networkRetries,
  placement,
  cold_ms: {
    placement_first: placementFirstMs === null ? null : Number(placementFirstMs.toFixed(1)),
    placement_second: placementSecondMs === null ? null : Number(placementSecondMs.toFixed(1)),
    gate_first_probe: Number(gateFirstProbeMs.toFixed(1)),
    gate_second_probe: Number(gateSecondProbeMs.toFixed(1)),
  },
  results,
};
const text = JSON.stringify(report, null, 2);
if (out !== undefined) writeFileSync(out, `${text}\n`);
console.log(text);
