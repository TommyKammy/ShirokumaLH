//! WAP の台帳・候補・復旧（仕様書 §9.13.4）。
//!
//! 候補の状態はコアのカタログが持ち、操作の状態と子要求はコアの台帳が持つ。
//! 送信の境界では本文を台帳に確定してから送り、結果不明の間は候補の予約・借用・
//! 台帳の未決着状態で競合する変更と回収を止める。

use super::*;
use shirokuma_contracts::command::{Command, Name};
use shirokuma_core::operation::{
    Begun, ChildSpec, ChildState, ChildTarget, CommittedVersion, OperationKind,
};
use shirokuma_core::wap::{WapState, branch_name};

/// エンジンが返したテーブルの固定版（スナップショットIDは文字列）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WapEnginePin {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub schema_id: i32,
    pub snapshot_id: Option<String>,
    pub prefixes: Vec<String>,
}

impl WapEnginePin {
    fn snapshot(&self) -> Result<Option<i64>> {
        self.snapshot_id
            .as_deref()
            .map(|s| {
                s.parse::<i64>().map_err(|_| {
                    Error::new(ErrorCode::InvalidParameterValue, "Invalid snapshot ID.")
                })
            })
            .transpose()
    }
}

#[derive(Clone, Debug)]
pub(super) struct PreparedWrite {
    body: String,
    snapshot_id: i64,
}

#[derive(Clone, Debug)]
pub(super) struct WapWriteIntent {
    table: ObjectId,
    table_name: Name,
    name: String,
    table_uuid: String,
    namespace: String,
    physical: String,
    request: String,
    branch: String,
    expected_schema: Option<i32>,
    pin: Option<WapEnginePin>,
    base_snapshot: Option<i64>,
    schema_id: i32,
    columns: Vec<String>,
    prepared: Option<PreparedWrite>,
}

#[derive(Clone, Debug)]
pub(super) struct WapAuditIntent {
    table: ObjectId,
    table_name: Name,
    name: String,
    table_uuid: String,
    namespace: String,
    physical: String,
    branch: String,
    snapshot_id: i64,
    schema_id: i32,
    expected_rows: u64,
}

#[derive(Clone, Debug)]
pub(super) struct WapPublishIntent {
    query_id: Option<U128>,
    table: ObjectId,
    table_name: Name,
    name: String,
    namespace: String,
    physical: String,
    table_uuid: String,
    schema_id: i32,
    base_snapshot: Option<i64>,
    branch: String,
    candidate_snapshot: i64,
    columns: Vec<String>,
    pin: Option<WapEnginePin>,
    prepared: Option<(String, i64, i64)>,
}

#[derive(Clone, Debug)]
pub(super) struct WapDiscardIntent {
    table: ObjectId,
    table_name: Name,
    name: String,
    namespace: String,
    physical: String,
    table_uuid: String,
    branch: String,
    candidate_snapshot: i64,
    prepared: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) enum WapPending {
    Write {
        warehouse: String,
        intent: WapWriteIntent,
    },
    Audit {
        warehouse: String,
        intent: WapAuditIntent,
    },
    Publish {
        warehouse: String,
        intent: WapPublishIntent,
    },
    Discard {
        warehouse: String,
        intent: WapDiscardIntent,
    },
}

impl WapPending {
    fn physical(&self) -> &str {
        match self {
            WapPending::Write { intent, .. } => &intent.physical,
            WapPending::Audit { intent, .. } => &intent.physical,
            WapPending::Publish { intent, .. } => &intent.physical,
            WapPending::Discard { intent, .. } => &intent.physical,
        }
    }

    fn candidate(&self) -> (ObjectId, &str) {
        match self {
            WapPending::Write { intent, .. } => (intent.table, &intent.name),
            WapPending::Audit { intent, .. } => (intent.table, &intent.name),
            WapPending::Publish { intent, .. } => (intent.table, &intent.name),
            WapPending::Discard { intent, .. } => (intent.table, &intent.name),
        }
    }

    fn blocks_writes(&self) -> bool {
        !matches!(self, WapPending::Audit { .. })
    }
}

#[derive(Clone, Debug, Deserialize)]
struct ProofVersion {
    table_uuid: String,
    #[serde(default)]
    snapshot_id: Option<Json>,
    schema_id: i32,
    #[serde(default)]
    timestamp_ms: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ProofInput {
    Committed {
        #[serde(default)]
        version: Option<ProofVersion>,
    },
    Rejected,
    Invalidated {
        #[serde(default, rename = "main")]
        _main: Option<Json>,
    },
    Unknown,
}

fn parse_i64_json(v: &Json) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn id_json(id: OperationId) -> Json {
    Json::String(format_operation_id(id))
}

fn done_reply(id: OperationId) -> Json {
    json!({
        "kind": "done",
        "operation": id_json(id),
        "rows": shirokuma_contracts::result::ResultSet::status("Statement executed successfully."),
    })
}

fn error_reply(e: &Error) -> Json {
    error_json(e)
}

fn conflicts(message: &str) -> Error {
    Error::new(ErrorCode::CommitConflict, message)
}

fn invalid_state(message: &str) -> Error {
    Error::new(ErrorCode::InvalidState, message)
}

fn unknown_reply() -> Json {
    error_json(&Error::new(
        ErrorCode::OperationOutcomeUnknown,
        "The operation outcome is unknown. Query it later with its operation ID.",
    ))
}

fn session_principal(account: &Account, session: &str) -> Result<String> {
    Ok(principal_key(account.session(session)?.user))
}

fn wap_request_hash(
    catalog: &Catalog,
    action: &str,
    sql: &str,
    session: &shirokuma_core::session::Session,
) -> u128 {
    request_hash(
        format!(
            "{action}\u{0}{sql}\u{0}{:?}\u{0}{:?}\u{0}{}",
            session.primary_role,
            session.secondary_roles,
            request_context(catalog, session)
        )
        .as_bytes(),
    )
}

fn existing_reply(op: &shirokuma_core::operation::Operation) -> Option<Json> {
    op.result
        .as_deref()
        .and_then(|s| serde_json::from_str::<Json>(s).ok())
}

impl Account {
    pub(super) fn wap_blocks_physical(&self, physical: &str) -> bool {
        self.wap
            .values()
            .any(|p| p.blocks_writes() && p.physical() == physical)
    }

    fn check_wap_candidate_idle(
        &self,
        table: ObjectId,
        name: &str,
        operation: OperationId,
    ) -> Result<()> {
        if self
            .wap
            .iter()
            .any(|(id, pending)| *id != operation && pending.candidate() == (table, name))
        {
            return Err(invalid_state(
                "Another WAP operation is pending for this candidate.",
            ));
        }
        Ok(())
    }

    /// Prepared publish snapshots are hidden from historical timestamp reads until
    /// their successful Account proof records a publication visibility boundary.
    pub(super) fn pending_wap_publish_snapshots(&self, table: ObjectId) -> Vec<String> {
        self.wap
            .values()
            .filter_map(|pending| match pending {
                WapPending::Publish { intent, .. } if intent.table == table => intent
                    .prepared
                    .as_ref()
                    .map(|(_, snapshot, _)| snapshot.to_string()),
                _ => None,
            })
            .collect()
    }

    fn wap_table_fields(catalog: &Catalog, table: ObjectId) -> Result<(String, String)> {
        let db = catalog
            .table_database(table)
            .ok_or_else(|| internal("WAP table has no database"))?;
        Ok((
            shirokuma_sql::control::physical_namespace(db),
            shirokuma_sql::control::physical_table(table),
        ))
    }

