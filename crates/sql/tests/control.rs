//! 制御プレーンの実行とウェアハウスの文の束縛（計画11）。I/Oなしで、コアのカタログに対して確かめる。

use shirokuma_contracts::capability::Route;
use shirokuma_contracts::result::{ResultSet, Value};
use shirokuma_contracts::scope::WarehouseRequest;
use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, CloneSpec, CreateMode, CreateOutcome, Detail, FirstAdmin,
    LoginOutcome, NameContext, NewObject, SystemRoles, UserDetail,
};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{
    ExternalId, IdAllocator, ObjectId, OperationId, RegistrationId, Timestamp,
};
use shirokuma_core::ident::{Ident, ObjectName};
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::session::{SecondaryRoles, Session};
use shirokuma_sql::bind::{Bound, bind};
use shirokuma_sql::control::{Control, Outcome, PendingColumns, PhysicalColumnChange};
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
    /// 真なら、列の変更を公開せずに `held` に残す（Icebergにコミットした後、公開の前を作る）。
    hold_columns: bool,
    held: Option<PendingColumns>,
    /// 公開済みのschema IDを記録しない作成（記録を始める前に作ったテーブルの代わり）。
    legacy_tables: bool,
}

enum Out {
    Rows(ResultSet),
    Request(WarehouseRequest),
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
            hold_columns: false,
            held: None,
            legacy_tables: false,
        };
        // 既定のセカンダリロール（ALL）では、主ロールを替えても管理者のロールが有効なまま残る。
        fx.rows("USE SECONDARY ROLES NONE");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<Out> {
        let a = parse(sql)?;
        match a.route {
            Route::Control => {
                let Statement::Command(cmd) = &a.statement else {
                    panic!("control route without a command")
                };
                self.ops += 1;
                let mut c = Control {
                    catalog: &mut self.cat,
                    session: &mut self.session,
                    now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
                    ids: &mut self.ids,
                };
                match c.execute(cmd, OperationId(self.ops))? {
                    Outcome::Done(r) => Ok(Out::Rows(r)),
                    Outcome::CreateStream(p) => {
                        let rows =
                            c.publish_stream(&p, "00000000-0000-0000-0000-000000000042", Some(42))?;
                        Ok(Out::Rows(rows))
                    }
                    // Iceberg側のテーブルを作ったものとして公開する。
                    Outcome::CreateTable(p) => {
                        assert!(p.namespace.starts_with("d_"));
                        assert!(p.physical.starts_with("t_"));
                        let schema = (!self.legacy_tables).then_some(0);
                        Ok(Out::Rows(c.publish_table(&p, schema)?))
                    }
                    // Icebergに列の変更をコミットしたものとして公開する（schema IDを1つ進める）。
                    Outcome::ExecuteTask { rows, .. } => Ok(Out::Rows(rows)),
                    Outcome::AlterColumns(p) => {
                        if self.hold_columns {
                            self.held = Some(p);
                            return Ok(Out::Rows(ResultSet::status("held")));
                        }
                        let (schema, added) = fake_commit(c.catalog, &p);
                        Ok(Out::Rows(c.publish_columns(&p, schema, added)?))
                    }
                }
            }
            Route::Warehouse => match bind(&self.cat, &self.session, &a.statement, None)? {
                Bound::Request(r) => Ok(Out::Request(r)),
                Bound::Done(r) => Ok(Out::Rows(r)),
            },
        }
    }

    fn rows(&mut self, sql: &str) -> ResultSet {
        match self.try_run(sql) {
            Ok(Out::Rows(r)) => r,
            Ok(Out::Request(r)) => panic!("{sql}: routed to the warehouse: {r:?}"),
            Err(e) => panic!("{sql}: {e:?}"),
        }
    }

    /// 残した列の変更を公開する（Icebergにコミットした後の公開）。失敗したら放棄する。
    fn publish_held(&mut self) -> Result<()> {
        let p = self.held.take().expect("no held column change");
        let (schema, added) = fake_commit(&self.cat, &p);
        let mut c = Control {
            catalog: &mut self.cat,
            session: &mut self.session,
            now: Timestamp(1_800_000_200 * Timestamp::MICROS_PER_SECOND),
            ids: &mut self.ids,
        };
        let r = c.publish_columns(&p, schema, added).map(|_| ());
        if r.is_err() {
            // エンジンは変更を当てる前のschema IDを返す。
            c.abandon_columns(&p, Some(p.expected_schema.unwrap_or(0)))?;
        }
        r
    }

    fn request(&mut self, sql: &str) -> WarehouseRequest {
        match self.try_run(sql) {
            Ok(Out::Request(r)) => r,
            Ok(Out::Rows(r)) => panic!("{sql}: not routed to the warehouse: {r:?}"),
            Err(e) => panic!("{sql}: {e:?}"),
        }
    }

    fn err(&mut self, sql: &str) -> ErrorCode {
        match self.try_run(sql) {
            Ok(_) => panic!("{sql}: expected an error"),
            Err(e) => e.code,
        }
    }

    fn all(&mut self, script: &str) {
        for sql in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.rows(sql);
        }
    }

    /// 管理者の環境: ウェアハウス、データベース、スキーマ、テーブル。
    fn setup(&mut self) {
        self.all(
            "USE ROLE ACCOUNTADMIN;
             CREATE WAREHOUSE wh WITH WAREHOUSE_SIZE = XSMALL;
             USE WAREHOUSE wh;
             CREATE DATABASE sales;
             CREATE SCHEMA sales.raw;
             CREATE TABLE orders (id NUMBER NOT NULL, region VARCHAR, email VARCHAR, amount NUMBER(10,2));
             CREATE ROLE analyst;
             GRANT ROLE analyst TO USER admin;
             GRANT USAGE ON WAREHOUSE wh TO ROLE analyst;
             GRANT USAGE ON DATABASE sales TO ROLE analyst;
             GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst",
        );
    }
}

/// エンジンのコミットの代わり: 公開済みのschema IDの次と、追加した列のfield ID。
fn fake_commit(cat: &Catalog, p: &PendingColumns) -> (i32, Option<u32>) {
    let added = matches!(p.change, PhysicalColumnChange::Add(_)).then(|| {
        cat.object(p.table)
            .and_then(|o| o.detail.columns())
            .and_then(|cs| cs.iter().map(|c| c.field_id).max())
            .unwrap_or(0)
            + 1
    });
    (p.expected_schema.unwrap_or(0) + 1, added)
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
fn saved_result_authorization_tracks_nested_time_policies_and_definition_changes() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all("CREATE VIEW order_view AS SELECT region FROM orders;
            CREATE ROW ACCESS POLICY p AS (v VARCHAR) RETURNS BOOLEAN -> CURRENT_TIMESTAMP() IS NOT NULL;
            ALTER TABLE orders ADD ROW ACCESS POLICY p ON (region)");
    let query = "SELECT region FROM order_view";
    let first = fx.request(query).result_authorization.unwrap();
    assert!(first.time_dependent_policy);
    assert!(first.object_versions.len() >= 3);
    assert_eq!(first, fx.request(query).result_authorization.unwrap());
    fx.rows("ALTER ROW ACCESS POLICY p SET BODY -> TRUE");
    let second = fx.request(query).result_authorization.unwrap();
    assert!(!second.time_dependent_policy);
    assert_ne!(first.object_versions, second.object_versions);
}

#[test]
fn stage0_flow_on_the_control_plane() {
    let mut fx = Fx::new();
    // CREATE WAREHOUSE → USE WAREHOUSE → CREATE DATABASE → CREATE SCHEMA → CREATE TABLE → GRANT → SHOW GRANTS → SELECT
    assert_eq!(
        texts(&fx.rows("USE ROLE ACCOUNTADMIN"), "status"),
        ["Statement executed successfully."]
    );
    assert_eq!(
        texts(&fx.rows("CREATE WAREHOUSE wh"), "status"),
        ["Warehouse WH successfully created."]
    );
    fx.rows("USE WAREHOUSE wh");
    assert_eq!(
        texts(&fx.rows("CREATE DATABASE sales"), "status"),
        ["Database SALES successfully created."]
    );
    fx.rows("CREATE SCHEMA raw");
    assert_eq!(
        texts(
            &fx.rows("CREATE TABLE orders (id NUMBER NOT NULL, region VARCHAR)"),
            "status"
        ),
        ["Table ORDERS successfully created."]
    );
    fx.rows("CREATE ROLE analyst");
    fx.rows("GRANT SELECT ON TABLE orders TO ROLE analyst");
    let grants = fx.rows("SHOW GRANTS ON TABLE sales.raw.orders");
    assert_eq!(texts(&grants, "privilege"), ["OWNERSHIP", "SELECT"]);
    assert_eq!(texts(&grants, "grantee_name"), ["ACCOUNTADMIN", "ANALYST"]);
    assert_eq!(
        texts(&grants, "name"),
        ["SALES.RAW.ORDERS", "SALES.RAW.ORDERS"]
    );
    let req = fx.request("select id, region from orders where region = 'east'");
    assert_eq!(
        req.sql,
        r#"SELECT "ID", "REGION" FROM "SALES"."RAW"."ORDERS" WHERE "REGION" = 'east'"#
    );
    assert_eq!(req.bindings.len(), 1);
    assert_eq!(req.bindings[0].name, "SALES.RAW.ORDERS");
    assert!(req.bindings[0].namespace.starts_with("d_"));
    assert!(req.bindings[0].table.starts_with("t_"));
    assert!(req.bindings[0].policies.is_none());
    assert_eq!(req.security.role, "ACCOUNTADMIN");
    assert_eq!(req.security.user, "ADMIN");
}

#[test]
fn grants_decide_access_in_the_binder() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("USE ROLE analyst");
    // SELECT の権限がなければ見えない。
    assert_eq!(fx.err("SELECT * FROM orders"), ErrorCode::ObjectNotFound);
    fx.rows("USE ROLE ACCOUNTADMIN");
    fx.rows("GRANT SELECT ON TABLE orders TO ROLE analyst");
    fx.rows("USE ROLE analyst");
    let req = fx.request("SELECT o.id FROM sales.raw.orders AS o");
    assert_eq!(
        req.sql,
        r#"SELECT "O"."ID" FROM "SALES"."RAW"."ORDERS" AS "O""#
    );
    assert_eq!(
        fx.err("INSERT INTO orders (id) VALUES (1)"),
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.err("DELETE FROM orders WHERE id = 1"),
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.err("TRUNCATE TABLE orders"),
        ErrorCode::InsufficientPrivileges
    );
    fx.rows("USE ROLE ACCOUNTADMIN");
    fx.rows("GRANT INSERT, DELETE ON TABLE orders TO ROLE analyst");
    fx.rows("USE ROLE analyst");
    let req = fx.request("insert into orders (id, region) select id, region from orders");
    assert_eq!(
        req.sql,
        r#"INSERT INTO "SALES"."RAW"."ORDERS" ("ID", "REGION") SELECT "ID", "REGION" FROM "SALES"."RAW"."ORDERS""#
    );
    assert_eq!(req.bindings.len(), 1);
    fx.request("DELETE FROM orders WHERE id = 1");
    // UPDATE の権限はない。
    assert_eq!(
        fx.err("UPDATE orders SET region = 'x'"),
        ErrorCode::InsufficientPrivileges
    );
    // ウェアハウスがなければ実行しない。
    fx.session.warehouse = None;
    assert_eq!(fx.err("SELECT 1"), ErrorCode::NoCurrentWarehouse);
}

#[test]
fn identifiers_are_normalized() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows(r#"CREATE TABLE "Mixed" ("lower" INT, upper_col INT)"#);
    let req = fx.request(
        r#"WITH x AS (SELECT "lower" AS l, upper_col FROM "Mixed") SELECT X.L, x.upper_col u FROM x JOIN orders USING (id) ORDER BY l"#,
    );
    assert_eq!(
        req.sql,
        r#"WITH "X" AS (SELECT "lower" AS "L", "UPPER_COL" FROM "SALES"."RAW"."Mixed") SELECT "X"."L", "X"."UPPER_COL" AS "U" FROM "X" JOIN "SALES"."RAW"."ORDERS" USING("ID") ORDER BY "L""#
    );
    assert_eq!(req.bindings.len(), 2);
    assert_eq!(req.bindings[0].name, "SALES.RAW.Mixed");
    // 見つからない名前（引用符付きは大文字・小文字を区別する）。
    assert_eq!(
        fx.err(r#"SELECT * FROM "orders""#),
        ErrorCode::ObjectNotFound
    );
    let req = fx.request(r#"UPDATE orders SET "REGION" = upper(region) WHERE id = 1"#);
    assert_eq!(
        req.sql,
        r#"UPDATE "SALES"."RAW"."ORDERS" SET "REGION" = upper("REGION") WHERE "ID" = 1"#
    );
}

#[test]
fn show_and_describe() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE TABLE customers (id NUMBER)");
    let w = fx.rows("SHOW WAREHOUSES");
    assert_eq!(texts(&w, "name"), ["WH"]);
    assert_eq!(texts(&w, "size"), ["XSMALL"]);
    assert_eq!(texts(&w, "is_current"), ["Y"]);
    assert_eq!(texts(&fx.rows("SHOW DATABASES"), "name"), ["SALES"]);
    let s = fx.rows("SHOW SCHEMAS");
    assert!(texts(&s, "name").contains(&"RAW".to_string()));
    let t = fx.rows("SHOW TABLES");
    assert_eq!(texts(&t, "name"), ["CUSTOMERS", "ORDERS"]);
    assert_eq!(texts(&t, "schema_name"), ["RAW", "RAW"]);
    assert_eq!(
        texts(&fx.rows("SHOW TABLES LIKE 'ord%'"), "name"),
        ["ORDERS"]
    );
    assert_eq!(
        texts(&fx.rows("SHOW TABLES IN SCHEMA sales.raw"), "name"),
        ["CUSTOMERS", "ORDERS"]
    );
    let d = fx.rows("DESCRIBE TABLE orders");
    assert_eq!(texts(&d, "name"), ["ID", "REGION", "EMAIL", "AMOUNT"]);
    assert_eq!(
        texts(&d, "type"),
        ["NUMBER", "VARCHAR", "VARCHAR", "NUMBER(10,2)"]
    );
    assert_eq!(texts(&d, "null?"), ["N", "Y", "Y", "Y"]);
    let c = fx.rows("SHOW COLUMNS IN TABLE orders");
    assert_eq!(
        texts(&c, "column_name"),
        ["ID", "REGION", "EMAIL", "AMOUNT"]
    );
    // 分析者には、権限のあるものだけが見える。
    fx.rows("USE ROLE analyst");
    assert_eq!(texts(&fx.rows("SHOW TABLES"), "name"), Vec::<String>::new());
    assert_eq!(fx.err("DESCRIBE TABLE orders"), ErrorCode::ObjectNotFound);
    assert_eq!(texts(&fx.rows("SHOW WAREHOUSES"), "name"), ["WH"]);
}

#[test]
fn policies_are_bound_for_the_engine() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE region_map (role_name VARCHAR, region VARCHAR);
         CREATE MASKING POLICY mask_email AS (val VARCHAR) RETURNS VARCHAR ->
           CASE WHEN CURRENT_ROLE() IN ('ACCOUNTADMIN') THEN val ELSE '***' END;
         CREATE ROW ACCESS POLICY by_region AS (r VARCHAR) RETURNS BOOLEAN ->
           EXISTS (SELECT 1 FROM region_map m WHERE m.role_name = CURRENT_ROLE() AND m.region = r);
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY mask_email;
         ALTER TABLE orders ADD ROW ACCESS POLICY by_region ON (region);
         GRANT SELECT ON TABLE orders TO ROLE analyst",
    );
    let p = fx.rows("SHOW MASKING POLICIES");
    assert_eq!(texts(&p, "name"), ["MASK_EMAIL"]);
    let d = fx.rows("DESCRIBE MASKING POLICY mask_email");
    assert_eq!(texts(&d, "signature"), ["(VAL VARCHAR)"]);
    fx.rows("USE ROLE analyst");
    let req = fx.request("SELECT email FROM orders");
    let b = &req.bindings[0];
    let pol = b.policies.as_ref().expect("policies");
    let mask = &pol.masks[0];
    assert_eq!(mask.column, "EMAIL");
    assert_eq!(mask.args[0].name, "VAL");
    assert_eq!(mask.args[0].column, "EMAIL");
    assert_eq!(
        mask.body,
        r#"CASE WHEN CURRENT_ROLE() IN ('ACCOUNTADMIN') THEN "VAL" ELSE '***' END"#
    );
    assert!(!mask.visible);
    let ra = pol.row_access.as_ref().expect("row access");
    assert_eq!(ra.args[0].name, "R");
    assert_eq!(ra.args[0].column, "REGION");
    assert_eq!(
        ra.body,
        r#"EXISTS (SELECT 1 FROM "SALES"."RAW"."REGION_MAP" "M" WHERE "M"."ROLE_NAME" = CURRENT_ROLE() AND "M"."REGION" = "R")"#
    );
    // マッピングテーブルはポリシーの所有ロールの権限で解決する（分析者には権限がない）。
    assert_eq!(pol.mapping.len(), 1);
    assert_eq!(pol.mapping[0].name, "SALES.RAW.REGION_MAP");
    // 分析者は本体を見られない。
    assert_eq!(
        fx.rows("SHOW MASKING POLICIES").rows.len(),
        0,
        "the analyst has no privilege on the policy"
    );
}

#[test]
fn views_are_bound_with_the_owner_rights() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE VIEW east AS SELECT id, region FROM orders WHERE region = 'east';
         CREATE SECURE VIEW east_ids (ident) AS SELECT id FROM east;
         GRANT SELECT ON VIEW east_ids TO ROLE analyst",
    );
    let v = fx.rows("SHOW VIEWS");
    assert_eq!(texts(&v, "name"), ["EAST", "EAST_IDS"]);
    let cols = fx.rows("DESCRIBE VIEW east_ids");
    assert_eq!(texts(&cols, "name"), ["IDENT"]);
    assert_eq!(texts(&cols, "type"), ["NUMBER"]);
    fx.rows("USE ROLE analyst");
    // 分析者はテーブルにも内側のビューにも権限がないが、ビューの所有者の権限で読める。
    let req = fx.request("SELECT ident FROM east_ids");
    let proof = &req.profile_owners["view:SALES.RAW.EAST_IDS"];
    assert_eq!(proof.len(), 1);
    assert_eq!(proof[0].len(), 64);
    assert!(proof[0].ends_with(&format!("{:032x}", 1)));
    assert_eq!(req.sql, r#"SELECT "IDENT" FROM "SALES"."RAW"."EAST_IDS""#);
    assert!(req.bindings.is_empty());
    let outer = &req.views[0];
    assert_eq!(outer.name, "SALES.RAW.EAST_IDS");
    assert!(outer.secure);
    assert!(!outer.visible);
    assert_eq!(
        outer.sql,
        r#"SELECT "ID" AS "IDENT" FROM (SELECT "ID" FROM "SALES"."RAW"."EAST") AS "__SHIROKUMA_VIEW""#
    );
    let inner = &outer.views[0];
    assert_eq!(
        inner.sql,
        r#"SELECT "ID", "REGION" FROM "SALES"."RAW"."ORDERS" WHERE "REGION" = 'east'"#
    );
    assert_eq!(inner.bindings[0].name, "SALES.RAW.ORDERS");
    assert_eq!(fx.err("SELECT * FROM east"), ErrorCode::ObjectNotFound);
    // Secure Viewの定義は所有者だけ。
    let v = fx.rows("SHOW VIEWS");
    assert_eq!(v.column("text").unwrap(), vec![&Value::Null]);
    // ビューへの書き込みは拒否する。
    fx.rows("USE ROLE ACCOUNTADMIN");
    assert_eq!(fx.err("DELETE FROM east"), ErrorCode::FeatureNotSupported);
    let write = fx.request("INSERT INTO orders (id) SELECT ident FROM east_ids");
    assert!(write.profile_owners.is_empty());
    // 作成時に参照先を検査する。
    assert_eq!(
        fx.err("CREATE VIEW broken AS SELECT * FROM nothing"),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn other_statements() {
    let mut fx = Fx::new();
    fx.setup();
    assert_eq!(fx.err("BEGIN"), ErrorCode::FeatureNotSupported);
    assert_eq!(
        texts(&fx.rows("COMMIT"), "status"),
        ["Statement executed successfully."]
    );
    let req = fx.request("TRUNCATE TABLE orders");
    assert_eq!(req.sql, r#"TRUNCATE TABLE "SALES"."RAW"."ORDERS""#);
    assert_eq!(
        texts(&fx.rows("TRUNCATE TABLE IF EXISTS nothing"), "status"),
        ["NOTHING does not exist, statement succeeded."]
    );
    assert_eq!(
        texts(
            &fx.rows("CREATE TABLE IF NOT EXISTS orders (x INT)"),
            "status"
        ),
        ["ORDERS already exists, statement succeeded."]
    );
    assert_eq!(
        fx.err("CREATE TABLE orders (x INT)"),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        fx.err("CREATE TABLE t2 (x INT, X INT)"),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        fx.err("CREATE TABLE t3 (x INT DEFAULT 1)"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        fx.err("GRANT FLY ON TABLE orders TO ROLE analyst"),
        ErrorCode::InvalidPrivilege
    );
    assert_eq!(
        texts(&fx.rows("DROP TABLE orders"), "status"),
        ["ORDERS successfully dropped."]
    );
    assert_eq!(fx.err("SELECT * FROM orders"), ErrorCode::ObjectNotFound);
    assert_eq!(
        texts(&fx.rows("DROP TABLE IF EXISTS orders"), "status"),
        ["Drop statement executed successfully (ORDERS already dropped)."]
    );
    fx.rows("USE ROLE analyst");
    assert_eq!(
        fx.err("CREATE DATABASE nope"),
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(fx.err("USE ROLE nobody"), ErrorCode::ObjectNotFound);
}

#[test]
fn cyclic_policy_mappings_are_rejected() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE a (k VARCHAR);
         CREATE TABLE b (k VARCHAR);
         CREATE ROW ACCESS POLICY pa AS (v VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM b WHERE b.k = v);
         CREATE ROW ACCESS POLICY pb AS (v VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM a WHERE a.k = v);
         ALTER TABLE a ADD ROW ACCESS POLICY pa ON (k)",
    );
    // 循環する割り当てはコアが拒否する（束縛と能力の分類にも深さの上限がある）。
    assert_eq!(
        fx.err("ALTER TABLE b ADD ROW ACCESS POLICY pb ON (k)"),
        ErrorCode::InvalidState
    );
    let req = fx.request("SELECT * FROM a");
    let pol = req.bindings[0].policies.as_ref().unwrap();
    assert_eq!(pol.mapping[0].name, "SALES.RAW.B");
    assert!(pol.mapping[0].policies.is_none());
}

#[test]
fn review_fixes_for_views_ctes_and_masking() {
    let mut fx = Fx::new();
    fx.setup();
    // 宣言した列の名前を、実行する定義の出力の名前にする。
    fx.rows("CREATE VIEW renamed (ident, area) AS SELECT id, region FROM orders");
    let req = fx.request("SELECT ident, area FROM renamed");
    assert_eq!(
        req.views[0].sql,
        r#"SELECT "ID" AS "IDENT", "REGION" AS "AREA" FROM (SELECT "ID", "REGION" FROM "SALES"."RAW"."ORDERS") AS "__SHIROKUMA_VIEW""#
    );
    // 列の名前の宣言は、`*` の定義にも使える。
    fx.rows("CREATE VIEW starred (a, b, c, d) AS SELECT * FROM orders");
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW starred"), "name"),
        ["A", "B", "C", "D"]
    );
    assert_eq!(
        fx.err("CREATE VIEW short (a) AS SELECT id, region FROM orders"),
        ErrorCode::SyntaxError
    );
    // 入れ子のクエリのCTEは、そのクエリの外では見えない。
    let req = fx.request(
        "SELECT * FROM (WITH orders AS (SELECT 1 AS id) SELECT * FROM orders) AS x CROSS JOIN orders",
    );
    assert_eq!(
        req.sql,
        r#"SELECT * FROM (WITH "ORDERS" AS (SELECT 1 AS "ID") SELECT * FROM "ORDERS") AS "X" CROSS JOIN "SALES"."RAW"."ORDERS""#
    );
    assert_eq!(req.bindings.len(), 1);
    // `USING` の先頭はマスクする列。コアに渡す列は1回だけ含む。
    fx.all(
        "CREATE MASKING POLICY by_region AS (val VARCHAR, r VARCHAR) RETURNS VARCHAR -> CASE WHEN r = 'east' THEN val ELSE '***' END;
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY by_region USING (email, region)",
    );
    let req = fx.request("SELECT email FROM orders");
    let mask = &req.bindings[0].policies.as_ref().unwrap().masks[0];
    let args: Vec<_> = mask
        .args
        .iter()
        .map(|a| (a.name.as_str(), a.column.as_str()))
        .collect();
    assert_eq!(args, [("VAL", "EMAIL"), ("R", "REGION")]);
    fx.rows("ALTER TABLE orders MODIFY COLUMN email UNSET MASKING POLICY");
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY by_region USING (region, email)"),
        ErrorCode::InvalidParameterValue
    );
}

#[test]
fn like_patterns_and_view_metadata() {
    use shirokuma_sql::control::like;
    assert!(like("ord%", "ORDERS"));
    assert!(like("o_d%s", "orders"));
    assert!(!like("ord_", "ORDERS"));
    assert!(like("100\\%", "100%"));
    assert!(!like("100\\%", "1000"));
    assert!(like("%", ""));
    // `%` が多くても指数的にならない。
    let pattern = format!("{}X", "%".repeat(30));
    let start = std::time::Instant::now();
    assert!(!like(&pattern, &"a".repeat(30)));
    assert!(start.elapsed() < std::time::Duration::from_secs(1));

    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE a (id NUMBER);
         CREATE TABLE b (region VARCHAR);
         CREATE VIEW only_a AS SELECT a.* FROM a CROSS JOIN b;
         CREATE VIEW aliased AS SELECT y.* FROM a AS x CROSS JOIN b AS y;
         CREATE VIEW both_tables AS SELECT * FROM a CROSS JOIN b",
    );
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW only_a"), "name"), ["ID"]);
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW aliased"), "name"), ["REGION"]);
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW both_tables"), "name"),
        ["ID", "REGION"]
    );
    fx.rows("CREATE ROW ACCESS POLICY rp AS (r VARCHAR) RETURNS BOOLEAN -> TRUE");
    assert_ne!(
        fx.try_run("ALTER VIEW only_a ADD ROW ACCESS POLICY rp ON (region)")
            .err()
            .map(|e| e.code),
        None
    );

    // CTEが同じ名前のビューを隠す場合は、ビューを展開しない。
    fx.rows("CREATE VIEW v AS WITH v AS (SELECT 1 AS id) SELECT id FROM v");
    let a = parse("SELECT * FROM v").unwrap();
    let defs = shirokuma_sql::definitions::CatalogDefinitions {
        catalog: &fx.cat,
        invoker: None,
    };
    let scope = shirokuma_sql::classify::NameScope {
        database: Some("SALES".into()),
        schema: Some("RAW".into()),
    };
    assert_eq!(
        a.capabilities(&defs, &scope).unwrap(),
        shirokuma_contracts::capability::Capabilities::READ
    );
    fx.request("SELECT * FROM v");
}

