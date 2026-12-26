#!/usr/bin/env node
// 3D-02 regression tests: allowlist packaging, tamper detection, Apache-2.0,
// Deploy button origin, guided CLI validation/dry-run/connectivity, native
// Compose reproduction, update/restore/resume/teardown guidance and docs links.
// No network, Docker, Cloudflare API or real service is used.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import {
  SCHEMA as PACKAGE_SCHEMA,
  ALLOWLIST_POLICY,
  DISTRIBUTION_STATUS,
  LICENSE_ID,
  MEASUREMENT_DOC_FILES,
  classifyPath,
  collectPackageFiles,
  buildPackage,
  verifyPackage,
  verifyDirectory,
  parseImagePins,
  requiredFiles,
  neutralizeMarkdownLinks,
  findBrokenMarkdownLinks,
  validateStaticGuideTemplate,
} from "./stage3d-package.mjs";
import {
  GUIDE_SCHEMA,
  LIFECYCLE_SCHEMA,
  GuideUsageError,
  validateSiteConfig,
  inspectCloudflareRepo,
  buildCloudflareGuide,
  probeConnectivity,
  inspectNativeCompose,
  inspectNativeInstance,
  buildNativeGuide,
  lifecycleGuide,
} from "./stage3d-package-guide.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const PACKAGE_SCRIPT = join(ROOT, "scripts/stage3d-package.mjs");
const GUIDE_SCRIPT = join(ROOT, "scripts/stage3d-package-guide.mjs");

function write(path, content, mode = 0o644) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, content, { mode });
  chmodSync(path, mode);
}

function runNode(script, args) {
  return spawnSync(process.execPath, [script, ...args], {
    cwd: ROOT,
    encoding: "utf8",
    env: { ...process.env, NODE_NO_WARNINGS: "1" },
  });
}

function makePackageFixture() {
  const root = mkdtempSync(join(tmpdir(), "lh3d-fixture-"));
  const license = readFileSync(join(ROOT, "LICENSE"), "utf8");
  write(join(root, "LICENSE"), license);
  write(join(root, "README.md"), "# ShirokumaLH\n\nApache-2.0\n\n未リリース・本番未公開です。\n");
  write(join(root, "package.json"), JSON.stringify({
    name: "shirokumalh", private: true, license: "Apache-2.0", packageManager: "pnpm@12.23.0",
  }, null, 2) + "\n");
  write(join(root, "pnpm-lock.yaml"), "lockfileVersion: '9.0'\n");
  write(join(root, "Cargo.toml"), "[workspace]\nmembers = []\n");
  write(join(root, "Cargo.lock"), "# locked\n");
  for (const rel of [
    "scripts/stage3d-package.mjs",
    "scripts/stage3d-package-guide.mjs",
    "docs/ops/stage3d-package.md",
    "docs/ops/stage3d-onboarding.md",
    "docs/ops/stage3d-update-restore.md",
    "deploy/cloudflare/README.md",
    "deploy/cloudflare/config.mjs",
    "deploy/cloudflare/example.json",
    "deploy/cloudflare/audit.json",
    "deploy/cloudflare/check.sh",
    "deploy/cloudflare/deploy-button.svg",
    "deploy/clear-auth.sql",
    "apps/edge/wrangler.jsonc",
    "apps/warehouse/wrangler.jsonc",
    "deploy/native/README.md",
    "deploy/native/stack.mjs",
    "deploy/native/snapshot.mjs",
    "deploy/native/reset.mjs",
    "deploy/native/build.sh",
    "deploy/native/Dockerfile",
    "deploy/native/setup-stack.sh",
    "deploy/native/setup-bucket.sh",
  ]) {
    write(join(root, rel), `placeholder ${rel}\n`);
  }
  const required = [...new Set([...requiredFiles("cloudflare"), ...requiredFiles("native")])];
  for (const rel of required) {
    if (!existsSync(join(root, rel))) write(join(root, rel), `placeholder ${rel}\n`);
  }
  for (const rel of [
    "deploy/cloudflare/template/wrangler.jsonc",
    "deploy/cloudflare/template/public/index.html",
  ]) {
    write(join(root, rel), readFileSync(join(ROOT, rel), "utf8"));
  }
  write(join(root, "samples/stage3d/README.md"), [
    "# stage3d samples",
    "",
    "[valid scenario](../../docs/ops/stage-3d-scenario.md)",
    "[valid measurement](../../docs/measurements/3c-live.md)",
    "[broken scenario](../../../docs/ops/stage-3d-scenario.md)",
    "",
  ].join("\n"));
  write(join(root, "docs/ops/stage-3d-scenario.md"), "# scenario\n\n[measurement](../measurements/3c-live.md)\n");
  write(join(root, "docs/measurements/3c-live.md"), "# 3c live\n");
  write(join(root, "deploy/native/stack.yaml"), [
    "services:",
    "  postgres:",
    "    image: postgres:17",
    "  audit:",
    "    image: ${LH_IMAGE:?}",
    "",
  ].join("\n"));
  write(join(root, "scripts/stage3d-package-extra.mjs"), "export const untracked = true;\n");
  write(join(root, "apps/edge/src/untracked-feature.ts"), "export const feature = 1;\n");
  write(join(root, "crates/core/src/untracked.rs"), "pub fn feature() {}\n");
  write(join(root, "native/flight/new.go"), "package main\n");
  write(join(root, "clients/python/shirokumalh/new.py"), "value = 1\n");
  write(join(root, "deploy/cloudflare/new-guide.mjs"), "export {};\n");
  write(join(root, "docs/ops/new-note.md"), "# note\n");
  write(join(root, "docs/plans/stage-3.md"), "# plan\n");
  // Secret-like and work-artifact files must never be included.
  write(join(root, ".env"), "SECRET=fixture\n");
  write(join(root, "apps/edge/.dev.vars"), "SECRET=fixture\n");
  write(join(root, "apps/edge/.env.local"), "SECRET=fixture\n");
  write(join(root, "deploy/cloudflare/site.json"), "{\"token\":\"fixture\"}\n");
  write(join(root, "deploy/cloudflare/private.json"), "{}\n");
  write(join(root, "deploy/native/s3.json"), "{}\n");
  write(join(root, "deploy/native/compose.yaml"), "# fixed development credentials\n");
  write(join(root, "deploy/native/up.sh"), "# dev only\n");
  write(join(root, "deploy/native/env.sh"), "# dev only\n");
  write(join(root, "deploy/native/setup-lakekeeper.sh"), "# dev only\n");
  write(join(root, "apps/web/dist/index.js"), "built\n");
  write(join(root, "apps/edge/node_modules/pkg/index.js"), "dep\n");
  write(join(root, "apps/warehouse/container/shirokuma-server"), "binary\n");
  write(join(root, "apps/edge/wasm/core.wasm"), "binary\n");
  write(join(root, "target/debug/out"), "binary\n");
  write(join(root, "docs/measurements/shot.png"), "png\n");
  write(join(root, "docs/measurements/local.md"), "# work artifact\n");
  write(join(root, "docs/measurements/3a-01.md"), "# not individually allowed\n");
  write(join(root, "docs/ui/mockups/mock.html"), "<html></html>\n");
  write(join(root, "samples/stage3d/v2/sample.json"), "{}\n");
  write(join(root, "samples/other/README.md"), "# other\n");
  write(join(root, "clients/adbc/target/out.rlib"), "binary\n");
  write(join(root, "clients/adbc/dist/wheel.whl"), "wheel\n");
  write(join(root, "scripts/secret.json"), "{}\n");
  write(join(root, "scripts/local.log"), "log\n");
  symlinkSync("stage3d-package.mjs", join(root, "scripts/link.mjs"));
  return root;
}

