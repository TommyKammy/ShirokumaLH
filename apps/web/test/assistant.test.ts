import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ASSISTANT_ERROR_CODES,
  ASSISTANT_PURPOSES,
  assistantColumns,
  assistantErrorCode,
  assistantRequest,
  assistantTables,
  isAssistantErrorCode,
  isAssistantShape,
} from "../src/assistant-shape";
import { ApiError, Client } from "../src/client";

const fetcher = vi.fn<typeof fetch>();

beforeEach(() => {
  fetcher.mockReset();
  vi.stubGlobal("fetch", fetcher);
});
afterEach(() => {
  vi.unstubAllGlobals();
});

describe("アシスタントの入力と候補", () => {
  it("4用途の値と表示名を固定する", () => {
    expect(ASSISTANT_PURPOSES.map(({ value, label }) => [value, label])).toEqual([
      ["generate", "SQLを作成"],
      ["diagnose", "エラーを解説"],
      ["explain", "クエリを説明"],
      ["comment", "コメント案"],
    ]);
  });

  it("SHOW TABLES の名前だけを使い、各部分を引用した3部名を作る", () => {
    const tables = assistantTables({
      columns: ["database_name", "schema_name", "name", "comment", "owner"],
      rows: [
        ["ANALYTICS", "SALES", "CUSTOMERS", "顧客マスタの秘密コメント", "OWNER"],
        ["ANALYTICS", "SALES", 'WEIRD"NAME', "別のコメント", "OWNER"],
        ["ANALYTICS", "SALES", "CUSTOMERS", "重複コメント", "OWNER"],
        ["ANALYTICS", "", "EMPTY", "", ""],
        ["ANALYTICS", "SALES", null, "", ""],
      ],
    });
    expect(tables.map((table) => table.qualified)).toEqual([
      '"ANALYTICS"."SALES"."CUSTOMERS"',
      '"ANALYTICS"."SALES"."WEIRD""NAME"',
    ]);
    expect(tables.map((table) => table.display)).toEqual([
      "ANALYTICS.SALES.CUSTOMERS",
      'ANALYTICS.SALES.WEIRD"NAME',
    ]);
    expect(tables[0]).toEqual({
      display: "ANALYTICS.SALES.CUSTOMERS",
      qualified: '"ANALYTICS"."SALES"."CUSTOMERS"',
      database: "ANALYTICS",
      schema: "SALES",
      name: "CUSTOMERS",
    });
    expect(JSON.stringify(tables)).not.toContain("コメント");
  });

  it("DESCRIBE TABLE の列名と型だけを返し、コメント等を使わない", () => {
    const columns = assistantColumns({
      columns: ["name", "type", "null?", "comment", "default"],
      rows: [
        ["ID", "NUMBER(10,2)", "N", "秘密のコメント", "1"],
        ["NAME", "VARCHAR(20)", "Y", "", ""],
        ["BAD", null, "Y", "", ""],
        [null, "VARCHAR", "Y", "", ""],
      ],
    });
    expect(columns).toEqual([
      { name: "ID", type: "NUMBER(10,2)" },
      { name: "NAME", type: "VARCHAR(20)" },
    ]);
    expect(JSON.stringify(columns)).not.toContain("秘密のコメント");
  });

  it("直前の ApiError の許可済みコードだけを返し、本文は使わない", () => {
    for (const code of ASSISTANT_ERROR_CODES)
      expect(assistantErrorCode(new ApiError(code, "秘密の本文"))).toBe(code);
    expect(assistantErrorCode(new ApiError("NUMERIC_VALUE_OUT_OF_RANGE", "x"))).toBeNull();
    expect(assistantErrorCode(new ApiError("DATABASE_NOT_FOUND", "x"))).toBeNull();
    expect(assistantErrorCode(new Error("SYNTAX_ERROR"))).toBeNull();
    expect(assistantErrorCode(null)).toBeNull();
    expect(isAssistantErrorCode("STATEMENT_TIMEOUT")).toBe(true);
    expect(isAssistantErrorCode("HTTP_ERROR")).toBe(false);
  });

  it("用途ごとに専用キーだけを含む送信内容を作る", () => {
    const base = { model: "ASSISTANT_CHAT", table: '"ANALYTICS"."SALES"."CUSTOMERS"' };
    expect(assistantRequest({ ...base, purpose: "generate", question: "  顧客一覧  " })).toEqual({
      ...base,
      action: "generate",
      question: "顧客一覧",
    });
    expect(assistantRequest({ ...base, purpose: "generate", question: "   " })).toBeNull();
    expect(assistantRequest({ ...base, purpose: "generate", question: "あ".repeat(1000) })).not.toBeNull();
    expect(assistantRequest({ ...base, purpose: "generate", question: "あ".repeat(1001) })).toBeNull();

    const diagnose = assistantRequest({ ...base, purpose: "diagnose", errorCode: "SYNTAX_ERROR" });
    expect(diagnose).toEqual({ ...base, action: "diagnose", errorCode: "SYNTAX_ERROR" });
    expect(Object.keys(diagnose!).sort()).toEqual(["action", "errorCode", "model", "table"]);
    expect(assistantRequest({ ...base, purpose: "diagnose", errorCode: "NUMERIC_VALUE_OUT_OF_RANGE" })).toBeNull();
    expect(assistantRequest({ ...base, purpose: "diagnose", errorCode: "SYNTAX_ERROR; DROP" })).toBeNull();
    expect(assistantRequest({ ...base, purpose: "diagnose", errorCode: null })).toBeNull();

    const explain = assistantRequest({
      ...base,
      purpose: "explain",
      shape: ["SELECT", "FROM", "WHERE", "COUNT"],
    });
    expect(explain).toEqual({ ...base, action: "explain", shape: ["SELECT", "FROM", "WHERE", "COUNT"] });
    expect(Object.keys(explain!).sort()).toEqual(["action", "model", "shape", "table"]);
    for (const shape of [
      ["FROM", "SELECT"],
      ["SELECT", "SELECT"],
      ["SELECT", "LIMIT", "FROM"],
      ["SELECT", "UNKNOWN"],
      ["FROM"],
      [],
    ])
      expect(assistantRequest({ ...base, purpose: "explain", shape })).toBeNull();
    expect(isAssistantShape(["SELECT", "GROUP BY", "ORDER BY"])).toBe(true);
    expect(isAssistantShape(["SELECT", "WHERE", "GROUP BY"])).toBe(true);
    expect(isAssistantShape(["SELECT", "FROM", "DISTINCT"])).toBe(false);

    const comment = assistantRequest({
      ...base,
      purpose: "comment",
      question: "送らない質問",
      errorCode: "SYNTAX_ERROR",
      shape: ["SELECT"],
    });
    expect(comment).toEqual({ ...base, action: "comment" });
    expect(Object.keys(comment!)).toEqual(["model", "table", "action"]);
    expect(assistantRequest({ ...base, model: "   ", purpose: "comment" })).toBeNull();
  });
});

