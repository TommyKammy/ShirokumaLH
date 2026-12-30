//! A CLONE is one reservation, one independently proven registration per
//! physical table and one logical publication (including all grants).
use super::*;
use shirokuma_contracts::clone::{ClonePlan, CloneTable};
use shirokuma_core::catalog::{Catalog, CloneSpec, CreateOutcome, ObjectState, PublishOutcome};
use shirokuma_core::operation::{ChildSpec, ChildTarget, CommittedVersion};
use shirokuma_sql::{
    control::{physical_namespace, physical_table},
    names, time_travel,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CloneAction {
    Planned {
        plans: Vec<ClonePlan>,
    },
    Failed {
        code: String,
    },
    Proof {
        child: u32,
        confirmed: bool,
        rejected: bool,
    },
}

#[derive(Clone)]
pub(super) struct Reservation {
    user: ObjectId,
    identity: ExternalId,
    tables: Vec<(ObjectId, CloneTable)>,
    plans: Vec<ClonePlan>,
    next: usize,
}

impl Reservation {
    pub(super) fn reply(&self, id: OperationId, send: bool, actor: Option<U128>) -> Json {
        if self.plans.is_empty() {
            return json!({"kind":"plan_clone","operation":format_operation_id(id),
                "tables":self.tables.iter().map(|(_,t)|t).collect::<Vec<_>>()});
        }
        json!({"kind":"clone_step","operation":format_operation_id(id),"actor":actor,
            "child":self.next,"send":send,"table":self.tables[self.next].1,"plan":self.plans[self.next]})
    }

    fn claim(&self, id: OperationId, ledger: &mut Ledger, epoch: u32, at: Timestamp) -> Result<()> {
        let (object, t) = &self.tables[self.next];
        let plan = &self.plans[self.next];
        let child = ledger.add_child(
            id,
            epoch,
            ChildSpec {
                target: ChildTarget::NewTable {
                    object: *object,
                    namespace: t.target_namespace.clone(),
                    physical_name: t.target.clone(),
                },
                catalog: "registerTable".into(),
                body: json!({"table":t,"plan":plan}).to_string(),
                idempotency_key: None,
            },
            None,
            None,
            at,
        )?;
        ledger.claim_send(id, epoch, child, None, at)
    }
}

fn success(id: OperationId) -> Json {
    json!({"kind":"done","rows":ResultSet::status("Statement executed successfully."),"operation":format_operation_id(id)})
}

fn snapshot(p: &ClonePlan) -> Result<Option<i64>> {
    p.snapshot
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| internal("Invalid CLONE snapshot"))
}

fn publish_clone(
    catalog: &mut Catalog,
    id: OperationId,
    tables: &[(ObjectId, CloneTable)],
    plans: &[ClonePlan],
    at: Timestamp,
) -> Result<PublishOutcome> {
    if tables.len() != plans.len() {
        return Err(internal("Incomplete CLONE plan"));
    }
    let bindings: Vec<(ObjectId, &str, Option<i64>)> = tables
        .iter()
        .zip(plans)
        .map(|((target, _), p)| Ok((*target, p.uuid.as_str(), snapshot(p)?)))
        .collect::<Result<_>>()?;
    catalog.publish_clone(id, &bindings, at)
}

