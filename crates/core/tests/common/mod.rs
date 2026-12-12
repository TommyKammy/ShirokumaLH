//! テスト共通のfixture（段階0の計画の「共通のfixture」）。
//!
//! 所有者・分析者・制限付きの3ロール（SYSADMINの下）、region列で行アクセスポリシーを掛けたテーブル、
//! email・salaryのマスク列、所有者が定義したビュー。
#![allow(dead_code)]

use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, CloneSpec, Column, CreateMode, CreateOutcome, Detail, FirstAdmin,
    GranteeName, NameContext, NewObject, PolicyDetail, Principal, PrivilegeSet, SystemRoles,
    TargetName, UserDetail,
};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, Timestamp};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::privilege::Privilege;
use shirokuma_core::warehouse::{Warehouse, WarehouseOptions};

pub const ISSUER: &str = "https://idp.example.test";

pub struct Ids(pub u128);

impl IdAllocator for Ids {
    fn allocate(&mut self) -> ObjectId {
        self.0 += 1;
        ObjectId(self.0)
    }
}

pub fn n(s: &str) -> Ident {
    Ident::parse(s, false).unwrap()
}

pub fn name(s: &str) -> ObjectName {
    ObjectName::parse(s, false).unwrap()
}

pub fn ctx() -> NameContext {
    NameContext::default()
}

pub fn privs(list: &[Privilege]) -> PrivilegeSet {
    PrivilegeSet::List(list.to_vec())
}

pub fn on(kind: ObjectKind, s: &str) -> TargetName {
    TargetName::Object {
        kind,
        name: name(s),
    }
}

pub fn cols(names: &[&str]) -> Vec<Column> {
    names
        .iter()
        .enumerate()
        .map(|(i, c)| Column {
            field_id: i as u32 + 1,
            name: n(c),
            logical_type: "VARCHAR".into(),
            nullable: true,
            comment: None,
        })
        .collect()
}

pub fn code<T: std::fmt::Debug>(r: Result<T>) -> ErrorCode {
    r.expect_err("expected an error").code
}

pub struct Fx {
    pub cat: Catalog,
    pub ids: Ids,
    pub now: Timestamp,
    pub admin_user: ObjectId,
}

impl Fx {
    /// システムロールと、外部IDで設定した最初の管理者（ADMIN）だけの状態。
    pub fn new() -> Fx {
        let system = SystemRoles {
            accountadmin: ObjectId(1),
            securityadmin: ObjectId(2),
            useradmin: ObjectId(3),
            sysadmin: ObjectId(4),
            public: ObjectId(5),
        };
        let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
        let cat = Catalog::bootstrap(BootstrapConfig {
            account_name: n("ACME"),
            system_roles: system,
            first_admin: FirstAdmin::ExternalId {
                user_id: ObjectId(10),
                name: n("ADMIN"),
                external_id: ExternalId::new(ISSUER, "admin"),
            },
            registration_limit: 100,
            now,
        })
        .unwrap();
        Fx {
            cat,
            ids: Ids(1000),
            now,
            admin_user: ObjectId(10),
        }
    }

    pub fn id(&mut self) -> ObjectId {
        self.ids.allocate()
    }

    pub fn sys(&self) -> SystemRoles {
        *self.cat.system_roles()
    }

    pub fn role(&self, s: &str) -> ObjectId {
        self.cat
            .lookup(ObjectKind::Role, None, &n(s))
            .expect("role")
    }

    pub fn user(&self, s: &str) -> ObjectId {
        self.cat
            .lookup(ObjectKind::User, None, &n(s))
            .expect("user")
    }

    /// 管理者（ADMIN）がロールを主ロールにした主体。
    pub fn admin(&self, role: &str) -> Principal {
        Principal {
            user: Some(self.admin_user),
            primary_role: self.role(role),
            secondary_roles: vec![],
        }
    }

    /// ユーザーがロールを主ロールにした主体。
    pub fn p(&self, user: &str, role: &str) -> Principal {
        Principal {
            user: Some(self.user(user)),
            primary_role: self.role(role),
            secondary_roles: vec![],
        }
    }

    /// 主ロールとセカンダリロールを持つ主体。
    pub fn p2(&self, user: &str, role: &str, secondary: &[&str]) -> Principal {
        Principal {
            user: Some(self.user(user)),
            primary_role: self.role(role),
            secondary_roles: secondary.iter().map(|r| self.role(r)).collect(),
        }
    }

    pub fn create(
        &mut self,
        p: &Principal,
        kind: ObjectKind,
        s: &str,
        detail: Detail,
    ) -> Result<CreateOutcome> {
        let id = self.id();
        let now = self.now;
        self.cat
            .create(p, ctx(), id, NewObject::new(kind, name(s), detail), now)
    }

