//! セッションの文脈（仕様書 §5.1、§5.2）。
//!
//! セッションはロール・ウェアハウス・データベース・スキーマをIDで持つ。改名されても文脈は変わらない。
//! 取り消されたロールは、次の文で [`Catalog::role_set`] が有効なロールの集合から外す。

use alloc::vec::Vec;

use crate::catalog::{Catalog, DefaultSecondaryRoles, GrantTarget, NameContext, Principal};
use crate::error::{Error, ErrorCode, Result};
use crate::id::ObjectId;
use crate::ident::{Ident, ObjectName};
use crate::kind::ObjectKind;
use crate::param::{Param, ParamLevel, ParamValue, Params, min_timeout, resolve_session};
use crate::privilege::Privilege;

/// セカンダリロールの指定。`All` は文の実行時に、ユーザーに付与されているロールへ展開する。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SecondaryRoles {
    All,
    None,
    List(Vec<ObjectId>),
}

/// `USE SECONDARY ROLES ALL | NONE | r1, r2`。
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum SecondaryRolesSpec {
    All,
    None,
    Names(Vec<Ident>),
}

/// セッション。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Session {
    pub user: ObjectId,
    pub primary_role: ObjectId,
    pub secondary_roles: SecondaryRoles,
    pub warehouse: Option<ObjectId>,
    pub database: Option<ObjectId>,
    pub schema: Option<ObjectId>,
    /// `ALTER SESSION` で設定したパラメータ。
    pub params: Params,
}

impl Session {
    pub fn name_context(&self) -> NameContext {
        NameContext {
            database: self.database,
            schema: self.schema,
        }
    }
}

/// コンテキスト関数の値（`CURRENT_ROLE()` など。仕様書 §5.1）。文の開始時に確定し、エンジンに渡す。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SessionContext {
    pub account: Ident,
    pub user: Ident,
    pub role: Ident,
    pub secondary_roles: Vec<Ident>,
    pub available_roles: Vec<Ident>,
    pub warehouse: Option<Ident>,
    pub database: Option<Ident>,
    pub schema: Option<Ident>,
}

impl Catalog {
    /// ログイン時のセッションを作る。既定値が使えない項目は空にする（ログインは成功させる）。
    pub fn open_session(&self, user: ObjectId) -> Result<Session> {
        let detail = self
            .user_detail(user)
            .filter(|_| self.is_live(user))
            .ok_or_else(|| Error::new(ErrorCode::ObjectNotFound, "User does not exist."))?;
        if detail.disabled {
            return Err(Error::new(ErrorCode::InvalidState, "User is disabled."));
        }
        let available = self.available_roles(user);
        let primary_role = detail
            .default_role
            .as_ref()
            .and_then(|n| self.lookup(ObjectKind::Role, None, n))
            .filter(|r| available.contains(r))
            .unwrap_or(self.system_roles().public);
        let mut session = Session {
            user,
            primary_role,
            secondary_roles: match detail.default_secondary_roles {
                DefaultSecondaryRoles::All => SecondaryRoles::All,
                DefaultSecondaryRoles::None => SecondaryRoles::None,
            },
            warehouse: None,
            database: None,
            schema: None,
            params: Params::new(),
        };
        let rs = self.role_set(&self.principal(&session))?;
        let usable = |id: ObjectId| {
            self.is_visible(rs.all(), id)
                && self.holds(rs.all(), GrantTarget::Object(id), Privilege::Usage)
        };
        session.warehouse = detail
            .default_warehouse
            .as_ref()
            .and_then(|n| self.lookup(ObjectKind::Warehouse, None, n))
            .filter(|w| usable(*w));
        if let Some(ns) = &detail.default_namespace {
            let parts = ns.parts();
            let db = self
                .lookup(ObjectKind::Database, None, &parts[0])
                .filter(|d| usable(*d));
            session.database = db;
            if let (Some(db), Some(schema)) = (db, parts.get(1)) {
                session.schema = self
                    .lookup(ObjectKind::Schema, Some(db), schema)
                    .filter(|s| usable(*s));
            }
        }
        Ok(session)
    }

    /// 文を実行する主体。`SECONDARY ROLES ALL` はユーザーに直接付与されているロールへ展開する。
    pub fn principal(&self, s: &Session) -> Principal {
        Principal {
            user: Some(s.user),
            primary_role: s.primary_role,
            secondary_roles: match &s.secondary_roles {
                SecondaryRoles::All => self.user_direct_roles(s.user),
                SecondaryRoles::None => Vec::new(),
                SecondaryRoles::List(l) => l.clone(),
            },
        }
    }

    /// `USE ROLE r`。付与されていないロールはエラー。
    pub fn use_role(&self, s: &mut Session, role: &Ident) -> Result<()> {
        let r = self
            .lookup(ObjectKind::Role, None, role)
            .filter(|r| self.available_roles(s.user).contains(r))
            .ok_or_else(|| Error::not_found(&role.to_sql()))?;
        s.primary_role = r;
        Ok(())
    }

