//! カタログ（Iceberg REST）との間に置く代理（段階0の計画05bの試験）。
//!
//! 冪等キー（`Idempotency-Key`）の付いた要求ごとに、決めておいた扱いを1回ずつ当てる。
//!
//! - `Action::Hold`: 要求を止めておき、`HoldHandle::release` の後にカタログへ送る（元の要求の遅延）。
//! - `Action::DropResponse`: カタログへ送り、応答を落として 502 を返す（応答の喪失）。
//! - `Action::Respond`: カタログへ送らずに、決めた応答を返す（再送の403・409など）。
//! - `Action::HoldThenRespond`: 止めておき、放した後にカタログへ送らずに決めた応答を返す（競合に負けた元の要求）。
//! - `Action::ForwardThenHold`: カタログへ送ってコミットさせ、応答を止めておく（応答の遅い再送）。
//!
//! 扱いを決めていない要求は、そのまま送る。`/v1/config` の `overrides.uri` は代理のURIに書き換える
//! （書き換えないと、エンジンはカタログへ直接つなぐ）。

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use serde_json::Value;
use tokio::sync::{Notify, oneshot};

pub enum Action {
    Hold(Held),
    DropResponse,
    Respond(u16, Value),
    HoldThenRespond(Held, u16, Value),
    ForwardThenHold(Held),
}

/// 止めた要求。[`Held::arrived`] で代理に着いたのを待ち、`HoldHandle::release` で送らせる。
pub struct Held {
    arrived: Arc<Notify>,
    release: Option<oneshot::Receiver<()>>,
}

/// 止めた要求の操作の口（試験の側が持つ）。
pub struct HoldHandle {
    arrived: Arc<Notify>,
    release: Option<oneshot::Sender<()>>,
}

impl HoldHandle {
    pub async fn arrived(&self) {
        self.arrived.notified().await;
    }

    pub fn release(&mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
    }
}

pub fn hold() -> (Action, HoldHandle) {
    let arrived = Arc::new(Notify::new());
    let (tx, rx) = oneshot::channel();
    (
        Action::Hold(Held {
            arrived: Arc::clone(&arrived),
            release: Some(rx),
        }),
        HoldHandle {
            arrived,
            release: Some(tx),
        },
    )
}

pub fn hold_then_respond(status: u16, body: Value) -> (Action, HoldHandle) {
    let (Action::Hold(held), handle) = hold() else {
        unreachable!()
    };
    (Action::HoldThenRespond(held, status, body), handle)
}

pub fn forward_then_hold() -> (Action, HoldHandle) {
    let (Action::Hold(held), handle) = hold() else {
        unreachable!()
    };
    (Action::ForwardThenHold(held), handle)
}

/// 代理が見た、冪等キーの付いた要求。
#[derive(Clone, Debug)]
pub struct Seen {
    pub key: String,
    /// クライアントに返した状態コード。
    pub status: u16,
    /// カタログが返した状態コード（送らなかったら `None`）。
    pub upstream_status: Option<u16>,
    pub error_type: Option<String>,
}

struct Shared {
    http: reqwest::Client,
    /// カタログの起点（`http://host:port`）。
    upstream_origin: String,
    proxy_catalog_uri: String,
    rules: Mutex<Vec<(String, Action)>>,
    seen: Mutex<Vec<Seen>>,
}

pub struct CatalogProxy {
    /// エンジンに渡すカタログのURI。
    pub uri: String,
    shared: Arc<Shared>,
}

fn error_type(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(body)
        .ok()?
        .get("error")?
        .get("type")?
        .as_str()
        .map(String::from)
}

