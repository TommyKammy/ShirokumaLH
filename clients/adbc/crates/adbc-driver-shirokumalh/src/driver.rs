// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

use std::collections::HashSet;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use adbc_core::error::{Error, Result, Status};
use adbc_core::options::{
    InfoCode, ObjectDepth, OptionConnection, OptionDatabase, OptionStatement, OptionValue,
};
use adbc_core::{
    CancelHandle, Connection, Database, Driver, Optionable, PartitionedResult, Statement,
};
use arrow_array::{Array, Int64Array, RecordBatch, RecordBatchReader};
use arrow_schema::Schema;
use uuid::Uuid;

use crate::cancel::{
    CancelInner, CancelState, ConnectionCancelHandle, StatementCancelHandle, wait_cancelled,
};
use crate::config::{build_config, page_size_from_value};
use crate::error::{
    cancelled_error, invalid_argument, invalid_state, not_implemented, query_id_from_error,
};
use crate::http::HttpClient;
use crate::metadata;
use crate::reader::PageReader;

#[derive(Default)]
pub struct ShirokumaDriver;

fn bool_option(value: &OptionValue, key: &str) -> Result<bool> {
    match value {
        OptionValue::String(text) if text.eq_ignore_ascii_case("true") => Ok(true),
        OptionValue::String(text) if text.eq_ignore_ascii_case("false") => Ok(false),
        _ => Err(invalid_argument(format!(
            "option '{key}' must be 'true' or 'false'"
        ))),
    }
}

fn string_option(value: &OptionValue, key: &str) -> Result<String> {
    match value {
        OptionValue::String(text) => Ok(text.clone()),
        OptionValue::Bytes(bytes) => String::from_utf8(bytes.clone())
            .map_err(|_| invalid_argument(format!("option '{key}' must be UTF-8"))),
        _ => Err(invalid_argument(format!("option '{key}' must be a string"))),
    }
}

fn option_not_found(key: &str) -> Error {
    Error::with_message_and_status(format!("option '{key}' not found"), Status::NotFound)
}

impl Driver for ShirokumaDriver {
    type DatabaseType = ShirokumaDatabase;

    fn new_database(&mut self) -> Result<Self::DatabaseType> {
        Err(invalid_argument(
            "database options 'uri' and 'token' are required",
        ))
    }

    fn new_database_with_opts(
        &mut self,
        opts: impl IntoIterator<Item = (OptionDatabase, OptionValue)>,
    ) -> Result<Self::DatabaseType> {
        let config = build_config(opts)?;
        let client = HttpClient::new(config)?;
        Ok(ShirokumaDatabase { client })
    }
}

pub struct ShirokumaDatabase {
    client: Arc<HttpClient>,
}

impl Optionable for ShirokumaDatabase {
    type Option = OptionDatabase;

    fn set_option(&mut self, key: Self::Option, _value: OptionValue) -> Result<()> {
        Err(invalid_argument(format!(
            "database option '{}' cannot be changed after initialization",
            key.as_ref()
        )))
    }

    fn get_option_string(&self, key: Self::Option) -> Result<String> {
        match key.as_ref() {
            "uri" => Ok(self.client.config().base_url.to_string()),
            "page_size" | "adbc.shirokumalh.page_size" => {
                Ok(self.client.config().page_size.to_string())
            }
            "token" => Err(invalid_argument("the token option is write-only")),
            other => Err(option_not_found(other)),
        }
    }

    fn get_option_bytes(&self, key: Self::Option) -> Result<Vec<u8>> {
        self.get_option_string(key).map(String::into_bytes)
    }

    fn get_option_int(&self, key: Self::Option) -> Result<i64> {
        match key.as_ref() {
            "page_size" | "adbc.shirokumalh.page_size" => Ok(self.client.config().page_size as i64),
            other => Err(option_not_found(other)),
        }
    }

    fn get_option_double(&self, key: Self::Option) -> Result<f64> {
        Err(option_not_found(key.as_ref()))
    }
}

impl Database for ShirokumaDatabase {
    type ConnectionType = ShirokumaConnection;

    fn new_connection(&self) -> Result<Self::ConnectionType> {
        self.new_connection_with_opts(std::iter::empty())
    }

    fn new_connection_with_opts(
        &self,
        opts: impl IntoIterator<Item = (OptionConnection, OptionValue)>,
    ) -> Result<Self::ConnectionType> {
        let mut connection = ShirokumaConnection {
            client: Arc::clone(&self.client),
            page_size: self.client.config().page_size,
            autocommit: true,
            read_only: false,
            current_catalog: None,
            current_schema: None,
            states: Arc::new(Mutex::new(Vec::new())),
        };
        for (key, value) in opts {
            connection.set_option(key, value)?;
        }
        Ok(connection)
    }
}

