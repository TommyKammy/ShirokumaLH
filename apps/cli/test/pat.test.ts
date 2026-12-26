import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { options } from "../src/options";
import { issuePat, patFromEnv, revokePat, sqlSessionTokenFromEnv } from "../src/pat";

const ENV = "SHIROKUMA_SQL_SESSION_TOKEN";
const origin = "https://db.test";
const expiresAt = 1893456000000;
const fetcher = vi.fn<typeof fetch>();
const report = vi.fn();
let home: string;
let savedEnv: string | undefined;

beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), "lh-pat-"));
  savedEnv = process.env[ENV];
  delete process.env[ENV];
  fetcher.mockReset();
  report.mockReset();
  vi.stubGlobal("fetch", fetcher);
});
afterEach(() => {
  vi.unstubAllGlobals();
  if (savedEnv === undefined) delete process.env[ENV];
  else process.env[ENV] = savedEnv;
  rmSync(home, { recursive: true, force: true });
});

function sessionToken(value: string) {
  process.env[ENV] = value;
}

function issueOptions(out: string, role = "ANALYST") {
  return options(["--url", origin, "pat", "issue", "--role", role, "--expires-at", String(expiresAt), "--out", out])!;
}

it("PAT と対話 SQL セッションの環境値は空・空白・制御文字・CLI login/PAT を拒否し、値を表示しない", () => {
  expect(patFromEnv(undefined)).toBeUndefined();
  expect(patFromEnv("pat-abc_123")).toBe("pat-abc_123");
  for (const bad of ["", " ", "pat value", "pat\nvalue", "pat\u0000value", "x".repeat(4097)])
    expect(() => patFromEnv(bad)).toThrow(/SHIROKUMA_PAT/);

  expect(sqlSessionTokenFromEnv("interactive-sql-session")).toBe("interactive-sql-session");
  for (const missing of [undefined, ""]) {
    const message = (() => { try { sqlSessionTokenFromEnv(missing); } catch (error) { return (error as Error).message; } return ""; })();
    expect(message).toMatch(/SHIROKUMA_SQL_SESSION_TOKEN/);
    expect(message).toMatch(/\/v1\/sessions/);
    expect(message).toMatch(/login/);
  }
  for (const bad of ["bad value", "a\nb", "a\u0000b", "x".repeat(4097)]) {
    const secret = bad.replace(/\s/g, "x");
    expect(() => sqlSessionTokenFromEnv(bad)).toThrow(/SHIROKUMA_SQL_SESSION_TOKEN/);
    try { sqlSessionTokenFromEnv(bad); } catch (error) {
      expect((error as Error).message).not.toContain(secret);
    }
  }
  for (const [token, pattern] of [
    ["lhc.cli-login-secret", /login.*使えません|使えません.*login/],
    ["lhp.pat-secret", /PAT は使えません/],
  ] as const) {
    try {
      sqlSessionTokenFromEnv(token);
      expect.unreachable("must reject");
    } catch (error) {
      expect((error as Error).message).toMatch(pattern);
      expect((error as Error).message).not.toContain(token);
    }
  }
});

it("発行は SHIROKUMA_SQL_SESSION_TOKEN の対話 SQL セッションだけを Bearer にして新規 0600 ファイルへ書き、秘密を表示しない", async () => {
  sessionToken("interactive-sql-session");
  const out = join(home, "issued.json");
  const record = {
    token: "lhp.pat-secret-a", id: "pat-id-1", role: "ANALYST", expires_at: expiresAt, purpose: "read",
  };
  fetcher.mockResolvedValueOnce(Response.json(record, { status: 201 }));
  await issuePat(issueOptions(out), report);
  expect(fetcher).toHaveBeenCalledTimes(1);
  const [url, init] = fetcher.mock.calls[0]!;
  expect(url).toBe(origin + "/v1/pats");
  expect(init).toMatchObject({
    method: "POST",
    redirect: "error",
    headers: {
      authorization: "Bearer interactive-sql-session",
      "x-shirokuma-client": "CLI",
      "content-type": "application/json",
    },
  });
  expect(JSON.parse(String(init!.body))).toEqual({ role: "ANALYST", expires_at: expiresAt, purpose: "read" });
  expect(statSync(out).mode & 0o777).toBe(0o600);
  expect(JSON.parse(readFileSync(out, "utf8"))).toEqual(record);
  expect(readFileSync(out, "utf8")).not.toContain("interactive-sql-session");
  expect(report).toHaveBeenCalledWith("PAT を発行しました。id: pat-id-1");
  expect(JSON.stringify(report.mock.calls)).not.toContain(record.token);
  expect(JSON.stringify(report.mock.calls)).not.toContain("interactive-sql-session");
});