#[test]
fn wildcard_options_and_union_views() {
    let mut fx = Fx::new();
    fx.setup();
    let req = fx.request("SELECT * EXCLUDE email FROM orders");
    assert_eq!(
        req.sql,
        r#"SELECT * EXCLUDE "EMAIL" FROM "SALES"."RAW"."ORDERS""#
    );
    let req =
        fx.request(r#"SELECT o.* EXCLUDE (email, "amount") RENAME (id AS ident) FROM orders o"#);
    assert_eq!(
        req.sql,
        r#"SELECT "O".* EXCLUDE ("EMAIL", "amount") RENAME ("ID" AS "IDENT") FROM "SALES"."RAW"."ORDERS" "O""#
    );
    fx.rows("CREATE VIEW u AS SELECT 1 AS id UNION ALL SELECT id FROM orders");
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW u"), "name"), ["ID"]);
    fx.rows("CREATE ROW ACCESS POLICY rp AS (r NUMBER) RETURNS BOOLEAN -> TRUE");
    fx.rows("ALTER VIEW u ADD ROW ACCESS POLICY rp ON (id)");
}

#[test]
fn view_columns_follow_the_definition() {
    let mut fx = Fx::new();
    fx.setup();
    // 宣言した列の名前は外側で付け、定義の中の別名への参照を壊さない。
    fx.rows("CREATE VIEW sorted (renamed) AS SELECT id AS original FROM orders ORDER BY original");
    let req = fx.request("SELECT renamed FROM sorted");
    assert_eq!(
        req.views[0].sql,
        r#"SELECT "ORIGINAL" AS "RENAMED" FROM (SELECT "ID" AS "ORIGINAL" FROM "SALES"."RAW"."ORDERS" ORDER BY "ORIGINAL") AS "__SHIROKUMA_VIEW""#
    );
    // ワイルドカードの修飾を列に反映する。
    fx.rows(
        "CREATE VIEW renamed_star AS SELECT * EXCLUDE amount RENAME (email AS mail) FROM orders",
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW renamed_star"), "name"),
        ["ID", "REGION", "MAIL"]
    );
    fx.rows("CREATE ROW ACCESS POLICY rp AS (r VARCHAR) RETURNS BOOLEAN -> TRUE");
    fx.rows("ALTER VIEW renamed_star ADD ROW ACCESS POLICY rp ON (mail)");
    // 派生表とCTEの列もたどる。
    fx.rows("CREATE VIEW derived AS SELECT * FROM (SELECT 1 AS id) AS x");
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW derived"), "name"), ["ID"]);
    fx.rows("CREATE VIEW with_cte AS WITH c (k) AS (SELECT region FROM orders) SELECT c.* FROM c");
    let d = fx.rows("DESCRIBE VIEW with_cte");
    assert_eq!(texts(&d, "name"), ["K"]);
    assert_eq!(texts(&d, "type"), ["VARCHAR"]);
    // 名前のない式には、式の文字列を大文字にした名前を付ける。
    fx.rows("CREATE VIEW counted AS SELECT count(*) FROM orders");
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW counted"), "name"),
        ["COUNT(*)"]
    );
    // 決められない列は公開しない。
    assert_eq!(
        fx.err("CREATE VIEW flat AS SELECT * FROM TABLE(FLATTEN(input => 1))"),
        ErrorCode::FeatureNotSupported
    );
}

#[test]
fn ctes_are_visible_in_declaration_order_and_using_joins() {
    let mut fx = Fx::new();
    fx.setup();
    // 先に宣言したCTEの本体からは、後のCTEは見えない（`orders` はテーブル）。
    let req = fx.request(
        "WITH x AS (SELECT id FROM orders), orders AS (SELECT 2 AS id) SELECT * FROM x JOIN orders USING (id)",
    );
    assert_eq!(
        req.sql,
        r#"WITH "X" AS (SELECT "ID" FROM "SALES"."RAW"."ORDERS"), "ORDERS" AS (SELECT 2 AS "ID") SELECT * FROM "X" JOIN "ORDERS" USING("ID")"#
    );
    assert_eq!(req.bindings.len(), 1);
    // 再帰のCTEでは自分の名前が見える。
    let req = fx.request(
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
    );
    assert!(req.bindings.is_empty());
    fx.rows("CREATE VIEW cte_order AS WITH x AS (SELECT id FROM orders), orders AS (SELECT 2 AS id) SELECT * FROM x");
    let req = fx.request("SELECT * FROM cte_order");
    assert_eq!(req.views[0].bindings.len(), 1);

    // `USING` の共通の列は1回だけ数える。
    fx.all(
        "CREATE TABLE ja (id NUMBER, av VARCHAR);
         CREATE TABLE jb (id NUMBER, bv VARCHAR);
         CREATE VIEW joined (id, av, bv) AS SELECT * FROM ja JOIN jb USING (id);
         CREATE VIEW natural_joined AS SELECT * FROM ja NATURAL JOIN jb;
         CREATE VIEW right_only AS SELECT jb.* FROM ja JOIN jb USING (id)",
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW joined"), "name"),
        ["ID", "AV", "BV"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW natural_joined"), "name"),
        ["ID", "AV", "BV"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW right_only"), "name"),
        ["ID", "BV"]
    );
}

#[test]
fn nested_unnamed_expressions_and_parenthesized_joins() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE VIEW nested_count (n) AS SELECT * FROM (SELECT count(*) FROM orders) AS x");
    let req = fx.request("SELECT n FROM nested_count");
    assert_eq!(
        req.views[0].sql,
        r#"SELECT "COUNT(*)" AS "N" FROM (SELECT * FROM (SELECT count(*) AS "COUNT(*)" FROM "SALES"."RAW"."ORDERS") AS "X") AS "__SHIROKUMA_VIEW""#
    );
    let req = fx.request("SELECT * FROM (orders AS a JOIN orders AS b USING (id))");
    assert_eq!(
        req.sql,
        r#"SELECT * FROM ("SALES"."RAW"."ORDERS" AS "A" JOIN "SALES"."RAW"."ORDERS" AS "B" USING("ID"))"#
    );
}

#[test]
fn force_replaces_masking_policies_and_policy_bodies_reject_views() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY m1 AS (v VARCHAR) RETURNS VARCHAR -> '1';
         CREATE MASKING POLICY m2 AS (v VARCHAR) RETURNS VARCHAR -> '2';
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m1",
    );
    let policy_of = |fx: &mut Fx| {
        let d = fx.rows("DESCRIBE TABLE orders");
        texts(&d, "policy name")[2].clone()
    };
    // `FORCE` なしでは置き換えない。
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m2"),
        ErrorCode::InvalidState
    );
    fx.rows("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m2 FORCE");
    assert_eq!(policy_of(&mut fx), "SALES.RAW.M2");
    // 置き換えに失敗しても、元の割り当ては残る（保護のない時点を作らない）。
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY nothing FORCE"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(policy_of(&mut fx), "SALES.RAW.M2");

    // ポリシーの本体はビューを参照できない（作成と本体の変更の両方）。
    fx.all(
        "CREATE TABLE mapping (r VARCHAR);
         CREATE VIEW mapping_view AS SELECT r FROM mapping;
         CREATE ROW ACCESS POLICY rp AS (x VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM mapping WHERE r = x)",
    );
    assert_eq!(
        fx.err("CREATE ROW ACCESS POLICY rv AS (x VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM mapping_view WHERE r = x)"),
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        fx.err(
            "ALTER ROW ACCESS POLICY rp SET BODY -> EXISTS (SELECT 1 FROM mapping_view WHERE r = x)"
        ),
        ErrorCode::FeatureNotSupported
    );
}

#[test]
fn policy_arity_and_binding_budget() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE ROW ACCESS POLICY two AS (a NUMBER, b VARCHAR) RETURNS BOOLEAN -> TRUE;
         CREATE MASKING POLICY m2 AS (v VARCHAR, r VARCHAR) RETURNS VARCHAR -> v",
    );
    assert_eq!(
        fx.err("ALTER TABLE orders ADD ROW ACCESS POLICY two ON (id)"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m2"),
        ErrorCode::InvalidParameterValue
    );
    fx.rows("ALTER TABLE orders ADD ROW ACCESS POLICY two ON (id, region)");
    fx.rows("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m2 USING (email, region)");
    fx.request("SELECT * FROM orders");

    // 各段の10個のビューが前の段の10個をすべて参照する層。束縛の数に上限がある。
    for j in 0..10 {
        fx.rows(&format!("CREATE VIEW l0_{j} AS SELECT id FROM orders"));
    }
    for layer in 1..6 {
        for j in 0..10 {
            let refs = (0..10)
                .map(|k| format!("SELECT id FROM l{}_{k}", layer - 1))
                .collect::<Vec<_>>()
                .join(" UNION ALL ");
            fx.rows(&format!("CREATE VIEW l{layer}_{j} AS {refs}"));
        }
    }
    let start = std::time::Instant::now();
    assert_eq!(fx.err("SELECT * FROM l5_0"), ErrorCode::FeatureNotSupported);
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    fx.request("SELECT * FROM l1_0");
}

#[test]
fn policy_args_and_view_column_budget() {
    let mut fx = Fx::new();
    fx.setup();
    // 引数名が対象の列と同じなら割り当てない。
    fx.all(
        "CREATE ROW ACCESS POLICY same AS (id NUMBER) RETURNS BOOLEAN -> id > 0;
         CREATE MASKING POLICY msame AS (email VARCHAR) RETURNS VARCHAR -> email",
    );
    assert_eq!(
        fx.err("ALTER TABLE orders ADD ROW ACCESS POLICY same ON (id)"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY msame"),
        ErrorCode::InvalidParameterValue
    );
    // アカウントの APPLY だけでポリシーを名指しできる場合も、引数の検査で止めない。
    fx.all(
        "CREATE ROW ACCESS POLICY ok_rap AS (r VARCHAR) RETURNS BOOLEAN -> TRUE;
         CREATE ROLE owner_role;
         GRANT ROLE owner_role TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE owner_role;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE owner_role;
         GRANT APPLY ROW ACCESS POLICY ON ACCOUNT TO ROLE owner_role;
         GRANT OWNERSHIP ON TABLE orders TO ROLE owner_role COPY CURRENT GRANTS;
         USE ROLE owner_role;
         ALTER TABLE orders ADD ROW ACCESS POLICY ok_rap ON (region);
         USE ROLE ACCOUNTADMIN",
    );
    // 自己結合を重ねて列が倍々に増える定義は、上限で止める。
    let mut sql = String::from("CREATE VIEW blowup AS WITH x0 AS (SELECT 1 AS id)");
    for i in 1..=30 {
        sql.push_str(&format!(
            ", x{i} AS (SELECT a.*, b.* FROM x{p} a CROSS JOIN x{p} b)",
            p = i - 1
        ));
    }
    sql.push_str(" SELECT * FROM x30");
    let start = std::time::Instant::now();
    assert_eq!(fx.err(&sql), ErrorCode::FeatureNotSupported);
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn duplicate_policy_args_semi_joins_and_secure_view_errors() {
    let mut fx = Fx::new();
    fx.setup();
    assert_eq!(
        fx.err("CREATE ROW ACCESS POLICY dup AS (v NUMBER, V NUMBER) RETURNS BOOLEAN -> v > 0"),
        ErrorCode::SyntaxError
    );
    // 半結合・反結合の `*` は片側の列だけ。
    fx.all(
        "CREATE TABLE sa (id NUMBER);
         CREATE TABLE sb (other_id NUMBER);
         CREATE VIEW semi (id) AS SELECT * FROM sa LEFT SEMI JOIN sb ON sa.id = sb.other_id;
         CREATE VIEW anti AS SELECT * FROM sa LEFT ANTI JOIN sb ON sa.id = sb.other_id;
         CREATE VIEW rsemi AS SELECT * FROM sa RIGHT SEMI JOIN sb ON sa.id = sb.other_id",
    );
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW semi"), "name"), ["ID"]);
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW anti"), "name"), ["ID"]);
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW rsemi"), "name"), ["OTHER_ID"]);

    // Secure Viewの所有者が参照先の権限を失っても、読む人に参照先の名前を見せない。
    fx.all(
        "CREATE ROLE view_owner;
         GRANT ROLE view_owner TO ROLE ACCOUNTADMIN;
         GRANT USAGE ON DATABASE sales TO ROLE view_owner;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE view_owner;
         GRANT CREATE VIEW ON SCHEMA sales.raw TO ROLE view_owner;
         CREATE TABLE hidden_source (k NUMBER);
         GRANT SELECT ON TABLE hidden_source TO ROLE view_owner;
         USE ROLE view_owner;
         CREATE SECURE VIEW sv AS SELECT k FROM hidden_source;
         GRANT SELECT ON VIEW sv TO ROLE analyst;
         USE ROLE ACCOUNTADMIN;
         REVOKE SELECT ON TABLE hidden_source FROM ROLE view_owner;
         USE ROLE analyst",
    );
    let e = match fx.try_run("SELECT * FROM sv") {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    };
    assert!(!e.message.contains("HIDDEN_SOURCE"), "{}", e.message);
    assert_eq!(e.message, shirokuma_sql::bind::REDACTED_ERROR);
}

#[test]
fn using_columns_of_semi_and_anti_joins_are_normalized() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all("CREATE TABLE ua (id NUMBER); CREATE TABLE ub (id NUMBER)");
    for (sql, op) in [
        (
            "SELECT * FROM ua LEFT SEMI JOIN ub USING (id)",
            "LEFT SEMI JOIN",
        ),
        (
            "SELECT * FROM ua LEFT ANTI JOIN ub USING (id)",
            "LEFT ANTI JOIN",
        ),
        (
            "SELECT * FROM ua RIGHT SEMI JOIN ub USING (id)",
            "RIGHT SEMI JOIN",
        ),
    ] {
        let req = fx.request(sql);
        assert_eq!(
            req.sql,
            format!(r#"SELECT * FROM "SALES"."RAW"."UA" {op} "SALES"."RAW"."UB" USING("ID")"#),
            "{sql}"
        );
    }
}

#[test]
fn inaccessible_policies_and_secure_views_do_not_leak() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE ROW ACCESS POLICY private_rap AS (a NUMBER, b NUMBER) RETURNS BOOLEAN -> TRUE;
         CREATE TABLE analyst_table (k NUMBER);
         GRANT OWNERSHIP ON TABLE analyst_table TO ROLE analyst;
         CREATE SECURE VIEW formula AS SELECT secret_formula(1) AS n;
         GRANT SELECT ON VIEW formula TO ROLE analyst;
         USE ROLE analyst",
    );
    // 見えないポリシーは、引数の数が違っても「見つからない」と同じに扱う。
    let code = fx.err("ALTER TABLE analyst_table ADD ROW ACCESS POLICY private_rap ON (k)");
    assert_ne!(code, ErrorCode::InvalidParameterValue);
    // Secure Viewの内側の分類のエラーは、所有者でなければ中身を伏せる。
    let roles = fx.cat.role_set(&fx.cat.principal(&fx.session)).unwrap();
    let defs = shirokuma_sql::definitions::CatalogDefinitions {
        catalog: &fx.cat,
        invoker: Some(roles.all()),
    };
    let scope = shirokuma_sql::classify::NameScope {
        database: Some("SALES".into()),
        schema: Some("RAW".into()),
    };
    let e = parse("SELECT * FROM formula")
        .unwrap()
        .capabilities(&defs, &scope)
        .unwrap_err();
    assert_eq!(e.message, shirokuma_sql::bind::REDACTED_ERROR);
    // 所有者には中身を見せる。
    fx.rows("USE ROLE ACCOUNTADMIN");
    let roles = fx.cat.role_set(&fx.cat.principal(&fx.session)).unwrap();
    let defs = shirokuma_sql::definitions::CatalogDefinitions {
        catalog: &fx.cat,
        invoker: Some(roles.all()),
    };
    let e = parse("SELECT * FROM formula")
        .unwrap()
        .capabilities(&defs, &scope)
        .unwrap_err();
    assert!(e.message.contains("SECRET_FORMULA"), "{}", e.message);
}

#[test]
fn windows_context_functions_shared_mappings_and_view_column_names() {
    let mut fx = Fx::new();
    fx.setup();
    assert_eq!(
        fx.err("CREATE VIEW dupcols (x, X) AS SELECT 1 AS a, 2 AS b"),
        ErrorCode::SyntaxError
    );
    // 名前付きの窓（`WINDOW` 句）は、固定したsqlparserのSnowflakeの方言ではパースできない
    // （Snowflakeにもない）。束縛は名前を正規化するが、ここまで届かない。
    assert_eq!(
        fx.err("SELECT SUM(id) OVER w FROM orders WINDOW W AS (PARTITION BY region)"),
        ErrorCode::SyntaxError
    );
    let req = fx.request("SELECT CURRENT_DATABASE(), CURRENT_SCHEMA(), current_warehouse() AS w");
    assert_eq!(req.sql, r#"SELECT 'SALES', 'RAW', 'WH' AS "W""#);
    // 2つのポリシーが同じマッピングテーブルを参照しても、束縛は1つ。
    fx.all(
        "CREATE TABLE region_map (role_name VARCHAR, region VARCHAR);
         CREATE ROW ACCESS POLICY rap AS (r VARCHAR) RETURNS BOOLEAN -> EXISTS (SELECT 1 FROM region_map m WHERE m.region = r);
         CREATE MASKING POLICY mp AS (v VARCHAR) RETURNS VARCHAR -> CASE WHEN EXISTS (SELECT 1 FROM region_map) THEN v ELSE '***' END;
         ALTER TABLE orders ADD ROW ACCESS POLICY rap ON (region);
         ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY mp",
    );
    let req = fx.request("SELECT email FROM orders");
    let pol = req.bindings[0].policies.as_ref().unwrap();
    assert_eq!(pol.mapping.len(), 1);
}

#[test]
fn renames_qualified_wildcards_and_semi_joins_per_from_item() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE rt (a NUMBER, b NUMBER);
         CREATE VIEW renamed_chain AS SELECT * RENAME (a AS b, b AS c) FROM rt;
         CREATE SCHEMA sales.other;
         USE SCHEMA sales.raw;
         CREATE TABLE sales.other.rt (region VARCHAR);
         CREATE VIEW only_raw AS SELECT raw.rt.* FROM raw.rt CROSS JOIN other.rt;
         CREATE TABLE c (cid NUMBER);
         CREATE TABLE a (aid NUMBER);
         CREATE TABLE b (bid NUMBER);
         CREATE VIEW comma_semi (cid, bid) AS SELECT * FROM c, a RIGHT SEMI JOIN b ON a.aid = b.bid",
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW renamed_chain"), "name"),
        ["B", "C"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW only_raw"), "name"),
        ["A", "B"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW comma_semi"), "name"),
        ["CID", "BID"]
    );
}

#[test]
fn invisible_views_do_not_leak_through_classification() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE VIEW plain_secret AS SELECT secret_formula(1) AS n;
         USE ROLE analyst",
    );
    let roles = fx.cat.role_set(&fx.cat.principal(&fx.session)).unwrap();
    let defs = shirokuma_sql::definitions::CatalogDefinitions {
        catalog: &fx.cat,
        invoker: Some(roles.all()),
    };
    let scope = shirokuma_sql::classify::NameScope {
        database: Some("SALES".into()),
        schema: Some("RAW".into()),
    };
    let e = parse("SELECT * FROM plain_secret")
        .unwrap()
        .capabilities(&defs, &scope)
        .unwrap_err();
    assert_eq!(e.message, shirokuma_sql::bind::REDACTED_ERROR);
}

