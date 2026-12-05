# ADR-0001: Cloudflareを推奨プラットフォームとし、ゼロ依存コアと定評OSSで構成する

| 項目 | 内容 |
|---|---|
| 状態 | **accepted**（2026-12-05、[段階0の判定](../measurements/10-stage0-judgement.md)。段階0の出口の7項目に合格。権限の照合の経路(2)の性能の目標は、判定で改めた） |
| 作成 | 2026-11-28 |
| 関連 | [Snowflake互換仕様](../spec/snowflake-compat.md)、[段階0](../plans/stage-0.md)・[段階1](../plans/stage-1.md)・[段階2](../plans/stage-2.md)の実装計画 |

新Shirokuma（以下ShirokumaLH）の最初の設計判断。新規リポジトリで作り直し、旧Shirokumaのコード・データ・実行環境の移行を前提にしない。Cloudflareの制限・機能状況は2026年11月時点の調査に基づく（「段階0の調査結果」）。性能と相互運用は「段階0で実測する項目」で確かめてから確定する。

## 背景

- 旧Shirokumaは単一のマシン上のk3sに、Trino・Polaris・SeaweedFS・Dagster・dbt・OpenMetadata・ClickHouseなどを組み合わせた構成だった。クエリ時間はTrino、変換はdbtが支配し、自前の制御プレーン（Go CLI＋Python Workbench）は全体の数%にすぎない。
- Snowflakeらしさの核は次の三つで、旧構成はいずれも苦手だった。
  1. 一瞬で起動・停止する仮想ウェアハウス。TrinoのJVM（heap 8〜12GiB）の起動が律速になる。
  2. エンジン内部で強制されるガバナンス。旧構成はsqlglotでクエリの外からポリシーを当てており、ビューやCTEを経由すると取りこぼす余地がある。
  3. 単一のSQL面と、カタログに基づくclone・time travel。
- 個人のプロジェクトだが、完成度が上がれば他者にも使ってもらいたい。開発者の手元のマシンは開発基盤であり、利用者の実行環境ではない。
- 「製品の意味を決めるコアは実行時の外部依存をゼロにし、それ以外は定評のOSSを使う」方針を採る。

## 決定

### 1. 製品形態：利用者が自分のアカウントにデプロイするシングルテナント

- ShirokumaLHはSaaSとして運営しない。利用者は自分のCloudflareアカウントに `wrangler deploy` またはDeploy to Cloudflareボタンでデプロイする。
- 1回のデプロイが1テナントになる。テナント分離・課金・他者データの預託はプロダクトの範囲外とする。
- データは利用者のR2に置かれ、費用は利用者が負担する。未使用時はscale-to-zeroで費用がほぼゼロになる構成を目標にする。

### 2. プラットフォーム：Cloudflareを推奨、ネイティブ版を第二ターゲットとする

| ターゲット | 位置付け | 構成 |
|---|---|---|
| **Cloudflare（推奨）** | 標準のデプロイ先。ドキュメントとDeployボタンはこれを前提にする | Workers、Durable Objects、D1、Containers、R2、R2 Data Catalog、Workflows、Queues |
| **ネイティブ** | 大きな計算が必要な利用者、AWS/GCPのデータを直接読む利用者、および開発・テスト用 | Rustのエンジンサーバー＋Nodeのエッジアプリ。S3互換ストレージとIceberg RESTカタログ（Lakekeeper、S3 Tables、Polarisなど）に接続する |

両ターゲットで、同じ公開API、エラーコード、権限判定、SQLの結果を提供する。k8s/Helmは推奨ターゲットにしない（ネイティブ版のコンテナを利用者が自分で載せることは妨げない）。

### 3. コア：実行時外部依存ゼロ

コアは、製品の意味を決めるルールだけを持つ純粋なRustのcrate群とする。

- 依存は `core`／`alloc`／`std` のみ。サードパーティcrateに依存しない。
- I/O、時刻、乱数、ID生成を内部で行わない。必要な値は外から渡す。
- `wasm32-unknown-unknown` とネイティブの両方でビルドでき、CIでこれを守る。
- コアが持つもの: アカウント・ユーザー・システムロール・ロール・GRANT（FUTURE GRANTS、管理アクセススキーマを含む）の階層、§9のオブジェクトモデル、所有権、パラメータの階層とセッション文脈、DROPの保持期間・UNDROP・CLONEの状態遷移、仮想ウェアハウスの状態機械（起動・停止・サイズ・待機）、マスキング・行アクセスポリシーの適用判定、WAP（write-audit-publish）とブランチの状態遷移、クエリのライフサイクル、エラーコード。
- 同じコアをWorker内ではwasmとして、エンジン内ではネイティブcrateとして使う。これで「制御プレーンが許可したこと」と「エンジンが実行すること」の判定を一つの実装に揃える。

**権限判定の一貫性モデル**: `REVOKE` が成功を返した後に始まる文・MCPツール呼び出し・資格情報の払い出しには、取り消し後の権限が必ず適用される。

