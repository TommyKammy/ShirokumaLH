# 1B-06 MERGE と INSERT OVERWRITE

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1bの計画)と[互換仕様](../spec/snowflake-compat.md) §8.4、§9.11 に基づく。

## 判定

**ローカルの受け入れ条件2項目に合格。** Node と Wrangler のローカル Workers から Rust エンジン、Lakekeeper、SeaweedFS に接続した。競合の試験はエンジンから同じ Iceberg テーブルに2件のコミットを送った。Cloudflare 本番での性能・費用は測定していない。

| 受け入れ条件 | 観測結果 |
|---|---|
| 制限付きロールの MERGE 後も見えない行が残る | 両環境で、挿入1件・更新2件・削除1件をまとめて実行した。管理者から確認すると、非表示の西地区の行は全列が元のまま。別の文でその行のキーを直接指定しても削除0件だった。 |
| 同時コミットで一方だけを反映する | 同じ親から2件を準備し、MERGE 同士、MERGE と INSERT OVERWRITE の2組を並行送信した。いずれも1件だけ成功し、他方は `COMMIT_CONFLICT`。再読込結果は成功した側の1行だけだった。 |

## ポリシーと行の保持

[MERGE の実装](../../crates/engine/src/merge.rs)では、ポリシー適用後の入力と対象を結合し、各行の処理を句の順に決める。結合・条件・代入式に渡すのは利用者に見える値。対象のファイルを再度読むときは Iceberg の削除情報を反映し、変更しない列を元の値のまま書き戻す。新しい行と変更行が行アクセスポリシーを満たすことを確認してから、1つのスナップショットにまとめる。

[専用結合試験](../../apps/edge/test/merge-contract.mjs)で、制限付きロールには東地区だけを表示し、両表のメールを `***` にマスクした。結合条件には対象のメールが `***` に等しいことを指定した。

| ID | 操作 | 管理者が確認した結果 |
|---|---|---|
| 1 | 金額だけを更新 | 10 + 11 = 21。メールの元の値を保持 |
| 2 | 行制限で非表示 | 西地区、元のメール、金額20をすべて保持 |
| 3 | 条件付き削除 | 行なし。後続の更新句は適用されなかった |
| 4 | `SET email = a.email` | マスク後の `***` を保存 |
| 5 | 入力表から挿入 | マスク後の `***` と金額55を保存 |

- 更新・挿入によって西地区の行を作る操作は `POLICY_VIOLATION`。同じ文にある削除も反映されなかった。準備中にマッピング表から許可行を削除した場合も、元の対象行を保持した。
- [物理行IDの試験](../../crates/engine/tests/dml/row_ids.rs)では、更新行と変更しない行の UUID を保持し、削除行の UUID は消え、挿入行だけに新しい UUID が付いた。[DML の試験](../../crates/engine/tests/dml.rs)では Iceberg の等値削除済みの行が復活しないことも確認した。
- ビューから空の表への初回 MERGE は4件挿入、同じ内容を新しい操作で実行すると全件数が0。元の MERGE のクエリIDを `BEFORE(STATEMENT => ...)` で参照すると変更前の4行を取得できた。

## 全件置換、権限と復旧

- `INSERT OVERWRITE` は行アクセスポリシーのある対象表に対し、管理者・一般ロールとも `FEATURE_NOT_SUPPORTED`。ポリシーのない対象には VALUES とマスク済み SELECT から置換でき、0行の SELECT は表を空にした。受付後に別の操作で挿入した行は、古い版からの置換が拒否されて残った。
- MERGE の対象の SELECT と各変更権限、入力の SELECT を個別に取り消し、新規の操作と同じIDの再送が拒否されることを確認した。全件置換も対象の INSERT・DELETE と入力の SELECT を再確認する。
- 両文でカタログへのコミット成功後にエンジンからの応答を失わせた。結果不明の後に同じIDで2回再送したところ、各文でコミット送信は通算1回、カタログ照合も1回。金額21への加算は1回だけで22になり、全件置換の結果も4行だった。

## 対応範囲

[文法と権限](../spec/sql-grammar.md#段階1b)を参照。複数の入力行が同じ対象行を変更する場合は `INVALID_PARAMETER_VALUE` で文全体を拒否する。`WHEN NOT MATCHED BY SOURCE`、`ALL BY NAME`、複数列へのタプル代入は対象外。今回の実装は結合結果をメモリに集めるため、大規模な結合でのメモリ使用量は別途測定が必要。

## 回帰試験

- Rust は432件成功、7件は既定で除外。フォーマット、依存関係検査と Clippy に合格した。
- TypeScript の型検査と356件の通常テストが成功し、10件スキップ、1件 TODO。初回に失敗した Node の終了時の稼働時間テストは、ビルド後の再実行で合格した。
- ブラウザと CLI の回帰試験は各環境で19項目を確認した。共通試験は通常530手順、OIDC 19手順、管理者操作19手順で両環境の結果が一致した。
- [SQL と MCP の再送試験](../../apps/edge/test/insert-contract/select-mcp.mjs)では、SQL で全件置換し、MCP で MERGE を実行した。それぞれ反対の経路で同じ操作IDを再送し、件数と最終値が初回実行のまま保たれた。両文とも読み取り専用スコープでは拒否された。既存の停止・再起動と物理行IDの照合も完了した。

## 再現方法

ローカルの開発スタックを起動し、リポジトリ直下で順番に実行する。

```sh
LH_TEST=merge bash scripts/gc-contracts.sh
(source deploy/native/env.sh && cargo test --workspace)
cargo fmt --all -- --check
scripts/check-zero-deps.sh
cargo clippy --workspace --all-targets -- -D warnings
pnpm typecheck && pnpm test
SHIROKUMA_BROWSER_TEST=1 CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" bash scripts/contracts.sh
```
