#!/usr/bin/env node
import { readFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { ApiError } from "../../web/src/client";
import { login, logout } from "./auth";
import { execute } from "./client";
import { CliError, help, options, type Options } from "./options";
import { csv, json, table } from "./output";
import { issuePat, patFromEnv, revokePat } from "./pat";
import { split } from "./sql";
import { State } from "./state";

function message(error: unknown) {
  if (error instanceof ApiError) return error.code + " " + error.message;
  if (error instanceof CliError) return error.message;
  return "実行できませんでした。接続先、応答、保存先の状態を確認してください。";
}

// stdout が閉じた後に次の文を送らない。診断・プロンプトは常に stderr に出す。
async function print(text: string) {
  await new Promise<void>((resolve, reject) => {
    process.stdout.write(text, (error) => error ? reject(new CliError("結果を書き出せません。")) : resolve());
  });
}

async function batch(
  o: Options, state: State | undefined, statements: string[], signal?: AbortSignal, pat?: string,
) {
  if (!statements.length) throw new CliError("SQL を入力してください。");
  if (o.operationId && statements.length !== 1) throw new CliError("操作 ID と一緒に指定できるのは1文だけです。");
  const results = [];
  for (const sql of statements) {
    if (signal?.aborted) return;
    const result = await execute(o, state, sql, console.error, signal, pat);
    if (signal?.aborted) return;
    if (o.format === "json") results.push(json(result));
    else await print(o.format === "csv" ? csv(result) : table(result));
  }
  if (o.format === "json") {
    const body = results.length === 1 ? results[0] : results;
    await print(JSON.stringify(body, (_, v) => typeof v === "number" && !Number.isFinite(v) ? String(v) : v) + "\n");
  }
}

async function interactive(o: Options, state: State | undefined, pat?: string) {
  const input = createInterface({ input: process.stdin, output: process.stderr, terminal: true, historySize: 0 });
  const controller = new AbortController();
  const { signal } = controller;
  let closed = false;
  let pending = "";
  input.once("close", () => { closed = true; });
  input.once("SIGINT", () => {
    process.exitCode = 130;
    controller.abort();
    input.close();
    console.error("\n入力を中断しました。送信済みの文が取り消されたかどうかは確認できません。");
  });
  try {
    input.setPrompt("shirokumalh> ");
    input.prompt();
    for await (const line of input) {
      if (signal.aborted) break;
      const { statements, rest } = split(pending + line + "\n", true);
      pending = rest;
      if (statements.length) {
        try {
          await batch(o, state, statements, signal, pat);
        } catch (error) {
          if (!signal.aborted) console.error(message(error));
          pending = "";
        }
      }
      if (signal.aborted) break;
      // EOF 後にも readline のイテレータに入力済みの行が残る。次のプロンプトだけを省く。
      if (closed) continue;
      input.setPrompt(pending ? "         ... " : "shirokumalh> ");
      input.prompt();
    }
  } finally {
    input.close();
  }
}

function source(o: Options) {
  if (o.execute !== undefined) return o.execute;
  try {
    const data = readFileSync(o.file === undefined || o.file === "-" ? 0 : o.file);
    return new TextDecoder("utf-8", { fatal: true }).decode(data);
  } catch {
    throw new CliError("入力を読み込めません。ファイルのパスと UTF-8 の文字コードを確認してください。");
  }
}

async function main() {
  let o;
  try {
    o = options(process.argv.slice(2));
  } catch (error) {
    if (error instanceof CliError) throw error;
    throw new CliError("引数を解釈できません。--help を参照してください。");
  }
  if (!o) return console.log(help);
  if (o.command === "login" || o.command === "logout") {
    const state = new State(o.origin);
    try {
      if (o.command === "login") return await login(o.origin, state, o.scope);
      return await logout(o.origin, state);
    } finally {
      state.close();
    }
  }
  if (o.command === "pat-issue") return await issuePat(o);
  if (o.command === "pat-revoke") return await revokePat(o);
  const pat = patFromEnv();
  if (o.command === "resume" && pat !== undefined)
    throw new CliError("SHIROKUMA_PAT では書き込みの再送はできません。login で取得したセッションを使用してください。");
  if (pat !== undefined) {
    if (o.command === "status")
      return await batch(o, undefined, ["SHOW OPERATIONS ID = '" + o.operationId + "'"], undefined, pat);
    if (o.execute === undefined && o.file === undefined && process.stdin.isTTY) {
      if (o.operationId) throw new CliError("操作 ID を使う場合は -e または -f で1文を指定してください。");
      return await interactive(o, undefined, pat);
    }
    await batch(o, undefined, split(source(o)).statements, undefined, pat);
    return;
  }
  const state = new State(o.origin);
  try {
    if (!state.token()) throw new CliError("有効なセッションがありません。login を実行してください。");
    if (o.command === "status") return await batch(o, state, ["SHOW OPERATIONS ID = '" + o.operationId + "'"]);
    if (o.execute === undefined && o.file === undefined && process.stdin.isTTY) {
      if (o.operationId) throw new CliError("操作 ID を使う場合は -e または -f で1文を指定してください。");
      return await interactive(o, state);
    }
    await batch(o, state, split(source(o)).statements);
  } finally {
    state.close();
  }
}

process.stdout.on("error", () => { process.exitCode ??= 1; });
main().catch((error) => {
  console.error(message(error));
  process.exitCode ??= 1;
});
