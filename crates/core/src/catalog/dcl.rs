//! ロールと権限の付与・取り消し・所有権の移転（仕様書 §4.3の2〜10、§9.2、§9.3）。

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::vec::Vec;

use super::{
    Catalog, FutureGrant, FutureKey, GrantKey, GrantTarget, Grantee, NameContext, RoleSet,
};
use crate::catalog::Principal;
use crate::error::{Error, ErrorCode, Result};
use crate::id::ObjectId;
use crate::ident::{Ident, ObjectName};
use crate::kind::{ObjectKind, Scope};
use crate::privilege::{Privilege, account_privileges, object_privileges};

/// ロールの付与先の名前。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum GranteeName {
    Role(Ident),
    User(Ident),
}

/// 付与する権限。`ALL` は `OWNERSHIP` 以外のすべて（仕様書 §4.2）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PrivilegeSet {
    All,
    List(Vec<Privilege>),
}

/// 権限の対象の名前。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TargetName {
    Account,
    Object { kind: ObjectKind, name: ObjectName },
}

/// `ON FUTURE` と `ON ALL` の範囲。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FutureScope {
    Database(ObjectName),
    Schema(ObjectName),
}

/// 所有権の移転で、既存の付与をどうするか（仕様書 §4.3の7）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CurrentGrants {
    Copy,
    Revoke,
}

/// `SHOW GRANTS` の1行。所有権は `privilege = OWNERSHIP`、付与者なしで表す。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GrantInfo {
    pub target: GrantTarget,
    pub privilege: Privilege,
    pub grantee: Grantee,
    pub grantor: Option<ObjectId>,
    pub grant_option: bool,
}

fn invalid(message: impl Into<alloc::string::String>) -> Error {
    Error::new(ErrorCode::InvalidPrivilege, message)
}

impl Catalog {
    fn resolve_role(&self, name: &Ident) -> Result<ObjectId> {
        self.lookup(ObjectKind::Role, None, name)
            .filter(|id| self.is_live(*id))
            .ok_or_else(|| Error::not_found(&name.to_sql()))
    }

    fn resolve_user(&self, name: &Ident) -> Result<ObjectId> {
        self.lookup(ObjectKind::User, None, name)
            .filter(|id| self.is_live(*id))
            .ok_or_else(|| Error::not_found(&name.to_sql()))
    }

    fn has_manage_grants(&self, roles: &BTreeSet<ObjectId>) -> bool {
        self.holds(roles, GrantTarget::Account, Privilege::ManageGrants)
    }

    /// 権限の付与・取り消し・表示のための名前の解決。`MANAGE GRANTS` を持つロールと管理アクセススキーマの
    /// 所有ロールは、自分に権限のないオブジェクトも付与の対象として特定できる（中のデータは読めない。仕様書 §4.1）。
    fn resolve_for_grants(
        &self,
        roles: &BTreeSet<ObjectId>,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let parent = self.resolve_parent(kind, ctx, name)?;
        let manage = self.has_manage_grants(roles);
        self.lookup(kind, parent, name.name())
            .filter(|id| self.is_live(*id))
            .filter(|id| {
                manage
                    || self.is_visible(roles, *id)
                    // 管理アクセススキーマの所有者は、中のオブジェクトの付与を管理する（仕様書 §4.3の5）。
                    || self.managed_schema_of(*id).is_some_and(|s| {
                        roles.contains(&self.objects[&s].owner) && self.parents_usable(roles, *id)
                    })
            })
            .ok_or_else(|| Error::not_found(&name.to_sql()))
    }

    /// 管理アクセススキーマの中のオブジェクトなら、そのスキーマ（仕様書 §4.3の5）。
    fn managed_schema_of(&self, id: ObjectId) -> Option<ObjectId> {
        let o = self.objects.get(&id)?;
        if o.kind.scope() != Scope::Schema {
            return None;
        }
        let schema = self.objects.get(&o.parent?)?;
        match schema.detail {
            super::Detail::Schema {
                managed_access: true,
            } => Some(schema.id),
            _ => None,
        }
    }

    /// 権限を付与できるか（仕様書 §4.3の4・5）。
    fn can_grant(
        &self,
        roles: &BTreeSet<ObjectId>,
        target: GrantTarget,
        privilege: Privilege,
    ) -> bool {
        if self.has_manage_grants(roles) {
            return true;
        }
        if let GrantTarget::Object(id) = target {
            if let Some(schema) = self.managed_schema_of(id) {
                return roles.contains(&self.objects[&schema].owner);
            }
            if self
                .objects
                .get(&id)
                .is_some_and(|o| roles.contains(&o.owner))
            {
                return true;
            }
        }
        self.holds_with_grant_option(roles, target, privilege)
    }

    /// 付与者にかかわらず、対象のすべての付与を取り消せるか（仕様書 §4.3の6）。
    fn can_revoke_any(&self, roles: &BTreeSet<ObjectId>, target: GrantTarget) -> bool {
        if self.has_manage_grants(roles) {
            return true;
        }
        match target {
            GrantTarget::Account => false,
            GrantTarget::Object(id) => match self.managed_schema_of(id) {
                Some(schema) => roles.contains(&self.objects[&schema].owner),
                None => self
                    .objects
                    .get(&id)
                    .is_some_and(|o| roles.contains(&o.owner)),
            },
        }
    }