- ロール階層とGRANTの正本は、アカウントのDurable Object（以下Account DO）が持ち、変更のたびにバージョンを上げる。
- 最終的な許可の判定は、Durable Object内のcore.wasmで行う。SQLの実行はウェアハウスのDurable Objectを、MCPツールと資格情報の払い出しはAccount DOを必ず通る。ウェアハウスのDOは、コンパイル済みの権限グラフをバージョン付きでキャッシュし、文ごとにAccount DOのバージョンと照合して、変わっていれば再読み込みする（DO間で1ホップ）。
- エッジのisolateに置くキャッシュは、UIの表示と早期の拒否だけに使い、最終的な許可には使わない。
- 実行中のクエリは、開始時に確定したポリシーで最後まで実行する。「開始」の定義と、開始時に固定するもの（権限・ポリシーとビューの定義・参照するテーブルのスナップショット）は仕様書 §4.3の13で決める。DOはその文で使うポリシーを解決してエンジンに渡し、エンジンはそれをコアで適用する。

JSとwasmの境界ではシリアライズが主なコストになるため、リクエストごとにwasmへ渡すのは、実行者・対象オブジェクト・操作の識別子だけにする。

権限モデル（ロールとGRANT）は製品の中核なので、CedarやOPAなどの外部ポリシー言語には委ねない。

### 4. 言語：Rust（コア・エンジン）とTypeScript（エッジ・UI）

| 層 | 言語 | 理由 |
|---|---|---|
| コア、アプリケーション、エンジン、ネイティブサーバー | Rust | DataFusionとiceberg-rustがRustで、プランナーを直接拡張できる。コアをwasmとして共有できる |
| エッジ（HTTP入口、認証、MCP、Durable Objects） | TypeScript | WorkersのネイティブランタイムでありDurable ObjectsのAPIもTSが一級。Better Authと公式MCP TypeScript SDKがTS |
| Web UI | TypeScript | ES Modules、Web Components、esbuild |

エッジアプリはWorkersとNodeの両方で動くように書く。Cloudflare固有のAPI（Durable Objects、Queues、Workflowsなど）はポートの裏に隠す。

### 5. 責務の境界

| 領域 | OSS・基盤に任せる処理 | ShirokumaLHが設計・保証する処理 |
|---|---|---|
| ガバナンス・認可 | なし（コアで実装） | ロール・GRANT、所有権、ポリシーの適用判定。Web・SQL・MCP・自動化で同じ判定を使う |
| クエリエンジン | Apache DataFusion（実行、最適化、SQLパース＝sqlparser-rs） | ビュー展開後・Optimizer実行前の `AnalyzerRule` で全 `TableScan` をラップし、行アクセスポリシーとマスキングを強制する（§8）。メモリ予算、キャンセル、ローカルディスクへのspill |
| テーブル形式 | Apache Iceberg、iceberg-rust（読み込みはMerge-on-Readを含めて委譲） | スナップショットに基づくclone・time travel・WAPの意味付け。DELETE／UPDATE／MERGEは当面エンジン側でCopy-on-Writeとして実装し、コミットはカタログの楽観的並行制御に従う |
| カタログ | Cloudflare: R2 Data Catalog／ネイティブ: Iceberg RESTを話す任意の実装（第一候補Lakekeeper） | R2 Data Catalogの認可はアカウント／バケット単位しかないため、そのトークンは制御プレーンとエンジンだけが持ち、利用者には渡さない。**初版では、外部ツールに管理テーブルのデータファイルを直接読ませる資格情報を払い出さない**。データファイルにはマスク前の値と見えない行が含まれ、CLONE先のファイルは元のテーブルのプレフィックスに残り、払い出した資格情報には後からの `REVOKE` が効かないため。外部への読み出しは、認可したSQLの結果か、明示的な書き出しに限る（仕様書 §1の7）。マスクと行の絞り込みを済ませた書き出しを公開する方式は、段階3以降に再検討する |
| オブジェクトストレージ | R2／S3互換（`object_store` crate） | パス規約、ライフサイクル、削除・保持のルール |
| ウェアハウス実行基盤 | Cloudflare: Containers（Durable Objectがウェアハウスごとに起動・停止を制御）／ネイティブ: プロセスまたはコンテナ | サイズ定義（Cloudflareでは最大 `standard-4` = 4 vCPU／12 GiB。それを超えるサイズはネイティブ版のみ）、auto-suspend/resume、待機プール、同時実行の上限。ディスク20 GBにイメージも含まれるため、イメージは静的リンクのRustバイナリで100 MB未満に保ち、残りをDataFusion標準の `DiskManager` によるspill領域にする。R2へのspillは実装しない |
| 制御プレーンの状態 | Cloudflare: Durable ObjectsのSQLite／ネイティブ: SQLiteまたはPostgreSQL | トランザクション境界、状態遷移の整合性、マイグレーション |
| Identity | Better Auth 1.7系以降（ログイン、セッション、SSO）。MCP向けOAuth 2.1の発行元兼保護リソースは `@better-auth/mcp`。旧 `oidcProvider` は使わない。Cloudflareでの保存先はD1を第一案とし、リフレッシュトークンのローテーション競合で問題が出ればDurable ObjectsのSQLiteに移す | 外部IDと利用者・ロールの対応。トークンの対象（audience）・スコープ、実行者の記録をSQL・Web・MCPの各入口で揃える。DPoPの使用済み記録は、強整合の共有ストア（Durable Objectまたは認証DB）に置く。`createMcpProtectedRequestHandler` の既定のメモリの保存先は使わない（`requireMcpAuth` は既定で認証DBを使う） |
| MCP | 公式MCP TypeScript SDK v2（`@modelcontextprotocol/server`。MCP 2026-07-28）で通信・ツール登録・入力スキーマ。計画08でFastMCPから切り替えた（`EdgeFastMCP` に組み込みの認証がなく、本人の情報がツールに届かないため） | ツールの意味、SQL実行やプラン取得の権限（トークンのスコープと文の能力。仕様書 §9）、結果の行数・列の制限 |
| HTTPルーティング | Hono（WorkersとNodeの両方で動く） | APIのバージョン、エラーとHTTPステータスの対応 |
| クライアント接続 | Cloudflareの標準: HTTPSでのArrow IPCストリーム／ネイティブの標準: Arrow Flight SQL（ADBC）。CloudflareでのFlight SQLは、Pro以上のゾーンでSpectrum → Workerの `connect()` → Durable Object → Containerを使う任意の拡張とする | 認証の受け渡し、結果のページングとキャンセル。Flight SQLの拡張ではWorkerがTCPを素通しするため、認証はContainer内でコアを使って行う |
| オーケストレーション | Cloudflare: Workflows、Queues、Cron Triggers／ネイティブ: tokioのタスク | ジョブの冪等性、再試行、実行主体、副作用の範囲 |
| 取り込み | Cloudflare: Pipelines（ストリームからIcebergへ）／ネイティブ: エンジンのバルク書き込み | スキーマの検証、文字コード・decimal・先頭ゼロの扱い、取り込み結果の監査 |
| 監査 | 保存先はIcebergテーブル（Cloudflare: Pipelines経由でR2に書き込む） | イベントの意味、実行者・経路・対象・成否。監査ログ自体をSQLで照会できる（SnowflakeのACCOUNT_USAGE相当） |
| AI | OpenAI互換HTTPの共通アダプター。Cloudflare: Workers AI／AI Gateway、ネイティブ: 任意のLiteLLMやローカルモデル | 送信可能なメタデータ・データの範囲、用途別のモデル名。AI停止中も通常の操作を使えるようにする |
| Web UI | Web Components、esbuild、CodeMirror 6（SQLエディタ）、Apache ECharts | 画面、キーボード操作、結果表示、プラン表示 |
| 可観測性 | OpenTelemetry | 計測項目の定義、クエリとウェアハウスの対応付け |

