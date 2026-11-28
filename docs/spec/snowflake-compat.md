# Snowflake互換仕様

| 項目 | 内容 |
|---|---|
| 状態 | 草案（段階0 計画02） |
| 根拠 | ADR-0001 §3（コア）、§8（エンジン内のポリシー強制）、§9（Snowflake互換の範囲） |
| 更新の規則 | 新しい管理機能は、実装より先にこの文書のコマンド一覧に追加する。Snowflakeと違う振る舞いは「Snowflakeとの差異」に必ず書く |

この文書は、ShirokumaLHが取り入れるSnowflakeの概念（オブジェクト、権限、セッション、パラメータ、SQLコマンド）の正本である。コア（`crates/core`）の型と判定、`crates/sql` のパースと振り分け、契約テストは、この文書に従う。

## 1. 原則

1. **管理はSQL文で完結する**。ウェアハウス・ロール・GRANT・データベースなどの管理操作は、すべてSQL文で行える。Web UI（ワークベンチ）・MCP・CLIはSQL文を発行するクライアントで、独自の管理APIを持たない。
2. **モデルと権限は段階0で全体を定義する**。この文書のオブジェクトの種類・権限・パラメータは、実行の段階にかかわらず、段階0でコアの型と判定に入れる。実行していない機能の文は、パースしたうえで `FEATURE_NOT_SUPPORTED` を返す。
3. **振り分け**: 文は制御プレーン（Account DO＋コア）かウェアハウスのどちらかで処理する（§9）。制御プレーンの文はウェアハウスを起こさない。
4. **方言は完全互換を目指さない**。管理系のコマンドを優先し、クエリの関数は頻出のものから加える。
5. **存在を漏らさない**。権限のないオブジェクトについては、存在しない場合と同じエラーを返す（§10.3）。
6. **ワークベンチはウェアハウスを起こさずに閲覧できる**。オブジェクトブラウザ・権限の表示など、ワークベンチの閲覧操作は `SHOW`／`DESCRIBE` だけで実現し、`INFORMATION_SCHEMA` を使わない（`INFORMATION_SCHEMA` への問い合わせはウェアハウスを起こすため。§9.12）。

## 2. 用語

| 用語 | 意味 |
|---|---|
| アカウント | 1回のデプロイ。ShirokumaLHはシングルテナントなので、デプロイ内にアカウントは常に1つ |
| 制御プレーン | エッジとAccount DO（ネイティブ版はエッジとSQLite／PostgreSQL）。コアでメタデータと権限を扱う |
| ウェアハウス | クエリとDMLを実行する計算資源。CloudflareではContainer、ネイティブ版ではプロセスまたはコンテナ |
| 主ロール | セッションの現在のロール（`USE ROLE`）。オブジェクトの作成と所有権は主ロールに付く |
| セカンダリロール | `USE SECONDARY ROLES` で有効にした追加のロール |
| 有効なロールの集合 | 主ロールとセカンダリロール、それらが継承するすべてのロール |
| 論理名 | 利用者が見る名前（`DB.SCHEMA.ORDERS`） |
| 物理名 | Icebergカタログとオブジェクトストレージ上の名前。オブジェクトIDから作り、変わらない（§3.3） |

## 3. オブジェクトモデル

### 3.1 階層

```text
アカウント
├── ユーザー
├── ロール
├── ウェアハウス
├── Resource Monitor（段階2）
└── データベース
    └── スキーマ
        ├── テーブル
        ├── ビュー（Secure Viewを含む）
        ├── ステージ
        ├── File Format
        ├── シーケンス
        ├── 関数（スカラーのSQL UDF）
        ├── マスキングポリシー
        ├── 行アクセスポリシー
        ├── タグ（段階2）
        ├── ストリーム（段階2）
        └── タスク（段階2）
```

### 3.2 オブジェクトごとの正本

| オブジェクト | 正本 | 備考 |
|---|---|---|
| ユーザー、ロール、GRANT、所有権、パラメータ | 制御プレーン | ログインと資格情報はBetter Authが持ち、ユーザーとの対応だけを制御プレーンが持つ |
| ウェアハウス | 制御プレーン | 状態機械はコア。実体はComputeLauncherのポート |
| データベース、スキーマ | 制御プレーン | 論理名・所有権・パラメータ・DROPの状態を持つ。Icebergのnamespaceはデータベースごとに1つ作るだけで、スキーマはIceberg側に現れない（§3.3） |
| テーブル | 制御プレーン（論理名と物理名の対応、所有権、ポリシーの割り当て、DROPの状態、列の論理型）＋Icebergカタログ（物理的なスキーマ、スナップショット、データファイル） | 列の論理型（`TIMESTAMP_TZ` と `TIMESTAMP_LTZ` の区別、宣言時の型名など）は、Icebergのfield IDをキーにして制御プレーンが持つ |
| ビュー | 制御プレーン | 定義のSQL、definerのロール、Secureの有無。IcebergのViewは使わない（definer/invokerとSecureの意味を表せないため）。そのため、Icebergカタログを直接読む外部のエンジンからはビューが見えない |
| ステージ、File Format、シーケンス、関数、ポリシー、タグ | 制御プレーン | 内部ステージの実体はオブジェクトストレージのプレフィックス |
| クエリ履歴、監査ログ | Icebergテーブル | `SHIROKUMA.ACCOUNT_USAGE`（§8.4） |

### 3.3 論理名と物理名

- **Icebergカタログ上の名前は、不変のオブジェクトIDから作る**。namespaceは `d_<データベースID>`、テーブルは `t_<テーブルID>`。論理名との対応は制御プレーンだけが持つ。
- これにより、`DROP`・`UNDROP`・`RENAME`・`SWAP WITH`・スキーマ間の移動は、制御プレーンの1つのトランザクションで完結し、Icebergカタログを触らない。`DROP` の直後に同じ論理名で `CREATE` しても、物理名は衝突しない。
- テーブルを作るDDLとCLONEは、Iceberg側のテーブルを先に作り、制御プレーンの更新で公開する。途中で失敗したIcebergのテーブルは、制御プレーンから参照されない孤児として、回収処理（§7.4）が消す。データベース・スキーマのCLONEのように複数のテーブルにまたがる文も、全テーブルを作り終えてから1回の更新で公開する。
- 外部のツールにIcebergのテーブルを論理名で見せる場合は、エッジのIceberg RESTファサード（ADR-0001 §5）が論理名と物理名を変換し、GRANTで絞り込む。

### 3.4 識別子と名前の解決

- 引用符なしの識別子は大文字に正規化する。引用符付きの識別子は大文字・小文字を区別し、そのまま保持する（Snowflakeと同じ）。正規化は論理名だけにかかわり、物理名には影響しない。
- 修飾名は `database.schema.object`。省略した部分はセッションの現在のデータベース・スキーマで補う。補えない場合は `NO_CURRENT_DATABASE`／`NO_CURRENT_SCHEMA` のエラー。
- ステージは `@name`、`@schema.name`、`@db.schema.name` で参照する。

### 3.5 オブジェクトのID

すべてのオブジェクトは、名前とは別に不変のIDを持つ。改名・`SWAP WITH`・`UNDROP` はIDを変えず、`CLONE` は新しいIDを作る。GRANTとポリシーの割り当てはIDに付く。IDとタイムスタンプはコアの外で生成して渡す（ADR-0001 §3）。

## 4. ロールと権限

### 4.1 システムロール

デプロイ時に作られ、削除できない。

```text
ACCOUNTADMIN
├── SECURITYADMIN
│   └── USERADMIN
└── SYSADMIN
（すべてのロールは PUBLIC を継承する）
```

| ロール | 役割 |
|---|---|
| ACCOUNTADMIN | 最上位。アカウントのパラメータ、監査ログ（`SHIROKUMA.ACCOUNT_USAGE`）の既定の閲覧者 |
| SECURITYADMIN | `MANAGE GRANTS` を持ち、任意のオブジェクトの権限を付与・取り消しできる |
| USERADMIN | `CREATE USER` と `CREATE ROLE` を持つ |
| SYSADMIN | `CREATE WAREHOUSE` と `CREATE DATABASE` を持つ。利用者が作るロールは、SYSADMINの下に付けることを推奨する |
| PUBLIC | すべてのユーザーとロールに自動で付与される |