#[test]
fn union_by_name_and_inferred_duplicate_columns() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE VIEW by_name (a, b) AS SELECT 1 AS a UNION ALL BY NAME SELECT 2 AS b");
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW by_name"), "name"), ["A", "B"]);
    fx.rows("CREATE VIEW by_name2 AS SELECT 1 AS a UNION BY NAME SELECT 2 AS b, 3 AS a");
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW by_name2"), "name"),
        ["A", "B"]
    );
    assert_eq!(
        fx.err("CREATE VIEW dup_inferred AS SELECT 1 AS x, 2 AS X"),
        ErrorCode::SyntaxError
    );
    fx.all("CREATE TABLE ja (id NUMBER); CREATE TABLE jb (id NUMBER)");
    assert_eq!(
        fx.err("CREATE VIEW dup_star AS SELECT * FROM ja JOIN jb ON ja.id = jb.id"),
        ErrorCode::SyntaxError
    );
    fx.rows("CREATE VIEW ok_star AS SELECT * FROM ja JOIN jb USING (id)");
}

#[test]
fn policy_argument_types_must_match_the_columns() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY num_mask AS (val NUMBER) RETURNS NUMBER -> val + 1;
         CREATE MASKING POLICY text_to_num AS (val VARCHAR) RETURNS NUMBER -> 0;
         CREATE MASKING POLICY text_mask AS (val STRING, r VARCHAR(10)) RETURNS VARCHAR -> val;
         CREATE ROW ACCESS POLICY bool_rap AS (b BOOLEAN) RETURNS BOOLEAN -> b",
    );
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY num_mask"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY text_to_num"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE orders ADD ROW ACCESS POLICY bool_rap ON (region)"),
        ErrorCode::InvalidParameterValue
    );
    // 系統が同じ型（STRING と VARCHAR、NUMBER と NUMBER(10,2)）は合う。
    fx.rows(
        "ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY text_mask USING (email, region)",
    );
    fx.rows("ALTER TABLE orders MODIFY COLUMN amount SET MASKING POLICY num_mask");
}

#[test]
fn projection_types_use_the_full_qualifier() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE SCHEMA sales.s1;
         CREATE SCHEMA sales.s2;
         USE SCHEMA sales.raw;
         CREATE TABLE sales.s1.t (id NUMBER);
         CREATE TABLE sales.s2.t (id VARCHAR);
         CREATE VIEW typed_s2 AS SELECT s2.t.id FROM s1.t CROSS JOIN s2.t;
         CREATE VIEW typed_s1 AS SELECT sales.s1.t.id FROM s1.t CROSS JOIN s2.t",
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW typed_s2"), "type"),
        ["VARCHAR"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW typed_s1"), "type"),
        ["NUMBER"]
    );
}

#[test]
fn recursive_view_replacements_and_set_operation_widths() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE VIEW v AS SELECT 1 AS id;
         CREATE VIEW w AS SELECT * FROM v",
    );
    assert_eq!(
        fx.err("CREATE OR REPLACE VIEW v AS SELECT * FROM v"),
        ErrorCode::SyntaxError
    );
    assert_eq!(
        fx.err("CREATE OR REPLACE VIEW v AS SELECT * FROM w"),
        ErrorCode::SyntaxError
    );
    // 元のビューは残る。
    fx.request("SELECT * FROM w");
    fx.rows("CREATE OR REPLACE VIEW v AS SELECT 2 AS id");
    assert_eq!(
        fx.err("CREATE VIEW bad_union (a) AS SELECT 1 AS a UNION ALL SELECT 2 AS b, 3 AS c"),
        ErrorCode::SyntaxError
    );
    fx.rows("CREATE VIEW ok_union AS SELECT 1 AS a UNION ALL SELECT 2 AS b");
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW ok_union"), "name"), ["A"]);
}

#[test]
fn cycles_through_replaced_views_are_detected() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE VIEW v AS SELECT 1 AS id;
         CREATE VIEW w AS SELECT * FROM v;
         CREATE OR REPLACE VIEW v AS SELECT 2 AS id",
    );
    assert_eq!(
        fx.err("CREATE OR REPLACE VIEW v AS SELECT * FROM w"),
        ErrorCode::SyntaxError
    );
    fx.request("SELECT * FROM w");
}

#[test]
fn set_operation_types_and_role_switch_after_revoke() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE nt (id NUMBER);
         CREATE TABLE tt (id VARCHAR);
         CREATE VIEW mixed AS SELECT id FROM nt UNION ALL SELECT id FROM tt;
         CREATE VIEW same AS SELECT id FROM nt UNION ALL SELECT id FROM nt;
         CREATE VIEW mixed_by_name AS SELECT id FROM nt UNION ALL BY NAME SELECT id FROM tt",
    );
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW mixed"), "type"), ["UNKNOWN"]);
    assert_eq!(texts(&fx.rows("DESCRIBE VIEW same"), "type"), ["NUMBER"]);
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW mixed_by_name"), "type"),
        ["UNKNOWN"]
    );

    // 主ロールが取り消されても、別のロールへ切り替えられる。
    fx.rows("USE ROLE analyst");
    fx.cat
        .revoke_role(
            &shirokuma_core::catalog::Principal::role(ObjectId(2)),
            &Ident::unquoted("ANALYST").unwrap(),
            &shirokuma_core::catalog::GranteeName::User(Ident::unquoted("ADMIN").unwrap()),
        )
        .unwrap();
    assert!(fx.cat.role_set(&fx.cat.principal(&fx.session)).is_err());
    fx.rows("USE ROLE PUBLIC");
    assert!(fx.cat.role_set(&fx.cat.principal(&fx.session)).is_ok());
}

