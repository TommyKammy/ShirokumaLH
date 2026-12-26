// authz_log の再生用チェックポイント（ADR-0004）。
//
// 正本の authz_log(version, entry) は変えない。確定済みの連続する版の範囲を
// 不変の区間として account_checkpoint_segments に保存し、再生・復元は確定範囲を
// チェックポイントから、残りを正本の後続差分から読む。チェックポイントは
// 正本から再構築できるキャッシュであり、正本の欠番・不整合は拒否する。
// 破損・不一致のチェックポイントは信頼せず、正本へフォールバックする。
//
// 再実測で20,000件の分割再生 34秒・全件再生 33秒、保存量約2倍となり、区間
// キャッシュは性能改善にならなかった。そのため作成・利用は
// ACCOUNT_CHECKPOINT_ENABLED=1 の検証用明示 opt-in だけにし、既定は正本のみ
// （欠番・不整合の検証は維持）とする。
import type { Entry } from "../core/types";

export type CheckpointSql = (statement: string, ...args: (string | number | null)[]) => Record<string, unknown>[];

export const CHECKPOINT_ENABLED_ENV = "ACCOUNT_CHECKPOINT_ENABLED" as const;

/** 区間キャッシュの作成・利用を有効にする値か。文字列 "1" のときだけ有効。 */
export function isCheckpointEnabled(source: unknown): boolean {
  if (source === null || (typeof source !== "object" && typeof source !== "function")) return false;
  return (source as Record<string, unknown>)[CHECKPOINT_ENABLED_ENV] === "1";
}

export interface CheckpointLogOptions {
  /** 検証用の明示 opt-in。既定は正本のみ（チェックポイント表を作成・利用しない）。 */
  enabled?: boolean;
}

/** チェックポイントの区間形式。既知でない形式の区間は再生に使わない。 */
export const CHECKPOINT_FORMAT = 1;
/** 1区間に入れる記録の上限。全量を1つの SQLite 行に入れない。 */
export const CHECKPOINT_INTERVAL_ENTRIES = 64;
/** 1区間の JSON の目安の上限（バイト）。1件だけで超える場合はその1件を区間にする。 */
export const CHECKPOINT_INTERVAL_BYTES = 256 * 1024;

export interface CheckpointStatus {
  head: number;
  confirmed: number;
  segments: number;
  bytes: number;
}

export interface ReplayPlan {
  readonly head: number;
  readonly confirmed: number;
  read(after: number, limit: number): Entry[];
}

export type CheckpointTransaction = <T>(work: () => T) => T;

/** チェックポイントの表を追加する。旧いアカウントでも再実行できる。 */
export function migrateCheckpointSchema(sql: (statement: string) => unknown): void {
  sql(
    `CREATE TABLE IF NOT EXISTS account_checkpoint_segments (
      first_version INTEGER PRIMARY KEY,
      last_version INTEGER NOT NULL,
      entry_count INTEGER NOT NULL,
      format INTEGER NOT NULL,
      entries TEXT NOT NULL,
      digest TEXT NOT NULL,
      bytes INTEGER NOT NULL,
      CHECK (first_version >= 1),
      CHECK (last_version >= first_version),
      CHECK (entry_count = last_version - first_version + 1)
    )`,
  );
}

// crypto.subtle は非同期なので、同期的な記録の永続化から使える SHA-256 を持つ。
// Node と Workers で同じ結果になるよう、UTF-8 のバイト列に対して計算する。
const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

const encoder = new TextEncoder();

function utf8Bytes(text: string): number {
  return encoder.encode(text).byteLength;
}