- デプロイ直後の最初のユーザーにACCOUNTADMINを付与する。ACCOUNTADMINを持つユーザーが0人になる操作（最後の1人からの `REVOKE`、`DROP USER`）はエラーにする。
- **ACCOUNTADMINは暗黙の全権限を持たない**（Snowflakeと同じ）。自分の階層の外にあるロール（SYSADMINの下に付けられていないロールなど）が所有するオブジェクトは、そのままでは読めない。読むには、`MANAGE GRANTS`（SECURITYADMIN経由）で自分の階層のロールに権限を付与するか、そのロールを自分に付与する。この操作は監査ログに残る。
- SYSADMINの下に付いていないロールがあることは、`SHOW ROLES` の結果と、ワークベンチの警告で示す。

### 4.2 権限の一覧

| 対象 | 権限 |
|---|---|
| アカウント | `CREATE USER`、`CREATE ROLE`、`CREATE WAREHOUSE`、`CREATE DATABASE`、`MANAGE GRANTS`、`APPLY MASKING POLICY`、`APPLY ROW ACCESS POLICY`、`APPLY TAG`（段階2）、`EXECUTE TASK`（段階2）、`MONITOR EXECUTION`、`MONITOR USAGE` |
| ユーザー | `OWNERSHIP`、`MONITOR` |
| ロール | `OWNERSHIP`、`USAGE`（ロールの付与そのもの） |
| ウェアハウス | `OWNERSHIP`、`USAGE`（クエリに使う）、`OPERATE`（起動・停止・クエリの中断）、`MODIFY`（サイズなどの変更）、`MONITOR`（実行中のクエリの閲覧） |
| データベース | `OWNERSHIP`、`USAGE`、`CREATE SCHEMA`、`MODIFY`、`MONITOR` |
| スキーマ | `OWNERSHIP`、`USAGE`、`MODIFY`、`MONITOR`、`CREATE TABLE`、`CREATE VIEW`、`CREATE STAGE`、`CREATE FILE FORMAT`、`CREATE SEQUENCE`、`CREATE FUNCTION`、`CREATE MASKING POLICY`、`CREATE ROW ACCESS POLICY`、`CREATE TAG`、`CREATE STREAM`、`CREATE TASK` |
| テーブル | `OWNERSHIP`、`SELECT`、`INSERT`、`UPDATE`、`DELETE`、`TRUNCATE`、`REFERENCES` |
| ビュー | `OWNERSHIP`、`SELECT`、`REFERENCES` |
| 内部ステージ | `OWNERSHIP`、`READ`、`WRITE`（`WRITE` には `READ` が先に必要） |
| 外部ステージ | `OWNERSHIP`、`USAGE` |
| File Format、シーケンス、関数 | `OWNERSHIP`、`USAGE` |
| マスキングポリシー、行アクセスポリシー | `OWNERSHIP`、`APPLY` |
| タグ（段階2） | `OWNERSHIP`、`APPLY` |
| ストリーム（段階2） | `OWNERSHIP`、`SELECT` |
| タスク（段階2） | `OWNERSHIP`、`OPERATE`、`MONITOR` |
| Resource Monitor（段階2） | `OWNERSHIP`、`MONITOR`、`MODIFY` |

`ALL [PRIVILEGES]` は、その対象の `OWNERSHIP` 以外のすべての権限を表す。

### 4.3 判定の規則

1. **アクセスの前提**: スキーマ内のオブジェクトを使うには、データベースとスキーマの `USAGE` が必要。
2. **継承**: ロールは付与されたロールの権限をすべて継承する。ロールの付与で循環を作る操作はエラーにする。
3. **所有権**: オブジェクトは1つのロールが所有する。所有ロールとそれを継承するロールは、そのオブジェクトのすべての権限を持ち、権限を付与できる。
4. **権限の付与**: 付与できるのは、所有ロール、`WITH GRANT OPTION` 付きで権限を持つロール、`MANAGE GRANTS` を持つロール。
5. **管理アクセススキーマ**（`WITH MANAGED ACCESS`）: スキーマ内のオブジェクトの権限を付与できるのは、スキーマの所有ロールと `MANAGE GRANTS` を持つロールだけになる。オブジェクトの所有者であっても付与できない。
6. **取り消し**:
   - 各付与は付与者（ロール）を記録する。
   - オブジェクトの所有ロールと `MANAGE GRANTS` を持つロールは、付与者にかかわらず、そのオブジェクトのすべての付与を取り消せる。所有権の移転後は、新しい所有ロールが旧所有者の付与も取り消せる。
   - それ以外のロールは、自分が付与者である付与だけを取り消せる。
   - 取り消す権限が `WITH GRANT OPTION` で再付与されている場合、`RESTRICT`（既定）はエラー、`CASCADE` は再付与分も取り消す。
7. **所有権の移転**: `GRANT OWNERSHIP ... TO ROLE r` に、既存の付与を残す `COPY CURRENT GRANTS` か、取り消す `REVOKE CURRENT GRANTS` を指定する。どちらも指定せず、既存の付与があればエラー。
8. **将来の付与**（FUTURE GRANTS）: `GRANT ... ON FUTURE <種類> IN DATABASE|SCHEMA` で、以後に作られるオブジェクトに自動で付与する。同じ種類にスキーマとデータベースの両方の指定がある場合は、スキーマの指定だけを適用する。既存のオブジェクトには及ばない（`ON ALL` を使う）。CLONEで作られたオブジェクトにも、作られた先の将来の付与を適用する（§7.2）。
9. **セカンダリロール**:
   - オブジェクトの作成（`CREATE`、`CREATE ... CLONE`、`CREATE ... AS SELECT`）は主ロールだけで判定し、所有者は主ロールになる。
   - それ以外のすべての文（クエリ、DML、`SHOW`、`ALTER`、`DROP`、`UNDROP`、`GRANT`、`REVOKE`、`USE`）は、有効なロールの集合で判定する。
   - `GRANT` の付与者として記録するのは、その付与を許可する根拠になったロールとする。主ロールが根拠になれば主ロール、ならなければ根拠になるセカンダリロールのうち名前順で最初のもの（判定を決定的にするため）。
10. **ロールの削除**: `DROP ROLE r` を実行すると、`r` が所有していたオブジェクト（削除済みのものを含む）の所有権は、実行したセッションの主ロールに移る（Snowflakeと同じ）。`r` が付与者だった付与は残し、付与者を実行者の主ロールに付け替える。`r` を含むロールの付与は消える。
11. **ビュー**: ビューが参照するオブジェクトへのアクセスは、ビューの所有ロールの権限で判定する（definer）。行アクセス・マスキングのポリシーは、常に実行者のセッションで評価する（invoker。ADR-0001 §8）。
12. **ポリシーの評価**: ポリシー本体の式は、実行者のセッションの文脈で評価する。本体が別のテーブルを参照する場合（マッピングテーブルなど）、そのテーブルへのアクセスはポリシーの所有ロールで判定する。参照先のテーブルにもポリシーがあれば適用し、そのポリシーの中の `CURRENT_ROLE()`・`IS_ROLE_IN_SESSION()` も**元の実行者**のセッションで評価する（入れ子になっても実行者は変わらない）。
13. **判定に使う版**: 文の開始時点のカタログの版で判定し、その文の間は変えない（ADR-0001 §3の一貫性モデル）。

### 4.4 データベースロール

Snowflakeのデータベースロール（`CREATE DATABASE ROLE`）は段階2で検討する。段階0〜1では、アカウントのロールだけを持つ。

## 5. セッションとパラメータ

### 5.1 セッションの文脈

| 項目 | 設定する文 | 初期値 |
|---|---|---|
| 主ロール | `USE ROLE` | ユーザーの `DEFAULT_ROLE`。なければ `PUBLIC` |
| セカンダリロール | `USE SECONDARY ROLES ALL｜NONE｜r1, r2` | ユーザーの `DEFAULT_SECONDARY_ROLES`（既定は `ALL`） |
| ウェアハウス | `USE WAREHOUSE` | ユーザーの `DEFAULT_WAREHOUSE` |
| データベース・スキーマ | `USE DATABASE`、`USE SCHEMA` | ユーザーの `DEFAULT_NAMESPACE` |

