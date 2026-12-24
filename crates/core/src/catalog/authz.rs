//! 権限の判定（仕様書 §4.3）と名前の解決（仕様書 §3.4）。

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use super::{Catalog, GrantKey, GrantTarget, Grantee, NameContext};
use crate::error::{Error, ErrorCode, Result};
use crate::id::ObjectId;
use crate::ident::ObjectName;
use crate::kind::{ObjectKind, Scope};
use crate::privilege::Privilege;

/// 文を実行する主体。セッションから作る（[`Catalog::principal`]）。
///
/// `user = None` の主体は、ロールが付与されているかを確かめない。ビューやポリシーの所有ロールでの判定など、
/// 制御プレーンの信頼したコードだけが作る（利用者の入力から作らない）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Principal {
    /// 利用者。タスクなど、ロールだけで動く主体では `None`（段階2）。
    pub user: Option<ObjectId>,
    pub primary_role: ObjectId,
    /// セカンダリロール（`USE SECONDARY ROLES` で有効にしたもの。`ALL` は展開済み）。
    pub secondary_roles: Vec<ObjectId>,
}

impl Principal {
    /// ロールだけの主体（ビューの所有ロール、ポリシーの所有ロールでの判定に使う）。
    pub fn role(role: ObjectId) -> Principal {
        Principal {
            user: None,
            primary_role: role,
            secondary_roles: Vec::new(),
        }
    }
}

/// 有効なロールの集合（仕様書 §2）。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RoleSet {
    /// 主ロール、続いて名前順のセカンダリロール。
    activated: Vec<ObjectId>,
    all: BTreeSet<ObjectId>,
    primary_closure: BTreeSet<ObjectId>,
}

impl RoleSet {
    pub fn primary(&self) -> ObjectId {
        self.activated[0]
    }

    /// 主ロールとセカンダリロール（継承したものを含まない）。
    pub fn activated(&self) -> &[ObjectId] {
        &self.activated
    }

    /// 主ロール・セカンダリロールと、それらが継承するすべてのロール。
    pub fn all(&self) -> &BTreeSet<ObjectId> {
        &self.all
    }

    /// 主ロールと、それが継承するロール（オブジェクトの作成の判定に使う。仕様書 §4.3の9）。
    pub fn primary_closure(&self) -> &BTreeSet<ObjectId> {
        &self.primary_closure
    }

    pub fn contains(&self, role: ObjectId) -> bool {
        self.all.contains(&role)
    }
}

fn role_not_found() -> Error {
    Error::new(
        ErrorCode::ObjectNotFound,
        "Role does not exist or not authorized.",
    )
}