test("allowlist includes untracked implementation and rejects secrets/work artifacts", () => {
  const included = [
    "apps/edge/src/brand-new-feature.ts",
    "crates/core/src/new.rs",
    "clients/python/shirokumalh/new.py",
    "native/flight/new.go",
    "deploy/cloudflare/new-guide.mjs",
    "deploy/cloudflare/template/README.md",
    "deploy/clear-auth.sql",
    "docs/ops/stage3d-package.md",
    "docs/ops/stage-3d-scenario.md",
    "samples/stage3d/README.md",
    "samples/stage3d/v1/sample.json",
    "samples/stage3d/v1/expected.json",
    "docs/measurements/3c-live.md",
    "docs/measurements/stage-3a-exit.md",
    "scripts/stage3d-package-extra.mjs",
    "scripts/stage3d-scenario.mjs",
    "scripts/stage3d-scenario.test.mjs",
    "tests/contracts/new.test.ts",
    "tools/tpch/queries/q01.sql",
  ];
  for (const path of included) assert.equal(classifyPath(path).included, true, path);
  const rejected = [
    ".env",
    "apps/edge/.env.local",
    "apps/edge/.dev.vars",
    "apps/edge/test/server.pem",
    "apps/edge/test/key.key",
    "apps/edge/node_modules/x/index.js",
    "apps/web/dist/index.js",
    "apps/edge/wasm/core.wasm",
    "apps/warehouse/container/shirokuma-server",
    "target/release/shirokuma-server",
    "deploy/cloudflare/site.json",
    "deploy/cloudflare/warehouse.json",
    "deploy/cloudflare/edge.json",
    "deploy/cloudflare/private.json",
    "deploy/native/s3.json",
    "deploy/native/config.json",
    "deploy/native/compose.yaml",
    "deploy/native/up.sh",
    "deploy/native/env.sh",
    "deploy/native/setup-lakekeeper.sh",
    "docs/measurements/3a-01.md",
    "docs/measurements/stage-3d-start.md",
    "docs/measurements/local.md",
    "docs/measurements/shot.png",
    "docs/ui/mockups/mock.html",
    "samples/stage3d/other.json",
    "samples/other/README.md",
    "clients/adbc/target/out.rlib",
    "clients/adbc/dist/wheel.whl",
    "scripts/secret.json",
    "scripts/local.log",
    "docs/ops/shot.png",
    "backup.gcm",
    "file.tar.gz",
    "../outside.ts",
    "/absolute.ts",
  ];
  for (const path of rejected) assert.equal(classifyPath(path).included, false, path);
  assert.equal(classifyPath("apps/edge/src/../../.env").included, false);
  assert.equal(classifyPath("apps/edge/src/new.ts").reason, "apps");
  assert.equal(classifyPath("samples/stage3d/v1/sample.json").reason, "sample-exact-allowlist");
  assert.equal(ALLOWLIST_POLICY, "stage3d-allowlist/v1");
  assert.equal(MEASUREMENT_DOC_FILES.length, 14);
  assert.deepEqual(requiredFiles("cloudflare").includes("deploy/cloudflare/config.mjs"), true);
  assert.deepEqual(requiredFiles("native").includes("deploy/native/stack.yaml"), true);
  for (const env of ["cloudflare", "native"]) {
    for (const requiredPath of [
      "samples/stage3d/README.md",
      "samples/stage3d/v1/sample.json",
      "samples/stage3d/v1/expected.json",
      "docs/ops/stage-3d-scenario.md",
      "scripts/stage3d-scenario.mjs",
      "scripts/stage3d-scenario.test.mjs",
      "docs/measurements/3c-live.md",
    ]) assert.equal(requiredFiles(env).includes(requiredPath), true, env + ":" + requiredPath);
  }
  assert.equal(requiredFiles("cloudflare").includes("deploy/cloudflare/template/README.md"), true);
});

test("markdown link neutralization resolves valid links and de-links broken ones", () => {
  const files = new Set([
    "samples/stage3d/README.md",
    "docs/ops/stage-3d-scenario.md",
    "docs/measurements/3c-live.md",
  ]);
  const rel = "samples/stage3d/README.md";
  const source = [
    "[scenario](../../docs/ops/stage-3d-scenario.md)",
    "[measurement](../../docs/measurements/3c-live.md)",
    "[broken](../../../docs/ops/stage-3d-scenario.md)",
    "[external](https://deploy.workers.cloudflare.com/)",
    "[anchor](#section)",
  ].join("\n");
  const broken = findBrokenMarkdownLinks(rel, source, files);
  assert.deepEqual(broken.map((item) => item.target), ["../../../docs/ops/stage-3d-scenario.md"]);
  const sanitized = neutralizeMarkdownLinks(rel, source, files);
  assert.equal(sanitized.transformed.length, 1);
  assert.equal(sanitized.text.includes("[scenario](../../docs/ops/stage-3d-scenario.md)"), true);
  assert.equal(sanitized.text.includes("[measurement](../../docs/measurements/3c-live.md)"), true);
  assert.equal(sanitized.text.includes("[broken]"), false);
  assert.equal(sanitized.text.includes("broken（`../../../docs/ops/stage-3d-scenario.md`）"), true);
  assert.equal(sanitized.text.includes("[external](https://deploy.workers.cloudflare.com/)"), true);
  assert.deepEqual(findBrokenMarkdownLinks(rel, sanitized.text, files), []);
});