付与されていないロールや、`USAGE` のないウェアハウス・データベースを `USE` するとエラー。既定値が使えない場合は、ログインは成功させ、その項目を空にする。

コンテキスト関数: `CURRENT_ACCOUNT()`、`CURRENT_USER()`、`CURRENT_ROLE()`、`CURRENT_SECONDARY_ROLES()`、`CURRENT_AVAILABLE_ROLES()`、`IS_ROLE_IN_SESSION(name)`、`INVOKER_ROLE()`、`CURRENT_WAREHOUSE()`、`CURRENT_DATABASE()`、`CURRENT_SCHEMA()`、`CURRENT_SESSION()`、`CURRENT_STATEMENT()`、`LAST_QUERY_ID([n])`、`CURRENT_TIMESTAMP()`、`CURRENT_DATE()`。値は文の開始時に確定し、エンジンに渡す。

### 5.2 パラメータの優先順位

- セッションのパラメータ: セッション（`ALTER SESSION`）> ユーザー（`ALTER USER`）> アカウント（`ALTER ACCOUNT`）> 既定値。
- オブジェクトのパラメータ: テーブル > スキーマ > データベース > アカウント > 既定値。
- ウェアハウスのパラメータ（`STATEMENT_TIMEOUT_IN_SECONDS` など）とセッションの値の両方がある場合は、小さい方を使う。

### 5.3 パラメータの一覧

| パラメータ | 種類 | 既定値 | 段階 | 内容 |
|---|---|---|---|---|
| `TIMEZONE` | セッション | `UTC` | 1A | `TIMESTAMP_LTZ` の表示と、日時の関数で使う |
| `STATEMENT_TIMEOUT_IN_SECONDS` | セッション、ウェアハウス | 172800 | 1A | 実行時間の上限。超えたら中断する |
| `STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` | セッション、ウェアハウス | 0（無制限） | 1A | キューで待つ時間の上限 |
| `QUERY_TAG` | セッション | 空 | 1A | クエリ履歴に記録する任意の文字列 |
| `QUOTED_IDENTIFIERS_IGNORE_CASE` | セッション | `FALSE` | 1A | `TRUE` なら引用符付きの識別子も大文字に正規化する |
| `DATE_INPUT_FORMAT`、`DATE_OUTPUT_FORMAT` | セッション | `AUTO`、`YYYY-MM-DD` | 1A | |
| `TIMESTAMP_INPUT_FORMAT`、`TIMESTAMP_OUTPUT_FORMAT` | セッション | `AUTO`、`YYYY-MM-DD HH24:MI:SS.FF3 TZHTZM` | 1A | |
| `BINARY_INPUT_FORMAT`、`BINARY_OUTPUT_FORMAT` | セッション | `HEX` | 1A | |
| `ROWS_PER_RESULTSET` | セッション | 0（無制限） | 1A | 結果の行数の上限 |
| `USE_CACHED_RESULT` | セッション | `TRUE` | 2 | 結果キャッシュを使うか |
| `DATA_RETENTION_TIME_IN_DAYS` | オブジェクト（アカウント、データベース、スキーマ、テーブル） | 1 | 1B | Time Travelの保持日数。0〜90 |
| `MAX_DATA_EXTENSION_TIME_IN_DAYS` | オブジェクト | 14 | 2 | ストリームのために保持を延ばす上限 |
| `DEFAULT_DDL_COLLATION` | オブジェクト | ― | 範囲外 | 照合順序は持たない |

ユーザーの属性（パラメータではない）: `LOGIN_NAME`、`DISPLAY_NAME`、`EMAIL`、`DEFAULT_ROLE`、`DEFAULT_SECONDARY_ROLES`、`DEFAULT_WAREHOUSE`、`DEFAULT_NAMESPACE`、`DISABLED`、`COMMENT`。

## 6. 仮想ウェアハウス

### 6.1 属性

| 属性 | 既定値 | 内容 |
|---|---|---|
| `WAREHOUSE_SIZE` | `XSMALL` | §6.2 |
| `AUTO_SUSPEND` | 60（秒） | 最後のクエリの終了からこの秒数で停止する。`NULL` または0で自動停止しない。最小60。**差異**: Snowflakeの既定は600。scale-to-zeroを優先し、起動の遅さは待機プールとスナップショットで補う |
| `AUTO_RESUME` | `TRUE` | 停止中にクエリが来たら起動する |
| `INITIALLY_SUSPENDED` | `FALSE` | 作成時に起動しない |
| `MAX_CONCURRENCY_LEVEL` | 8 | 同時に実行するクエリ数。超えた分はキューで待つ |
| `STATEMENT_TIMEOUT_IN_SECONDS`、`STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` | §5.3 | |
| `RESOURCE_MONITOR` | なし | 段階2 |
| `COMMENT` | 空 | |

### 6.2 サイズ

Cloudflareのインスタンスタイプへの対応は計画06の測定で確定する。

| サイズ | Cloudflare（案） | ネイティブ版 |
|---|---|---|
| `XSMALL` | `standard-2`（1 vCPU／6 GiB） | 設定でCPUとメモリの上限を決める |
| `SMALL` | `standard-3`（2 vCPU／8 GiB） | 同上 |
| `MEDIUM` | `standard-4`（4 vCPU／12 GiB） | 同上 |
| `LARGE` 以上 | 作成時にエラー（`WAREHOUSE_SIZE_NOT_AVAILABLE`） | 同上 |

Cloudflare Containersでは、インスタンスタイプはContainerクラスの定義に固定される。そのため**サイズごとに別のContainerクラス**（`WarehouseXSmall`・`WarehouseSmall`・`WarehouseMedium`）を定義し、ウェアハウスのDurable Objectが現在のサイズのクラスへ振り分ける。サイズの変更は、新しいクラスのインスタンスを起動して新しいクエリをそちらへ送り、古いインスタンスは実行中のクエリが終わったら止める。

### 6.3 状態

| 状態（`SHOW WAREHOUSES` の `state`） | 遷移 |
|---|---|
| `SUSPENDED` | `RESUME` または自動起動で `RESUMING` へ |
| `RESUMING` | 準備ができたら `STARTED` へ。待機プールがあれば待機プールから割り当てる |
| `STARTED` | `SUSPEND`、自動停止、`DROP` で `SUSPENDING` へ。サイズ変更で `RESIZING` へ |
| `SUSPENDING` | 実行中のクエリの終了を待ち、`SUSPENDED` へ |
| `RESIZING` | 新しいサイズのインスタンスが準備できたら `STARTED` へ。実行中のクエリは元のサイズで最後まで実行し、新しいクエリから新しいサイズを使う |

- 自動起動の対象はクエリとDMLだけ。制御プレーンの文（§9）では起動しない。
- `ALTER WAREHOUSE ... ABORT ALL QUERIES` は実行中とキューのクエリをすべて中断する。
- 停止したウェアハウスにクエリが来て、`AUTO_RESUME = FALSE` の場合は `WAREHOUSE_SUSPENDED` のエラー。

## 7. Time Travel・CLONE・DROPとUNDROP

### 7.1 Time Travel

- 構文: `AT(TIMESTAMP => t)`、`AT(OFFSET => -秒)`、`AT(STATEMENT => 'query_id')`、`BEFORE(STATEMENT => 'query_id')`。テーブル名の直後に書く。
- Icebergのスナップショットを選んで読む。`TIMESTAMP` と `OFFSET` は、その時刻以前で最新のスナップショット。`STATEMENT` は、そのクエリがコミットしたスナップショット（`AT` はコミット後、`BEFORE` はコミット直前）。クエリIDとスナップショットIDの対応は、コミット時に制御プレーンへ記録する。
- 保持期間（`DATA_RETENTION_TIME_IN_DAYS`）より古い時点を指定すると `TIME_TRAVEL_DATA_NOT_AVAILABLE`。
- Time Travelで読む場合も、ポリシーは現在の定義で評価する（過去の時点のポリシーではない）。

