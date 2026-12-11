//! Admission of an unpublished, new-table CTAS. The engine plan stays opaque across JS
//! so Iceberg snapshot IDs never pass through a floating point JSON number.
use super::*;
use shirokuma_contracts::command::{ColumnDef, CreateMode};
use shirokuma_sql::parser::parse_ctas;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CtasInput {
    request: String,
    plan: String,
    columns: Vec<CtasColumn>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CtasColumn {
    name: String,
    logical_type: String,
    nullable: bool,
}

pub(super) struct CtasIntent {
    input: CtasInput,
    pending: PendingTable,
    warehouse: String,
}

impl CtasIntent {
    fn reply(&self) -> Json {
        let mut table = pending_json(&self.pending);
        table["row_identity"] = json!(true);
        json!({"kind":"ctas_reserved", "plan":self.input.plan, "pending":table, "warehouse":self.warehouse})
    }
}

impl Account {
    /// CTAS is object creation: the primary role must authorize the source SELECT.
    pub(super) fn bind_ctas_select(&self, session: &Session, select: &str) -> Result<Json> {
        let statement = parse(select)?.statement;
        let mut primary = session.clone();
        primary.secondary_roles = shirokuma_core::session::SecondaryRoles::None;
        let Bound::Request(mut request) =
            shirokuma_sql::bind::bind(self.catalog()?, &primary, &statement, None)?
        else {
            return Err(internal("Expected a CTAS read request"));
        };
        if primary != *session {
            // Policies evaluate in the actual invoker context after checking read privileges.
            let Bound::Request(invoker) =
                shirokuma_sql::bind::bind(self.catalog()?, session, &statement, None)?
            else {
                return Err(internal("Expected a CTAS invoker binding"));
            };
            request = invoker;
        }
        Ok(json!(request))
    }

    pub(super) fn admit_ctas(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        seed: U128,
        now: i64,
        input: Option<&CtasInput>,
    ) -> Result<Applied> {
        let (name, select) = parse_ctas(sql)?;
        let mut original = self.session(session)?.clone();
        let id = OperationId(operation.0);
        let at = Timestamp(now.saturating_mul(1000));
        let mut ledger = self.ledger.clone();
        let req = OperationRequest {
            id,
            principal: principal_key(original.user),
            kind: OperationKind::CreateTable,
            request_hash: request_hash(format!("CTAS\0{sql}\0{original:?}").as_bytes()),
            statement: Some("CREATE TABLE AS SELECT".into()),
            target_table: None,
            expected_version: 0,
        };
        let epoch = match ledger.begin(req, at)? {
            Begun::Existing(op) => {
                let reply = if op.state.is_decided() {
                    serde_json::from_str(
                        op.result
                            .as_deref()
                            .ok_or_else(|| internal("Missing CTAS result"))?,
                    )
                    .map_err(|_| internal("Invalid CTAS result"))?
                } else {
                    self.ctas
                        .get(&id)
                        .ok_or_else(|| internal("Missing CTAS reservation"))?
                        .reply()
                };
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            Begun::New { epoch } => epoch,
        };
        let admitted = (|| {
            self.usage.check_write().map_err(limit_error)?;
            let warehouse = self.usable_warehouse(session)?;
            let request = self.bind_ctas_select(&original, &select)?.to_string();
            let Some(input) = input else {
                return Ok(Applied {
                    changed: false,
                    reply: json!({"kind":"inspect_ctas","warehouse":warehouse,"request":request}),
                });
            };
            if input.request != request {
                return Err(Error::new(
                    ErrorCode::CatalogVersionChanged,
                    "The CTAS query binding changed during planning.",
                ));
            }
            if input.columns.is_empty() {
                return Err(Error::new(
                    ErrorCode::InvalidParameterValue,
                    "CTAS needs an output column.",
                ));
            }
            let columns = input
                .columns
                .iter()
                .map(|c| ColumnDef {
                    name: c.name.clone(),
                    data_type: c.logical_type.clone(),
                    nullable: c.nullable,
                    default: None,
                    comment: None,
                    masking: None,
                })
                .collect();
            let time = self.time(now);
            let mut ids = SeededIds {
                seed: seed.0,
                next: 1,
            };
            let mut control = Control {
                catalog: self
                    .catalog
                    .as_mut()
                    .ok_or_else(|| internal("Missing catalog"))?,
                session: &mut original,
                ids: &mut ids,
                now: time,
            };
            let Outcome::CreateTable(pending) = control.execute(
                &Command::CreateTable {
                    mode: CreateMode::Create,
                    name,
                    columns,
                    comment: None,
                },
                id,
            )?
            else {
                return Err(internal("Expected an unpublished CTAS table"));
            };
            let intent = CtasIntent {
                input: input.clone(),
                pending,
                warehouse,
            };
            let reply = intent.reply();
            self.ctas.insert(id, intent);
            Ok(Applied {
                changed: true,
                reply,
            })
        })();
        let applied = match admitted {
            Ok(a) if !a.changed => return Ok(a),
            Ok(a) => a,
            Err(e) => {
                let reply = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(reply.to_string()), at)?;
                Applied {
                    changed: true,
                    reply,
                }
            }
        };
        ledger.purge(at);
        self.ledger = ledger;
        Ok(applied)
    }
}
