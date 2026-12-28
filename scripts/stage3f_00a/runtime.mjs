// Inspect the same cgroup and mounts as the disposable SQLite and DO run.
import { readFileSync, statfsSync, statSync, readdirSync, writeFileSync, unlinkSync } from "node:fs";
import { release } from "node:os";
import { createHash } from "node:crypto";
import assert from "node:assert/strict";

const env = process.env.LH_PLATFORM;
const profile = JSON.parse(readFileSync("profile.json", "utf8"));
const hash = path => createHash("sha256").update(readFileSync(path)).digest("hex");
const text = path => readFileSync(path, "utf8").trim();
const control = key => text("/sys/fs/cgroup/" + key);
const start = process.hrtime.bigint();
const runtime = {
  arch:process.arch, kernel:release(), node:process.version, node_sha256:hash(process.execPath),
  workerd_sha256:hash("node_modules/.pnpm/@cloudflare+workerd-linux-arm64@1.20261123.1/node_modules/@cloudflare/workerd-linux-arm64/bin/workerd"),
  esbuild_sha256:hash("node_modules/.pnpm/@esbuild+linux-arm64@0.28.2/node_modules/@esbuild/linux-arm64/bin/esbuild")
};
const {bundles, ...expected} = profile.runtime;
assert.deepEqual(runtime, expected);
function capacity(path, empty) {
  const fs = statfsSync(path);
  assert.equal(fs.type, 0x01021994); // tmpfs
  if (empty) {
    assert.deepEqual(readdirSync(path), []);
    assert.equal(fs.bavail, fs.blocks);
    const test = path + "/.write-test";
    writeFileSync(test, "scratch", {flag:"wx"});
    assert.equal(statSync(test).dev,statSync(path).dev);
    assert.equal(text(test),"scratch");
    unlinkSync(test);
    assert.equal(statfsSync(path).bavail, fs.blocks);
  }
  return fs.blocks * fs.bsize;
}
function inspect(phase) {
  const empty = phase === "enter";
  assert.notEqual(statSync("/data").dev, statSync("/spill").dev);
  assert.match(text("/proc/self/status"), /^VmRSS:\s+[1-9]\d* kB$/m);
  const limits = {
    cpu_max:control("cpu.max"), cpuset:control("cpuset.cpus.effective"),
    memory_bytes:Number(control("memory.max")), swap_bytes:Number(control("memory.swap.max")),
    pids:Number(control("pids.max")), data_bytes:capacity("/data",empty), spill_bytes:capacity("/spill",empty)
  };
  const {runner_slots, ...expectedLimits} = profile.limits[env];
  assert.deepEqual(limits,expectedLimits);
  assert.equal(runner_slots,1);
  console.log(JSON.stringify({phase,env,limits,runtime,utc_ms:Date.now()}));
}
assert.equal(process.env.TMPDIR,"/spill");
assert.equal(process.env.HOME,"/data");
inspect("enter");
await import("./probe.mjs");
assert.ok(process.hrtime.bigint() > start);
inspect("leave");
