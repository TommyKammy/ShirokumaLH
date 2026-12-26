use super::*;
use shirokuma_contracts::command::CopyFile;

fn stage_binding(options: &[(&str, &str)], sources: Vec<StageSource>) -> StageBinding {
    StageBinding {
        name: "__SHIROKUMA_STAGE_0".into(),
        options: options
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        min_columns: 0,
        sources,
    }
}

fn staged_source(size: u64) -> StageSource {
    StageSource {
        file: CopyFile {
            name: "data.csv".into(),
            location: "http://127.0.0.1:1/data.csv".into(),
            etag: "\"etag\"".into(),
            size,
        },
        url: "http://127.0.0.1:1/data.csv".into(),
    }
}

#[tokio::test]
async fn stage_query_rejects_unsupported_options_before_reads() {
    let unsupported = [
        ("RECORD_DELIMITER", ";"),
        ("ESCAPE", "\\"),
        ("ESCAPE_UNENCLOSED_FIELD", "\\"),
        ("MULTI_LINE", "TRUE"),
        ("DATE_FORMAT", "AUTO"),
        ("TIMESTAMP_FORMAT", "AUTO"),
        ("TIME_FORMAT", "AUTO"),
        ("ENCODING", "UTF8"),
        ("REPLACE_INVALID_CHARACTERS", "TRUE"),
        ("UNKNOWN_OPTION", "TRUE"),
    ];
    for (key, value) in unsupported {
        let stage = stage_binding(&[("TYPE", "CSV"), (key, value)], vec![staged_source(1)]);
        let Err(error) = stage_provider(&stage).await else {
            panic!("{key} must be rejected");
        };
        assert_eq!(error.code, ErrorCode::FeatureNotSupported, "{key}");
        assert!(error.message.contains(key), "{key}: {}", error.message);
    }
    let invalid = vec![
        vec![("TYPE", "JSON")],
        vec![("TYPE", "PARQUET")],
        vec![("TYPE", "CSV"), ("SKIP_BLANK_LINES", "FALSE")],
        vec![("TYPE", "CSV"), ("SKIP_BLANK_LINES", "YES")],
        vec![("TYPE", "CSV"), ("SKIP_BYTE_ORDER_MARK", "1")],
        vec![("TYPE", "CSV"), ("ERROR_ON_COLUMN_COUNT_MISMATCH", "TRUE")],
        vec![("TYPE", "CSV"), ("STRIP_OUTER_ARRAY", "TRUE")],
    ];
    for options in invalid {
        let stage = stage_binding(&options, vec![staged_source(1)]);
        let Err(error) = stage_provider(&stage).await else {
            panic!("{options:?} must be rejected");
        };
        assert_eq!(error.code, ErrorCode::FeatureNotSupported, "{options:?}");
    }
}

#[tokio::test]
async fn stage_query_accepts_supported_named_and_inline_options() {
    let cases: Vec<Vec<(&str, &str)>> = vec![
        vec![],
        vec![("TYPE", "CSV")],
        vec![("TYPE", "CSV"), ("COMPRESSION", "AUTO")],
        vec![("TYPE", "CSV"), ("COMPRESSION", "NONE")],
        vec![("TYPE", "CSV"), ("COMPRESSION", "GZIP")],
        vec![
            ("TYPE", "CSV"),
            ("FIELD_DELIMITER", "|"),
            ("FIELD_OPTIONALLY_ENCLOSED_BY", "'"),
            ("NULL_IF", "('NIL','NULL')"),
            ("EMPTY_FIELD_AS_NULL", "TRUE"),
            ("TRIM_SPACE", "TRUE"),
            ("SKIP_HEADER", "1"),
            ("PARSE_HEADER", "FALSE"),
        ],
        vec![
            ("TYPE", "CSV"),
            ("PARSE_HEADER", "TRUE"),
            ("SKIP_BYTE_ORDER_MARK", "TRUE"),
            ("SKIP_BLANK_LINES", "TRUE"),
        ],
        vec![("TYPE", "CSV"), ("SKIP_BYTE_ORDER_MARK", "FALSE")],
    ];
    for options in cases {
        let stage = stage_binding(&options, vec![]);
        assert!(stage_provider(&stage).await.is_ok(), "{options:?}");
    }

    let parsed = stage_csv_options(&BTreeMap::from([
        ("TYPE".to_string(), "CSV".to_string()),
        ("FIELD_DELIMITER".to_string(), "|".to_string()),
        ("FIELD_OPTIONALLY_ENCLOSED_BY".to_string(), "'".to_string()),
        ("NULL_IF".to_string(), "('NIL','NULL')".to_string()),
        ("EMPTY_FIELD_AS_NULL".to_string(), "TRUE".to_string()),
        ("TRIM_SPACE".to_string(), "TRUE".to_string()),
        ("SKIP_HEADER".to_string(), "1".to_string()),
        ("PARSE_HEADER".to_string(), "FALSE".to_string()),
    ]))
    .unwrap();
    assert_eq!(parsed.delimiter, b'|');
    assert_eq!(parsed.quote, Some(b'\''));
    assert_eq!(parsed.nulls, vec!["NIL".to_string(), "NULL".to_string()]);
    assert!(parsed.empty_as_null);
    assert!(parsed.trim_space);
    assert_eq!(parsed.skip_header, 1);
    assert!(!parsed.parse_header);
}

