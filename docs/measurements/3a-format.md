# 3A 統合レビュー機械整形　仕様と検証記録

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の統合レビュー向け機械整形（ロジック変更なし） |
| 日時 | 2026-12-26 |
| 版 | 作業開始時 HEAD `dd713b6`。他担当の並行変更を含む作業ツリーで指定領域だけを変更 |
| 環境 | macOS、rustfmt 1.9.0-stable (8bab26f4f6 2026-07-14)、rustc 1.97.1。合成データ・既存オフラインキャッシュのみ |
| 対象外 | `crates/engine/**`、`crates/sql/src/viewcols.rs`、その他の `.rs`、計画・共通仕様書・既存差分、依存・外部アクセス・コミット・デプロイ |

## 仕様

- 次に示す対象22ファイルへ、各ファイル個別に `rustfmt --edition 2024 --config skip_children=true` を実行し、同じ設定の `--check` で確認する。全体の `cargo fmt --all` は実行しない。
- 変更は空白・改行・折り返し・末尾カンマのみの機械整形とし、トークン・ロジック・挙動は変更しない。
- Cloudflare（9）: `crates/adapters/cloudflare/src/account.rs`、`src/account/{columns,create,ctas,execute,export,pipe,recovery}.rs`、`tests/recovery.rs`
- Core（10）: `crates/core/src/catalog/{columns,dcl,ddl,mod,pipe,policy}.rs`、`src/operation.rs`、`tests/{ingest,tag,task}.rs`
- SQL（3）: `crates/sql/src/{bind,control}.rs`、`crates/sql/tests/ingest.rs`

## 検証記録

- 整形対象22ファイルのうち、整形前に `--check` が失敗したのは15ファイル（Cloudflare 7、Core 5、SQL 3）。残り7ファイルは既に適合しており無変化。
- 全22ファイルへ個別に整形を実行後、同設定の `--check` は22ファイルすべて合格（終了コード0）。整形前後の差分は15ファイルで、内容は空白・改行・折り返し・末尾カンマの変更のみだった。`git diff --check` も対象22ファイルで合格。
- 変更した15ファイル: Cloudflare `src/account/{columns,create,ctas,export,pipe,recovery}.rs` と `tests/recovery.rs`、Core `src/catalog/{mod,policy}.rs`・`src/operation.rs`・`tests/{ingest,task}.rs`、SQL `src/{bind,control}.rs`・`tests/ingest.rs`。指定外・禁止領域は未変更。
- 整形の回帰検査は同設定の `--check`（整形前失敗→整形後合格）とした。ロジック変更がないため新しい挙動試験は追加していない。既存の対象ローカル試験結果は次のとおり。

| コマンド | 結果 |
|---|---|
| `rtk cargo test --locked --offline -p shirokuma-adapters-cloudflare --test recovery` | 16件合格（1スイート） |
| `rtk cargo test --locked --offline -p shirokuma-adapters-cloudflare --lib` | 16件合格（1スイート） |
| `rtk cargo test --locked --offline -p shirokuma-core --test ingest --test tag --test task` | 27件合格（3スイート） |
| `rtk cargo test --locked --offline -p shirokuma-sql --test ingest --test control` | 74件合格（2スイート） |

## 未済・制限

- 全体の `cargo fmt --all -- --check` は、禁止領域のエンジン・`viewcols.rs` と並行担当の未整形ファイルを含むため実行していない。全体テスト・WASM ビルド・本番確認も今回の整形範囲外。
- エンジンと `viewcols.rs` は別担当のため未参照・未変更。並行変更との統合後の全体検査は統合時に実施する必要がある。
