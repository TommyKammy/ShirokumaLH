import { transfer } from "./transfer";
import { ApiError, decode, executionContext, type Result, uuid7 } from "../../web/src/client";
import type { Session } from "../../web/src/shared";
import { CliError, type Options } from "./options";
import type { State } from "./state";

export type AuthKind = "session" | "pat";

export interface RequestOptions {
  method?: string;
  body?: object;
  signal?: AbortSignal;
  auth?: AuthKind;
}

async function discard(response: Response) {
  try {
    await response.body?.cancel();
  } catch {}
}

// 失敗時は SQL やサーバーの任意の本文を出さず、監査と突き合わせられる識別子を残す。
export async function request(
  origin: string, path: string, token: string, init: RequestOptions = {},
): Promise<Response> {
  const { method, body, signal, auth = "session" } = init;
  signal?.throwIfAborted();
  const res = await fetch(origin + path, {
    headers: {
      authorization: "Bearer " + token,
      "x-shirokuma-client": "CLI",
      ...(body && { "content-type": "application/json" }),
    },
    ...(body ? { method: method ?? "POST", body: JSON.stringify(body) } : (method && { method })),
    ...(signal && { signal }),
    redirect: "error",
  }).catch(() => { throw new CliError("NETWORK_ERROR SQL API に接続できません。"); });
  if (res.ok) return res;
  if (res.status === 401) {
    await discard(res);
    throw new CliError(
      auth === "pat"
        ? "SESSION_EXPIRED SHIROKUMA_PAT が無効か期限切れです。"
        : "SESSION_EXPIRED 再度 login を実行してください。",
    );
  }
  const error = await res.json().catch(() => null) as { code?: unknown; error?: unknown } | null;
  const raw = typeof error?.code === "string" ? error.code
    : typeof error?.error === "string"
      ? error.error.trim().toUpperCase().replace(/[^A-Z0-9]+/g, "_").replace(/^_+|_+$/g, "")
      : undefined;
  const code = raw !== undefined && /^[A-Z_0-9]{1,80}$/.test(raw) ? raw : "HTTP_ERROR";
  const query = res.headers.get("x-shirokuma-query-id");
  const queryId = query && /^[0-9a-f-]{36}$/.test(query) ? " query_id: " + query : "";
  throw new CliError(code + " (HTTP " + res.status + ")" + queryId);
}

export async function execute(
  o: Options, state: State | undefined, sql: string, report = console.error, signal?: AbortSignal, pat?: string,
): Promise<Result> {
  const token = pat ?? state?.token();
  if (!token) throw new CliError("有効なセッションがありません。login を実行するか SHIROKUMA_PAT を設定してください。");
  const auth: AuthKind = pat !== undefined ? "pat" : "session";
  const send = (path: string, body?: object) => request(o.origin, path, token, {
    ...(body && { body }),
    ...(signal && { signal }),
    auth,
  });
  const classification = await (await send("/v1/sql/classify", { sql })).json() as { operation_id_required?: unknown };
  const write = classification.operation_id_required;
  if (typeof write !== "boolean") throw new CliError("操作 ID の要否を確認できません。");
  const supplied = o.command === "status" ? undefined : o.operationId;
  if (supplied && !write) throw new CliError("操作 ID は再送に対応する書き込みにだけ指定できます。");
  let operation_id;
  if (write) {
    if (pat !== undefined) throw new CliError("SHIROKUMA_PAT は読み取り専用です。書き込みには login で取得したセッションを使ってください。");
    if (!state) throw new CliError("書き込みには login で取得したセッションが必要です。");
    const session = await (await send("/v1/session")).json() as Session;
    signal?.throwIfAborted();
    if (!session.user_id || !session.user || !Array.isArray(session.active_roles))
      throw new CliError("書き込みの実行者を確認できません。");
    operation_id = supplied ?? uuid7();
    state.remember(operation_id, executionContext(session), sql, o.command === "resume");
    report("operation_id: " + operation_id);
  }
  try {
    const res = await send("/v1/sql", { sql, operation_id, page_size: o.pageSize });
    if (res.headers.get("x-shirokuma-transfer") === "1") return await transfer(res, sql, signal);
    const result = await decode(res);
    if (operation_id && result.operationId !== operation_id)
      throw new CliError("応答の操作 ID が一致しません。");
    // decode は先頭ページから順に同じクエリ・ウェアハウスの参照だけを許す。
    // 途中で権限が変わった場合に部分結果を出さないよう、すべて読み終えてから出力する。
    let next = result.next;
    while (next) {
      const page = await decode(await send(next), next);
      if (JSON.stringify(page.columns) !== JSON.stringify(result.columns))
        throw new CliError("結果ページの列が一致しません。");
      for (const row of page.rows) result.rows.push(row);
      next = page.next;
    }
    return result;
  } catch (error) {
    if (operation_id) report("状態を確認するには shirokumalh status " + operation_id);
    if (error instanceof ApiError || error instanceof CliError) throw error;
    throw new CliError("SQL の結果を受信できませんでした。");
  }
}
