//! Compare two physical plans for the same generated, unprotected input.
//! This is not a production query path. No external SQL or tables.
use datafusion::physical_planner::{DefaultPhysicalPlanner, PhysicalPlanner};
use shirokuma_engine::{engine::session, runtime};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    runtime::init()?;
    let ctx = session(&[])?;
    let regression = std::env::args().nth(1).as_deref() == Some("sparse");
    let sql = if regression {
        for ddl in [
            "CREATE TABLE sales AS SELECT value AS id FROM range(2000000)",
            "CREATE TABLE dim AS SELECT value AS k, value%7 AS wt FROM range(1000)",
        ] {
            ctx.sql(ddl).await?.collect().await?;
        }
        "SELECT d.wt, COUNT(*) FROM dim d JOIN (SELECT CASE WHEN id<0 THEN 0 ELSE id END AS k FROM sales) f ON d.k=f.k GROUP BY d.wt ORDER BY d.wt"
    } else {
        "SELECT COUNT(*),MIN(qty),MAX(qty) FROM (SELECT value%5000000 AS k, COUNT(*) AS qty FROM range(100000000) GROUP BY value%5000000) g"
    };
    let df = ctx.sql(sql).await?;
    let lp = df.clone().into_optimized_plan()?;
    let mut expected = None;
    for native in [false, true, true, false] {
        let plan = if native {
            df.clone().create_physical_plan().await?
        } else {
            DefaultPhysicalPlanner::default()
                .create_physical_plan(&lp, &ctx.state())
                .await?
        };
        runtime::reset_peaks();
        let now = std::time::Instant::now();
        let batches = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await?;
        let stats = runtime::stats();
        let batch = datafusion::arrow::compute::concat_batches(
            &df.schema().as_arrow().clone().into(),
            &batches,
        )?;
        println!(
            "native={native} time={:?} memory={} spill={} rows={}",
            now.elapsed(),
            stats.memory_peak,
            stats.spill_peak,
            batch.num_rows()
        );
        assert_eq!(batch.num_rows(), if regression { 7 } else { 1 });
        assert_eq!(expected.get_or_insert_with(|| batch.clone()), &batch);
    }
    Ok(())
}