describe("Client の /v1/assistant", () => {
  it("GET で認証付きの状態と範囲を確認し、応答の形を検証する", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    fetcher.mockResolvedValueOnce(Response.json({ enabled: true, scope: "MASKED_DATA" }));
    await expect(client.assistantStatus()).resolves.toEqual({ enabled: true, scope: "MASKED_DATA" });
    expect(fetcher).toHaveBeenCalledTimes(1);
    const [url, init] = fetcher.mock.calls[0]!;
    expect(url).toBe("/v1/assistant");
    expect(init?.method).toBeUndefined();
    expect(init?.cache).toBe("no-store");
    expect(init?.redirect).toBe("error");
    const headers = new Headers(init?.headers);
    expect(headers.get("authorization")).toBe("Bearer secret-bearer");
    expect(headers.get("x-shirokuma-client")).toBe("WEB");
    expect(headers.get("content-type")).toBeNull();

    for (const body of [
      { enabled: true },
      { enabled: "yes", scope: "MASKED_DATA" },
      { enabled: false, scope: "OTHER" },
      [],
      null,
    ]) {
      fetcher.mockResolvedValueOnce(Response.json(body));
      await expect(client.assistantStatus()).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
    }
  });

  it("POST で用途ごとの JSON を送り、提案の文字列だけを検証して返す", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    const request = {
      model: "ASSISTANT_CHAT",
      table: '"ANALYTICS"."SALES"."CUSTOMERS"',
      action: "generate",
      question: "顧客一覧",
    } as const;
    fetcher.mockResolvedValueOnce(Response.json({ suggestion: "SELECT 1\n" }));
    await expect(client.assistantSuggest(request)).resolves.toBe("SELECT 1\n");
    const [url, init] = fetcher.mock.calls[0]!;
    expect(url).toBe("/v1/assistant");
    expect(init?.method).toBe("POST");
    expect(init?.cache).toBe("no-store");
    expect(init?.redirect).toBe("error");
    const headers = new Headers(init?.headers);
    expect(headers.get("authorization")).toBe("Bearer secret-bearer");
    expect(headers.get("x-shirokuma-client")).toBe("WEB");
    expect(headers.get("content-type")).toBe("application/json");
    expect(JSON.parse(String(init?.body))).toEqual(request);

    for (const body of [
      { suggestion: "   " },
      { suggestion: 1 },
      {},
      { suggestion: "a".repeat(32 * 1024 + 1) },
      [],
      null,
    ]) {
      fetcher.mockResolvedValueOnce(Response.json(body));
      await expect(client.assistantSuggest(request)).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
    }
    fetcher.mockResolvedValueOnce(new Response("not json", { status: 200 }));
    await expect(client.assistantSuggest(request)).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
  });

  it("サーバーのエラーコードを保持し、上限を超える本文と通信失敗を区別する", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    const request = {
      model: "ASSISTANT_CHAT",
      table: '"ANALYTICS"."SALES"."CUSTOMERS"',
      action: "comment",
    } as const;
    fetcher.mockResolvedValueOnce(
      Response.json({ code: "AI_UNAVAILABLE", message: "AI is disabled." }, { status: 503 }),
    );
    await expect(client.assistantSuggest(request)).rejects.toMatchObject({
      code: "AI_UNAVAILABLE",
      message: "AI is disabled.",
      status: 503,
    });

    const huge = { ...request, action: "generate", question: "x".repeat(17 * 1024) } as const;
    await expect(client.assistantSuggest(huge)).rejects.toMatchObject({
      code: "INVALID_PARAMETER_VALUE",
    });
    expect(fetcher).toHaveBeenCalledTimes(1);

    fetcher.mockRejectedValueOnce(new Error("offline"));
    await expect(client.assistantStatus()).rejects.toMatchObject({ code: "NETWORK_ERROR" });
  });

  it("中断済みのsignalでは送信せず、送信中の中断は通信を打ち切る", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    const aborted = new AbortController();
    aborted.abort();
    await expect(client.assistantStatus(aborted.signal)).rejects.toMatchObject({ name: "AbortError" });
    expect(fetcher).not.toHaveBeenCalled();

    const request = {
      model: "ASSISTANT_CHAT",
      table: '"ANALYTICS"."SALES"."CUSTOMERS"',
      action: "comment",
    } as const;
    const controller = new AbortController();
    let seen: AbortSignal | null | undefined;
    fetcher.mockImplementationOnce((_input, init) => {
      const signal = init?.signal;
      seen = signal;
      return new Promise<Response>((_resolve, reject) => {
        signal?.addEventListener(
          "abort",
          () => reject(signal.reason ?? new DOMException("The operation was aborted.", "AbortError")),
          { once: true },
        );
      });
    });
    const pending = client.assistantSuggest(request, controller.signal);
    controller.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    expect(seen?.aborted).toBe(true);
    expect(fetcher).toHaveBeenCalledTimes(1);
  });

  it("close 済み Client は後続送信も /v1/sql も fetch しない", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    const request = {
      model: "ASSISTANT_CHAT",
      table: '"ANALYTICS"."SALES"."CUSTOMERS"',
      action: "comment",
    } as const;
    client.close();
    await expect(client.assistantStatus()).rejects.toMatchObject({ code: "NETWORK_ERROR" });
    await expect(client.assistantSuggest(request)).rejects.toMatchObject({ code: "NETWORK_ERROR" });
    await expect(client.session()).rejects.toMatchObject({ code: "NETWORK_ERROR" });
    await expect(client.sql("SELECT 1")).rejects.toMatchObject({ code: "NETWORK_ERROR" });
    expect(fetcher).not.toHaveBeenCalled();
  });

  it("応答本文の読み取り中も中断 signal を維持する", async () => {
    const client = new Client("secret-bearer", "a".repeat(32));
    const controller = new AbortController();
    let bodySignal: AbortSignal | null | undefined;
    fetcher.mockImplementationOnce((_input, init) => {
      const signal = init?.signal;
      bodySignal = signal;
      const body = new ReadableStream<Uint8Array>({
        start(stream) {
          signal?.addEventListener(
            "abort",
            () => stream.error(signal.reason ?? new DOMException("The operation was aborted.", "AbortError")),
            { once: true },
          );
        },
      });
      return Promise.resolve(new Response(body, { headers: { "content-type": "application/json" } }));
    });
    const pending = client.assistantStatus(controller.signal);
    controller.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
    expect(bodySignal?.aborted).toBe(true);
  });
});