impl CatalogProxy {
    /// `catalog_uri`（例: `http://localhost:8181/catalog`）の前に代理を立てる。
    pub async fn start(catalog_uri: &str) -> CatalogProxy {
        let parsed = reqwest::Url::parse(catalog_uri).unwrap();
        let origin = format!(
            "{}://{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap(),
            parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let uri = format!("http://{addr}{}", parsed.path().trim_end_matches('/'));
        let shared = Arc::new(Shared {
            http: reqwest::Client::new(),
            upstream_origin: origin,
            proxy_catalog_uri: uri.clone(),
            rules: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
        });
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&shared));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        CatalogProxy { uri, shared }
    }

    /// 冪等キー `key` の付いた次の要求に `action` を当てる（決めた順に1回ずつ）。
    pub fn on_key(&self, key: &str, action: Action) {
        self.shared
            .rules
            .lock()
            .unwrap()
            .push((key.to_string(), action));
    }

    /// 冪等キー `key` の付いた要求（見た順）。
    pub fn seen(&self, key: &str) -> Vec<Seen> {
        self.shared
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.key == key)
            .cloned()
            .collect()
    }
}

fn response(status: u16, body: Vec<u8>) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

async fn handle(State(s): State<Arc<Shared>>, req: Request) -> Response {
    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let headers = req.headers().clone();
    let body = to_bytes(req.into_body(), usize::MAX).await.unwrap();
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .or_else(|| {
            let value: Value = serde_json::from_slice(&body).ok()?;
            value["updates"].as_array()?.iter().find_map(|u| {
                u["snapshot"]["summary"]
                    .as_object()?
                    .keys()
                    .find(|k| k.starts_with("shirokuma.fence."))
                    .cloned()
            })
        });

    let action = key.as_ref().and_then(|k| {
        let mut rules = s.rules.lock().unwrap();
        let i = rules.iter().position(|(rk, _)| rk == k)?;
        Some(rules.remove(i).1)
    });

    let mut drop_response = false;
    let mut hold_response = None;
    match action {
        Some(Action::HoldThenRespond(mut held, status, value)) => {
            held.arrived.notify_one();
            if let Some(rx) = held.release.take() {
                let _ = rx.await;
            }
            let bytes = serde_json::to_vec(&value).unwrap();
            if let Some(k) = key {
                s.seen.lock().unwrap().push(Seen {
                    key: k,
                    status,
                    upstream_status: None,
                    error_type: error_type(&bytes),
                });
            }
            return response(status, bytes);
        }
        Some(Action::ForwardThenHold(held)) => hold_response = Some(held),
        Some(Action::Respond(status, value)) => {
            let bytes = serde_json::to_vec(&value).unwrap();
            if let Some(k) = key {
                s.seen.lock().unwrap().push(Seen {
                    key: k,
                    status,
                    upstream_status: None,
                    error_type: error_type(&bytes),
                });
            }
            return response(status, bytes);
        }
        Some(Action::Hold(mut held)) => {
            held.arrived.notify_one();
            if let Some(rx) = held.release.take() {
                let _ = rx.await;
            }
        }
        Some(Action::DropResponse) => drop_response = true,
        None => {}
    }

    let url = format!("{}{}", s.upstream_origin, path_and_query);
    let mut forward = s.http.request(
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap(),
        url,
    );
    for (name, value) in &headers {
        if name == "host" || name == "content-length" {
            continue;
        }
        forward = forward.header(name.as_str(), value.as_bytes());
    }
    let upstream = forward.body(body.to_vec()).send().await.unwrap();
    let status = upstream.status().as_u16();
    let mut bytes = upstream.bytes().await.unwrap().to_vec();

    // エンジンが代理を通り続けるように、カタログの URI の広告を書き換える。
    if path_and_query.contains("/v1/config")
        && let Ok(mut v) = serde_json::from_slice::<Value>(&bytes)
    {
        if let Some(o) = v.get_mut("overrides").and_then(|o| o.as_object_mut())
            && o.contains_key("uri")
        {
            o.insert("uri".into(), Value::String(s.proxy_catalog_uri.clone()));
        }
        bytes = serde_json::to_vec(&v).unwrap();
    }

    if let Some(mut held) = hold_response {
        held.arrived.notify_one();
        if let Some(rx) = held.release.take() {
            let _ = rx.await;
        }
    }

    let returned = if drop_response { 502 } else { status };
    if let Some(k) = key {
        s.seen.lock().unwrap().push(Seen {
            key: k,
            status: returned,
            upstream_status: Some(status),
            error_type: error_type(&bytes),
        });
    }
    if drop_response {
        return response(502, b"{}".to_vec());
    }
    response(status, bytes)
}
