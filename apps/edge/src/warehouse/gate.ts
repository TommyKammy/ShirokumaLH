// ウェアハウスのDOの、文を実行に移す門（段階0の計画07。仕様書 §4.3の13「ウェアハウスで実行する文」）。
//
// 文は (1) 同時実行の枠を待つ（キュー） → (2) エンジン（Container）が動いているのを確かめる → (3) 認可を確定する
// → (4) エンジンに送る、の順に進む。(3)と(4)の間にawaitを挟まない。(3)より後のawaitで別の要求が権限を
// 変えても、その文は(3)の時点で始まったものとして扱う（Snowflakeと同じく、実行中の文は止めない）。
//
// (3) 認可の確定:
//   - 写し（core.wasm）を、Account DOの記録で追いつかせてから、名前の解決と認可（bind）を行う。
//   - 照合のための sync は、待っている文がすべて門に着いた後で送る。だから、REVOKEが成功を返した後に門に
//     着いた文は、必ず取り消し後の版で判定される（キューで待った文も、キューを出た後で判定する）。
//   - 待っている文はまとめて1回の照合で判定する（DO間の往復を文の数だけ増やさない）。写しを変えるのと判定
//     するのは、この1つのループだけが行う（DOは外部のI/Oを待つ間に別の要求を進めるので、写しの更新と判定の
//     間に別の要求が割り込まないようにする）。
//   - 記録はページで取る。取り終えた時点で、Account DOの版（head）が写しの版より進んでいれば取り直す。
//   - Account DOと通信できない・時間内に答えない場合は拒否する（AUTHORIZATION_UNAVAILABLE。古い写しで許可しない）。
import { CoreFailure, CoreTrap, CoreWasm, edgeError, random128 } from "../core/wasm";
import type { Capability, ResultSet, SyncPage, WarehouseRequest } from "../core/types";

export interface AccountPort {
  sync(after: number, limit: number): Promise<SyncPage>;
}

export interface EnginePort {
  /** Containerを動いている状態にする（起動を待つ）。 */
  ensureRunning(): Promise<void>;
  /** 束縛した文を送る。呼んだ時点で送り始める（実行の開始）。 */
  execute(request: WarehouseRequest): Promise<Response>;
}

export interface GateOptions {
  /** 同時に実行する文の数。超えた文はキューで待つ。 */
  maxConcurrent: number;
  /** 1回の sync で取る記録の数。 */
  pageSize: number;
  /** Account DOの応答を待つ時間。 */
  syncTimeoutMs: number;
}

export const DEFAULT_GATE_OPTIONS: GateOptions = { maxConcurrent: 4, pageSize: 500, syncTimeoutMs: 5_000 };

export type GateResult =
  | { kind: "engine"; response: Response; version: number }
  | { kind: "rows"; rows: ResultSet; version: number }
  | { kind: "redirect"; warehouse: string };

interface Waiting {
  session: string;
  sql: string;
  /** トークンのスコープが許す能力（なければ制限しない）。 */
  allowed: Capability[] | undefined;
  /** 測定用: 認可の確定まで行い、エンジンには送らない。 */
  probe: boolean;
  resolve(r: Admitted): void;
  reject(e: unknown): void;
}

type Admitted =
  | { kind: "started"; response: Promise<Response>; version: number }
  | { kind: "rows"; rows: ResultSet; version: number }
  | { kind: "redirect"; warehouse: string }
  | { kind: "probe"; version: number };

/** 数を数えるだけのセマフォ（先着順）。 */
class Slots {
  private used = 0;
  private readonly waiters: (() => void)[] = [];
  constructor(private readonly max: number) {}
  async acquire(): Promise<void> {
    if (this.used < this.max) {
      this.used++;
      return;
    }
    await new Promise<void>((r) => this.waiters.push(r));
  }
  release(): void {
    const next = this.waiters.shift();
    if (next !== undefined) next();
    else this.used--;
  }
  /** 使っている枠も、待っている要求もない。 */
  get idle(): boolean {
    return this.used === 0 && this.waiters.length === 0;
  }
}