#[tokio::test]
async fn stage_query_preserves_existing_limits() {
    let mut stage = stage_binding(&[("TYPE", "CSV")], vec![]);
    stage.min_columns = STAGE_QUERY_MAX_COLUMNS as u32 + 1;
    let Err(error) = stage_provider(&stage).await else {
        panic!("too many requested columns must be rejected");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);

    let stage = stage_binding(
        &[("TYPE", "CSV")],
        vec![staged_source(STAGE_QUERY_MAX_BYTES + 1)],
    );
    let Err(error) = stage_provider(&stage).await else {
        panic!("oversized declared input must be rejected");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);

    let stage = stage_binding(
        &[("TYPE", "CSV"), ("RECORD_DELIMITER", ";")],
        vec![staged_source(STAGE_QUERY_MAX_BYTES + 1)],
    );
    let Err(error) = stage_provider(&stage).await else {
        panic!("unsupported options must be rejected first");
    };
    assert_eq!(error.code, ErrorCode::FeatureNotSupported);
}

type StageRequests = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

#[derive(Clone)]
struct StageReply {
    status: axum::http::StatusCode,
    require_if_match: Option<String>,
    etag: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

impl StageReply {
    fn ok(body: impl AsRef<[u8]>, etag: &str) -> Self {
        Self {
            status: axum::http::StatusCode::OK,
            require_if_match: Some(etag.to_string()),
            etag: Some(etag.to_string()),
            location: None,
            body: body.as_ref().to_vec(),
        }
    }