pub struct ShirokumaConnection {
    client: Arc<HttpClient>,
    page_size: usize,
    autocommit: bool,
    read_only: bool,
    current_catalog: Option<String>,
    current_schema: Option<String>,
    states: Arc<Mutex<Vec<Weak<CancelInner>>>>,
}

impl Optionable for ShirokumaConnection {
    type Option = OptionConnection;

    fn set_option(&mut self, key: Self::Option, value: OptionValue) -> Result<()> {
        match &key {
            OptionConnection::AutoCommit => {
                self.autocommit = bool_option(&value, key.as_ref())?;
            }
            OptionConnection::ReadOnly => {
                self.read_only = bool_option(&value, key.as_ref())?;
            }
            OptionConnection::CurrentCatalog => {
                self.current_catalog = Some(string_option(&value, key.as_ref())?);
            }
            OptionConnection::CurrentSchema => {
                self.current_schema = Some(string_option(&value, key.as_ref())?);
            }
            OptionConnection::IsolationLevel => {
                let text = string_option(&value, key.as_ref())?;
                if text.is_empty() {
                    return Err(invalid_argument("isolation level must not be empty"));
                }
            }
            OptionConnection::Other(name) => match name.as_str() {
                "page_size" | "adbc.shirokumalh.page_size" => {
                    self.page_size = page_size_from_value(&value)?;
                }
                _ => {
                    return Err(invalid_argument(format!(
                        "unknown connection option '{name}'"
                    )));
                }
            },
            _ => {
                return Err(invalid_argument(format!(
                    "unsupported connection option '{}'",
                    key.as_ref()
                )));
            }
        }
        Ok(())
    }

    fn get_option_string(&self, key: Self::Option) -> Result<String> {
        match &key {
            OptionConnection::AutoCommit => Ok(self.autocommit.to_string()),
            OptionConnection::ReadOnly => Ok(self.read_only.to_string()),
            OptionConnection::CurrentCatalog => {
                Ok(self.current_catalog.clone().unwrap_or_default())
            }
            OptionConnection::CurrentSchema => Ok(self.current_schema.clone().unwrap_or_default()),
            OptionConnection::IsolationLevel => Ok("default".to_owned()),
            OptionConnection::Other(name) => match name.as_str() {
                "page_size" | "adbc.shirokumalh.page_size" => Ok(self.page_size.to_string()),
                _ => Err(option_not_found(name)),
            },
            _ => Err(option_not_found(key.as_ref())),
        }
    }

    fn get_option_bytes(&self, key: Self::Option) -> Result<Vec<u8>> {
        self.get_option_string(key).map(String::into_bytes)
    }

    fn get_option_int(&self, key: Self::Option) -> Result<i64> {
        match &key {
            OptionConnection::Other(name)
                if matches!(name.as_str(), "page_size" | "adbc.shirokumalh.page_size") =>
            {
                Ok(self.page_size as i64)
            }
            _ => Err(option_not_found(key.as_ref())),
        }
    }

    fn get_option_double(&self, key: Self::Option) -> Result<f64> {
        Err(option_not_found(key.as_ref()))
    }
}

impl Connection for ShirokumaConnection {
    type StatementType = ShirokumaStatement;

    fn new_statement(&mut self) -> Result<Self::StatementType> {
        let cancel = CancelState::new();
        if let Ok(mut states) = self.states.lock() {
            states.retain(|weak| weak.strong_count() > 0);
            states.push(cancel.downgrade());
        }
        Ok(ShirokumaStatement {
            client: Arc::clone(&self.client),
            page_size: self.page_size,
            query: None,
            cancel,
            last_query_id: None,
        })
    }

    fn get_cancel_handle(&self) -> Box<dyn CancelHandle> {
        Box::new(ConnectionCancelHandle::new(
            Arc::clone(&self.client),
            Arc::clone(&self.states),
        ))
    }

    fn get_info(
        &self,
        codes: Option<HashSet<InfoCode>>,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        metadata::get_info(codes)
    }

    fn get_objects(
        &self,
        depth: ObjectDepth,
        catalog: Option<&str>,
        db_schema: Option<&str>,
        table_name: Option<&str>,
        table_type: Option<Vec<&str>>,
        column_name: Option<&str>,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        let types: Option<Vec<String>> =
            table_type.map(|values| values.into_iter().map(str::to_owned).collect());
        metadata::get_objects(
            &self.client,
            depth,
            catalog,
            db_schema,
            table_name,
            types.as_deref(),
            column_name,
        )
    }

