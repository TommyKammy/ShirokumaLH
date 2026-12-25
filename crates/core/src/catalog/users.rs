//! デプロイ時の初期状態、ユーザー、最初の管理者、管理者を0人にしない規則、登録待ち（仕様書 §4.1、§5.3）。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use super::{
    Catalog, Detail, GrantKey, GrantTarget, Grantee, NameContext, Object, ObjectState, SystemRoles,
};
use crate::catalog::{CreateMode, CreateOutcome, NewObject, Principal};
use crate::error::{Error, ErrorCode, Result};
use crate::id::{ExternalId, ObjectId, RegistrationId, Timestamp};
use crate::ident::{Ident, ObjectName};
use crate::kind::ObjectKind;
use crate::param::{Param, ParamLevel, ParamValue, Params};
use crate::privilege::Privilege;

/// ユーザーの `DEFAULT_SECONDARY_ROLES`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DefaultSecondaryRoles {
    All,
    None,
}

/// ユーザーの属性（仕様書 §5.3の「ユーザーの属性」）。パスワードはSQLでは扱わない。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct UserDetail {
    pub login_name: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub external_id: ExternalId,
    pub default_role: Option<Ident>,
    pub default_secondary_roles: DefaultSecondaryRoles,
    pub default_warehouse: Option<Ident>,
    pub default_namespace: Option<ObjectName>,
    pub disabled: bool,
}

impl UserDetail {
    pub fn new(login_name: impl Into<String>, external_id: ExternalId) -> UserDetail {
        UserDetail {
            login_name: login_name.into(),
            display_name: None,
            email: None,
            external_id,
            default_role: None,
            default_secondary_roles: DefaultSecondaryRoles::All,
            default_warehouse: None,
            default_namespace: None,
            disabled: false,
        }
    }
}

/// 最初の管理者（仕様書 §4.1）。先着でログインした人を管理者にはしない。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum FirstAdmin {
    /// 最初のACCOUNTADMINとなる外部IDをデプロイ時に設定する。
    ExternalId {
        user_id: ObjectId,
        name: Ident,
        external_id: ExternalId,
    },
    /// 一度だけ使えるセットアップ用の資格情報を発行する（資格情報の検証はコアの外）。
    SetupCredential,
}

/// デプロイ時の設定。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BootstrapConfig {
    pub account_name: Ident,
    pub system_roles: SystemRoles,
    pub first_admin: FirstAdmin,
    /// 未処理の登録待ちの上限（既定100）。
    pub registration_limit: u32,
    pub now: Timestamp,
}

/// 登録待ち: 外部IDが未登録の人がIDプロバイダで認証した記録。SQLの権限を何も持たない。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Registration {
    pub id: RegistrationId,
    pub external_id: ExternalId,
    pub display_name: Option<String>,
    pub first_seen: Timestamp,
}

impl Registration {
    /// 登録待ちの期限。最初に受け付けた時刻から7日で、再ログインで延ばさない。
    pub const LIFETIME_DAYS: i64 = 7;
    /// 新しい登録待ちを受け付ける頻度の上限（デプロイ全体、直近1時間の件数）の既定値。
    pub const DEFAULT_RATE_PER_HOUR: u32 = 30;

    pub fn expires_at(&self) -> Timestamp {
        self.first_seen.plus_days(Self::LIFETIME_DAYS)
    }
}

/// ログインの判定。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoginOutcome {
    User(ObjectId),
    /// 登録待ちとして記録した（または既存の登録待ち）。権限は何も持たない。
    Registration(RegistrationId),
    Rejected(LoginRejection),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoginRejection {
    /// ユーザーが無効。
    Disabled,
    /// 登録待ちの上限に達した。「管理者に連絡してください」と表示する。
    RegistrationLimitReached,
    /// 新しい登録待ちの受付の頻度の上限に達した。表示は上限に達した場合と同じ。
    RegistrationRateLimited,
    /// 管理者がまだいない（セットアップ用の資格情報による初期設定を待っている）。
    SetupRequired,
}

/// ユーザーを作るときの、属性以外の値（パラメータとコメント）。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct UserExtras {
    pub params: Params,
    pub comment: Option<String>,
}

