# 2-01〜2-08 独立再レビューと再判定

**ローカルで 24 項目すべて合格。R-01〜R-08 と再レビューで確認した履歴の件数超過は解消。**

2026-12-24（日本時間）。[段階2の計画](../plans/stage-2.md) と [互換仕様](../spec/snowflake-compat.md) を基準に、実装前の作業ツリーと修正後を比較した。実装と回帰試験の追加は OpenCode が担当。Codex が差分を読み、ローカルの Workers（wrangler dev）とネイティブ版（Node）、共通の Rust エンジンで試験を再実行した。追加の切り分けにはネイティブ版と専用の合成データを使った。

## 8 件の確認結果

| 指摘 | 修正と再確認 | 回帰試験 |
|---|---|---|
| R-01 ポリシー引数の型 | 引数に列の論理型を渡す。一般ロールで `val::VARCHAR <> 'abc'` は JSON の文字列 `"abc"` と JSON null をどちらも除外。マスクは表と Stream で `hidden` を返した。ビュー、列名変更前のデータへの現行ポリシー適用、INSERT・COPY・MERGE の拒否、非表示行の UPDATE 0 件も確認。 | [VARIANT](../../apps/edge/test/variant-contract.mjs) |
| R-02 WAP 公開前の履歴 | 公開の成立を台帳に記録した時刻を使う。送信を約 2 秒保留し、その間に指定した同一時刻の `AT` を公開前後に実行。修正前の 1 → 2 行が 1 → 1 行になり、公開後の時刻では 2 行。未確定時と確定後の台帳再生、文 ID の照会も確認。 | [台帳](../../crates/adapters/cloudflare/tests/wap.rs)、[履歴選択](../../crates/engine/src/time_travel.rs) |
| R-03 Stream の型 | 元列と差分列の型を分けて解決。`p::VARCHAR` は引用符なしの `abc` と SQL NULL。INSERT SELECT の保存値も同じで、消費後の Stream は 0 行。 | [Stream 経由の変換](../../apps/edge/test/variant-contract.mjs) |
| R-04 Task 本文の監査 | 送信前に参照列と変更列を保存し、確定後に実行 ID ごとに監査を記録。手動起動、予定実行、子 Task、コミット直後の再起動を確認。起動指示とは別に、本文の読み取り元と出力先が 1 回だけ残った。 | [監査と再送](../../apps/edge/test/task.test.ts)、[再起動](../../apps/edge/test/task-contract.mjs) |
| R-05 利用者の表の記録漏れ | 内部オブジェクトは解決時に区別する。`HISTORY_INTERNAL` と `INFORMATION_SCHEMA` という利用者の表が、直接参照と元表の双方に列名付きで残った。内部データは除外。 | [由来の判定](../../crates/engine/src/access.rs)、[履歴](../../apps/edge/test/tag-contract.mjs) |
| R-06 操作 ID の再送 | WAP とステージ書き出しの照合に名前解決の対象、ウェアハウス、セッション設定を追加。同一条件の再送で候補とファイルは各 1 件。別スキーマに同名の表・ステージを作って再送すると双方が `OPERATION_ID_CONFLICT` になり、移動先の候補とファイルは各 0 件。 | [WAP](../../apps/edge/test/wap-contract.mjs)、[書き出し](../../apps/edge/test/ingest-contract.mjs) |
| R-07 Stream のアクセス履歴 | 直接参照は STREAM、元表は TABLE。フィルター列を含め、差分列は直接参照だけに記録。差分列のみ、COUNT(*)、INSERT SELECT の読み取り元と変更先の分離も確認。 | [アクセス履歴](../../apps/edge/test/tag-contract.mjs) |
| R-08 式の結果型 | CASE と COALESCE で SQL NULL を除く候補の共通型を保持。入れ子、VARCHAR・BIGINT 変換、ビュー、CTAS を確認。通常の文字列や混在型を一律に VARIANT とみなさない。 | [型推定](../../crates/engine/src/variant.rs)、[SQL](../../apps/edge/test/variant-contract.mjs) |

### 再レビューで追加した履歴の修正

MCP の既存試験で `query_history(limit=1)` が 10 件を返し、SQL でも `RESULT_LIMIT => 1` を指定した履歴に外側の ORDER BY または COUNT(*) を適用すると 12 件になる例を確認した。発生時期は特定していない。

