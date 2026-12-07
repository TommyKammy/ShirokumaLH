// 待機プール（仕様書 §6.3・§6.4。計画1A-03のステップ4の後半）。
//
// どのウェアハウスにも属さない XSMALL の実体を `WARM_POOL_SIZE` 個（既定0）先に起動しておき、ウェアハウスが停止中から
// 起動する（RESUME・自動起動・サイズの変更）ときに門が1つ引き取って、そのウェアハウスの実体にする。引き取ったら補充する。
//
// - アカウントで1つ（Workersは Durable Object `WarmPoolDO`、ネイティブ版はプロセスの中）。
// - 待機中の実体も費用の上限で数える（同時に動く数・1日の実行時間）。稼働の名前は `<スロット>@XSMALL@`（門の名前が空。
//   ウェアハウスの門と取り違えない。crates/core の usage.rs）。門が引き取るときは、枠を空けずにウェアハウスの名前へ
//   付け替える（metered.ts の fromPool）。付け替えの答えが届かなかったかもしれない引き取りは、少し後にプールの名前の
//   稼働を閉じる（付け替えていれば何もしない）。
// - ほかの起動が同時に動く数の上限（アカウント・Budget DO）で断られたら、門が待機中の実体を1つ止めさせて枠を空ける
//   （`yield`）。そのあとしばらくは補充しない。だから同時に動く数の上限が小さいと、プールは何も動いていないときだけ効く。
// - 1日の実行時間は、許可の `renew_at` に確かめ直し、使い切っていたら待機中の実体をすべて止める。
// - 待機中の実体は定期的に確かめる（Workersでは、この要求がContainerのDOのアイドル停止を遅らせる。連続稼働の上限で
//   止まっていたら閉じて補充する）。
import type { InstanceGrant } from "../core/types";
import type { GateTimer } from "./gate";

/** 待機させるサイズ（既定のサイズ）。 */
export const POOL_SIZE = "XSMALL";

/** 待機中の実体の稼働の名前（門の名前を空にする）。 */
export function poolKey(slot: string): string {
  return `${slot}@${POOL_SIZE}@`;
}

/** 引き取った待機中の実体。`name` は実体を引く名前（ContainerのDO・プロセス）、`key` は稼働の名前。 */
export interface PoolSlot {
  name: string;
  key: string;
}

/** 門から見た待機プール。 */
export interface PoolPort {
  /** 待機中の実体を1つ引き取る（なければ null。補充を始める）。稼働の付け替えは門が行う。 */
  claim(size: string): Promise<PoolSlot | null>;
  /** 待機中の実体を1つ止めて枠を空ける（ほかの起動が同時に動く数の上限で断られた）。止めたら真。 */
  yield(): Promise<boolean>;
}

/** 費用の上限のためのアカウントの操作（metered.ts の UsagePort の一部と、確かめ直し）。 */
export interface PoolUsage {
  instanceStart(instance: string, size: string): Promise<InstanceGrant>;
  instanceStop(instance: string): Promise<void>;
  instanceRenew(): Promise<InstanceGrant>;
}

/** 待機中の実体（`slot` の名前の XSMALL）を動かす。 */
export interface PoolEngine {
  /** 起動し、準備ができるまで待つ。 */
  start(slot: string): Promise<void>;
  stop(slot: string): Promise<void>;
  /** 動いているか（Workersでは、この確かめがアイドル停止を遅らせる）。 */
  alive(slot: string): Promise<boolean>;
}

export interface PoolState {
  /** 次のスロットの番号。 */
  next: number;
  /** 待機中のスロット。 */
  ready: string[];
  /** 待機中のスロットを起動した時刻（待機できる時間を過ぎたら引き取らせずに入れ替える）。 */
  since: Record<string, number>;
  /** 起動の途中のスロット（作り直された後は、止めてから閉じる）。 */
  starting: string[];
  /** 止められなかったスロット（止まったら閉じる）。 */
  dying: string[];
  /** 閉じられなかった稼働の名前。 */
  stale: string[];
  /** 門に引き取らせたスロットと、その時刻（付け替えが届いたか分からなければ、少し後に閉じる）。 */
  claimed: { slot: string; at: number }[];
  /** この時刻までは補充しない（枠を空けた後）。 */
  holdUntil: number;
}

export interface PoolStore {
  load(): Promise<PoolState | undefined>;
  save(state: PoolState): Promise<void>;
}