監査にRetracedなどの外部の監査基盤は使わない。RetracedはWorkers上で動かせないうえ、データウェアハウスでは監査ログを自分のテーブルとして照会できること自体が機能になるため。

### 6. ポートと境界の標準

プラットフォームとの接点は次のポートに限る。コアとアプリケーションはこれらのトレイト（エッジ側はTSインターフェース）だけを知る。

| ポート | Cloudflare実装 | ネイティブ実装 |
|---|---|---|
| ObjectStore | R2 | S3互換 |
| Catalog | R2 Data Catalog | Iceberg REST（Lakekeeperなど） |
| StateStore | Durable ObjectsのSQLite | SQLite／PostgreSQL |
| Scheduler | Workflows＋Queues | tokio |
| ComputeLauncher | Containers | プロセス／コンテナ |

外部との境界には標準プロトコルだけを使う: S3 API、Iceberg REST、Arrow IPC／Flight SQL、MCP、OIDC／OAuth 2.1。

### 7. 依存方向とリポジトリ構成案

依存方向は「エッジ（HTTP／MCP／UI）・エンジン → アプリケーション → コア」。ポートの実装は起動処理で接続する。

```text
crates/
  core/                 ゼロ依存。オブジェクトモデル、ロール・GRANT、ウェアハウス状態機械、ポリシー判定、WAP
  application/          ユースケースとポートのトレイト。ゼロ依存
  contracts/            バージョン付きのAPI・イベント・SQLコマンドの型（serdeを許可）
  sql/                  sqlparser-rs（SnowflakeDialect）でSQL文をパースし、制御プレーンとウェアハウスに振り分ける。wasmとネイティブの両方でビルド
  engine/               DataFusion＋iceberg-rust。ポリシーの論理プラン書き換え
  adapters/
    native/             object_store、SQLite/PostgreSQL、tokio、Iceberg RESTクライアント
    cloudflare/         Worker向けwasmバインディング、Containerのエントリポイント
  server/               ネイティブ版のエンジンサーバー（HTTP＋Flight SQL）
apps/
  edge/                 TypeScript。Hono、Better Auth、MCP（公式SDK v2）、Durable Objects、core.wasmの呼び出し
  web/                  Web Components、CodeMirror 6、ECharts
deploy/
  cloudflare/           wrangler設定、Deployボタン
  native/               docker compose（S3互換ストレージ＋Lakekeeper＋server＋edge）
tests/
  contracts/            両ターゲットで同じ振る舞いを検証する共通スイート
  e2e/                  ブラウザ、SQLクライアント、MCPクライアント
```

### 8. エンジン内のポリシー強制の規則

旧Shirokumaのsqlglotによる構文レベルの書き換えを、プランレベルの強制に置き換える。