### 7.2 CLONE

- 構文: `CREATE DATABASE|SCHEMA|TABLE name CLONE source [AT(...)|BEFORE(...)] [COPY GRANTS]`。
- テーブルのCLONEは、元のテーブルの指定時点のメタデータから、データファイルを共有する新しいIcebergテーブル（新しい物理名）を作る。データファイルはコピーしない。作り方は計画06で次の順に確かめ、使えるものを採る。
  1. Iceberg RESTの `registerTable`（複製したメタデータファイルを登録する）
  2. 空のテーブルを作り、元のスナップショットのデータファイルを追加するコミット（どのカタログでも使える）
- データベース・スキーマのCLONEは、中のオブジェクトをすべてCLONEする。ビュー・ステージ・File Format・シーケンス・関数・ポリシーは定義を複製する。全体を作り終えてから1回で公開する（§3.3）。
- 権限:
  - CLONEで作ったオブジェクトそのものの所有者は、実行した主ロール。
  - データベース・スキーマのCLONEでは、中の子オブジェクトが元の子オブジェクトへの付与を引き継ぐ。
  - CLONE元そのものへの付与は引き継がない。ただしテーブル単体のCLONEで `COPY GRANTS` を指定した場合は引き継ぐ。
  - CLONE元のFUTURE GRANTSは引き継がない。作られた先（スキーマ・データベース）のFUTURE GRANTSは、新しいオブジェクトに適用する（§4.3の8）。
- ポリシーの割り当て: テーブルのCLONEは、元と同じポリシーの割り当てを引き継ぐ。データベース・スキーマのCLONEで、ポリシーも一緒に複製された場合は、複製後のポリシーを指すように付け替える。

### 7.3 DROPとUNDROP

- `DROP` したデータベース・スキーマ・テーブルは「削除済み」の状態になり、保持期間のあいだ残る。論理名はすぐに使えるようになる（物理名はIDなので衝突しない。§3.3）。
- `UNDROP` は、同じ論理名で最後に削除されたものを戻す。同じ論理名のオブジェクトがあればエラー（`OBJECT_ALREADY_EXISTS`）。
- 保持期間を過ぎたら完全に消す。SnowflakeのFail-safe（保持期間後の7日間）は持たない。
- `SHOW ... HISTORY` で削除済みのものも表示する（`dropped_on` 列）。
- ビュー・ステージ・File Formatなどは `UNDROP` の対象外（`DROP` で即時に消える）。
- `TRUNCATE TABLE` は空のスナップショットをコミットする。Time Travelで以前の内容を読める。

### 7.4 スナップショットの期限切れとファイルの回収

CLONEでデータファイルを複数のテーブルが共有するため、ファイルの削除はShirokumaLHが一元的に行う。

- **カタログやエンジンの自動メンテナンスによるファイル削除は使わない**。R2 Data Catalogのスナップショット自動期限切れ・孤児ファイルの削除が有効だと、CLONE先が参照しているファイルを消すおそれがある。計画06で、これらを無効にできること（または、ファイルを消さずにメタデータだけを期限切れにできること）を確かめる。無効にできない場合は、CLONEをファイルのコピーで実装する案に切り替える。
- スナップショットの期限切れはメタデータだけを更新し、データファイルは消さない。保持期間を過ぎたスナップショットを消す。ストリーム（段階2）が参照中のスナップショットは `MAX_DATA_EXTENSION_TIME_IN_DAYS` まで残す。
- データファイルの削除は回収処理が行う。全テーブル（削除済みで保持期間内のものを含む）のすべての有効なスナップショットから参照されていないファイルだけを消す。
- 制御プレーンから参照されないIcebergのテーブル（失敗したDDLの残り、保持期間を過ぎたテーブル）も、回収処理が消す。
- コンパクション（段階2）は新しいファイルを書いてコミットするだけにし、古いファイルの削除は回収処理に任せる。

## 8. ガバナンス

### 8.1 マスキングポリシー

```sql
CREATE MASKING POLICY email_mask AS (val STRING) RETURNS STRING ->
  CASE WHEN IS_ROLE_IN_SESSION('PII_READER') THEN val ELSE '***' END;

ALTER TABLE customers MODIFY COLUMN email SET MASKING POLICY email_mask;
```

- 引数の1つ目がマスク対象の列で、戻り値の型は同じ型。2つ目以降の引数で、同じ行の他の列を条件に使える（条件付きマスキング。`USING (col1, col2)` で指定）。
- 1つの列に割り当てられるマスキングポリシーは1つ。
- マスク列への `WHERE`・`GROUP BY`・`JOIN` は、マスク後の値に対して評価する（ADR-0001 §8）。
- 割り当てと解除には、ポリシーの `APPLY`（またはアカウントの `APPLY MASKING POLICY`）と、テーブルの `OWNERSHIP` が必要。

### 8.2 行アクセスポリシー

```sql
CREATE ROW ACCESS POLICY region_policy AS (region STRING) RETURNS BOOLEAN ->
  IS_ROLE_IN_SESSION('OWNER_ROLE')
  OR EXISTS (SELECT 1 FROM security.region_map m
             WHERE m.role_name = CURRENT_ROLE() AND m.region = region);

ALTER TABLE sales ADD ROW ACCESS POLICY region_policy ON (region);
```

- 1つのテーブル・ビューに割り当てられる行アクセスポリシーは1つ。
- 評価位置と、書き込み後の検査はADR-0001 §8に従う。
- ポリシー本体が別のポリシー付きテーブルを参照する場合の評価は §4.3の12。ポリシーの循環参照は割り当て時にエラーにする。

### 8.3 Secure View

- `CREATE SECURE VIEW`。定義のSQLは所有ロールにだけ見せる（`SHOW VIEWS` の `text` 列、`GET_DDL`、`INFORMATION_SCHEMA.VIEWS`）。
- 利用者の条件はSecure Viewの内側へ押し下げない。押し下げてよいのは、ADR-0001 §8のleakproofな組み込み比較だけ。
- 通常のビューでも、行アクセス・マスキングのポリシーは迂回できない。Secure Viewは、それに加えて定義を隠し、ビュー自身の条件の推測を防ぐ。

### 8.4 監査とアカウントの利用状況

`SHIROKUMA` データベースの `ACCOUNT_USAGE` スキーマに、次のビューを置く。既定ではACCOUNTADMINだけが読める。SnowflakeのSNOWFLAKEデータベースに当たるが、名前は変える。

| ビュー | 段階 | 内容 |
|---|---|---|
| `QUERY_HISTORY` | 1A | 全ユーザーのクエリ。文、ユーザー、ロール、ウェアハウス、開始・終了時刻、状態、エラー、スキャン量、`QUERY_TAG` |
| `LOGIN_HISTORY` | 1A | ログインの成否、経路（Web・MCP・CLI・API） |
| `GRANTS_TO_ROLES`、`GRANTS_TO_USERS` | 1A | 付与と取り消しの履歴 |
| `WAREHOUSE_EVENTS_HISTORY`、`WAREHOUSE_METERING_HISTORY` | 1B | 起動・停止・サイズ変更、実行時間 |
| `DATABASES`、`SCHEMATA`、`TABLES`、`COLUMNS`、`VIEWS` | 1B | 削除済みを含むオブジェクトの一覧 |
| `ACCESS_HISTORY` | 2 | クエリが実際に読み書きした列 |
| `POLICY_REFERENCES`、`TAG_REFERENCES` | 2 | ポリシー・タグの割り当て |

## 9. SQLコマンド一覧

**段階**: 段階1は2つに分ける。**1A（縦の一本）**は、認証、ウェアハウス、基本のDDL・DCL、`SELECT`・DML、ポリシー、最小の監査、ワークベンチ。**1B（Snowflakeの体験）**は、Time Travel・CLONE・UNDROP、ステージと `COPY INTO`、`MERGE`、`RESULT_SCAN` など。

