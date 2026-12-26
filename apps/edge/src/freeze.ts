// 3B-03 停止移送: メンテナンス凍結の入口・DO用の共通判定。
//
// ACCOUNT_MAINTENANCE_FROZEN=1 のとき、新しい要求・Task/Pipe・GC・ウェアハウスの起動を受け付けない。
// 凍結は実行中の処理を強制終了するものではない。停止・中断・停止通知・自動停止など、停止に必要な経路は
// このモジュールでは拒否しない（入口の HTTP も /healthz だけは生存確認として残す）。
import { CoreFailure } from "./core/wasm";

export const MAINTENANCE_FROZEN_ENV = "ACCOUNT_MAINTENANCE_FROZEN" as const;
export const MAINTENANCE_FROZEN_CODE = "ACCOUNT_MAINTENANCE_FROZEN" as const;
export const MAINTENANCE_FROZEN_SQLSTATE = "57P03";
export const MAINTENANCE_FROZEN_STATUS = 503;
export const MAINTENANCE_FROZEN_MESSAGE = "The account is frozen for maintenance and does not accept new work.";

/** 環境変数の値が文字列 "1" のときだけ凍結する（未設定・"0"・その他の値は通常運転）。 */
export function isMaintenanceFrozen(source: unknown): boolean {
  if (source === null || (typeof source !== "object" && typeof source !== "function")) return false;
  return (source as Record<string, unknown>)[MAINTENANCE_FROZEN_ENV] === "1";
}

/** 凍結中に新しい作業を断るための共通エラー（HTTP 503、SQLSTATE 57P03）。 */
export function maintenanceFrozenFailure(): CoreFailure {
  return new CoreFailure({
    code: MAINTENANCE_FROZEN_CODE,
    sqlstate: MAINTENANCE_FROZEN_SQLSTATE,
    status: MAINTENANCE_FROZEN_STATUS,
    message: MAINTENANCE_FROZEN_MESSAGE,
  });
}

/** 凍結中なら例外にする（DO の RPC から Outcome のエラーにする経路で使う）。 */
export function assertMaintenanceOpen(source: unknown): void {
  if (isMaintenanceFrozen(source)) throw maintenanceFrozenFailure();
}

/** 凍結中の HTTP 応答（ほかのエラーと同じ JSON の形）。 */
export function maintenanceFrozenResponse(): Response {
  return Response.json(
    {
      code: MAINTENANCE_FROZEN_CODE,
      sqlstate: MAINTENANCE_FROZEN_SQLSTATE,
      message: MAINTENANCE_FROZEN_MESSAGE,
    },
    { status: MAINTENANCE_FROZEN_STATUS, headers: { "cache-control": "no-store" } },
  );
}

/**
 * 入口で止める要求か。生存確認の GET/HEAD /healthz だけは通す。それ以外は認証・Account DO・D1・
 * ウェアハウス DO に触れる前に断る。認証済みの要求でも新規の SQL・アップロード・管理操作は通さない。
 */
export function maintenanceFrozenResponseFor(request: Request, source: unknown): Response | null {
  if (!isMaintenanceFrozen(source)) return null;
  if ((request.method === "GET" || request.method === "HEAD") && new URL(request.url).pathname === "/healthz") return null;
  return maintenanceFrozenResponse();
}