- **適用位置**: ビュー展開後・Optimizer実行前の `AnalyzerRule` で、すべての `TableScan` を「行アクセスフィルタ＋マスキングのProjection」でラップする。ビュー・CTE・サブクエリ・DMLの対象スキャンを区別せず、同じ書き換えを通す。
- **行アクセスフィルタは security barrier として扱う**: 利用者の条件のうち、入力によってエラーを出し得るもの（ゼロ除算、キャスト）やUDFは、行アクセスフィルタより先に評価させない。barrierを越えて押し下げてよいのは、エラーを出さない組み込み比較（leakproof）だけにする。PostgreSQLの `security_barrier` と `LEAKPROOF` に相当する規則で、`PushDownFilter` などのOptimizerルールに対しては、barrierを専用のプランノードとして表現して守らせる。（計画04の実装: 論理と物理の専用ノードで区切り、段階0ではbarrierを越える押し下げを一切しない。leakproofな比較の押し下げは計画06cの性能の測定の後に判断する。docs/measurements/04-policy-enforcement.md）
- **マスキング**: マスク列への条件は、生の列ではなくマスク式に対して評価されなければならない。Optimizer通過後のプランで、押し下げられた条件が生の列を参照していないことを契約テストで確認する。マスク列については、Parquetのmin/max統計によるプルーニングを使わない。
- **ビューの権限**: オブジェクトへのアクセスは所有者の権限（definer）で判定し、行アクセス・マスキングのポリシーは常に実行者の現在のロール（invoker）で評価する。ビューを経由してもポリシーを回避できない。
- **メタデータ**: `EXPLAIN` ではポリシーの条件式を伏せて「ポリシー適用」とだけ表示する。`information_schema` はGRANTで絞り込む。行アクセスポリシーのあるテーブルの行数などの統計は、所有者以外に見せない。
- **DML**: `UPDATE`／`DELETE`／`MERGE` は、実行者に見える行だけを対象にする。ただしCopy-on-Writeでのファイル書き換えは、ラップしたスキャンの結果を書き戻してはならない（見えない行が消える）。書き換えでは、ポリシーを通さずにデータファイル全体を読み（Icebergの削除ファイルは適用する。適用しないと削除済みの行が復活する）、行アクセスの述語を満たす行だけを更新・削除の対象にし、満たさない行はそのまま新しいファイルへ書き戻す。この生の読み込みはDMLの書き換え処理の内部だけで使い、結果を利用者に返さない。利用者の式（`WHERE`、`SET` の右辺）にはマスク後の値を渡し、変更しない列の書き戻しだけに元の値を使う（仕様書 §8.4）。
- **書き込み後の検査**: `INSERT` した行と `UPDATE` 後の行は、実行者の行アクセスポリシーを満たさなければならない。満たさない場合は文全体をエラーにする（PostgreSQLの `WITH CHECK` に相当）。これがないと、自分に見えない行を作ったり、見える行を見えない範囲へ移したりできる。

### 9. Snowflake互換の範囲：モデルと権限は最初から全体を持つ

旧Shirokumaでは、実装の途中でSnowflakeのようなデータベース管理の概念を取り入れ、ワークベンチから管理する実装に多くの工数を使った。ShirokumaLHでは、Snowflakeのコアとなる概念を最初から設計に入れる。

**原則**

1. **管理はSQL文で完結する**。ウェアハウス・ロール・GRANT・データベースなどの管理操作は、すべてSQL文として定義する。Web UI（ワークベンチ）・MCP・CLIはSQL文を発行するクライアントで、独自の管理APIを持たない。新しい管理機能は、まずSQLコマンドとして定義し、UIはその上に作る（SnowflakeのSnowsightと同じ関係）。
2. **モデルと権限は段階0でコアに全体を定義する**。下表のオブジェクトの種類、権限の種類、パラメータは、実行の実装が後の段階でも、段階0でコアの型と判定に入れる。後の段階で足すのは実行の実装だけにする。
3. **振り分け**: SQL文はエッジ（ネイティブ版はサーバー）で `crates/sql` がパースして分類する。DDL・DCL・`SHOW`・`DESCRIBE`・`USE`・ウェアハウスの操作・`UNDROP` は制御プレーン（Account DO＋コア）で処理し、ウェアハウスを起こさない。クエリ・DML・`COPY INTO` はウェアハウスで実行する。**管理系の文（DDL・DCL・`SHOW`・`USE` など）は `crates/sql` の手書きパーサで `contracts` のコマンド型に直接変換し、クエリ・DML・ビューやポリシーの本体の式だけをsqlparser-rsの `SnowflakeDialect` に任せる**。Snowflake固有の管理構文はsqlparser-rsの対応が薄く、前処理やupstreamの修正待ちに頼るより保守しやすいため。`crates/sql` はゼロ依存のコアとは別のcrateに置く。
5. **Icebergの物理名はオブジェクトID**: Icebergカタログ上のnamespaceとテーブル名は不変のIDから作り、論理名との対応は制御プレーンだけが持つ。`DROP`・`UNDROP`・`RENAME`・`SWAP WITH` を制御プレーンの1トランザクションで完結させるため。CLONEでデータファイルを共有するので、ファイルの削除はカタログの自動メンテナンスに任せず、全テーブルの参照を確かめる回収処理で一元的に行う。
4. **仕様の正本**: `docs/spec/snowflake-compat.md` に、コマンド一覧、権限の対応表、パラメータ、段階、Snowflakeとの差異をまとめる。方言の完全互換は目指さず、管理系のコマンドと頻出の関数を優先する。

**範囲と段階**