    fn fail_wap(
        &mut self,
        id: OperationId,
        epoch: u32,
        error: Error,
        at: Timestamp,
        release_reservation: Option<(ObjectId, &str)>,
    ) -> Result<Applied> {
        let reply = error_reply(&error);
        let mut ledger = self.ledger.clone();
        let op_state = ledger.operation(id).map(|o| o.state);
        if let Some(state) = op_state
            && !state.is_decided()
        {
            if op_state == Some(OperationState::Running) {
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
            } else {
                ledger.mark_unknown(id, 0, at).ok();
                ledger.settle(id, at).ok();
            }
        }
        if ledger
            .operation(id)
            .is_some_and(|o| o.state.is_decided() && o.lease.is_some())
        {
            let _ = ledger.release_lease(id, at);
        }
        if let Some((table, reservation_name)) = release_reservation {
            let mut catalog = self.catalog()?.clone();
            if catalog
                .wap_reservation(table)
                .is_some_and(|r| r.operation == id && r.name == reservation_name)
            {
                catalog.release_wap_reservation(table, id)?;
            }
            self.catalog = Some(catalog);
        }
        self.ledger = ledger;
        self.wap.remove(&id);
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    fn wap_warehouse(&self, id: OperationId) -> String {
        self.wap
            .get(&id)
            .map(|p| match p {
                WapPending::Write { warehouse, .. }
                | WapPending::Audit { warehouse, .. }
                | WapPending::Publish { warehouse, .. }
                | WapPending::Discard { warehouse, .. } => warehouse.clone(),
            })
            .unwrap_or_default()
    }

    fn wap_profile_modified(name: &str, columns: &[String]) -> String {
        json!({
            "route": "warehouse",
            "access": {
                "direct": [],
                "base": [],
                "modified": [{
                    "objectDomain": "TABLE",
                    "objectName": name,
                    "columns": columns.iter().map(|c| json!({"columnName": c})).collect::<Vec<_>>(),
                }],
            },
        })
        .to_string()
    }

    fn wap_profile_read(name: &str) -> String {
        let object = json!({"objectDomain": "TABLE", "objectName": name, "columns": []});
        json!({
            "route": "warehouse",
            "access": {
                "direct": [object.clone()],
                "base": [object],
                "modified": [],
            },
        })
        .to_string()
    }

    fn wap_done_with_profile(mut reply: Json, profile: Option<String>) -> Json {
        if let Some(profile) = profile {
            reply["profile"] = json!(profile);
        }
        reply
    }

    /// 送信確定・監査結果の確定直前に、現在の権限・対象・ポリシー・Warehouse を確認する。
    fn check_wap_current(
        &self,
        session: &str,
        table_name: &Name,
        table: ObjectId,
        warehouse: &str,
        policy: bool,
        limit: bool,
    ) -> Result<()> {
        if limit {
            self.usage.check_write().map_err(limit_error)?;
        }
        let current_warehouse = self.usable_warehouse(session)?;
        if current_warehouse != warehouse {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The warehouse changed during the WAP operation.",
            ));
        }
        let catalog = self.catalog()?;
        let (current, _) =
            shirokuma_sql::wap::authorize_table(catalog, self.session(session)?, table_name)?;
        if current != table {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The WAP target table changed.",
            ));
        }
        if policy {
            shirokuma_sql::wap::check_supported_table(catalog, table)?;
        }
        Ok(())
    }

    fn wap_write_send_reply(&self, id: OperationId, intent: &WapWriteIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let prepared = intent
            .prepared
            .as_ref()
            .ok_or_else(|| internal("Missing prepared WAP write"))?;
        Ok(json!({
            "kind": "wap_write_send",
            "operation": id_json(id),
            "epoch": op.epoch,
            "warehouse": self.wap_warehouse(id),
            "namespace": intent.namespace,
            "table": intent.physical,
            "table_uuid": intent
                .pin
                .as_ref()
                .map(|p| p.table_uuid.clone())
                .unwrap_or_else(|| intent.table_uuid.clone()),
            "branch": intent.branch,
            "body": prepared.body,
        }))
    }

    fn wap_publish_send_reply(&self, id: OperationId, intent: &WapPublishIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let (body, _, _) = intent
            .prepared
            .as_ref()
            .ok_or_else(|| internal("Missing prepared WAP publish"))?;
        Ok(json!({
            "kind": "wap_publish_send",
            "operation": id_json(id),
            "epoch": op.epoch,
            "warehouse": self.wap_warehouse(id),
            "namespace": intent.namespace,
            "table": intent.physical,
            "table_uuid": intent.table_uuid,
            "branch": intent.branch,
            "body": body,
        }))
    }

    fn wap_discard_send_reply(&self, id: OperationId, intent: &WapDiscardIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let body = intent
            .prepared
            .as_ref()
            .ok_or_else(|| internal("Missing prepared WAP discard"))?;
        Ok(json!({
            "kind": "wap_discard_send",
            "operation": id_json(id),
            "epoch": op.epoch,
            "warehouse": self.wap_warehouse(id),
            "namespace": intent.namespace,
            "table": intent.physical,
            "table_uuid": intent.table_uuid,
            "branch": intent.branch,
            "body": body,
        }))
    }

    fn wap_write_reply(&self, id: OperationId, intent: &WapWriteIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let epoch = op.epoch;
        if op.state == OperationState::Unknown
            || matches!(
                op.children.as_slice(),
                [c] if matches!(c.state, ChildState::MaybeSent | ChildState::Unknown)
            )
        {
            return Ok(json!({
                "kind": "wap_write_reconcile",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": self.wap_warehouse(id),
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.pin.as_ref().map(|p| p.table_uuid.clone()).unwrap_or_default(),
                "branch": intent.branch,
                "base_snapshot": intent.base_snapshot.map(|v| v.to_string()),
            }));
        }
        if let Some(prepared) = &intent.prepared {
            return Ok(json!({
                "kind": "wap_write_send",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": self.wap.get(&id).map(|p| match p {
                    WapPending::Write { warehouse, .. } => warehouse.clone(),
                    _ => String::new(),
                }).unwrap_or_default(),
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.pin.as_ref().map(|p| p.table_uuid.clone()).unwrap_or_default(),
                "branch": intent.branch,
                "body": prepared.body,
            }));
        }
        let Some(pin) = &intent.pin else {
            return Ok(json!({
                "kind": "wap_write_inspect",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": self.wap.get(&id).map(|p| match p {
                    WapPending::Write { warehouse, .. } => warehouse.clone(),
                    _ => String::new(),
                }).unwrap_or_default(),
                "namespace": intent.namespace,
                "table": intent.physical,
            }));
        };
        let sequences = serde_json::from_str::<Json>(&intent.request)
            .ok()
            .and_then(|r| r.get("security").and_then(|s| s.get("sequences")).cloned());
        Ok(json!({
            "kind": "wap_write_prepare",
            "operation": id_json(id),
            "epoch": epoch,
            "warehouse": self.wap.get(&id).map(|p| match p {
                WapPending::Write { warehouse, .. } => warehouse.clone(),
                _ => String::new(),
            }).unwrap_or_default(),
            "request": intent.request,
            "pin": pin,
            "branch": intent.branch,
            "sequences": sequences.unwrap_or(Json::Null),
        }))
    }

    pub(super) fn wap_write_admit(
        &mut self,
        session: &str,
        operation: U128,
        _query_id: Option<U128>,
        sql: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let original = self.session(session)?.clone();
        let hash = wap_request_hash(self.catalog()?, "WRITE WAP", sql, &original);
        if let Some(op) = self.ledger.operation(id).cloned() {
            if op.principal != principal {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Operation ID belongs to another request.",
                ));
            }
            if op.request_hash != hash {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Operation ID belongs to another request.",
                ));
            }
            if op.state.is_decided() {
                let reply = existing_reply(&op)
                    .ok_or_else(|| internal("the WAP operation has no recorded result"))?;
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            let intent = match self.wap.get(&id) {
                Some(WapPending::Write { intent, .. }) => intent.clone(),
                _ => return Err(internal("Missing WAP write intent")),
            };
            return Ok(Applied {
                changed: false,
                reply: self.wap_write_reply(id, &intent)?,
            });
        }
        self.usage.check_write().map_err(limit_error)?;
        let (table, _principal_obj) = {
            let catalog = self.catalog()?;
            // The command itself has to be a WRITE WAP.
            let analysis = parse(sql)?;
            let Statement::Command(Command::WapWrite { .. }) = &analysis.statement else {
                return Err(Error::new(
                    ErrorCode::FeatureNotSupported,
                    "Expected WRITE WAP.",
                ));
            };
            shirokuma_sql::wap::authorize_table(catalog, &original, &wap_table_name(&analysis)?)?
        };
        let analysis = parse(sql)?;
        let Statement::Command(Command::WapWrite {
            name,
            table: table_name,
            sql: insert_sql,
        }) = &analysis.statement
        else {
            return Err(internal("Expected WRITE WAP"));
        };
        let name = name.clone();
        let table_name = table_name.clone();
        let insert_sql = insert_sql.clone();
        let catalog = self.catalog()?;
        shirokuma_sql::wap::check_supported_table(catalog, table)?;
        let (namespace, physical) = Self::wap_table_fields(catalog, table)?;
        self.check_physical_write(&physical)?;
        let request = shirokuma_sql::wap::bind_insert(catalog, &original, id, &insert_sql)?;
        let binding = request
            .bindings
            .first()
            .ok_or_else(|| internal("WRITE WAP has no target binding"))?;
        if binding.namespace != namespace || binding.table != physical {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The WAP target changed.",
            ));
        }
        let expected_schema = binding.schema_id;
        let warehouse = self.usable_warehouse(session)?;
        let table_pin = catalog.table_data_pin(table);
        let table_uuid = table_pin
            .as_ref()
            .map(|p| p.table_uuid.clone())
            .unwrap_or_default();
        let base_snapshot = table_pin.as_ref().and_then(|p| p.snapshot_id);
        let branch = branch_name(id);
        let mut catalog_next = catalog.clone();
        catalog_next.reserve_wap(table, &name, id)?;
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: hash,
                kind: OperationKind::Wap,
                statement: Some("WRITE WAP".into()),
                target_table: (!table_uuid.is_empty()).then(|| table_uuid.clone()),
                expected_version: 0,
            },
            at,
        )? {
            Begun::New { epoch } => epoch,
            Begun::Existing(_) => return Err(internal("Unexpected WAP replay")),
        };
        let intent = WapWriteIntent {
            table,
            table_name,
            name,
            table_uuid,
            namespace: namespace.clone(),
            physical: physical.clone(),
            request: serde_json::to_string(&request)
                .map_err(|e| internal(format!("invalid WAP bind: {e}")))?,
            branch,
            expected_schema,
            pin: None,
            base_snapshot,
            schema_id: expected_schema.unwrap_or(0),
            columns: Vec::new(),
            prepared: None,
        };
        self.catalog = Some(catalog_next);
        self.ledger = ledger;
        let _ = epoch;
        self.wap.insert(
            id,
            WapPending::Write {
                warehouse: warehouse.clone(),
                intent: intent.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: json!({
                "kind": "wap_write_inspect",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": namespace,
                "table": physical,
            }),
        })
    }

    pub(super) fn wap_write_pin(
        &mut self,
        session: &str,
        operation: U128,
        pin: &WapEnginePin,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP operation has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Write { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP write intent"));
        };
        if intent.pin.is_some() {
            return Ok(Applied {
                changed: false,
                reply: self.wap_write_reply(id, &intent)?,
            });
        }
        if pin.namespace != intent.namespace
            || pin.table != intent.physical
            || pin.table_uuid.is_empty()
            || pin.schema_id < 0
            || pin.prefixes.is_empty()
            || pin.prefixes.iter().any(String::is_empty)
        {
            return self.fail_wap(
                id,
                op.epoch,
                conflicts("The WAP write target changed."),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        if !intent.table_uuid.is_empty() && intent.table_uuid != pin.table_uuid {
            return self.fail_wap(
                id,
                op.epoch,
                conflicts("The WAP write target changed."),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        if let Some(expected) = intent.expected_schema
            && expected != pin.schema_id
        {
            return self.fail_wap(
                id,
                op.epoch,
                Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The WAP write target schema changed.",
                ),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        let base_snapshot = pin.snapshot()?;
        if let Some(pin_data) = self.catalog()?.table_data_pin(intent.table)
            && (pin_data.table_uuid != pin.table_uuid || pin_data.snapshot_id != base_snapshot)
        {
            return self.fail_wap(
                id,
                op.epoch,
                conflicts("The table main changed before the WAP write was admitted."),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        let current_warehouse = self.usable_warehouse(session)?;
        if current_warehouse != warehouse {
            return self.fail_wap(
                id,
                op.epoch,
                conflicts("The warehouse changed during the WAP write."),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        let mut ledger = self.ledger.clone();
        ledger.pin_wap_table(id, op.epoch, &pin.table_uuid, i64::from(pin.schema_id))?;
        ledger.register_lease(
            id,
            op.epoch,
            pin.prefixes.clone(),
            at.plus_seconds(3600),
            at,
        )?;
        let mut next = intent.clone();
        next.table_uuid = pin.table_uuid.clone();
        next.base_snapshot = base_snapshot;
        next.schema_id = pin.schema_id;
        next.pin = Some(pin.clone());
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Write {
                warehouse,
                intent: next.clone(),
            },
        );
        let reply = self.wap_write_reply(id, &next)?;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn wap_write_prepared(
        &mut self,
        session: &str,
        operation: U128,
        body: &str,
        snapshot_id: &str,
        rows: &str,
        columns: &[String],
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP operation has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Write { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP write intent"));
        };
        if intent.prepared.is_some() {
            return Ok(Applied {
                changed: false,
                reply: self.wap_write_reply(id, &intent)?,
            });
        }
        let Some(pin) = &intent.pin else {
            return Err(invalid_state("The WAP write was not pinned."));
        };
        let snapshot: i64 = snapshot_id.parse().map_err(|_| {
            Error::new(ErrorCode::InvalidParameterValue, "Invalid WAP snapshot ID.")
        })?;
        let _rows: u64 = rows
            .parse()
            .map_err(|_| Error::new(ErrorCode::InvalidParameterValue, "Invalid WAP row count."))?;
        let parsed: Json = serde_json::from_str(body).map_err(|_| {
            Error::new(ErrorCode::InvalidParameterValue, "Invalid WAP commit body.")
        })?;
        let key = format!("shirokuma.op.{:032x}.0", id.0);
        let snapshot_json = &parsed["updates"][0]["snapshot"];
        let valid = snapshot_json["snapshot-id"].as_i64() == Some(snapshot)
            && snapshot_json["summary"][&key] == "wap"
            && snapshot_json["schema-id"].as_i64() == Some(i64::from(pin.schema_id))
            && snapshot_json["parent-snapshot-id"].as_i64() == intent.base_snapshot
            && parsed["requirements"].as_array().is_some_and(|reqs| {
                reqs.iter().any(|r| {
                    r["type"] == "assert-ref-snapshot-id"
                        && r["ref"] == "main"
                        && r["snapshot-id"].as_i64() == intent.base_snapshot
                }) && reqs.iter().any(|r| {
                    r["type"] == "assert-ref-snapshot-id"
                        && r["ref"] == intent.branch
                        && r["snapshot-id"].is_null()
                })
            })
            && parsed["updates"].as_array().is_some_and(|updates| {
                updates.iter().any(|u| {
                    u["action"] == "set-snapshot-ref"
                        && u["ref-name"] == intent.branch
                        && u["snapshot-id"].as_i64() == Some(snapshot)
                }) && !updates
                    .iter()
                    .any(|u| u["action"] == "set-snapshot-ref" && u["ref-name"] == "main")
            });
        if !valid {
            return self.fail_wap(
                id,
                op.epoch,
                Error::new(ErrorCode::CommitConflict, "Invalid WAP branch commit."),
                at,
                Some((intent.table, &intent.name)),
            );
        }
        if let Err(error) = self.check_wap_current(
            session,
            &intent.table_name,
            intent.table,
            &warehouse,
            true,
            true,
        ) {
            return self.fail_wap(id, op.epoch, error, at, Some((intent.table, &intent.name)));
        }
        let mut ledger = self.ledger.clone();
        let child = ledger.add_child(
            id,
            op.epoch,
            ChildSpec {
                target: ChildTarget::Table {
                    table_uuid: pin.table_uuid.clone(),
                },
                catalog: "default".into(),
                body: body.to_string(),
                idempotency_key: None,
            },
            None,
            None,
            at,
        )?;
        ledger.claim_send(id, op.epoch, child, None, at)?;
        let mut next = intent.clone();
        next.columns = columns.to_vec();
        next.prepared = Some(PreparedWrite {
            body: body.to_string(),
            snapshot_id: snapshot,
        });
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Write {
                warehouse,
                intent: next.clone(),
            },
        );
        let reply = self.wap_write_send_reply(id, &next)?;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn wap_audit_admit(
        &mut self,
        session: &str,
        operation: U128,
        _query_id: Option<U128>,
        sql: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let original = self.session(session)?.clone();
        let hash = wap_request_hash(self.catalog()?, "AUDIT WAP", sql, &original);
        if let Some(op) = self.ledger.operation(id).cloned() {
            if op.principal != principal || op.request_hash != hash {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Operation ID belongs to another request.",
                ));
            }
            if op.state.is_decided() {
                let reply = existing_reply(&op)
                    .ok_or_else(|| internal("the WAP audit has no recorded result"))?;
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            let Some(WapPending::Audit { warehouse, intent }) = self.wap.get(&id).cloned() else {
                return Err(internal("Missing WAP audit intent"));
            };
            return Ok(Applied {
                changed: false,
                reply: json!({
                    "kind": "wap_audit_read",
                    "operation": id_json(id),
                    "epoch": op.epoch,
                    "warehouse": warehouse,
                    "namespace": intent.namespace,
                    "table": intent.physical,
                    "table_uuid": intent.table_uuid,
                    "branch": intent.branch,
                    "snapshot_id": intent.snapshot_id.to_string(),
                }),
            });
        }
        self.usage.check_write().map_err(limit_error)?;
        let analysis = parse(sql)?;
        let Statement::Command(Command::WapAudit {
            name,
            table: table_name,
            expected_rows,
        }) = &analysis.statement
        else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected AUDIT WAP.",
            ));
        };
        let name = name.clone();
        let table_name = table_name.clone();
        let expected_rows = *expected_rows;
        let catalog = self.catalog()?;
        let (table, _) = shirokuma_sql::wap::authorize_table(catalog, &original, &table_name)?;
        shirokuma_sql::wap::check_supported_table(catalog, table)?;
        let candidate = catalog.wap_candidate(table, &name).ok_or_else(|| {
            Error::new(ErrorCode::ObjectNotFound, "WAP candidate does not exist.")
        })?;
        if !candidate.state.is_open() {
            return Err(invalid_state(
                "Only an unpublished WAP candidate can be audited.",
            ));
        }
        let table_uuid = candidate.table_uuid.clone();
        let branch = candidate.branch.clone();
        let snapshot_id = candidate.snapshot_id;
        let schema_id = candidate.schema_id;
        let (namespace, physical) = Self::wap_table_fields(catalog, table)?;
        self.check_physical_write(&physical)?;
        self.check_wap_candidate_idle(table, &name, id)?;
        let warehouse = self.usable_warehouse(session)?;
        let intent = WapAuditIntent {
            table,
            table_name,
            name,
            table_uuid,
            namespace,
            physical,
            branch,
            snapshot_id,
            schema_id,
            expected_rows,
        };
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: hash,
                kind: OperationKind::Wap,
                statement: Some("AUDIT WAP".into()),
                target_table: Some(intent.table_uuid.clone()),
                expected_version: i64::from(intent.schema_id),
            },
            at,
        )? {
            Begun::New { epoch } => epoch,
            Begun::Existing(_) => return Err(internal("Unexpected WAP audit replay")),
        };
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Audit {
                warehouse: warehouse.clone(),
                intent: intent.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: json!({
                "kind": "wap_audit_read",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "snapshot_id": intent.snapshot_id.to_string(),
            }),
        })
    }

    pub(super) fn wap_audit_result(
        &mut self,
        session: &str,
        operation: U128,
        epoch: u32,
        rows: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP audit has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Audit { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP audit intent"));
        };
        let actual: u64 = rows.parse().map_err(|_| {
            Error::new(ErrorCode::InvalidParameterValue, "Invalid audit row count.")
        })?;
        if let Err(error) = self.check_wap_current(
            session,
            &intent.table_name,
            intent.table,
            &warehouse,
            true,
            true,
        ) {
            return self.fail_wap(id, epoch, error, at, None);
        }
        let mut catalog = self.catalog()?.clone();
        let mut ledger = self.ledger.clone();
        let matched =
            catalog.wap_audit(intent.table, &intent.name, intent.expected_rows, actual)?;
        if matched {
            let stored = done_reply(id);
            ledger.finish_without_changes(id, epoch, Some(stored.to_string()), at)?;
            let profile = Self::wap_profile_read(&catalog.qualified_name(intent.table));
            let reply = Self::wap_done_with_profile(stored, Some(profile));
            self.catalog = Some(catalog);
            self.ledger = ledger;
            self.wap.remove(&id);
            Ok(Applied {
                changed: true,
                reply,
            })
        } else {
            let error = Error::new(
                ErrorCode::PolicyViolation,
                "The WAP candidate row count does not match EXPECT ROWS.",
            );
            let reply = error_reply(&error);
            ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
            self.catalog = Some(catalog);
            self.ledger = ledger;
            self.wap.remove(&id);
            Ok(Applied {
                changed: true,
                reply,
            })
        }
    }

    pub(super) fn wap_publish_admit(
        &mut self,
        session: &str,
        operation: U128,
        query_id: Option<U128>,
        sql: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let original = self.session(session)?.clone();
        let hash = wap_request_hash(self.catalog()?, "PUBLISH WAP", sql, &original);
        if let Some(op) = self.ledger.operation(id).cloned() {
            if op.principal != principal || op.request_hash != hash {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Operation ID belongs to another request.",
                ));
            }
            if op.state.is_decided() {
                let reply = existing_reply(&op)
                    .ok_or_else(|| internal("the WAP publish has no recorded result"))?;
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            let Some(WapPending::Publish { intent, .. }) = self.wap.get(&id).cloned() else {
                return Err(internal("Missing WAP publish intent"));
            };
            let reply = self.wap_publish_reply(id, &intent)?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        self.usage.check_write().map_err(limit_error)?;
        let analysis = parse(sql)?;
        let Statement::Command(Command::WapPublish {
            name,
            table: table_name,
        }) = &analysis.statement
        else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected PUBLISH WAP.",
            ));
        };
        let name = name.clone();
        let table_name = table_name.clone();
        let catalog = self.catalog()?;
        let (table, _) = shirokuma_sql::wap::authorize_table(catalog, &original, &table_name)?;
        shirokuma_sql::wap::check_supported_table(catalog, table)?;
        let candidate = catalog.wap_candidate(table, &name).ok_or_else(|| {
            Error::new(ErrorCode::ObjectNotFound, "WAP candidate does not exist.")
        })?;
        if candidate.state != WapState::Audited {
            return Err(invalid_state(
                "Only an audited WAP candidate can be published.",
            ));
        }
        let columns = candidate.columns.clone();
        let table_uuid = candidate.table_uuid.clone();
        let schema_id = candidate.schema_id;
        let base_snapshot = candidate.base_snapshot;
        let branch = candidate.branch.clone();
        let candidate_snapshot = candidate.snapshot_id;
        let (namespace, physical) = Self::wap_table_fields(catalog, table)?;
        self.check_physical_write(&physical)?;
        self.check_wap_candidate_idle(table, &name, id)?;
        let warehouse = self.usable_warehouse(session)?;
        let intent = WapPublishIntent {
            query_id,
            table,
            table_name,
            name,
            namespace: namespace.clone(),
            physical: physical.clone(),
            table_uuid,
            schema_id,
            base_snapshot,
            branch,
            candidate_snapshot,
            columns,
            pin: None,
            prepared: None,
        };
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: hash,
                kind: OperationKind::Wap,
                statement: Some("PUBLISH WAP".into()),
                target_table: Some(intent.table_uuid.clone()),
                expected_version: i64::from(intent.schema_id),
            },
            at,
        )? {
            Begun::New { epoch } => epoch,
            Begun::Existing(_) => return Err(internal("Unexpected WAP publish replay")),
        };
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Publish {
                warehouse: warehouse.clone(),
                intent: intent.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: json!({
                "kind": "wap_publish_inspect",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": namespace,
                "table": physical,
                "table_uuid": intent.table_uuid,
                "schema_id": intent.schema_id,
                "branch": intent.branch,
                "candidate_snapshot": intent.candidate_snapshot.to_string(),
                "base_snapshot": intent.base_snapshot.map(|v| v.to_string()),
            }),
        })
    }

    pub(super) fn wap_publish_pin(
        &mut self,
        session: &str,
        operation: U128,
        pin: &WapEnginePin,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP publish has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Publish { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP publish intent"));
        };
        if intent.pin.is_some() {
            return Ok(Applied {
                changed: false,
                reply: self.wap_publish_reply(id, &intent)?,
            });
        }
        let base = pin.snapshot()?;
        if pin.namespace != intent.namespace
            || pin.table != intent.physical
            || pin.table_uuid != intent.table_uuid
            || pin.schema_id != intent.schema_id
            || base != intent.base_snapshot
            || pin.prefixes.is_empty()
            || pin.prefixes.iter().any(String::is_empty)
        {
            return self.fail_wap(
                id,
                op.epoch,
                Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The table changed before the WAP candidate was published.",
                ),
                at,
                None,
            );
        }
        let mut ledger = self.ledger.clone();
        ledger.register_lease(
            id,
            op.epoch,
            pin.prefixes.clone(),
            at.plus_seconds(3600),
            at,
        )?;
        let mut next = intent.clone();
        next.pin = Some(pin.clone());
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Publish {
                warehouse,
                intent: next.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: self.wap_publish_reply(id, &next)?,
        })
    }

    fn wap_publish_reply(&self, id: OperationId, intent: &WapPublishIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let epoch = op.epoch;
        let warehouse = self
            .wap
            .get(&id)
            .map(|p| match p {
                WapPending::Publish { warehouse, .. } => warehouse.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if op.state == OperationState::Unknown
            || matches!(op.children.as_slice(), [c] if matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
        {
            return Ok(json!({
                "kind": "wap_publish_reconcile",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "base_snapshot": intent.base_snapshot.map(|v| v.to_string()),
                "candidate_snapshot": intent.candidate_snapshot.to_string(),
            }));
        }
        if let Some((body, _, _)) = &intent.prepared {
            return Ok(json!({
                "kind": "wap_publish_send",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "body": body,
            }));
        }
        let Some(pin) = &intent.pin else {
            return Ok(json!({
                "kind": "wap_publish_inspect",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "schema_id": intent.schema_id,
                "branch": intent.branch,
                "candidate_snapshot": intent.candidate_snapshot.to_string(),
                "base_snapshot": intent.base_snapshot.map(|v| v.to_string()),
            }));
        };
        Ok(json!({
            "kind": "wap_publish_prepare",
            "operation": id_json(id),
            "epoch": epoch,
            "warehouse": warehouse,
            "namespace": intent.namespace,
            "table": intent.physical,
            "table_uuid": intent.table_uuid,
            "schema_id": intent.schema_id,
            "branch": intent.branch,
            "candidate_snapshot": intent.candidate_snapshot.to_string(),
            "base_snapshot": intent.base_snapshot.map(|v| v.to_string()),
            "pin": pin,
        }))
    }

    pub(super) fn wap_publish_prepared(
        &mut self,
        session: &str,
        operation: U128,
        body: &str,
        snapshot_id: &str,
        timestamp_ms: i64,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP publish has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Publish { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP publish intent"));
        };
        if intent.prepared.is_some() {
            return Ok(Applied {
                changed: false,
                reply: self.wap_publish_reply(id, &intent)?,
            });
        }
        let Some(pin) = &intent.pin else {
            return Err(invalid_state("The WAP publish was not pinned."));
        };
        let snapshot: i64 = snapshot_id.parse().map_err(|_| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "Invalid publish snapshot ID.",
            )
        })?;
        let parsed: Json = serde_json::from_str(body).map_err(|_| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "Invalid WAP publish body.",
            )
        })?;
        let key = format!("shirokuma.op.{:032x}.0", id.0);
        let snap = &parsed["updates"][0]["snapshot"];
        let valid = snap["snapshot-id"].as_i64() == Some(snapshot)
            && snap["summary"][&key] == "wap-publish"
            && snap["schema-id"].as_i64() == Some(i64::from(intent.schema_id))
            && snap["parent-snapshot-id"].as_i64() == intent.base_snapshot
            && parsed["requirements"].as_array().is_some_and(|reqs| {
                reqs.iter()
                    .any(|r| r["type"] == "assert-table-uuid" && r["uuid"] == intent.table_uuid)
                    && reqs.iter().any(|r| {
                        r["type"] == "assert-ref-snapshot-id"
                            && r["ref"] == "main"
                            && r["snapshot-id"].as_i64() == intent.base_snapshot
                    })
                    && reqs.iter().any(|r| {
                        r["type"] == "assert-ref-snapshot-id"
                            && r["ref"] == intent.branch
                            && r["snapshot-id"].as_i64() == Some(intent.candidate_snapshot)
                    })
            })
            && parsed["updates"].as_array().is_some_and(|updates| {
                updates.iter().any(|u| {
                    u["action"] == "set-snapshot-ref"
                        && u["ref-name"] == "main"
                        && u["snapshot-id"].as_i64() == Some(snapshot)
                }) && updates
                    .iter()
                    .any(|u| u["action"] == "remove-snapshot-ref" && u["ref-name"] == intent.branch)
                    && updates.iter().any(|u| {
                        u["action"] == "remove-snapshots"
                            && u["snapshot-ids"].as_array().is_some_and(|a| {
                                a.iter()
                                    .any(|v| v.as_i64() == Some(intent.candidate_snapshot))
                            })
                    })
            });
        if !valid {
            return self.fail_wap(
                id,
                op.epoch,
                Error::new(ErrorCode::CommitConflict, "Invalid WAP publish commit."),
                at,
                None,
            );
        }
        if let Err(error) = self.check_wap_current(
            session,
            &intent.table_name,
            intent.table,
            &warehouse,
            true,
            true,
        ) {
            return self.fail_wap(id, op.epoch, error, at, None);
        }
        let mut ledger = self.ledger.clone();
        let child = ledger.add_child(
            id,
            op.epoch,
            ChildSpec {
                target: ChildTarget::Table {
                    table_uuid: pin.table_uuid.clone(),
                },
                catalog: "default".into(),
                body: body.to_string(),
                idempotency_key: None,
            },
            None,
            None,
            at,
        )?;
        ledger.claim_send(id, op.epoch, child, None, at)?;
        let mut next = intent.clone();
        next.prepared = Some((body.to_string(), snapshot, timestamp_ms));
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Publish {
                warehouse,
                intent: next.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: self.wap_publish_send_reply(id, &next)?,
        })
    }

    pub(super) fn wap_discard_admit(
        &mut self,
        session: &str,
        operation: U128,
        _query_id: Option<U128>,
        sql: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let original = self.session(session)?.clone();
        let hash = wap_request_hash(self.catalog()?, "DISCARD WAP", sql, &original);
        if let Some(op) = self.ledger.operation(id).cloned() {
            if op.principal != principal || op.request_hash != hash {
                return Err(Error::new(
                    ErrorCode::OperationIdConflict,
                    "Operation ID belongs to another request.",
                ));
            }
            if op.state.is_decided() {
                let reply = existing_reply(&op)
                    .ok_or_else(|| internal("the WAP discard has no recorded result"))?;
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            let Some(WapPending::Discard { intent, .. }) = self.wap.get(&id).cloned() else {
                return Err(internal("Missing WAP discard intent"));
            };
            return Ok(Applied {
                changed: false,
                reply: self.wap_discard_reply(id, &intent)?,
            });
        }
        let analysis = parse(sql)?;
        let Statement::Command(Command::WapDiscard {
            name,
            table: table_name,
        }) = &analysis.statement
        else {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected DISCARD WAP.",
            ));
        };
        let name = name.clone();
        let table_name = table_name.clone();
        let catalog = self.catalog()?;
        let (table, _) = shirokuma_sql::wap::authorize_table(catalog, &original, &table_name)?;
        let candidate = catalog.wap_candidate(table, &name).ok_or_else(|| {
            Error::new(ErrorCode::ObjectNotFound, "WAP candidate does not exist.")
        })?;
        if !candidate.state.is_open() {
            return Err(invalid_state(
                "Only an unpublished WAP candidate can be discarded.",
            ));
        }
        let table_uuid = candidate.table_uuid.clone();
        let branch = candidate.branch.clone();
        let candidate_snapshot = candidate.snapshot_id;
        let schema_id = candidate.schema_id;
        let (namespace, physical) = Self::wap_table_fields(catalog, table)?;
        self.check_physical_write(&physical)?;
        self.check_wap_candidate_idle(table, &name, id)?;
        let warehouse = self.usable_warehouse(session)?;
        let intent = WapDiscardIntent {
            table,
            table_name,
            name,
            namespace: namespace.clone(),
            physical: physical.clone(),
            table_uuid,
            branch,
            candidate_snapshot,
            prepared: None,
        };
        let mut ledger = self.ledger.clone();
        let epoch = match ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: hash,
                kind: OperationKind::Wap,
                statement: Some("DISCARD WAP".into()),
                target_table: Some(intent.table_uuid.clone()),
                expected_version: i64::from(schema_id),
            },
            at,
        )? {
            Begun::New { epoch } => epoch,
            Begun::Existing(_) => return Err(internal("Unexpected WAP discard replay")),
        };
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Discard {
                warehouse: warehouse.clone(),
                intent: intent.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: json!({
                "kind": "wap_discard_prepare",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": namespace,
                "table": physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "candidate_snapshot": intent.candidate_snapshot.to_string(),
            }),
        })
    }

    fn wap_discard_reply(&self, id: OperationId, intent: &WapDiscardIntent) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let epoch = op.epoch;
        let warehouse = self
            .wap
            .get(&id)
            .map(|p| match p {
                WapPending::Discard { warehouse, .. } => warehouse.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if op.state == OperationState::Unknown
            || matches!(op.children.as_slice(), [c] if matches!(c.state, ChildState::MaybeSent | ChildState::Unknown))
        {
            return Ok(json!({
                "kind": "wap_discard_reconcile",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "candidate_snapshot": intent.candidate_snapshot.to_string(),
            }));
        }
        if let Some(body) = &intent.prepared {
            return Ok(json!({
                "kind": "wap_discard_send",
                "operation": id_json(id),
                "epoch": epoch,
                "warehouse": warehouse,
                "namespace": intent.namespace,
                "table": intent.physical,
                "table_uuid": intent.table_uuid,
                "branch": intent.branch,
                "body": body,
            }));
        }
        Ok(json!({
            "kind": "wap_discard_prepare",
            "operation": id_json(id),
            "epoch": epoch,
            "warehouse": warehouse,
            "namespace": intent.namespace,
            "table": intent.physical,
            "table_uuid": intent.table_uuid,
            "branch": intent.branch,
            "candidate_snapshot": intent.candidate_snapshot.to_string(),
        }))
    }

    pub(super) fn wap_discard_prepared(
        &mut self,
        session: &str,
        operation: U128,
        body: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP discard has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let Some(WapPending::Discard { warehouse, intent }) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP discard intent"));
        };
        if intent.prepared.is_some() {
            return Ok(Applied {
                changed: false,
                reply: self.wap_discard_reply(id, &intent)?,
            });
        }
        let parsed: Json = serde_json::from_str(body).map_err(|_| {
            Error::new(
                ErrorCode::InvalidParameterValue,
                "Invalid WAP discard body.",
            )
        })?;
        let valid = parsed["requirements"].as_array().is_some_and(|reqs| {
            reqs.iter()
                .any(|r| r["type"] == "assert-table-uuid" && r["uuid"] == intent.table_uuid)
                && reqs.iter().any(|r| {
                    r["type"] == "assert-ref-snapshot-id"
                        && r["ref"] == intent.branch
                        && r["snapshot-id"].as_i64() == Some(intent.candidate_snapshot)
                })
        }) && parsed["updates"].as_array().is_some_and(|updates| {
            updates
                .iter()
                .any(|u| u["action"] == "remove-snapshot-ref" && u["ref-name"] == intent.branch)
                && updates.iter().any(|u| {
                    u["action"] == "remove-snapshots"
                        && u["snapshot-ids"].as_array().is_some_and(|a| {
                            a.iter()
                                .any(|v| v.as_i64() == Some(intent.candidate_snapshot))
                        })
                })
                && !updates
                    .iter()
                    .any(|u| u["action"] == "add-snapshot" || u["ref-name"] == "main")
        });
        if !valid {
            return self.fail_wap(
                id,
                op.epoch,
                Error::new(ErrorCode::CommitConflict, "Invalid WAP discard commit."),
                at,
                None,
            );
        }
        if let Err(error) = self.check_wap_current(
            session,
            &intent.table_name,
            intent.table,
            &warehouse,
            false,
            false,
        ) {
            return self.fail_wap(id, op.epoch, error, at, None);
        }
        let mut ledger = self.ledger.clone();
        let child = ledger.add_child(
            id,
            op.epoch,
            ChildSpec {
                target: ChildTarget::Table {
                    table_uuid: intent.table_uuid.clone(),
                },
                catalog: "default".into(),
                body: body.to_string(),
                idempotency_key: None,
            },
            None,
            None,
            at,
        )?;
        ledger.claim_send(id, op.epoch, child, None, at)?;
        let mut next = intent.clone();
        next.prepared = Some(body.to_string());
        self.ledger = ledger;
        self.wap.insert(
            id,
            WapPending::Discard {
                warehouse,
                intent: next.clone(),
            },
        );
        Ok(Applied {
            changed: true,
            reply: self.wap_discard_send_reply(id, &next)?,
        })
    }

    pub(super) fn wap_fail(
        &mut self,
        session: &str,
        operation: U128,
        epoch: u32,
        error: &Json,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let principal = session_principal(self, session)?;
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.epoch != epoch {
            return Err(invalid_state(
                "Another worker has taken over the operation.",
            ));
        }
        if op.principal != principal {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op)
                .ok_or_else(|| internal("the WAP operation has no recorded result"))?;
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let pending = self
            .wap
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP intent"))?;
        let code_text = error.get("code").and_then(Json::as_str).unwrap_or("");
        let code = shirokuma_core::ErrorCode::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == code_text)
            .unwrap_or(ErrorCode::CommitConflict);
        let message = error
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or("The WAP operation failed before send.");
        let release = match &pending {
            WapPending::Write { intent, .. } => Some((intent.table, intent.name.clone())),
            _ => None,
        };
        self.fail_wap(
            id,
            epoch,
            Error::new(code, message),
            at,
            release
                .as_ref()
                .map(|(table, name)| (*table, name.as_str())),
        )
    }

    pub(super) fn wap_reconcile_reply(
        &self,
        session: &str,
        id: OperationId,
        actor: U128,
    ) -> Result<Json> {
        let op = self
            .ledger
            .operation(id)
            .ok_or_else(|| internal("Missing WAP operation"))?;
        let warehouse = self.usable_warehouse(session)?;
        let pending = self
            .wap
            .get(&id)
            .ok_or_else(|| internal("Missing WAP intent"))?;
        let (wap_kind, namespace, table, table_uuid, branch, base_snapshot, candidate_snapshot) =
            match pending {
                WapPending::Write { intent, .. } => (
                    "write",
                    intent.namespace.clone(),
                    intent.physical.clone(),
                    intent
                        .pin
                        .as_ref()
                        .map(|p| p.table_uuid.clone())
                        .unwrap_or_else(|| intent.table_uuid.clone()),
                    intent.branch.clone(),
                    intent.base_snapshot,
                    None,
                ),
                WapPending::Publish { intent, .. } => (
                    "publish",
                    intent.namespace.clone(),
                    intent.physical.clone(),
                    intent.table_uuid.clone(),
                    intent.branch.clone(),
                    intent.base_snapshot,
                    Some(intent.candidate_snapshot),
                ),
                WapPending::Discard { intent, .. } => (
                    "discard",
                    intent.namespace.clone(),
                    intent.physical.clone(),
                    intent.table_uuid.clone(),
                    intent.branch.clone(),
                    None,
                    Some(intent.candidate_snapshot),
                ),
                WapPending::Audit { .. } => {
                    return Err(invalid_state(
                        "A WAP audit has no catalog commit to reconcile.",
                    ));
                }
            };
        Ok(json!({
            "kind": "reconcile_wap",
            "actor": actor,
            "operation": id_json(id),
            "epoch": op.epoch,
            "warehouse": warehouse,
            "wap_kind": wap_kind,
            "namespace": namespace,
            "table": table,
            "table_uuid": table_uuid,
            "branch": branch,
            "base_snapshot": base_snapshot.map(|v| v.to_string()),
            "candidate_snapshot": candidate_snapshot.map(|v| v.to_string()),
        }))
    }

    pub(super) fn reconcile_wap_operation(
        &mut self,
        session: &str,
        id: OperationId,
        ms: i64,
        actor: U128,
    ) -> Result<Option<Applied>> {
        let Some(op) = self.ledger.operation(id).cloned() else {
            return Ok(None);
        };
        if op.kind != OperationKind::Wap || op.state.is_decided() || !self.wap.contains_key(&id) {
            return Ok(None);
        }
        let unsent = op
            .children
            .iter()
            .all(|c| matches!(c.state, ChildState::Unsent | ChildState::Cancelled));
        if unsent {
            let abandoned = self.wap_abandon_unsent(id, ms)?;
            let mut rows = self.operation_rows(session, id)?;
            rows.changed = abandoned.changed;
            return Ok(Some(rows));
        }
        Ok(Some(Applied {
            changed: true,
            reply: self.wap_reconcile_reply(session, id, actor)?,
        }))
    }

    pub(super) fn wap_abandon_unsent(&mut self, id: OperationId, ms: i64) -> Result<Applied> {
        let at = Timestamp(ms.saturating_mul(1000));
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.kind != OperationKind::Wap || op.state != OperationState::Running {
            return Err(invalid_state(
                "Only a running WAP operation can be abandoned.",
            ));
        }
        let pending = self
            .wap
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP intent"))?;
        if op
            .children
            .iter()
            .any(|c| !matches!(c.state, ChildState::Unsent | ChildState::Cancelled))
        {
            return Err(invalid_state("A WAP child request may have been sent."));
        }
        let release = match &pending {
            WapPending::Write { intent, .. } => Some((intent.table, intent.name.clone())),
            _ => None,
        };
        self.fail_wap(
            id,
            op.epoch,
            Error::new(
                ErrorCode::CommitConflict,
                "The WAP operation was abandoned before send.",
            ),
            at,
            release
                .as_ref()
                .map(|(table, name)| (*table, name.as_str())),
        )
    }

    pub(super) fn wap_proof(
        &mut self,
        session: &str,
        operation: U128,
        epoch: u32,
        actor: Option<U128>,
        proof: &str,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = Timestamp(ms.saturating_mul(1000));
        let admin = actor.is_some();
        let op = self
            .ledger
            .operation(id)
            .cloned()
            .ok_or_else(|| internal("Missing WAP operation"))?;
        if op.epoch != epoch {
            return Err(invalid_state(
                "Another worker has taken over the operation.",
            ));
        }
        if let Some(actor) = actor {
            if self.admin_actor(session)? != actor {
                return Err(Error::new(
                    ErrorCode::InsufficientPrivileges,
                    "Administrator changed.",
                ));
            }
        } else if op.principal != session_principal(self, session)? {
            return Err(Error::new(
                ErrorCode::OperationIdConflict,
                "Operation ID belongs to another request.",
            ));
        }
        if op.state.is_decided() {
            let reply = existing_reply(&op).unwrap_or_else(unknown_reply);
            return Ok(Applied {
                changed: false,
                reply,
            });
        }
        let proof: ProofInput = serde_json::from_str(proof)
            .map_err(|_| Error::new(ErrorCode::InvalidParameterValue, "Invalid WAP proof."))?;
        let Some(pending) = self.wap.get(&id).cloned() else {
            return Err(internal("Missing WAP intent"));
        };
        let applied = match pending {
            WapPending::Write { intent, .. } => {
                self.wap_write_proof(id, &op, epoch, &intent, proof, at)
            }
            WapPending::Publish { intent, .. } => {
                self.wap_publish_proof(id, &op, epoch, &intent, proof, at)
            }
            WapPending::Discard { intent, .. } => {
                self.wap_discard_proof(id, &op, epoch, &intent, proof, at)
            }
            WapPending::Audit { .. } => Err(internal("Unexpected proof for WAP audit")),
        }?;
        if admin {
            let mut rows = self.operation_rows(session, id)?;
            rows.changed = applied.changed;
            return Ok(rows);
        }
        Ok(applied)
    }

    fn wap_write_proof(
        &mut self,
        id: OperationId,
        op: &shirokuma_core::operation::Operation,
        epoch: u32,
        intent: &WapWriteIntent,
        proof: ProofInput,
        at: Timestamp,
    ) -> Result<Applied> {
        let _ = op;
        match proof {
            ProofInput::Committed { version } => {
                let Some(pin) = &intent.pin else {
                    return Err(internal("Missing WAP write pin"));
                };
                let snapshot = intent
                    .prepared
                    .as_ref()
                    .map(|p| p.snapshot_id)
                    .ok_or_else(|| internal("Missing prepared WAP write"))?;
                if let Some(v) = &version {
                    let version_snapshot = v
                        .snapshot_id
                        .as_ref()
                        .and_then(parse_i64_json)
                        .ok_or_else(|| internal("Invalid WAP proof snapshot"))?;
                    if v.table_uuid != pin.table_uuid
                        || version_snapshot != snapshot
                        || v.schema_id != pin.schema_id
                    {
                        return Err(internal("WAP proof disagrees with the prepared branch"));
                    }
                }
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                ledger.record_committed(
                    id,
                    0,
                    CommittedVersion {
                        table_uuid: pin.table_uuid.clone(),
                        snapshot_id: Some(snapshot),
                        schema_id: pin.schema_id,
                    },
                    at,
                )?;
                ledger.settle(id, at)?;
                let stored = done_reply(id);
                ledger.set_result(id, stored.to_string())?;
                ledger.release_lease(id, at)?;
                catalog.commit_wap_write(
                    intent.table,
                    &intent.name,
                    id,
                    &pin.table_uuid,
                    pin.schema_id,
                    intent.base_snapshot,
                    &intent.branch,
                    snapshot,
                    &intent.columns,
                )?;
                let profile = Self::wap_profile_modified(
                    &catalog.qualified_name(intent.table),
                    &intent.columns,
                );
                let reply = Self::wap_done_with_profile(stored, Some(profile));
                let bytes = intent
                    .prepared
                    .as_ref()
                    .and_then(|p| serde_json::from_str::<Json>(&p.body).ok())
                    .and_then(|b| {
                        b["updates"][0]["snapshot"]["summary"]["added-files-size"]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok())
                    })
                    .unwrap_or(0);
                self.usage.add_storage(bytes);
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Rejected => {
                let error = Error::new(
                    ErrorCode::CommitConflict,
                    "The WAP branch commit was rejected.",
                );
                let reply = error_reply(&error);
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                ledger.record_rejected(id, epoch, 0, at)?;
                ledger.settle(id, at)?;
                ledger.set_result(id, reply.to_string())?;
                ledger.release_lease(id, at)?;
                catalog.release_wap_reservation(intent.table, id)?;
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Invalidated { .. } => {
                let error = Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The table main changed before the WAP write was committed.",
                );
                let reply = error_reply(&error);
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                ledger.record_proven_failure(id, 0, at)?;
                ledger.settle(id, at)?;
                ledger.set_result(id, reply.to_string())?;
                ledger.release_lease(id, at)?;
                catalog.release_wap_reservation(intent.table, id)?;
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Unknown => {
                let mut ledger = self.ledger.clone();
                ledger.mark_unknown(id, 0, at)?;
                ledger.settle(id, at)?;
                self.ledger = ledger;
                Ok(Applied {
                    changed: true,
                    reply: unknown_reply(),
                })
            }
        }
    }

    fn wap_publish_proof(
        &mut self,
        id: OperationId,
        op: &shirokuma_core::operation::Operation,
        epoch: u32,
        intent: &WapPublishIntent,
        proof: ProofInput,
        at: Timestamp,
    ) -> Result<Applied> {
        let _ = op;
        match proof {
            ProofInput::Committed { version } => {
                let Some((_, snapshot, timestamp_ms)) = &intent.prepared else {
                    return Err(internal("Missing prepared WAP publish"));
                };
                if let Some(v) = &version {
                    let version_snapshot = v
                        .snapshot_id
                        .as_ref()
                        .and_then(parse_i64_json)
                        .ok_or_else(|| internal("Invalid WAP publish proof snapshot"))?;
                    if v.table_uuid != intent.table_uuid
                        || version_snapshot != *snapshot
                        || v.schema_id != intent.schema_id
                    {
                        return Err(internal(
                            "WAP publish proof disagrees with the prepared publish",
                        ));
                    }
                }
                let timestamp_ms = version
                    .as_ref()
                    .and_then(|v| v.timestamp_ms)
                    .unwrap_or(*timestamp_ms);
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                ledger.record_committed(
                    id,
                    0,
                    CommittedVersion {
                        table_uuid: intent.table_uuid.clone(),
                        snapshot_id: Some(*snapshot),
                        schema_id: intent.schema_id,
                    },
                    at,
                )?;
                ledger.settle(id, at)?;
                let stored = done_reply(id);
                ledger.set_result(id, stored.to_string())?;
                ledger.release_lease(id, at)?;
                catalog.wap_published(intent.table, &intent.name)?;
                catalog.observe_table_commit(
                    Some(intent.table),
                    &intent.table_uuid,
                    Some(*snapshot),
                    intent.base_snapshot,
                    Some(timestamp_ms),
                )?;
                self.snapshot_visibility
                    .entry(intent.table)
                    .or_default()
                    .insert(*snapshot, at.0.div_euclid(1000));
                let profile = Self::wap_profile_modified(
                    &catalog.qualified_name(intent.table),
                    &intent.columns,
                );
                let reply = Self::wap_done_with_profile(stored, Some(profile));
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.usage.add_storage(0);
                if let Some(query) = intent.query_id {
                    self.statement_snapshots.insert(
                        query,
                        StatementSnapshot {
                            operation: U128(id.0),
                            namespace: intent.namespace.clone(),
                            table: intent.physical.clone(),
                            table_uuid: intent.table_uuid.clone(),
                            snapshot_id: *snapshot,
                            parent_snapshot_id: intent.base_snapshot,
                            schema_id: intent.schema_id,
                            timestamp_ms,
                        },
                    );
                }
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Rejected | ProofInput::Invalidated { .. } => {
                let error = Error::new(
                    ErrorCode::CommitConflict,
                    "The WAP candidate could not be published because the table main changed.",
                );
                let reply = error_reply(&error);
                let mut ledger = self.ledger.clone();
                if matches!(proof, ProofInput::Rejected) {
                    ledger.record_rejected(id, epoch, 0, at)?;
                } else {
                    ledger.record_proven_failure(id, 0, at)?;
                }
                ledger.settle(id, at)?;
                ledger.set_result(id, reply.to_string())?;
                ledger.release_lease(id, at)?;
                self.ledger = ledger;
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Unknown => {
                let mut ledger = self.ledger.clone();
                ledger.mark_unknown(id, 0, at)?;
                ledger.settle(id, at)?;
                self.ledger = ledger;
                Ok(Applied {
                    changed: true,
                    reply: unknown_reply(),
                })
            }
        }
    }

    fn wap_discard_proof(
        &mut self,
        id: OperationId,
        op: &shirokuma_core::operation::Operation,
        epoch: u32,
        intent: &WapDiscardIntent,
        proof: ProofInput,
        at: Timestamp,
    ) -> Result<Applied> {
        let _ = op;
        match proof {
            ProofInput::Committed { version } => {
                if let Some(v) = &version
                    && v.table_uuid != intent.table_uuid
                {
                    return Err(internal("WAP discard proof disagrees with the table"));
                }
                let mut ledger = self.ledger.clone();
                let mut catalog = self.catalog()?.clone();
                ledger.record_committed(
                    id,
                    0,
                    CommittedVersion {
                        table_uuid: intent.table_uuid.clone(),
                        snapshot_id: None,
                        schema_id: 0,
                    },
                    at,
                )?;
                ledger.settle(id, at)?;
                let reply = done_reply(id);
                ledger.set_result(id, reply.to_string())?;
                if ledger.operation(id).is_some_and(|o| o.lease.is_some()) {
                    ledger.release_lease(id, at)?;
                }
                catalog.wap_discarded(intent.table, &intent.name)?;
                self.ledger = ledger;
                self.catalog = Some(catalog);
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Rejected | ProofInput::Invalidated { .. } => {
                let error = Error::new(
                    ErrorCode::CommitConflict,
                    "The WAP candidate could not be discarded because its reference changed.",
                );
                let reply = error_reply(&error);
                let mut ledger = self.ledger.clone();
                if matches!(proof, ProofInput::Rejected) {
                    ledger.record_rejected(id, epoch, 0, at)?;
                } else {
                    ledger.record_proven_failure(id, 0, at)?;
                }
                ledger.settle(id, at)?;
                ledger.set_result(id, reply.to_string())?;
                if ledger.operation(id).is_some_and(|o| o.lease.is_some()) {
                    ledger.release_lease(id, at)?;
                }
                self.ledger = ledger;
                self.wap.remove(&id);
                Ok(Applied {
                    changed: true,
                    reply,
                })
            }
            ProofInput::Unknown => {
                let mut ledger = self.ledger.clone();
                ledger.mark_unknown(id, 0, at)?;
                ledger.settle(id, at)?;
                self.ledger = ledger;
                Ok(Applied {
                    changed: true,
                    reply: unknown_reply(),
                })
            }
        }
    }
}

fn wap_table_name(
    analysis: &shirokuma_sql::analyze::Analysis,
) -> Result<shirokuma_contracts::command::Name> {
    match &analysis.statement {
        Statement::Command(Command::WapWrite { table, .. }) => Ok(table.clone()),
        _ => Err(internal("Expected WRITE WAP")),
    }
}