**振り分け**: 「制御」は制御プレーンで処理し、ウェアハウスを起こさない。「WH」はウェアハウスで実行する。

**パーサ**: 「手書き」は `crates/sql` の手書きパーサで `contracts` のコマンド型に直接変換する（管理系の文）。「sqlparser」はsqlparser-rsの `SnowflakeDialect` に任せる（クエリ、DML、ビューの本体、ポリシーと関数の本体の式）。手書きの文に含まれる式やSELECT（`CREATE VIEW ... AS` の本体、ポリシーの本体、`CTAS` の `SELECT`）は、手書きパーサが切り出してsqlparserに渡す。**確認**欄は、計画11でパースの確認が済んだかを書く（未確認、可）。

### 9.1 セッション

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `USE ROLE r` | 0 | 制御 | ロールが付与されている | 手書き | 未確認 |
| `USE SECONDARY ROLES ALL｜NONE｜r, ...` | 1A | 制御 | 同上 | 手書き | 未確認 |
| `USE WAREHOUSE w` | 0 | 制御 | ウェアハウスの `USAGE` | 手書き | 未確認 |
| `USE [DATABASE] d`、`USE SCHEMA s` | 0 | 制御 | `USAGE` | 手書き | 未確認 |
| `ALTER SESSION SET｜UNSET param` | 1A | 制御 | なし | 手書き | 未確認 |
| `SHOW PARAMETERS [IN SESSION｜ACCOUNT｜USER｜WAREHOUSE｜DATABASE｜SCHEMA｜TABLE ...]` | 1A | 制御 | 対象を見られること | 手書き | 未確認 |
| `ALTER ACCOUNT SET｜UNSET param` | 1A | 制御 | ACCOUNTADMIN | 手書き | 未確認 |

### 9.2 ユーザーとロール

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] USER [IF NOT EXISTS] u [属性]` | 1A | 制御 | `CREATE USER` | 手書き | 未確認 |
| `ALTER USER u SET｜UNSET 属性・パラメータ`、`ALTER USER u RENAME TO` | 1A | 制御 | `OWNERSHIP`（自分の既定値は本人も可） | 手書き | 未確認 |
| `DROP USER [IF EXISTS] u` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `DESCRIBE USER u`、`SHOW USERS [LIKE]` | 1A | 制御 | `OWNERSHIP` または `MONITOR` | 手書き | 未確認 |
| `CREATE [OR REPLACE] ROLE [IF NOT EXISTS] r` | 0 | 制御 | `CREATE ROLE` | 手書き | 未確認 |
| `DROP ROLE [IF EXISTS] r` | 0 | 制御 | `OWNERSHIP`（§4.3の10） | 手書き | 未確認 |
| `ALTER ROLE r RENAME TO`、`SHOW ROLES [LIKE]` | 1A | 制御 | `OWNERSHIP`／なし | 手書き | 未確認 |
| `GRANT ROLE r TO ROLE r2｜USER u` | 0 | 制御 | ロールの `OWNERSHIP` または `MANAGE GRANTS` | 手書き | 未確認 |
| `REVOKE ROLE r FROM ROLE r2｜USER u` | 0 | 制御 | 同上 | 手書き | 未確認 |

ユーザーのパスワードはSQLでは扱わない（§11）。

### 9.3 権限

| コマンド | 段階 | 振り分け | パーサ | 確認 |
|---|---|---|---|---|
| `GRANT priv [, ...] ON <種類> name TO ROLE r [WITH GRANT OPTION]` | 0 | 制御 | 手書き | 未確認 |
| `GRANT priv ON ALL <種類>S IN SCHEMA｜DATABASE name TO ROLE r` | 1A | 制御 | 手書き | 未確認 |
| `GRANT priv ON FUTURE <種類>S IN SCHEMA｜DATABASE name TO ROLE r` | 0 | 制御 | 手書き | 未確認 |
| `GRANT priv ON ACCOUNT TO ROLE r` | 0 | 制御 | 手書き | 未確認 |
| `REVOKE [GRANT OPTION FOR] priv ON ... FROM ROLE r [RESTRICT｜CASCADE]` | 0 | 制御 | 手書き | 未確認 |
| `GRANT OWNERSHIP ON <種類> name｜ALL ... TO ROLE r [COPY｜REVOKE CURRENT GRANTS]` | 0 | 制御 | 手書き | 未確認 |
| `SHOW GRANTS [ON <種類> name｜TO ROLE r｜TO USER u｜OF ROLE r]` | 0 | 制御 | 手書き | 未確認 |
| `SHOW FUTURE GRANTS IN SCHEMA｜DATABASE name` | 1A | 制御 | 手書き | 未確認 |

権限の判定は §4.3。

### 9.4 ウェアハウス

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] WAREHOUSE [IF NOT EXISTS] w [WITH 属性]` | 0 | 制御 | `CREATE WAREHOUSE` | 手書き | 未確認 |
| `ALTER WAREHOUSE w SET｜UNSET 属性` | 1A | 制御 | `MODIFY` | 手書き | 未確認 |
| `ALTER WAREHOUSE w SUSPEND｜RESUME [IF SUSPENDED]` | 1A | 制御 | `OPERATE` | 手書き | 未確認 |
| `ALTER WAREHOUSE w ABORT ALL QUERIES` | 1A | 制御 | `OPERATE` | 手書き | 未確認 |
| `ALTER WAREHOUSE w RENAME TO` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `DROP WAREHOUSE [IF EXISTS] w` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `SHOW WAREHOUSES [LIKE]`、`DESCRIBE WAREHOUSE w` | 0 | 制御 | いずれかの権限 | 手書き | 未確認 |

### 9.5 データベースとスキーマ

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] DATABASE [IF NOT EXISTS] d [DATA_RETENTION_TIME_IN_DAYS = n]` | 0 | 制御 | `CREATE DATABASE` | 手書き | 未確認 |
| `CREATE DATABASE d CLONE src [AT｜BEFORE (...)]` | 1B | 制御 | `CREATE DATABASE`、元の全オブジェクトの読み取り | 手書き | 未確認 |
| `ALTER DATABASE d RENAME TO｜SET｜UNSET` | 1A | 制御 | `OWNERSHIP`（`SET` は `MODIFY`） | 手書き | 未確認 |
| `ALTER DATABASE d SWAP WITH d2` | 1B | 制御 | 両方の `OWNERSHIP` | 手書き | 未確認 |
| `DROP DATABASE [IF EXISTS] d` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `UNDROP DATABASE d` | 1B | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `SHOW DATABASES [LIKE]`、`DESCRIBE DATABASE d` | 0 | 制御 | `USAGE` のあるものだけ表示 | 手書き | 未確認 |
| `SHOW DATABASES HISTORY` | 1B | 制御 | 同上 | 手書き | 未確認 |
| `CREATE [OR REPLACE] SCHEMA [IF NOT EXISTS] s [WITH MANAGED ACCESS]` | 0 | 制御 | `CREATE SCHEMA` | 手書き | 未確認 |
| `CREATE SCHEMA s CLONE src [AT｜BEFORE (...)]` | 1B | 制御 | 同上 | 手書き | 未確認 |
| `ALTER SCHEMA s RENAME TO｜SET｜UNSET｜ENABLE｜DISABLE MANAGED ACCESS` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `ALTER SCHEMA s SWAP WITH s2` | 1B | 制御 | 両方の `OWNERSHIP` | 手書き | 未確認 |
| `DROP SCHEMA [IF EXISTS] s` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `UNDROP SCHEMA s`、`SHOW SCHEMAS HISTORY` | 1B | 制御 | `OWNERSHIP`／`USAGE` | 手書き | 未確認 |
| `SHOW SCHEMAS [IN DATABASE d]`、`DESCRIBE SCHEMA s` | 0 | 制御 | `USAGE` のあるものだけ表示 | 手書き | 未確認 |

CLONEはメタデータの操作なので制御プレーンで処理する（Iceberg側のテーブル作成は制御プレーンからカタログへ直接行う）。

### 9.6 テーブル

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] TABLE [IF NOT EXISTS] t (列定義)` | 0 | 制御 | `CREATE TABLE` | 手書き（列の既定値の式はsqlparser） | 未確認 |
| `CREATE TABLE t AS SELECT ...` | 1A | WH | `CREATE TABLE`、参照先の `SELECT` | 手書き＋sqlparser | 未確認 |
| `CREATE TABLE t LIKE src` | 1A | 制御 | `CREATE TABLE`、元の `SELECT` | 手書き | 未確認 |
| `CREATE TABLE t CLONE src [AT｜BEFORE (...)] [COPY GRANTS]` | 1B | 制御 | `CREATE TABLE`、元の `SELECT` | 手書き | 未確認 |
| `ALTER TABLE t RENAME TO` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `ALTER TABLE t SWAP WITH t2` | 1B | 制御 | 両方の `OWNERSHIP` | 手書き | 未確認 |
| `ALTER TABLE t ADD｜DROP｜RENAME COLUMN` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `ALTER TABLE t ALTER COLUMN c SET DATA TYPE`（拡大だけ）、`SET｜DROP NOT NULL`、`COMMENT` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `ALTER TABLE t MODIFY COLUMN c SET｜UNSET MASKING POLICY` | 0 | 制御 | §8.1 | 手書き | 未確認 |
| `ALTER TABLE t ADD｜DROP ROW ACCESS POLICY p ON (cols)` | 0 | 制御 | §8.2 | 手書き | 未確認 |
| `ALTER TABLE t SET｜UNSET DATA_RETENTION_TIME_IN_DAYS ...` | 1B | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `DROP TABLE [IF EXISTS] t` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `UNDROP TABLE t`、`SHOW TABLES HISTORY` | 1B | 制御 | `OWNERSHIP`／いずれかの権限 | 手書き | 未確認 |
| `TRUNCATE [TABLE] [IF EXISTS] t` | 1A | WH | `TRUNCATE` | 手書き | 未確認 |
| `SHOW TABLES [LIKE] [IN ...]`、`SHOW COLUMNS [IN TABLE t]`、`DESCRIBE TABLE t` | 0 | 制御 | いずれかの権限のあるものだけ表示 | 手書き | 未確認 |
| `ALTER TABLE t CLUSTER BY (...)` | 2 | 制御 | `OWNERSHIP` | 手書き | 未確認 |