[履歴関数の定義](../../crates/sql/src/history.rs) に、配信の重複排除と閲覧範囲・対象の絞り込みを済ませた後で、終了時刻とイベント ID の降順に行番号を制限する処理を追加。外側の並べ替えと集計には、件数制限を適用した行だけを渡す。MCP と同じ射影で上限を 1、3、8、1 と変えた独立試験で、返却件数がそれぞれ一致した。全体・利用者別・ウェアハウス別の関数を [SQL 束縛](../../crates/sql/tests/control.rs) と [両環境の実行結果](../../apps/edge/test/tag-contract.mjs) で検証した。
両環境で [実際の MCP クライアントを使う既存試験](../../apps/edge/test/insert-contract/tools-mcp.mjs) も再実行し、上限 1 件、監査 ID の一致、MONITOR の付与と取り消しを確認した。

## 受け入れ条件ごとの判定

| 計画 | ローカル判定 | 確認した内容 |
|---|---|---|
| [2-01 Stream](2-01-stream.md) | 5/5 | 挿入・更新・削除、SELECT と DML の消費差、保持、コンパクション、競合時の一度だけの消費 |
| [2-02 Task](2-02-task.md) | 4/4 | 予定と依存順、WHEN 偽で起動なし、所有ロールの権限取り消し、確定直後の再起動 |
| [2-03 Resource Monitor](2-03-resource-monitor.md) | 2/2 | 上限で停止して新規クエリを拒否、即時停止で実行中のクエリを中断 |
| [2-04 タグとアクセス履歴](2-04-tags-access-history.md) | 3/3 | タグによるマスク、列への直接指定の優先、ビュー経由の元列 |
| [2-05 取り込みの拡充](2-05-ingestion.md) | 2/2 | 自動取り込みと重複防止、書き出しと再取り込みの一致 |
| [2-06 結果キャッシュ](2-06-result-cache.md) | 3/3 | 起動なしで再利用、依存先・ポリシー変更時の無効化、利用者別の分離 |
| [2-07 WAP](2-07-wap.md) | 3/3 | 未公開の隔離、単一コミットによる公開、破棄後の回収 |
| [2-08 VARIANT](2-08-variant.md) | 2/2 | 関数と変換、マスキング |

## 再実行の記録

| 実行 | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --offline --workspace --all-targets -- -D warnings` | 合格 |
| `source deploy/native/env.sh` 後の `cargo test --workspace --offline` | 590 件合格、7 件 ignored。ドキュメントテストまで完走 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 297 件合格、1 件 ignored |
| `pnpm typecheck`、`pnpm test` | 型検査合格、411 件合格、10 件スキップ、1 件 TODO。スキップのうち契約試験 7 件を別途両環境で実行 |
| `LH_TEST=copy` と `LH_TEST=ingest` で `bash scripts/stage-contracts.sh` | 両環境で COPY、VARIANT、自動取り込み、重複防止、書き出しと再送が合格 |
| `LH_TEST=gc` と `LH_TEST=metadata` で `bash scripts/gc-contracts.sh` | 両環境で GC、WAP、メタデータ、結果キャッシュが合格 |
| `bash deploy/cloudflare/check.sh` | Wrangler dry-run、ローカル D1 移行、アカウント復元が合格 |
| `bash scripts/contracts.sh` | 通常 532、OIDC 19、管理者 19 ステップで両環境の結果が一致。障害復旧、物理行 ID、MCP、タグと履歴、Stream、Task と再起動、Resource Monitor も合格 |

### 補足と適用範囲

- [2-03 の計測手順](2-03-resource-monitor.md) に合わせ、100 行の VALUES を 5 組使う集計を再実行した。約 2.8 秒で両環境とも SUSPENDING、その後 Workers で 4.057 秒、ネイティブ版で 4.030 秒に `SUSPEND_IMMEDIATE` による `QUERY_CANCELLED` を受け取り、SUSPENDED を確認した。今回のネイティブ版はウェアハウスごとにエンジンを起動した。
- 最初の並行実行では開発用 Workers の再起動と、一時バケットを同時に使った際の SeaweedFS の書き込み用ボリューム不足を観測した。新設した COPY 試験でファイルの作成完了を待ち、削除対象と一致する名前を使うよう変更。残った試験専用の 2 ファイルとそのバケットを削除し、該当試験を順に再実行した。COPY・取り込み・GC・メタデータの専用試験は、追加の履歴関数修正前に合格した結果を採用した。履歴関数の修正後に Rust・TypeScript と共通契約試験を再実行した。macOS のデバッグビルドで既存の `__eh_frame` リンカー警告が出た。
- 対象は 2-01〜2-08 のローカル受け入れ条件。Cloudflare 本番での Workflows の継続運転、Pipelines から R2 への配信、本番負荷、手動の画面受け入れは今回の検証に含まない。段階 2 全体の出口は別途判定する。