    /// `USE SECONDARY ROLES ALL | NONE | r1, r2`。
    pub fn use_secondary_roles(&self, s: &mut Session, spec: &SecondaryRolesSpec) -> Result<()> {
        s.secondary_roles = match spec {
            SecondaryRolesSpec::All => SecondaryRoles::All,
            SecondaryRolesSpec::None => SecondaryRoles::None,
            SecondaryRolesSpec::Names(names) => {
                let available = self.available_roles(s.user);
                let mut ids = Vec::with_capacity(names.len());
                for n in names {
                    let r = self
                        .lookup(ObjectKind::Role, None, n)
                        .filter(|r| available.contains(r))
                        .ok_or_else(|| Error::not_found(&n.to_sql()))?;
                    ids.push(r);
                }
                SecondaryRoles::List(ids)
            }
        };
        Ok(())
    }

    fn use_target(&self, s: &Session, kind: ObjectKind, name: &ObjectName) -> Result<ObjectId> {
        let p = self.principal(s);
        let rs = self.role_set(&p)?;
        let id = self.resolve_visible(rs.all(), kind, s.name_context(), name)?;
        self.check_privilege_with(&rs, id, Privilege::Usage)?;
        Ok(id)
    }

    /// `USE WAREHOUSE w`（`USAGE` が要る）。
    pub fn use_warehouse(&self, s: &mut Session, name: &Ident) -> Result<()> {
        s.warehouse =
            Some(self.use_target(s, ObjectKind::Warehouse, &ObjectName::simple(name.clone()))?);
        Ok(())
    }

    /// `USE DATABASE d`（`USAGE` が要る）。現在のスキーマは空にする。
    pub fn use_database(&self, s: &mut Session, name: &Ident) -> Result<()> {
        let db = self.use_target(s, ObjectKind::Database, &ObjectName::simple(name.clone()))?;
        s.database = Some(db);
        s.schema = None;
        Ok(())
    }

    /// `USE SCHEMA [d.]s`（データベースとスキーマの `USAGE` が要る）。
    pub fn use_schema(&self, s: &mut Session, name: &ObjectName) -> Result<()> {
        let schema = self.use_target(s, ObjectKind::Schema, name)?;
        s.database = self.object(schema).and_then(|o| o.parent);
        s.schema = Some(schema);
        Ok(())
    }

    /// コンテキスト関数の値を確定する。
    pub fn session_context(&self, s: &Session) -> Result<SessionContext> {
        let rs = self.role_set(&self.principal(s))?;
        let name = |id: ObjectId| self.object(id).map(|o| o.name.clone());
        let live_name = |id: Option<ObjectId>| id.filter(|i| self.is_live(*i)).and_then(name);
        let mut available: Vec<Ident> = self
            .available_roles(s.user)
            .into_iter()
            .filter_map(name)
            .collect();
        available.sort();
        Ok(SessionContext {
            account: self.account_name().clone(),
            user: name(s.user).ok_or_else(|| Error::internal("unknown user"))?,
            role: name(rs.primary()).ok_or_else(|| Error::internal("unknown role"))?,
            secondary_roles: rs.activated()[1..]
                .iter()
                .filter_map(|r| name(*r))
                .collect(),
            available_roles: available,
            warehouse: live_name(s.warehouse),
            database: live_name(s.database),
            schema: live_name(s.schema),
        })
    }

    /// `IS_ROLE_IN_SESSION(name)`: 有効なロールの集合（継承を含む）に入っているか。
    pub fn is_role_in_session(&self, s: &Session, role: &Ident) -> Result<bool> {
        let rs = self.role_set(&self.principal(s))?;
        Ok(self
            .lookup(ObjectKind::Role, None, role)
            .is_some_and(|r| rs.contains(r)))
    }

    /// `ALTER SESSION SET|UNSET param`。
    pub fn alter_session(
        &self,
        s: &mut Session,
        param: Param,
        value: Option<ParamValue>,
    ) -> Result<()> {
        match value {
            Some(v) => {
                param.validate(ParamLevel::Session, &v)?;
                s.params.insert(param, v);
            }
            None => {
                s.params.remove(&param);
            }
        }
        Ok(())
    }

    /// セッションのパラメータの値: セッション > ユーザー > アカウント > 既定値（仕様書 §5.2）。
    pub fn session_param(&self, s: &Session, param: Param) -> ParamValue {
        let empty = Params::new();
        let user = self.user_params(s.user).unwrap_or(&empty);
        resolve_session(param, &s.params, user, self.account_params())
    }

    /// 時間の上限: ウェアハウスとセッションの両方に値があれば小さい方。0は無制限（仕様書 §5.2）。
    pub fn effective_timeout(&self, s: &Session, param: Param) -> i64 {
        let session_value = match self.session_param(s, param) {
            ParamValue::Int(n) => n,
            _ => 0,
        };
        let warehouse_value = s
            .warehouse
            .and_then(|w| self.object(w))
            .and_then(|o| o.params.get(&param))
            .and_then(|v| match v {
                ParamValue::Int(n) => Some(*n),
                _ => None,
            });
        min_timeout(session_value, warehouse_value)
    }
}