- `PRIMARY KEY`・`UNIQUE`・`FOREIGN KEY` は情報としてだけ保持し、強制しない（Snowflakeと同じ）。`NOT NULL` は強制する。
- `CLUSTER BY` はIcebergのソート順に対応させる（段階2）。
- 列の型の変更は、Icebergのスキーマ進化で許される拡大（`INT` → `BIGINT`、decimalの精度の拡大など）だけ。
- `TEMPORARY`・`TRANSIENT` テーブルは段階2で検討する。

### 9.7 ビューと関数

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] [SECURE] VIEW [IF NOT EXISTS] v [(列)] AS SELECT ...` | 0 | 制御 | `CREATE VIEW`、参照先の `SELECT`（作成時に検査） | 手書き＋sqlparser | 未確認 |
| `ALTER VIEW v RENAME TO｜SET SECURE｜UNSET SECURE｜SET COMMENT` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `DROP VIEW [IF EXISTS] v` | 1A | 制御 | `OWNERSHIP` | 手書き | 未確認 |
| `SHOW VIEWS`、`DESCRIBE VIEW v` | 0 | 制御 | いずれかの権限のあるものだけ表示（定義は所有者だけ。§8.3） | 手書き | 未確認 |
| `CREATE [OR REPLACE] [SECURE] FUNCTION f(args) RETURNS type [LANGUAGE SQL] AS 'expr'` | 1B | 制御 | `CREATE FUNCTION` | 手書き＋sqlparser | 未確認 |
| `DROP FUNCTION f(argtypes)`、`SHOW USER FUNCTIONS`、`DESCRIBE FUNCTION` | 1B | 制御 | `OWNERSHIP`／`USAGE` | 手書き | 未確認 |

- ビューの定義はSQLとして保存し、クエリのたびにエンジンが展開する。作成時に構文と参照先を検査する。
- 関数はスカラーのSQL式だけ。エンジンが呼び出し箇所にインライン展開する。表関数・JavaScript・Pythonは範囲外。
- マテリアライズドビューは範囲外（Dynamic Tablesと合わせて段階2の後に再検討）。

### 9.8 ステージ・File Format・取り込み

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `CREATE [OR REPLACE] FILE FORMAT ff TYPE = CSV｜PARQUET｜JSON [オプション]` | 1B | 制御 | `CREATE FILE FORMAT` | 手書き | 未確認 |
| `ALTER｜DROP FILE FORMAT`、`SHOW FILE FORMATS`、`DESCRIBE FILE FORMAT` | 1B | 制御 | `OWNERSHIP`／`USAGE` | 手書き | 未確認 |
| `CREATE [OR REPLACE] STAGE st [FILE_FORMAT = ...]`（内部） | 1B | 制御 | `CREATE STAGE` | 手書き | 未確認 |
| `CREATE STAGE st URL = 's3://...' CREDENTIALS = (...)`（外部） | 1B | 制御 | `CREATE STAGE` | 手書き | 未確認 |
| `ALTER｜DROP STAGE`、`SHOW STAGES`、`DESCRIBE STAGE` | 1B | 制御 | `OWNERSHIP`／`USAGE` | 手書き | 未確認 |
| `LIST @st [PATTERN = '...']` | 1B | 制御 | `READ`／`USAGE` | 手書き | 未確認 |
| `REMOVE @st/path` | 1B | 制御 | `WRITE` | 手書き | 未確認 |
| `PUT file://... @st`、`GET @st/... file://...` | 1B | 制御（CLIが署名付きURLで直接転送） | `WRITE`／`READ` | 手書き | 未確認 |
| `COPY INTO t FROM @st [FILES｜PATTERN] [FILE_FORMAT] [ON_ERROR] [MATCH_BY_COLUMN_NAME] [FORCE]` | 1B | WH | `INSERT`、ステージの `READ`／`USAGE` | 手書き | 未確認 |
| `COPY INTO @st FROM t｜(SELECT ...)`（書き出し） | 2 | WH | `SELECT`、ステージの `WRITE` | 手書き＋sqlparser | 未確認 |
| `SELECT ... FROM @st (FILE_FORMAT => ...)`（ステージの直接参照） | 2 | WH | ステージの `READ`／`USAGE` | sqlparser | 未確認 |

- 内部ステージは、オブジェクトストレージの `stages/<stage_id>/` に置く。ユーザーステージ（`@~`）とテーブルステージ（`@%t`）は段階2。
- 外部ステージの資格情報は制御プレーンに暗号化して保存し、`DESCRIBE` では見せない。Storage Integrationは段階2。
- `COPY INTO` は読み込んだファイルの履歴を64日間保持し、同じファイルを二度読み込まない（`FORCE = TRUE` で無視）。履歴は `INFORMATION_SCHEMA.LOAD_HISTORY` で見られる。
- `ON_ERROR`: `ABORT_STATEMENT`（既定）、`CONTINUE`、`SKIP_FILE`。
- JSONは、段階1では `MATCH_BY_COLUMN_NAME` で通常の列へ読み込むだけ。VARIANT型（§10.1）は段階2。
- 段階1Aの取り込みは、`INSERT ... VALUES`／`INSERT ... SELECT` と、ワークベンチからのファイルのアップロード（内部でステージと `COPY INTO` を使わず、エッジ経由でエンジンのバルク書き込みを呼ぶ）で足りるものとする。

### 9.9 シーケンス

| コマンド | 段階 | 振り分け | パーサ | 確認 |
|---|---|---|---|---|
| `CREATE [OR REPLACE] SEQUENCE s [START = n] [INCREMENT = n]` | 1B | 制御 | 手書き | 未確認 |
| `ALTER｜DROP SEQUENCE`、`SHOW SEQUENCES`、`DESCRIBE SEQUENCE` | 1B | 制御 | 手書き | 未確認 |
| `s.NEXTVAL`（式の中） | 1B | WH（値の範囲は制御プレーンからまとめて受け取る） | sqlparser | 未確認 |