it("発行は対話 SQL セッションの環境変数がなければ要求もファイル作成もせず、通常 login トークンを拒否する", async () => {
  const missing = join(home, "missing.json");
  await expect(issuePat(issueOptions(missing), report)).rejects.toThrow(/\/v1\/sessions[\s\S]*SHIROKUMA_SQL_SESSION_TOKEN/);
  expect(fetcher).not.toHaveBeenCalled();
  expect(existsSync(missing)).toBe(false);

  sessionToken("lhc.cli-login-token");
  const login = join(home, "login.json");
  await expect(issuePat(issueOptions(login), report)).rejects.toThrow(/login[\s\S]*SHIROKUMA_SQL_SESSION_TOKEN/);
  expect(fetcher).not.toHaveBeenCalled();
  expect(existsSync(login)).toBe(false);
});

it("発行は既存ファイルを変更せず、API 応答が不正なら作ったファイルを残さず、秘密を出さない", async () => {
  sessionToken("interactive-sql-session");
  const existing = join(home, "existing.json");
  writeFileSync(existing, "old\n", { mode: 0o644 });
  await expect(issuePat(issueOptions(existing), report)).rejects.toThrow(/既にあります/);
  expect(fetcher).not.toHaveBeenCalled();
  expect(readFileSync(existing, "utf8")).toBe("old\n");

  const failed = join(home, "failed.json");
  fetcher.mockResolvedValueOnce(Response.json(
    { code: "INSUFFICIENT_PRIVILEGES", message: "server secret body" },
    { status: 403, headers: { "x-shirokuma-query-id": "00000000-0000-4000-8000-000000000001" } },
  ));
  await expect(issuePat(issueOptions(failed), report))
    .rejects.toThrow(/^INSUFFICIENT_PRIVILEGES \(HTTP 403\) query_id: 00000000-0000-4000-8000-000000000001$/);
  expect(existsSync(failed)).toBe(false);
  expect(report).not.toHaveBeenCalled();

  fetcher.mockResolvedValueOnce(Response.json({ error: "interactive SQL session required" }, { status: 403 }));
  await expect(issuePat(issueOptions(join(home, "denied.json")), report))
    .rejects.toThrow(/^INTERACTIVE_SQL_SESSION_REQUIRED \(HTTP 403\)$/);
  expect(existsSync(join(home, "denied.json"))).toBe(false);

  for (const bad of [
    { status: 200, body: { token: "lhp.pat-secret-b", id: "pat-id-2" } },
    { status: 201, body: { id: "pat-id-2" } },
    { status: 201, body: { token: "lhp.pat secret c", id: "pat-id-2" } },
    { status: 201, body: { token: "lhp.pat-secret-d", id: "../escape" } },
  ]) {
    const path = join(home, "malformed-" + bad.status + "-" + Math.random().toString(16).slice(2) + ".json");
    fetcher.mockResolvedValueOnce(Response.json(bad.body, { status: bad.status }));
    await expect(issuePat(issueOptions(path), report)).rejects.toThrow(/発行応答|応答/);
    expect(existsSync(path)).toBe(false);
    expect(JSON.stringify(report.mock.calls)).not.toContain("pat-secret");
    expect(JSON.stringify(report.mock.calls)).not.toContain("interactive-sql-session");
  }
});

it("失効は SHIROKUMA_SQL_SESSION_TOKEN の対話 SQL セッションで DELETE /v1/pats/:id を呼び、値を表示しない", async () => {
  sessionToken("interactive-sql-session");
  fetcher.mockResolvedValueOnce(new Response(null, { status: 204 }));
  await revokePat(options(["--url", origin, "pat", "revoke", "pat-id_1"])!, report);
  const [url, init] = fetcher.mock.calls[0]!;
  expect(url).toBe(origin + "/v1/pats/pat-id_1");
  expect(init).toMatchObject({
    method: "DELETE",
    redirect: "error",
    headers: { authorization: "Bearer interactive-sql-session", "x-shirokuma-client": "CLI" },
  });
  expect(init?.body).toBeUndefined();
  expect(report).toHaveBeenCalledWith("PAT を失効しました。id: pat-id_1");
  expect(JSON.stringify(report.mock.calls)).not.toContain("interactive-sql-session");

  fetcher.mockResolvedValueOnce(new Response(null, { status: 401 }));
  await expect(revokePat(options(["--url", origin, "pat", "revoke", "pat-id_1"])!, report))
    .rejects.toThrow(/SESSION_EXPIRED/);
  fetcher.mockResolvedValueOnce(Response.json({ code: "OBJECT_NOT_FOUND", message: "secret" }, { status: 404 }));
  await expect(revokePat(options(["--url", origin, "pat", "revoke", "pat-id_1"])!, report))
    .rejects.toThrow(/^OBJECT_NOT_FOUND \(HTTP 404\)$/);
  expect(report).toHaveBeenCalledTimes(1);

  delete process.env[ENV];
  const calls = fetcher.mock.calls.length;
  await expect(revokePat(options(["--url", origin, "pat", "revoke", "pat-id_1"])!, report))
    .rejects.toThrow(/SHIROKUMA_SQL_SESSION_TOKEN/);
  sessionToken("lhc.cli-login-token");
  await expect(revokePat(options(["--url", origin, "pat", "revoke", "pat-id_1"])!, report))
    .rejects.toThrow(/SHIROKUMA_SQL_SESSION_TOKEN/);
  expect(fetcher).toHaveBeenCalledTimes(calls);
});
