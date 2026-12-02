// Durable Objectsの配置（計画07【本番】の測定）。
//
// DOは最初に作られた場所の近くに置かれ、その後は動かない。近い配置と遠い配置を比べるために、Account DOの
// インスタンスの名前（`ACCOUNT_INSTANCE`、既定 "account"）と配置のヒント（`ACCOUNT_LOCATION_HINT`）、
// ウェアハウスのDOの配置のヒント（`GATE_LOCATION_HINT`）を、変数で変えられるようにする。配置のヒントは
// ベストエフォートなので、実際の場所（colo）を `/cdn-cgi/trace` で確かめて記録する。
import { ACCOUNT_DO_NAME } from "./account/do";
import type { Env } from "./env";

/** Durable Objectsの配置のヒント（Cloudflareの地域の名前）。 */
const HINTS = new Set(["wnam", "enam", "sam", "weur", "eeur", "apac", "oc", "afr", "me"]);

function hint(value: string | undefined): DurableObjectLocationHint | undefined {
  if (value === undefined || value === "") return undefined;
  if (!HINTS.has(value)) throw new Error(`unknown location hint: ${value}`);
  return value as DurableObjectLocationHint;
}

/** Account DO（権限の正本）の窓口。 */
export function accountStub(env: Env): DurableObjectStub<import("./account/do").AccountDO> {
  const id = env.ACCOUNT.idFromName(env.ACCOUNT_INSTANCE || ACCOUNT_DO_NAME);
  const locationHint = hint(env.ACCOUNT_LOCATION_HINT);
  return locationHint === undefined ? env.ACCOUNT.get(id) : env.ACCOUNT.get(id, { locationHint });
}

/** ウェアハウスのDO（文ごとの門）の窓口。 */
export function gateStub(env: Env, warehouse: string): DurableObjectStub<import("./warehouse/do").WarehouseGateDO> {
  const id = env.WAREHOUSE_GATE.idFromName(warehouse);
  const locationHint = hint(env.GATE_LOCATION_HINT);
  return locationHint === undefined ? env.WAREHOUSE_GATE.get(id) : env.WAREHOUSE_GATE.get(id, { locationHint });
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
