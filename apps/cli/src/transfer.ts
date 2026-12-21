import { randomUUID } from "node:crypto";
import { constants, createWriteStream } from "node:fs";
import { link, open, rename, stat, unlink } from "node:fs/promises";
import { basename, dirname, join } from "node:path";
import { pipeline } from "node:stream/promises";
import type { Result } from "../../web/src/client";
import { CliError } from "./options";

// Derive both the local path and overwrite permission from the user's SQL.
// No server response (including a normal query result) can select a local file.
function intent(sql: string) {
  const command = sql.trim().replace(/^(?:(?:--|\/\/)[^\n]*\n\s*|\/\*[\s\S]*?\*\/\s*)+/, "");
  const m =
    /^(PUT|GET)\s+(?:(@(?:"(?:[^"]|"")*"|\x27(?:[^\x27]|\x27\x27)*\x27|[^\s"\x27])+)\s+)?(?:'file:\/\/((?:[^'\\]|'')+)'|file:\/\/([^\s]+))(?=\s|$)/i.exec(
      command,
    );
  if (!m) return;
  const method = m[1]!.toUpperCase();
  if ((method === "GET") !== !!m[2]) return;
  const local = m[3]?.replaceAll("''", "'") ?? m[4]!;
  // The final SQL string can include directory separators, as in @s/'dir/file.csv'.
  const stage = m[2]?.replace(/\/'((?:[^']|'')*)'$/, (_, path: string) => "/" + path.replaceAll("''", "'"));
  const name = basename(stage ?? local);
  if (!name || name === "." || name === ".." || /[\\\0]/.test(name + local)) return;
  const rest = command.slice(m[0].length);
  if (method === "GET" && !/^\s*(?:OVERWRITE\s*=\s*(?:TRUE|FALSE))?\s*$/i.test(rest)) return;
  return { method, local, name, overwrite: /\bOVERWRITE\s*=\s*TRUE\b/i.test(rest) };
}

export async function transfer(res: Response, sql: string, signal?: AbortSignal): Promise<Result> {
  const input = intent(sql);
  const refused = new CliError("転送の要求と応答が一致しません。");
  if (!input) throw refused;
  const { method, local, name, overwrite } = input;
  const ticket = ((await res.json()) as { transfer?: Record<string, unknown> }).transfer;
  if (
    ticket?.method !== method ||
    ticket.name !== name ||
    ticket.overwrite !== overwrite ||
    typeof ticket.url !== "string"
  )
    throw refused;
  const url = URL.parse(ticket.url);
  if (
    !url ||
    url.username ||
    url.password ||
    url.hash ||
    url.searchParams.get("X-Amz-Expires") !== "900" ||
    !url.searchParams.has("X-Amz-Signature") ||
    decodeURIComponent(url.pathname.split("/").pop()!) !== name ||
    !(
      url.protocol === "https:" ||
      (url.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname))
    )
  )
    throw refused;
  const opts = { method, redirect: "error" as const, ...(signal && { signal }) };
  let bytes: number;
  try {
    if (method === "PUT") {
      const file = await open(local, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
      try {
        const info = await file.stat();
        if (!info.isFile()) throw refused;
        bytes = info.size;
        const init = {
          ...opts,
          headers: { "content-length": String(bytes), ...(!overwrite && { "if-none-match": "*" }) },
          body: file.createReadStream({ autoClose: false }),
          duplex: "half",
        };
        const sent = await fetch(url, init as unknown as RequestInit);
        await sent.body?.cancel();
        if (sent.status === 412) throw new CliError("転送先に同名のファイルがあります。");
        if (!sent.ok) throw new Error();
      } finally {
        await file.close();
      }
    } else {
      const directory = local.endsWith("/") || (await stat(local).catch(() => undefined))?.isDirectory();
      const target = directory ? join(local, name) : local;
      const temp = join(dirname(target), ".shirokuma-" + randomUUID());
      const received = await fetch(url, { ...opts, headers: { "accept-encoding": "identity" } });
      if (received.status !== 200 || !received.body) {
        await received.body?.cancel();
        throw new Error();
      }
      const output = createWriteStream(temp, { flags: "wx", mode: 0o600 });
      try {
        await pipeline(received.body, output, { signal });
        bytes = output.bytesWritten;
        const size = received.headers.get("content-length");
        if (size !== null && bytes !== Number(size)) throw new Error();
        if (overwrite) await rename(temp, target);
        else await link(temp, target);
      } finally {
        await unlink(temp).catch(() => {});
      }
    }
  } catch (e) {
    if (e instanceof CliError) throw e;
    throw new CliError(
      method === "PUT"
        ? "PUT に失敗しました。LIST で転送先を確認してください。"
        : "GET に失敗しました。ステージとローカルの保存先を確認してください。",
    );
  }
  const queryId = res.headers.get("x-shirokuma-query-id");
  return {
    columns: ["file", "size", "status"],
    rows: [[name, bytes, method === "PUT" ? "UPLOADED" : "DOWNLOADED"]],
    ...(queryId && { queryId }),
    route: "control",
  };
}