#[test]
fn unresolved_view_columns_are_rejected() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE VIEW good AS SELECT id FROM orders");
    assert_eq!(
        fx.err("CREATE OR REPLACE VIEW good AS SELECT missing_column FROM orders"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("CREATE VIEW bad2 AS SELECT o.missing FROM orders o"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("CREATE VIEW bad3 AS SELECT nothing"),
        ErrorCode::ObjectNotFound
    );
    // 元のビューは残る。
    fx.request("SELECT id FROM good");
}

impl Fx {
    /// 利用者を作る（`CREATE USER` は段階1Aの後の計画。コアで直接作る）。
    fn add_user(&mut self, name: &str) -> ObjectId {
        let p = self.cat.principal(&self.session);
        let id = self.ids.allocate();
        let detail = UserDetail::new(
            name,
            ExternalId::new("https://idp.example.test", name.to_lowercase()),
        );
        let new = NewObject::new(
            ObjectKind::User,
            ObjectName::simple(Ident::unquoted(name).unwrap()),
            Detail::User(detail),
        );
        self.cat
            .create(
                &p,
                NameContext::default(),
                id,
                new,
                Timestamp(1_800_000_050 * Timestamp::MICROS_PER_SECOND),
            )
            .unwrap();
        id
    }

    /// `SHOW PARAMETERS ...` の1つのパラメータの（値、場所）。
    fn param(&mut self, show: &str, key: &str) -> (String, String) {
        let r = self.rows(show);
        let keys = texts(&r, "key");
        let i = keys
            .iter()
            .position(|k| k == key)
            .unwrap_or_else(|| panic!("{show}: no {key} in {keys:?}"));
        (texts(&r, "value")[i].clone(), texts(&r, "level")[i].clone())
    }
}

fn pair(value: &str, level: &str) -> (String, String) {
    (value.to_string(), level.to_string())
}

#[test]
fn secondary_roles_are_set_by_use() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("USE SECONDARY ROLES ALL");
    assert_eq!(fx.session.secondary_roles, SecondaryRoles::All);
    fx.rows("USE SECONDARY ROLES analyst");
    let analyst = fx
        .cat
        .lookup(ObjectKind::Role, None, &Ident::unquoted("ANALYST").unwrap())
        .unwrap();
    assert_eq!(
        fx.session.secondary_roles,
        SecondaryRoles::List(vec![analyst])
    );
    // 付与されていないロール・存在しないロールは、同じエラー（存在を漏らさない）。セッションは変わらない。
    fx.rows("CREATE ROLE other");
    assert_eq!(
        fx.err("USE SECONDARY ROLES other"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("USE SECONDARY ROLES analyst, nope"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.session.secondary_roles,
        SecondaryRoles::List(vec![analyst])
    );
    fx.rows("USE SECONDARY ROLES NONE");
    assert_eq!(fx.session.secondary_roles, SecondaryRoles::None);
}

#[test]
fn session_parameters_follow_the_precedence() {
    let mut fx = Fx::new();
    fx.setup();
    let show = "SHOW PARAMETERS LIKE 'TIMEZONE'";
    assert_eq!(fx.param(show, "TIMEZONE"), pair("UTC", ""));
    fx.rows("ALTER ACCOUNT SET TIMEZONE = 'Asia/Tokyo'");
    assert_eq!(fx.param(show, "TIMEZONE"), pair("Asia/Tokyo", "ACCOUNT"));
    fx.rows("ALTER USER admin SET TIMEZONE = 'Europe/Paris'");
    assert_eq!(fx.param(show, "TIMEZONE"), pair("Europe/Paris", "USER"));
    fx.rows("ALTER SESSION SET TIMEZONE = 'America/New_York'");
    assert_eq!(
        fx.param(show, "TIMEZONE"),
        pair("America/New_York", "SESSION")
    );
    // 場所ごとの表示。
    assert_eq!(
        fx.param("SHOW PARAMETERS IN USER", "TIMEZONE"),
        pair("Europe/Paris", "USER")
    );
    assert_eq!(
        fx.param("SHOW PARAMETERS IN ACCOUNT", "TIMEZONE"),
        pair("Asia/Tokyo", "ACCOUNT")
    );
    // 外すと次の場所の値に戻る。
    fx.rows("ALTER SESSION UNSET TIMEZONE");
    assert_eq!(fx.param(show, "TIMEZONE"), pair("Europe/Paris", "USER"));
    fx.rows("ALTER USER admin UNSET TIMEZONE");
    assert_eq!(fx.param(show, "TIMEZONE"), pair("Asia/Tokyo", "ACCOUNT"));
    fx.rows("ALTER ACCOUNT UNSET TIMEZONE");
    assert_eq!(fx.param(show, "TIMEZONE"), pair("UTC", ""));

    // 値の表記と、`SHOW PARAMETERS` の列（名前の順）。
    fx.rows("ALTER SESSION SET ROWS_PER_RESULTSET = 10, QUOTED_IDENTIFIERS_IGNORE_CASE = TRUE");
    let r = fx.rows("SHOW PARAMETERS");
    let names: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["key", "value", "default", "level", "description", "type"]
    );
    let keys = texts(&r, "key");
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    assert!(!keys.contains(&"DATA_RETENTION_TIME_IN_DAYS".to_string()));
    assert_eq!(
        fx.param("SHOW PARAMETERS", "ROWS_PER_RESULTSET"),
        pair("10", "SESSION")
    );
    assert_eq!(
        fx.param("SHOW PARAMETERS", "QUOTED_IDENTIFIERS_IGNORE_CASE"),
        pair("true", "SESSION")
    );

    // 誤りは何も変えない（1つの文の中の一部だけを適用しない）。
    fx.rows("ALTER SESSION SET QUERY_TAG = 'before'");
    for sql in [
        "ALTER SESSION SET QUERY_TAG = 'after' ROWS_PER_RESULTSET = -1",
        "ALTER SESSION SET QUERY_TAG = 'after' NOPE = 1",
        "ALTER SESSION SET ROWS_PER_RESULTSET = 'ten'",
        "ALTER SESSION SET DATA_RETENTION_TIME_IN_DAYS = 1",
        "ALTER SESSION UNSET NOPE",
    ] {
        assert_eq!(fx.err(sql), ErrorCode::InvalidParameterValue, "{sql}");
    }
    assert_eq!(
        fx.param("SHOW PARAMETERS", "QUERY_TAG"),
        pair("before", "SESSION")
    );
    assert_eq!(
        fx.err("ALTER ACCOUNT SET TIMEZONE = 'Asia/Tokyo' ROWS_PER_RESULTSET = -1"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.param("SHOW PARAMETERS IN ACCOUNT", "TIMEZONE"),
        pair("UTC", "")
    );

    // ALTER ACCOUNT はACCOUNTADMINだけ。ALTER SESSION は誰でも。
    fx.rows("USE ROLE analyst");
    assert_eq!(
        fx.err("ALTER ACCOUNT SET TIMEZONE = 'UTC'"),
        ErrorCode::InsufficientPrivileges
    );
    fx.rows("ALTER SESSION SET TIMEZONE = 'UTC'");
}

#[test]
fn object_parameters_are_shown_by_scope() {
    let mut fx = Fx::new();
    fx.setup();
    assert_eq!(
        fx.param(
            "SHOW PARAMETERS IN WAREHOUSE wh",
            "STATEMENT_TIMEOUT_IN_SECONDS"
        ),
        pair("172800", "")
    );
    fx.rows("ALTER ACCOUNT SET DATA_RETENTION_TIME_IN_DAYS = 3");
    assert_eq!(
        fx.param(
            "SHOW PARAMETERS IN TABLE sales.raw.orders",
            "DATA_RETENTION_TIME_IN_DAYS"
        ),
        pair("3", "ACCOUNT")
    );
    assert_eq!(
        fx.param(
            "SHOW PARAMETERS IN DATABASE sales",
            "DATA_RETENTION_TIME_IN_DAYS"
        ),
        pair("3", "ACCOUNT")
    );
    let r = fx.rows("SHOW PARAMETERS IN SCHEMA sales.raw");
    assert!(!texts(&r, "key").contains(&"TIMEZONE".to_string()));
    // 見えないオブジェクトは、存在しない場合と同じエラー。
    assert_eq!(
        fx.err("SHOW PARAMETERS IN DATABASE nope"),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn user_defaults_are_applied_at_login() {
    let mut fx = Fx::new();
    fx.setup();
    let bob = fx.add_user("BOB");
    fx.rows("GRANT ROLE analyst TO USER bob");
    fx.rows(
        "ALTER USER bob SET DEFAULT_ROLE = analyst DEFAULT_WAREHOUSE = wh \
         DEFAULT_NAMESPACE = sales.raw DEFAULT_SECONDARY_ROLES = ()",
    );
    let s = fx.cat.open_session(bob).unwrap();
    let ctx = fx.cat.session_context(&s).unwrap();
    assert_eq!(ctx.role.as_str(), "ANALYST");
    assert_eq!(ctx.warehouse.as_ref().map(Ident::as_str), Some("WH"));
    assert_eq!(ctx.database.as_ref().map(Ident::as_str), Some("SALES"));
    assert_eq!(ctx.schema.as_ref().map(Ident::as_str), Some("RAW"));
    assert_eq!(s.secondary_roles, SecondaryRoles::None);

    // 使えない既定値は空にして、ログインは成功させる（仕様書 §5.1）。
    fx.rows(
        "ALTER USER bob SET DEFAULT_ROLE = sysadmin DEFAULT_WAREHOUSE = missing \
         DEFAULT_NAMESPACE = nope.raw",
    );
    let s = fx.cat.open_session(bob).unwrap();
    let ctx = fx.cat.session_context(&s).unwrap();
    assert_eq!(ctx.role.as_str(), "PUBLIC");
    assert_eq!(ctx.warehouse, None);
    assert_eq!(ctx.database, None);
    assert_eq!(ctx.schema, None);

    // UNSET DEFAULT_SECONDARY_ROLES は既定値（ALL）に戻す。
    fx.rows("ALTER USER bob UNSET DEFAULT_SECONDARY_ROLES, DEFAULT_ROLE");
    assert_eq!(
        fx.cat.open_session(bob).unwrap().secondary_roles,
        SecondaryRoles::All
    );

    // 本人は自分の既定値とパラメータを変えられる。他人のものは変えられない。
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("ALTER USER bob SET DEFAULT_WAREHOUSE = wh TIMEZONE = 'Asia/Tokyo'");
    assert_eq!(
        fx.param("SHOW PARAMETERS IN USER bob", "TIMEZONE"),
        pair("Asia/Tokyo", "USER")
    );
    assert_eq!(
        fx.err("ALTER USER admin SET TIMEZONE = 'UTC'"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("SHOW PARAMETERS IN USER admin"),
        ErrorCode::ObjectNotFound
    );

    // IF EXISTS は、ないユーザーへの変更を成功として扱う。
    fx.session = fx.cat.open_session(ObjectId(10)).unwrap();
    fx.rows("USE ROLE ACCOUNTADMIN");
    fx.rows("ALTER USER IF EXISTS nobody SET TIMEZONE = 'UTC'");
    assert_eq!(
        fx.err("ALTER USER nobody SET TIMEZONE = 'UTC'"),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn users_are_created_from_registrations() {
    let mut fx = Fx::new();
    fx.setup();
    let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
    let carol = ExternalId::new("https://idp.example.test", "pairwise-carol");
    let reg = match fx
        .cat
        .resolve_login(&carol, Some("Carol K"), RegistrationId(0xabc), now)
    {
        LoginOutcome::Registration(r) => r,
        other => panic!("{other:?}"),
    };
    let reg_id = format!("{:032x}", reg.0);

    let r = fx.rows("SHOW REGISTRATIONS");
    let names: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "id",
            "display_name",
            "issuer",
            "subject",
            "created_on",
            "expires_on"
        ]
    );
    assert_eq!(texts(&r, "id"), std::slice::from_ref(&reg_id));
    assert_eq!(texts(&r, "display_name"), ["Carol K"]);
    assert_eq!(texts(&r, "subject"), ["pairwise-carol"]);

    // 形の違うID・ないIDは、同じエラー。
    for bad in ["nope", "00000000000000000000000000000001"] {
        assert_eq!(
            fx.err(&format!("CREATE USER carol FROM REGISTRATION '{bad}'")),
            ErrorCode::ObjectNotFound,
            "{bad}"
        );
    }
    // 権限のない利用者は登録待ちを見られず、作れない。
    fx.rows("USE ROLE analyst");
    assert_eq!(
        fx.err("SHOW REGISTRATIONS"),
        ErrorCode::InsufficientPrivileges
    );
    assert_eq!(
        fx.err(&format!("CREATE USER carol FROM REGISTRATION '{reg_id}'")),
        ErrorCode::InsufficientPrivileges
    );
    fx.rows("USE ROLE ACCOUNTADMIN");
    // 誤ったパラメータは何も作らない。
    assert_eq!(
        fx.err(&format!(
            "CREATE USER carol ROWS_PER_RESULTSET = -1 FROM REGISTRATION '{reg_id}'"
        )),
        ErrorCode::InvalidParameterValue
    );

    fx.rows(&format!(
        "CREATE USER carol DEFAULT_ROLE = analyst DEFAULT_WAREHOUSE = wh \
         DEFAULT_SECONDARY_ROLES = () TIMEZONE = 'Asia/Tokyo' COMMENT = 'from the IdP' \
         FROM REGISTRATION '{reg_id}'"
    ));
    // 外部IDと表示名は登録待ちの記録から取り、登録待ちは消える。
    let user = fx.cat.user_by_external_id(&carol).expect("linked");
    let d = fx.cat.user_detail(user).unwrap();
    assert_eq!(d.login_name, "CAROL");
    assert_eq!(d.display_name.as_deref(), Some("Carol K"));
    assert_eq!(
        fx.cat.object(user).unwrap().comment.as_deref(),
        Some("from the IdP")
    );
    assert!(texts(&fx.rows("SHOW REGISTRATIONS"), "id").is_empty());
    assert_eq!(
        fx.param("SHOW PARAMETERS IN USER carol", "TIMEZONE"),
        pair("Asia/Tokyo", "USER")
    );
    // 同じ登録待ちは2度使えない。次のログインはユーザーになり、既定値が当たる。
    assert_eq!(
        fx.err(&format!("CREATE USER carol2 FROM REGISTRATION '{reg_id}'")),
        ErrorCode::ObjectNotFound
    );
    fx.rows("GRANT ROLE analyst TO USER carol");
    match fx
        .cat
        .resolve_login(&carol, None, RegistrationId(0xdef), now)
    {
        LoginOutcome::User(u) => assert_eq!(u, user),
        other => panic!("{other:?}"),
    }
    let s = fx.cat.open_session(user).unwrap();
    let ctx = fx.cat.session_context(&s).unwrap();
    assert_eq!(ctx.role.as_str(), "ANALYST");
    assert_eq!(ctx.warehouse.as_ref().map(Ident::as_str), Some("WH"));
    assert_eq!(s.secondary_roles, SecondaryRoles::None);

    // 名前が衝突する作成は、登録待ちを消さない。
    let dave = ExternalId::new("https://idp.example.test", "dave");
    let LoginOutcome::Registration(dreg) =
        fx.cat
            .resolve_login(&dave, None, RegistrationId(0x123), now)
    else {
        panic!("expected a registration");
    };
    assert_eq!(
        fx.err(&format!(
            "CREATE USER carol FROM REGISTRATION '{:032x}'",
            dreg.0
        )),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(texts(&fx.rows("SHOW REGISTRATIONS"), "id").len(), 1);
}

#[test]
fn drop_user_and_the_last_accountadmin() {
    let mut fx = Fx::new();
    fx.setup();
    let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
    let erin = ExternalId::new("https://idp.example.test", "erin");
    let LoginOutcome::Registration(reg) =
        fx.cat.resolve_login(&erin, None, RegistrationId(0x77), now)
    else {
        panic!("expected a registration");
    };
    fx.rows(&format!(
        "CREATE USER erin FROM REGISTRATION '{:032x}'",
        reg.0
    ));

    // ADMIN はログインできる唯一のACCOUNTADMIN。外す・無効にする・消す文は、すべて拒否する。
    for sql in [
        "REVOKE ROLE ACCOUNTADMIN FROM USER admin",
        "ALTER USER admin SET DISABLED = TRUE",
        "DROP USER admin",
        "ALTER USER admin SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'x')",
        // 同じ文の中で無効にしてから付け替え、有効に戻しても、文の前の状態で判定する。
        "ALTER USER admin SET DISABLED = TRUE, EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'x'), DISABLED = FALSE",
    ] {
        assert_eq!(fx.err(sql), ErrorCode::LastAccountadmin, "{sql}");
    }
    // 外部IDの付け替え: 新しい外部IDでログインすると同じ利用者、前の外部IDは登録待ちになる。
    // ほかの利用者の外部IDは使えない。
    fx.rows(
        "ALTER USER erin SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'erin-2')",
    );
    let erin2 = ExternalId::new("https://idp.example.test", "erin-2");
    let erin_id = fx
        .cat
        .user_by_external_id(&erin2)
        .expect("erin by the new ID");
    assert!(matches!(
        fx.cat.resolve_login(&erin2, None, RegistrationId(0x79), now),
        LoginOutcome::User(u) if u == erin_id
    ));
    assert!(fx.cat.user_by_external_id(&erin).is_none());
    // 管理者の外部IDは、ほかの利用者に付けられない。
    assert_eq!(
        fx.err("ALTER USER erin SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'admin')"),
        ErrorCode::ObjectAlreadyExists
    );
    fx.rows(
        "ALTER USER erin SET EXTERNAL_ID = (ISSUER = 'https://idp.example.test', SUBJECT = 'erin')",
    );
    assert_eq!(fx.err("DROP USER a.b"), ErrorCode::SyntaxError);
    assert_eq!(fx.err("DROP USER nobody"), ErrorCode::ObjectNotFound);
    fx.rows("DROP USER IF EXISTS nobody");

    // 管理者が2人なら、片方を無効にし、外し、消せる。消した利用者の外部IDは、次のログインで登録待ちになる。
    fx.rows("GRANT ROLE ACCOUNTADMIN TO USER erin");
    fx.rows("ALTER USER erin SET DISABLED = TRUE");
    fx.rows("ALTER USER erin SET DISABLED = FALSE");
    fx.rows("REVOKE ROLE ACCOUNTADMIN FROM USER erin");
    fx.rows("GRANT ROLE ACCOUNTADMIN TO USER erin");
    fx.rows("DROP USER erin");
    assert!(fx.cat.user_by_external_id(&erin).is_none());
    assert!(matches!(
        fx.cat.resolve_login(&erin, None, RegistrationId(0x78), now),
        LoginOutcome::Registration(_)
    ));
}

#[test]
fn users_and_roles_through_sql() {
    let mut fx = Fx::new();
    fx.setup();
    let now = Timestamp(1_800_000_000 * Timestamp::MICROS_PER_SECOND);
    // 外部IDを直接与えて作る。同じ外部IDの2人目は作れない。IF NOT EXISTS は既存なら何もしない。
    fx.rows(
        "CREATE USER kato EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'kato') \
         DISPLAY_NAME = 'Kato' DEFAULT_ROLE = analyst",
    );
    let kato = ExternalId::new("https://idp.example.test", "kato");
    let kato_id = fx.cat.user_by_external_id(&kato).expect("kato");
    assert!(matches!(
        fx.cat.resolve_login(&kato, None, RegistrationId(0x91), now),
        LoginOutcome::User(u) if u == kato_id
    ));
    assert_eq!(
        fx.err(
            "CREATE USER kato2 EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'kato')"
        ),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        fx.err(
            "CREATE USER kato EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'x')"
        ),
        ErrorCode::ObjectAlreadyExists
    );
    fx.rows("CREATE USER IF NOT EXISTS kato EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'x')");
    // 最後の管理者を置き換えると、管理者がいなくなるので拒否する。
    assert_eq!(
        fx.err("CREATE OR REPLACE USER admin EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'admin')"),
        ErrorCode::LastAccountadmin
    );

    // SHOW USERS と DESCRIBE USER（外部IDは DESCRIBE USER だけに出す）。
    let r = fx.rows("SHOW USERS LIKE 'K%'");
    assert_eq!(texts(&r, "name"), ["KATO"]);
    assert_eq!(texts(&r, "display_name"), ["Kato"]);
    assert_eq!(texts(&r, "default_role"), ["ANALYST"]);
    assert_eq!(texts(&r, "default_secondary_roles"), ["[\"ALL\"]"]);
    assert!(r.column("subject").is_none());
    let d = fx.rows("DESCRIBE USER kato");
    let prop = |d: &ResultSet, key: &str| {
        let i = texts(d, "property").iter().position(|p| p == key).unwrap();
        texts(d, "value")[i].clone()
    };
    assert_eq!(prop(&d, "EXTERNAL_ID_SUBJECT"), "kato");
    assert_eq!(prop(&d, "LOGIN_NAME"), "KATO");

    // 識別の属性の変更と、UNSET（LOGIN_NAME は名前に戻る）。
    fx.rows("ALTER USER kato SET LOGIN_NAME = 'k.kato' EMAIL = 'kato@example.com' COMMENT = 'c'");
    assert_eq!(prop(&fx.rows("DESCRIBE USER kato"), "LOGIN_NAME"), "k.kato");
    fx.rows("ALTER USER kato UNSET LOGIN_NAME, EMAIL, COMMENT, DISPLAY_NAME");
    let d = fx.rows("DESCRIBE USER kato");
    assert_eq!(prop(&d, "LOGIN_NAME"), "KATO");
    assert_eq!(prop(&d, "EMAIL"), "Null");
    assert_eq!(prop(&d, "DISPLAY_NAME"), "Null");

    // 改名: 古い名前はなくなり、外部IDでのログインは同じ利用者のまま。
    fx.rows("ALTER USER kato RENAME TO sato");
    assert_eq!(fx.err("DESCRIBE USER kato"), ErrorCode::ObjectNotFound);
    assert_eq!(texts(&fx.rows("SHOW USERS LIKE 'SATO'"), "name"), ["SATO"]);
    assert_eq!(fx.cat.user_by_external_id(&kato), Some(kato_id));
    assert_eq!(
        fx.err("ALTER USER sato RENAME TO admin"),
        ErrorCode::ObjectAlreadyExists
    );
    fx.rows("ALTER USER IF EXISTS nobody RENAME TO someone");

    // ロールの改名と SHOW ROLES。システムロールは改名できない。
    fx.rows("ALTER ROLE analyst RENAME TO analysts");
    assert_eq!(fx.err("USE ROLE analyst"), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("ALTER ROLE sysadmin RENAME TO s"),
        ErrorCode::SystemObjectProtected
    );
    fx.rows("CREATE ROLE loose");
    let r = fx.rows("SHOW ROLES");
    let names = texts(&r, "name");
    let flag = |n: &str| {
        texts(&r, "in_sysadmin_hierarchy")[names.iter().position(|x| x == n).unwrap()].clone()
    };
    assert!(names.contains(&"ANALYSTS".to_string()) && names.contains(&"LOOSE".to_string()));
    assert_eq!(flag("LOOSE"), "N");
    assert_eq!(flag("ACCOUNTADMIN"), "Null");
    assert_eq!(
        texts(&r, "is_current")[names.iter().position(|x| x == "ACCOUNTADMIN").unwrap()],
        "Y"
    );
    fx.rows("GRANT ROLE loose TO ROLE sysadmin");
    let r = fx.rows("SHOW ROLES LIKE 'LOOSE'");
    assert_eq!(texts(&r, "in_sysadmin_hierarchy"), ["Y"]);
    assert_eq!(texts(&r, "granted_to_roles"), ["Int(1)"]);

    // 利用者（管理の権限なし）: 自分の使えるロールだけが見え、ほかの利用者は見えない（ない利用者と同じエラー）。
    let bob = fx.add_user("BOB");
    fx.rows("GRANT ROLE analysts TO USER bob");
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analysts");
    let mine = texts(&fx.rows("SHOW ROLES"), "name");
    assert_eq!(mine, ["ANALYSTS", "PUBLIC"]);
    // 今のセッションで有効でなくても、付与されたロールは出す（USE ROLE できる）。
    fx.rows("USE ROLE public");
    fx.rows("USE SECONDARY ROLES NONE");
    let r = fx.rows("SHOW ROLES");
    assert_eq!(texts(&r, "name"), ["ANALYSTS", "PUBLIC"]);
    assert_eq!(texts(&r, "is_current"), ["N", "Y"]);
    fx.rows("USE ROLE analysts");
    assert!(texts(&fx.rows("SHOW USERS"), "name").is_empty());
    assert_eq!(fx.err("DESCRIBE USER sato"), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("ALTER USER sato RENAME TO x"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("CREATE USER x EXTERNAL_ID = (ISSUER = 'https://idp.example.test' SUBJECT = 'x')"),
        ErrorCode::InsufficientPrivileges
    );
}

#[test]
fn alter_warehouse_suspend_and_resume_follow_the_state_machine() {
    use shirokuma_core::warehouse::WarehouseEvent;
    let mut fx = Fx::new();
    fx.rows("CREATE WAREHOUSE wh");
    let state = |fx: &mut Fx| {
        let r = fx.rows("SHOW WAREHOUSES LIKE 'WH'");
        let i = r.columns.iter().position(|c| c.name == "state").unwrap();
        r.rows[0][i].clone()
    };
    assert_eq!(state(&mut fx), Value::Text("RESUMING".into()));
    // 実体の準備完了は、ウェアハウスのDOが知らせる（Account DO の記録）。
    let id = fx
        .cat
        .lookup(ObjectKind::Warehouse, None, &Ident::unquoted("WH").unwrap())
        .unwrap();
    fx.cat
        .warehouse_event(id, WarehouseEvent::Ready, Timestamp(0))
        .unwrap();
    assert_eq!(state(&mut fx), Value::Text("STARTED".into()));
    assert_eq!(fx.err("ALTER WAREHOUSE wh RESUME"), ErrorCode::InvalidState);
    fx.rows("ALTER WAREHOUSE wh RESUME IF SUSPENDED");
    fx.rows("ALTER WAREHOUSE wh SUSPEND");
    assert_eq!(state(&mut fx), Value::Text("SUSPENDING".into()));
    fx.cat
        .warehouse_event(id, WarehouseEvent::Drained, Timestamp(0))
        .unwrap();
    assert_eq!(state(&mut fx), Value::Text("SUSPENDED".into()));
    assert_eq!(
        fx.err("ALTER WAREHOUSE wh SUSPEND"),
        ErrorCode::InvalidState
    );
    fx.rows("ALTER WAREHOUSE wh RESUME IF SUSPENDED");
    assert_eq!(state(&mut fx), Value::Text("RESUMING".into()));
    assert_eq!(
        fx.err("ALTER WAREHOUSE nope SUSPEND"),
        ErrorCode::ObjectNotFound
    );
    fx.rows("ALTER WAREHOUSE IF EXISTS nope RESUME");
    // ABORT ALL QUERIES はカタログを変えない（中断はウェアハウスのDOとエンジンが行う）。
    let before = fx.cat.version();
    fx.rows("ALTER WAREHOUSE wh ABORT ALL QUERIES");
    assert_eq!(fx.cat.version(), before);
    assert_eq!(state(&mut fx), Value::Text("RESUMING".into()));
    assert_eq!(
        fx.err("ALTER WAREHOUSE nope ABORT ALL QUERIES"),
        ErrorCode::ObjectNotFound
    );
    fx.rows("ALTER WAREHOUSE IF EXISTS nope ABORT ALL QUERIES");
}

#[test]
fn alter_warehouse_set_unset_and_rename() {
    let mut fx = Fx::new();
    fx.setup();
    let col = |fx: &mut Fx, sql: &str, c: &str| texts(&fx.rows(sql), c);
    fx.rows(
        "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = SMALL AUTO_SUSPEND = 120 AUTO_RESUME = FALSE \
         MAX_CONCURRENCY_LEVEL = 4 COMMENT = 'etl' STATEMENT_TIMEOUT_IN_SECONDS = 30",
    );
    let sql = "SHOW WAREHOUSES LIKE 'WH'";
    assert_eq!(col(&mut fx, sql, "size"), ["SMALL"]);
    assert_eq!(col(&mut fx, sql, "auto_suspend"), ["Int(120)"]);
    assert_eq!(col(&mut fx, sql, "auto_resume"), ["Bool(false)"]);
    assert_eq!(col(&mut fx, sql, "max_concurrency_level"), ["Int(4)"]);
    assert_eq!(col(&mut fx, sql, "comment"), ["etl"]);
    assert_eq!(
        fx.param(
            "SHOW PARAMETERS IN WAREHOUSE wh",
            "STATEMENT_TIMEOUT_IN_SECONDS"
        ),
        pair("30", "WAREHOUSE")
    );
    // 値の誤りは、何も変えずに拒否する。
    for (stmt, code) in [
        (
            "ALTER WAREHOUSE wh SET AUTO_SUSPEND = 10",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER WAREHOUSE wh SET MAX_CONCURRENCY_LEVEL = 0",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = LARGE",
            ErrorCode::WarehouseSizeNotAvailable,
        ),
        (
            "ALTER WAREHOUSE wh SET WAREHOUSE_SIZE = HUGE",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER WAREHOUSE wh SET COMMENT = 'x' TIMEZONE = 'UTC'",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER WAREHOUSE nope SET COMMENT = 'x'",
            ErrorCode::ObjectNotFound,
        ),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }
    assert_eq!(col(&mut fx, sql, "comment"), ["etl"]);
    fx.rows("ALTER WAREHOUSE IF EXISTS nope SET COMMENT = 'x'");
    // UNSET は作成時の既定値に戻す。
    fx.rows(
        "ALTER WAREHOUSE wh UNSET WAREHOUSE_SIZE, AUTO_SUSPEND, AUTO_RESUME, MAX_CONCURRENCY_LEVEL, \
         COMMENT, STATEMENT_TIMEOUT_IN_SECONDS",
    );
    assert_eq!(col(&mut fx, sql, "size"), ["XSMALL"]);
    assert_eq!(col(&mut fx, sql, "auto_suspend"), ["Int(60)"]);
    assert_eq!(col(&mut fx, sql, "auto_resume"), ["Bool(true)"]);
    assert_eq!(col(&mut fx, sql, "max_concurrency_level"), ["Int(8)"]);
    assert_eq!(col(&mut fx, sql, "comment"), ["Null"]);
    assert_eq!(
        fx.param(
            "SHOW PARAMETERS IN WAREHOUSE wh",
            "STATEMENT_TIMEOUT_IN_SECONDS"
        ),
        pair("172800", "")
    );

    // USAGE だけのロールは属性を変えられず、改名もできない（見えるので INSUFFICIENT_PRIVILEGES）。
    // MODIFY があれば属性を変えられるが、改名には OWNERSHIP が要る。
    let bob = fx.add_user("BOB");
    fx.rows("GRANT ROLE analyst TO USER bob");
    let admin = fx.session.clone();
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analyst");
    assert_eq!(
        fx.err("ALTER WAREHOUSE wh SET COMMENT = 'x'"),
        ErrorCode::InsufficientPrivileges
    );
    fx.session = admin.clone();
    fx.rows("GRANT MODIFY ON WAREHOUSE wh TO ROLE analyst");
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analyst");
    fx.rows("ALTER WAREHOUSE wh SET COMMENT = 'by analyst'");
    assert_eq!(
        fx.err("ALTER WAREHOUSE wh RENAME TO wh2"),
        ErrorCode::InsufficientPrivileges
    );
    fx.session = admin;

    // 改名: 古い名前は使えなくなり、新しい名前で USE できる。
    fx.rows("ALTER WAREHOUSE wh RENAME TO wh2");
    assert_eq!(fx.err("USE WAREHOUSE wh"), ErrorCode::ObjectNotFound);
    fx.rows("USE WAREHOUSE wh2");
    assert_eq!(
        col(&mut fx, "SHOW WAREHOUSES LIKE 'WH2'", "comment"),
        ["by analyst"]
    );
    fx.rows("ALTER WAREHOUSE IF EXISTS wh RENAME TO wh3");
}

#[test]
fn retention_follows_table_schema_database_account_and_default() {
    let mut fx = Fx::new();
    fx.setup();
    let show = "SHOW PARAMETERS IN TABLE sales.raw.orders";
    let key = "DATA_RETENTION_TIME_IN_DAYS";
    assert_eq!(fx.param(show, key), pair("1", ""));
    for (scope, days, value, level) in [
        ("ACCOUNT", Some(2), "2", "ACCOUNT"),
        ("DATABASE sales", Some(3), "3", "DATABASE"),
        ("SCHEMA sales.raw", Some(4), "4", "SCHEMA"),
        ("TABLE orders", Some(0), "0", "TABLE"),
        ("TABLE orders", Some(90), "90", "TABLE"),
        ("SCHEMA sales.raw", Some(7), "90", "TABLE"),
        ("TABLE orders", None, "7", "SCHEMA"),
        ("SCHEMA sales.raw", None, "3", "DATABASE"),
        ("DATABASE sales", None, "2", "ACCOUNT"),
        ("ACCOUNT", None, "1", ""),
    ] {
        let change = match days {
            Some(n) => format!("SET {key} = {n}"),
            None => format!("UNSET {key}"),
        };
        fx.rows(&format!("ALTER {scope} {change}"));
        assert_eq!(fx.param(show, key), pair(value, level));
    }
    for n in [-1, 91] {
        assert_eq!(
            fx.err(&format!("ALTER TABLE orders SET {key} = {n}")),
            ErrorCode::InvalidParameterValue
        );
        assert_eq!(fx.param(show, key), pair("1", ""));
    }
}

#[test]
fn alter_database_and_schema() {
    let mut fx = Fx::new();
    fx.setup();
    let col = |fx: &mut Fx, sql: &str, c: &str| texts(&fx.rows(sql), c);
    fx.rows("ALTER DATABASE sales SET DATA_RETENTION_TIME_IN_DAYS = 3 COMMENT = 'mart'");
    assert_eq!(col(&mut fx, "SHOW DATABASES", "comment"), ["mart"]);
    assert_eq!(col(&mut fx, "SHOW DATABASES", "retention_time"), ["Int(3)"]);
    fx.rows("ALTER SCHEMA sales.raw SET COMMENT = 'landing', DATA_RETENTION_TIME_IN_DAYS = 5");
    let schemas = "SHOW SCHEMAS LIKE 'RAW' IN DATABASE sales";
    assert_eq!(col(&mut fx, schemas, "comment"), ["landing"]);
    assert_eq!(col(&mut fx, schemas, "retention_time"), ["Int(5)"]);
    // 値の誤りと存在しない名前は、何も変えずに拒否する。
    for (stmt, code) in [
        (
            "ALTER DATABASE sales SET COMMENT = 'x' DATA_RETENTION_TIME_IN_DAYS = -1",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER DATABASE sales SET COMMENT = 'x' WAREHOUSE_TYPE = 1",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "ALTER DATABASE nope SET COMMENT = 'x'",
            ErrorCode::ObjectNotFound,
        ),
        (
            "ALTER SCHEMA sales.nope SET COMMENT = 'x'",
            ErrorCode::ObjectNotFound,
        ),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }
    assert_eq!(col(&mut fx, "SHOW DATABASES", "comment"), ["mart"]);
    fx.rows("ALTER DATABASE IF EXISTS nope SET COMMENT = 'x'");
    fx.rows("ALTER SCHEMA IF EXISTS sales.nope ENABLE MANAGED ACCESS");
    fx.rows("ALTER DATABASE sales UNSET COMMENT, DATA_RETENTION_TIME_IN_DAYS");
    assert_eq!(col(&mut fx, "SHOW DATABASES", "comment"), ["Null"]);
    assert_eq!(col(&mut fx, "SHOW DATABASES", "retention_time"), ["Int(1)"]);
    fx.rows("ALTER SCHEMA sales.raw UNSET COMMENT");
    assert_eq!(col(&mut fx, schemas, "comment"), ["Null"]);

    // データベースの SET は MODIFY で足りるが、改名には OWNERSHIP が要る。
    // スキーマはどの変更にも OWNERSHIP が要る（仕様書 §9.5）。
    let bob = fx.add_user("BOB");
    fx.all(
        "GRANT ROLE analyst TO USER bob;
         GRANT MODIFY ON DATABASE sales TO ROLE analyst;
         GRANT MODIFY ON SCHEMA sales.raw TO ROLE analyst;
         GRANT OWNERSHIP ON TABLE sales.raw.orders TO ROLE analyst;
         CREATE ROLE reader",
    );
    let admin = fx.session.clone();
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analyst");
    fx.rows("ALTER DATABASE sales SET COMMENT = 'by analyst'");
    for stmt in [
        "ALTER DATABASE sales RENAME TO sales2",
        "ALTER SCHEMA sales.raw SET COMMENT = 'x'",
        "ALTER SCHEMA sales.raw ENABLE MANAGED ACCESS",
    ] {
        assert_eq!(fx.err(stmt), ErrorCode::InsufficientPrivileges, "{stmt}");
    }
    // 管理アクセスにすると、表の所有者でも付与できなくなる（仕様書 §4.3の5）。
    fx.rows("GRANT SELECT ON TABLE sales.raw.orders TO ROLE reader");
    fx.session = admin.clone();
    fx.rows("ALTER SCHEMA sales.raw ENABLE MANAGED ACCESS");
    assert_eq!(col(&mut fx, schemas, "options"), ["MANAGED ACCESS"]);
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analyst");
    assert_eq!(
        fx.err("GRANT INSERT ON TABLE sales.raw.orders TO ROLE reader"),
        ErrorCode::InsufficientPrivileges
    );
    // 管理アクセスにする前に自分で付与した分も、取り消せなくなる。
    assert_eq!(
        fx.err("REVOKE SELECT ON TABLE sales.raw.orders FROM ROLE reader"),
        ErrorCode::InsufficientPrivileges
    );
    fx.session = admin.clone();
    fx.rows("ALTER SCHEMA sales.raw DISABLE MANAGED ACCESS");
    assert_eq!(col(&mut fx, schemas, "options"), [""]);
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.rows("USE ROLE analyst");
    fx.rows("GRANT INSERT ON TABLE sales.raw.orders TO ROLE reader");
    fx.session = admin;

    // 改名: 中のオブジェクトは新しい名前で見える。スキーマは別のデータベースへ移せない。
    fx.rows("ALTER DATABASE sales RENAME TO sales2");
    assert_eq!(fx.err("USE DATABASE sales"), ErrorCode::ObjectNotFound);
    // 新しい名前にデータベースがなければ、元のスキーマのデータベースで解く（いまのデータベースによらない）。
    fx.rows("CREATE DATABASE other0");
    fx.rows("USE DATABASE other0");
    fx.rows("ALTER SCHEMA sales2.raw RENAME TO landing");
    // 表は analyst の持ち物なので、ACCOUNTADMIN からは見えない。
    fx.rows("USE SECONDARY ROLES ALL");
    assert_eq!(
        col(&mut fx, "SHOW TABLES IN SCHEMA sales2.landing", "name"),
        ["ORDERS"]
    );
    fx.rows("CREATE DATABASE other");
    fx.rows("USE DATABASE sales2");
    assert_eq!(
        fx.err("ALTER SCHEMA sales2.landing RENAME TO other.landing"),
        ErrorCode::FeatureNotSupported
    );
    fx.rows("ALTER DATABASE IF EXISTS sales RENAME TO sales3");
    fx.rows("ALTER SCHEMA IF EXISTS sales2.raw RENAME TO sales2.raw2");
}

#[test]
fn alter_table_and_view_in_the_catalog() {
    let mut fx = Fx::new();
    fx.setup();
    let col = |fx: &mut Fx, sql: &str, c: &str| texts(&fx.rows(sql), c);

    // 列のコメント: CREATE TABLE で付け、ALTER TABLE ... ALTER COLUMN で変える。
    fx.rows("CREATE TABLE notes (id NUMBER COMMENT 'key', body VARCHAR NOT NULL)");
    let desc = "DESCRIBE TABLE notes";
    assert_eq!(col(&mut fx, desc, "comment"), ["key", "Null"]);
    fx.rows("ALTER TABLE notes ALTER COLUMN body COMMENT 'text'");
    fx.rows("ALTER TABLE notes MODIFY COLUMN id UNSET COMMENT");
    assert_eq!(col(&mut fx, desc, "comment"), ["Null", "text"]);
    assert_eq!(
        col(&mut fx, "SHOW COLUMNS IN TABLE notes", "comment"),
        ["Null", "text"]
    );
    assert_eq!(
        fx.err("ALTER TABLE notes ALTER COLUMN nope COMMENT 'x'"),
        ErrorCode::ObjectNotFound
    );

    // CREATE TABLE ... LIKE は列の定義（型・NULLの可否・コメント）だけを写す。
    fx.rows("CREATE TABLE notes2 LIKE notes");
    let d = fx.rows("DESCRIBE TABLE notes2");
    assert_eq!(texts(&d, "name"), ["ID", "BODY"]);
    assert_eq!(texts(&d, "null?"), ["Y", "N"]);
    assert_eq!(texts(&d, "comment"), ["Null", "text"]);
    assert_eq!(
        fx.err("CREATE TABLE notes3 LIKE nope"),
        ErrorCode::ObjectNotFound
    );
    fx.rows("CREATE TABLE IF NOT EXISTS notes2 LIKE orders");
    assert_eq!(
        texts(&fx.rows("DESCRIBE TABLE notes2"), "name"),
        ["ID", "BODY"]
    );

    // ビューの列のコメントと、SECURE・コメントの変更。
    fx.rows("CREATE VIEW v1 (oid COMMENT 'order id', region) AS SELECT id, region FROM orders");
    assert_eq!(
        col(&mut fx, "DESCRIBE VIEW v1", "comment"),
        ["order id", "Null"]
    );
    let views = "SHOW VIEWS LIKE 'V1'";
    fx.rows("ALTER VIEW v1 SET SECURE");
    assert_eq!(col(&mut fx, views, "is_secure"), ["Bool(true)"]);
    fx.rows("ALTER VIEW v1 UNSET SECURE");
    assert_eq!(col(&mut fx, views, "is_secure"), ["Bool(false)"]);
    fx.rows("ALTER VIEW v1 SET COMMENT = 'east'");
    assert_eq!(col(&mut fx, views, "comment"), ["east"]);
    fx.rows("ALTER VIEW v1 UNSET COMMENT");
    assert_eq!(col(&mut fx, views, "comment"), ["Null"]);
    fx.rows("ALTER VIEW IF EXISTS nope SET SECURE");
    assert_eq!(
        fx.err("ALTER VIEW nope SET SECURE"),
        ErrorCode::ObjectNotFound
    );

    // どの変更にも OWNERSHIP が要る。LIKE は元の SELECT が要る。
    let bob = fx.add_user("BOB");
    fx.all(
        "GRANT ROLE analyst TO USER bob;
         GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE analyst;
         GRANT SELECT ON VIEW v1 TO ROLE analyst;
         GRANT SELECT ON TABLE notes TO ROLE analyst;
         GRANT INSERT ON TABLE orders TO ROLE analyst",
    );
    let admin = fx.session.clone();
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.all("USE ROLE analyst; USE SCHEMA sales.raw");
    for stmt in [
        "ALTER VIEW v1 SET COMMENT = 'x'",
        "ALTER VIEW v1 RENAME TO v9",
        "ALTER TABLE notes ALTER COLUMN id COMMENT 'x'",
        "ALTER TABLE notes RENAME TO notes9",
        "CREATE TABLE copy LIKE orders",
    ] {
        assert_eq!(fx.err(stmt), ErrorCode::InsufficientPrivileges, "{stmt}");
    }
    fx.rows("CREATE TABLE copy LIKE notes");
    fx.session = admin;

    // 改名: 同じデータベースの中なら別のスキーマへ移せる。別のデータベースへは移せない
    // （Icebergの名前空間がデータベースごとなので）。
    fx.rows("ALTER TABLE notes RENAME TO notes_renamed");
    assert_eq!(fx.err("DESCRIBE TABLE notes"), ErrorCode::ObjectNotFound);
    fx.rows("CREATE SCHEMA sales.mart");
    fx.rows("ALTER TABLE sales.raw.notes_renamed RENAME TO mart.notes");
    assert_eq!(
        col(&mut fx, "SHOW TABLES IN SCHEMA sales.mart", "name"),
        ["NOTES"]
    );
    fx.rows("ALTER VIEW sales.raw.v1 RENAME TO v2");
    assert_eq!(
        col(&mut fx, "SHOW VIEWS IN SCHEMA sales.raw", "name"),
        ["V2"]
    );
    fx.rows("CREATE DATABASE other");
    fx.rows("CREATE SCHEMA other.s");
    assert_eq!(
        fx.err("ALTER TABLE sales.mart.notes RENAME TO other.s.notes"),
        ErrorCode::FeatureNotSupported
    );
    fx.rows("ALTER TABLE IF EXISTS sales.raw.nope RENAME TO nope2");
}

#[test]
fn alter_table_column_structure() {
    let mut fx = Fx::new();
    fx.setup();
    let col = |fx: &mut Fx, sql: &str, c: &str| texts(&fx.rows(sql), c);
    let schema_of = |fx: &mut Fx| fx.request("SELECT * FROM items").bindings[0].schema_id;
    fx.rows("CREATE TABLE items (id NUMBER(10,0) NOT NULL, name VARCHAR(20), price NUMBER(10,2))");
    assert_eq!(schema_of(&mut fx), Some(0));
    let desc = "DESCRIBE TABLE items";

    // 追加: NULLを許す列だけ（既存の行に値がない）。公開するとエンジンは新しいschema IDで読む。
    fx.rows("ALTER TABLE items ADD COLUMN note VARCHAR COMMENT 'n'");
    assert_eq!(col(&mut fx, desc, "name"), ["ID", "NAME", "PRICE", "NOTE"]);
    assert_eq!(col(&mut fx, desc, "comment"), ["Null", "Null", "Null", "n"]);
    assert_eq!(schema_of(&mut fx), Some(1));
    fx.rows("ALTER TABLE items ADD COLUMN IF NOT EXISTS note NUMBER");
    assert_eq!(schema_of(&mut fx), Some(1));
    for (stmt, code) in [
        (
            "ALTER TABLE items ADD COLUMN note NUMBER",
            ErrorCode::ObjectAlreadyExists,
        ),
        (
            "ALTER TABLE items ADD COLUMN x NUMBER NOT NULL",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "ALTER TABLE items ADD COLUMN x NUMBER DEFAULT 1",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "ALTER TABLE nope ADD COLUMN x NUMBER",
            ErrorCode::ObjectNotFound,
        ),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }

    // 改名と型の拡大（精度を上げる数値、長さを延ばす文字列。尺度は変えない）。
    fx.rows("ALTER TABLE items RENAME COLUMN note TO memo");
    assert_eq!(
        fx.err("ALTER TABLE items RENAME COLUMN memo TO name"),
        ErrorCode::ObjectAlreadyExists
    );
    fx.rows("ALTER TABLE items ALTER COLUMN price SET DATA TYPE NUMBER(12,2)");
    fx.rows("ALTER TABLE items MODIFY name TYPE VARCHAR");
    for stmt in [
        "ALTER TABLE items ALTER COLUMN price SET DATA TYPE NUMBER(8,2)",
        "ALTER TABLE items ALTER COLUMN price SET DATA TYPE NUMBER(12,3)",
        "ALTER TABLE items ALTER COLUMN name SET DATA TYPE VARCHAR(10)",
        "ALTER TABLE items ALTER COLUMN id SET DATA TYPE VARCHAR",
    ] {
        assert_eq!(fx.err(stmt), ErrorCode::InvalidParameterValue, "{stmt}");
    }
    fx.rows("ALTER TABLE items ALTER COLUMN id DROP NOT NULL");
    let d = fx.rows(desc);
    assert_eq!(texts(&d, "name"), ["ID", "NAME", "PRICE", "MEMO"]);
    assert_eq!(
        texts(&d, "type"),
        ["NUMBER(10,0)", "VARCHAR", "NUMBER(12,2)", "VARCHAR"]
    );
    assert_eq!(texts(&d, "null?"), ["Y", "Y", "Y", "Y"]);

    // 削除: ポリシーの引数に使っている列と、最後の列は落とせない。
    fx.all(
        "CREATE MASKING POLICY mask_name AS (v VARCHAR) RETURNS VARCHAR -> v;
         ALTER TABLE items MODIFY COLUMN name SET MASKING POLICY mask_name",
    );
    assert_eq!(
        fx.err("ALTER TABLE items DROP COLUMN name"),
        ErrorCode::InvalidState
    );
    // 掛かったポリシーの引数名（v）と同じ名前の列は作れない（読み取りで束縛が曖昧になる）。
    assert_eq!(
        fx.err("ALTER TABLE items ADD COLUMN v NUMBER"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE items RENAME COLUMN memo TO v"),
        ErrorCode::InvalidParameterValue
    );
    // 拒否した変更は意図を残さない（同じ表をすぐ変えられる）。
    fx.rows("ALTER TABLE items RENAME COLUMN memo TO memo2");
    fx.rows("ALTER TABLE items RENAME COLUMN memo2 TO memo");
    assert_eq!(
        fx.err("ALTER TABLE items DROP COLUMN id, name, price, memo"),
        ErrorCode::InvalidState
    );
    assert_eq!(
        fx.err("ALTER TABLE items DROP COLUMN nope"),
        ErrorCode::ObjectNotFound
    );
    fx.rows("ALTER TABLE items DROP COLUMN IF EXISTS nope, memo");
    fx.rows("ALTER TABLE items DROP COLUMN IF EXISTS nope");
    assert_eq!(col(&mut fx, desc, "name"), ["ID", "NAME", "PRICE"]);
    // マスキングポリシーはfield IDで付いているので、ほかの列を落としても外れない。
    assert_eq!(
        col(&mut fx, desc, "policy name"),
        ["Null", "SALES.RAW.MASK_NAME", "Null"]
    );

    // どの変更にも OWNERSHIP が要る。
    let bob = fx.add_user("BOB");
    fx.all("GRANT ROLE analyst TO USER bob; GRANT SELECT ON TABLE items TO ROLE analyst");
    let admin = fx.session.clone();
    fx.session = fx.cat.open_session(bob).unwrap();
    fx.all("USE ROLE analyst; USE SCHEMA sales.raw");
    // 何も変えない IF [NOT] EXISTS でも同じ（認可は変更の有無に依らない）。
    for stmt in [
        "ALTER TABLE items ADD COLUMN x NUMBER",
        "ALTER TABLE items ADD COLUMN IF NOT EXISTS name VARCHAR",
        "ALTER TABLE items DROP COLUMN IF EXISTS nope",
    ] {
        assert_eq!(fx.err(stmt), ErrorCode::InsufficientPrivileges, "{stmt}");
    }
    fx.session = admin;

    // 公開の時点で、テーブルの版と認可を確かめ直す（仕様書 §4.3の13）。公開しなければ、
    // エンジンは前の公開済みのschema IDで読む。
    let before = schema_of(&mut fx);
    fx.hold_columns = true;
    fx.rows("ALTER TABLE items ADD COLUMN y NUMBER");
    fx.hold_columns = false;
    fx.rows("ALTER TABLE items ALTER COLUMN id COMMENT 'changed meanwhile'");
    assert_eq!(
        fx.publish_held().unwrap_err().code,
        ErrorCode::CatalogVersionChanged
    );
    fx.hold_columns = true;
    fx.rows("ALTER TABLE items ADD COLUMN z NUMBER");
    fx.hold_columns = false;
    fx.rows("GRANT OWNERSHIP ON TABLE items TO ROLE analyst COPY CURRENT GRANTS");
    assert_eq!(
        fx.publish_held().unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    fx.rows("USE SECONDARY ROLES ALL");
    assert_eq!(col(&mut fx, desc, "name"), ["ID", "NAME", "PRICE"]);
    assert_eq!(schema_of(&mut fx), before);

    // 公開済みのschema IDを持たないテーブル: 最初の変更を公開できなくても、変更前のschema IDで
    // 読みを固定する（固定しないとIceberg側の現在のschema、つまり捨てた変更で読む）。
    fx.legacy_tables = true;
    fx.rows("CREATE TABLE old_items (id NUMBER, name VARCHAR)");
    fx.legacy_tables = false;
    let old_schema = |fx: &mut Fx| fx.request("SELECT * FROM old_items").bindings[0].schema_id;
    assert_eq!(old_schema(&mut fx), None);
    fx.hold_columns = true;
    fx.rows("ALTER TABLE old_items RENAME COLUMN name TO label");
    fx.hold_columns = false;
    fx.rows("ALTER TABLE old_items ALTER COLUMN id COMMENT 'changed meanwhile'");
    assert_eq!(
        fx.publish_held().unwrap_err().code,
        ErrorCode::CatalogVersionChanged
    );
    assert_eq!(old_schema(&mut fx), Some(0));
    assert_eq!(
        col(&mut fx, "DESCRIBE TABLE old_items", "name"),
        ["ID", "NAME"]
    );
}

#[test]
fn create_table_with_column_masking() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY mask_email AS (v VARCHAR) RETURNS VARCHAR -> '***';
         CREATE MASKING POLICY mask_by_region AS (v VARCHAR, r VARCHAR) RETURNS VARCHAR -> v",
    );
    fx.rows(
        "CREATE TABLE people (id NUMBER, email VARCHAR WITH MASKING POLICY mask_email, \
         region VARCHAR, phone VARCHAR MASKING POLICY mask_by_region USING (phone, region))",
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE TABLE people"), "policy name"),
        [
            "Null",
            "SALES.RAW.MASK_EMAIL",
            "Null",
            "SALES.RAW.MASK_BY_REGION"
        ]
    );
    // 束縛にもマスクが入る（公開と同時に割り当てたので、保護のない版はない）。
    let r = fx.request("SELECT email FROM people");
    let masks = &r.bindings[0].policies.as_ref().expect("policies").masks;
    assert_eq!(masks.len(), 2);

    // 誤りはIceberg側のテーブルを作る前に返し、テーブルは公開しない。
    for (stmt, code) in [
        (
            "CREATE TABLE bad1 (email VARCHAR WITH MASKING POLICY nope)",
            ErrorCode::ObjectNotFound,
        ),
        (
            "CREATE TABLE bad2 (email VARCHAR WITH MASKING POLICY mask_by_region)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TABLE bad3 (a VARCHAR, b VARCHAR MASKING POLICY mask_email USING (a))",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CREATE TABLE bad4 (a VARCHAR MASKING POLICY mask_by_region USING (a, nope))",
            ErrorCode::ObjectNotFound,
        ),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }
    for t in ["BAD1", "BAD2", "BAD3", "BAD4"] {
        assert!(
            texts(&fx.rows("SHOW TABLES"), "name")
                .iter()
                .all(|n| n != t),
            "{t} was published"
        );
    }
    // 名前を使い回せる（放棄した作成が名前を残さない）。
    fx.rows("CREATE TABLE bad1 (email VARCHAR WITH MASKING POLICY mask_email)");

    // ポリシーに権限がなくても、アカウントの APPLY MASKING POLICY があれば付けられる
    // （ALTER TABLE ... SET MASKING POLICY と同じ規則。仕様書 §4.3の14）。
    fx.all(
        "CREATE ROLE masker;
         GRANT ROLE masker TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE masker;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE masker;
         GRANT CREATE TABLE ON SCHEMA sales.raw TO ROLE masker;
         USE ROLE masker;
         USE SECONDARY ROLES NONE",
    );
    assert_eq!(
        fx.err("CREATE TABLE by_masker (email VARCHAR WITH MASKING POLICY mask_email)"),
        ErrorCode::ObjectNotFound
    );
    fx.all("USE ROLE ACCOUNTADMIN; GRANT APPLY MASKING POLICY ON ACCOUNT TO ROLE masker; USE ROLE masker");
    fx.rows("CREATE TABLE by_masker (email VARCHAR WITH MASKING POLICY mask_email)");
    assert_eq!(
        texts(&fx.rows("DESCRIBE TABLE by_masker"), "policy name"),
        ["SALES.RAW.MASK_EMAIL"]
    );
    fx.all("USE ROLE ACCOUNTADMIN; USE SECONDARY ROLES ALL");
    assert_eq!(
        fx.err("ALTER TABLE people ADD COLUMN x VARCHAR WITH MASKING POLICY mask_email"),
        ErrorCode::FeatureNotSupported
    );
}

#[test]
fn revoke_on_all_future_grants_to_role_and_policy_forms() {
    let mut fx = Fx::new();
    fx.setup();
    let col = |fx: &mut Fx, sql: &str, c: &str| texts(&fx.rows(sql), c);

    // REVOKE ... ON ALL: いまあるオブジェクトから取り消す（受け取っていないものは飛ばす）。
    fx.all(
        "CREATE TABLE items (id NUMBER);
         CREATE TABLE notes (id NUMBER);
         GRANT SELECT, INSERT ON ALL TABLES IN SCHEMA sales.raw TO ROLE analyst;
         REVOKE INSERT ON TABLE notes FROM ROLE analyst",
    );
    let grants = "SHOW GRANTS TO ROLE analyst";
    let on_tables = |fx: &mut Fx| {
        let r = fx.rows(grants);
        let mut v: Vec<String> = texts(&r, "granted_on")
            .into_iter()
            .zip(texts(&r, "privilege"))
            .zip(texts(&r, "name"))
            .filter(|((on, _), _)| on == "TABLE")
            .map(|((_, p), n)| format!("{p} {n}"))
            .collect();
        v.sort();
        v
    };
    assert_eq!(on_tables(&mut fx).len(), 5);
    fx.rows("REVOKE INSERT ON ALL TABLES IN SCHEMA sales.raw FROM ROLE analyst");
    assert_eq!(
        on_tables(&mut fx),
        [
            "SELECT SALES.RAW.ITEMS",
            "SELECT SALES.RAW.NOTES",
            "SELECT SALES.RAW.ORDERS"
        ]
    );
    fx.rows("REVOKE GRANT OPTION FOR SELECT ON ALL TABLES IN DATABASE sales FROM ROLE analyst");
    assert_eq!(on_tables(&mut fx).len(), 3);
    fx.rows("REVOKE ALL PRIVILEGES ON ALL TABLES IN DATABASE sales FROM ROLE analyst");
    assert!(on_tables(&mut fx).is_empty());
    // 将来の付与は変えない。
    fx.rows("GRANT SELECT ON FUTURE TABLES IN SCHEMA sales.raw TO ROLE analyst");
    fx.rows("REVOKE SELECT ON ALL TABLES IN SCHEMA sales.raw FROM ROLE analyst");
    assert_eq!(
        col(
            &mut fx,
            "SHOW FUTURE GRANTS IN SCHEMA sales.raw",
            "privilege"
        ),
        ["SELECT"]
    );
    // 付与を先へ渡していれば CASCADE が要り、1つでも取り消せなければ何も変えない。
    fx.all(
        "CREATE ROLE helper;
         GRANT ROLE helper TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE helper;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE helper;
         GRANT SELECT ON ALL TABLES IN SCHEMA sales.raw TO ROLE analyst WITH GRANT OPTION;
         USE ROLE analyst;
         GRANT SELECT ON TABLE items TO ROLE helper;
         USE ROLE ACCOUNTADMIN",
    );
    assert_eq!(
        fx.err("REVOKE SELECT ON ALL TABLES IN SCHEMA sales.raw FROM ROLE analyst"),
        ErrorCode::DependentGrantsExist
    );
    assert_eq!(on_tables(&mut fx).len(), 3);
    fx.rows("REVOKE SELECT ON ALL TABLES IN SCHEMA sales.raw FROM ROLE analyst CASCADE");
    assert!(on_tables(&mut fx).is_empty());
    assert_eq!(
        fx.err("REVOKE SELECT ON ALL TABLES IN SCHEMA nope.raw FROM ROLE analyst"),
        ErrorCode::ObjectNotFound
    );

    // SHOW FUTURE GRANTS TO ROLE: 将来の付与をロールから引く。
    fx.rows("GRANT SELECT ON FUTURE VIEWS IN DATABASE sales TO ROLE analyst");
    let r = fx.rows("SHOW FUTURE GRANTS TO ROLE analyst");
    assert_eq!(texts(&r, "name"), ["SALES.<VIEW>", "SALES.RAW.<TABLE>"]);
    assert_eq!(texts(&r, "grant_on"), ["VIEW", "TABLE"]);
    assert_eq!(texts(&r, "grantee_name"), ["ANALYST", "ANALYST"]);
    assert!(fx.rows("SHOW FUTURE GRANTS TO ROLE helper").rows.is_empty());
    assert_eq!(
        fx.err("SHOW FUTURE GRANTS TO ROLE nope"),
        ErrorCode::ObjectNotFound
    );

    // ALTER ... POLICY の残りの形。
    fx.all(
        "CREATE MASKING POLICY m AS (v VARCHAR, r VARCHAR) RETURNS VARCHAR -> v;
         CREATE ROW ACCESS POLICY m AS (v NUMBER) RETURNS BOOLEAN -> TRUE;
         ALTER MASKING POLICY m SET COMMENT = 'hides'",
    );
    let comment = |fx: &mut Fx| col(fx, "SHOW MASKING POLICIES", "comment");
    assert_eq!(comment(&mut fx), ["hides"]);
    fx.rows("ALTER MASKING POLICY m UNSET COMMENT");
    assert_eq!(comment(&mut fx), ["Null"]);
    fx.rows("ALTER MASKING POLICY m RENAME TO m2");
    assert_eq!(col(&mut fx, "SHOW MASKING POLICIES", "name"), ["M2"]);
    assert_eq!(col(&mut fx, "SHOW ROW ACCESS POLICIES", "name"), ["M"]);
    fx.all(
        "ALTER MASKING POLICY IF EXISTS nope SET COMMENT = 'x';
         ALTER MASKING POLICY IF EXISTS nope SET BODY -> v;
         ALTER MASKING POLICY IF EXISTS nope RENAME TO nope2",
    );
    fx.all("CREATE SCHEMA sales.other; USE SCHEMA sales.raw");
    for (stmt, code) in [
        (
            "ALTER MASKING POLICY nope SET COMMENT = 'x'",
            ErrorCode::ObjectNotFound,
        ),
        (
            "ALTER MASKING POLICY sales.raw.m2 RENAME TO sales.other.m2",
            ErrorCode::FeatureNotSupported,
        ),
        (
            "ALTER MASKING POLICY m2 SET TAG t = 'x'",
            ErrorCode::FeatureNotSupported,
        ),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }
    fx.rows("ALTER ROW ACCESS POLICY m RENAME TO m2");

    // SHOW POLICY REFERENCES: 名前が同じなら両方の種類の依存を返す。
    fx.all(
        "ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY m2 USING (email, region);
         ALTER TABLE items ADD ROW ACCESS POLICY m2 ON (id)",
    );
    let r = fx.rows("SHOW POLICY REFERENCES FOR POLICY m2");
    assert_eq!(
        texts(&r, "policy_kind"),
        ["MASKING POLICY", "ROW ACCESS POLICY"]
    );
    assert_eq!(
        texts(&r, "ref_entity_name"),
        ["SALES.RAW.ORDERS", "SALES.RAW.ITEMS"]
    );
    assert_eq!(texts(&r, "ref_entity_domain"), ["TABLE", "TABLE"]);
    assert_eq!(texts(&r, "ref_column_name"), ["EMAIL", "Null"]);
    assert_eq!(texts(&r, "ref_arg_column_names"), ["REGION", "ID"]);
    assert_eq!(texts(&r, "reason"), ["ASSIGNED", "ASSIGNED"]);
    assert_eq!(
        fx.err("SHOW POLICY REFERENCES FOR POLICY nope"),
        ErrorCode::ObjectNotFound
    );
    // ポリシーの OWNERSHIP が要る。
    fx.all("GRANT APPLY ON MASKING POLICY m2 TO ROLE analyst; USE ROLE analyst");
    assert_eq!(
        fx.err("SHOW POLICY REFERENCES FOR POLICY m2"),
        ErrorCode::InsufficientPrivileges
    );
    fx.rows("USE ROLE ACCOUNTADMIN");
}

#[test]
fn terse_projects_after_visibility_and_pagination_and_preserves_column_order() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE TABLE customers(id NUMBER)");
    let page = fx.rows("SHOW TERSE TABLES LIMIT 1 FROM 'CUSTOMERS'");
    assert_eq!(texts(&page, "name"), ["ORDERS"]);
    assert!(page.column("owner").is_none());
    let columns = fx.rows("SHOW TERSE COLUMNS IN TABLE orders");
    assert_eq!(
        texts(&columns, "column_name"),
        ["ID", "REGION", "EMAIL", "AMOUNT"]
    );
    assert!(columns.column("comment").is_none());
    fx.rows("USE ROLE analyst");
    assert!(fx.rows("SHOW TERSE TABLES").rows.is_empty());
}

#[test]
fn show_starts_with_and_limit() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE a1 (id NUMBER);
         CREATE TABLE a2 (id NUMBER);
         CREATE TABLE b1 (id NUMBER)",
    );
    let names = |fx: &mut Fx, sql: &str| texts(&fx.rows(sql), "name");
    assert_eq!(names(&mut fx, "SHOW TABLES"), ["A1", "A2", "B1", "ORDERS"]);
    assert_eq!(names(&mut fx, "SHOW TABLES STARTS WITH 'A'"), ["A1", "A2"]);
    // 大文字小文字を区別する（Snowflakeと同じ）。
    assert!(names(&mut fx, "SHOW TABLES STARTS WITH 'a'").is_empty());
    assert_eq!(names(&mut fx, "SHOW TABLES LIMIT 2"), ["A1", "A2"]);
    assert_eq!(
        names(&mut fx, "SHOW TABLES LIMIT 2 FROM 'A1'"),
        ["A2", "B1"]
    );
    assert_eq!(
        names(
            &mut fx,
            "SHOW TABLES LIKE '%1' IN SCHEMA sales.raw STARTS WITH 'B' LIMIT 5"
        ),
        ["B1"]
    );
    assert!(names(&mut fx, "SHOW TABLES STARTS WITH 'A' LIMIT 5 FROM 'B'").is_empty());
    assert_eq!(names(&mut fx, "SHOW ROLES STARTS WITH 'ANA'"), ["ANALYST"]);
    assert_eq!(names(&mut fx, "SHOW DATABASES LIMIT 1"), ["SALES"]);
    for (stmt, code) in [
        ("SHOW TABLES LIMIT 0", ErrorCode::InvalidParameterValue),
        ("SHOW TABLES LIMIT 10001", ErrorCode::InvalidParameterValue),
        ("SHOW TABLES FROM 'A'", ErrorCode::SyntaxError),
        ("SHOW COLUMNS STARTS WITH 'A'", ErrorCode::SyntaxError),
    ] {
        assert_eq!(fx.err(stmt), code, "{stmt}");
    }
}

/// `SHOW`・`DESCRIBE` の結果の列（1A-02の6）: Snowflakeの列の一部を、Snowflakeと同じ順で返し、Snowflakeにない独自の列は
/// 末尾にだけ置く。`snowflake` はSnowflakeの文書の出力の列（主要な列だけを返すので、全部はそろわない）。
#[test]
fn show_and_describe_columns_follow_snowflake() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "ALTER USER admin SET DEFAULT_NAMESPACE = sales.raw;
         CREATE VIEW v AS SELECT id FROM orders;
         CREATE MASKING POLICY m AS (v VARCHAR) RETURNS VARCHAR -> v;
         CREATE ROW ACCESS POLICY g AS (v VARCHAR) RETURNS BOOLEAN -> TRUE;
         GRANT SELECT ON TABLE orders TO ROLE analyst;
         GRANT SELECT ON FUTURE TABLES IN SCHEMA sales.raw TO ROLE analyst",
    );
    let grants_privileges = [
        "created_on",
        "privilege",
        "granted_on",
        "name",
        "granted_to",
        "grantee_name",
        "grant_option",
        "granted_by_role_type",
        "granted_by",
    ];
    let grants_of_roles = [
        "created_on",
        "role",
        "granted_to",
        "grantee_name",
        "granted_by",
        "expires_on",
    ];
    let future = [
        "created_on",
        "privilege",
        "grant_on",
        "name",
        "grant_to",
        "grantee_name",
        "grant_option",
    ];
    let policies = [
        "created_on",
        "name",
        "database_name",
        "schema_name",
        "kind",
        "owner",
        "comment",
        "options",
        "owner_role_type",
    ];
    let describe_columns = [
        "name",
        "type",
        "kind",
        "null?",
        "default",
        "primary key",
        "unique key",
        "check",
        "expression",
        "comment",
        "policy name",
        "privacy domain",
        "schema_evolution_record",
    ];
    let cases: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![
        (
            "SHOW WAREHOUSES",
            vec![
                "name",
                "state",
                "type",
                "size",
                "min_cluster_count",
                "max_cluster_count",
                "started_clusters",
                "running",
                "queued",
                "is_default",
                "is_current",
                "auto_suspend",
                "auto_resume",
                "available",
                "provisioning",
                "quiescing",
                "other",
                "created_on",
                "resumed_on",
                "updated_on",
                "owner",
                "comment",
            ],
            vec![
                "max_concurrency_level",
                "resize_overlap_since",
                "last_resize_overlap_ms",
                "resource_monitor",
            ],
        ),
        (
            "SHOW DATABASES",
            vec![
                "created_on",
                "name",
                "is_default",
                "is_current",
                "origin",
                "owner",
                "comment",
                "options",
                "retention_time",
                "kind",
                "owner_role_type",
            ],
            vec![],
        ),
        (
            "SHOW SCHEMAS",
            vec![
                "created_on",
                "name",
                "is_default",
                "is_current",
                "database_name",
                "owner",
                "comment",
                "options",
                "retention_time",
                "owner_role_type",
            ],
            vec![],
        ),
        (
            "SHOW TABLES",
            vec![
                "created_on",
                "name",
                "database_name",
                "schema_name",
                "kind",
                "comment",
                "cluster_by",
                "rows",
                "bytes",
                "owner",
                "retention_time",
            ],
            vec![],
        ),
        (
            "SHOW VIEWS",
            vec![
                "created_on",
                "name",
                "reserved",
                "kind",
                "database_name",
                "schema_name",
                "owner",
                "comment",
                "text",
                "is_secure",
                "is_materialized",
                "owner_role_type",
            ],
            vec![],
        ),
        ("SHOW MASKING POLICIES", policies.to_vec(), vec![]),
        ("SHOW ROW ACCESS POLICIES", policies.to_vec(), vec![]),
        (
            "SHOW COLUMNS IN TABLE orders",
            vec![
                "table_name",
                "schema_name",
                "column_name",
                "data_type",
                "null?",
                "default",
                "kind",
                "expression",
                "comment",
                "database_name",
                "autoincrement",
            ],
            vec![],
        ),
        (
            "SHOW ROLES",
            vec![
                "created_on",
                "name",
                "is_default",
                "is_current",
                "is_inherited",
                "assigned_to_users",
                "granted_to_roles",
                "granted_roles",
                "owner",
                "comment",
            ],
            vec!["in_sysadmin_hierarchy"],
        ),
        (
            "SHOW USERS",
            vec![
                "name",
                "created_on",
                "login_name",
                "display_name",
                "first_name",
                "last_name",
                "email",
                "mins_to_unlock",
                "days_to_expiry",
                "comment",
                "disabled",
                "must_change_password",
                "snowflake_lock",
                "default_warehouse",
                "default_namespace",
                "default_role",
                "default_secondary_roles",
                "ext_authn_duo",
                "ext_authn_uid",
                "mins_to_bypass_mfa",
                "owner",
            ],
            vec![],
        ),
        (
            "SHOW GRANTS ON TABLE orders",
            grants_privileges.to_vec(),
            vec![],
        ),
        (
            "SHOW GRANTS TO ROLE analyst",
            grants_privileges.to_vec(),
            vec![],
        ),
        ("SHOW GRANTS", grants_of_roles.to_vec(), vec![]),
        (
            "SHOW GRANTS TO USER admin",
            grants_of_roles.to_vec(),
            vec![],
        ),
        (
            "SHOW GRANTS OF ROLE analyst",
            grants_of_roles.to_vec(),
            vec![],
        ),
        (
            "SHOW FUTURE GRANTS IN SCHEMA sales.raw",
            future.to_vec(),
            vec![],
        ),
        (
            "SHOW FUTURE GRANTS TO ROLE analyst",
            future.to_vec(),
            vec![],
        ),
        (
            "SHOW PARAMETERS",
            vec!["key", "value", "default", "level", "description", "type"],
            vec![],
        ),
        (
            "DESCRIBE TABLE orders",
            describe_columns.to_vec(),
            vec!["row access policy"],
        ),
        (
            "DESCRIBE VIEW v",
            describe_columns.to_vec(),
            vec!["row access policy"],
        ),
        (
            "DESCRIBE MASKING POLICY m",
            vec!["name", "signature", "return_type", "body"],
            vec![],
        ),
        (
            "DESCRIBE USER admin",
            vec!["property", "value", "default", "description"],
            vec![],
        ),
        (
            "DESCRIBE WAREHOUSE wh",
            vec!["created_on", "name", "kind"],
            vec!["owner", "comment"],
        ),
        (
            "DESCRIBE DATABASE sales",
            vec!["created_on", "name", "kind"],
            vec!["owner", "comment"],
        ),
    ];
    for (sql, snowflake, extra) in cases {
        let r = fx.rows(sql);
        let names: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
        let (ours, rest) = names.split_at(names.len() - extra.len());
        assert_eq!(rest, extra.as_slice(), "{sql}: columns of our own go last");
        let mut at = 0;
        for n in ours {
            let i = snowflake[at..]
                .iter()
                .position(|s| s == n)
                .unwrap_or_else(|| {
                    panic!("{sql}: {n} is not a Snowflake column after {at}: {names:?}")
                });
            at += i + 1;
        }
    }
    // 既定の名前空間は is_default に出る。
    let d = fx.rows("SHOW DATABASES");
    assert_eq!(texts(&d, "is_default"), ["Y"]);
    let s = fx.rows("SHOW SCHEMAS IN DATABASE sales");
    let raw = texts(&s, "name").iter().position(|n| n == "RAW").unwrap();
    assert_eq!(texts(&s, "is_default")[raw], "Y");
    // ロールの付与は、ロールの名前を role の列に出す。
    assert_eq!(
        texts(&fx.rows("SHOW GRANTS OF ROLE analyst"), "role"),
        ["ANALYST"]
    );
}

#[test]
fn informational_keys_follow_field_ids_and_publication() {
    use shirokuma_core::catalog::{KeyKind, TableKey};

    let mut fx = Fx::new();
    fx.setup();
    fx.rows(
        r#"CREATE TABLE child (
       id BIGINT CONSTRAINT pk PRIMARY KEY,
       "Part" BIGINT UNIQUE, third BIGINT,
       CONSTRAINT "Fk" FOREIGN KEY (third, "Part") REFERENCES db.s."Parent" (b,"A2"),
       UNIQUE (id,third))"#,
    );
    let keys = |fx: &Fx| -> Vec<TableKey> {
        let object = fx
            .cat
            .objects()
            .find(|o| o.is_active() && o.name.as_str() == "CHILD")
            .unwrap();
        let Detail::Table { keys, .. } = &object.detail else {
            panic!("missing table")
        };
        keys.clone()
    };
    let initial = keys(&fx);
    assert_eq!(initial.len(), 4);
    assert_eq!(initial[0].definition.name.as_ref().unwrap().as_str(), "PK");
    assert_eq!(initial[2].definition.name.as_ref().unwrap().as_str(), "Fk");
    assert_eq!(initial[2].fields, [3, 2]);
    let KeyKind::Foreign { table, columns } = &initial[2].definition.kind else {
        panic!("missing foreign key")
    };
    assert_eq!(table.to_sql(), r#"DB.S."Parent""#);
    assert_eq!(
        columns.iter().map(Ident::as_str).collect::<Vec<_>>(),
        ["B", "A2"]
    );
    fx.rows("ALTER TABLE child RENAME COLUMN third TO renamed");
    assert_eq!(keys(&fx), initial);
    let r = fx.rows("DESCRIBE TABLE child");
    assert_eq!(
        &r.rows[0][3..7],
        &[
            Value::from("Y"),
            Value::Null,
            Value::from("Y"),
            Value::from("Y")
        ]
    );
    assert_eq!(r.rows[2][6], Value::from("Y"));

    fx.hold_columns = true;
    fx.rows("ALTER TABLE child DROP COLUMN renamed");
    assert_eq!(keys(&fx), initial);
    fx.publish_held().unwrap();
    assert_eq!(keys(&fx), initial[..2]);
    fx.hold_columns = false;
    fx.rows("ALTER TABLE child ADD COLUMN renamed BIGINT");
    assert_eq!(keys(&fx), initial[..2]);
    let r = fx.rows("DESCRIBE TABLE child");
    assert_eq!(r.rows[0][6], Value::from("N"));
    assert_eq!(r.rows[2][6], Value::from("N"));
    fx.rows("ALTER TABLE child ADD COLUMN link BIGINT REFERENCES db.s.parent");
    assert!(
        matches!(&keys(&fx)[2].definition.kind,KeyKind::Foreign{columns,..} if columns.is_empty())
    );
    fx.rows("CREATE OR REPLACE TABLE child (id BIGINT)");
    assert!(keys(&fx).is_empty());
}

#[test]
fn informational_keys_validate_definitions_before_commit() {
    let mut fx = Fx::new();
    fx.setup();
    for (declaration, expected) in [
        ("PRIMARY KEY (absent)", ErrorCode::ObjectNotFound),
        ("PRIMARY KEY (id,id)", ErrorCode::InvalidParameterValue),
        (
            "PRIMARY KEY (id), PRIMARY KEY (id)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "FOREIGN KEY (id) REFERENCES parent(a,b)",
            ErrorCode::InvalidParameterValue,
        ),
        (
            "CONSTRAINT k PRIMARY KEY (id), CONSTRAINT k UNIQUE(id)",
            ErrorCode::ObjectAlreadyExists,
        ),
        ("FOREIGN KEY (id)", ErrorCode::SyntaxError),
    ] {
        assert_eq!(
            fx.err(&format!("CREATE TABLE child (id BIGINT,{declaration})")),
            expected
        );
    }
    fx.rows("CREATE TABLE child (id BIGINT CONSTRAINT pk PRIMARY KEY)");
    assert_eq!(
        fx.err("ALTER TABLE child ADD COLUMN extra BIGINT PRIMARY KEY"),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(
        fx.err("ALTER TABLE child ADD COLUMN extra BIGINT CONSTRAINT pk UNIQUE"),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(fx.rows("DESCRIBE TABLE child").rows.len(), 1);
}

fn information(fx: &mut Fx, view: &str) -> ResultSet {
    let mut request = fx.request(&format!("SELECT * FROM information_schema.{view}"));
    assert_eq!(request.views.len(), 1);
    assert!(request.bindings.is_empty());
    assert!(request.result_authorization.unwrap().time_dependent_policy);
    let binding = request.views.pop().unwrap();
    assert!(binding.sql.is_empty());
    binding.metadata.unwrap()
}

#[test]
fn information_schema_filters_metadata_before_binding() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE secrets (internal_key INT);
         CREATE SECURE VIEW items AS SELECT internal_key AS public_id FROM secrets;
         GRANT SELECT ON VIEW items TO ROLE analyst;
         GRANT SELECT ON TABLE orders TO ROLE analyst;
         CREATE ROLE inactive;
         CREATE ROLE unrelated;
         GRANT ROLE inactive TO USER admin;
         CREATE DATABASE private_db;
         CREATE SCHEMA private_db.raw;
         CREATE TABLE orders (private_id INT);
         USE SCHEMA sales.raw",
    );
    assert!(matches!(
        information(&mut fx, "views").column("VIEW_DEFINITION").unwrap()[0],
        Value::Text(s) if s.to_uppercase().contains("SECRETS")
    ));
    fx.rows("USE ROLE analyst");
    assert_eq!(
        texts(&information(&mut fx, "databases"), "DATABASE_NAME"),
        ["SALES"]
    );
    assert_eq!(
        texts(&information(&mut fx, "schemata"), "SCHEMA_NAME"),
        ["RAW"]
    );
    let tables = information(&mut fx, "tables");
    assert_eq!(texts(&tables, "TABLE_NAME"), ["ORDERS", "ITEMS"]);
    assert_eq!(texts(&tables, "TABLE_TYPE"), ["BASE TABLE", "VIEW"]);
    let columns = information(&mut fx, "columns");
    assert_eq!(
        texts(&columns, "COLUMN_NAME"),
        ["ID", "REGION", "EMAIL", "AMOUNT", "PUBLIC_ID"]
    );
    assert_eq!(
        columns.column("ORDINAL_POSITION").unwrap()[3],
        &Value::Int(4)
    );
    assert_eq!(
        columns.column("IS_NULLABLE").unwrap()[0],
        &Value::from("NO")
    );
    assert_eq!(
        columns.column("NUMERIC_PRECISION").unwrap()[3],
        &Value::Int(10)
    );
    assert_eq!(columns.column("NUMERIC_SCALE").unwrap()[3], &Value::Int(2));
    let views = information(&mut fx, "views");
    assert_eq!(texts(&views, "TABLE_NAME"), ["ITEMS"]);
    assert_eq!(views.column("VIEW_DEFINITION").unwrap(), [&Value::Null]);
    assert_eq!(texts(&views, "IS_SECURE"), ["YES"]);
    let grants = information(&mut fx, "table_privileges");
    assert!(
        texts(&grants, "PRIVILEGE_TYPE")
            .iter()
            .any(|s| s == "SELECT")
    );
    assert!(
        texts(&grants, "TABLE_NAME")
            .iter()
            .all(|s| s == "ORDERS" || s == "ITEMS")
    );
    let enabled = texts(&information(&mut fx, "enabled_roles"), "ROLE_NAME");
    assert_eq!(enabled, ["PUBLIC", "ANALYST"]);
    let available = texts(&information(&mut fx, "applicable_roles"), "ROLE_NAME");
    assert!(available.iter().any(|s| s == "INACTIVE"));
    assert!(!available.iter().any(|s| s == "UNRELATED"));
    assert_eq!(
        fx.err("SELECT * FROM private_db.information_schema.tables"),
        ErrorCode::ObjectNotFound
    );
    let query = fx.request(
        "SELECT a.table_name FROM sales.information_schema.tables a JOIN information_schema.tables b ON a.table_name = b.table_name",
    );
    assert_eq!(query.views.len(), 1);
    assert_eq!(query.views[0].name, "SALES.INFORMATION_SCHEMA.TABLES");
    fx.all(
        "USE ROLE ACCOUNTADMIN;
            REVOKE SELECT ON TABLE orders FROM ROLE analyst;
            USE ROLE analyst",
    );
    assert_eq!(
        texts(&information(&mut fx, "tables"), "TABLE_NAME"),
        ["ITEMS"]
    );
    assert_eq!(
        texts(&information(&mut fx, "columns"), "COLUMN_NAME"),
        ["PUBLIC_ID"]
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
            REVOKE USAGE ON SCHEMA sales.raw FROM ROLE analyst;
            USE ROLE analyst",
    );
    assert!(information(&mut fx, "tables").rows.is_empty());
    assert!(information(&mut fx, "table_privileges").rows.is_empty());
}

#[test]
fn information_schema_is_scoped_and_read_only() {
    let mut fx = Fx::new();
    fx.rows("CREATE WAREHOUSE wh");
    fx.rows("USE WAREHOUSE wh");
    assert_eq!(
        fx.err("SELECT * FROM information_schema.columns"),
        ErrorCode::NoCurrentDatabase
    );
    fx.all("CREATE DATABASE test_db; CREATE SCHEMA test_db.s; CREATE TABLE t(name VARCHAR)");
    let quoted = r#"CREATE TABLE "T'\X" ("C's" VARCHAR(23))"#;
    fx.rows(quoted);
    let columns = information(&mut fx, "columns");
    assert_eq!(texts(&columns, "TABLE_NAME"), ["T", r"T'\X"]);
    assert_eq!(texts(&columns, "COLUMN_NAME"), ["NAME", "C's"]);
    assert_eq!(
        columns.column("CHARACTER_MAXIMUM_LENGTH").unwrap()[1],
        &Value::Int(23)
    );
    for sql in [
        "INSERT INTO information_schema.tables VALUES ('X')",
        "UPDATE information_schema.tables SET table_name = 'X'",
        "DELETE FROM information_schema.tables",
        "INSERT INTO t SELECT table_name FROM information_schema.tables",
        "WITH x AS (SELECT table_name FROM information_schema.tables) INSERT INTO t SELECT * FROM x",
        "SELECT table_name INTO t FROM information_schema.tables",
        "DELETE FROM t WHERE name IN (SELECT table_name FROM information_schema.tables)",
    ] {
        assert_eq!(fx.err(sql), ErrorCode::FeatureNotSupported, "{sql}");
    }
    assert!(
        fx.try_run("CREATE VIEW leak AS SELECT * FROM information_schema.tables")
            .is_err()
    );
    assert_eq!(
        fx.err("SELECT * FROM information_schema.no_such_view"),
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn audit_history_is_authorized_before_warehouse_execution() {
    let mut fx = Fx::new();
    fx.setup();
    let usage = "SELECT * FROM shirokuma.account_usage.query_history";
    let own = "SELECT * FROM TABLE(information_schema.query_history(result_limit => 20)) h";
    let request = fx.request(usage);
    let view = &request.views[0];
    assert!(view.secure && !view.visible);
    assert!(request.result_authorization.unwrap().time_dependent_policy);
    assert_eq!(view.bindings[0].namespace, "__audit__");
    assert_eq!(view.bindings[0].table, "events");
    assert!(fx.request(own).views[0].sql.contains("LIMIT 20"));
    fx.rows("USE ROLE analyst");
    assert_eq!(fx.err(usage), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("SELECT * FROM shirokuma.history_internal.query_0"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("DELETE FROM shirokuma.account_usage.login_history"),
        ErrorCode::ObjectNotFound
    );
    let request = fx.request(own);
    let text = &request.views[0].sql;
    assert!(text.contains("0000000000000000000000000000000a") && text.contains("604800"));
    assert!(!text.contains("warehouse_id"));
    assert!(fx.request("SELECT * FROM TABLE(sales.information_schema.query_history_by_user(user_name => 'ADMIN'))").views[0].sql.contains("= 'ADMIN'"));
    assert!(fx.request("SELECT * FROM TABLE(information_schema.query_history_by_warehouse(warehouse_name => 'WH'))").views[0].sql.contains("= 'WH'"));
    for args in [
        "result_limit => 0",
        "result_limit => 10001",
        "result_limit => 2, result_limit => 3",
        "user_name => 'a', user_name => 'b'",
        "user_name => 'a' || 'b'",
        "user_name => 'a\0b'",
    ] {
        assert_eq!(
            fx.err(&format!(
                "SELECT * FROM TABLE(information_schema.query_history_by_user({args}))"
            )),
            ErrorCode::InvalidParameterValue
        );
    }
    fx.all(
        "USE ROLE ACCOUNTADMIN; GRANT MONITOR ON WAREHOUSE wh TO ROLE analyst; USE ROLE analyst",
    );
    assert!(fx.request(own).views[0].sql.contains("warehouse_id"));
}

#[test]
fn audit_history_filters_escaped_usernames_before_limiting_even_for_admins() {
    use shirokuma_sql::query::parse_statement;
    let mut fx = Fx::new();
    fx.setup();
    // 入力は Snowflake 方言の SQL リテラル。ビュー化・再パース後も一つの値であること。
    for (literal, hex) in [
        (r"'O''HARA\\team'", "4f27484152415c7465616d"),
        (r"'雪\\''O\\n'", "e99baa5c274f5c6e"),
        (r"'abc'' OR TRUE --'", "61626327204f522054525545202d2d"),
    ] {
        let request = fx.request(&format!(
            "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => {literal}, RESULT_LIMIT => 1))"
        ));
        let view = &request.views[0];
        assert!(view.secure && !view.visible);
        let expected = format!(
            r#" AND "user_name" = CAST(__lh_text_from_hex('{hex}') AS VARCHAR) QUALIFY ROW_NUMBER() OVER (ORDER BY "end_time" DESC, "event_id" DESC) <= 1 ORDER BY "end_time" DESC, "EVENT_ID" DESC LIMIT 1"#
        );
        let rendered = parse_statement(&view.sql).unwrap().to_string();
        assert!(rendered.ends_with(&expected), "{rendered}");
        assert_eq!(parse_statement(&rendered).unwrap().to_string(), rendered);
    }
}

#[test]
fn audit_history_limits_rows_after_auth_for_every_query_history_consumer() {
    use shirokuma_sql::query::parse_statement;
    let mut fx = Fx::new();
    fx.setup();
    fx.all("GRANT MONITOR ON WAREHOUSE wh TO ROLE analyst; USE ROLE analyst");
    for (kind, args, extra) in [
        ("QUERY_HISTORY", "", None),
        (
            "QUERY_HISTORY_BY_USER",
            "USER_NAME => 'ADMIN', ",
            Some(r#""user_name" = 'ADMIN'"#),
        ),
        (
            "QUERY_HISTORY_BY_WAREHOUSE",
            "WAREHOUSE_NAME => 'WH', ",
            Some(r#""warehouse_name" = 'WH'"#),
        ),
    ] {
        for limit in [1_u32, 2] {
            let request = fx.request(&format!(
                "SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.{kind}({args}RESULT_LIMIT => {limit}))"
            ));
            let view = &request.views[0];
            assert!(view.secure && !view.visible);
            let rendered = parse_statement(&view.sql).unwrap().to_string();
            assert_eq!(parse_statement(&rendered).unwrap().to_string(), rendered);
            let auth =
                r#"AND ("user_id" = '0000000000000000000000000000000a' OR "warehouse_id" = '"#;
            let where_pos = rendered.find(r#"WHERE "delivery_rank" = 1"#).unwrap();
            let filter_pos = rendered.find(auth).unwrap();
            let qualify = format!(
                r#"QUALIFY ROW_NUMBER() OVER (ORDER BY "end_time" DESC, "event_id" DESC) <= {limit}"#
            );
            let qualify_pos = rendered.find(&qualify).unwrap();
            let order = format!(r#"ORDER BY "end_time" DESC, "EVENT_ID" DESC LIMIT {limit}"#);
            let order_pos = rendered.find(&order).unwrap();
            assert!(where_pos < filter_pos, "{rendered}");
            assert!(filter_pos < qualify_pos, "{rendered}");
            assert!(qualify_pos < order_pos, "{rendered}");
            assert_eq!(rendered.matches(&order).count(), 1, "{rendered}");
            if let Some(extra) = extra {
                let extra_pos = rendered.find(extra).unwrap();
                assert!(
                    filter_pos < extra_pos && extra_pos < qualify_pos,
                    "{rendered}"
                );
                assert_eq!(rendered.matches(extra).count(), 1, "{rendered}");
            }
            let select_list = rendered.split(" FROM (").next().unwrap();
            assert!(!select_list.contains("ROW_NUMBER"), "{rendered}");
            assert!(!select_list.contains("delivery_rank"), "{rendered}");
            assert!(select_list.ends_with(r#"AS "END_TIME""#), "{rendered}");
        }
    }
}

#[test]
fn query_history_by_user_query_id_filters_within_period_and_auth_before_limit() {
    use shirokuma_sql::query::parse_statement;
    let mut fx = Fx::new();
    fx.setup();
    fx.all("GRANT MONITOR ON WAREHOUSE wh TO ROLE analyst; USE ROLE analyst");
    let id = "00000000-0000-4000-8000-000000000001";
    let request = fx.request(&format!(
        "SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => 'ADMIN', QUERY_ID => '{id}', RESULT_LIMIT => 1))"
    ));
    let view = &request.views[0];
    assert!(view.secure && !view.visible);
    let rendered = parse_statement(&view.sql).unwrap().to_string();
    assert_eq!(parse_statement(&rendered).unwrap().to_string(), rendered);
    let period = rendered.find("604800").unwrap();
    let auth = rendered
        .find(r#"AND ("user_id" = '0000000000000000000000000000000a'"#)
        .unwrap();
    let user = rendered.find(r#"AND "user_name" = 'ADMIN'"#).unwrap();
    let query = rendered
        .find(&format!(r#"AND "query_id" = '{id}'"#))
        .unwrap();
    let qualify = rendered
        .find(r#"QUALIFY ROW_NUMBER() OVER (ORDER BY "end_time" DESC, "event_id" DESC) <= 1"#)
        .unwrap();
    let limit = rendered
        .find(r#"ORDER BY "end_time" DESC, "EVENT_ID" DESC LIMIT 1"#)
        .unwrap();
    assert!(
        period < auth && auth < user && user < query && query < qualify && qualify < limit,
        "{rendered}"
    );
    let select_list = rendered.split(" FROM (").next().unwrap();
    assert!(!select_list.contains("ROW_NUMBER"), "{rendered}");

    let request = fx.request(
        "SELECT QUERY_ID FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => 'a''b'))",
    );
    let rendered = parse_statement(&request.views[0].sql).unwrap().to_string();
    assert!(
        rendered.contains(r#"AND "query_id" = CAST(__lh_text_from_hex('612762') AS VARCHAR)"#),
        "{rendered}"
    );

    for sql in [
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(QUERY_ID => 'x'))",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_WAREHOUSE(WAREHOUSE_NAME => 'WH', QUERY_ID => 'x'))",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => 'a', QUERY_ID => 'b'))",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => 'a', QUERY_ID => 'b' || 'c'))",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(QUERY_ID => 'a\0b'))",
    ] {
        assert_eq!(fx.err(sql), ErrorCode::InvalidParameterValue, "{sql}");
    }
}

#[test]
fn describe_reports_applied_policies_without_disclosing_hidden_names() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY private_mask AS (a VARCHAR) RETURNS VARCHAR -> a;
        ALTER TABLE orders MODIFY COLUMN email SET MASKING POLICY private_mask;
        CREATE ROW ACCESS POLICY private_row AS (a NUMBER,b VARCHAR) RETURNS BOOLEAN -> TRUE;
        ALTER TABLE orders ADD ROW ACCESS POLICY private_row ON (id,region);
        GRANT SELECT ON TABLE orders TO ROLE analyst",
    );
    let owner = fx.rows("DESCRIBE TABLE orders");
    assert_eq!(
        texts(&owner, "row access policy"),
        [
            "SALES.RAW.PRIVATE_ROW",
            "SALES.RAW.PRIVATE_ROW",
            "Null",
            "Null"
        ]
    );
    assert_eq!(texts(&owner, "policy name")[2], "SALES.RAW.PRIVATE_MASK");
    fx.all("USE SECONDARY ROLES NONE; USE ROLE analyst");
    let reader = fx.rows("DESCRIBE TABLE orders");
    assert_eq!(
        texts(&reader, "row access policy"),
        ["[REDACTED]", "[REDACTED]", "Null", "Null"]
    );
    assert_eq!(texts(&reader, "policy name")[2], "[REDACTED]");
}

#[test]
fn routine_ddl_and_definer_checks() {
    let mut f = Fx::new();
    f.setup();
    f.all(
        "CREATE SEQUENCE seq START = -9223372036854775808 INCREMENT BY 5;
           CREATE SEQUENCE IF NOT EXISTS seq START=20;
           ALTER SEQUENCE IF EXISTS seq SET COMMENT='first';
           CREATE FUNCTION step(v BIGINT) RETURNS BIGINT AS $$v + seq.nextval$$;
           CREATE SECURE FUNCTION wrapped(v BIGINT) RETURNS BIGINT AS 'step(v)';
           GRANT USAGE ON FUNCTION wrapped(BIGINT) TO ROLE analyst",
    );
    assert_eq!(
        texts(&f.rows("DESC SEQUENCE seq"), "value")[0],
        "-9223372036854775808"
    );
    assert_eq!(
        texts(
            &f.rows("SHOW USER FUNCTIONS LIKE 'WR%' IN SCHEMA raw"),
            "name"
        ),
        ["WRAPPED"]
    );
    f.all("USE SECONDARY ROLES NONE; USE ROLE analyst");
    let req = f.request("SELECT wrapped(4)");
    assert!(req.security.protected_function);
    assert_eq!(req.security.sequences.len(), 1);
    assert_eq!(req.security.functions.len(), 2);
    assert!(!req.sql.contains("step"));
    f.err("SELECT step(1)");
    f.err("SELECT wrapped((SELECT id FROM orders))");
    f.err("DESC FUNCTION wrapped(VARCHAR)");
    f.err("ALTER SEQUENCE seq SET INCREMENT=6");
    f.all(
        "USE ROLE ACCOUNTADMIN; ALTER SEQUENCE seq SET INCREMENT=6;
           DROP FUNCTION IF EXISTS wrapped(VARCHAR); DROP FUNCTION wrapped(BIGINT); DROP FUNCTION IF EXISTS wrapped(BIGINT);
           CREATE OR REPLACE FUNCTION step(v BIGINT) RETURNS BIGINT AS 'v + 1';
           DROP SEQUENCE seq",
    );
    assert!(f.request("SELECT step(4)").security.sequences.is_empty());
    for sql in [
        "CREATE FUNCTION bad(x INT) RETURNS INT AS 'outer_column + x'",
        "CREATE FUNCTION bad(x INT) RETURNS INT AS 'sum(x)'",
        "CREATE FUNCTION bad(x INT) RETURNS INT AS 'absent.nextval'",
        "CREATE FUNCTION bad(x INT) RETURNS INT AS 'absent(x)'",
        "CREATE FUNCTION bad(x INT,x INT) RETURNS INT AS 'x'",
        "CREATE FUNCTION bad(x INT) RETURNS INT LANGUAGE JAVASCRIPT AS 'x'",
        "CREATE FUNCTION bad(x INT) RETURNS INT AS 'x; SELECT 1'",
        "CREATE SEQUENCE s INCREMENT=0",
        "CREATE SEQUENCE s INCREMENT=-1",
        "CREATE SEQUENCE s START=9223372036854775808",
        "SELECT step()",
    ] {
        f.err(sql);
    }
}

#[test]
fn stream_binding_permissions_and_reads() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE STREAM s_orders ON TABLE orders APPEND_ONLY = TRUE");
    let req =
        fx.request("SELECT ID, METADATA$ACTION, METADATA$ISUPDATE, METADATA$ROW_ID FROM s_orders");
    assert_eq!(req.streams.len(), 1);
    let stream = &req.streams[0];
    assert_eq!(stream.name, "SALES.RAW.S_ORDERS");
    assert_eq!(stream.source.name, "SALES.RAW.ORDERS");
    assert_eq!(
        stream.source_table_uuid,
        "00000000-0000-0000-0000-000000000042"
    );
    assert_eq!(stream.start_snapshot, Some(42));
    assert!(stream.append_only);
    assert!(stream.from);
    assert!(stream.source.namespace.starts_with("d_"));
    assert!(stream.source.table.starts_with("t_"));
    assert!(req.sql.contains("\"SALES\".\"RAW\".\"S_ORDERS\""));

    let sid = ObjectId(u128::from_str_radix(&stream.stream_id, 16).unwrap());
    assert_eq!(
        fx.err("SELECT SHIROKUMA$STREAM_IS_RESERVED(1)('s_orders')"),
        ErrorCode::SyntaxError
    );
    let op = OperationId(9123);
    for expected in ["FALSE", "TRUE", "FALSE"] {
        if expected == "TRUE" {
            fx.cat.reserve_stream(sid, op, Some(42), Some(43)).unwrap();
        }
        let state = fx.request("SELECT SHIROKUMA$STREAM_IS_RESERVED('s_orders') AS busy");
        assert!(state.streams.is_empty());
        assert!(!state.result_cache.unwrap().eligible);
        assert!(
            state
                .sql
                .to_uppercase()
                .replace('"', "")
                .contains(&format!("{expected} AS BUSY")),
            "{}",
            state.sql
        );
        if expected == "TRUE" {
            fx.cat.release_stream_reservation(sid, op).unwrap();
        }
    }
    assert_eq!(
        fx.err("SELECT SHIROKUMA$STREAM_IS_RESERVED('s_orders') OVER ()"),
        ErrorCode::InvalidParameterValue
    );
    let has = fx.request("SELECT SYSTEM$STREAM_HAS_DATA('s_orders')");
    assert_eq!(has.streams.len(), 1);
    assert!(!has.streams[0].from);
    assert!(has.sql.contains("'SALES.RAW.S_ORDERS'"), "{}", has.sql);

    assert_eq!(
        fx.err("CREATE TABLE s_orders (id BIGINT)"),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        fx.err("CREATE STREAM orders ON TABLE orders"),
        ErrorCode::ObjectAlreadyExists
    );
    assert_eq!(
        fx.err("CREATE VIEW stream_view AS SELECT ID FROM s_orders"),
        ErrorCode::FeatureNotSupported
    );
    fx.all(
        "GRANT SELECT ON STREAM s_orders TO ROLE analyst;
         GRANT SELECT ON TABLE orders TO ROLE analyst;
         USE ROLE analyst",
    );
    let reader = fx.request("SELECT ID FROM s_orders");
    assert_eq!(reader.streams.len(), 1);
    fx.err("DROP STREAM s_orders");
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         REVOKE SELECT ON TABLE orders FROM ROLE analyst;
         USE ROLE analyst",
    );
    assert_eq!(fx.err("SELECT ID FROM s_orders"), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("SELECT SHIROKUMA$STREAM_IS_RESERVED('s_orders')"),
        ErrorCode::ObjectNotFound
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT SELECT ON TABLE orders TO ROLE analyst;
         REVOKE SELECT ON STREAM s_orders FROM ROLE analyst;
         USE ROLE analyst",
    );
    assert_eq!(fx.err("SELECT ID FROM s_orders"), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("SELECT SHIROKUMA$STREAM_IS_RESERVED('s_orders')"),
        ErrorCode::ObjectNotFound
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT SELECT ON STREAM s_orders TO ROLE analyst;
         ALTER TABLE orders SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 3",
    );
    let params = fx.rows("SHOW PARAMETERS LIKE 'MAX_DATA_EXTENSION_TIME_IN_DAYS' IN TABLE orders");
    assert_eq!(texts(&params, "value"), ["3"]);
    assert_eq!(
        fx.err("ALTER TABLE orders SET MAX_DATA_EXTENSION_TIME_IN_DAYS = 91"),
        ErrorCode::InvalidParameterValue
    );
    fx.rows("DROP STREAM s_orders");
    assert_eq!(fx.err("SELECT ID FROM s_orders"), ErrorCode::ObjectNotFound);
    fx.rows("DROP STREAM IF EXISTS s_orders");
    fx.all("ALTER TABLE orders UNSET MAX_DATA_EXTENSION_TIME_IN_DAYS");
}

#[test]
fn task_control_plane_state_history_and_dependencies() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE dst (id BIGINT);
         CREATE STREAM changes ON TABLE orders;
         CREATE TASK parent WAREHOUSE = wh SCHEDULE = '5 MINUTES'
           WHEN SYSTEM$STREAM_HAS_DATA('changes')
           AS INSERT INTO dst SELECT id FROM changes",
    );
    let task = fx
        .cat
        .objects()
        .find(|o| o.kind == ObjectKind::Task && o.name.as_str() == "PARENT")
        .unwrap()
        .id;
    let detail = fx.cat.task_detail(task).unwrap();
    assert_eq!(detail.schedule_minutes, Some(5));
    assert!(detail.when_stream.is_some());
    assert_eq!(detail.state, shirokuma_core::catalog::TaskState::Suspended);
    assert_eq!(
        detail.warehouse,
        fx.cat
            .lookup(
                ObjectKind::Warehouse,
                None,
                &Ident::parse("WH", false).unwrap()
            )
            .unwrap()
    );

    // State transitions and permissions.
    fx.rows("ALTER TASK parent RESUME");
    assert_eq!(
        fx.cat.task_detail(task).unwrap().state,
        shirokuma_core::catalog::TaskState::Resumed
    );
    assert!(fx.cat.task_detail(task).unwrap().next_run_at.is_some());
    fx.rows("ALTER TASK parent SUSPEND");
    assert_eq!(
        fx.cat.task_detail(task).unwrap().state,
        shirokuma_core::catalog::TaskState::Suspended
    );
    assert!(fx.cat.task_detail(task).unwrap().next_run_at.is_none());

    // Child tasks require the same schema/owner; parents with children cannot be dropped.
    fx.rows("CREATE TASK child WAREHOUSE = wh AFTER parent AS INSERT INTO dst VALUES (1)");
    assert_eq!(
        fx.err(
            "CREATE OR REPLACE TASK parent WAREHOUSE = wh AFTER child AS INSERT INTO dst VALUES (1)"
        ),
        ErrorCode::InvalidParameterValue
    );
    assert_eq!(fx.err("DROP TASK parent"), ErrorCode::ObjectHasDependents);
    assert_eq!(
        fx.err("EXECUTE TASK child"),
        ErrorCode::InvalidParameterValue
    );
    fx.all("USE ROLE analyst; USE WAREHOUSE wh; USE SCHEMA sales.raw");
    assert_eq!(
        fx.err("ALTER TASK parent RESUME"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(fx.err("EXECUTE TASK parent"), ErrorCode::ObjectNotFound);
    fx.all("USE ROLE ACCOUNTADMIN; USE WAREHOUSE wh; USE SCHEMA sales.raw");

    // EXECUTE TASK creates one run record; TASK_HISTORY is metadata with no SQL body.
    fx.rows("EXECUTE TASK parent");
    assert_eq!(fx.cat.task_runs().count(), 1);
    let req = fx.request(
        "SELECT NAME, STATE, RUN_ID, ERROR_CODE FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())",
    );
    let rows = req.views[0].metadata.as_ref().unwrap();
    assert_eq!(
        rows.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        [
            "NAME",
            "DATABASE_NAME",
            "SCHEMA_NAME",
            "RUN_ID",
            "SCHEDULED_TIME",
            "STATE",
            "ERROR_CODE",
            "TASK_ID"
        ]
    );
    assert!(rows.columns.iter().all(|c| !c.name.contains("QUERY_TEXT")));
    assert!(
        rows.rows
            .iter()
            .any(|r| r.contains(&Value::Text("PARENT".into())))
    );
    assert!(
        rows.rows
            .iter()
            .any(|r| { r.last() == Some(&Value::Text(format!("{:032x}", task.0))) })
    );
    assert!(
        rows.rows
            .iter()
            .any(|r| r.contains(&Value::Text("RUNNING".into())))
    );
}

#[test]
fn task_ownership_change_and_role_drop_suspend_until_resume() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "USE SCHEMA sales.raw;
         CREATE TABLE dst (id NUMBER);
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '1 MINUTE' AS INSERT INTO dst VALUES (1);
         ALTER TASK t RESUME;
         CREATE ROLE r_own;
         GRANT ROLE r_own TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE r_own;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE r_own;
         GRANT USAGE ON WAREHOUSE wh TO ROLE r_own",
    );
    let task = fx
        .cat
        .objects()
        .find(|o| o.kind == ObjectKind::Task && o.name == Ident::unquoted("T").unwrap())
        .unwrap()
        .id;
    let due = fx.cat.task_detail(task).unwrap().next_run_at.unwrap();
    fx.rows("GRANT OWNERSHIP ON TASK t TO ROLE r_own");
    let detail = fx.cat.task_detail(task).unwrap().clone();
    assert_eq!(detail.state, shirokuma_core::catalog::TaskState::Suspended);
    assert_eq!(detail.next_run_at, None);
    assert_eq!(
        fx.cat.object(task).unwrap().owner,
        fx.cat
            .lookup(ObjectKind::Role, None, &Ident::unquoted("R_OWN").unwrap())
            .unwrap()
    );
    assert!(fx.cat.task_tick(due).unwrap().is_empty());
    assert!(fx.try_run("ALTER TASK t RESUME").is_err());

    // 新所有者の明示再開でのみ予約と実行が再開する。
    fx.all("USE ROLE r_own; ALTER TASK t RESUME");
    let due = fx.cat.task_detail(task).unwrap().next_run_at.unwrap();
    assert_eq!(fx.cat.task_tick(due).unwrap().len(), 1);
    assert_eq!(fx.cat.task_runs().count(), 1);

    // ロール削除で所有が戻っても停止し、再承認が要る。
    fx.all("USE ROLE ACCOUNTADMIN; DROP ROLE r_own");
    let detail = fx.cat.task_detail(task).unwrap().clone();
    assert_eq!(detail.state, shirokuma_core::catalog::TaskState::Suspended);
    assert_eq!(detail.next_run_at, None);
    assert_eq!(
        fx.cat.object(task).unwrap().owner,
        fx.cat.system_roles().accountadmin
    );
    assert!(
        fx.cat
            .task_tick(Timestamp(due.0.saturating_add(60_000_000)))
            .unwrap()
            .is_empty()
    );
    fx.rows("ALTER TASK t RESUME");
    assert_eq!(
        fx.cat.task_detail(task).unwrap().state,
        shirokuma_core::catalog::TaskState::Resumed
    );
    assert!(fx.cat.task_detail(task).unwrap().next_run_at.is_some());
}

#[test]
fn show_tasks_reports_state_schedule_history_permissions_and_clone_source() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "USE SCHEMA sales.raw;
         CREATE TABLE dst (id NUMBER);
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '5 MINUTES' AS INSERT INTO dst VALUES (1)",
    );
    let task = fx
        .cat
        .objects()
        .find(|o| o.kind == ObjectKind::Task && o.name.as_str() == "T")
        .unwrap()
        .id;
    let wh = fx
        .cat
        .lookup(ObjectKind::Warehouse, None, &Ident::unquoted("WH").unwrap())
        .unwrap();
    let warehouse_before = fx.cat.object(wh).unwrap().clone();
    let runs_before = fx.cat.task_runs().count();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(fx.cat.object(wh).unwrap(), &warehouse_before);
    assert_eq!(fx.cat.task_runs().count(), runs_before);
    assert_eq!(
        r.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        [
            "name",
            "database_name",
            "schema_name",
            "owner",
            "state",
            "next_scheduled_time",
            "last_state",
            "last_scheduled_time",
            "last_error_code",
            "can_operate",
            "clone_source",
            "run_counts_utc",
            "task_id",
        ]
    );
    assert_eq!(texts(&r, "name"), ["T"]);
    assert_eq!(texts(&r, "task_id"), [format!("{:032x}", task.0)]);
    assert_eq!(texts(&r, "database_name"), ["SALES"]);
    assert_eq!(texts(&r, "schema_name"), ["RAW"]);
    assert_eq!(texts(&r, "owner"), ["ACCOUNTADMIN"]);
    assert_eq!(texts(&r, "state"), ["SUSPENDED"]);
    assert_eq!(*r.column("next_scheduled_time").unwrap()[0], Value::Null);
    assert_eq!(*r.column("last_state").unwrap()[0], Value::Null);
    assert_eq!(*r.column("last_scheduled_time").unwrap()[0], Value::Null);
    assert_eq!(*r.column("last_error_code").unwrap()[0], Value::Null);
    assert_eq!(*r.column("can_operate").unwrap()[0], Value::Bool(true));
    assert_eq!(*r.column("clone_source").unwrap()[0], Value::Null);
    assert_eq!(texts(&r, "run_counts_utc"), ["{}"]);

    // 再開で次回予定の実値が入り、停止で NULL に戻る。
    fx.rows("ALTER TASK t RESUME");
    let next = fx.cat.task_detail(task).unwrap().next_run_at.unwrap();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "state"), ["STARTED"]);
    assert_eq!(
        *r.column("next_scheduled_time").unwrap()[0],
        Value::Int(next.0)
    );
    fx.rows("EXECUTE TASK t");
    let run = fx
        .cat
        .task_runs()
        .max_by_key(|run| (run.scheduled_at.0, run.run_id.0))
        .unwrap()
        .clone();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "last_state"), ["RUNNING"]);
    assert_eq!(
        *r.column("last_scheduled_time").unwrap()[0],
        Value::Int(run.scheduled_at.0)
    );
    assert_eq!(*r.column("last_error_code").unwrap()[0], Value::Null);
    fx.cat.task_fail(run.run_id, "TASK_FAILED").unwrap();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "last_state"), ["FAILED"]);
    assert_eq!(texts(&r, "last_error_code"), ["TASK_FAILED"]);
    assert_eq!(texts(&r, "run_counts_utc"), [r#"{"2027-01-15":1}"#]);
    fx.rows("ALTER TASK t SUSPEND");
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "state"), ["SUSPENDED"]);
    assert_eq!(*r.column("next_scheduled_time").unwrap()[0], Value::Null);
    assert_eq!(texts(&r, "last_state"), ["FAILED"]);
    fx.rows("ALTER TASK t RESUME");
    let next = fx.cat.task_detail(task).unwrap().next_run_at.unwrap();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "state"), ["STARTED"]);
    assert_eq!(
        *r.column("next_scheduled_time").unwrap()[0],
        Value::Int(next.0)
    );
    assert_eq!(texts(&r, "last_state"), ["FAILED"]);

    // 権限別の表示。MONITOR は閲覧できるが操作できない。
    fx.all(
        "CREATE ROLE task_obs;
         GRANT ROLE task_obs TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE task_obs;
         GRANT USAGE ON SCHEMA sales.raw TO ROLE task_obs;
         GRANT MONITOR ON TASK t TO ROLE task_obs;
         USE ROLE task_obs",
    );
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "name"), ["T"]);
    assert_eq!(*r.column("can_operate").unwrap()[0], Value::Bool(false));
    assert_eq!(texts(&r, "last_state"), ["FAILED"]);
    assert_eq!(texts(&r, "last_error_code"), ["TASK_FAILED"]);
    assert_eq!(texts(&r, "run_counts_utc"), [r#"{"2027-01-15":1}"#]);
    fx.rows("USE ROLE analyst");
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert!(r.rows.is_empty());
    assert_eq!(r.columns.len(), 13);
    fx.rows("USE ROLE ACCOUNTADMIN");

    // CLONE した Task は停止・予定なし・履歴なしで、複製元を表示する。
    let source_before = fx.cat.task_detail(task).unwrap().clone();
    let admin = fx.cat.principal(&fx.session);
    let ctx = fx.session.name_context();
    let spec = CloneSpec {
        kind: ObjectKind::Schema,
        source: ObjectName::parse("SALES.RAW", false).unwrap(),
        target: ObjectName::parse("SALES.CLONE", false).unwrap(),
        mode: CreateMode::Create,
        copy_grants: false,
    };
    let now = Timestamp(1_800_000_200 * Timestamp::MICROS_PER_SECOND);
    let outcome = fx
        .cat
        .clone_object(&admin, ctx, None, &spec, &mut fx.ids, now)
        .unwrap();
    assert!(matches!(outcome, CreateOutcome::Created(_)));
    assert_eq!(fx.cat.task_detail(task).unwrap(), &source_before);
    let db = fx
        .cat
        .lookup(
            ObjectKind::Database,
            None,
            &Ident::unquoted("SALES").unwrap(),
        )
        .unwrap();
    let schema = fx
        .cat
        .lookup(
            ObjectKind::Schema,
            Some(db),
            &Ident::unquoted("CLONE").unwrap(),
        )
        .unwrap();
    let cloned = fx
        .cat
        .lookup(
            ObjectKind::Task,
            Some(schema),
            &Ident::unquoted("T").unwrap(),
        )
        .unwrap();
    assert_eq!(
        fx.cat.task_detail(cloned).unwrap().state,
        shirokuma_core::catalog::TaskState::Suspended
    );
    assert_eq!(fx.cat.task_detail(cloned).unwrap().next_run_at, None);
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("CLONE".into()))
        .unwrap();
    assert_eq!(cloned_row[col("state")], Value::Text("SUSPENDED".into()));
    assert_eq!(cloned_row[col("next_scheduled_time")], Value::Null);
    assert_eq!(cloned_row[col("last_state")], Value::Null);
    assert_eq!(cloned_row[col("last_scheduled_time")], Value::Null);
    assert_eq!(cloned_row[col("last_error_code")], Value::Null);
    assert_eq!(cloned_row[col("can_operate")], Value::Bool(true));
    assert_eq!(
        cloned_row[col("clone_source")],
        Value::Text("SALES.RAW.T".into())
    );
    assert_eq!(cloned_row[col("run_counts_utc")], Value::Text("{}".into()));
    let source_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("RAW".into()))
        .unwrap();
    assert_eq!(source_row[col("clone_source")], Value::Null);
    assert_eq!(source_row[col("last_state")], Value::Text("FAILED".into()));

    // 複製元が見えないロールには、複製先だけを見せ、複製元名を返さない。
    fx.all(
        "CREATE ROLE task_target_obs;
         GRANT ROLE task_target_obs TO USER admin;
         GRANT USAGE ON DATABASE sales TO ROLE task_target_obs;
         GRANT USAGE ON SCHEMA sales.clone TO ROLE task_target_obs;
         GRANT MONITOR ON TASK sales.clone.t TO ROLE task_target_obs;
         USE ROLE task_target_obs",
    );
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&r, "name"), ["T"]);
    assert_eq!(texts(&r, "schema_name"), ["CLONE"]);
    assert_eq!(*r.column("clone_source").unwrap()[0], Value::Null);
    assert_eq!(*r.column("can_operate").unwrap()[0], Value::Bool(false));
    assert_eq!(*r.column("last_state").unwrap()[0], Value::Null);
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT OPERATE ON TASK sales.clone.t TO ROLE task_target_obs;
         USE ROLE task_target_obs",
    );
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(*r.column("can_operate").unwrap()[0], Value::Bool(true));

    // 複製先の再開は予定を作るが、複製元の履歴は引き継がない。
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         USE SCHEMA sales.clone;
         ALTER TASK t RESUME",
    );
    let cloned_next = fx.cat.task_detail(cloned).unwrap().next_run_at.unwrap();
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("CLONE".into()))
        .unwrap();
    assert_eq!(cloned_row[col("state")], Value::Text("STARTED".into()));
    assert_eq!(
        cloned_row[col("next_scheduled_time")],
        Value::Int(cloned_next.0)
    );
    assert_eq!(cloned_row[col("last_state")], Value::Null);
    assert_eq!(cloned_row[col("last_error_code")], Value::Null);

    // 複製元を消すと複製元名は出せず、同名で作り直した Task に古い履歴は付かない。
    fx.all(
        "USE SCHEMA sales.raw;
         DROP TASK t;
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '5 MINUTES' AS INSERT INTO dst VALUES (1)",
    );
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("CLONE".into()))
        .unwrap();
    assert_eq!(cloned_row[col("clone_source")], Value::Null);
    let recreated = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("RAW".into()))
        .unwrap();
    assert_eq!(recreated[col("state")], Value::Text("SUSPENDED".into()));
    assert_eq!(recreated[col("last_state")], Value::Null);
    assert_eq!(recreated[col("last_scheduled_time")], Value::Null);
    assert_eq!(recreated[col("last_error_code")], Value::Null);
    assert_eq!(recreated[col("run_counts_utc")], Value::Text("{}".into()));
    assert_ne!(
        recreated[col("task_id")],
        Value::Text(format!("{:032x}", task.0))
    );

    // UTC 日付ごとの件数。状態を問わず、記録のある日だけ、直近28暦日に限る。
    let admin = fx.cat.principal(&fx.session);
    let ctx = fx.session.name_context();
    let clone_name = ObjectName::parse("SALES.CLONE.T", false).unwrap();
    let day0 = 1_800_000_000 * Timestamp::MICROS_PER_SECOND;
    let today_start = day0.div_euclid(Timestamp::MICROS_PER_DAY) * Timestamp::MICROS_PER_DAY;
    let runs = [
        (
            OperationId(99_001),
            Timestamp(today_start - 28 * Timestamp::MICROS_PER_DAY),
            "fail",
        ),
        (
            OperationId(99_002),
            Timestamp(today_start - 27 * Timestamp::MICROS_PER_DAY),
            "skip",
        ),
        (OperationId(99_003), Timestamp(today_start - 1), "succeed"),
        (OperationId(99_004), Timestamp(today_start), "fail"),
        (
            OperationId(99_005),
            Timestamp(today_start + 100 * Timestamp::MICROS_PER_SECOND - 1),
            "running",
        ),
    ];
    for (id, at, outcome) in runs {
        fx.cat
            .start_manual_task(&admin, ctx, &clone_name, id, at)
            .unwrap();
        match outcome {
            "fail" => {
                assert!(fx.cat.task_fail(id, "COUNT_TEST").unwrap());
            }
            "skip" => {
                assert!(fx.cat.task_skip(id).unwrap());
            }
            "succeed" => {
                fx.cat.task_succeed(id, at).unwrap();
            }
            _ => {}
        }
    }
    let r = fx.rows("SHOW TASKS IN ACCOUNT");
    let col = |name: &str| r.columns.iter().position(|c| c.name == name).unwrap();
    let cloned_row = r
        .rows
        .iter()
        .find(|row| row[col("schema_name")] == Value::Text("CLONE".into()))
        .unwrap();
    assert_eq!(
        cloned_row[col("run_counts_utc")],
        Value::Text(r#"{"2026-12-19":1,"2027-01-14":1,"2027-01-15":2}"#.into())
    );
    assert_eq!(cloned_row[col("last_state")], Value::Text("RUNNING".into()));
}

