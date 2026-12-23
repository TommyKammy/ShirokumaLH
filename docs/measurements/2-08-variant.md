# 2-08 VARIANT 型のローカル検証

2026-12-23（日本時間）。[段階2の計画](../plans/stage-2.md) と [互換仕様 §10.1.1](../spec/snowflake-compat.md#1011-半構造化データ2-08) に従って、基点 `c88a084` に 2-01〜2-08 の未コミット変更を重ねて検証した。ネイティブ版（Node）と Workers（wrangler dev）からローカルの Rust エンジン、Lakekeeper と SeaweedFS に接続した。

**2-08 の受け入れ条件 2 項目は両ローカル環境で合格。** Cloudflare 本番へのデプロイ、R2 上での試験、大規模データでの負荷測定は実施していない。

## 保存形式の判断

[エンジンの依存関係](../../crates/engine/Cargo.toml) は iceberg-rust 0.11.0 と DataFusion 54.2.0。[コミット作成処理](../../crates/engine/src/snapshot.rs) は Iceberg v2 に書き込みを限定している。既存の追記・更新・復旧・GC をそのまま使うため、計画にある JSON 文字列保存を採用した。VARIANT・OBJECT・ARRAY は別々の論理型で、物理型は Iceberg string、Arrow UTF-8。変更前のローカル環境で VARIANT 列の作成は FEATURE_NOT_SUPPORTED、PARSE_JSON は OBJECT_NOT_FOUND だった。

## 受け入れ条件

| 条件 | 実測結果 |
|---|---|
| 仕様に追加した関数と演算の契約 | PARSE_JSON・TRY_PARSE_JSON・TO_JSON・IS_NULL_VALUE、キーの大小文字と引用符、配列添字、VARCHAR・BIGINT への変換、TABLE 形式と LATERAL 形式の FLATTEN が合格。欠損・範囲外・SQL NULL・JSON null を区別した。 |
| VARIANT 列のマスキング | 管理者と制限ロールで直接参照、パス、WHERE、行アクセス制御と展開結果を比較した。独立試験では制限ロールでキャッシュの HIT を確認した後にマスクを追加。名前は Ada から hidden、配列は [10,20] から [0] に変わり、元の名前による絞り込みは 0 件、展開は 1 件、THIS も [0]。管理者は元の 2 要素を参照できた。 |

[SQL 結合試験](../../apps/edge/test/variant-contract.mjs) は [COPY 試験](../../apps/edge/test/copy-contract.mjs) から呼び出す。以下も確認した。

- 1 行 1 値の JSON、STRIP_OUTER_ARRAY、列名照合、明示的な null と欠損、ON_ERROR を検証。整数 `9007199254740993` と小数 `12345678901234567890.12345678901234567890` を文字列として桁落ちなく読み戻した。ブラウザー向けアップロードは API 経由で確認した。
- INSERT、INSERT SELECT、INSERT OVERWRITE、UPDATE、MERGE、CTAS の検証で、不正な JSON や対象型と合わない値を拒否した。非 NULL の VARIANT に JSON null は保存でき、SQL NULL は拒否された。
- 独立試験では WAP で追加した JSON が公開まで見えず、公開後に 2 行になった。BEFORE(STATEMENT) は元の 1 行、CLONE は元表の更新後も複製時の値を返した。不正な JSON の WAP 書き込みは拒否された。

## レビューと回帰試験

| 初版の問題 | 修正後の確認 |
|---|---|
| JOIN で同名の VARCHAR 列まで VARIANT として変換し、派生表の別名では型が失われた | 表・別名・スコープを使って解決。通常の文字列 `null` と `"plain"` は保持し、VARIANT の文字列は VARCHAR への変換で引用符が取れた。派生表と CTE でも確認。 |
| CTAS で VARIANT が VARCHAR になり、ビューの TO_JSON は VARIANT と表示された | CTAS の元列とパスは VARIANT、TO_JSON は VARCHAR。作成先に不正な JSON を挿入すると拒否。 |
| LATERAL FLATTEN のワイルドカードで内部列が表示され、要素ごとに入力全体を複製していた | 元表が 2 列の試験で `*` は 8 列、`d.*` は 2 列、`f.*` は 6 列。THIS の取得を切り離し、展開処理に上限を設けた。 |
| 型引数を受理し、列名照合で同一キーを上書きし得た | 3 型とも引数付きの宣言・キャストを拒否。半構造化列を含む JSON 取り込みで重複キーを検出し、文の中止と行単位の継続を確認。 |

共通の復旧試験では、INSERT SELECT の受付後に読み取り元へ列を追加すると、再起動時に新旧の列型情報の差で `OPERATION_ID_CONFLICT` が出た。入力を固定した処理の再認可ではスキーマに付随する列型情報を比較から外し、実行には受付時の情報を使うように修正。書き込み先のスキーマ、SQL、ロール、ポリシー、参照先の変更は引き続き拒否する。両環境で再起動後の確定行数と物理行 ID はともに 2 件で、後から足した行の混入と重複はなかった。

## 再実行の記録

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check` と `cargo clippy --workspace --all-targets -- -D warnings` | 合格 |
| `source deploy/native/env.sh` の後に `cargo test --workspace` | 574 件合格、7 件無視 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 295 件合格、1 件無視 |
| `pnpm typecheck`、`pnpm test` | 型検査合格。408 件合格、10 件スキップ、1 件 TODO。うち契約試験 7 件は別途両環境で実行 |
| `LH_TEST=copy`、`LH_TEST=ingest` で順に `bash scripts/stage-contracts.sh` を実行 | 両環境で VARIANT、COPY、アップロード、自動取り込み、重複防止と復旧が合格 |
| `LH_TEST=gc`、`LH_TEST=metadata` で順に `bash scripts/gc-contracts.sh` を実行 | 両環境で GC、WAP、メタデータ、結果キャッシュが合格 |
| `bash scripts/contracts.sh` | 通常 532、OIDC 19、管理者 19 ステップで両環境の結果が一致。復旧、MCP、タグ・アクセス履歴、Stream、Task、Resource Monitor も合格 |
| `bash deploy/cloudflare/check.sh` | ドライランとローカル移行・復元に合格 |

## 制約

JSON の深さは最大 128。FLATTEN は 1 階層で 1 入力値につき最大 100 万要素、展開時の推定サイズは 64 MiB まで。これはプロセス全体のメモリ上限ではない。再帰、OUTER・MODE・PATH 引数、Iceberg v3 への移行は対象外。macOS のリンク時に大きい `__eh_frame` の警告が出た。
