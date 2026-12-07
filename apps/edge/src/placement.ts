// Durable Objectsの配置（計画1A-03のステップ5。【本番】の測定は計画1A-11）。
//
// DOは最初に作られた場所の近くに置かれ、その後は動かない。ウェアハウスのDO（門）・ContainerのDO・待機プールのDOは、
// Account DO と同じ地域に置く（門は文ごとに Account DO と照合し、Containerに送る）。配置のヒントは次の順に決める。
//
// 1. `GATE_LOCATION_HINT`（門などだけを別の地域に置く。測定用）
// 2. `ACCOUNT_LOCATION_HINT`（Account DO と同じヒント）
// 3. Account DO が自分の場所（`/cdn-cgi/trace` の国と拠点）から一度だけ調べて覚えた地域（`region()`）
//
// どれも分からなければヒントを付けない（作った要求の近く）。Account DO のインスタンスの名前（`ACCOUNT_INSTANCE`、
// 既定 "account"）も変数で変えられる。配置のヒントはベストエフォートなので、実際の場所（colo）は
// `/cdn-cgi/trace` で確かめて記録する（POST /v1/dev/placement）。
import { ACCOUNT_DO_NAME } from "./account/do";
import type { Env } from "./env";
import { hint } from "./region";

export { hint, regionOf } from "./region";

/** Account DO（権限の正本）の窓口。 */
export function accountStub(env: Env): DurableObjectStub<import("./account/do").AccountDO> {
  const id = env.ACCOUNT.idFromName(env.ACCOUNT_INSTANCE || ACCOUNT_DO_NAME);
  const locationHint = hint(env.ACCOUNT_LOCATION_HINT);
  return locationHint === undefined ? env.ACCOUNT.get(id) : env.ACCOUNT.get(id, { locationHint });
}

/** 変数で決めた、門などの配置のヒント（なければ Account DO が調べた地域を使う）。 */
export function fixedHint(env: Env): DurableObjectLocationHint | undefined {
  return hint(env.GATE_LOCATION_HINT) ?? hint(env.ACCOUNT_LOCATION_HINT);
}

/**
 * Account DO が調べた地域（このisolateで覚える。null は調べても分からなかった）。プロミスでなく値で覚える（Workersは、
 * 要求をまたいだプロミスの決着を許さない）。
 */
let detected: DurableObjectLocationHint | null | undefined;

/** 門・ContainerのDO・待機プールのDOの配置のヒント。Account DO に聞けなければヒントを付けない（覚えない）。 */
export async function placementHint(env: Env): Promise<DurableObjectLocationHint | undefined> {
  const fixed = fixedHint(env);
  if (fixed !== undefined) return fixed;
  if (detected === undefined) {
    try {
      detected = hint(await accountStub(env).region()) ?? null;
    } catch (e) {
      console.warn(JSON.stringify({ event: "placement_region_unavailable", error: String(e) }));
      return undefined;
    }
  }
  return detected ?? undefined;
}

/** テスト用: 覚えた地域を忘れる。 */
export function forgetDetectedRegion(): void {
  detected = undefined;
}

/** 名前の窓口を、配置のヒントを付けて引く。 */
export function stubOf<T extends Rpc.DurableObjectBranded | undefined>(
  ns: DurableObjectNamespace<T>,
  name: string,
  locationHint: DurableObjectLocationHint | undefined,
): DurableObjectStub<T> {
  const id = ns.idFromName(name);
  return locationHint === undefined ? ns.get(id) : ns.get(id, { locationHint });
}

/**
 * ウェアハウスのDO（文ごとの門）の窓口。`warehouse` はウェアハウスのオブジェクトID（32桁の16進。改名の後も同じDO、
 * 置き換えたウェアハウスは別のDO）。
 */
export function gateStub(
  env: Env,
  warehouse: string,
  locationHint: DurableObjectLocationHint | undefined,
): DurableObjectStub<import("./warehouse/do").WarehouseGateDO> {
  return stubOf(env.WAREHOUSE_GATE, warehouse, locationHint);
}

/** この処理が動いている場所。外向きの要求が出る拠点を、Cloudflareの `/cdn-cgi/trace` で調べる。 */
export async function whereAmI(): Promise<{ colo: string | null; loc: string | null }> {
  try {
    const text = await (await fetch("https://www.cloudflare.com/cdn-cgi/trace")).text();
    const get = (k: string) => text.match(new RegExp(`^${k}=(.*)$`, "m"))?.[1] ?? null;
    return { colo: get("colo"), loc: get("loc") };
  } catch {
    return { colo: null, loc: null };
  }
}
