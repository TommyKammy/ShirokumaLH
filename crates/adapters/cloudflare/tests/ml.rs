//! ML 時系列・分類モデルの計画・公開・再学習・可視範囲の回帰試験（仕様書 2-26、2-27）。
use serde_json::{Value as Json, json};
use shirokuma_adapters_cloudflare::account::{
    Account, Entry, InsertAction, InsertPin, LOG_FORMAT, U128,
};

const TABLE_UUID: &str = "00000000-0000-4000-8000-000000000001";
const MAP_UUID: &str = "00000000-0000-4000-8000-000000000002";
const SAMPLES_UUID: &str = "00000000-0000-4000-8000-000000000003";
const ARTIFACT_1: &str = "YXJ0aWZhY3QtMQ==";
const ARTIFACT_2: &str = "YXJ0aWZhY3QtMg==";

struct Primary {
    account: Account,
    log: Vec<Entry>,
    n: u128,
}

impl Primary {
    fn new() -> Primary {
        let mut p = Primary {
            account: Account::new(),
            log: Vec::new(),
            n: 1,
        };
        p.apply(&Entry::Bootstrap {
            account: "ACME".into(),
            admin_user: "ADMIN".into(),
            issuer: "test".into(),
            seed: U128(0xabc << 64),
            now: 1,
            setup_credential: false,
            format: LOG_FORMAT,
            admin_subject: None,
        })
        .unwrap();
        p.apply(&Entry::OpenSession {
            key: "admin".into(),
            user: "ADMIN".into(),
        })
        .unwrap();
        p
    }

    fn next(&mut self) -> U128 {
        self.n += 1;
        U128((self.n << 96) | self.n)
    }

    fn apply(&mut self, entry: &Entry) -> Result<Json, String> {
        let applied = self
            .account
            .apply(entry)
            .map_err(|e| e.code.as_str().to_string())?;
        if applied.changed {
            self.log.push(entry.clone());
        }
        if let Some(err) = applied.reply.get("error") {
            return Err(err["code"].as_str().unwrap().to_string());
        }
        Ok(applied.reply)
    }

    fn sql(&mut self, session: &str, sql: &str) -> Result<Json, String> {
        let (operation, seed) = (self.next(), self.next());
        let reply = self.apply(&Entry::Execute {
            ddl_v2: true,
            session: session.into(),
            sql: sql.into(),
            operation,
            seed,
            now: 10,
            client_operation: false,
        })?;
        if reply["kind"] == "create_table" {
            let table = reply["pending"]["table"].as_str().unwrap().to_string();
            let id = u128::from_str_radix(&table, 16).unwrap();
            let published = self.apply(&Entry::PublishTable {
                session: session.into(),
                operation,
                now: 11,
                schema_id: Some(0),
            })?;
            let uuid = match reply["pending"]["display"].as_str() {
                Some("MAP") => MAP_UUID,
                Some("SAMPLES") => SAMPLES_UUID,
                _ => TABLE_UUID,
            };
            self.apply(&Entry::RegisterTableData {
                table: U128(id),
                table_uuid: uuid.into(),
            })?;
            return Ok(published);
        }
        Ok(reply)
    }

    fn all(&mut self, session: &str, sql: &str) {
        for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.sql(session, statement)
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    }

    fn open(&mut self, key: &str, user: &str) {
        self.apply(&Entry::OpenSession {
            key: key.into(),
            user: user.into(),
        })
        .unwrap();
    }

    fn create_user(&mut self, name: &str, role: Option<&str>) {
        let seed = self.next();
        self.apply(&Entry::DevCreateUser {
            session: "admin".into(),
            name: name.into(),
            issuer: "test".into(),
            subject: name.to_ascii_lowercase(),
            default_role: role.map(str::to_string),
            no_secondary_roles: false,
            seed,
            now: 5,
        })
        .unwrap();
    }

    fn plan(&mut self, session: &str, sql: &str) -> Json {
        let req = json!({"op": "ml_plan", "session": session, "sql": sql}).to_string();
        let reply = shirokuma_adapters_cloudflare::call(&mut self.account, req.as_bytes());
        assert!(
            reply.get("error").is_none(),
            "ml_plan failed for {sql}: {reply}"
        );
        reply["ok"].clone()
    }

