// ウェアハウスDOの起動・停止の規則（計画06b）。サイズ（インスタンス種別）は起動のたびに指定する。Containerの実体から切り離し、テストで差し替えられるようにする。
//
// - 起動の前にBudget DOの許可を得る。許可が得られない・Budget DOと通信できないときは起動しない（fail closed）。
// - 連続稼働の上限（runDeadline）でalarmから destroy() する。
// - 一定の間隔でBudget DOに稼働を報告し、停止を求められたか、通信できなければ destroy() する。
// - Containerを止めたとき、または報告の時に止まっていると分かったときに、台帳に停止を書く。
//   Containerの終了を monitor() で待たない。待っている間はDOが動いているとみなされ、アイドル停止が始まらない
//   （wrangler dev で確認。docs/measurements/06b-local-containers.md）。
import type { Denial, Grant, HeartbeatResult, InstanceType } from "./budget";

/**
 * 報告の間隔（秒）の既定値。alarmもDOを動かし、アイドル停止の時間を数え直させるので、アイドル停止より長くする
 * （ウェアハウスDOはアイドル停止＋30秒を渡す）。
 */
export const HEARTBEAT_SECONDS = 90;
/**
 * エンジンの寿命を台帳の expiresAt より短くする余裕（秒）。エンジンは自分のプロセスが始まってから数えるので、
 * Containerの用意にかかる時間と、DOどうしの時計のずれを見込む。
 */
export const LIFETIME_SLACK_SECONDS = 30;
/** これより短い寿命しか残っていない許可では起動しない（秒）。 */
export const MIN_LIFETIME_SECONDS = 60;
/** destroy() に失敗したときに、もう一度止めるまでの間隔。 */
export const DESTROY_RETRY_SECONDS = 30;

export interface BudgetClient {
  acquire(warehouse: string, instanceType: InstanceType): Promise<Grant | Denial>;
  heartbeat(leaseId: string): Promise<HeartbeatResult>;
  release(leaseId: string): Promise<void>;
}

export interface ContainerOps {
  running(): boolean;
  /** Containerを起動し、ポートが開くまで待つ。`leaseId` は記録用（終了は monitor() で待たない。冒頭の説明）。 */
  start(maxLifetimeSeconds: number, instanceType: InstanceType, leaseId: string, source: StartSource): Promise<void>;
  /** SIGKILLで止める。 */
  destroy(): Promise<void>;
}

/** 起動の元。`snapshot` はウェアハウスDOが保存したスナップショット（ファイルシステムだけ）から起動する（計画06b【本番】の測定）。 */
export type StartSource = "image" | "snapshot";

export type Callback = "enforceMaxRun" | "heartbeat";

export interface Scheduler {
  schedule(delaySeconds: number, callback: Callback, leaseId: string): Promise<void>;
  /** 終わった稼働の予定を消す（古いalarmがDOを動かし、次の稼働のアイドル停止を遅らせないように）。 */
  cancel(leaseId: string): Promise<void>;
}

export interface StoredLease {
  id: string;
  instanceType: InstanceType;
  startedAt: number;
  runDeadline: number;
  expiresAt: number;
  maxLifetimeSeconds: number;
}

export interface LeaseStorage {
  get(): Promise<StoredLease | undefined>;
  put(lease: StoredLease): Promise<void>;
  delete(): Promise<void>;
}

export type StartResult =
  | { ok: true; alreadyRunning: boolean; lease: StoredLease }
  | { ok: false; reason: Denial["reason"] | "start_failed" | "size_mismatch"; detail?: string };

export class WarehouseController {
  constructor(
    private readonly warehouse: string,
    private readonly budget: BudgetClient,
    private readonly container: ContainerOps,
    private readonly scheduler: Scheduler,
    private readonly storage: LeaseStorage,
    private readonly now: () => number = Date.now,
    private readonly heartbeatSeconds: number = HEARTBEAT_SECONDS,
  ) {}

  /** 起動と停止を1つずつ行う（起動は許可の取得からポートが開くまで）。 */
  private queue: Promise<unknown> = Promise.resolve();

  private serialize<T>(f: () => Promise<T>): Promise<T> {
    const run = this.queue.then(f);
    this.queue = run.catch(() => undefined);
    return run;
  }

  /**
   * 起動。同じウェアハウスへの起動と停止の要求は1つずつ処理する。DOは別のDOへのRPCを待つ間に次の要求を進めるので、
   * 直列にしないと、2つの起動がどちらも許可を得て古い（閉じられた）稼働でストレージを上書きしたり、
   * 停止が成功を返した後に、待っていた起動がContainerを起動したりしうる。
   */
  start(instanceType: InstanceType, source: StartSource = "image"): Promise<StartResult> {
    return this.serialize(() => this.startOne(instanceType, source));
  }

