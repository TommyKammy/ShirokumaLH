import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { decideDevice, verificationPath, verifyDevice } from "../src/device";

const fetcher = vi.fn<typeof fetch>();
const token = "web-session-token";
const user_id = "a".repeat(32);
const user_code = "EFGH-1234";
const scope = "sql:read sql:write sql:admin sql:egress";
const preview = { client_id: "shirokumalh-cli", user_code, scope };
const request = { user_id, user_code, scope };

beforeEach(() => {
  fetcher.mockReset();
  vi.stubGlobal("fetch", fetcher);
});
afterEach(() => vi.unstubAllGlobals());

it("ブラウザの本人と SQL セッションを指定し、コードの照会だけでは承認しない", async () => {
  expect(verificationPath).toBe("/?device=1");
  fetcher.mockResolvedValueOnce(Response.json(preview));
  expect(await verifyDevice(" efgh1234 ", user_id, token)).toEqual(request);
  expect(fetcher.mock.calls).toEqual([
    [
      "/v1/cli/verify",
      {
        method: "POST",
        mode: "same-origin",
        credentials: "same-origin",
        redirect: "error",
        cache: "no-store",
        headers: { "content-type": "application/json", authorization: "Bearer " + token },
        body: JSON.stringify({ user_code, user_id }),
      },
    ],
  ]);
});

it("不正な形式のコードは送信せず、照会先・コード・スコープが異常な応答は表示しない", async () => {
  for (const code of ["", "AA\n123456", "ab--cdefgh", "0123-45678", "ß345-6789"]) {
    await expect(verifyDevice(code, user_id, token)).rejects.toThrow("英数字8文字");
  }
  expect(fetcher).not.toHaveBeenCalled();
  for (const change of [
    { client_id: "other" },
    { user_code: "ABCD-1234" },
    { scope: "" },
    { scope: "sql:read other" },
    { scope: "constructor" },
  ]) {
    fetcher.mockResolvedValueOnce(Response.json({ ...preview, ...change }));
    await expect(verifyDevice(user_code, user_id, token)).rejects.toThrow("CLIと要求された権限");
  }
});

it("確認時の本人・コード・スコープと選択した承認または拒否を送る", async () => {
  for (const approve of [false, true]) {
    fetcher.mockResolvedValueOnce(Response.json({ status: approve ? "approved" : "denied" }));
    await decideDevice(request, approve, token);
    expect(fetcher.mock.lastCall?.[0]).toBe("/v1/cli/decision");
    expect(fetcher.mock.lastCall?.[1]?.credentials).toBe("same-origin");
    expect(new Headers(fetcher.mock.lastCall?.[1]?.headers).get("authorization")).toBe("Bearer " + token);
    expect(JSON.parse(String(fetcher.mock.lastCall?.[1]?.body))).toEqual({ ...request, approve });
  }
});

it("失効や別の利用者への切り替え、制限中の応答を区別し、失敗時の本文を転記しない", async () => {
  for (const [status, label] of [[400, "有効期限"], [401, "セッション"], [403, "アカウント"], [429, "しばらく"]] as const) {
    fetcher.mockResolvedValueOnce(Response.json({ error: token }, { status }));
    await expect(verifyDevice(user_code, user_id, token)).rejects.toThrow(label);
  }
});

it("応答喪失や承認結果の不一致では成功表示も自動再送もしない", async () => {
  fetcher.mockRejectedValueOnce(new Error("offline")).mockResolvedValueOnce(Response.json({ status: "denied" }));
  await expect(decideDevice(request, true, token)).rejects.toThrow("結果を確認");
  expect(fetcher).toHaveBeenCalledTimes(1);
  await expect(decideDevice(request, true, token)).rejects.toThrow("結果を確認");
  expect(fetcher).toHaveBeenCalledTimes(2);
});