function withTimeout<T>(p: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`no answer in ${ms} ms`)), ms);
  });
  return Promise.race([p, timeout]).finally(() => clearTimeout(timer));
}

export class WarehouseGate {
  private replica: CoreWasm | undefined;
  private version = 0;
  private readonly slots: Slots;
  private waiting: Waiting[] = [];
  private admitting = false;
  /** 測定用: 照合の回数。 */
  syncs = 0;

  constructor(
    private readonly module: WebAssembly.Module,
    /** このウェアハウスの名前（大文字の識別子）。 */
    readonly warehouse: string,
    private readonly account: AccountPort,
    private readonly engine: EnginePort,
    private readonly options: GateOptions = DEFAULT_GATE_OPTIONS,
  ) {
    this.slots = new Slots(options.maxConcurrent);
  }

  /**
   * 文を実行する。エンジンが応答するまで枠を使う。`redirected` は、ほかのウェアハウスのDOから送り直された文
   * （手元の写しでの早い送り直しをしない。古い写しどうしで送り合わないように）。
   */
  async submit(session: string, sql: string, redirected = false, allowed?: Capability[]): Promise<GateResult> {
    await this.slots.acquire();
    let released = false;
    const release = () => {
      if (!released) {
        released = true;
        this.slots.release();
      }
    };
    try {
      // 起動の前の確認（Containerを起こすかどうかだけを決める。最終的な許可は起動の後の照合）。
      // まず手元の写しで、照合もawaitもせずに束縛を試す。通れば起動する（写しが古いと、取り消された直後の
      // 文で一度起こしてしまうことがあるが、起動の後の照合で拒否する）。通らない・写しがない場合は、照合した
      // 版で確かめてから起こす。知らないセッションや権限のない文では、Containerを起こさない。
      const local = this.localCheck(session, sql, allowed);
      if (local.kind === "redirect" && !redirected) {
        release();
        return local;
      }
      if (local.kind !== "ok") {
        const pre = await this.admit(session, sql, true, allowed);
        if (pre.kind === "rows" || pre.kind === "redirect") {
          release();
          return pre;
        }
      }
      await this.engine.ensureRunning();
      const admitted = await this.admit(session, sql, false, allowed);
      if (admitted.kind === "probe") throw edgeError("INTERNAL_ERROR", "unexpected probe");
      if (admitted.kind !== "started") {
        release();
        return admitted;
      }
      // エンジンは結果を作り終えてから応答する（crates/server の POST /v1/statements）ので、応答が来たら枠を返す。
      const response = await admitted.response;
      release();
      return { kind: "engine", response, version: admitted.version };
    } catch (e) {
      release();
      throw e;
    }
  }

  /** 手元の写しだけでの確認（awaitしない）。 */
  private localCheck(session: string, sql: string, allowed: Capability[] | undefined): { kind: "ok" } | { kind: "redirect"; warehouse: string } | { kind: "unknown" } {
    if (this.replica === undefined || this.version === 0) return { kind: "unknown" };
    try {
      const w = this.replica.call({ op: "session", session }).warehouse;
      if (w === null) return { kind: "unknown" };
      if (w !== this.warehouse) return { kind: "redirect", warehouse: w };
      const { bound } = this.replica.call({ op: "bind", session, sql, operation: random128(), ...(allowed ? { allowed } : {}) });
      return bound.kind === "request" ? { kind: "ok" } : { kind: "unknown" };
    } catch {
      // 写しが壊れていれば、照合（catchUp）が作り直す。
      return { kind: "unknown" };
    }
  }

  /**
   * 測定用（計画07の測定方法の経路(2)）: 版の照合と認可の確定まで行い、エンジンには送らずに版を返す。
   * `check` が偽なら何もせずに返す（照合を外した側。DO間の往復の数は同じにしない）。キューと起動は通らない。
   */
  async probe(session: string, sql: string, check: boolean): Promise<number> {
    if (!check) return this.version;
    const a = await this.admit(session, sql, true, undefined);
    if (a.kind === "probe" || a.kind === "rows") return a.version;
    if (a.kind === "redirect") throw edgeError("NO_CURRENT_WAREHOUSE", `the session uses ${a.warehouse}`);
    throw edgeError("INTERNAL_ERROR", "a probe must not start");
  }