  private async startOne(instanceType: InstanceType, source: StartSource): Promise<StartResult> {
    const current = await this.storage.get();
    if (current !== undefined && this.container.running()) {
      if (current.instanceType !== instanceType) {
        return { ok: false, reason: "size_mismatch", detail: `running as ${current.instanceType}` };
      }
      return { ok: true, alreadyRunning: true, lease: current };
    }
    if (current !== undefined) {
      // 前の稼働のContainerは自分で止まっていた（アイドル停止など。報告がまだ気づいていない）。新しい稼働の前に
      // 台帳を閉じ、その予定を消す。残すと古いalarmがDOを動かし、新しい稼働のアイドル停止を遅らせる。
      await this.stopped(current.id);
    }
    let grant: Grant | Denial;
    try {
      grant = await this.budget.acquire(this.warehouse, instanceType);
    } catch (e) {
      return { ok: false, reason: "ledger_unavailable", detail: String(e) };
    }
    if (!grant.ok) return grant;
    // 寿命は、許可を得た時刻から数えた expiresAt までの残りにする。許可の応答が遅れても、台帳が稼働を
    // 数えなくなった後までContainerが動くことはない。
    const lifetime = Math.floor((grant.lease.expiresAt - this.now()) / 1000) - LIFETIME_SLACK_SECONDS;
    if (lifetime < MIN_LIFETIME_SECONDS) {
      await this.budget.release(grant.lease.id).catch(() => undefined);
      return { ok: false, reason: "start_failed", detail: `the grant left only ${lifetime}s of lifetime` };
    }
    const lease: StoredLease = {
      id: grant.lease.id,
      instanceType,
      startedAt: grant.lease.startedAt,
      runDeadline: grant.lease.runDeadline,
      expiresAt: grant.lease.expiresAt,
      maxLifetimeSeconds: lifetime,
    };
    await this.storage.put(lease);
    // 起動の前に止める予定を入れる。起動の途中で失敗・中断しても、alarmが後始末をする。
    const now = this.now();
    await this.scheduler.schedule(Math.max(0, (lease.runDeadline - now) / 1000), "enforceMaxRun", lease.id);
    await this.scheduler.schedule(this.heartbeatSeconds, "heartbeat", lease.id);
    try {
      await this.container.start(lifetime, instanceType, lease.id, source);
    } catch (e) {
      // 止まったと確かめられたときだけ台帳の稼働を閉じる。止められなければ稼働を残し、alarmで止め直す
      // （閉じてしまうと、動いているContainerが同時稼働にも累計にも数えられなくなる）。
      await this.destroyAndConfirm(lease.id);
      return { ok: false, reason: "start_failed", detail: String(e) };
    }
    return { ok: true, alreadyRunning: false, lease };
  }

  /** 停止。処理中の起動があれば、それが終わってから止める。止まっていれば止めない（ウェアハウスのDOは何度でも呼ぶ）。 */
  stop(): Promise<void> {
    return this.serialize(async () => {
      const lease = await this.storage.get();
      if (this.container.running()) await this.container.destroy();
      if (lease !== undefined) await this.releaseLease(lease.id);
    });
  }

  /** alarm: 連続稼働の上限。 */
  async enforceMaxRun(leaseId: string): Promise<boolean> {
    const lease = await this.storage.get();
    if (lease === undefined || lease.id !== leaseId) return false;
    await this.destroyAndConfirm(leaseId);
    return true;
  }

  /** alarm: Budget DOへの稼働の報告。止めたら真。 */
  async heartbeat(leaseId: string): Promise<boolean> {
    const lease = await this.storage.get();
    if (lease === undefined || lease.id !== leaseId) return false;
    if (!this.container.running()) {
      // アイドル停止・寿命・Containerの異常終了で止まっていた。台帳に停止を書く。
      await this.stopped(leaseId);
      return false;
    }
    let hb: HeartbeatResult;
    try {
      hb = await this.budget.heartbeat(leaseId);
    } catch {
      hb = { continue: false, reason: "ledger_unavailable" };
    }
    // RPCを待つ間に、停止と次の起動が済んでいることがある。古い稼働への応答で、新しい稼働を止めない。
    if ((await this.storage.get())?.id !== leaseId) return false;
    if (!hb.continue) {
      await this.destroyAndConfirm(leaseId);
      return true;
    }
    await this.scheduler.schedule(this.heartbeatSeconds, "heartbeat", leaseId);
    return false;
  }

  /**
   * Containerが止まった。`leaseId` は止まったContainerの稼働。
   * 次の起動の後に呼ばれても、新しい稼働を閉じない（台帳はその稼働だけを閉じ、保存した稼働は一致するときだけ消す）。
   */
  async stopped(leaseId: string): Promise<void> {
    await this.releaseLease(leaseId);
  }

  private async releaseLease(id: string): Promise<void> {
    try {
      await this.budget.release(id);
    } catch {
      // 台帳に書けなくても、稼働は expiresAt で終わったとみなされる（budget.ts）。
    }
    // release を待つ間に新しい稼働が始まっていることがある。消すのは、まだ同じ稼働のときだけ。
    const current = await this.storage.get();
    if (current?.id === id) await this.storage.delete();
    await this.scheduler.cancel(id);
  }

  /**
   * Containerを止め、止まったら台帳の稼働を閉じる。destroy() が失敗しても、もう動いていなければ止まったとみなす。
   * 止められなければ稼働を残し（閉じると、動いているContainerが同時稼働にも累計にも数えられなくなる）、
   * 少し後にもう一度 enforceMaxRun で止める。
   */
  private async destroyAndConfirm(leaseId: string): Promise<boolean> {
    try {
      await this.container.destroy();
    } catch {
      if (this.container.running()) {
        await this.scheduler.schedule(DESTROY_RETRY_SECONDS, "enforceMaxRun", leaseId);
        return false;
      }
    }
    await this.releaseLease(leaseId);
    return true;
  }
}