test("image pins require fixed tags and reject latest", () => {
  assert.deepEqual(
    parseImagePins("image: postgres:17\nimage: ${LH_IMAGE:?}\nimage: repo/catalog@sha256:" + "a".repeat(64)),
    ["${LH_IMAGE:?}", "postgres:17", "repo/catalog@sha256:" + "a".repeat(64)],
  );
  assert.throws(() => parseImagePins("image: postgres:latest\n"), /unpinned/);
  assert.throws(() => parseImagePins("image: postgres\n"), /unpinned/);
});

test("deterministic packages are generated outside the repo and verified for both environments", (t) => {
  const fixture = makePackageFixture();
  const outA = mkdtempSync(join(tmpdir(), "lh3d-out-a-"));
  const outB = mkdtempSync(join(tmpdir(), "lh3d-out-b-"));
  t.after(() => {
    for (const path of [fixture, outA, outB]) rmSync(path, { recursive: true, force: true });
  });
  assert.throws(
    () => buildPackage({ root: fixture, out: join(fixture, "out"), environment: "cloudflare" }),
    /outside the repository/,
  );
  assert.equal(existsSync(join(fixture, "out")), false);

  const first = buildPackage({ root: fixture, out: outA, environment: "all" });
  assert.equal(first.ok, true);
  assert.equal(first.version.startsWith("0.0.0-stage3d.nogit."), true);
  assert.equal(first.license, LICENSE_ID);
  assert.equal(first.distributionStatus, DISTRIBUTION_STATUS);
  assert.equal(first.outputs.length, 2);
  assert.deepEqual(first.outputs.map((item) => item.environment), ["cloudflare", "native"]);
  assert.equal(first.skipped.symlinks, 1);
  assert.equal(first.linkNeutralizations.some((item) => item.path === "samples/stage3d/README.md"), true);
  assert.equal(first.linkNeutralizations.some((item) =>
    item.path === "samples/stage3d/README.md" && item.targets.includes("../../../docs/ops/stage-3d-scenario.md")), true);

  const second = buildPackage({ root: fixture, out: outB, environment: "all" });
  assert.equal(second.version, first.version);
  for (const item of first.outputs) {
    const twin = second.outputs.find((entry) => entry.environment === item.environment);
    assert.equal(twin.sha256, item.sha256, "tarball must be reproducible");
    assert.deepEqual(readFileSync(twin.archive), readFileSync(item.archive));
    assert.equal(twin.size, item.size);
  }

  const directory = verifyDirectory({ dir: outA });
  assert.equal(directory.ok, true);
  assert.equal(directory.results.length, 2);
  for (const result of directory.results) {
    assert.equal(result.ok, true);
    assert.equal(result.manifest.schema, PACKAGE_SCHEMA);
    assert.equal(result.manifest.license, "Apache-2.0");
    assert.equal(result.manifest.distributionStatus, DISTRIBUTION_STATUS);
    assert.equal(result.manifest.route.standard, "cloudflare");
    assert.equal(result.manifest.route.standardRouteChanged, false);
    assert.equal(result.manifest.toolchain.packageManager, "pnpm@12.23.0");
    assert.deepEqual(result.manifest.toolchain.images, ["${LH_IMAGE:?}", "postgres:17"]);
    assert.equal(result.markdownFilesChecked > 0, true);
    assert.equal(result.manifest.packaging.linkNeutralization.some((item) => item.path === "samples/stage3d/README.md"), true);
    const paths = result.manifest.files.map((file) => file.path);
    for (const path of [
      "apps/edge/src/untracked-feature.ts",
      "crates/core/src/untracked.rs",
      "native/flight/new.go",
      "clients/python/shirokumalh/new.py",
      "deploy/cloudflare/new-guide.mjs",
      "scripts/stage3d-package-extra.mjs",
      "scripts/stage3d-scenario.mjs",
      "scripts/stage3d-scenario.test.mjs",
      "samples/stage3d/README.md",
      "samples/stage3d/v1/sample.json",
      "samples/stage3d/v1/expected.json",
      "docs/ops/stage-3d-scenario.md",
      "docs/measurements/3c-live.md",
      "deploy/cloudflare/template/README.md",
      "docs/ops/new-note.md",
      "LICENSE",
    ]) assert.equal(paths.includes(path), true, path);
    for (const path of [
      ".env", "apps/edge/.dev.vars", "apps/edge/.env.local", "deploy/cloudflare/site.json",
      "deploy/cloudflare/private.json", "deploy/native/s3.json", "deploy/native/compose.yaml",
      "deploy/native/up.sh", "deploy/native/env.sh", "deploy/native/setup-lakekeeper.sh",
      "apps/web/dist/index.js", "apps/edge/wasm/core.wasm", "apps/warehouse/container/shirokuma-server",
      "docs/measurements/local.md", "docs/measurements/3a-01.md", "docs/measurements/shot.png",
      "docs/ui/mockups/mock.html", "samples/stage3d/v2/sample.json", "samples/other/README.md",
      "clients/adbc/target/out.rlib", "scripts/secret.json", "scripts/local.log", "scripts/link.mjs",
    ]) assert.equal(paths.includes(path), false, path);
  }
  const sums = readFileSync(join(outA, "SHA256SUMS"), "utf8");
  assert.equal(sums.trim().split("\n").length, 4);
});

