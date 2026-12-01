// 制御のAPIの認証（計画06b【本番】）。`Authorization: Bearer <CONTROL_TOKEN>` を一定時間で比べる。
import type { Env } from "./env";

const encoder = new TextEncoder();

export async function authorized(request: Request, env: Env): Promise<boolean> {
  const expected = env.CONTROL_TOKEN;
  if (expected === undefined || expected.length < 32) return false;
  const header = request.headers.get("authorization") ?? "";
  const given = header.startsWith("Bearer ") ? header.slice(7) : "";
  // 長さが漏れないよう、ハッシュをとってから一定時間で比べる。
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", encoder.encode(given)),
    crypto.subtle.digest("SHA-256", encoder.encode(expected)),
  ]);
  const x = new Uint8Array(a);
  const y = new Uint8Array(b);
  let diff = 0;
  for (let i = 0; i < x.length; i++) diff |= x[i]! ^ y[i]!;
  return diff === 0;
}