    fn valid_privileges(&self, target: GrantTarget) -> &'static [Privilege] {
        match target {
            GrantTarget::Account => account_privileges(),
            GrantTarget::Object(id) => {
                let o = &self.objects[&id];
                object_privileges(o.kind, o.detail.is_external_stage())
            }
        }
    }

    fn expand(
        &self,
        set: &PrivilegeSet,
        valid: &[Privilege],
        what: &str,
        for_revoke: bool,
    ) -> Result<Vec<Privilege>> {
        let list: Vec<Privilege> = match set {
            PrivilegeSet::All => valid
                .iter()
                .copied()
                .filter(|p| *p != Privilege::Ownership)
                .filter(|p| {
                    for_revoke || !matches!(p, Privilege::CreateAiModel | Privilege::CreateMlModel)
                })
                .collect(),
            PrivilegeSet::List(l) => l.clone(),
        };
        for p in &list {
            if *p == Privilege::Ownership {
                return Err(invalid("Use GRANT OWNERSHIP to transfer ownership."));
            }
            if !valid.contains(p) {
                return Err(invalid(format!(
                    "Privilege {} is not valid on {what}.",
                    p.name()
                )));
            }
        }
        Ok(list)
    }

    fn resolve_target(
        &self,
        roles: &BTreeSet<ObjectId>,
        ctx: NameContext,
        target: &TargetName,
    ) -> Result<GrantTarget> {
        match target {
            TargetName::Account => Ok(GrantTarget::Account),
            TargetName::Object { kind, name } => {
                if *kind == ObjectKind::Role {
                    let id = self.resolve_role(name.name())?;
                    if !self.is_visible(roles, id) && !self.has_manage_grants(roles) {
                        return Err(Error::not_found(&name.to_sql()));
                    }
                    return Ok(GrantTarget::Object(id));
                }
                self.resolve_for_grants(roles, *kind, ctx, name)
                    .map(GrantTarget::Object)
            }
        }
    }

    fn target_display(&self, target: GrantTarget) -> alloc::string::String {
        match target {
            GrantTarget::Account => alloc::string::String::from("ACCOUNT"),
            GrantTarget::Object(id) => self.qualified_name(id),
        }
    }

    // ---- ロールの付与 ----

    /// ロールを付与・取り消しできるか: ロールの `OWNERSHIP` か `MANAGE GRANTS`（仕様書 §9.2）。
    fn authorize_role_admin(
        &self,
        rs: &RoleSet,
        role: ObjectId,
        display: &str,
    ) -> Result<ObjectId> {
        let owner = self.objects[&role].owner;
        let pred = |c: &BTreeSet<ObjectId>| c.contains(&owner) || self.has_manage_grants(c);
        match self.basis_role(rs, pred) {
            Some(by) => Ok(by),
            None if self.is_visible(rs.all(), role) => Err(Error::insufficient("grant", display)),
            None => Err(Error::not_found(display)),
        }
    }

    /// `GRANT ROLE r TO ROLE r2 | USER u`。循環を作る付与はエラー（仕様書 §4.3の2）。
    pub fn grant_role(&mut self, p: &Principal, role: &Ident, to: &GranteeName) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let display = role.to_sql();
            let r = c.resolve_role(role)?;
            let grantor = c.authorize_role_admin(&rs, r, &display)?;
            if r == c.system.public {
                return Err(invalid(
                    "PUBLIC is granted to every user and role implicitly.",
                ));
            }
            let grantee = match to {
                GranteeName::Role(name) => {
                    let g = c.resolve_role(name)?;
                    if g == r || c.role_closure([r]).contains(&g) {
                        return Err(Error::new(
                            ErrorCode::RoleGrantCycle,
                            format!(
                                "Granting role {display} to {} would create a cycle.",
                                name.to_sql()
                            ),
                        ));
                    }
                    Grantee::Role(g)
                }
                GranteeName::User(name) => Grantee::User(c.resolve_user(name)?),
            };
            c.role_edges.entry((grantee, r)).or_insert(grantor);
            Ok(())
        })
    }

    /// `REVOKE ROLE r FROM ROLE r2 | USER u`。システムロールの間の付与は取り消せない。
    pub fn revoke_role(&mut self, p: &Principal, role: &Ident, from: &GranteeName) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let display = role.to_sql();
            let r = c.resolve_role(role)?;
            c.authorize_role_admin(&rs, r, &display)?;
            let grantee = match from {
                GranteeName::Role(name) => Grantee::Role(c.resolve_role(name)?),
                GranteeName::User(name) => Grantee::User(c.resolve_user(name)?),
            };
            if c.system_edges.contains(&(grantee, r)) {
                return Err(Error::new(
                    ErrorCode::SystemObjectProtected,
                    "The hierarchy of system roles cannot be changed.",
                ));
            }
            c.role_edges.remove(&(grantee, r));
            c.check_stage_read_prerequisite(None)?;
            Ok(())
        })
    }

    /// 内部ステージの `WRITE` を持つロールが `READ` も持つことを確かめる（仕様書 §4.2）。
    /// `target` を指定すればそのステージだけ、`None` ならすべての内部ステージを見る。
    pub(crate) fn check_stage_read_prerequisite(&self, target: Option<GrantTarget>) -> Result<()> {
        let writers: Vec<(GrantTarget, ObjectId)> = self
            .grants
            .keys()
            .filter(|k| k.privilege == Privilege::Write)
            .filter(|k| target.is_none_or(|t| t == k.target))
            .map(|k| (k.target, k.grantee))
            .collect();
        for (t, role) in writers {
            if !self.holds(&self.role_closure([role]), t, Privilege::Read) {
                return Err(invalid(format!(
                    "This would leave WRITE on stage '{}' without READ. Revoke WRITE first.",
                    self.target_display(t)
                )));
            }
        }
        Ok(())
    }

    /// `DROP ROLE r`（仕様書 §4.3の10）。`r` が所有していたもの（削除済みを含む）の所有権と、
    /// `r` が付与者だった付与の付与者は、実行したセッションの主ロールに移す。
    pub fn drop_role(
        &mut self,
        p: &Principal,
        role: &Ident,
        if_exists: bool,
    ) -> Result<super::DropOutcome> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let display = role.to_sql();
            let r = match c.resolve_role(role) {
                Ok(r) if c.is_visible(rs.all(), r) => r,
                _ if if_exists => return Ok(super::DropOutcome::NotFound),
                _ => return Err(Error::not_found(&display)),
            };
            if c.is_system_object(r) {
                return Err(Error::new(
                    ErrorCode::SystemObjectProtected,
                    format!("System role {display} cannot be dropped."),
                ));
            }
            if !rs.contains(c.objects[&r].owner) {
                return Err(Error::insufficient("drop", &display));
            }
            c.drop_role_internal(r, rs.primary())?;
            Ok(super::DropOutcome::Removed(r))
        })
    }

    /// ロールの削除の本体（仕様書 §4.3の10）。`DROP ROLE` と `CREATE OR REPLACE ROLE` が使う。
    /// `r` が所有していたもの（削除済みを含む）の所有権と、`r` が付与者だった付与の付与者を `heir` に移す。
    pub(crate) fn drop_role_internal(&mut self, r: ObjectId, heir: ObjectId) -> Result<()> {
        let c = self;
        {
            if heir == r {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "The current primary role cannot be dropped.",
                ));
            }
            for o in c.objects.values_mut() {
                if o.owner == r {
                    o.owner = heir;
                    super::stop_periodic_on_owner_change(o);
                }
            }
            let regrant: Vec<(GrantKey, bool)> = c
                .grants
                .iter()
                .filter(|(k, _)| k.grantor == r && k.grantee != r)
                .map(|(k, v)| (*k, *v))
                .collect();
            for (k, v) in regrant {
                c.grants.remove(&k);
                let entry = c
                    .grants
                    .entry(GrantKey { grantor: heir, ..k })
                    .or_insert(false);
                *entry |= v;
            }
            for fg in c.future_grants.values_mut() {
                if fg.grantor == r {
                    fg.grantor = heir;
                }
            }
            for by in c.role_edges.values_mut() {
                if *by == r {
                    *by = heir;
                }
            }
            c.remove_object_fully(r);
        }
        c.check_stage_read_prerequisite(None)
    }

    // ---- 権限の付与 ----

    /// `GRANT priv, ... ON <対象> TO ROLE r [WITH GRANT OPTION]`。
    pub fn grant(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        target: &TargetName,
        grantee: &Ident,
        with_grant_option: bool,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let t = c.resolve_target(rs.all(), ctx, target)?;
            c.grant_on(&rs, t, privileges, grantee, with_grant_option)
        })
    }

    fn grant_on(
        &mut self,
        rs: &RoleSet,
        target: GrantTarget,
        privileges: &PrivilegeSet,
        grantee: &Ident,
        with_grant_option: bool,
    ) -> Result<()> {
        let display = self.target_display(target);
        let list = self.expand(privileges, self.valid_privileges(target), &display, false)?;
        let g = self.resolve_role(grantee)?;
        for privilege in &list {
            if *privilege == Privilege::Write
                && !list.contains(&Privilege::Read)
                && !self.holds(&self.role_closure([g]), target, Privilege::Read)
            {
                return Err(invalid(
                    "WRITE on a stage requires READ to be granted first.",
                ));
            }
            let grantor = self
                .basis_role(rs, |c| self.can_grant(c, target, *privilege))
                .ok_or_else(|| {
                    Error::insufficient(&format!("grant {}", privilege.name()), &display)
                })?;
            let entry = self
                .grants
                .entry(GrantKey {
                    target,
                    privilege: *privilege,
                    grantee: g,
                    grantor,
                })
                .or_insert(false);
            *entry |= with_grant_option;
        }
        Ok(())
    }

    /// 範囲の中の、公開済みのある種類のオブジェクト（`ON ALL`）。
    fn objects_in_scope(
        &self,
        roles: &BTreeSet<ObjectId>,
        ctx: NameContext,
        kind: ObjectKind,
        scope: &FutureScope,
    ) -> Result<(ObjectId, Vec<ObjectId>)> {
        let (scope_id, schemas) = match scope {
            FutureScope::Database(name) => {
                let db = self.resolve_for_grants(roles, ObjectKind::Database, ctx, name)?;
                let schemas: Vec<ObjectId> = self
                    .objects
                    .values()
                    .filter(|o| {
                        o.kind == ObjectKind::Schema && o.parent == Some(db) && o.is_active()
                    })
                    .map(|o| o.id)
                    .collect();
                (db, schemas)
            }
            FutureScope::Schema(name) => {
                let s = self.resolve_for_grants(roles, ObjectKind::Schema, ctx, name)?;
                (s, alloc::vec![s])
            }
        };
        let ids = if kind == ObjectKind::Schema {
            match scope {
                FutureScope::Database(_) => schemas,
                FutureScope::Schema(_) => {
                    return Err(invalid("Schemas are not contained in a schema."));
                }
            }
        } else {
            if kind.scope() != Scope::Schema {
                return Err(invalid(format!(
                    "A {} is not contained in a schema.",
                    kind.keyword()
                )));
            }
            self.objects
                .values()
                .filter(|o| o.kind == kind && o.is_active())
                .filter(|o| o.parent.is_some_and(|p| schemas.contains(&p)))
                .map(|o| o.id)
                .collect()
        };
        Ok((scope_id, ids))
    }

    /// `GRANT priv ON ALL <種類>S IN SCHEMA|DATABASE name TO ROLE r`。既存のオブジェクトだけに付与する。
    #[allow(clippy::too_many_arguments)]
    pub fn grant_on_all(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        kind: ObjectKind,
        scope: &FutureScope,
        grantee: &Ident,
        with_grant_option: bool,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let (_, ids) = c.objects_in_scope(rs.all(), ctx, kind, scope)?;
            for id in ids {
                c.grant_on(
                    &rs,
                    GrantTarget::Object(id),
                    privileges,
                    grantee,
                    with_grant_option,
                )?;
            }
            Ok(())
        })
    }

    /// 付与の根拠を自分で持つか（所有、`MANAGE GRANTS`、管理アクセススキーマの所有）。
    /// `WITH GRANT OPTION` による根拠は含めない。
    pub(crate) fn root_authority(&self, roles: &BTreeSet<ObjectId>, target: GrantTarget) -> bool {
        self.root_authority_with(&self.valid_manage_grants_holders(), roles, target)
    }

    fn root_authority_with(
        &self,
        manage_grants: &BTreeSet<ObjectId>,
        roles: &BTreeSet<ObjectId>,
        target: GrantTarget,
    ) -> bool {
        if roles.iter().any(|r| manage_grants.contains(r)) {
            return true;
        }
        match target {
            GrantTarget::Account => false,
            GrantTarget::Object(id) => match self.managed_schema_of(id) {
                Some(schema) => roles.contains(&self.objects[&schema].owner),
                None => self
                    .objects
                    .get(&id)
                    .is_some_and(|o| roles.contains(&o.owner)),
            },
        }
    }

    /// 有効な `MANAGE GRANTS` を直接受け取っているロール。デプロイ時の付与（SECURITYADMIN）を起点に、
    /// 有効な保持者が付与したものだけを不動点までたどる。下流のロールどうしが互いに付与し合っても、
    /// 起点からの経路がなければ有効にならない。
    fn valid_manage_grants_holders(&self) -> BTreeSet<ObjectId> {
        let rows: Vec<GrantKey> = self
            .grants
            .keys()
            .filter(|k| k.target == GrantTarget::Account && k.privilege == Privilege::ManageGrants)
            .copied()
            .collect();
        let mut holders: BTreeSet<ObjectId> = rows
            .iter()
            .filter(|k| self.system_grants.contains(k))
            .map(|k| k.grantee)
            .collect();
        loop {
            let mut changed = false;
            for k in &rows {
                if holders.contains(&k.grantee) {
                    continue;
                }
                if self
                    .role_closure([k.grantor])
                    .iter()
                    .any(|r| holders.contains(r))
                {
                    holders.insert(k.grantee);
                    changed = true;
                }
            }
            if !changed {
                return holders;
            }
        }
    }

    /// 根拠のない付与（`RESTRICT`・`CASCADE` の判定に使う）。
    ///
    /// 付与が有効なのは、付与者が自分で根拠を持つか、付与者の継承するロールが「有効な付与」で
    /// `WITH GRANT OPTION` 付きの権限を受け取っている場合だけ。根拠からたどれる付与を不動点まで集めるので、
    /// 下流のロールどうしが互いに付与し合っていても、根拠からの経路が切れれば両方とも根拠なしになる。
    fn orphaned(
        &self,
        manage_grants: &BTreeSet<ObjectId>,
        target: GrantTarget,
        privilege: Privilege,
    ) -> BTreeSet<GrantKey> {
        let lo = GrantKey {
            target,
            privilege,
            grantee: ObjectId::MIN,
            grantor: ObjectId::MIN,
        };
        let hi = GrantKey {
            target,
            privilege,
            grantee: ObjectId::MAX,
            grantor: ObjectId::MAX,
        };
        let rows: Vec<(GrantKey, bool)> =
            self.grants.range(lo..=hi).map(|(k, v)| (*k, *v)).collect();
        let managed =
            matches!(target, GrantTarget::Object(id) if self.managed_schema_of(id).is_some());
        let closures: Vec<BTreeSet<ObjectId>> = rows
            .iter()
            .map(|(k, _)| self.role_closure([k.grantor]))
            .collect();
        let mut valid = alloc::vec![false; rows.len()];
        for (i, c) in closures.iter().enumerate() {
            valid[i] = self.root_authority_with(manage_grants, c, target);
        }
        if !managed {
            loop {
                let mut changed = false;
                for i in 0..rows.len() {
                    if valid[i] {
                        continue;
                    }
                    let supported = rows
                        .iter()
                        .zip(&valid)
                        .any(|((k, go), ok)| *ok && *go && closures[i].contains(&k.grantee));
                    if supported {
                        valid[i] = true;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        rows.iter()
            .zip(valid)
            .filter(|(_, ok)| !ok)
            .map(|((k, _), _)| *k)
            .collect()
    }

    /// 取り消しで根拠が変わりうる (対象, 権限) の組。
    fn affected_pairs(
        &self,
        target: GrantTarget,
        privilege: Privilege,
    ) -> Vec<(GrantTarget, Privilege)> {
        if target == GrantTarget::Account && privilege == Privilege::ManageGrants {
            let set: BTreeSet<(GrantTarget, Privilege)> = self
                .grants
                .keys()
                .map(|k| (k.target, k.privilege))
                .collect();
            set.into_iter().collect()
        } else {
            alloc::vec![(target, privilege)]
        }
    }

    fn orphaned_in(&self, pairs: &[(GrantTarget, Privilege)]) -> BTreeSet<GrantKey> {
        let manage_grants = self.valid_manage_grants_holders();
        pairs
            .iter()
            .flat_map(|(t, p)| self.orphaned(&manage_grants, *t, *p))
            .collect()
    }

    /// `REVOKE [GRANT OPTION FOR] priv ON <対象> FROM ROLE r [RESTRICT | CASCADE]`（仕様書 §4.3の6）。
    #[allow(clippy::too_many_arguments)]
    pub fn revoke(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        target: &TargetName,
        grantee: &Ident,
        grant_option_only: bool,
        cascade: bool,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all().clone();
            let t = c.resolve_target(&roles, ctx, target)?;
            let g = c.resolve_role(grantee)?;
            c.revoke_on(&roles, t, privileges, g, grant_option_only, cascade)?;
            // CASCADE は別の対象（ステージ）の付与も消しうるので、すべての内部ステージを確かめる。
            c.check_stage_read_prerequisite(None)?;
            Ok(())
        })
    }

    /// `REVOKE [GRANT OPTION FOR] priv ON ALL <種類>S IN SCHEMA|DATABASE name FROM ROLE r [RESTRICT | CASCADE]`。
    /// いまあるオブジェクトのうち、そのロールが権限を受け取っているものから取り消す（将来の付与は
    /// 変えない。`REVOKE ... ON FUTURE` を使う）。1つでも取り消せなければ何も変えない。
    #[allow(clippy::too_many_arguments)]
    pub fn revoke_on_all(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        kind: ObjectKind,
        scope: &FutureScope,
        grantee: &Ident,
        grant_option_only: bool,
        cascade: bool,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all().clone();
            let (_, ids) = c.objects_in_scope(&roles, ctx, kind, scope)?;
            let g = c.resolve_role(grantee)?;
            for id in ids {
                c.revoke_on(
                    &roles,
                    GrantTarget::Object(id),
                    privileges,
                    g,
                    grant_option_only,
                    cascade,
                )?;
            }
            c.check_stage_read_prerequisite(None)?;
            Ok(())
        })
    }

    /// 1つの対象からの取り消し（[`Catalog::revoke`] と [`Catalog::revoke_on_all`] の本体）。
    fn revoke_on(
        &mut self,
        roles: &BTreeSet<ObjectId>,
        t: GrantTarget,
        privileges: &PrivilegeSet,
        g: ObjectId,
        grant_option_only: bool,
        cascade: bool,
    ) -> Result<()> {
        let c = self;
        let display = c.target_display(t);
        let list = c.expand(privileges, c.valid_privileges(t), &display, true)?;
        let any = c.can_revoke_any(roles, t);
        // 管理アクセススキーマの中では、自分が付与した分でも取り消せるのはスキーマの所有者と
        // MANAGE GRANTS だけ（仕様書 §4.3の5。管理アクセスにする前の付与も含む）。
        let managed = matches!(t, GrantTarget::Object(id) if c.managed_schema_of(id).is_some());
        for privilege in list {
            // MANAGE GRANTS は任意の対象の付与の根拠になるので、取り消すときはすべての対象の付与を見る。
            let pairs = c.affected_pairs(t, privilege);
            let before = c.orphaned_in(&pairs);
            let rows: Vec<GrantKey> = c
                .grants
                .keys()
                .filter(|k| k.target == t && k.privilege == privilege && k.grantee == g)
                .copied()
                .collect();
            let mine: Vec<GrantKey> = rows
                .iter()
                .copied()
                .filter(|k| any || (!managed && roles.contains(&k.grantor)))
                .collect();
            if mine.is_empty() {
                if rows.is_empty() {
                    continue;
                }
                return Err(Error::insufficient(
                    &format!("revoke {}", privilege.name()),
                    &display,
                ));
            }
            if mine.iter().any(|k| c.system_grants.contains(k)) {
                return Err(Error::new(
                    ErrorCode::SystemObjectProtected,
                    "Privileges that system roles hold from deployment cannot be revoked.",
                ));
            }
            for k in &mine {
                if grant_option_only {
                    c.grants.insert(*k, false);
                } else {
                    c.grants.remove(k);
                }
            }
            // 再付与分: 取り消しで新たに根拠を失った付与と、取り消したロールから受け継いだ根拠のない付与。
            // 後者を含めるので、所有者の変わる操作で取り消しの前から根拠なしに見えていた付与も取りこぼさない。
            let mut lost: BTreeSet<ObjectId> = BTreeSet::new();
            lost.insert(g);
            loop {
                let dependents: Vec<GrantKey> = c
                    .orphaned_in(&pairs)
                    .into_iter()
                    .filter(|k| {
                        !before.contains(k)
                            || c.role_closure([k.grantor]).iter().any(|r| lost.contains(r))
                    })
                    .collect();
                if dependents.is_empty() {
                    break;
                }
                if !cascade {
                    return Err(Error::new(
                        ErrorCode::DependentGrantsExist,
                        format!(
                            "{} on {display} has been granted onward with WITH GRANT OPTION. Use CASCADE to revoke those grants too.",
                            privilege.name()
                        ),
                    ));
                }
                if dependents.iter().any(|k| c.system_grants.contains(k)) {
                    return Err(Error::new(
                        ErrorCode::SystemObjectProtected,
                        "Privileges that system roles hold from deployment cannot be revoked.",
                    ));
                }
                for k in dependents {
                    c.grants.remove(&k);
                    lost.insert(k.grantee);
                }
            }
        }
        Ok(())
    }

    // ---- 将来の付与 ----

    fn resolve_future_scope(
        &self,
        roles: &BTreeSet<ObjectId>,
        ctx: NameContext,
        scope: &FutureScope,
    ) -> Result<ObjectId> {
        match scope {
            FutureScope::Database(name) => {
                self.resolve_for_grants(roles, ObjectKind::Database, ctx, name)
            }
            FutureScope::Schema(name) => {
                self.resolve_for_grants(roles, ObjectKind::Schema, ctx, name)
            }
        }
    }

    /// 将来の付与を定義できるか: `MANAGE GRANTS`、または管理アクセススキーマの所有ロール。
    fn can_define_future(&self, roles: &BTreeSet<ObjectId>, scope: ObjectId) -> bool {
        if self.has_manage_grants(roles) {
            return true;
        }
        let o = &self.objects[&scope];
        matches!(
            o.detail,
            super::Detail::Schema {
                managed_access: true
            }
        ) && roles.contains(&o.owner)
    }

    fn future_privileges(
        &self,
        kind: ObjectKind,
        scope: ObjectId,
        set: &PrivilegeSet,
        for_revoke: bool,
    ) -> Result<Vec<Privilege>> {
        let scope_kind = self.objects[&scope].kind;
        let ok_kind = match scope_kind {
            ObjectKind::Database => kind == ObjectKind::Schema || kind.scope() == Scope::Schema,
            _ => kind.scope() == Scope::Schema,
        };
        if !ok_kind {
            return Err(invalid(format!(
                "Future grants on {} are not valid in a {}.",
                kind.keyword(),
                scope_kind.keyword()
            )));
        }
        let mut valid: Vec<Privilege> = object_privileges(kind, false).to_vec();
        if kind == ObjectKind::Stage {
            for p in object_privileges(kind, true) {
                if !valid.contains(p) {
                    valid.push(*p);
                }
            }
        }
        self.expand(set, &valid, kind.keyword(), for_revoke)
    }

    /// `GRANT priv ON FUTURE <種類>S IN DATABASE|SCHEMA name TO ROLE r`（仕様書 §4.3の8）。
    #[allow(clippy::too_many_arguments)]
    pub fn grant_future(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        kind: ObjectKind,
        scope: &FutureScope,
        grantee: &Ident,
        with_grant_option: bool,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let s = c.resolve_future_scope(rs.all(), ctx, scope)?;
            let list = c.future_privileges(kind, s, privileges, false)?;
            let g0 = c.resolve_role(grantee)?;
            if kind == ObjectKind::Stage
                && list.contains(&Privilege::Write)
                && !list.contains(&Privilege::Read)
                && !c.future_grants.contains_key(&FutureKey {
                    scope: s,
                    kind,
                    privilege: Privilege::Read,
                    grantee: g0,
                })
            {
                return Err(invalid(
                    "WRITE on future stages requires READ on future stages to be granted first.",
                ));
            }
            let g = c.resolve_role(grantee)?;
            let grantor = c
                .basis_role(&rs, |cl| c.can_define_future(cl, s))
                .ok_or_else(|| {
                    Error::insufficient("grant future privileges on", &c.qualified_name(s))
                })?;
            for privilege in list {
                let entry = c
                    .future_grants
                    .entry(FutureKey {
                        scope: s,
                        kind,
                        privilege,
                        grantee: g,
                    })
                    .or_insert(FutureGrant {
                        grantor,
                        grant_option: false,
                    });
                entry.grant_option |= with_grant_option;
            }
            Ok(())
        })
    }

    /// `REVOKE priv ON FUTURE <種類>S IN DATABASE|SCHEMA name FROM ROLE r`。既存のオブジェクトの付与は残す。
    pub fn revoke_future(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        privileges: &PrivilegeSet,
        kind: ObjectKind,
        scope: &FutureScope,
        grantee: &Ident,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let s = c.resolve_future_scope(rs.all(), ctx, scope)?;
            let list = c.future_privileges(kind, s, privileges, true)?;
            let g = c.resolve_role(grantee)?;
            if !c.can_define_future(rs.all(), s) {
                return Err(Error::insufficient(
                    "revoke future privileges on",
                    &c.qualified_name(s),
                ));
            }
            if kind == ObjectKind::Stage
                && list.contains(&Privilege::Read)
                && !list.contains(&Privilege::Write)
                && c.future_grants.contains_key(&FutureKey {
                    scope: s,
                    kind,
                    privilege: Privilege::Write,
                    grantee: g,
                })
            {
                return Err(invalid("Revoke WRITE on future stages before READ."));
            }
            for privilege in list {
                c.future_grants.remove(&FutureKey {
                    scope: s,
                    kind,
                    privilege,
                    grantee: g,
                });
            }
            Ok(())
        })
    }

    // ---- 所有権 ----

    /// `GRANT OWNERSHIP ON <種類> name TO ROLE r [COPY | REVOKE CURRENT GRANTS]`（仕様書 §4.3の7）。
    pub fn grant_ownership(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        name: &ObjectName,
        to: &Ident,
        current: Option<CurrentGrants>,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let t = c.resolve_target(
                rs.all(),
                ctx,
                &TargetName::Object {
                    kind,
                    name: name.clone(),
                },
            )?;
            let GrantTarget::Object(id) = t else {
                return Err(Error::internal("ownership of the account"));
            };
            c.transfer_ownership(&rs, id, to, current)
        })
    }

    /// `GRANT OWNERSHIP ON ALL <種類>S IN SCHEMA|DATABASE name TO ROLE r ...`。
    pub fn grant_ownership_on_all(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        kind: ObjectKind,
        scope: &FutureScope,
        to: &Ident,
        current: Option<CurrentGrants>,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let (_, ids) = c.objects_in_scope(rs.all(), ctx, kind, scope)?;
            for id in ids {
                c.transfer_ownership(&rs, id, to, current)?;
            }
            Ok(())
        })
    }

    fn transfer_ownership(
        &mut self,
        rs: &RoleSet,
        id: ObjectId,
        to: &Ident,
        current: Option<CurrentGrants>,
    ) -> Result<()> {
        let display = self.qualified_name(id);
        let roles = rs.all();
        let allowed = self.has_manage_grants(roles)
            || match self.managed_schema_of(id) {
                Some(schema) => roles.contains(&self.objects[&schema].owner),
                None => roles.contains(&self.objects[&id].owner),
            };
        if !allowed {
            return Err(Error::insufficient("transfer ownership of", &display));
        }
        if self.is_system_object(id) {
            return Err(Error::new(
                ErrorCode::SystemObjectProtected,
                format!("Ownership of system object '{display}' cannot be transferred."),
            ));
        }
        let new_owner = self.resolve_role(to)?;
        let existing: Vec<GrantKey> = self
            .grants_on(GrantTarget::Object(id))
            .map(|(k, _)| *k)
            .collect();
        match current {
            None if !existing.is_empty() => {
                return Err(Error::new(
                    ErrorCode::CurrentGrantsExist,
                    format!(
                        "'{display}' has existing grants. Specify COPY CURRENT GRANTS or REVOKE CURRENT GRANTS."
                    ),
                ));
            }
            Some(CurrentGrants::Revoke) => {
                for k in existing {
                    self.grants.remove(&k);
                }
            }
            _ => {}
        }
        let target = GrantTarget::Object(id);
        let old_owner = self.objects[&id].owner;
        let had_root: Vec<GrantKey> = self
            .grants_on(target)
            .map(|(k, _)| *k)
            .filter(|k| self.root_authority(&self.role_closure([k.grantor]), target))
            .collect();
        self.object_mut(id)?.owner = new_owner;
        // COPY CURRENT GRANTS: 所有を根拠にしていた付与は、付与者を新しい所有ロールに付け替える。
        // こうしないと、付け替えなかった付与が根拠なしに見え、後の RESTRICT・CASCADE が効かなくなる。
        for k in had_root {
            if self.root_authority(&self.role_closure([k.grantor]), target) {
                continue;
            }
            if let Some(go) = self.grants.remove(&k) {
                let entry = self
                    .grants
                    .entry(GrantKey {
                        grantor: new_owner,
                        ..k
                    })
                    .or_insert(false);
                *entry |= go;
            }
        }
        // 所有で得ていた READ がなくなり、WRITE だけが残る移転は拒否する（仕様書 §4.2）。
        self.check_stage_read_prerequisite(Some(target))?;
        if old_owner != new_owner {
            super::stop_periodic_on_owner_change(self.object_mut(id)?);
        }
        Ok(())
    }

    // ---- SHOW GRANTS ----

    /// `SHOW GRANTS ON <対象>`。対象が見えることが要る。
    pub fn show_grants_on(
        &self,
        p: &Principal,
        ctx: NameContext,
        target: &TargetName,
    ) -> Result<Vec<GrantInfo>> {
        let rs = self.role_set(p)?;
        let t = self.resolve_target(rs.all(), ctx, target)?;
        let mut out = Vec::new();
        if let GrantTarget::Object(id) = t {
            out.push(GrantInfo {
                target: t,
                privilege: Privilege::Ownership,
                grantee: Grantee::Role(self.objects[&id].owner),
                grantor: None,
                grant_option: true,
            });
        }
        out.extend(self.grants_on(t).map(|(k, v)| GrantInfo {
            target: t,
            privilege: k.privilege,
            grantee: Grantee::Role(k.grantee),
            grantor: Some(k.grantor),
            grant_option: *v,
        }));
        Ok(out)
    }

    fn can_inspect_role(&self, rs: &RoleSet, role: ObjectId) -> bool {
        rs.contains(role)
            || rs.contains(self.objects[&role].owner)
            || self.has_manage_grants(rs.all())
    }

    /// `SHOW GRANTS TO ROLE r`: ロールに付与された権限と所有するオブジェクト。
    pub fn show_grants_to_role(&self, p: &Principal, role: &Ident) -> Result<Vec<GrantInfo>> {
        let rs = self.role_set(p)?;
        let r = self.resolve_role(role)?;
        if !self.can_inspect_role(&rs, r) {
            return Err(Error::not_found(&role.to_sql()));
        }
        let mut out: Vec<GrantInfo> = self
            .objects
            .values()
            .filter(|o| o.owner == r && o.is_active())
            .map(|o| GrantInfo {
                target: GrantTarget::Object(o.id),
                privilege: Privilege::Ownership,
                grantee: Grantee::Role(r),
                grantor: None,
                grant_option: true,
            })
            .collect();
        out.extend(
            self.grants
                .iter()
                .filter(|(k, _)| k.grantee == r)
                .map(|(k, v)| GrantInfo {
                    target: k.target,
                    privilege: k.privilege,
                    grantee: Grantee::Role(r),
                    grantor: Some(k.grantor),
                    grant_option: *v,
                }),
        );
        out.extend(
            self.role_edges
                .iter()
                .filter(|((g, _), _)| *g == Grantee::Role(r))
                .map(|((_, granted), by)| GrantInfo {
                    target: GrantTarget::Object(*granted),
                    privilege: Privilege::Usage,
                    grantee: Grantee::Role(r),
                    grantor: Some(*by),
                    grant_option: false,
                }),
        );
        Ok(out)
    }

    /// `SHOW GRANTS TO USER u`: ユーザーに付与されたロール。本人、所有ロール、`MANAGE GRANTS` が見られる。
    pub fn show_grants_to_user(&self, p: &Principal, user: &Ident) -> Result<Vec<GrantInfo>> {
        let rs = self.role_set(p)?;
        let u = self.resolve_user(user)?;
        let allowed = p.user == Some(u)
            || rs.contains(self.objects[&u].owner)
            || self.has_manage_grants(rs.all());
        if !allowed {
            return Err(Error::not_found(&user.to_sql()));
        }
        Ok(self
            .role_edges
            .iter()
            .filter(|((g, _), _)| *g == Grantee::User(u))
            .map(|((_, r), by)| GrantInfo {
                target: GrantTarget::Object(*r),
                privilege: Privilege::Usage,
                grantee: Grantee::User(u),
                grantor: Some(*by),
                grant_option: false,
            })
            .collect())
    }

    /// `SHOW GRANTS OF ROLE r`: ロールが付与されている先。
    pub fn show_grants_of_role(&self, p: &Principal, role: &Ident) -> Result<Vec<GrantInfo>> {
        let rs = self.role_set(p)?;
        let r = self.resolve_role(role)?;
        if !self.can_inspect_role(&rs, r) {
            return Err(Error::not_found(&role.to_sql()));
        }
        Ok(self
            .role_edges
            .iter()
            .filter(|((_, granted), _)| *granted == r)
            .map(|((g, _), by)| GrantInfo {
                target: GrantTarget::Object(r),
                privilege: Privilege::Usage,
                grantee: *g,
                grantor: Some(*by),
                grant_option: false,
            })
            .collect())
    }

    /// `SHOW FUTURE GRANTS TO ROLE r`。`SHOW GRANTS TO ROLE` と同じく、そのロールを使えるか、
    /// 所有しているか、`MANAGE GRANTS` が要る。見えないスキーマ・データベースの将来の付与は返さない
    /// （`MANAGE GRANTS` ならすべて）。
    pub fn show_future_grants_to_role(
        &self,
        p: &Principal,
        role: &Ident,
    ) -> Result<Vec<(FutureKey, FutureGrant)>> {
        let rs = self.role_set(p)?;
        let r = self.resolve_role(role)?;
        if !self.can_inspect_role(&rs, r) {
            return Err(Error::not_found(&role.to_sql()));
        }
        let all = self.has_manage_grants(rs.all());
        Ok(self
            .future_grants
            .iter()
            .filter(|(k, _)| k.grantee == r && self.is_live(k.scope))
            .filter(|(k, _)| all || self.is_visible(rs.all(), k.scope))
            .map(|(k, v)| (*k, *v))
            .collect())
    }

    /// `SHOW FUTURE GRANTS IN SCHEMA|DATABASE name`。
    pub fn show_future_grants(
        &self,
        p: &Principal,
        ctx: NameContext,
        scope: &FutureScope,
    ) -> Result<Vec<(FutureKey, FutureGrant)>> {
        let rs = self.role_set(p)?;
        let s = self.resolve_future_scope(rs.all(), ctx, scope)?;
        Ok(self
            .future_grants
            .iter()
            .filter(|(k, _)| k.scope == s)
            .map(|(k, v)| (*k, *v))
            .collect())
    }
}
