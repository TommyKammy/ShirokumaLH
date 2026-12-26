# 3A-05 SAMPLE を含む結果のキャッシュ除外（統合レビュー修正）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の **3A-05（R3-10、R3-14）** の統合レビュー修正 |
| 日時 | 2026-12-26 |
| 基点 | HEAD `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c`。他担当の並行変更を含む作業ツリーで、指定領域だけを変更 |
| 環境 | macOS、Apple M3 Ultra。Cargo 1.97.1、rustc 1.97.1（既存のオフラインキャッシュを使用） |
| 対象 | `crates/sql/src/bind.rs` の `cache_volatile` 判定と、新規の専用回帰試験 `crates/sql/tests/sample_result_cache.rs` |
| 対象外 | エンジンの `SAMPLE` 抽出手順・乱数実装の変更、実ウェアハウス・Cloudflare・実データ、他担当の未コミット領域 |

## 仕様

- 結果キャッシュ（`ResultCacheInfo::eligible`）は、文全体を展開した後に非決定的な要素が1つでもあれば再利用対象にしない。
- `TableFactor` の `sample` が `Some` の場合は、割合・行数・対象が何であれ `cache_volatile` として扱い、`eligible` を `false` にする。
  - 対象テーブルに対する `SAMPLE` 句（`TableFactor::Table { sample: Some(_), .. }`）
  - 派生表に対する `SAMPLE` 句（`TableFactor::Derived { sample: Some(_), .. }`）
- 判定は式の関数呼び出しだけでなく、ビューの定義を展開した中身・ネストしたビュー・副問合せ（派生表、CTE、スカラ副問合せ、IN 副問合せ）を含む文全体の AST を対象にする。ビューは所有ロールの権限で解決する定義を書き換える際に同じ `Binder` へ判定結果を共有する。
- `SAMPLE` を含まない通常のテーブル参照・ビュー・副問合せは従来どおり再利用対象のままとする。
- エンジンは `SAMPLE` を実行時に無作為抽出するため、同じ SQL の再実行で同じ行集合になる保証がない。本修正は結果キャッシュ側で再利用を防ぐものであり、`SAMPLE` の抽出確率や乱数実装は変更しない。
- 既存のマスク関係差分（マスク列をクラスタリングキーにできない認可検査）は維持し、変更していない。

### 変更範囲

- `crates/sql/src/bind.rs`
  - `Rewriter::pre_visit_table_factor` の先頭に、`TableFactor::Table` と `TableFactor::Derived` の `sample: Some(_)` を検出して `binder.cache_volatile.set(true)` する判定を追加した。
- `crates/sql/tests/sample_result_cache.rs`（新規専用試験）
  - `SAMPLE` の直接指定、ビュー、ネストしたビュー、Secure View、派生表・CTE・スカラ副問合せ・IN 副問合せ、派生表への `SAMPLE` を検証する。
  - 対照として、`SAMPLE` を含まない通常の表・ビュー・副問合せが再利用可能のままであることを検証する。
- `docs/measurements/3a-cache.md`（本書）

## 検証記録

### 合成データと条件

- メモリ上のカタログに `DB.S.T (ID BIGINT)` を作成し、結果キャッシュの依存先が確定するよう合成 UUID でテーブルデータを登録した。
- ビュー・Secure View・派生表・CTE・副問合せは専用試験内で SQL から作成した。
- 判定対象は `bind()` が返す `WarehouseRequest.result_cache.eligible` とした。実データや実ウェアハウスは使用していない。

### 対象ローカル試験

| コマンド | 結果 |
|---|---|
| `rtk cargo test -p shirokuma-sql --test sample_result_cache` | 3 件合格（1 スイート） |
| `rtk cargo test -p shirokuma-sql --test result_cache` | 4 件合格（1 スイート、既存の結果キャッシュ回帰） |

### 期待値と観測値

| 条件 | 期待値 | 観測値 |
|---|---|---|
| `SELECT ID FROM T` | 再利用可能 | 一致（`eligible = true`） |
| `SELECT ID FROM T SAMPLE (0)` / `SAMPLE (10)` / `SAMPLE (100)` | 再利用不可 | 一致（すべて `eligible = false`） |
| `SELECT X.ID FROM T AS X SAMPLE (10)` | 再利用不可 | 一致（`eligible = false`） |
| `SAMPLE` のない通常ビューとネストした通常ビュー | 再利用可能 | 一致（`eligible = true`） |
| `SAMPLE` を含むビュー、そのネストしたビュー、ビュー内の副問合せ、Secure View | 再利用不可 | 一致（すべて `eligible = false`） |
| `SAMPLE` を含むビューを派生表・IN 副問合せから参照 | 再利用不可 | 一致（すべて `eligible = false`） |
| `SAMPLE` のない派生表・CTE | 再利用可能 | 一致（`eligible = true`） |
| `SAMPLE` を含む派生表、CTE、スカラ副問合せ、IN 副問合せ | 再利用不可 | 一致（すべて `eligible = false`） |
| 派生表自身への `SAMPLE (10)` | 再利用不可 | 一致（`eligible = false`） |

### 未済・対象外

- 全体の `cargo test` は並行実行中かつ指示の対象外のため実行していない。`cargo fmt --all` も指示により実行していない。
- エッジ・Cloudflare・実ウェアハウスを通した結果キャッシュの再実行試験は未実施。今回の変更は束縛時の再利用可否判定に限定し、実エンジン実行は既存の `SAMPLE` 実装と並行担当の確定後に結合確認が必要。
- 他の 3A-05 項目（VARIANT、関数、その他の SQL 正確性）および他担当の変更は本作業の対象外。
