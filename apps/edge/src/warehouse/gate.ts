import type { EdgeTiming } from "../query/timing";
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
//
// (2) 実体の起動・停止（計画1A-03のステップ1。仕様書 §6.3）:
//   - 状態の正本はカタログ（Account DO）。門は実体（Container・プロセス）を起動・停止し、起きた事実（準備完了・
//     停止完了・自動停止・クエリの到着）を Account DO に記録として知らせる。だから `SHOW WAREHOUSES` が実体を映す。
//   - 判断はいつも、Account DO から読み直した今の状態で行う（`sync`）。起動・停止は1つずつ行う。
//   - 実体が動いていると分かっている間は、文ごとに Account DO に聞かない（`ensureRunning` だけ。止まっていれば
//     起動し直す）。停止中なら、クエリの到着を知らせて自動起動する（`AUTO_RESUME = FALSE` なら WAREHOUSE_SUSPENDED）。
//   - 最後の文が終わってから `AUTO_SUSPEND` 秒で自動停止する（タイマーはDOのalarm・Nodeの setTimeout）。
//   - 制御プレーンの文（SHOW・USE・DESCRIBE など）はここを通らないので、ウェアハウスを起動しない。
//
// サイズとサイズの変更（計画1A-03のステップ3。仕様書 §6.2）:
//   - 実体はサイズごとに別（WorkersはサイズごとのContainerのDO、ネイティブ版はサイズごとのプロセス）。EnginePort は
//     サイズを受け取る。文は門を通った時点のサイズに結び付け、そのサイズのインスタンスで最後まで実行する。
//   - `RESIZING` では新しいサイズのインスタンスを起動し、新しい文をそちらへ送る（`resize_switched`）。前のサイズの
//     インスタンスは、実行中の文が終わったら止める（`previous_stopped`）。その間は2つのインスタンスが同時に動くので、
//     カタログがその時間を数えて `SHOW WAREHOUSES` に出す。
//   - 費用の上限（Budget DO の同時に起動できる数）で2つ目を起動できなければ、前のサイズの文が終わるのを待ち（新しい文は
//     待たせる）、止めてから新しいサイズを起動する（`resize_ready`）。
//   - 新しいサイズを起動できなければ（費用の上限で許されないサイズなど）、`resize_failed` を知らせて元のサイズに戻る。
//
// 費用の上限（計画1A-03のステップ4。仕様書 §6.4。metered.ts）:
//   - 起動の前にアカウントに許可を求め、止めたら知らせる（同時に動く数・1日の実行時間）。書き込みが書いたバイト数を
//     保存量に足し、上限に達したら写しが書き込みの文を束縛しない（RESOURCE_LIMIT_EXCEEDED）。
//   - 1日の実行時間は、許可の `renew_at` にalarmで確かめ直し、使い切っていたら実行中の文を終えてから止める。
//
// (1) 同時実行・キュー・時間の上限・中断（計画1A-03のステップ2。仕様書 §5.3、§6.1、§6.3）:
//   - 同時に実行する文の数は、ウェアハウスの `MAX_CONCURRENCY_LEVEL`（カタログから読み直すたびに合わせる）。
//   - キューで `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` を超えて待った文は QUEUE_TIMEOUT。値は写しのセッションと
//     ウェアハウスの小さい方（キューに入る前に、写しを照合してから読む）。
//   - 文には問い合わせIDと `STATEMENT_TIMEOUT_IN_SECONDS` を付けて送り、エンジンが時間の上限で中断する
//     （STATEMENT_TIMEOUT）。時間は認可を確定した版で決める。
//   - `ABORT ALL QUERIES` は、キューの文と、認可の確定を待つ文を QUERY_CANCELLED にし、エンジンに送った文は
//     エンジンに中断を頼む。エンジンを使う処理（`use`。CREATE TABLE のIceberg側の作成など）は中断しない。
import { CoreFailure, CoreTrap, CoreWasm, type StatementActor, checkActor, edgeError, random128 } from "../core/wasm";
import { checkDeadline, deadlineError, expiredDeadline, minDeadline, scheduleDeadline } from "../mcp/deadline";
import type {
  Capability,
  InstanceGrant,
  InsertEngineRequest,
  InsertExecution,
  MlAction,
  ResultSet,
  StageAccess,
  SyncPage,
  WarehouseInfo,
  WarehouseReport,
  WarehouseRequest,
} from "../core/types";
import { type MeteredEngine, type UsagePort, meteredEngine } from "./metered";
import {
  attachResults,
  loadCachedResult,
  missingPage,
  publishCacheHit,
  savedView,
  type PageObjects,
} from "../query/store";
import { resultCacheKey, resultFingerprint, type SavedQueryAccess } from "../query/authorization";
import { ARROW_STREAM, decodeActiveQueryScope, decodeGateSubmitSession } from "../wire";
import type { PoolPort } from "./pool";

interface BindingReader {
  call<R extends Extract<import("../core/types").CoreRequest, { op: "session" | "bind" }>>(request: R): import("../core/types").CoreReply<R>;
}

export interface AccountPort extends UsagePort {
  readonly localReader?: BindingReader;
  readLease?(query: string, active: boolean, owner?: string): Promise<void>;
  pendingReads?(owner: string): Promise<string[]>;
  auditNamespace?(): Promise<string>;
  reserveSequences?(ids: Record<string, number>): Promise<import("../core/types").SequenceRanges>;
  sync(after: number, limit: number): Promise<SyncPage>;
  /** オブジェクトIDのウェアハウスの今の状態（なければ null。削除・置き換えの後）。 */
  warehouse(id: string): Promise<WarehouseInfo | null>;
  /** 実体の出来事を記録し、記録の後の状態を返す。`gate` は知らせる門（オブジェクトID）。 */
  warehouseEvent(id: string, event: WarehouseReport, gate: string): Promise<WarehouseInfo>;
  /** 動いているインスタンスが、1日の実行時間の上限の中で続けてよいか（費用の上限）。 */
  instanceRenew(): Promise<InstanceGrant>;
}

/**
 * ウェアハウスの実体（サイズごとのインスタンス）。`size` はウェアハウスのサイズの名前（`XSMALL` など）。
 */
export interface EnginePort {
  /**
   * そのサイズのインスタンスを動いている状態にする（起動を待つ）。動いていれば何もしない。費用の上限で、もう1つの
   * インスタンスを起動できなければ InstanceLimit を投げる。
   */
  ensureRunning(size: string): Promise<void>;
  /** そのサイズのインスタンスを止める。止まっていれば何もしない。 */
  stop(size: string): Promise<void>;
  /** 束縛した文を、そのサイズのインスタンスに送る。呼んだ時点で送り始める（実行の開始）。 */
  execute(size: string, request: WarehouseRequest): Promise<Response>;
  /** 応答ヘッダーに載らない大きさの内部プロファイルを、同じ実体から取り出す。 */
  profile?(size: string, queryId: string): Promise<string | null>;
  checkMappingPins(size: string, pins: string): Promise<boolean>;
  /** 送った文（`request.query_id`）を中断する。文より先に着いても、後から着いた文を中断する。 */
  cancel(size: string, queryId: string, reason?: "abort" | "monitor"): Promise<void>;
  /**
   * 待機プールの実体 `slot`（pool.ts）を、このサイズの実体にする。以後そのサイズの要求はその実体へ送り、止めたら元に
   * 戻す。待機プールを使わない実体は持たない。
   */
  adopt?(size: string, slot: string): Promise<void>;
  /** そのサイズのインスタンスが動いているか（門が作り直された後に、待機プールから引き取ってよいか確かめる）。 */
  isRunning?(size: string): Promise<boolean>;
}

/** 使えるウェアハウスのサイズ（crates/core の WarehouseSize::available）。実体が分からないときに、すべて止める。 */
export const WAREHOUSE_SIZES = ["XSMALL", "SMALL", "MEDIUM"] as const;

/**
 * 費用の上限（同時に起動できるインスタンスの数。アカウントの上限と Budget DO）で、もう1つのインスタンスを起動できない。
 * 門の外へ出たら RESOURCE_LIMIT_EXCEEDED として返る（仕様書 §6.4）。
 */
export class InstanceLimit extends CoreFailure {
  constructor(detail: string) {
    super({ code: "RESOURCE_LIMIT_EXCEEDED", sqlstate: "53000", status: 429, message: `the warehouse could not start: ${detail}` });
  }
}

/** 自動停止のタイマー（DOのalarm、Nodeの setTimeout）。時刻はミリ秒。 */
export interface GateTimer {
  set(at: number): void;
  clear(): void;
}

export interface GateOptions {
  /** 同時に実行する文の数の初めの値。ウェアハウスの `MAX_CONCURRENCY_LEVEL` を読んだら、その値にする。 */
  maxConcurrent: number;
  /** 1回の sync で取る記録の数。 */
  pageSize: number;
  /** Account DOの応答を待つ時間。 */
  syncTimeoutMs: number;
  /**
   * ウェアハウスの時間のパラメータ（`AUTO_SUSPEND`・`STATEMENT_TIMEOUT_IN_SECONDS`・
   * `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS`）の1秒の長さ（ミリ秒）。開発用に縮める（契約テスト）。
   */
  autoSuspendUnitMs?: number;
}

export const DEFAULT_GATE_OPTIONS: GateOptions = { maxConcurrent: 8, pageSize: 500, syncTimeoutMs: 5_000 };

/** 変数 `DEV_WAREHOUSE_SECOND_MS`（`AUTO_SUSPEND` の1秒の長さ。開発用に契約テストで縮める）。 */
export function autoSuspendUnitMs(value: string | undefined): number | undefined {
  const v = Number(value ?? "");
  return Number.isFinite(v) && v > 0 ? v : undefined;
}

/** 自動停止の判断に失敗したときに、もう一度判断するまでの秒数。 */
const ALARM_RETRY_SECONDS = 30;

/** setTimeout に渡せる最長の時間（ミリ秒）。 */
export const MAX_TIMEOUT_MS = 2_147_483_647;

/** setTimeout によるタイマー（Nodeとテスト）。 */
export function timeoutTimer(fire: () => void, now: () => number = Date.now): GateTimer {
  let handle: ReturnType<typeof setTimeout> | undefined;
  return {
    set(at) {
      clearTimeout(handle);
      // setTimeout は2^31-1ミリ秒（約24.8日）より長い時間を1ミリ秒にしてしまう。上限で起こし、残りは
      // 自動停止の判断（期限の前なら予定し直す）に任せる。
      handle = setTimeout(fire, Math.min(MAX_TIMEOUT_MS, Math.max(0, at - now())));
      (handle as { unref?: () => void }).unref?.();
    },
    clear() {
      clearTimeout(handle);
      handle = undefined;
    },
  };
}

