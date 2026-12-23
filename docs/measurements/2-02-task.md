# 2-02 Task のローカル検証

2026-12-22（日本時間）。[段階2 の実装計画](../plans/stage-2.md) と [互換仕様 §9.13.2](../spec/snowflake-compat.md#9132-task-の契約2-02) を対象に、Workers（wrangler dev）とネイティブ版（Node と tokio）をローカルの Rust エンジン、Lakekeeper、SeaweedFS、PostgreSQL に接続した。

## 判定

**両環境で 4 項目に合格。** Cloudflare 本番での Cron 配信、Workflows の再試行、課金は未検証。

| 受け入れ条件 | 観測結果 |
|---|---|
| 定期実行と依存順 | 停止中と初回期限前は履歴 0 件。RESUME 後に定期実行され、SUSPEND 後は増えない。親が 1 行、次に 2 行目を書いた後、子が記録した件数は順に 1、2。停止中の別の子は再開後にのみ 1 回実行された。 |
| WHEN が偽なら起動しない | 未変更の Stream で SKIPPED、指定ウェアハウスは SUSPENDED のまま。追加後は 1 行だけ出力し、消費後は再び SKIPPED。エッジ単体試験でも物理状態の再照会、エンジン起動、INSERT の台帳記録がないことを確認。 |
| 所有ロールの権限と履歴 | EXECUTE TASK の取消し後は FAILED、エラーは INSUFFICIENT_PRIVILEGES。出力は 1 行のままで、Stream には ID 3 が残った。再付与後の出力は ID 2、3 各 1 行。権限のない利用者に履歴は見えず、OPERATE の利用者には対象 Task の履歴だけが見えた。 |
| 出力コミット後の再起動 | 実際のコミット成功を確認した代理サーバーで応答を 503 に置き換え、照合を保留。出力先に ID 2 があり、Stream にも ID 2 が残り、親 RUNNING、子 0 件の時点でエッジを停止。同じ台帳から再起動し、複数回の通知後も出力は 1 行、Stream は空、親子の成功履歴は各 1 件。 |

## 再現手順と検証範囲

- ローカル依存を起動して `LH_TEST=task bash scripts/gc-contracts.sh` を実行する。[結合試験](../../apps/edge/test/task-contract.mjs) では 1 分を 3 秒に短縮し、Workers の scheduled イベントを明示的に送る。ネイティブ版の tokio タイマーは 1 秒周期。障害の注入には共有のローカルエンジンを使用した。
- [コア](../../crates/core/tests/task.rs) で子の実行中に親を重ねないこと、遅延通知の集約、予定時刻の上限、空振りの通知でカタログ版が変わらないことを確認した。[台帳の再生](../../crates/adapters/cloudflare/tests/replica.rs) では送信後の権限取消しでも照合を優先し、未送信なら失敗にできることを確認した。
- [エッジ単体試験](../../apps/edge/test/task.test.ts) では WHEN を台帳上の確定情報で判定する。共有エンジンへの問い合わせに依存しない。ネイティブの配布設定では `SHIROKUMA_TASK_COMMAND` にタイマーを起動する実行ファイルを指定する。

## ネイティブ版の実時間での追加確認

共有エンジンの URL を設定せず、ウェアハウスごとにプロセスを起動する構成で、仕様書の親子の例を 1 分間隔にして実行した。間隔の短縮設定は両方とも外した。手動実行は SKIPPED で、指定したウェアハウスは停止したままだった。ID 2 を追加し、親を RESUME して 58 秒後にも履歴はその 1 件だけだった。子の成功を観測したのは RESUME の応答から 119.155 秒後で、出力は ID 2 の 1 行、子の記録は件数 1 の 1 行、Stream は空だった。

初回の予定は RESUME の 1 分後で、タイマーは起動時から 1 分周期で通知する。予定と通知の位置関係によって、初回の開始まで約 2 分を要する場合がある。この値は親子の処理と観測までを含む 1 回の実測値で、遅延の上限を示すものではない。

## 修正後の再実行

| コマンド | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`pnpm typecheck` | 成功 |
| `source deploy/native/env.sh` 後に `cargo test --workspace` | 469 件合格、7 件 ignored |
| `cargo test -p shirokuma-core -p shirokuma-application -p shirokuma-contracts -p shirokuma-sql --target wasm32-wasip1` | 244 件合格、1 件 ignored |
| `pnpm test` | 380 件合格、10 件 skipped、1 件 todo。skipped のうち契約試験 7 件は別途両環境で実行。 |
| `bash scripts/contracts.sh` | 通常 530、OIDC 19、管理者 19 ステップが両環境で一致。復旧、INSERT、Stream、Task も合格。 |
| `bash scripts/gc-contracts.sh` | 両環境で期限切れ処理とファイル回収後に行 2 が残った。 |
| `bash deploy/cloudflare/check.sh` と GC 有効時の設定生成・Wrangler dry-run | 成功。Task 用の毎分の起動と Workflow を確認。GC 有効時には従来の GC 周期と Workflow も確認。リソースの作成やデプロイは行っていない。 |

macOS のデバッグビルドでは、リンク時に `__eh_frame` の大きさが例外処理性能に影響し得るという警告が出た。ビルドと試験は完了した。
