//! TPC-Hの22本のクエリ（段階0の計画06cのローカルの受け入れ条件: SF1の22本が参照の結果と一致する）。
//!
//! 制御プレーンのSQLの入口（構文の解析 → 束縛 → エンジン）を通して実行する。テーブルは `CREATE TABLE` で作り、
//! データは生成したParquetを直接取り込む。参照の結果は、別のエンジン（DuckDB）で同じParquetに同じクエリを流した
//! もの（`tools/tpch/reference.sh`）。
//!
//! 時間がかかるので、`SHIROKUMA_TPCH_DIR`（Parquetと answers のあるディレクトリ）と
//! `SHIROKUMA_CATALOG_URI` の両方が設定されたときだけ実行する。
//!
//! 計画06c【本番】のための変数:
//! - `SHIROKUMA_TPCH_EXPORT=<dir>`: 束縛した要求（`POST /v1/statements` の本文）を `<dir>/{plain,protected}/qNN.json` に
//!   書き出す。Containersのエンジンで同じ文を流す（`tpch_replay.rs`）。
//! - `SHIROKUMA_TPCH_RUN=0`: 取り込みと書き出しだけを行い、このプロセスではクエリを流さない。
//!
//! クエリごとに、メモリの予約と退避の最大値（`shirokuma_engine::runtime`）も表示する。
//!
//! ```bash
//! tpchgen-cli parquet -s 1 -o target/tpch/sf1
//! tools/tpch/reference.sh target/tpch/sf1
//! deploy/native/up.sh && source deploy/native/env.sh
//! SHIROKUMA_TPCH_DIR=target/tpch/sf1 cargo test --release -p shirokuma-server --test tpch -- --nocapture
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use shirokuma_core::id::OperationId;
use shirokuma_engine::{Engine, EngineConfig, Evidence};
use shirokuma_server::control::{ControlConfig, ControlPlane};

mod tpch_support;
use tpch_support::{queries_dir, read_csv, rows_of, same_rows};

const TABLES: &[(&str, &str)] = &[
    (
        "region",
        "r_regionkey BIGINT, r_name VARCHAR, r_comment VARCHAR",
    ),
    (
        "nation",
        "n_nationkey BIGINT, n_name VARCHAR, n_regionkey BIGINT, n_comment VARCHAR",
    ),
    (
        "supplier",
        "s_suppkey BIGINT, s_name VARCHAR, s_address VARCHAR, s_nationkey BIGINT, s_phone VARCHAR, \
         s_acctbal NUMBER(15,2), s_comment VARCHAR",
    ),
    (
        "customer",
        "c_custkey BIGINT, c_name VARCHAR, c_address VARCHAR, c_nationkey BIGINT, c_phone VARCHAR, \
         c_acctbal NUMBER(15,2), c_mktsegment VARCHAR, c_comment VARCHAR",
    ),
    (
        "part",
        "p_partkey BIGINT, p_name VARCHAR, p_mfgr VARCHAR, p_brand VARCHAR, p_type VARCHAR, \
         p_size INTEGER, p_container VARCHAR, p_retailprice NUMBER(15,2), p_comment VARCHAR",
    ),
    (
        "partsupp",
        "ps_partkey BIGINT, ps_suppkey BIGINT, ps_availqty INTEGER, ps_supplycost NUMBER(15,2), \
         ps_comment VARCHAR",
    ),
    (
        "orders",
        "o_orderkey BIGINT, o_custkey BIGINT, o_orderstatus VARCHAR, o_totalprice NUMBER(15,2), \
         o_orderdate DATE, o_orderpriority VARCHAR, o_clerk VARCHAR, o_shippriority INTEGER, \
         o_comment VARCHAR",
    ),
    (
        "lineitem",
        "l_orderkey BIGINT, l_partkey BIGINT, l_suppkey BIGINT, l_linenumber INTEGER, \
         l_quantity NUMBER(15,2), l_extendedprice NUMBER(15,2), l_discount NUMBER(15,2), \
         l_tax NUMBER(15,2), l_returnflag VARCHAR, l_linestatus VARCHAR, l_shipdate DATE, \
         l_commitdate DATE, l_receiptdate DATE, l_shipinstruct VARCHAR, l_shipmode VARCHAR, \
         l_comment VARCHAR",
    ),
];

fn data_dir() -> Option<PathBuf> {
    let dir = std::env::var("SHIROKUMA_TPCH_DIR").ok()?;
    if std::env::var("SHIROKUMA_CATALOG_URI").is_err() {
        eprintln!("SHIROKUMA_CATALOG_URI is not set; skipping TPC-H");
        return None;
    }
    Some(PathBuf::from(dir))
}

