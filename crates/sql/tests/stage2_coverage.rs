//! 段階2の管理文と VARIANT 式のパーサ確認（仕様書 §9.13.2、§10.1.1）。

use shirokuma_contracts::capability::{Capabilities, Route};
use shirokuma_contracts::command::{Command, ObjectType};
use shirokuma_sql::classify::NoDefinitions;
use shirokuma_sql::{Statement, parse};

#[test]
fn describe_ml_model_is_parsed() {
    let analysis = parse("DESCRIBE ML MODEL db.s.forecast").unwrap();
    assert_eq!(analysis.route, Route::Control);
    let Statement::Command(Command::Describe {
        object_type, name, ..
    }) = analysis.statement
    else {
        panic!("expected DESCRIBE ML MODEL command");
    };
    assert_eq!(object_type, ObjectType::MlModel);
    assert_eq!(name.0, ["DB", "S", "FORECAST"]);
}

#[test]
fn task_history_table_function_is_parsed() {
    for sql in [
        "SELECT NAME, STATE, RUN_ID FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())",
        "SELECT * FROM TABLE(INFORMATION_SCHEMA.TASK_HISTORY())",
    ] {
        let analysis = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(analysis.route, Route::Warehouse, "{sql}");
        assert!(matches!(analysis.statement, Statement::Query(_)), "{sql}");
        assert_eq!(
            analysis
                .capabilities(&NoDefinitions, &Default::default())
                .unwrap(),
            Capabilities::READ,
            "{sql}"
        );
    }
}

#[test]
fn variant_copy_into_json_is_parsed() {
    let analysis = parse("COPY INTO raw_events FROM @st/in FILE_FORMAT=(TYPE=JSON)").unwrap();
    assert_eq!(analysis.route, Route::Warehouse);
    let Statement::Command(Command::CopyInto { spec }) = analysis.statement else {
        panic!("expected COPY INTO command");
    };
    assert_eq!(spec.target.0, ["RAW_EVENTS"]);
    assert_eq!(spec.stage.0, ["ST"]);
    assert_eq!(spec.path, "in");
    assert_eq!(spec.options.get("TYPE").map(String::as_str), Some("JSON"));
    assert_eq!(spec.match_by, "NONE");

    let analysis = parse(
        "COPY INTO raw_events FROM @st/in FILE_FORMAT=(TYPE=JSON STRIP_OUTER_ARRAY=TRUE) \
         MATCH_BY_COLUMN_NAME=CASE_SENSITIVE ON_ERROR=CONTINUE",
    )
    .unwrap();
    assert_eq!(analysis.route, Route::Warehouse);
    let Statement::Command(Command::CopyInto { spec }) = analysis.statement else {
        panic!("expected COPY INTO command");
    };
    assert_eq!(spec.target.0, ["RAW_EVENTS"]);
    assert_eq!(spec.stage.0, ["ST"]);
    assert_eq!(spec.path, "in");
    assert_eq!(spec.options.get("TYPE").map(String::as_str), Some("JSON"));
    assert_eq!(
        spec.options.get("STRIP_OUTER_ARRAY").map(String::as_str),
        Some("TRUE")
    );
    assert_eq!(spec.match_by, "CASE_SENSITIVE");
    assert_eq!(spec.on_error, "CONTINUE");
}
