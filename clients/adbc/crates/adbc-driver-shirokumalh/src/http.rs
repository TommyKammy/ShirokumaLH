// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use adbc_core::error::{Error, Result, Status};
use arrow_ipc::reader::StreamReader;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

use crate::config::DriverConfig;
use crate::control::{TableData, control_to_table};
use crate::error::{from_http_error, invalid_data};

const ARROW_STREAM: &str = "application/vnd.apache.arrow.stream";
const QUERY_ID_HEADER: &str = "x-shirokuma-query-id";
const NEXT_PAGE_HEADER: &str = "x-shirokuma-next-page";

#[derive(Clone, Debug)]
pub struct QueryReply {
    pub table: TableData,
    pub next_page: Option<String>,
    pub query_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ActiveQuery {
    pub query_id: String,
    pub client_request_id: Option<String>,
    #[allow(dead_code)]
    pub warehouse_id: Option<String>,
}

fn shared_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("shirokuma-adbc")
            .enable_all()
            .build()
            .expect("cannot start ADBC HTTP runtime")
    })
}

pub struct HttpClient {
    client: reqwest::Client,
    config: DriverConfig,
    auth: HeaderValue,
}

fn network_error(error: reqwest::Error) -> Error {
    let status = if error.is_timeout() {
        Status::Timeout
    } else {
        Status::IO
    };
    let message = if error.is_timeout() {
        "network timeout contacting the SQL API".to_owned()
    } else {
        format!("network error contacting the SQL API: {error}")
    };
    Error::with_message_and_status(message, status)
}

fn arrow_error(error: impl std::fmt::Display, query_id: Option<&str>) -> Error {
    let mut message = format!("invalid Arrow IPC response: {error}");
    if let Some(id) = query_id {
        message.push_str(&format!(" (query_id={id})"));
    }
    let mut out = invalid_data(message);
    if let Some(id) = query_id {
        out.details = Some(vec![("query_id".to_owned(), id.as_bytes().to_vec())]);
    }
    out
}

fn parse_arrow(bytes: &[u8], query_id: Option<&str>) -> Result<TableData> {
    if bytes.is_empty() {
        return Err(invalid_data("empty Arrow IPC response"));
    }
    // StreamReader accepts EOF at a batch boundary, but every API page
    // must end with the explicit continuation marker and zero length.
    if !bytes.ends_with(b"\xff\xff\xff\xff\0\0\0\0") {
        return Err(arrow_error(
            "incomplete Arrow IPC stream (missing terminator)",
            query_id,
        ));
    }
    let cursor = Cursor::new(bytes.to_vec());
    let reader = StreamReader::try_new(cursor, None).map_err(|e| arrow_error(e, query_id))?;
    let schema = reader.schema();
    let mut batches = Vec::new();
    for batch in reader {
        let batch = batch.map_err(|e| arrow_error(e, query_id))?;
        if batch.schema() != schema {
            return Err(invalid_data("Arrow IPC batch schema changed"));
        }
        batches.push(batch);
    }
    Ok(TableData { schema, batches })
}

