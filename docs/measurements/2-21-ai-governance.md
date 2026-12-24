# 2-21　AI アダプターとガバナンスのローカル検証

**判定　2-21 のローカル受け入れ 4 項目に合格。本番計測は保留。**

2026-12-24、2-09・2-20 の変更を含む作業ツリーで確認。[段階 2 の計画](../plans/stage-2.md)、[ADR-0002](../adr/0002-ai-and-ml.md)、[送信と予算の仕様](../spec/ai-governance.md)、[接続・停止手順](../ops/ai-governance.md) に対応する。

## 判定の範囲

今回の対象は Workers 版のローカル Account DO とネイティブ版の SQLite。どちらも実際の Wasm と AccountService を通し、ローカルの OpenAI 互換 HTTP サーバーに固定の合成値だけを送った。公開版に自由な本文を受ける入口は追加していない。Workers AI の宛先・認証ヘッダーと Gateway のログ・キャッシュ抑止ヘッダーは差し替えた fetch で確認した。

依頼者の指定により、Cloudflare 本番の Workers AI と AI Gateway での遅延・Neuron 使用量・請求額は未測定。以下の金額は試験用料金であり、実請求ではない。AI SQL 関数の行評価とポリシー適用後の実データ接続は 2-22、埋め込みは 2-23、UI・MCP の接続やモデルの品質評価はそれぞれ後続で行う。2-03 の通知・停止との連動は別途扱う。

## 受け入れ条件と観測結果

| 条件 | 観測結果 |
|---|---|
| AI 未設定で通常操作が動作する | 両環境で通常 542、OIDC 19、管理 19 ステップの結果が一致。ブラウザー・CLI の確認は各 22 件 |
| METADATA_ONLY でデータを送れない | 内部 COMPLETE 呼び出しを AI_DATA_SCOPE_VIOLATION で拒否。停止中は AI_UNAVAILABLE。USAGE 付与前と取消後は OBJECT_NOT_FOUND。これらに対応する POST は 0 件 |
| すべての試行を記録する | 各環境で POST は 7 件。履歴は成功 6、送信後の失敗 1、送信前の拒否 7 の計 14 件。本文、応答、模擬の秘密、429 のエラー本文を含まない。別の利用者からは 0 件、MONITOR USAGE 付与後は付与時点の全 11 件 |
| 並行実行で金額上限を超えない | 5 件同時要求のうち 3 件だけが同時送信され、残る 2 件は RESOURCE_LIMIT_EXCEEDED。再起動後も当日の利用額が残り、429 の後の再試行を送信前に拒否 |

[結合試験](../../scripts/ai-contracts.sh) の比較は各環境で次の順に実施。金額はマイクロ米ドル。日次予算は 8、入出力トークン上限は各 1,000、100 万トークン当たり単価は入出力とも 1,000。1 試行を 2 で予約し、模擬応答の入力 10、出力 5 から切り上げて 1 で精算した。

1. 許可リスト外のモデル登録を拒否。登録したモデルを SHOW と DESCRIBE で確認。停止・範囲違反・権限不足の 4 件を記録し、権限のある 2 件だけが成功した。
2. 精算済み 2、残り 6 に対して 5 件を並行要求した。3 件の予約が同時に最大 6 を保持し、精算後の累計は 5。ここまで 11 件の履歴を確認した。
3. 両エッジを停止・再起動し、モデル定義と 11 件の履歴を再確認。1 件成功して累計 6。次の 1 件は HTTP 429 と使用量を返し、失敗として 1 を精算した。残り 1 では再予約できず、同じ要求 ID・クエリ ID、異なる試行 ID で再試行の拒否を記録。8 回目の POST はなかった。最後に DROP 後の非表示も確認した。

## 復旧とレビュー

- [台帳試験](../../apps/edge/test/ai-ledger.test.ts) で UTC 日境界、再起動、重複・矛盾する精算、記録失敗時のロールバック、予算 0 を確認。送信結果不明の試行は予約額を保持する。
- [移送試験](../../deploy/cloudflare/test-restore-account.mjs) で権限ログだけの旧形式と、台帳を含む版 2 を確認。2 日分 7 件を JSON 往復し、初日の精算 200 と保持 400、翌日の保持 500 を維持。欠落、合計不一致、既存環境への上書きを拒否した。[復元手順](../ops/cloudflare-restore.md) に停止と照合を追記した。
- [アダプター試験](../../apps/edge/test/ai-adapter.test.ts) で接続先・用途・項目の制限、同期的な送信開始、1 予約 1 送信、リダイレクト拒否、応答サイズ・時間の上限、使用量付き失敗と不明時の区別を確認。
- [SQL 試験](../../crates/sql/tests/model_commands.rs) と [Wasm のテスト](../../crates/adapters/cloudflare/src/lib.rs) で作成権限、利用権限、可視性、履歴の単独照会、ML の未対応継続を確認した。
- [送信制御の試験](../../apps/edge/test/ai-governance.test.ts) で予約の永続化中の有効ロール変更、経路 ID と版を変えずに送信先だけを変更した場合、台帳への予約後の UTC 日付変更、権限ログと Wasm の版不一致を検証。送信前に日付が変われば送らず 0 で精算し、送信後の日付変更は予約した日の利用に計上する。再試行で利用者が切り替わった場合の拒否は元の利用者に記録する。

## 実行結果

仕様作成・差分レビュー・再検証を Codex が担当し、実装と試験コード、修正は OpenCode に委任した。モデル設定は `opencode-go/deepseek-v4.1-flash#max`。以下はローカルでの再検証結果。

| 対象 | 結果 |
|---|---|
| Rust の core、application、contracts、sql、adapters-cloudflare | ネイティブ 425 件合格、2 件 ignored |
| 同じ先頭 4 クレートの wasm32-wasip1 | 333 件合格、1 件 ignored |
| 型検査、単体・結合試験 | `pnpm typecheck` 合格。`pnpm test` 460 件合格、10 件スキップ、1 件 TODO。AI 3 ファイルの 47 件はすべて合格 |
| AI を使わない既存契約 | `SHIROKUMA_GC_PREBUILT=1 SHIROKUMA_BROWSER_TEST=1 bash scripts/contracts.sh` が終了コード 0。上記の単体試験でスキップする契約 7 件を両環境で実行。障害復旧、MCP、Stream、Task、Resource Monitor も合格 |
| 最終修正後の AI 経路 | 型検査、全体の pnpm test、AI 47 件、下記 2 コマンドを再実行し合格。通常機能の契約一式は AI 専用の再照合処理を最終修正する前に実行 |
| 静的検査 | Rust の fmt、workspace 全ターゲットの Clippy（警告をエラー扱い）、ゼロ依存検査、git diff --check、CI 定義の YAML 読み込みに合格 |

[CI の TypeScript ジョブ](../../.github/workflows/ci.yml) に次の 2 コマンドを追加した。GitHub Actions 上での実行は未確認。ローカルで再現する場合はリポジトリの依存を導入し、Node.js 26 と wasm32-unknown-unknown を使ってルートで実行する。検証用のポートと保存領域は毎回ローカルに確保する。

```sh
node deploy/cloudflare/test-restore-account.mjs
bash scripts/ai-contracts.sh
```