値は一意で増加するが、連続は保証しない（Snowflakeと同じ）。

### 9.10 ポリシーとタグ

| コマンド | 段階 | 振り分け | パーサ | 確認 |
|---|---|---|---|---|
| `CREATE [OR REPLACE] MASKING POLICY ...`、`ALTER｜DROP MASKING POLICY`、`SHOW MASKING POLICIES`、`DESCRIBE MASKING POLICY` | 0 | 制御 | 手書き＋sqlparser（本体） | 未確認 |
| `CREATE [OR REPLACE] ROW ACCESS POLICY ...`、`ALTER｜DROP ROW ACCESS POLICY`、`SHOW ROW ACCESS POLICIES`、`DESCRIBE ROW ACCESS POLICY` | 0 | 制御 | 手書き＋sqlparser（本体） | 未確認 |
| `POLICY_REFERENCES(...)`（表関数） | 1B | WH | sqlparser | 未確認 |
| `CREATE TAG`、`ALTER <種類> name SET｜UNSET TAG`、`ALTER TAG t SET MASKING POLICY`、`TAG_REFERENCES(...)` | 2 | 制御／WH | 手書き／sqlparser | 未確認 |

ポリシーを割り当て中のままでは `DROP` できない（先に解除する）。ポリシー本体の変更（`ALTER ... SET BODY`）は、次に始まる文から適用する。

### 9.11 クエリとDML

| コマンド | 段階 | 振り分け | 必要な権限 | パーサ | 確認 |
|---|---|---|---|---|---|
| `SELECT`（`WITH`、`QUALIFY`、`SAMPLE` を含む） | 0 | WH | `SELECT`、ウェアハウスの `USAGE` | sqlparser | 未確認 |
| `SELECT ... FROM t AT｜BEFORE (...)` | 1B | WH | 同上 | sqlparser | 未確認 |
| `INSERT INTO t [(列)] VALUES｜SELECT` | 0 | WH | `INSERT` | sqlparser | 未確認 |
| `INSERT OVERWRITE INTO t SELECT` | 1B | WH | `INSERT`、`DELETE` | sqlparser | 未確認 |
| `UPDATE t SET ... [FROM ...] [WHERE ...]` | 0 | WH | `UPDATE`（条件で読む列は `SELECT`） | sqlparser | 未確認 |
| `DELETE FROM t [USING ...] [WHERE ...]` | 0 | WH | `DELETE` | sqlparser | 未確認 |
| `MERGE INTO t USING s ON ... WHEN [NOT] MATCHED ...` | 1B | WH | 使う句に応じた権限 | sqlparser | 未確認 |
| `EXPLAIN [USING TEXT｜JSON] <文>` | 1A | WH | 文の実行に必要な権限 | sqlparser | 未確認 |
| `BEGIN`、`START TRANSACTION`、`COMMIT`、`ROLLBACK` | 範囲外 | 制御 | ― | 手書き | 未確認 |

- すべての文は自動コミット。複数の文にまたがるトランザクションは持たない（§11）。`BEGIN`・`START TRANSACTION` は `FEATURE_NOT_SUPPORTED`。開いているトランザクションがないので、`COMMIT`・`ROLLBACK` は何もせず成功を返す（Snowflakeでも、トランザクションがないときの `COMMIT` は成功する）。
- 変換ツール（dbt、SQLMeshなど）が `BEGIN` を発行すると失敗する。変換ツールのADRでは、`BEGIN` を発行しない設定や実装が使えるかを確かめる。
- 複数テーブルへの `INSERT ALL｜FIRST` は段階2。

### 9.12 クエリの管理とメタデータ

| コマンド・関数 | 段階 | 振り分け | 内容 |
|---|---|---|---|
| `SHOW TERSE <種類>` | 1B | 制御 | 主要な列だけを返す |
| `GET_DDL('<種類>', 'name')` | 1B | WH（DDLの生成は制御プレーン） | Secure Viewの定義は所有者だけ |
| `INFORMATION_SCHEMA.<ビュー>` | 1A（主要なビュー）、1B（残り） | WH | 下記。中身は制御プレーンからGRANTで絞った状態で受け取る |
| `INFORMATION_SCHEMA.QUERY_HISTORY[_BY_USER｜_BY_WAREHOUSE]()` | 1A | WH | 7日間のクエリ履歴 |
| `RESULT_SCAN('query_id'｜LAST_QUERY_ID())` | 1B | WH | 24時間以内の結果を再利用。結果はクエリを実行したユーザーだけが読める |
| `GET_QUERY_OPERATOR_STATS('query_id')` | 1B | WH | クエリプロファイル（演算子ごとの行数・時間・スピル量） |
| `SYSTEM$CANCEL_QUERY('query_id')` | 1A | 制御 | 本人のクエリ、またはウェアハウスの `OPERATE` |
| `SYSTEM$WAREHOUSE_STATUS` など、その他の `SYSTEM$` 関数 | 必要に応じて | ― | この文書に追加してから実装する |

`INFORMATION_SCHEMA` のビュー:

- 1A: `DATABASES`、`SCHEMATA`、`TABLES`、`COLUMNS`、`VIEWS`、`TABLE_PRIVILEGES`、`APPLICABLE_ROLES`、`ENABLED_ROLES`
- 1B: `FUNCTIONS`、`SEQUENCES`、`STAGES`、`FILE_FORMATS`、`OBJECT_PRIVILEGES`、`USAGE_PRIVILEGES`、`LOAD_HISTORY`、`TABLE_CONSTRAINTS`

`INFORMATION_SCHEMA` への問い合わせはウェアハウスを起こす（Snowflakeと同じ）。ワークベンチの閲覧は `SHOW`／`DESCRIBE` を使う（§1の6）。

`SHOW` はSQLの結果セットとして返す。列名はSnowflakeの主要な列（`created_on`、`name`、`database_name`、`schema_name`、`owner`、`comment` など）と同じにする。`RESULT_SCAN(LAST_QUERY_ID())` による `SHOW` の結果の絞り込みは1Bで対応する。

### 9.13 段階2の自動化

| 機能 | 主なコマンド | 実装の方針 |
|---|---|---|
| ストリーム | `CREATE STREAM s ON TABLE t [APPEND_ONLY = TRUE]`、`SELECT ... FROM s`、`SYSTEM$STREAM_HAS_DATA` | Icebergのスナップショット間の差分を読む。`METADATA$ACTION`・`METADATA$ISUPDATE`・`METADATA$ROW_ID` 列。DMLで読むとオフセットを進める |
| タスク | `CREATE TASK t WAREHOUSE = w SCHEDULE = '...' ｜ AFTER t0 [WHEN ...] AS <文>`、`ALTER TASK RESUME｜SUSPEND`、`EXECUTE TASK`、`TASK_HISTORY()` | CloudflareはWorkflowsとCron Triggers、ネイティブはtokio。所有ロールの権限で実行する |
| Resource Monitor | `CREATE RESOURCE MONITOR m WITH CREDIT_QUOTA = n TRIGGERS ON p PERCENT DO NOTIFY｜SUSPEND｜SUSPEND_IMMEDIATE` | クレジットの代わりに「ウェアハウスのサイズ×実行時間」の単位で数える。単位の換算はこの文書で別に決める |

## 10. データ型とエラー

### 10.1 データ型の対応

列の論理型は制御プレーンが持ち（§3.2）、`DESCRIBE TABLE`・`SHOW COLUMNS`・`GET_DDL` は論理型を返す。

