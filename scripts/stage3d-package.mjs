#!/usr/bin/env node
// 3D-02: version-pinned local source bundles for the Cloudflare and native
// distribution routes. Generated artifacts stay outside this repository.
//
// The allowlist is intentionally path-based: it walks the working tree (not
// just `git ls-files`) so untracked implementation is included, while secrets,
// local environment files, generated outputs and work artifacts are rejected
// before their contents are read. No network or service calls are made.
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import {
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, join, posix, relative, resolve, sep } from "node:path";
import { gzipSync, gunzipSync } from "node:zlib";
import { fileURLToPath } from "node:url";

export const SCHEMA = "shirokumalh-stage3d-package/v1";
export const ALLOWLIST_POLICY = "stage3d-allowlist/v1";
export const ENVIRONMENTS = ["cloudflare", "native"];
export const DISTRIBUTION_STATUS = "local-only-not-released";
export const LICENSE_ID = "Apache-2.0";

const ROOT_FILES = new Set([
  "README.md",
  "LICENSE",
  "package.json",
  "pnpm-lock.yaml",
  "pnpm-workspace.yaml",
  "Cargo.toml",
  "Cargo.lock",
  "rust-toolchain.toml",
  "tsconfig.base.json",
  ".gitignore",
  ".cargo/config.toml",
]);

// 3D-03 distribution samples: individually allowlisted, never a broad samples/ tree.
const SAMPLE_FILES = new Set([
  "samples/stage3d/README.md",
  "samples/stage3d/v1/sample.json",
  "samples/stage3d/v1/expected.json",
]);

// Measurement prose linked from the major guides is allowed individually.
// Images, local evidence directories and all other measurement files stay out.
export const MEASUREMENT_DOC_FILES = Object.freeze([
  "docs/measurements/1a-11-exit.md",
  "docs/measurements/1a-11-restore.md",
  "docs/measurements/1b-02-gc.md",
  "docs/measurements/1b-03-clone.md",
  "docs/measurements/1b-04-stages.md",
  "docs/measurements/2-05-ingestion.md",
  "docs/measurements/3b-01.md",
  "docs/measurements/3b-04.md",
  "docs/measurements/3c-bi.md",
  "docs/measurements/3c-live.md",
  "docs/measurements/3c-mcp.md",
  "docs/measurements/stage-3a-exit.md",
  "docs/measurements/stage-3b-exit.md",
  "docs/measurements/stage-3c-exit.md",
]);
const MEASUREMENT_DOC_SET = new Set(MEASUREMENT_DOC_FILES);

const WALK_ROOTS = ["apps", "crates", "clients", "native", "deploy", "docs", "samples", "scripts", "tests", "tools", ".github", ".cargo"];

const DENIED_DIR_SEGMENTS = new Set([
  ".git",
  "node_modules",
  "target",
  "dist",
  "build",
  ".wrangler",
  ".pytest_cache",
  "__pycache__",
  ".venv",
  "venv",
  ".mypy_cache",
  ".ruff_cache",
  ".cache",
  ".turbo",
  ".next",
  "coverage",
  ".nyc_output",
  "wasm",
  ".claude",
  ".idea",
  ".vscode",
  "screenshots",
  "playwright-report",
  "test-results",
  "artifacts",
]);

const DENIED_EXTENSIONS = new Set([
  ".env",
  ".pem",
  ".key",
  ".p12",
  ".pfx",
  ".gcm",
  ".sqlite",
  ".sqlite3",
  ".sqlite-wal",
  ".sqlite-shm",
  ".db",
  ".db-wal",
  ".db-shm",
  ".log",
  ".tar",
  ".gz",
  ".tgz",
  ".zip",
  ".wasm",
  ".so",
  ".dylib",
  ".dll",
  ".exe",
  ".a",
  ".o",
  ".obj",
  ".class",
  ".pyc",
  ".pyo",
  ".pyd",
  ".map",
  ".tsbuildinfo",
  ".png",
  ".jpg",
  ".jpeg",
  ".gif",
  ".webp",
  ".bmp",
  ".ico",
  ".pdf",
  ".mp4",
  ".mov",
  ".webm",
  ".swp",
  ".swo",
  ".bak",
  ".orig",
  ".rej",
  ".tmp",
  ".temp",
  ".whl",
  ".egg",
  ".woff",
  ".woff2",
  ".ttf",
  ".otf",
]);

const DENIED_BASENAMES = new Set([
  ".DS_Store",
  "Thumbs.db",
  "s3.json",
  "config.json",
  "credentials.json",
  "secrets.json",
  "secret.json",
  "token.json",
  "tokens.json",
  "site.json",
  "warehouse.json",
  "edge.json",
  "basin.env",
  "wrangler.release.json",
  "wrangler.check.json",
  "wrangler.measure.jsonc",
  "wrangler.auth.jsonc",
]);

const DENIED_EXACT_PATHS = new Set([
  "deploy/native/compose.yaml",
  "deploy/native/env.sh",
  "deploy/native/up.sh",
  "deploy/native/s3.json",
  "deploy/native/setup-lakekeeper.sh",
]);

const DENIED_NAME_PATTERNS = [
  /^\.env(?:\.|$)/i,
  /^\.dev\.vars(?:\.|$)/i,
  /\.env$/i,
  /^\.dev\.vars/i,
  /^id_(?:rsa|dsa|ecdsa|ed25519)/i,
];

const COMMON_REQUIRED = [
  "README.md",
  "LICENSE",
  "package.json",
  "pnpm-lock.yaml",
  "Cargo.toml",
  "Cargo.lock",
  "scripts/stage3d-package.mjs",
  "scripts/stage3d-package-guide.mjs",
  "scripts/stage3d-scenario.mjs",
  "scripts/stage3d-scenario.test.mjs",
  "docs/ops/stage3d-package.md",
  "docs/ops/stage3d-onboarding.md",
  "docs/ops/stage3d-update-restore.md",
  "docs/ops/stage-3d-scenario.md",
  "samples/stage3d/README.md",
  "samples/stage3d/v1/sample.json",
  "samples/stage3d/v1/expected.json",
  ...MEASUREMENT_DOC_FILES,
];
const ENV_REQUIRED = {
  cloudflare: [
    "deploy/cloudflare/README.md",
    "deploy/cloudflare/template/README.md",
    "deploy/cloudflare/template/wrangler.jsonc",
    "deploy/cloudflare/template/public/index.html",
    "deploy/cloudflare/config.mjs",
    "deploy/cloudflare/example.json",
    "deploy/cloudflare/audit.json",
    "deploy/cloudflare/check.sh",
    "deploy/cloudflare/deploy-button.svg",
    "deploy/clear-auth.sql",
    "apps/edge/wrangler.jsonc",
    "apps/warehouse/wrangler.jsonc",
  ],
  native: [
    "deploy/native/README.md",
    "deploy/native/stack.yaml",
    "deploy/native/stack.mjs",
    "deploy/native/snapshot.mjs",
    "deploy/native/reset.mjs",
    "deploy/native/build.sh",
    "deploy/native/Dockerfile",
    "deploy/native/setup-stack.sh",
    "deploy/native/setup-bucket.sh",
  ],
};

