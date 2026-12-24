# 2-25 MCP と AI エージェント向けの安全装置のローカル検証

**判定　[計画](../plans/stage-2.md) の受け入れ条件2項目に両ローカル環境で合格。**

2026-12-25（日本時間）、`4db7bc1` を基にした作業ツリーで [仕様](../spec/mcp-safeguards.md) を検証した。[運用手順](../ops/ai-governance.md) にスコープの選び方と時間切れ時の確認方法を記載した。

## 受け入れ結果

Wrangler のローカル Workers とネイティブ Node のそれぞれで [契約試験](../../apps/edge/test/mcp-safeguards-contract.mjs) を実行した。OAuth 認可コード、PKCE、MCP SDK、SQL エンジンを通し、AI の送信先はローカルの記録用モックに限定した。

| 計画の条件 | 確認した挙動 |
|---|---|
| 外部送信の能力がないトークンで AI 関数の SELECT を拒否 | `sql:read` のみ、またはそれに `sql:write sql:admin` を加えた場合も `AI_COMPLETE` が `INSUFFICIENT_PRIVILEGES` となり、送信は0件。read と egress を持ちモデルと表を使える場合だけ合成入力2行が1回で届いた。モデルの USAGE、表の SELECT をそれぞれ取り消すと送信は0件に戻った。 |
| 超過時に切り詰めを表示 | 1,000 / 1,001 行、64 / 65 列、262,144 / 262,145 バイトを比較した。上限ちょうどなら全件、超過なら `truncated=true` で収まる行を先頭から1行単位で返した。先頭行が収まらない SQL 結果や30万バイトの模擬 AI 出力では、列定義を残して0行となった。 |

## 追加確認とレビュー後の修正

- OAuth の認可要求で scope を省略すると、修正前は登録された write・admin・egress まで取得できた。両環境で GET と POST の認可要求から scope を抜き、修正後のトークンと `whoami` が `sql:read` のみになることを確認した。[回帰試験](../../apps/edge/test/mcp-scope.test.ts) で明示的な要求も確認する。
- [MCP の権限試験](../../apps/edge/test/mcp.test.ts) で、ロールにビューの SELECT とシーケンスの USAGE があっても、read だけのトークンではビュー経由の NEXTVAL がエンジンに届かず拒否された。通常のビューは同じトークンで参照できた。
- `run_sql` で Stream の挿入差分、Task の1回の挿入と成功履歴、タグによるマスキング（利用者は `***`、参照権限を持つ管理者は元の合成値）を確認した。スコープとロールによる拒否、MCP 経由の監査、クエリ ID に対応する AI 利用履歴も照合した。
- 1バイト超過の試験で、`false` を `true` にした差の1バイトで行が残る問題を検出し、実際に省略したときだけ切り詰め扱いに修正した。NULL・同名列・小数、エスケープ、巨大な列定義・エラー・バイナリは[結果の単体試験](../../apps/edge/test/mcp-result-limits.test.ts)で確認した。

## 時間切れと復旧

[期限の試験](../../apps/edge/test/mcp-deadline.test.ts) で、6ツールの時間制限、遅れた監査開始や転送後の実行抑止、待機中と送信済みの中断、別の照会への影響、コミット後の監査と操作 ID を確認した。[AI SQL の試験](../../apps/edge/test/ai-sql-service.test.ts) では読み取りと送信の残り時間を照合した。

追加の手動計測ではローカルの模擬エンジンに SELECT の応答を35秒保留させ、同時に whoami を実行した。修正前の Node ではエンジン側の実行上限は172,800,000ミリ秒で、ツールは35,027ミリ秒後まで待機した。中断処理の修正後と最終コードで各1回測定した。いずれも通信を含む応答時間の保証値ではない。

| 環境 | エンジンに渡した残り時間 | SDK が時間切れを受信するまで | 同一クエリ ID の中断要求 | 後続の SHOW WAREHOUSES |
|---|---:|---:|---|---|
| Node | 29,987 / 29,987 ms | 30,006 / 30,005 ms | 2回とも受信 | 2回とも成功 |
| Workers | 29,972 / 29,968 ms | 30,015 / 30,006 ms | 2回とも受信 | 2回とも成功 |

キュー待ちと実行はエンジン内部で別々に計時されるため、残り時間の指定に加え、期限到達時には対象の ID に中断要求を送る。遠隔の停止完了や受付済みの変更の取り消しは保証しない。操作 ID を保存し、状態を確認してから再試行を判断する。

## 回帰試験

- `pnpm typecheck` は成功、`pnpm test` は619件成功、10件スキップ。うちローカル Workers の認証（Bearer と DPoP）とカタログ規模（1,000テーブル・2,000件の付与）は個別実行で成功した。契約試験7件は下記の別スクリプトで両環境とも成功した。残る1件は本番用の認証試験。
- AI を無効にした既存の契約試験では、通常542項目、OIDC 19項目、管理19項目で結果が一致した。ブラウザー・CLI は各環境で22項目に合格した。更新中断後の復旧、MCP からの再試行、物理行 ID とスナップショットを照合した。開発中の再起動で一度 HTTP 503 になったため、ソース更新後に先頭から再実行し、正常終了を確認した。macOS のデバッグビルドで例外処理テーブルのサイズに関するリンカー警告が出た。
- AI アダプターの契約試験は両環境で再起動後も成功した。AI アシスタントは両環境で HTTP、Chrome での操作、監査、無効化の試験に合格した。
- 結果の単体試験とは別に、乱数の種を固定した85ケースでエスケープ、絵文字、結合文字などが混ざる行を生成した。UTF-8 の実測値が上限以内で、返した行が元の先頭から一致し、切り詰めた場合は次の完全な行が収まらないことを確認した。

## 再現

開発用依存と deploy/native のサービスを用意する。Playwright の Chromium がない場合は CHROME_PATH でローカルの Chrome を指定できる。

```sh
pnpm typecheck
pnpm test
SHIROKUMA_AUTHZ_SCALE=1 pnpm --dir apps/edge exec vitest run test/scale.test.ts
bash scripts/ai-sql-contracts.sh
bash scripts/ai-contracts.sh
bash scripts/assistant-contracts.sh
SHIROKUMA_BROWSER_TEST=1 SHIROKUMA_CONTRACT_SUITE=base bash scripts/contracts.sh
```

ローカルの認証試験は [live.test.ts](../../apps/edge/test/live.test.ts) 冒頭の手順で、専用の D1 と DO を使って実行する。

[CI](../../.github/workflows/ci.yml) が実行する [AI SQL 契約試験](../../scripts/ai-sql-contracts.sh) に今回の MCP 契約試験を組み込んだ。確認範囲はローカルで、GitHub Actions、Cloudflare 本番、実モデルの品質・遅延・費用は未確認。[ADR-0002](../adr/0002-ai-and-ml.md) の公開判定は別途行う。