/// `ALTER USER` の変更。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UserChange {
    Disabled(bool),
    ExternalId(ExternalId),
    LoginName(String),
    DisplayName(Option<String>),
    Email(Option<String>),
    DefaultRole(Option<Ident>),
    DefaultSecondaryRoles(DefaultSecondaryRoles),
    DefaultWarehouse(Option<Ident>),
    DefaultNamespace(Option<ObjectName>),
    Comment(Option<String>),
    Param(Param, Option<ParamValue>),
}

impl UserChange {
    /// 本人が自分に対して行える変更（自分の既定値。仕様書 §9.2）。
    fn self_service(&self) -> bool {
        matches!(
            self,
            UserChange::DefaultRole(_)
                | UserChange::DefaultSecondaryRoles(_)
                | UserChange::DefaultWarehouse(_)
                | UserChange::DefaultNamespace(_)
                | UserChange::Param(..)
        )
    }
}

impl Catalog {
    /// デプロイ時の初期状態を作る（システムロールと階層、アカウントの権限、最初の管理者）。
    pub fn bootstrap(cfg: BootstrapConfig) -> Result<Catalog> {
        let s = cfg.system_roles;
        let ids = s.all();
        let unique: BTreeSet<ObjectId> = ids.iter().copied().collect();
        if unique.len() != ids.len() {
            return Err(Error::internal("system role IDs must be distinct"));
        }
        let mut c = Catalog {
            account_name: cfg.account_name,
            version: 1,
            grants_version: 1,
            objects: BTreeMap::new(),
            deleted_views: Default::default(),
            names: BTreeMap::new(),
            role_edges: BTreeMap::new(),
            grants: BTreeMap::new(),
            future_grants: BTreeMap::new(),
            assignments: BTreeMap::new(),
            tag_assignments: BTreeMap::new(),
            account_params: Params::new(),
            system: s,
            system_edges: BTreeSet::new(),
            system_grants: BTreeSet::new(),
            setup_pending: false,
            registrations: BTreeMap::new(),
            registration_limit: cfg.registration_limit,
            recent_registrations: Vec::new(),
            registration_rate_per_hour: Registration::DEFAULT_RATE_PER_HOUR,
            pending_ops: BTreeMap::new(),
            pending_columns: BTreeMap::new(),
            published_schemas: BTreeMap::new(),
            table_databases: BTreeMap::new(),
            schema_history: BTreeMap::new(),
            schema_timeline: BTreeMap::new(),
            loads: BTreeMap::new(),
            stream_reservations: BTreeMap::new(),
            task_runs: BTreeMap::new(),
            pipe_runs: BTreeMap::new(),
            source_snapshots: BTreeMap::new(),
            table_pins: BTreeMap::new(),
            ml_states: BTreeMap::new(),
            task_minute_micros: 60 * Timestamp::MICROS_PER_SECOND,
            wap_candidates: BTreeMap::new(),
            wap_reservations: BTreeMap::new(),
        };
        let roles = [
            (s.accountadmin, "ACCOUNTADMIN", s.accountadmin),
            (s.securityadmin, "SECURITYADMIN", s.accountadmin),
            (s.useradmin, "USERADMIN", s.securityadmin),
            (s.sysadmin, "SYSADMIN", s.accountadmin),
            (s.public, "PUBLIC", s.accountadmin),
        ];
        for (id, name, owner) in roles {
            c.objects.insert(
                id,
                Object {
                    id,
                    kind: ObjectKind::Role,
                    name: Ident::from_normalized(name),
                    parent: None,
                    owner,
                    created_at: cfg.now,
                    state: ObjectState::Active,
                    version: 1,
                    comment: None,
                    params: Params::new(),
                    detail: Detail::Role,
                    cloned_from: None,
                },
            );
            c.index_add(id)?;
        }
        for (granted, to) in [
            (s.securityadmin, s.accountadmin),
            (s.sysadmin, s.accountadmin),
            (s.useradmin, s.securityadmin),
        ] {
            c.role_edges
                .insert((Grantee::Role(to), granted), s.accountadmin);
            c.system_edges.insert((Grantee::Role(to), granted));
        }
        let account_grants = [
            (s.securityadmin, Privilege::ManageGrants),
            (s.useradmin, Privilege::CreateUser),
            (s.useradmin, Privilege::CreateRole),
            (s.sysadmin, Privilege::CreateWarehouse),
            (s.sysadmin, Privilege::CreateDatabase),
            (s.accountadmin, Privilege::ApplyMaskingPolicy),
            (s.accountadmin, Privilege::ApplyRowAccessPolicy),
            (s.accountadmin, Privilege::ApplyTag),
            (s.accountadmin, Privilege::ExecuteTask),
            (s.accountadmin, Privilege::MonitorExecution),
            (s.accountadmin, Privilege::MonitorUsage),
        ];
        for (grantee, privilege) in account_grants {
            let key = GrantKey {
                target: GrantTarget::Account,
                privilege,
                grantee,
                grantor: s.accountadmin,
            };
            c.grants.insert(key, true);
            c.system_grants.insert(key);
        }
        match cfg.first_admin {
            FirstAdmin::ExternalId {
                user_id,
                name,
                external_id,
            } => {
                c.insert_admin_user(user_id, name, external_id, cfg.now)?;
            }
            FirstAdmin::SetupCredential => c.setup_pending = true,
        }
        Ok(c)
    }

