// MCPのツール呼び出しの期限（仕様書 docs/spec/mcp-safeguards.md）。
// 期限は認証・入力検証の後にサーバーが決める絶対時刻（ミリ秒）。ツール引数では変えられない。
// 呼び出しごとの処理（ログイン・ゲートのキューと実行・AIの呼び出し）へは内部の値としてだけ渡す。
import { CoreFailure, edgeError } from "../core/wasm";

/** MCPの1回のツール呼び出しの上限（ミリ秒）。 */
export const MCP_DEADLINE_MS = 30_000;

/** setTimeout に渡せる最長の時間（ミリ秒）。 */
const MAX_TIMEOUT_MS = 2_147_483_647;

export function deadlineError(message = "The MCP tool call exceeded its 30 second deadline."): CoreFailure {
  return edgeError("STATEMENT_TIMEOUT", message);
}

export function deadlineAt(ms: number = MCP_DEADLINE_MS, now: () => number = () => Date.now()): number {
  return now() + ms;
}

export function isDeadline(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0;
}

export function expiredDeadline(deadlineMs: number | undefined, now: () => number = () => Date.now()): boolean {
  return deadlineMs !== undefined && now() >= deadlineMs;
}

export function checkDeadline(deadlineMs: number | undefined, now: () => number = () => Date.now()): void {
  if (expiredDeadline(deadlineMs, now)) throw deadlineError();
}

export function minDeadline(...values: (number | undefined)[]): number | undefined {
  let result: number | undefined;
  for (const value of values) {
    if (value !== undefined && (result === undefined || value < result)) result = value;
  }
  return result;
}

/** 期限に達したら一度だけ `fire` を呼ぶタイマーを予約する。返り値で解除する。 */
export function scheduleDeadline(
  deadlineMs: number,
  now: () => number,
  fire: () => void,
): () => void {
  let handle: ReturnType<typeof setTimeout> | undefined;
  let cancelled = false;
  const arm = (): void => {
    if (cancelled) return;
    const left = deadlineMs - now();
    if (left <= 0) {
      fire();
      return;
    }
    handle = setTimeout(() => {
      handle = undefined;
      if (cancelled) return;
      if (now() >= deadlineMs) fire();
      else arm();
    }, Math.min(MAX_TIMEOUT_MS, left));
    (handle as { unref?: () => void }).unref?.();
  };
  arm();
  return () => {
    cancelled = true;
    if (handle !== undefined) clearTimeout(handle);
    handle = undefined;
  };
}

/**
 * ツール処理全体を期限で打ち切る。期限を過ぎたら STATEMENT_TIMEOUT で失敗する。
 * 実際の処理の中断は、期限を内部で受け取った層（ゲート・AI・エンジン）が行う。
 */
export async function withDeadline<T>(
  work: (deadlineMs: number) => Promise<T>,
  ms: number = MCP_DEADLINE_MS,
  now: () => number = () => Date.now(),
): Promise<T> {
  const at = deadlineAt(ms, now);
  let cleanup: (() => void) | undefined;
  const timeout = new Promise<never>((_, reject) => {
    cleanup = scheduleDeadline(at, now, () => reject(deadlineError()));
  });
  try {
    const result = await Promise.race([work(at), timeout]);
    // work が同期的に期限を越えて返った場合も、成功を採用しない。
    if (now() >= at) throw deadlineError();
    return result;
  } finally {
    cleanup?.();
  }
}