test("verification detects archive and manifest tampering and missing/forbidden paths", (t) => {
  const fixture = makePackageFixture();
  const out = mkdtempSync(join(tmpdir(), "lh3d-out-tamper-"));
  t.after(() => {
    for (const path of [fixture, out]) rmSync(path, { recursive: true, force: true });
  });
  const built = buildPackage({ root: fixture, out, environment: "cloudflare" });
  const archivePath = built.outputs[0].archive;
  const manifestPath = built.outputs[0].manifest;
  const originalArchive = readFileSync(archivePath);
  const originalManifest = readFileSync(manifestPath);

  const archiveTamper = Buffer.from(originalArchive);
  archiveTamper[200] ^= 0xff;
  writeFileSync(archivePath, archiveTamper);
  assert.equal(verifyPackage({ archivePath, manifestPath, checkSums: true }).ok, false);
  writeFileSync(archivePath, originalArchive);
  assert.equal(verifyPackage({ archivePath, manifestPath, checkSums: true }).ok, true);

  const manifest = JSON.parse(originalManifest.toString("utf8"));
  const changed = structuredClone(manifest);
  changed.files.push({ path: ".env", size: 1, mode: 0o644, sha256: "0".repeat(64) });
  changed.files.sort((a, b) => a.path.localeCompare(b.path, "en"));
  writeFileSync(manifestPath, JSON.stringify(changed));
  const forbidden = verifyPackage({ archivePath, manifestPath, checkSums: true });
  assert.equal(forbidden.ok, false);
  assert.equal(forbidden.errors.some((error) => error.includes("allowlist") || error.includes("don't")), true);

  const changedVersion = structuredClone(manifest);
  changedVersion.version = "0.0.0-stage3d.tampered.000000000000";
  writeFileSync(manifestPath, JSON.stringify(changedVersion));
  const badVersion = verifyPackage({ archivePath, manifestPath, checkSums: true });
  assert.equal(badVersion.ok, false);
  assert.equal(badVersion.errors.some((error) => error.includes("version")), true);
  writeFileSync(manifestPath, originalManifest);

  const sumsPath = join(out, "SHA256SUMS");
  const originalSums = readFileSync(sumsPath, "utf8");
  writeFileSync(sumsPath, originalSums.replace(/^[a-f0-9]{64}/m, "0".repeat(64)));
  assert.equal(verifyDirectory({ dir: out }).ok, false);
  writeFileSync(sumsPath, originalSums);
  assert.equal(verifyDirectory({ dir: out }).ok, true);
});

test("real repository package includes untracked implementation and excludes artifacts", (t) => {
  const out = mkdtempSync(join(tmpdir(), "lh3d-real-"));
  t.after(() => rmSync(out, { recursive: true, force: true }));
  const built = buildPackage({ root: ROOT, out, environment: "all" });
  assert.equal(built.ok, true);
  const verified = verifyDirectory({ dir: out });
  assert.equal(verified.ok, true);
  const nativeManifest = verified.results.find((item) => item.manifest.environment === "native").manifest;
  const cloudflareManifest = verified.results.find((item) => item.manifest.environment === "cloudflare").manifest;
  const manifest = nativeManifest;
  const paths = new Set(manifest.files.map((file) => file.path));
  for (const path of [
    "README.md", "LICENSE", "clients/python/shirokumalh/dbapi.py", "native/flight/server.go",
    "deploy/cloudflare/deploy-button.svg", "deploy/cloudflare/template/README.md",
    "deploy/cloudflare/template/wrangler.jsonc", "deploy/cloudflare/template/public/index.html",
    "docs/ops/stage3d-package.md", "docs/ops/stage-3d-scenario.md",
    "samples/stage3d/README.md", "samples/stage3d/v1/sample.json", "samples/stage3d/v1/expected.json",
    "scripts/stage3d-scenario.mjs", "scripts/stage3d-scenario.test.mjs",
    "docs/measurements/3c-live.md", "deploy/native/stack.yaml", "apps/cli/src/pat.ts",
  ]) assert.equal(paths.has(path), true, path);
  for (const path of [
    "deploy/native/s3.json", "deploy/native/compose.yaml", "deploy/native/env.sh",
    "deploy/native/up.sh", "deploy/native/setup-lakekeeper.sh",
    "docs/measurements/3a-01.md", "docs/measurements/stage-3d-start.md",
    "docs/measurements/stage-3d-exit.md",
    "docs/measurements/stage-3b-local/restore.json",
    "docs/ui/mockups/stage-3d.html",
    "apps/warehouse/container/shirokuma-server", "samples/stage3d/v2/sample.json",
  ]) assert.equal(paths.has(path), false, path);
  assert.equal(Array.isArray(manifest.packaging.linkNeutralization), true);
  assert.equal(cloudflareManifest.requiredFiles.includes("deploy/cloudflare/template/wrangler.jsonc"), true);
  assert.equal(cloudflareManifest.requiredFiles.includes("deploy/cloudflare/template/public/index.html"), true);
  assert.equal(manifest.license, "Apache-2.0");
  assert.equal(manifest.distributionStatus, "local-only-not-released");
});

test("Cloudflare static guide template is deployable standalone and has no secrets or external dependencies", () => {
  const wrangler = readFileSync(join(ROOT, "deploy/cloudflare/template/wrangler.jsonc"), "utf8");
  const parsed = JSON.parse(wrangler.replace(/^\s*\/\/.*$/gm, ""));
  assert.equal(typeof parsed.name, "string");
  assert.match(parsed.name, /^[a-z][a-z0-9-]+$/);
  assert.equal(parsed.assets.directory, "./public");
  assert.equal(parsed.workers_dev, true);
  for (const forbidden of ["main", "vars", "secrets", "d1_databases", "r2_buckets", "durable_objects", "services", "queues", "workflows"]) {
    assert.equal(forbidden in parsed, false, forbidden);
  }
  const html = readFileSync(join(ROOT, "deploy/cloudflare/template/public/index.html"), "utf8");
  for (const keyword of [
    "導入ガイド", "Deploy ボタン", "ガイドの HTML だけ", "本体", "配備しません",
    "費用", "利用枠", "ローカル", "public/index.html", "設定確認", "OIDC", "Basin Catalog",
    "Pipelines", "ステージ", "疎通", "撤去", "docs/ops/stage3d-onboarding.md",
    "docs/ops/stage3d-update-restore.md", "docs/ops/cloudflare-cost-guard.md",
  ]) assert.equal(html.includes(keyword), true, keyword);
  assert.equal(/<(?:script|form|input|img|iframe|object|embed)\b/i.test(html), false);
  assert.equal(/<link\b/i.test(html), false);
  assert.equal(/@import|url\s*\(/i.test(html), false);
  assert.equal(/\bsrc\s*=/i.test(html), false);
  const originPrefix = "https://github.com/TommyKammy/ShirokumaLH/blob/main/";
  for (const match of html.matchAll(/href\s*=\s*"([^"]+)"/gi)) {
    assert.equal(match[1].startsWith(originPrefix), true, match[1]);
    assert.equal(existsSync(join(ROOT, match[1].slice(originPrefix.length))), true, match[1]);
  }
  assert.equal(/example\.com|workers\.dev/i.test(html), false);

  const files = new Map();
  for (const rel of [
    "deploy/cloudflare/template/wrangler.jsonc",
    "deploy/cloudflare/template/public/index.html",
  ]) files.set(rel, { data: readFileSync(join(ROOT, rel)) });
  assert.deepEqual(validateStaticGuideTemplate(files), []);
  const badHtml = new Map(files);
  badHtml.set("deploy/cloudflare/template/public/index.html", {
    data: Buffer.from(html + '<script src="https://example.org/x.js"></script>'),
  });
  assert.equal(validateStaticGuideTemplate(badHtml).some((message) => message.includes("HTML")), true);
  const badWrangler = new Map(files);
  badWrangler.set("deploy/cloudflare/template/wrangler.jsonc", {
    data: Buffer.from(JSON.stringify({ name: "guide", compatibility_date: "2026-11-01", assets: { directory: "./public" }, vars: { TOKEN: "x" } })),
  });
  assert.equal(validateStaticGuideTemplate(badWrangler).some((message) => message.includes("must not declare vars")), true);
});

