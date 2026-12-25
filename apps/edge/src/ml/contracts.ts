// ML モデルの内部契約（docs/spec/ml-timeseries.md、docs/spec/ml-classification.md）。
// エンジンへ渡す ml 指定と、コアの ml_plan が返す計画を実行前に検査する。
export type MlAction =
  | { action: "train"; season_length?: number }
  | { action: "train_classification" }
  | { action: "forecast"; artifact: string; periods: number }
  | { action: "anomaly"; artifact: string; timestamp: string; value: number }
  | { action: "classification"; artifact: string; features: number[] };

export interface MlPlan {
  select_sql: string;
  proof: string;
  ml: MlAction;
}

/** 成果物の生バイト数の上限と下限（1〜32768バイト）。 */
export const ML_ARTIFACT_MAX_BYTES = 32768;

const STANDARD_BASE64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const I64_MIN = -(1n << 63n);
const I64_MAX = (1n << 63n) - 1n;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function hasOnlyKeys(raw: Record<string, unknown>, allowed: readonly string[]): boolean {
  return Object.keys(raw).every(key => allowed.includes(key));
}

function isSeasonLength(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 2 && value <= 64;
}

function isPeriods(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1 && value <= 120;
}

function parseFeatures(value: unknown): number[] | null {
  if (!Array.isArray(value) || value.length < 1 || value.length > 16) return null;
  const features: number[] = [];
  for (let index = 0; index < value.length; index++) {
    const feature = value[index];
    if (typeof feature !== "number" || !Number.isFinite(feature)) return null;
    features.push(feature);
  }
  return features;
}

function isStandardArtifact(value: unknown): value is string {
  if (typeof value !== "string" || value.length === 0) return false;
  if (value.length > Math.ceil(ML_ARTIFACT_MAX_BYTES / 3) * 4) return false;
  if (value.length % 4 !== 0 || !STANDARD_BASE64.test(value)) return false;
  const padding = value.endsWith("==") ? 2 : value.endsWith("=") ? 1 : 0;
  const bytes = (value.length / 4) * 3 - padding;
  return bytes >= 1 && bytes <= ML_ARTIFACT_MAX_BYTES;
}

function isTimestamp(value: unknown): value is string {
  if (typeof value !== "string" || !/^-?(?:0|[1-9][0-9]*)$/.test(value)) return false;
  try {
    const parsed = BigInt(value);
    return parsed >= I64_MIN && parsed <= I64_MAX;
  } catch {
    return false;
  }
}

/**
 * エンジンへ渡す ML 動作を検査し、既知の項目だけのオブジェクトに正規化する。
 * 未対応の動作や不正な値は null（呼び出し側で拒否する）。
 */
export function parseMlAction(raw: unknown): MlAction | null {
  if (!isRecord(raw)) return null;
  switch (raw.action) {
    case "train": {
      if (!Object.hasOwn(raw, "season_length") || raw.season_length === undefined) {
        return { action: "train" };
      }
      if (!isSeasonLength(raw.season_length)) return null;
      return { action: "train", season_length: raw.season_length };
    }
    case "train_classification":
      if (!hasOnlyKeys(raw, ["action"])) return null;
      return { action: "train_classification" };
    case "forecast": {
      if (!isStandardArtifact(raw.artifact) || !isPeriods(raw.periods)) return null;
      return { action: "forecast", artifact: raw.artifact, periods: raw.periods };
    }
    case "anomaly": {
      if (
        !isStandardArtifact(raw.artifact) ||
        !isTimestamp(raw.timestamp) ||
        typeof raw.value !== "number" ||
        !Number.isFinite(raw.value)
      ) {
        return null;
      }
      return { action: "anomaly", artifact: raw.artifact, timestamp: raw.timestamp, value: raw.value };
    }
    case "classification": {
      if (!hasOnlyKeys(raw, ["action", "artifact", "features"])) return null;
      const features = parseFeatures(raw.features);
      if (!isStandardArtifact(raw.artifact) || features === null) return null;
      return { action: "classification", artifact: raw.artifact, features };
    }
    default:
      return null;
  }
}

/** コアの ml_plan を検査し、正規化した計画にする。 */
export function parseMlPlan(raw: unknown): MlPlan | null {
  if (!isRecord(raw)) return null;
  const selectSql = raw.select_sql;
  const proof = raw.proof;
  const ml = parseMlAction(raw.ml);
  if (
    typeof selectSql !== "string" ||
    selectSql.trim().length === 0 ||
    typeof proof !== "string" ||
    proof.length === 0 ||
    ml === null
  ) {
    return null;
  }
  return { select_sql: selectSql, proof, ml };
}

/** 前後の ml_plan で動作が変わっていないこと（正規化済みの値で比較）。 */
export function sameMlAction(a: MlAction, b: MlAction): boolean {
  if (a.action !== b.action) return false;
  switch (a.action) {
    case "train":
      return b.action === "train" && a.season_length === b.season_length;
    case "train_classification":
      return b.action === "train_classification";
    case "forecast":
      return b.action === "forecast" && a.artifact === b.artifact && a.periods === b.periods;
    case "anomaly":
      return b.action === "anomaly" &&
        a.artifact === b.artifact &&
        a.timestamp === b.timestamp &&
        Object.is(a.value, b.value);
    case "classification":
      return b.action === "classification" &&
        a.artifact === b.artifact &&
        a.features.length === b.features.length &&
        a.features.every((value, index) => Object.is(value, b.features[index]));
  }
}