impl Catalog {
    /// ロールの継承の閉包。すべてのロールは `PUBLIC` を継承する（仕様書 §4.1）。
    pub fn role_closure(&self, roots: impl IntoIterator<Item = ObjectId>) -> BTreeSet<ObjectId> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<ObjectId> = roots.into_iter().collect();
        stack.push(self.system.public);
        while let Some(r) = stack.pop() {
            if !seen.insert(r) {
                continue;
            }
            for ((_, role), _) in self
                .role_edges
                .range((Grantee::Role(r), ObjectId::MIN)..=(Grantee::Role(r), ObjectId::MAX))
            {
                stack.push(*role);
            }
        }
        seen
    }

    /// ユーザーに直接付与されたロール。
    pub fn user_direct_roles(&self, user: ObjectId) -> Vec<ObjectId> {
        self.role_edges
            .range((Grantee::User(user), ObjectId::MIN)..=(Grantee::User(user), ObjectId::MAX))
            .map(|((_, r), _)| *r)
            .collect()
    }

    /// ユーザーが使えるロール（直接・間接に付与されたロールと `PUBLIC`）。
    pub fn available_roles(&self, user: ObjectId) -> BTreeSet<ObjectId> {
        self.role_closure(self.user_direct_roles(user))
    }

    fn is_active_role(&self, id: ObjectId) -> bool {
        self.objects
            .get(&id)
            .is_some_and(|o| o.kind == ObjectKind::Role && o.is_active())
    }

    /// 主体の有効なロールの集合を、今の付与で作り直す。
    ///
    /// セッションを開いた後に取り消されたロールは含めない。主ロールが取り消されていれば文を拒否する。
    pub fn role_set(&self, p: &Principal) -> Result<RoleSet> {
        if !self.is_active_role(p.primary_role) {
            return Err(role_not_found());
        }
        let available = match p.user {
            Some(u) => {
                let user = self
                    .objects
                    .get(&u)
                    .filter(|o| o.kind == ObjectKind::User && o.is_active())
                    .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "User does not exist."))?;
                if let super::Detail::User(detail) = &user.detail
                    && detail.disabled
                {
                    return Err(Error::new(ErrorCode::InvalidState, "User is disabled."));
                }
                Some(self.available_roles(u))
            }
            None => None,
        };
        if let Some(av) = &available
            && !av.contains(&p.primary_role)
        {
            return Err(role_not_found());
        }
        let mut secondaries: Vec<ObjectId> = p
            .secondary_roles
            .iter()
            .copied()
            .filter(|r| *r != p.primary_role && self.is_active_role(*r))
            .filter(|r| available.as_ref().is_none_or(|av| av.contains(r)))
            .collect();
        secondaries.sort_by(|a, b| {
            let na = &self.objects[a].name;
            let nb = &self.objects[b].name;
            na.cmp(nb).then(a.cmp(b))
        });
        secondaries.dedup();
        let mut activated = alloc::vec![p.primary_role];
        activated.extend(secondaries);
        Ok(RoleSet {
            all: self.role_closure(activated.iter().copied()),
            primary_closure: self.role_closure([p.primary_role]),
            activated,
        })
    }

    /// 1つのロールだけの集合（definerのビュー、ポリシーの所有ロール。仕様書 §4.3の11・12）。
    pub fn role_set_for_role(&self, role: ObjectId) -> Result<RoleSet> {
        self.role_set(&Principal::role(role))
    }

    /// 付与の根拠になるロール（仕様書 §4.3の9）。主ロールが根拠になれば主ロール、
    /// ならなければ根拠になるセカンダリロールのうち名前順で最初のもの。
    pub(crate) fn basis_role(
        &self,
        rs: &RoleSet,
        pred: impl Fn(&BTreeSet<ObjectId>) -> bool,
    ) -> Option<ObjectId> {
        for (i, r) in rs.activated.iter().enumerate() {
            let ok = if i == 0 {
                pred(&rs.primary_closure)
            } else {
                pred(&self.role_closure([*r]))
            };
            if ok {
                return Some(*r);
            }
        }
        None
    }

    fn grant_range(
        &self,
        target: GrantTarget,
        privilege: Privilege,
    ) -> impl Iterator<Item = (&GrantKey, &bool)> {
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
        self.grants.range(lo..=hi)
    }

    pub(crate) fn grants_on(
        &self,
        target: GrantTarget,
    ) -> impl Iterator<Item = (&GrantKey, &bool)> {
        let lo = GrantKey {
            target,
            privilege: Privilege::FIRST,
            grantee: ObjectId::MIN,
            grantor: ObjectId::MIN,
        };
        let hi = GrantKey {
            target,
            privilege: Privilege::LAST,
            grantee: ObjectId::MAX,
            grantor: ObjectId::MAX,
        };
        self.grants.range(lo..=hi)
    }

    /// ロールの集合が権限を持つか（所有ロールはすべての権限を持つ。仕様書 §4.3の2・3）。
    pub fn holds(
        &self,
        roles: &BTreeSet<ObjectId>,
        target: GrantTarget,
        privilege: Privilege,
    ) -> bool {
        if let GrantTarget::Object(id) = target {
            match self.objects.get(&id) {
                Some(o) if roles.contains(&o.owner) => return true,
                Some(_) => {}
                None => return false,
            }
            if privilege == Privilege::Ownership {
                return false;
            }
        }
        self.grant_range(target, privilege)
            .any(|(k, _)| roles.contains(&k.grantee))
    }

    /// `WITH GRANT OPTION` 付きで権限を持つか。
    pub(crate) fn holds_with_grant_option(
        &self,
        roles: &BTreeSet<ObjectId>,
        target: GrantTarget,
        privilege: Privilege,
    ) -> bool {
        self.grant_range(target, privilege)
            .any(|(k, go)| *go && roles.contains(&k.grantee))
    }

    /// いずれかの権限を持つか（「見える」の判定に使う）。
    pub fn has_any_privilege(&self, roles: &BTreeSet<ObjectId>, id: ObjectId) -> bool {
        match self.objects.get(&id) {
            Some(o) if roles.contains(&o.owner) => true,
            Some(_) => self
                .grants_on(GrantTarget::Object(id))
                .any(|(k, _)| roles.contains(&k.grantee)),
            None => false,
        }
    }

    /// アクセスの前提: スキーマ内のオブジェクトにはデータベースとスキーマの `USAGE`、
    /// スキーマにはデータベースの `USAGE` が要る（仕様書 §4.3の1）。
    pub fn parents_usable(&self, roles: &BTreeSet<ObjectId>, id: ObjectId) -> bool {
        let (schema, db) = self.schema_and_database(id);
        [schema, db]
            .into_iter()
            .flatten()
            .all(|p| self.holds(roles, GrantTarget::Object(p), Privilege::Usage))
    }

    /// オブジェクトが見えるか: 公開済みで、親を使え、いずれかの権限を持つ。
    /// ロールは、有効なロールの集合に含まれていれば見える。
    pub fn is_visible(&self, roles: &BTreeSet<ObjectId>, id: ObjectId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        self.is_visible_ignoring_state(roles, id)
    }

    /// 状態を問わずに見えるか（削除済みのものの `UNDROP`・`SHOW ... HISTORY` に使う）。
    pub(crate) fn is_visible_ignoring_state(
        &self,
        roles: &BTreeSet<ObjectId>,
        id: ObjectId,
    ) -> bool {
        let Some(o) = self.objects.get(&id) else {
            return false;
        };
        match o.kind {
            ObjectKind::Role => roles.contains(&id) || self.has_any_privilege(roles, id),
            _ => self.parents_usable(roles, id) && self.has_any_privilege(roles, id),
        }
    }

    /// 権限を確かめる。見えなければ `OBJECT_NOT_FOUND`、見えて権限が足りなければ `INSUFFICIENT_PRIVILEGES`。
    pub(crate) fn authorize(
        &self,
        roles: &BTreeSet<ObjectId>,
        id: ObjectId,
        privilege: Privilege,
        display: &str,
    ) -> Result<()> {
        if !self.is_visible(roles, id) {
            return Err(Error::not_found(display));
        }
        if !self.holds(roles, GrantTarget::Object(id), privilege) {
            return Err(Error::insufficient(
                privilege.name(),
                &self.qualified_name(id),
            ));
        }
        Ok(())
    }

    /// 主体がオブジェクトに権限を持つかを確かめる（文の認可。仕様書 §4.3の1〜3・9）。
    pub fn check_privilege(&self, p: &Principal, id: ObjectId, privilege: Privilege) -> Result<()> {
        let rs = self.role_set(p)?;
        self.authorize(rs.all(), id, privilege, &self.qualified_name(id))
    }

    /// あらかじめ作った有効なロールの集合で確かめる（同じ文の中で何度も判定する場合）。
    pub fn check_privilege_with(
        &self,
        rs: &RoleSet,
        id: ObjectId,
        privilege: Privilege,
    ) -> Result<()> {
        self.authorize(rs.all(), id, privilege, &self.qualified_name(id))
    }

    /// アカウントの権限を持つか。
    pub fn has_account_privilege(&self, rs: &RoleSet, privilege: Privilege) -> bool {
        self.holds(rs.all(), GrantTarget::Account, privilege)
    }

    // ---- 名前の解決 ----

    fn live_or_not_found(&self, id: Option<ObjectId>, display: &str) -> Result<ObjectId> {
        match id {
            Some(id) if self.is_live(id) => Ok(id),
            _ => Err(Error::not_found(display)),
        }
    }

    fn current_database(&self, ctx: NameContext, display: &str) -> Result<ObjectId> {
        match ctx.database {
            None => Err(Error::new(
                ErrorCode::NoCurrentDatabase,
                "This session does not have a current database. Call 'USE DATABASE', or use a qualified name.",
            )),
            Some(db) => self.live_or_not_found(Some(db), display),
        }
    }

    /// 名前の親（データベースかスキーマ）を解決する。権限は見ない。
    pub(crate) fn resolve_parent(
        &self,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<Option<ObjectId>> {
        let display = Self::display(name);
        let parts = name.parts();
        let syntax = || {
            Error::new(
                ErrorCode::SyntaxError,
                alloc::format!("Invalid name for a {}: {display}", kind.keyword()),
            )
        };
        match kind.scope() {
            Scope::Account => {
                if parts.len() == 1 {
                    Ok(None)
                } else {
                    Err(syntax())
                }
            }
            Scope::Database => match parts.len() {
                1 => self.current_database(ctx, &display).map(Some),
                2 => {
                    let db = self.lookup(ObjectKind::Database, None, &parts[0]);
                    self.live_or_not_found(db, &display).map(Some)
                }
                _ => Err(syntax()),
            },
            Scope::Schema => match parts.len() {
                1 => {
                    self.current_database(ctx, &display)?;
                    match ctx.schema {
                        None => Err(Error::new(
                            ErrorCode::NoCurrentSchema,
                            "This session does not have a current schema. Call 'USE SCHEMA', or use a qualified name.",
                        )),
                        Some(s) => self.live_or_not_found(Some(s), &display).map(Some),
                    }
                }
                2 => {
                    let db = self.current_database(ctx, &display)?;
                    let schema = self.lookup(ObjectKind::Schema, Some(db), &parts[0]);
                    self.live_or_not_found(schema, &display).map(Some)
                }
                3 => {
                    let db = self.lookup(ObjectKind::Database, None, &parts[0]);
                    let db = self.live_or_not_found(db, &display)?;
                    let schema = self.lookup(ObjectKind::Schema, Some(db), &parts[1]);
                    self.live_or_not_found(schema, &display).map(Some)
                }
                _ => Err(syntax()),
            },
        }
    }

    /// 名前を解決し、見えるものだけを返す。見えないものは存在しないものと同じエラー（仕様書 §1の5）。
    pub(crate) fn resolve_visible(
        &self,
        roles: &BTreeSet<ObjectId>,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let display = Self::display(name);
        let parent = self.resolve_parent(kind, ctx, name)?;
        match self.lookup(kind, parent, name.name()) {
            Some(id) if self.is_visible(roles, id) => Ok(id),
            _ => Err(Error::not_found(&display)),
        }
    }

    /// 主体から見える名前を解決する（制御プレーンの文がオブジェクトを特定するのに使う）。
    pub fn resolve(
        &self,
        p: &Principal,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let rs = self.role_set(p)?;
        self.resolve_visible(rs.all(), kind, ctx, name)
    }

    /// 名前と親の存在だけを確かめて解決する（Task の WHEN の Stream など、作成時の権限と別に
    /// 参照先の同一性を固定するため）。見つからない場合は存在を明かさない同じエラーにする。
    pub fn resolve_existing(
        &self,
        kind: ObjectKind,
        ctx: NameContext,
        name: &ObjectName,
    ) -> Result<ObjectId> {
        let display = Self::display(name);
        let parent = self.resolve_parent(kind, ctx, name)?;
        self.lookup(kind, parent, name.name())
            .filter(|id| self.is_live(*id))
            .ok_or_else(|| Error::not_found(&display))
    }
}