    fn redirect(location: &str) -> Self {
        Self {
            status: axum::http::StatusCode::FOUND,
            require_if_match: None,
            etag: None,
            location: Some(location.to_string()),
            body: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct StageServerState {
    replies: Arc<HashMap<String, StageReply>>,
    requests: StageRequests,
}

async fn stage_reply_handler(
    axum::extract::State(state): axum::extract::State<StageServerState>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = request.uri().path().to_string();
    let if_match = request
        .headers()
        .get("if-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state
        .requests
        .lock()
        .unwrap()
        .push((path.clone(), if_match.clone()));
    let Some(reply) = state.replies.get(&path) else {
        return (axum::http::StatusCode::NOT_FOUND, "missing").into_response();
    };
    if let Some(expected) = &reply.require_if_match
        && if_match.as_deref() != Some(expected.as_str())
    {
        return (
            axum::http::StatusCode::PRECONDITION_FAILED,
            "if-match mismatch",
        )
            .into_response();
    }
    let mut response = axum::response::Response::builder().status(reply.status);
    if let Some(etag) = &reply.etag {
        response = response.header("etag", etag);
    }
    if let Some(location) = &reply.location {
        response = response.header("location", location);
    }
    response
        .body(axum::body::Body::from(reply.body.clone()))
        .unwrap()
}

async fn spawn_stage_server(
    replies: impl IntoIterator<Item = (&'static str, StageReply)>,
) -> (String, StageRequests) {
    let replies: HashMap<String, StageReply> = replies
        .into_iter()
        .map(|(path, reply)| (path.to_string(), reply))
        .collect();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let state = StageServerState {
        replies: Arc::new(replies),
        requests: Arc::clone(&requests),
    };
    let app = axum::Router::new()
        .fallback(stage_reply_handler)
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), requests)
}

fn stage_source(url: &str, etag: &str, size: u64) -> StageSource {
    StageSource {
        file: CopyFile {
            name: "data.csv".into(),
            location: url.to_string(),
            etag: etag.to_string(),
            size,
        },
        url: url.to_string(),
    }
}

fn stage_csv_lines(lines: usize, columns: usize) -> Vec<u8> {
    let line = if columns == 1 {
        "x\n".to_string()
    } else {
        format!("{}\n", vec![""; columns].join(","))
    };
    line.repeat(lines).into_bytes()
}

async fn stage_arrow_rows(
    provider: &Arc<dyn datafusion::catalog::TableProvider>,
) -> Vec<Vec<Option<String>>> {
    use datafusion::arrow::array::{Array, StringArray};
    let table = provider
        .as_ref()
        .downcast_ref::<datafusion::datasource::MemTable>()
        .expect("stage provider must be a MemTable");
    let partition = table.batches[0].read().await;
    let batch = &partition[0];
    (0..batch.num_rows())
        .map(|row| {
            (0..batch.num_columns())
                .map(|col| {
                    let array = batch
                        .column(col)
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .expect("stage column must be Utf8");
                    if array.is_null(row) {
                        None
                    } else {
                        Some(array.value(row).to_string())
                    }
                })
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn stage_query_reads_multiple_csv_files_with_file_scoped_csv_features() {
    let one = [&[0xEF, 0xBB, 0xBF][..], b"\"NIL\",NIL\n\"\",\n"].concat();
    let two = [&[0xEF, 0xBB, 0xBF][..], b"a,\"x,y\",\"a\"\"b\",NULL\n"].concat();
    let (base, _requests) = spawn_stage_server([
        ("/one.csv", StageReply::ok(one.as_slice(), "\"one\"")),
        ("/two.csv", StageReply::ok(two.as_slice(), "\"two\"")),
    ])
    .await;
    let stage = stage_binding(
        &[
            ("TYPE", "CSV"),
            ("NULL_IF", "('NIL','NULL')"),
            ("SKIP_BYTE_ORDER_MARK", "TRUE"),
        ],
        vec![
            stage_source(&format!("{base}/one.csv"), "\"one\"", one.len() as u64),
            stage_source(&format!("{base}/two.csv"), "\"two\"", two.len() as u64),
        ],
    );
    let provider = stage_provider(&stage).await.unwrap();
    let schema = datafusion::catalog::TableProvider::schema(provider.as_ref());
    let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
    assert_eq!(names, vec!["$1", "$2", "$3", "$4"]);
    assert!(
        schema
            .fields()
            .iter()
            .all(|field| field.data_type() == &DataType::Utf8 && field.is_nullable())
    );
    assert_eq!(
        stage_arrow_rows(&provider).await,
        vec![
            vec![Some("NIL".to_string()), None, None, None],
            vec![Some(String::new()), None, None, None],
            vec![
                Some("a".to_string()),
                Some("x,y".to_string()),
                Some("a\"b".to_string()),
                None,
            ],
        ]
    );
}

#[tokio::test]
async fn stage_query_applies_headers_per_file() {
    let one = b"h1,h2\nv1,v2\n";
    let two = b"h1,h2,h3\nw1,w2,w3\n";
    let (base, _requests) = spawn_stage_server([
        ("/h1.csv", StageReply::ok(one, "\"h1\"")),
        ("/h2.csv", StageReply::ok(two, "\"h2\"")),
    ])
    .await;
    for header_option in [("SKIP_HEADER", "1"), ("PARSE_HEADER", "TRUE")] {
        let stage = stage_binding(
            &[
                ("TYPE", "CSV"),
                ("SKIP_BYTE_ORDER_MARK", "TRUE"),
                header_option,
            ],
            vec![
                stage_source(&format!("{base}/h1.csv"), "\"h1\"", one.len() as u64),
                stage_source(&format!("{base}/h2.csv"), "\"h2\"", two.len() as u64),
            ],
        );
        let provider = stage_provider(&stage).await.unwrap();
        assert_eq!(
            stage_arrow_rows(&provider).await,
            vec![
                vec![Some("v1".to_string()), Some("v2".to_string()), None],
                vec![
                    Some("w1".to_string()),
                    Some("w2".to_string()),
                    Some("w3".to_string()),
                ],
            ]
        );
    }
}

#[tokio::test]
async fn stage_query_enforces_http_if_match_etag_size_and_redirect_policy() {
    let good = b"a,b\nc,d\n";
    let (base, requests) = spawn_stage_server([
        ("/ok.csv", StageReply::ok(good, "\"ok\"")),
        (
            "/etag.csv",
            StageReply {
                status: axum::http::StatusCode::OK,
                require_if_match: Some("\"declared\"".into()),
                etag: Some("\"other\"".into()),
                location: None,
                body: b"a\n".to_vec(),
            },
        ),
        ("/short.csv", StageReply::ok(b"a\n", "\"short\"")),
        ("/long.csv", StageReply::ok(b"abcd\n", "\"long\"")),
        (
            "/precondition.csv",
            StageReply {
                status: axum::http::StatusCode::OK,
                require_if_match: Some("\"server\"".into()),
                etag: Some("\"server\"".into()),
                location: None,
                body: b"a\n".to_vec(),
            },
        ),
        (
            "/redirect.csv",
            StageReply::redirect("/redirect-target.csv"),
        ),
        (
            "/redirect-target.csv",
            StageReply::ok(b"ok", "\"redirect\""),
        ),
    ])
    .await;
    let ok_stage = stage_binding(
        &[("TYPE", "CSV")],
        vec![stage_source(
            &format!("{base}/ok.csv"),
            "\"ok\"",
            good.len() as u64,
        )],
    );
    let provider = stage_provider(&ok_stage).await.unwrap();
    assert_eq!(
        stage_arrow_rows(&provider).await,
        vec![
            vec![Some("a".to_string()), Some("b".to_string())],
            vec![Some("c".to_string()), Some("d".to_string())],
        ]
    );
    {
        let requests = requests.lock().unwrap();
        let (_, if_match) = requests
            .iter()
            .find(|(path, _)| path == "/ok.csv")
            .expect("If-Match request was sent");
        assert_eq!(if_match.as_deref(), Some("\"ok\""));
    }
    let changed = [
        ("/etag.csv", "\"declared\"", 2u64),
        ("/short.csv", "\"short\"", 3),
        ("/long.csv", "\"long\"", 3),
        ("/precondition.csv", "\"client\"", 2),
        ("/redirect.csv", "\"redirect\"", 2),
    ];
    for (path, etag, size) in changed {
        let stage = stage_binding(
            &[("TYPE", "CSV")],
            vec![stage_source(&format!("{base}{path}"), etag, size)],
        );
        let Err(error) = stage_provider(&stage).await else {
            panic!("{path} must be rejected");
        };
        assert_eq!(error.code, ErrorCode::CatalogVersionChanged, "{path}");
        assert_eq!(
            error.message, "Stage input changed before it was read.",
            "{path}"
        );
    }
    {
        let requests = requests.lock().unwrap();
        assert!(
            !requests
                .iter()
                .any(|(path, _)| path == "/redirect-target.csv"),
            "HTTP redirects must not be followed"
        );
        let (_, if_match) = requests
            .iter()
            .find(|(path, _)| path == "/precondition.csv")
            .expect("precondition request was sent");
        assert_eq!(if_match.as_deref(), Some("\"client\""));
    }
}

#[tokio::test]
async fn stage_query_rejects_declared_bytes_before_fetch() {
    let body = b"a\n";
    let (base, requests) =
        spawn_stage_server([("/data.csv", StageReply::ok(body, "\"data\""))]).await;
    let half = STAGE_QUERY_MAX_BYTES / 2 + 1;
    let stage = stage_binding(
        &[("TYPE", "CSV")],
        vec![
            stage_source(&format!("{base}/data.csv"), "\"data\"", half),
            stage_source(&format!("{base}/data.csv"), "\"data\"", half),
        ],
    );
    let Err(error) = stage_provider(&stage).await else {
        panic!("declared total over the byte limit must be rejected");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("(total bytes)"), "{}", error.message);
    assert!(requests.lock().unwrap().is_empty());

    // The first source fits by itself; this reaches checked_add overflow,
    // unlike the additive limit rejection above.
    let stage = stage_binding(
        &[("TYPE", "CSV")],
        vec![
            stage_source(&format!("{base}/data.csv"), "\"data\"", 1),
            stage_source(&format!("{base}/data.csv"), "\"data\"", u64::MAX),
        ],
    );
    let Err(error) = stage_provider(&stage).await else {
        panic!("overflowing declared total must be rejected");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("(total bytes)"), "{}", error.message);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stage_query_enforces_row_and_cell_totals_across_files() {
    let rows1 = stage_csv_lines(STAGE_QUERY_MAX_ROWS / 2 + 1, 1);
    let rows2 = stage_csv_lines(STAGE_QUERY_MAX_ROWS / 2, 1);
    let cells1 = stage_csv_lines(501, STAGE_QUERY_MAX_COLUMNS);
    let cells2 = stage_csv_lines(476, STAGE_QUERY_MAX_COLUMNS);
    let (base, requests) = spawn_stage_server([
        ("/rows1.csv", StageReply::ok(rows1.as_slice(), "\"rows1\"")),
        ("/rows2.csv", StageReply::ok(rows2.as_slice(), "\"rows2\"")),
        (
            "/cells1.csv",
            StageReply::ok(cells1.as_slice(), "\"cells1\""),
        ),
        (
            "/cells2.csv",
            StageReply::ok(cells2.as_slice(), "\"cells2\""),
        ),
    ])
    .await;
    let row_stage = stage_binding(
        &[("TYPE", "CSV"), ("SKIP_HEADER", "1")],
        vec![
            stage_source(
                &format!("{base}/rows1.csv"),
                "\"rows1\"",
                rows1.len() as u64,
            ),
            stage_source(
                &format!("{base}/rows2.csv"),
                "\"rows2\"",
                rows2.len() as u64,
            ),
        ],
    );
    let Err(error) = stage_provider(&row_stage).await else {
        panic!("total rows including skipped rows must be bounded");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("(rows)"), "{}", error.message);

    let cell_stage = stage_binding(
        &[("TYPE", "CSV"), ("SKIP_HEADER", "1")],
        vec![
            stage_source(
                &format!("{base}/cells1.csv"),
                "\"cells1\"",
                cells1.len() as u64,
            ),
            stage_source(
                &format!("{base}/cells2.csv"),
                "\"cells2\"",
                cells2.len() as u64,
            ),
        ],
    );
    let Err(error) = stage_provider(&cell_stage).await else {
        panic!("total cells including skipped rows must be bounded");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("(cells)"), "{}", error.message);
    let requested: Vec<String> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    assert_eq!(
        requested,
        vec!["/rows1.csv", "/rows2.csv", "/cells1.csv", "/cells2.csv"]
    );
}

#[tokio::test]
async fn stage_query_enforces_post_rectangularization_cell_limit() {
    let rows = STAGE_QUERY_MAX_CELLS / STAGE_QUERY_MAX_COLUMNS + 1;
    let body = stage_csv_lines(rows, 1);
    let (base, _requests) =
        spawn_stage_server([("/rect.csv", StageReply::ok(body.as_slice(), "\"rect\""))]).await;
    let mut stage = stage_binding(
        &[("TYPE", "CSV")],
        vec![stage_source(
            &format!("{base}/rect.csv"),
            "\"rect\"",
            body.len() as u64,
        )],
    );
    stage.min_columns = STAGE_QUERY_MAX_COLUMNS as u32;
    let Err(error) = stage_provider(&stage).await else {
        panic!("post-rectangularization cells must be bounded");
    };
    assert_eq!(error.code, ErrorCode::ResourceLimitExceeded);
    assert!(error.message.contains("(cells)"), "{}", error.message);
}

#[tokio::test]
async fn stage_query_reads_gzip_csv_with_auto_and_explicit_compression() {
    use std::io::Write;
    let plain = b"id,value\n1,alpha\n2,beta\n";
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(plain).unwrap();
    let compressed = encoder.finish().unwrap();
    for compression in ["AUTO", "GZIP"] {
        let (base, _requests) = spawn_stage_server([(
            "/data.csv.gz",
            StageReply::ok(compressed.as_slice(), "\"gz\""),
        )])
        .await;
        let stage = stage_binding(
            &[
                ("TYPE", "CSV"),
                ("COMPRESSION", compression),
                ("SKIP_HEADER", "1"),
            ],
            vec![stage_source(
                &format!("{base}/data.csv.gz"),
                "\"gz\"",
                compressed.len() as u64,
            )],
        );
        let provider = stage_provider(&stage).await.unwrap();
        assert_eq!(
            stage_arrow_rows(&provider).await,
            vec![
                vec![Some("1".to_string()), Some("alpha".to_string())],
                vec![Some("2".to_string()), Some("beta".to_string())],
            ],
            "{compression}"
        );
    }
}
