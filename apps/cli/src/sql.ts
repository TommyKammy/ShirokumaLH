import { CliError } from "./options";

// crates/sql/src/lexer.rs と同じ引用・コメントの境界で分割する。文の解釈や分類はエッジだけで行う。
export function split(text: string, interactive = false) {
  const statements: string[] = [];
  // 先頭が数字のときは数値として区切る。識別子の続きにある $ は引用の始まりではない。
  const token = /(?:[0-9]|\.(?=[0-9]))(?:[0-9.]|[eE][+-]?)*|[\p{Alphabetic}\p{N}_][\p{Alphabetic}\p{N}_$]*/uy;
  let start = 0;
  let firstToken = "";
  let delimiter = "";
  let i = 0;
  while (i < text.length) {
    const char = text[i]!;
    if (delimiter) {
      if (text.startsWith(delimiter, i)) {
        i += delimiter.length;
        if ((delimiter === "'" || delimiter === '"') && text[i] === delimiter) i++;
        else delimiter = "";
      } else i += delimiter === "'" && char === "\\" ? 2 : 1;
    } else if ((firstToken === "PUT" || firstToken === "GET") && text.slice(i, i + 7).toLowerCase() === "file://") {
      while (i < text.length && !/[\s;]/.test(text[i]!)) i++;
    } else if (char === ";") {
      if (firstToken) statements.push(text.slice(start, i).trim());
      start = ++i;
      firstToken = "";
    } else if (text.startsWith("--", i) || text.startsWith("//", i)) {
      const end = text.indexOf("\n", i + 2);
      i = end === -1 ? text.length : end + 1;
    } else if (text.startsWith("/*", i)) {
      delimiter = "*/";
      i += 2;
    } else if (/\s/.test(char)) {
      i++;
    } else {
      if (char === "'" || char === '"') delimiter = char;
      if (text.startsWith("$$", i)) delimiter = "$$";
      token.lastIndex = i;
      const end = !delimiter && token.test(text) ? token.lastIndex : i + (delimiter.length || 1);
      // Like the server lexer, ignore leading comments when identifying PUT/GET.
      firstToken ||= text.slice(i, end).toUpperCase();
      i = end;
    }
  }
  if (!interactive) {
    if (delimiter) throw new CliError("閉じていない引用符またはコメントがあります。");
    if (firstToken) statements.push(text.slice(start).trim());
  }
  return { statements, rest: interactive && (firstToken || delimiter) ? text.slice(start) : "" };
}