/** 起動・停止の判断のきっかけ。`switch` は、待っていたサイズの切り替えを門が自分で進める。 */
type Cause = "query" | "reconcile" | "alarm" | "switch";

export type GateResult =
  | {
      kind: "engine";
      queryId: string;
      request: WarehouseRequest;
      response: Response;
      version: number;
      timing?: EdgeTiming;
      profile?: string;
      /** 結果キャッシュのヒット。新しいIDの保存に使う内部情報で、公開応答には出さない。 */
      cache?: {
        access: SavedQueryAccess;
        expires: number;
        dataId: string;
        profile?: string;
      };
    }
  | { kind: "rows"; rows: ResultSet; version: number; show?:string }
  | { kind: "redirect"; warehouse: string };

/** ヒット時に元の読み取り列だけを残し、走査量の計測値は再計上しない。 */
function cacheHitProfile(original?: string): string | undefined {
  if (!original) return undefined;
  try {
    const value = JSON.parse(original) as { access?: unknown };
    if (value && typeof value === "object" && value.access !== undefined) {
      return JSON.stringify({ nodes: [], truncated: false, access: value.access });
    }
  } catch {
    // 旧い内部プロファイルは再利用しない。
  }
  return undefined;
}

/** ヘッダーの値は ByteString でなければならないため、非ASCIIや長い値は内部経路で渡す。 */
function profileHeaderSafe(profile: string): boolean {
  return profile.length <= 6000 && /^[\x20-\x7E]*$/.test(profile);
}

/** 門に着いた文（中断の対象）。 */
interface Run {
  objects?: PageObjects;
  actor?: StatementActor;
  auditNamespace?: string;
  user?: string;
  tag?: string;
  /** 通常SQLを発行した認証済みセッションの鍵（照合専用。応答・監査に含めない）。 */
  session?: string;
  /** 文ごとの照合補助ID（通常SQLのsubmitだけ。クエリID・権限判定には使わない）。 */
  clientRequestId?: string;
  /** WarehouseGate.submitを通る通常SQL。AI・内部読み取り・書き込みと分ける。 */
  normalSql?: boolean;
  startedAt?: number;
  sentAt?: number;
  /** 問い合わせID（エンジンでの中断に使う）。 */
  id: string;
  /** `ABORT ALL QUERIES` で中断する。 */
  abort: AbortController;
  /** エンジンに送った。 */
  sent: boolean;
  /** キューに入った時刻（エンジンの待ち行列で待てる残りの時間に使う）。 */
  queuedSince?: number;
  /** 文を送ったインスタンスのサイズ。 */
  size?: string | undefined;
  /** MCPのツール呼び出しの期限（絶対時刻。内部のみ）。 */
  deadlineMs?: number;
  /** 期限到来でこの文のエンジン中断を一度だけ依頼した。 */
  deadlineCancelSent?: boolean;
}

interface Waiting {
  /** 保存結果の再取得だけは元の文の時刻で履歴を束縛する。 */
  startedMs: number | undefined;
  session: string;
  sql: string;
  /** 送るインスタンスのサイズ（門を通った時点のサイズ）。 */
  size: string | undefined;
  /** 中断できる文（エンジンに送る文）。 */
  run: Run | undefined;
  /** トークンのスコープが許す能力（なければ制限しない）。 */
  allowed: Capability[] | undefined;
  /** 直接参照ステージの一時的な束縛（ステージSELECTのみ）。 */
  stageAccess: StageAccess | undefined;
  /** 内部のML学習・推論指定（AccountServiceのML経路だけが渡す）。 */
  ml: MlAction | undefined;
  /** 測定用: 認可の確定まで行い、エンジンには送らない。 */
  probe: boolean;
  resolve(r: Admitted): void;
  reject(e: unknown): void;
}

type Admitted =
  | { kind: "started"; response: Promise<Response>; request: WarehouseRequest; version: number }
  | { kind: "rows"; rows: ResultSet; version: number; show?:string }
  | { kind: "redirect"; warehouse: string }
  | { kind: "probe"; version: number; request: WarehouseRequest };

/** 数を数えるだけのセマフォ（先着順）。上限は変えられ、待つ時間の上限と中断がある。 */
class Slots {
  private used = 0;
  private readonly waiters: (() => void)[] = [];
  constructor(private max: number) {}

  /** 上限を変える。増えたら、待っている要求に枠を渡す。減ったら、使っている枠が返るのを待って減らす。 */
  setMax(max: number): void {
    this.max = Math.max(1, max);
    while (this.used < this.max && this.waiters.length > 0) {
      this.used++;
      this.waiters.shift()?.();
    }
  }

  /** 枠を取る。`timeoutMs`（0は無制限）を過ぎたら `timeoutError`、`signal` で中断したらその理由で失敗する。 */
  acquire(options: { timeoutMs?: number; timeoutError?: () => unknown; signal?: AbortSignal } = {}): Promise<void> {
    const { timeoutMs = 0, timeoutError, signal } = options;
    if (signal?.aborted === true) return Promise.reject(signal.reason);
    if (this.used < this.max && this.waiters.length === 0) {
      this.used++;
      return Promise.resolve();
    }
    return new Promise<void>((resolve, reject) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const cleanup = () => {
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
      };
      const grant = () => {
        cleanup();
        resolve();
      };
      const drop = (e: unknown) => {
        const i = this.waiters.indexOf(grant);
        if (i < 0) return;
        this.waiters.splice(i, 1);
        cleanup();
        reject(e);
      };
      const onAbort = () => drop(signal?.reason);
      this.waiters.push(grant);
      if (timeoutMs > 0) {
        // setTimeout は2^31-1ミリ秒（約24.8日）より長い時間を1ミリ秒にしてしまう。上限ごとに起きて、期限を確かめる。
        const deadline = Date.now() + timeoutMs;
        const arm = () => {
          const left = deadline - Date.now();
          if (left <= 0) drop(timeoutError?.() ?? new Error("queue timeout"));
          else timer = setTimeout(arm, Math.min(MAX_TIMEOUT_MS, left));
        };
        arm();
      }
      signal?.addEventListener("abort", onAbort);
    });
  }

  release(): void {
    if (this.used <= this.max) {
      const next = this.waiters.shift();
      if (next !== undefined) {
        next();
        return;
      }
    }
    this.used--;
  }
  /** 待たずに枠を取れる。 */
  get free(): boolean {
    return this.used < this.max && this.waiters.length === 0;
  }

  /** 使っている枠も、待っている要求もない。 */
  get idle(): boolean {
    return this.used === 0 && this.waiters.length === 0;
  }
}

/** 本文を読み終えた・取り消した・失敗したときに一度だけ `done` を呼ぶ応答にする。 */
function untilBodyDone(response: Response, done: () => void): Response {
  let finished = false;
  const finish = () => {
    if (!finished) {
      finished = true;
      done();
    }
  };
  const body = response.body;
  if (body === null) {
    finish();
    return response;
  }
  const reader = body.getReader();
  const stream = new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const { done: end, value } = await reader.read();
        if (end) {
          controller.close();
          finish();
        } else {
          controller.enqueue(value);
        }
      } catch (e) {
        finish();
        controller.error(e);
      }
    },
    async cancel(reason) {
      finish();
      await reader.cancel(reason);
    },
  });
  return new Response(stream, { status: response.status, statusText: response.statusText, headers: response.headers });
}

/** キューで待てる時間の上限を超えた。 */
function monitorLimit(block: "SUSPEND" | "SUSPEND_IMMEDIATE"): CoreFailure {
  return edgeError(
    "RESOURCE_LIMIT_EXCEEDED",
    block === "SUSPEND_IMMEDIATE"
      ? "The warehouse is suspended because its resource monitor reached the SUSPEND_IMMEDIATE threshold."
      : "The warehouse is suspended because its resource monitor reached the SUSPEND threshold.",
  );
}

function queueTimeout(): CoreFailure {
  return edgeError(
    "QUEUE_TIMEOUT",
    "The statement waited in the warehouse queue longer than STATEMENT_QUEUED_TIMEOUT_IN_SECONDS and was cancelled.",
  );
}

function deferred(): { promise: Promise<void>; resolve: () => void } {
  let resolve!: () => void;
  const promise = new Promise<void>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function withTimeout<T>(p: Promise<T>, ms: number): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`no answer in ${ms} ms`)), ms);
  });
  return Promise.race([p, timeout]).finally(() => clearTimeout(timer));
}

interface GateWait {
  deadline?: number;
  signal?: AbortSignal;
  timeoutError?: () => unknown;
}

/** ウェアハウスのキューの上限とツールの期限の早い方に、対応するエラーを返す。 */
function waitLimit(
  queueDeadline: number | undefined,
  toolDeadline: number | undefined,
  queueError: () => unknown,
): { deadline: number | undefined; timeoutError: () => unknown } {
  const deadline = minDeadline(queueDeadline, toolDeadline);
  const queueFirst = queueDeadline !== undefined && (toolDeadline === undefined || queueDeadline <= toolDeadline);
  return { deadline, timeoutError: queueFirst ? queueError : deadlineError };
}

function throwIfAborted(run: Run | undefined): void {
  if (run?.abort.signal.aborted === true) throw run.abort.signal.reason;
}

/** エンジンに渡す実行・待ち行列の上限。期限があれば送信時点の残り時間で切り直す。 */
function engineTimeLimits(
  statementTimeoutSeconds: number,
  queuedTimeoutSeconds: number,
  secondMs: number,
  run: Run | undefined,
  toolDeadline: number | undefined,
  now: number,
): { timeoutMs: number; queueTimeoutMs: number } {
  let timeoutMs = statementTimeoutSeconds * secondMs;
  let queueTimeoutMs = queuedTimeoutSeconds > 0
    ? Math.max(1, queuedTimeoutSeconds * secondMs - (now - (run?.queuedSince ?? now)))
    : 0;
  if (run !== undefined && toolDeadline !== undefined) {
    const left = toolDeadline - now;
    if (left <= 0) throw deadlineError();
    timeoutMs = timeoutMs > 0 ? Math.min(timeoutMs, left) : left;
    queueTimeoutMs = queueTimeoutMs > 0 ? Math.min(queueTimeoutMs, left) : left;
  }
  if (timeoutMs > 0) timeoutMs = Math.max(1, Math.floor(timeoutMs));
  if (queueTimeoutMs > 0) queueTimeoutMs = Math.max(1, Math.floor(queueTimeoutMs));
  return { timeoutMs, queueTimeoutMs };
}