    pub fn create_mode(
        &mut self,
        p: &Principal,
        kind: ObjectKind,
        s: &str,
        detail: Detail,
        mode: CreateMode,
    ) -> Result<CreateOutcome> {
        let id = self.id();
        let now = self.now;
        self.cat.create(
            p,
            ctx(),
            id,
            NewObject::new(kind, name(s), detail).mode(mode),
            now,
        )
    }

    pub fn ok(&mut self, p: &Principal, kind: ObjectKind, s: &str, detail: Detail) -> ObjectId {
        match self.create(p, kind, s, detail).unwrap() {
            CreateOutcome::Created(id) => id,
            other => panic!("unexpected {other:?}"),
        }
    }

    pub fn role_new(&mut self, s: &str) -> ObjectId {
        let p = self.admin("USERADMIN");
        self.ok(&p, ObjectKind::Role, s, Detail::Role)
    }

    pub fn grant_role(&mut self, role: &str, to_role: &str) {
        let p = self.admin("SECURITYADMIN");
        self.cat
            .grant_role(&p, &n(role), &GranteeName::Role(n(to_role)))
            .unwrap();
    }

    pub fn grant_role_to_user(&mut self, role: &str, user: &str) {
        let p = self.admin("SECURITYADMIN");
        self.cat
            .grant_role(&p, &n(role), &GranteeName::User(n(user)))
            .unwrap();
    }

    pub fn user_new(&mut self, s: &str, roles: &[&str]) -> ObjectId {
        let p = self.admin("USERADMIN");
        let mut d = UserDetail::new(s, ExternalId::new(ISSUER, s.to_lowercase()));
        d.default_role = roles.first().map(|r| n(r));
        let id = self.ok(&p, ObjectKind::User, s, Detail::User(d));
        for r in roles {
            self.grant_role_to_user(r, s);
        }
        id
    }

    pub fn grant(
        &mut self,
        p: &Principal,
        list: &[Privilege],
        kind: ObjectKind,
        s: &str,
        to: &str,
    ) -> Result<()> {
        self.cat
            .grant(p, ctx(), &privs(list), &on(kind, s), &n(to), false)
    }

    pub fn grant_account(&mut self, list: &[Privilege], to: &str) {
        let p = self.admin("SECURITYADMIN");
        self.cat
            .grant(&p, ctx(), &privs(list), &TargetName::Account, &n(to), false)
            .unwrap();
    }

    pub fn table(&mut self, p: &Principal, s: &str, columns: &[&str]) -> ObjectId {
        self.ok(
            p,
            ObjectKind::Table,
            s,
            Detail::Table {
                keys: Vec::new(),
                columns: cols(columns),
            },
        )
    }

    pub fn schema(&mut self, p: &Principal, s: &str, managed: bool) -> ObjectId {
        self.ok(
            p,
            ObjectKind::Schema,
            s,
            Detail::Schema {
                managed_access: managed,
            },
        )
    }

    pub fn database(&mut self, p: &Principal, s: &str) -> ObjectId {
        self.ok(p, ObjectKind::Database, s, Detail::Database)
    }

    pub fn warehouse(&mut self, p: &Principal, s: &str) -> ObjectId {
        let w = Warehouse::new(&WarehouseOptions::default()).unwrap();
        self.ok(p, ObjectKind::Warehouse, s, Detail::Warehouse(w))
    }

    pub fn policy_detail(body: &str, refs: Vec<ObjectId>) -> PolicyDetail {
        PolicyDetail {
            signature: "(val STRING)".into(),
            return_type: "STRING".into(),
            body: body.into(),
            referenced_tables: refs,
        }
    }

    pub fn clone_spec(kind: ObjectKind, source: &str, target: &str) -> CloneSpec {
        CloneSpec {
            kind,
            source: name(source),
            target: name(target),
            mode: CreateMode::Create,
            copy_grants: false,
        }
    }

    pub fn can(&self, p: &Principal, id: ObjectId, privilege: Privilege) -> Result<()> {
        self.cat.check_privilege(p, id, privilege)
    }

    pub fn invariants(&self) {
        self.cat.check_invariants().unwrap();
    }
}

/// 共通のfixtureの主なID。
pub struct Governed {
    pub fx: Fx,
    pub db: ObjectId,
    pub core: ObjectId,
    pub sec: ObjectId,
    pub orders: ObjectId,
    pub region_map: ObjectId,
    pub region_policy: ObjectId,
    pub email_mask: ObjectId,
    pub salary_mask: ObjectId,
    pub v_orders: ObjectId,
}