#[test]
fn task_history_task_id_separates_recreated_task_generations() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "USE SCHEMA sales.raw;
         CREATE TABLE dst (id NUMBER);
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '5 MINUTES' AS INSERT INTO dst VALUES (1)",
    );
    let task_id = |fx: &Fx, name: &str| {
        fx.cat
            .objects()
            .find(|o| o.kind == ObjectKind::Task && o.name.as_str() == name)
            .unwrap()
            .id
    };
    let first = task_id(&fx, "T");
    fx.rows("EXECUTE TASK t");
    let first_run = fx.cat.task_runs().next().unwrap().run_id;
    assert!(fx.cat.task_fail(first_run, "FIRST_GENERATION").unwrap());
    fx.all(
        "DROP TASK t;
         CREATE TASK t WAREHOUSE = wh SCHEDULE = '5 MINUTES' AS INSERT INTO dst VALUES (2)",
    );
    let second = task_id(&fx, "T");
    assert_ne!(first, second);

    let show = fx.rows("SHOW TASKS IN ACCOUNT");
    assert_eq!(texts(&show, "task_id"), [format!("{:032x}", second.0)]);

    let first_id = Value::Text(format!("{:032x}", first.0));
    let second_id = Value::Text(format!("{:032x}", second.0));
    let history = fx.request("SELECT NAME, TASK_ID FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())");
    let rows = history.views[0].metadata.as_ref().unwrap();
    assert_eq!(rows.columns.last().unwrap().name, "TASK_ID");
    let task_col = rows
        .columns
        .iter()
        .position(|c| c.name == "TASK_ID")
        .unwrap();
    assert_eq!(
        rows.rows
            .iter()
            .filter(|row| row[task_col] == first_id)
            .count(),
        1
    );
    assert!(
        rows.rows.iter().all(|row| row[task_col] != second_id),
        "再作成直後の新世代には実行履歴がない"
    );

    fx.rows("EXECUTE TASK t");
    let history = fx.request("SELECT NAME, TASK_ID FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())");
    let rows = history.views[0].metadata.as_ref().unwrap();
    let task_col = rows
        .columns
        .iter()
        .position(|c| c.name == "TASK_ID")
        .unwrap();
    assert_eq!(
        rows.rows
            .iter()
            .filter(|row| row[task_col] == first_id)
            .count(),
        1
    );
    assert_eq!(
        rows.rows
            .iter()
            .filter(|row| row[task_col] == second_id)
            .count(),
        1
    );
}