export interface PoolOptions {
  /** 待機中の実体を確かめる間隔（ContainerのDOのアイドル停止より短くする）。 */
  keepAliveMs: number;
  /** 引き取りから、プールの名前の稼働を閉じるまで（付け替えの答えを待つ時間より長くする）。 */
  claimGraceMs: number;
  /** 枠を空けてから補充しない時間。 */
  yieldHoldMs: number;
  /** 補充や停止に失敗したときに、もう一度行うまで。 */
  retryMs: number;
  /**
   * 待機できる時間。これを過ぎたスロットは引き取らせずに止めて入れ替える（Cloudflareでは連続稼働の上限（900秒）で
   * Containerが止まるので、引き取ったウェアハウスに十分な時間を残す）。
   */
  maxReadyMs: number;
}

export const DEFAULT_POOL_OPTIONS: PoolOptions = {
  keepAliveMs: 30_000,
  claimGraceMs: 120_000,
  yieldHoldMs: 60_000,
  retryMs: 30_000,
  maxReadyMs: 600_000,
};

function emptyState(): PoolState {
  return { next: 1, ready: [], since: {}, starting: [], dying: [], stale: [], claimed: [], holdUntil: 0 };
}

export class WarmPool implements PoolPort {
  private state: PoolState | undefined;
  private loading: Promise<PoolState> | undefined;
  /** 1日の実行時間を確かめ直す時刻（分からなければ null。待機中のものがあれば次の判断で確かめる）。 */
  private renewAt: number | null = null;
  private ticking: Promise<void> | undefined;
  private again = false;
  private disposed = false;

  constructor(
    /** 待機させる数（`WARM_POOL_SIZE`）。 */
    private readonly target: number,
    private readonly usage: PoolUsage,
    private readonly engine: PoolEngine,
    private readonly store: PoolStore,
    private readonly timer: GateTimer,
    private readonly now: () => number = Date.now,
    private readonly options: PoolOptions = DEFAULT_POOL_OPTIONS,
  ) {}

  private load(): Promise<PoolState> {
    if (this.state !== undefined) return Promise.resolve(this.state);
    this.loading ??= this.store.load().then((s) => {
      const state = s ?? emptyState();
      state.since ??= {};
      // 作り直す前に起動の途中だったスロットは、動いているかもしれない。止めてから閉じる。
      state.dying.push(...state.starting);
      state.starting = [];
      this.state = state;
      return state;
    });
    return this.loading;
  }

  private save(): Promise<void> {
    return this.state === undefined ? Promise.resolve() : this.store.save(this.state);
  }

  /** 待機中・起動の途中・止め直すスロット（ネイティブ版の終了で止める）。 */
  slots(): string[] {
    const s = this.state;
    return s === undefined ? [] : [...s.ready, ...s.starting, ...s.dying];
  }

  /** 待機中のスロットの数（テスト用）。 */
  readyCount(): number {
    return this.state?.ready.length ?? 0;
  }

  async claim(size: string): Promise<PoolSlot | null> {
    if (size !== POOL_SIZE || this.target === 0) return null;
    const state = await this.load();
    let slot = state.ready.shift();
    // 待機できる時間を過ぎたスロットは引き取らせない（止めて入れ替える。判断はalarmで行う）。
    while (slot !== undefined && this.expired(state, slot)) {
      delete state.since[slot];
      state.dying.push(slot);
      slot = state.ready.shift();
    }
    if (slot === undefined) {
      await this.save();
      this.kick();
      return null;
    }
    delete state.since[slot];
    state.claimed.push({ slot, at: this.now() });
    await this.save();
    console.log(JSON.stringify({ event: "warm_pool_claimed", slot }));
    this.kick();
    return { name: slot, key: poolKey(slot) };
  }

  private expired(state: PoolState, slot: string): boolean {
    const since = state.since[slot];
    return since !== undefined && this.now() - since >= this.options.maxReadyMs;
  }

  async yield(): Promise<boolean> {
    const state = await this.load();
    const slot = state.ready.pop();
    if (slot === undefined) return false;
    delete state.since[slot];
    state.holdUntil = this.now() + this.options.yieldHoldMs;
    // 止める前に dying に残す（止める途中で作り直されても、止め直して閉じる）。
    state.dying.push(slot);
    await this.save();
    console.log(JSON.stringify({ event: "warm_pool_yielded", slot }));
    const stopped = await this.retire(slot);
    // 残った待機中の実体の確かめ（1日の実行時間・動いているか）の予定を遅らせない。判断し直して、補充だけを
    // holdUntil まで止める（decide が確かめる時刻・やり直し・holdUntil の早い方を予定する）。
    this.kick();
    return stopped;
  }