    fn insert_admin_user(
        &mut self,
        id: ObjectId,
        name: Ident,
        external_id: ExternalId,
        now: Timestamp,
    ) -> Result<()> {
        if self.objects.contains_key(&id) {
            return Err(Error::internal("object ID is already in use"));
        }
        if self.user_by_external_id(&external_id).is_some() {
            return Err(Error::new(
                ErrorCode::ObjectAlreadyExists,
                "The external ID is already linked to another user.",
            ));
        }
        if self.lookup(ObjectKind::User, None, &name).is_some() {
            return Err(Error::already_exists(&name.to_sql()));
        }
        let mut detail = UserDetail::new(name.as_str(), external_id.clone());
        detail.default_role = Some(Ident::from_normalized("ACCOUNTADMIN"));
        self.objects.insert(
            id,
            Object {
                id,
                kind: ObjectKind::User,
                name,
                parent: None,
                owner: self.system.accountadmin,
                created_at: now,
                state: ObjectState::Active,
                version: 1,
                comment: None,
                params: Params::new(),
                detail: Detail::User(detail),
                cloned_from: None,
            },
        );
        self.index_add(id)?;
        self.role_edges.insert(
            (Grantee::User(id), self.system.accountadmin),
            self.system.accountadmin,
        );
        self.registrations
            .retain(|_, r| r.external_id != external_id);
        Ok(())
    }

    /// セットアップ用の資格情報で最初の管理者（または復旧した管理者）を作る。資格情報の検証はコアの外で済ませる。
    ///
    /// 外部IDがすでに利用者 `name` に結び付いていれば（管理者の復旧で、無効にされた・ACCOUNTADMINを外された
    /// 元の管理者が戻る場合）、その利用者を有効にし、ACCOUNTADMINを付け直す。別の名前の利用者に結び付いていれば拒む。
    pub fn complete_setup(
        &mut self,
        user_id: ObjectId,
        name: Ident,
        external_id: ExternalId,
        now: Timestamp,
    ) -> Result<ObjectId> {
        if !self.setup_pending {
            return Err(Error::new(
                ErrorCode::InvalidState,
                "No setup credential is outstanding.",
            ));
        }
        self.transact(|c| {
            let id = match c.user_by_external_id(&external_id) {
                Some(existing) => {
                    if c.objects[&existing].name != name {
                        return Err(Error::new(
                            ErrorCode::ObjectAlreadyExists,
                            "The external ID is already linked to another user.",
                        ));
                    }
                    if let Detail::User(d) = &mut c.object_mut(existing)?.detail {
                        d.disabled = false;
                    }
                    let aa = c.system.accountadmin;
                    c.role_edges.insert((Grantee::User(existing), aa), aa);
                    existing
                }
                None => {
                    c.insert_admin_user(user_id, name, external_id, now)?;
                    user_id
                }
            };
            c.setup_pending = false;
            Ok(id)
        })
    }

    /// デプロイの所有者がセットアップ用の資格情報を再発行した（管理者の復旧。監査ログはコアの外で残す）。
    pub fn reissue_setup(&mut self) {
        self.setup_pending = true;
    }

    pub fn setup_pending(&self) -> bool {
        self.setup_pending
    }

    /// ログインできるACCOUNTADMINのユーザーの数（無効でなく、ACCOUNTADMINを使える）。
    pub fn loginable_admin_count(&self) -> usize {
        self.objects
            .values()
            .filter(|o| o.is_active())
            .filter(|o| matches!(&o.detail, Detail::User(u) if !u.disabled))
            .filter(|o| {
                self.available_roles(o.id)
                    .contains(&self.system.accountadmin)
            })
            .count()
    }

