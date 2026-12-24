# 2-20　ADR-0002 と仕様書の追加

**判定　2-20 完了**（2026-12-24）。対象は [段階2の計画 2-20](../plans/stage-2.md) に定めた設計判断とコアの型。2-09 の変更を含むローカル作業ツリーで確認した。

## 設計と確認箇所

| 確認項目 | 根拠 |
|---|---|
| 送信先・用途・項目、既定停止、命令とデータの分離、予算と監査、ML の可視範囲、品質の合格基準 | [ADR-0002](../adr/0002-ai-and-ml.md) を accepted とし、[互換仕様](../spec/snowflake-compat.md#914-aiとml) と [管理文の文法](../spec/sql-grammar.md) に反映 |
| アカウントの AI MODEL とスキーマの ML MODEL、作成権限と USAGE、パラメータ、SQLSTATE | [モデル一覧との照合](../../crates/core/tests/model.rs)、[HTTP ステータス](../../crates/contracts/tests/status.rs) |
| モデルの定義、利用履歴、ML の認可、VECTOR の次元と値 | [コアの回帰試験](../../crates/core/tests/ai_ml.rs) |
| AI 関数の外部送信能力、ベクトル関数の読取能力、未実装の管理文の識別 | [関数の分類](../../crates/sql/tests/classify.rs)、[モデル操作](../../crates/sql/tests/model_commands.rs) |

## レビューと検証

設計と仕様を先に確定し、OpenCode に Rust の実装と試験を委任した。レビュー後の修正を含め、最終差分をローカルで再検証した。

モデルの管理文は実行を有効にせず、対応前の操作を `FEATURE_NOT_SUPPORTED` で拒否する。構文の不備や複数の文を混ぜた要求と区別する。エラーの中で 2-20 を実行対応の予定として案内していた点を修正した。

過去のアカウント記録を再生する際に、新しい作成権限が暗黙に増えないようにした。初回の試験で `GRANT ALL` の除外条件が逆であることを再現し、個別の付与は許可しつつ `REVOKE ALL` は明示付与分も取り消すよう修正した。

ML モデルは利用者とロールを作成予約時・公開時の実行主体と照合し、推論の認可時には保存した範囲との一致に加え、利用者、親の USAGE、モデルの USAGE、学習元の SELECT と各対象の生存を確認する。現在のセッション値と認可依存先の版はテスト用の値をコアに渡した。ポリシー変更後の版を実データから取得する経路は後続で検証する。

初版ではベクトル演算の平方根が no_std のビルドで失敗した。演算は 2-23 で扱うため実装から外し、型、次元、有限値の検査、関数の識別と引数の数を確認した。検査後の値の直接書き換えを禁止し、未使用の import も削除した。

| 最終差分での試験 | 結果 |
|---|---|
| `cargo fmt --all -- --check`、`bash scripts/check-zero-deps.sh`、`git diff --check` | 合格。コアの依存追加なし |
| `cargo clippy --offline --workspace --all-targets -- -D warnings` | 合格 |
| `cargo test --offline` で core・application・contracts・sql を指定。ネイティブと `--target wasm32-wasip1` で実行 | 各 329 件合格。既存の計測用 decision_timing は各 1 件除外。対象の 5 テストファイルで先に確認した 36 件を含む |
| `pnpm typecheck` と、更新した core.wasm を使った `pnpm test` | 型検査と 413 件が合格。10 件スキップ、1 件 TODO。契約試験は別実行 |
| ワークベンチと CLI | Playwright と CLI の確認が Workers 版・ネイティブ版で各 22 件合格。OIDC、マスキング、監査、応答消失時の復旧、権限取り消しを含む |
| AI 未設定の契約試験 | 両環境で各 7 件合格。通常 542、ローカル OIDC 19、管理者 19 ステップの結果が一致。タグとアクセス履歴も確認 |
| 書き込みの復旧と MCP | 両環境で中断・再起動時の再照合、SQL と MCP 間の再送、権限、マスキングと監査 ID を確認 |
| 自動化 | 両環境で Stream、Task の再起動と一度だけの反映、Resource Monitor の通知・停止・解除に合格 |

契約試験は `SHIROKUMA_GC_PREBUILT=1 SHIROKUMA_BROWSER_TEST=1 CARGO_NET_OFFLINE=true bash scripts/contracts.sh` を使い、終了コードは 0。初回のブラウザ試験は Playwright 用の Chromium が指定版と一致せず、起動前に停止した。リポジトリ外に指定の headless shell（1259）を用意し、同じ試験を再実行した。macOS ではデバッグ用サーバーのリンク時に既存の `__eh_frame` サイズ警告が出た。

## 後続の検証

外部送信・ログとキャッシュの抑止・並行予算予約・実費の検証は 2-21、ポリシー適用後の送信は 2-22、VECTOR の保存・演算・速度は 2-23 で扱う。アシスタントと MCP の追加制限は 2-24・2-25、学習と推論・可視範囲の実データからの取得は 2-26・2-27 に残る。ADR-0002 §5 の実モデルの品質は未測定。Cloudflare 本番、外部 AI サービス、手動の画面受け入れはこの判定に含めない。
