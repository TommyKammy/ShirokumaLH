import { transfer } from "./transfer";
import { ApiError, decode, executionContext, type Result, uuid7 } from "../../web/src/client";
import type { Session } from "../../web/src/shared";
import { CliError, type Options } from "./options";
import type { State } from "./state";

// 失敗時は SQL やサーバーの任意の本文を出さず、監査と突き合わせられる識別子を残す。
async function request(origin: string, path: string, token: string, body?: object, signal?: AbortSignal) {
  signal?.throwIfAborted();
  const res = await fetch(origin + path, {
    headers: {
      authorization: "Bearer " + token,
      "x-shirokuma-client": "CLI",
      ...(body && { "content-type": "application/json" }),
    },
    ...(body && { method: "POST", body: JSON.stringify(body) }),
    ...(signal && { signal }),
    redirect: "error",
  }).catch(() => { throw new CliError("NETWORK_ERROR SQL API に接続できません。"); });
  if (res.ok) return res;
  if (res.status === 401) throw new CliError("SESSION_EXPIRED 再度 login を実行してください。");
  const error = await res.json().catch(() => null) as { code?: unknown } | null;
  const code = typeof error?.code === "string" && /^[A-Z_0-9]{1,80}$/.test(error.code) ? error.code : "HTTP_ERROR";
  const query = res.headers.get("x-shirokuma-query-id");
  const queryId = query && /^[0-9a-f-]{36}$/.test(query) ? " query_id: " + query : "";
  throw new CliError(code + " (HTTP " + res.status + ")" + queryId);
}

export async function execute(
  o: Options, state: State, sql: string, report = console.error, signal?: AbortSignal,
): Promise<Result> {
  const token = state.token();
  if (!token) throw new CliError("有効なセッションがありません。login を実行してください。");
  const send = (path: string, body?: object) => request(o.origin, path, token, body, signal);
  const classification = await (await send("/v1/sql/classify", { sql })).json() as { operation_id_required?: unknown };
  const write = classification.operation_id_required;
  if (typeof write !== "boolean") throw new CliError("操作 ID の要否を確認できません。");
  const supplied = o.command === "status" ? undefined : o.operationId;
  if (supplied && !write) throw new CliError("操作 ID は再送に対応する書き込みにだけ指定できます。");
  let operation_id;
  if (write) {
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