    fn try_plan(&mut self, session: &str, sql: &str) -> Result<Json, String> {
        let req = json!({"op": "ml_plan", "session": session, "sql": sql}).to_string();
        let reply = shirokuma_adapters_cloudflare::call(&mut self.account, req.as_bytes());
        if let Some(err) = reply.get("error") {
            return Err(err["code"].as_str().unwrap_or("").to_string());
        }
        Ok(reply["ok"].clone())
    }

    fn publish(
        &mut self,
        session: &str,
        sql: &str,
        proof: &str,
        artifact: &str,
    ) -> Result<Json, String> {
        let operation = self.next();
        let seed = self.next();
        self.apply(&Entry::PublishMl {
            session: session.into(),
            sql: sql.into(),
            proof: proof.into(),
            artifact: artifact.into(),
            operation,
            seed,
            now: 20,
        })
    }

    fn classify(&mut self, sql: &str) -> Json {
        let req = json!({"op": "classify", "sql": sql}).to_string();
        shirokuma_adapters_cloudflare::call(&mut self.account, req.as_bytes())["ok"].clone()
    }

    fn analyze(&mut self, session: &str, sql: &str) -> Json {
        let req = json!({"op": "analyze", "session": session, "sql": sql}).to_string();
        shirokuma_adapters_cloudflare::call(&mut self.account, req.as_bytes())["ok"].clone()
    }

    /// 指定表の次のスナップショットを確定する（マッピング表・入力表の変更）。
    fn commit_snapshot(&mut self, session: &str, sql: &str, table_uuid: &str, snapshot_id: i64) {
        let operation = U128(
            (30u128 << 80) | (7u128 << 76) | (2u128 << 62) | u128::try_from(snapshot_id).unwrap(),
        );
        let query_id = self.next();
        let inspected = self
            .apply(&Entry::AdmitInsert {
                query_id: Some(query_id),
                session: session.into(),
                operation,
                sql: sql.into(),
                pin: None,
                now: 30,
            })
            .unwrap();
        assert_eq!(inspected["kind"], "inspect_insert");
        let pin = InsertPin {
            input: None,
            namespace: inspected["namespace"].as_str().unwrap().into(),
            table: inspected["table"].as_str().unwrap().into(),
            table_uuid: table_uuid.into(),
            schema_id: 0,
            snapshot_id: None,
            prefixes: vec!["warehouse/data/op".into(), "warehouse/metadata/op".into()],
        };
        self.apply(&Entry::AdmitInsert {
            query_id: Some(query_id),
            session: session.into(),
            operation,
            sql: sql.into(),
            pin: Some(pin),
            now: 30,
        })
        .unwrap();
        let lease = self
            .apply(&Entry::LeaseInsert {
                session: session.into(),
                operation,
                epoch: 0,
                now: 31,
            })
            .unwrap();
        let epoch = lease["epoch"].as_u64().unwrap() as u32;
        let marker = format!("shirokuma.op.{:032x}.0", operation.0);
        let body = json!({
            "updates": [{
                "action": "add-snapshot",
                "snapshot": {
                    "snapshot-id": snapshot_id,
                    "parent-snapshot-id": null,
                    "schema-id": 0,
                    "timestamp-ms": 1234,
                    "summary": { marker: "insert", "added-files-size": "512" }
                }
            }]
        })
        .to_string();
        self.apply(&Entry::InsertStep {
            session: session.into(),
            operation,
            epoch,
            action: InsertAction::Prepared {
                body: Some(body),
                rows: "1".into(),
            },
            now: 32,
        })
        .unwrap();
        let dispatch = self
            .apply(&Entry::InsertStep {
                session: session.into(),
                operation,
                epoch,
                action: InsertAction::Claim,
                now: 33,
            })
            .unwrap();
        assert_eq!(dispatch["send"], true);
        let proof = json!({
            "kind": "committed",
            "version": {
                "table_uuid": table_uuid,
                "schema_id": 0,
                "snapshot_id": snapshot_id
            }
        })
        .to_string();
        self.apply(&Entry::InsertStep {
            session: session.into(),
            operation,
            epoch,
            action: InsertAction::Proof { proof },
            now: 34,
        })
        .unwrap();
    }
}