#[tokio::test(flavor = "multi_thread")]
async fn tpch_queries_match_the_reference() {
    let Some(dir) = data_dir() else {
        eprintln!("SHIROKUMA_TPCH_DIR is not set; skipping TPC-H");
        return;
    };
    let engine = Arc::new(
        Engine::connect(&EngineConfig::from_env().unwrap())
            .await
            .unwrap(),
    );
    let control = ControlPlane::bootstrap(&ControlConfig {
        account: "TPCH".into(),
        admin_user: "ADMIN".into(),
    })
    .unwrap();
    let session = control.open_session("ADMIN").unwrap();
    let run = |sql: String| {
        let control = &control;
        let engine = &engine;
        let session = &session;
        async move { control.execute(engine, session, &sql, None).await }
    };
    let database = format!("TPCH_{}", uuid::Uuid::now_v7().simple());
    for sql in [
        "USE ROLE ACCOUNTADMIN".to_string(),
        "CREATE WAREHOUSE wh WITH WAREHOUSE_SIZE = XSMALL".into(),
        "USE WAREHOUSE wh".into(),
        format!("CREATE DATABASE {database}"),
        format!("CREATE SCHEMA {database}.sf"),
        format!("USE SCHEMA {database}.sf"),
    ] {
        run(sql.clone())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    // テーブルを作り、Parquetを取り込む。
    let started = Instant::now();
    for (name, columns) in TABLES {
        let sql = format!("CREATE TABLE {name} ({columns})");
        run(sql.clone())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let (ns, physical) = control
            .physical_table(&database, "sf", name)
            .unwrap()
            .unwrap();
        let report = engine
            .load_parquet(
                &ns,
                &physical,
                &dir.join(format!("{name}.parquet")),
                Evidence {
                    operation: OperationId(uuid::Uuid::now_v7().as_u128()),
                    child: 0,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("load {name}: {e:?}"));
        eprintln!("loaded {name}: {} rows", report.rows);
    }
    eprintln!("load: {:.1}s", started.elapsed().as_secs_f64());

    // 22本を流し、参照と比べる。1回目は保護なし、2回目は保護あり（行アクセスポリシーとマスキングポリシーを
    // 付ける。実行者のACCOUNTADMINにはすべての行と元の値を見せる本体なので、結果は変わらない。保護の境界と
    // マスクの書き換えを通った計画でも、参照と一致することを確かめる）。
    let mut failures = Vec::new();
    // `SHIROKUMA_TPCH_QUERIES=13,15` で、一部のクエリだけを流せる（調べる時のため）。
    let only: Option<Vec<u32>> = std::env::var("SHIROKUMA_TPCH_QUERIES")
        .ok()
        .map(|s| s.split(',').filter_map(|n| n.trim().parse().ok()).collect());
    let export = std::env::var("SHIROKUMA_TPCH_EXPORT")
        .ok()
        .map(PathBuf::from);
    let run_here = std::env::var("SHIROKUMA_TPCH_RUN").map_or(true, |v| v != "0");
    for protected in [false, true] {
        if protected {
            for sql in [
                "CREATE ROW ACCESS POLICY all_for_admin AS (k BIGINT) RETURNS BOOLEAN -> \
                 CURRENT_ROLE() = 'ACCOUNTADMIN' OR k < 0",
                "ALTER TABLE lineitem ADD ROW ACCESS POLICY all_for_admin ON (l_orderkey)",
                "CREATE MASKING POLICY hide_text AS (v VARCHAR) RETURNS VARCHAR -> \
                 CASE WHEN CURRENT_ROLE() = 'ACCOUNTADMIN' THEN v ELSE '***' END",
                "ALTER TABLE orders MODIFY COLUMN o_comment SET MASKING POLICY hide_text",
                "ALTER TABLE customer MODIFY COLUMN c_phone SET MASKING POLICY hide_text",
            ] {
                run(sql.to_string())
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            }
            // 保護の境界が計画に入っていることを確かめる（行アクセスとマスクの両方）。
            for (sql, table) in [
                ("EXPLAIN SELECT count(*) FROM lineitem", "LINEITEM"),
                ("EXPLAIN SELECT max(c_phone) FROM customer", "CUSTOMER"),
            ] {
                let r = run(sql.to_string()).await.unwrap();
                let plan = rows_of(&r.result.batches).concat().join("\n");
                assert!(
                    plan.contains("PolicyBarrier") && plan.contains(table),
                    "{sql}:\n{plan}"
                );
            }
        }
        let mode = if protected { "protected" } else { "plain" };
        for n in (1..=22).filter(|n| only.as_ref().is_none_or(|o| o.contains(n))) {
            let sql = std::fs::read_to_string(queries_dir().join(format!("q{n:02}.sql"))).unwrap();
            let sql = sql.trim().trim_end_matches(';').to_string();
            if let Some(export) = &export {
                let req = control
                    .bind_query(&session, &sql)
                    .await
                    .unwrap_or_else(|e| panic!("bind q{n:02}: {e:?}"));
                let out = export.join(mode);
                std::fs::create_dir_all(&out).unwrap();
                std::fs::write(
                    out.join(format!("q{n:02}.json")),
                    serde_json::to_vec_pretty(&req).unwrap(),
                )
                .unwrap();
            }
            if !run_here {
                continue;
            }
            let want = read_csv(&dir.join(format!("answers/q{n:02}.csv")));
            shirokuma_engine::runtime::reset_peaks();
            let started = Instant::now();
            match run(sql).await {
                Ok(r) => {
                    let got = rows_of(&r.result.batches);
                    let secs = started.elapsed().as_secs_f64();
                    match same_rows(&got, &want) {
                        Ok(()) => {
                            let st = shirokuma_engine::runtime::stats();
                            eprintln!(
                                "{mode} q{n:02}: ok ({} rows, {secs:.2}s, memory peak {} MiB, spill peak {} MiB)",
                                got.len(),
                                st.memory_peak >> 20,
                                st.spill_peak >> 20
                            )
                        }
                        Err(e) => {
                            eprintln!("{mode} q{n:02}: MISMATCH {e}");
                            failures.push(format!("{mode} q{n:02}: {e}"));
                        }
                    }
                }
                Err(e) => {
                    eprintln!("{mode} q{n:02}: ERROR {}: {}", e.code, e.message);
                    failures.push(format!("{mode} q{n:02}: {}: {}", e.code, e.message));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} queries failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
