//! ポリシーの割り当てと依存（仕様書 §4.3の14、§7.2、§8.1、§8.2、§9.10）。
//!
//! ポリシーの式はコアでは解釈しない。どのテーブル・ビューのどの列に、どのポリシーが掛かるかだけを決める。

use alloc::collections::{BTreeMap, BTreeSet};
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

/// タグの属性。型（型の系統）ごとに1つのマスキングポリシーを持つ。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TagDetail {
    pub masking_policies: BTreeMap<String, ObjectId>,
}

/// 1つのタグの付与。`column` は列のfield ID（`None` なら表全体）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TagAssignment {
    pub tag: ObjectId,
    pub target: ObjectId,
    pub column: Option<u32>,
    pub value: String,
}

/// ポリシーと列の型を対応づけるときの型の系統。
pub fn tag_type_family(ty: &str) -> Option<&'static str> {
    let base = ty
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    Some(match base.as_str() {
        "NUMBER" | "DECIMAL" | "NUMERIC" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT"
        | "TINYINT" | "BYTEINT" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION"
        | "REAL" => "NUMBER",
        "VARCHAR" | "STRING" | "TEXT" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" => "TEXT",
        "BOOLEAN" => "BOOLEAN",
        "DATE" => "DATE",
        "TIME" => "TIME",
        "TIMESTAMP" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" | "DATETIME" => {
            "TIMESTAMP"
        }
        "BINARY" | "VARBINARY" => "BINARY",
        "VARIANT" => "VARIANT",
        "OBJECT" => "OBJECT",
        "ARRAY" => "ARRAY",
        _ => return None,
    })
}

