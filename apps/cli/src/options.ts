import { parseArgs } from "node:util";

export class CliError extends Error {}

export const help = [
  "ShirokumaLH — 専用 SQL クライアント",
  "",
  "  shirokumalh login [--scope 'sql:read sql:write sql:admin']",
  "  shirokumalh [sql] [-e SQL | -f FILE] [--operation-id UUIDv7]",
  "  shirokumalh status UUIDv7",
  "  shirokumalh resume UUIDv7 [-e SQL | -f FILE]",
  "  shirokumalh pat issue --role ROLE (--expires-at UNIX_MS | --expires-in SECONDS) --out FILE",
  "  shirokumalh pat revoke PAT_ID",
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
  "  --role ROLE           pat issue で固定するロール",
  "  --expires-at UNIX_MS  pat issue の期限（Unix ミリ秒）",
  "  --expires-in SECONDS  pat issue の期限（現在からの秒数。--expires-at の代わり）",
  "  --out FILE            pat issue の発行結果を書き出す新規ファイル（0600、既存は拒否）",
  "  -h, --help            この説明を表示",
  "",
  "SHIROKUMA_PAT を設定すると、保存済みセッションの代わりに PAT を SQL API へ直接提示します。",
  "PAT は読み取り専用で、SQL の実行と status に使えます。login のトークンは PAT の管理に使えません。",
  "pat issue/revoke は、Web ログイン後の POST /v1/sessions で取得した対話 SQL セッションのトークンを",
  "SHIROKUMA_SQL_SESSION_TOKEN に明示したときだけ動作します（値は保存・表示しません）。",
  "入力の指定を省くと端末では対話、パイプでは標準入力。対話では ; で実行し、Ctrl+D で終了。",
  "USE ROLE などで実行条件を変更できます。再開には初回と同じ実行条件と SQL が必要です。",
  "SHIROKUMALH_HOME で保存先を変更できます（既定 ~/.shirokumalh）。",
].join("\n");

export type Format = "table" | "csv" | "json";

export interface Options {
  origin: string;
  command: "login" | "logout" | "sql" | "status" | "resume" | "pat-issue" | "pat-revoke";
  scope: string;
  operationId?: string;
  format: Format;
  pageSize?: number;
  execute?: string;
  file?: string;
  patRole?: string;
  patExpiresAt?: number;
  patOut?: string;
  patId?: string;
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
      role: { type: "string" },
      "expires-at": { type: "string" },
      "expires-in": { type: "string" },
      out: { type: "string", short: "o" },
      output: { type: "string" },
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
  const invalid = new CliError("コマンドと引数の組み合わせを --help で確認してください。");
  const [first = "sql", second, third] = positionals;
  let command: Options["command"];
  let id: string | undefined;
  if (first === "pat") {
    if (second === "issue") {
      if (positionals.length !== 2) throw invalid;
      command = "pat-issue";
    } else if (second === "revoke") {
      if (positionals.length !== 3) throw invalid;
      command = "pat-revoke";
      id = third;
    } else throw invalid;
  } else {
    if (first !== "sql" && first !== "login" && first !== "logout" &&
        first !== "resume" && first !== "status") throw invalid;
    command = first;
    const needsId = command === "resume" || command === "status";
    if (needsId ? positionals.length !== 2 : positionals.length > 1) throw invalid;
    id = second;
  }
  if (command !== "login" && v.scope !== undefined) throw invalid;
  if (command !== "sql" && v["operation-id"] !== undefined) throw invalid;
  if (command !== "sql" && command !== "resume" && (v.execute !== undefined || v.file !== undefined || v["page-size"] !== undefined))
    throw invalid;
  if ((command === "login" || command === "logout" || command === "pat-issue" || command === "pat-revoke") && v.format !== undefined)
    throw invalid;
  if (v.execute !== undefined && v.file !== undefined) throw invalid;
  if (v.out !== undefined && v.output !== undefined) throw new CliError("オプションは重複指定できません。");
  const patOptions = v.role !== undefined || v["expires-at"] !== undefined || v["expires-in"] !== undefined ||
    v.out !== undefined || v.output !== undefined;
  if (command !== "pat-issue" && patOptions) throw invalid;
  const format = v.format ?? "table";
  if (format !== "table" && format !== "csv" && format !== "json") throw invalid;
  const scope = [...new Set((v.scope ?? "sql:read").trim().split(/[ ,]+/))];
  if (!scope.every((s) => /^sql:(?:read|write|admin|egress)$/.test(s))) throw new CliError("--scope が不正です。");
  const operationId = command === "pat-revoke" ? undefined : (id ?? v["operation-id"])?.toLowerCase();
  if (operationId !== undefined && !/^[\da-f]{8}-[\da-f]{4}-7[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/.test(operationId))
    throw new CliError("操作 ID は UUIDv7 で指定してください。");
  const pageSize = v["page-size"];
  if (pageSize !== undefined && (!/^[1-9][0-9]{0,4}$/.test(pageSize) || Number(pageSize) > 65536))
    throw new CliError("--page-size は 1〜65536 の整数を指定してください。");

  let patRole: string | undefined;
  let patExpiresAt: number | undefined;
  let patOut: string | undefined;
  let patId: string | undefined;
  if (command === "pat-issue") {
    if (typeof v.role !== "string" || v.role.length === 0 || v.role.length > 255 ||
        v.role.trim() !== v.role || /[\x00-\x1f\x7f]/.test(v.role))
      throw new CliError("--role に固定するロールを指定してください。");
    if ((v["expires-at"] === undefined) === (v["expires-in"] === undefined))
      throw new CliError("--expires-at または --expires-in のどちらか一方で期限を指定してください。");
    if (v["expires-at"] !== undefined) {
      if (!/^[1-9][0-9]{0,15}$/.test(v["expires-at"])) throw new CliError("--expires-at は Unix ミリ秒の正の整数で指定してください。");
      const value = Number(v["expires-at"]);
      if (!Number.isSafeInteger(value)) throw new CliError("--expires-at は Unix ミリ秒の正の整数で指定してください。");
      patExpiresAt = value;
    } else {
      if (!/^[1-9][0-9]{0,11}$/.test(v["expires-in"]!)) throw new CliError("--expires-in は正の整数の秒数で指定してください。");
      const value = Date.now() + Number(v["expires-in"]) * 1000;
      if (!Number.isSafeInteger(value)) throw new CliError("--expires-in が大きすぎます。");
      patExpiresAt = value;
    }
    const out = v.out ?? v.output;
    if (typeof out !== "string" || out.length === 0 || out === "-" || out.includes("\0"))
      throw new CliError("--out に発行結果を書き出す新しいファイルを指定してください。");
    patRole = v.role;
    patOut = out;
  }
  if (command === "pat-revoke") {
    if (typeof id !== "string" || !/^[A-Za-z0-9][A-Za-z0-9._+=-]{0,127}$/.test(id))
      throw new CliError("PAT ID の形式が正しくありません。");
    patId = id;
  }
  return {
    origin: origin(v.url ?? process.env.SHIROKUMALH_URL ?? "http://localhost:8799"),
    command, scope: scope.join(" "), format,
    ...(operationId && { operationId }),
    ...(pageSize && { pageSize: Number(pageSize) }),
    ...(v.file !== undefined && { file: v.file }),
    ...(v.execute !== undefined && { execute: v.execute }),
    ...(patRole !== undefined && { patRole }),
    ...(patExpiresAt !== undefined && { patExpiresAt }),
    ...(patOut !== undefined && { patOut }),
    ...(patId !== undefined && { patId }),
  };
}
