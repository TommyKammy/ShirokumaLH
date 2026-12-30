//! Single-owner local SQL batch. The journal directory belongs to one catalog
//! and one trusted caller. Do not expire snapshots while recovery is pending.
use super::*;
use shirokuma_core::id::OperationId;
use shirokuma_sql::session_batch;
use std::{collections::BTreeMap, fs, io::Write, path::Path};

#[derive(Serialize, Deserialize)]
struct Target {
    namespace: String,
    table: String,
    uuid: String,
    snapshot: i64,
    body: CommitBody,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    request: serde_json::Value,
    targets: Vec<Target>,
}

fn unknown() -> EngineError {
    EngineError::new(
        ErrorCode::OperationOutcomeUnknown,
        "Retain the original atomic SQL journal and operation ID",
    )
}

fn group(lines: &[String]) -> Result<BTreeMap<String, Vec<String>>> {
    let invalid = || {
        EngineError::unsupported("Expected BEGIN, point writes on 2-16 tables, COMMIT or ROLLBACK")
    };
    if !(4..=66).contains(&lines.len())
        || !lines[0].trim().eq_ignore_ascii_case("BEGIN")
        || !matches!(
            lines.last().unwrap().trim().to_ascii_uppercase().as_str(),
            "COMMIT" | "ROLLBACK"
        )
    {
        return Err(invalid());
    }
    let mut groups = BTreeMap::<String, Vec<String>>::new();
    for sql in &lines[1..lines.len() - 1] {
        if sql.len() > 2048 {
            return Err(invalid());
        }
        let tokens = shirokuma_sql::lexer::tokenize(sql).map_err(|_| invalid())?;
        let parts = session_batch::direct_name(&tokens).ok_or_else(invalid)?;
        if parts.len() != 1 {
            return Err(invalid());
        }
        groups
            .entry(parts[0].clone())
            .or_default()
            .push(sql.clone());
    }
    if !(2..=16).contains(&groups.len()) {
        return Err(invalid());
    }
    Ok(groups)
}

