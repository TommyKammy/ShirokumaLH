//! Iceberg RESTカタログへ直接送る要求。
//!
//! iceberg-rust 0.11 のRESTクライアントは、要求ごとの `Idempotency-Key` を付けられず、列の改名の操作もない
//! （`UpdateSchemaAction` は追加と削除だけ）。そこで、メタデータだけのコミット（列の改名とテーブルのプロパティ）は
//! このモジュールで組み立てて送る。冪等キーの広告（`/v1/config` の `idempotency-key-lifetime`）もここで読む。

use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::error::{EngineError, ErrorCode, Result};

/// カタログの設定（`GET /v1/config`）。
#[derive(Clone, Debug)]
pub struct CatalogConfig {
    /// 要求のパスに入れる接頭辞（Lakekeeperではウェアハウスの ID）。
    pub prefix: Option<String>,
    /// 冪等キーの有効期間（ISO 8601 の期間。例: `PT30M`）。広告がなければ `None`。
    pub idempotency_key_lifetime: Option<String>,
}

/// コミットの応答。冪等キーの再送で返る応答の種類を採るため、状態コードと本文をそのまま返す。
#[derive(Clone, Debug)]
pub struct CommitResponse {
    pub status: u16,
    pub body: Value,
}

#[derive(Clone, Debug)]
pub struct RawRest {
    http: reqwest::Client,
    base: String,
    config: CatalogConfig,
}

fn encode_segment(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl RawRest {
    /// `token` はカタログの認証のトークン（Bearerで送る）。
    pub async fn connect(uri: &str, warehouse: &str, token: Option<&str>) -> Result<RawRest> {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(t) = token {
            let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {t}"))
                .map_err(|_| EngineError::internal("the catalog token has invalid characters"))?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(|e| EngineError::internal(format!("http client: {e}")))?;
        let base = uri.trim_end_matches('/').to_string();
        let url = format!("{base}/v1/config?warehouse={}", encode_segment(warehouse));
        let resp = http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(EngineError::internal(format!(
                "GET /v1/config failed: {}",
                resp.status()
            )));
        }
        let body: Value = resp.json().await?;
        let pick = |section: &str, key: &str| {
            body.get(section)
                .and_then(|s| s.get(key))
                .and_then(|v| v.as_str())
                .map(String::from)
        };
        let prefix = pick("overrides", "prefix").or_else(|| pick("defaults", "prefix"));
        let base = pick("overrides", "uri")
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or(base);
        let config = CatalogConfig {
            prefix,
            idempotency_key_lifetime: body
                .get("idempotency-key-lifetime")
                .and_then(|v| v.as_str())
                .map(String::from),
        };
        Ok(RawRest { http, base, config })
    }

    pub fn config(&self) -> &CatalogConfig {
        &self.config
    }

    fn table_url(&self, namespace: &str, table: &str) -> String {
        let prefix = self
            .config
            .prefix
            .as_deref()
            .map(|p| format!("/{}", encode_segment(p)))
            .unwrap_or_default();
        format!(
            "{}/v1{prefix}/namespaces/{}/tables/{}",
            self.base,
            encode_segment(namespace),
            encode_segment(table)
        )
    }

    fn namespace_url(&self, namespace: &str) -> String {
        let prefix = self
            .config
            .prefix
            .as_deref()
            .map(|p| format!("/{}", encode_segment(p)))
            .unwrap_or_default();
        format!(
            "{}/v1{prefix}/namespaces/{}",
            self.base,
            encode_segment(namespace)
        )
    }

    /// テーブルの作成（`POST .../namespaces/{ns}/tables`）。本文はIceberg RESTの `CreateTableRequest`。
    /// カタログは列IDとパーティション仕様のIDを振り直してよい（Lakekeeperは振り直す）。
    pub async fn create_table(&self, namespace: &str, body: &Value) -> Result<CommitResponse> {
        let resp = self
            .http
            .post(format!("{}/tables", self.namespace_url(namespace)))
            .json(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        Ok(CommitResponse { status, body })
    }

    /// 書いておいたメタデータファイルを登録する（`POST .../namespaces/{ns}/register`。仕様書 §7.2の1）。
    pub async fn register_table(
        &self,
        namespace: &str,
        name: &str,
        metadata_location: &str,
    ) -> Result<CommitResponse> {
        let resp = self
            .http
            .post(format!("{}/register", self.namespace_url(namespace)))
            .json(&json!({ "name": name, "metadata-location": metadata_location }))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        Ok(CommitResponse { status, body })
    }

    /// カタログからテーブルを外す。ファイルは消させない（`purgeRequested=false`）。共有するファイルの回収は
    /// ShirokumaLHが参照を数えて行う（[`crate::clone`]）。
    pub async fn drop_table_keep_files(&self, namespace: &str, table: &str) -> Result<()> {
        let resp = self
            .http
            .delete(format!(
                "{}?purgeRequested=false",
                self.table_url(namespace, table)
            ))
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        Err(EngineError::internal(format!(
            "drop table failed: {status}: {body}"
        )))
    }

    /// テーブルのメタデータを読む（JSON のまま）。
    pub async fn load_table(&self, namespace: &str, table: &str) -> Result<Value> {
        let resp = self
            .http
            .get(self.table_url(namespace, table))
            .send()
            .await?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        match status {
            s if s.is_success() => Ok(body),
            StatusCode::NOT_FOUND => Err(EngineError::new(
                ErrorCode::ObjectNotFound,
                format!("table {namespace}.{table} does not exist"),
            )),
            s => Err(EngineError::internal(format!(
                "load table failed: {s}: {body}"
            ))),
        }
    }

    pub(crate) async fn commit_tables(&self, changes: Vec<Value>) -> Result<CommitResponse> {
        let prefix = self
            .config
            .prefix
            .as_deref()
            .map(|p| format!("/{}", encode_segment(p)))
            .unwrap_or_default();
        let response = self
            .http
            .post(format!("{}/v1{prefix}/transactions/commit", self.base))
            .json(&json!({"table-changes":changes}))
            .send()
            .await?;
        Ok(CommitResponse {
            status: response.status().as_u16(),
            body: response.json().await.unwrap_or(Value::Null),
        })
    }

    /// テーブルのコミット（`POST .../tables/{table}`）。`idempotency_key` を付けると冪等キーとして送る。
    /// 成否の判断は呼び出し側が行う（状態コードと本文をそのまま返す）。
    pub async fn commit(
        &self,
        namespace: &str,
        table: &str,
        requirements: Value,
        updates: Value,
        idempotency_key: Option<&str>,
    ) -> Result<CommitResponse> {
        let mut req = self
            .http
            .post(self.table_url(namespace, table))
            .json(&json!({ "requirements": requirements, "updates": updates }));
        if let Some(key) = idempotency_key {
            req = req.header("Idempotency-Key", key);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        Ok(CommitResponse { status, body })
    }
}