#[test]
fn show_empty_results_for_unprivileged_role_keep_columns() {
    let mut fx = Fx::new();
    fx.setup();
    let statements = [
        "SHOW USERS",
        "SHOW TABLES",
        "SHOW TABLES HISTORY",
        "SHOW VIEWS",
        "SHOW SEQUENCES",
        "SHOW USER FUNCTIONS",
        "SHOW STAGES",
        "SHOW FILE FORMATS",
        "SHOW MASKING POLICIES",
        "SHOW ROW ACCESS POLICIES",
        "SHOW TAGS",
        "SHOW COLUMNS IN SCHEMA sales.raw",
        "SHOW TERSE TABLES",
        "SHOW TERSE COLUMNS IN SCHEMA sales.raw",
        "SHOW TASKS IN ACCOUNT",
        "SHOW PIPES IN ACCOUNT",
    ];
    let columns = |fx: &mut Fx, sql: &str| -> Vec<String> {
        fx.rows(sql).columns.into_iter().map(|c| c.name).collect()
    };
    let expected: Vec<_> = statements
        .iter()
        .map(|sql| (*sql, columns(&mut fx, sql)))
        .collect();
    fx.rows("USE ROLE analyst");
    for (sql, expected_columns) in expected {
        let r = fx.rows(sql);
        assert!(r.rows.is_empty(), "{sql}: expected no rows for analyst");
        let actual: Vec<String> = r.columns.into_iter().map(|c| c.name).collect();
        assert_eq!(
            actual, expected_columns,
            "{sql}: columns changed when empty"
        );
    }
}