/// 共通のfixture。
///
/// - ロール: OWNER_ROLE・ANALYST・RESTRICTED（すべてSYSADMINの下）。ユーザー: OWNER・ANALYST_U・RESTRICTED_U。
/// - OWNER_ROLEが SALES.CORE.ORDERS(ID, REGION, EMAIL, SALARY)、SALES.SEC.REGION_MAP、
///   行アクセスポリシー SALES.SEC.REGION_POLICY（REGION_MAPを参照）、マスキングポリシー EMAIL_MASK・SALARY_MASK、
///   ビュー SALES.CORE.V_ORDERS を所有する。
/// - ANALYSTは ORDERS と V_ORDERS を、RESTRICTEDは V_ORDERS だけを読める。
pub fn governed() -> Governed {
    let mut fx = Fx::new();
    for r in ["OWNER_ROLE", "ANALYST", "RESTRICTED"] {
        fx.role_new(r);
        fx.grant_role(r, "SYSADMIN");
    }
    fx.grant_account(&[Privilege::CreateDatabase], "OWNER_ROLE");
    fx.user_new("OWNER", &["OWNER_ROLE"]);
    fx.user_new("ANALYST_U", &["ANALYST"]);
    fx.user_new("RESTRICTED_U", &["RESTRICTED"]);

    let owner = fx.p("OWNER", "OWNER_ROLE");
    let db = fx.database(&owner, "SALES");
    let core = fx.schema(&owner, "SALES.CORE", false);
    let sec = fx.schema(&owner, "SALES.SEC", false);
    let orders = fx.table(
        &owner,
        "SALES.CORE.ORDERS",
        &["ID", "REGION", "EMAIL", "SALARY"],
    );
    let region_map = fx.table(&owner, "SALES.SEC.REGION_MAP", &["ROLE_NAME", "REGION"]);
    let region_policy = fx.ok(
        &owner,
        ObjectKind::RowAccessPolicy,
        "SALES.SEC.REGION_POLICY",
        Detail::RowAccessPolicy(Fx::policy_detail(
            "IS_ROLE_IN_SESSION('OWNER_ROLE') OR EXISTS (SELECT 1 FROM SALES.SEC.REGION_MAP m WHERE m.role_name = CURRENT_ROLE() AND m.region = row_region)",
            vec![region_map],
        )),
    );
    let email_mask = fx.ok(
        &owner,
        ObjectKind::MaskingPolicy,
        "SALES.SEC.EMAIL_MASK",
        Detail::MaskingPolicy(Fx::policy_detail("'***'", vec![])),
    );
    let salary_mask = fx.ok(
        &owner,
        ObjectKind::MaskingPolicy,
        "SALES.SEC.SALARY_MASK",
        Detail::MaskingPolicy(Fx::policy_detail("NULL", vec![])),
    );
    fx.cat
        .add_row_access_policy(
            &owner,
            ctx(),
            ObjectKind::Table,
            &name("SALES.CORE.ORDERS"),
            &name("SALES.SEC.REGION_POLICY"),
            &[n("REGION")],
        )
        .unwrap();
    fx.cat
        .set_masking_policy(
            &owner,
            ctx(),
            &name("SALES.CORE.ORDERS"),
            &n("EMAIL"),
            &name("SALES.SEC.EMAIL_MASK"),
            &[],
        )
        .unwrap();
    fx.cat
        .set_masking_policy(
            &owner,
            ctx(),
            &name("SALES.CORE.ORDERS"),
            &n("SALARY"),
            &name("SALES.SEC.SALARY_MASK"),
            &[],
        )
        .unwrap();
    let v_orders = fx.ok(
        &owner,
        ObjectKind::View,
        "SALES.CORE.V_ORDERS",
        Detail::View {
            secure: false,
            definition: "SELECT ID, REGION FROM SALES.CORE.ORDERS".into(),
            columns: cols(&["ID", "REGION"]),
            referenced: vec![orders],
        },
    );
    for role in ["ANALYST", "RESTRICTED"] {
        fx.grant(
            &owner,
            &[Privilege::Usage],
            ObjectKind::Database,
            "SALES",
            role,
        )
        .unwrap();
        fx.grant(
            &owner,
            &[Privilege::Usage],
            ObjectKind::Schema,
            "SALES.CORE",
            role,
        )
        .unwrap();
        fx.grant(
            &owner,
            &[Privilege::Select],
            ObjectKind::View,
            "SALES.CORE.V_ORDERS",
            role,
        )
        .unwrap();
    }
    fx.grant(
        &owner,
        &[Privilege::Select],
        ObjectKind::Table,
        "SALES.CORE.ORDERS",
        "ANALYST",
    )
    .unwrap();
    fx.invariants();
    Governed {
        fx,
        db,
        core,
        sec,
        orders,
        region_map,
        region_policy,
        email_mask,
        salary_mask,
        v_orders,
    }
}