impl Account {
    pub(super) fn prepare_clone(
        &mut self,
        session: &str,
        operation: U128,
        sql: &str,
        seed: U128,
        now: i64,
    ) -> Result<Applied> {
        let Statement::Command(cmd) = parse(sql)?.statement else {
            return Err(internal("Expected CLONE"));
        };
        let Command::Clone {
            object_type,
            name,
            source,
            mode,
            selector,
            copy_grants,
        } = &cmd
        else {
            return Err(internal("Expected CLONE"));
        };
        let spec = CloneSpec {
            kind: names::object_kind(*object_type),
            source: names::object_name(source)?,
            target: names::object_name(name)?,
            mode: names::create_mode(*mode),
            copy_grants: *copy_grants,
        };
        let s = self.session(session)?;
        let mut catalog = self.catalog()?.clone();
        let id = OperationId(operation.0);
        let at = self.time(now);
        let mut ledger = self.ledger.clone();
        let request = OperationRequest {
            id,
            principal: principal_key(s.user),
            kind: OperationKind::CreateTable,
            request_hash: request_hash(
                format!(
                    "CLONE\0{sql}\0{:?}\0{:?}\0{:?}",
                    s.primary_role,
                    s.secondary_roles,
                    s.name_context()
                )
                .as_bytes(),
            ),
            statement: Some(statement_label(&cmd)),
            target_table: None,
            expected_version: 0,
        };
        let epoch = match ledger.begin(request, at)? {
            Begun::Existing(op) => {
                let reply = if op.state.is_decided() {
                    op.result
                        .and_then(|v| serde_json::from_str(&v).ok())
                        .ok_or_else(|| internal("Missing CLONE result"))?
                } else {
                    self.clones
                        .get(&id)
                        .ok_or_else(|| internal("Missing CLONE reservation"))?
                        .reply(id, false, None)
                };
                return Ok(Applied {
                    changed: false,
                    reply,
                });
            }
            Begun::New { epoch } => epoch,
        };
        let prepare = (|| -> Result<Option<Reservation>> {
            let mut ids = SeededIds {
                seed: seed.0,
                next: 0,
            };
            let outcome = catalog.clone_object(
                &catalog.principal(s),
                s.name_context(),
                Some(id),
                &spec,
                &mut ids,
                at,
            )?;
            if matches!(outcome, CreateOutcome::Existing(_)) {
                return Ok(None);
            }
            let mut tables = Vec::new();
            for o in catalog
                .objects()
                .filter(|o| o.state == ObjectState::Pending(id) && o.kind == ObjectKind::Table)
            {
                let src = o
                    .cloned_from
                    .ok_or_else(|| internal("Missing CLONE source"))?;
                let namespace = |t| {
                    catalog
                        .table_database(t)
                        .map(physical_namespace)
                        .ok_or_else(|| internal("Missing CLONE database"))
                };
                let history = selector
                    .as_deref()
                    .map(|sql| self.historical_read(s, src, time_travel::parse_selector(sql)?, now))
                    .transpose()?;
                tables.push((
                    o.id,
                    CloneTable {
                        namespace: namespace(src)?,
                        table: physical_table(src),
                        target_namespace: namespace(o.id)?,
                        target: physical_table(o.id),
                        evidence: format!("shirokuma.op.{:032x}.{}", id.0, tables.len()),
                        schema_id: catalog.published_schema(src),
                        history,
                    },
                ));
            }
            if tables.is_empty() {
                publish_clone(&mut catalog, id, &tables, &[], at)?;
                return Ok(None);
            }
            Ok(Some(Reservation {
                user: s.user,
                identity: catalog
                    .user_detail(s.user)
                    .ok_or_else(|| internal("Missing creator"))?
                    .external_id
                    .clone(),
                tables,
                plans: Vec::new(),
                next: 0,
            }))
        })();
        let reply = match prepare {
            Err(e) => {
                let r = error_json(&e);
                ledger.fail_before_send(id, epoch, Some(r.to_string()), at)?;
                r
            }
            Ok(None) => {
                let r = success(id);
                ledger.finish_without_changes(id, epoch, Some(r.to_string()), at)?;
                self.catalog = Some(catalog);
                r
            }
            Ok(Some(res)) => {
                let r = res.reply(id, false, None);
                self.clones.insert(id, res);
                self.catalog = Some(catalog);
                r
            }
        };
        ledger.purge(at);
        self.ledger = ledger;
        Ok(Applied {
            changed: true,
            reply,
        })
    }