impl Engine {
    /// One local SQL transaction as separate statements. Supply pre-authorized
    /// bindings and a private existing directory on durable local storage.
    /// Retry the identical request with the same UUID after interruption.
    /// Returns the published snapshots in logical name order, empty on rollback.
    pub async fn execute_atomic_sql(
        &self,
        lines: &[String],
        scope: &StatementScope,
        op: OperationId,
        dir: &Path,
    ) -> Result<Vec<i64>> {
        let groups = group(lines)?;
        let path = dir.join(format!("{:032x}.json", op.0));
        let request = serde_json::json!([format!("{:032x}", op.0), lines, scope]);
        let journal = match fs::read(&path) {
            Ok(bytes) => {
                let j: Journal = serde_json::from_slice(&bytes).map_err(|_| unknown())?;
                if j.request != request || j.targets.len() != groups.len() {
                    return Err(EngineError::new(
                        ErrorCode::CommitConflict,
                        "Atomic operation already assigned",
                    ));
                }
                j
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut targets = Vec::new();
                let mut seen = std::collections::BTreeSet::new();
                let rollback = lines
                    .last()
                    .unwrap()
                    .trim()
                    .eq_ignore_ascii_case("ROLLBACK");
                for (name, sql) in groups {
                    let plan = session_batch::plan(&sql)
                        .map_err(|_| EngineError::unsupported("Invalid point transaction"))?;
                    let matches: Vec<_> =
                        scope.bindings.iter().filter(|b| b.name == name).collect();
                    let [binding] = matches.as_slice() else {
                        return Err(EngineError::unsupported("Expected one binding per table"));
                    };
                    if plan.deferred
                        || plan.read
                        || plan.table != name
                        || !seen.insert((&binding.namespace, &binding.table))
                    {
                        return Err(EngineError::unsupported("Ambiguous transaction target"));
                    }
                    let single = StatementScope {
                        bindings: vec![(*binding).clone()],
                        security: scope.security.clone(),
                        ..Default::default()
                    };
                    // A standalone INSERT uses normal SQL append semantics. Never
                    // turn an insert into a silent no-op on a matched key.
                    let mut normalized;
                    let statement = if plan.insert_check.is_some() && !plan.keys.is_empty() {
                        if sql.len() != 1 {
                            return Err(EngineError::unsupported(
                                "Use a standalone INSERT per table",
                            ));
                        }
                        normalized = sql[0].clone();
                        for token in shirokuma_sql::lexer::tokenize(&sql[0])
                            .map_err(|_| EngineError::unsupported("Invalid INSERT"))?
                        {
                            if matches!(token.kind, shirokuma_sql::lexer::Kind::Word(_)) {
                                normalized[token.start..token.end].make_ascii_uppercase();
                            }
                        }
                        &normalized
                    } else {
                        &plan.sql
                    };
                    if rollback {
                        continue;
                    }
                    let proof = Evidence {
                        operation: op,
                        child: targets.len() as u32,
                    };
                    let Prepared::Write(w) =
                        self.prepare_scoped(statement, &single, Some(proof)).await?
                    else {
                        return Err(EngineError::unsupported("Expected a write"));
                    };
                    let (Some(snapshot), Some(body)) = (w.snapshot_id, w.body) else {
                        return Err(EngineError::unsupported(
                            "Expected a changed snapshot per table",
                        ));
                    };
                    targets.push(Target {
                        namespace: w.namespace,
                        table: w.table,
                        uuid: w.table_uuid,
                        snapshot,
                        body,
                    });
                }
                if rollback {
                    return Ok(vec![]);
                }
                let j = Journal { request, targets };
                let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| unknown())?;
                file.write_all(&serde_json::to_vec(&j)?)
                    .and_then(|_| file.as_file().sync_all())
                    .map_err(|_| unknown())?;
                file.persist_noclobber(&path).map_err(|_| unknown())?;
                j
            }
            Err(_) => return Err(unknown()),
        };
        // Also sync when resuming an interruption after publication of the
        // journal name but before the directory sync.
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| unknown())?;
        self.publish_sql(&journal, op).await
    }

    /// Reconstruct publication metadata only from the confirmed journal.
    pub fn atomic_publication(
        op: OperationId,
        dir: &Path,
        confirmed: &[i64],
    ) -> Result<Vec<serde_json::Value>> {
        let bytes = fs::read(dir.join(format!("{:032x}.json", op.0))).map_err(|_| unknown())?;
        let journal: Journal = serde_json::from_slice(&bytes).map_err(|_| unknown())?;
        if journal.targets.len() != confirmed.len() {
            return Err(unknown());
        }
        journal.targets.iter().zip(confirmed).map(|(t,id)|{
            let snapshot=t.body.updates.as_array().and_then(|a|a.iter().find_map(|u|u.get("snapshot"))).ok_or_else(unknown)?;
            if snapshot["snapshot-id"].as_i64()!=Some(*id) {return Err(unknown())}
            let parent=snapshot["parent-snapshot-id"].as_i64().map(|n|n.to_string());
            let at=snapshot["timestamp-ms"].as_i64().ok_or_else(unknown)?;
            Ok(serde_json::json!({"namespace":t.namespace,"schema":snapshot["schema-id"].as_i64().ok_or_else(unknown)?,"table":t.table.strip_prefix("t_").ok_or_else(unknown)?,"uuid":t.uuid,"snapshot":id.to_string(),"parent":parent,"at":at}))
        }).collect()
    }

    /// Resolve a previously submitted COMMIT from a private journal. This
    /// path never prepares SQL again. Missing or incomplete records are unknown.
    pub async fn resume_atomic_sql(
        &self,
        scope: &StatementScope,
        op: OperationId,
        dir: &Path,
    ) -> Result<Vec<i64>> {
        let path = dir.join(format!("{:032x}.json", op.0));
        let bytes = fs::read(path).map_err(|_| unknown())?;
        let journal: Journal = serde_json::from_slice(&bytes).map_err(|_| unknown())?;
        let lines: Vec<String> =
            serde_json::from_value(journal.request[1].clone()).map_err(|_| unknown())?;
        if journal.request != serde_json::json!([format!("{:032x}", op.0), lines, scope]) {
            return Err(EngineError::new(
                ErrorCode::CommitConflict,
                "Restore original atomic SQL context",
            ));
        }
        let groups = group(&lines).map_err(|_| unknown())?;
        if !lines.last().unwrap().trim().eq_ignore_ascii_case("COMMIT")
            || groups.len() != journal.targets.len()
            || groups.keys().zip(&journal.targets).any(|(name, t)| {
                !scope
                    .bindings
                    .iter()
                    .any(|b| &b.name == name && b.namespace == t.namespace && b.table == t.table)
            })
        {
            return Err(unknown());
        }
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| unknown())?;
        self.publish_sql(&journal, op).await
    }

    async fn confirmed_sql(&self, j: &Journal, op: OperationId) -> Result<bool> {
        let mut count = 0;
        for (child, t) in j.targets.iter().enumerate() {
            let evidence = Evidence {
                operation: op,
                child: child as u32,
            };
            if let Some(v) = self
                .find_evidence(&t.namespace, &t.table, &evidence)
                .await
                .map_err(|_| unknown())?
            {
                if v.table_uuid != t.uuid || v.snapshot_id != Some(t.snapshot) {
                    return Err(unknown());
                }
                count += 1;
            }
        }
        if count > 0 && count != j.targets.len() {
            return Err(unknown());
        }
        Ok(count > 0)
    }

    async fn publish_sql(&self, j: &Journal, op: OperationId) -> Result<Vec<i64>> {
        let ids = j.targets.iter().map(|t| t.snapshot).collect();
        if self.confirmed_sql(j, op).await? {
            return Ok(ids);
        }
        // Replay only the original snapshot IDs and original Iceberg CAS requirements.
        let changes = j
            .targets
            .iter()
            .map(|t| {
                serde_json::json!({
                    "identifier":{"namespace":[t.namespace],"name":t.table},
                    "requirements":t.body.requirements,"updates":t.body.updates
                })
            })
            .collect();
        let response = self.rest.commit_tables(changes).await.ok();
        if let Err(err) = check_atomic_response(response)
            && !self.confirmed_sql(j, op).await?
        {
            return Err(err);
        }
        Ok(ids)
    }
}