test("Cloudflare config validation rejects secrets and malformed identifiers", () => {
  const example = JSON.parse(readFileSync(join(ROOT, "deploy/cloudflare/example.json"), "utf8"));
  const valid = validateSiteConfig(example);
  assert.equal(valid.ok, true);
  assert.equal(valid.reservedExampleHost, true);
  assert.equal(valid.warnings.length >= 2, true);

  const withSecret = { ...example, token: "not-allowed" };
  const secretResult = validateSiteConfig(withSecret);
  assert.equal(secretResult.ok, false);
  assert.equal(secretResult.errors.some((error) => error.code === "unexpected_field" && error.field === "token"), true);
  assert.equal(JSON.stringify(secretResult).includes("not-allowed"), false);

  for (const [field, value] of [
    ["origin", "http://lake.example.org"],
    ["origin", "https://lake.example.org/path"],
    ["origin", "https://user:pass@lake.example.org"],
    ["issuer", "http://login.example.org"],
    ["prefix", "Bad_Prefix"],
    ["databaseId", "not-a-uuid"],
    ["streamId", "abc"],
    ["auditNamespace", "audit_short"],
    ["clientId", "has space"],
    ["origin", " https://lake.example.org"],
  ]) {
    const result = validateSiteConfig({ ...example, [field]: value });
    assert.equal(result.ok, false, field + "=" + value);
  }
  const missing = { ...example };
  delete missing.prefix;
  assert.equal(validateSiteConfig(missing).errors.some((error) => error.code === "missing_field"), true);
  assert.equal(validateSiteConfig(null).ok, false);
});

test("Cloudflare guided CLI is dry-run by default and covers all requested steps", async () => {
  const repoCheck = inspectCloudflareRepo(ROOT);
  assert.equal(repoCheck.ok, true);
  const result = await buildCloudflareGuide({
    root: ROOT,
    configPath: join(ROOT, "deploy/cloudflare/example.json"),
    step: "all",
  });
  assert.equal(result.ok, true);
  assert.equal(result.schema, GUIDE_SCHEMA);
  assert.equal(result.mode, "local-dry-run");
  assert.equal(result.executed.network, false);
  assert.equal(result.executed.serviceChanges, false);
  assert.deepEqual(result.steps.map((step) => step.id), [
    "validate", "oidc", "basin", "pipelines", "stage", "deploy", "connectivity", "teardown",
  ]);
  const text = JSON.stringify(result);
  for (const keyword of [
    "OIDC", "Basin", "Pipelines", "ステージ", "疎通", "撤去", "ADR-0001", "21列",
    "ACCOUNT_MAINTENANCE_FROZEN", "共有",
  ]) {
    assert.equal(text.includes(keyword), true, keyword);
  }
  assert.equal(result.connectivity, null);

  const cli = runNode(GUIDE_SCRIPT, ["cloudflare", "--config", "deploy/cloudflare/example.json"]);
  assert.equal(cli.status, 0);
  assert.equal(cli.stderr, "");
  for (const keyword of ["ローカル dry-run", "OIDC", "Basin", "Pipelines", "ステージ", "疎通", "撤去"]) {
    assert.equal(cli.stdout.includes(keyword), true, keyword);
  }
  const jsonCli = runNode(GUIDE_SCRIPT, ["cloudflare", "--config", "deploy/cloudflare/example.json", "--json"]);
  assert.equal(jsonCli.status, 0);
  const parsed = JSON.parse(jsonCli.stdout);
  assert.equal(parsed.mode, "local-dry-run");
  assert.equal(parsed.executed.network, false);
});

test("Cloudflare live connectivity is opt-in, blocks example hosts and sends no credentials", async () => {
  await assert.rejects(
    () => buildCloudflareGuide({ root: ROOT, configPath: join(ROOT, "deploy/cloudflare/example.json"), step: "all", live: true }),
    GuideUsageError,
  );
  const liveExample = await buildCloudflareGuide({
    root: ROOT,
    configPath: join(ROOT, "deploy/cloudflare/example.json"),
    step: "connectivity",
    live: true,
  });
  assert.equal(liveExample.ok, false);
  assert.equal(liveExample.executed.network, false);
  assert.equal(liveExample.errors.some((error) => error.code === "reserved_example_host"), true);

  const calls = [];
  const fakeFetch = async (url, options) => {
    calls.push({ url, options });
    if (url === "https://lake.example.org/healthz") return { status: 200, text: async () => "ok" };
    if (url === "https://login.example.org/.well-known/openid-configuration") {
      return { status: 200, text: async () => JSON.stringify({ issuer: "https://login.example.org" }) };
    }
    throw new Error("unexpected url");
  };
  const probes = await probeConnectivity({
    origin: "https://lake.example.org",
    issuer: "https://login.example.org",
    fetchImpl: fakeFetch,
  });
  assert.equal(probes.ok, true);
  assert.equal(probes.targets.length, 2);
  assert.equal(calls.length, 2);
  for (const call of calls) {
    assert.equal(call.options.method, "GET");
    assert.equal(call.options.redirect, "manual");
    assert.equal(call.options.body, undefined);
    assert.equal(Object.keys(call.options.headers).some((key) => key.toLowerCase() === "authorization"), false);
    assert.ok(call.options.signal);
  }

  const protectedEdge = await probeConnectivity({
    origin: "https://lake.example.org",
    issuer: "https://login.example.org",
    fetchImpl: async (url) => {
      if (url.endsWith("/healthz")) return { status: 302, text: async () => "" };
      return { status: 200, text: async () => JSON.stringify({ issuer: "https://login.example.org" }) };
    },
  });
  assert.equal(protectedEdge.ok, true);
  assert.equal(protectedEdge.targets[0].status, 302);

  const mismatch = await probeConnectivity({
    origin: "https://lake.example.org",
    issuer: "https://login.example.org",
    fetchImpl: async (url) => {
      if (url.endsWith("/healthz")) return { status: 200, text: async () => "ok" };
      return { status: 200, text: async () => JSON.stringify({ issuer: "https://other.example.org" }) };
    },
  });
  assert.equal(mismatch.ok, false);
  assert.equal(mismatch.targets[1].ok, false);

  const failing = await probeConnectivity({
    origin: "https://lake.example.org",
    issuer: "https://login.example.org",
    fetchImpl: async () => { throw new Error("offline"); },
  });
  assert.equal(failing.ok, false);
  assert.equal(failing.targets.every((target) => target.status === null), true);
});

