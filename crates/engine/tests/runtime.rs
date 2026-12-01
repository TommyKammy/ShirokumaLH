//! メモリの上限とディスクへの退避（計画06c）。上限を小さくして大きいソートを流し、退避して完走することと、
//! 最大値が記録されることを確かめる。設定はプロセスに1つ（`init_with`）なので、このファイルのテストは1本だけにする。

use shirokuma_engine::SecurityContext;
use shirokuma_engine::engine::base_session;
use shirokuma_engine::runtime;

#[tokio::test(flavor = "multi_thread")]
async fn a_large_sort_spills_under_the_memory_limit() {
    let spill = std::env::temp_dir().join(format!("shirokuma-spill-test-{}", std::process::id()));
    runtime::init_with(runtime::RuntimeSettings {
        memory_limit: Some(256 << 20),
        spill_dir: Some(spill.to_string_lossy().into_owned()),
        spill_limit: None,
        target_partitions: Some(4),
        max_concurrent_statements: None,
    })
    .unwrap();
    let before = runtime::stats();
    assert_eq!(before.memory_limit, Some(256 << 20));
    assert_eq!(before.target_partitions, 4);

    let ctx = base_session(&SecurityContext::default());
    let df = ctx
        .sql(
            "SELECT v, md5(CAST(v AS VARCHAR)) AS h FROM generate_series(1, 4000000) AS t(v) \
             ORDER BY h",
        )
        .await
        .unwrap();
    let batches = df.collect().await.unwrap();
    let rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    assert_eq!(rows, 4_000_000);

    let after = runtime::stats();
    assert!(after.spill_peak > 0, "the sort did not spill: {after:?}");
    assert!(
        after.memory_peak > 0 && after.memory_peak <= 256 << 20,
        "{after:?}"
    );
    assert_eq!(
        after.spill_used, 0,
        "spill files are removed after the query: {after:?}"
    );

    runtime::reset_peaks();
    let reset = runtime::stats();
    assert_eq!(reset.spill_peak, 0);
    assert_eq!(reset.memory_peak, reset.memory_reserved);
    let _ = std::fs::remove_dir_all(&spill);
}
