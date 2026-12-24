# 2-24 ワークベンチの AI アシスタントのローカル検証

**判定　[計画](../plans/stage-2.md) の受け入れ条件 5 項目に両ローカル環境で合格。**

2026-12-25（日本時間）に、`3b774c6` と 2-23 の変更を含む作業ツリーで確認した。[仕様](../spec/workbench-assistant.md) と [運用手順](../ops/ai-governance.md) に対応する。実装に先立ち [通常時](../ui/mockups/worksheet-assistant.html) と [停止時](../ui/mockups/worksheet-assistant.html#disabled) のモックアップを設計レビューで採用した。

## 受け入れ結果

[実行スクリプト](../../scripts/assistant-contracts.sh) と [HTTP・ブラウザー試験](../../apps/web/test/assistant-contract.mjs) を使用。Workers 版は wrangler dev、ネイティブ版は Node で起動し、それぞれ隔離したアカウントとループバックの OpenAI 互換モックを使用した。認証の入口は開発用セッションに置き換えた。アカウント、認可、SQL、AI 呼び出し、監査は実際の処理を通した。

| 条件 | 両環境での結果 |
| --- | --- |
| 権限外の表名を送らない | 制限ロールの候補に不可視の表が出ず、API に直接指定しても送信 0 件。モデルとスキーマの USAGE 取り消し後も拒否した。 |
| コメントとエラー本文を送らない | 4 用途の HTTP 送信内容を照合。命令入りの表・列コメント、SQL のリテラル・コメント、エラー本文に含めた識別子、結果行の検査用文字列はいずれも送信されなかった。 |
| DDL・DCL を自動実行しない | モデルに DDL・DCL、HTML、リンクを返させた。提案取得やコピーで SQL が実行されず、エディターの変更、HTML の解釈、ロール作成、表の破壊がなかった。 |
| 利用を監査する | AI_USAGE_HISTORY に WORKBENCH / ASSISTANT として成功、拒否、失敗を記録。質問、回答、表名、検査用のデータを含まなかった。 |
| 停止の影響を限定する | AI_ENABLED を無効にすると欄内に停止状態を表示。通常の SQL が成功し、モデルへの送信はなかった。 |

## 画面とレビュー

- Google Chrome 159 で 1440、720、390 px 幅を検査した。自然言語からの SQL 作成、エラー解説、SELECT の構造説明、表と列のコメント案を操作した。狭幅での縦積み、390 px での提案取得、コピー、Esc 後のフォーカス復帰、古い提案の破棄を確認した。
- レビューで、入力中の Enter による意図しない送信、閉じた Client の通信、アシスタント非表示時の SQL 解析を修正した。送信できる状態でもモデル名欄の Enter では POST もモデル呼び出しも 0 件。明示操作で 1 件だけ送信した。
- axe で引用識別子の文字色と SQL エディターのアクティブ行背景のコントラスト不足（3.54:1）を検出した。既存の `@codemirror/language@6.13.1`を直接依存にし、強調色を濃くした。再ビルド後は両環境の通常幅、狭幅、スマートフォン幅、提案表示中、停止中の各 5 状態で自動検査の違反 0 件。通常幅と提案表示中の検査を契約試験に組み込んだ。
- 送信前後の権限照合、権限失効時の費用記録、入力形式・送信項目・応答上限は [ガバナンス試験](../../apps/edge/test/ai-governance.test.ts) と [API 試験](../../apps/edge/test/assistant.test.ts) でも確認した。
- 実装、モックアップの HTML、試験コードは OpenCode に委任した。仕様、画面の採用、差分レビュー、修正指示、再検証、判定は Codex が担当した。

## 回帰試験

- ワークスペースの型検査に成功。pnpm test は 583 件合格、10 件スキップ、1 件保留。スキップのうち共通契約 7 件は両環境で別途実行した。
- 2-21 の AI ガバナンスの再起動、2-22 の 6 関数と 10 万行、2-23 の埋め込み・保存・類似検索の契約試験に両環境で合格した。100 万件の性能計測は [2-23](2-23-vector-search.md) を参照。
- AI 無効時の既存試験では、両環境で通常 542、OIDC 19、管理 19 ステップの結果が一致した。ブラウザー・CLI は各 22 項目、MCP と書き込みの中断・再開、物理行 ID とスナップショットの照合も合格。macOS のデバッグビルドで例外処理テーブルの大きさについてリンカー警告が出た。

## 再現

開発用依存と deploy/native のサービスを用意し、リポジトリ直下で実行する。ブラウザーは Playwright の Chromium、または CHROME_PATH に指定した実行ファイルを使う。ASSISTANT_SCREENSHOT_DIR を指定すると合成データの画面を保存する。

```sh
pnpm typecheck
pnpm test
bash scripts/assistant-contracts.sh
bash scripts/ai-contracts.sh
bash scripts/ai-sql-contracts.sh
SHIROKUMA_BROWSER_TEST=1 SHIROKUMA_CONTRACT_SUITE=base bash scripts/contracts.sh
```

[CI](../../.github/workflows/ci.yml) の contracts-base にビルド済み資産を使う試験を追加した。今回の確認範囲はローカル。GitHub Actions、利用者による画面の最終受け入れ、実モデルの品質・安全性・遅延・費用は未確認。[ADR-0002 §5](../adr/0002-ai-and-ml.md) の公開判定には実モデルでの評価が必要となる。