    fn pending_registrations(&self, now: Timestamp) -> usize {
        self.registrations
            .values()
            .filter(|r| r.expires_at() > now)
            .count()
    }

    /// IDプロバイダで認証した人を判定する（仕様書 §4.1）。外部IDが未登録なら登録待ちにする。
    pub fn resolve_login(
        &mut self,
        external_id: &ExternalId,
        display_name: Option<&str>,
        new_registration: RegistrationId,
        now: Timestamp,
    ) -> LoginOutcome {
        if let Some(u) = self.user_by_external_id(external_id) {
            if let Detail::User(d) = &self.objects[&u].detail
                && d.disabled
            {
                return LoginOutcome::Rejected(LoginRejection::Disabled);
            }
            return LoginOutcome::User(u);
        }
        if self.loginable_admin_count() == 0 {
            return LoginOutcome::Rejected(LoginRejection::SetupRequired);
        }
        if let Some(r) = self
            .registrations
            .values()
            .find(|r| &r.external_id == external_id && r.expires_at() > now)
        {
            return LoginOutcome::Registration(r.id);
        }
        if self.pending_registrations(now) >= self.registration_limit as usize {
            return LoginOutcome::Rejected(LoginRejection::RegistrationLimitReached);
        }
        let window_start = Timestamp(now.0.saturating_sub(3600 * Timestamp::MICROS_PER_SECOND));
        if self
            .recent_registrations
            .iter()
            .filter(|t| **t > window_start)
            .count()
            >= self.registration_rate_per_hour as usize
        {
            return LoginOutcome::Rejected(LoginRejection::RegistrationRateLimited);
        }
        let result = self.transact(|c| {
            c.registrations
                .retain(|_, r| r.expires_at() > now && &r.external_id != external_id);
            c.recent_registrations.retain(|t| *t > window_start);
            c.recent_registrations.push(now);
            if c.registrations.contains_key(&new_registration) {
                return Err(Error::internal("registration ID is already in use"));
            }
            c.registrations.insert(
                new_registration,
                Registration {
                    id: new_registration,
                    external_id: external_id.clone(),
                    display_name: display_name.map(String::from),
                    first_seen: now,
                },
            );
            Ok(new_registration)
        });
        match result {
            Ok(id) => LoginOutcome::Registration(id),
            Err(_) => LoginOutcome::Rejected(LoginRejection::RegistrationLimitReached),
        }
    }

    /// 新しい登録待ちを受け付ける頻度の上限（直近1時間の件数）を設定する（デプロイの設定）。
    pub fn set_registration_rate(&mut self, per_hour: u32) {
        self.registration_rate_per_hour = per_hour;
    }

    /// `SHOW REGISTRATIONS`（`CREATE USER` が要る）。
    pub fn show_registrations(&self, p: &Principal, now: Timestamp) -> Result<Vec<Registration>> {
        let rs = self.role_set(p)?;
        if !self.has_account_privilege(&rs, Privilege::CreateUser) {
            return Err(Error::insufficient("show", "REGISTRATIONS"));
        }
        Ok(self
            .registrations
            .values()
            .filter(|r| r.expires_at() > now)
            .cloned()
            .collect())
    }

