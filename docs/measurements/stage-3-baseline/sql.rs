// One-off observations for the stage 3 baseline. Use the real view planner with synthetic data.
use datafusion::arrow::array::{Int64Array, RecordBatch, StringArray};
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::datasource::MemTable;
use shirokuma_engine::SecurityContext;
use shirokuma_engine::policy::{
    Origin, ResolvedPolicies, ResolvedTable, ResolvedView, Scope, build_session,
};
use std::sync::Arc;

#[tokio::test]
async fn observe() {
    let batch = RecordBatch::try_from_iter([
        ("N", Arc::new(Int64Array::from_iter_values(0..1000)) as _),
        ("V", Arc::new(StringArray::from(vec!["null"; 1000])) as _),
    ])
    .unwrap();
    let table = ResolvedTable {
        name: "D.S.T".into(),
        provider: Arc::new(MemTable::try_new(batch.schema(), vec![vec![batch]]).unwrap()),
        origin: Origin::Managed,
        policies: ResolvedPolicies {
            column_types: vec![
                ("N".into(), "BIGINT".into()),
                ("V".into(), "VARIANT".into()),
            ],
            ..ResolvedPolicies::none()
        },
    };
    for sql in [
        "SELECT COUNT(*) AS C FROM D.S.T",
        "SELECT COUNT(*) AS C FROM D.S.T SAMPLE (0)",
        "SELECT COUNT(*) AS C FROM D.S.T SAMPLE (10)",
        "SELECT IS_NULL_VALUE(V) AS C FROM D.S.T WHERE N = 1",
        "SELECT LISTAGG('a', ',') AS C",
        "SELECT RLIKE('abc','a.*') AS C",
        "SELECT DECODE(1,1,'a','b') AS C",
        "SELECT IFF(TRUE,1,2) AS C",
        "SELECT DATEADD(day,1,DATE '2025-01-01') AS C",
        "SELECT DATEDIFF(day,DATE '2025-01-01',DATE '2025-01-02') AS C",
        "SELECT IS_NULL_VALUE(PARSE_JSON('null')) AS C",
    ] {
        let view = ResolvedView {
            name: "D.S.V".into(),
            sql: sql.into(),
            secure: false,
            visible: true,
            tables: vec![table.clone()],
            views: vec![],
            row_access: None,
            column_types: vec![],
            origin: Origin::Managed,
        };
        let scope = Scope {
            tables: vec![],
            views: vec![view],
        };
        let result: Result<_, Box<dyn std::error::Error>> = async {
            let ctx = build_session(SecurityContext::default(), scope).await?;
            let batches = ctx.sql("SELECT * FROM D.S.V").await?.collect().await?;
            Ok(pretty_format_batches(&batches)?.to_string())
        }
        .await;
        println!("{sql} => {result:?}");
    }
}
