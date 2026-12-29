import { Field, List, Struct, Int16, Int32, makeData as structData, makeVector, Table, tableFromArrays, tableToIPC, TimestampMicrosecond, TimestampNanosecond } from "apache-arrow";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ApiError, decode, Client, literal, quote } from "../src/client";
import { csvBlob } from "../src/worksheet";
import type { Session } from "../src/shared";

const owner = "a".repeat(32);
const queryId = "00000000-0000-4000-8000-000000000001";
const path = "/v1/query-results/" + owner + "/" + queryId + "/pages/";
const storage: Record<string, string> = {};
const fetcher = vi.fn<typeof fetch>();

beforeEach(() => {
  for (const k of Object.keys(storage)) delete storage[k];
  fetcher.mockReset();
  vi.stubGlobal("fetch", fetcher);
  vi.stubGlobal(
    "localStorage",
    Object.assign(storage, {
      getItem: (key: string) => storage[key] ?? null,
      setItem: (key: string, value: string) => {
        storage[key] = value;
      },
      removeItem: (key: string) => {
        delete storage[key];
      },
    }),
  );
});
afterEach(() => {
  vi.unstubAllGlobals();
});

const context: Session = {
  user_id: owner,
  user: "NAME",
  role: "WRITER",
  formats: {
    TIMEZONE: "UTC",
    DATE_INPUT_FORMAT: "AUTO",
    DATE_OUTPUT_FORMAT: "YYYY-MM-DD",
    TIMESTAMP_INPUT_FORMAT: "AUTO",
    TIMESTAMP_OUTPUT_FORMAT: "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM",
    BINARY_INPUT_FORMAT: "HEX",
    BINARY_OUTPUT_FORMAT: "HEX",
  },
  secondary_roles: ["R1", "R2"],
  database: "ANALYTICS",
  schema: "SALES",
  warehouse: "WH",
  warehouse_id: "b".repeat(32),
  available_roles: [],
  active_roles: [],
  account_privileges: [],
  create_privileges: [],
  warehouses: [],
  policy_schemas: [],
  has_policy: false,
  owns_role: false,
  manages_users: false,
};

function classify(write = false, overrides: Partial<Session> = {}) {
  fetcher.mockResolvedValueOnce(Response.json({ operation_id_required: write }));
  if (write) fetcher.mockResolvedValueOnce(Response.json({ ...context, ...overrides }));
}

function arrow(ids: bigint[], page?: number, next?: number) {
  const bytes = new Uint8Array(tableToIPC(tableFromArrays({ ID: BigInt64Array.from(ids) })));
  return new Response(bytes, {
    headers: {
      "content-type": "application/vnd.apache.arrow.stream",
      "x-shirokuma-query-id": queryId,
      ...(page === 0 && { "x-shirokuma-first-page": path + 0 }),
      ...(next !== undefined && { "x-shirokuma-next-page": path + next }),
    },
  });
}

it("識別子と文字列を別々に引用する", () => {
  expect(quote('A."B')).toBe('"A.""B"');
  expect(literal("A'; DROP")).toBe("'A''; DROP'");
  expect(literal("a\\'b\\n")).toBe("'a\\\\''b\\\\n'");
});

it("操作 ID を送信前に保存し、別タブと再ログインでは本人だけが照会できる", async () => {
  const client = new Client("secret-bearer", owner);
  const sql = "INSERT INTO t VALUES ('private-value')";
  classify(true);
  let id = "";
  fetcher.mockImplementationOnce(async (url, options) => {
    expect(url).toBe("/v1/sql");
    expect(options?.redirect).toBe("error");
    expect(new Headers(options?.headers).get("x-shirokuma-client")).toBe("WEB");
    id = JSON.parse(String(options?.body)).operation_id;
    expect(id).toMatch(/^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/);
    expect(client.pending()).toEqual([id]);
    throw new Error("connection closed");
  });
  await expect(client.sql(sql)).rejects.toMatchObject({ code: "NETWORK_ERROR" });
  expect(JSON.stringify(storage)).not.toMatch(/secret-bearer|private-value|INSERT/);
  expect(new Client("other", "b".repeat(32)).pending()).toEqual([]);
  const login = new Client("new-token", owner);
  expect(login.pending()).toEqual([id]);
  classify(true);
  await expect(login.sql(sql + " ", { operationId: id })).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
  classify(true);
  fetcher.mockResolvedValueOnce(Response.json({ code: "INSUFFICIENT_PRIVILEGES" }, { status: 403 }));
  await expect(login.sql(sql, { operationId: id })).rejects.toMatchObject({ operationId: id });
  expect(client.pending()).toEqual([id]);
  classify(true);
  fetcher.mockResolvedValueOnce(Response.json({ columns: [], rows: [] }, { headers: { "x-shirokuma-operation-id": id } }));
  expect((await login.sql(sql, { operationId: id })).operationId).toBe(id);
  expect(JSON.parse(String(fetcher.mock.lastCall?.[1]?.body)).operation_id).toBe(id);
  expect(client.pending()).toEqual([]);
});