test("Cloudflare CLI rejects a config containing a secret without echoing its value", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "lh3d-config-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const config = JSON.parse(readFileSync(join(ROOT, "deploy/cloudflare/example.json"), "utf8"));
  config.apiToken = "super-secret-fixture-value";
  const path = join(dir, "site.json");
  writeFileSync(path, JSON.stringify(config));
  const cli = runNode(GUIDE_SCRIPT, ["cloudflare", "--config", path, "--step", "validate"]);
  assert.equal(cli.status, 1);
  assert.equal(cli.stdout.includes("super-secret-fixture-value"), false);
  assert.equal(cli.stderr.includes("super-secret-fixture-value"), false);
  const jsonCli = runNode(GUIDE_SCRIPT, ["cloudflare", "--config", path, "--step", "validate", "--json"]);
  assert.equal(jsonCli.status, 1);
  assert.equal(jsonCli.stdout.includes("super-secret-fixture-value"), false);
  assert.equal(JSON.parse(jsonCli.stdout).errors.some((error) => error.code === "unexpected_field"), true);
});

function nativeFixture(mutator) {
  const root = mkdtempSync(join(tmpdir(), "lh3d-native-"));
  const stack = readFileSync(join(ROOT, "deploy/native/stack.yaml"), "utf8");
  write(join(root, "deploy/native/stack.yaml"), mutator ? mutator(stack) : stack);
  for (const file of ["stack.mjs", "snapshot.mjs", "reset.mjs", "build.sh", "Dockerfile", "setup-stack.sh", "setup-bucket.sh"]) {
    copyFileSync(join(ROOT, "deploy/native", file), (() => {
      mkdirSync(join(root, "deploy/native"), { recursive: true });
      return join(root, "deploy/native", file);
    })());
  }
  return root;
}

test("Native Compose inspection reproduces required settings and rejects unsafe changes", (t) => {
  const complete = inspectNativeCompose(ROOT);
  assert.equal(complete.ok, true);
  assert.deepEqual(complete.services, ["postgres", "seaweedfs", "create-bucket", "migrate", "lakekeeper", "setup", "audit", "edge"]);
  assert.equal(complete.loopbackPort, true);
  assert.deepEqual(complete.requiredVars, [
    "BETTER_AUTH_SECRET", "FIRST_ADMIN_SUBJECT", "LH_ACCESS", "LH_HOME", "LH_IMAGE", "LH_KEY",
    "LH_PG", "LH_PORT", "LH_SECRET", "OIDC_CLIENT_ID", "OIDC_ISSUER", "PUBLIC_URL",
  ]);
  for (const image of ["postgres:17", "chrislusf/seaweedfs:4.55", "quay.io/lakekeeper/catalog:v0.15.1", "curlimages/curl:8.16.0"]) {
    assert.equal(complete.images.includes(image), true, image);
  }

  const badPort = nativeFixture((text) => text.replace("127.0.0.1:${LH_PORT:?}:8798", "${LH_PORT:?}:8798"));
  t.after(() => rmSync(badPort, { recursive: true, force: true }));
  assert.equal(inspectNativeCompose(badPort).ok, false);
  assert.equal(inspectNativeCompose(badPort).errors.some((error) => error.includes("127.0.0.1")), true);

  const missingVar = nativeFixture((text) => text.replace("${OIDC_ISSUER:?}", ""));
  t.after(() => rmSync(missingVar, { recursive: true, force: true }));
  assert.equal(inspectNativeCompose(missingVar).errors.some((error) => error.includes("OIDC_ISSUER")), true);

  const latest = nativeFixture((text) => text.replace("postgres:17", "postgres:latest"));
  t.after(() => rmSync(latest, { recursive: true, force: true }));
  assert.equal(inspectNativeCompose(latest).errors.some((error) => error.includes("unpinned")), true);

  const socket = nativeFixture((text) => `${text}\n    volumes: [\"/var/run/docker.sock:/var/run/docker.sock\"]\n`);
  t.after(() => rmSync(socket, { recursive: true, force: true }));
  assert.equal(inspectNativeCompose(socket).errors.some((error) => error.includes("Docker ソケット")), true);

  const fixedCreds = nativeFixture((text) => `${text}\n      SHIROKUMA_S3_ACCESS_KEY_ID: shirokuma-dev\n`);
  t.after(() => rmSync(fixedCreds, { recursive: true, force: true }));
  assert.equal(inspectNativeCompose(fixedCreds).errors.some((error) => error.includes("固定資格情報")), true);
});

test("Native instance permission checks do not read config.json contents", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "lh3d-instance-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  chmodSync(dir, 0o700);
  write(join(dir, "config.json"), JSON.stringify({ sentinel: "not-read-by-guide" }), 0o600);
  write(join(dir, "project"), "lh-" + "a".repeat(20), 0o600);
  write(join(dir, "s3.json"), "{}", 0o600);
  const ok = inspectNativeInstance(dir);
  assert.equal(ok.ok, true);
  assert.equal(JSON.stringify(ok).includes("not-read-by-guide"), false);

  chmodSync(join(dir, "config.json"), 0o644);
  assert.equal(inspectNativeInstance(dir).errors.some((error) => error.includes("0600")), true);
  chmodSync(join(dir, "config.json"), 0o600);
  chmodSync(dir, 0o755);
  assert.equal(inspectNativeInstance(dir).errors.some((error) => error.includes("0700")), true);

  const guide = buildNativeGuide({ root: ROOT, step: "compose" });
  assert.equal(guide.ok, true);
  assert.equal(guide.mode, "local-dry-run");
  assert.equal(guide.executed.network, false);
  assert.equal(guide.compose.loopbackPort, true);
  const guideText = JSON.stringify(guide);
  for (const keyword of ["stack.mjs init", "stack.mjs up", "stack.mjs restore", "127.0.0.1:${LH_PORT:?}:8798", "LH_IMAGE", "ADR-0001"]) {
    assert.equal(guideText.includes(keyword), true, keyword);
  }
  const cli = runNode(GUIDE_SCRIPT, ["native", "--step", "compose", "--json"]);
  assert.equal(cli.status, 0);
  assert.equal(JSON.parse(cli.stdout).ok, true);
});