| 領域 | 取り入れる機能 | モデル（コア） | 実行 |
|---|---|---|---|
| オブジェクト階層 | アカウント直下のユーザー・ロール・ウェアハウス・Resource Monitor。Database → Schema → Table・View・Secure View・Stage・File Format・Sequence・SQL UDF・Stream・Task | 段階0 | 段階1A（ステージ・File Format・シーケンス・SQL UDFは1B、Stream・Task・Resource Monitorは段階2） |
| RBAC | システムロール（ACCOUNTADMIN・SECURITYADMIN・SYSADMIN・USERADMIN・PUBLIC）とロール階層、所有権、オブジェクトごとの権限、FUTURE GRANTS、管理アクセススキーマ、セカンダリロール | 段階0 | 段階0（判定）・段階1A（全DCL） |
| セッション | `USE ROLE／WAREHOUSE／DATABASE／SCHEMA`、`CURRENT_ROLE()` などのコンテキスト関数、パラメータの階層（アカウント→ユーザー→セッション、オブジェクトのパラメータ） | 段階0 | 段階1A |
| 仮想ウェアハウス | `CREATE／ALTER WAREHOUSE`、サイズ、`AUTO_SUSPEND`／`AUTO_RESUME`、`SUSPEND`／`RESUME`、同時実行の上限とキュー、`STATEMENT_TIMEOUT_IN_SECONDS`。サイズの指定方法（別のContainerクラスか、起動時の指定か）は計画06で決める | 段階0 | 段階1A |
| Time Travel・CLONE・UNDROP | `AT`／`BEFORE`、`DATA_RETENTION_TIME_IN_DAYS`、Database・Schema・Tableのゼロコピー `CLONE`、`UNDROP`。Icebergのスナップショットとメタデータで実現する | 段階0 | 段階1B |
| ガバナンス | マスキングポリシー、行アクセスポリシー、Secure View | 段階0 | 段階0〜1A |
|  | タグとタグベースのマスキング、ACCESS_HISTORY | 段階0 | 段階2 |
| 取り込み | 内部・外部ステージ、`FILE FORMAT`、`COPY INTO <table>`、`PUT`／`GET`（CLI）、`MERGE` | 段階0 | 段階1B（1Aは `INSERT` とワークベンチからのアップロードだけ） |
|  | Snowpipe相当（Pipelines） | 段階0 | 段階2 |
| クエリ | クエリ履歴、クエリプロファイル（`GET_QUERY_OPERATOR_STATS`）、キャンセル、`QUERY_TAG`、`RESULT_SCAN` と結果の保持 | 段階0 | 段階1A（クエリ履歴・キャンセル・`QUERY_TAG`）、1B（プロファイル・`RESULT_SCAN`） |
|  | 結果キャッシュ | ― | 段階2 |
| メタデータ | `SHOW`／`DESCRIBE`／`GET_DDL`、`INFORMATION_SCHEMA`、ACCOUNT_USAGE相当（監査ログ） | 段階0 | 段階1A（`GET_DDL` と一部のビューは1B。`SHOW` の振り分けは段階0で検証） |
| ワークベンチ | ワークシート、オブジェクトブラウザ、クエリ履歴、ロール・ウェアハウスの切り替え。すべてSQL文の発行で実現する。閲覧は `SHOW`／`DESCRIBE` だけを使い、ウェアハウスを起こさない。画面は採用済みの[UIモックアップ](https://claude.ai/artifact/CDfjXtdWGV7F6SL8BV4iq5)に従う | ― | 段階1A |

**範囲外**: Secure Data SharingとMarketplace（シングルテナントのため）、マルチクラスタウェアハウス、Snowpark・JavaScript／PythonのUDF（Containerの信頼境界。帰結を参照）、レプリケーションとフェイルオーバー、Cortex（AIは§5のアダプターで扱う）、Hybrid Tables。Dynamic Tablesは段階2の後に再検討する。WAP（write-audit-publish）はSnowflakeにはないが、Icebergのブランチで実現できるため段階2に残す。

主な差異（詳細は `docs/spec/snowflake-compat.md` §11）: 複数の文にまたがるトランザクションは持たず、文ごとの自動コミットにする（Icebergのコミットがテーブル単位のため）。整数型は `NUMBER(38,0)` ではなく64ビット整数にする。`TIMESTAMP_TZ` はUTCに変換して保存する。監査のデータベースは `SHIROKUMA.ACCOUNT_USAGE` とする。

## 採らなかった案

| 案 | 採らない理由 |
|---|---|
| SaaSとして自分で運営する | テナント分離・課金・常時運用・他者データの預託を個人で抱えることになる |
| AWS（Lambda/Fargate＋S3 Tables）を推奨にする | 企業データの多くはAWSにあるが、NATなどの最低費用と構成の複雑さで、気軽に試す障壁が高い。ネイティブ版からS3 Tablesに接続すれば足りる |
| k8s/Helmを推奨にする | 移植性は高いが、利用者の参入障壁が高い。旧Shirokumaが抱えていた重さそのもの |
| Trinoを主エンジンとして残す | JVMの起動とメモリがウェアハウスの即時起動を妨げ、プランナーを拡張してポリシーを強制できない |
| R2 SQLを主エンジンにする | マネージドで手軽だが、プランナーを持てずエンジン内でポリシーを強制できない。小さなスキャンの補助としては後で検討できる |
| 全部Rustにする（エッジもRust） | Better Auth・FastMCPが使えず、認証とMCPを自作することになる。Durable ObjectsのAPIもTSが一級 |
| 全部TypeScriptにする | 実用的なクエリエンジンがない |
| 権限をCedar/OPAで書く | GRANTとロールはSQL面の中核で、外部言語に置くと二重定義になる |
| SQLパーサ・テーブル形式・認証・MCPプロトコルの自作 | 定評のOSSで足り、コアの範囲に入らない |

## 帰結

**得られるもの**
- 利用者は自分のアカウントにすぐデプロイでき、未使用時の費用がほぼゼロになる。R2はegressが無料なので、ネイティブ版や手元のマシンから大量に読んでも課金されない。
- ポリシーをプランナーで強制できる。制御プレーンとエンジンが同じコアを共有するので、判定が食い違わない。
- MCP・Agents・Workers AIがプラットフォームの標準機能として揃っている。
- コアがゼロ依存なので、テストはI/OなしでCPUだけで速く回る。

**受け入れるコスト・リスク**
- 言語がRustとTypeScriptの二つになる。境界はcore.wasmのAPIとcontractsの型に限定する。
- ネイティブ版は単一バイナリではない（Rustサーバー＋Nodeのエッジ）。docker composeで一括起動できる形にする。
- 大規模な分散shuffleは当面持たない。Cloudflareでのウェアハウスの上限は `standard-4`（4 vCPU／12 GiB）で、メモリ12 GiBとローカルspill約19 GBに収まらないクエリはネイティブ版で扱う。
- Containersのコールド起動は中央値で約650ms（2026年9月の刷新後。イメージや構成によっては秒単位）。即時性は待機プールとスナップショットで補う。`SHOW TABLES` などのカタログ参照はウェアハウスを起こさず、制御プレーンが即答する。Worker内でSQLを実行するエンジンは持たない。
- 権限判定のために、文ごとにDO間の通信が1ホップ発生する。
- エンジンのContainerはR2 Data Catalogの管理者権限を持つため、信頼境界になる。利用者のコード（Python UDFなど）を同じContainerで実行しない。
- DELETE／UPDATE／MERGEのCopy-on-Write実装とIcebergへのコミットは、iceberg-datafusionが追いつくまでShirokumaLH側で持つ。
- CloudflareのFlight SQLはPro以上のゾーンとSpectrumが必要で、無料で試せる構成にはならない。
- **段階0の本番の測定で分かったこと**（2026-12-01〜03）:
  - Containers（`standard-4`）でのSF10の時間の大半は、R2 からの Parquet の読み込みで、ネイティブ版の4〜9倍かかる。CPUとメモリより、R2 の読み込みが律速になる。
  - エンジンの常駐メモリ（RSS）は、DataFusion のメモリプールの上限を約2.6 GiB 超え、12 GiB の約88%まで伸びた（プールに数えないバッファがある）。メモリの上限の設定に余裕を残す。
  - 権限の照合の経路(2)（ウェアハウスのDO → Account DO）は、同じ地域でもDO間の呼び出し1回分（p95 10〜17 ms）が加わる。性能の目標は「単独 p95 20 ms・並行8本 50 ms」とした。ウェアハウスのDOは Account DO の地域に置く（段階1A）。
  - Basin Catalog は冪等キーに対応しないので、結果が分からなくなった書き込みは、証跡と要件の失効（フェンスのコミット。仕様書 §3.6.4）で決着させる。
- Durable Objects、Workflows、Containersへの依存が生じる。ポートの外に漏らさないことで、ネイティブ版との同等性を保つ。
- Trinoの方言で書かれたSQLやdbt-trinoはそのまま動かない。
- ライセンスはApache-2.0とし、リポジトリ（TommyKammy/ShirokumaLH）は最初から公開する。APIトークン・アカウントID・測定時の内部URLはコミットしない。Deployボタン・ドキュメントなどの公開準備は段階3で行う。
- Snowflakeのモデルと権限を段階0で全体定義するため、段階0のコアの範囲が広がる（§9）。実行の実装は段階1以降に分ける。
- 管理系の文の手書きパーサを自前で保守する。対象は仕様書のコマンド一覧に限り、クエリ・DMLの方言はsqlparser-rsの `SnowflakeDialect` の対応範囲に左右される。
- 外部のエンジンから管理テーブルを直接読む連携は、初版では提供しない（§5のカタログの行）。Snowflakeと比べて相互運用性が下がるが、ガバナンスの境界を守ることを優先する。
- 書き込みのたびに操作IDを記録し、Icebergのコミットと制御プレーンの記録を照合して復旧する仕組み（仕様書 §3.6）と、回収処理の借用（仕様書 §7.4）を自前で持つ。
- CLONEのゼロコピーは、R2 Data Catalogの自動メンテナンスを無効にできることと、メタデータの複製またはファイルの追加コミットでテーブルを作れることが前提になる（段階0の計画06で確認）。

## 段階0の調査結果（2026-11-28）

2026年11月時点の公式ドキュメント・リリースノートを対象にした調査の要約。出典URLは調査メモに残し、段階0の実測で上書きする。

| 論点 | 調査で分かったこと | この草案への反映 |
|---|---|---|
| Containers上のDataFusion＋iceberg-rust | 上限は `standard-4`（4 vCPU／12 GiB／ディスク20 GB、イメージ込み）。コールド起動は中央値648ms、スナップショットあり。読み込みはMerge-on-Readまで対応。DELETE／UPDATE／MERGEをiceberg-datafusionだけで完結させるのはまだ難しい | ウェアハウスのサイズ上限、イメージの小型化、DMLのCopy-on-Write自前実装（§5） |
| Workers内のcore.wasm | バンドル上限は全プラン非圧縮64 MiBに統一。ゼロ依存のコアは数十〜数百KBの見込み。コストの中心はJSとwasmの境界でのシリアライズ | 権限グラフをDurable Objectにバージョン付きでキャッシュし、識別子だけを渡す（§3の一貫性モデル） |
| Better AuthとFastMCP | FastMCP（TS版）はWorkersとStreamable HTTPに公式対応。Better Auth 1.7の `@better-auth/mcp` がOAuth 2.1の発行元兼保護リソースになる（DCR、PKCE、audience検証、Device Authorization）。旧 `oidcProvider` は廃止され、CVE-2026-53512がある | 1.7系以降と `@better-auth/mcp` を採用。D1のトランザクション制約とDPoPの使用済み記録の置き場所を実測する（§5） |
| エンジン内のポリシー強制 | `AnalyzerRule` で `TableScan` をラップする方式なら、ビュー・CTE・サブクエリをまとめて覆える。漏れ道は、Optimizerによる条件の押し下げ、definer/invokerの区別、EXPLAINと統計、DMLの4つ | §8の規則として決定 |
| クライアント接続 | 2026年11月のPublic Betaで、Spectrum → Workerの `connect()` → Durable Object → Containerの構成で双方向gRPCを通せる。ただしPro以上のゾーンが必要で、認証はContainer側で行う | CloudflareはHTTPのArrow IPCを標準、Flight SQLは任意の拡張（§5） |
| R2 Data Catalogの認可 | 権限はアカウント／バケット単位の「管理者の読み書き」と「管理者の読み取り専用」の2段階だけ。払い出される資格情報も親トークンの権限を引き継ぐ | トークンは内部だけで保持する。外部ツール向けの資格情報の払い出しは初版では行わない（§5） |

## レビューで指摘された事実（2026-11-28、要確認）

外部のレビューで、次の点が指摘された。2回目のレビューで、レビュー側が公式資料（一次資料）と照合したと報告している。ShirokumaLHの側では、公式資料の再確認も実測もまだしていない。設計はどちらの結果でも成り立つように書き、右端の列の計画で確かめる。

| 点 | 公式資料の内容（レビューの報告） | ShirokumaLHの構成で実測・確認すること（計画） |
|---|---|---|
| R2 Data Catalogの名称 | 現在の名称はBasin Catalog。テーブルの自動メンテナンス（コンパクション、スナップショットの期限切れ）は無効にでき、期限切れの処理は参照されなくなったデータファイルも消す | `registerTable` への対応、削除ファイルを含むCLONE、設定変更時にキュー済みの処理の扱い（06a） |
| Containersのサイズの指定 | Durable Objectからの起動時にインスタンスタイプを指定でき、サイズごとに別のクラスは必須ではない。スナップショットが保存するのはファイルシステムだけで、メモリと稼働中のプロセスは含まない | 採るサイズの指定方法、スナップショットからの最初の結果までの時間（06b） |
| `wrangler dev` のContainers | `max_instances` はローカルでは効かず、Linuxのcapabilityも本番と違う | ローカルで再現できる範囲の表の更新（01、06b） |
| Durable Objectsの並行性 | 単一スレッドでも、外部I/Oを `await` している間に別の要求が進む。「文ごとに直列に実行される」とは言えない | 照合と実行開始の間の排他の設計とテスト（07） |
| WorkersのCPU時間 | Paidプランは既定30秒で、設定により最大5分 | ログインとトークン発行のCPU時間（08） |
| Workers AIの料金 | Neuron単位で、モデルごとに換算が違う。トークン数では金額の上限にならない | 金額での上限と予約の実装（段階2の2-21） |
| iceberg-rust | v0.11.0でVariantに対応した一方、標準の `IcebergTableProvider` の `insert_into` はappendだけで、スキャンと書き込みのたびに最新のメタデータを取り直す | 固定した版でのSQL・DML・Variantの一連の実行、スナップショットを固定するプロバイダ（03、04、05） |
| Better AuthのDPoP | `requireMcpAuth` は既定で認証DB、`createMcpProtectedRequestHandler` は既定でメモリに使用済みの記録を置く | 採用する補助関数とMCPクライアントの組み合わせ（08） |
| Iceberg RESTのコミットの条件 | 1.12.0の `TableRequirement` には、refのスナップショットID、current schema ID、last assigned field IDなどがある。任意のテーブルのプロパティの旧値や、メタデータ全体の版を比べる汎用の条件はない（そのため、プロパティを更新するだけでは元の要求を封じられない） | 仕様書 §3.6の決着の手順（05） |
| Iceberg RESTの冪等キー | `/v1/config` の `idempotency-key-lifetime` で対応を広告する（なければ未対応）。キーはUUIDv7で、有効期間がある。仕様上は成功と、確定的かつ終端の4xxを再生の対象にし、5xxは保存しない。成功の再送の応答は、元のコミットより新しい状態を含み得る。Lakekeeper v0.15.1は既定で有効（広告値30分）だが、保存するのは成功だけで、競合した再送に `409 RequestInProgress` を返す経路がある。R2 Data Catalogの広告の有無は確認できていない | Lakekeeper（v0.15.1に実装と統合テストがあるとの報告）とR2 Data Catalogでの広告値、iceberg-rustからのキーの受け渡し、応答喪失・再起動・期限切れを通した復旧（03、05、06a）。**計画03の結果**: Lakekeeper v0.15.1は `PT30M` を広告。同じキーの再送は `200`、同じキーで本文の違う要求も `200` で元の結果を返し、後の本文は適用しない。iceberg-rust 0.11には要求ごとにキーを渡す手段がなく、自前のRESTで送る（docs/measurements/03-native-engine.md） |
| DOの配置 | 配置のヒントはベストエフォート | 計画07の近い配置と遠い配置での測定（07） |
| OIDCの識別子 | 安定した識別子は `(iss, sub)` の組。pairwise subjectでは、アプリごとに `sub` が違う | 登録待ちからユーザーを作る流れ（段階1の1A-01） |
| FastMCP（TypeScript版） | Workers向けの `EdgeFastMCP` の組み込みの認証は、上流のREADMEでは将来の対応 | 確認済み（計画08、2026-12-01）: FastMCP 4.30.2 のREADMEでも組み込みの認証は将来の対応で、Honoのミドルウェアで入口を守るだけ。`@better-auth/mcp` 1.7.29 は公式SDK v2の `createMcpHandler` と組み合わせる前提で、`requireMcpAuth` の検証済みの情報を `authInfo` としてツールに渡せる。公式MCP TypeScript SDK v2に切り替えた（docs/measurements/08-auth-mcp-local.md） |

## 段階0で実測する項目

| 項目 | 測ること | 合格の目安 |
|---|---|---|
| Containers（`standard-4`） | Rustのイメージサイズ、コールド起動とスナップショットからの起動時間、R2 Data Catalog経由でのTPC-H SF10のスキャンと `INSERT`、メモリとディスクの消費 | SF10が完走する。待機プールからの応答開始が1秒以内。イメージがディスクの1割以下 |
| core.wasmの境界と権限の一貫性 | 権限グラフをキャッシュした状態での1回の判定時間、文ごとのバージョン照合の遅延。`REVOKE` の直後に始めた文が拒否されるか | 段階0の計画の「計画07の測定方法」の上限を満たす（推奨の配置で、加わる時間のp95が経路(1)は10ミリ秒以下、経路(2)は単独で20ミリ秒以下・並行8本で50ミリ秒以下という性能の目標。経路(2)は段階0の判定で10ミリ秒から改めた）。`REVOKE` 直後の文が必ず拒否される |
| Better Auth＋公式MCP TypeScript SDK v2 on Workers/D1（計画08で FastMCP から切り替えた。§5） | 実際のMCPクライアントからのOAuth 2.1接続（Bearer＋PKCEだけに対応したクライアントと、DPoP対応クライアントの両方）、audienceが合わないトークンの拒否、同時リフレッシュでのトークンのローテーション、DPoP対応クライアントでのリプレイ拒否。MCP SDKとBetter Authの認証連携が噛み合うか | すべて通る。D1で競合が出る場合はDurable ObjectsのSQLiteに移して再測定する |
| Snowflake方言のSQL面 | `docs/spec/snowflake-compat.md` のコマンド一覧のうち段階1Bまでの文が、手書きパーサ（管理系）と `SnowflakeDialect`（クエリ・DML・本体の式）でパースできるか。制御プレーンとウェアハウスへの振り分け | 段階1までの文がパースでき（できない文は回避策を記録）、ネイティブ版で `CREATE WAREHOUSE` からロール・GRANT・`SELECT` までの一連の文が通る |
| ポリシー強制の契約テスト | ビュー・CTE・サブクエリ・DML経由の迂回、Copy-on-Writeで見えない行が保たれること、書き込み後の検査、マスク列への `WHERE`／`GROUP BY`、ゼロ除算やキャストエラーによる推測が、Optimizer通過後のプランでも遮断されるか | 迂回を狙ったクエリ群がすべて拒否またはマスクされる。押し下げられた条件が生のマスク列を参照しない |

CloudflareでのFlight SQLは段階0では試さず、段階3（公開準備）の後に任意の拡張として扱う。変換ツール（dbt-coreのDataFusion対応状況、SQLMesh、自前の軽量な変換層）は、段階0の結果を見て別のADRで決める。

## 次の段階（概要）

| 段階 | 範囲 |
|---|---|
| 0 土台 | リポジトリ、ゼロ依存の境界をCIで検査、上記の論点の検証、両ターゲットでの最小クエリ。§9のオブジェクトモデル・権限・パラメータをコアに全体定義し、SQL文の振り分けを検証する |
| 1A 縦の一本 | 認証、ウェアハウスのauto-suspend/resume、基本のDDL・DCL、セッションとパラメータ、`SELECT`・DML、ポリシー、最小の監査（クエリ履歴・ログイン履歴・付与の履歴）、SQLを発行するクライアントとしてのワークベンチ。Cloudflareとネイティブの両方で通す |
| 1B Snowflakeの体験 | Time Travel・CLONE・UNDROP・`SWAP WITH`、ステージ・File Format・`PUT`／`GET`・`COPY INTO`、`MERGE`、シーケンス、SQL UDF、`RESULT_SCAN`、クエリプロファイル、`GET_DDL` |
| 2 運用と自動化 | Stream・Task、Resource Monitor、タグとタグベースのマスキング、ACCESS_HISTORY、Snowpipe相当、結果キャッシュ、WAP、MCPからの同じ操作 |
| 3 公開準備 | Deployボタン、ドキュメント、ライセンス、バックアップと復元の手順の文書化（手順そのものは段階1Aで作り、1Aの出口で一度通す）、汎用のSQL・BIツールからの接続（ネイティブ版のFlight SQL、軽量なADBCドライバ） |

段階1〜2のクライアントは、Web UI、専用CLI、MCP、HTTPSのArrow IPC APIに限る。DBeaverなどの汎用SQL・BIツールからの接続は段階3以降とする。