    fn get_table_schema(
        &self,
        catalog: Option<&str>,
        db_schema: Option<&str>,
        table_name: &str,
    ) -> Result<Schema> {
        let schema = metadata::table_schema(&self.client, catalog, db_schema, table_name)?;
        Ok((*schema).clone())
    }

    fn get_table_types(&self) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        metadata::get_table_types()
    }

    fn get_statistic_names(&self) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        metadata::get_statistic_names()
    }

    fn get_statistics(
        &self,
        _catalog: Option<&str>,
        _db_schema: Option<&str>,
        _table_name: Option<&str>,
        _approximate: bool,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        metadata::get_statistics_empty()
    }

    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        Ok(())
    }

    fn read_partition(
        &self,
        _partition: impl AsRef<[u8]>,
    ) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        Err(not_implemented(
            "read_partition is not supported by the HTTPS driver",
        ))
    }
}

pub struct ShirokumaStatement {
    client: Arc<HttpClient>,
    page_size: usize,
    query: Option<String>,
    cancel: CancelState,
    last_query_id: Option<String>,
}

impl Optionable for ShirokumaStatement {
    type Option = OptionStatement;

    fn set_option(&mut self, key: Self::Option, value: OptionValue) -> Result<()> {
        match &key {
            OptionStatement::Other(name) => match name.as_str() {
                "page_size" | "adbc.shirokumalh.page_size" => {
                    self.page_size = page_size_from_value(&value)?;
                    Ok(())
                }
                _ => Err(invalid_argument(format!(
                    "unknown statement option '{name}'"
                ))),
            },
            OptionStatement::Incremental => Err(not_implemented(
                "incremental result partitions are not supported",
            )),
            _ => Err(invalid_argument(format!(
                "statement option '{}' is not supported",
                key.as_ref()
            ))),
        }
    }

    fn get_option_string(&self, key: Self::Option) -> Result<String> {
        match &key {
            OptionStatement::Other(name) => match name.as_str() {
                "page_size" | "adbc.shirokumalh.page_size" => Ok(self.page_size.to_string()),
                "adbc.shirokumalh.query_id" => self
                    .last_query_id
                    .clone()
                    .ok_or_else(|| option_not_found(name)),
                _ => Err(option_not_found(name)),
            },
            OptionStatement::Progress | OptionStatement::MaxProgress => {
                Err(option_not_found(key.as_ref()))
            }
            _ => Err(option_not_found(key.as_ref())),
        }
    }

    fn get_option_bytes(&self, key: Self::Option) -> Result<Vec<u8>> {
        self.get_option_string(key).map(String::into_bytes)
    }

    fn get_option_int(&self, key: Self::Option) -> Result<i64> {
        match &key {
            OptionStatement::Other(name)
                if matches!(name.as_str(), "page_size" | "adbc.shirokumalh.page_size") =>
            {
                Ok(self.page_size as i64)
            }
            _ => Err(option_not_found(key.as_ref())),
        }
    }

    fn get_option_double(&self, key: Self::Option) -> Result<f64> {
        Err(option_not_found(key.as_ref()))
    }
}

async fn execute_sql_cancellable(
    client: Arc<HttpClient>,
    cancel: CancelState,
    sql: String,
    page_size: usize,
    client_request_id: String,
) -> Result<crate::http::QueryReply> {
    if cancel.is_cancelled() {
        return Err(cancelled_error(cancel.query_id().as_deref()));
    }

    let query_rx = cancel.subscribe();
    let abort_rx = cancel.subscribe_abort();
    let query_fut = client.post_sql_async(&sql, Some(page_size), Some(&client_request_id));
    tokio::pin!(query_fut);
    let query_result = tokio::select! {
        biased;
        result = &mut query_fut => result,
        _ = wait_cancelled(query_rx.clone()) => {
            // Keep the POST alive briefly so a correlated cancel request can
            // stop the server-side execution and its QUERY_CANCELLED response
            // can still be observed. If cancellation fails or cannot be
            // correlated, stop waiting locally rather than holding the caller
            // indefinitely.
            tokio::select! {
                biased;
                result = tokio::time::timeout(Duration::from_secs(2), &mut query_fut) => match result {
                    Ok(result) => result,
                    Err(_) => Err(cancelled_error(cancel.query_id().as_deref())),
                },
                _ = wait_cancelled(abort_rx) => {
                    Err(cancelled_error(cancel.query_id().as_deref()))
                }
            }
        }
    };

    match query_result {
        Ok(reply) => {
            if let Some(query_id) = &reply.query_id {
                cancel.set_query_id(query_id);
            }
            if cancel.is_cancelled() {
                let query_id = cancel.query_id();
                return Err(cancelled_error(query_id.as_deref()));
            }
            Ok(reply)
        }
        Err(error) => {
            if let Some(query_id) = query_id_from_error(&error) {
                cancel.set_query_id(&query_id);
            }
            if cancel.is_cancelled() {
                if error.status == Status::Cancelled {
                    Err(error)
                } else {
                    let query_id = query_id_from_error(&error).or_else(|| cancel.query_id());
                    Err(cancelled_error(query_id.as_deref()))
                }
            } else {
                Err(error)
            }
        }
    }
}