/// ポリシー署名の最初の引数名（`VAL VARCHAR` または `(VAL VARCHAR)`）。正規化した識別子を返す。
fn first_policy_argument(signature: &str) -> Option<String> {
    let s = signature.trim();
    let s = s.strip_prefix('(').map_or(s, str::trim_start);
    if let Some(rest) = s.strip_prefix('"') {
        let mut chars = rest.chars().peekable();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    return (!out.is_empty()).then_some(out);
                }
            } else {
                out.push(c);
            }
        }
        return None;
    }
    let end = s
        .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ','))
        .unwrap_or(s.len());
    (end > 0).then(|| s[..end].to_ascii_uppercase())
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

    /// タグを名前で特定する。アカウントの `APPLY TAG` があれば、タグ自体の権限がなくても
    /// 親の `USAGE` で特定できる（割り当てと同じ規則。仕様書 §9.10.1）。
    fn resolve_tag(
        &self,
        roles: &BTreeSet<ObjectId>,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        if !self.holds(roles, GrantTarget::Account, Privilege::ApplyTag) {
            return self.resolve_visible(roles, ObjectKind::Tag, ctx, name);
        }
        let parent = self.resolve_parent(ObjectKind::Tag, ctx, name)?;
        self.lookup(ObjectKind::Tag, parent, name.name())
            .filter(|id| self.is_live(*id) && self.parents_usable(roles, *id))
            .ok_or_else(|| Error::not_found(&name.to_sql()))
    }

    fn check_tag_apply(
        &self,
        roles: &BTreeSet<ObjectId>,
        tag: ObjectId,
        display: &str,
    ) -> Result<()> {
        if !self.holds(roles, GrantTarget::Object(tag), Privilege::Apply)
            && !self.holds(roles, GrantTarget::Account, Privilege::ApplyTag)
        {
            return Err(Error::insufficient("apply", display));
        }
        Ok(())
    }

    /// すべてのタグの付与。
    pub fn tag_assignments_all(&self) -> Vec<TagAssignment> {
        self.tag_assignments
            .iter()
            .map(|((tag, target, column), binding)| TagAssignment {
                tag: *tag,
                target: *target,
                column: *column,
                value: binding.value.clone(),
            })
            .collect()
    }

    /// 対象（表）に付いたタグの付与。
    pub fn tag_assignments_on(&self, target: ObjectId) -> Vec<TagAssignment> {
        self.tag_assignments
            .iter()
            .filter(|((_, t, _), _)| *t == target)
            .map(|((tag, target, column), binding)| TagAssignment {
                tag: *tag,
                target: *target,
                column: *column,
                value: binding.value.clone(),
            })
            .collect()
    }

    /// タグの型に対応するマスキングポリシー。
    pub fn tag_masking_policy(&self, tag: ObjectId, type_key: &str) -> Option<ObjectId> {
        self.objects
            .get(&tag)
            .and_then(|o| o.detail.tag())
            .and_then(|d| d.masking_policies.get(type_key).copied())
    }

    /// タグのマスキングポリシー（型キー → ポリシー）。
    pub fn tag_masking_policies(&self, tag: ObjectId) -> &BTreeMap<String, ObjectId> {
        static EMPTY: BTreeMap<String, ObjectId> = BTreeMap::new();
        self.objects
            .get(&tag)
            .and_then(|o| o.detail.tag())
            .map_or(&EMPTY, |d| &d.masking_policies)
    }

    /// 列に直接のマスキングポリシーか、型の合うタグ由来のマスキングポリシーが掛かるか。
    /// ポリシーの適用は列名ではなく、不変の field ID と論理型の系統で判定する。
    pub fn column_masked(&self, table: ObjectId, field_id: u32) -> bool {
        if self.assignments.contains_key(&AssignmentKey::Masking {
            target: table,
            column: field_id,
        }) {
            return true;
        }
        let Some(column) = self
            .objects
            .get(&table)
            .and_then(|o| o.detail.columns())
            .and_then(|columns| columns.iter().find(|c| c.field_id == field_id))
        else {
            return false;
        };
        let Some(key) = tag_type_family(&column.logical_type) else {
            return false;
        };
        self.tag_assignments
            .iter()
            .any(|((tag, target, column), _)| {
                *target == table
                    && column.is_none_or(|field| field == field_id)
                    && self.tag_masking_policy(*tag, key).is_some()
            })
    }

    /// タグを表または列に設定する。`column` が `None` なら表全体。
    pub fn set_tags(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: Option<&Ident>,
        entries: &[(ObjectName, String)],
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let t = c.resolve_visible(roles, ObjectKind::Table, ctx, table)?;
            c.check_privilege_with(&rs, t, Privilege::Ownership)?;
            let field = match column {
                Some(name) => Some(c.resolve_columns(t, core::slice::from_ref(name))?[0]),
                None => None,
            };
            let mut resolved = Vec::with_capacity(entries.len());
            for (name, value) in entries {
                let tag = c.resolve_tag(roles, ctx, name)?;
                c.check_tag_apply(roles, tag, &name.to_sql())?;
                resolved.push((tag, value.clone()));
            }
            for (tag, value) in resolved {
                let key = (tag, t, field);
                let inherited = c
                    .tag_assignments
                    .get(&key)
                    .is_some_and(|binding| binding.inherited_from_clone);
                if inherited && !c.can_override_inherited_tag(roles, tag) {
                    return Err(Error::insufficient(
                        "change a tag inherited by CLONE; it requires the masking policy ownership or MANAGE GRANTS for",
                        &c.qualified_name(tag),
                    ));
                }
                c.tag_assignments.insert(
                    key,
                    super::TagBinding {
                        value,
                        inherited_from_clone: inherited,
                    },
                );
                c.bump_object_version(tag);
            }
            c.validate_tag_masks(t)?;
            c.bump_object_version(t);
            Ok(())
        })
    }

    /// 表または列のタグを解除する。
    pub fn unset_tags(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        table: &ObjectName,
        column: Option<&Ident>,
        tags: &[ObjectName],
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let t = c.resolve_visible(roles, ObjectKind::Table, ctx, table)?;
            c.check_privilege_with(&rs, t, Privilege::Ownership)?;
            let field = match column {
                Some(name) => Some(c.resolve_columns(t, core::slice::from_ref(name))?[0]),
                None => None,
            };
            let mut resolved = Vec::with_capacity(tags.len());
            for name in tags {
                let tag = c.resolve_tag(roles, ctx, name)?;
                c.check_tag_apply(roles, tag, &name.to_sql())?;
                resolved.push(tag);
            }
            let mut changed = false;
            for tag in resolved {
                let key = (tag, t, field);
                let inherited = c
                    .tag_assignments
                    .get(&key)
                    .is_some_and(|binding| binding.inherited_from_clone);
                if inherited && !c.can_override_inherited_tag(roles, tag) {
                    return Err(Error::insufficient(
                        "remove a tag inherited by CLONE; it requires the masking policy ownership or MANAGE GRANTS for",
                        &c.qualified_name(tag),
                    ));
                }
                if c.tag_assignments.remove(&key).is_some() {
                    changed = true;
                    c.bump_object_version(tag);
                }
            }
            if changed {
                c.bump_object_version(t);
            }
            Ok(())
        })
    }

    /// CLONEで引き継いだタグの付与を外す・変えるには、タグに付いたマスキングポリシーの
    /// `OWNERSHIP` か `MANAGE GRANTS` が要る（仕様書 §4.3の14、§9.10.1）。
    fn can_override_inherited_tag(&self, roles: &BTreeSet<ObjectId>, tag: ObjectId) -> bool {
        if self.holds(roles, GrantTarget::Account, Privilege::ManageGrants) {
            return true;
        }
        let policies: Vec<ObjectId> = self.tag_masking_policies(tag).values().copied().collect();
        policies
            .iter()
            .all(|p| self.holds(roles, GrantTarget::Object(*p), Privilege::Ownership))
    }

    /// タグのマスキングポリシーを設定・解除する対象を解決し、タグの `OWNERSHIP` を確かめる。
    /// `if_exists` は見つからないタグだけを成功扱いにする（参照先のポリシー不在は握りつぶさない）。
    pub fn tag_masking_target(
        &self,
        p: &Principal,
        ctx: NameContext,
        tag_name: &ObjectName,
        if_exists: bool,
    ) -> Result<Option<ObjectId>> {
        let rs = self.role_set(p)?;
        let roles = rs.all();
        let tag = match self.resolve_tag_for_masking(roles, ctx, tag_name) {
            Ok(tag) => tag,
            Err(e) if if_exists && e.code == ErrorCode::ObjectNotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !self.holds(roles, GrantTarget::Object(tag), Privilege::Ownership) {
            return Err(Error::insufficient("manage", &tag_name.to_sql()));
        }
        Ok(Some(tag))
    }

    /// タグに型の合うマスキングポリシーを設定する。同じタグの同じ型には1件。
    pub fn set_tag_masking_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        tag_name: &ObjectName,
        policy_name: &ObjectName,
        type_key: String,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let tag = c.resolve_tag_for_masking(roles, ctx, tag_name)?;
            if !c.holds(roles, GrantTarget::Object(tag), Privilege::Ownership) {
                return Err(Error::insufficient("manage", &tag_name.to_sql()));
            }
            let pol = c.resolve_policy(roles, ObjectKind::MaskingPolicy, ctx, policy_name)?;
            if !c.holds(roles, GrantTarget::Object(pol), Privilege::Apply)
                && !c.holds(roles, GrantTarget::Account, Privilege::ApplyMaskingPolicy)
            {
                return Err(Error::insufficient("apply", &policy_name.to_sql()));
            }
            let Detail::Tag(detail) = &mut c.object_mut(tag)?.detail else {
                return Err(Error::internal("tag without tag detail"));
            };
            if let Some(existing) = detail.masking_policies.get(&type_key)
                && *existing != pol
            {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    format!(
                        "Tag '{}' already has a masking policy for type {}.",
                        tag_name.to_sql(),
                        type_key
                    ),
                ));
            }
            detail.masking_policies.insert(type_key, pol);
            let targets: BTreeSet<ObjectId> = c
                .tag_assignments
                .keys()
                .filter(|(t, _, _)| *t == tag)
                .map(|(_, target, _)| *target)
                .collect();
            for target in &targets {
                c.validate_tag_masks(*target)?;
            }
            c.bump_object_version(tag);
            for target in targets {
                c.bump_object_version(target);
            }
            Ok(())
        })
    }

    /// タグのマスキングポリシーを解除する。`policy` が `None` なら全件。
    pub fn unset_tag_masking_policy(
        &mut self,
        p: &Principal,
        ctx: NameContext,
        tag_name: &ObjectName,
        policy: Option<&ObjectName>,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let roles = rs.all();
            let tag = c.resolve_tag_for_masking(roles, ctx, tag_name)?;
            if !c.holds(roles, GrantTarget::Object(tag), Privilege::Ownership) {
                return Err(Error::insufficient("manage", &tag_name.to_sql()));
            }
            let account_apply = c.holds(roles, GrantTarget::Account, Privilege::ApplyMaskingPolicy);
            let wanted = match policy {
                Some(name) => {
                    let pol = c.resolve_policy(roles, ObjectKind::MaskingPolicy, ctx, name)?;
                    if !account_apply && !c.holds(roles, GrantTarget::Object(pol), Privilege::Apply)
                    {
                        return Err(Error::insufficient("apply", &c.qualified_name(pol)));
                    }
                    Some(pol)
                }
                None => {
                    for pol in c.tag_masking_policies(tag).values() {
                        if !account_apply
                            && !c.holds(roles, GrantTarget::Object(*pol), Privilege::Apply)
                        {
                            return Err(Error::insufficient("apply", &c.qualified_name(*pol)));
                        }
                    }
                    None
                }
            };
            let Detail::Tag(detail) = &mut c.object_mut(tag)?.detail else {
                return Err(Error::internal("tag without tag detail"));
            };
            if let Some(pol) = wanted {
                detail.masking_policies.retain(|_, p| *p != pol);
            } else {
                detail.masking_policies.clear();
            }
            let targets: BTreeSet<ObjectId> = c
                .tag_assignments
                .keys()
                .filter(|(t, _, _)| *t == tag)
                .map(|(_, target, _)| *target)
                .collect();
            c.bump_object_version(tag);
            for target in targets {
                c.bump_object_version(target);
            }
            Ok(())
        })
    }

    fn resolve_tag_for_masking(
        &self,
        roles: &BTreeSet<ObjectId>,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        if self.holds(roles, GrantTarget::Account, Privilege::ApplyMaskingPolicy)
            || self.holds(roles, GrantTarget::Account, Privilege::ApplyTag)
        {
            let parent = self.resolve_parent(ObjectKind::Tag, ctx, name)?;
            self.lookup(ObjectKind::Tag, parent, name.name())
                .filter(|id| self.is_live(*id) && self.parents_usable(roles, *id))
                .ok_or_else(|| Error::not_found(&name.to_sql()))
        } else {
            self.resolve_visible(roles, ObjectKind::Tag, ctx, name)
        }
    }

    /// 対象の列に、異なるタグ由来の異なるマスキングポリシーが競合していないか、
    /// 循環していないか、ポリシーの引数名が対象の列名と重ならないかを確かめる。
    pub(super) fn validate_tag_masks(&self, target: ObjectId) -> Result<()> {
        let Some(columns) = self.objects.get(&target).and_then(|o| o.detail.columns()) else {
            return Ok(());
        };
        let assigned: Vec<(ObjectId, Option<u32>)> = self
            .tag_assignments
            .keys()
            .filter(|(_, t, _)| *t == target)
            .map(|(tag, _, column)| (*tag, *column))
            .collect();
        for column in columns {
            let Some(key) = tag_type_family(&column.logical_type) else {
                continue;
            };
            let mut tags = BTreeSet::new();
            for (tag, assigned_column) in &assigned {
                if assigned_column.is_none() || *assigned_column == Some(column.field_id) {
                    tags.insert(*tag);
                }
            }
            let mut policy = None;
            for tag in tags {
                if let Some(pol) = self.tag_masking_policy(tag, key) {
                    if let Some(existing) = policy
                        && existing != pol
                    {
                        return Err(Error::new(
                            ErrorCode::InvalidState,
                            format!(
                                "Different tags apply conflicting masking policies to column '{}'.",
                                column.name.to_sql()
                            ),
                        ));
                    }
                    if self.creates_policy_cycle(target, pol) {
                        return Err(Error::new(
                            ErrorCode::InvalidState,
                            "The tag masking policy would create a cycle.",
                        ));
                    }
                    if let Some(detail) = self.objects.get(&pol).and_then(|o| o.detail.policy())
                        && let Some(arg) = first_policy_argument(&detail.signature)
                        && columns.iter().any(|c| c.name.as_str() == arg)
                    {
                        return Err(Error::new(
                            ErrorCode::InvalidParameterValue,
                            format!(
                                "The argument {arg} of policy {} has the same name as a column of {}; rename the argument.",
                                self.qualified_name(pol),
                                self.qualified_name(target)
                            ),
                        ));
                    }
                    policy = Some(pol);
                }
            }
        }
        Ok(())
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
                for tag in self
                    .tag_assignments
                    .keys()
                    .filter(|(_, target, _)| target == t)
                    .map(|(tag, _, _)| tag)
                {
                    stack.extend(self.tag_masking_policies(*tag).values().copied());
                }
            }
        }
        false
    }

    /// CLONEで継承したタグのうち、この列に実際に効いているマスキングポリシー。
    fn inherited_tag_mask_policies(&self, target: ObjectId, column: u32) -> Vec<ObjectId> {
        let Some(column) = self
            .objects
            .get(&target)
            .and_then(|o| o.detail.columns())
            .and_then(|columns| columns.iter().find(|c| c.field_id == column))
        else {
            return Vec::new();
        };
        let Some(type_key) = tag_type_family(&column.logical_type) else {
            return Vec::new();
        };
        let mut policies = BTreeSet::new();
        for ((tag, object, assigned_column), binding) in &self.tag_assignments {
            if *object != target || !binding.inherited_from_clone {
                continue;
            }
            let applies = match assigned_column {
                None => true,
                Some(field) => *field == column.field_id,
            };
            if applies && let Some(policy) = self.tag_masking_policy(*tag, type_key) {
                policies.insert(policy);
            }
        }
        policies.into_iter().collect()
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
            // 継承されたタグ由来のマスクを直接付与で上書きして外すには、元のポリシーの
            // OWNERSHIP か MANAGE GRANTS が要る（仕様書 §4.3の14、§9.10.1）。
            let roles = rs.all();
            if !c.holds(roles, GrantTarget::Account, Privilege::ManageGrants) {
                for inherited in c.inherited_tag_mask_policies(t, columns[0]) {
                    if !c.holds(roles, GrantTarget::Object(inherited), Privilege::Ownership) {
                        return Err(Error::insufficient(
                            "override a masking policy inherited by CLONE; it requires OWNERSHIP of",
                            &c.qualified_name(inherited),
                        ));
                    }
                }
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
            let mut targets: Vec<ObjectId> = c
                .assignments
                .values()
                .filter(|a| a.policy == pol)
                .map(|a| a.target)
                .collect();
            for o in c.objects.values() {
                let Detail::Tag(detail) = &o.detail else {
                    continue;
                };
                if detail.masking_policies.values().any(|p| *p == pol) {
                    targets.extend(
                        c.tag_assignments
                            .keys()
                            .filter(|(tag, _, _)| *tag == o.id)
                            .map(|(_, target, _)| *target),
                    );
                }
            }
            targets.sort_unstable();
            targets.dedup();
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
            let mut affected: Vec<ObjectId> = c
                .assignments
                .values()
                .filter(|a| a.policy == pol)
                .map(|a| a.target)
                .collect();
            for o in c.objects.values() {
                if let Detail::Tag(detail) = &o.detail
                    && detail.masking_policies.values().any(|p| *p == pol)
                {
                    affected.extend(
                        c.tag_assignments
                            .keys()
                            .filter(|(tag, _, _)| *tag == o.id)
                            .map(|(_, target, _)| *target),
                    );
                }
            }
            c.bump_object_version(pol);
            for t in affected {
                c.bump_object_version(t);
            }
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