export class WarehouseGate {
  private replica: CoreWasm | undefined;
  private version = 0;
  private readonly slots: Slots;
  private waiting: Waiting[] = [];
  private admitting = false;
  /** 測定用: 照合の回数。 */
  syncs = 0;
  /**
   * 実体。オブジェクトIDを持てば、そのウェアハウスのために動いている。null は止めた。undefined は分からない
   * （DOが作り直された後。動いているかもしれない）。
   */
  private instance: string | null | undefined = undefined;
  /** SUSPENDING で文が残っている。最後の文が終わったら止める。 */
  private draining = false;
  /** 門に着いた文・処理の通し番号。 */
  private arrivals = 0;
  /** SUSPENDING で止める前に流し切る、キューで待っていた文・処理の番号の上限（仕様書 §6.3）。 */
  private drainBefore = 0;
  /** 新しい文を送るインスタンスのサイズ（`instance` が動いている間）。 */
  private size: string | undefined;
  /** サイズの変更の前のサイズで、まだ止めていないインスタンス（実行中の文が終わったら止める）。 */
  private readonly previous = new Set<string>();
  /**
   * 門を作り直した後（動いているサイズが分からない）に起動したとき、ほかのサイズで残っているかもしれないインスタンス
   * （ネイティブ版は門を捨ててもプロセスを残す。WorkersはDOが作り直される）。文を待たせずに、後で止める。
   */
  private readonly orphans = new Set<string>();
  /** 前のサイズをすべて止めたが、まだ Account DO に知らせていない（同時に動いた時間の終わり）。 */
  private overlapUnreported = false;
  /** サイズごとの、門を通ってまだ終わっていない文・処理の数。 */
  private readonly inflight = new Map<string, number>();
  /** 費用の上限で2つ目を起動できず、前のサイズの文が終わるのを待っている。新しい文はこれを待つ。 */
  private switchWait: { promise: Promise<void>; resolve: () => void } | undefined;
  /** 失敗した判断をもう一度行う時刻（retryAlarm）。自動停止の予定で消さない。 */
  private retryAt: number | null = null;
  /** 門に着いて、まだ終わっていない文（`ABORT ALL QUERIES` の対象）。 */
  private readonly runs = new Set<Run>();
  /** 文の後にエッジが内部プロファイルを取り出す。取り出したら消す。 */
  private readonly profiles = new Map<string, string>();
  takeProfile(queryId: string): string | null {
    const profile = this.profiles.get(queryId) ?? null;
    this.profiles.delete(queryId);
    return profile;
  }
  private rememberProfile(queryId: string, profile: string): void {
    this.profiles.set(queryId, profile);
    while (this.profiles.size > 128) {
      const first = this.profiles.keys().next().value;
      if (first === undefined) break;
      this.profiles.delete(first);
    }
  }
  /** メッセージに出すウェアハウスの名前（最後に知った名前。知るまではオブジェクトID）。 */
  private label: string;
  /** カタログの `MAX_CONCURRENCY_LEVEL` を読んだ（読むまでは枠を渡さない）。 */
  private limitKnown = false;
  private limitLoading: Promise<void> | undefined;
  private autoSuspendSec: number | null = null;
  private lastActivity: number;
  private life: Promise<unknown> = Promise.resolve();
  private lifeBusy = 0;
  private timerArmed = false;
  private disposed = false;
  private readonly timer: GateTimer;
  /** 1日の実行時間を確かめ直す時刻（費用の上限。動いている間だけ）。 */
  private renewAt: number | null = null;
  /** 実体（費用の上限を掛けたもの。metered.ts）。 */
  private readonly engine: MeteredEngine;
  /** 1日の実行時間を使い切って止めた（止める途中）。新しいクエリで起動し直さない（日が変われば戻る）。 */
  private exhausted = false;
  /** Resource Monitor の停止動作（新規実行・再開を拒否し、必要なら実行中の文を中断する）。 */
  private monitorBlock: "SUSPEND" | "SUSPEND_IMMEDIATE" | null = null;

  constructor(
    private readonly module: WebAssembly.Module,
    /** このウェアハウスのオブジェクトID（32桁の16進。改名の後も同じ門。置き換えたウェアハウスは別の門）。 */
    readonly warehouse: string,
    private readonly account: AccountPort,
    engine: EnginePort,
    private readonly options: GateOptions = DEFAULT_GATE_OPTIONS,
    timer?: GateTimer,
    private readonly now: () => number = Date.now,
    /** 待機プール（仕様書 §6.3。なければ使わない）。 */
    pool?: PoolPort,
  ) {
    // 費用の上限の知らせも、ほかの問い合わせと同じ時間で打ち切る（答えない Account DO で起動・停止・文の応答を止めない）。
    const usage: UsagePort = {
      instanceStart: (instance, size, replaces) => this.ask(() => account.instanceStart(instance, size, replaces)),
      instanceStop: (instance) => this.ask(() => account.instanceStop(instance)),
      gateInstanceStop: (gate, size) => this.ask(() => account.gateInstanceStop(gate, size)),
      storageAdded: (bytes) => this.ask(() => account.storageAdded(bytes)),
    };
    this.engine = meteredEngine(
      engine,
      usage,
      warehouse,
      () => warehouse,
      (at) => this.noteRenew(at),
      () => this.retryAlarm(),
      pool,
    );
    this.label = warehouse;
    this.slots = new Slots(options.maxConcurrent);
    // DOのalarmは失敗すると Workers が再試行する。setTimeout は再試行しないので、少し後にもう一度判断する。
    this.timer = timer ?? timeoutTimer(() => void this.alarm().catch(() => this.retryAlarm()), now);
    this.lastActivity = now();
  }

  /**
   * 文を実行する。エンジンが応答するまで枠を使う。`redirected` は、ほかのウェアハウスのDOから送り直された文
   * （手元の写しでの早い送り直しをしない。古い写しどうしで送り合わないように）。
   */
  private armRunDeadline(run: Run): (() => void) | undefined {
    if (run.deadlineMs === undefined) return undefined;
    return scheduleDeadline(run.deadlineMs, this.now, () => {
      if (run.abort.signal.aborted) return;
      run.abort.abort(deadlineError());
      // エンジンの待ち行列と実行の時計は別なので、timeout_ms が残り時間を2度使う
      // 可能性がある。送信済みのこの文だけを ID で中断する（失敗しても待機は打ち切る）。
      if (run.deadlineCancelSent === true) return;
      if (!this.runs.has(run) || !run.sent || run.size === undefined) return;
      run.deadlineCancelSent = true;
      void this.engine.cancel(run.size, run.id).catch((e: unknown) => {
        console.warn(JSON.stringify({
          event: "deadline_cancel_failed",
          warehouse: this.warehouse,
          query_id: run.id,
          error: String(e),
        }));
      });
    });
  }

  async submit(session: string, sql: string, redirected = false, allowed?: Capability[], actor?: StatementActor, objects?: PageObjects, pageRows?: number, deadlineMs?: number): Promise<GateResult> {
    // 通常SQLの照合補助IDは、セッション鍵を変えずに内部の封筒で運ぶ（QUERY_TAGは上書きしない）。
    const envelope = decodeGateSubmitSession(session);
    const ticket = ++this.arrivals;
    const run: Run = {
      id: crypto.randomUUID(), abort: new AbortController(), sent: false,
      normalSql: true, session: envelope.session, startedAt: performance.now(),
      ...(envelope.clientRequestId === undefined ? {} : { clientRequestId: envelope.clientRequestId }),
    };
    if (actor) run.actor = actor;
    if (objects) run.objects = objects;
    if (deadlineMs !== undefined) run.deadlineMs = deadlineMs;
    const clearDeadline = this.armRunDeadline(run);
    this.runs.add(run);
    try {
      return await this.runStatement(envelope.session, sql, redirected, allowed, ticket, run, pageRows);
    } finally {
      clearDeadline?.();
      this.runs.delete(run);
    }
  }

  private async runStatement(
    session: string,
    sql: string,
    redirected: boolean,
    allowed: Capability[] | undefined,
    ticket: number,
    run: Run,
    pageRows?: number,
  ): Promise<GateResult> {
    checkDeadline(run.deadlineMs, this.now);
    throwIfAborted(run);
    // 結果キャッシュはウェアハウスの起動・実行枠の前に、最新のAccount状態で候補を照合する。
    // ページ指定の結果は既存の保存規則だけを使い、自動再利用の対象にしない。
    if (pageRows === undefined && run.objects) {
      const hit = await this.resultCacheHit(session, sql, allowed, run);
      if (hit) {
        checkDeadline(run.deadlineMs, this.now);
        throwIfAborted(run);
        if (hit.kind === "engine" && run.startedAt !== undefined) {
          hit.timing = { source: "result_cache", lookup_ms: Math.round(performance.now() - run.startedAt) };
        }
        return hit;
      }
    }
    // 起動の前の確認（Containerを起こすかどうかだけを決める。最終的な許可は、キューを出て起動した後の照合）。
    // まず手元の写しで、照合もawaitもせずに束縛を試す。通れば起動する（写しが古いと、取り消された直後の
    // 文で一度起こしてしまうことがあるが、起動の後の照合で拒否する）。通らない・写しがない場合は、照合した
    // 版で確かめてから起こす。知らないセッションや権限のない文では、Containerを起こさない。キューで待つなら、
    // 待つ時間の上限（ALTER SESSION で変わる）を照合した写しで読むので、手元の写しで通っても照合する。
    const local = this.localCheck(session, sql, allowed);
    if (local.kind === "redirect" && !redirected) return local;
    if (local.kind !== "ok" || !this.slots.free) {
      const pre = await this.admit(session, sql, true, allowed, run);
      if (pre.kind === "rows" || pre.kind === "redirect") return pre;
    }
    return this.executeRead(session, sql, allowed, ticket, run, { auditNamespace: true });
  }

