# 任意の AI 接続の設定と停止

対象は [2-21 の制御プレーン](../spec/ai-governance.md)、[2-22 の SQL 関数](../spec/ai-sql.md)、[2-23 の埋め込み](../spec/vector-search.md)、[2-24 のワークベンチ](../spec/workbench-assistant.md)。初期状態では接続先も資格情報も不要。通常の SQL やワークベンチは AI の設定なしで使える。

## 有効にする前の確認

1. 送信先と経由するサービスの管理者が、本文ログ、キャッシュ、自動再送、フォールバックを無効にする。許可するモデル、用途、項目、トークン上限と単価を記録する。確認できない経路では AI を有効にしない。
2. エッジだけに AI_ROUTE_JSON を文字列で設定する。ネイティブではエッジのプロセス、Cloudflare では Account DO が動く Worker の設定を使う。AI_API_TOKEN はその接続に必要な最小権限のシークレットとして別に設定する。SQL、ルート JSON、リポジトリ、Warehouse の環境変数に書かない。
3. アカウントの日次予算 AI_DAILY_BUDGET_MICROS を明示する。単位は 0.000001 米ドル。UTC の日ごとに全利用者で共有する。既定の 0 では送信できない。これは ShirokumaLH が予約する金額の上限であり、事業者の請求上限ではない。
4. アカウント管理者が登録担当ロールに作成権限を個別に付与する。利用者に必要なモデルだけ USAGE を付与する。作成担当ロールや所有者が自分で配備先を追加することはできない。

## 例

ループバックで起動しているテスト用 OpenAI 互換サーバーに対する架空の設定。サーバー側も最大入力 4096 トークン、最大出力 64 トークンに制限しているとする。単価は説明用であり、実運用時には経路全体の上限と最新の料金表で置き換える。

```json
{
  "id": "local",
  "version": "demo-1",
  "provider": "openai",
  "origin": "http://127.0.0.1:4000",
  "logsDisabled": true,
  "cacheDisabled": true,
  "retriesDisabled": true,
  "timeoutMs": 10000,
  "models": [{
    "name": "example-chat",
    "purposes": ["COMPLETE"],
    "fields": ["text"],
    "inputTokenLimit": 4096,
    "maxTokens": 64,
    "inputMicrosPerMillion": 100,
    "outputMicrosPerMillion": 200
  }]
}
```

上の例では 1 回分を (4096 × 100 ＋ 64 × 200) ÷ 1,000,000 から切り上げ、1 マイクロ米ドル予約する。再試行では同じ金額を別に予約する。無償のローカル接続でも 1 回分の予約には最低 1 が必要。単価・経路・許可項目を変えるときは版も更新する。

```sql
USE ROLE ACCOUNTADMIN;
GRANT CREATE AI MODEL ON ACCOUNT TO ROLE ACCOUNTADMIN;
CREATE AI MODEL LOCAL_CHAT MODEL_NAME = 'example-chat' PURPOSES = (COMPLETE);
SHOW AI MODELS;
DESCRIBE AI MODEL LOCAL_CHAT;
ALTER ACCOUNT SET AI_ENABLED = TRUE;
SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY;
```

この時点では METADATA_ONLY のため COMPLETE にデータは送れない。管理者が対象データと経路を承認した後に限り `ALTER ACCOUNT SET AI_DATA_SCOPE = 'MASKED_DATA'` を実行する。行アクセス・マスキングの適用前の値を送ることは許可しない。

## SQL 関数を使う場合

AI_COMPLETE の第 1 引数は SQL で登録したモデル名。ほかの 5 用途では配備時に AI_DEFAULT_MODELS_JSON を JSON 文字列で指定する。接続先のモデル名、SQL 名、用途の対応を照合する。以下は 6 用途すべてが許可された検証用サーバーの例。実際には承認された用途に絞る。

1. 上の例の purposes を `["COMPLETE","CLASSIFY","EXTRACT","SUMMARIZE","SENTIMENT","TRANSLATE"]` に変更し、版を更新する。許可項目は text。入力にはシステム指示とバッチの JSON が含まれる。経路全体で保証できる入力トークン上限を登録し、出力上限も複数行を返せる値に変更する。応答が切れる場合は、出力上限と費用を併せて見直す。
2. エッジで次の値を AI_DEFAULT_MODELS_JSON に設定する。

```json
{
  "CLASSIFY": "REVIEW_AI",
  "EXTRACT": "REVIEW_AI",
  "SUMMARIZE": "REVIEW_AI",
  "SENTIMENT": "REVIEW_AI",
  "TRANSLATE": "REVIEW_AI"
}
```

3. CREATE AI MODEL を付与されたロールで次を実行する。SQL の実行者には対象ウェアハウスの USAGE と参照元の権限が必要。トークンで実行する場合は read と egress の両方が必要。

```sql
CREATE AI MODEL REVIEW_AI MODEL_NAME = 'example-chat'
  PURPOSES = (COMPLETE, CLASSIFY, EXTRACT, SUMMARIZE, SENTIMENT, TRANSLATE);
GRANT USAGE ON AI MODEL REVIEW_AI TO ROLE ANALYST;
```

4. AI_ENABLED、MASKED_DATA、日次予算の承認が揃った環境だけで、利用者がウェアハウスを選択してから合成値で試す。次の例は外部送信と料金が発生し得る。先にローカルの契約試験で制御を確認する。

```sql
SELECT AI_COMPLETE('REVIEW_AI', 'Name one fruit') AS ANSWER;
SELECT AI_CLASSIFY('apple', ['fruit', 'other']) AS LABEL,
       AI_EXTRACT('Color is blue', 'Which color?') AS COLOR,
       AI_SUMMARIZE('A new train arrived.') AS SUMMARY,
       AI_SENTIMENT('Thank you') AS SCORE,
       AI_TRANSLATE('Hello', 'en', 'ja') AS TRANSLATION;
SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY;
```