const ALLOWED_EXTENSIONS = {
  apps: new Set([
    ".ts", ".tsx", ".mjs", ".js", ".cjs", ".json", ".jsonc", ".css", ".html",
    ".sql", ".sh", ".py", ".md", ".txt", ".yaml", ".yml",
  ]),
  crates: new Set([".rs", ".toml", ".sql", ".md", ".json", ".txt"]),
  clients: new Set([
    ".rs", ".toml", ".py", ".md", ".sh", ".mjs", ".js", ".ts", ".json",
    ".yaml", ".yml", ".txt", ".example",
  ]),
  native: new Set([".go", ".mod", ".sum", ".md", ".py", ".json", ".sh", ".txt", ".yaml"]),
  deployCloudflare: new Set([".md", ".mjs", ".js", ".sh", ".py", ".sql", ".svg", ".html"]),
  deployNative: new Set([".md", ".mjs", ".js", ".sh", ".py", ".yaml", ".yml", ".txt"]),
  docs: new Set([".md"]),
  scripts: new Set([".mjs", ".js", ".ts", ".mts", ".sh", ".py", ".sql", ".md"]),
  tests: new Set([".ts", ".mjs", ".js", ".py", ".sql", ".sh", ".md", ".json", ".yaml", ".yml", ".txt", ".toml"]),
  tools: new Set([".ts", ".mjs", ".js", ".py", ".sql", ".sh", ".md", ".json", ".yaml", ".yml", ".txt", ".toml"]),
  github: new Set([".yml", ".yaml"]),
};

function extensionOf(name) {
  const index = name.lastIndexOf(".");
  if (index <= 0) return "";
  return name.slice(index).toLowerCase();
}

function isDeniedName(name) {
  if (DENIED_BASENAMES.has(name)) return "denied-name";
  if (DENIED_NAME_PATTERNS.some((pattern) => pattern.test(name))) return "denied-secret-name";
  const ext = extensionOf(name);
  if (DENIED_EXTENSIONS.has(ext)) return "denied-extension:" + ext;
  if (/\.env$/i.test(name) || /\.env\./i.test(name)) return "denied-env-file";
  return null;
}

export function normalizeRelativePath(input) {
  if (typeof input !== "string" || input.length === 0) return null;
  if (input.includes("\\") || input.startsWith("/") || /^[A-Za-z]:/.test(input)) return null;
  const parts = input.split("/");
  if (parts.some((part) => part === "" || part === "." || part === "..")) return null;
  return parts.join("/");
}

export function classifyPath(input) {
  const rel = normalizeRelativePath(input);
  if (rel === null) return { included: false, reason: "invalid-path" };
  if (DENIED_EXACT_PATHS.has(rel)) return { included: false, reason: "denied-dev-only" };
  const segments = rel.split("/");
  for (const segment of segments) {
    if (DENIED_DIR_SEGMENTS.has(segment)) return { included: false, reason: "denied-segment:" + segment };
    if (segment.endsWith(".egg-info")) return { included: false, reason: "denied-segment:" + segment };
  }
  const name = segments[segments.length - 1];
  const deniedName = isDeniedName(name);
  if (deniedName) return { included: false, reason: deniedName };
  if (ROOT_FILES.has(rel)) return { included: true, reason: "root-allowlist" };
  if (SAMPLE_FILES.has(rel)) return { included: true, reason: "sample-exact-allowlist" };
  if (MEASUREMENT_DOC_SET.has(rel)) return { included: true, reason: "measurement-doc-exact-allowlist" };
  if (rel.startsWith("samples/")) return { included: false, reason: "not-in-samples-exact-allowlist" };
  if (rel.startsWith("deploy/")) {
    if (rel === "deploy/clear-auth.sql") return { included: true, reason: "deploy-common" };
    if (rel.startsWith("deploy/cloudflare/")) {
      if (rel === "deploy/cloudflare/example.json" || rel === "deploy/cloudflare/audit.json" ||
          rel === "deploy/cloudflare/template/wrangler.jsonc")
        return { included: true, reason: "deploy-cloudflare-exact-allowlist" };
      if (ALLOWED_EXTENSIONS.deployCloudflare.has(extensionOf(name)))
        return { included: true, reason: "deploy-cloudflare" };
      return { included: false, reason: "not-in-deploy-cloudflare-allowlist" };
    }
    if (rel.startsWith("deploy/native/")) {
      if (name === "Dockerfile" || name.startsWith("Dockerfile.") || ALLOWED_EXTENSIONS.deployNative.has(extensionOf(name)))
        return { included: true, reason: "deploy-native" };
      return { included: false, reason: "not-in-deploy-native-allowlist" };
    }
    return { included: false, reason: "deploy-not-allowlisted" };
  }
  if (rel.startsWith("docs/")) {
    if (/^docs\/(?:adr|plans|spec|ops)\//.test(rel) && ALLOWED_EXTENSIONS.docs.has(extensionOf(name)))
      return { included: true, reason: "docs" };
    return { included: false, reason: "docs-work-artifact-or-unsupported" };
  }
  if (rel.startsWith("apps/")) {
    if (ALLOWED_EXTENSIONS.apps.has(extensionOf(name)) || name === "_headers" || name === "Dockerfile" || name.startsWith("Dockerfile."))
      return { included: true, reason: "apps" };
    return { included: false, reason: "not-in-apps-allowlist" };
  }
  if (rel.startsWith("crates/")) {
    if (extensionOf(name) === ".rs" && segments.includes("tests") && segments.includes("support")) {
      // test support helpers are source too
    }
    if (ALLOWED_EXTENSIONS.crates.has(extensionOf(name))) return { included: true, reason: "crates" };
    return { included: false, reason: "not-in-crates-allowlist" };
  }
  if (rel.startsWith("clients/")) {
    if (name === "Cargo.lock" || name === "LICENSE" || ALLOWED_EXTENSIONS.clients.has(extensionOf(name)))
      return { included: true, reason: "clients" };
    return { included: false, reason: "not-in-clients-allowlist" };
  }
  if (rel.startsWith("native/")) {
    if (name === "LICENSE" || ALLOWED_EXTENSIONS.native.has(extensionOf(name)))
      return { included: true, reason: "native" };
    return { included: false, reason: "not-in-native-allowlist" };
  }
  if (rel.startsWith("scripts/")) {
    if (ALLOWED_EXTENSIONS.scripts.has(extensionOf(name))) return { included: true, reason: "scripts" };
    return { included: false, reason: "not-in-scripts-allowlist" };
  }
  if (rel.startsWith("tests/") || rel.startsWith("tools/")) {
    const key = rel.startsWith("tests/") ? "tests" : "tools";
    if (ALLOWED_EXTENSIONS[key].has(extensionOf(name))) return { included: true, reason: key };
    return { included: false, reason: "not-in-" + key + "-allowlist" };
  }
  if (rel.startsWith(".github/")) {
    if (ALLOWED_EXTENSIONS.github.has(extensionOf(name))) return { included: true, reason: "github" };
    return { included: false, reason: "not-in-github-allowlist" };
  }
  if (rel === ".cargo/config.toml") return { included: true, reason: "root-allowlist" };
  return { included: false, reason: "not-in-allowlist" };
}

function resolveMarkdownTarget(relPath, target, includedPaths) {
  const cleaned = target.trim().replace(/^<|>$/g, "");
  if (!cleaned || /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i.test(cleaned)) return { external: true };
  const targetPath = cleaned.split("#")[0];
  if (!targetPath) return { external: true };
  if (targetPath.startsWith("/")) return { external: false, resolved: null };
  const base = posix.dirname(relPath);
  const resolved = posix.normalize(posix.join(base === "." ? "" : base, targetPath));
  if (resolved === ".." || resolved.startsWith("../") || resolved.startsWith("/") || !includedPaths.has(resolved))
    return { external: false, resolved: null };
  return { external: false, resolved };
}

function scanMarkdownLinks(relPath, text, includedPaths) {
  const set = includedPaths instanceof Set ? includedPaths : new Set(includedPaths);
  const lines = String(text).split("\n");
  const broken = [];
  const transforms = [];
  const output = [];
  let inFence = false;
  for (const line of lines) {
    if (/^\s*```/.test(line)) {
      inFence = !inFence;
      output.push(line);
      continue;
    }
    if (inFence || !line.includes("](")) {
      output.push(line);
      continue;
    }
    const replaced = line.replace(/(!?)\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g, (match, image, label, target) => {
      const check = resolveMarkdownTarget(relPath, target, set);
      if (check.external || check.resolved !== null) return match;
      broken.push({ label, target });
      transforms.push(target);
      return `${label}（\`${target}\`）`;
    });
    output.push(replaced);
  }
  return { text: output.join("\n"), broken, transforms };
}