  /**
   * 実行枠を待ち、実体を起動し、読み取りリースを取ってから文を照合・送信する（通常SQLと内部の読み取りで共通）。
   * 呼び出し側でキャッシュ・手元の確認・事前の照合を済ませておく。
   */
  private async executeRead(
    session: string,
    sql: string,
    allowed: Capability[] | undefined,
    ticket: number,
    run: Run,
    binding: {
      startedMs?: number;
      stageAccess?: StageAccess;
      ml?: MlAction;
      auditNamespace?: boolean;
    } = {},
  ): Promise<GateResult> {
    // 門を作り直した直後は、カタログの上限を読んでから枠を渡す（初めの値で上限を超えて送らない）。
    if (!this.limitKnown) await this.loadLimit();
    throwIfAborted(run);
    checkDeadline(run.deadlineMs, this.now);
    const queuedAt = performance.now();
    run.queuedSince = this.now();
    const queuedMs = this.queuedTimeoutMs(session);
    const queueDeadline = queuedMs > 0 ? run.queuedSince + queuedMs : undefined;
    const limit = waitLimit(queueDeadline, run.deadlineMs, queueTimeout);
    if (limit.deadline !== undefined && this.now() >= limit.deadline) throw limit.timeoutError();
    await this.slots.acquire({
      timeoutMs: limit.deadline === undefined ? 0 : Math.max(1, limit.deadline - this.now()),
      timeoutError: limit.timeoutError,
      signal: run.abort.signal,
    });
    const acquiredAt = performance.now();
    let released = false;
    let leased = false;
    let completed = false;
    let size: string | undefined;
    const release = () => {
      if (!released) {
        released = true;
        if (size !== undefined) this.leave(size);
        this.slots.release();
        this.finished();
      }
    };
    const admit = (probe: boolean, atSize?: string) => this.admit(
      session, sql, probe, allowed, run, atSize, binding.startedMs, binding.stageAccess, binding.ml,
    );
    try {
      try {
        // サイズの切り替えを待つ間も、キューで待てる時間の上限と中断を守る。
        size = await this.ensureStarted(ticket, {
          ...(limit.deadline === undefined ? {} : { deadline: limit.deadline }),
          timeoutError: limit.timeoutError,
          signal: run.abort.signal,
        });
      } catch (e) {
        // このウェアハウスがもうない（削除・置き換え）。手元の写しが古いと、セッションの新しいウェアハウスに送り直せ
        // ないので、照合した版で確かめてから拒否する。
        if (!(e instanceof CoreFailure) || e.code !== "OBJECT_NOT_FOUND") throw e;
        checkDeadline(run.deadlineMs, this.now);
        const fresh = await admit(true);
        if (fresh.kind === "rows" || fresh.kind === "redirect") {
          release();
          return fresh;
        }
        throw e;
      }
      throwIfAborted(run);
      checkDeadline(run.deadlineMs, this.now);
      if (this.account.readLease) {
        await this.account.readLease(run.id, true, JSON.stringify([this.warehouse, size]));
        leased = true;
      }
      throwIfAborted(run);
      checkDeadline(run.deadlineMs, this.now);
      const admissionAt = performance.now();
      let admitted = await admit(false, size);
      if (binding.auditNamespace && admitted.kind === "probe" && this.account.auditNamespace) {
        // 監査の書き出しを待った後に権限を取り直す。古い束縛では送信しない。
        run.auditNamespace = await this.account.auditNamespace();
        throwIfAborted(run);
        checkDeadline(run.deadlineMs, this.now);
        admitted = await admit(false, size);
      }
      if (admitted.kind === "probe") throw edgeError("INTERNAL_ERROR", "unexpected probe");
      if (admitted.kind !== "started") {
        release();
        return admitted;
      }
      // エンジンは結果を作り終えてから応答する（crates/server の POST /v1/statements）ので、応答が来たら枠を返す。
      // インスタンスは、本文を送り終えるまで使用中として残す（Workersでは本文がContainerから流れてくるので、サイズの
      // 変更で前のサイズを止めると結果が途中で切れる）。
      const response = await admitted.response;
      const receivedAt = performance.now();
      const timing: EdgeTiming | undefined = run.startedAt !== undefined && run.sentAt !== undefined ? {
        source: "engine",
        preflight_ms: Math.round(queuedAt - run.startedAt),
        queue_ms: Math.round(acquiredAt - queuedAt),
        setup_ms: Math.round(admissionAt - acquiredAt),
        admission_ms: Math.round(run.sentAt - admissionAt),
        engine_wait_ms: Math.round(receivedAt - run.sentAt),
      } : undefined;
      const resultProfile = await this.profileFromResponse(response, size, run.id, run.deadlineMs);
      completed = true;
      const held = size;
      size = undefined;
      release();
      return {
        kind: "engine",
        queryId: run.id,
        request: admitted.request,
        response: held === undefined ? response : untilBodyDone(response, () => this.leave(held)),
        version: admitted.version,
        ...(timing && { timing }),
        ...(resultProfile !== null ? { profile: resultProfile } : {}),
      };
    } catch (e) {
      release();
      throw e;
    } finally {
      if (leased && (completed || !run.sent)) {
        try {
          await this.ask(() => this.account.readLease!(run.id, false));
        } catch {
          // Keep the original result (and its body completion callback). A
          // remaining lease stays protected until a confirmed stop in stopSize.
          console.warn(JSON.stringify({ event: "gc_read_release_unconfirmed", warehouse: this.warehouse, query_id: run.id }));
        }
      }
    }
  }

  /**
   * 結果キャッシュの候補を探す。保存データを読む前と後に最新のAccount状態を束縛し、
   * 本人・ロール・権限・依存先（ポリシーとマッピング表を含む）・期限を照合する。
   * ウェアハウスの起動・実行枠・エンジンの照合は使わない。
   */
  private async resultCacheHit(
    session: string,
    sql: string,
    allowed: Capability[] | undefined,
    run: Run,
  ): Promise<GateResult | null> {
    const objects = run.objects;
    if (!objects) return null;
    const before = await this.admit(session, sql, true, allowed, run);
    if (before.kind === "redirect") return before;
    if (before.kind !== "probe") return null;
    const cache = before.request.result_cache;
    const auth = before.request.result_authorization;
    if (!cache?.enabled || !cache.eligible || !auth || auth.time_dependent_policy) return null;
    const key = await resultCacheKey(this.warehouse, sql, before.request);
    if (!key) return null;
    const fingerprint = await resultFingerprint(before.request);
    if (!fingerprint) return null;
    const cached = await loadCachedResult(objects, this.warehouse, key, { sql, fingerprint }, Date.now());
    if (!cached || cached.expires <= Date.now()) return null;
    const after = await this.admit(session, sql, true, allowed, run);
    if (after.kind === "redirect") return after;
    if (after.kind !== "probe") return null;
    const current = after.request.result_cache;
    const currentAuth = after.request.result_authorization;
    if (!current?.enabled || !current.eligible || !currentAuth || currentAuth.time_dependent_policy) return null;
    if (await resultCacheKey(this.warehouse, sql, after.request) !== key) return null;
    if (cached.expires <= Date.now()) return null;
    throwIfAborted(run);
    const hitProfile = cacheHitProfile(cached.profile);
    // 確定前の候補は通常実行の問い合わせID（run.id）と分ける。失敗した候補が通常実行の
    // 問い合わせIDに古い参照として残らないようにする。
    const candidateId = crypto.randomUUID();
    try {
      await publishCacheHit(objects, this.warehouse, candidateId, {
        access: cached.access,
        expires: cached.expires,
        dataId: cached.resultId,
        ...(hitProfile === undefined ? {} : { profile: hitProfile }),
      });
    } catch {
      // 新しいIDを保存できないときは通常の実行へ戻す。
      return null;
    }
    throwIfAborted(run);
    const limit = await this.ask(() => this.account.warehouse(this.warehouse));
    if (limit === null) throw edgeError("OBJECT_NOT_FOUND", `Warehouse '${this.label}' does not exist or not authorized.`);
    if (limit.resource_monitor_block !== null) throw monitorLimit(limit.resource_monitor_block);
    // 読み取りと公開の待ちの間に変わった権限・依存データの版・期限を、返す直前に最新のAccountで確かめる。
    const final = await this.admit(session, sql, true, allowed, run);
    if (final.kind === "redirect") return final;
    if (final.kind !== "probe") return null;
    const finalCache = final.request.result_cache;
    const finalAuth = final.request.result_authorization;
    if (!finalCache?.enabled || !finalCache.eligible || !finalAuth || finalAuth.time_dependent_policy) return null;
    if (await resultCacheKey(this.warehouse, sql, final.request) !== key) return null;
    if (cached.access.sql !== sql || cached.access.fingerprint !== fingerprint) return null;
    if (cached.expires <= Date.now()) return null;
    throwIfAborted(run);
    const headers = new Headers({
      "content-type": ARROW_STREAM,
      "cache-control": "private, no-store",
      "x-shirokuma-result-cache": "HIT",
    });
    // 検証済みの文字列をそのまま返す。最終的な公開可否は wire.ts が現在の直接参照表で再検証する。
    if (cached.pinned !== undefined) headers.set("x-shirokuma-pinned", cached.pinned);
    if (hitProfile !== undefined) {
      if (profileHeaderSafe(hitProfile)) headers.set("x-shirokuma-internal-profile", hitProfile);
      else this.rememberProfile(candidateId, hitProfile);
    }
    return {
      kind: "engine",
      queryId: candidateId,
      request: final.request,
      response: new Response(cached.bytes as unknown as BodyInit, { status: 200, headers }),
      version: final.version,
      cache: {
        access: cached.access,
        expires: cached.expires,
        dataId: cached.resultId,
        ...(hitProfile === undefined ? {} : { profile: hitProfile }),
      },
    };
  }

  private async profileFromResponse(
    response: Response,
    size: string | undefined,
    queryId: string,
    deadlineMs?: number,
  ): Promise<string | null> {
    const profile = response.headers.get("x-shirokuma-internal-profile");
    const profileRef = response.headers.get("x-shirokuma-profile-ref");
    if (profileRef === null) return profile;
    if (expiredDeadline(deadlineMs, this.now)) return null;
    let fetched: string | null = null;
    if (size !== undefined && this.engine.profile) {
      try {
        fetched = await this.engine.profile(size, profileRef);
      } catch {
        fetched = null;
      }
    }
    if (fetched === null) {
      // クエリ結果・プロファイル・元データを警告に含めない。
      console.warn(JSON.stringify({ event: "profile_fetch_failed", query_id: queryId }));
      return null;
    }
    this.rememberProfile(queryId, fetched);
    return fetched;
  }

  /**
   * 内部の読み取り（書き出し元のSELECT・ステージSELECT）を、通常の文と同じキュー・照合・
   * 時間の上限・中断・監視の経路で実行する。待ち行列を出た後に必ず写しを照合して再束縛する。
   */
  async executeBoundQuery(
    session: string,
    sql: string,
    queryId: string,
    options: {
      allowed?: Capability[];
      actor?: StatementActor;
      startedMs?: number;
      stageAccess?: StageAccess;
      deadlineMs?: number;
      ml?: MlAction;
    } = {},
  ): Promise<GateResult> {
    const ticket = ++this.arrivals;
    const run: Run = { id: queryId, abort: new AbortController(), sent: false };
    if (options.actor) run.actor = options.actor;
    if (options.deadlineMs !== undefined) run.deadlineMs = options.deadlineMs;
    const clearDeadline = this.armRunDeadline(run);
    this.runs.add(run);
    try {
      checkDeadline(run.deadlineMs, this.now);
      throwIfAborted(run);
      const pre = await this.admit(
        session, sql, true, options.allowed, run, undefined, options.startedMs, options.stageAccess, options.ml,
      );
      if (pre.kind === "rows" || pre.kind === "redirect") return pre;
      return await this.executeRead(session, sql, options.allowed, ticket, run, {
        ...(options.startedMs === undefined ? {} : { startedMs: options.startedMs }),
        ...(options.stageAccess === undefined ? {} : { stageAccess: options.stageAccess }),
        ...(options.ml === undefined ? {} : { ml: options.ml }),
      });
    } catch (e) {
      if (e instanceof CoreFailure || e instanceof CoreTrap) throw e;
      throw edgeError("INTERNAL_ERROR", "The query could not be executed.");
    } finally {
      clearDeadline?.();
      this.runs.delete(run);
    }
  }

