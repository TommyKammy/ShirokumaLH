// 3C-04 MCP の日時・高精度数値・NULL（既存の Web 表示と結果上限の契約を保つ）。
import { Field, List, Struct, Int16, Int32, makeData as structData,
  DateDay,
  DateMillisecond,
  Decimal,
  Int64,
  Table,
  TimestampMicrosecond,
  TimestampMillisecond,
  TimestampNanosecond,
  TimestampSecond,
  makeData,
  makeVector,
  tableToIPC,
} from "apache-arrow";
import { describe, expect, it } from "vitest";
import { MCP_MAX_BYTES, decodeResult, encodeMcpText } from "../src/mcp/result";
import { ARROW_STREAM } from "../src/wire";

const encoder = new TextEncoder();

function ipc(table: Table): Response {
  return new Response(new Uint8Array(tableToIPC(table, "stream")), {
    headers: { "content-type": ARROW_STREAM },
  });
}

function nulls(values: readonly unknown[]): { nullBitmap: Uint8Array; nullCount: number } {
  const nullBitmap = new Uint8Array(Math.ceil(values.length / 8));
  let nullCount = 0;
  for (let i = 0; i < values.length; i++) {
    if (values[i] === null) {
      nullCount++;
      continue;
    }
    nullBitmap[i >> 3] = (nullBitmap[i >> 3] ?? 0) | (1 << (i & 7));
  }
  return { nullBitmap, nullCount };
}

type AnyTimestamp =
  | TimestampSecond
  | TimestampMillisecond
  | TimestampMicrosecond
  | TimestampNanosecond;

function timestampVector(type: AnyTimestamp, values: (bigint | null)[]) {
  const data = new BigInt64Array(values.length);
  for (let i = 0; i < values.length; i++) {
    const value = values[i];
    if (value !== null && value !== undefined) data[i] = value;
  }
  const { nullBitmap, nullCount } = nulls(values);
  return makeVector(makeData({ type, length: values.length, data, nullBitmap, nullCount }));
}

function int64Vector(values: (bigint | null)[]) {
  const data = new BigInt64Array(values.length);
  for (let i = 0; i < values.length; i++) {
    const value = values[i];
    if (value !== null && value !== undefined) data[i] = value;
  }
  const { nullBitmap, nullCount } = nulls(values);
  return makeVector(makeData({ type: new Int64(), length: values.length, data, nullBitmap, nullCount }));
}

function decimalVector(scale: number, values: (bigint | null)[]) {
  const words = new Uint32Array(values.length * 4);
  for (let i = 0; i < values.length; i++) {
    const value = values[i];
    if (value === null || value === undefined) continue;
    let bits = value < 0n ? (1n << 128n) + value : value;
    for (let w = 0; w < 4; w++) {
      words[i * 4 + w] = Number(bits & 0xffff_ffffn);
      bits >>= 32n;
    }
  }
  const { nullBitmap, nullCount } = nulls(values);
  return makeVector(
    makeData({
      type: new Decimal(scale, 38, 128),
      length: values.length,
      data: words,
      nullBitmap,
      nullCount,
    }),
  );
}

async function expectMcpRows(table: Table, rows: unknown[][]): Promise<void> {
  const decoded = await decodeResult(ipc(table));
  expect(decoded.columns?.map((column) => column.name)).toEqual(table.schema.fields.map((field) => field.name));
  expect(decoded.truncated).toBe(false);
  expect(decoded.rows).toEqual(rows);
  const text = encodeMcpText(decoded);
  expect(encoder.encode(text).length).toBeLessThanOrEqual(MCP_MAX_BYTES);
  const parsed = JSON.parse(text) as { rows: unknown[][]; truncated?: boolean };
  expect(parsed.rows).toEqual(rows);
  expect(parsed.truncated).toBe(false);
}

