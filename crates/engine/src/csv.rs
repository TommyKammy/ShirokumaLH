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

/// Decode a CSV stream incrementally with bounded per-record state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    RecordStart,
    FieldStart,
    Unquoted,
    Quoted,
    QuotePending,
    PostQuote,
}

pub enum ParseError<E> {
    Limit(LimitExceeded),
    Callback(E),
}

pub struct CsvParser<'a> {
    options: &'a CsvOptions,
    limits: Option<ParseLimits>,
    state: State,
    fields: Vec<Field>,
    field: Vec<u8>,
    bad: bool,
    cells: usize,
    records: usize,
}

impl<'a> CsvParser<'a> {
    pub fn new(options: &'a CsvOptions, limits: Option<ParseLimits>) -> Self {
        Self {
            options,
            limits,
            state: State::RecordStart,
            fields: Vec::new(),
            field: Vec::new(),
            bad: false,
            cells: 0,
            records: 0,
        }
    }

    pub fn feed<E>(
        &mut self,
        bytes: &[u8],
        on_record: &mut impl FnMut(Result<Vec<Field>, ()>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), ParseError<E>> {
        for &byte in bytes {
            self.push(byte, on_record)?;
        }
        Ok(())
    }

    pub fn finish<E>(
        &mut self,
        on_record: &mut impl FnMut(Result<Vec<Field>, ()>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), ParseError<E>> {
        match self.state {
            State::RecordStart => Ok(()),
            State::FieldStart | State::Unquoted => {
                self.finish_field(false);
                self.emit(on_record)
            }
            State::Quoted => {
                self.bad = true;
                self.finish_field(true);
                self.emit(on_record)
            }
            State::QuotePending | State::PostQuote => {
                self.finish_field(true);
                self.emit(on_record)
            }
        }
    }

    fn push<E>(
        &mut self,
        byte: u8,
        on_record: &mut impl FnMut(Result<Vec<Field>, ()>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), ParseError<E>> {
        if self.state == State::RecordStart {
            if byte == b'\r' || byte == b'\n' {
                return Ok(());
            }
            self.begin_record().map_err(ParseError::Limit)?;
        }
        let delimiter = self.options.delimiter;
        let quote = self.options.quote;
        match self.state {
            State::RecordStart => unreachable!(),
            State::FieldStart => {
                if quote == Some(byte) {
                    self.state = State::Quoted;
                } else if byte == delimiter {
                    self.finish_field(false);
                    self.begin_field().map_err(ParseError::Limit)?;
                } else if byte == b'\r' || byte == b'\n' {
                    self.finish_field(false);
                    self.emit(on_record)?;
                } else {
                    self.state = State::Unquoted;
                    self.field.push(byte);
                }
            }
            State::Unquoted => {
                if byte == delimiter {
                    self.finish_field(false);
                    self.begin_field().map_err(ParseError::Limit)?;
                    self.state = State::FieldStart;
                } else if byte == b'\r' || byte == b'\n' {
                    self.finish_field(false);
                    self.emit(on_record)?;
                } else {
                    self.field.push(byte);
                }
            }
            State::Quoted => {
                if quote == Some(byte) {
                    self.state = State::QuotePending;
                } else {
                    self.field.push(byte);
                }
            }
            State::QuotePending => {
                if quote == Some(byte) {
                    self.field.push(byte);
                    self.state = State::Quoted;
                } else if byte == delimiter {
                    self.finish_field(true);
                    self.begin_field().map_err(ParseError::Limit)?;
                    self.state = State::FieldStart;
                } else if byte == b'\r' || byte == b'\n' {
                    self.finish_field(true);
                    self.emit(on_record)?;
                } else {
                    self.field.push(byte);
                    self.state = State::PostQuote;
                }
            }
            State::PostQuote => {
                if byte == delimiter {
                    self.finish_field(true);
                    self.begin_field().map_err(ParseError::Limit)?;
                    self.state = State::FieldStart;
                } else if byte == b'\r' || byte == b'\n' {
                    self.finish_field(true);
                    self.emit(on_record)?;
                } else {
                    self.field.push(byte);
                }
            }
        }
        Ok(())
    }

    fn begin_record(&mut self) -> std::result::Result<(), LimitExceeded> {
        if let Some(limits) = self.limits
            && self.records >= limits.records
        {
            return Err(LimitExceeded::Records);
        }
        self.records += 1;
        self.fields.clear();
        self.field.clear();
        self.bad = false;
        self.begin_field()?;
        self.state = State::FieldStart;
        Ok(())
    }

    fn begin_field(&mut self) -> std::result::Result<(), LimitExceeded> {
        if let Some(limits) = self.limits {
            if self.fields.len() >= limits.columns {
                return Err(LimitExceeded::Columns);
            }
            if self.cells >= limits.cells {
                return Err(LimitExceeded::Cells);
            }
            self.cells += 1;
        }
        Ok(())
    }

    fn finish_field(&mut self, quoted: bool) {
        let bytes = std::mem::take(&mut self.field);
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                self.bad = true;
                String::new()
            }
        };
        self.fields.push(Field { text, quoted });
    }

    fn emit<E>(
        &mut self,
        on_record: &mut impl FnMut(Result<Vec<Field>, ()>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), ParseError<E>> {
        let fields = std::mem::take(&mut self.fields);
        let bad = std::mem::replace(&mut self.bad, false);
        self.state = State::RecordStart;
        let record = if bad { Err(()) } else { Ok(fields) };
        on_record(record).map_err(ParseError::Callback)
    }
}

/// Decode one complete CSV byte buffer. Each record carries an error if it is malformed or not UTF-8.
#[cfg(test)]
pub fn parse_records(data: &[u8], options: &CsvOptions) -> Vec<Result<Vec<Field>, ()>> {
    parse_records_inner(data, options, None).unwrap_or_default()
}

#[derive(Clone, Copy, Debug)]
pub struct ParseLimits {
    pub records: usize,
    pub columns: usize,
    pub cells: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    let mut records = Vec::new();
    let mut parser = CsvParser::new(options, limits.copied());
    let mut on_record = |record| -> std::result::Result<(), std::convert::Infallible> {
        records.push(record);
        Ok(())
    };
    parser.feed(data, &mut on_record).map_err(slice_error)?;
    parser.finish(&mut on_record).map_err(slice_error)?;
    Ok(records)
}

fn slice_error(error: ParseError<std::convert::Infallible>) -> LimitExceeded {
    match error {
        ParseError::Limit(limit) => limit,
        ParseError::Callback(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_options() -> CsvOptions {
        CsvOptions {
            delimiter: b',',
            quote: Some(b'"'),
            nulls: vec!["\\N".into()],
            empty_as_null: false,
            trim_space: false,
            skip_header: 0,
            parse_header: false,
        }
    }

    fn shape(records: Vec<Result<Vec<Field>, ()>>) -> Vec<Result<Vec<(String, bool)>, ()>> {
        records
            .into_iter()
            .map(|record| {
                record.map(|fields| {
                    fields
                        .into_iter()
                        .map(|field| (field.text, field.quoted))
                        .collect()
                })
            })
            .collect()
    }

    fn parse_chunks(
        input: &[u8],
        options: &CsvOptions,
        chunk: usize,
    ) -> Vec<Result<Vec<Field>, ()>> {
        let mut parser = CsvParser::new(options, None);
        let mut out = Vec::new();
        let mut on_record = |record| -> std::result::Result<(), ()> {
            out.push(record);
            Ok(())
        };
        for bytes in input.chunks(chunk) {
            assert!(parser.feed(bytes, &mut on_record).is_ok());
        }
        assert!(parser.finish(&mut on_record).is_ok());
        out
    }

    #[test]
    fn parse_records_matches_incremental_chunks_at_every_boundary() {
        let options = default_options();
        let input = b"\r\n\r\nid,name,note\r\n1,\"\",\"a\"\"b\"\r\n2,,\"line1\r\nline2\"\r\n3,\"caf\xc3\xa9\",\"x\"y\r\n4,ok,\xff\r\n5,\"unterminated";
        let expected = shape(parse_records(input, &options));
        assert_eq!(expected.len(), 6);
        let first = expected[1].as_ref().unwrap();
        assert_eq!(
            first,
            &vec![
                ("1".to_string(), false),
                (String::new(), true),
                ("a\"b".to_string(), true),
            ]
        );
        let second = expected[2].as_ref().unwrap();
        assert_eq!(
            second,
            &vec![
                ("2".to_string(), false),
                (String::new(), false),
                ("line1\r\nline2".to_string(), true),
            ]
        );
        let third = expected[3].as_ref().unwrap();
        assert_eq!(
            third,
            &vec![
                ("3".to_string(), false),
                ("café".to_string(), true),
                ("xy".to_string(), true),
            ]
        );
        assert!(expected[4].is_err());
        assert!(expected[5].is_err());
        for chunk in 1..=input.len() {
            assert_eq!(
                shape(parse_chunks(input, &options, chunk)),
                expected,
                "chunk size {chunk}"
            );
        }
    }

    #[test]
    fn parse_records_preserves_edge_cases() {
        let options = default_options();
        let parse = |input: &[u8]| shape(parse_records(input, &options));
        assert_eq!(
            parse(b"a,"),
            vec![Ok(vec![("a".to_string(), false), (String::new(), false)])]
        );
        assert_eq!(
            parse(b","),
            vec![Ok(vec![(String::new(), false), (String::new(), false)])]
        );
        assert_eq!(
            parse(b"\"\","),
            vec![Ok(vec![(String::new(), true), (String::new(), false)])]
        );
        assert_eq!(
            parse(b"\"a\"\"b\"\r\n"),
            vec![Ok(vec![("a\"b".to_string(), true)])]
        );
        assert_eq!(parse(b"\"a\"b\n"), vec![Ok(vec![("ab".to_string(), true)])]);
        assert_eq!(
            parse(b"\"a\nb\""),
            vec![Ok(vec![("a\nb".to_string(), true)])]
        );
        assert_eq!(parse(b"\"a"), vec![Err(())]);
        assert_eq!(parse(b"a,\xff\n"), vec![Err(())]);
        assert!(parse(b"\r\n\n").is_empty());

        let unquoted = CsvOptions {
            quote: None,
            ..default_options()
        };
        assert_eq!(
            shape(parse_records(b"\"a,b\"\n", &unquoted)),
            vec![Ok(vec![
                ("\"a".to_string(), false),
                ("b\"".to_string(), false),
            ])]
        );
    }

    #[test]
    fn parse_records_limited_enforces_records_columns_and_cells() {
        let options = default_options();
        let data = b"a,b\nc,d\n";
        let ok = parse_records_limited(
            data,
            &options,
            &ParseLimits {
                records: 2,
                columns: 2,
                cells: 4,
            },
        )
        .unwrap();
        assert_eq!(ok.len(), 2);
        let failures = [
            (
                &b"a,b\nc,d\n"[..],
                ParseLimits {
                    records: 1,
                    columns: 2,
                    cells: 4,
                },
                LimitExceeded::Records,
            ),
            (
                &b"a,b\nc,d\n"[..],
                ParseLimits {
                    records: 2,
                    columns: 1,
                    cells: 4,
                },
                LimitExceeded::Columns,
            ),
            (
                &b"a,b\nc,d\n"[..],
                ParseLimits {
                    records: 2,
                    columns: 2,
                    cells: 3,
                },
                LimitExceeded::Cells,
            ),
            (
                &b"a,"[..],
                ParseLimits {
                    records: 1,
                    columns: 1,
                    cells: 3,
                },
                LimitExceeded::Columns,
            ),
        ];
        for (input, limits, expected) in failures {
            let result = parse_records_limited(input, &options, &limits);
            assert_eq!(result.err(), Some(expected));
        }
        assert!(
            parse_records_limited(
                b"\r\n\n",
                &options,
                &ParseLimits {
                    records: 0,
                    columns: 0,
                    cells: 0,
                },
            )
            .unwrap()
            .is_empty()
        );
    }
}