| Snowflake | Icebergの型 | 段階 | 備考 |
|---|---|---|---|
| `NUMBER(p, s)`、`DECIMAL`、`NUMERIC` | `decimal(p, s)` | 0 | 精度は最大38。`NUMBER` の既定は `(38, 0)` |
| `INT`、`INTEGER`、`BIGINT`、`SMALLINT`、`TINYINT`、`BYTEINT` | `long` | 0 | **差異**: Snowflakeでは `NUMBER(38,0)` の別名だが、性能のため64ビット整数にする。論理型は `BIGINT` として返す。演算の規則は §10.2 |
| `FLOAT`、`DOUBLE`、`REAL` | `double` | 0 | |
| `VARCHAR(n)`、`STRING`、`TEXT`、`CHAR(n)` | `string` | 0 | 長さ `n` は書き込み時に検査する。`CHAR` も末尾を空白で埋めない（Snowflakeと同じ） |
| `BINARY`、`VARBINARY` | `binary` | 0 | |
| `BOOLEAN` | `boolean` | 0 | |
| `DATE` | `date` | 0 | |
| `TIME` | `time` | 0 | マイクロ秒精度（Snowflakeはナノ秒まで） |
| `TIMESTAMP_NTZ`、`DATETIME` | `timestamp` | 0 | マイクロ秒精度。Iceberg v3の `timestamp_ns` への移行は別に決める |
| `TIMESTAMP_LTZ` | `timestamptz` | 0 | 表示はセッションの `TIMEZONE` に変換する |
| `TIMESTAMP_TZ` | `timestamptz` | 1A | **差異**: 入力の時差（オフセット）を保持せず、UTCに変換して保存する。表示は常にUTC（`+0000`）。`TIMESTAMP_LTZ` とは論理型で区別し、表示が `TIMEZONE` に従わない点が異なる |
| `TIMESTAMP` | `TIMESTAMP_NTZ` の別名 | 0 | Snowflakeの既定と同じ |
| `VARIANT`、`OBJECT`、`ARRAY` | Iceberg v3の `variant` | 2 | iceberg-rustとDataFusionの対応状況を段階1の終わりに調べる。対応が不十分なら、JSON文字列で保存して関数で読む暫定案にする |
| `GEOGRAPHY`、`GEOMETRY`、`VECTOR` | ― | 範囲外 | |

### 10.2 数値演算の規則

契約テストの期待値を固定するため、次のとおり決める。

- **整数の四則演算**（`+`・`-`・`*`）: 結果は64ビット整数。あふれた場合は `NUMERIC_VALUE_OUT_OF_RANGE` のエラーにする。値が折り返すこと（ラップアラウンド）は許さない。
- **整数の除算**（`/`）: 結果は `NUMBER(38, 6)`（Snowflakeと同じく小数を返す）。
- **整数の集約**: `SUM(整数)` は `NUMBER(38, 0)`（`decimal(38,0)`）を返し、64ビットを超える合計でもあふれない。`AVG(整数)` は `NUMBER(38, 6)`。
- **整数と `NUMBER(p, s)` の混在**: 整数を `NUMBER(19, 0)` とみなして、decimalの規則で計算する。
- **decimalの演算**: 結果の精度が38を超える場合は、小数部の桁を減らして38に収める。整数部があふれる場合は `NUMERIC_VALUE_OUT_OF_RANGE`。

DataFusionの既定の振る舞いがこの規則と違う場合は、エンジンで型の書き換えまたは検査を入れる（計画03・04の契約テストで確認する）。

### 10.3 エラー

- エラーは `{ code, sqlstate, message, query_id }` で返す。`code` はShirokumaLHのエラーコード（コアで定義）で、HTTPステータスとの対応はcontractsで決める。
- 権限のないオブジェクトと存在しないオブジェクトは、同じ `OBJECT_NOT_FOUND`（SQLSTATE `42S02` など）で、メッセージも同じにする。

  ```text
  Object 'DB.SCHEMA.T' does not exist or not authorized.
  ```

- 主なエラーコード: `SYNTAX_ERROR`、`OBJECT_NOT_FOUND`、`OBJECT_ALREADY_EXISTS`、`INSUFFICIENT_PRIVILEGES`（存在を知っているオブジェクトへの操作が足りない場合だけ）、`NO_CURRENT_DATABASE`、`NO_CURRENT_SCHEMA`、`NO_CURRENT_WAREHOUSE`、`WAREHOUSE_SUSPENDED`、`WAREHOUSE_SIZE_NOT_AVAILABLE`、`STATEMENT_TIMEOUT`、`QUEUE_TIMEOUT`、`QUERY_CANCELLED`、`TIME_TRAVEL_DATA_NOT_AVAILABLE`、`NUMERIC_VALUE_OUT_OF_RANGE`、`POLICY_VIOLATION`（書き込み後の検査）、`COMMIT_CONFLICT`、`FEATURE_NOT_SUPPORTED`、`CATALOG_VERSION_CHANGED`（再試行可能）。

## 11. Snowflakeとの差異

| 項目 | Snowflake | ShirokumaLH | 理由 |
|---|---|---|---|
| テナント | 組織の中に複数のアカウント | 1デプロイ＝1アカウント。ORGADMINはない | シングルテナント（ADR-0001 §1） |
| 認証 | `PASSWORD`、キーペア、SSOをSQLで設定 | ログインはBetter Authが扱う。SQLではユーザーとログインIDの対応と属性だけを扱う | 認証はIdentity層に任せる |
| トランザクション | 複数の文にまたがるトランザクション | 文ごとの自動コミットだけ。`BEGIN` はエラー、トランザクションのない `COMMIT`・`ROLLBACK` は成功 | Icebergのコミットはテーブル単位。段階3の後に再検討 |
| 整数型 | `NUMBER(38,0)` の別名 | 64ビット整数。`SUM` は `NUMBER(38,0)` を返す（§10.2） | 性能 |
| `TIMESTAMP_TZ` | オフセットを保持 | UTCに変換して保存し、UTCで表示 | Icebergに対応する型がない |
| Fail-safe | 保持期間の後に7日間 | なし | 個人運用のスコープ外 |
| `TIMEZONE` の既定 | `America/Los_Angeles` | `UTC` | デプロイ先の地域に依らない値にする |
| `AUTO_SUSPEND` の既定 | 600秒 | 60秒 | scale-to-zeroを優先 |
| ウェアハウスのサイズ | `XSMALL`〜`6XLARGE`、マルチクラスタ | Cloudflareは `MEDIUM` まで。マルチクラスタなし | Containersの上限（ADR-0001 §5） |
| Icebergでの名前 | （Snowflake管理のIcebergテーブルは論理名） | 物理名はオブジェクトID。外部からはIceberg RESTファサード経由で論理名に見える | `DROP`・`UNDROP`・`RENAME`・`SWAP` を制御プレーンだけで完結させる（§3.3） |
| ビュー | Icebergカタログには現れない | 同じく、Icebergカタログを直接読む外部エンジンからは見えない | definer/invokerとSecureの意味（§3.2） |
| 監査のデータベース | `SNOWFLAKE.ACCOUNT_USAGE` | `SHIROKUMA.ACCOUNT_USAGE` | 他社の製品名を使わない |
| 照合順序 | `COLLATE` を指定できる | なし（バイト順） | |
| データベースロール | あり | 段階2で検討 | |
| UDF・ストアドプロシージャ | SQL・JavaScript・Python・Java・Scala、Snowflake Scripting | スカラーのSQL UDFだけ | エンジンのContainerが信頼境界のため（ADR-0001 帰結） |
| 範囲外 | Secure Data Sharing、Marketplace、レプリケーションとフェイルオーバー、Cortex、Hybrid Tables、Snowpark、マテリアライズドビュー | ― | ADR-0001 §9 |

## 12. 計画との対応

| 計画 | この文書で使う箇所 |
|---|---|
| 02 コアのドメイン | §3〜§7のモデル、§4.3の判定、§10.3のエラーコード。段階にかかわらず全部 |
| 03 ネイティブ版エンジン | §3.3の物理名、§10.2の数値演算の規則 |
| 04 ポリシー強制 | §4.3の11・12、§8.1〜§8.3 |
| 05 DML | §9.11の `INSERT`／`UPDATE`／`DELETE` |
| 06 Containers | §6.2のサイズごとのContainerクラス、§7.2のCLONEの作り方、§7.4の自動メンテナンスの無効化 |
| 07 エッジ | §9で「制御」の段階0の文、§5.1のセッション |
| 11 SQL面 | §9の全コマンドのパーサの実装と確認（確認欄を埋める）、振り分け。段階0〜1の文がパースできることが出口の条件 |
