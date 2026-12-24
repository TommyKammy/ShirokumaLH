# 2-21　AI アダプターとガバナンス

[ADR-0002](../adr/0002-ai-and-ml.md) と [互換仕様 §9.14](snowflake-compat.md#914-aiとml) を実行経路に適用する。対象はモデル管理、送信前の認可、共通 HTTP アダプター、日次予算、監査。SQL の行評価とエンジンからの接続は [2-22](ai-sql.md)、埋め込みの実行は [2-23](vector-search.md)、アシスタントは [2-24](workbench-assistant.md) で接続する。任意の本文を送れる公開 API は設けない。

## 1. 制御プレーン

- AI MODEL の CREATE、SHOW、DESCRIBE、DROP、GRANT USAGE、REVOKE USAGE は制御文。ML は未対応のまま。作成権限は明示付与する。作成時はアダプター上の名前、用途、次元を配備設定の許可リストと照合し、履歴の再生では当時の登録内容を復元する。利用時に現行の設定でも再認可する。資格情報はモデル定義に含めない。
- `SELECT * FROM SHIROKUMA.ACCOUNT_USAGE.AI_USAGE_HISTORY` は制御プレーンで読む。初版はこの単独の形のみで、ウェアハウスを起動しない。本人の行に限定しアカウントの MONITOR USAGE で全件を許す。フィルターは件数制限より先。新しい順で最大 1,000 件。表示するのは §9.14.3 の列だけ。履歴経路には read が必要。
- 内部呼び出しは認証済みセッションの AccountService からのみ開始する。各試行で現在の利用者・主ロール・有効ロール・対象 ID と定義・参照元・設定を確認し、変更や不明点があれば中止する。能力を指定した要求には read と egress の両方を要求する。CLI と MCP は能力の指定を必須とする。AI_ENABLED が偽、経路未設定、停止、通信不能なら AI_UNAVAILABLE。モデルが不可視なら OBJECT_NOT_FOUND。送信条件に違反すれば AI_DATA_SCOPE_VIOLATION。拒否の入力をエラーに含めない。
- 初版のメタデータ入力は ASSISTANT 用途で、指定した可視の表からカタログが組み立てるオブジェクト名、列名、型に限定する。クライアント提供のメタデータを信用しない。その他の用途と自由文は MASKED_DATA が必要。データ入力は内部でポリシー適用済みと確認した文字列のみ。2-22 では認可済みの内部 SELECT の結果から引数列だけを取り出す。コメント、SQL 本文、エラー本文、結果セットを経路に追加しない。未知の項目を拒否する。

## 2. 配備と送信

AI は設定なしで起動できる。AI の設定不備が通常操作に波及しないよう、初回利用時に検証する。管理者が信頼する経路の本文ログ・キャッシュ・自動再送を停止し、確認済みの経路だけを登録する。初版は配備ごとに 1 経路。シークレット AI_API_TOKEN はアダプターだけが読み、AI_ROUTE_JSON や操作ログには置かない。AI_DAILY_BUDGET_MICROS はアカウントの UTC 日次予算、未設定は 0。

- Cloudflare は公式の [OpenAI 互換 REST API](https://developers.cloudflare.com/ai-gateway/usage/rest-api/) でアカウントと Gateway を固定し、`cf-aig-gateway-id` を付ける。リクエストでも `cf-aig-collect-log: false`、`cf-aig-collect-log-payload: false`、`cf-aig-skip-cache: true` を強制する。[ログの制御](https://developers.cloudflare.com/ai-gateway/observability/logging/) と [キャッシュの制御](https://developers.cloudflare.com/ai-gateway/configuration/caching/) に従う。課金メタデータは本文と区別する。
- ネイティブは固定の HTTPS またはループバックの HTTP を使う。接続先は配備設定だけから導出する。POST 先は /v1/chat/completions。リダイレクト、クエリ、フラグメント、URL 内の認証情報を許さない。送る値は固定の指示と区別した JSON にする。モデル出力はテキストとしてのみ返す。
- 期限は文の期限とアダプターの上限の早い方。読み取りを含めて中断する。429 の明示応答時だけ時間内に最大 1 回再試行し、最初の試行も別に課金対象にする。通信断や応答消失、解析不能時は自動再送しない。使用量不明の場合は予約を維持する。

## 3. 予算と復旧

アカウントの SQLite（Account DO またはネイティブ）を正本とする。認可の記録とは別の専用表で、予約と監査を同じ行に書く。登録した入力トークンの保証上限（テンプレートを含むモデル側上限）と指定した最大出力で予約する。トークン単価は百万トークン当たりの百万分の一米ドル単位で設定し、積の和を 100 万で割って切り上げる。Workers AI は入出力ともに正の単価を必須とする。無償のローカル経路でも予約額の下限は 1 とする。精算は実績に従う。Neuron 課金の場合も [料金表](https://developers.cloudflare.com/workers-ai/platform/pricing/) の Neuron 換算単価を切り上げた保守的な単価を使う。使用量と推定額を区別する。

- 予約は同期トランザクションで同日の精算済み額と未精算額を合算し、新規額との合計が予算を超えれば RESOURCE_LIMIT_EXCEEDED。負額、精度欠落、オーバーフロー、記録不能は送信前に拒否。予約を永続化してから送信する。試行 ID は一意で再送しない。予約と送信の間に UTC 日が変わればその試行は未送信として打ち切る。
- 状態は REJECTED、RESERVED、SUCCEEDED、FAILED、SETTLEMENT_PENDING。拒否・未送信は 0、結果不明は全額保持。失敗でも確定した使用量を精算する。確定後の同一精算は冪等、矛盾する精算は拒否。再起動で予約を解放しない。照合後のみ元の UTC 日に精算する。時刻、ID、金額、トークン数、状態、経路・用途・料金版、エラーコード以外の本文は保存しない。
- 応答に usage がなければ正しい出力を返せるが、精算は保留する。usage があれば prompt_tokens と completion_tokens は非負の安全な整数で、total_tokens がある場合は両者の和に一致する必要がある。不正値や矛盾があれば全額を保留し、AI_ROW_ERROR_MODE が NULL でも文を失敗させる。
- 既定モデルが未設定の用途を含む文は、その用途と元のクエリ ID で未送信の拒否を 1 件記録する。解決できなかったモデル ID と経路は NULL とし、引数や設定値は記録しない。
- アカウントのバックアップには予約・精算記録を含める。未精算の試行と監査行を復旧時に失ってはならない。旧形式を復元する際は AI を停止し、当日の利用がないことを確認するまで予算を設定しない。
- ウェアハウスの秒数と AI の金額は独立した上限。2-03 の通知と停止への統合は後続で行う。

## 4. 内部インターフェース

### 4.1 アダプター

`apps/edge/src/ai/adapter.ts` から次を公開する。失敗は code のある例外で返し、本文を含めない。1 回の send は HTTP 1 回だけ。再認可・再試行は呼び出し側で行う。

- `createAiAdapter(env, fetcher = fetch)` は環境変数 AI_ROUTE_JSON と AI_API_TOKEN を読む。経路 JSON の必須キーは id、version、provider（workers-ai または openai）、logsDisabled、cacheDisabled、retriesDisabled（3 個とも true）、models（配列）、timeoutMs（1〜30000）。workers-ai は accountId と gatewayId、openai は origin を指定する。モデルごとのキーは name、purposes（大文字の配列）、fields（許可する objectName、columnNames、columnTypes、text、errorCode、queryShape の配列）、inputTokenLimit、maxTokens、inputMicrosPerMillion、outputMicrosPerMillion。EMBED の場合だけ dimension。任意の Neuron 換算用に inputNeuronsPerMillion と outputNeuronsPerMillion の組を指定できる。既知の単価と有限の上限を要求する。
- 戻り値は id、version、timeoutMs、`checkModel(name: string, purposes: string[], dimension: number | null): void`、`prepare(name: string, purpose: string, fields: Record<string, unknown>, scope: string, sqlBatch?: boolean)` を持つ。text は単一の文字列、objectName は文字列、columnNames と columnTypes は文字列配列。ASSISTANT のみメタデータ可。2-24 は追加で定型コード errorCode または構造の列挙 queryShape を許可できる。いずれも MASKED_DATA と項目別の許可が必要。その他の用途の入力は text のみ。未許可キーが一つでもあれば拒否する。
- prepare は同期検査し、`{reservedMicros: number, send(timeoutMs: number, signal?: AbortSignal): Promise<AiResult>}` を返す。入力はこの時点で直列化・固定する。AiResult は `{status: "ok" | "retry" | "failed" | "unknown", text?: string, code?: string, inputTokens?: number, outputTokens?: number, neurons?: number, estimatedMicros?: number}`。使用量が確定したときだけ金額を返す。正しい出力でも使用量不明なら予約額を保持する。非成功時は本文を含めない。上限超過は unknown。応答上限 1 MiB、入力項目の JSON は 64 KiB まで。

EMBED は明示したモデルに登録した次元と経路の dimension が一致する場合に限る。SQL の実行経路だけが sqlBatch に true を渡す。通常の単一入力はバッチと同じ JSON 形式でも分割しない。認可済みの本文を embeddings の input にまとめ、応答の index と次元を検証する。SQL 文内での対応付けと制限は [2-23 §3](vector-search.md#3-ai_embed) に従う。

### 4.2 台帳

`apps/edge/src/ai/ledger.ts` は `AiLedger` を公開する。コンストラクタには SQL 実行関数 `(sql: string, ...args: (string | number | null)[]) => Record<string, unknown>[]` と同期トランザクション関数 `<T>(work: () => T) => T` を渡す。金額と使用量は JavaScript の安全な非負整数に制限する。以下のメソッドはすべて同期。

- `reserve(meta: AiMeta, amount: number, dailyLimit: number): boolean` は新規予約時だけ true。超過時は拒否を記録し false。既存試行 ID はエラー。AiMeta は attemptId、requestId、queryId、userId、primaryRoleId、caller、modelId、purpose、route、pricingVersion、at を持つ。at は UTC のミリ秒数、他は文字列（queryId、modelId、route、pricingVersion は null 可）。caller は SQL、WORKBENCH、CLI、MCP。用途・エラーは仕様のコードに限定し、SQL 本文や追加属性は保存しない。
- `reject(meta: AiMeta, code: string): void` は未送信の拒否を記録する。`settle(attemptId: string, result)` の result は state（SUCCEEDED、FAILED、SETTLEMENT_PENDING）、inputTokens、outputTokens、neurons、estimatedMicros（各 number または null）、errorCode（string または null）。保留中の金額は null。未送信を呼び出し側で証明できた場合だけ 0 で精算する。
- `history(userId: string, monitorUsage: boolean)` の返却値は AiMeta に state、reservedMicros、inputTokens、outputTokens、neurons、estimatedMicros、errorCode を加えたオブジェクトの配列。

### 4.3 コアと制御プレーン

- Wasm の classify の返却値は AI モデル作成時に `ai_model: {name: string, purposes: string[], dimension: number | null}` を持つ。name はアダプター上のモデル名。履歴の単独照会は `route: "control", ai_history: true` とし、必要な能力は read。その他の文では両キーを省く。
- 読み取り専用の Wasm 要求 `{op: "ai_context", session: string, model?: string, table?: string}`。model は正規化済みの単一識別子、table は省略時以外は完全修飾した通常の 3 識別子。応答は user_id、primary_role_id、roles（継承込みの ID 配列）、monitor_usage、enabled、scope。ID は 32 桁の hex。モデル指定時は USAGE と生存を検査し model_id、name（アダプター上の名前）、purposes、dimension（number または null）を追加する。table 指定時は親の USAGE と表の可視性を確認し table_id と metadata（objectName、columnNames、columnTypes）を追加する。不可視は OBJECT_NOT_FOUND。利用者なしは拒否する。

### 4.4 呼び出し境界

- AccountService の内部メソッド `invokeAi(session, request): Promise<string>` を使う。request は model、purpose、caller、任意の queryId、allowed、table、text、[ワークベンチ専用の errorCode または queryShape](workbench-assistant.md)、deadlineMs（UTC の絶対時刻）を持つ。要求 ID は要求ごとに、試行 ID は試行ごとにサーバーが発行する。SQL のクエリ ID が未指定の場合はサーバーで補う。table があるときはカタログからのみメタデータを構成する。text は将来のポリシー評価器からの入力であり、任意の HTTP・DO RPC・SQL 引数から渡せる経路は作らない。呼び出し元が渡した文字列をポリシー適用済みと判定する仕組みは設けない。
- Wasm 要求の結果を初回と送信直前に照合する。再試行では初回の主体、モデル、テーブル、経路、予算と同一であることを確認する。アカウント正本が同期されていなければ送らない。SQLite の永続化確認後、送信までの間に非同期処理を挟まない。期限切れや認可変更で未送信が確実なら失敗を記録し 0 で精算する。確認できない試行は保留する。記録不能のときは結果も返さない。
- 送信先不明の拒否を含め、本人を確定できた要求は監査する。認証失敗は通常の認証監査に従う。履歴は SQL で大文字のスネークケース列名を返す。内部 ID の形式を保ち、費用は整数のまま表示する。AT は UTC の Unix 時刻をマイクロ秒で、NEURONS_USED はトークンから換算して試行ごとに切り上げた整数を返す。換算の設定や実績がなければ NULL。