  /** 記録の再認可（保存結果の再取得と同じ経路）。 */
  async authorizePage(session: string, saved: SavedQueryAccess, activeSize?: string): Promise<void> {
    const missing = () => edgeError("OBJECT_NOT_FOUND", "Query result not found.");
    const check = async () => {
      let admitted;
      try {
        admitted = await this.admit(session, saved.sql, true, ["read"], undefined, undefined, saved.startedMs);
      } catch (e) {
        if (e instanceof CoreFailure && e.status < 500) throw missing();
        throw e;
      }
      if (admitted.kind !== "probe" || (await resultFingerprint(admitted.request)) !== saved.fingerprint) throw missing();
    };
    await check();
    if (saved.mappingPins !== null) {
      const pins = saved.mappingPins;
      const valid = activeSize ? await this.engine.checkMappingPins(activeSize, pins) :
        await this.use(size => this.engine.checkMappingPins(size, pins));
      if (!valid) throw missing();
      await check();
    }
  }

  /**
   * `ALTER WAREHOUSE ... ABORT ALL QUERIES`: 実行中とキューの文をすべて中断する（仕様書 §6.3）。門はオブジェクトIDで
   * 引くので、この門の文はすべてこのウェアハウスの文。`id` を与えたら、それがこの門のときだけ。
   * `reason` が `"monitor"` なら Resource Monitor の `SUSPEND_IMMEDIATE` による中断。
   */
  async activeQueries(user: string, operate: boolean, cancel?: string): Promise<Response> {
    const scope = decodeActiveQueryScope(user);
    const visible = Array.from(this.runs).filter(run => {
      if (!run.sent) return false;
      if (scope !== null) {
        // 限定スコープは、認証済みセッション自身が client_request_id 付きで発行した通常SQLだけ。
        return run.normalSql === true && run.session === scope.session && run.user === scope.user &&
          run.clientRequestId !== undefined;
      }
      return run.user === user || operate;
    });
    if (cancel === undefined) {
      return Response.json({queries: visible.map(run => ({
        query_id: run.id,
        query_tag: run.tag,
        warehouse_id: this.warehouse,
        ...(run.clientRequestId === undefined ? {} : { client_request_id: run.clientRequestId }),
      }))});
    }
    const run = visible.find(run => run.id === cancel);
    if (!run || run.size === undefined) return new Response(null, {status: 404});
    run.abort.abort(edgeError("QUERY_CANCELLED", "The statement was cancelled."));
    await this.engine.cancel(run.size, run.id);
    return Response.json({route: "control", columns: [{name: "SYSTEM$CANCEL_QUERY", type: "VARCHAR"}], rows: [[run.id]]});
  }

  async abortAll(id?: string, reason?: "abort" | "monitor"): Promise<void> {
    if (id !== undefined && id !== this.warehouse) return;
    const message = reason === "monitor"
      ? "The statement was cancelled (resource monitor SUSPEND_IMMEDIATE)."
      : "The statement was cancelled (ALTER WAREHOUSE ... ABORT ALL QUERIES).";
    const sent: [string, string][] = [];
    for (const run of this.runs) {
      // キューと認可の確定を待つ文は、ここで QUERY_CANCELLED になる。エンジンに送った文は、エンジンが中断する。
      run.abort.abort(edgeError("QUERY_CANCELLED", message));
      if (run.sent && run.size !== undefined) sent.push([run.size, run.id]);
    }
    await Promise.all(sent.map(([size, id]) => this.engine.cancel(size, id, reason)));
  }

  /** カタログの `MAX_CONCURRENCY_LEVEL` を読む（同時に着いた文は1回の問い合わせを待つ）。 */
  private loadLimit(): Promise<void> {
    this.limitLoading ??= this.ask(() => this.account.warehouse(this.warehouse))
      .then((info) => {
        if (info !== null) {
          this.label = info.name;
          this.setLimit(info.max_concurrency_level);
        }
      })
      .finally(() => {
        this.limitLoading = undefined;
      });
    return this.limitLoading;
  }

  private setLimit(max: number): void {
    this.slots.setMax(max);
    this.limitKnown = true;
  }

  /** ウェアハウスの時間のパラメータの1秒の長さ（ミリ秒）。 */
  private get secondMs(): number {
    return this.options.autoSuspendUnitMs ?? 1000;
  }

  /** キューで待つ時間の上限（ミリ秒。0は無制限）。写しのセッションの値（キューに入る前に照合してある）。 */
  private queuedTimeoutMs(session: string): number {
    try {
      const s = (this.account.localReader ?? this.replica)?.call({ op: "session", session });
      return (s?.statement_queued_timeout_in_seconds ?? 0) * this.secondMs;
    } catch {
      return 0;
    }
  }

  // ---- 実体の起動・停止（仕様書 §6.3） ----

  /**
   * 実体を動かす（文の実行の前）。停止中なら自動起動する。`ticket` が SUSPEND の前からキューで待っていた文・処理なら、
   * 止める前に流し切る（新しく着いたものとして扱わない）。文を送るインスタンスのサイズを返す。そのサイズは、awaitの前に
   * 使用中として数える（起動の確認を待つ間に切り替えが起きても、前のサイズを止めさせない）。呼んだ側は終わったら leave する。
   */
  async ensureStarted(ticket?: number, wait: GateWait = {}): Promise<string> {
    for (;;) {
      if (this.monitorBlock !== null) {
        // 日付が変わっている／解除された可能性があるので、最新のカタログで確かめ直す。
        const info = await this.ask(() => this.account.warehouse(this.warehouse));
        const block = info?.resource_monitor_block ?? null;
        this.applyMonitorBlock(block);
        if (block !== null) throw monitorLimit(block);
      }
      // 費用の上限でサイズの切り替えを待っている間は、新しい文を前のサイズに送らない。
      if (this.switchWait !== undefined) {
        await this.waitForSwitch(this.switchWait.promise, wait);
        continue;
      }
      const queuedBeforeSuspend = this.draining && ticket !== undefined && ticket <= this.drainBefore;
      const size = this.size;
      if (typeof this.instance === "string" && size !== undefined && (!this.draining || queuedBeforeSuspend)) {
        this.enter(size);
        try {
          await this.engine.ensureRunning(size);
        } catch (e) {
          this.leave(size);
          throw e;
        }
        return size;
      }
      await this.lifecycle(() => this.sync("query"));
      if (this.switchWait !== undefined) continue;
      const started = this.size;
      if (typeof this.instance === "string" && started !== undefined) {
        this.enter(started);
        return started;
      }
      throw edgeError("WAREHOUSE_SUSPENDED", `Warehouse '${this.label}' is not running.`);
    }
  }

  /**
   * サイズの切り替えを待つ。キューで待てる時間の上限（`deadline`）を過ぎたら QUEUE_TIMEOUT、中断されたらその理由で
   * 失敗する。setTimeout の上限より遠い期限は、上限で起きて呼んだ側がもう一度待つ。
   */
  private async waitForSwitch(done: Promise<void>, wait: GateWait): Promise<void> {
    const { deadline, signal } = wait;
    const timeout = wait.timeoutError ?? queueTimeout;
    if (signal?.aborted === true) throw signal.reason;
    if (deadline !== undefined && this.now() >= deadline) throw timeout();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let onAbort: (() => void) | undefined;
    try {
      await Promise.race([
        done,
        new Promise<void>((resolve, reject) => {
          if (deadline !== undefined) {
            const left = deadline - this.now();
            timer = setTimeout(() => (this.now() >= deadline ? reject(timeout()) : resolve()), Math.min(MAX_TIMEOUT_MS, left));
          }
          if (signal !== undefined) {
            onAbort = () => reject(signal.reason);
            signal.addEventListener("abort", onAbort);
          }
        }),
      ]);
    } finally {
      clearTimeout(timer);
      if (onAbort !== undefined) signal?.removeEventListener("abort", onAbort);
    }
  }

  /** 文・処理がそのサイズのインスタンスを使い始めた。 */
  private enter(size: string): void {
    this.inflight.set(size, (this.inflight.get(size) ?? 0) + 1);
  }

  /** 文・処理が終わった。前のサイズのインスタンスが空いたら止め、切り替えを待っていたら進める。 */
  private leave(size: string): void {
    const n = (this.inflight.get(size) ?? 1) - 1;
    if (n > 0) {
      this.inflight.set(size, n);
      return;
    }
    this.inflight.delete(size);
    if (this.orphans.has(size)) {
      void this.lifecycle(() => this.stopOrphans()).catch(() => this.retryAlarm());
    } else if (this.previous.has(size)) {
      void this.lifecycle(() => this.retireIdle()).catch(() => this.retryAlarm());
    } else if (this.switchWait !== undefined && size === this.size) {
      void this.lifecycle(() => this.sync("switch")).catch(() => this.retryAlarm());
    }
  }

  /** Only inspection and preparation are cancellable. Once claimed, the catalog send and proof must finish. */
  async useInsert(
    request: InsertEngineRequest,
    execution: InsertExecution | undefined,
    send: (size: string, input: InsertEngineRequest) => Promise<string>,
  ): Promise<string> {
    if (!execution || request.stage === "send") return this.use(size => send(size, request));
    const started = this.now();
    const queueDeadline = execution.queueSeconds > 0
      ? started + execution.queueSeconds * this.secondMs - execution.queuedMs : undefined;
    const toolDeadline = execution.deadlineMs;
    const limit = waitLimit(queueDeadline, toolDeadline, queueTimeout);
    const run: Run = {id: execution.queryId, user: execution.user, tag: execution.tag, sent: false, abort: new AbortController()};
    if (toolDeadline !== undefined) run.deadlineMs = toolDeadline;
    const clearDeadline = this.armRunDeadline(run);
    this.runs.add(run);
    try {
      checkDeadline(run.deadlineMs, this.now);
      return await this.use(async size => {
        throwIfAborted(run);
        checkDeadline(run.deadlineMs, this.now);
        const admitted = this.now();
        const existingTimeout = execution.runSeconds > 0
          ? execution.runSeconds * this.secondMs - execution.ranMs : undefined;
        if (existingTimeout !== undefined && existingTimeout <= 0)
          throw edgeError("STATEMENT_TIMEOUT", "The statement reached STATEMENT_TIMEOUT_IN_SECONDS.");
        const toolRemaining = toolDeadline === undefined ? undefined : toolDeadline - admitted;
        if (toolRemaining !== undefined && toolRemaining <= 0) throw deadlineError();
        const timeout = existingTimeout !== undefined && toolRemaining !== undefined
          ? Math.min(existingTimeout, toolRemaining)
          : existingTimeout ?? toolRemaining ?? 0;
        run.sent = true;
        run.size = size;
        const input = {...request, query_id: run.id, timeout_ms: timeout <= 0 ? 0 : Math.max(1, Math.floor(timeout)),
          queue_timeout_ms: limit.deadline === undefined ? 0 : Math.max(1, limit.deadline - admitted)};
        const result = await send(size, input);
        throwIfAborted(run);
        checkDeadline(run.deadlineMs, this.now);
        if (request.stage === "prepare") return result;
        return JSON.stringify({...JSON.parse(result), queueUsedMs: admitted - started, runUsedMs: this.now() - admitted});
      }, {
        ...(limit.deadline === undefined ? {} : {deadline: limit.deadline}),
        timeoutError: limit.timeoutError,
        signal: run.abort.signal,
      });
    } finally {
      clearDeadline?.();
      this.runs.delete(run);
    }
  }

