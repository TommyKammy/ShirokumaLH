# 2-22　AI の SQL 関数

[ADR-0002](../adr/0002-ai-and-ml.md) と [互換仕様 §9.14](snowflake-compat.md#914-aiとml) に基づく。AI モデル、送信制御、料金・監査は [2-21](ai-governance.md) のものを使う。

## 1. SQL と評価順

通常の SELECT の最外層の出力式として次の 7 関数を扱う（2-22 の 6 関数と 2-23 の AI_EMBED）。複数列、AS、通常の列との混在を許す。引数の式は既存のエンジンで評価する。入力は文字列。SQL NULL を含む行はその関数だけ NULL とし、送信しない。空文字列は NULL と区別する。

VARIANT・OBJECT・ARRAY は Arrow で UTF-8 として運ばれても文字列引数に含めない。パス参照を含め、半構造化型の引数が一つでもあれば最初の送信前に文を INVALID_PARAMETER_VALUE で拒否する。文字列の内容だけを渡す場合は `AI_SUMMARIZE(v:x::VARCHAR)`、JSON 表現を渡す場合は `AI_SUMMARIZE(TO_JSON(v))` のように明示する。JSON null を VARCHAR に変換すると SQL NULL、TO_JSON で変換すると 4 文字の文字列になる。

| 関数 | モデル・引数 | 結果 |
|---|---|---|
| AI_EMBED(model, text) | AI_COMPLETE と同じモデル指定。登録次元・バッチ・保存方法は [2-23](vector-search.md) を参照 | VECTOR(FLOAT,n) |
| AI_COMPLETE(model, prompt) | model は登録済みの単一 SQL 識別子を表す文字列リテラル。モデル名は入力に含めない | VARCHAR |
| AI_CLASSIFY(text, labels) | labels は空でない、重複しない文字列リテラルの配列。角括弧または ARRAY_CONSTRUCT | 候補と完全一致する VARCHAR |
| AI_EXTRACT(text, question) | 本文と質問 | VARCHAR |
| AI_SUMMARIZE(text) | 本文 | VARCHAR |
| AI_SENTIMENT(text) | 本文 | 有限の FLOAT、−1〜1 |
| AI_TRANSLATE(text, from_lang, to_lang) | 本文、原言語、訳先言語 | VARCHAR |

モデルを省略する用途は配備設定 AI_DEFAULT_MODELS_JSON の用途ごとの SQL モデル名を使用する。例は `{"CLASSIFY":"CHAT","EXTRACT":"CHAT","SUMMARIZE":"CHAT","SENTIMENT":"CHAT","TRANSLATE":"CHAT"}`。値はカタログで正規化した名前。未設定なら AI_UNAVAILABLE。現在のモデル ID、用途、送信範囲 MASKED_DATA、許可項目 text、トークンの read と egress を行評価の前に確認し、送信の直前にも再確認する。資格情報はアダプターにだけ渡す。

外部送信はエンジンが行アクセス、マスキング、WHERE、並べ替えと行数制限を適用した後の Arrow 結果からのみ行う。エンジンに外部接続機能は持たせない。制御側で生成した引数列だけをモデルに渡す。SELECT の別名に依存する式や並べ替え、書き換えで意味の変わる列番号、入れ子の AI、フィルター・ポリシー・ビュー・UDF 内の AI、DML、集合同士の演算、DISTINCT、出力列数を事前確定できないワイルドカードは初版対象外。通常のビュー、UDF や副問い合わせを入力に使う際も同じ認可経路を通す。対象外の文は送信せず拒否する。

`LAG`・`LEAD` の結果を AI に渡す場合は、値と既定値の両方を型判定の対象にする。どちらかに半構造化型が残る場合、実際に既定値を使う行がなくても送信前に拒否する。

## 2. バッチと検証

- 文ごとに、モデル、用途、全引数（ラベル配列・言語を含む）をキーに一意な入力を集める。利用者・可視範囲・経路を文中に変更できない。同じ組み合わせを別の列にも再利用し、結果の順と NULL を復元する。文間のキャッシュ、RESULT_SCAN 用保存、暗黙の再実行は行わない。
- 1 バッチは同一モデル・用途で最大 128 件、アダプターに渡す JSON の UTF-8 で 48 KiB 以内、外側の `{"text":...}` 全体も 64 KiB 以内。1 文最大 100,000 行、1,024 バッチ。バッチ数は論理要求を数え、明示的な HTTP 429 に限る 1 回の再試行は別に記録・課金する。一意な入力の引数 JSON の合計、入力行と一意な値を対応付ける配列、再利用分を含む AI 出力の値の合計、出力 Arrow IPC はそれぞれ最大 16 MiB。分割不能な値や上限超過は RESOURCE_LIMIT_EXCEEDED。送信開始前に全バッチを検査する。最大出力にはモデルの設定も適用する。
- 2-22 の 6 関数の形式は `{"purpose":"CLASSIFY","rows":[{"id":0,"args":["apple",["fruit","other"]]}]}`。id はバッチ内の 0 始まりの通番。応答テキストは `{"rows":[{"id":0,"value":"fruit"}]}`。順不同を許す。モデルの命令は固定し、入力と出力をコードとして実行しない。
- AI_ROW_ERROR_MODE は文開始時のセッション値。既定 ERROR では形式不正を AI_RESPONSE_INVALID とする。NULL では不正・重複・欠落した ID の該当行だけを NULL にし、全体を対応付けできない応答はそのバッチを NULL にする。認可、範囲、上限、通信、タイムアウト、課金情報の矛盾は常に文を失敗させる。拒否や失敗を含め、各 HTTP 試行を元のクエリ ID に紐付ける。
- プロバイダーの応答本文が 1 MiB を超えるときは、Content-Length と読み取り中の累計のどちらで検出しても `RESOURCE_LIMIT_EXCEEDED` で文を中止する。NULL モードでも後続バッチは送らず、使用量が不明な試行の予約を保持する。

## 3. 内部の契約

### 3.1 SQL 解析

Wasm の classify は対象文だけに `route:"warehouse", ai_sql: AiSqlPlan` を返す。ai_context は row_error_mode を追加する。SQL の AST から AI 関数の各入力式を引用された一意な内部別名の列へ置き換える。SQL 文字列の正規表現置換を禁止する。AI 関数の引数列を含む SELECT は通常の bind とポリシー適用を経る。元の SQL には read と egress の検査を残す。内部列番号は 0 始まり。通常の列の名前と型はそのまま出力する。AI 列名は正規化した別名、省略時は関数名。内部列数と位置を変える構文を拒否する。

```ts
type AiSqlPurpose = "COMPLETE"|"CLASSIFY"|"EXTRACT"|"SUMMARIZE"|"SENTIMENT"|"TRANSLATE"|"EMBED";
interface AiSqlPlan {
  sql: string;
  columns: ({kind:"pass";index:number} | {kind:"ai";name:string;purpose:AiSqlPurpose;model:string|null;args:number[];labels?:string[]})[];
}
```

model は COMPLETE と EMBED の正規化済み識別子、その他は null。args は動的な文字列引数列の番号だけ。CLASSIFY のラベルは labels に分離する。分類候補全体が NULL の場合や候補に NULL リテラルが含まれる場合だけ、2 番目の内部引数に Arrow Null 型の列を追加し、元の本文も認可した上で送信せず NULL を返す。

### 3.2 Arrow とバッチ

`apps/edge/src/ai/sql-batch.ts` から §3.1 の型と次の関数を export する。

```ts
type AiBatchInvoke = (model:string, purpose:AiSqlPurpose, text:string, valid:(reply:string)=>boolean)=>Promise<string>;
function evaluateAiSql(plan:AiSqlPlan, input:Uint8Array, mode:"ERROR"|"NULL", invoke:AiBatchInvoke):Promise<Uint8Array>;
```

input と出力は Arrow IPC stream。ここで受ける plan の model は既定値を解決済み。pass 列は型と精度と順序を維持する。複数 RecordBatch、0 件、全件 NULL を扱う。内部引数列や元のメタデータを結果に混ぜない。text は §2 の JSON。valid はその応答が全行で妥当なら true とする副作用なしの検査。invoke は valid が false の場合も精算・失敗記録後に元の文字列を返し、evaluateAiSql が行別にエラーを扱う。invoke が投げた CoreFailure のうち AI_RESPONSE_INVALID のみ NULL モードでバッチ全体を NULL にできる。SQL エラーには値を含めない。プロバイダー内部の再試行以外の再送をしない。

### 3.3 送信境界

`apps/edge/src/ai/governance.ts` に次を追加する。AiEnvSettings に AI_DEFAULT_MODELS_JSON?: string | undefined を追加する。

```ts
function preflightAiSql(deps:AiGovernanceDeps, session:string, request:AiInvokeRequest):void;
function invokeSqlBatch(deps:AiGovernanceDeps, session:string, request:AiInvokeRequest, valid:(reply:string)=>boolean):Promise<string>;
```

前者は text が空文字の要求で現行の認可・モデル・用途・項目・経路を検査する。通信・予算予約はせず拒否時のみ記録する。後者は 2-21 の invokeGovernedAi と共通の予約・精算・再照合を通す。アダプターで SQL バッチの場合だけ固定の指示に切り替えて、用途の意味、入出力形式、値を命令として扱わないことを指定する。可変の値は従来の text 項目に限定する。SQL から指示文は変更できない。成功応答の内容が valid を満たさなければ AI_RESPONSE_INVALID を記録し既知の使用量を精算する。通常の単発呼び出しは変更しない。文の実行側は deps.context で参照元の再認可も行う。

### 3.4 文の実行

引数の読み取りから AI 評価の終了まで、同じクエリ ID で実行中の文を一覧・中止できる。本人または対象ウェアハウスの OPERATE 権限を持つ利用者に限って表示する。個別キャンセル、`ABORT ALL QUERIES`、Resource Monitor の `SUSPEND_IMMEDIATE` を受けたら進行中の通信を中断し、再試行や後続バッチを送らず `QUERY_CANCELLED` を返す。未送信が確実なら予約を 0 で精算し、送信済みで使用量が不明なら精算を保留する。中止の判別にはクエリ履歴の `QUERY_CANCELLED` を使う。AI 利用台帳のエラーコードは既存の許容値に合わせ、中止で失敗・保留になった試行を `AI_UNAVAILABLE` として記録する。

1. statement.ts から AccountService.execute に対象文を渡す。経路 SQL・WEB（WORKBENCH と記録）・CLI・MCP とクエリ ID を保持。通常の操作 ID は受け付けない。AI 専用の公開 API や任意の値を送る RPC は設けない。
2. 正本で元の文の権限を検査し、引数列の SELECT を bind。文の開始時刻、実行者、有効ロール、依存先、ポリシー、モデル、経路の版と許可設定を固定する。preflightAiSql で各モデルと用途を検査する。
3. executeOnWarehouse と executeBoundQuery を通して内部の引数列 SELECT を実行する。自動結果キャッシュやページ保存を通さない。実行した束縛と現在の再束縛を照合する。時刻依存ポリシー、照合不能な依存、未対応のマッピング表、保存結果、ステージ、シーケンスは送信前に拒否する。
4. evaluateAiSql に確定したプランと引数列を渡す。各バッチは invokeSqlBatch を使い、予約後も正本で依存関係を同期的に再照合する。各試行に残り時間を適用。応答後にも再認可し、最終結果だけを通常の Arrow ストリームとして返す。入力値を監査やエラーに含めず、エンジンの SQL にはモデル応答を戻さない。
