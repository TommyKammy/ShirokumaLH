# 11 Snowflake方言のSQL面と振り分け

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画11 |
| 日時 | 2026-11-29 |
| 版 | ブランチ `feat/stage0-11-sql-surface`。sqlparser-rs 0.62.0（`=0.62.0` に固定。DataFusion 54.2.0 と同じ版）、DataFusion 54.2.0、iceberg-rust 0.11.0、Lakekeeper v0.15.1 |
| 環境 | ローカル。単体テストはI/Oなし（ネイティブと `wasm32-wasip1`）。結合テストは `deploy/native/compose.yaml`（Lakekeeper＋SeaweedFS＋PostgreSQL） |

## 受け入れ条件

すべて合格。

| 条件 | 結果 | テスト |
|---|---|---|
| 段階0の文について、パース・振り分け・実行結果を別々に記録し、すべて通る | 合格（下の表） | `crates/sql/tests/parse.rs`（パースと振り分け）、`crates/sql/tests/control.rs`（コアでの実行と束縛）、`crates/server/tests/sql.rs`（エンジンまで通した実行） |
| 段階1A・1Bの手書きの文の文法が仕様書に定義されている | 合格。[手書きの文の文法](../spec/sql-grammar.md)。パーサは段階1A・1Bの文を見分けて `FEATURE_NOT_SUPPORTED` を返す | `parse.rs` の `FEATURE_NOT_SUPPORTED` の確認 |
| sqlparserに任せる段階1までの文のパースの可否を、固定した版で記録する（出口の条件にはしない） | 記録した（下の表）。`EXPLAIN USING TEXT｜JSON` だけがパースできない | `crates/sql/tests/sqlparser_coverage.rs` |
| 能力の分類の単体テストが通る | 合格 | `crates/sql/tests/classify.rs` |
| ネイティブ版で `CREATE WAREHOUSE` → `USE WAREHOUSE` → `CREATE DATABASE` → `CREATE SCHEMA` → `CREATE TABLE` → `GRANT` → `SHOW GRANTS` → `SELECT` が通る | 合格。`POST /v1/sql` で順に実行し、`SHOW GRANTS` の結果と `SELECT` の行をArrow IPCで受け取る。`SHOW`・`DESCRIBE` はウェアハウス（エンジン）を使わない（`x-shirokuma-route: control`） | `crates/server/tests/sql.rs` の `stage0_statements_over_http` |

## 段階0の文: パース・振り分け・実行

「実行」は、制御プレーンの文はコアのカタログでの結果、ウェアハウスの文は束縛（名前の解決と認可）とエンジンでの実行の結果。