export function sha256HexSync(text: string): string {
  const data = encoder.encode(text);
  const bitLen = data.byteLength * 8;
  const paddedLen = Math.ceil((data.byteLength + 9) / 64) * 64;
  const bytes = new Uint8Array(paddedLen);
  bytes.set(data);
  bytes[data.byteLength] = 0x80;
  const view = new DataView(bytes.buffer);
  view.setUint32(paddedLen - 8, Math.floor(bitLen / 0x1_0000_0000));
  view.setUint32(paddedLen - 4, bitLen >>> 0);
  let h0 = 0x6a09e667;
  let h1 = 0xbb67ae85;
  let h2 = 0x3c6ef372;
  let h3 = 0xa54ff53a;
  let h4 = 0x510e527f;
  let h5 = 0x9b05688c;
  let h6 = 0x1f83d9ab;
  let h7 = 0x5be0cd19;
  const w = new Uint32Array(64);
  for (let offset = 0; offset < paddedLen; offset += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getUint32(offset + i * 4);
    for (let i = 16; i < 64; i++) {
      const a = w[i - 15]!;
      const b = w[i - 2]!;
      const s0 = ((a >>> 7) | (a << 25)) ^ ((a >>> 18) | (a << 14)) ^ (a >>> 3);
      const s1 = ((b >>> 17) | (b << 15)) ^ ((b >>> 19) | (b << 13)) ^ (b >>> 10);
      w[i] = (w[i - 16]! + s0 + w[i - 7]! + s1) >>> 0;
    }
    let a = h0;
    let b = h1;
    let c = h2;
    let d = h3;
    let e = h4;
    let f = h5;
    let g = h6;
    let h = h7;
    for (let i = 0; i < 64; i++) {
      const s1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const ch = (e & f) ^ (~e & g);
      const temp1 = (h + s1 + ch + K[i]! + w[i]!) >>> 0;
      const s0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const temp2 = (s0 + maj) >>> 0;
      h = g;
      g = f;
      f = e;
      e = (d + temp1) >>> 0;
      d = c;
      c = b;
      b = a;
      a = (temp1 + temp2) >>> 0;
    }
    h0 = (h0 + a) >>> 0;
    h1 = (h1 + b) >>> 0;
    h2 = (h2 + c) >>> 0;
    h3 = (h3 + d) >>> 0;
    h4 = (h4 + e) >>> 0;
    h5 = (h5 + f) >>> 0;
    h6 = (h6 + g) >>> 0;
    h7 = (h7 + h) >>> 0;
  }
  return [h0, h1, h2, h3, h4, h5, h6, h7]
    .map((value) => value.toString(16).padStart(8, "0"))
    .join("");
}

interface SegmentRow {
  first: number;
  last: number;
  count: number;
  format: number;
  entries: string;
  digest: string;
  bytes: number;
}

function parseSegment(row: Record<string, unknown>): SegmentRow | null {
  const first = Number(row.first_version);
  const last = Number(row.last_version);
  const count = Number(row.entry_count);
  const format = Number(row.format);
  const bytes = Number(row.bytes);
  if (
    !Number.isSafeInteger(first) || first < 1 ||
    !Number.isSafeInteger(last) || last < first ||
    !Number.isSafeInteger(count) || count !== last - first + 1 ||
    !Number.isSafeInteger(format) || !Number.isSafeInteger(bytes) || bytes < 0 ||
    typeof row.entries !== "string" || typeof row.digest !== "string"
  ) {
    return null;
  }
  return { first, last, count, format, entries: row.entries, digest: row.digest, bytes };
}

const SEGMENT_COLUMNS = "first_version, last_version, entry_count, format, entries, digest, bytes";

/** SQLite の authz_log を正本として読み書きし、再生用チェックポイントを管理する。 */
export class CheckpointLog {
  private readonly sql: CheckpointSql;
  private readonly transaction: CheckpointTransaction | undefined;
  private readonly enabled: boolean;
  private confirmedCache: number | undefined;

  constructor(sql: CheckpointSql, transaction?: CheckpointTransaction, options: CheckpointLogOptions = {}) {
    this.sql = sql;
    this.transaction = transaction;
    this.enabled = options.enabled === true;
    if (this.enabled) migrateCheckpointSchema(sql);
  }

  /** 検証用の opt-in が有効か。 */
  get checkpointEnabled(): boolean {
    return this.enabled;
  }

  head(): number {
    const row = this.sql("SELECT COALESCE(MAX(version), 0) AS v FROM authz_log")[0];
    return Number(row?.v ?? 0);
  }

  append(version: number, entry: Entry): void {
    if (!Number.isSafeInteger(version) || version < 1) throw new Error(`invalid account log version: ${version}`);
    this.sql("INSERT INTO authz_log (version, entry) VALUES (?, ?)", version, JSON.stringify(entry));
  }

  read(after: number, limit: number): Entry[] {
    return this.sql(
      "SELECT entry FROM authz_log WHERE version > ? ORDER BY version LIMIT ?",
      after,
      limit,
    ).map((row) => JSON.parse(String(row.entry)) as Entry);
  }

  /** 正本の版が 1 から連続していることを確かめ、最後の版を返す（空なら 0）。 */
  validateCanonical(): number {
    const row = this.sql(
      "SELECT COUNT(*) AS n, MIN(version) AS first, MAX(version) AS last FROM authz_log",
    )[0];
    const n = Number(row?.n ?? 0);
    if (n === 0) return 0;
    const first = Number(row?.first);
    const last = Number(row?.last);
    if (!Number.isSafeInteger(first) || !Number.isSafeInteger(last) || first !== 1 || last !== n) {
      throw new Error(`incomplete account log: ${n} entries (first ${row?.first}, last ${row?.last})`);
    }
    return last;
  }