  /**
   * ウェアハウスのエンジンを、文ではない処理（CREATE TABLE のIceberg側の作成など）に使う。文と同じく、終わるまで枠を
   * 持ち（その間は SUSPEND も自動停止も実体を止めない）、自動起動し、終わった時刻から自動停止を数える。
   */
  async use<T>(f: (size: string) => Promise<T>, wait: GateWait = {}): Promise<T> {
    const ticket = ++this.arrivals;
    const timeout = wait.timeoutError ?? queueTimeout;
    if (!this.limitKnown) await this.loadLimit();
    if (wait.signal?.aborted) throw wait.signal.reason;
    const timeoutMs = wait.deadline === undefined ? 0 : wait.deadline - this.now();
    if (wait.deadline !== undefined && timeoutMs <= 0) throw timeout();
    await this.slots.acquire({
      timeoutMs,
      timeoutError: timeout,
      ...(wait.signal === undefined ? {} : { signal: wait.signal }),
    });
    let size: string | undefined;
    try {
      size = await this.ensureStarted(ticket, wait);
      if (wait.signal?.aborted) throw wait.signal.reason;
      if (wait.deadline !== undefined && this.now() >= wait.deadline) throw timeout();
      return await f(size);
    } finally {
      if (size !== undefined) this.leave(size);
      this.slots.release();
      this.finished();
    }
  }

  /**
   * カタログの状態を読み直して、実体を合わせる（作成・変更・改名・削除の文の後に Account DO が呼ぶ）。失敗したら
   * （止められなかった、Account DO が答えなかった）、少し後にもう一度判断する（SUSPENDING のまま残さない）。
   */
  reconcile(): Promise<void> {
    return this.lifecycle(() => this.sync("reconcile")).catch((e: unknown) => {
      this.retryAlarm();
      throw e;
    });
  }

  /** 自動停止のタイマー。 */
  alarm(): Promise<void> {
    this.timerArmed = false;
    this.retryAt = null;
    return this.lifecycle(() => this.sync("alarm"));
  }

  private lifecycle(f: () => Promise<void>): Promise<void> {
    this.lifeBusy++;
    const run = this.life.then(f).finally(() => {
      this.lifeBusy--;
    });
    this.life = run.catch(() => undefined);
    return run;
  }

  /** 文が終わった。何も実行していなければ、止める途中なら止め、そうでなければ自動停止を数え始める。 */
  private finished(): void {
    this.lastActivity = this.now();
    if (!this.statementsIdle()) return;
    if (this.draining) {
      void this.reconcile().catch(() => undefined);
      return;
    }
    this.scheduleAutoSuspend();
  }

  private statementsIdle(): boolean {
    return this.slots.idle && this.waiting.length === 0 && !this.admitting;
  }

  /** 許可の `renew_at`（1日の実行時間を確かめ直す時刻）を予定に入れる。 */
  private noteRenew(at: number | null): void {
    if (at === null) return;
    this.renewAt = this.renewAt === null ? at : Math.min(this.renewAt, at);
    // 文を実行している間も確かめ直す（自動停止の予定と早い方でalarmを鳴らす）。
    this.scheduleAutoSuspend();
  }

  /** 自動停止を予定する。失敗した判断のやり直し（retryAt）と、1日の実行時間の確かめ直し（renewAt）が先なら、そちらを。 */
  private scheduleAutoSuspend(): void {
    if (this.disposed) return;
    const due =
      typeof this.instance === "string" && this.autoSuspendSec !== null && this.statementsIdle()
        ? this.lastActivity + this.autoSuspendSec * this.secondMs
        : null;
    // やり直しを待つ間は、もう過ぎた予定（失敗した判断の時刻）でやり直しを早めない（答えない Account DO を
    // 続けて呼ばない）。まだ先の予定は、やり直しより先でもそのまま守る。
    const now = this.now();
    const retryAt = this.retryAt;
    const notOverdue = (t: number | null): number | null => (t !== null && retryAt !== null && t <= now ? retryAt : t);
    const at = [notOverdue(due), retryAt, notOverdue(this.renewAt)].reduce<number | null>(
      (a, b) => (a === null ? b : b === null ? a : Math.min(a, b)),
      null,
    );
    if (at === null) {
      this.clearTimer();
      return;
    }
    this.timer.set(at);
    this.timerArmed = true;
  }

  /**
   * 自動停止の判断に失敗した（Account DO が一時的に答えないなど）。30秒（の長さの単位）後にもう一度判断する。
   * それより先の予定があれば、そちらで判断する。
   */
  private retryAlarm(): void {
    if (this.disposed) return;
    // 先の予定（1日の実行時間の確かめ直し・自動停止・前のやり直し）を遅らせない。
    const at = this.now() + ALARM_RETRY_SECONDS * this.secondMs;
    this.retryAt = this.retryAt === null ? at : Math.min(this.retryAt, at);
    this.scheduleAutoSuspend();
  }

  private clearTimer(): void {
    this.timer.clear();
    this.timerArmed = false;
    this.retryAt = null;
  }

  private async sync(cause: Cause): Promise<void> {
    let waiting = false;
    try {
      waiting = await this.decide(cause);
    } finally {
      // 切り替えを待つ必要がなくなったら（切り替えた・止めた・失敗した）、待っていた文を進める。
      if (!waiting) this.endSwitchWait();
    }
  }

  /** Resource Monitor の停止状態を反映する。通常停止は待ち行列を断り、即時停止は実行中の文も中断する。 */
  private applyMonitorBlock(block: "SUSPEND" | "SUSPEND_IMMEDIATE" | null): void {
    this.monitorBlock = block;
    if (block === null) return;
    for (const run of this.runs) {
      if (!run.sent) {
        if (!run.abort.signal.aborted) run.abort.abort(monitorLimit(block));
      } else if (block === "SUSPEND_IMMEDIATE" && !run.abort.signal.aborted) {
        run.abort.abort(
          edgeError("QUERY_CANCELLED", "The statement was cancelled (resource monitor SUSPEND_IMMEDIATE)."),
        );
        if (run.size !== undefined) {
          void this.engine.cancel(run.size, run.id, "monitor").catch((e: unknown) => {
            console.warn(JSON.stringify({ event: "resource_monitor_cancel_failed", warehouse: this.warehouse, query_id: run.id, error: String(e) }));
          });
        }
      }
    }
  }