it("台帳の受付前に通信が切れた場合も初回の実行条件が違えば同じ SQL を再送しない", async () => {
  const client = new Client("token", owner);
  const sql = "INSERT INTO t VALUES (1)";
  classify(true);
  fetcher.mockRejectedValueOnce(new Error("offline"));
  await expect(client.sql(sql)).rejects.toMatchObject({ code: "NETWORK_ERROR" });
  const id = client.pending()[0]!;
  expect(JSON.stringify(storage)).not.toMatch(/WRITER|ANALYTICS|SALES/);
  const login = new Client("new-token", owner);
  for (const change of [
    { database: "RAW" },
    { schema: "PUBLIC" },
    { role: "ADMIN" },
    { secondary_roles: "NONE" },
    { active_roles: ["ANALYST"] },
    { warehouse_id: "c".repeat(32) },
  ] satisfies Partial<Session>[]) {
    classify(true, change);
    await expect(login.sql(sql, { operationId: id })).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
    expect(login.pending()).toEqual([id]);
  }
  expect(fetcher.mock.calls.filter(([path]) => path === "/v1/sql")).toHaveLength(1);
  classify(true, { secondary_roles: ["R2", "R1"] });
  fetcher.mockResolvedValueOnce(Response.json({ columns: [], rows: [] }, { headers: { "x-shirokuma-operation-id": id } }));
  await expect(login.sql(sql, { operationId: id })).resolves.toMatchObject({ operationId: id });
  expect(login.pending()).toEqual([]);
});

it("再ログインで変換の設定が戻った場合は書式が一致するまで元の ID を保持し、データを送らない", async () => {
  const sql = "INSERT INTO t VALUES (TO_BINARY('4142'))";
  const client = new Client("token", owner);
  const formats = { ...context.formats, BINARY_INPUT_FORMAT: "BASE64", TIMEZONE: "Asia/Tokyo" };
  classify(true, { formats });
  fetcher.mockRejectedValueOnce(new Error("offline"));
  await expect(client.sql(sql)).rejects.toMatchObject({ code: "NETWORK_ERROR" });
  const id = client.pending()[0]!;
  expect(JSON.stringify(storage)).not.toMatch(/BASE64|Tokyo|4142/);
  const login = new Client("new-token", owner);
  for (const key of Object.keys(formats)) {
    classify(true, { formats: { ...formats, [key]: key === "BINARY_INPUT_FORMAT" ? "HEX" : "other" } });
    await expect(login.sql(sql, { operationId: id })).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
  }
  classify(true, { formats: {} });
  await expect(login.sql(sql, { operationId: id })).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
  expect(login.pending()).toEqual([id]);
  expect(fetcher.mock.calls.filter(([path]) => path === "/v1/sql")).toHaveLength(1);
  classify(true, { formats: Object.fromEntries(Object.entries(formats).reverse()) });
  fetcher.mockResolvedValueOnce(Response.json({ columns: [], rows: [] }, { headers: { "x-shirokuma-operation-id": id } }));
  await expect(login.sql(sql, { operationId: id })).resolves.toMatchObject({ operationId: id });
  expect(login.pending()).toEqual([]);
});

