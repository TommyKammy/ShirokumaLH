// 制御のAPIの認証（計画06b【本番】）。CONTROL_TOKEN がなければ、すべて拒否する。
import { describe, expect, it } from "vitest";
import type { Env } from "../src/env";
import { authorized } from "../src/auth";

const TOKEN = "t".repeat(40);
const env = (token?: string) => ({ CONTROL_TOKEN: token }) as unknown as Env;
const req = (auth?: string) =>
  new Request("https://w.example/v1/budget", auth === undefined ? {} : { headers: { authorization: auth } });

describe("制御のAPIの認証", () => {
  it("正しいトークンだけを通す", async () => {
    expect(await authorized(req(`Bearer ${TOKEN}`), env(TOKEN))).toBe(true);
    expect(await authorized(req(`Bearer ${TOKEN}x`), env(TOKEN))).toBe(false);
    expect(await authorized(req(TOKEN), env(TOKEN))).toBe(false);
    expect(await authorized(req(), env(TOKEN))).toBe(false);
  });

  it("トークンが未設定か短ければ、すべて拒否する", async () => {
    expect(await authorized(req("Bearer "), env(undefined))).toBe(false);
    expect(await authorized(req("Bearer "), env(""))).toBe(false);
    expect(await authorized(req("Bearer short"), env("short"))).toBe(false);
  });
});
