// Local filesystem helpers for observation-guard. Node.js standard library only.
// Every state write stays below the caller-provided state directory.
import { randomBytes } from "node:crypto";
import {
  chmodSync,
  closeSync,
  fsyncSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  rmdirSync,
  rmSync,
  writeSync,
} from "node:fs";
import { basename, dirname, join, resolve } from "node:path";

export const EXIT = Object.freeze({
  OK: 0,
  BLOCKED: 1,
  ERROR: 2,
});

export class GuardError extends Error {
  constructor(code, message = code, exitCode = EXIT.ERROR) {
    super(message);
    this.name = "GuardError";
    this.code = code;
    this.exitCode = exitCode;
  }
}

export const ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
const ISO_RE =
  /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,3}))?(Z|([+-])(\d{2}):(\d{2}))$/;

export function assertId(value, label = "id") {
  if (typeof value !== "string" || !ID_RE.test(value)) {
    throw new GuardError(`invalid_${label}`, `${label} must match ${ID_RE.source}`);
  }
  return value;
}

export function isPlainObject(value) {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

export function assertPlainObject(value, label) {
  if (!isPlainObject(value)) {
    throw new GuardError(`invalid_${label}`, `${label} must be a JSON object`);
  }
  return value;
}

export function assertExactKeys(obj, allowed, label) {
  const keys = Object.keys(obj).sort();
  const expected = [...allowed].sort();
  if (keys.length !== expected.length || keys.some((key, i) => key !== expected[i])) {
    throw new GuardError(`invalid_${label}_keys`, `${label} has unexpected or missing fields`);
  }
}

export function assertAllowedKeys(obj, required, optional, label) {
  const requiredSet = new Set(required);
  const allowedSet = new Set([...required, ...optional]);
  for (const key of Object.keys(obj)) {
    if (!allowedSet.has(key)) {
      throw new GuardError(`invalid_${label}_keys`, `${label} has an unexpected field`);
    }
  }
  for (const key of requiredSet) {
    if (!Object.hasOwn(obj, key)) {
      throw new GuardError(`invalid_${label}_keys`, `${label} is missing a required field`);
    }
  }
}

function isLeapYear(year) {
  return year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
}

function daysInMonth(year, month) {
  if (month === 2) return isLeapYear(year) ? 29 : 28;
  return [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1];
}

// Strict ISO-8601 parser: rejects nonexistent calendar dates/times such as 2026-02-30 or 24:00.
export function parseIsoTime(value, label = "time", { allowEpochMs = false } = {}) {
  let ms;
  if (allowEpochMs && typeof value === "number") {
    if (!Number.isFinite(value) || !Number.isSafeInteger(Math.trunc(value))) {
      throw new GuardError(`invalid_${label}`, `${label} is not a valid time`);
    }
    ms = Math.trunc(value);
  } else if (typeof value === "string") {
    const match = ISO_RE.exec(value);
    if (!match) {
      throw new GuardError(`invalid_${label}`, `${label} must be ISO-8601 with a timezone`);
    }
    const year = Number(match[1]);
    const month = Number(match[2]);
    const day = Number(match[3]);
    const hour = Number(match[4]);
    const minute = Number(match[5]);
    const second = Number(match[6]);
    const millis = Number((match[7] ?? "").padEnd(3, "0"));
    if (month < 1 || month > 12 || day < 1 || day > daysInMonth(year, month)) {
      throw new GuardError(`invalid_${label}`, `${label} has a nonexistent calendar date`);
    }
    if (hour > 23 || minute > 59 || second > 59) {
      throw new GuardError(`invalid_${label}`, `${label} has an invalid clock time`);
    }
    let offsetMinutes = 0;
    if (match[8] !== "Z") {
      const offsetHour = Number(match[10]);
      const offsetMinute = Number(match[11]);
      if (offsetHour > 23 || offsetMinute > 59) {
        throw new GuardError(`invalid_${label}`, `${label} has an invalid timezone offset`);
      }
      offsetMinutes = (match[9] === "+" ? 1 : -1) * (offsetHour * 60 + offsetMinute);
    }
    const date = new Date(0);
    date.setUTCFullYear(year, month - 1, day);
    date.setUTCHours(hour, minute, second, millis);
    ms = date.getTime() - offsetMinutes * 60 * 1000;
    if (!Number.isFinite(ms) || !Number.isSafeInteger(ms)) {
      throw new GuardError(`invalid_${label}`, `${label} is not a valid time`);
    }
  } else {
    throw new GuardError(`invalid_${label}`, `${label} must be ISO-8601 with a timezone`);
  }
  const iso = new Date(ms).toISOString();
  return { ms, iso };
}

// CLI --at/--now accepts ISO-8601 or an integer epoch in milliseconds.
export function parseCliTime(value, label = "time") {
  if (typeof value === "string" && /^(?:0|[1-9][0-9]{0,15})$/.test(value)) {
    const ms = Number(value);
    if (!Number.isSafeInteger(ms)) throw new GuardError(`invalid_${label}`, `${label} is out of range`);
    return { ms, iso: new Date(ms).toISOString() };
  }
  return parseIsoTime(value, label);
}

export function resolveStateDir(stateDir) {
  if (typeof stateDir !== "string" || stateDir.length === 0 || stateDir.length > 4096 || stateDir.includes("\0")) {
    throw new GuardError("invalid_state_dir", "state directory is invalid");
  }
  return resolve(stateDir);
}

export function syncDirectory(path) {
  const fd = openSync(path, "r");
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

export function ensureRealDirectory(path, { privateMode = false } = {}) {
  let info;
  try {
    info = lstatSync(path);
  } catch (error) {
    if (error?.code !== "ENOENT") throw new GuardError("state_directory_unreadable");
    try {
      mkdirSync(path, { mode: privateMode ? 0o700 : 0o755 });
    } catch (createError) {
      if (createError?.code !== "EEXIST") throw new GuardError("state_directory_create_failed");
    }
    info = lstatSync(path);
    if (privateMode) chmodSync(path, 0o700);
  }
  if (info.isSymbolicLink() || !info.isDirectory()) {
    throw new GuardError("state_path_not_directory", "state path must be a real directory");
  }
  return path;
}

export function ensureStateRoot(stateDir) {
  const root = resolveStateDir(stateDir);
  mkdirSync(root, { recursive: true, mode: 0o700 });
  const info = lstatSync(root);
  if (!info.isDirectory()) throw new GuardError("invalid_state_dir", "state directory is not a directory");
  return root;
}

export function assertRegularFile(path, { allowMissing = false, maxBytes = 64 * 1024 * 1024 } = {}) {
  let info;
  try {
    info = lstatSync(path);
  } catch (error) {
    if (allowMissing && error?.code === "ENOENT") return null;
    if (error?.code === "ENOENT") throw new GuardError("file_missing");
    throw new GuardError("file_unreadable");
  }
  if (info.isSymbolicLink() || !info.isFile()) {
    throw new GuardError("not_regular_file", "expected a regular file");
  }
  if (info.size > maxBytes) throw new GuardError("file_too_large");
  return info;
}

export function readTextFile(path, { maxBytes = 4 * 1024 * 1024 } = {}) {
  assertRegularFile(path, { maxBytes });
  try {
    return readFileSync(path, "utf8");
  } catch {
    throw new GuardError("file_read_failed");
  }
}

export function readJsonFile(path, { maxBytes = 4 * 1024 * 1024 } = {}) {
  const text = readTextFile(path, { maxBytes });
  try {
    return JSON.parse(text);
  } catch {
    throw new GuardError("invalid_json", "file is not valid JSON");
  }
}

export function readOptionalJsonFile(path) {
  let info;
  try {
    info = lstatSync(path);
  } catch (error) {
    if (error?.code === "ENOENT") return null;
    throw new GuardError("file_unreadable");
  }
  if (info.isSymbolicLink() || !info.isFile()) {
    throw new GuardError("not_regular_file");
  }
  return readJsonFile(path, { maxBytes: 16 * 1024 * 1024 });
}

export function atomicWriteText(path, text) {
  const dir = dirname(path);
  const tmp = join(dir, `.${basename(path)}.${process.pid}.${randomBytes(6).toString("hex")}.tmp`);
  let fd;
  try {
    fd = openSync(tmp, "wx", 0o600);
  } catch {
    throw new GuardError("state_write_failed", "cannot create temporary state file");
  }
  try {
    const bytes = Buffer.from(text, "utf8");
    let offset = 0;
    while (offset < bytes.length) {
      offset += writeSync(fd, bytes, offset, bytes.length - offset);
    }
    fsyncSync(fd);
  } catch {
    try {
      closeSync(fd);
    } catch {}
    try {
      rmSync(tmp, { force: true });
    } catch {}
    throw new GuardError("state_write_failed", "cannot write temporary state file");
  }
  try {
    closeSync(fd);
    chmodSync(tmp, 0o600);
    renameSync(tmp, path);
    syncDirectory(dir);
  } catch {
    try {
      rmSync(tmp, { force: true });
    } catch {}
    throw new GuardError("state_write_failed", "cannot commit state file");
  }
}

export function atomicWriteJson(path, value) {
  atomicWriteText(path, JSON.stringify(value, null, 2) + "\n");
}

export function createEmptyFile(path) {
  let fd;
  try {
    fd = openSync(path, "wx", 0o600);
    fsyncSync(fd);
  } catch (error) {
    if (error?.code === "EEXIST") throw new GuardError("state_file_exists");
    throw new GuardError("state_write_failed");
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
  syncDirectory(dirname(path));
}

export function appendJsonLine(path, value) {
  assertRegularFile(path, { allowMissing: true });
  const existed = (() => {
    try {
      lstatSync(path);
      return true;
    } catch {
      return false;
    }
  })();
  let fd;
  try {
    fd = openSync(path, "a", 0o600);
  } catch {
    throw new GuardError("state_write_failed", "cannot open journal");
  }
  try {
    const bytes = Buffer.from(JSON.stringify(value) + "\n", "utf8");
    let offset = 0;
    while (offset < bytes.length) {
      offset += writeSync(fd, bytes, offset, bytes.length - offset);
    }
    fsyncSync(fd);
  } catch {
    try {
      closeSync(fd);
    } catch {}
    throw new GuardError("state_write_failed", "cannot append journal");
  }
  closeSync(fd);
  if (!existed) syncDirectory(dirname(path));
}

export function readJsonLines(path) {
  let text;
  try {
    text = readFileSync(path, "utf8");
  } catch (error) {
    if (error?.code === "ENOENT") {
      throw new GuardError("journal_missing", "required journal file is missing");
    }
    throw new GuardError("journal_unreadable");
  }
  if (text.length === 0) return [];
  if (!text.endsWith("\n")) throw new GuardError("journal_corrupt", "journal has an incomplete last line");
  const lines = text.slice(0, -1).split("\n");
  const values = [];
  for (const line of lines) {
    if (line.length === 0) throw new GuardError("journal_corrupt", "journal has an empty line");
    try {
      values.push(JSON.parse(line));
    } catch {
      throw new GuardError("journal_corrupt", "journal contains invalid JSON");
    }
  }
  return values;
}

function sleepMillis(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

export function withLock(lockDir, fn, { timeoutMs = 5000, retryMs = 20 } = {}) {
  const start = Date.now();
  for (;;) {
    try {
      mkdirSync(lockDir, { mode: 0o700 });
      break;
    } catch (error) {
      if (error?.code !== "EEXIST") throw new GuardError("lock_failed", "cannot acquire state lock");
      if (Date.now() - start >= timeoutMs) {
        throw new GuardError("lock_timeout", "state lock is busy");
      }
      sleepMillis(retryMs);
    }
  }
  try {
    return fn();
  } finally {
    try {
      rmdirSync(lockDir);
    } catch {}
  }
}