fn replay(log: &[Entry]) -> Account {
    let mut account = Account::new();
    for entry in log {
        let applied = account.apply(entry).unwrap();
        assert!(applied.changed, "replayed entry must change: {entry:?}");
    }
    account
}

fn setup() -> Primary {
    let mut p = Primary::new();
    p.all(
        "admin",
        "USE ROLE ACCOUNTADMIN;
         USE SECONDARY ROLES NONE;
         CREATE WAREHOUSE WH;
         USE WAREHOUSE WH;
         CREATE DATABASE DB;
         CREATE SCHEMA DB.S;
         USE SCHEMA DB.S;
         CREATE TABLE DB.S.SALES (TS BIGINT, Y DOUBLE);
         CREATE TABLE DB.S.SAMPLES (X1 DOUBLE, X2 NUMBER(10,2), LABEL DECIMAL(10,0));
         CREATE TABLE DB.S.MAP (ROLE_NAME VARCHAR, REGION VARCHAR);
         CREATE ROLE R_MAIN;
         CREATE ROLE R_SECOND;
         CREATE ROLE R_OTHER;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_MAIN;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_SECOND;
         GRANT USAGE ON WAREHOUSE WH TO ROLE R_OTHER;
         GRANT USAGE ON DATABASE DB TO ROLE R_MAIN;
         GRANT USAGE ON DATABASE DB TO ROLE R_SECOND;
         GRANT USAGE ON DATABASE DB TO ROLE R_OTHER;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_MAIN;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_SECOND;
         GRANT USAGE ON SCHEMA DB.S TO ROLE R_OTHER;
         GRANT CREATE ML MODEL ON SCHEMA DB.S TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.SALES TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.SALES TO ROLE R_SECOND;
         GRANT SELECT ON TABLE DB.S.SAMPLES TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.SAMPLES TO ROLE R_SECOND;
         GRANT SELECT ON TABLE DB.S.MAP TO ROLE R_MAIN",
    );
    p.create_user("U_MAIN", Some("R_MAIN"));
    p.create_user("U_OTHER", Some("R_MAIN"));
    p.create_user("U_SECOND", Some("R_OTHER"));
    p.all(
        "admin",
        "GRANT ROLE R_MAIN TO USER U_MAIN;
         GRANT ROLE R_SECOND TO USER U_MAIN;
         GRANT ROLE R_MAIN TO USER U_OTHER;
         GRANT ROLE R_SECOND TO USER U_OTHER;
         GRANT ROLE R_OTHER TO USER U_SECOND",
    );
    p.open("main", "U_MAIN");
    p.all(
        "main",
        "USE ROLE R_MAIN; USE SECONDARY ROLES R_SECOND; USE WAREHOUSE WH; USE SCHEMA DB.S",
    );
    p.open("other", "U_OTHER");
    p.all(
        "other",
        "USE ROLE R_MAIN; USE SECONDARY ROLES R_SECOND; USE WAREHOUSE WH; USE SCHEMA DB.S",
    );
    p.open("second", "U_SECOND");
    p.all(
        "second",
        "USE ROLE R_OTHER; USE SECONDARY ROLES NONE; USE WAREHOUSE WH; USE SCHEMA DB.S",
    );
    p
}

const CREATE_F: &str =
    "CREATE ML MODEL DB.S.F TYPE = FORECAST SEASON_LENGTH = 7 AS SELECT TS, Y FROM DB.S.SALES";
const RETRAIN_F: &str = "ALTER ML MODEL DB.S.F RETRAIN";
const FORE_F: &str = "SELECT * FROM TABLE(FORECAST(DB.S.F, 14))";
const ANOM_A: &str = "SELECT * FROM TABLE(ANOMALY_DETECTION(DB.S.A, 70, 123.5))";
const CREATE_C: &str =
    "CREATE ML MODEL DB.S.C TYPE = CLASSIFICATION AS SELECT X1, X2, LABEL FROM DB.S.SAMPLES";
const RETRAIN_C: &str = "ALTER ML MODEL DB.S.C RETRAIN";
const CLASSIFY_C: &str = "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[1.25,-0.5]'))";

