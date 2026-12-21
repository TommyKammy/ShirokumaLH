import { parseArgs } from "node:util";

export class CliError extends Error {}

export const help = [
  "ShirokumaLH — 専用 SQL クライアント",
  "",
  "  shirokumalh login [--scope 'sql:read sql:write sql:admin']",
  "  shirokumalh [sql] [-e SQL | -f FILE] [--operation-id UUIDv7]",
  "  shirokumalh status UUIDv7",
  "  shirokumalh resume UUIDv7 [-e SQL | -f FILE]",
  "  shirokumalh logout",
  "",
  "  PUT file:///tmp/data.csv @my_stage/in AUTO_COMPRESS=FALSE",
  "  GET @my_stage/in/data.csv file:///tmp/download/",
  "  署名付きURLは発行後15分間、権限取り消し後も有効です。既定では上書きしません。",
  "",
  "  --url ORIGIN          HTTPS の接続先。SHIROKUMALH_URL または http://localhost:8799",
  "  --scope SCOPES        既定は sql:read。追加は sql:write、sql:admin、sql:egress",
  "  -e, --execute SQL     1文以上を ; 区切りで実行",
  "  -f, --file FILE       UTF-8 のファイルから実行。- は標準入力",
  "  --format FORMAT       table（既定）、csv、json",
  "  --page-size ROWS      明示時だけページングを要求（1〜65536）",
  "  --operation-id ID     書き込み1文に UUIDv7 を指定。通常は送信前に自動生成",
  "  -h, --help            この説明を表示",
  "",
  "入力の指定を省くと端末では対話、パイプでは標準入力。対話では ; で実行し、Ctrl+D で終了。",
  "USE ROLE などで実行条件を変更できます。再開には初回と同じ実行条件と SQL が必要です。",
  "SHIROKUMALH_HOME で保存先を変更できます（既定 ~/.shirokumalh）。",
].join("\n");

export type Format = "table" | "csv" | "json";
export interface Options {
  origin: string;
  command: "login" | "logout" | "sql" | "status" | "resume";
  scope: string;
  operationId?: string;
  format: Format;
  pageSize?: number;
  execute?: string;
  file?: string;
}

function origin(value: string): string {
  const url = URL.parse(value);
  if (
    !url || url.username || url.password || url.href !== url.origin + "/" ||
    !(url.protocol === "https:" || (url.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname)))
  ) throw new CliError("--url には HTTPS のオリジンを指定してください。HTTP はループバックだけで使えます。");
  return url.origin;
}

export function options(args: string[]): Options | null {
  // parseArgs は先頭が -- の値を別オプションとみなす。行コメントから始まる SQL は値として渡す。
  const normalized: string[] = [];
  for (const arg of args) {
    const previous = normalized.at(-1);
    if ((previous === "-e" || previous === "--execute") && arg.startsWith("--") && arg.includes("\n"))
      normalized[normalized.length - 1] = "--execute=" + arg;
    else normalized.push(arg);
  }
  const { values: v, positionals, tokens } = parseArgs({
    args: normalized,
    options: {
      help: { type: "boolean", short: "h" },
      url: { type: "string" },
      scope: { type: "string" },
      execute: { type: "string", short: "e" },
      file: { type: "string", short: "f" },
      format: { type: "string" },
      "operation-id": { type: "string" },
      "page-size": { type: "string" },
    },
    allowPositionals: true,
    tokens: true,
  });
  if (v.help) return null;
  const seen = new Set<string>();
  for (const token of tokens) {
    if (token.kind !== "option") continue;
    if (seen.has(token.name)) throw new CliError("オプションは重複指定できません。");
    seen.add(token.name);
  }
  const [command = "sql", id] = positionals;
  const invalid = new CliError("コマンドと引数の組み合わせを --help で確認してください。");
  if (command !== "sql" && command !== "login" && command !== "logout" &&
      command !== "resume" && command !== "status") throw invalid;
  const needsId = command === "resume" || command === "status";
  if (needsId ? positionals.length !== 2 : positionals.length > 1) throw invalid;
  if (command !== "login" && v.scope !== undefined) throw invalid;
  if (command !== "sql" && v["operation-id"] !== undefined) throw invalid;
  if (command !== "sql" && command !== "resume" && (v.execute !== undefined || v.file !== undefined || v["page-size"] !== undefined))
    throw invalid;
  if ((command === "login" || command === "logout") && v.format !== undefined) throw invalid;
  if (v.execute !== undefined && v.file !== undefined) throw invalid;
  const format = v.format ?? "table";
  if (format !== "table" && format !== "csv" && format !== "json") throw invalid;
  const scope = [...new Set((v.scope ?? "sql:read").trim().split(/[ ,]+/))];
  if (!scope.every((s) => /^sql:(?:read|write|admin|egress)$/.test(s))) throw new CliError("--scope が不正です。");
  const operationId = (id ?? v["operation-id"])?.toLowerCase();
  if (operationId !== undefined && !/^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/.test(operationId))
    throw new CliError("操作 ID は UUIDv7 で指定してください。");
  const pageSize = v["page-size"];
  if (pageSize !== undefined && (!/^[1-9][0-9]{0,4}$/.test(pageSize) || Number(pageSize) > 65536))
    throw new CliError("--page-size は 1〜65536 の整数を指定してください。");
  return {
    origin: origin(v.url ?? process.env.SHIROKUMALH_URL ?? "http://localhost:8799"),
    command, scope: scope.join(" "), format,
    ...(operationId && { operationId }),
    ...(pageSize && { pageSize: Number(pageSize) }),
    ...(v.file !== undefined && { file: v.file }),
    ...(v.execute !== undefined && { execute: v.execute }),
  };
}
