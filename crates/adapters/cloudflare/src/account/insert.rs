use super::*;

/// Physical version and operation-specific file prefixes read from the catalog before admission.
/// The snapshot id crosses the JS boundary as decimal text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertPin {
    pub namespace: String,
    pub table: String,
    pub table_uuid: String,
    pub schema_id: i32,
    pub snapshot_id: Option<String>,
    pub prefixes: Vec<String>,
}

pub(super) struct AdmittedInsert {
    pub sql: String,
    pub request: Json,
    pub warehouse: String,
    pub pin: InsertPin,
}

fn conflict() -> Error {
    Error::new(
        ErrorCode::OperationIdConflict,
        "Operation ID belongs to another request.",
    )
}

impl Account {
    pub(super) fn admit_insert(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        pin: Option<&InsertPin>,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let principal = principal_key(self.session(session)?.user);
        if let Some(op) = self.ledger.operation(id) {
            let saved = self.inserts.get(&id).ok_or_else(conflict)?;
            if op.principal != principal || saved.sql != sql {
                return Err(conflict());
            }
            return Ok(Applied {
                changed: false,
                reply: json!({"kind":"insert_state","epoch":op.epoch,"state":op.state.name(),"children":op.children.len()}),
            });
        }
        if !parse(sql)?.is_insert_values() {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "Expected INSERT INTO ... VALUES.",
            ));
        }
        let bound = self.bind(session, sql, operation, None)?;
        let req = &bound["request"];
        let warehouse = self.usable_warehouse(session)?;
        let binding = req["bindings"]
            .as_array()
            .filter(|b| b.len() == 1)
            .and_then(|b| b.first())
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::FeatureNotSupported,
                    "Expected a single physical target.",
                )
            })?;
        let Some(pin) = pin else {
            return Ok(Applied {
                changed: false,
                reply: json!({"kind":"inspect_insert","warehouse":warehouse,"namespace":binding["namespace"],"table":binding["table"]}),
            });
        };
        if binding["namespace"] != pin.namespace
            || binding["table"] != pin.table
            || binding["schema_id"]
                .as_i64()
                .is_some_and(|s| s != i64::from(pin.schema_id))
            || binding["snapshot_id"]
                .as_i64()
                .is_some_and(|s| Some(s.to_string()) != pin.snapshot_id)
            || pin.table_uuid.is_empty()
            || pin.prefixes.is_empty()
            || pin.prefixes.iter().any(String::is_empty)
            || pin
                .snapshot_id
                .as_ref()
                .is_some_and(|s| s.parse::<i64>().is_err())
        {
            return Err(Error::new(
                ErrorCode::CatalogVersionChanged,
                "The physical INSERT target changed.",
            ));
        }
        let now = Timestamp(ms.saturating_mul(1000));
        let request = req.to_string();
        let mut ledger = self.ledger.clone();
        let Begun::New { epoch } = ledger.begin(
            OperationRequest {
                id,
                principal,
                request_hash: request_hash(request.as_bytes()),
                kind: OperationKind::Data,
                statement: Some("INSERT".into()),
                target_table: Some(pin.table_uuid.clone()),
                expected_version: i64::from(pin.schema_id),
            },
            now,
        )?
        else {
            unreachable!()
        };
        self.inserts.insert(
            id,
            AdmittedInsert {
                sql: sql.into(),
                warehouse,
                pin: pin.clone(),
                request: req.clone(),
            },
        );
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"insert_state","epoch":epoch,"state":"RUNNING","children":0}),
        })
    }

    pub(super) fn lease_insert(
        &mut self,
        session: &str,
        operation: U128,
        expected: u32,
        ms: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let saved = self.inserts.get(&id).ok_or_else(conflict)?;
        let op = self.ledger.operation(id).ok_or_else(conflict)?;
        if op.principal != principal_key(self.session(session)?.user) {
            return Err(conflict());
        }
        if op.epoch != expected || !op.children.is_empty() {
            return Err(Error::new(
                ErrorCode::CommitConflict,
                "INSERT preparation was already claimed.",
            ));
        }
        let bound = self.bind(session, &saved.sql, operation, None)?;
        if bound["request"] != saved.request
            || self.usable_warehouse(session)? != saved.warehouse
        {
            return Err(conflict());
        }
        let now = Timestamp(ms.saturating_mul(1000));
        let mut ledger = self.ledger.clone();
        let epoch = ledger.take_over(id, now)?;
        ledger.register_lease(
            id,
            epoch,
            saved.pin.prefixes.clone(),
            now.plus_seconds(3600),
            now,
        )?;
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply: json!({"kind":"prepare_insert","epoch":epoch,"pin":saved.pin,"request":saved.request.to_string(),"warehouse":saved.warehouse}),
        })
    }
}
