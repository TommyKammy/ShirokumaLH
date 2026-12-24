//! 手書きパーサの字句解析。
//!
//! トークンは原文の位置（バイト）を持つ。式やSELECTの本体は、位置で原文を切り出してsqlparserに渡す。

use shirokuma_core::error::{Error, ErrorCode, Result};

/// トークンの種類。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 引用符なしの語（キーワードか識別子）。`$` を含んでよい（`SYSTEM$...`）。
    Word(String),
    /// 引用符付きの識別子（引用符を外し、`""` を `"` に戻した値）。
    Quoted(String),
    /// 文字列リテラル（`'...'` または `$$...$$`。エスケープを戻した値）。
    Str(String),
    /// 数値リテラル（原文のまま）。
    Number(String),
    /// 記号（`(` `)` `,` `.` `;` `=` `->` `*` など）。
    Symbol(&'static str),
}

/// トークン。`start..end` は原文のバイト位置。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// 引用符なしの語で、`kw` と大文字・小文字を区別せずに一致するか。
    pub fn is_word(&self, kw: &str) -> bool {
        matches!(&self.kind, Kind::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    pub fn is_symbol(&self, s: &str) -> bool {
        matches!(&self.kind, Kind::Symbol(x) if *x == s)
    }
}

fn syntax(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::SyntaxError, message)
}

const SYMBOLS: &[&str] = &[
    "->", "=>", "::", "<=", ">=", "<>", "!=", "||", "(", ")", ",", ".", ";", "=", "*", "+", "-",
    "/", "%", "<", ">", ":", "@", "~", "[", "]", "{", "}", "?", "|", "&", "^", "!", "$",
];

/// 原文をトークンに分ける。コメント（`--`・`//`・`/* */`）は捨てる。
pub fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if sql[i..].starts_with("--") || sql[i..].starts_with("//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if sql[i..].starts_with("/*") {
            let end = sql[i + 2..]
                .find("*/")
                .ok_or_else(|| syntax("unterminated comment"))?;
            i += 2 + end + 2;
            continue;
        }
        let start = i;
        if sql[i..]
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
            && out
                .first()
                .is_some_and(|t: &Token| t.is_word("PUT") || t.is_word("GET"))
        {
            i += sql[i..]
                .find(|c: char| c.is_whitespace() || c == ';')
                .unwrap_or(sql.len() - i);
            out.push(Token {
                kind: Kind::Str(sql[start..i].into()),
                start,
                end: i,
            });
            continue;
        }
        if c == b'\'' {
            let mut value = String::new();
            i += 1;
            loop {
                let Some(ch) = sql[i..].chars().next() else {
                    return Err(syntax("unterminated string literal"));
                };
                if ch == '\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        value.push('\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if ch == '\\' {
                    let next = sql[i + 1..]
                        .chars()
                        .next()
                        .ok_or_else(|| syntax("unterminated string literal"))?;
                    value.push(match next {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '0' => '\0',
                        other => other,
                    });
                    i += 1 + next.len_utf8();
                    continue;
                }
                value.push(ch);
                i += ch.len_utf8();
            }
            out.push(Token {
                kind: Kind::Str(value),
                start,
                end: i,
            });
            continue;
        }
        if sql[i..].starts_with("$$") {
            let end = sql[i + 2..]
                .find("$$")
                .ok_or_else(|| syntax("unterminated $$ string"))?;
            let value = sql[i + 2..i + 2 + end].to_string();
            i += 2 + end + 2;
            out.push(Token {
                kind: Kind::Str(value),
                start,
                end: i,
            });
            continue;
        }
        if c == b'"' {
            let mut value = String::new();
            i += 1;
            loop {
                let Some(ch) = sql[i..].chars().next() else {
                    return Err(syntax("unterminated quoted identifier"));
                };
                if ch == '"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        value.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                value.push(ch);
                i += ch.len_utf8();
            }
            if value.is_empty() {
                return Err(syntax("empty quoted identifier"));
            }
            out.push(Token {
                kind: Kind::Quoted(value),
                start,
                end: i,
            });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b'.'
                    || bytes[i] == b'e'
                    || bytes[i] == b'E'
                    || ((bytes[i] == b'+' || bytes[i] == b'-')
                        && matches!(bytes[i - 1], b'e' | b'E')))
            {
                i += 1;
            }
            out.push(Token {
                kind: Kind::Number(sql[start..i].to_string()),
                start,
                end: i,
            });
            continue;
        }
        let first_char = sql[i..].chars().next().unwrap_or(' ');
        if c.is_ascii_alphabetic() || c == b'_' || (c >= 0x80 && first_char.is_alphanumeric()) {
            while i < bytes.len() {
                let ch = sql[i..].chars().next().unwrap_or(' ');
                if ch.is_alphanumeric() || ch == '_' || ch == '$' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Token {
                kind: Kind::Word(sql[start..i].to_string()),
                start,
                end: i,
            });
            continue;
        }
        let Some(sym) = SYMBOLS.iter().find(|s| sql[i..].starts_with(**s)) else {
            return Err(syntax(format!(
                "unexpected character '{}'",
                sql[i..].chars().next().unwrap_or(' ')
            )));
        };
        i += sym.len();
        out.push(Token {
            kind: Kind::Symbol(sym),
            start,
            end: i,
        });
    }
    Ok(out)
}