test("lifecycle guides cover update, restore, post-resume reconciliation and safe teardown", () => {
  for (const environment of ["cloudflare", "native"]) {
    const resume = lifecycleGuide(environment, "resume");
    assert.equal(resume.schema, LIFECYCLE_SCHEMA);
    assert.equal(resume.executed.network, false);
    assert.equal(resume.executed.serviceChanges, false);
    const resumeText = JSON.stringify(resume);
    for (const keyword of ["単純に戻す", "差分", "SHOW OPERATIONS", "ALTER OPERATION", "Iceberg", "監査", "正本", "未決着"]) {
      assert.equal(resumeText.includes(keyword), true, environment + ":" + keyword);
    }
    const update = JSON.stringify(lifecycleGuide(environment, "update"));
    for (const keyword of ["版", "verify", "バックアップ", "SHOW OPERATIONS", "旧版"]) {
      assert.equal(update.includes(keyword), true, environment + ":" + keyword);
    }
    const restore = JSON.stringify(lifecycleGuide(environment, "restore"));
    for (const keyword of ["空", "秘密", "セッション", "SHOW OPERATIONS", "ALTER OPERATION", "元環境"]) {
      assert.equal(restore.includes(keyword), true, environment + ":" + keyword);
    }
    const teardown = JSON.stringify(lifecycleGuide(environment, "teardown"));
    for (const keyword of ["共有", "専用", "0台", "未決着", "請求", "鍵"]) {
      assert.equal(teardown.includes(keyword), true, environment + ":" + keyword);
    }
  }
  const cloudflareUpdate = JSON.stringify(lifecycleGuide("cloudflare", "update"));
  for (const keyword of ["D1", "MaintenanceDO", "MaintenanceEntrypoint", "SHIROKUMA_GC_INTERNAL"]) {
    assert.equal(cloudflareUpdate.includes(keyword), true, keyword);
  }
  const cloudflareRestore = JSON.stringify(lifecycleGuide("cloudflare", "restore"));
  for (const keyword of ["ACCOUNT_RESTORE_ID", "clear-auth.sql", "結果", "UUID"]) {
    assert.equal(cloudflareRestore.includes(keyword), true, keyword);
  }
  const cloudflareTeardown = JSON.stringify(lifecycleGuide("cloudflare", "teardown"));
  for (const keyword of ["multipart", "Basin Catalog", "Pipelines", "D1"]) {
    assert.equal(cloudflareTeardown.includes(keyword), true, keyword);
  }
  const nativeRestore = JSON.stringify(lifecycleGuide("native", "restore"));
  for (const keyword of ["stack.mjs restore", "RESTORING", "SQLite"]) {
    assert.equal(nativeRestore.includes(keyword), true, keyword);
  }
  const nativeTeardown = JSON.stringify(lifecycleGuide("native", "teardown"));
  for (const keyword of ["docker prune", "ラベル", "stack.mjs stop"]) {
    assert.equal(nativeTeardown.includes(keyword), true, keyword);
  }
  const cli = runNode(GUIDE_SCRIPT, ["lifecycle", "--env", "cloudflare", "--phase", "teardown"]);
  assert.equal(cli.status, 0);
  assert.equal(cli.stdout.includes("共有"), true);
  assert.equal(cli.stdout.includes("専用"), true);
  assert.throws(() => lifecycleGuide("other", "update"), GuideUsageError);
});

