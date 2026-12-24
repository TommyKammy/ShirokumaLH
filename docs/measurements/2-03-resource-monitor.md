# 2-03 Resource Monitor のローカル検証

2026-12-23（日本時間）。[段階2 の実装計画](../plans/stage-2.md) と [互換仕様 §9.13.3](../spec/snowflake-compat.md#9133-resource-monitor-の契約2-03) に基づき、Workers（wrangler dev）とネイティブ版（Node）をローカルの Rust エンジンに接続した。Cloudflare 本番でのアラーム遅延、コンテナの実課金、外部への通知配信は対象外。

**2-03 の受け入れ条件 2 項目は両環境で合格。** AI 使用量の加算は 2-21 後に扱う。

## 受け入れ条件

| 条件 | 検証方法と観測 |
|---|---|
| 上限で停止し、新しいクエリを拒否 | 通常のアカウント費用上限を設定せず、稼働中のウェアハウスに Monitor を割り当てた。NOTIFY では処理が続き、SUSPEND で新規 SQL を拒否。停止後の実行と明示 RESUME は RESOURCE_LIMIT_EXCEEDED。割り当て解除後の SELECT 1 は成功。 |
| SUSPEND_IMMEDIATE で実行中のクエリを中断 | 両環境で長時間の集計を開始した。SUSPEND で完了待ちになり、次の SUSPEND_IMMEDIATE で QUERY_CANCELLED を確認。中断メッセージは Resource Monitor を理由として示した。 |

## 実エンジンでの追加確認

初期状態が STARTED の XSMALL に以下を設定し、直後に各 100 行の VALUES 5 組の直積を SUM で集計した。自動停止は無効、ステートメントタイムアウトは 18 秒。監視のタイマーを短縮する設定は使っていない。ネイティブ版はウェアハウスごとにプロセスを起動し、Workers 版はローカルの共有エンジンを使用した。

```sql
CREATE RESOURCE MONITOR daily_compute WITH CREDIT_QUOTA = 4
  TRIGGERS ON 25 PERCENT DO NOTIFY
           ON 50 PERCENT DO SUSPEND
           ON 100 PERCENT DO SUSPEND_IMMEDIATE;
ALTER WAREHOUSE wh SET RESOURCE_MONITOR = daily_compute;
```

- 割り当て開始から約 2.8 秒後に、履歴の通知 1 件と通常停止の発火、ウェアハウスの SUSPENDING、集計が未完了であることを確認した。最終版で中断を受け取ったのはネイティブ版で 4.007 秒後、Workers で 4.020 秒後。中断後は SUSPENDED、通知は 1 件のままだった。
- 別のネイティブ試験で、稼働中の XSMALL 2 台に同じ 4 単位の Monitor を割り当てた。約 2.6 秒後には両方 SUSPENDED で、使用量の合計は 4,014,000 重み付きマイクロ秒、通知は 1 件。各台へのクエリが拒否された。割り当て中の Monitor の置換も拒否された。
- 秒数はローカルでの個別観測であり、費用の強制上限や本番の遅延保証には使えない。

## レビューと回帰試験

- [SQL](../../crates/sql/tests/resource_monitor.rs) で、既存ウェアハウスへの `ALTER WAREHOUSE IF EXISTS ... SET RESOURCE_MONITOR = absent` が誤って成功する問題を修正した。参照先がない場合の OBJECT_NOT_FOUND は実 SQL でも確認した。
- [コア](../../crates/core/tests/resource_monitor.rs) でサイズごとの倍率、サイズ変更の重複稼働、割り当て変更、端数、UTC 日次のリセットを確認した。[台帳](../../crates/adapters/cloudflare/tests/resource_monitor.rs) は再生時も当日の使用量、通知、停止を保持する。
- [エッジ](../../apps/edge/test/resource-monitor.test.ts) は通常停止で先行クエリが完走し、待機中のクエリは新たに開始されないことを検証する。停止と中断の配送に失敗する条件を意図的に作り、再試行、再起動、二重通知の防止、停止・解除後の再中断防止を確認した。手動の ABORT ALL QUERIES は従来の理由を返す。
- [実 SQL 結合試験](../../apps/edge/test/resource-monitor-contract.mjs) は `LH_TEST=resource-monitor bash scripts/gc-contracts.sh` で単独実行できる。ローカル版の Lakekeeper、SeaweedFS、PostgreSQL が必要。
- 共有先の先頭 1 台が停止済みのとき、2 台目の未停止を検査せず再試行の予定を翌日にする不具合をコア試験で再現した。修正後は 1 秒後に再試行する。UTC 日付変更後に前日の停止状態が残る場合も、起動時の再評価で解除し、即時の再評価を繰り返さないことを確認した。

## 修正後の再実行

| 検証 | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`pnpm typecheck` | 合格 |
| `source deploy/native/env.sh` 後に `cargo test --workspace` | 481 件合格、7 件 ignored。Resource Monitor はコア 8 件、SQL 2 件、台帳 2 件。 |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 254 件合格、1 件 ignored |
| `apps/edge/scripts/build-core.sh` 後に `pnpm test` | 388 件合格、10 件 skipped、1 件 todo。Resource Monitor のエッジ試験 8 件を含む。 |
| `bash deploy/cloudflare/check.sh` | Wrangler dry-run、ローカル D1 移行と復元試験に合格。 |
| `bash scripts/contracts.sh` | 通常 530、OIDC 19、管理者 19 ステップが両環境で一致。復旧、INSERT、Stream、Task、Resource Monitor の試験に合格。上の skipped のうち契約試験 7 件はこの手順で各環境に対して実行。 |

ビルドを並行していた途中の実行では、Rust のドキュメントテストで 4 パッケージの依存先を読み込めなかった。最終版では再ビルドを分け、ドキュメントテストを含む全体試験が完了した。macOS のデバッグビルド時に `__eh_frame` の大きさが例外処理性能に影響し得るという既存のリンカー警告が出た。
