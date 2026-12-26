//! タグとタグベースのマスキング（仕様書 §9.10.1）の制御プレーン・束縛の回帰試験。
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::Session;
use shirokuma_sql::bind::{Bound, bind};
use shirokuma_sql::control::{Control, Outcome, PhysicalColumnChange};
use shirokuma_sql::{Statement, parse};

struct Ids(u128);

impl IdAllocator for Ids {
    fn allocate(&mut self) -> ObjectId {
        self.0 += 1;
        ObjectId(self.0)
    }
}

struct Fx {
    cat: Catalog,
    session: Session,
    ids: Ids,
    ops: u128,
}

impl Fx {
    fn new() -> Fx {
        let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
        let cat = Catalog::bootstrap(BootstrapConfig {
            account_name: Ident::unquoted("ACME").unwrap(),
            system_roles: SystemRoles {
                accountadmin: ObjectId(1),
                securityadmin: ObjectId(2),
                useradmin: ObjectId(3),
                sysadmin: ObjectId(4),
                public: ObjectId(5),
            },
            first_admin: FirstAdmin::ExternalId {
                user_id: ObjectId(10),
                name: Ident::unquoted("ADMIN").unwrap(),
                external_id: ExternalId::new("https://idp.example.test", "admin"),
            },
            registration_limit: 100,
            now,
        })
        .unwrap();
        let session = cat.open_session(ObjectId(10)).unwrap();
        let mut fx = Fx {
            cat,
            session,
            ids: Ids(1000),
            ops: 0,
        };
        fx.all("USE SECONDARY ROLES NONE");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<ResultSet> {
        let a = parse(sql)?;
        let Statement::Command(cmd) = &a.statement else {
            panic!("expected control statement: {sql}");
        };
        self.ops += 1;
        let mut c = Control {
            catalog: &mut self.cat,
            session: &mut self.session,
            now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
            ids: &mut self.ids,
        };
        match c.execute(cmd, OperationId(self.ops))? {
            Outcome::Done(rows) => Ok(rows),
            Outcome::CreateTable(p) => c.publish_table(&p, Some(0)),
            Outcome::AlterColumns(p) => {
                let added = matches!(p.change, PhysicalColumnChange::Add(_)).then(|| {
                    c.catalog
                        .object(p.table)
                        .and_then(|o| o.detail.columns())
                        .and_then(|cs| cs.iter().map(|c| c.field_id).max())
                        .unwrap_or(0)
                        + 1
                });
                let schema = p.expected_schema.unwrap_or(0) + 1;
                c.publish_columns(&p, schema, added)
            }
            other => panic!("unexpected control outcome for {sql}: {other:?}"),
        }
    }

    fn all(&mut self, sql: &str) {
        for part in sql.split(';') {
            let part = part.trim();
            if !part.is_empty() {
                self.try_run(part)
                    .unwrap_or_else(|e| panic!("{part}: {e:?}"));
            }
        }
    }

    fn rows(&mut self, sql: &str) -> ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn err(&mut self, sql: &str) -> ErrorCode {
        self.try_run(sql)
            .err()
            .unwrap_or_else(|| panic!("{sql}: expected error"))
            .code
    }

    fn request(&mut self, sql: &str) -> shirokuma_contracts::scope::WarehouseRequest {
        let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match bind(&self.cat, &self.session, &a.statement, None)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        {
            Bound::Request(r) => r,
            Bound::Done(r) => panic!("{sql}: bound as done: {r:?}"),
        }
    }

    fn table_function(&mut self, sql: &str) -> ResultSet {
        let a = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match bind(&self.cat, &self.session, &a.statement, None)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        {
            Bound::Request(r) => r
                .views
                .into_iter()
                .find_map(|v| v.metadata)
                .unwrap_or_else(|| panic!("{sql}: no metadata view")),
            Bound::Done(r) => r,
        }
    }

    fn schema_id(&self) -> ObjectId {
        let db = self
            .cat
            .lookup(ObjectKind::Database, None, &Ident::unquoted("DB").unwrap())
            .unwrap();
        self.cat
            .lookup(ObjectKind::Schema, Some(db), &Ident::unquoted("S").unwrap())
            .unwrap()
    }

    fn tag_id(&self, name: &str) -> ObjectId {
        self.cat
            .lookup(
                ObjectKind::Tag,
                Some(self.schema_id()),
                &Ident::unquoted(name).unwrap(),
            )
            .unwrap()
    }

    fn table_id(&self, name: &str) -> ObjectId {
        self.cat
            .lookup(
                ObjectKind::Table,
                Some(self.schema_id()),
                &Ident::unquoted(name).unwrap(),
            )
            .unwrap()
    }

    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE WH;
             USE WAREHOUSE WH;
             CREATE DATABASE DB;
             CREATE SCHEMA DB.S;
             USE SCHEMA DB.S;
             CREATE TABLE CUSTOMERS (ID BIGINT, EMAIL VARCHAR, NOTE VARCHAR, AMOUNT NUMBER);
             CREATE MASKING POLICY HIDE_TEXT AS (val VARCHAR) RETURNS VARCHAR -> '***';
             CREATE MASKING POLICY HIDE_NUM AS (val NUMBER) RETURNS NUMBER -> 0;
             CREATE MASKING POLICY OTHER_TEXT AS (val VARCHAR) RETURNS VARCHAR -> 'other'",
        );
    }
}

