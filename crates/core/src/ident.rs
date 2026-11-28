//! 識別子と名前（仕様書 §3.4）。
//!
//! 引用符なしの識別子は大文字に正規化する。引用符付きの識別子は大文字・小文字を区別し、そのまま保持する。
//! `QUOTED_IDENTIFIERS_IGNORE_CASE = TRUE` なら、引用符付きも大文字に正規化する。

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use crate::error::{Error, ErrorCode, Result};

/// 正規化済みの識別子。比較・順序はバイト順。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Ident(String);

fn syntax(message: &str) -> Error {
    Error::new(ErrorCode::SyntaxError, message.to_string())
}

impl Ident {
    /// 引用符なしの識別子。`[A-Za-z_][A-Za-z0-9_$]*` だけを受け付け、大文字に正規化する。
    pub fn unquoted(raw: &str) -> Result<Ident> {
        let mut chars = raw.chars();
        let first = chars.next().ok_or_else(|| syntax("empty identifier"))?;
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(syntax("invalid identifier"));
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
            return Err(syntax("invalid identifier"));
        }
        Ok(Ident(raw.to_ascii_uppercase()))
    }

    /// 引用符付きの識別子の中身（引用符を外し、`""` を `"` に戻した後の文字列）。
    pub fn quoted(raw: &str, ignore_case: bool) -> Result<Ident> {
        if raw.is_empty() {
            return Err(syntax("empty identifier"));
        }
        if ignore_case {
            Ok(Ident(raw.to_uppercase()))
        } else {
            Ok(Ident(raw.to_string()))
        }
    }

    /// SQLに書かれた1つの識別子（引用符付きか、なしか）を解釈する。
    pub fn parse(raw: &str, ignore_case: bool) -> Result<Ident> {
        if let Some(inner) = raw.strip_prefix('"') {
            let inner = inner
                .strip_suffix('"')
                .ok_or_else(|| syntax("unterminated quoted identifier"))?;
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        out.push('"');
                    } else {
                        return Err(syntax("unescaped quote in identifier"));
                    }
                } else {
                    out.push(c);
                }
            }
            Ident::quoted(&out, ignore_case)
        } else {
            Ident::unquoted(raw)
        }
    }

    /// 正規化済みの文字列（例: `ORDERS`、`MixedCase`）。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// SQLに書き戻す形。引用符なしで同じ値に戻るならそのまま、そうでなければ引用符で囲む。
    pub fn to_sql(&self) -> String {
        if self.is_plain() {
            self.0.clone()
        } else {
            let mut s = String::with_capacity(self.0.len() + 2);
            s.push('"');
            for c in self.0.chars() {
                if c == '"' {
                    s.push('"');
                }
                s.push(c);
            }
            s.push('"');
            s
        }
    }

    fn is_plain(&self) -> bool {
        let mut chars = self.0.chars();
        match chars.next() {
            Some(c) if c.is_ascii_uppercase() || c == '_' => {}
            _ => return false,
        }
        chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '$')
    }

    /// 内部用: 正規化済みと分かっている名前（システムロールなど）。
    pub(crate) fn from_normalized(s: &str) -> Ident {
        Ident(s.to_string())
    }
}

impl fmt::Display for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sql())
    }
}

/// 利用者が書いた、まだ解決していない名前（1〜3個の部分）。
///
/// 部分の意味は対象の種類で決まる（仕様書 §3.4）。アカウント直下は `name`、
/// スキーマは `[database.]schema`、スキーマ内のオブジェクトは `[[database.]schema.]name`。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectName {
    parts: Vec<Ident>,
}

impl ObjectName {
    pub fn new(parts: Vec<Ident>) -> Result<ObjectName> {
        if parts.is_empty() || parts.len() > 3 {
            return Err(syntax("a name has one to three parts"));
        }
        Ok(ObjectName { parts })
    }

    pub fn simple(name: Ident) -> ObjectName {
        ObjectName {
            parts: alloc::vec![name],
        }
    }

    /// `db.schema.name` の形の文字列を解釈する（引用符の中の `.` は区切りにしない）。
    pub fn parse(raw: &str, ignore_case: bool) -> Result<ObjectName> {
        let mut parts = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        for c in raw.chars() {
            match c {
                '"' => {
                    in_quotes = !in_quotes;
                    current.push(c);
                }
                '.' if !in_quotes => {
                    parts.push(Ident::parse(&current, ignore_case)?);
                    current.clear();
                }
                _ => current.push(c),
            }
        }
        if in_quotes {
            return Err(syntax("unterminated quoted identifier"));
        }
        parts.push(Ident::parse(&current, ignore_case)?);
        ObjectName::new(parts)
    }

    pub fn parts(&self) -> &[Ident] {
        &self.parts
    }

    /// 最後の部分（オブジェクト自身の名前）。
    pub fn name(&self) -> &Ident {
        &self.parts[self.parts.len() - 1]
    }

    pub fn to_sql(&self) -> String {
        let mut s = String::new();
        for (i, p) in self.parts.iter().enumerate() {
            if i > 0 {
                s.push('.');
            }
            s.push_str(&p.to_sql());
        }
        s
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sql())
    }
}