fn arrow_to_adbc(error: arrow_schema::ArrowError) -> Error {
    Error::with_message_and_status(error.to_string(), Status::InvalidData)
}

impl ShirokumaStatement {
    fn execute_inner(&mut self) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        let sql = self
            .query
            .clone()
            .ok_or_else(|| invalid_state("statement has no SQL query"))?;
        let client_request_id = Uuid::new_v4().to_string();
        self.cancel.reset(client_request_id.clone());
        let result = self.client.block_on(execute_sql_cancellable(
            Arc::clone(&self.client),
            self.cancel.clone(),
            sql,
            self.page_size,
            client_request_id,
        ));
        self.cancel.finish();
        match result {
            Ok(reply) => {
                self.last_query_id = reply.query_id.clone();
                if let Some(query_id) = &reply.query_id {
                    self.cancel.set_query_id(query_id);
                }
                let schema = reply.table.schema;
                Ok(Box::new(PageReader::new(
                    schema,
                    Arc::clone(&self.client),
                    reply.table.batches,
                    reply.next_page,
                    reply.query_id,
                    Some(self.cancel.clone()),
                )))
            }
            Err(error) => {
                if let Some(query_id) = query_id_from_error(&error) {
                    self.last_query_id = Some(query_id.clone());
                    self.cancel.set_query_id(&query_id);
                }
                Err(error)
            }
        }
    }
}

impl Statement for ShirokumaStatement {
    fn bind(&mut self, _batch: RecordBatch) -> Result<()> {
        Err(not_implemented(
            "bound parameters are not supported by the HTTPS driver",
        ))
    }

    fn bind_stream(&mut self, _reader: Box<dyn RecordBatchReader + Send>) -> Result<()> {
        Err(not_implemented(
            "bound parameters are not supported by the HTTPS driver",
        ))
    }

    fn execute(&mut self) -> Result<Box<dyn RecordBatchReader + Send + 'static>> {
        self.execute_inner()
    }

    fn execute_update(&mut self) -> Result<Option<i64>> {
        let mut reader = self.execute_inner()?;
        let mut affected: Option<i64> = None;
        for batch in reader.by_ref() {
            let batch = batch.map_err(arrow_to_adbc)?;
            for (index, field) in batch.schema().fields().iter().enumerate() {
                if !field
                    .name()
                    .to_ascii_lowercase()
                    .starts_with("number of rows")
                {
                    continue;
                }
                if let Some(values) = batch.column(index).as_any().downcast_ref::<Int64Array>()
                    && let Some(value) = values.iter().flatten().next()
                {
                    affected = Some(affected.unwrap_or(0) + value);
                }
            }
        }
        Ok(affected)
    }

    fn execute_schema(&mut self) -> Result<Schema> {
        Err(not_implemented(
            "execute_schema is not supported; use get_table_schema",
        ))
    }

    fn execute_partitions(&mut self) -> Result<PartitionedResult> {
        Err(not_implemented(
            "partitioned execution is not supported by the HTTPS driver",
        ))
    }

    fn get_parameter_schema(&self) -> Result<Schema> {
        Err(not_implemented(
            "bound parameters are not supported by the HTTPS driver",
        ))
    }

    fn prepare(&mut self) -> Result<()> {
        Ok(())
    }

    fn set_sql_query(&mut self, query: impl AsRef<str>) -> Result<()> {
        let text = query.as_ref();
        if text.trim().is_empty() {
            return Err(invalid_argument("SQL query must not be empty"));
        }
        self.query = Some(text.to_owned());
        Ok(())
    }

    fn set_substrait_plan(&mut self, _plan: impl AsRef<[u8]>) -> Result<()> {
        Err(not_implemented(
            "Substrait plans are not supported by the HTTPS driver",
        ))
    }

    fn get_cancel_handle(&self) -> Box<dyn CancelHandle> {
        Box::new(StatementCancelHandle::new(
            Arc::clone(&self.client),
            self.cancel.clone(),
        ))
    }
}
