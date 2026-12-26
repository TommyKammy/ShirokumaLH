// Offline container for the account ledger side of a stopped transfer.
// The Python data plan keeps {bucket, tables, uuids}; the control side records it,
// applies the UUID map to authz_log, and verifies every part before import.
import { createHash } from "node:crypto";
import {
  existsSync,
  lstatSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import {
  assembleAccountParts,
  assertMaintenanceFrozen,
  exportAccountParts,
  importAccountParts,
  serializeAccountPart,
  validatePhysicalMapping,
  validateTransferManifest,
} from "./restore-account.mjs";

function check(ok, message) {
  if (!ok) throw Error(message);
}

function hashBytes(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function parseJson(text, message) {
  try {
    return JSON.parse(text);
  } catch {
    throw Error(message);
  }
}

function sameStringMap(left, right) {
  const leftKeys = Object.keys(left).sort();
  const rightKeys = Object.keys(right).sort();
  return leftKeys.length === rightKeys.length
    && leftKeys.every((key, i) => key === rightKeys[i] && left[key] === right[key]);
}

function samePhysical(left, right) {
  if (left === null || right === null) return left === right;
  return left.bucket === right.bucket
    && sameStringMap(left.tables, right.tables)
    && sameStringMap(left.uuids, right.uuids);
}

export function readStagePhysicalMapping(input) {
  let value = input;
  if (typeof input === "string") {
    const base = resolve(input);
    const target = lstatSync(base);
    check(!target.isSymbolicLink(), "invalid physical mapping file");
    const path = target.isDirectory() ? join(base, "index.json") : base;
    const stat = lstatSync(path);
    check(stat.isFile() && !stat.isSymbolicLink(), "invalid physical mapping file");
    value = parseJson(readFileSync(path, "utf8"), "invalid physical mapping");
  }
  check(typeof value === "object" && value !== null && !Array.isArray(value), "invalid physical mapping");
  return validatePhysicalMapping({
    bucket: value.bucket,
    tables: value.tables,
    uuids: value.uuids,
  });
}

export function writeAccountTransfer(storage, namespace, directory, options = {}) {
  assertMaintenanceFrozen(options);
  const target = resolve(directory);
  check(!existsSync(target), "transfer directory already exists");
  const physical = typeof options.physical === "string"
    ? readStagePhysicalMapping(options.physical)
    : options.physical;
  const { manifest, parts } = exportAccountParts(storage, namespace, {
    ...options,
    ...(physical === undefined ? {} : { physical }),
  });
  mkdirSync(target, { mode: 0o700 });
  try {
    for (let i = 0; i < parts.length; i++) {
      const text = serializeAccountPart(parts[i]);
      const descriptor = manifest.parts[i];
      check(hashBytes(Buffer.from(text, "utf8")) === descriptor.sha256, "transfer part checksum mismatch");
      writeFileSync(join(target, descriptor.file), text, { mode: 0o600, flag: "wx" });
    }
    const temporary = join(target, ".manifest.json.tmp");
    writeFileSync(temporary, JSON.stringify(manifest, null, 2) + "\n", { mode: 0o600, flag: "wx" });
    renameSync(temporary, join(target, "manifest.json"));
  } catch (error) {
    rmSync(target, { recursive: true, force: true });
    throw error;
  }
  return manifest;
}

export function readAccountTransfer(directory, options = {}) {
  assertMaintenanceFrozen(options);
  const target = resolve(directory);
  let stat;
  try {
    stat = lstatSync(target);
  } catch {
    throw Error("invalid transfer directory");
  }
  check(stat.isDirectory() && !stat.isSymbolicLink(), "invalid transfer directory");
  const manifestPath = join(target, "manifest.json");
  let manifestStat;
  try {
    manifestStat = lstatSync(manifestPath);
  } catch {
    throw Error("missing transfer manifest");
  }
  check(manifestStat.isFile() && !manifestStat.isSymbolicLink(), "missing transfer manifest");
  const manifest = validateTransferManifest(
    parseJson(readFileSync(manifestPath, "utf8"), "invalid transfer manifest"),
  );
  if (Object.prototype.hasOwnProperty.call(options, "physical")) {
    const expected = options.physical === null
      ? null
      : (typeof options.physical === "string"
        ? readStagePhysicalMapping(options.physical)
        : validatePhysicalMapping(options.physical));
    check(samePhysical(manifest.physical, expected), "physical mapping mismatch");
  }
  const entries = readdirSync(target).sort();
  const expectedEntries = ["manifest.json", ...manifest.parts.map((part) => part.file)].sort();
  check(
    entries.length === expectedEntries.length
      && entries.every((entry, i) => entry === expectedEntries[i]),
    "transfer directory mismatch",
  );
  const parts = [];
  for (const descriptor of manifest.parts) {
    const path = join(target, descriptor.file);
    const partStat = lstatSync(path);
    check(partStat.isFile() && !partStat.isSymbolicLink(), "invalid transfer part file");
    const bytes = readFileSync(path);
    check(hashBytes(bytes) === descriptor.sha256, "transfer part checksum mismatch");
    parts.push(parseJson(bytes.toString("utf8"), "invalid transfer part"));
  }
  const assembled = assembleAccountParts(manifest, parts);
  return { manifest: assembled.manifest, parts, backup: assembled.backup };
}

export function importAccountTransfer(storage, namespace, directory, options = {}) {
  assertMaintenanceFrozen(options);
  const { manifest, parts } = readAccountTransfer(directory, options);
  check(manifest.ns === namespace, "wrong account namespace");
  importAccountParts(storage, namespace, manifest, parts, options);
  return manifest;
}

async function main() {
  if (process.argv[2] !== "verify" || !process.argv[3]) {
    console.error("usage: node transfer-account.mjs verify <directory>");
    process.exitCode = 2;
    return;
  }
  assertMaintenanceFrozen();
  const { manifest, backup } = readAccountTransfer(process.argv[3]);
  console.log(JSON.stringify({
    ok: true,
    ns: manifest.ns,
    schema: manifest.schema,
    rows: backup.rows.length,
    parts: manifest.parts.length,
    physical: manifest.physical,
  }));
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  await main();
}