  /** 今の状態に実体を合わせる。費用の上限でサイズの切り替えを待つことにしたら `true`。 */
  private async decide(cause: Cause): Promise<boolean> {
    let info = await this.ask(() => this.account.warehouse(this.warehouse));
    // 知らせられなかった停止を知らせ直す（ウェアハウスが削除された後も。残れば少し後にもう一度）。
    await this.engine.flush();
    if (info === null || (typeof this.instance === "string" && this.instance !== info.id)) {
      // 削除・置き換えの後。このウェアハウスの実体を止める（知らせる相手はもういない）。実行中の文やエンジンを使う
      // 処理があれば、それが終わってから止める（finished が呼び直す）。置き換えたウェアハウスは別の門が新しく起動する。
      if (this.statementsIdle()) await this.stopInstance();
      else if (info === null) this.draining = true;
    }
    if (info === null) {
      this.applyMonitorBlock(null);
      if (cause === "query") {
        throw edgeError("OBJECT_NOT_FOUND", `Warehouse '${this.label}' does not exist or not authorized.`);
      }
      return false;
    }
    this.autoSuspendSec = info.auto_suspend;
    this.label = info.name;
    this.setLimit(info.max_concurrency_level);
    this.applyMonitorBlock(info.resource_monitor_block ?? null);
    if (cause === "query" && this.monitorBlock !== null) {
      throw monitorLimit(this.monitorBlock);
    }
    // 前のサイズのインスタンスで、空いたものを止める（止められなかったときのやり直しを含む）。止められなくても、この判断
    // （SUSPEND で新しいクエリを受けなくするなど）は続け、少し後にもう一度止める。
    try {
      await this.stopOrphans();
      await this.retireIdle();
    } catch (e) {
      console.warn(JSON.stringify({ event: "warehouse_leftover_stop_failed", warehouse: this.warehouse, error: String(e) }));
      this.retryAlarm();
    }
    // 自動停止をしない判断で返るときは、待っている切り替えをそのまま残す（切り替えたわけではない）。
    const pending = this.switchWait !== undefined;
    // 1日の実行時間（費用の上限）を確かめ直す時刻なら、続けてよいか聞く。使い切っていたら止める（実行中の文は
    // SUSPENDING で終えてから止める）。
    // 確かめ直す時刻はメモリにしかないので、分からなければ（DOが作り直された後など）、動いているかもしれない間は聞く。
    let exhausted = false;
    // 門が作り直された後（実体も許可も分からない）は、alarm を待たずに、クエリの判断でも確かめる（使い切った後に
    // 作り直された門が、動き続ける実体を止めないままにしない）。
    const unknownGrant = this.renewAt === null && this.instance === undefined;
    const recheck = this.renewAt === null ? this.instance !== null : this.now() >= this.renewAt;
    if ((cause === "alarm" ? recheck : unknownGrant) && (info.state === "STARTED" || info.state === "RESIZING")) {
      const g = await this.ask(() => this.account.instanceRenew());
      this.renewAt = g.granted ? g.renew_at : null;
      this.scheduleAutoSuspend();
      exhausted = !g.granted && (info.state === "STARTED" || info.state === "RESIZING");
      if (exhausted) console.warn(JSON.stringify({ event: "warehouse_daily_run_time_exhausted", warehouse: this.warehouse }));
    }
    if (exhausted) {
      // 止める途中に来たクエリで起動し直させない（許可を聞き直させ、クエリの到着でも先に確かめる）。
      this.exhausted = true;
      this.engine.forget();
      info = await this.report(info.id, "auto_suspend");
    }
    else if (cause === "alarm" && (info.state === "STARTED" || info.state === "RESIZING")) {
      let suspend = this.statementsIdle() && info.auto_suspend !== null;
      if (suspend && info.auto_suspend !== null) {
        const due = this.lastActivity + info.auto_suspend * this.secondMs;
        // DOが作り直された後（実体が分からない）のalarmは、最後の文から十分に経っている。
        if (this.instance !== undefined && this.now() < due) {
          this.scheduleAutoSuspend();
          suspend = false;
        }
      }
      if (suspend) info = await this.report(info.id, "auto_suspend");
      // RESIZING のままなら、切り替えの知らせ（失敗したもののやり直しを含む）を下の起動の判断で出す。
      else if (info.state === "STARTED") return pending;
    }
    if (cause === "query" && (info.state === "SUSPENDED" || info.state === "SUSPENDING")) {
      // 1日の実行時間を使い切って止めた後は、起動し直してよいか先に聞く（断られたら、止める途中のまま断る）。
      // 門が作り直された後（使い切ったことも実体も分からない）も、起動し直す前に聞く（止め損ねた実体が残る
      // SUSPENDING のウェアハウスを、断られる起動で RESUMING にしない）。
      if (this.exhausted || unknownGrant) {
        const g = await this.ask(() => this.account.instanceRenew());
        if (!g.granted) {
          this.exhausted = true;
          // 断る前に、止める途中の実体を止める（実行中の文があれば、終わってから finished が止める）。停止中でも、
          // 門が作り直された後は残っているかもしれない実体を止める。
          if (info.state === "SUSPENDED" && this.instance === undefined) {
            // 文の枠を持っていれば、それを返してから止める（finished が判断し直し、停止中のウェアハウスの実体を止める）。
            if (this.statementsIdle()) await this.stopInstance();
            else this.draining = true;
          } else if (info.state === "SUSPENDING") {
            if (this.statementsIdle()) {
              await this.stopInstance();
              await this.report(info.id, "drained");
            } else {
              if (!this.draining) this.drainBefore = this.arrivals;
              this.draining = true;
            }
          }
          throw edgeError("RESOURCE_LIMIT_EXCEEDED", g.message);
        }
        this.exhausted = false;
      }
      info = await this.report(info.id, "query_arrived");
    }
    // 停止中からの起動は、許可を聞き直す（止めた知らせの後にカタログが閉じた稼働を、手元の許可で使い続けない）。
    if (info.state === "RESUMING") this.engine.forget();
    switch (info.state) {
      case "RESUMING":
      case "STARTED":
      case "RESIZING": {
        const want = info.state === "RESIZING" ? (info.target_size ?? info.size) : info.size;
        let started: "ok" | "wait";
        try {
          started = await this.startSize(want);
        } catch (e) {
          // 起動に失敗し、止まったと確かめられなかった実体は、残っているものとして止め直す（稼働は閉じずに残る）。
          if (this.engine.holds(want) && want !== this.size) this.orphans.add(want);
          if (info.state === "RESUMING") {
            // 門が作り直された後（実体が分からない）は、前から動いている実体があるかもしれない。断る前に止める
            // （止められなければ、少し後にもう一度止める。稼働はそれまで閉じない）。
            const unknown = this.instance === undefined;
            await this.report(info.id, "start_failed").catch(() => undefined);
            if (unknown && this.statementsIdle()) {
              await this.stopInstance().catch((stopError: unknown) => {
                console.warn(JSON.stringify({ event: "warehouse_stop_failed", warehouse: this.warehouse, error: String(stopError) }));
                this.retryAlarm();
              });
            } else if (unknown) {
              // 待っている文があれば、それが終わってから止める（finished が判断し直し、停止中のウェアハウスの実体を止める）。
              this.draining = true;
            }
            throw e;
          }
          if (info.state !== "RESIZING") throw e;
          // 新しいサイズを起動できない（費用の上限で許されないサイズなど）。カタログを元のサイズに戻し、判断し直して
          // 元のサイズで動かす。変更の文（reconcile）には失敗を返し、文の実行の途中なら元のサイズで続ける。
          console.warn(JSON.stringify({ event: "warehouse_resize_failed", warehouse: this.warehouse, size: want, error: String(e) }));
          await this.report(info.id, `resize_failed:${want}`);
          const waiting = await this.decide(cause === "reconcile" ? "switch" : cause);
          if (cause === "reconcile") throw e;
          return waiting;
        }
        if (started === "wait") return true;
        if (info.state === "RESUMING") info = await this.report(info.id, "ready");
        else if (info.state === "RESIZING") {
          // 前のサイズのインスタンスが残っていれば、2つが同時に動き始めた（カタログがその時間を数える）。
          info = await this.report(info.id, `${this.previous.size > 0 ? "resize_switched" : "resize_ready"}:${want}`);
        }
        // 止まっていた実体が動き始めたら、自動停止はここから数える（停止の前の最後の文からではない）。
        if (this.instance !== info.id) this.lastActivity = this.now();
        this.instance = info.id;
        this.draining = false;
        this.autoSuspendSec = info.auto_suspend;
        await this.retireIdle();
        if (this.orphans.size > 0) void this.lifecycle(() => this.stopOrphans()).catch(() => this.retryAlarm());
        if (this.statementsIdle()) this.scheduleAutoSuspend();
        return false;
      }
      case "SUSPENDING":
        if (!this.statementsIdle()) {
          // 実行中・キューの文が終わるのを待つ（finished が呼び直す）。今キューで待っているものは、AUTO_RESUME に
          // かかわらず流し切る。これより後に着いたものは、新しいクエリの到着として扱う。
          if (!this.draining) this.drainBefore = this.arrivals;
          this.draining = true;
          return false;
        }
        await this.stopInstance();
        await this.report(info.id, "drained");
        return false;
      case "SUSPENDED":
        // 置き換えで停止中のウェアハウスになった場合など。実行中の文やエンジンを使う処理が終わってから止める。
        if (!this.statementsIdle()) {
          this.draining = true;
          return false;
        }
        await this.stopInstance();
        return false;
    }
  }

  /**
   * `want` のサイズのインスタンスを動かし、新しい文の送り先にする。動いているインスタンスが別のサイズなら、新しいサイズを
   * 起動して切り替え、前のサイズは `previous` に残す（実行中の文が終わったら止める）。費用の上限で2つ目を起動できず、
   * 前のサイズで文が実行中なら `wait`（文が終わったら leave が呼び直す）。起動できなければエラーを投げる。
   */
  private async startSize(want: string): Promise<"ok" | "wait"> {
    let current = typeof this.instance === "string" ? this.size : undefined;
    const unknown = this.instance === undefined;
    try {
      // 動いていないサイズを起動するなら、待機プールの実体を引き取る（仕様書 §6.3）。前のサイズ・残ったインスタンスとして
      // 動いているサイズでは引き取らない。門が作り直された後（動いているかもしれない）は、実体に確かめてから引き取る。
      const stopped = want !== current && !this.previous.has(want) && !this.orphans.has(want) && !this.engine.holds(want);
      if (!(stopped && (await this.engine.fromPool(want, !unknown)))) await this.engine.ensureRunning(want);
    } catch (e) {
      if (!(e instanceof InstanceLimit)) throw e;
      if (current !== undefined && current !== want) {
        // 費用の上限で2つ目を起動できない。前のサイズの文が終わるのを待ち、止めてから起動する（重ならない）。
        if ((this.inflight.get(current) ?? 0) > 0) {
          this.switchWait ??= deferred();
          return "wait";
        }
        this.instance = undefined;
        this.size = undefined;
        await this.stopSize(current);
        this.instance = null;
        current = undefined;
      } else if (this.instance === undefined) {
        // DOが作り直された後で、別のサイズのインスタンスが残っているかもしれない（門を通った文はない）。止めてから起動する。
        await Promise.all(WAREHOUSE_SIZES.filter((s) => s !== want).map((s) => this.stopSize(s)));
      } else {
        throw e;
      }
      await this.engine.ensureRunning(want);
    }
    if (current !== undefined && current !== want) {
      this.previous.add(current);
      this.overlapUnreported = true;
    }
    if (unknown) {
      // ほかのサイズが残っていれば止める（止まっていれば何もしない）。前の門が数えていた同時に動く時間も、ここで終える。
      for (const s of WAREHOUSE_SIZES) if (s !== want) this.orphans.add(s);
    }
    this.orphans.delete(want);
    this.previous.delete(want);
    this.size = want;
    return "ok";
  }

  /** 前のサイズのインスタンスで、文が終わったものを止める。すべて止めたら知らせる（同時に動く時間の終わり）。 */
  private async retireIdle(): Promise<void> {
    for (const size of [...this.previous]) {
      if ((this.inflight.get(size) ?? 0) > 0) continue;
      await this.stopSize(size);
      this.previous.delete(size);
    }
    if (this.previous.size > 0 || !this.overlapUnreported) return;
    try {
      await this.report(this.warehouse, "previous_stopped");
      this.overlapUnreported = false;
    } catch (e) {
      // 知らせられなければ、少し後にもう一度知らせる（遅れると、同時に動いた時間が少し長く数えられるだけ）。
      console.warn(JSON.stringify({ event: "warehouse_previous_stopped_unreported", warehouse: this.warehouse, error: String(e) }));
      this.retryAlarm();
    }
  }

  /** 門を作り直した後に残っているかもしれない、ほかのサイズのインスタンスを止める。 */
  private async stopOrphans(): Promise<void> {
    if (this.orphans.size === 0) return;
    for (const size of [...this.orphans]) {
      if (size === this.size) {
        this.orphans.delete(size);
        continue;
      }
      // 門を通った文がまだ使っているサイズは止めない（止められなかった後の立て直しで、動いている実体を残っているものと
      // 取り違えた場合など）。その文が終わったら leave が呼び直す。
      if ((this.inflight.get(size) ?? 0) > 0) continue;
      await this.stopSize(size);
      this.orphans.delete(size);
    }
    if (this.orphans.size > 0) return;
    this.overlapUnreported = true;
    await this.retireIdle();
  }

  private endSwitchWait(): void {
    const w = this.switchWait;
    this.switchWait = undefined;
    w?.resolve();
  }

  private report(id: string, event: WarehouseReport): Promise<WarehouseInfo> {
    return this.ask(() => this.account.warehouseEvent(id, event, this.warehouse));
  }