#[test]
fn classify_and_capabilities_mark_ml_train_and_infer() {
    let mut p = setup();
    let train = p.classify(CREATE_F);
    assert_eq!(train["route"], "control");
    assert_eq!(train["ml"], "train");
    let retrain = p.classify(RETRAIN_F);
    assert_eq!(retrain["route"], "control");
    assert_eq!(retrain["ml"], "train");
    let create_c = p.classify(CREATE_C);
    assert_eq!(create_c["route"], "control");
    assert_eq!(create_c["ml"], "train");
    let retrain_c = p.classify(RETRAIN_C);
    assert_eq!(retrain_c["route"], "control");
    assert_eq!(retrain_c["ml"], "train");
    let infer = p.classify(FORE_F);
    assert_eq!(infer["route"], "warehouse");
    assert_eq!(infer["ml"], "infer");
    let anomaly = p.classify(ANOM_A);
    assert_eq!(anomaly["route"], "warehouse");
    assert_eq!(anomaly["ml"], "infer");
    let classification = p.classify(CLASSIFY_C);
    assert_eq!(classification["route"], "warehouse");
    assert_eq!(classification["ml"], "infer");
    let show = p.classify("SHOW ML MODELS");
    assert_eq!(show["route"], "control");
    assert!(show.get("ml").is_none());
    assert_eq!(
        p.analyze("main", CREATE_F)["capabilities"],
        json!(["read", "admin"])
    );
    assert_eq!(
        p.analyze("main", RETRAIN_F)["capabilities"],
        json!(["read", "admin"])
    );
    assert_eq!(
        p.analyze("main", CREATE_C)["capabilities"],
        json!(["read", "admin"])
    );
    assert_eq!(
        p.analyze("main", RETRAIN_C)["capabilities"],
        json!(["read", "admin"])
    );
    assert_eq!(p.analyze("main", FORE_F)["route"], "warehouse");
    assert_eq!(p.analyze("main", FORE_F)["capabilities"], json!(["read"]));
    assert_eq!(p.analyze("main", ANOM_A)["capabilities"], json!(["read"]));
    assert_eq!(
        p.analyze("main", CLASSIFY_C)["capabilities"],
        json!(["read"])
    );
}

