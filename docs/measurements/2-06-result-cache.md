# 2-06 結果キャッシュのローカル検証

2026-12-23（日本時間）。[段階2の計画](../plans/stage-2.md) と [互換仕様 §9.12.1](../spec/snowflake-compat.md#9121-結果キャッシュ2-06) に基づき、基点 `c88a084` に 2-01〜2-06 の未コミット変更を重ねた作業ツリーを検証した。ネイティブ版（Node）と Workers（wrangler dev）からローカルの Rust エンジン、Lakekeeper、SeaweedFS を使った。

**2-06 の受け入れ条件 3 項目は両ローカル環境で合格。** Cloudflare 本番での検証は行っていない。

## 受け入れ条件

| 条件 | 両環境の実行結果 |
|---|---|
| ウェアハウスを起動しない | 実装前は同じ SELECT で SUSPENDED から STARTED になった。実装後は 2 行の値が一致し、再実行の応答に `x-shirokuma-result-cache: HIT` が付き、SUSPENDED を維持した。AUTO_RESUME を無効にした別の試験でもヒットし、未保存の別の文は WAREHOUSE_SUSPENDED になった。 |
| ロール・ポリシー・表・マッピング表の変更時に古い結果を使わない | 主ロール、有効ロール集合、SELECT 権限、表の行、行ポリシーとマスクを別々に変更した。変更後の結果または権限エラーを確認した。マッピング表だけを更新した場合も直後の照会で反映された。 |
| 他人の結果を返さない | 同じロールの別ユーザーによる初回はヒットせず、各自の CURRENT_USER を確認した。同じ本人・同じ文脈なら別セッションでも再利用できた。 |

## 再現

[ネイティブ版のローカル依存サービス](../../deploy/native) の起動後、ルートで `LH_TEST=metadata bash scripts/gc-contracts.sh` を実行する。既存のメタデータ試験の後で [結果キャッシュ結合試験](../../apps/edge/test/result-cache-contract.mjs) が両エッジで実行される。次は停止状態を確かめるための小さな例。空きのある試験スキーマで、専用ウェアハウスを作成できるロールを使う。

```sql
CREATE WAREHOUSE CACHE_PROBE AUTO_SUSPEND=0;
USE WAREHOUSE CACHE_PROBE;
ALTER SESSION SET USE_CACHED_RESULT=TRUE;
SELECT 42 AS answer;
ALTER WAREHOUSE CACHE_PROBE SET AUTO_RESUME=FALSE;
ALTER WAREHOUSE CACHE_PROBE SUSPEND;
SHOW WAREHOUSES LIKE 'CACHE_PROBE';
-- SUSPENDED を確認後、最初と同じ文を再実行する。
SELECT 42 AS answer;
SHOW WAREHOUSES LIKE 'CACHE_PROBE';
-- 未実行の次の文は WAREHOUSE_SUSPENDED になる。
SELECT 43 AS answer;
```

試験後は `ALTER SESSION UNSET USE_CACHED_RESULT` と `DROP WAREHOUSE CACHE_PROBE` で戻す。ヘッダーを確認する場合はページサイズを指定せず SQL API を使う。ヒットごとに新しいクエリ ID が付き、元の ID は応答に含めない。履歴照会や RESULT_SCAN の実行自体はウェアハウスを使うため、停止状態の確認を先に済ませる。

## 追加の検証

- **権限と依存先**。2 段のビュー越しに行アクセス制御を適用した。マッピング行の削除と追加で、1 行目のみ、0 行、2 行目のみの順に変わった。タグによるマスクの付与と解除でも直後の結果が切り替わった。安定した状態ではマッピング表があっても停止したままヒットした。
- **データの版**。UPDATE、DELETE、INSERT OVERWRITE、TRUNCATE、INSERT、SWAP の後、最初は通常実行、次は更新後の結果でヒットした。CTAS と CLONE で作った表も、更新前後で同じ動作を確認した。別表を読む SQL UDF の値は参照先を更新すると 1 から 2 に変わり、それぞれの値で 2 回目にヒットした。
- **文脈と非決定性**。完全修飾名を用いた同じ SQL でも、スキーマを切り替えた直後は通常実行になった。TIMEZONE、ROWS_PER_RESULTSET、USE_CACHED_RESULT、ページ指定も検証した。時刻、乱数、シーケンス、展開先の非決定的な関数は再利用しない。UUID_STRING と AI 関数は [SQL の束縛試験](../../crates/sql/tests/result_cache.rs) で除外を確認した。外部 AI サービスは使用していない。
- **履歴と監査**。ヒット後の LAST_QUERY_ID、ヒットの ID に対する RESULT_SCAN、ACCESS_HISTORY の直接・元の列、QUERY_HISTORY の走査量 0 を確認した。`SELECT "名" FROM "顧客"` の再実行でもエラーは発生せず、日本語の列名が監査に残った。
- **期限と障害**。[エッジの単体試験](../../apps/edge/test/result-cache.test.ts) では時計を進め、24 時間ちょうどの失効と、ヒットを重ねても延長しないことを検査した。保存データの欠損・破損、索引の取り違え、保存失敗、保存中の権限取り消し・表変更・期限切れを再現した。通常実行に戻るときは、失効した候補と異なる ID を使う。[制御プレーンの試験](../../crates/adapters/cloudflare/tests/result_cache.rs) では未確定の書き込み中の除外と台帳再生後の版の一致を確認した。
- **再起動**。ネイティブ版で 2 行を読み、ウェアハウスを停止してエッジを再起動した。同じセッションで同じ 2 行を再利用でき、ウェアハウスは停止を維持した。1 行追加した直後は通常実行で 3 行、再照会は同じ 3 行でヒットした。
- **互換性**。共通試験では自動停止後に前回の文を繰り返しても停止を維持し、初めての文で自動起動することを分けて検証した。通常応答とヒットで `x-shirokuma-pinned` が一致し、直接参照した表に限られることを確認した。マッピング表の版は公開されない。

## 関連試験

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` | 合格 |
| `cargo test --workspace` | 525 件合格、7 件無視 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 281 件合格、1 件無視 |
| `pnpm typecheck`、`pnpm test` | 型検査合格。401 件合格、10 件スキップ、1 件 TODO。スキップのうち 7 件の契約試験は別途両環境で実行 |
| `LH_TEST=metadata bash scripts/gc-contracts.sh` | 両環境で既存のメタデータ試験と 2-06 の結合試験が合格 |
| `bash scripts/contracts.sh` | 通常 532、OIDC 19、管理者 19 ステップで両環境の結果が一致。復旧、MCP、Stream、Task、Resource Monitor、タグとアクセス履歴を含め合格 |
| `LH_TEST=ingest` と `LH_TEST=copy` で `bash scripts/stage-contracts.sh` を実行 | 自動取り込み、COPY、権限変更、応答消失と再照合が両環境で合格 |
| `bash deploy/cloudflare/check.sh` | Warehouse と Edge のドライラン、D1 のローカル移行、アカウント復元が合格 |

試験スクリプトは順に実行する。共通試験とステージ試験を並行した際に wrangler dev が要求処理中に再起動し、HTTP 503 で共通試験が中断した。ほかの試験を終了して共通試験を最初から単独で実行し、終了コード 0 を確認した。

## 適用範囲

ネイティブ版は既存の結果用 SQLite を、Workers 版は結果用の非公開 R2 バケットを使う。Workers では [Cloudflare の構築手順](../../deploy/cloudflare/README.md) に従い、`query-results/` に 1 日後の削除規則を設定する。追加のサービスやマイグレーションは不要。

管理表の更新が ShirokumaLH 経由であることを前提に、制御プレーンが確定したデータ版を照合する。旧記録などで物理テーブルの版が分からないときは通常実行に戻す。保存できるのはページ指定なし、最大 16 MiB の正常に受信し終えた対象結果。アカウント、ウェアハウス、利用者をまたいで共有しない。24 時間は再利用の上限で、保存データがなくなれば通常実行になる。Cloudflare 本番での R2 アクセス時間・費用や 24 時間の連続運転は測定していない。