| 文 | パース | 振り分け | 能力 | 実行 |
|---|---|---|---|---|
| `USE ROLE`・`USE WAREHOUSE`・`USE [DATABASE]`・`USE SCHEMA` | 可 | 制御 | 読取 | 可。付与されていないロール・見えないオブジェクトは `OBJECT_NOT_FOUND` |
| `CREATE [OR REPLACE] ROLE [IF NOT EXISTS]`、`DROP ROLE` | 可 | 制御 | 管理 | 可 |
| `GRANT ROLE`・`REVOKE ROLE` | 可 | 制御 | 管理 | 可 |
| `GRANT priv ON <種類> name｜ACCOUNT｜FUTURE ...｜ALL ...`、`REVOKE ...` | 可 | 制御 | 管理 | 可。未知の権限は `INVALID_PRIVILEGE`。`REVOKE ... ON ALL` は段階1A |
| `GRANT OWNERSHIP ... [COPY｜REVOKE CURRENT GRANTS]` | 可 | 制御 | 管理 | 可 |
| `SHOW GRANTS [ON｜TO ROLE｜TO USER｜OF ROLE]`、`SHOW FUTURE GRANTS` | 可 | 制御 | 読取 | 可。列は `created_on`・`privilege`・`granted_on`・`name`・`granted_to`・`grantee_name`・`grant_option`・`granted_by` |
| `CREATE WAREHOUSE [WITH 属性]`、`SHOW WAREHOUSES`、`DESCRIBE WAREHOUSE` | 可 | 制御 | 管理／読取 | 可。作ったウェアハウスを現在のものにする（Snowflakeと同じ） |
| `CREATE DATABASE`、`SHOW DATABASES`、`DESCRIBE DATABASE` | 可 | 制御 | 管理／読取 | 可。作ったデータベースを現在のものにする |
| `CREATE SCHEMA [WITH MANAGED ACCESS]`、`SHOW SCHEMAS`、`DESCRIBE SCHEMA` | 可 | 制御 | 管理／読取 | 可。作ったスキーマを現在のものにする |
| `CREATE TABLE (列定義)` | 可 | 制御 | 管理 | 可。公開前の状態で作り、Iceberg側のテーブル（`d_<ID>`／`t_<ID>`）を作ってから公開する。Iceberg側で失敗したら公開しない |
| `ALTER TABLE ... SET｜UNSET MASKING POLICY`、`ALTER TABLE｜VIEW ... ADD｜DROP ROW ACCESS POLICY` | 可 | 制御 | 管理 | 可 |
| `SHOW TABLES`・`SHOW COLUMNS`・`DESCRIBE TABLE` | 可 | 制御 | 読取 | 可。権限のあるものだけを表示する |
| `CREATE [SECURE] VIEW ... AS SELECT`、`SHOW VIEWS`、`DESCRIBE VIEW` | 可 | 制御 | 管理／読取 | 可。作成時に参照先を作る人の権限で検査する。Secure Viewの定義は所有者だけに見せる |
| `CREATE｜ALTER ... SET BODY｜DROP｜SHOW｜DESCRIBE MASKING POLICY`・`ROW ACCESS POLICY` | 可 | 制御 | 管理／読取 | 可。本体が参照するテーブルを作成時に検査する。本体は所有者だけに見せる |
| `SELECT`（`WITH`・`QUALIFY`・`SAMPLE`） | 可 | WH | 読取（＋関数による） | 可。テーブルの `SELECT` とウェアハウスの `USAGE` を確かめる |
| `INSERT INTO t [(列)] VALUES｜SELECT` | 可 | WH | 書込（`SELECT` なら＋読取） | 可。対象の `INSERT` を確かめる |
| `UPDATE`・`DELETE` | 可 | WH | 書込＋読取 | 可。対象の `UPDATE`／`DELETE` と、条件で読むなら `SELECT` を確かめる |
| `BEGIN`・`COMMIT`・`ROLLBACK`（範囲外） | 可 | 制御 | なし | `BEGIN` は `FEATURE_NOT_SUPPORTED`、`COMMIT`・`ROLLBACK` は成功 |
| `DROP <種類>`、`TRUNCATE`（段階1Aの文） | 可 | 制御／WH | 管理／書込 | 可 |

ポリシーとビューは、エンジンまで通して確かめた（`crates/server/tests/sql.rs` の `policies_views_and_token_scope_over_http`）。分析者はテーブルの権限なしにビュー越しに読め、行アクセスポリシーで1行に絞られ、マスク列は `***` になる。

## sqlparserに任せる文のパースの可否

sqlparser-rs 0.62.0、`SnowflakeDialect`。

| 段階 | 文・式 | パース |
|---|---|---|
| 0 | `SELECT`（`WITH`・`QUALIFY`・`SAMPLE`・`TABLESAMPLE BERNOULLI`）、`INSERT ... VALUES｜SELECT`、`UPDATE ... FROM ... WHERE`、`DELETE ... USING ... WHERE`、ビューの本体（JOIN・集約） | 可 |
| 0 | マスキング・行アクセスの本体（`CASE`、`EXISTS` のサブクエリ、`IS_ROLE_IN_SESSION`、`IFF`、`SHA2`） | 可 |
| 1A | `EXPLAIN <文>` | 可 |
| 1A | `EXPLAIN USING TEXT｜JSON <文>` | **不可**（`USING` の後でパースが止まる） |
| 1A | `INFORMATION_SCHEMA` のビュー、`TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(...))`、`SYSTEM$CANCEL_QUERY` | 可 |
| 1A | 列の既定値（`CURRENT_TIMESTAMP()`） | 可 |
| 1B | `AT(TIMESTAMP => ...)`・`AT(OFFSET => ...)`・`BEFORE(STATEMENT => ...)` | 可 |
| 1B | `INSERT OVERWRITE`、`MERGE`、`seq.NEXTVAL`、`RESULT_SCAN`、`GET_QUERY_OPERATOR_STATS`、`GET_DDL`、`POLICY_REFERENCES`、`LATERAL FLATTEN` | 可 |
| 2 | ステージの直接参照（`SELECT $1 FROM @st (FILE_FORMAT => ...)`） | 可（`@st` を表関数として読む） |

`EXPLAIN USING TEXT｜JSON` は段階1Aまでに、sqlparser-rsへ修正を送るか、取り込まれるまで手書きパーサの側で `USING ...` を取り除いてから渡す（段階0の計画の不合格時の方針。フォークはしない）。

## 能力の分類

