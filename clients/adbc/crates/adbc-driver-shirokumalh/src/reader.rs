// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::collections::VecDeque;
use std::sync::Arc;

use adbc_core::error::{Error, Result};
use arrow_array::{RecordBatch, RecordBatchReader};
use arrow_schema::{ArrowError, SchemaRef};

use crate::cancel::{CancelState, wait_cancelled};
use crate::error::{arrow_error, cancelled_error, invalid_data};
use crate::http::HttpClient;

pub struct LocalReader {
    schema: SchemaRef,
    batches: VecDeque<RecordBatch>,
}

impl LocalReader {
    pub fn new(schema: SchemaRef, batches: Vec<RecordBatch>) -> Self {
        Self {
            schema,
            batches: batches.into(),
        }
    }
}

impl Iterator for LocalReader {
    type Item = std::result::Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.batches.pop_front().map(Ok)
    }
}

impl RecordBatchReader for LocalReader {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
}

pub struct PageReader {
    schema: SchemaRef,
    client: Arc<HttpClient>,
    batches: VecDeque<RecordBatch>,
    next_page: Option<String>,
    last_query_id: Option<String>,
    cancel: Option<CancelState>,
    finished: bool,
}

impl PageReader {
    pub fn new(
        schema: SchemaRef,
        client: Arc<HttpClient>,
        batches: impl IntoIterator<Item = RecordBatch>,
        next_page: Option<String>,
        query_id: Option<String>,
        cancel: Option<CancelState>,
    ) -> Self {
        Self {
            schema,
            client,
            batches: batches.into_iter().collect(),
            next_page,
            last_query_id: query_id,
            cancel,
            finished: false,
        }
    }

    fn effective_query_id(&self) -> Option<String> {
        self.cancel
            .as_ref()
            .and_then(CancelState::query_id)
            .or_else(|| self.last_query_id.clone())
    }

    fn cancelled(&self) -> Option<Error> {
        self.cancel.as_ref().and_then(|cancel| {
            cancel
                .is_cancelled()
                .then(|| cancelled_error(self.effective_query_id().as_deref()))
        })
    }

    fn fetch_next(&mut self) -> Result<Option<RecordBatch>> {
        let Some(link) = self.next_page.take() else {
            return Ok(None);
        };
        let client = Arc::clone(&self.client);
        let cancel = self.cancel.clone();
        let fetch = async move {
            match cancel {
                Some(cancel) => {
                    let rx = cancel.subscribe();
                    let fut = client.fetch_page_async(&link);
                    tokio::select! {
                        biased;
                        res = fut => res,
                        _ = wait_cancelled(rx) => {
                            Err(cancelled_error(cancel.query_id().as_deref()))
                        }
                    }
                }
                None => client.fetch_page_async(&link).await,
            }
        };
        let reply = self.client.block_on(fetch)?;
        if let Some(query_id) = &reply.query_id {
            self.last_query_id = Some(query_id.clone());
        }
        if reply.table.schema != self.schema {
            let mut message = "Arrow schema changed between result pages".to_owned();
            if let Some(id) = &self.last_query_id {
                message.push_str(&format!(" (query_id={id})"));
            }
            return Err(invalid_data(message));
        }
        self.next_page = reply.next_page;
        self.batches.extend(reply.table.batches);
        Ok(self.batches.pop_front())
    }
}

impl Iterator for PageReader {
    type Item = std::result::Result<RecordBatch, ArrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        if let Some(error) = self.cancelled() {
            self.finished = true;
            return Some(Err(arrow_error(error)));
        }
        if let Some(batch) = self.batches.pop_front() {
            return Some(Ok(batch));
        }
        if self.next_page.is_none() {
            self.finished = true;
            return None;
        }
        // Each page normally yields at least one batch, but an empty page is
        // valid. Bound the number of empty pages followed in one call.
        let mut pages = 0usize;
        loop {
            if let Some(error) = self.cancelled() {
                self.finished = true;
                return Some(Err(arrow_error(error)));
            }
            match self.fetch_next() {
                Ok(Some(batch)) => return Some(Ok(batch)),
                Ok(None) => {
                    if self.batches.is_empty() && self.next_page.is_none() {
                        self.finished = true;
                        return None;
                    }
                    pages += 1;
                    if pages > 10_000 {
                        self.finished = true;
                        let error = invalid_data("too many empty result pages");
                        return Some(Err(arrow_error(error)));
                    }
                }
                Err(error) => {
                    self.finished = true;
                    return Some(Err(arrow_error(error)));
                }
            }
        }
    }
}

impl RecordBatchReader for PageReader {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
}