export function neutralizeMarkdownLinks(relPath, text, includedPaths) {
  const result = scanMarkdownLinks(relPath, text, includedPaths);
  return { text: result.text, transformed: result.transforms };
}

export function findBrokenMarkdownLinks(relPath, text, includedPaths) {
  return scanMarkdownLinks(relPath, text, includedPaths).broken;
}

export function requiredFiles(environment) {
  if (!ENVIRONMENTS.includes(environment)) throw Error("unknown environment: " + environment);
  return [...COMMON_REQUIRED, ...ENV_REQUIRED[environment]].sort();
}

function sha256(data) {
  return createHash("sha256").update(data).digest("hex");
}

function isInside(parent, child) {
  const rel = relative(parent, child);
  return rel === "" || (!rel.startsWith(".." + sep) && rel !== ".." && !rel.startsWith(sep));
}

function realOrResolved(path) {
  const target = resolve(path);
  let cursor = target;
  const tail = [];
  while (!existsSync(cursor)) {
    const parent = dirname(cursor);
    if (parent === cursor) return target;
    tail.unshift(basename(cursor));
    cursor = parent;
  }
  let existing;
  try {
    existing = realpathSync(cursor);
  } catch {
    existing = cursor;
  }
  return join(existing, ...tail);
}

function readGitInfo(root) {
  const run = (args) => spawnSync("git", ["-C", root, ...args], { encoding: "utf8" });
  const head = run(["rev-parse", "HEAD"]);
  if (head.status !== 0) {
    return { available: false, commit: null, commitShort: "nogit", dirty: null, tracked: new Set(), sourceDateEpoch: 0 };
  }
  const commit = head.stdout.trim();
  if (!/^[a-f0-9]{40}$/.test(commit)) throw Error("unexpected git commit format");
  const status = run(["status", "--porcelain"]);
  if (status.status !== 0) throw Error("git status failed");
  const trackedResult = run(["ls-files", "-z"]);
  if (trackedResult.status !== 0) throw Error("git ls-files failed");
  const tracked = new Set(trackedResult.stdout.split("\0").filter(Boolean));
  const dateResult = run(["show", "-s", "--format=%ct", "HEAD"]);
  const sourceDateEpoch = dateResult.status === 0 && /^\d+$/.test(dateResult.stdout.trim()) ? Number(dateResult.stdout.trim()) : 0;
  return {
    available: true,
    commit,
    commitShort: commit.slice(0, 12),
    dirty: status.stdout.trim().length > 0,
    tracked,
    sourceDateEpoch,
  };
}

