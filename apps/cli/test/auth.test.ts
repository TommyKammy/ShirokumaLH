import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { login, logout } from "../src/auth";
import { State } from "../src/state";

const delay = vi.hoisted(() => vi.fn(async (_ms: number) => {}));
vi.mock("node:timers/promises", () => ({ setTimeout: delay }));

const origin = "https://db.test";
const credentials = { access_token: "private-token", scope: "sql:read", token_type: "Bearer", expires_in: 3600 };
const device = {
  device_code: "private-device",
  user_code: "ABCD-2345",
  verification_uri: origin + "/?device=1",
  interval: 3,
  expires_in: 600,
};
const log = vi.fn();
const fetcher = vi.fn<typeof fetch>();
let state: State;
let home: string;
beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), "lh-login-"));
  state = new State(origin, home);
  vi.clearAllMocks();
  vi.stubGlobal("fetch", fetcher);
});
afterEach(() => {
  vi.unstubAllGlobals();
  state.close();
  rmSync(home, { recursive: true, force: true });
});

it("表示は確認コードと URL・スコープだけ。指定間隔と slow_down を守り、交換済みトークンを保存する", async () => {
  fetcher.mockResolvedValueOnce(Response.json(device))
    .mockResolvedValueOnce(Response.json({ error: "authorization_pending" }, { status: 400 }))
    .mockResolvedValueOnce(Response.json({ error: "slow_down" }, { status: 400 }))
    .mockResolvedValueOnce(Response.json(credentials));
  await login(origin, state, "sql:read", log);
  expect(log.mock.calls.slice(0, 3)).toEqual([["verification_uri: " + device.verification_uri],
    ["user_code: ABCD-2345"], ["scope: sql:read"]]);
  expect(JSON.stringify(log.mock.calls)).not.toContain("private");
  expect(delay.mock.calls).toEqual([[3000], [3000], [8000]]);
  expect(state.token()).toBe(credentials.access_token);
  const forms = fetcher.mock.calls.map(([path, req]) => {
    expect(req?.redirect).toBe("error");
    return [path, Object.fromEntries(req!.body as URLSearchParams)];
  });
  expect(forms[0]).toEqual([origin + "/v1/cli/device", { client_id: "shirokumalh-cli", scope: "sql:read" }]);
  expect(forms[3]).toEqual([origin + "/v1/cli/token", {
    client_id: "shirokumalh-cli", device_code: device.device_code, grant_type: "urn:ietf:params:oauth:grant-type:device_code",
  }]);
});

it("別オリジン、期限切れ、拒否、要求外の権限で既存のログインを上書きしない", async () => {
  state.save("previous", Date.now() + 60_000);
  fetcher.mockResolvedValueOnce(Response.json({ ...device, verification_uri: "https://other.test" }))
    .mockResolvedValueOnce(Response.json({ ...device, expires_in: 1 }))
    .mockResolvedValueOnce(Response.json(device))
    .mockResolvedValueOnce(Response.json({ error: "access_denied" }, { status: 400 }))
    .mockResolvedValueOnce(Response.json(device))
    .mockResolvedValueOnce(Response.json({ ...credentials, scope: "sql:admin" }));
  await expect(login(origin, state, "sql:read", log)).rejects.toThrow(/応答/);
  expect(log).not.toHaveBeenCalled();
  await expect(login(origin, state, "sql:read", log)).rejects.toThrow(/expired_token/);
  await expect(login(origin, state, "sql:read", log)).rejects.toThrow(/access_denied/);
  await expect(login(origin, state, "sql:read", log)).rejects.toThrow(/応答/);
  expect(state.token()).toBe("previous");
});

it("再ログイン時に旧トークンを失効させ、ログアウト通信の失敗時は再試行できる", async () => {
  state.save("previous", Date.now() + 60_000);
  fetcher.mockResolvedValueOnce(Response.json(device))
    .mockResolvedValueOnce(Response.json(credentials))
    .mockResolvedValueOnce(new Response(null, { status: 204 }))
    .mockRejectedValueOnce(new Error("disconnected"))
    .mockResolvedValueOnce(new Response(null, { status: 401 }));
  await login(origin, state, "sql:read", log);
  expect(fetcher.mock.calls[2]).toMatchObject([origin + "/v1/cli/logout", { headers: { authorization: "Bearer previous" } }]);
  await expect(logout(origin, state)).rejects.toThrow(/logout/);
  expect(state.token()).toBe(credentials.access_token);
  await logout(origin, state);
  expect(state.token()).toBeUndefined();
});

it("端末の時計で期限切れのときもサーバーで失効を確認する", async () => {
  state.save("retired", Date.now() - 100);
  expect(state.token()).toBeUndefined();
  fetcher.mockResolvedValueOnce(new Response(null, { status: 401 }));
  await logout(origin, state);
  expect(fetcher.mock.calls[0]).toMatchObject([origin + "/v1/cli/logout", { headers: { authorization: "Bearer retired" } }]);
  expect(state.token(true)).toBeUndefined();
});
