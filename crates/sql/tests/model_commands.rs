//! AI MODEL・ML MODEL の管理文と ML の推論文（仕様書 §9.14.1、ml-timeseries.md）。

use std::collections::BTreeMap;

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{
    Command, GrantOn, Name, ObjectType, Privileges, ShowIn, ShowKind, ShowPage,
};
use shirokuma_contracts::result::Value;
use shirokuma_core::catalog::{
    BootstrapConfig, Catalog, Detail, FirstAdmin, NewObject, SystemRoles,
};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
use shirokuma_core::kind::ObjectKind;
use shirokuma_core::ml::{MlModelDetail, MlModelKind, VisibilityScope};
use shirokuma_core::session::Session;
use shirokuma_sql::control::{Control, Outcome};
use shirokuma_sql::{Statement, parse};

fn command(sql: &str) -> Command {
    match parse(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
        .statement
    {
        Statement::Command(c) => c,
        Statement::Query(q) => panic!("{sql}: expected a command, got {q:?}"),
    }
}

#[test]
fn ml_model_statements_are_parsed() {
    assert_eq!(
        command(
            "CREATE ML MODEL db.s.forecast TYPE = FORECAST AS SELECT ts, value FROM db.s.sales"
        ),
        Command::CreateMlModel {
            name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
            kind: "FORECAST".into(),
            season_length: None,
            definition: "SELECT ts, value FROM db.s.sales".into(),
        }
    );
    assert_eq!(
        command(
            "CREATE ML MODEL \"Db\".\"S\".\"M\" TYPE = ANOMALY_DETECTION SEASON_LENGTH = 7 AS SELECT ts, y FROM \"Db\".\"S\".\"T\";"
        ),
        Command::CreateMlModel {
            name: Name(vec!["Db".into(), "S".into(), "M".into()]),
            kind: "ANOMALY_DETECTION".into(),
            season_length: Some(7),
            definition: "SELECT ts, y FROM \"Db\".\"S\".\"T\"".into(),
        }
    );
    assert_eq!(
        command(
            "CREATE ML MODEL db.s.cls TYPE = CLASSIFICATION AS SELECT x1, x2, label FROM db.s.samples"
        ),
        Command::CreateMlModel {
            name: Name(vec!["DB".into(), "S".into(), "CLS".into()]),
            kind: "CLASSIFICATION".into(),
            season_length: None,
            definition: "SELECT x1, x2, label FROM db.s.samples".into(),
        }
    );
    assert_eq!(
        command("ALTER ML MODEL db.s.forecast RETRAIN"),
        Command::AlterMlModel {
            name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
        }
    );
    assert_eq!(
        command("alter ml model m retrain;"),
        Command::AlterMlModel {
            name: Name::simple("M"),
        }
    );
    assert_eq!(
        command("SHOW ML MODELS"),
        Command::Show {
            kind: ShowKind::MlModels,
            history: false,
            like: None,
            scope: ShowIn::Current,
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("SHOW ML MODELS IN SCHEMA db.s"),
        Command::Show {
            kind: ShowKind::MlModels,
            history: false,
            like: None,
            scope: ShowIn::Schema(Name(vec!["DB".into(), "S".into()])),
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("DESC ML MODEL db.s.forecast"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::MlModel,
            name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
        }
    );
    assert_eq!(
        command("DROP ML MODEL db.s.forecast"),
        Command::Drop {
            signature: None,
            object_type: ObjectType::MlModel,
            if_exists: false,
            name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
        }
    );
    assert_eq!(
        command("grant usage on ml model db.s.forecast to role analyst;"),
        Command::Grant {
            privileges: Privileges::List(vec!["USAGE".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::MlModel,
                name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
            },
            to: "ANALYST".into(),
            with_grant_option: false,
        }
    );
    assert_eq!(
        command("revoke usage on ml model db.s.forecast from role analyst;"),
        Command::Revoke {
            grant_option_for: false,
            privileges: Privileges::List(vec!["USAGE".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::MlModel,
                name: Name(vec!["DB".into(), "S".into(), "FORECAST".into()]),
            },
            from: "ANALYST".into(),
            cascade: false,
        }
    );
    assert_eq!(
        command("CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y FROM db.s.t").route(),
        Route::Control
    );
    assert_eq!(
        command("ALTER ML MODEL db.s.m RETRAIN").capabilities(),
        Capabilities::ADMIN.union(Capabilities::READ)
    );
    assert_eq!(
        command("CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y FROM db.s.t")
            .capabilities(),
        Capabilities::ADMIN.union(Capabilities::READ)
    );
    assert_eq!(command("SHOW ML MODELS").capabilities(), Capabilities::READ);
    let forecast = parse("SELECT * FROM TABLE(FORECAST(db.s.f, 14))").unwrap();
    assert_eq!(forecast.route, Route::Warehouse);
    assert_eq!(
        forecast
            .capabilities(
                &shirokuma_sql::classify::NoDefinitions,
                &shirokuma_sql::classify::NameScope::default()
            )
            .unwrap(),
        Capabilities::READ
    );
    let anomaly = parse("SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, 123.5))").unwrap();
    assert_eq!(anomaly.route, Route::Warehouse);
    assert_eq!(
        anomaly
            .capabilities(
                &shirokuma_sql::classify::NoDefinitions,
                &shirokuma_sql::classify::NameScope::default()
            )
            .unwrap(),
        Capabilities::READ
    );
    let classification =
        parse("SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1.25,-0.5]'))").unwrap();
    assert_eq!(classification.route, Route::Warehouse);
    assert_eq!(
        classification
            .capabilities(
                &shirokuma_sql::classify::NoDefinitions,
                &shirokuma_sql::classify::NameScope::default()
            )
            .unwrap(),
        Capabilities::READ
    );
}

#[test]
fn ml_model_create_rejects_invalid_definitions() {
    for sql in [
        "CREATE ML MODEL db.s.m TYPE = BOGUS AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST SEASON_LENGTH = 0 AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST SEASON_LENGTH = 1 AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST SEASON_LENGTH = 65 AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y * 2 FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y FROM db.s.t WHERE y > 0",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT s.ts, s.y FROM db.s.t s JOIN db.s.u u ON s.ts = u.ts",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y FROM db.s.t AT(OFFSET => 0)",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y, ts FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT wrong.ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT s.ts, wrong.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT other.ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT db.s.other.ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT \"s\".ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT \"t\".ts, \"t\".y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT db.s.t.ts, y FROM \"db\".\"s\".\"t\"",
        "CREATE ML MODEL db.s.m TYPE = ANOMALY_DETECTION AS SELECT wrong.ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.m TYPE = ANOMALY_DETECTION AS SELECT other.ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = ANOMALY_DETECTION AS SELECT db.s.other.ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = ANOMALY_DETECTION AS SELECT \"s\".ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.m TYPE = ANOMALY_DETECTION AS SELECT \"t\".ts, \"t\".y FROM db.s.t",
        "CREATE OR REPLACE ML MODEL db.s.m TYPE = FORECAST AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION SEASON_LENGTH = 7 AS SELECT x1, label FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1 AS feature, label FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1, x1, label FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT wrong.x1, label FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1, label FROM db.s.t WHERE label = 1",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1, label FROM db.s.t JOIN db.s.u u ON 1 = 1",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT label FROM db.s.t",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1, label FROM db.s.t AT(OFFSET => 0)",
        "CREATE ML MODEL db.s.m TYPE = CLASSIFICATION AS SELECT x1, x2, x3, x4, x5, x6, x7, x8, x9, x10, x11, x12, x13, x14, x15, x16, x17, label FROM db.s.t",
    ] {
        let err = parse(sql).expect_err(sql);
        assert!(
            matches!(
                err.code,
                ErrorCode::InvalidParameterValue
                    | ErrorCode::SyntaxError
                    | ErrorCode::FeatureNotSupported
            ),
            "{sql}: {err:?}"
        );
    }
    for sql in [
        "SELECT * FROM TABLE(FORECAST(db.s.f, 0))",
        "SELECT * FROM TABLE(FORECAST(db.s.f, 121))",
        "SELECT * FROM TABLE(FORECAST(db.s.f, 1.5))",
        "SELECT * FROM TABLE(FORECAST(db.s.f, 0)) FROM t",
        "SELECT * FROM TABLE(FORECAST(db.s.f, 1)) WHERE 1 = 1",
        "SELECT ts FROM TABLE(FORECAST(db.s.f, 1))",
        "SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, NULL))",
        "SELECT * FROM TABLE(ANOMALY_DETECTION(db.s.a, 70, CAST('NaN' AS DOUBLE)))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, 1))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[]'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,\"2\"]'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,null]'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[[1]]'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,2] trailing'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, '[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17]'))",
        "SELECT * FROM TABLE(CLASSIFICATION(db.s.c, CAST('[1]' AS VARCHAR)))",
        "SELECT x1 FROM TABLE(CLASSIFICATION(db.s.c, '[1]'))",
    ] {
        let parsed = parse(sql);
        let rejected = match parsed {
            Err(e) => e,
            Ok(a) => a
                .capabilities(
                    &shirokuma_sql::classify::NoDefinitions,
                    &shirokuma_sql::classify::NameScope::default(),
                )
                .expect_err(sql),
        };
        assert!(
            matches!(
                rejected.code,
                ErrorCode::InvalidParameterValue
                    | ErrorCode::SyntaxError
                    | ErrorCode::FeatureNotSupported
            ),
            "{sql}: {rejected:?}"
        );
    }
    let scalar = parse("SELECT FORECAST(db.s.f, 1) FROM t").unwrap();
    assert_eq!(
        scalar
            .capabilities(
                &shirokuma_sql::classify::NoDefinitions,
                &shirokuma_sql::classify::NameScope::default()
            )
            .unwrap_err()
            .code,
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn ml_model_create_accepts_valid_qualified_columns_and_forecast_periods() {
    for sql in [
        "CREATE ML MODEL db.s.f0 TYPE = FORECAST AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.f1 TYPE = FORECAST AS SELECT s.ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.f2 TYPE = FORECAST AS SELECT db.s.t.ts, db.s.t.y FROM db.s.t",
        "CREATE ML MODEL db.s.f3 TYPE = FORECAST AS SELECT t.ts, t.y FROM db.s.t",
        "CREATE ML MODEL db.s.f4 TYPE = FORECAST AS SELECT \"S\".ts, \"S\".y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.f5 TYPE = FORECAST AS SELECT \"T\".ts, \"T\".y FROM db.s.t",
        "CREATE ML MODEL db.s.f6 TYPE = FORECAST AS SELECT \"db\".\"s\".\"t\".ts, \"db\".\"s\".\"t\".y FROM \"db\".\"s\".\"t\"",
        "CREATE ML MODEL db.s.a0 TYPE = ANOMALY_DETECTION AS SELECT ts, y FROM db.s.t",
        "CREATE ML MODEL db.s.a1 TYPE = ANOMALY_DETECTION AS SELECT s.ts, s.y FROM db.s.t AS s",
        "CREATE ML MODEL db.s.a2 TYPE = ANOMALY_DETECTION AS SELECT db.s.t.ts, db.s.t.y FROM db.s.t",
        "CREATE ML MODEL db.s.a3 TYPE = ANOMALY_DETECTION AS SELECT \"S\".ts, \"S\".y FROM db.s.t AS s",
    ] {
        let parsed = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert!(
            matches!(
                parsed.statement,
                Statement::Command(Command::CreateMlModel { .. })
            ),
            "{sql}"
        );
    }
    for periods in [1_u16, 64, 65, 120] {
        let sql = format!("SELECT * FROM TABLE(FORECAST(db.s.f, {periods}))");
        let plan = shirokuma_sql::ml::inference_sql(&sql).unwrap().unwrap();
        assert_eq!(plan.periods, Some(periods), "{sql}");
        let parsed = parse(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        parsed
            .capabilities(
                &shirokuma_sql::classify::NoDefinitions,
                &shirokuma_sql::classify::NameScope::default(),
            )
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    for periods in [0, 121] {
        let sql = format!("SELECT * FROM TABLE(FORECAST(db.s.f, {periods}))");
        assert_eq!(
            shirokuma_sql::ml::inference_sql(&sql).unwrap_err().code,
            ErrorCode::InvalidParameterValue,
            "{sql}"
        );
        let rejected = match parse(&sql) {
            Err(e) => e,
            Ok(a) => a
                .capabilities(
                    &shirokuma_sql::classify::NoDefinitions,
                    &shirokuma_sql::classify::NameScope::default(),
                )
                .expect_err(&sql),
        };
        assert_eq!(rejected.code, ErrorCode::InvalidParameterValue, "{sql}");
    }
}

#[test]
fn ml_model_show_describe_drop_visibility_and_no_artifact() {
    let mut fx = Fx::new();
    fx.all(
        "CREATE DATABASE DB; CREATE SCHEMA DB.S; USE SCHEMA DB.S; \
         CREATE TABLE DB.S.SALES (TS BIGINT, Y DOUBLE)",
    );
    let p = fx.cat.principal(&fx.session);
    let roles = fx.cat.role_set(&p).unwrap();
    let table = fx
        .cat
        .resolve(
            &p,
            ObjectKind::Table,
            fx.session.name_context(),
            &shirokuma_core::ident::ObjectName::parse("DB.S.SALES", false).unwrap(),
        )
        .unwrap();
    let scope = VisibilityScope::new(
        p.user.unwrap(),
        roles.primary(),
        roles.all().clone(),
        BTreeMap::new(),
        BTreeMap::from([(table, fx.cat.object(table).unwrap().version)]),
    );
    let detail = MlModelDetail::new(
        MlModelKind::Forecast,
        "SELECT \"TS\", \"Y\" FROM \"DB\".\"S\".\"SALES\"",
        vec![table],
        scope,
    )
    .unwrap();
    fx.cat
        .create_ml_model(
            &p,
            fx.session.name_context(),
            ObjectId(5000),
            NewObject::new(
                ObjectKind::MlModel,
                shirokuma_core::ident::ObjectName::parse("DB.S.F", false).unwrap(),
                Detail::MlModel(detail),
            ),
            7,
            b"secret-artifact".to_vec(),
            Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
        )
        .unwrap();

    let shown = fx.run("SHOW ML MODELS IN SCHEMA DB.S");
    assert_eq!(shown.rows.len(), 1);
    assert!(shown.rows[0].iter().any(|v| *v == Value::Text("F".into())));
    assert!(
        shown.rows[0]
            .iter()
            .any(|v| *v == Value::Text("FORECAST".into()))
    );
    assert!(shown.rows[0].contains(&Value::Int(7)));
    let shown_text = serde_json::to_string(&shown).unwrap();
    assert!(!shown_text.contains("secret-artifact"));
    assert!(!shown_text.contains("SELECT"));
    assert_eq!(fx.run("SHOW ML MODELS").rows.len(), 1);

    let described = fx.run("DESCRIBE ML MODEL DB.S.F");
    let described_text = serde_json::to_string(&described).unwrap();
    assert!(described_text.contains("FORECAST"));
    assert!(described_text.contains("\"F\""));
    assert!(!described_text.contains("secret-artifact"));
    assert!(!described_text.contains("SELECT"));

    fx.all(
        "CREATE ROLE ANALYST; GRANT ROLE ANALYST TO ROLE ACCOUNTADMIN; \
         GRANT USAGE ON DATABASE DB TO ROLE ANALYST; \
         GRANT USAGE ON SCHEMA DB.S TO ROLE ANALYST; \
         GRANT USAGE ON ML MODEL DB.S.F TO ROLE ANALYST; USE ROLE ANALYST",
    );
    assert_eq!(fx.run("SHOW ML MODELS").rows.len(), 1);
    assert!(!fx.run("DESCRIBE ML MODEL DB.S.F").rows.is_empty());
    assert_eq!(
        fx.try_run("DROP ML MODEL DB.S.F").unwrap_err().code,
        ErrorCode::InsufficientPrivileges
    );
    fx.all("USE ROLE ACCOUNTADMIN; REVOKE USAGE ON ML MODEL DB.S.F FROM ROLE ANALYST; USE ROLE ANALYST");
    assert_eq!(fx.run("SHOW ML MODELS").rows.len(), 0);
    assert_eq!(
        fx.try_run("DESCRIBE ML MODEL DB.S.F").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    fx.all("USE ROLE ACCOUNTADMIN; DROP ML MODEL DB.S.F");
    assert_eq!(fx.run("SHOW ML MODELS").rows.len(), 0);
    assert_eq!(
        fx.try_run("DESCRIBE ML MODEL DB.S.F").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );

    // 通常の制御経路から学習を迂回できない。
    assert_eq!(
        fx.try_run("CREATE ML MODEL DB.S.G TYPE = FORECAST AS SELECT TS, Y FROM DB.S.SALES")
            .unwrap_err()
            .code,
        ErrorCode::FeatureNotSupported
    );
    assert_eq!(
        fx.try_run("ALTER ML MODEL DB.S.F RETRAIN")
            .unwrap_err()
            .code,
        ErrorCode::FeatureNotSupported
    );
}

#[test]
fn ai_model_statements_are_parsed() {
    assert_eq!(
        command(
            "CREATE AI MODEL my_ai MODEL_NAME = 'gpt-4' PURPOSES = (COMPLETE, EMBED) DIMENSION = 1024"
        ),
        Command::CreateAiModel {
            name: Name::simple("MY_AI"),
            model_name: "gpt-4".into(),
            purposes: vec!["COMPLETE".into(), "EMBED".into()],
            dimension: Some(1024),
        }
    );
    assert_eq!(
        command(
            "create ai model \"Mixed\" MODEL_NAME = 'org/model@v1' PURPOSES = (EMBED) DIMENSION = 8;"
        ),
        Command::CreateAiModel {
            name: Name::simple("Mixed"),
            model_name: "org/model@v1".into(),
            purposes: vec!["EMBED".into()],
            dimension: Some(8),
        }
    );
    assert_eq!(
        command("SHOW AI MODELS"),
        Command::Show {
            kind: ShowKind::AiModels,
            history: false,
            like: None,
            scope: ShowIn::Current,
            page: ShowPage::default(),
        }
    );
    assert_eq!(
        command("show ai models;").route(),
        shirokuma_contracts::capability::Route::Control
    );
    assert_eq!(
        command("DESCRIBE AI MODEL my_ai"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::AiModel,
            name: Name::simple("MY_AI"),
        }
    );
    assert_eq!(
        command("describe ai model \"Mixed\";"),
        Command::Describe {
            signature: None,
            object_type: ObjectType::AiModel,
            name: Name::simple("Mixed"),
        }
    );
    assert_eq!(
        command("DROP AI MODEL my_ai"),
        Command::Drop {
            signature: None,
            object_type: ObjectType::AiModel,
            if_exists: false,
            name: Name::simple("MY_AI"),
        }
    );
    assert_eq!(
        command("GRANT USAGE ON AI MODEL my_ai TO ROLE analyst"),
        Command::Grant {
            privileges: Privileges::List(vec!["USAGE".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::AiModel,
                name: Name::simple("MY_AI"),
            },
            to: "ANALYST".into(),
            with_grant_option: false,
        }
    );
    assert_eq!(
        command("REVOKE USAGE ON AI MODEL my_ai FROM ROLE analyst"),
        Command::Revoke {
            grant_option_for: false,
            privileges: Privileges::List(vec!["USAGE".into()]),
            on: GrantOn::Object {
                signature: None,
                object_type: ObjectType::AiModel,
                name: Name::simple("MY_AI"),
            },
            from: "ANALYST".into(),
            cascade: false,
        }
    );
    assert_eq!(
        command("SHOW AI MODELS").capabilities(),
        shirokuma_contracts::capability::Capabilities::READ
    );
}

#[test]
fn ai_model_create_rejects_invalid_definitions() {
    for sql in [
        "CREATE AI MODEL m MODEL_NAME = 'https://example.test/model' PURPOSES = (COMPLETE)",
        "CREATE AI MODEL m MODEL_NAME = 'org//model' PURPOSES = (COMPLETE)",
        "CREATE AI MODEL m MODEL_NAME = 'org/../model' PURPOSES = (COMPLETE)",
        "CREATE AI MODEL m MODEL_NAME = 'user:pass@model' PURPOSES = (COMPLETE)",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (BOGUS)",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (COMPLETE, COMPLETE)",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (COMPLETE) DIMENSION = 4",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (EMBED)",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (EMBED) DIMENSION = 0",
        "CREATE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (EMBED) DIMENSION = 4097",
        "CREATE OR REPLACE AI MODEL m MODEL_NAME = 'gpt-4' PURPOSES = (COMPLETE)",
        "GRANT SELECT ON AI MODEL m TO ROLE r",
        "GRANT USAGE ON AI MODEL m TO ROLE r WITH GRANT OPTION",
    ] {
        let err = parse(sql).expect_err(sql);
        assert!(
            matches!(
                err.code,
                ErrorCode::InvalidParameterValue | ErrorCode::SyntaxError
            ),
            "{sql}: {err:?}"
        );
    }
}

#[test]
fn ai_model_commands_grants_revoke_and_visibility() {
    let mut fx = Fx::new();
    let err = fx
        .try_run("CREATE AI MODEL MY_AI MODEL_NAME = 'org/model@v1' PURPOSES = (COMPLETE, EMBED) DIMENSION = 1024")
        .expect_err("CREATE AI MODEL requires an explicit grant");
    assert_eq!(err.code, ErrorCode::InsufficientPrivileges);
    fx.run("GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN");
    fx.run(
        "CREATE AI MODEL MY_AI MODEL_NAME = 'org/model@v1' PURPOSES = (COMPLETE, EMBED) DIMENSION = 1024",
    );
    let shown = fx.run("SHOW AI MODELS");
    assert_eq!(shown.rows.len(), 1);
    assert_eq!(shown.rows[0][1], Value::Text("MY_AI".into()));
    assert_eq!(shown.rows[0][2], Value::Text("org/model@v1".into()));
    assert_eq!(shown.rows[0][3], Value::Text("COMPLETE, EMBED".into()));
    assert_eq!(shown.rows[0][4], Value::Int(1024));
    let described = fx.run("DESCRIBE AI MODEL MY_AI");
    assert!(described.rows.iter().any(|row| {
        row.iter().any(|v| *v == Value::Text("MODEL_NAME".into()))
            && row.iter().any(|v| *v == Value::Text("org/model@v1".into()))
    }));
    assert!(described.rows.iter().any(|row| {
        row.iter().any(|v| *v == Value::Text("PURPOSES".into()))
            && row
                .iter()
                .any(|v| *v == Value::Text("COMPLETE, EMBED".into()))
    }));

    fx.run("CREATE ROLE ANALYST");
    fx.run("GRANT ROLE ANALYST TO ROLE ACCOUNTADMIN");
    fx.run("USE ROLE ANALYST");
    assert_eq!(fx.run("SHOW AI MODELS").rows.len(), 0);
    assert_eq!(
        fx.try_run("DESCRIBE AI MODEL MY_AI").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
    assert_eq!(
        fx.try_run("DROP AI MODEL MY_AI").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );

    fx.run("USE ROLE ACCOUNTADMIN");
    fx.run("GRANT USAGE ON AI MODEL MY_AI TO ROLE ANALYST");
    fx.run("USE ROLE ANALYST");
    assert_eq!(fx.run("SHOW AI MODELS").rows.len(), 1);
    assert_eq!(fx.run("DESCRIBE AI MODEL MY_AI").rows.len(), 4);
    assert_eq!(
        fx.try_run("DROP AI MODEL MY_AI").unwrap_err().code,
        ErrorCode::InsufficientPrivileges
    );

    fx.run("USE ROLE ACCOUNTADMIN");
    fx.run("REVOKE USAGE ON AI MODEL MY_AI FROM ROLE ANALYST");
    fx.run("USE ROLE ANALYST");
    assert_eq!(fx.run("SHOW AI MODELS").rows.len(), 0);
    assert_eq!(
        fx.try_run("DESCRIBE AI MODEL MY_AI").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );

    fx.run("USE ROLE ACCOUNTADMIN");
    assert_eq!(
        fx.try_run("CREATE AI MODEL MY_AI MODEL_NAME = 'org/model@v1' PURPOSES = (COMPLETE)")
            .unwrap_err()
            .code,
        ErrorCode::ObjectAlreadyExists
    );
    fx.run("DROP AI MODEL MY_AI");
    assert_eq!(fx.run("SHOW AI MODELS").rows.len(), 0);
    assert_eq!(
        fx.try_run("DESCRIBE AI MODEL MY_AI").unwrap_err().code,
        ErrorCode::ObjectNotFound
    );
}

#[test]
fn ai_history_classification_is_exact_and_read_only() {
    use shirokuma_contracts::capability::Capabilities;
    use shirokuma_sql::classify::{NameScope, NoDefinitions, is_ai_usage_history};

    let exact = "SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY";
    assert!(is_ai_usage_history(exact));
    assert!(is_ai_usage_history(&format!("{exact};")));
    assert!(is_ai_usage_history(
        "select * from shirokuma.account_usage.ai_usage_history"
    ));
    assert!(is_ai_usage_history(
        r#"SELECT * FROM "SHIROKUMA"."ACCOUNT_USAGE"."AI_USAGE_HISTORY""#
    ));
    assert!(!is_ai_usage_history(
        r#"SELECT * FROM "shirokuma"."ACCOUNT_USAGE"."AI_USAGE_HISTORY""#
    ));
    assert!(!is_ai_usage_history(&format!("{exact} WHERE 1 = 1")));
    assert!(!is_ai_usage_history(&format!("{exact};;")));
    assert!(!is_ai_usage_history(&format!("{exact}; SELECT 1")));
    let analysis = parse(exact).unwrap();
    assert_eq!(
        analysis.route,
        shirokuma_contracts::capability::Route::Control
    );
    assert_eq!(
        analysis
            .capabilities(&NoDefinitions, &NameScope::default())
            .unwrap(),
        Capabilities::READ
    );
}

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
        fx.run("USE ROLE ACCOUNTADMIN");
        fx.run("USE SECONDARY ROLES NONE");
        fx
    }

    fn try_run(&mut self, sql: &str) -> Result<shirokuma_contracts::result::ResultSet> {
        let a = parse(sql)?;
        let Statement::Command(cmd) = &a.statement else {
            panic!("not command");
        };
        self.ops += 1;
        let mut c = Control {
            catalog: &mut self.cat,
            session: &mut self.session,
            now: Timestamp(1_800_000_100 * Timestamp::MICROS_PER_SECOND),
            ids: &mut self.ids,
        };
        match c.execute(cmd, OperationId(self.ops))? {
            Outcome::Done(r) => Ok(r),
            Outcome::CreateTable(p) => c.publish_table(&p, Some(0)),
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    fn run(&mut self, sql: &str) -> shirokuma_contracts::result::ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    }

    fn all(&mut self, sql: &str) {
        for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            self.run(statement);
        }
    }
}

#[test]
fn model_statements_with_multiple_statements_are_syntax_errors() {
    for sql in [
        "CREATE AI MODEL m MODEL_NAME = 'x' PURPOSES = (COMPLETE); SELECT 1",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT 1; SELECT 2",
        "ALTER ML MODEL db.s.m RETRAIN; SELECT 1",
        "SHOW AI MODELS; SELECT 1",
        "SHOW ML MODELS IN SCHEMA db.s; SHOW TABLES",
        "DESCRIBE AI MODEL m; SELECT 1",
        "DROP AI MODEL m; SELECT 1",
        "GRANT USAGE ON AI MODEL m TO ROLE r; SELECT 1",
        "REVOKE USAGE ON ML MODEL db.s.m FROM ROLE r; SELECT 1",
        "SHOW AI MODELS;;",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT 1;;",
    ] {
        assert_eq!(
            parse(sql).expect_err(sql).code,
            ErrorCode::SyntaxError,
            "{sql}"
        );
    }
}

#[test]
fn malformed_model_statements_are_syntax_errors() {
    for sql in [
        "CREATE AI MODEL",
        "CREATE AI MODEL m MODEL_NAME = 'x'",
        "CREATE AI MODEL m MODEL_NAME = 'x' PURPOSES = ()",
        "CREATE AI MODEL m MODEL_NAME = 'x' PURPOSES = (COMPLETE) DIMENSION = nope",
        "CREATE ML MODEL db.s.m TYPE = FORECAST",
        "CREATE ML MODEL db.s.m TYPE = FORECAST AS SELECT FROM",
        "ALTER ML MODEL db.s.m",
        "SHOW AI MODELS IN SCHEMA db.s",
        "SHOW ML MODELS IN SCHEMA db.s.extra",
        "DESCRIBE AI MODEL",
        "DROP AI MODEL",
        "GRANT USAGE ON AI MODEL m TO ROLE",
        "REVOKE USAGE ON ML MODEL db.s.m FROM ROLE",
    ] {
        assert_eq!(
            parse(sql).expect_err(sql).code,
            ErrorCode::SyntaxError,
            "{sql}"
        );
    }
}

#[test]
fn model_words_in_unrelated_statements_are_not_false_positives() {
    assert!(matches!(
        command("CREATE TABLE ai_model (model_name VARCHAR, purposes VARCHAR)"),
        Command::CreateTable { .. }
    ));
    assert!(matches!(
        command("CREATE ROLE ai"),
        Command::CreateRole { .. }
    ));
    assert!(matches!(
        command("CREATE SCHEMA model"),
        Command::CreateSchema { .. }
    ));
    assert!(matches!(
        command("ALTER TABLE model RENAME TO model2"),
        Command::Rename {
            object_type: ObjectType::Table,
            ..
        }
    ));
    assert!(matches!(
        command("DROP TABLE ai_model"),
        Command::Drop {
            object_type: ObjectType::Table,
            ..
        }
    ));
    assert!(matches!(
        command("DESCRIBE TABLE model"),
        Command::Describe {
            object_type: ObjectType::Table,
            ..
        }
    ));
    assert!(matches!(
        command("SHOW TABLES LIKE '%AI MODEL%'"),
        Command::Show { .. }
    ));
    assert!(matches!(
        parse("SELECT model_name FROM ai_model").unwrap().statement,
        Statement::Query(_)
    ));

    let Command::Grant {
        privileges, on, to, ..
    } = command("GRANT CREATE AI MODEL ON ACCOUNT TO ROLE analyst")
    else {
        panic!("expected GRANT");
    };
    assert_eq!(privileges, Privileges::List(vec!["CREATE AI MODEL".into()]));
    assert_eq!(on, GrantOn::Account);
    assert_eq!(to, "ANALYST");

    let Command::Grant {
        privileges, on, to, ..
    } = command("GRANT CREATE ML MODEL ON SCHEMA db.s TO ROLE analyst")
    else {
        panic!("expected GRANT");
    };
    assert_eq!(privileges, Privileges::List(vec!["CREATE ML MODEL".into()]));
    assert_eq!(
        on,
        GrantOn::Object {
            object_type: ObjectType::Schema,
            name: Name(vec!["DB".into(), "S".into()]),
            signature: None,
        }
    );
    assert_eq!(to, "ANALYST");

    let Command::Revoke {
        privileges,
        on,
        from,
        ..
    } = command("REVOKE CREATE AI MODEL ON ACCOUNT FROM ROLE analyst")
    else {
        panic!("expected REVOKE");
    };
    assert_eq!(privileges, Privileges::List(vec!["CREATE AI MODEL".into()]));
    assert_eq!(on, GrantOn::Account);
    assert_eq!(from, "ANALYST");

    assert!(matches!(
        command("GRANT USAGE ON SCHEMA db.s TO ROLE analyst"),
        Command::Grant {
            on: GrantOn::Object {
                object_type: ObjectType::Schema,
                ..
            },
            ..
        }
    ));
}