  /**
   * Account DO への問い合わせを、照合と同じ時間で打ち切る（答えない Account DO で起動・停止の順番を止めない）。
   * 打ち切ったら AUTHORIZATION_UNAVAILABLE（推測で起動・停止しない）。
   */
  private async ask<T>(call: () => Promise<T>): Promise<T> {
    try {
      return await withTimeout(call(), this.options.syncTimeoutMs);
    } catch (e) {
      if (e instanceof CoreFailure) throw e;
      throw edgeError(
        "AUTHORIZATION_UNAVAILABLE",
        `The authorization source (Account DO) is unavailable: ${e instanceof Error ? e.message : String(e)}`,
      );
    }
  }

  private async stopSize(size: string): Promise<void> {
    // Lifecycle transitions are serialized. Only release the query IDs observed
    // before a confirmed physical stop, never a later start or another size.
    if (!this.account.pendingReads) return this.engine.stop(size);
    let pending: string[];
    try {
      pending = await this.ask(() => this.account.pendingReads!(JSON.stringify([this.warehouse, size])));
    } finally {
      // An unavailable Account must not keep a billed instance running.
      await this.engine.stop(size);
    }
    for (const id of pending) await this.ask(() => this.account.readLease!(id, false));
  }

  private async stopInstance(): Promise<void> {
    this.clearTimer();
    this.draining = false;
    if (this.instance === null && this.previous.size === 0 && this.orphans.size === 0) {
      if (!(await this.engine.flush())) this.retryAlarm();
      return;
    }
    // 動いているサイズと前のサイズを止める。分からなければ（DOが作り直された後・止められなかった後）、すべてのサイズを。
    const sizes =
      this.instance === undefined || this.size === undefined
        ? [...WAREHOUSE_SIZES]
        : [...new Set([this.size, ...this.previous, ...this.orphans])];
    // 止め終わる前に来た文は、起動・停止の順番を待つ（動いていると思って送らない）。止められなければ「分からない」の
    // まま残し、次の判断で止め直す（止まったと記録しない）。
    this.instance = undefined;
    this.size = undefined;
    await Promise.all(sizes.map((s) => this.stopSize(s)));
    this.renewAt = null;
    this.previous.clear();
    this.orphans.clear();
    // 止めた後の停止の知らせ（drained）で、カタログが同時に動いた時間を数え終える。
    this.overlapUnreported = false;
    this.instance = null;
    // 知らせられなかった停止（Accountの記録）が残っていれば、少し後にもう一度知らせる。
    if (!(await this.engine.flush())) this.retryAlarm();
  }

  /** 手元の写しだけでの確認（awaitしない）。 */
  private localCheck(session: string, sql: string, allowed: Capability[] | undefined): { kind: "ok" } | { kind: "redirect"; warehouse: string } | { kind: "unknown" } {
    const reader = this.account.localReader ?? this.replica;
    if (reader === undefined || (!this.account.localReader && this.version === 0)) return { kind: "unknown" };
    try {
      const w = reader.call({ op: "session", session }).warehouse_id;
      if (w === null) return { kind: "unknown" };
      if (w !== this.warehouse) return { kind: "redirect", warehouse: w };
      const { bound } = reader.call({ op: "bind", started_ms: this.now(), session, sql, operation: random128(), ...(allowed ? { allowed } : {}) });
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

  private admit(
    session: string,
    sql: string,
    probe: boolean,
    allowed: Capability[] | undefined,
    run?: Run,
    size?: string,
    startedMs?: number,
    stageAccess?: StageAccess,
    ml: MlAction | undefined = undefined,
  ): Promise<Admitted> {
    return new Promise<Admitted>((resolve, reject) => {
      this.waiting.push({ session, sql, probe, allowed, run, size, startedMs, stageAccess, ml, resolve, reject });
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
        let replica: BindingReader;
        try {
          replica = this.account.localReader ?? await this.catchUp();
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

  private bindAndStart(replica: BindingReader, w: Waiting): Admitted {
    const toolDeadline = w.run?.deadlineMs;
    checkDeadline(toolDeadline, this.now);
    throwIfAborted(w.run);
    const info = replica.call({ op: "session", session: w.session });
    // キューや監査の配信を待つ間に主体が変わったら、受付時と異なる権限で実行しない。
    const actor = w.run?.actor;
    if (actor) checkActor(info, actor);
    if (info.warehouse_id === null) {
      throw edgeError("NO_CURRENT_WAREHOUSE", "No active warehouse selected in the current session.");
    }
    if (info.warehouse_id !== this.warehouse) return { kind: "redirect", warehouse: info.warehouse_id };
    // Rechecks use the same Time Travel boundaries, even after loading saved results.
    const startedMs = w.startedMs ?? this.now();
    const { version, bound } = replica.call({
      op: "bind",
      started_ms: startedMs,
      session: w.session,
      sql: w.sql,
      operation: random128(),
      ...(w.allowed ? { allowed: w.allowed } : {}),
      ...(w.stageAccess ? { stage_access: w.stageAccess } : {}),
    });
    if (this.account.localReader) this.version = version;
    if (bound.kind === "done") return { kind: "rows", rows: bound.rows, version, ...(bound.show && {show:bound.show}) };
    const baseRequest: WarehouseRequest = {
      ...bound.request,
      ...(w.ml === undefined ? {} : { ml: structuredClone(w.ml) }),
    };
    if (w.probe) return { kind: "probe", version, request: baseRequest };
    // 制御プレーンが作ったシステムビューの中の専用束縛に限り、アカウントの名前空間を補う。
    for (const view of baseRequest.views as { bindings?: { namespace: string; table: string }[] }[]) {
      for (const binding of view.bindings ?? []) {
        if (binding.namespace !== "__audit__" || binding.table !== "events") continue;
        if (!w.run?.auditNamespace) return { kind: "probe", version, request: baseRequest };
        binding.namespace = w.run.auditNamespace;
      }
    }
    // ABORT ALL QUERIES の後なら送らない。送ったら、中断はエンジンに頼む（ここから送るまでawaitを挟まない）。
    throwIfAborted(w.run);
    checkDeadline(toolDeadline, this.now);
    // 門を通った時点のサイズのインスタンスに送る（サイズの変更の後も、前のサイズで最後まで実行する）。
    const size = w.size;
    if (size === undefined) throw edgeError("INTERNAL_ERROR", "the statement has no instance to run on");
    if (w.run !== undefined) {
      if (info.user_id !== undefined) w.run.user = info.user_id;
      w.run.tag = info.query_tag ?? "";
      w.run.sent = !baseRequest.security.sequences && !baseRequest.views.some(savedView);
      w.run.size = size;
    }
    // エンジンの待ち行列で待てる時間は、照合した版のキューの上限から、門のキューで待った時間を引いた残り
    // （実行の時間の上限には数えない）。
    const times = engineTimeLimits(
      info.statement_timeout_in_seconds,
      info.statement_queued_timeout_in_seconds,
      this.secondMs,
      w.run,
      toolDeadline,
      this.now(),
    );
    const request =
      w.run === undefined
        ? baseRequest
        : {
            ...baseRequest,
            query_id: w.run.id,
            query_tag: w.run.tag ?? "",
            timeout_ms: times.timeoutMs,
            queue_timeout_ms: times.queueTimeoutMs,
          };
    if (request.views.some(savedView)) {
      const run = w.run;
      const objects = run?.objects;
      if (!objects || !run || request.operation_id !== null) throw missingPage();
      if (request.security.sequences) {
        throw edgeError("FEATURE_NOT_SUPPORTED", "Sequences in a saved-result query are not supported.");
      }
      const views = structuredClone(request.views);
      const response = attachResults(
        objects, this.warehouse, w.session, views,
        access => this.authorizePage(w.session, access, size),
        async sql => {
          try {
            const fresh = await this.admit(w.session, sql, true, ["read"]);
            return fresh.kind === "rows" ? fresh.show : undefined;
          } catch {
            throw missingPage();
          }
        },
      ).then(async pageDeadline => {
        // A query may join a saved result to a live table. Rebind that table
        // after all storage reads, without sending the stored data to the binder.
        const check = await this.admit(
          w.session, w.sql, true, w.allowed, run, undefined, startedMs, undefined, w.ml,
        );
        if (check.kind !== "probe" || JSON.stringify(check.request) !== JSON.stringify(baseRequest)
            || pageDeadline <= Date.now()) throw missingPage();
        throwIfAborted(run);
        checkDeadline(toolDeadline, this.now);
        const remaining = engineTimeLimits(
          info.statement_timeout_in_seconds,
          info.statement_queued_timeout_in_seconds,
          this.secondMs,
          run,
          toolDeadline,
          this.now(),
        );
        run.sent = true;
        run.sentAt = performance.now();
        return this.engine.execute(size, {
          ...request,
          timeout_ms: remaining.timeoutMs,
          queue_timeout_ms: remaining.queueTimeoutMs,
          views,
        });
      });
      return { kind: "started", response, request, version };
    }
    const ids = request.security.sequences;
    if (ids) {
      if (!this.account.reserveSequences) throw edgeError("INTERNAL_ERROR", "Missing sequence allocator.");
      const response = withTimeout(this.account.reserveSequences(ids), this.options.syncTimeoutMs).then(ranges => {
        throwIfAborted(w.run);
        checkDeadline(toolDeadline, this.now);
        const remaining = w.run === undefined
          ? undefined
          : engineTimeLimits(
              info.statement_timeout_in_seconds,
              info.statement_queued_timeout_in_seconds,
              this.secondMs,
              w.run,
              toolDeadline,
              this.now(),
            );
        if (w.run) { w.run.sent = true; w.run.sentAt = performance.now(); }
        return this.engine.execute(size, {
          ...request,
          ...(remaining === undefined ? {} : {
            timeout_ms: remaining.timeoutMs,
            queue_timeout_ms: remaining.queueTimeoutMs,
          }),
          security: { ...request.security, ranges },
        });
      });
      return { kind: "started", response, request, version };
    }
    if (w.run) w.run.sentAt = performance.now();
    return { kind: "started", response: this.engine.execute(size, request), request, version };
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

  /** 門を捨てる（プロセスの終了）。自動停止のタイマーを止め、もう予定しない。 */
  dispose(): void {
    this.disposed = true;
    this.clearTimer();
  }

  /** 実行中・キューで待っている・判定中の文も、起動・停止の処理や自動停止の予定もない（捨ててよい）。 */
  isIdle(): boolean {
    return (
      this.statementsIdle() &&
      this.lifeBusy === 0 &&
      !this.timerArmed &&
      !this.draining &&
      this.previous.size === 0 &&
      this.orphans.size === 0 &&
      // 応答の本文を送っている文も、そのインスタンスを使っている（捨てた門の後の門が止めてしまわないように）。
      this.inflight.size === 0 &&
      !this.overlapUnreported &&
      this.switchWait === undefined
    );
  }

  /** 写しの版（テスト・測定用）。 */
  replicaVersion(): number {
    return this.version;
  }
}