describe("MCP の日時表示（Web と同じ）", () => {
  it("NTZ、UTC の TZ、時差付き LTZ の負epoch・秒以下・NULL を一致させる", async () => {
    const stamp = (zone?: string) =>
      timestampVector(new TimestampMicrosecond(zone), [
        -1n,
        BigInt(Date.UTC(2400, 6, 1)) * 1000n + 123457n,
        null,
      ]);
    const table = new Table({ NTZ: stamp(), TZ: stamp("UTC"), LTZ: stamp("America/New_York") });
    await expectMcpRows(table, [
      ["1969-12-31 23:59:59.999999", "1969-12-31 23:59:59.999999 +0000", "1969-12-31 18:59:59.999999 -0500"],
      ["2400-07-01 00:00:00.123457", "2400-07-01 00:00:00.123457 +0000", "2400-06-30 20:00:00.123457 -0400"],
      [null, null, null],
    ]);
  });

  it("秒・ミリ秒の負epochと秒以下を保持する", async () => {
    const table = new Table({
      SEC: timestampVector(new TimestampSecond(), [-1n, 1n, null]),
      MS: timestampVector(new TimestampMillisecond(), [-1n, 1234n, null]),
    });
    await expectMcpRows(table, [
      ["1969-12-31 23:59:59", "1969-12-31 23:59:59.999"],
      ["1970-01-01 00:00:01", "1970-01-01 00:00:01.234"],
      [null, null],
    ]);
  });

  it("複数バッチのナノ秒と分単位の時差を保つ", async () => {
    const batch = (value: bigint) =>
      new Table({ T: timestampVector(new TimestampNanosecond("Asia/Kolkata"), [value]) });
    const table = batch(-1n).concat(batch(123456789n));
    await expectMcpRows(table, [
      ["1970-01-01 05:29:59.999999999 +0530"],
      ["1970-01-01 05:30:00.123456789 +0530"],
    ]);
  });

  it("DATE を Web と同じ YYYY-MM-DD で返し、NULL を保持する", async () => {
    const days = [-1, 0, Math.floor(Date.UTC(2024, 1, 29) / 86_400_000), null];
    const dayData = new Int32Array([-1, 0, Math.floor(Date.UTC(2024, 1, 29) / 86_400_000), 0]);
    const dayNulls = nulls(days);
    const millis = [-1n, 0n, BigInt(Date.UTC(2024, 1, 29)), null];
    const millisData = new BigInt64Array([-1n, 0n, BigInt(Date.UTC(2024, 1, 29)), 0n]);
    const millisNulls = nulls(millis);
    const table = new Table({
      DAY: makeVector(makeData({ type: new DateDay(), length: days.length, data: dayData, ...dayNulls })),
      MS: makeVector(
        makeData({ type: new DateMillisecond(), length: millis.length, data: millisData, ...millisNulls }),
      ),
    });
    await expectMcpRows(table, [
      ["1969-12-31", "1969-12-31"],
      ["1970-01-01", "1970-01-01"],
      ["2024-02-29", "2024-02-29"],
      [null, null],
    ]);
  });
});

describe("MCP の高精度数値と NULL", () => {
  it("Int64 の安全な範囲を超える値を丸めず文字列で返す", async () => {
    const table = new Table({
      N: int64Vector([
        9007199254740993n,
        -9007199254740993n,
        9223372036854775807n,
        -9223372036854775808n,
        null,
      ]),
    });
    await expectMcpRows(table, [
      ["9007199254740993"],
      ["-9007199254740993"],
      ["9223372036854775807"],
      ["-9223372036854775808"],
      [null],
    ]);
  });

  it("Decimal の負値・スケール・NULL を正確な文字列で返す", async () => {
    const max38 = 99999999999999999999999999999999999999n;
    const table = new Table({
      D2: decimalVector(2, [12345n, -99n, null]),
      D0: decimalVector(0, [max38, -max38, null]),
    });
    await expectMcpRows(table, [
      ["123.45", "99999999999999999999999999999999999999"],
      ["-0.99", "-99999999999999999999999999999999999999"],
      [null, null],
    ]);
  });
});

it("renders stored and projected timestamp pairs without losing microseconds", async () => {
  for (const zone of [new Int16(), new Int32()]) {
    const utc = new TimestampMicrosecond("UTC");
    const type = new Struct([new Field("__lh_utc_us", utc), new Field("__lh_offset_minutes", zone)]);
    const z = makeVector(structData({ type, length: 2, children: [
      structData({ type: utc, data: BigInt64Array.of(-1n, 1n) }),
      structData({ type: zone, data: zone.bitWidth === 16 ? Int16Array.of(330, -210) : Int32Array.of(330, -210) }),
    ] }));
    const series = makeVector(structData({
      type: new List(new Field("item", type, true)), length: 2,
      valueOffsets: Int32Array.of(0, 1, 2), child: z.data[0]!,
    }));
    const table = new Table({ z, series });
    const result = await decodeResult(ipc(table));
    expect(result.rows).toEqual([
      ["1970-01-01 05:29:59.999999 +0530", ["1970-01-01 05:29:59.999999 +0530"]],
      ["1969-12-31 20:30:00.000001 -0330", ["1969-12-31 20:30:00.000001 -0330"]],
    ]);
  }
});
