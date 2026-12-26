// 費用の上限（仕様書 §6.4。計画1A-03のステップ4）を、実体（EnginePort）の起動・停止と文の送信に掛ける。
//
// - 起動の前に、アカウント（Account DO・ネイティブ版の制御プレーン）に許可を求め、稼働を記録する。両ターゲットで
//   同じ判定になる（Cloudflareでは、加えて Budget DO が月の金額と連続稼働の上限で止める。cost-guard §3）。
//   同時に動く数の上限なら InstanceLimit（サイズの変更は、前のサイズを止めてから起動する）。1日の実行時間なら
//   RESOURCE_LIMIT_EXCEEDED。
// - 止めたら停止を記録する。止まったと確かめるまで（起動に失敗しても、止められなければ）稼働は閉じない。知らせられ
//   なかった停止は覚えておき、門の alarm で知らせ直す（ウェアハウスが削除された後も）。止めずに残った稼働
//   （ContainerのDOのアイドル停止など）は、門が止めて知らせた（drained）ときに、その門の分をカタログが閉じる。
// - 1日の実行時間は、許可の `renew_at` に門が確かめ直す（onGrant で知らせる）。
// - 書き込みの文の応答（`x-shirokuma-added-bytes`）から、コミットが書いたバイト数を保存量に足す。
// - 待機プール（pool.ts）があれば、停止中からの起動で待機中の実体を引き取り（fromPool）、その稼働を枠を空けずにこの門の
//   門へ付け替える。同時に動く数の上限で起動を断られたら、待機中の実体を1つ止めさせて（yield）もう一度起動する。
import type { InstanceGrant } from "../core/types";
import { edgeError } from "../core/wasm";
import { type EnginePort, InstanceLimit } from "./gate";
import type { PoolPort, PoolSlot } from "./pool";

/** 費用の上限のためのアカウントの操作。 */
export interface UsagePort {
  /** `replaces` があれば、その名前で動いている稼働（待機プール）を付け替える（枠を空けない）。 */
  instanceStart(instance: string, size: string, replaces?: string): Promise<InstanceGrant>;
  instanceStop(instance: string): Promise<void>;
  /** 門 `gate` のサイズ `size` の実体を止めた（どの名前で記録したか分からない）。その門とサイズの稼働を閉じる。 */
  gateInstanceStop(gate: string, size: string): Promise<void>;
  storageAdded(bytes: number): Promise<void>;
}

/**
 * 稼働を数えるインスタンスの名前。ウェアハウスのオブジェクトIDとサイズに、門（実体を引くキー。ContainerのDOと
 * ネイティブ版のプロセス）を付ける。門もオブジェクトIDで引くので、改名の後も同じ稼働のまま。待機プールの稼働は門が
 * 空（`<slot>@XSMALL@`）。停止中になったら、そう知らせた門の分を閉じる。
 */
export function usageKey(warehouseId: string, size: string, gate: string): string {
  return `${warehouseId}@${size}@${gate}`;
}

/** 費用の上限を掛けた実体。 */
export interface MeteredEngine extends EnginePort {
  /** 得た許可を忘れる（次の起動でアカウントに聞き直す）。記録させた稼働の名前は覚えておく（止めたら閉じる）。 */
  forget(): void;
  /** このサイズの稼働を記録させたまま、まだ止まったと確かめていない（起動に失敗して止められなかったものを含む）。 */
  holds(size: string): boolean;
  /** 知らせられなかった停止を知らせ直す。残りがなければ真。 */
  flush(): Promise<boolean>;
  /**
   * 待機プールの実体を引き取って、このサイズの実体にする（このサイズが動いていないと門が分かっているときだけ呼ぶ）。
   * 引き取れなければ偽（呼んだ側が ensureRunning で起動する）。
   */
  fromPool(size: string, known: boolean): Promise<boolean>;
}

/** 応答の、コミットが書いたバイト数。 */
export function addedBytes(response: Response): number {
  const n = Number(response.headers.get("x-shirokuma-added-bytes") ?? "");
  return Number.isSafeInteger(n) && n > 0 ? n : 0;
}