it("画面で確認した対象と送信直前の実行条件が異なる場合は書き込まない", async () => {
  const client = new Client("token", owner);
  classify(true, { schema: "OTHER" });
  await expect(client.sql("DELETE FROM t", { expected: context })).rejects.toMatchObject({ code: "CONTEXT_CHANGED" });
  expect(fetcher.mock.calls.map(([path]) => path)).toEqual(["/v1/sql/classify", "/v1/session"]);
  expect(client.pending()).toEqual([]);
});

it("別の操作 ID の応答で未決着操作を消さない", async () => {
  const c = new Client("token", owner);
  classify(true);
  fetcher.mockResolvedValueOnce(
    Response.json(
      { columns: [], rows: [] },
      { headers: { "x-shirokuma-operation-id": "00000000-0000-7000-8000-000000000001" } },
    ),
  );
  await expect(c.sql("CREATE ROLE r")).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
  expect(c.pending()).toEqual([JSON.parse(String(fetcher.mock.lastCall?.[1]?.body)).operation_id]);
});

it("書き込みの前に保存不能・分類不能・画面移動が分かれば送信しない", async () => {
  const c = new Client("token", owner);
  vi.stubGlobal("localStorage", {
    setItem() {
      throw new Error("quota");
    },
  });
  classify(true);
  await expect(c.sql("CREATE ROLE r")).rejects.toMatchObject({ code: "STORAGE_UNAVAILABLE" });
  fetcher.mockResolvedValueOnce(Response.json({}));
  await expect(c.sql("DROP ROLE r")).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
  const active = new AbortController();
  fetcher.mockImplementationOnce(async () => {
    active.abort();
    return Response.json({ operation_id_required: true });
  });
  await expect(c.sql("DROP ROLE r", { signal: active.signal })).rejects.toMatchObject({ name: "AbortError" });
  expect(fetcher.mock.calls.map((call) => call[0])).toEqual([
    "/v1/sql/classify",
    "/v1/session",
    "/v1/sql/classify",
    "/v1/sql/classify",
  ]);
});

it("同じ取り込み先と内容を確認できるまでファイルを再送しない", async () => {
  const client = new Client("a", owner);
  const data = { table: ["DB", "S", "T"], object_id: "b".repeat(32), columns: ["id"], rows: [["private-file-cell"]] };
  fetcher.mockResolvedValueOnce(Response.json(context));
  fetcher.mockResolvedValueOnce(Response.json({ code: "OPERATION_OUTCOME_UNKNOWN" }, { status: 500 }));
  await expect(client.upload(data)).rejects.toMatchObject({ code: "OPERATION_OUTCOME_UNKNOWN" });
  const id = client.pending()[0]!;
  expect(client.uploadTarget(id)).toBe(data.object_id);
  expect(client.isUpload(id)).toBe(true);
  expect(JSON.stringify(storage)).not.toContain("private-file-cell");
  for (const change of [
    { role: "OTHER" },
    { secondary_roles: "ALL" },
    { warehouse_id: "c".repeat(32) },
    { formats: { ...context.formats, TIMEZONE: "Asia/Tokyo" } },
  ]) {
    fetcher.mockResolvedValueOnce(Response.json({ ...context, ...change }));
    await expect(client.upload(data, id)).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
  }
  fetcher.mockResolvedValueOnce(Response.json(context)).mockResolvedValueOnce(Response.json(context));
  await expect(client.upload({ ...data, object_id: owner }, id)).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
  await expect(client.upload({ ...data, rows: [[5]] }, id)).rejects.toMatchObject({ code: "OPERATION_ID_CONFLICT" });
  expect(fetcher.mock.calls.filter(([url]) => url === "/v1/uploads")).toHaveLength(1);
  fetcher.mockResolvedValueOnce(Response.json({ ...context, database: null, schema: null }));
  fetcher.mockResolvedValueOnce(Response.json({ rows: 1, object_id: data.object_id, operation_id: id }));
  expect((await client.upload(data, id)).rows).toBe(1);
  expect(client.pending()).toEqual([]);
});