    /// `CREATE USER u [属性] FROM REGISTRATION 'reg_id'`。サーバーが保持する検証済みの組を使う。
    #[allow(clippy::too_many_arguments)]
    pub fn create_user_from_registration(
        &mut self,
        p: &Principal,
        id: ObjectId,
        registration: RegistrationId,
        name: Ident,
        mut detail: UserDetail,
        extra: UserExtras,
        now: Timestamp,
    ) -> Result<CreateOutcome> {
        let reg = self
            .registrations
            .get(&registration)
            .filter(|r| r.expires_at() > now)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::ObjectNotFound,
                    "Registration does not exist or has expired.",
                )
            })?;
        // 外部IDと表示名は、登録待ちの記録（サーバーが保持する検証済みの組）から取る。
        detail.external_id = reg.external_id;
        if detail.display_name.is_none() {
            detail.display_name = reg.display_name;
        }
        for (param, value) in &extra.params {
            param.validate(ParamLevel::User, value)?;
        }
        let mut new = NewObject::new(
            ObjectKind::User,
            ObjectName::simple(name),
            Detail::User(detail),
        )
        .mode(CreateMode::Create);
        new.params = extra.params;
        new.comment = extra.comment;
        self.create(p, NameContext::default(), id, new, now)
    }

    /// `ALTER USER u SET|UNSET ...`。`OWNERSHIP` が要る（自分の既定値は本人も変えられる）。
    pub fn alter_user(&mut self, p: &Principal, name: &Ident, change: UserChange) -> Result<()> {
        self.alter_user_all(p, name, alloc::vec![change])
    }

    /// 1つの `ALTER USER` の文の変更をまとめて適用する（1つでも失敗したら何も変えない）。
    pub fn alter_user_all(
        &mut self,
        p: &Principal,
        name: &Ident,
        changes: Vec<UserChange>,
    ) -> Result<()> {
        self.transact(|c| {
            let rs = c.role_set(p)?;
            let display = name.to_sql();
            let u = c
                .lookup(ObjectKind::User, None, name)
                .filter(|id| c.is_live(*id))
                .ok_or_else(|| Error::not_found(&display))?;
            let is_self = p.user == Some(u);
            let owner = rs.contains(c.objects[&u].owner);
            if !owner && !(is_self && changes.iter().all(UserChange::self_service)) {
                return if is_self || c.is_visible(rs.all(), u) {
                    Err(Error::insufficient("alter", &display))
                } else {
                    Err(Error::not_found(&display))
                };
            }
            // 外部IDの付け替えは、文の前の状態で判定する（同じ文の中で無効にしてから付け替え、有効に戻すと、
            // 途中の状態ではログインできる管理者が0人に見え、最後の1人の規則をすり抜けるため）。
            if changes
                .iter()
                .any(|ch| matches!(ch, UserChange::ExternalId(e) if c.user_detail(u).is_some_and(|d| &d.external_id != e)))
                && c.available_roles(u).contains(&c.system.accountadmin)
                && c.user_detail(u).is_some_and(|d| !d.disabled)
                && c.loginable_admin_count() == 1
            {
                return Err(Error::new(
                    ErrorCode::LastAccountadmin,
                    "The external ID of the last user who can log in with ACCOUNTADMIN cannot be changed.",
                ));
            }
            for change in changes {
                c.apply_user_change(u, change)?;
            }
            c.bump_object_version(u);
            Ok(())
        })
    }

    fn apply_user_change(&mut self, u: ObjectId, change: UserChange) -> Result<()> {
        let c = self;
        // 最後の管理者の付け替えは、文の前の状態で判定する（alter_user_all）。
        if let UserChange::ExternalId(ext) = &change
            && c.user_by_external_id(ext).is_some_and(|other| other != u)
        {
            return Err(Error::new(
                ErrorCode::ObjectAlreadyExists,
                "The external ID is already linked to another user.",
            ));
        }
        let o = c.object_mut(u)?;
        if let UserChange::Comment(comment) = change {
            o.comment = comment;
        } else if let UserChange::Param(param, value) = change {
            match value {
                Some(v) => {
                    param.validate(ParamLevel::User, &v)?;
                    o.params.insert(param, v);
                }
                None => {
                    o.params.remove(&param);
                }
            }
        } else {
            let Detail::User(d) = &mut o.detail else {
                return Err(Error::internal("user without user detail"));
            };
            match change {
                UserChange::Disabled(v) => d.disabled = v,
                UserChange::ExternalId(v) => d.external_id = v,
                UserChange::LoginName(v) => d.login_name = v,
                UserChange::DisplayName(v) => d.display_name = v,
                UserChange::Email(v) => d.email = v,
                UserChange::DefaultRole(v) => d.default_role = v,
                UserChange::DefaultSecondaryRoles(v) => d.default_secondary_roles = v,
                UserChange::DefaultWarehouse(v) => d.default_warehouse = v,
                UserChange::DefaultNamespace(v) => d.default_namespace = v,
                UserChange::Comment(_) | UserChange::Param(..) => {}
            }
        }
        Ok(())
    }

    /// ユーザーのパラメータ。
    pub fn user_params(&self, user: ObjectId) -> Option<&Params> {
        self.objects.get(&user).map(|o| &o.params)
    }

    /// ユーザーの属性。
    pub fn user_detail(&self, user: ObjectId) -> Option<&UserDetail> {
        match self.objects.get(&user).map(|o| &o.detail) {
            Some(Detail::User(d)) => Some(d),
            _ => None,
        }
    }
}
