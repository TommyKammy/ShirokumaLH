import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { tableFromArrays, tableToIPC } from "apache-arrow";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { execute } from "../src/client";
import { options } from "../src/options";
import { State } from "../src/state";

const origin = "https://db.test";
const id = "019c7714-3b77-74d1-9866-e1f484aae2ab";
const query = "00000000-0000-4000-8000-000000000001";
const page = "/v1/query-results/" + "a".repeat(32) + "/" + query + "/pages/";
const fetcher = vi.fn<typeof fetch>();
const choices = options(["--url", origin])!;
const context = {
  user_id: "alice", user: "A", role: "ANALYST", secondary_roles: "ALL", active_roles: ["ANALYST"],
  database: "RAW", schema: "PAY", warehouse_id: "wh",
  formats: { TIMEZONE: "UTC", DATE_INPUT_FORMAT: "AUTO", DATE_OUTPUT_FORMAT: "YYYY-MM-DD",
    TIMESTAMP_INPUT_FORMAT: "AUTO", TIMESTAMP_OUTPUT_FORMAT: "YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM",
    BINARY_INPUT_FORMAT: "BASE64", BINARY_OUTPUT_FORMAT: "HEX" },
};
const write = "INSERT INTO T VALUES (TO_BINARY('4142'))";
const report = vi.fn();
let state: State;
let home: string;
beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), "lh-sql-"));
  state = new State(origin, home);
  state.save("private", Date.now() + 60_000);
  fetcher.mockReset();
  report.mockReset();
  vi.stubGlobal("fetch", fetcher);
});
afterEach(() => {
  vi.unstubAllGlobals();
  state.close();
  rmSync(home, { recursive: true, force: true });
});

function classify(write = false) {
  fetcher.mockResolvedValueOnce(Response.json({ operation_id_required: write }));
}

function arrow(value: bigint, first = false, next?: string) {
  const data = tableToIPC(tableFromArrays({ N: BigInt64Array.of(value) }));
  return new Response(new Uint8Array(data), {
    headers: {
      "content-type": "application/vnd.apache.arrow.stream",
      "x-shirokuma-query-id": query,
      ...(first && { "x-shirokuma-first-page": page + 0 }),
      ...(next && { "x-shirokuma-next-page": next }),
    },
  });
}

it("指定時だけページングし、同一の結果を末尾まで正確に出力する", async () => {
  classify();
  fetcher.mockResolvedValueOnce(arrow(42n));
  await execute(choices, state, "SELECT 42");
  expect(JSON.parse(String(fetcher.mock.calls[1]![1]!.body))).toEqual({ sql: "SELECT 42" });
  classify();
  fetcher.mockResolvedValueOnce(arrow(9007199254740993n, true, page + 1))
    .mockResolvedValueOnce(arrow(2n, false, page + 2))
    .mockResolvedValueOnce(arrow(3n));
  const result = await execute({ ...choices, pageSize: 1 }, state, "SELECT N FROM T");
  expect(result.rows).toEqual([["9007199254740993"], ["2"], ["3"]]);
  expect(JSON.parse(String(fetcher.mock.calls[3]![1]!.body))).toEqual({ sql: "SELECT N FROM T", page_size: 1 });
  expect(fetcher.mock.lastCall?.[0]).toBe(origin + page + 2);
  for (const [, req] of fetcher.mock.calls) {
    expect(req?.redirect).toBe("error");
    expect(req?.headers).toMatchObject({ authorization: "Bearer private", "x-shirokuma-client": "CLI" });
  }
});

it("偽の参照先へ認証情報を送らず、途中の認可失敗では部分成功を返さない", async () => {
  classify();
  fetcher.mockResolvedValueOnce(arrow(1n, true, "https://other.test"));
  await expect(execute(choices, state, "SELECT N FROM T")).rejects.toMatchObject({ code: "INVALID_PAGE" });
  expect(fetcher).toHaveBeenCalledTimes(2);
  classify();
  fetcher.mockResolvedValueOnce(arrow(1n, true, page + 1))
    .mockResolvedValueOnce(Response.json({ code: "INSUFFICIENT_PRIVILEGES", message: "private" }, { status: 403 }));
  await expect(execute(choices, state, "SELECT N FROM T")).rejects.toThrow(/^INSUFFICIENT_PRIVILEGES \(HTTP 403\)$/);
});

