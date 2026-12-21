# 1B-09 ワークベンチの1B画面

2026-12-21（日本時間）。[段階1の計画](../plans/stage-1.md#1bの計画)、[テーブル詳細](../ui/mockups/table-detail.html)、[クエリ履歴](../ui/mockups/query-history.html)に基づく。

## 判定

**ローカルのブラウザ試験で画面操作と監査の両条件に合格。** Wrangler の Workers とネイティブ版 Node に Chrome から接続した。ローカルの試験用 OIDC、Rust エンジン、Lakekeeper、SeaweedFS を使い、アカウント状態とテーブルは環境別に作成した。利用者による画面受け入れ、Cloudflare 本番の動作・費用の測定は含めていない。

| 画面 | 操作と観測結果 |
|---|---|
| データ → テーブル詳細 | 停止中のウェアハウスで列・権限・Time Travel タブを閲覧。明示的に照会するまで、閲覧には SHOW・DESCRIBE とセッションの設定だけを使用し、停止状態を維持した。 |
| DDLを表示 | GET_DDL で取得した CREATE TABLE に元の列と BIGINT 型を確認。画面からワークシートに移せる。 |
| CLONE | 複製先名に対応する SQL をプレビューし、操作 ID 付きで同じスキーマに複製した。既存の表を置き換える構文は使わない。 |
| Time Travel | 複製後、21 / first、22 / later を別の INSERT で追加。「変更を照会」で最初のクエリ ID を選び、「この時点を照会」で first があり later がないことを確認した。 |
| DROP・UNDROP | DROP 確認の初期フォーカスはキャンセル。Esc で元のボタンに戻り、改めて確認した SQL で削除した。データ一覧の「削除済み」から復元し、22 / later を確認した。 |
| クエリ履歴 | SELECT 42 AS ANSWER を選び「結果を開く」で 42、プロファイルで演算子の行を確認。Esc 後に起点へ復帰した。マスキングを解除した後は、解除前の結果の再取得を拒否し、結果表を表示しなかった。 |

## 監査と同時更新

[ブラウザ試験](../../apps/web/test/metadata-browser.mjs)で成功した8操作を環境ごとに検査した。各応答のクエリ ID を使って `SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY` を読み、経路 WEB、実行者、成功状態、リテラルを伏せた SQL の一致を確認した。新たな管理用 API は使用していない。

| 操作 | SQL |
|---|---|
| 保存結果 | `SELECT * FROM TABLE(RESULT_SCAN(...))` |
| プロファイル | `SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS(...)) ORDER BY OPERATOR_ID` |
| 表の定義 | `SELECT GET_DDL('TABLE', ...)` |
| 複製 | `CREATE TABLE ... CLONE ...` |
| 変更一覧 | `SELECT ... FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS(...)) ...` |
| 時点指定 | `SELECT * FROM ... AT(STATEMENT => ...) LIMIT 100` |
| 削除 | `DROP TABLE ...` |
| 復元 | `UNDROP TABLE ...` |

- CLONE と DROP は送信前に表示時の表 ID を再確認する。UNDROP は保持期間内の同名の最新削除を対象とし、同名の現行表がある場合は実行ボタンを表示しない。
- これら3操作は確認した応答の版を `expected_version` に指定する。制御プレーンは操作 ID の順番待ちの後、変更を受け付ける直前に照合する。最終 DESCRIBE の後でテスト用の表を同名の別の表に交換したところ、DROP は `STALE_TABLE_SELECTION` で止まり、交換後の列 REPLACED が残った。アカウント全体の版なので、他の変更でも再確認が必要になる場合がある。
- [変更一覧の専用試験](../../apps/edge/test/metadata-contract.mjs)では SELECT を持つ一般利用者にも他人の実行者名を返さないこと、SELECT 取消し後に一覧を取得できないことを確認した。表示元は[確定した文とスナップショットの対応](../../crates/adapters/cloudflare/src/account/snapshots.rs)。監査 SQL から表名を推測しない。

## 表示範囲

変更一覧は保持期間内の直近100件、過去のデータは先頭100行を表示する。履歴の SQL は監査用にマスクされた内容のままワークシートへ開き、自動実行しない。保存結果と統計には [1B-08 の制限](1b-08-metadata.md#保存結果の検証)を適用する。プロファイルは保護対象の内部を表示せず、計測値がない欄は「—」とする。

[Chrome の自動試験](../../apps/web/test/browser.mjs)で新しい7状態（保存結果、プロファイル、DDL、複製、変更一覧、過去のデータ、削除済み）について、幅1,440 px で axe の指定ルール違反は0件。幅390 px でページ全体の横はみ出しはなかった。表は領域内でスクロールできる。実際のスクリーンリーダーによる読み上げは未確認。

## 再現手順

ローカルの依存サービスを起動し、リポジトリ直下で順番に実行する。試験用の表の作成・削除は各試験が行う。

```sh
LH_TEST=metadata bash scripts/gc-contracts.sh
SHIROKUMA_BROWSER_TEST=1 CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" bash scripts/contracts.sh
pnpm typecheck && pnpm test
source deploy/native/env.sh
cargo fmt --all -- --check && scripts/check-zero-deps.sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -j 4
```

- Rust は436件合格、7件は通常実行の対象外。整形・依存関係・Clippy の検査に合格した。
- TypeScript は型検査と366件の試験に合格、10件スキップ、1件未実装。ワークベンチの52件には引用した識別子の処理と同名削除の表示条件を含む。
- 両環境の共通試験は SQL 530手順、OIDC 19手順、管理者操作19手順が一致した。CLI・MCP、応答消失時の再送、再起動後の AT／BEFORE と監査の復旧にも合格した。