it("分類でSQL実行を代用せず、構文エラーを監査入口に渡す", async () => {
  const client = new Client("a", owner);
  classify();
  fetcher.mockResolvedValueOnce(Response.json({ code: "SYNTAX_ERROR", sqlstate: "42000" }, { status: 400 }));
  await expect(client.sql("SELECT '")).rejects.toMatchObject({ code: "SYNTAX_ERROR", sqlstate: "42000" });
  expect(JSON.parse(String(fetcher.mock.lastCall?.[1]?.body))).toEqual({ sql: "SELECT '" });
});

it("権限不足とセッション失効を区別し、失効時だけログインに戻す", async () => {
  const expired = vi.fn();
  const client = new Client("a", owner, expired);
  classify();
  fetcher.mockResolvedValueOnce(Response.json({ code: "OBJECT_NOT_FOUND" }, { status: 404 }));
  await expect(client.sql("SELECT * FROM missing")).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
  expect(expired).not.toHaveBeenCalled();
  fetcher.mockResolvedValueOnce(
    Response.json({ code: "OBJECT_NOT_FOUND", message: "Session does not exist." }, { status: 404 }),
  );
  await expect(client.session()).rejects.toMatchObject({ code: "SESSION_EXPIRED" });
  expect(expired).toHaveBeenCalledOnce();
});

it("ページは本人の Bearer で先頭から読み、取り消し後の CSV は生成しない", async () => {
  const c = new Client("secret", owner);
  const signal = new AbortController().signal;
  classify();
  fetcher.mockResolvedValueOnce(arrow([1n], 0, 1));
  const result = await c.sql("SELECT id FROM t", { pageSize: 1 });
  expect(result.rows).toEqual([["1"]]);
  expect(result.next).toBe(path + 1);
  fetcher.mockResolvedValueOnce(arrow([1n], 1, 1)).mockResolvedValueOnce(arrow([9007199254740993n]));
  const csv = await (await csvBlob(c, result, signal)).text();
  expect(csv).toBe('"ID"\r\n"1"\r\n"9007199254740993"\r\n');
  expect(fetcher.mock.calls.slice(-2).map(([url]) => url)).toEqual([path + 0, path + 1]);
  expect(new Headers(fetcher.mock.lastCall?.[1]?.headers).get("authorization")).toBe("Bearer secret");
  fetcher.mockResolvedValueOnce(Response.json({ code: "OBJECT_NOT_FOUND" }, { status: 404 }));
  await expect(csvBlob(c, result, signal)).rejects.toMatchObject({ code: "OBJECT_NOT_FOUND" });
});

it("相対リンク以外、別のクエリ、不正なページ番号は拒否する", async () => {
  const c = new Client("token", owner);
  for (const link of ["//example.test" + path + "0", path + "1?x=1", path + "../0", "/api/auth/sign-out"]) {
    await expect(c.page(link)).rejects.toMatchObject({ code: "INVALID_PAGE" });
  }
  expect(fetcher).not.toHaveBeenCalled();
  fetcher.mockResolvedValueOnce(arrow([1n], 2, 0));
  await expect(c.page(path + 2)).rejects.toMatchObject({ code: "INVALID_PAGE" });
  fetcher.mockResolvedValueOnce(arrow([1n]));
  await expect(c.page(path.replace(queryId, crypto.randomUUID()) + 0)).rejects.toMatchObject({ code: "INVALID_PAGE" });
});

it("保存なしの初回結果だけでCSVを作り、途中で切れたArrowは表示しない", async () => {
  const c = new Client("token", owner);
  const csv = await csvBlob(
    c,
    { columns: ["=foo", "x", "x"], rows: [['a"b\nc', "@run", -2]] },
    new AbortController().signal,
  );
  expect(await csv.text()).toBe('"\'=foo","x","x"\r\n"a""b\nc","\'@run","-2"\r\n');
  expect(fetcher).not.toHaveBeenCalled();
  classify();
  const response = arrow([99n]);
  const truncated = (await response.arrayBuffer()).slice(0, -8);
  fetcher.mockResolvedValueOnce(new Response(truncated, { headers: response.headers }));
  await expect(c.sql("SELECT 1")).rejects.toMatchObject({ code: "INCOMPLETE_RESULT" });
});