- **決め方**: 文の先頭の語ではなく、パースした結果で決める。手書きの文はコマンドの種類で決まる（`USE`・`SHOW`・`DESCRIBE` は読取、DDL・DCLは管理、`TRUNCATE` は書込、`COMMIT`・`ROLLBACK` はなし）。sqlparserの文は、`SELECT` が読取、`INSERT` が書込（`SELECT` で読めば＋読取）、`UPDATE`・`DELETE`・`MERGE` が書込＋読取で、さらに呼び出す関数の能力を足す。
- **関数**: 組み込み関数の表（`crates/sql/src/functions.rs`）に能力を載せる。`seq.NEXTVAL` は書込、`SYSTEM$CANCEL_QUERY` は管理、AIの関数（`AI_COMPLETE` など）と `SNOWFLAKE.CORTEX.*` は外部送信。表になく、SQL UDFとしても解決できない関数は `OBJECT_NOT_FOUND` で拒否する。sqlparserが受け付けない種類の文（`SET`・`CALL` など）は `FEATURE_NOT_SUPPORTED` で拒否する。
- **展開**: 参照するビューの定義、テーブル・ビューに掛かったポリシーの本体、SQL UDFの本体を、カタログの定義（文の開始時の版）で展開して合成する。書き込みの対象のテーブルのポリシーも合成する（書き込み後の検査で評価するため）。循環する定義と、深さ32を超える入れ子は拒否する。直接の呼び出しとビュー・UDF越しの呼び出しで同じ分類になることをテストで確かめた。
- **トークンのスコープ**: `POST /v1/sql` の `scope`（能力の配列）を与えると、文の必要な能力をすべて含まなければ `INSUFFICIENT_PRIVILEGES`（403）で拒否する。計画08のMCPのトークンは、この判定を使う。読取だけのスコープで `INSERT`・`CREATE ROLE` が拒否され、`SELECT`・`SHOW` が通ることを確かめた。

## 設計の決定

- **crateの分担**: `crates/contracts` はコマンド型・能力・結果セット・ウェアハウスへ送る束縛の型（serdeだけに依存し、`no_std`）。`crates/sql` は手書きパーサ、sqlparserの呼び出し、能力の分類、制御プレーンの実行（コアの `Catalog` と `Session` を受け取る）、ウェアハウスの文の束縛。どちらも `wasm32-unknown-unknown` でビルドでき、`wasm32-wasip1` でテストが通る（CIのwasmジョブに追加）。I/O・時刻・ID生成は外から渡す。
- **識別子の正規化**: エンジンは識別子の正規化を無効にしている（計画03）。制御プレーンは、ウェアハウスに送る文の識別子を、引用符なしは大文字にして引用符で囲む形に書き換え、テーブル・ビューの名前を `"DB"."SCHEMA"."NAME"` に書き換える。束縛の名前（`DB.SCHEMA.NAME`）と揃うので、エンジンは名前の解決をしない。関数名は書き換えない。名前に `.` を含むオブジェクトは、束縛の名前と区別できないので、段階0ではクエリで使えない（`FEATURE_NOT_SUPPORTED`）。
- **ビューとポリシーの束縛**: ビューの中は所有ロールの権限で解決する（definer）。ポリシーの本体の中のマッピングテーブルは、ポリシーの所有ロールの権限で解決する。ポリシーの本体の識別子も正規化するので、引数名（正規化済み）と本体の参照が一致する。ビュー・ポリシーの所有者かどうかを `visible` に入れ、エンジンが表示の可視性（仕様書 §8.5）に使う。
- **テーブルを作る順序**: 仕様書 §3.3 のとおり、制御プレーンで公開前の状態にしてから、Iceberg側のテーブルを作り、公開する。型の検査をIcebergへの要求の前に行う。Iceberg側の作成か公開に失敗したら公開しない。

## 段階0で残したこと

- ネイティブ版の制御プレーンは、カタログとセッションをメモリに置く（再起動で消える）。永続化（SQLite／PostgreSQL）、認証（計画08・09）、版の組の固定と取り直し（仕様書 §4.3の13。計画07）は後の計画で入れる。`POST /v1/sessions` は利用者の名前だけでセッションを作る開発用の入口。
- ネイティブ版の `CREATE TABLE` は、計画05aの操作の台帳を通していない（操作IDを証跡に使うだけ）。公開できなかったIceberg側のテーブルは回収の手順（仕様書 §7.4）が消す前提で、回収の手順は段階1で入れる。
- 列の既定値（`DEFAULT`）はパースして検査するが、実行は `FEATURE_NOT_SUPPORTED`（段階1A）。
- ウェアハウスの状態（停止・起動）は判定に使っていない。現在のウェアハウスがあり、`USAGE` があることだけを確かめる（ウェアハウスの起動は計画06b・07）。
