//! WAP 候補のカタログ状態（仕様書 §9.13.4）。
//!
//! 候補はテーブルごとに1件だけ開ける。予約は WRITE の処理中だけ置き、
//! 確定すると候補（WRITTEN）に変わる。公開済み・破棄済みの記録は表示用に残し、
//! 表の削除で消す。

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::Catalog;
use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, OperationId};
use crate::kind::ObjectKind;
use crate::wap::{WapCandidate, WapReservation};

impl Catalog {
    /// テーブルの候補（名前順）。
    pub fn wap_candidates_on(&self, table: ObjectId) -> Vec<&WapCandidate> {
        self.wap_candidates
            .iter()
            .filter(|((t, _), _)| *t == table)
            .map(|(_, c)| c)
            .collect()
    }

    pub fn wap_candidate(&self, table: ObjectId, name: &str) -> Option<&WapCandidate> {
        self.wap_candidates.get(&(table, name.to_string()))
    }

    /// 未公開（WRITTEN/AUDITED）の候補。
    pub fn wap_open_candidate(&self, table: ObjectId) -> Option<&WapCandidate> {
        self.wap_candidates
            .values()
            .find(|c| c.table == table && c.blocks_drop())
    }

    pub fn wap_reservation(&self, table: ObjectId) -> Option<&WapReservation> {
        self.wap_reservations.get(&table)
    }

    /// 表に候補の予約か未公開候補があるか（削除・置換を止める）。
    pub fn has_open_wap(&self, table: ObjectId) -> bool {
        self.wap_reservations.contains_key(&table)
            || self
                .wap_candidates
                .values()
                .any(|c| c.table == table && c.blocks_drop())
    }

    /// 行アクセス・マスキングが掛かった表か（WAP の WRITE/AUDIT/PUBLISH は対象外）。
    pub fn table_has_access_policies(&self, table: ObjectId) -> bool {
        if self.assignments.values().any(|a| a.target == table) {
            return true;
        }
        self.tag_assignments.iter().any(|((tag, target, _), _)| {
            *target == table && !self.tag_masking_policies(*tag).is_empty()
        })
    }

    /// WRITE の受付で候補を予約する。同じ表に開いている候補や予約があれば拒否する。
    pub fn reserve_wap(
        &mut self,
        table: ObjectId,
        name: &str,
        operation: OperationId,
    ) -> Result<()> {
        self.transact(|c| {
            if !c
                .objects
                .get(&table)
                .is_some_and(|o| o.kind == ObjectKind::Table && o.is_active() && c.is_live(table))
            {
                return Err(Error::not_found(&c.qualified_name(table)));
            }
            if c.wap_reservations.contains_key(&table) || c.wap_open_candidate(table).is_some() {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "Only one open WAP candidate is allowed per table.",
                ));
            }
            if c.wap_candidates.contains_key(&(table, name.to_string())) {
                return Err(Error::new(
                    ErrorCode::ObjectAlreadyExists,
                    format!("WAP candidate '{name}' already exists on this table."),
                ));
            }
            c.wap_reservations.insert(
                table,
                WapReservation {
                    name: name.to_string(),
                    operation,
                },
            );
            Ok(())
        })
    }

    /// 予約を取り消す（送信前の失敗）。
    pub fn release_wap_reservation(
        &mut self,
        table: ObjectId,
        operation: OperationId,
    ) -> Result<()> {
        self.transact(|c| {
            if c.wap_reservations
                .get(&table)
                .is_some_and(|r| r.operation == operation)
            {
                c.wap_reservations.remove(&table);
            }
            Ok(())
        })
    }

    /// 予約を WRITTEN の候補にする。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_wap_write(
        &mut self,
        table: ObjectId,
        name: &str,
        operation: OperationId,
        table_uuid: &str,
        schema_id: i32,
        base_snapshot: Option<i64>,
        branch: &str,
        snapshot_id: i64,
        columns: &[String],
    ) -> Result<()> {
        self.transact(|c| {
            let reserved = c
                .wap_reservations
                .get(&table)
                .ok_or_else(|| Error::new(ErrorCode::InvalidState, "Missing WAP reservation."))?;
            if reserved.operation != operation || reserved.name != name {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "The WAP reservation does not match the candidate.",
                ));
            }
            if c.wap_candidates.contains_key(&(table, name.to_string())) {
                return Err(Error::new(
                    ErrorCode::ObjectAlreadyExists,
                    format!("WAP candidate '{name}' already exists on this table."),
                ));
            }
            let candidate = WapCandidate::written(
                table,
                table_uuid.to_string(),
                schema_id,
                base_snapshot,
                name.to_string(),
                operation,
                branch.to_string(),
                snapshot_id,
                columns.to_vec(),
            )?;
            c.wap_reservations.remove(&table);
            c.wap_candidates
                .insert((table, name.to_string()), candidate);
            Ok(())
        })
    }

    /// AUDIT の結果を反映する。一致したかを返す（不一致は WRITTEN に戻す）。
    pub fn wap_audit(
        &mut self,
        table: ObjectId,
        name: &str,
        expected: u64,
        actual: u64,
    ) -> Result<bool> {
        self.transact(|c| {
            let candidate = c
                .wap_candidates
                .get_mut(&(table, name.to_string()))
                .ok_or_else(|| Error::not_found(name))?;
            candidate.audit(expected, actual)
        })
    }

    /// PUBLISH の確定を候補に反映する。
    pub fn wap_published(&mut self, table: ObjectId, name: &str) -> Result<()> {
        self.transact(|c| {
            let candidate = c
                .wap_candidates
                .get_mut(&(table, name.to_string()))
                .ok_or_else(|| Error::not_found(name))?;
            candidate.publish()
        })
    }

    /// DISCARD の確定を候補に反映する。
    pub fn wap_discarded(&mut self, table: ObjectId, name: &str) -> Result<()> {
        self.transact(|c| {
            let candidate = c
                .wap_candidates
                .get_mut(&(table, name.to_string()))
                .ok_or_else(|| Error::not_found(name))?;
            candidate.discard()
        })
    }

    /// 削除・置換の対象の範囲に、未公開候補か予約があるか。
    pub(crate) fn check_wap_drop(
        &self,
        scope: &alloc::collections::BTreeSet<ObjectId>,
        id: ObjectId,
    ) -> Result<()> {
        if self.wap_reservations.keys().any(|t| scope.contains(t))
            || self
                .wap_candidates
                .values()
                .any(|c| c.blocks_drop() && scope.contains(&c.table))
        {
            return Err(Error::new(
                ErrorCode::ObjectHasDependents,
                format!(
                    "'{}' has an unpublished WAP candidate. Publish or discard it first.",
                    self.qualified_name(id)
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn remove_wap_state(&mut self, id: ObjectId) {
        self.wap_reservations.remove(&id);
        self.wap_candidates.retain(|(t, _), _| *t != id);
    }

    pub(crate) fn check_wap_invariants(&self) -> core::result::Result<(), String> {
        for (table, name) in self.wap_candidates.keys() {
            if self.objects.get(table).map(|o| o.kind) != Some(ObjectKind::Table) {
                return Err(format!("WAP candidate {name} refers to a missing table"));
            }
        }
        for table in self.wap_reservations.keys() {
            if self.objects.get(table).map(|o| o.kind) != Some(ObjectKind::Table) {
                return Err(String::from("WAP reservation refers to a missing table"));
            }
        }
        for table in self.wap_reservations.keys() {
            if self.wap_open_candidate(*table).is_some() {
                return Err(String::from("WAP reservation overlaps a candidate"));
            }
        }
        Ok(())
    }
}
