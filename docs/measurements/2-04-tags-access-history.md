# 2-04 タグとアクセス履歴のローカル検証

2026-12-23（日本時間）。[段階2 の実装計画](../plans/stage-2.md) と [互換仕様 §9.10.1](../spec/snowflake-compat.md#9101-タグとアクセス履歴の契約2-04) に基づき、ローカルの Workers（wrangler dev）とネイティブ版（Node）から Rust エンジンに接続した。

**2-04 の受け入れ条件 3 項目は両環境で合格。** Cloudflare 本番へのデプロイや本番の監査配信の測定は行っていない。

## 受け入れ条件

| 条件 | 一般利用者の実行結果と管理者の確認 |
|---|---|
| タグの付いた列をマスク | CUSTOMERS に表タグを付け、EMAIL には同じタグを異なる値で設定。文字列用ポリシーで EMAIL と NOTE の両方が 2 行とも `***` になり、数値の ID は元の値を保った。表関数とアカウントの両参照ビューでも割り当てを確認。 |
| 直接指定を優先 | EMAIL だけに直接指定すると EMAIL は `DIRECT`、NOTE は `***`。直接指定を外すと両列が `***` に戻った。タグ側のポリシーを外した後には元の値を確認。 |
| ビューから元の列を記録 | VT の SELECT を持たないロールで V_VIEW の X を別名で選び、Y で絞った。管理者が同じ QUERY_ID の ACCESS_HISTORY を調べ、直接参照は V_VIEW の X・Y、元表は VT の A・B のみだった。未使用の ID・C は含まれず、一般利用者からの履歴照会は拒否された。 |

## 再現方法

[ネイティブ版のローカル依存サービス](../../deploy/native) を起動済みの環境で、リポジトリのルートから `bash scripts/contracts.sh` を実行する。両ターゲットで [タグの結合試験](../../apps/edge/test/tag-contract.mjs) が走る。通常のサーバー設定を使い、スレッドのスタックサイズは変更しない。

履歴の照会には ACCOUNTADMIN を使う。QUERY_ID は対象の SQL 応答の `x-shirokuma-query-id` と照合する。監査の配信を待ってから調べる。

```sql
SELECT QUERY_ID, USER_NAME, DIRECT_OBJECTS_ACCESSED,
       BASE_OBJECTS_ACCESSED, OBJECTS_MODIFIED
FROM SHIROKUMA.ACCOUNT_USAGE.ACCESS_HISTORY
ORDER BY QUERY_START_TIME DESC
LIMIT 20;
```

## 独立レビューと回帰

- 初版の通常の SELECT で発生したスタック不足を、実行処理の Future をヒープに置いて解消。診断用にスタックを拡大した結果は合格判定に含めていない。
- CLONE 先でも元表のタグマスクを確認。表・スキーマ・データベースの複製、継承したマスクの解除・直接指定による上書きの権限、マッピング表の保護をコアの試験で確認した。
- 名前を指定した UNSET で文字列用だけを解除し、数値用マスクが残ることを実 SQL で確認。使用中のタグの削除、権限不足、競合、循環、台帳の再生も試験した。
- 二重ビューの別名と条件列、COUNT(*) の空の列一覧、INSERT SELECT、UPDATE、DELETE を確認。CTAS では元表の ID・PHONE と作成先の P が記録された。日本語の表名・列名と 420 列の履歴を両環境で確認した。
- タグ設定前の行を Time Travel と Stream で読み、現在のマスクが適用された。DROP 後に同名で新しい表を作り直すと、古い割り当ては有効な参照として両ビューに表示されない。UNDROP 時の復元も回帰試験に含めた。
- 読み取りの記録を追加した際に通常の EXPLAIN でポリシー境界が表示されなくなった。データを実行しない説明用の処理を分け、入れ子のビューでも境界を維持した。

## 適用範囲と制限

- 初版の付与先は管理テーブルと列。タグのマスクは型の系統ごとに 1 引数のポリシーを 1 件使う。アクセス先の 3 列は JSON 配列を格納する文字列。列は実行計画が要求した読み取りと、文の書き込み対象を示し、各行の値の変化までは表さない。
- 監査済みの情報を使うため、過去の SQL から履歴を補完しない。ASCII 化後に 6,000 バイトを超えるプロファイルは内部経路で取得する。エンジンの一時保持は最大 128 件、120 秒。取得できないときは SQL の結果を維持し、そのアクセスの詳細は履歴に残らない。旧形式の実行中の CTAS に変更先名がない場合も復元できない。

## 修正後の再実行

| 検証 | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`pnpm typecheck` | 合格 |
| `source deploy/native/env.sh` 後に `cargo test --workspace` | 501 件合格、7 件 ignored。初回に失敗した `policies_apply_to_pinned_iceberg_tables` も合格。 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 265 件合格、1 件 ignored |
| `apps/edge/scripts/build-core.sh` 後に `pnpm test` | 388 件合格、10 件 skipped、1 件 todo。契約試験 7 件は下の手順で別途実行。 |
| `bash deploy/cloudflare/check.sh` | Wrangler dry-run、ローカル D1 移行、アカウントの復元と旧セッションの失効に合格。 |
| `bash scripts/contracts.sh` | 通常 530、OIDC 19、管理者 19 ステップが両環境で一致。タグ、復旧、MCP、Stream、Task、Resource Monitor に合格。 |

macOS のデバッグビルドでリンカーが `__eh_frame` のサイズに関する警告を出した。ビルドと試験は終了コード 0。
