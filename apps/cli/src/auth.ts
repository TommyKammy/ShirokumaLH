import { setTimeout as delay } from "node:timers/promises";
import { CliError } from "./options";
import type { State } from "./state";

const client_id = "shirokumalh-cli";
const grant_type = "urn:ietf:params:oauth:grant-type:device_code";
const invalid = () => new CliError("認証サーバーの応答を確認できません。");
const expired = () => new CliError("expired_token コードの有効期限が切れました。再度 login を実行してください。");

async function form(origin: string, path: string, fields: Record<string, string>, timeout = 30_000) {
  const response = await fetch(origin + path, {
    method: "POST",
    body: new URLSearchParams({ ...fields, client_id }),
    redirect: "error",
    signal: AbortSignal.timeout(timeout),
  });
  const body = (await response.json()) as Record<string, unknown>;
  if (!body || typeof body !== "object") throw invalid();
  return { status: response.status, body };
}

function seconds(value: unknown) {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value <= 0 || value > 2_147_483) throw invalid();
  return value * 1000;
}

async function issue(origin: string, scope: string, show: (line: string) => void) {
  const start = Date.now();
  const { status, body } = await form(origin, "/v1/cli/device", { scope }).catch(() => {
    throw new CliError("デバイス認証を開始できません。接続先を確認してください。");
  });
  const { user_code, device_code, verification_uri } = body;
  if (status === 429) throw new CliError("要求が多いため、しばらく待ってから login を実行してください。");
  if (status !== 200 || typeof device_code !== "string" || !device_code ||
      typeof user_code !== "string" || !/^[A-Z0-9]{4}-[A-Z0-9]{4}$/.test(user_code) ||
      typeof verification_uri !== "string") throw invalid();
  const url = URL.parse(verification_uri);
  // 端末にはブラウザ用のコードだけを表示し、交換用の device_code を出さない。
  if (!url || url.origin !== origin || url.username || url.password || url.href.includes(device_code)) throw invalid();
  const deadline = start + seconds(body.expires_in);
  let interval = seconds(body.interval ?? 5);
  show("verification_uri: " + url.href);
  show("user_code: " + user_code);
  show("scope: " + scope);
  show("上記 URL を開き、この端末のコードを入力してください。利用者名と権限を確認して承認します。");

  while (Date.now() + interval < deadline) {
    await delay(interval);
    const sent = Date.now();
    if (sent >= deadline) break;
    let token;
    try {
      token = await form(origin, "/v1/cli/token", { device_code, grant_type }, Math.min(30_000, deadline - sent));
    } catch (e) {
      // RFC 8628 §3.5。接続のタイムアウトは間隔を倍にし、それ以外の異常は止める。
      if (e instanceof Error && e.name === "TimeoutError") {
        interval *= 2;
        continue;
      }
      throw invalid();
    }
    const { access_token, token_type, error } = token.body;
    if (token.status === 200) {
      const granted = token.body.scope;
      if (token_type !== "Bearer" || typeof access_token !== "string" || !/^[\x21-\x7e]+$/.test(access_token) ||
          typeof granted !== "string" || granted.split(" ").sort().join(" ") !== scope.split(" ").sort().join(" "))
        throw invalid();
      const expires = sent + seconds(token.body.expires_in);
      if (expires <= Date.now()) throw expired();
      return { token: access_token, expires };
    }
    if (error === "authorization_pending") continue;
    if (error === "slow_down") {
      interval += 5000;
      continue;
    }
    if (error === "expired_token") throw expired();
    if (error === "access_denied") throw new CliError("access_denied ログインが拒否されました。");
    throw invalid();
  }
  throw expired();
}

async function revoke(origin: string, token: string) {
  const res = await fetch(origin + "/v1/cli/logout", {
    method: "POST",
    headers: { authorization: "Bearer " + token, "x-shirokuma-client": "CLI" },
    redirect: "error",
    signal: AbortSignal.timeout(30_000),
  }).catch(() => null);
  if (res?.status !== 204 && res?.status !== 401)
    throw new CliError("ログアウトを確認できません。接続を確認し、logout を再実行してください。");
}

export async function login(origin: string, state: State, scope: string, show = console.error) {
  const issued = await issue(origin, scope, show);
  const old = state.token(true);
  try {
    if (old && old !== issued.token) await revoke(origin, old);
    state.save(issued.token, issued.expires);
  } catch (error) {
    await revoke(origin, issued.token).catch(() => {});
    throw error;
  }
  show("ログインしました。");
}

export async function logout(origin: string, state: State) {
  const token = state.token(true);
  if (token) await revoke(origin, token);
  state.clear();
}
