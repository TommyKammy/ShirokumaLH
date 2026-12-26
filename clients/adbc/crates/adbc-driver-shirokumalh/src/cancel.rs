// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use adbc_core::CancelHandle;
use adbc_core::error::{Error, Result, Status};
use tokio::sync::watch;

use crate::http::HttpClient;

#[derive(Default)]
struct CancelTarget {
    client_request_id: Option<String>,
    query_id: Option<String>,
    running: bool,
}

pub struct CancelInner {
    cancelled: AtomicBool,
    tx: watch::Sender<bool>,
    abort_tx: watch::Sender<bool>,
    target: Mutex<CancelTarget>,
}

#[derive(Clone)]
pub struct CancelState {
    inner: Arc<CancelInner>,
}

impl Default for CancelState {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelState {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        let (abort_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                tx,
                abort_tx,
                target: Mutex::new(CancelTarget::default()),
            }),
        }
    }

    pub fn reset(&self, client_request_id: String) {
        if let Ok(mut target) = self.inner.target.lock() {
            target.client_request_id = Some(client_request_id);
            target.query_id = None;
            target.running = true;
        }
        self.inner.cancelled.store(false, Ordering::SeqCst);
        self.inner.tx.send_replace(false);
        self.inner.abort_tx.send_replace(false);
    }

    pub fn set_query_id(&self, query_id: &str) {
        if query_id.is_empty() {
            return;
        }
        if let Ok(mut target) = self.inner.target.lock() {
            target.query_id = Some(query_id.to_owned());
        }
    }

    pub fn query_id(&self) -> Option<String> {
        self.inner
            .target
            .lock()
            .ok()
            .and_then(|target| target.query_id.clone())
    }

    pub fn client_request_id(&self) -> Option<String> {
        self.inner
            .target
            .lock()
            .ok()
            .and_then(|target| target.client_request_id.clone())
    }

    pub fn is_running(&self) -> bool {
        self.inner
            .target
            .lock()
            .ok()
            .is_some_and(|target| target.running)
    }

    pub fn finish(&self) {
        if let Ok(mut target) = self.inner.target.lock() {
            target.running = false;
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.inner.tx.subscribe()
    }

    pub fn subscribe_abort(&self) -> watch::Receiver<bool> {
        self.inner.abort_tx.subscribe()
    }

    pub fn request_cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.tx.send_replace(true);
    }

    pub fn abort_local_wait(&self) {
        self.inner.abort_tx.send_replace(true);
    }

    pub fn downgrade(&self) -> Weak<CancelInner> {
        Arc::downgrade(&self.inner)
    }

    pub fn from_shared(inner: Arc<CancelInner>) -> Self {
        Self { inner }
    }

    pub fn try_cancel(&self, client: Arc<HttpClient>) -> Result<()> {
        self.request_cancel();
        if !self.is_running() {
            return Ok(());
        }
        let result = client.block_on(issue_cancel(client.clone(), self.clone()));
        if result.is_err() {
            // Do not leave the executing statement blocked after cancellation
            // could not be correlated. Wake it immediately so it can finish
            // and connections can be closed without a stuck in-flight call.
            self.abort_local_wait();
            let deadline = Instant::now() + Duration::from_millis(100);
            while self.is_running() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            // Give the interrupted execute call a moment to unwind through
            // the FFI boundary before the caller can close the cursor or
            // connection immediately after the failed cancel.
            std::thread::sleep(Duration::from_millis(10));
        }
        result
    }
}

pub async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn issue_cancel(client: Arc<HttpClient>, state: CancelState) -> Result<()> {
    // Share one budget across discovery, retries and either cancellation path.
    tokio::time::timeout(Duration::from_secs(2), cancel_running_query(client, state))
        .await
        .map_err(|_| {
            Error::with_message_and_status(
                "cancellation deadline exceeded; server cancellation unconfirmed",
                Status::Timeout,
            )
        })?
}

async fn cancel_running_query(client: Arc<HttpClient>, state: CancelState) -> Result<()> {
    loop {
        // A response that already returned this statement's query ID can be
        // used directly (for example while draining a result stream).
        if let Some(query_id) = state.query_id() {
            return client.cancel_query_id_async(&query_id).await;
        }
        if !state.is_running() {
            return Ok(());
        }
        let Some(client_request_id) = state.client_request_id() else {
            return Err(Error::with_message_and_status(
                "statement has no client_request_id; refusing to cancel",
                Status::InvalidState,
            ));
        };
        let active = client.active_queries_async().await?;
        // Never guess from QUERY_TAG or from "the only active query". An old
        // server that does not report client_request_id cannot be correlated
        // safely, so fail explicitly without issuing SYSTEM$CANCEL_QUERY.
        if active.iter().any(|query| query.client_request_id.is_none()) {
            return Err(Error::with_message_and_status(
                "active-query response does not include client_request_id; refusing to cancel without an exact match",
                Status::NotImplemented,
            ));
        }
        let matches: Vec<_> = active
            .iter()
            .filter(|query| query.client_request_id.as_deref() == Some(client_request_id.as_str()))
            .collect();
        if matches.len() > 1 {
            return Err(Error::with_message_and_status(
                format!(
                    "ambiguous active queries for client_request_id={client_request_id}; refusing to cancel"
                ),
                Status::InvalidData,
            ));
        }
        if let Some(query) = matches.first() {
            return client.cancel_query_id_async(&query.query_id).await;
        }
        if !state.is_running() {
            return Err(Error::with_message_and_status(
                format!(
                    "no active query matched client_request_id={client_request_id}; cancellation interrupted locally"
                ),
                Status::NotFound,
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub struct StatementCancelHandle {
    client: Arc<HttpClient>,
    state: CancelState,
}

impl StatementCancelHandle {
    pub fn new(client: Arc<HttpClient>, state: CancelState) -> Self {
        Self { client, state }
    }
}

impl CancelHandle for StatementCancelHandle {
    fn try_cancel(&self) -> Result<()> {
        self.state.try_cancel(self.client.clone())
    }
}

pub struct ConnectionCancelHandle {
    client: Arc<HttpClient>,
    states: Arc<Mutex<Vec<Weak<CancelInner>>>>,
}

impl ConnectionCancelHandle {
    pub fn new(client: Arc<HttpClient>, states: Arc<Mutex<Vec<Weak<CancelInner>>>>) -> Self {
        Self { client, states }
    }
}

impl CancelHandle for ConnectionCancelHandle {
    fn try_cancel(&self) -> Result<()> {
        let live: Vec<CancelState> = {
            let Ok(mut states) = self.states.lock() else {
                return Ok(());
            };
            states.retain(|weak| weak.strong_count() > 0);
            states
                .iter()
                .filter_map(Weak::upgrade)
                .map(CancelState::from_shared)
                .collect()
        };
        let mut first_error = None;
        for state in live {
            if !state.is_running() {
                continue;
            }
            if let Err(error) = state.try_cancel(self.client.clone())
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