5. 履歴は送信試行ごとに 1 行。クエリ ID でまとめて確認する。行ごとのデータ、モデル応答、元のエラー本文は履歴に残さない。既定は応答不正で文が失敗する。`ALTER SESSION SET AI_ROW_ERROR_MODE = 'NULL'` で該当する結果だけを NULL にできる。認可違反、通信失敗、予算不足はどちらの設定でもエラーとなる。

### ローカルでの再現

ネイティブ版の依存サービスを `deploy/native/up.sh` で起動してから、リポジトリ直下で `bash scripts/ai-sql-contracts.sh` を実行する。ローカルの Wasm、エンジン、Node 版をビルドし、Workers と Node の両方をループバックの模擬 HTTP サーバーに接続する。試験用の資格情報はスクリプトで毎回生成する。実際のモデルの資格情報は不要。

運用時は 128 行に満たなくても、引数やラベルが長いと複数のバッチに分かれる。日次予算やタイムアウトに達した時点で以後の送信を停止する。途中で文が失敗した場合も、送信済みの分は利用履歴で確認してから再実行を判断する。行エラーの設定で権限・予算・通信の失敗を無視することはできない。[対応する文と上限](../spec/ai-sql.md) を参照。

## MCP クライアントで AI 関数を使う場合

1. OAuth の認可要求で必要なスコープを明示する。省略時は `sql:read` のみ。AI 関数を実行するときは `sql:read sql:egress` を要求し、同意後に `whoami` でスコープと利用ロールを確認する。既発行のトークンはこの変更で失効しない。意図しない権限があれば失効させ、必要な範囲で再認可する。
2. `run_sql` には SQL を1文ずつ渡す。結果の `truncated` が真なら、集計や列の指定、条件による絞り込みで必要な範囲を取り直す。空の行集合でも、先頭行が大きすぎて省かれた可能性がある。再実行する前に AI の送信履歴と費用を確認する。
3. 更新時は対応する文に UUIDv7 の `operation_id` を発行して記録する。30秒で `STATEMENT_TIMEOUT` が返っても更新済みの場合があるため、同じ ID で `SHOW OPERATIONS ID = '<id>'` を照会する。別の ID で自動再送しない。[応答上限と復旧の仕様](../spec/mcp-safeguards.md) を参照。

## ワークベンチで提案を使う場合

1. 管理者が許可した経路に専用モデルを登録する。例では配備名を `example-assistant`、purposes を `["ASSISTANT"]`、fields を `["objectName","columnNames","columnTypes"]` とする。接続先、料金、上限、資格情報、日次予算は上の運用手順に従う。
2. モデル作成権限を持つロールで次の SQL を実行する。利用者には対象の表と親への必要な権限を別途付与しておく。

```sql
CREATE AI MODEL WORKSHEET_AI MODEL_NAME = 'example-assistant' PURPOSES = (ASSISTANT);
GRANT USAGE ON AI MODEL WORKSHEET_AI TO ROLE ANALYST;
```

3. AI_ENABLED を有効にし、まず METADATA_ONLY で「コメント案」を試す。ワークシートの「AIアシスタント」を開き、モデル名に `WORKSHEET_AI` を指定して対象テーブルを選ぶ。「提案を取得」を押すと、表名・列名・型を送る。既存のコメントは送らない。
4. 追加の送信を認める場合だけ、アカウントの AI_DATA_SCOPE に MASKED_DATA を設定し、経路の fields に用途別の項目を加えて版を更新する。SQL 作成の質問には `text`、エラー解説には `errorCode`、クエリ説明には `queryShape` が必要。質問に直接書いた内容は送信される。機密情報を入力しない。
5. 提案はコピーして内容を確認し、必要な場合だけ通常のワークシートで実行する。利用状況は `SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY` の WORKBENCH、ASSISTANT の記録で確認する。

## Cloudflare の設定

provider は workers-ai とし、origin を削除して accountId と gatewayId を設定する。モデル名は `@cf/` で始まる正式名称を使う。認証が必須の専用 Gateway を使い、指定した経路でログとキャッシュが停止していることを確認する。[REST API の認可](https://developers.cloudflare.com/ai-gateway/usage/rest-api/) と [ログの扱い](https://developers.cloudflare.com/ai-gateway/observability/logging/) を参照。プロバイダーの課金記録は残り得る。

[Workers AI の公式料金表](https://developers.cloudflare.com/workers-ai/platform/pricing/) でモデルごとの 100 万入力・出力トークン当たりの Neuron 数と、Neuron 当たりの金額を確認する。inputNeuronsPerMillion と outputNeuronsPerMillion を同じ版で設定する。無料枠やキャッシュによる割引は予算計算に織り込まない。推定額、実績のトークンから換算した Neuron 数、ダッシュボードの集計と請求額はそれぞれ別に記録する。

## 停止・障害対応

- 停止には `ALTER ACCOUNT SET AI_ENABLED = FALSE` を使用する。以後の送信と再試行を停止し、必要に応じて利用ロールへの USAGE を取り消す。既に送信した要求は取り消せない。
- 予約額は RESERVED と SETTLEMENT_PENDING で保持される。通信断後や再起動後に、応答を得るためだけに新しい ID で再実行しない。事業者の利用記録と照合し、該当試行の金額が判明してから元の日の台帳で精算する。履歴を直接書き換えない。2-21 では運用者用の手動精算画面・SQL は提供しない。
- 復元時は送信を停止し、予約・精算履歴を突き合わせてから再開する。古いバックアップの復元などで現在の UTC 日の全試行を証明できなければ、予算を 0 に保ち、翌 UTC 日以降に再開する。