fn looks_like_json(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| b == b'{' || b == b'[')
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl HttpClient {
    pub fn new(config: DriverConfig) -> Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            // Never follow redirects automatically: the bearer token must not
            // be replayed to a different origin.
            .redirect(Policy::none())
            .user_agent(format!("shirokumalh-adbc/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .map_err(|e| {
                Error::with_message_and_status(
                    format!("cannot initialize HTTP client: {e}"),
                    Status::Internal,
                )
            })?;
        let mut auth_value =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", config.token))
                .map_err(|_| invalid_data("token cannot be used as an Authorization header"))?;
        auth_value.set_sensitive(true);
        let _ = shared_runtime();
        Ok(Arc::new(Self {
            client,
            config,
            auth: auth_value,
        }))
    }

    pub fn config(&self) -> &DriverConfig {
        &self.config
    }

    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        shared_runtime().block_on(future)
    }

    fn parse_reply(&self, status: u16, headers: &HeaderMap, body: &[u8]) -> Result<QueryReply> {
        let header_query_id = header_str(headers, QUERY_ID_HEADER);
        if !(200..300).contains(&status) {
            return Err(from_http_error(status, header_query_id.as_deref(), body));
        }
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_json = if content_type.contains("json") {
            true
        } else if content_type.contains("arrow") || content_type.contains("octet-stream") {
            false
        } else {
            looks_like_json(body)
        };
        let table = if is_json {
            control_to_table(body, header_query_id.as_deref())?
        } else {
            parse_arrow(body, header_query_id.as_deref())?
        };
        let next_page = header_str(headers, NEXT_PAGE_HEADER);
        if let Some(link) = &next_page {
            // Validate early so an unexpected origin can never receive the
            // Authorization header when the next page is fetched.
            self.config.resolve_page_link(link)?;
        }
        Ok(QueryReply {
            table,
            next_page,
            query_id: header_query_id,
        })
    }

    pub async fn post_sql_async(
        &self,
        sql: &str,
        page_size: Option<usize>,
        client_request_id: Option<&str>,
    ) -> Result<QueryReply> {
        let url = self.config.endpoint("/v1/sql")?;
        let request_id = match client_request_id {
            Some(id) => id.to_owned(),
            None => Uuid::new_v4().to_string(),
        };
        let mut body = json!({ "sql": sql, "client_request_id": request_id });
        if let Some(size) = page_size {
            body["page_size"] = json!(size);
        }
        let response = self
            .client
            .post(url)
            .header(AUTHORIZATION, self.auth.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, format!("{ARROW_STREAM}, application/json"))
            .json(&body)
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(network_error)?;
        self.parse_reply(status, &headers, &body)
    }

    pub fn post_sql(&self, sql: &str, page_size: Option<usize>) -> Result<QueryReply> {
        self.block_on(self.post_sql_async(sql, page_size, None))
    }

    pub async fn fetch_page_async(&self, link: &str) -> Result<QueryReply> {
        let url = self.config.resolve_page_link(link)?;
        let response = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth.clone())
            .header(ACCEPT, ARROW_STREAM)
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(network_error)?;
        self.parse_reply(status, &headers, &body)
    }

    pub async fn active_queries_async(&self) -> Result<Vec<ActiveQuery>> {
        let url = self.config.endpoint("/v1/queries/active")?;
        let response = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth.clone())
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await.map_err(network_error)?;
        if !(200..300).contains(&status) {
            return Err(from_http_error(
                status,
                header_str(&headers, QUERY_ID_HEADER).as_deref(),
                &body,
            ));
        }
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| invalid_data("active-query response is not valid JSON"))?;
        let Some(queries) = value.get("queries").and_then(Value::as_array) else {
            return Err(invalid_data("active-query response has no queries array"));
        };
        let mut out = Vec::with_capacity(queries.len());
        for query in queries {
            let Some(query_id) = query.get("query_id").and_then(Value::as_str) else {
                return Err(invalid_data("active query has no query_id"));
            };
            if query_id.is_empty() {
                return Err(invalid_data("active query has an empty query_id"));
            }
            let client_request_id = match query.get("client_request_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err(invalid_data(
                        "active query client_request_id is not a string",
                    ));
                }
            };
            out.push(ActiveQuery {
                query_id: query_id.to_owned(),
                client_request_id,
                warehouse_id: query
                    .get("warehouse_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
        Ok(out)
    }

    pub async fn cancel_query_id_async(&self, query_id: &str) -> Result<()> {
        let escaped = query_id.replace('\'', "''");
        let sql = format!("SELECT SYSTEM$CANCEL_QUERY('{escaped}')");
        match self.post_sql_async(&sql, None, None).await {
            Ok(_) => Ok(()),
            Err(error) => {
                // OBJECT_NOT_FOUND means the query already finished between
                // listing active queries and issuing the cancel.
                let not_found = error.status == Status::NotFound
                    || error.details.as_ref().is_some_and(|details| {
                        details
                            .iter()
                            .any(|(key, value)| key == "code" && value == b"OBJECT_NOT_FOUND")
                    });
                if not_found { Ok(()) } else { Err(error) }
            }
        }
    }
}