  /** 補充を始める（すぐに判断する）。 */
  kick(): void {
    if (this.target === 0 && this.state === undefined) return;
    this.schedule(this.now());
  }

  private schedule(at: number): void {
    if (!this.disposed) this.timer.set(at);
  }

  /** 判断をやめる（ネイティブ版の終了）。 */
  dispose(): void {
    this.disposed = true;
    this.timer.clear();
  }

  /**
   * 待機中・起動の途中のスロットを外して、まとめて dying に移してから（1回の保存）、1つずつ止めて閉じる（止める途中で
   * 作り直されても、残りのスロットも止め直して閉じる）。すべて止めたら真。
   */
  private async retireAll(slots: string[]): Promise<boolean> {
    if (slots.length === 0) return true;
    const state = await this.load();
    state.ready = state.ready.filter((s) => !slots.includes(s));
    state.starting = state.starting.filter((s) => !slots.includes(s));
    for (const slot of slots) {
      delete state.since[slot];
      if (!state.dying.includes(slot)) state.dying.push(slot);
    }
    await this.save();
    let all = true;
    for (const slot of slots) all = (await this.retire(slot)) && all;
    return all;
  }

  /**
   * スロットを止めて稼働を閉じる。止める前に dying に、止めた後は閉じるまで stale に残す（途中で作り直されても、
   * 止め直して閉じる）。止められなければ dying に残す（稼働は閉じない）。止めたら真。
   */
  private async retire(slot: string): Promise<boolean> {
    const state = await this.load();
    delete state.since[slot];
    if (!state.dying.includes(slot)) {
      state.dying.push(slot);
      await this.save();
    }
    try {
      await this.engine.stop(slot);
    } catch (e) {
      console.warn(JSON.stringify({ event: "warm_pool_stop_failed", slot, error: String(e) }));
      return false;
    }
    const key = poolKey(slot);
    state.dying = state.dying.filter((s) => s !== slot);
    if (!state.stale.includes(key)) state.stale.push(key);
    await this.save();
    await this.close(key);
    return true;
  }

  private async close(key: string): Promise<void> {
    const state = await this.load();
    try {
      await this.usage.instanceStop(key);
      state.stale = state.stale.filter((k) => k !== key);
    } catch (e) {
      console.warn(JSON.stringify({ event: "warm_pool_stop_report_failed", instance: key, error: String(e) }));
      if (!state.stale.includes(key)) state.stale.push(key);
    }
    await this.save();
  }

  /** 定期の判断（DOのalarm・setTimeout）。同時に呼ばれたら、今の判断の後にもう一度行う。 */
  tick(): Promise<void> {
    if (this.ticking !== undefined) {
      this.again = true;
      return this.ticking;
    }
    this.ticking = (async () => {
      try {
        do {
          this.again = false;
          await this.decide();
        } while (this.again);
      } finally {
        this.ticking = undefined;
      }
    })();
    return this.ticking;
  }