/// Single transaction on a trusted native connection. Reads overlay the
/// deferred point changes on current committed data (not snapshot isolation).
pub struct AtomicSession<'a> {
    engine: &'a Engine,
    scope: &'a StatementScope,
    dir: &'a Path,
    operation: OperationId,
    writes: Vec<String>,
    tables: BTreeMap<String, Vec<String>>,
    state: State,
}
#[derive(PartialEq)]
enum State {
    New,
    Open,
    Failed,
    Pending,
    Closed,
}
pub enum AtomicReply {
    Buffered,
    Rows(Box<StatementResult>),
    Committed(Vec<i64>),
    RolledBack,
}

impl<'a> AtomicSession<'a> {
    pub fn new(
        engine: &'a Engine,
        scope: &'a StatementScope,
        dir: &'a Path,
        operation: OperationId,
    ) -> Self {
        Self {
            engine,
            scope,
            dir,
            operation,
            writes: vec![],
            tables: BTreeMap::new(),
            state: State::New,
        }
    }

    /// Use a fresh operation ID per transaction. Once COMMIT starts, only
    /// COMMIT can be repeated. For a new process use Engine::resume_atomic_sql.
    pub async fn execute(&mut self, sql: &str) -> Result<AtomicReply> {
        let cmd = sql.trim().strip_suffix(';').unwrap_or(sql.trim()).trim();
        let invalid = || EngineError::unsupported("Invalid atomic session statement or state");
        if self.state == State::New && cmd.eq_ignore_ascii_case("BEGIN") {
            if self
                .dir
                .join(format!("{:032x}.json", self.operation.0))
                .try_exists()
                .map_err(|_| unknown())?
            {
                return Err(EngineError::new(
                    ErrorCode::CommitConflict,
                    "Recover the original transaction",
                ));
            }
            self.state = State::Open;
            self.writes.push("BEGIN".into());
            return Ok(AtomicReply::Buffered);
        }
        if matches!(self.state, State::Open | State::Failed) && cmd.eq_ignore_ascii_case("ROLLBACK")
        {
            self.state = State::Closed;
            return Ok(AtomicReply::RolledBack);
        }
        if matches!(self.state, State::Open | State::Pending) && cmd.eq_ignore_ascii_case("COMMIT")
        {
            if self.state == State::Open {
                if self.tables.len() < 2 {
                    self.state = State::Failed;
                    return Err(invalid());
                }
                self.writes.push("COMMIT".into());
                self.state = State::Pending;
            }
            let result = self
                .engine
                .execute_atomic_sql(&self.writes, self.scope, self.operation, self.dir)
                .await;
            if !matches!(&result,Err(e) if e.code==ErrorCode::OperationOutcomeUnknown) {
                self.state = State::Closed
            }
            return result.map(AtomicReply::Committed);
        }
        if self.state != State::Open {
            return Err(invalid());
        }
        self.state = State::Failed;
        if cmd.len() > 2048 {
            return Err(invalid());
        }
        let one = cmd.to_string();
        let first = session_batch::plan(std::slice::from_ref(&one)).map_err(|_| invalid())?;
        if let Some(right) = first.join_table {
            let mut all = self.writes[1..].to_vec();
            all.push(one);
            let plan = session_batch::plan(&all).map_err(|_| invalid())?;
            let mut scope = StatementScope {
                security: self.scope.security.clone(),
                ..Default::default()
            };
            for name in [&first.table, &right] {
                let mut matches = self.scope.bindings.iter().filter(|b| &b.name == name);
                scope
                    .bindings
                    .push(matches.next().ok_or_else(invalid)?.clone());
                if matches.next().is_some() {
                    return Err(invalid());
                }
            }
            let rows = self.engine.execute_scoped(&plan.sql, &scope, None).await?;
            self.state = State::Open;
            return Ok(AtomicReply::Rows(Box::new(rows)));
        }
        let table = first.table;
        let bindings: Vec<_> = self
            .scope
            .bindings
            .iter()
            .filter(|b| b.name == table)
            .collect();
        let [binding] = bindings.as_slice() else {
            return Err(invalid());
        };
        let mut local = self.tables.get(&table).cloned().unwrap_or_default();
        local.push(one.clone());
        let plan = session_batch::plan(&local).map_err(|_| invalid())?;
        let reply = if plan.read {
            let scope = StatementScope {
                bindings: vec![(*binding).clone()],
                security: self.scope.security.clone(),
                ..Default::default()
            };
            AtomicReply::Rows(Box::new(
                self.engine.execute_scoped(&plan.sql, &scope, None).await?,
            ))
        } else {
            if plan.deferred
                || self.writes.len() > 64
                || (!self.tables.contains_key(&table) && self.tables.len() >= 16)
                || (local.len() > 1
                    && (plan.insert_check.is_some()
                        || session_batch::plan(&local[..1])
                            .map_err(|_| invalid())?
                            .insert_check
                            .is_some()))
            {
                return Err(invalid());
            }
            self.tables.insert(table, local);
            self.writes.push(one);
            AtomicReply::Buffered
        };
        self.state = State::Open;
        Ok(reply)
    }
}