function walkAllowed(root) {
  const entries = [];
  for (const rel of [...ROOT_FILES].sort()) {
    const absolute = join(root, rel);
    if (!existsSync(absolute)) continue;
    const st = lstatSync(absolute);
    if (!st.isFile() || st.isSymbolicLink()) continue;
    entries.push({ path: rel, absolute, stat: st });
  }
  const skipped = { symlinks: 0, special: 0 };
  function visit(relDir) {
    const absolute = join(root, relDir);
    let items;
    try {
      items = readdirSync(absolute, { withFileTypes: true });
    } catch (error) {
      if (error?.code === "ENOENT") return;
      throw error;
    }
    items.sort((a, b) => a.name.localeCompare(b.name, "en"));
    for (const item of items) {
      const rel = relDir + "/" + item.name;
      if (item.isSymbolicLink()) {
        skipped.symlinks++;
        continue;
      }
      if (item.isDirectory()) {
        if (DENIED_DIR_SEGMENTS.has(item.name) || item.name.endsWith(".egg-info")) continue;
        if (DENIED_EXACT_PATHS.has(rel)) continue;
        visit(rel);
        continue;
      }
      if (!item.isFile()) {
        skipped.special++;
        continue;
      }
      const classification = classifyPath(rel);
      if (!classification.included) continue;
      const absolute = join(root, rel);
      entries.push({ path: rel, absolute, stat: lstatSync(absolute) });
    }
  }
  for (const top of WALK_ROOTS) {
    if (existsSync(join(root, top))) visit(top);
  }
  entries.sort((a, b) => a.path.localeCompare(b.path, "en"));
  // Remove accidental duplicates (root exact file also reached by a walk root).
  const seen = new Set();
  const unique = [];
  for (const entry of entries) {
    if (seen.has(entry.path)) continue;
    seen.add(entry.path);
    unique.push(entry);
  }
  return { entries: unique, skipped };
}

const MAX_FILE_BYTES = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES = 64 * 1024 * 1024;

export function collectPackageFiles(root, environment = "all") {
  if (environment !== "all" && !ENVIRONMENTS.includes(environment))
    throw Error("environment must be cloudflare, native or all");
  const rootReal = realpathSync(resolve(root));
  const git = readGitInfo(rootReal);
  const { entries, skipped } = walkAllowed(rootReal);
  const includedPaths = new Set(entries.map((entry) => entry.path));
  let total = 0;
  const files = [];
  const transforms = [];
  for (const entry of entries) {
    const classification = classifyPath(entry.path);
    if (!classification.included) throw Error("internal allowlist mismatch: " + entry.path);
    const sourceSize = entry.stat.size;
    if (sourceSize > MAX_FILE_BYTES) throw Error("file exceeds package size limit: " + entry.path);
    let data = readFileSync(entry.absolute);
    if (entry.path.endsWith(".md")) {
      const sanitized = neutralizeMarkdownLinks(entry.path, data.toString("utf8"), includedPaths);
      if (sanitized.transformed.length > 0) {
        data = Buffer.from(sanitized.text, "utf8");
        transforms.push({ path: entry.path, targets: sanitized.transformed });
      }
    }
    const size = data.length;
    if (size > MAX_FILE_BYTES) throw Error("file exceeds package size limit: " + entry.path);
    total += size;
    if (total > MAX_TOTAL_BYTES) throw Error("package source exceeds total size limit");
    const mode = entry.stat.mode & 0o777;
    files.push({
      path: entry.path,
      data,
      size,
      mode,
      sha256: sha256(data),
      gitTracked: git.available ? git.tracked.has(entry.path) : null,
    });
  }
  return { root: rootReal, git, files, skipped, transforms };
}

function treeDigest(files) {
  const hash = createHash("sha256");
  for (const file of files) {
    hash.update(`${file.mode.toString(8)} ${file.sha256} ${file.path}\n`);
  }
  return hash.digest("hex");
}

function parseJsonc(text) {
  return JSON.parse(text.replace(/^\s*\/\/.*$/gm, ""));
}