  private async decide(): Promise<void> {
    const state = await this.load();
    const now = this.now();
    let retry = false;
    // 止められなかったスロットを止め直し、閉じられなかった稼働を閉じ直す。
    for (const slot of [...state.dying]) retry = !(await this.retire(slot)) || retry;
    for (const key of [...state.stale]) await this.close(key);
    // 引き取らせてから時間が経ったスロットの、プールの名前の稼働を閉じる（門が付け替えていれば何もしない）。
    for (const c of [...state.claimed]) {
      if (now - c.at < this.options.claimGraceMs) continue;
      state.claimed = state.claimed.filter((x) => x !== c);
      await this.close(poolKey(c.slot));
    }
    // 多すぎる分（WARM_POOL_SIZE を減らした）を止める。
    if (state.ready.length > this.target) {
      retry = !(await this.retireAll(state.ready.slice(this.target))) || retry;
    }
    // 待機できる時間を過ぎたスロットを止めて入れ替える（引き取ったウェアハウスに連続稼働の時間を残す）。
    retry = !(await this.retireAll(state.ready.filter((slot) => this.expired(state, slot)))) || retry;
    // 待機中の実体が動いているか確かめる（連続稼働の上限・異常終了で止まっていたら閉じる）。
    for (const slot of [...state.ready]) {
      const alive = await this.engine.alive(slot).catch(() => false);
      if (alive || !state.ready.includes(slot)) continue;
      console.warn(JSON.stringify({ event: "warm_pool_slot_lost", slot }));
      retry = !(await this.retireAll([slot])) || retry;
    }
    // 1日の実行時間を確かめ直す。使い切っていたら待機中の実体をすべて止める（日が変われば補充する）。
    let exhausted = false;
    if (state.ready.length > 0 && (this.renewAt === null || now >= this.renewAt)) {
      try {
        const g = await this.usage.instanceRenew();
        if (g.granted) this.renewAt = g.renew_at;
        else {
          exhausted = true;
          this.renewAt = null;
          retry = !(await this.retireAll([...state.ready])) || retry;
        }
      } catch (e) {
        console.warn(JSON.stringify({ event: "warm_pool_renew_failed", error: String(e) }));
        // 過ぎた確かめ直しの時刻で、すぐにもう一度呼ばない（答えない Account DO を続けて呼ばない）。
        this.renewAt = now + this.options.retryMs;
        retry = true;
      }
    }
    if (!exhausted && now >= state.holdUntil) retry = !(await this.fill()) || retry;
    // 次の判断: 待機中のものがあれば確かめる間隔で、失敗があればやり直しの間隔で。何もなければ止める。
    const active =
      state.ready.length + state.starting.length + state.dying.length + state.stale.length + state.claimed.length > 0;
    let at: number | null = null;
    const earliest = (t: number) => {
      at = at === null ? t : Math.min(at, t);
    };
    if (state.ready.length > 0) earliest(now + this.options.keepAliveMs);
    if (this.renewAt !== null && state.ready.length > 0) earliest(this.renewAt);
    if (retry || exhausted || state.dying.length + state.stale.length > 0) earliest(now + this.options.retryMs);
    if (state.claimed.length > 0) earliest(Math.min(...state.claimed.map((c) => c.at + this.options.claimGraceMs)));
    if (this.now() < state.holdUntil && state.ready.length < this.target) earliest(state.holdUntil);
    if (at !== null) this.schedule(at);
    else if (!active && !this.disposed) this.timer.clear();
  }

  /** 足りない分を1つずつ起動する。断られた・失敗したら偽（少し後にもう一度）。 */
  private async fill(): Promise<boolean> {
    const state = await this.load();
    while (state.ready.length + state.starting.length < this.target) {
      // 起動を待つ間に枠を空けた（yield）なら、その枠を取り戻さない。
      if (this.now() < state.holdUntil) return true;
      const slot = `pool-${state.next}`;
      state.next++;
      state.starting.push(slot);
      await this.save();
      const key = poolKey(slot);
      const done = async () => {
        state.starting = state.starting.filter((s) => s !== slot);
        await this.save();
      };
      let g: InstanceGrant;
      try {
        g = await this.usage.instanceStart(key, POOL_SIZE);
      } catch (e) {
        // 答えが届かなかった。記録されたかもしれないので閉じておく（起動はしていない）。
        console.warn(JSON.stringify({ event: "warm_pool_start_unanswered", slot, error: String(e) }));
        // 起動の途中から外すのと同時に stale に残す（閉じる前に作り直されても閉じ直す）。
        state.starting = state.starting.filter((s) => s !== slot);
        if (!state.stale.includes(key)) state.stale.push(key);
        await this.save();
        await this.close(key);
        return false;
      }
      if (!g.granted) {
        await done();
        return false;
      }
      if (g.renew_at !== null) this.renewAt = this.renewAt === null ? g.renew_at : Math.min(this.renewAt, g.renew_at);
      try {
        await this.engine.start(slot);
      } catch (e) {
        console.warn(JSON.stringify({ event: "warm_pool_start_failed", slot, error: String(e) }));
        // 起動の途中から外すのと同時に dying に移す（止める前に作り直されても止め直して閉じる）。
        await this.retireAll([slot]);
        return false;
      }
      state.starting = state.starting.filter((s) => s !== slot);
      // 起動の間に WARM_POOL_SIZE を超えることはない（1つずつ起動する）。
      state.ready.push(slot);
      state.since[slot] = this.now();
      await this.save();
      console.log(JSON.stringify({ event: "warm_pool_ready", slot }));
    }
    return true;
  }
}
