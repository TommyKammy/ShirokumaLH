// Account・Budget・実体の稼働秒数を同じ時計の値として突合し、許容を超えるズレや不正な入力を運用通知する
// （計画3B-05）。3つは別の記録・検知経路を持つため、異常終了や停止通知の遅延では検知時刻の差がそのまま
// 秒数の差になる。値が欠落・NaN・無限大・負数のときは成功にしない。
export interface UsageSecondsSnapshot {
  actualSeconds: number;
  budgetSeconds: number;
  accountSeconds: number;
}

export interface UsageDrift {
  pair: "account_vs_budget" | "account_vs_actual" | "budget_vs_actual";
  driftSeconds: number;
}

export interface ReconcileUsageOptions {
  warehouse?: string;
  /** 許容する差（秒）。省略時は0（同じ時計なら一致する期待）。有限の非負数だけを受け付ける。 */
  toleranceSeconds?: number;
}

export interface UsageReconcileError {
  field: string;
  reason: "missing" | "invalid_type" | "not_finite" | "negative";
}

export interface UsageReconcileResult {
  ok: boolean;
  /** 入力が不正なときは null（ドリフトなしの 0 と区別する）。 */
  maxDriftSeconds: number | null;
  drifts: UsageDrift[];
  errors: UsageReconcileError[];
}

/** stage3b-observe の usage_reconciliation_mismatch と同じ許容（spread > tolerance + 1e-6 で失敗）。 */
const DRIFT_EPSILON = 1e-6;

function validateNumber(value: unknown, field: string, errors: UsageReconcileError[]): value is number {
  if (value === undefined || value === null) {
    errors.push({ field, reason: "missing" });
    return false;
  }
  if (typeof value !== "number") {
    errors.push({ field, reason: "invalid_type" });
    return false;
  }
  if (!Number.isFinite(value)) {
    errors.push({ field, reason: "not_finite" });
    return false;
  }
  if (value < 0) {
    errors.push({ field, reason: "negative" });
    return false;
  }
  return true;
}

/**
 * 3者の秒数を突合する。差は「左 − 右」の符号付き秒数で残し、許容を超える差があれば `warehouse_usage_drift`、
 * 入力に欠落・NaN・無限大・負数があれば `warehouse_usage_invalid` を構造化ログで通知する。
 * 入力が不正なときは ok=false・maxDriftSeconds=null とし、drifts は空、errors に理由を返す。
 */
export function reconcileUsageSeconds(
  snapshot: UsageSecondsSnapshot,
  options: ReconcileUsageOptions = {},
): UsageReconcileResult {
  const errors: UsageReconcileError[] = [];
  const values = snapshot !== null && typeof snapshot === "object"
    ? snapshot as unknown as Record<string, unknown>
    : {};
  const actualValid = validateNumber(values.actualSeconds, "actualSeconds", errors);
  const budgetValid = validateNumber(values.budgetSeconds, "budgetSeconds", errors);
  const accountValid = validateNumber(values.accountSeconds, "accountSeconds", errors);

  let tolerance = 0;
  if (options === null || typeof options !== "object") {
    errors.push({ field: "options", reason: "invalid_type" });
  } else if (options.toleranceSeconds !== undefined) {
    const candidate = options.toleranceSeconds;
    if (validateNumber(candidate, "toleranceSeconds", errors)) tolerance = candidate;
  }

  if (errors.length > 0 || !actualValid || !budgetValid || !accountValid) {
    console.warn(
      JSON.stringify({
        event: "warehouse_usage_invalid",
        ...(options !== null && typeof options === "object" && options.warehouse !== undefined
          ? { warehouse: options.warehouse }
          : {}),
        errors,
      }),
    );
    return { ok: false, maxDriftSeconds: null, drifts: [], errors };
  }

  const pairs: [UsageDrift["pair"], number][] = [
    ["account_vs_budget", (values.accountSeconds as number) - (values.budgetSeconds as number)],
    ["account_vs_actual", (values.accountSeconds as number) - (values.actualSeconds as number)],
    ["budget_vs_actual", (values.budgetSeconds as number) - (values.actualSeconds as number)],
  ];
  const drifts = pairs
    .filter(([, drift]) => Math.abs(drift) > tolerance + DRIFT_EPSILON)
    .map(([pair, driftSeconds]) => ({ pair, driftSeconds }));
  const maxDriftSeconds = drifts.reduce((max, drift) => Math.max(max, Math.abs(drift.driftSeconds)), 0);
  const result: UsageReconcileResult = { ok: drifts.length === 0, maxDriftSeconds, drifts, errors: [] };
  if (!result.ok) {
    console.warn(
      JSON.stringify({
        event: "warehouse_usage_drift",
        ...(options.warehouse === undefined ? {} : { warehouse: options.warehouse }),
        actual_seconds: values.actualSeconds,
        budget_seconds: values.budgetSeconds,
        account_seconds: values.accountSeconds,
        tolerance_seconds: tolerance,
        max_drift_seconds: maxDriftSeconds,
        drifts: drifts.map((drift) => ({ pair: drift.pair, drift_seconds: drift.driftSeconds })),
      }),
    );
  }
  return result;
}