    pub(super) fn step_clone(
        &mut self,
        session: &str,
        operation: U128,
        action: &CloneAction,
        actor: Option<U128>,
        now: i64,
    ) -> Result<Applied> {
        let id = OperationId(operation.0);
        let at = self.time(now);
        let mut res = self
            .clones
            .get(&id)
            .cloned()
            .ok_or_else(|| internal("Missing CLONE"))?;
        if let Some(actor) = actor
            && (self.admin_actor(session)? != actor
                || !matches!(
                    action,
                    CloneAction::Proof { .. } | CloneAction::Failed { .. }
                ))
        {
            return Err(Error::new(
                ErrorCode::InsufficientPrivileges,
                "Invalid reconciliation actor.",
            ));
        }
        let creator_valid = self
            .catalog()?
            .user_detail(res.user)
            .is_some_and(|u| u.external_id == res.identity)
            && (actor.is_some()
                || self
                    .sessions
                    .get(session)
                    .is_some_and(|s| s.user == res.user));
        let mut catalog = self.catalog()?.clone();
        let mut ledger = self.ledger.clone();
        let epoch = ledger
            .operation(id)
            .ok_or_else(|| internal("Missing CLONE operation"))?
            .epoch;
        let mut terminal = true;
        let denied = || {
            Error::new(
                ErrorCode::InsufficientPrivileges,
                "CLONE creator is unavailable.",
            )
        };
        let reply = match action {
            CloneAction::Planned { .. } | CloneAction::Failed { .. } if res.plans.is_empty() => {
                let validate = (|| -> Result<()> {
                    let CloneAction::Planned { plans } = action else {
                        let CloneAction::Failed { code } = action else {
                            unreachable!()
                        };
                        let code = match code.as_str() {
                            "TIME_TRAVEL_DATA_NOT_AVAILABLE" => {
                                ErrorCode::TimeTravelDataNotAvailable
                            }
                            "INVALID_PARAMETER_VALUE" => ErrorCode::InvalidParameterValue,
                            "CATALOG_VERSION_CHANGED" => ErrorCode::CatalogVersionChanged,
                            _ => ErrorCode::InternalError,
                        };
                        return Err(Error::new(
                            code,
                            "Could not prepare the selected CLONE version.",
                        ));
                    };
                    if !creator_valid {
                        return Err(denied());
                    }
                    if plans.len() != res.tables.len() {
                        return Err(internal("Incomplete CLONE plan"));
                    }
                    for ((target, _), p) in res.tables.iter().zip(plans) {
                        catalog.select_clone_schema(id, *target, p.schema_id)?;
                        shirokuma_sql::control::validate_clone_policy_names(&catalog, *target)?;
                    }
                    // Preflight authorization again before any physical side effects.
                    let mut preview = catalog.clone();
                    publish_clone(&mut preview, id, &res.tables, plans, at)?;
                    res.plans.clone_from(plans);
                    Ok(())
                })();
                if let Err(e) = validate {
                    let r = error_json(&e);
                    catalog.abandon(id)?;
                    ledger.fail_before_send(id, epoch, Some(r.to_string()), at)?;
                    r
                } else {
                    for p in &res.plans {
                        ledger.register_lease(
                            id,
                            epoch,
                            vec![format!("{}/", p.root)],
                            at.plus_seconds(3600),
                            at,
                        )?;
                        ledger.pin_clone_source(
                            id,
                            epoch,
                            (p.source_uuid.clone(), snapshot(p)?),
                        )?;
                    }
                    res.claim(id, &mut ledger, epoch, at)?;
                    terminal = false;
                    res.reply(id, true, actor)
                }
            }
            CloneAction::Proof {
                child,
                confirmed,
                rejected,
            } if *child as usize == res.next && !res.plans.is_empty() => {
                let p = &res.plans[res.next];
                if *confirmed {
                    ledger.record_committed(
                        id,
                        *child,
                        CommittedVersion {
                            table_uuid: p.uuid.clone(),
                            schema_id: p.schema_id,
                            snapshot_id: snapshot(p)?,
                        },
                        at,
                    )?;
                    res.next += 1;
                    let can_continue = res.next < res.tables.len() && creator_valid && {
                        let mut preview = catalog.clone();
                        publish_clone(&mut preview, id, &res.tables, &res.plans, at).is_ok()
                    };
                    if can_continue {
                        ledger.continue_clone(id)?;
                        res.claim(id, &mut ledger, epoch, at)?;
                        terminal = false;
                        res.reply(id, true, actor)
                    } else {
                        ledger.settle(id, at)?;
                        let publication = if !creator_valid {
                            Err(denied())
                        } else if res.next != res.tables.len() {
                            Err(Error::new(
                                ErrorCode::CatalogVersionChanged,
                                "CLONE source changed before publication.",
                            ))
                        } else {
                            publish_clone(&mut catalog, id, &res.tables, &res.plans, at)
                        };
                        let result = match publication {
                            Ok(PublishOutcome::Published { .. }) => {
                                for ((target, _), p) in res.tables.iter().zip(&res.plans) {
                                    ledger.register_published(
                                        p.uuid.clone(),
                                        super::columns::version(&catalog, *target, p.schema_id)?,
                                    );
                                    catalog.register_table_data(*target, &p.uuid, snapshot(p)?)?;
                                }
                                ledger.publish(id, at)?;
                                // Every child has committed and the catalog now owns its files.
                                // Keeping the root lease would hide later DROP garbage for an hour.
                                ledger.release_lease(id, at)?;
                                success(id)
                            }
                            Ok(PublishOutcome::Existing(_)) => {
                                ledger.abandon_publish(id, at)?;
                                success(id)
                            }
                            Err(e) => {
                                catalog.abandon(id)?;
                                ledger.abandon_publish(id, at)?;
                                error_json(&e)
                            }
                        };
                        ledger.set_result(id, result.to_string())?;
                        result
                    }
                } else if *rejected {
                    ledger.record_rejected(id, epoch, *child, at)?;
                    ledger.settle(id, at)?;
                    catalog.abandon(id)?;
                    let r = error_json(&Error::new(
                        ErrorCode::CatalogVersionChanged,
                        "CLONE registration failed.",
                    ));
                    ledger.set_result(id, r.to_string())?;
                    r
                } else {
                    terminal = false;
                    ledger.settle(id, at)?;
                    error_json(&Error::new(
                        ErrorCode::OperationOutcomeUnknown,
                        "CLONE requires catalog evidence.",
                    ))
                }
            }
            _ => return Err(internal("Unexpected CLONE step")),
        };
        if terminal {
            self.clones.remove(&id);
        } else {
            if reply["send"] == true {
                let (target, t) = &res.tables[res.next];
                let p = &res.plans[res.next];
                self.gc_owned
                    .insert(*target, (t.target_namespace.clone(), p.uuid.clone()));
                self.gc_roots.insert(p.root.clone());
            }
            self.clones.insert(id, res);
        }
        self.catalog = Some(catalog);
        self.ledger = ledger;
        if actor.is_some() && reply["kind"] != "clone_step" {
            let mut status = self.operation_rows(session, id)?;
            status.changed = true;
            return Ok(status);
        }
        Ok(Applied {
            changed: true,
            reply,
        })
    }
}
