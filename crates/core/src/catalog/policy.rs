//! ポリシーの割り当てと依存（仕様書 §4.3の14、§7.2、§8.1、§8.2、§9.10）。
//!
//! ポリシーの式はコアでは解釈しない。どのテーブル・ビューのどの列に、どのポリシーが掛かるかだけを決める。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::{
    AssignmentKey, Catalog, Detail, GrantTarget, NameContext, ObjectState, PolicyAssignment,
    RoleSet,
};
use crate::catalog::Principal;
use crate::error::{Error, ErrorCode, Result};
use crate::id::{ObjectId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::ObjectKind;
use crate::privilege::Privilege;

/// 依存の理由。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReferenceReason {
    /// 直接の割り当て。
    Assigned,
    /// CLONEで元のテーブルから引き継いだ割り当て。
    InheritedByClone,
}

/// `SHOW POLICY REFERENCES` の1行。見えない対象の名前は返さない（`target_name = None`）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PolicyReference {
    pub target: ObjectId,
    pub target_name: Option<String>,
    pub reason: ReferenceReason,
    pub columns: Vec<u32>,
    /// 対象が削除済みなら、依存がなくなる時刻（保持期限）。
    pub releasable_after: Option<Timestamp>,
}

impl Catalog {
    /// ポリシーを名前で特定する。ポリシーに権限がなくても、アカウントの `APPLY MASKING POLICY`・
    /// `APPLY ROW ACCESS POLICY` を持ち、親を使えれば特定できる（仕様書 §4.3の14）。
    fn resolve_policy(
        &self,
        roles: &BTreeSet<ObjectId>,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let account_apply = match kind {
            ObjectKind::MaskingPolicy => Privilege::ApplyMaskingPolicy,
            _ => Privilege::ApplyRowAccessPolicy,
        };
        if !self.holds(roles, GrantTarget::Account, account_apply) {
            return self.resolve_visible(roles, kind, ctx, name);
        }
        let parent = self.resolve_parent(kind, ctx, name)?;
        self.lookup(kind, parent, name.name())
            .filter(|id| self.is_live(*id) && self.parents_usable(roles, *id))
            .ok_or_else(|| Error::not_found(&name.to_sql()))
    }

    /// [`Catalog::resolve`] と同じだが、ポリシーをアカウントの `APPLY ... POLICY` でも特定できる
    /// （割り当てと同じ規則。`CREATE TABLE ... WITH MASKING POLICY` が使う）。
    pub fn resolve_policy_for(
        &self,
        p: &Principal,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let rs = self.role_set(p)?;
        self.resolve_policy(rs.all(), kind, ctx, name)
    }

    fn resolve_columns(&self, target: ObjectId, names: &[Ident]) -> Result<Vec<u32>> {
        let columns = self.objects[&target].detail.columns().unwrap_or(&[]);
        names
            .iter()
            .map(|n| {
                columns
                    .iter()
                    .find(|c| &c.name == n)
                    .map(|c| c.field_id)
                    .ok_or_else(|| {
                        Error::new(
                            ErrorCode::ObjectNotFound,
                            format!("Column '{}' does not exist.", n.to_sql()),
                        )
                    })
            })
            .collect()
    }

    /// 割り当ての権限: 対象の `OWNERSHIP` と、ポリシーの `APPLY` かアカウントの `APPLY ... POLICY`。
    fn authorize_apply(
        &self,
        rs: &RoleSet,
        ctx: NameContext,
        target_kind: ObjectKind,
        target: &ObjectName,
        policy_kind: ObjectKind,
        policy: &ObjectName,
    ) -> Result<(ObjectId, ObjectId)> {
        let roles = rs.all();
        if !matches!(target_kind, ObjectKind::Table | ObjectKind::View) {
            return Err(Error::new(
                ErrorCode::FeatureNotSupported,
                format!(
                    "Policies cannot be attached to a {}.",
                    target_kind.keyword()
                ),
            ));
        }
        let t = self.resolve_visible(roles, target_kind, ctx, target)?;
        self.check_privilege_with(rs, t, Privilege::Ownership)?;
        let pol = self.resolve_policy(roles, policy_kind, ctx, policy)?;
        let account_apply = match policy_kind {
            ObjectKind::MaskingPolicy => Privilege::ApplyMaskingPolicy,
            _ => Privilege::ApplyRowAccessPolicy,
        };
        if !self.holds(roles, GrantTarget::Object(pol), Privilege::Apply)
            && !self.holds(roles, GrantTarget::Account, account_apply)
        {
            return Err(Error::insufficient("apply", &self.qualified_name(pol)));
        }
        Ok((t, pol))
    }