export function parseImagePins(stackYaml) {
  const images = [];
  for (const line of String(stackYaml).split(/\r?\n/)) {
    const match = /^\s*image:\s*("?)([^"#\s]+)\1\s*(?:#.*)?$/.exec(line);
    if (!match) continue;
    const image = match[2];
    if (!images.includes(image)) images.push(image);
  }
  images.sort();
  for (const image of images) {
    if (/^\$\{[A-Z_]+:\?\}$/.test(image)) continue;
    if (image.includes("@sha256:")) continue;
    const last = image.slice(image.lastIndexOf("/") + 1);
    if (!last.includes(":") || last.endsWith(":latest"))
      throw Error("unpinned container image reference: " + image);
  }
  return images;
}

function computePins(files) {
  const byPath = new Map(files.map((file) => [file.path, file]));
  const packageJson = byPath.get("package.json");
  if (!packageJson) throw Error("package.json is required");
  const pkg = JSON.parse(packageJson.data.toString("utf8"));
  if (pkg.license !== LICENSE_ID) throw Error("package.json license must be Apache-2.0");
  if (typeof pkg.packageManager !== "string" || !/^pnpm@\d+\.\d+\.\d+$/.test(pkg.packageManager))
    throw Error("packageManager must pin an exact pnpm version");
  const lockfiles = {};
  for (const path of ["pnpm-lock.yaml", "Cargo.lock", "clients/adbc/Cargo.lock", "native/flight/go.sum"]) {
    const file = byPath.get(path);
    if (file) lockfiles[path] = file.sha256;
  }
  if (!lockfiles["pnpm-lock.yaml"] || !lockfiles["Cargo.lock"])
    throw Error("pnpm-lock.yaml and Cargo.lock are required");
  const stack = byPath.get("deploy/native/stack.yaml");
  if (!stack) throw Error("deploy/native/stack.yaml is required for image pins");
  const images = parseImagePins(stack.data.toString("utf8"));
  return { packageManager: pkg.packageManager, lockfiles, images };
}

function octal(value, width) {
  const text = value.toString(8);
  if (text.length > width - 1) throw Error("tar field overflow");
  return text.padStart(width - 1, "0") + "\0";
}

function tarHeader(name, { size, mode, mtime }) {
  let prefix = "";
  let fileName = name;
  if (Buffer.byteLength(name) > 100) {
    const bytes = Buffer.from(name);
    let split = -1;
    for (let i = 0; i < bytes.length; i++) {
      if (bytes[i] === 0x2f && i <= 155 && bytes.length - i - 1 <= 100) split = i;
    }
    if (split <= 0) throw Error("path too long for ustar: " + name);
    prefix = name.slice(0, split);
    fileName = name.slice(split + 1);
    if (Buffer.byteLength(prefix) > 155 || Buffer.byteLength(fileName) > 100)
      throw Error("path too long for ustar: " + name);
  }
  const header = Buffer.alloc(512, 0);
  header.write(fileName, 0, 100, "utf8");
  header.write(octal(mode & 0o777, 8), 100, 8, "ascii");
  header.write(octal(0, 8), 108, 8, "ascii");
  header.write(octal(0, 8), 116, 8, "ascii");
  header.write(octal(size, 12), 124, 12, "ascii");
  header.write(octal(Math.max(0, Math.min(mtime, 0o77777777777)), 12), 136, 12, "ascii");
  header.write("        ", 148, 8, "ascii");
  header.write("0", 156, 1, "ascii");
  header.write("ustar\0", 257, 6, "ascii");
  header.write("00", 263, 2, "ascii");
  header.write(prefix, 345, 155, "utf8");
  let sum = 0;
  for (const byte of header) sum += byte;
  const checksum = sum.toString(8).padStart(6, "0") + "\0 ";
  header.write(checksum, 148, 8, "ascii");
  return header;
}

function buildTar(rootName, files, mtime) {
  const chunks = [];
  for (const file of files) {
    chunks.push(tarHeader(rootName + "/" + file.path, { size: file.size, mode: file.mode, mtime }));
    chunks.push(file.data);
    const remainder = file.size % 512;
    if (remainder !== 0) chunks.push(Buffer.alloc(512 - remainder, 0));
  }
  chunks.push(Buffer.alloc(1024, 0));
  return Buffer.concat(chunks);
}

function parseTar(tar) {
  const entries = new Map();
  let offset = 0;
  let zeroBlocks = 0;
  while (offset + 512 <= tar.length) {
    const header = tar.subarray(offset, offset + 512);
    if (header.every((byte) => byte === 0)) {
      zeroBlocks++;
      offset += 512;
      if (zeroBlocks >= 2) break;
      continue;
    }
    zeroBlocks = 0;
    const storedChecksum = header.subarray(148, 156).toString("ascii");
    const expectedChecksum = parseInt(storedChecksum.slice(0, 6), 8);
    let sum = 0;
    for (let i = 0; i < 512; i++) sum += i >= 148 && i < 156 ? 0x20 : header[i];
    if (!Number.isFinite(expectedChecksum) || expectedChecksum !== sum) throw Error("tar checksum mismatch");
    const rawName = header.subarray(0, 100).toString("utf8").replace(/\0.*$/, "");
    const prefix = header.subarray(345, 500).toString("utf8").replace(/\0.*$/, "");
    const name = prefix ? prefix + "/" + rawName : rawName;
    const mode = parseInt(header.subarray(100, 108).toString("ascii").replace(/\0.*$/, "").trim(), 8);
    const size = parseInt(header.subarray(124, 136).toString("ascii").replace(/\0.*$/, "").trim(), 8);
    const type = String.fromCharCode(header[156]);
    if (!Number.isFinite(size) || size < 0) throw Error("invalid tar size");
    if (type !== "0" && type !== "\0") throw Error("unsupported tar entry type: " + type);
    if (entries.has(name)) throw Error("duplicate tar entry: " + name);
    const start = offset + 512;
    if (start + size > tar.length) throw Error("truncated tar entry: " + name);
    entries.set(name, { data: Buffer.from(tar.subarray(start, start + size)), mode: mode & 0o777 });
    offset = start + Math.ceil(size / 512) * 512;
  }
  if (zeroBlocks < 2) throw Error("tar end marker is missing");
  return entries;
}

function manifestCore(environment, version, git, files, pins, sourceDateEpoch, transforms) {
  const digest = treeDigest(files);
  return {
    schema: SCHEMA,
    allowlistPolicy: ALLOWLIST_POLICY,
    environment,
    version,
    distributionStatus: DISTRIBUTION_STATUS,
    license: LICENSE_ID,
    route: {
      standard: "cloudflare",
      native: "secondary-target",
      adr: "docs/adr/0001-platform-and-dependencies.md",
      standardRouteChanged: false,
    },
    source: {
      commit: git.commit,
      commitShort: git.commitShort,
      dirty: git.dirty,
      sourceDateEpoch,
      treeDigest: digest,
    },
    packaging: {
      linkNeutralization: transforms,
    },
    toolchain: {
      node: process.version,
      packageManager: pins.packageManager,
      lockfiles: pins.lockfiles,
      images: pins.images,
    },
    requiredFiles: requiredFiles(environment),
    files: files.map((file) => ({
      path: file.path,
      size: file.size,
      mode: file.mode,
      sha256: file.sha256,
      ...(file.gitTracked === null ? {} : { gitTracked: file.gitTracked }),
    })),
  };
}

export function validateStaticGuideTemplate(fileMap) {
  const errors = [];
  const wrangler = fileMap.get("deploy/cloudflare/template/wrangler.jsonc");
  const html = fileMap.get("deploy/cloudflare/template/public/index.html");
  if (!wrangler) errors.push("static guide template wrangler.jsonc is missing");
  else {
    try {
      const parsed = parseJsonc(wrangler.data.toString("utf8"));
      if (typeof parsed.name !== "string" || !/^[a-z][a-z0-9-]{1,62}$/.test(parsed.name))
        errors.push("static guide template name must be a valid lowercase Worker name");
      if (typeof parsed.compatibility_date !== "string" || !/^\d{4}-\d{2}-\d{2}$/.test(parsed.compatibility_date))
        errors.push("static guide template compatibility_date must be a date");
      if (parsed.assets?.directory !== "./public")
        errors.push("static guide template must serve only ./public via Workers Assets");
      for (const forbidden of [
        "main", "vars", "secrets", "kv_namespaces", "d1_databases", "r2_buckets",
        "durable_objects", "services", "queues", "workflows", "hyperdrive",
        "vectorize", "ai", "images", "browser", "env",
      ]) {
        if (forbidden in parsed) errors.push("static guide template must not declare " + forbidden);
      }
      if (parsed.workers_dev !== true) errors.push("static guide template must be reachable via workers_dev");
    } catch {
      errors.push("static guide template wrangler.jsonc is not valid JSONC");
    }
  }
  if (!html) errors.push("static guide template public/index.html is missing");
  else {
    const text = html.data.toString("utf8");
    for (const keyword of [
      "ShirokumaLH", "導入ガイド", "費用", "本体", "配備", "設定確認", "OIDC", "Basin",
      "Pipelines", "ステージ", "疎通", "撤去", "ローカル", "Deploy", "public/index.html",
      "docs/ops/stage3d-onboarding.md", "docs/ops/stage3d-package.md",
    ]) {
      if (!text.includes(keyword)) errors.push("static guide template HTML is missing: " + keyword);
    }
    if (/<(?:script|form|input|img|iframe|object|embed)\b/i.test(text))
      errors.push("static guide template HTML must not contain scripts, forms, inputs or embedded objects");
    if (/<link\b/i.test(text)) errors.push("static guide template HTML must not load external links/styles");
    if (/@import|url\s*\(/i.test(text)) errors.push("static guide template HTML must not import external resources");
    if (/\bsrc\s*=/i.test(text)) errors.push("static guide template HTML must not reference src resources");
    for (const match of text.matchAll(/href\s*=\s*"([^"]+)"/gi)) {
      if (!match[1].startsWith("https://github.com/TommyKammy/ShirokumaLH/"))
        errors.push("static guide template HTML has a non-source href: " + match[1]);
    }
    if (/example\.com|workers\.dev/i.test(text))
      errors.push("static guide template HTML must not contain placeholder or fabricated URLs");
  }
  return errors;
}

function artifactName(environment, version, suffix) {
  return `shirokumalh-${environment}-${version}${suffix}`;
}

function writeAtomic(path, bytes) {
  const temp = path + ".tmp-" + process.pid;
  writeFileSync(temp, bytes, { mode: 0o644 });
  renameSync(temp, path);
}

function updateSums(outDir, filenames) {
  const sumsPath = join(outDir, "SHA256SUMS");
  const entries = new Map();
  if (existsSync(sumsPath)) {
    for (const line of readFileSync(sumsPath, "utf8").split(/\r?\n/)) {
      const match = /^([a-f0-9]{64})  (.+)$/.exec(line);
      if (match && existsSync(join(outDir, match[2]))) entries.set(match[2], match[1]);
    }
  }
  for (const name of filenames) {
    entries.set(name, sha256(readFileSync(join(outDir, name))));
  }
  const text = [...entries.entries()]
    .sort((a, b) => a[0].localeCompare(b[0], "en"))
    .map(([name, digest]) => `${digest}  ${name}`)
    .join("\n") + "\n";
  writeAtomic(sumsPath, text);
}

export function buildPackage({ root, out, environment = "all" }) {
  if (!root) throw Error("root is required");
  if (!out) throw Error("out is required");
  if (environment !== "all" && !ENVIRONMENTS.includes(environment))
    throw Error("environment must be cloudflare, native or all");
  const rootReal = realpathSync(resolve(root));
  const outPath = resolve(out);
  const outReal = realOrResolved(outPath);
  if (isInside(rootReal, outReal))
    throw Error("output directory must be outside the repository");
  mkdirSync(outPath, { recursive: true, mode: 0o755 });
  const outStat = statSync(outPath);
  if (!outStat.isDirectory()) throw Error("output path is not a directory");

  const { git, files, skipped, transforms } = collectPackageFiles(rootReal, environment);
  const pins = computePins(files);
  const digest = treeDigest(files);
  const version = `0.0.0-stage3d.${git.commitShort}.${digest.slice(0, 12)}`;
  const environments = environment === "all" ? ENVIRONMENTS : [environment];
  const outputs = [];
  for (const env of environments) {
    const manifest = manifestCore(env, version, git, files, pins, git.sourceDateEpoch, transforms);
    const rootName = `shirokumalh-${env}-${version}`;
    const archiveFile = artifactName(env, version, ".tar.gz");
    const manifestFile = artifactName(env, version, ".manifest.json");
    const tar = buildTar(rootName, files, git.sourceDateEpoch);
    const gz = gzipSync(tar, { level: 9 });
    manifest.artifact = {
      filename: archiveFile,
      root: rootName,
      sha256: sha256(gz),
      size: gz.length,
    };
    const manifestBytes = Buffer.from(JSON.stringify(manifest, null, 2) + "\n");
    const archivePath = join(outPath, archiveFile);
    const manifestPath = join(outPath, manifestFile);
    writeAtomic(archivePath, gz);
    writeAtomic(manifestPath, manifestBytes);
    updateSums(outPath, [archiveFile, manifestFile]);
    const verified = verifyPackage({ archivePath, manifestPath, checkSums: true });
    if (!verified.ok) {
      try {
        unlinkSync(archivePath);
        unlinkSync(manifestPath);
        updateSums(outPath, []);
      } catch {}
      throw Error("generated package failed verification: " + verified.errors.join("; "));
    }
    outputs.push({
      environment: env,
      archive: archivePath,
      manifest: manifestPath,
      sha256: manifest.artifact.sha256,
      size: manifest.artifact.size,
      version,
      files: files.length,
      linkNeutralizations: transforms.length,
    });
  }
  return {
    ok: true,
    version,
    outputs,
    skipped,
    linkNeutralizations: transforms,
    distributionStatus: DISTRIBUTION_STATUS,
    license: LICENSE_ID,
  };
}

export function verifyPackage({ archivePath, manifestPath, checkSums = false }) {
  const errors = [];
  let manifest;
  try {
    manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  } catch (error) {
    return { ok: false, errors: ["manifest is unreadable or invalid JSON"], manifest: null };
  }
  const fail = (message) => errors.push(message);
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    return { ok: false, errors: ["manifest must be a JSON object"], manifest: null };
  }
  if (manifest.schema !== SCHEMA) fail("manifest schema mismatch");
  if (manifest.allowlistPolicy !== ALLOWLIST_POLICY) fail("allowlist policy mismatch");
  if (!ENVIRONMENTS.includes(manifest.environment)) fail("unknown manifest environment");
  if (manifest.distributionStatus !== DISTRIBUTION_STATUS) fail("distribution status must be local-only-not-released");
  if (manifest.license !== LICENSE_ID) fail("manifest license must be Apache-2.0");
  if (manifest.route?.standard !== "cloudflare" || manifest.route?.native !== "secondary-target" ||
      manifest.route?.standardRouteChanged !== false || manifest.route?.adr !== "docs/adr/0001-platform-and-dependencies.md")
    fail("ADR-0001 standard route metadata mismatch");

  let archiveBytes;
  try {
    archiveBytes = readFileSync(archivePath);
  } catch {
    return { ok: false, errors: [...errors, "archive is unreadable"], manifest };
  }
  if (basename(archivePath) !== manifest.artifact?.filename) fail("archive filename does not match manifest");
  if (sha256(archiveBytes) !== manifest.artifact?.sha256) fail("archive SHA-256 mismatch");
  if (archiveBytes.length !== manifest.artifact?.size) fail("archive size mismatch");

  let entries = new Map();
  try {
    const tar = gunzipSync(archiveBytes);
    entries = parseTar(tar);
  } catch (error) {
    fail("archive tar/gzip is invalid: " + (error?.message ?? "error"));
  }
  const rootName = manifest.artifact?.root;
  if (typeof rootName !== "string" || !rootName.startsWith(`shirokumalh-${manifest.environment}-`))
    fail("archive root does not match environment");
  const archiveFiles = new Map();
  if (rootName) {
    for (const [name, entry] of entries) {
      const prefix = rootName + "/";
      if (!name.startsWith(prefix)) {
        fail("archive entry is outside package root: " + name);
        continue;
      }
      const rel = name.slice(prefix.length);
      const classification = classifyPath(rel);
      if (!classification.included) {
        fail("archive contains path outside allowlist: " + rel);
        continue;
      }
      archiveFiles.set(rel, entry);
    }
  }

  const manifestFiles = Array.isArray(manifest.files) ? manifest.files : [];
  if (!Array.isArray(manifest.files)) fail("manifest files must be an array");
  const declared = new Map();
  for (const file of manifestFiles) {
    if (!file || typeof file.path !== "string") {
      fail("invalid file entry in manifest");
      continue;
    }
    if (declared.has(file.path)) fail("duplicate manifest path: " + file.path);
    declared.set(file.path, file);
    const classification = classifyPath(file.path);
    if (!classification.included) fail("manifest contains path outside allowlist: " + file.path);
  }
  const sortedDeclared = [...declared.keys()].sort((a, b) => a.localeCompare(b, "en"));
  if (JSON.stringify(sortedDeclared) !== JSON.stringify(manifestFiles.map((f) => f?.path))) fail("manifest file list is not sorted or is invalid");
  const sortedArchive = [...archiveFiles.keys()].sort((a, b) => a.localeCompare(b, "en"));
  if (JSON.stringify(sortedDeclared) !== JSON.stringify(sortedArchive)) fail("archive and manifest file lists differ");
  for (const file of manifestFiles) {
    const entry = archiveFiles.get(file.path);
    if (!entry) continue;
    if (entry.mode !== file.mode) fail("mode mismatch: " + file.path);
    if (entry.data.length !== file.size) fail("size mismatch: " + file.path);
    if (sha256(entry.data) !== file.sha256) fail("SHA-256 mismatch: " + file.path);
  }

  // Self-consistent source tree digest and version.
  if (manifestFiles.length > 0) {
    const digest = treeDigest(manifestFiles.map((file) => ({ path: file.path, mode: file.mode, sha256: file.sha256 })));
    if (digest !== manifest.source?.treeDigest) fail("source tree digest mismatch");
    const commitShort = manifest.source?.commitShort;
    if (typeof commitShort !== "string" || !/^(?:[a-f0-9]{12}|nogit)$/.test(commitShort)) fail("invalid source commit marker");
    const expectedVersion = `0.0.0-stage3d.${commitShort}.${digest.slice(0, 12)}`;
    if (manifest.version !== expectedVersion) fail("version does not match source tree digest");
    if (typeof manifest.artifact?.filename !== "string" ||
        manifest.artifact.filename !== artifactName(manifest.environment, expectedVersion, ".tar.gz"))
      fail("artifact filename does not match pinned version");
    if (manifest.artifact?.root !== `shirokumalh-${manifest.environment}-${expectedVersion}`)
      fail("archive root does not match pinned version");
  }

  // Required files and Apache-2.0 display for each environment.
  if (ENVIRONMENTS.includes(manifest.environment)) {
    for (const required of requiredFiles(manifest.environment)) {
      if (!archiveFiles.has(required)) fail("required file is missing: " + required);
    }
  }
  if (JSON.stringify(manifest.requiredFiles) !== JSON.stringify(ENVIRONMENTS.includes(manifest.environment) ? requiredFiles(manifest.environment) : []))
    fail("manifest requiredFiles mismatch");
  if (manifest.environment === "cloudflare" ||
      archiveFiles.has("deploy/cloudflare/template/wrangler.jsonc") ||
      archiveFiles.has("deploy/cloudflare/template/public/index.html")) {
    for (const templateError of validateStaticGuideTemplate(archiveFiles)) fail(templateError);
  }
  const license = archiveFiles.get("LICENSE");
  if (!license || !license.data.toString("utf8").trimStart().startsWith("Apache License"))
    fail("Apache License text is missing");
  const readme = archiveFiles.get("README.md")?.data.toString("utf8") ?? "";
  if (!readme.includes("Apache-2.0")) fail("README does not display Apache-2.0");
  if (!readme.includes("未リリース") && !readme.includes("未公開"))
    fail("README must state that this is unreleased");
  if (!Array.isArray(manifest.packaging?.linkNeutralization)) fail("packaging.linkNeutralization metadata is missing");
  else if (manifest.packaging.linkNeutralization.some((item) =>
    typeof item?.path !== "string" || !Array.isArray(item?.targets) ||
    item.targets.some((target) => typeof target !== "string")))
    fail("packaging.linkNeutralization metadata is invalid");

  // Every packaged Markdown relative link must resolve inside the archive.
  let markdownFilesChecked = 0;
  const archivePathSet = new Set(archiveFiles.keys());
  for (const [rel, entry] of archiveFiles) {
    if (!rel.endsWith(".md")) continue;
    markdownFilesChecked++;
    for (const broken of findBrokenMarkdownLinks(rel, entry.data.toString("utf8"), archivePathSet)) {
      fail(`packaged markdown link does not resolve: ${rel} -> ${broken.target}`);
    }
  }

  // Pinned lockfiles and container image references.
  try {
    const filesForPins = [...archiveFiles.entries()].map(([path, entry]) => ({
      path, data: entry.data, size: entry.data.length, mode: entry.mode, sha256: sha256(entry.data),
    }));
    const pins = computePins(filesForPins);
    if (manifest.toolchain?.packageManager !== pins.packageManager) fail("packageManager pin mismatch");
    if (JSON.stringify(manifest.toolchain?.lockfiles) !== JSON.stringify(pins.lockfiles)) fail("lockfile pins mismatch");
    if (JSON.stringify(manifest.toolchain?.images) !== JSON.stringify(pins.images)) fail("image pins mismatch");
  } catch (error) {
    fail("pins cannot be verified: " + (error?.message ?? "error"));
  }

  if (checkSums) {
    const sumsPath = join(dirname(manifestPath), "SHA256SUMS");
    if (!existsSync(sumsPath)) fail("SHA256SUMS is missing");
    else {
      const lines = readFileSync(sumsPath, "utf8").split(/\r?\n/).filter(Boolean);
      const wanted = new Set([basename(archivePath), basename(manifestPath)]);
      let found = 0;
      for (const line of lines) {
        const match = /^([a-f0-9]{64})  (.+)$/.exec(line);
        if (!match) {
          fail("malformed SHA256SUMS line");
          continue;
        }
        const target = join(dirname(manifestPath), match[2]);
        if (!existsSync(target)) {
          fail("SHA256SUMS references missing file: " + match[2]);
          continue;
        }
        if (sha256(readFileSync(target)) !== match[1]) fail("SHA256SUMS mismatch for " + match[2]);
        if (wanted.has(match[2])) found++;
      }
      if (found !== 2) fail("SHA256SUMS does not cover archive and manifest");
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    manifest,
    archiveFiles: [...archiveFiles.keys()].sort(),
    markdownFilesChecked,
  };
}

export function verifyDirectory({ dir, environment = "all" }) {
  const outDir = resolve(dir);
  if (!existsSync(outDir)) return { ok: false, errors: ["directory does not exist"], results: [] };
  const names = readdirSync(outDir).filter((name) => name.endsWith(".manifest.json")).sort();
  const filtered = names.filter((name) => {
    if (environment === "all") return true;
    return name.startsWith(`shirokumalh-${environment}-`);
  });
  if (filtered.length === 0) return { ok: false, errors: ["no package manifests found"], results: [] };
  const results = [];
  for (const name of filtered) {
    const manifestPath = join(outDir, name);
    let manifest;
    try {
      manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
    } catch {
      results.push({ ok: false, errors: ["manifest is unreadable or invalid JSON"], manifestPath });
      continue;
    }
    const archivePath = join(outDir, manifest.artifact?.filename ?? "__missing__");
    if (!manifest.artifact?.filename || !existsSync(archivePath)) {
      results.push({ ok: false, errors: ["archive referenced by manifest is missing"], manifestPath });
      continue;
    }
    const result = verifyPackage({ archivePath, manifestPath, checkSums: true });
    results.push({ ...result, manifestPath, archivePath });
  }
  return { ok: results.every((result) => result.ok), errors: results.flatMap((result) => result.errors), results };
}

function parseCli(argv) {
  const [command, ...rest] = argv;
  const flags = {};
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i];
    if (arg === "--json" || arg === "--help" || arg === "-h") flags[arg === "-h" ? "help" : arg.slice(2)] = true;
    else if (arg.startsWith("--out=") || arg.startsWith("--env=") || arg.startsWith("--root=") || arg.startsWith("--dir=")) {
      const eq = arg.indexOf("=");
      flags[arg.slice(2, eq)] = arg.slice(eq + 1);
    } else if (arg === "--out" || arg === "--env" || arg === "--root" || arg === "--dir") {
      if (i + 1 >= rest.length) throw Error("missing value for " + arg);
      flags[arg.slice(2)] = rest[++i];
    } else {
      throw Error("unknown argument: " + arg);
    }
  }
  return { command, flags };
}