it("応答喪失時は再送せず、再起動後にも同じ ID・SQL・実行条件だけを認める", async () => {
  const o = { ...choices, operationId: id };
  const resume = { ...o, command: "resume" } as const;
  classify(true);
  const lost = vi.fn(async () => { throw new Error("response lost"); });
  fetcher.mockResolvedValueOnce(Response.json(context)).mockImplementationOnce(lost);
  await expect(execute(o, state, write, report)).rejects.toThrow(/NETWORK_ERROR/);
  expect(report).toHaveBeenNthCalledWith(1, "operation_id: " + id);
  expect(report.mock.invocationCallOrder[0]).toBeLessThan(lost.mock.invocationCallOrder[0]!);
  expect(fetcher).toHaveBeenCalledTimes(3);
  state.close();
  state = new State(origin, home);
  for (const change of [{ user_id: "bob" }, { database: "OTHER" }, { active_roles: ["PUBLIC"] },
    { formats: { ...context.formats, BINARY_INPUT_FORMAT: "HEX" } }]) {
    classify(true);
    fetcher.mockResolvedValueOnce(Response.json({ ...context, ...change }));
    await expect(execute(resume, state, write, report)).rejects.toThrow(/OPERATION_ID_CONFLICT/);
  }
  expect(fetcher.mock.calls.filter(([path]) => path === origin + "/v1/sql")).toHaveLength(1);
  classify(true);
  fetcher.mockResolvedValueOnce(Response.json(context))
    .mockResolvedValueOnce(Response.json({ columns: [], rows: [] }, { headers: { "x-shirokuma-operation-id": id } }));
  await expect(execute(resume, state, write, report)).resolves.toMatchObject({ operationId: id });
  expect(JSON.parse(String(fetcher.mock.lastCall?.[1]?.body))).toEqual({ sql: write, operation_id: id });
});

it("操作 ID なしの書き込みは UUIDv7 を自動採番する。応答との不一致を検出する", async () => {
  classify(true);
  fetcher.mockResolvedValueOnce(Response.json(context)).mockResolvedValueOnce(Response.json({ columns: [], rows: [] }));
  await expect(execute(choices, state, write, report)).rejects.toThrow(/ID が一致/);
  expect(JSON.parse(String(fetcher.mock.lastCall?.[1]?.body)).operation_id).toMatch(/^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/);
  classify(false);
  await expect(execute({ ...choices, operationId: id }, state, "SELECT 1", report)).rejects.toThrow(/書き込み/);
});

it("実行条件の取得中に中断した書き込みは送信しない", async () => {
  const controller = new AbortController();
  classify(true);
  fetcher.mockImplementationOnce(async () => {
    controller.abort();
    return Response.json(context);
  });
  await expect(execute(choices, state, write, report, controller.signal)).rejects.toMatchObject({ name: "AbortError" });
  expect(fetcher).toHaveBeenCalledTimes(2);
  expect(report).not.toHaveBeenCalled();
});

it("PAT は SQL API へ直接 Bearer で提示し、状態なしでページを最後まで取得する", async () => {
  classify();
  fetcher.mockResolvedValueOnce(arrow(9007199254740993n, true, page + 1))
    .mockResolvedValueOnce(arrow(2n));
  const result = await execute({ ...choices, pageSize: 1 }, undefined, "SELECT N FROM T", report, undefined, "pat-token");
  expect(result.rows).toEqual([["9007199254740993"], ["2"]]);
  expect(result.queryId).toBe(query);
  expect(fetcher).toHaveBeenCalledTimes(3);
  for (const [, req] of fetcher.mock.calls) {
    expect(req?.redirect).toBe("error");
    expect(req?.headers).toMatchObject({ authorization: "Bearer pat-token", "x-shirokuma-client": "CLI" });
  }
});

it("PAT の書き込みは送信せず拒否し、セッション状態を参照しない", async () => {
  classify(true);
  await expect(execute(choices, undefined, write, report, undefined, "pat-token")).rejects.toThrow(/読み取り専用/);
  expect(fetcher).toHaveBeenCalledTimes(1);
  expect(fetcher.mock.calls[0]![0]).toBe(origin + "/v1/sql/classify");
  expect(report).not.toHaveBeenCalled();
});

it("PAT の失効・エラーは途中結果を返さず、コードと query_id だけを示して秘密を出さない", async () => {
  classify();
  fetcher.mockResolvedValueOnce(arrow(1n, true, page + 1))
    .mockResolvedValueOnce(Response.json({ code: "PAT_REVOKED", message: "secret pat-token" }, { status: 401 }));
  const revoked = await execute(choices, undefined, "SELECT N FROM T", report, undefined, "pat-token")
    .then(() => undefined, (error: unknown) => error as Error);
  expect(revoked).toBeInstanceOf(Error);
  expect(revoked!.message).toMatch(/SESSION_EXPIRED SHIROKUMA_PAT/);
  expect(revoked!.message).not.toContain("pat-token");
  expect(fetcher.mock.calls[2]![0]).toBe(origin + page + 1);
  expect(fetcher.mock.calls[2]![1]!.headers).toMatchObject({ authorization: "Bearer pat-token" });

  classify();
  fetcher.mockResolvedValueOnce(Response.json(
    { code: "INSUFFICIENT_PRIVILEGES", message: "private pat-token SELECT" },
    { status: 403, headers: { "x-shirokuma-query-id": query } },
  ));
  const denied = await execute(choices, undefined, "SELECT secret", report, undefined, "pat-token")
    .then(() => undefined, (error: unknown) => error as Error);
  expect(denied).toBeInstanceOf(Error);
  expect(denied!.message).toBe("INSUFFICIENT_PRIVILEGES (HTTP 403) query_id: " + query);
  expect(denied!.message).not.toMatch(/pat-token|secret|private/);
});
