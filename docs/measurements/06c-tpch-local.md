# 06c 保護込みのクエリ実行とTPC-H（ローカル、SF1）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画06c（ローカルで確かめる範囲: SF1の22本が参照の結果と一致する） |
| 日時 | 2026-12-01 |
| 版 | ブランチ `feat/stage0-06c-tpch`。DataFusion 54.2.0、iceberg-rust 0.11.0、Lakekeeper v0.15.1、SeaweedFS 4.55。データ生成 `tpchgen-cli` 4.0.0、参照のエンジン DuckDB 2.0.1 |
| 環境 | ローカル。Apple M3 Ultra（32コア、512 GiB）、macOS 27.2.1。Colimaのプロファイル `shirokumalh` 上の `deploy/native/compose.yaml`。テストは `--release` で、エンジンはテストのプロセス内で動く |
| 対象 | `crates/server/tests/tpch.rs`、`tools/tpch/`、`crates/engine/src/load.rs` |
| 条件 | SF1（`tpchgen-cli parquet -s 1`）。各クエリ1回（ウォーム。5回の中央値ではない）。時間は参考値で、判定に使わない。【本番】（Containersの `standard-4` でSF10）の測定は行っていない |

## 結果

**合格**。TPC-H SF1の22本が、保護なしと保護ありの両方で、参照の結果と一致した。

- **経路**: 制御プレーンのSQLの入口（構文の解析 → 名前の解決と認可・束縛 → エンジン）を通す。テーブルは `CREATE TABLE`（`NUMBER(15,2)`・`DATE`・`VARCHAR`・`BIGINT`・`INTEGER`）で作り、データは生成したParquetを直接取り込む（`Engine::load_parquet`。SF1の8表、計8,666,245行を約5秒）。
- **参照**: 別のエンジン（DuckDB）で、同じParquetに同じクエリを流した結果（`tools/tpch/reference.sh`）。Q1の結果はTPC-Hの公式のSF1の答えとも一致する（生成したデータの確認）。
- **比べ方**: 行の順序を含めて比べる。数値は1セント（0.01）か相対1e-9の誤差を許す（TPC-Hの答え合わせの規則。`AVG` の桁の違いを吸収する）。
- **保護あり**: 1回目の後に、`lineitem` に行アクセスポリシー（`CURRENT_ROLE() = 'ACCOUNTADMIN' OR k < 0`）、`orders.o_comment` と `customer.c_phone` にマスキングポリシー（ACCOUNTADMINには元の値）を付けて、同じ22本を流した。実行者はACCOUNTADMINなので結果は変わらない。保護の境界（`PolicyBarrier`）が計画に入っていることを `EXPLAIN` で確かめた。Q13は `o_comment`、Q22は `c_phone` をマスクを通して読む。

| クエリ | 行数 | 保護なし（秒） | 保護あり（秒） |
|---|---|---|---|
| Q1 | 4 | 0.35 | 0.32 |
| Q2 | 100 | 0.21 | 0.20 |
| Q3 | 10 | 0.46 | 0.44 |
| Q4 | 5 | 0.27 | 0.27 |
| Q5 | 5 | 0.54 | 0.48 |
| Q6 | 1 | 0.26 | 0.26 |
| Q7 | 4 | 0.55 | 0.54 |
| Q8 | 2 | 0.71 | 0.65 |
| Q9 | 175 | 0.81 | 0.72 |
| Q10 | 20 | 0.52 | 0.53 |
| Q11 | 1048 | 0.16 | 0.16 |
| Q12 | 2 | 0.38 | 0.35 |
| Q13 | 42 | 0.33 | 0.33 |
| Q14 | 1 | 0.41 | 0.41 |
| Q15 | 1 | 0.59 | 0.58 |
| Q16 | 18314 | 0.12 | 0.12 |
| Q17 | 1 | 0.73 | 0.69 |
| Q18 | 57 | 0.58 | 0.52 |
| Q19 | 1 | 0.50 | 0.50 |
| Q20 | 186 | 0.48 | 0.48 |
| Q21 | 100 | 0.79 | 0.76 |
| Q22 | 7 | 0.10 | 0.10 |

時間はウォームで1回ずつ。カタログとS3（SeaweedFS）は同じマシンのColimaの中にある。ここでは、保護の境界がこの規模で目立つ遅れを作らないことだけを見る。

## 分かったこと

- **DataFusion 54は、導出表とCTEの列の別名（`(SELECT ...) AS x (a, b)`）で、内側の列名を小文字にしてしまう。** 列の別名を当てるときに、内側の列を名前の文字列から作り直し、識別子の正規化をかける（エンジンは `enable_ident_normalization = false` にしているが、この経路には効かない）。ShirokumaLHは識別子を大文字にして引用符で囲んで渡すので、`No field named c_custkey` で失敗した（Q13）。エンジンで、計画の前に、列の別名の付いた導出表・CTEを外側の `SELECT` で包み、外側の選択項目の別名で名前を付け直す書き換えを入れた（`ColumnAliases`。選択項目の数が同じで、ワイルドカードがないときだけ）。内側の出力の名前は変えない（内側の `ORDER BY`・`GROUP BY`・`HAVING`、集合演算の `ORDER BY` が参照していても壊さない）。別名のない列への参照にはその列名を、式には既存の名前と重ならない新しい別名を付ける。問い合わせ・ビューの定義・`EXPLAIN` を、書き換えた文から計画する。回帰のテスト: `crates/engine/tests/catalog.rs` の `column_alias_lists_keep_upper_case_names`。
- 残りの21本は、最初から通った。DuckDBのTPC-Hのクエリ（置換のパラメータを埋めたもの）を、そのまま使える（`CAST('1998-09-02' AS date)`、`substring(x FROM 1 FOR 2)`、`EXTRACT`、`EXISTS`、相関副問い合わせ、CTE）。

## 本番（06c）に向けて

- SF10の取り込みは、同じ `Engine::load_parquet` を使える（Container内のエンジンから、R2へ書く）。SF10のParquetは約3〜4 GBで、R2の無料枠（10 GB）に収まる。
- 本番では、最初の結果までの時間、メモリとspillの最大値、2〜4本の並行を測る（`docs/ops/cloudflare-cost-guard.md` の§3.4: `standard-4` は約0.40ドル/時）。ContainerからR2への読み込みが通信料に数えられるかを、06bの本番で先に確かめる。

## 再現の手順

```bash
tpchgen-cli parquet -s 1 -o target/tpch/sf1
tools/tpch/reference.sh target/tpch/sf1
deploy/native/up.sh
source deploy/native/env.sh
SHIROKUMA_TPCH_DIR=$PWD/target/tpch/sf1 cargo test --release -p shirokuma-server --test tpch -- --nocapture
```

`SHIROKUMA_TPCH_QUERIES=13,22` で一部のクエリだけを流せる。`SHIROKUMA_TPCH_DIR` がなければテストは何もしない（CIでは流さない）。