  private metadataConfirmed(): number {
    if (!this.enabled) return 0;
    if (this.confirmedCache !== undefined) return this.confirmedCache;
    const rows = this.sql(`SELECT ${SEGMENT_COLUMNS} FROM account_checkpoint_segments ORDER BY first_version`);
    let expected = 1;
    for (const raw of rows) {
      const segment = parseSegment(raw);
      if (
        segment === null ||
        segment.first !== expected ||
        segment.format !== CHECKPOINT_FORMAT ||
        segment.digest !== sha256HexSync(segment.entries) ||
        segment.bytes !== utf8Bytes(segment.entries)
      ) {
        break;
      }
      expected = segment.last + 1;
    }
    this.confirmedCache = expected - 1;
    return this.confirmedCache;
  }

  checkpointStatus(): CheckpointStatus {
    const head = this.validateCanonical();
    if (!this.enabled) return { head, confirmed: 0, segments: 0, bytes: 0 };
    const rows = this.sql(`SELECT ${SEGMENT_COLUMNS} FROM account_checkpoint_segments ORDER BY first_version`);
    let expected = 1;
    let segments = 0;
    let bytes = 0;
    for (const raw of rows) {
      const segment = parseSegment(raw);
      if (
        segment === null ||
        segment.first !== expected ||
        segment.last > head ||
        segment.format !== CHECKPOINT_FORMAT ||
        segment.digest !== sha256HexSync(segment.entries) ||
        segment.bytes !== utf8Bytes(segment.entries)
      ) {
        break;
      }
      // 正本の範囲との一致も確かめる（不一致は未確定として数えない）。
      const canonical = this.sql(
        "SELECT version, entry FROM authz_log WHERE version >= ? AND version <= ? ORDER BY version",
        segment.first,
        segment.last,
      );
      if (canonical.length !== segment.count) break;
      let text = "[";
      let version = segment.first;
      let matches = true;
      for (const row of canonical) {
        if (Number(row.version) !== version) {
          matches = false;
          break;
        }
        if (version > segment.first) text += ",";
        text += String(row.entry);
        version++;
      }
      text += "]";
      if (!matches || text !== segment.entries) break;
      expected = segment.last + 1;
      segments++;
      bytes += segment.bytes;
    }
    return { head, confirmed: expected - 1, segments, bytes };
  }

  /**
   * 正本の次の未確定範囲を1区間だけ確定する。force が偽なら区間の件数に達したときだけ行う。
   * 1行の INSERT で確定するため、途中で止まっても不完全な区間は残らない。
   * 返り値は確定した記録の件数（何も確定しなければ 0）。
   */
  sealCheckpoint(force = false): number {
    if (!this.enabled) return 0;
    const head = this.head();
    const confirmed = this.metadataConfirmed();
    if (head <= confirmed) return 0;
    if (!force && head - confirmed < CHECKPOINT_INTERVAL_ENTRIES) return 0;
    this.validateCanonical();
    const rows = this.sql(
      "SELECT version, entry FROM authz_log WHERE version > ? ORDER BY version LIMIT ?",
      confirmed,
      CHECKPOINT_INTERVAL_ENTRIES,
    );
    if (rows.length === 0) return 0;
    const entries: string[] = [];
    let bytes = 0;
    let expected = confirmed + 1;
    for (const row of rows) {
      const version = Number(row.version);
      if (version !== expected) {
        throw new Error(`incomplete account log at version ${expected} (found ${row.version})`);
      }
      const text = String(row.entry);
      const nextBytes = bytes + utf8Bytes(text) + (entries.length === 0 ? 0 : 1);
      if (entries.length > 0 && nextBytes > CHECKPOINT_INTERVAL_BYTES) break;
      entries.push(text);
      bytes = nextBytes;
      expected++;
    }
    if (entries.length === 0) return 0;
    const entriesText = `[${entries.join(",")}]`;
    let parsed: unknown;
    try {
      parsed = JSON.parse(entriesText);
    } catch {
      throw new Error(`invalid account log entries ${confirmed + 1}..${expected - 1}`);
    }
    if (!Array.isArray(parsed) || parsed.length !== entries.length) {
      throw new Error(`invalid account log entries ${confirmed + 1}..${expected - 1}`);
    }
    const first = confirmed + 1;
    const last = expected - 1;
    const digest = sha256HexSync(entriesText);
    const byteLength = utf8Bytes(entriesText);
    this.sql(
      `INSERT INTO account_checkpoint_segments (${SEGMENT_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?)`,
      first,
      last,
      entries.length,
      CHECKPOINT_FORMAT,
      entriesText,
      digest,
      byteLength,
    );
    this.confirmedCache = last;
    return entries.length;
  }

  sealAllCheckpoints(): { segments: number; confirmed: number } {
    if (!this.enabled) return { segments: 0, confirmed: 0 };
    let segments = 0;
    for (;;) {
      const sealed = this.sealCheckpoint(true);
      if (sealed === 0) break;
      segments++;
    }
    return { segments, confirmed: this.metadataConfirmed() };
  }