fn texts(r: &ResultSet, column: &str) -> Vec<String> {
    r.column(column)
        .unwrap_or_else(|| panic!("no column {column}: {r:?}"))
        .into_iter()
        .map(|v| match v {
            Value::Text(s) => s.clone(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn access_history_view_is_admin_only_and_reads_audit_access_columns() {
    let mut fx = Fx::new();
    fx.setup();
    let req = fx.request("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY");
    let view = req
        .views
        .iter()
        .find(|v| v.name == "SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY")
        .expect("ACCESS_HISTORY view");
    assert!(view.sql.contains("__shirokuma_access"));
    assert!(view.sql.contains("DIRECT_OBJECTS_ACCESSED"));
    assert!(view.sql.contains("BASE_OBJECTS_ACCESSED"));
    assert!(view.sql.contains("OBJECTS_MODIFIED"));
    assert!(view.sql.contains("execution_status"));
    assert_eq!(view.bindings[0].namespace, "__audit__");
    assert_eq!(view.bindings[0].table, "events");
    // 管理者以外は見えない。
    fx.all("GRANT USAGE ON WAREHOUSE WH TO ROLE PUBLIC; USE ROLE PUBLIC");
    let a = parse("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY").unwrap();
    assert_eq!(
        bind(&fx.cat, &fx.session, &a.statement, None)
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn tags_masking_priority_override_rename_and_references() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TAG SENSITIVITY;
         ALTER TABLE CUSTOMERS SET TAG SENSITIVITY = 'internal';
         ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET TAG SENSITIVITY = 'pii'",
    );
    assert_eq!(
        texts(&fx.rows("SHOW TAGS LIKE 'SENS%'"), "name"),
        ["SENSITIVITY"]
    );
    assert_eq!(texts(&fx.rows("SHOW TAGS"), "kind"), ["TAG"]);
    let table_refs = fx.table_function(
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('DB.S.CUSTOMERS', 'TABLE'))",
    );
    assert_eq!(texts(&table_refs, "TAG_VALUE"), ["internal"]);
    let col_refs = fx.table_function(
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('DB.S.CUSTOMERS.EMAIL', 'COLUMN'))",
    );
    assert_eq!(texts(&col_refs, "TAG_VALUE"), ["pii"]);
    assert_eq!(texts(&col_refs, "COLUMN_NAME"), ["EMAIL"]);
    // 列の値を外すと表の値に戻る。
    fx.all("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL UNSET TAG SENSITIVITY");
    let after_unset = fx.table_function(
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('DB.S.CUSTOMERS.EMAIL', 'COLUMN'))",
    );
    assert_eq!(texts(&after_unset, "TAG_VALUE"), ["internal"]);
    fx.all("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET TAG SENSITIVITY = 'pii'");

    // タグにマスキングポリシーを設定すると、型の合う列（テーブル付与の全列と列付与）に適用される。
    fx.all("ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_TEXT");
    let req = fx.request("SELECT ID, EMAIL, NOTE, AMOUNT FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    let masked: Vec<_> = masks.iter().map(|m| m.column.as_str()).collect();
    assert_eq!(masked, ["EMAIL", "NOTE"]);
    assert!(masks.iter().all(|m| m.policy == "DB.S.HIDE_TEXT"));
    // NUMBER 型のポリシーも同じタグに追加できる。
    fx.all("ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_NUM");
    let req = fx.request("SELECT * FROM CUSTOMERS");
    let masked: Vec<_> = req.bindings[0]
        .policies
        .as_ref()
        .unwrap()
        .masks
        .iter()
        .map(|m| m.column.as_str())
        .collect();
    assert_eq!(masked, ["ID", "EMAIL", "NOTE", "AMOUNT"]);
    // 同じ型の別ポリシーは拒否する。
    assert_eq!(
        fx.err("ALTER TAG SENSITIVITY SET MASKING POLICY OTHER_TEXT"),
        ErrorCode::InvalidState
    );

    // 直接付与したポリシーが最優先。解除するとタグ由来に戻る。
    fx.all("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET MASKING POLICY OTHER_TEXT");
    let req = fx.request("SELECT * FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    let email = masks.iter().find(|m| m.column == "EMAIL").unwrap();
    assert_eq!(email.policy, "DB.S.OTHER_TEXT");
    assert_eq!(masks.iter().filter(|m| m.column == "EMAIL").count(), 1);
    fx.all("ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL UNSET MASKING POLICY");
    let req = fx.request("SELECT * FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    let email = masks.iter().find(|m| m.column == "EMAIL").unwrap();
    assert_eq!(email.policy, "DB.S.HIDE_TEXT");

    // 後から追加した列にも適用される。
    fx.all("ALTER TABLE CUSTOMERS ADD COLUMN EXTRA VARCHAR");
    let req = fx.request("SELECT * FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    assert!(
        masks
            .iter()
            .any(|m| m.column == "EXTRA" && m.policy == "DB.S.HIDE_TEXT")
    );

    // ビュー経由でも元の列に同じマスクが掛かる。
    fx.all("CREATE VIEW EMAILS AS SELECT EMAIL AS CONTACT FROM CUSTOMERS");
    let req = fx.request("SELECT CONTACT FROM EMAILS");
    let view = &req.views[0];
    let table = &view.bindings[0];
    assert!(
        table
            .policies
            .as_ref()
            .unwrap()
            .masks
            .iter()
            .any(|m| m.column == "EMAIL" && m.policy == "DB.S.HIDE_TEXT")
    );

    // 改名してもオブジェクトIDと列のフィールドIDで結び付けを保つ。
    fx.all(
        "ALTER TABLE CUSTOMERS RENAME TO ACCOUNTS;
         ALTER TABLE ACCOUNTS RENAME COLUMN EMAIL TO MAIL;
         ALTER TAG SENSITIVITY RENAME TO CLASSIFICATION",
    );
    let refs = fx.table_function(
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.TAG_REFERENCES('DB.S.ACCOUNTS.MAIL', 'COLUMN'))",
    );
    assert_eq!(texts(&refs, "TAG_VALUE"), ["pii"]);
    assert_eq!(texts(&refs, "TAG_NAME"), ["CLASSIFICATION"]);
    let req = fx.request("SELECT MAIL FROM ACCOUNTS");
    assert!(
        req.bindings[0]
            .policies
            .as_ref()
            .unwrap()
            .masks
            .iter()
            .any(|m| m.column == "MAIL")
    );

    // 使用中のタグ・ポリシーは削除できず、参照ビューでも区別できる。
    assert_eq!(
        fx.err("DROP TAG CLASSIFICATION"),
        ErrorCode::ObjectHasDependents
    );
    assert_eq!(
        fx.err("DROP MASKING POLICY HIDE_TEXT"),
        ErrorCode::ObjectHasDependents
    );
    let account_tags = fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES");
    assert!(account_tags.rows.len() >= 2);
    let account_policies =
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES");
    assert!(account_policies.rows.iter().any(|r| {
        r.iter()
            .any(|v| *v == Value::Text("TAG_MASKING_POLICY".into()))
    }));
    assert!(account_policies.rows.iter().any(|r| {
        r.iter()
            .any(|v| *v == Value::Text("DB.S.CLASSIFICATION".into()))
    }));

    // 名前を指定した UNSET MASKING POLICY は、タグ自体を残してもその型の保護を外す。
    fx.all("ALTER TAG CLASSIFICATION UNSET MASKING POLICY HIDE_NUM");
    let req = fx.request("SELECT AMOUNT FROM ACCOUNTS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    assert!(!masks.iter().any(|m| m.column == "AMOUNT"));
    assert!(masks.iter().all(|m| m.policy == "DB.S.HIDE_TEXT"));
    let req = fx.request("SELECT MAIL FROM ACCOUNTS");
    assert!(
        req.bindings[0]
            .policies
            .as_ref()
            .unwrap()
            .masks
            .iter()
            .any(|m| m.column == "MAIL" && m.policy == "DB.S.HIDE_TEXT")
    );
    fx.all("DROP MASKING POLICY HIDE_NUM");

    // 解除してから削除する。
    fx.all(
        "ALTER TABLE ACCOUNTS MODIFY COLUMN MAIL UNSET TAG CLASSIFICATION;
         ALTER TABLE ACCOUNTS UNSET TAG CLASSIFICATION;
         ALTER TAG CLASSIFICATION UNSET MASKING POLICY HIDE_TEXT;
         DROP TAG CLASSIFICATION;
         DROP MASKING POLICY HIDE_TEXT",
    );
    let req = fx.request("SELECT * FROM ACCOUNTS");
    assert!(req.bindings[0].policies.is_none());
}

#[test]
fn tag_masking_policy_argument_cannot_match_a_column() {
    let mut fx = Fx::new();
    fx.setup();
    // 既にタグが付いた表の列名と同じ引数のポリシーはタグに設定できない。
    fx.all(
        "CREATE MASKING POLICY hide_email AS (email VARCHAR) RETURNS VARCHAR -> '***';
         CREATE MASKING POLICY hide_val AS (val VARCHAR) RETURNS VARCHAR -> '***';
         CREATE TAG t_one;
         ALTER TABLE CUSTOMERS SET TAG t_one = 'x'",
    );
    assert_eq!(
        fx.err("ALTER TAG t_one SET MASKING POLICY hide_email"),
        ErrorCode::InvalidParameterValue
    );
    assert!(fx.cat.tag_masking_policies(fx.tag_id("T_ONE")).is_empty());
    fx.rows("ALTER TAG t_one SET MASKING POLICY hide_val");

    // 掛かったタグポリシーの引数名と同じ名前の列は、追加も改名もできない。
    assert_eq!(
        fx.err("ALTER TABLE CUSTOMERS ADD COLUMN val VARCHAR"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE CUSTOMERS RENAME COLUMN note TO val"),
        ErrorCode::InvalidParameterValue
    );
    // 列が既にある表へ後からタグを付ける設定も拒否する。
    fx.all(
        "CREATE TABLE COLLIDE (id NUMBER, val VARCHAR);
         CREATE TAG t_two;
         ALTER TAG t_two SET MASKING POLICY hide_val",
    );
    assert_eq!(
        fx.err("ALTER TABLE COLLIDE SET TAG t_two = 'x'"),
        ErrorCode::InvalidParameterValue
    );
    assert!(fx.cat.tag_assignments_on(fx.table_id("COLLIDE")).is_empty());
}

#[test]
fn tag_conflicts_cycles_and_authorization_are_enforced() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TAG A;
         CREATE TAG B;
         ALTER TAG A SET MASKING POLICY HIDE_TEXT;
         ALTER TAG B SET MASKING POLICY OTHER_TEXT;
         ALTER TABLE CUSTOMERS SET TAG A = 'a'",
    );
    // 同じ列に異なるマスクを与える2つ目のタグは拒否する。
    assert_eq!(
        fx.err("ALTER TABLE CUSTOMERS SET TAG B = 'b'"),
        ErrorCode::InvalidState
    );
    // 循環: ポリシー本体がタグを付けた表を参照する設定を拒否する。
    fx.all(
        "CREATE TABLE CYCLE_T (V VARCHAR);
         CREATE TAG C;
         ALTER TABLE CYCLE_T SET TAG C = 'x';
         CREATE MASKING POLICY LOOPY AS (v VARCHAR) RETURNS VARCHAR ->
           CASE WHEN EXISTS (SELECT 1 FROM CYCLE_T) THEN 'x' ELSE v END",
    );
    assert_eq!(
        fx.err("ALTER TAG C SET MASKING POLICY LOOPY"),
        ErrorCode::InvalidState
    );

    // 権限: 表の所有者とタグの APPLY が要る。作成はスキーマの CREATE TAG。
    fx.all(
        "CREATE TABLE AUTH_T (ID BIGINT);
         CREATE ROLE R_USER;
         CREATE ROLE R_TAGGER;
         CREATE ROLE R_SCHEMA;
         GRANT USAGE ON DATABASE DB TO ROLE R_USER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_USER;
         GRANT OWNERSHIP ON TABLE AUTH_T TO ROLE R_USER;
         GRANT USAGE ON DATABASE DB TO ROLE R_TAGGER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_TAGGER;
         GRANT APPLY ON TAG A TO ROLE R_TAGGER;
         GRANT OWNERSHIP ON TABLE CUSTOMERS TO ROLE R_TAGGER;
         GRANT USAGE ON DATABASE DB TO ROLE R_SCHEMA;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_SCHEMA;
         GRANT CREATE TAG ON SCHEMA DB.S TO ROLE R_SCHEMA;
         GRANT ROLE R_USER TO USER ADMIN;
         GRANT ROLE R_TAGGER TO USER ADMIN;
         GRANT ROLE R_SCHEMA TO USER ADMIN",
    );
    fx.all("USE ROLE R_USER");
    // タグの APPLY がないので、タグが見えず拒否される。
    assert_eq!(
        fx.err("ALTER TABLE AUTH_T SET TAG A = 'x'"),
        ErrorCode::ObjectNotFound
    );
    fx.all("USE ROLE R_TAGGER");
    fx.all("ALTER TABLE CUSTOMERS SET TAG A = 'updated'");
    fx.all("USE ROLE R_SCHEMA");
    fx.all("CREATE TAG R_SCHEMA_TAG");
    // スキーマの CREATE TAG はあるが、表の OWNERSHIP もタグの APPLY もない。
    assert_eq!(
        fx.err("ALTER TABLE CUSTOMERS SET TAG R_SCHEMA_TAG = 'x'"),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn tag_masking_unset_if_exists_and_authorization_are_enforced() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TAG SENSITIVITY;
         ALTER TABLE CUSTOMERS SET TAG SENSITIVITY = 'internal';
         ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_TEXT;
         ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_NUM",
    );
    // IF EXISTS はタグ自体が見つからないときだけ成功する。参照先のポリシー不在はエラー。
    fx.all("ALTER TAG IF EXISTS MISSING_TAG UNSET MASKING POLICY MISSING_POLICY");
    assert_eq!(
        fx.err("ALTER TAG IF EXISTS SENSITIVITY SET MASKING POLICY MISSING_POLICY"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("ALTER TAG IF EXISTS SENSITIVITY UNSET MASKING POLICY MISSING_POLICY"),
        ErrorCode::ObjectNotFound
    );

    // 名前を指定した UNSET は指定した型だけを外し、ほかの型は残す。
    fx.all("ALTER TAG SENSITIVITY UNSET MASKING POLICY HIDE_TEXT");
    let req = fx.request("SELECT EMAIL, AMOUNT FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    assert!(masks.iter().all(|m| m.column != "EMAIL"));
    assert!(
        masks
            .iter()
            .any(|m| m.column == "AMOUNT" && m.policy == "DB.S.HIDE_NUM")
    );
    fx.all("ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_TEXT");

    // アカウントの APPLY MASKING POLICY だけでは、タグの OWNERSHIP がなく設定・解除できない。
    fx.all(
        "CREATE ROLE APPLY_ONLY;
         GRANT USAGE ON DATABASE DB TO ROLE APPLY_ONLY;
         GRANT USAGE ON SCHEMA DB.S TO ROLE APPLY_ONLY;
         GRANT APPLY MASKING POLICY ON ACCOUNT TO ROLE APPLY_ONLY;
         GRANT ROLE APPLY_ONLY TO USER ADMIN;
         USE ROLE APPLY_ONLY",
    );
    assert_eq!(
        fx.err("ALTER TAG SENSITIVITY SET MASKING POLICY OTHER_TEXT"),
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.err("ALTER TAG SENSITIVITY UNSET MASKING POLICY HIDE_TEXT"),
        ErrorCode::InsufficientPrivileges
    );
    fx.all("USE ROLE ACCOUNTADMIN");

    // タグの所有者でも、ポリシーの APPLY がなければ設定・解除できない。
    // 無名の一括解除は、タグに付いているすべてのポリシーの APPLY を確かめる。
    fx.all(
        "CREATE ROLE TAG_OWNER;
         GRANT USAGE ON DATABASE DB TO ROLE TAG_OWNER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE TAG_OWNER;
         GRANT CREATE TAG ON SCHEMA DB.S TO ROLE TAG_OWNER;
         GRANT ROLE TAG_OWNER TO USER ADMIN;
         USE ROLE TAG_OWNER;
         CREATE TAG OWNED_TAG",
    );
    assert_eq!(
        fx.err("ALTER TAG OWNED_TAG SET MASKING POLICY HIDE_TEXT"),
        ErrorCode::ObjectNotFound
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT APPLY ON MASKING POLICY HIDE_TEXT TO ROLE TAG_OWNER;
         GRANT APPLY ON MASKING POLICY HIDE_NUM TO ROLE TAG_OWNER;
         USE ROLE TAG_OWNER;
         ALTER TAG OWNED_TAG SET MASKING POLICY HIDE_TEXT;
         ALTER TAG OWNED_TAG SET MASKING POLICY HIDE_NUM",
    );
    let db = fx
        .cat
        .lookup(ObjectKind::Database, None, &Ident::unquoted("DB").unwrap())
        .unwrap();
    let schema = fx
        .cat
        .lookup(ObjectKind::Schema, Some(db), &Ident::unquoted("S").unwrap())
        .unwrap();
    let owned = fx
        .cat
        .lookup(
            ObjectKind::Tag,
            Some(schema),
            &Ident::unquoted("OWNED_TAG").unwrap(),
        )
        .unwrap();
    assert_eq!(fx.cat.tag_masking_policies(owned).len(), 2);

    fx.all(
        "USE ROLE ACCOUNTADMIN;
         REVOKE APPLY ON MASKING POLICY HIDE_NUM FROM ROLE TAG_OWNER;
         USE ROLE TAG_OWNER",
    );
    assert_eq!(
        fx.err("ALTER TAG OWNED_TAG UNSET MASKING POLICY"),
        ErrorCode::InsufficientPrivileges
    );
    fx.all("ALTER TAG OWNED_TAG UNSET MASKING POLICY HIDE_TEXT");
    assert_eq!(fx.cat.tag_masking_policies(owned).len(), 1);
    assert_eq!(
        fx.err("ALTER TAG OWNED_TAG UNSET MASKING POLICY"),
        ErrorCode::InsufficientPrivileges
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT APPLY ON MASKING POLICY HIDE_NUM TO ROLE TAG_OWNER;
         USE ROLE TAG_OWNER;
         ALTER TAG OWNED_TAG UNSET MASKING POLICY",
    );
    assert!(fx.cat.tag_masking_policies(owned).is_empty());
}

#[test]
fn account_usage_tag_and_policy_references_hide_dropped_objects_and_return_on_undrop() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TAG SENSITIVITY;
         ALTER TABLE CUSTOMERS SET TAG SENSITIVITY = 'internal';
         ALTER TABLE CUSTOMERS MODIFY COLUMN EMAIL SET TAG SENSITIVITY = 'pii';
         ALTER TAG SENSITIVITY SET MASKING POLICY HIDE_TEXT;
         ALTER TABLE CUSTOMERS MODIFY COLUMN NOTE SET MASKING POLICY OTHER_TEXT",
    );
    let before_tags = fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES");
    assert_eq!(before_tags.rows.len(), 2);
    let before_policies =
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES");
    assert_eq!(before_policies.rows.len(), 3);
    assert!(
        texts(&before_policies, "REF_ENTITY_NAME")
            .iter()
            .all(|name| name == "CUSTOMERS")
    );

    // DROP 直後は保持期間内でも、削除済みの表の付与を参照結果に出さない。
    fx.all("DROP TABLE CUSTOMERS");
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES")
            .rows
            .is_empty()
    );
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES")
            .rows
            .is_empty()
    );

    // UNDROP で元の付与と保護が戻る。
    fx.all("UNDROP TABLE CUSTOMERS");
    assert_eq!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES")
            .rows
            .len(),
        2
    );
    assert_eq!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES")
            .rows
            .len(),
        3
    );
    let req = fx.request("SELECT EMAIL, NOTE FROM CUSTOMERS");
    let masks = &req.bindings[0].policies.as_ref().unwrap().masks;
    assert!(
        masks
            .iter()
            .any(|m| m.column == "EMAIL" && m.policy == "DB.S.HIDE_TEXT")
    );
    assert!(
        masks
            .iter()
            .any(|m| m.column == "NOTE" && m.policy == "DB.S.OTHER_TEXT")
    );

    // 再び DROP し、同名の新しい表を作っても削除済みの古い付与は表示しない。
    fx.all("DROP TABLE CUSTOMERS");
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES")
            .rows
            .is_empty()
    );
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES")
            .rows
            .is_empty()
    );
    fx.all("CREATE TABLE CUSTOMERS (ID BIGINT, EMAIL VARCHAR, NOTE VARCHAR, AMOUNT NUMBER)");
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.TAG_REFERENCES")
            .rows
            .is_empty()
    );
    assert!(
        fx.table_function("SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.POLICY_REFERENCES")
            .rows
            .is_empty()
    );
}
