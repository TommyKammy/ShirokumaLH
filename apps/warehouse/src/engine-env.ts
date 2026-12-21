// Containerのエンジンに渡す環境変数（計画06c）。
//
// - カタログ: Workerに URI・ウェアハウス・トークンの3つが揃ったときだけ渡す。揃わなければ、エンジンは
//   /healthz だけに答える待機の状態で起動し、外への通信も開けない（06bと同じ）。
// - メモリと退避: インスタンスの割り当てより小さい上限を付け、超えた分はディスクへ退避させる
//   （crates/engine/src/runtime.rs）。上限を付けないと、DataFusionは割り当てを超えて使い、Containerが落ちる。
// - 文の待ち行列: ハッシュ結合の構築側は退避できないので、重い文を同時に流すと上限で失敗する（SF10 の Q18・Q21 を
//   8 GiB で2本同時に流して失敗した）。同時に実行する文を既定1本にし、残りは待たせる。
import { INSTANCE_SPECS, type InstanceType } from "./budget";
import type { Env } from "./env";

export const ENGINE_PORT = 8080;
/** 退避の置き場所。イメージは scratch なので /tmp もない。エンジンが作る。 */
export const SPILL_DIR = "/spill";

export interface Catalog {
  uri: string;
  warehouse: string;
  token: string;
  kind?: string;
  version?: string;
}

export function catalogFromEnv(env: Pick<Env, "SHIROKUMA_CATALOG_URI" | "SHIROKUMA_WAREHOUSE" | "SHIROKUMA_CATALOG_TOKEN" | "SHIROKUMA_CATALOG_TYPE" | "SHIROKUMA_CATALOG_VERSION">): Catalog | null {
  const uri = env.SHIROKUMA_CATALOG_URI?.trim();
  const warehouse = env.SHIROKUMA_WAREHOUSE?.trim();
  const token = env.SHIROKUMA_CATALOG_TOKEN?.trim();
  if (!uri || !warehouse || !token) return null;
  return {
    uri, warehouse, token,
    ...(env.SHIROKUMA_CATALOG_TYPE && { kind: env.SHIROKUMA_CATALOG_TYPE }),
    ...(env.SHIROKUMA_CATALOG_VERSION && { version: env.SHIROKUMA_CATALOG_VERSION }),
  };
}

/**
 * メモリの上限は割り当ての2/3（Arrowの配列のうちプールに数えないものと、カタログ・R2の読み込みの分を残す）。
 * 退避の上限はディスクの6割（イメージとログの分を残す）。並列度はvCPUの数（1未満は1）。
 */
/** 同時に実行する文の数。変数の値が正の整数でなければ既定の1。 */
export function maxStatements(raw: string | undefined): number {
  const n = Number(raw);
  return Number.isInteger(n) && n > 0 ? n : 1;
}

export function resourceEnv(type: InstanceType, statements = 1): Record<string, string> {
  const s = INSTANCE_SPECS[type];
  const mib = Math.floor((s.memoryGiB * 1024 * 2) / 3);
  const spillMiB = Math.floor(s.diskGB * 1024 * 0.6);
  return {
    SHIROKUMA_MEMORY_LIMIT: `${mib}M`,
    SHIROKUMA_SPILL_DIR: SPILL_DIR,
    SHIROKUMA_SPILL_LIMIT: `${spillMiB}M`,
    SHIROKUMA_TARGET_PARTITIONS: String(Math.max(1, Math.floor(s.vcpu))),
    SHIROKUMA_MAX_CONCURRENT_STATEMENTS: String(statements),
  };
}

export function engineEnv(type: InstanceType, catalog: Catalog | null, statements = 1): Record<string, string> {
  const env: Record<string, string> = {
    SHIROKUMA_LISTEN: `0.0.0.0:${ENGINE_PORT}`,
    // scratch には /tmp がない。COPY の一時ファイルもエンジンが作成する退避先に置く。
    TMPDIR: SPILL_DIR,
    ...resourceEnv(type, statements),
  };
  if (catalog !== null) {
    Object.assign(env, {
      SHIROKUMA_CATALOG_URI: catalog.uri,
      ...(catalog.kind && { SHIROKUMA_CATALOG_TYPE: catalog.kind }),
      ...(catalog.version && { SHIROKUMA_CATALOG_VERSION: catalog.version }),
      SHIROKUMA_WAREHOUSE: catalog.warehouse,
      SHIROKUMA_CATALOG_TOKEN: catalog.token,
      // Basin Catalog は、ストレージの資格情報をカタログが払い出す（docs/ops/production-06a-basin.md）。
      SHIROKUMA_CATALOG_VENDED_CREDENTIALS: "true",
      SHIROKUMA_S3_REGION: "auto",
    });
  }
  return env;
}