  /** チェックポイントを正本から作り直す（移送時はキャッシュを引き継がず再構築する）。 */
  rebuildCheckpoints(): { segments: number; confirmed: number } {
    if (!this.enabled) return { segments: 0, confirmed: 0 };
    const work = () => {
      this.sql("DELETE FROM account_checkpoint_segments");
      this.confirmedCache = 0;
      return this.sealAllCheckpoints();
    };
    const result = this.transaction === undefined ? work() : this.transaction(work);
    this.confirmedCache = result.confirmed;
    return result;
  }

  /** LogStore の任意メソッド。再生計画を返す。opt-in が無効なら正本だけの計画を返す。 */
  replayPlan(): ReplayPlan {
    return this.createReplayPlan();
  }

  /**
   * 正本の連続性を確かめ、正本と整合する連続区間だけをチェックポイントとして使う再生計画を作る。
   * opt-in が無効ならチェックポイント表に触れず正本だけを読む。
   * 壊れた・正本と違う区間は採用せず、その版以降を正本から再生する。
   */
  createReplayPlan(): ReplayPlan {
    const head = this.validateCanonical();
    if (!this.enabled) {
      return {
        head,
        confirmed: 0,
        read: (after, limit) => this.readReplay([], head, after, limit),
      };
    }
    const descriptors: { first: number; last: number }[] = [];
    if (head === 0) {
      if (this.sql("SELECT 1 AS present FROM account_checkpoint_segments LIMIT 1").length > 0) {
        throw new Error("account checkpoints exist without an account log");
      }
    } else {
      const rows = this.sql(`SELECT ${SEGMENT_COLUMNS} FROM account_checkpoint_segments ORDER BY first_version`);
      let expected = 1;
      for (const raw of rows) {
        const segment = parseSegment(raw);
        if (
          segment === null ||
          segment.first !== expected ||
          segment.last > head ||
          segment.format !== CHECKPOINT_FORMAT ||
          segment.digest !== sha256HexSync(segment.entries) ||
          segment.bytes !== utf8Bytes(segment.entries)
        ) {
          break;
        }
        const canonical = this.sql(
          "SELECT version, entry FROM authz_log WHERE version >= ? AND version <= ? ORDER BY version",
          segment.first,
          segment.last,
        );
        if (canonical.length !== segment.count) {
          throw new Error(`incomplete account log at version ${segment.first}`);
        }
        let text = "[";
        let version = segment.first;
        for (const row of canonical) {
          if (Number(row.version) !== version) {
            throw new Error(`incomplete account log at version ${version}`);
          }
          if (version > segment.first) text += ",";
          text += String(row.entry);
          version++;
        }
        text += "]";
        if (text !== segment.entries) break;
        descriptors.push({ first: segment.first, last: segment.last });
        expected = segment.last + 1;
      }
    }
    const confirmed = descriptors.length === 0 ? 0 : descriptors[descriptors.length - 1]!.last;
    return {
      head,
      confirmed,
      read: (after, limit) => this.readReplay(descriptors, head, after, limit),
    };
  }

  private readReplay(
    descriptors: { first: number; last: number }[],
    head: number,
    after: number,
    limit: number,
  ): Entry[] {
    if (limit <= 0 || after >= head) return [];
    const end = Math.min(head, after + limit);
    const out: Entry[] = [];
    let next = after + 1;
    while (next <= end) {
      const segment = descriptors.find((item) => next >= item.first && next <= item.last);
      if (segment !== undefined) {
        const row = this.sql(
          "SELECT entries FROM account_checkpoint_segments WHERE first_version = ?",
          segment.first,
        )[0];
        if (row === undefined) throw new Error(`missing account checkpoint segment ${segment.first}`);
        let entries: unknown;
        try {
          entries = JSON.parse(String(row.entries));
        } catch {
          throw new Error(`invalid account checkpoint segment ${segment.first}`);
        }
        if (!Array.isArray(entries) || entries.length !== segment.last - segment.first + 1) {
          throw new Error(`invalid account checkpoint segment ${segment.first}`);
        }
        const offset = next - segment.first;
        const take = Math.min(segment.last - next + 1, end - next + 1);
        for (let i = 0; i < take; i++) out.push(entries[offset + i] as Entry);
        next += take;
        continue;
      }
      const rows = this.sql(
        "SELECT version, entry FROM authz_log WHERE version >= ? AND version <= ? ORDER BY version",
        next,
        end,
      );
      for (const row of rows) {
        if (Number(row.version) !== next) {
          throw new Error(`incomplete account log at version ${next}`);
        }
        try {
          out.push(JSON.parse(String(row.entry)) as Entry);
        } catch {
          throw new Error(`invalid account log entry at version ${next}`);
        }
        next++;
      }
      if (next <= end) throw new Error(`incomplete account log at version ${next}`);
    }
    return out;
  }
}