#[test]
fn train_publish_infer_retrain_replay_and_visibility_scope() {
    let mut p = setup();
    let plan = p.plan("main", CREATE_F);
    let select_sql = plan["select_sql"].as_str().unwrap();
    assert_eq!(
        select_sql,
        "SELECT \"TS\", \"Y\" FROM \"DB\".\"S\".\"SALES\" LIMIT 4097"
    );
    assert_eq!(plan["ml"], json!({"action": "train", "season_length": 7}));
    let proof = plan["proof"].as_str().unwrap().to_string();
    assert!(!proof.is_empty());
    let again = p.plan("main", CREATE_F);
    assert_eq!(again["proof"], proof);
    assert_eq!(again["select_sql"], select_sql);

    // 学習の成果物は通常の公開経路から作れない。
    assert_eq!(
        p.sql("main", CREATE_F).unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );

    let bad = p
        .publish("main", CREATE_F, "wrong-proof", ARTIFACT_1)
        .unwrap_err();
    assert_eq!(bad, "CATALOG_VERSION_CHANGED");
    let created = p.publish("main", CREATE_F, &proof, ARTIFACT_1).unwrap();
    assert_eq!(created["kind"], "rows");
    assert_eq!(created["rows"]["columns"][0]["name"], "status");

    let inf_infer = p.plan("main", FORE_F);
    assert_eq!(
        inf_infer["ml"],
        json!({"action": "forecast", "artifact": ARTIFACT_1, "periods": 14})
    );
    assert_eq!(inf_infer["select_sql"], select_sql);

    // 別の利用者（同じロール集合）は推論できない。
    assert_eq!(p.try_plan("other", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
    // 主ロールとセカンダリロールを入れ替えると同じ有効ロール集合でも使えない。
    p.sql("main", "USE ROLE R_SECOND").unwrap();
    p.sql("main", "USE SECONDARY ROLES R_MAIN").unwrap();
    assert_eq!(p.try_plan("main", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
    p.sql("main", "USE ROLE R_MAIN").unwrap();
    p.sql("main", "USE SECONDARY ROLES R_SECOND").unwrap();
    assert!(p.try_plan("main", FORE_F).is_ok());
    // 有効ロールを減らすと拒否。
    p.sql("main", "USE SECONDARY ROLES NONE").unwrap();
    assert_eq!(p.try_plan("main", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
    p.sql("main", "USE SECONDARY ROLES R_SECOND").unwrap();
    assert!(p.try_plan("main", FORE_F).is_ok());

    // モデル表示は安全なメタデータだけで、成果物・学習定義を返さない。
    let shown = p.sql("other", "SHOW ML MODELS IN SCHEMA DB.S").unwrap();
    let rows = shown["rows"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let shown_text = serde_json::to_string(&shown).unwrap();
    assert!(!shown_text.contains(ARTIFACT_1));
    assert!(!shown_text.contains("SELECT"));
    let described = p.sql("other", "DESCRIBE ML MODEL DB.S.F").unwrap();
    let described_text = serde_json::to_string(&described).unwrap();
    assert!(described_text.contains("FORECAST"));
    assert!(!described_text.contains(ARTIFACT_1));
    assert!(!described_text.contains("SELECT"));

    // 再学習は所有者のみ。非所有者（USAGE なし）は見えない。
    assert_eq!(
        p.try_plan("second", RETRAIN_F).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    // 所有者は再学習できる。失敗（誤った proof）は既存モデルを壊さない。
    let retrain = p.plan("main", RETRAIN_F);
    let retrain_proof = retrain["proof"].as_str().unwrap().to_string();
    assert_eq!(
        retrain["ml"],
        json!({"action": "train", "season_length": 7})
    );
    let retrain_bad = p
        .publish("main", RETRAIN_F, "wrong", ARTIFACT_2)
        .unwrap_err();
    assert_eq!(retrain_bad, "CATALOG_VERSION_CHANGED");
    assert_eq!(
        p.plan("main", FORE_F)["ml"],
        json!({"action": "forecast", "artifact": ARTIFACT_1, "periods": 14})
    );
    p.publish("main", RETRAIN_F, &retrain_proof, ARTIFACT_2)
        .unwrap();
    assert_eq!(
        p.plan("main", FORE_F)["ml"],
        json!({"action": "forecast", "artifact": ARTIFACT_2, "periods": 14})
    );

    // 入力表の確定版が変わると既存モデルは拒否され、再学習で復旧する。
    let before = p.plan("main", FORE_F);
    assert!(!before["proof"].as_str().unwrap().is_empty());
    p.commit_snapshot(
        "admin",
        "INSERT INTO DB.S.SALES VALUES (1, 2.0)",
        TABLE_UUID,
        5,
    );
    assert_eq!(p.try_plan("main", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
    let retrain = p.plan("main", RETRAIN_F);
    p.publish(
        "main",
        RETRAIN_F,
        retrain["proof"].as_str().unwrap(),
        ARTIFACT_2,
    )
    .unwrap();
    assert!(p.try_plan("main", FORE_F).is_ok());

    // 入力 SELECT を取り消すと推論できず、再学習も失敗する。
    p.all(
        "admin",
        "REVOKE SELECT ON TABLE DB.S.SALES FROM ROLE R_MAIN;
         REVOKE SELECT ON TABLE DB.S.SALES FROM ROLE R_SECOND",
    );
    assert_eq!(p.try_plan("main", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
    assert_eq!(
        p.try_plan("main", RETRAIN_F).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.all(
        "admin",
        "GRANT SELECT ON TABLE DB.S.SALES TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.SALES TO ROLE R_SECOND",
    );
    let retrain = p.plan("main", RETRAIN_F);
    p.publish(
        "main",
        RETRAIN_F,
        retrain["proof"].as_str().unwrap(),
        ARTIFACT_2,
    )
    .unwrap();

    // USAGE の付与・取消は表示・推論・記述に反映される。
    p.sql("main", "GRANT USAGE ON ML MODEL DB.S.F TO ROLE R_OTHER")
        .unwrap();
    assert_eq!(
        p.try_plan("second", FORE_F).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        p.sql("second", "SHOW ML MODELS IN SCHEMA DB.S").unwrap()["rows"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(p.sql("second", "DESCRIBE ML MODEL DB.S.F").is_ok());
    assert_eq!(
        p.try_plan("second", RETRAIN_F).unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("second", "DROP ML MODEL DB.S.F").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("main", "ALTER ML MODEL DB.S.F RETRAIN").unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    p.sql("main", "REVOKE USAGE ON ML MODEL DB.S.F FROM ROLE R_OTHER")
        .unwrap();
    assert_eq!(
        p.try_plan("second", FORE_F).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        p.sql("second", "DESCRIBE ML MODEL DB.S.F").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );

    // ジャーナルをすべて再生しても成果物・可視範囲が同じに戻る。
    let mut restored = replay(&p.log);
    let req = json!({"op": "ml_plan", "session": "main", "sql": FORE_F}).to_string();
    let reply = shirokuma_adapters_cloudflare::call(&mut restored, req.as_bytes());
    assert_eq!(reply["ok"]["ml"]["artifact"], ARTIFACT_2);

    // DROP は所有者だけ。ドロップ後は推論できない。
    assert!(p.sql("admin", "USE ROLE ACCOUNTADMIN").is_ok());
    assert_eq!(
        p.sql("admin", "DROP ML MODEL DB.S.F").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("main", "DROP ML MODEL DB.S.F").unwrap();
    assert_eq!(p.try_plan("main", FORE_F).unwrap_err(), "OBJECT_NOT_FOUND");
}

#[test]
fn classification_train_publish_infer_retrain_permissions_and_replay() {
    let mut p = setup();
    for (sql, code) in [
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION SEASON_LENGTH = 7 AS SELECT X1, X2, LABEL FROM DB.S.SAMPLES",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION AS SELECT X1 AS F, X2, LABEL FROM DB.S.SAMPLES",
            "FEATURE_NOT_SUPPORTED",
        ),
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION AS SELECT X1, X1, LABEL FROM DB.S.SAMPLES",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION AS SELECT WRONG.X1, X2, LABEL FROM DB.S.SAMPLES",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION AS SELECT TS, Y FROM DB.S.SALES",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "CREATE ML MODEL DB.S.BAD TYPE = CLASSIFICATION AS SELECT X1, MISSING, LABEL FROM DB.S.SAMPLES",
            "INVALID_PARAMETER_VALUE",
        ),
    ] {
        assert_eq!(p.try_plan("main", sql).unwrap_err(), code, "{sql}");
    }

    let plan = p.plan("main", CREATE_C);
    let select_sql = plan["select_sql"].as_str().unwrap();
    assert_eq!(
        select_sql,
        "SELECT \"DB\".\"S\".\"SAMPLES\".\"X1\", \"DB\".\"S\".\"SAMPLES\".\"X2\", \"DB\".\"S\".\"SAMPLES\".\"LABEL\" FROM \"DB\".\"S\".\"SAMPLES\" LIMIT 4097"
    );
    assert_eq!(plan["ml"], json!({"action": "train_classification"}));
    assert!(plan["ml"].get("season_length").is_none());
    let proof = plan["proof"].as_str().unwrap().to_string();
    let again = p.plan("main", CREATE_C);
    assert_eq!(again["proof"], proof);
    assert_eq!(again["select_sql"], select_sql);
    assert_eq!(
        p.sql("main", CREATE_C).unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    assert_eq!(
        p.publish("main", CREATE_C, "wrong-proof", ARTIFACT_1)
            .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    let created = p.publish("main", CREATE_C, &proof, ARTIFACT_1).unwrap();
    assert_eq!(created["kind"], "rows");

    let shown = p.sql("other", "SHOW ML MODELS IN SCHEMA DB.S").unwrap();
    let shown_rows = shown["rows"]["rows"].as_array().unwrap();
    assert_eq!(shown_rows.len(), 1);
    assert_eq!(shown_rows[0][4], "CLASSIFICATION");
    assert_eq!(shown_rows[0][5], 7);
    let shown_text = serde_json::to_string(&shown).unwrap();
    assert!(!shown_text.contains(ARTIFACT_1));
    assert!(!shown_text.contains("SELECT"));
    let described = p.sql("other", "DESCRIBE ML MODEL DB.S.C").unwrap();
    let described_rows = described["rows"]["rows"].as_array().unwrap();
    assert!(
        described_rows
            .iter()
            .any(|row| { row[0] == "KIND" && row[1] == "CLASSIFICATION" })
    );
    assert!(
        described_rows
            .iter()
            .any(|row| { row[0] == "SEASON_LENGTH" && row[1] == "7" })
    );
    let described_text = serde_json::to_string(&described).unwrap();
    assert!(!described_text.contains(ARTIFACT_1));
    assert!(!described_text.contains("SELECT"));

    let infer = p.plan("main", CLASSIFY_C);
    assert_eq!(infer["select_sql"], select_sql);
    assert_eq!(
        infer["ml"],
        json!({"action": "classification", "artifact": ARTIFACT_1, "features": [1.25, -0.5]})
    );
    let infer_proof = infer["proof"].as_str().unwrap().to_string();
    let spaced = p.plan(
        "main",
        "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[1.25, -0.5]'))",
    );
    assert_eq!(spaced["proof"], infer_proof);
    let reordered = p.plan(
        "main",
        "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[-0.5, 1.25]'))",
    );
    assert_ne!(reordered["proof"], infer_proof);
    for (sql, code) in [
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[1.25]'))",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, 1))",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[]'))",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[1.25,\"x\"]'))",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[[1.25]]'))",
            "INVALID_PARAMETER_VALUE",
        ),
        (
            "SELECT * FROM TABLE(CLASSIFICATION(DB.S.C, '[1e999,2]'))",
            "INVALID_PARAMETER_VALUE",
        ),
    ] {
        assert_eq!(p.try_plan("main", sql).unwrap_err(), code, "{sql}");
    }
    assert_eq!(
        p.try_plan("main", "SELECT * FROM TABLE(FORECAST(DB.S.C, 2))")
            .unwrap_err(),
        "INVALID_PARAMETER_VALUE"
    );
    assert_eq!(
        p.publish("main", CLASSIFY_C, &infer_proof, ARTIFACT_1)
            .unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );

    // 別利用者・主ロール交替は推論できない。
    assert_eq!(
        p.try_plan("other", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("main", "USE ROLE R_SECOND").unwrap();
    p.sql("main", "USE SECONDARY ROLES R_MAIN").unwrap();
    assert_eq!(
        p.try_plan("main", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("main", "USE ROLE R_MAIN").unwrap();
    p.sql("main", "USE SECONDARY ROLES R_SECOND").unwrap();
    assert!(p.try_plan("main", CLASSIFY_C).is_ok());

    assert_eq!(
        p.try_plan("second", RETRAIN_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let retrain = p.plan("main", RETRAIN_C);
    assert_eq!(retrain["ml"], json!({"action": "train_classification"}));
    let retrain_proof = retrain["proof"].as_str().unwrap().to_string();
    assert_eq!(
        p.publish("main", RETRAIN_C, "wrong", ARTIFACT_2)
            .unwrap_err(),
        "CATALOG_VERSION_CHANGED"
    );
    assert_eq!(
        p.plan("main", CLASSIFY_C)["ml"],
        json!({"action": "classification", "artifact": ARTIFACT_1, "features": [1.25, -0.5]})
    );
    p.publish("main", RETRAIN_C, &retrain_proof, ARTIFACT_2)
        .unwrap();
    assert_eq!(
        p.plan("main", CLASSIFY_C)["ml"],
        json!({"action": "classification", "artifact": ARTIFACT_2, "features": [1.25, -0.5]})
    );

    // 入力表の確定版が変わると推論が拒否され、再学習で復旧する。
    p.commit_snapshot(
        "admin",
        "INSERT INTO DB.S.SAMPLES VALUES (1.0, 2.0, 1)",
        SAMPLES_UUID,
        5,
    );
    assert_eq!(
        p.try_plan("main", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    let retrain = p.plan("main", RETRAIN_C);
    p.publish(
        "main",
        RETRAIN_C,
        retrain["proof"].as_str().unwrap(),
        ARTIFACT_2,
    )
    .unwrap();
    assert!(p.try_plan("main", CLASSIFY_C).is_ok());

    p.all(
        "admin",
        "REVOKE SELECT ON TABLE DB.S.SAMPLES FROM ROLE R_MAIN;
         REVOKE SELECT ON TABLE DB.S.SAMPLES FROM ROLE R_SECOND",
    );
    assert_eq!(
        p.try_plan("main", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        p.try_plan("main", RETRAIN_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.all(
        "admin",
        "GRANT SELECT ON TABLE DB.S.SAMPLES TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.SAMPLES TO ROLE R_SECOND",
    );
    let retrain = p.plan("main", RETRAIN_C);
    p.publish(
        "main",
        RETRAIN_C,
        retrain["proof"].as_str().unwrap(),
        ARTIFACT_2,
    )
    .unwrap();

    p.sql("main", "GRANT USAGE ON ML MODEL DB.S.C TO ROLE R_OTHER")
        .unwrap();
    assert_eq!(
        p.try_plan("second", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        p.sql("second", "SHOW ML MODELS IN SCHEMA DB.S").unwrap()["rows"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(p.sql("second", "DESCRIBE ML MODEL DB.S.C").is_ok());
    assert_eq!(
        p.try_plan("second", RETRAIN_C).unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("second", "DROP ML MODEL DB.S.C").unwrap_err(),
        "INSUFFICIENT_PRIVILEGES"
    );
    assert_eq!(
        p.sql("main", "ALTER ML MODEL DB.S.C RETRAIN").unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
    p.sql("main", "REVOKE USAGE ON ML MODEL DB.S.C FROM ROLE R_OTHER")
        .unwrap();
    assert_eq!(
        p.try_plan("second", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    assert_eq!(
        p.sql("second", "DESCRIBE ML MODEL DB.S.C").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );

    let mut restored = replay(&p.log);
    let req = json!({"op": "ml_plan", "session": "main", "sql": CLASSIFY_C}).to_string();
    let reply = shirokuma_adapters_cloudflare::call(&mut restored, req.as_bytes());
    assert_eq!(reply["ok"]["ml"]["action"], "classification");
    assert_eq!(reply["ok"]["ml"]["artifact"], ARTIFACT_2);

    assert!(p.sql("admin", "USE ROLE ACCOUNTADMIN").is_ok());
    assert_eq!(
        p.sql("admin", "DROP ML MODEL DB.S.C").unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
    p.sql("main", "DROP ML MODEL DB.S.C").unwrap();
    assert_eq!(
        p.try_plan("main", CLASSIFY_C).unwrap_err(),
        "OBJECT_NOT_FOUND"
    );
}

#[test]
fn anomaly_plan_and_time_dependent_policy_fail_closed() {
    let mut p = setup();
    // ANOMALY_DETECTION は同じ成果物でも action・timestamp・value を正規化して返す。
    let create = "CREATE ML MODEL DB.S.A TYPE = ANOMALY_DETECTION AS SELECT TS, Y FROM DB.S.SALES";
    let plan = p.plan("main", create);
    let proof = plan["proof"].as_str().unwrap().to_string();
    p.publish("main", create, &proof, ARTIFACT_1).unwrap();
    let anomaly = p.plan("main", ANOM_A);
    assert_eq!(
        anomaly["ml"],
        json!({"action": "anomaly", "artifact": ARTIFACT_1, "timestamp": "70", "value": 123.5})
    );
    assert_eq!(
        p.try_plan("main", "SELECT * FROM TABLE(FORECAST(DB.S.A, 1))")
            .unwrap_err(),
        "INVALID_PARAMETER_VALUE"
    );
    // 時刻に依存するマスキングポリシーは学習を拒否する。
    p.all(
        "admin",
        "CREATE MASKING POLICY DB.S.MASK AS (v DOUBLE) RETURNS DOUBLE ->
           CASE WHEN CURRENT_TIMESTAMP() IS NULL THEN v ELSE v END;
         CREATE TABLE DB.S.TIME_T (TS BIGINT, Y DOUBLE);
         ALTER TABLE DB.S.TIME_T MODIFY COLUMN Y SET MASKING POLICY DB.S.MASK;
         GRANT SELECT ON TABLE DB.S.TIME_T TO ROLE R_MAIN;
         GRANT SELECT ON TABLE DB.S.TIME_T TO ROLE R_SECOND",
    );
    let time_sql = "CREATE ML MODEL DB.S.TIME_F TYPE = FORECAST AS SELECT TS, Y FROM DB.S.TIME_T";
    assert_eq!(
        p.try_plan("main", time_sql).unwrap_err(),
        "FEATURE_NOT_SUPPORTED"
    );
}
