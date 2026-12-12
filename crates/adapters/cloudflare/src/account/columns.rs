use super::*;
use shirokuma_core::operation::{ChildSpec, ChildTarget, CommittedVersion, OperationState};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnPlan {
    table_uuid: String,
    base_schema_id: i32,
    schema_id: i32,
    added_field_id: Option<u32>,
}

fn unknown() -> Error {
    Error::new(
        ErrorCode::OperationOutcomeUnknown,
        "The column change requires reconciliation.",
    )
}
impl Account {
    pub(super) fn check_column_target(&self, session: &str, cmd: &Command) -> Result<()> {
        let Command::AlterColumns { table: name, .. } = cmd else {
            return Err(internal("Expected column change"));
        };
        let s = self.session(session)?;
        let c = self.catalog()?;
        let p = c.principal(s);
        let table = c.resolve(
            &p,
            ObjectKind::Table,
            s.name_context(),
            &shirokuma_sql::names::object_name(name)?,
        )?;
        c.check_privilege(&p, table, shirokuma_core::privilege::Privilege::Ownership)?;
        self.check_physical_write(&shirokuma_sql::control::physical_table(table))?;
        if self.pending_columns.values().any(|v| v.table == table) {
            return Err(unknown());
        }
        Ok(())
    }

    pub(super) fn pending_column_reply(&self, session: &str, id: OperationId) -> Result<Applied> {
        let pending = self
            .pending_columns
            .get(&id.0)
            .ok_or_else(|| internal("Missing column intent"))?;
        Ok(Applied {
            changed: false,
            reply: json!({"kind":"column_step","warehouse":self.usable_warehouse(session)?,
            "pending":pending_columns_json(pending),"plan":self.column_plans.get(&id)}),
        })
    }

    pub(super) fn claim_columns(
        &mut self,
        id: OperationId,
        plan: Option<&ColumnPlan>,
        failure: Option<&Json>,
        now: Timestamp,
    ) -> Result<Applied> {
        let pending = self.pending_columns.get(&id.0).ok_or_else(unknown)?;
        if self.column_plans.contains_key(&id) {
            return Err(unknown());
        }
        let mut ledger = self.ledger.clone();
        let epoch = ledger.operation(id).ok_or_else(unknown)?.epoch;
        let mut catalog = self.catalog()?.clone();
        let mut reply = json!({"kind":"column_claim"});
        let check = || -> Result<()> {
            catalog.validate_column_send(id)?;
            self.check_physical_write(&pending.physical)?;
            let p = plan
                .ok_or_else(|| Error::new(ErrorCode::InvalidState, "Column preparation failed"))?;
            if pending
                .expected_schema
                .is_some_and(|base| base != p.base_schema_id)
            {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "Column base changed",
                ));
            }
            Ok(())
        };
        if let Err(e) = check() {
            reply = failure
                .map(|err| json!({"error":err}))
                .unwrap_or_else(|| error_json(&e));
            ledger.fail_before_send(id, epoch, Some(reply.to_string()), now)?;
            catalog.abandon_column_change(id, None)?;
            self.pending_columns.remove(&id.0);
        } else if let Some(p) = plan {
            ledger.pin_schema_change(id, &p.table_uuid, p.base_schema_id)?;
            if pending.expected_schema.is_none() {
                catalog.record_published_schema(pending.table, p.base_schema_id)?;
            }
            if p.schema_id == p.base_schema_id {
                ledger.ready_without_children(id, epoch, now)?;
            } else {
                ledger.add_child(
                    id,
                    epoch,
                    ChildSpec {
                        target: ChildTarget::Table {
                            table_uuid: p.table_uuid.clone(),
                        },
                        catalog: "iceberg".into(),
                        body: json!({"pending":pending_columns_json(pending),"plan":p}).to_string(),
                        idempotency_key: None,
                    },
                    None,
                    None,
                    now,
                )?;
                ledger.claim_send(id, epoch, 0, None, now)?;
            }
            self.column_plans.insert(id, p.clone());
        }
        self.catalog = Some(catalog);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn column_proof(
        &mut self,
        session: &str,
        id: OperationId,
        proof: Option<&ColumnPlan>,
        now: Timestamp,
    ) -> Result<Applied> {
        let plan = self.column_plans.get(&id).ok_or_else(unknown)?;
        let mut ledger = self.ledger.clone();
        let mut catalog = self.catalog()?.clone();
        let state = ledger.operation(id).ok_or_else(unknown)?.state;
        // Even a previously proven commit must still match the current physical schema.
        if state == OperationState::PhysicallyChangedUnpublished
            && plan.schema_id != plan.base_schema_id
            && proof != Some(plan)
        {
            return Err(unknown());
        }
        if matches!(state, OperationState::Running | OperationState::Unknown) {
            if proof != Some(plan) {
                ledger.mark_unknown(id, 0, now)?;
                ledger.settle(id, now)?;
                self.ledger = ledger;
                return Ok(Applied {
                    changed: true,
                    reply: error_json(&unknown()),
                });
            }
            ledger.record_committed(
                id,
                0,
                CommittedVersion {
                    table_uuid: plan.table_uuid.clone(),
                    schema_id: plan.schema_id,
                    snapshot_id: None,
                },
                now,
            )?;
            ledger.settle(id, now)?;
        }
        let reply = match self
            .session(session)
            .and_then(|_| catalog.publish_column_change(id, plan.schema_id, plan.added_field_id))
        {
            Ok(()) => {
                let reply = json!({"kind":"done","rows":ResultSet::status("Statement executed successfully."),"operation":format_operation_id(id)});
                ledger.set_result(id, reply.to_string())?;
                ledger.publish(id, now)?;
                self.pending_columns.remove(&id.0);
                self.column_plans.remove(&id);
                reply
            }
            Err(e) => {
                if state != OperationState::PhysicallyChangedUnpublished {
                    ledger.abandon_publish(id, now)?;
                }
                error_json(&e)
            }
        };
        self.ledger = ledger;
        self.catalog = Some(catalog);
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}
