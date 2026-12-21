use super::*;
use shirokuma_contracts::command::{CopyBatch, CopyResult, CopySpec};
use shirokuma_core::{
    catalog::{Detail, LoadRecord},
    privilege::Privilege,
};

fn stale() -> Error {
    Error::new(
        ErrorCode::CatalogVersionChanged,
        "COPY source changed after admission.",
    )
}
fn invalid() -> Error {
    internal("Invalid COPY evidence")
}

pub(super) fn target_id(table: &str) -> Result<ObjectId> {
    u128::from_str_radix(table.strip_prefix("t_").ok_or_else(invalid)?, 16)
        .map(ObjectId)
        .map_err(|_| invalid())
}

impl AdmittedInsert {
    pub(super) fn batch(&self) -> Option<&CopyBatch> {
        self.pin.as_ref()?.input.as_ref()?.copy.as_ref()
    }
    pub(super) fn check_copy(&self, account: &Account, session: &str) -> Result<()> {
        if let Some(batch) = self.batch()
            && account.stage_plan(session, &self.sql)?["copy"]["stamp"] != batch.stamp
        {
            return Err(stale());
        }
        Ok(())
    }

    pub(super) fn outcomes(
        &self,
        report: &str,
        at_ms: i64,
        snapshot: Option<&Json>,
    ) -> Result<Vec<LoadRecord>> {
        let batch = self.batch().ok_or_else(invalid)?;
        let results: Vec<CopyResult> = serde_json::from_str(report).map_err(|_| invalid())?;
        if results.len() != batch.files.len() {
            return Err(invalid());
        }
        let mut sum = 0u64;
        let mut rows = Vec::new();
        for (r, file) in results.iter().zip(&batch.files) {
            if &r.file != file
                || r.parsed > i64::MAX as u64
                || r.loaded > r.parsed
                || r.errors > r.parsed
                || !match r.status.as_str() {
                    "LOADED" => r.errors == 0 && r.loaded == r.parsed,
                    "PARTIALLY_LOADED" => {
                        r.errors > 0 && r.loaded > 0 && r.loaded + r.errors == r.parsed
                    }
                    "LOAD_FAILED" => r.errors > 0 && r.loaded == 0,
                    _ => false,
                }
            {
                return Err(invalid());
            }
            sum = sum.checked_add(r.loaded).ok_or_else(invalid)?;
            rows.push(LoadRecord {
                name: file.name.clone(),
                location: file.location.clone(),
                etag: file.etag.clone(),
                size: file.size,
                at_ms,
                parsed: r.parsed as i64,
                loaded: r.loaded as i64,
                errors: r.errors as i64,
                status: r.status.clone(),
                query_id: self.query_id.map(|q| uuid_string(q.0)).unwrap_or_default(),
            });
        }
        match snapshot {
            Some(s)
                if sum > 0
                    && s["summary"]["shirokuma.copy.files"] == report
                    && s["summary"]["added-records"]
                        .as_str()
                        .and_then(|n| n.parse::<u64>().ok())
                        == Some(sum) => {}
            None if sum == 0 => (),
            _ => return Err(invalid()),
        }
        Ok(rows)
    }
}

impl Account {
    pub(super) fn copy_plan(&self, session: &str, spec: &CopySpec) -> Result<Json> {
        let s = self.session(session)?;
        let c = self.catalog()?;
        let p = c.principal(s);
        let resolve = |kind, name| {
            c.resolve(
                &p,
                kind,
                s.name_context(),
                &shirokuma_sql::names::object_name(name)?,
            )
        };
        let target = resolve(ObjectKind::Table, &spec.target)?;
        c.check_privilege(&p, target, Privilege::Insert)?;
        let id = resolve(ObjectKind::Stage, &spec.stage)?;
        let stage = c.object(id).ok_or_else(stale)?;
        let Detail::Stage {
            external,
            url,
            sealed,
            format,
            options,
        } = &stage.detail
        else {
            return Err(stale());
        };
        c.check_privilege(
            &p,
            id,
            if *external {
                Privilege::Usage
            } else {
                Privilege::Read
            },
        )?;
        let mut stamp = format!("{:032x}:{}", id.0, stage.version);
        let named = if let Some(ff) = &spec.format {
            Some(resolve(ObjectKind::FileFormat, ff)?)
        } else if spec.options.is_empty() {
            *format
        } else {
            None
        };
        let mut options = if let Some(fid) = named {
            c.check_privilege(&p, fid, Privilege::Usage)?;
            let ff = c.object(fid).ok_or_else(stale)?;
            let Detail::FileFormat { options } = &ff.detail else {
                return Err(stale());
            };
            stamp.push_str(&format!(":{:032x}:{}", fid.0, ff.version));
            options.clone()
        } else if !spec.options.is_empty() {
            spec.options.clone()
        } else {
            options.clone()
        };
        options.entry("TYPE".into()).or_insert_with(|| "CSV".into());
        shirokuma_sql::control::validate_file_format(&options)?;
        if options["TYPE"] == "JSON" && spec.match_by == "NONE" {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                "JSON COPY requires MATCH_BY_COLUMN_NAME.",
            ));
        }
        Ok(
            json!({"id":U128(id.0),"version":stage.version,"action":"List","local":null,"path":spec.path,"pattern":spec.pattern,
            "url":url,"sealed":sealed,"overwrite":false,"copy":{"stamp":stamp,"files":spec.files,"options":options,
            "columns":spec.columns,"on_error":spec.on_error,"match_by":spec.match_by}}),
        )
    }

    // This runs synchronously inside the same journal transition as ledger.begin.
    // Retain reservations through ambiguous sends and release only on a terminal state.
    pub(super) fn select_copy(
        &self,
        session: &str,
        spec: &CopySpec,
        pin: &mut InsertPin,
        ms: i64,
    ) -> Result<()> {
        let id = target_id(&pin.table)?;
        let copy = pin
            .input
            .as_mut()
            .and_then(|i| i.copy.as_mut())
            .ok_or_else(invalid)?;
        if self.copy_plan(session, spec)?["copy"]["stamp"] != copy.stamp {
            return Err(stale());
        }
        let history = self.catalog()?.loads(id);
        let mut keys = BTreeSet::new();
        if copy.files.len() > 1000
            || copy.files.iter().any(|f| {
                f.location.is_empty() || f.etag.is_empty() || !keys.insert(f.location.clone())
            })
        {
            return Err(invalid());
        }
        if !spec.force {
            copy.files.retain(|f| {
                !history.iter().any(|l| {
                    l.retained(ms)
                        && l.status != "LOAD_FAILED"
                        && l.location == f.location
                        && l.etag == f.etag
                        && l.size == f.size
                })
            });
        }
        for (op, other) in &self.inserts {
            if other.pin.as_ref().is_some_and(|p| p.table == pin.table)
                && let Some(batch) = other.batch()
                && self
                    .ledger
                    .operation(*op)
                    .is_some_and(|o| !o.state.is_decided())
                && batch.files.iter().any(|f| {
                    copy.files
                        .iter()
                        .any(|g| g.location == f.location && g.etag == f.etag && g.size == f.size)
                })
            {
                return Err(Error::new(
                    ErrorCode::CommitConflict,
                    "Another COPY holds this input file.",
                ));
            }
        }
        Ok(())
    }
}