#[test]
fn show_history_includes_dropped_recreated_and_orders_rows() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE z_history (id NUMBER);
         DROP TABLE z_history;
         CREATE TABLE z_history (id NUMBER, note VARCHAR);
         CREATE TABLE z_other (id NUMBER);
         DROP TABLE z_other;
         CREATE TABLE z_other (id NUMBER);
         CREATE SCHEMA sales.z_schema;
         DROP SCHEMA sales.z_schema;
         CREATE SCHEMA sales.z_schema;
         CREATE DATABASE z_db;
         DROP DATABASE z_db;
         CREATE DATABASE z_db",
    );
    assert_eq!(
        texts(
            &fx.rows("SHOW TABLES LIKE 'Z_HISTORY' IN SCHEMA sales.raw"),
            "name"
        ),
        ["Z_HISTORY"]
    );
    assert_eq!(
        texts(&fx.rows("DESCRIBE TABLE sales.raw.z_history"), "name"),
        ["ID", "NOTE"]
    );
    let h = fx.rows("SHOW TABLES HISTORY IN SCHEMA sales.raw");
    assert_eq!(
        texts(&h, "name"),
        ["ORDERS", "Z_HISTORY", "Z_HISTORY", "Z_OTHER", "Z_OTHER"]
    );
    let dropped_on = h.column("dropped_on").expect("dropped_on column");
    assert_eq!(dropped_on[0], &Value::Null);
    assert!(matches!(dropped_on[1], Value::Int(_)));
    assert_eq!(dropped_on[2], &Value::Null);
    assert!(matches!(dropped_on[3], Value::Int(_)));
    assert_eq!(dropped_on[4], &Value::Null);

    let schemas = fx.rows("SHOW SCHEMAS HISTORY LIKE 'Z_%' IN DATABASE sales");
    assert_eq!(texts(&schemas, "name"), ["Z_SCHEMA", "Z_SCHEMA"]);
    let dropped_on = schemas.column("dropped_on").expect("dropped_on column");
    assert!(matches!(dropped_on[0], Value::Int(_)));
    assert_eq!(dropped_on[1], &Value::Null);
    let databases = fx.rows("SHOW DATABASES HISTORY LIKE 'Z_%'");
    assert_eq!(texts(&databases, "name"), ["Z_DB", "Z_DB"]);
    let dropped_on = databases.column("dropped_on").expect("dropped_on column");
    assert!(matches!(dropped_on[0], Value::Int(_)));
    assert_eq!(dropped_on[1], &Value::Null);

    let page = fx.rows(
        "SHOW TERSE TABLES HISTORY LIKE 'Z%' IN SCHEMA sales.raw STARTS WITH 'Z' LIMIT 1 FROM 'Z_HISTORY'",
    );
    assert_eq!(texts(&page, "name"), ["Z_OTHER"]);
    assert_eq!(
        page.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        [
            "created_on",
            "name",
            "database_name",
            "schema_name",
            "kind",
            "dropped_on"
        ]
    );
    assert!(matches!(
        page.column("dropped_on").unwrap()[0],
        Value::Int(_)
    ));
}