  private admit(session: string, sql: string, probe: boolean, allowed: Capability[] | undefined): Promise<Admitted> {
    return new Promise<Admitted>((resolve, reject) => {
      this.waiting.push({ session, sql, probe, allowed, resolve, reject });
      if (!this.admitting) void this.admitLoop();
    });
  }

  private async admitLoop(): Promise<void> {
    this.admitting = true;
    try {
      while (this.waiting.length > 0) {
        // ここで取り出した文は、すべてこの後に送る sync より前に門に着いている。
        const batch = this.waiting;
        this.waiting = [];
        let replica: CoreWasm;
        try {
          replica = await this.catchUp();
        } catch (e) {
          const err =
            e instanceof CoreFailure
              ? e
              : edgeError(
                  "AUTHORIZATION_UNAVAILABLE",
                  `The authorization source (Account DO) is unavailable: ${e instanceof Error ? e.message : String(e)}`,
                );
          for (const w of batch) w.reject(err);
          continue;
        }
        // 判定と送信の間にawaitを挟まない。
        for (const w of batch) {
          try {
            w.resolve(this.bindAndStart(replica, w));
          } catch (e) {
            if (e instanceof CoreTrap) this.reset();
            w.reject(e instanceof CoreTrap ? edgeError("INTERNAL_ERROR", e.message) : e);
          }
        }
      }
    } finally {
      this.admitting = false;
    }
  }

  private bindAndStart(replica: CoreWasm, w: Waiting): Admitted {
    const info = replica.call({ op: "session", session: w.session });
    if (info.warehouse === null) {
      throw edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session.");
    }
    if (info.warehouse !== this.warehouse) return { kind: "redirect", warehouse: info.warehouse };
    const { version, bound } = replica.call({
      op: "bind",
      session: w.session,
      sql: w.sql,
      operation: random128(),
      ...(w.allowed ? { allowed: w.allowed } : {}),
    });
    if (bound.kind === "done") return { kind: "rows", rows: bound.rows, version };
    if (w.probe) return { kind: "probe", version };
    return { kind: "started", response: this.engine.execute(bound.request), version };
  }

  /** 写しをAccount DOの今の版まで進める。 */
  private async catchUp(): Promise<CoreWasm> {
    this.replica ??= new CoreWasm(this.module);
    this.syncs++;
    for (;;) {
      const page = await withTimeout(this.account.sync(this.version, this.options.pageSize), this.options.syncTimeoutMs);
      const replica: CoreWasm = this.replica ?? new CoreWasm(this.module);
      this.replica = replica;
      for (const entry of page.entries) {
        let r;
        try {
          r = replica.call({ op: "apply", entry });
        } catch (e) {
          this.reset();
          throw edgeError("INTERNAL_ERROR", `the replica diverged at version ${this.version + 1}: ${String(e)}`);
        }
        if (!r.changed || r.version !== this.version + 1) {
          this.reset();
          throw edgeError("INTERNAL_ERROR", `the replica diverged at version ${this.version + 1}`);
        }
        this.version = r.version;
      }
      if (this.version > page.head) {
        // Account DOの記録が短くなった（作り直された）。写しを捨てて最初から取り直す。
        this.reset();
        continue;
      }
      // 取り終えた時点で、取得中に版が進んでいれば取り直す。
      if (this.version === page.head) return replica;
      if (page.entries.length === 0) throw edgeError("INTERNAL_ERROR", "the account returned no entries before its head");
    }
  }

  private reset(): void {
    this.replica = undefined;
    this.version = 0;
  }

  /** 実行中・キューで待っている・判定中の文がない（捨ててよい）。 */
  isIdle(): boolean {
    return this.slots.idle && this.waiting.length === 0 && !this.admitting;
  }

  /** 写しの版（テスト・測定用）。 */
  replicaVersion(): number {
    return this.version;
  }
}
