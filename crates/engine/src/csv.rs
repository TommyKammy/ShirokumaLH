//! Small RFC4180-style CSV decoder with quoted-empty awareness.
//!
//! The standard csv crate collapses quoted and unquoted empty fields. Stage
//! readback needs to distinguish NULL from the empty string while keeping the
//! existing unquoted-empty default for legacy COPY input.

#[derive(Clone, Debug)]
pub struct Field {
    pub text: String,
    pub quoted: bool,
}

#[derive(Clone, Debug)]
pub struct CsvOptions {
    pub delimiter: u8,
    pub quote: Option<u8>,
    pub nulls: Vec<String>,
    pub empty_as_null: bool,
    pub trim_space: bool,
    pub skip_header: usize,
    pub parse_header: bool,
}

fn parse_null_list(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim().strip_prefix('(')?.strip_suffix(')')?;
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        if chars.next() != Some('\'') {
            return None;
        }
        let mut value = String::new();
        loop {
            match chars.next() {
                Some('\'') if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                Some('\'') => break,
                Some(c) => value.push(c),
                None => return None,
            }
        }
        out.push(value);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => break,
            Some(',') => {}
            Some(_) => return None,
        }
    }
    Some(out)
}

impl CsvOptions {
    pub fn from_options(
        options: &std::collections::BTreeMap<String, String>,
        default_empty_as_null: bool,
    ) -> Option<Self> {
        let delim = options
            .get("FIELD_DELIMITER")
            .map(String::as_str)
            .unwrap_or(",")
            .as_bytes();
        let [delimiter] = delim else {
            return None;
        };
        let quote_raw = options
            .get("FIELD_OPTIONALLY_ENCLOSED_BY")
            .map(String::as_str)
            .unwrap_or("\"");
        let quote = match quote_raw.as_bytes() {
            b"NONE" => None,
            [q] => Some(*q),
            _ => return None,
        };
        let nulls = match options.get("NULL_IF") {
            Some(list) => parse_null_list(list)?,
            None => vec!["\\N".to_string()],
        };
        let bool_opt = |k: &str, d: &str| match options.get(k).map(String::as_str).unwrap_or(d) {
            "TRUE" => Some(true),
            "FALSE" => Some(false),
            _ => None,
        };
        let empty_as_null = bool_opt(
            "EMPTY_FIELD_AS_NULL",
            if default_empty_as_null {
                "TRUE"
            } else {
                "FALSE"
            },
        )?;
        let trim_space = bool_opt("TRIM_SPACE", "FALSE")?;
        let skip_header = options
            .get("SKIP_HEADER")
            .map(String::as_str)
            .unwrap_or("0")
            .parse()
            .ok()?;
        let parse_header = bool_opt("PARSE_HEADER", "FALSE")?;
        Some(CsvOptions {
            delimiter: *delimiter,
            quote,
            nulls,
            empty_as_null,
            trim_space,
            skip_header,
            parse_header,
        })
    }
}

/// Decode one complete CSV byte buffer. Each record carries an error if it is malformed or not UTF-8.
pub fn parse_records(data: &[u8], options: &CsvOptions) -> Vec<Result<Vec<Field>, ()>> {
    parse_records_inner(data, options, None).unwrap_or_default()
}

#[derive(Clone, Copy, Debug)]
pub struct ParseLimits {
    pub records: usize,
    pub columns: usize,
    pub cells: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum LimitExceeded {
    Records,
    Columns,
    Cells,
}

pub fn parse_records_limited(
    data: &[u8],
    options: &CsvOptions,
    limits: &ParseLimits,
) -> std::result::Result<Vec<Result<Vec<Field>, ()>>, LimitExceeded> {
    parse_records_inner(data, options, Some(limits))
}

fn parse_records_inner(
    data: &[u8],
    options: &CsvOptions,
    limits: Option<&ParseLimits>,
) -> std::result::Result<Vec<Result<Vec<Field>, ()>>, LimitExceeded> {
    let delimiter = options.delimiter;
    let quote = options.quote;
    let mut records = Vec::new();
    let mut i = 0usize;
    let len = data.len();
    let mut cells = 0usize;
    // A UTF-8 BOM is consumed by callers; tolerate leading blank lines.
    while i < len {
        while i < len && (data[i] == b'\r' || data[i] == b'\n') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if let Some(limits) = limits
            && records.len() >= limits.records
        {
            return Err(LimitExceeded::Records);
        }
        let mut fields = Vec::new();
        let mut bad = false;
        loop {
            if let Some(limits) = limits {
                if fields.len() >= limits.columns {
                    return Err(LimitExceeded::Columns);
                }
                if cells >= limits.cells {
                    return Err(LimitExceeded::Cells);
                }
                cells += 1;
            }
            let mut bytes = Vec::new();
            let quoted;
            if i >= len {
                // A trailing delimiter at end of file still denotes one empty field.
                fields.push(Field {
                    text: String::new(),
                    quoted: false,
                });
                break;
            }
            if quote.is_some() && Some(data[i]) == quote {
                quoted = true;
                i += 1;
                let mut closed = false;
                while i < len {
                    if Some(data[i]) == quote {
                        if i + 1 < len && Some(data[i + 1]) == quote {
                            bytes.push(data[i]);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    bytes.push(data[i]);
                    i += 1;
                }
                if !closed {
                    bad = true;
                }
                // Tolerate stray characters after a closing quote until delimiter/newline.
                while i < len && data[i] != delimiter && data[i] != b'\n' && data[i] != b'\r' {
                    bytes.push(data[i]);
                    i += 1;
                }
            } else {
                quoted = false;
                while i < len && data[i] != delimiter && data[i] != b'\n' && data[i] != b'\r' {
                    bytes.push(data[i]);
                    i += 1;
                }
            }
            let text = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => {
                    bad = true;
                    String::new()
                }
            };
            fields.push(Field { text, quoted });
            if i < len && data[i] == delimiter {
                i += 1;
                continue;
            }
            if i < len && data[i] == b'\r' {
                i += 1;
                if i < len && data[i] == b'\n' {
                    i += 1;
                }
            } else if i < len && data[i] == b'\n' {
                i += 1;
            }
            break;
        }
        records.push(if bad { Err(()) } else { Ok(fields) });
    }
    Ok(records)
}