#[test]
fn show_like_page_terse_and_columns_filters_compose() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE TABLE b1 (id NUMBER);
         CREATE TABLE b2 (id NUMBER);
         CREATE TABLE b3 (id NUMBER)",
    );
    let page = fx
        .rows("SHOW TERSE TABLES LIKE 'B%' IN SCHEMA sales.raw STARTS WITH 'B' LIMIT 1 FROM 'B1'");
    assert_eq!(texts(&page, "name"), ["B2"]);
    assert_eq!(
        page.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["created_on", "name", "database_name", "schema_name", "kind"]
    );
    let empty = fx.rows("SHOW TERSE TABLES LIKE 'B%' STARTS WITH 'B' LIMIT 1 FROM 'B3'");
    assert!(empty.rows.is_empty());
    assert_eq!(
        empty
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["created_on", "name", "database_name", "schema_name", "kind"]
    );
    let columns = fx.rows("SHOW TERSE COLUMNS LIKE 'E%' IN TABLE orders");
    assert_eq!(texts(&columns, "column_name"), ["EMAIL"]);
    assert_eq!(
        columns
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        [
            "table_name",
            "schema_name",
            "column_name",
            "kind",
            "database_name"
        ]
    );
}

#[test]
fn describe_permissions_and_secret_bodies_are_redacted() {
    let mut fx = Fx::new();
    fx.setup();
    fx.all(
        "CREATE MASKING POLICY mask_secret AS (v VARCHAR) RETURNS VARCHAR -> 'secret';
         CREATE ROW ACCESS POLICY rap_secret AS (r VARCHAR) RETURNS BOOLEAN -> TRUE;
         CREATE SECURE FUNCTION hidden_fn(v BIGINT) RETURNS BIGINT AS 'v + 1';
         USE ROLE analyst",
    );
    assert_eq!(fx.err("DESCRIBE TABLE orders"), ErrorCode::ObjectNotFound);
    assert_eq!(fx.err("DESCRIBE USER admin"), ErrorCode::ObjectNotFound);
    assert_eq!(
        fx.err("DESCRIBE MASKING POLICY mask_secret"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("DESCRIBE ROW ACCESS POLICY rap_secret"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.err("DESCRIBE FUNCTION hidden_fn(BIGINT)"),
        ErrorCode::ObjectNotFound
    );
    assert_eq!(texts(&fx.rows("DESCRIBE WAREHOUSE wh"), "name"), ["WH"]);
    assert_eq!(
        texts(&fx.rows("DESCRIBE DATABASE sales"), "name"),
        ["SALES"]
    );
    fx.all(
        "USE ROLE ACCOUNTADMIN;
         GRANT USAGE ON FUNCTION hidden_fn(BIGINT) TO ROLE analyst;
         GRANT APPLY ON MASKING POLICY mask_secret TO ROLE analyst;
         GRANT APPLY ON ROW ACCESS POLICY rap_secret TO ROLE analyst;
         USE ROLE analyst",
    );
    let d = fx.rows("DESCRIBE FUNCTION hidden_fn(BIGINT)");
    assert_eq!(
        texts(&d, "property"),
        ["signature", "returns", "language", "secure", "body"]
    );
    assert_eq!(texts(&d, "value")[4], "Null");
    let p = fx.rows("DESCRIBE MASKING POLICY mask_secret");
    assert_eq!(texts(&p, "name"), ["MASK_SECRET"]);
    assert_eq!(texts(&p, "body"), ["Null"]);
    let r = fx.rows("DESCRIBE ROW ACCESS POLICY rap_secret");
    assert_eq!(texts(&r, "body"), ["Null"]);
    fx.rows("USE ROLE ACCOUNTADMIN");
    let d = fx.rows("DESCRIBE FUNCTION hidden_fn(BIGINT)");
    assert_ne!(texts(&d, "value")[4], "Null");
    let p = fx.rows("DESCRIBE MASKING POLICY mask_secret");
    assert_ne!(texts(&p, "body")[0], "Null");
    let r = fx.rows("DESCRIBE ROW ACCESS POLICY rap_secret");
    assert_ne!(texts(&r, "body")[0], "Null");
}

#[test]
fn extrema_and_calendar_view_metadata() {
    let mut fx = Fx::new();
    fx.setup();
    fx.rows("CREATE VIEW typed_extrema AS SELECT GREATEST_IGNORE_NULLS(1.25,NULL,2.50) AS amount, DATE_TRUNC('month','2024-02-29') AS implicit_date, DATE_TRUNC('month',DATE '2024-02-29') AS explicit_date");
    assert_eq!(
        texts(&fx.rows("DESCRIBE VIEW typed_extrema"), "type"),
        ["UNKNOWN", "UNKNOWN", "DATE"]
    );
}