const USAGE = `Usage:
  node scripts/stage3d-package.mjs build --out DIR [--env all|cloudflare|native] [--root DIR] [--json]
  node scripts/stage3d-package.mjs verify --dir DIR [--env all|cloudflare|native] [--json]
  node scripts/stage3d-package.mjs verify --archive FILE --manifest FILE [--json]
  node scripts/stage3d-package.mjs allowlist --root DIR [--json] [--help]

The output directory must be outside the repository. Bundles contain only the
allowlisted working tree (including untracked implementation) and exclude
secrets, local env files, build outputs, screenshots and measurement artifacts.`;

async function main() {
  const rootDefault = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  let parsed;
  try {
    parsed = parseCli(process.argv.slice(2));
  } catch (error) {
    console.error(String(error.message));
    process.exitCode = 2;
    return;
  }
  const { command, flags } = parsed;
  if (command === "--help" || command === "-h" || flags.help || !command) {
    console.log(USAGE);
    process.exitCode = command ? 0 : 2;
    return;
  }
  try {
    if (command === "build") {
      if (!flags.out) throw Error("--out is required");
      const result = buildPackage({
        root: flags.root ?? rootDefault,
        out: flags.out,
        environment: flags.env ?? "all",
      });
      console.log(JSON.stringify(result, null, 2));
      return;
    }
    if (command === "verify") {
      let result;
      if (flags.dir) {
        result = verifyDirectory({ dir: flags.dir, environment: flags.env ?? "all" });
        const compact = {
          ok: result.ok,
          environment: flags.env ?? "all",
          results: result.results.map((item) => ({
            ok: item.ok,
            manifest: item.manifestPath,
            archive: item.archivePath,
            version: item.manifest?.version,
            environment: item.manifest?.environment,
            markdownFilesChecked: item.markdownFilesChecked,
            errors: item.errors,
          })),
        };
        console.log(JSON.stringify(compact, null, 2));
      } else if (flags.archive && flags.manifest) {
        result = verifyPackage({ archivePath: flags.archive, manifestPath: flags.manifest, checkSums: false });
        console.log(JSON.stringify({
          ok: result.ok,
          version: result.manifest?.version,
          environment: result.manifest?.environment,
          files: result.archiveFiles?.length ?? 0,
          markdownFilesChecked: result.markdownFilesChecked,
          errors: result.errors,
        }, null, 2));
      } else {
        throw Error("verify requires --dir or both --archive and --manifest");
      }
      if (!result.ok) process.exitCode = 1;
      return;
    }
    if (command === "allowlist") {
      const root = flags.root ?? rootDefault;
      const { entries, skipped } = walkAllowed(realpathSync(resolve(root)));
      const files = entries.map((entry) => ({ path: entry.path, allowed: true, includesUntrackedCandidate: true }));
      console.log(JSON.stringify({
        policy: ALLOWLIST_POLICY,
        root,
        fileCount: files.length,
        skipped,
        files: flags.json ? files : undefined,
        note: flags.json ? undefined : "use --json to list paths",
      }, null, 2));
      return;
    }
    throw Error("unknown command: " + command);
  } catch (error) {
    console.error(String(error?.message ?? error));
    process.exitCode = 1;
  }
}

const MODULE_PATH = fileURLToPath(import.meta.url);

function isDirectExecution() {
  if (process.argv[1] === undefined) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(MODULE_PATH);
  } catch {
    return false;
  }
}

if (isDirectExecution()) await main();