export function meteredEngine(
  inner: EnginePort,
  usage: UsagePort,
  /** 門（実体を引くキー。ウェアハウスのオブジェクトID）。 */
  gate: string,
  /** ウェアハウスのオブジェクトID（分からなければ undefined）。 */
  warehouseId: () => string | undefined,
  /** 許可を得た（`renew_at` に1日の実行時間を確かめ直す）。 */
  onGrant: (renewAt: number | null) => void,
  /** 知らせ直す停止や、止まったと確かめていない実体が残った（門が少し後にもう一度判断する）。 */
  onPending: () => void = () => undefined,
  /** 待機プール（なければ使わない）。 */
  pool?: PoolPort,
): MeteredEngine {
  // この門が稼働を記録させて、まだ止めたと知らせていないサイズと、その稼働の名前。
  const held = new Map<string, string>();
  // 許可を確かめ済みのサイズ（文ごとにアカウントに聞かない）。forget で忘れる（稼働の名前は held に残す）。
  const fresh = new Set<string>();
  const key = (size: string): string => {
    const id = warehouseId();
    if (id === undefined) throw edgeError("INTERNAL_ERROR", "the warehouse has no object ID to count its instances");
    return usageKey(id, size, gate);
  };
  // 止めたのに知らせられなかった停止（サイズごと。名前が分からなければ undefined で、門とサイズで閉じる）。
  const pending = new Map<string, string | undefined>();
  // 停止の知らせに失敗したサイズ（回復をログに残すため）。実体の停止に失敗したサイズも含む。
  const reportFailing = new Set<string>();
  const stopFailing = new Set<string>();
  // 足せなかった保存量（バイト）。答えが届かずに足されていた場合は多めに数える側に倒す。
  let owed = 0;
  const reportStorage = async (): Promise<void> => {
    // 知らせる分を先に取り分ける（同時に終わった書き込みや alarm の知らせ直しが、同じバイト数を二度足さない）。
    // 知らせられなければ戻す。
    const bytes = owed;
    if (bytes === 0) return;
    owed -= bytes;
    try {
      await usage.storageAdded(bytes);
    } catch (e) {
      owed += bytes;
      console.warn(JSON.stringify({ event: "storage_report_failed", bytes, error: String(e) }));
      onPending();
    }
  };
  // 付け替え（待機プールの引き取り）の答えが届かず、記録されたかもしれない名前（止めたら held と
  // 合わせて閉じる）。
  const uncertain = new Map<string, string>();
  // 待機プールから引き取って、まだ稼働を付け替えていないサイズと、プールの稼働の名前。
  const claimed = new Map<string, string>();
  const tell = async (size: string, k: string | undefined): Promise<void> => {
    if (k !== undefined) await usage.instanceStop(k);
    else await usage.gateInstanceStop(gate, size);
  };
  /** 停止の知らせを1つ届ける。成功したら未送信・失敗中の印を消し、回復をログに残す。 */
  const deliverStop = async (size: string, k: string | undefined): Promise<void> => {
    await tell(size, k);
    pending.delete(size);
    if (reportFailing.delete(size)) {
      console.log(JSON.stringify({ event: "instance_stop_report_recovered", instance: k ?? `${gate}/${size}` }));
    }
  };
  /** 止めた後の停止の知らせ。知らせられなければ覚えておき、門に知らせ直しを頼む（稼働を閉じ損ねない）。 */
  const stopped = async (size: string, k: string | undefined): Promise<void> => {
    try {
      await deliverStop(size, k);
    } catch (e) {
      console.warn(JSON.stringify({ event: "instance_stop_report_failed", instance: k ?? `${gate}/${size}`, error: String(e) }));
      reportFailing.add(size);
      pending.set(size, k);
      onPending();
    }
  };
  const start = async (size: string): Promise<void> => {
    // 前に止めたこのサイズの停止を知らせ終えてから起動する（知らせ直しで、新しい稼働を閉じない）。
    if (pending.has(size)) {
      try {
        await deliverStop(size, pending.get(size));
      } catch (e) {
        console.warn(JSON.stringify({ event: "instance_stop_report_failed", instance: pending.get(size) ?? `${gate}/${size}`, error: String(e) }));
        reportFailing.add(size);
        onPending();
        throw e;
      }
    }
    const k = key(size);
    const old = held.get(size);
    if (!fresh.has(size) || old !== k) {
      // 待機プールから引き取った実体なら、プールの稼働を枠を空けずにこの門へ付け替える（CREATE OR REPLACE は別の
      // オブジェクトIDの、別の門と実体。前の実体は前のIDの門が止める）。
      const fromPool = old === undefined ? claimed.get(size) : undefined;
      claimed.delete(size);
      let g: InstanceGrant;
      try {
        g = await usage.instanceStart(k, size, fromPool);
      } catch (e) {
        // 答えが届かなかった（打ち切り）。アカウントは記録したかもしれない。
        if (old === undefined) {
          // 記録されたかもしれない。動いているものとして持ち（holds）、門がこのサイズの実体を止めて確かめてから
          // 停止を知らせる（門が作り直された後は、このサイズの実体が前から動いていることがある）。
          held.set(size, k);
          // 付け替えたかどうか分からない。止めたらプールの名前でも閉じる。
          if (fromPool !== undefined) uncertain.set(size, fromPool);
          onPending();
        }
        throw e;
      }
      if (!g.granted) {
        fresh.delete(size);
        if (g.limit === "instances") throw new InstanceLimit(g.message);
        throw edgeError("RESOURCE_LIMIT_EXCEEDED", g.message);
      }
      held.set(size, k);
      fresh.add(size);
      onGrant(g.renew_at);
    }
    try {
      await inner.ensureRunning(size);
    } catch (e) {
      // 起動できなかった。止まったと確かめてから稼働を閉じる（Containerは、起動に失敗しても止め損ねて動き続けることが
      // ある）。止められなければ稼働を残し（holds）、門が止め直す。
      fresh.delete(size);
      try {
        await inner.stop(size);
      } catch (stopError) {
        console.warn(JSON.stringify({ event: "failed_start_stop_failed", instance: k, error: String(stopError) }));
        onPending();
        throw e;
      }
      held.delete(size);
      await stopped(size, k);
      throw e;
    }
  };
  return {
    forget: () => fresh.clear(),
    holds: (size) => held.has(size),
    async flush() {
      for (const [size, k] of [...pending]) await stopped(size, k);
      await reportStorage();
      return pending.size === 0 && owed === 0;
    },
    async ensureRunning(size) {
      try {
        await start(size);
      } catch (e) {
        // 同時に動く数の上限（アカウント・Budget DO）で断られた。待機中の実体を止めて枠を空けられたら、もう一度起動する。
        if (!(e instanceof InstanceLimit) || pool === undefined) throw e;
        const freed = await pool.yield().catch((yieldError: unknown) => {
          console.warn(JSON.stringify({ event: "warm_pool_yield_failed", error: String(yieldError) }));
          return false;
        });
        if (!freed) throw e;
        await start(size);
      }
    },
    async fromPool(size, known) {
      if (pool === undefined || inner.adopt === undefined || held.has(size) || pending.has(size)) return false;
      // 止まっていると門が知らなければ（作り直された後）、実体に確かめる（動いていれば、それを使う）。
      if (!known) {
        const running = inner.isRunning === undefined ? true : await inner.isRunning(size).catch(() => true);
        if (running) return false;
      }
      let slot: PoolSlot | null;
      try {
        slot = await pool.claim(size);
      } catch (e) {
        console.warn(JSON.stringify({ event: "warm_pool_claim_failed", error: String(e) }));
        return false;
      }
      if (slot === null) return false;
      // 以後このサイズの要求は引き取った実体へ送る（止めたら元に戻る）。
      await inner.adopt(size, slot.name);
      claimed.set(size, slot.key);
      try {
        await start(size);
      } catch (e) {
        claimed.delete(size);
        // 稼働を付け替えられず、許可も得られなかった（プールの稼働はもう閉じられていた）。引き取った実体を止める。
        if (!held.has(size)) {
          await inner.stop(size).catch((stopError: unknown) => {
            console.warn(JSON.stringify({ event: "warm_pool_adopted_stop_failed", slot: slot.name, error: String(stopError) }));
          });
        }
        throw e;
      }
      return true;
    },
    async stop(size) {
      try {
        await inner.stop(size);
      } catch (e) {
        // 実体を止められなかった。稼働は閉じず、門に少し後の再試行を頼む（閉じると動いている実体が数えられない）。
        stopFailing.add(size);
        console.warn(JSON.stringify({ event: "instance_stop_failed", instance: held.get(size) ?? `${gate}/${size}`, error: String(e) }));
        onPending();
        throw e;
      }
      if (stopFailing.delete(size)) {
        console.log(JSON.stringify({ event: "instance_stop_recovered", instance: held.get(size) ?? `${gate}/${size}` }));
      }
      // どの名前で記録したか覚えていなければ（門が作り直された後。ウェアハウスが削除されていればオブジェクトIDも分からない）、
      // 門とサイズで閉じる（門とサイズが同じ稼働は同じ実体）。
      const k = held.get(size);
      const maybe = uncertain.get(size);
      held.delete(size);
      uncertain.delete(size);
      fresh.delete(size);
      await stopped(size, k);
      // 付け替えたかもしれない名前も閉じる（知らせられなければ、門とサイズで閉じ直す）。
      if (maybe !== undefined && maybe !== k) {
        await usage.instanceStop(maybe).catch(() => {
          reportFailing.add(size);
          pending.set(size, undefined);
          onPending();
        });
      }
    },
    async execute(size, request) {
      const response = await inner.execute(size, request);
      const bytes = addedBytes(response);
      if (bytes > 0) {
        // 次の書き込みの判定に間に合うように、応答を返す前に足す。足せなくても文の結果は変えない（コミットは済んだ）。
        // 足せなかったバイト数は覚えておき、次の知らせと門の alarm で足し直す（保存量の上限を素通りさせない）。
        owed += bytes;
        await reportStorage();
      }
      return response;
    },
    checkMappingPins: (size, pins) => inner.checkMappingPins(size, pins),
    ...(inner.profile ? { profile: (size, queryId) => inner.profile!(size, queryId) } : {}),
    cancel: (size, queryId, reason) => inner.cancel(size, queryId, reason),
  };
}
