//! AI MODEL の管理文と ML MODEL の未対応（仕様書 §9.14.1）。

use shirokuma_contracts::command::{
    Command, GrantOn, Name, ObjectType, Privileges, ShowIn, ShowKind, ShowPage,
};
use shirokuma_contracts::result::Value;
use shirokuma_core::catalog::{BootstrapConfig, Catalog, FirstAdmin, SystemRoles};
use shirokuma_core::error::{ErrorCode, Result};
use shirokuma_core::id::{ExternalId, IdAllocator, ObjectId, OperationId, Timestamp};
use shirokuma_core::ident::Ident;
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
fn ml_model_statements_remain_feature_not_supported() {
    for sql in [
        "CREATE ML MODEL db.s.forecast TYPE = FORECAST AS SELECT ts, value FROM db.s.sales",
        "CREATE ML MODEL \"Db\".\"S\".\"M\" TYPE = CLASSIFICATION AS SELECT * FROM t;",
        "ALTER ML MODEL db.s.forecast RETRAIN",
        "alter ml model m retrain;",
        "SHOW ML MODELS",
        "SHOW ML MODELS IN SCHEMA db.s",
        "show ml models in schema s;",
        "DESC ML MODEL db.s.forecast",
        "DROP ML MODEL db.s.forecast",
        "grant usage on ml model db.s.forecast to role analyst;",
        "revoke usage on ml model db.s.forecast from role analyst;",
    ] {
        let err = parse(sql).expect_err(sql);
        assert_eq!(err.code, ErrorCode::FeatureNotSupported, "{sql}: {err:?}");
        assert!(err.message.contains("not supported yet"), "{sql}: {err:?}");
        assert!(!err.message.contains("2-20"), "{sql}: {err:?}");
    }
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
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    fn run(&mut self, sql: &str) -> shirokuma_contracts::result::ResultSet {
        self.try_run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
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
