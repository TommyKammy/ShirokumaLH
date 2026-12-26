// 時刻の表示は端末のローカル時刻に統一する。数値・数字列は epoch（マイクロ秒・ミリ秒・秒）として扱う。
function integerEpochMs(digits: string) {
  const negative = digits.startsWith("-");
  const absolute = negative ? digits.slice(1) : digits;
  if (!/^\d+$/.test(absolute)) return null;
  let micros: bigint;
  try {
    micros =
      absolute.length >= 14
        ? BigInt(absolute) / 1000n
        : absolute.length >= 11
          ? BigInt(absolute)
          : BigInt(absolute) * 1000n;
  } catch {
    return null;
  }
  const value = Number(negative ? -micros : micros);
  return Number.isFinite(value) ? value : null;
}

function numericEpochMs(value: number) {
  if (!Number.isFinite(value)) return null;
  const absolute = Math.abs(value);
  if (absolute >= 1e14) return value / 1000;
  if (absolute >= 1e11) return value;
  return value * 1000;
}

export function timestampMs(value: unknown): number | null {
  if (value == null) return null;
  if (typeof value === "bigint") {
    const negative = value < 0n;
    const absolute = negative ? -value : value;
    const digits = absolute.toString().length;
    const millis =
      digits >= 14 ? value / 1000n : digits >= 11 ? value : value * 1000n;
    const number = Number(millis);
    return Number.isFinite(number) ? number : null;
  }
  if (typeof value === "number") return numericEpochMs(value);
  const raw = String(value).trim();
  if (!raw) return null;
  if (/^-?\d+$/.test(raw)) return integerEpochMs(raw);
  const iso = raw.replace(" ", "T").replace(/ ([+-]\d{2})(\d{2})$/, "$1:$2");
  const date = new Date(/(?:Z|[+-]\d{2}:\d{2})$/.test(iso) ? iso : iso + "Z");
  return Number.isFinite(date.getTime()) ? date.getTime() : null;
}

export function formatTimestamp(value: unknown) {
  const ms = timestampMs(value);
  if (ms === null) return "—";
  const date = new Date(ms);
  return Number.isFinite(date.getTime()) ? date.toLocaleString("ja-JP") : "—";
}