    /// 割り当てると循環するか（ポリシーが参照するテーブルをたどって、対象に戻るか。仕様書 §8.2）。
    fn creates_policy_cycle(&self, target: ObjectId, policy: ObjectId) -> bool {
        let mut seen = BTreeSet::new();
        let mut stack = alloc::vec![policy];
        while let Some(p) = stack.pop() {
            if !seen.insert(p) {
                continue;
            }
            let Some(pd) = self.objects.get(&p).and_then(|o| o.detail.policy()) else {
                continue;
            };
            for t in &pd.referenced_tables {
                if *t == target {
                    return true;
                }
                stack.extend(
                    self.assignments
                        .values()
                        .filter(|a| a.target == *t)
                        .map(|a| a.policy),
                );
            }
        }
        false
    }

    /// `ALTER TABLE t MODIFY COLUMN c SET MASKING POLICY p [USING (c, ...)]`。1つの列に1つ。
    pub fn set_masking_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: &Ident,
        policy: &ObjectName,
        using: &[Ident],
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let (t, pol) = c.authorize_apply(
                &rs,
                ctx,
                ObjectKind::Table,
                table,
                ObjectKind::MaskingPolicy,
                policy,
            )?;
            let mut names = alloc::vec![column.clone()];
            names.extend(using.iter().cloned());
            let columns = c.resolve_columns(t, &names)?;
            let key = AssignmentKey::Masking {
                target: t,
                column: columns[0],
            };
            if c.assignments.contains_key(&key) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    format!("Column '{}' already has a masking policy.", column.to_sql()),
                ));
            }
            if c.creates_policy_cycle(t, pol) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "The policy assignment would create a cycle.",
                ));
            }
            c.assignments.insert(
                key,
                PolicyAssignment {
                    target: t,
                    policy: pol,
                    columns,
                    inherited_from_clone: false,
                },
            );
            c.bump_object_version(t);
            Ok(())
        })
    }

    /// `ALTER TABLE t MODIFY COLUMN c UNSET MASKING POLICY`。
    pub fn unset_masking_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: &Ident,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let t = c.resolve_visible(rs.all(), ObjectKind::Table, ctx, table)?;
            let field = c.resolve_columns(t, core::slice::from_ref(column))?[0];
            let key = AssignmentKey::Masking {
                target: t,
                column: field,
            };
            c.unassign(&rs, ctx, key, ObjectKind::Table, table)
        })
    }

    /// `ALTER TABLE|VIEW t ADD ROW ACCESS POLICY p ON (c, ...)`。1つの表に1つ。
    pub fn add_row_access_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        target_kind: ObjectKind,
        target: &ObjectName,
        policy: &ObjectName,
        columns: &[Ident],
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let (t, pol) = c.authorize_apply(
                &rs,
                ctx,
                target_kind,
                target,
                ObjectKind::RowAccessPolicy,
                policy,
            )?;
            let fields = c.resolve_columns(t, columns)?;
            let key = AssignmentKey::RowAccess { target: t };
            if c.assignments.contains_key(&key) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    format!("'{}' already has a row access policy.", c.qualified_name(t)),
                ));
            }
            if c.creates_policy_cycle(t, pol) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "The policy assignment would create a cycle.",
                ));
            }
            c.assignments.insert(
                key,
                PolicyAssignment {
                    target: t,
                    policy: pol,
                    columns: fields,
                    inherited_from_clone: false,
                },
            );
            c.bump_object_version(t);
            Ok(())
        })
    }

    /// `ALTER TABLE|VIEW t DROP ROW ACCESS POLICY p`。
    pub fn drop_row_access_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        target_kind: ObjectKind,
        target: &ObjectName,
        policy: &ObjectName,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let t = c.resolve_visible(rs.all(), target_kind, ctx, target)?;
            let key = AssignmentKey::RowAccess { target: t };
            let pol = c.resolve_policy(rs.all(), ObjectKind::RowAccessPolicy, ctx, policy)?;
            match c.assignments.get(&key) {
                Some(a) if a.policy == pol => {}
                _ => {
                    return Err(Error::new(
                        ErrorCode::ObjectNotFound,
                        "The row access policy is not attached to this object.",
                    ));
                }
            }
            c.unassign(&rs, ctx, key, target_kind, target)
        })
    }

    /// 割り当ての解除。対象の `OWNERSHIP` とポリシーの `APPLY`。CLONEで引き継いだ割り当ては、
    /// さらにポリシーの `OWNERSHIP` か `MANAGE GRANTS` が要る（仕様書 §4.3の14）。
    fn unassign(
        &mut self,
        rs: &RoleSet,
        ctx: NameContext,
        key: AssignmentKey,
        target_kind: ObjectKind,
        target: &ObjectName,
    ) -> Result<()> {
        let roles = rs.all();
        let a =
            self.assignments.get(&key).cloned().ok_or_else(|| {
                Error::new(ErrorCode::ObjectNotFound, "No policy is attached here.")
            })?;
        let t = self.resolve_visible(roles, target_kind, ctx, target)?;
        self.check_privilege_with(rs, t, Privilege::Ownership)?;
        let policy_kind = self.objects[&a.policy].kind;
        let account_apply = match policy_kind {
            ObjectKind::MaskingPolicy => Privilege::ApplyMaskingPolicy,
            _ => Privilege::ApplyRowAccessPolicy,
        };
        let policy_name = self.qualified_name(a.policy);
        if !self.holds(roles, GrantTarget::Object(a.policy), Privilege::Apply)
            && !self.holds(roles, GrantTarget::Account, account_apply)
        {
            return Err(Error::insufficient("apply", &policy_name));
        }
        if a.inherited_from_clone
            && !self.holds(roles, GrantTarget::Object(a.policy), Privilege::Ownership)
            && !self.holds(roles, GrantTarget::Account, Privilege::ManageGrants)
        {
            return Err(Error::insufficient(
                "remove a policy inherited by CLONE; it requires OWNERSHIP of",
                &policy_name,
            ));
        }
        self.assignments.remove(&key);
        self.bump_object_version(t);
        Ok(())
    }

    /// `ALTER MASKING|ROW ACCESS POLICY p SET BODY -> ...`。次に始まる文から効く（仕様書 §9.10）。
    /// 参照するマッピングテーブルの依存は、新しい本体の参照先に置き換わる。
    pub fn set_policy_body(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        policy: &ObjectName,
        body: String,
        referenced_tables: Vec<ObjectId>,
    ) -> Result<()> {
        if !kind.is_policy() {
            return Err(Error::internal("not a policy kind"));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let pol = c.resolve_visible(rs.all(), kind, ctx, policy)?;
            c.check_privilege_with(&rs, pol, Privilege::Ownership)?;
            // 参照先は、ポリシーの所有ロールで読めなければならない（作成時と同じ。評価は所有ロールで行う。仕様書 §4.3の12）。
            let owner_roles = c.role_closure([c.objects[&pol].owner]);
            for t in &referenced_tables {
                let name = c.qualified_name(*t);
                if !c.is_visible(rs.all(), *t) || !c.is_visible(&owner_roles, *t) {
                    return Err(Error::not_found(&name));
                }
                if !c.holds(&owner_roles, GrantTarget::Object(*t), Privilege::Select) {
                    return Err(Error::insufficient("select", &name));
                }
            }
            let targets: Vec<ObjectId> = c
                .assignments
                .values()
                .filter(|a| a.policy == pol)
                .map(|a| a.target)
                .collect();
            let o = c.object_mut(pol)?;
            match &mut o.detail {
                Detail::MaskingPolicy(pd) | Detail::RowAccessPolicy(pd) => {
                    pd.body = body;
                    pd.referenced_tables = referenced_tables;
                }
                _ => return Err(Error::internal("policy without policy detail")),
            }
            for t in targets {
                if c.creates_policy_cycle(t, pol) {
                    return Err(Error::new(
                        ErrorCode::InvalidState,
                        "The new policy body would create a cycle.",
                    ));
                }
            }
            c.bump_object_version(pol);
            Ok(())
        })
    }

    /// `ALTER MASKING|ROW ACCESS POLICY [IF EXISTS] p SET COMMENT = '...' | UNSET COMMENT`。
    /// `OWNERSHIP` が要る。`if_exists` で見つからなければ `Ok(false)`。
    pub fn set_policy_comment(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        policy: &ObjectName,
        comment: Option<String>,
        if_exists: bool,
    ) -> Result<bool> {
        if !kind.is_policy() {
            return Err(Error::internal("not a policy kind"));
        }
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let pol = match c.resolve_visible(rs.all(), kind, ctx, policy) {
                Ok(id) => id,
                Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            c.check_privilege_with(&rs, pol, Privilege::Ownership)?;
            c.object_mut(pol)?.comment = comment;
            c.bump_object_version(pol);
            Ok(true)
        })
    }

    /// `SHOW POLICY REFERENCES FOR POLICY p`（仕様書 §7.2、§9.10）。ポリシーの `OWNERSHIP` が要る。
    pub fn policy_references(
        &self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        policy: &ObjectName,
    ) -> Result<Vec<PolicyReference>> {
        let rs = self.role_set(p)?;
        let roles = rs.all();
        let pol = self.resolve_visible(roles, kind, ctx, policy)?;
        self.check_privilege_with(&rs, pol, Privilege::Ownership)?;
        Ok(self
            .assignments
            .values()
            .filter(|a| a.policy == pol)
            .map(|a| {
                let o = &self.objects[&a.target];
                let visible = match o.state {
                    ObjectState::Active => self.is_visible(roles, a.target),
                    _ => self.is_visible_ignoring_state(roles, a.target),
                };
                PolicyReference {
                    target: a.target,
                    target_name: visible.then(|| self.qualified_name(a.target)),
                    reason: if a.inherited_from_clone {
                        ReferenceReason::InheritedByClone
                    } else {
                        ReferenceReason::Assigned
                    },
                    columns: a.columns.clone(),
                    releasable_after: core::iter::successors(Some(o), |o| {
                        o.parent.and_then(|p| self.objects.get(&p))
                    })
                    .filter_map(|o| match o.state {
                        ObjectState::Dropped { purge_after, .. } => Some(purge_after),
                        _ => None,
                    })
                    .min(),
                }
            })
            .collect())
    }
}