function localLinks(markdown) {
  const links = [];
  const pattern = /\[[^\]]*\]\(([^)]+)\)/g;
  for (const match of markdown.matchAll(pattern)) {
    let target = match[1].trim();
    if (target.startsWith("<") && target.endsWith(">")) target = target.slice(1, -1);
    if (/^(?:https?:|mailto:|#)/.test(target)) continue;
    target = target.split("#")[0];
    if (!target) continue;
    links.push(target);
  }
  return links;
}

test("README, Deploy button, operations docs and relative links are consistent", () => {
  const docs = [
    "README.md",
    "deploy/cloudflare/README.md",
    "deploy/cloudflare/template/README.md",
    "deploy/native/README.md",
    "docs/ops/stage3d-package.md",
    "docs/ops/stage3d-onboarding.md",
    "docs/ops/stage3d-update-restore.md",
    "docs/ops/stage-3d-scenario.md",
  ];
  for (const rel of docs) assert.equal(existsSync(join(ROOT, rel)), true, rel);
  for (const rel of [
    "samples/stage3d/README.md",
    "samples/stage3d/v1/sample.json",
    "samples/stage3d/v1/expected.json",
  ]) assert.equal(existsSync(join(ROOT, rel)), true, rel);
  const readme = readFileSync(join(ROOT, "README.md"), "utf8");
  assert.equal(readme.includes("Apache-2.0"), true);
  assert.equal(readme.includes("未公開"), true);
  assert.equal(readme.includes("stage-3d-exit.md"), true);
  assert.equal(readme.includes("origin の公開状態は未確認"), true);
  assert.equal(
    readme.includes("[![Deploy to Cloudflare](deploy/cloudflare/deploy-button.svg)](https://deploy.workers.cloudflare.com/?url=https://github.com/TommyKammy/ShirokumaLH/tree/main/deploy/cloudflare/template)"),
    true,
  );
  for (const link of [
    "docs/ops/stage-3d-scenario.md",
    "samples/stage3d/README.md",
    "deploy/cloudflare/template/README.md",
  ]) assert.equal(readme.includes("(" + link + ")"), true, link);
  const svg = readFileSync(join(ROOT, "deploy/cloudflare/deploy-button.svg"), "utf8");
  assert.equal(svg.includes("Deploy to Cloudflare"), true);
  assert.equal(svg.startsWith("<svg"), true);

  const cloudflareReadme = readFileSync(join(ROOT, "deploy/cloudflare/README.md"), "utf8");
  const nativeReadme = readFileSync(join(ROOT, "deploy/native/README.md"), "utf8");
  for (const content of [cloudflareReadme, nativeReadme]) {
    assert.equal(content.includes("stage3d-package-guide.mjs"), true);
    assert.equal(content.includes("stage3d-package.mjs"), true);
    assert.equal(content.includes("ADR-0001"), true);
    assert.equal(content.includes("未公開"), true);
  }
  assert.equal(cloudflareReadme.includes("/tree/main/deploy/cloudflare/template"), true);
  assert.equal(cloudflareReadme.includes("template/README.md"), true);
  for (const content of [cloudflareReadme, nativeReadme]) {
    assert.equal(content.includes("stage3c-live.sh"), true);
    assert.equal(content.includes("元ソース"), true);
    assert.equal(content.includes("samples/stage3d"), true);
  }
  const templateReadme = readFileSync(join(ROOT, "deploy/cloudflare/template/README.md"), "utf8");
  for (const keyword of [
    "静的 Workers Assets", "wrangler.jsonc", "public/index.html", "ガイドの HTML だけ",
    "本体", "費用", "前提設定", "site.json", "D1", "R2", "Basin Catalog",
    "Pipelines", "OIDC", "Warehouse", "Edge", "公開状態は未確認", "実デプロイ",
    "ローカル", "stage-3d-exit.md",
  ]) assert.equal(templateReadme.includes(keyword), true, keyword);
  const packageDoc = readFileSync(join(ROOT, "docs/ops/stage3d-package.md"), "utf8");
  for (const keyword of [
    "許可リスト", "未追跡", "Apache-2.0", "stage-3d-scenario.md", "local-only-not-released",
    "SHA256SUMS", "docs/measurements", "14個", "個別許可", "template/README.md",
    "linkNeutralization", "非リンク化", "stage3c-live.sh", "元ソース", "samples/stage3d",
    "stage-3d-exit.md", "静的", "wrangler.jsonc", "public/index.html", "ガイドの HTML だけ",
    "費用",
  ]) assert.equal(packageDoc.includes(keyword), true, keyword);
  const onboarding = readFileSync(join(ROOT, "docs/ops/stage3d-onboarding.md"), "utf8");
  for (const keyword of [
    "Deploy", "Basin", "Pipelines", "OIDC", "ステージ", "疎通", "撤去", "Compose",
    "ローカル dry-run", "stage-3d-scenario.md", "template/README.md", "前提設定",
    "stage3c-live.sh", "元ソース", "samples/stage3d", "静的 Workers Assets",
    "wrangler.jsonc", "public/index.html", "ガイドの HTML だけ", "費用", "stage-3d-exit.md",
  ]) assert.equal(onboarding.includes(keyword), true, keyword);
  const updateRestore = readFileSync(join(ROOT, "docs/ops/stage3d-update-restore.md"), "utf8");
  for (const id of ["update", "restore", "resume-reconcile", "teardown"]) {
    assert.equal(updateRestore.includes(`<a id="${id}"></a>`), true, id);
  }
  for (const keyword of ["旧環境へ単純に戻さない", "SHOW OPERATIONS", "ALTER OPERATION", "ACCOUNT_RESTORE_ID", "clear-auth.sql", "stack.mjs restore", "multipart", "docker prune", "未公開", "stage-3d-exit.md"]) {
    assert.equal(updateRestore.includes(keyword), true, keyword);
  }
  const allNewText = [readme, cloudflareReadme, nativeReadme, packageDoc, onboarding, updateRestore, templateReadme].join("\n");
  assert.equal(/(?:shirokumalh|shirokuma)[-a-z0-9]*\.workers\.dev/i.test(allNewText), false);
  const docsWithoutExistingPlaceholders = [readme, packageDoc, onboarding, updateRestore, templateReadme].join("\n");
  assert.equal(/lake\.example\.org|login\.example\.org|example\.com/.test(docsWithoutExistingPlaceholders), false);
  const wordingFiles = [readme, cloudflareReadme, nativeReadme, packageDoc, onboarding, updateRestore, templateReadme].join("\n");
  for (const forbidden of ["別担当", "監督者", "本番未実施", "進行中", "まだ完了していません", "3D-01", "3D-04"]) {
    assert.equal(wordingFiles.includes(forbidden), false, forbidden);
  }
  for (const rel of docs) {
    const file = join(ROOT, rel);
    for (const target of localLinks(readFileSync(file, "utf8"))) {
      const resolved = resolve(dirname(file), target);
      assert.equal(existsSync(resolved), true, `${rel}: broken link ${target}`);
    }
  }
});

test("CLI scripts execute when invoked through a symlinked distribution path", (t) => {
  const temp = mkdtempSync(join(tmpdir(), "lh3d-symlink-"));
  const linkedRoot = join(temp, "linked");
  t.after(() => rmSync(temp, { recursive: true, force: true }));
  symlinkSync(ROOT, linkedRoot, process.platform === "win32" ? "junction" : "dir");

  const linkedPackage = join(linkedRoot, "scripts", "stage3d-package.mjs");
  const linkedGuide = join(linkedRoot, "scripts", "stage3d-package-guide.mjs");
  const pkgHelp = spawnSync(process.execPath, [linkedPackage, "--help"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(pkgHelp.status, 0, pkgHelp.stderr);
  assert.match(pkgHelp.stdout, /Usage:/);
  assert.equal(pkgHelp.stdout.trim() === "", false);

  const pkgError = spawnSync(process.execPath, [linkedPackage, "verify"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(pkgError.status, 1, pkgError.stderr);
  assert.match(pkgError.stderr, /verify requires/);

  const guideDryRun = spawnSync(
    process.execPath,
    [linkedGuide, "cloudflare", "--config", "deploy/cloudflare/example.json", "--step", "validate", "--json"],
    { cwd: ROOT, encoding: "utf8" },
  );
  assert.equal(guideDryRun.status, 0, guideDryRun.stderr);
  const guideJson = JSON.parse(guideDryRun.stdout);
  assert.equal(guideJson.mode, "local-dry-run");
  assert.equal(guideJson.executed.network, false);

  const guideUsage = spawnSync(process.execPath, [linkedGuide, "unknown-command"], { cwd: ROOT, encoding: "utf8" });
  assert.equal(guideUsage.status, 2, guideUsage.stderr);
  assert.match(guideUsage.stderr, /unknown command/);
});

test("CLI help and usage exit codes are explicit", () => {
  const helpPackage = runNode(PACKAGE_SCRIPT, ["--help"]);
  assert.equal(helpPackage.status, 0);
  assert.equal(helpPackage.stdout.includes("--out"), true);
  const helpGuide = runNode(GUIDE_SCRIPT, ["--help"]);
  assert.equal(helpGuide.status, 0);
  assert.equal(helpGuide.stdout.includes("--step connectivity --live"), true);
  const noArgs = runNode(GUIDE_SCRIPT, []);
  assert.equal(noArgs.status, 2);
  const badArg = runNode(GUIDE_SCRIPT, ["cloudflare", "--config", "deploy/cloudflare/example.json", "--unknown"]);
  assert.equal(badArg.status, 2);
  const badVerify = runNode(PACKAGE_SCRIPT, ["verify"]);
  assert.equal(badVerify.status, 1);
});
