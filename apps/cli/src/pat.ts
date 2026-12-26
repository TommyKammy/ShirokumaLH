import {
  closeSync, constants, fchmodSync, fsyncSync, openSync, unlinkSync, writeFileSync,
} from "node:fs";
import { request } from "./client";
import { CliError, type Options } from "./options";

const bearerValue = /^[\x21-\x7e]{1,4096}$/;
const patIdValue = /^[A-Za-z0-9][A-Za-z0-9._+=-]{0,127}$/;
const sessionHelp =
  "通常の CLI login トークンは PAT の管理に使えません。Web ログイン後に POST /v1/sessions で取得した対話 SQL セッションのトークンを SHIROKUMA_SQL_SESSION_TOKEN に設定してください。";

export function patFromEnv(value = process.env.SHIROKUMA_PAT): string | undefined {
  if (value === undefined) return undefined;
  if (!bearerValue.test(value))
    throw new CliError("SHIROKUMA_PAT が空または不正です。PAT の値だけを環境変数に設定してください。");
  return value;
}

// PAT の発行・失効は API の interactiveSqlAccess が受け付ける対話 SQL
// セッション専用の環境変数だけを使う。CLI の保存先や login トークンは参照しない。
export function sqlSessionTokenFromEnv(value = process.env.SHIROKUMA_SQL_SESSION_TOKEN): string {
  if (value === undefined || value === "")
    throw new CliError("PAT の管理には対話 SQL セッションが必要です。" + sessionHelp);
  if (!bearerValue.test(value))
    throw new CliError("SHIROKUMA_SQL_SESSION_TOKEN が空または不正です。対話 SQL セッションのトークンだけを環境変数に設定してください。");
  if (value.startsWith("lhc."))
    throw new CliError("SHIROKUMA_SQL_SESSION_TOKEN に通常の CLI login トークン (lhc.) は使えません。" + sessionHelp);
  if (value.startsWith("lhp."))
    throw new CliError("SHIROKUMA_SQL_SESSION_TOKEN に PAT は使えません。対話 SQL セッションのトークンを設定してください。");
  return value;
}

// 発行結果は既存ファイルを一切変更せず、新規の 0600 ファイルにだけ書き出す。
function createPrivate(path: string): number {
  let fd: number;
  try {
    fd = openSync(
      path,
      constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW,
      0o600,
    );
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "EEXIST")
      throw new CliError("発行結果の保存先にファイルが既にあります。新しいパスを指定してください。");
    throw new CliError("発行結果の保存先を開けません。新規ファイルを作成できるパスと権限を確認してください。");
  }
  try {
    fchmodSync(fd, 0o600);
  } catch {
    try { closeSync(fd); } catch {}
    try { unlinkSync(path); } catch {}
    throw new CliError("発行結果の保存先の権限を設定できません。");
  }
  return fd;
}

export async function issuePat(o: Options, report = console.error) {
  if (
    o.command !== "pat-issue" || typeof o.patRole !== "string" ||
    typeof o.patExpiresAt !== "number" || typeof o.patOut !== "string"
  ) throw new CliError("PAT の発行条件を確認してください。");
  const token = sqlSessionTokenFromEnv();
  const path = o.patOut;
  const fd = createPrivate(path);
  let open = true;
  const close = () => {
    if (!open) return;
    open = false;
    try { closeSync(fd); } catch {}
  };
  try {
    const res = await request(o.origin, "/v1/pats", token, {
      method: "POST",
      body: { role: o.patRole, expires_at: o.patExpiresAt, purpose: "read" },
      auth: "session",
    });
    if (res.status !== 201) {
      try { await res.body?.cancel(); } catch {}
      throw new CliError("PAT の発行応答を確認できません。");
    }
    const body = await res.json().catch(() => null) as unknown;
    if (!body || typeof body !== "object" || Array.isArray(body))
      throw new CliError("PAT の発行応答を確認できません。");
    const record = body as Record<string, unknown>;
    if (
      typeof record.token !== "string" || !bearerValue.test(record.token) ||
      typeof record.id !== "string" || !patIdValue.test(record.id)
    ) throw new CliError("PAT の発行応答を確認できません。");
    try {
      writeFileSync(fd, JSON.stringify(record, null, 2) + "\n", { encoding: "utf8" });
      fsyncSync(fd);
    } catch {
      throw new CliError("発行結果を書き出せません。保存先の状態を確認してください。");
    }
    close();
    report("PAT を発行しました。id: " + record.id);
  } catch (error) {
    close();
    try { unlinkSync(path); } catch {}
    throw error;
  }
}

export async function revokePat(o: Options, report = console.error) {
  if (o.command !== "pat-revoke" || typeof o.patId !== "string")
    throw new CliError("失効する PAT ID を指定してください。");
  const token = sqlSessionTokenFromEnv();
  const res = await request(o.origin, "/v1/pats/" + encodeURIComponent(o.patId), token, {
    method: "DELETE",
    auth: "session",
  });
  if (res.status !== 204 && res.status !== 200) {
    try { await res.body?.cancel(); } catch {}
    throw new CliError("PAT の失効応答を確認できません。");
  }
  try { await res.body?.cancel(); } catch {}
  report("PAT を失効しました。id: " + o.patId);
}