it("Arrow の NTZ、UTC の TZ、時差付き LTZ をマイクロ秒のまま表示し CSV にも保存する", async () => {
  const client = new Client("token", owner);
  const stamp = (zone?: string) =>
    makeVector({
      type: new TimestampMicrosecond(zone),
      data: BigInt64Array.of(-1n, BigInt(Date.UTC(2400, 6, 1)) * 1000n + 123457n, 0n),
      nullBitmap: Uint8Array.of(3),
      nullCount: 1,
    });
  const table = new Table({ NTZ: stamp(), TZ: stamp("UTC"), LTZ: stamp("America/New_York") });
  classify();
  fetcher.mockResolvedValueOnce(
    new Response(new Uint8Array(tableToIPC(table)), {
      headers: {
        "content-type": "application/vnd.apache.arrow.stream",
      },
    }),
  );
  const result = await client.sql("SELECT ntz, tz, ltz FROM t");
  expect(result.rows).toEqual([
    ["1969-12-31 23:59:59.999999", "1969-12-31 23:59:59.999999 +0000", "1969-12-31 18:59:59.999999 -0500"],
    ["2400-07-01 00:00:00.123457", "2400-07-01 00:00:00.123457 +0000", "2400-06-30 20:00:00.123457 -0400"],
    [null, null, null],
  ]);
  const csv = await csvBlob(client, result, new AbortController().signal);
  expect(await csv.text()).toContain('"2400-07-01 00:00:00.123457 +0000","2400-06-30 20:00:00.123457 -0400"');
});

it("複数バッチのナノ秒と分単位の時差を保つ", async () => {
  const batch = (n: bigint) =>
    new Table({
      t: makeVector({
        type: new TimestampNanosecond("Asia/Kolkata"),
        data: BigInt64Array.of(n),
      }),
    });
  const data = batch(-1n).concat(batch(123456789n));
  const c = new Client("token", owner);
  fetcher.mockResolvedValueOnce(
    new Response(new Uint8Array(tableToIPC(data)), {
      headers: {
        "content-type": "application/vnd.apache.arrow.stream",
        "x-shirokuma-query-id": queryId,
      },
    }),
  );
  expect((await c.page(path + 0)).rows).toEqual([
    ["1970-01-01 05:29:59.999999999 +0530"],
    ["1970-01-01 05:30:00.123456789 +0530"],
  ]);
});

it.each([
  [409, "OBJECT_ALREADY_EXISTS"],
  [500, "OPERATION_ID_CLOCK_SKEW"],
  [500, "OPERATION_ID_EXPIRED"],
] as const)("初回の確定拒否を保留に残さない (%i %s)", async (status, code) => {
  const client = new Client("token", owner);
  classify(true);
  fetcher.mockResolvedValueOnce(Response.json({ code }, { status }));
  await expect(client.sql("CREATE ROLE R")).rejects.toMatchObject({ code });
  expect(client.pending()).toEqual([]);
});

it("上限の種類に応じて対処を案内し、未知の理由は保持する", () => {
  const error = (msg: string) => new ApiError("RESOURCE_LIMIT_EXCEEDED", msg, 429);
  expect(error("the warehouse could not start: The account has reached its limit on running warehouse instances.").message)
    .toContain("同時起動数");
  expect(error("The account has used up its daily warehouse run time.").message).toContain("UTC 00:00");
  const storage = "The account has reached its storage limit.";
  expect(error(storage)).toMatchObject({ code: "RESOURCE_LIMIT_EXCEEDED", status: 429, message: expect.stringContaining("保存量") });
  expect(new ApiError("OTHER", storage).message).toBe(storage);
  expect(error("different limit").message).toBe("different limit");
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
    const result = await decode(new Response(new Uint8Array(tableToIPC(table)), { headers: { "content-type": "application/vnd.apache.arrow.stream" } }));
    expect(result.rows).toEqual([
      ["1970-01-01 05:29:59.999999 +0530", ["1970-01-01 05:29:59.999999 +0530"]],
      ["1969-12-31 20:30:00.000001 -0330", ["1969-12-31 20:30:00.000001 -0330"]],
    ]);
  }
});
