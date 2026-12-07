// 費用の上限（仕様書 §6.4。計画1A-03のステップ4）を、実体（EnginePort）の起動・停止と文の送信に掛ける。
//
// - 起動の前に、アカウント（Account DO・ネイティブ版の制御プレーン）に許可を求め、稼働を記録する。両ターゲットで
//   同じ判定になる（Cloudflareでは、加えて Budget DO が月の金額と連続稼働の上限で止める。cost-guard §3）。
//   同時に動く数の上限なら InstanceLimit（サイズの変更は、前のサイズを止めてから起動する）。1日の実行時間なら
//   RESOURCE_LIMIT_EXCEEDED。
// - 止めたら停止を記録する。止めずに残った稼働（ContainerのDOのアイドル停止など）は、ウェアハウスが SUSPENDED に
//   なったときに、そう知らせた門の分をカタログが閉じる（多めに数える側に倒す）。
// - 1日の実行時間は、許可の `renew_at` に門が確かめ直す（onGrant で知らせる）。
// - 書き込みの文の応答（`x-shirokuma-added-bytes`）から、コミットが書いたバイト数を保存量に足す。
import type { InstanceGrant } from "../core/types";
import { edgeError } from "../core/wasm";
import { type EnginePort, InstanceLimit } from "./gate";

/** 費用の上限のためのアカウントの操作。 */
export interface UsagePort {
  /** `replaces` があれば、その名前で動いている稼働を付け替える（枠を空けない）。 */
  instanceStart(instance: string, size: string, replaces?: string): Promise<InstanceGrant>;
  instanceStop(instance: string): Promise<void>;
  /** 門 `gate` のサイズ `size` の実体を止めた（どの名前で記録したか分からない）。その門とサイズの稼働を閉じる。 */
  gateInstanceStop(gate: string, size: string): Promise<void>;
  storageAdded(bytes: number): Promise<void>;
}

/**
 * 稼働を数えるインスタンスの名前。ウェアハウスのオブジェクトIDとサイズに、門の名前（実体を名前で引く。ContainerのDOと
 * ネイティブ版のプロセス）を付ける。改名の直後は、前の名前の門が実行中の文のために前の実体を残し、新しい名前の門が
 * 別の実体を起動するので、別の稼働として数える。停止中になったら、そう知らせた門の分を閉じる。
 */
export function usageKey(warehouseId: string, size: string, gate: string): string {
  return `${warehouseId}@${size}@${gate}`;
}

/** 費用の上限を掛けた実体。 */
export interface MeteredEngine extends EnginePort {
  /** 得た許可を忘れる（次の起動でアカウントに聞き直す）。記録させた稼働の名前は覚えておく（止めたら閉じる）。 */
  forget(): void;
}

/** 応答の、コミットが書いたバイト数。 */
export function addedBytes(response: Response): number {
  const n = Number(response.headers.get("x-shirokuma-added-bytes") ?? "");
  return Number.isSafeInteger(n) && n > 0 ? n : 0;
}

export function meteredEngine(
  inner: EnginePort,
  usage: UsagePort,
  /** 門の名前（実体を引く名前）。 */
  gate: string,
  /** 今のウェアハウスのオブジェクトID（分からなければ undefined）。 */
  warehouseId: () => string | undefined,
  /** 許可を得た（`renew_at` に1日の実行時間を確かめ直す）。 */
  onGrant: (renewAt: number | null) => void,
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
  const warn = (instance: string) => (e: unknown) => {
    // 止めたことは変わらない。知らせられなければ、ウェアハウスが停止中になったときにカタログが稼働を閉じる。
    console.warn(JSON.stringify({ event: "instance_stop_report_failed", instance, error: String(e) }));
  };
  return {
    forget: () => fresh.clear(),
    async ensureRunning(size) {
      const k = key(size);
      const old = held.get(size);
      if (!fresh.has(size) || old !== k) {
        // CREATE OR REPLACE で、動いている実体を新しいオブジェクトIDのウェアハウスが使い続ける。前のIDの稼働を、枠を
        // 空けずに新しいIDへ付け替える（同じ実体を2つと数えず、その間にほかのウェアハウスに枠を取られない）。
        const replaces = old !== undefined && old !== k ? old : undefined;
        const g = await usage.instanceStart(k, size, replaces);
        if (!g.granted) {
          // 前のIDの稼働はアカウントで閉じられていた（付け替えるものがなかった）。
          if (replaces !== undefined) held.delete(size);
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
        // 起動できなかった。稼働を閉じる（閉じられなければ、SUSPENDED になったときにカタログが閉じる）。
        held.delete(size);
        fresh.delete(size);
        await usage.instanceStop(k).catch(() => undefined);
        throw e;
      }
    },
    async stop(size) {
      await inner.stop(size);
      const k = held.get(size);
      held.delete(size);
      fresh.delete(size);
      if (k !== undefined) {
        await usage.instanceStop(k).catch(warn(k));
        return;
      }
      // どの名前で記録したか覚えていない（門が作り直された後。ウェアハウスが削除されていればオブジェクトIDも分からない）。
      // 門とサイズが同じ稼働は同じ実体なので、それを閉じる。
      await usage.gateInstanceStop(gate, size).catch(warn(`${gate}/${size}`));
    },
    async execute(size, request) {
      const response = await inner.execute(size, request);
      const bytes = addedBytes(response);
      if (bytes > 0) {
        // 次の書き込みの判定に間に合うように、応答を返す前に足す。足せなくても文の結果は変えない（コミットは済んだ）。
        await usage.storageAdded(bytes).catch((e: unknown) => {
          console.warn(JSON.stringify({ event: "storage_report_failed", bytes, error: String(e) }));
        });
      }
      return response;
    },
    cancel: (size, queryId) => inner.cancel(size, queryId),
  };
}
