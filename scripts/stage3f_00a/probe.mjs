// Disposable, component-level rehearsal only. Run via rehearse.py in a git export.
import { createRequire } from "node:module";
import { DatabaseSync } from "node:sqlite";
import { createHash } from "node:crypto";
import { readFileSync, realpathSync, mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import assert from "node:assert/strict";

const root = process.cwd();
const edge = join(root, "apps/edge");
const requireEdge = createRequire(join(edge, "package.json"));
const { build } = requireEdge("esbuild");
const requireWrangler = createRequire(realpathSync(join(edge, "node_modules/wrangler/package.json")));
const { Miniflare, convertV4MiniflareOptions } = requireWrangler("miniflare");
const wasm = readFileSync(join(edge, "wasm/core.wasm"));
const scratch = mkdtempSync(join(process.env.LH_PLATFORM ? "/data" : tmpdir(), "lh00a-probe-"));
const digest = bytes => createHash("sha256").update(bytes).digest("hex");
const common = `
  import { AccountService } from "./src/account/service";
  import { CheckpointLog } from "./src/account/checkpoint";
  import { migrateAccount } from "./src/account/schema";

  export async function exercise(sql, core, seed) {
    migrateAccount(sql);
    const log = new CheckpointLog(sql);
    const read = () => {
      const [row] = sql("SELECT coalesce(min(version),0) AS first_v, coalesce(max(version),0) AS last_v, count(*) AS n, coalesce(sum(length(cast(entry AS BLOB))),0) AS bytes FROM authz_log");
      return [row.first_v,row.last_v,row.n,row.bytes];
    };
    const ticks = [read()];
    const start = () => new AccountService(core, log, {}, {
      account:"ACME", adminUser:"ADMIN", issuer:"https://issuer.invalid", setupCredential:false
    }, () => 1800000000000);
    const service = start();
    service.openSession("probe", "ADMIN");
    await service.execute("probe", "USE ROLE ACCOUNTADMIN");
    ticks.push(read());
    for (const stmt of ["CREATE DATABASE audit_db", "CREATE ROLE bulk_role",
      "GRANT USAGE ON DATABASE audit_db TO ROLE bulk_role",
      "REVOKE USAGE ON DATABASE audit_db FROM ROLE bulk_role"]) {
      await service.execute("probe", stmt);
      ticks.push(read());
    }
    const restarted = start();
    const replay = restarted.version();
    restarted.openSession("after", "ADMIN");
    await restarted.execute("after", "USE ROLE ACCOUNTADMIN");
    for (const stmt of ["SHOW ROLES", "SHOW GRANTS TO ROLE bulk_role"]) {
      const before = await service.execute("probe", stmt);
      const after = await restarted.execute("after", stmt);
      if (before.kind !== "rows" || after.kind !== "rows" ||
          JSON.stringify(before.rows.rows) !== JSON.stringify(after.rows.rows))
        throw Error("replay state mismatch");
      if (stmt === "SHOW ROLES" && !JSON.stringify(after.rows.rows).includes("BULK_ROLE"))
        throw Error("role missing");
      if (stmt !== "SHOW ROLES" && after.rows.rows.length !== 0)
        throw Error("revoked grant remains");
    }
    // Fixture-only relation for checking the independent reader, not a product table.
    sql("CREATE TABLE fixture (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL, kind TEXT NOT NULL)");
    for (let id = 1; id <= 12; id++) {
      const sign = id % 4 === 0 ? -1 : 1;
      const amount = sign * ((seed + id * 137) % 10000);
      sql("INSERT INTO fixture VALUES(?,?,?)", id, amount, sign < 0 ? "return" : "sale");
    }
    const rows = sql("SELECT id,amount,kind,typeof(id) AS ti,typeof(amount) AS ta,typeof(kind) AS tk FROM fixture ORDER BY id")
      .map(r => [r.id,r.amount,r.kind,r.ti,r.ta,r.tk]);
    return {ticks, replay, rows, storageEmpty: ticks[0][2] === 0};
  }
`;
const worker = `
  import { DurableObject } from "cloudflare:workers";
  import core from "./core.wasm";
  export class Probe extends DurableObject {
    async run(seed) {
      return exercise((q, ...args) => this.ctx.storage.sql.exec(q, ...args).toArray(), core, seed);
    }
  }
  export default { async fetch(request, env) {
    const seed = Number(new URL(request.url).pathname.slice(1));
    return Response.json(await env.PROBE.get(env.PROBE.idFromName("probe")).run(seed));
  }};
`;
async function bundle(name, suffix) {
  const path = join(scratch, name + ".mjs");
  await build({
    stdin: {contents: common + suffix, resolveDir: edge}, outfile: path,
    format: "esm", platform: name === "native" ? "node" : "browser",
    external: ["cloudflare:workers", "./core.wasm", "node:*"], bundle: true
  });
  return path;
}
async function native(path, seed) {
  const { exercise } = await import(pathToFileURL(path).href);
  const db = new DatabaseSync(join(scratch, "native.sqlite"));
  try {
    return await exercise((q, ...args) => db.prepare(q).all(...args), new WebAssembly.Module(wasm), seed);
  } finally {
    db.close();
  }
}
async function workers(path, seed) {
  const mf = new Miniflare(convertV4MiniflareOptions({
    host: "127.0.0.1", port: 0,
    modulesRoot: scratch,
    modules: [{type:"ESModule", path}, {type:"CompiledWasm", path:join(scratch, "core.wasm"), contents:wasm}],
    compatibilityDate: "2026-11-01", compatibilityFlags: ["nodejs_compat"],
    durableObjects: {PROBE:{className:"Probe", useSQLite:true}},
    durableObjectsPersist: join(scratch, "objects"),
    outboundService: () => { throw new Error("no external requests"); }
  }));
  try {
    const result = await mf.dispatchFetch("http://localhost/" + seed);
    assert.equal(result.status, 200);
    return await result.json();
  } finally {
    await mf.dispose();
  }
}
try {
  const seed = 810033;
  const node = await bundle("native", "");
  const cf = await bundle("worker", worker);
  const info = {seed, kind:"discard-only", bundles:[node,cf].map(p => digest(readFileSync(p)))};
  const prepared = JSON.stringify({phase:"before", bundles:info.bundles, wasm:digest(wasm)});
  if (process.env.LH_PLATFORM) {
    const spec = JSON.parse(readFileSync("profile.json", "utf8"));
    assert.deepEqual(info.bundles, spec.runtime.bundles);
    assert.equal(digest(wasm),spec.files["apps/edge/wasm/core.wasm"]);
  }
  process.stdout.write(prepared + "\n");
  // No raw log entries, credentials, approved manifests or formal metrics leave this process.
  for (const [name, run, path] of [["Native",native,node],["Workersローカル",workers,cf]]) {
    if (process.env.LH_PLATFORM && process.env.LH_PLATFORM !== name) continue;
    const {ticks, replay, rows, storageEmpty} = await run(path, seed);
    assert.equal(storageEmpty, true);
    assert.equal(ticks.length, 6);
    assert.deepEqual(ticks[0], [0,0,0,0]);
    for (let i=1;i<ticks.length;i++) {
      const [first,last,count,bytes] = ticks[i];
      assert.equal(first,1);
      assert.equal(last,count);
      assert.ok(Number.isSafeInteger(bytes) && bytes>ticks[i-1][3]);
      if (i>1) assert.equal(count,ticks[i-1][2]+1);
    }
    assert.equal(replay, ticks.at(-1)[1]);
    info[name] = {rows, changes: ticks.length-2, continuous:true, replayMatches:true};
  }
  process.stdout.write(JSON.stringify(info) + "\n");
} finally {
  rmSync(scratch,{recursive:true,force:true});
}
