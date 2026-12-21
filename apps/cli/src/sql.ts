import { CliError } from "./options";

// crates/sql/src/lexer.rs と同じ引用・コメントの境界で分割する。文の解釈や分類はエッジだけで行う。
export function split(text: string, interactive = false) {
  const statements: string[] = [];
  // 先頭が数字のときは数値として区切る。識別子の続きにある $ は引用の始まりではない。
  const token = /(?:[0-9]|\.(?=[0-9]))(?:[0-9.]|[eE][+-]?)*|[\p{Alphabetic}\p{N}_][\p{Alphabetic}\p{N}_$]*/uy;
  let start = 0;
  let content = false;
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
    } else if (text.slice(i, i + 7).toLowerCase() === "file://" && /^\s*(?:PUT|GET)\s/i.test(text.slice(start, i))) {
      while (i < text.length && !/[\s;]/.test(text[i]!)) i++;
    } else if (char === ";") {
      if (content) statements.push(text.slice(start, i).trim());
      start = ++i;
      content = false;
    } else if (text.startsWith("--", i) || text.startsWith("//", i)) {
      const end = text.indexOf("\n", i + 2);
      i = end === -1 ? text.length : end + 1;
    } else if (text.startsWith("/*", i)) {
      delimiter = "*/";
      i += 2;
    } else if (/\s/.test(char)) {
      i++;
    } else {
      content = true;
      if (char === "'" || char === '"') delimiter = char;
      if (text.startsWith("$$", i)) delimiter = "$$";
      token.lastIndex = i;
      i = !delimiter && token.test(text) ? token.lastIndex : i + (delimiter.length || 1);
    }
  }
  if (!interactive) {
    if (delimiter) throw new CliError("閉じていない引用符またはコメントがあります。");
    if (content) statements.push(text.slice(start).trim());
  }
  return { statements, rest: interactive && (content || delimiter) ? text.slice(start) : "" };
}
