# 手書きの文の文法

| 項目 | 内容 |
|---|---|
| 状態 | 段階0の計画11で定義（2026-11-29） |
| 根拠 | [Snowflake互換仕様](snowflake-compat.md) §9（コマンド一覧の「手書き」の文） |
| 実装 | `crates/sql/src/parser.rs`（手書きパーサ）、`crates/contracts/src/command.rs`（コマンド型） |

仕様書 §9 で「手書き」とした管理系の文の文法を定める。手書きパーサは文から `contracts` のコマンド型を直接作る。式やSELECTの本体は原文を切り出し、sqlparser-rs（`SnowflakeDialect`、版は `=0.62.0` に固定）で構文を確かめてから持たせる。

- **2-20** で [互換仕様 §9.14.1](snowflake-compat.md#9141-モデルと送信) の AI MODEL・ML MODEL の文法を定めた。2-21 で AI MODEL の管理文に対応する。ML MODEL は種類を識別し、実行対応まで `FEATURE_NOT_SUPPORTED` を返す。アカウントとスキーマへの作成権限の付与・取り消しは既存の権限構文を使う。
- **段階0**の文はパースと実行を実装した。
- **段階1A・1B**の文は、この文書で文法だけを定める。パーサは文を見分けて `FEATURE_NOT_SUPPORTED`（「段階Xで対応予定」）を返し、`SYNTAX_ERROR` にはしない。実装するときは、この文法に沿ってコマンド型を足す。
- 段階0の実装のうち、仕様書で段階1Aとした文（`DROP`、`GRANT ... ON ALL`、`SHOW FUTURE GRANTS`、`TRUNCATE`）もパースと実行を入れた。表では「実装」の列に示す。

## 表記

- 大文字の語はキーワード。大文字・小文字を区別しない。
- `[ x ]` は省略できる。`{ a | b }` はどれか1つ。`x ...` は1回以上の繰り返し、`x [, ...]` はカンマ区切りの繰り返し。
- `<名前>` などの山括弧は、下の「共通の要素」で定める。
- 文の末尾の `;` は1つまで書ける。1回の要求で受け付ける文は1つだけ（2つ以上は `SYNTAX_ERROR`）。

## 字句

| 要素 | 規則 |
|---|---|
| 引用符なしの識別子 | `[A-Za-z_][A-Za-z0-9_$]*`。大文字に正規化する（仕様書 §3.4） |
| 引用符付きの識別子 | `"..."`。中の `""` は `"`。大文字・小文字を区別し、そのまま保持する。空は不可 |
| 文字列 | `'...'`（中の `''` は `'`、`\` でエスケープ）または `$$...$$` |
| 数値 | 10進の整数・小数・指数表記 |
| コメント | `-- ...`、`// ...`（行末まで）、`/* ... */` |

識別子の位置では、キーワードと同じ綴りの語も識別子として読む（例: `CREATE ROLE comment` はロール `COMMENT` を作る）。識別子のあとに続く句の位置では、キーワードとして読む。

## 共通の要素

```text
<名前>          ::= <識別子> [ . <識別子> [ . <識別子> ] ]          -- 1〜3個の部分
<単純名>        ::= <識別子>                                       -- アカウント直下（ロール・ウェアハウス・データベース・ユーザー）
<スキーマ名>    ::= [ <識別子> . ] <識別子>
<作成の方法>    ::= CREATE [ OR REPLACE ] ... <種類> [ IF NOT EXISTS ]   -- OR REPLACE と IF NOT EXISTS は併用不可
<コメント句>    ::= COMMENT [ = ] '<文字列>'
<種類>          ::= WAREHOUSE | DATABASE | SCHEMA | TABLE | VIEW | ROLE | USER
                  | MASKING POLICY | ROW ACCESS POLICY | STAGE | FILE FORMAT | SEQUENCE
                  | FUNCTION | TAG | STREAM | TASK | RESOURCE MONITOR
<種類の複数形>  ::= 上の各語の複数形（WAREHOUSES、MASKING POLICIES、FILE FORMATS など）
<型>            ::= <語> [ PRECISION | VARYING ] [ ( <整数> [, ...] ) ]   -- 大文字にして保持（例: NUMBER(10,2)）
<権限の並び>    ::= ALL [ PRIVILEGES ] | <権限> [, ...]                    -- <権限> は語の並び（例: CREATE SCHEMA）
<範囲>          ::= IN DATABASE <単純名> | IN SCHEMA <スキーマ名>
<付与の対象>    ::= ACCOUNT
                  | <種類> <名前>
                  | ALL <種類の複数形> <範囲>
                  | FUTURE <種類の複数形> <範囲>
<ロール>        ::= [ ROLE ] <単純名>
<SELECT>        ::= sqlparserがクエリとして受け付ける文（文の終わりまで）
<過去の表>      ::= <名前> { AT | BEFORE } ( <時点> ) [ [ AS ] <識別子> ]
<時点>          ::= TIMESTAMP => <時刻定数> | OFFSET => <整数秒の定数式> | STATEMENT => '<クエリID>'
<式>            ::= sqlparserが式として受け付けるもの
```

[Time Travel（仕様書 §7.1）](snowflake-compat.md#71-time-travel) の `<過去の表>` は、読み取り専用 SELECT の FROM や JOIN で実テーブルを指定する箇所に書く。時刻は文字列、TIMESTAMP リテラル、時刻型へのキャスト、文字列1引数の `TO_TIMESTAMP` 系関数で指定する。相対秒は0以下の整数の定数式。文 ID は書き込みを最初に受け付けたクエリの UUID。同じ表の異なる版を結合する場合は別名を指定する。

## 段階0

| 文 | 実装 |
|---|---|
| `USE ROLE <単純名>` | 済 |
| `USE WAREHOUSE <単純名>` | 済 |
| `USE [ DATABASE ] <単純名>`、`USE SCHEMA <スキーマ名>`、`USE <識別子> . <識別子>` | 済 |
| `CREATE [ OR REPLACE ] ROLE [ IF NOT EXISTS ] <単純名> [ <コメント句> ]` | 済 |
| `DROP ROLE [ IF EXISTS ] <単純名>` | 済 |
| `GRANT ROLE <単純名> TO { ROLE \| USER } <単純名>` | 済 |
| `REVOKE ROLE <単純名> FROM { ROLE \| USER } <単純名>` | 済 |
| `GRANT <権限の並び> ON <付与の対象> TO <ロール> [ WITH GRANT OPTION ]` | 済（`ON ALL` は段階1Aの文） |
| `REVOKE [ GRANT OPTION FOR ] <権限の並び> ON <付与の対象> FROM <ロール> [ RESTRICT \| CASCADE ]` | 済（`ON ALL` は段階1Aの文。1A-02の5） |
| `GRANT OWNERSHIP ON { <種類> <名前> \| ALL <種類の複数形> <範囲> } TO <ロール> [ { COPY \| REVOKE } CURRENT GRANTS ]` | 済 |
| `SHOW GRANTS [ ON <付与の対象> \| TO ROLE <単純名> \| TO USER <単純名> \| OF ROLE <単純名> ]` | 済（省略は現在のユーザーへの付与） |
| `SHOW FUTURE GRANTS { <範囲> \| TO ROLE <単純名> }` | 済（段階1Aの文。`TO ROLE` は1A-02の5） |
| `CREATE [ OR REPLACE ] WAREHOUSE [ IF NOT EXISTS ] <単純名> [ WITH ] [ <ウェアハウスの属性> ... ]` | 済 |
| `SHOW WAREHOUSES [ LIKE '<型紙>' ]`、`DESCRIBE WAREHOUSE <単純名>` | 済 |
| `SHOW LIMITS` | 済（独自。1A-03の4） |
| `CREATE [ OR REPLACE ] DATABASE [ IF NOT EXISTS ] <単純名> [ DATA_RETENTION_TIME_IN_DAYS = <整数> ] [ <コメント句> ]` | 済 |
| `SHOW DATABASES [ LIKE '<型紙>' ]`、`DESCRIBE DATABASE <単純名>` | 済 |
| `CREATE [ OR REPLACE ] SCHEMA [ IF NOT EXISTS ] <スキーマ名> [ WITH MANAGED ACCESS ] [ DATA_RETENTION_TIME_IN_DAYS = <整数> ] [ <コメント句> ]` | 済 |
| `SHOW SCHEMAS [ LIKE '<型紙>' ] [ IN { ACCOUNT \| DATABASE [ <単純名> ] } ]`、`DESCRIBE SCHEMA <スキーマ名>` | 済 |
| `CREATE [ OR REPLACE ] TABLE [ IF NOT EXISTS ] <名前> ( <列の定義> [, ...] [, <表の制約> ...] ) [ <コメント句> ]` | 済 |
| `ALTER TABLE <名前> { MODIFY \| ALTER } [ COLUMN ] <識別子> SET MASKING POLICY <名前> [ USING ( <識別子> [, ...] ) ] [ FORCE ]` | 済 |
| `ALTER TABLE <名前> { MODIFY \| ALTER } [ COLUMN ] <識別子> UNSET MASKING POLICY` | 済 |
| `ALTER { TABLE \| VIEW } <名前> ADD ROW ACCESS POLICY <名前> ON ( <識別子> [, ...] )` | 済 |
| `ALTER { TABLE \| VIEW } <名前> DROP ROW ACCESS POLICY <名前>` | 済 |
| `SHOW TABLES [ LIKE '<型紙>' ] [ IN { ACCOUNT \| DATABASE [ <単純名> ] \| SCHEMA [ <スキーマ名> ] } ]` | 済 |
| `SHOW COLUMNS [ LIKE '<型紙>' ] [ IN { ACCOUNT \| DATABASE [ <単純名> ] \| SCHEMA [ <スキーマ名> ] \| TABLE <名前> \| VIEW <名前> } ]` | 済 |
| `DESCRIBE TABLE <名前> [ TYPE = COLUMNS ]` | 済 |
| `CREATE [ OR REPLACE ] [ SECURE ] VIEW [ IF NOT EXISTS ] <名前> [ ( <識別子> [, ...] ) ] [ <コメント句> ] AS <SELECT>` | 済 |
| `SHOW VIEWS [ LIKE ] [ IN ... ]`、`DESCRIBE VIEW <名前>` | 済 |
| `CREATE [ OR REPLACE ] MASKING POLICY [ IF NOT EXISTS ] <名前> AS ( <識別子> <型> [, ...] ) RETURNS <型> -> <式> [ <コメント句> ]` | 済 |
| `CREATE [ OR REPLACE ] ROW ACCESS POLICY [ IF NOT EXISTS ] <名前> AS ( <識別子> <型> [, ...] ) RETURNS BOOLEAN -> <式> [ <コメント句> ]` | 済 |
| `ALTER { MASKING \| ROW ACCESS } POLICY [ IF EXISTS ] <名前> { SET BODY -> <式> \| RENAME TO <名前> \| SET <コメント句> \| UNSET COMMENT }` | 済（`SET BODY` 以外は1A-02の5） |
| `DROP { MASKING \| ROW ACCESS } POLICY [ IF EXISTS ] <名前>` | 済 |
| `SHOW { MASKING \| ROW ACCESS } POLICIES [ LIKE ] [ IN ... ]`、`DESCRIBE { MASKING \| ROW ACCESS } POLICY <名前>` | 済 |
| `BEGIN [ TRANSACTION ]; INSERT INTO t VALUES (...); ... COMMIT` または末尾に `ROLLBACK` | 1要求内で完結。同一表・同じ列指定のリテラルINSERTのみ。COMMITは1回のINSERTへ統合、ROLLBACKは書込みを実行しない |
| `BEGIN [ TRANSACTION \| WORK ] [ NAME <識別子> ]`、`START TRANSACTION [ NAME <識別子> ]` | 済（`FEATURE_NOT_SUPPORTED`。仕様書 §9.11） |
| `COMMIT [ WORK ]`、`ROLLBACK [ WORK ]` | 済（何もせず成功） |

```text
<ウェアハウスの属性> ::= [ , ] { WAREHOUSE_SIZE = { <語> | '<文字列>' }
                                | AUTO_SUSPEND = { <整数> | NULL }
                                | AUTO_RESUME = { TRUE | FALSE }
                                | INITIALLY_SUSPENDED = { TRUE | FALSE }
                                | MAX_CONCURRENCY_LEVEL = <整数>
                                | <コメント句> }
<列の定義>   ::= <識別子> <型> [ <列の制約> ... ]
<列の制約>   ::= NOT NULL | NULL | DEFAULT <式> | <コメント句> | [ CONSTRAINT <識別子> ] { PRIMARY KEY | UNIQUE }
               | [ WITH ] MASKING POLICY <名前> [ USING ( <識別子> [, ...] ) ]
               | [ CONSTRAINT <識別子> ] REFERENCES <名前> [ ( <識別子> [, ...] ) ]
<表の制約>   ::= [ CONSTRAINT <識別子> ] { PRIMARY KEY | UNIQUE } ( <識別子> [, ...] )
               | [ CONSTRAINT <識別子> ] FOREIGN KEY ( <識別子> [, ...] ) REFERENCES <名前> [ ( <識別子> [, ...] ) ]
```

- `DEFAULT <式>` は、深さ0の `,`・`)`・次の制約の語の手前までを式として切り出す。段階0は式を検査して保持するだけで、実行は `FEATURE_NOT_SUPPORTED`（段階1A）。
- `PRIMARY KEY`・`UNIQUE`・`FOREIGN KEY`・`REFERENCES` は受け付けるが強制しない（仕様書 §9.6）。1A-05以降、CREATE TABLE の列制約・表制約と ADD COLUMN の列制約を記録する。主キーの重複、同名の制約、ローカル列の不存在・重複、参照列を指定した場合の列数不一致・重複は拒否する。
- ポリシーの本体の `<式>` は、深さ0の `COMMENT =` の手前までとする。
- `DROP <種類> [ IF EXISTS ] <名前> [ CASCADE | RESTRICT ]` は、ロール・ウェアハウス・データベース・スキーマ・テーブル・ビュー・ポリシーで実装した（`CASCADE`・`RESTRICT` は受け付けて無視し、依存の扱いはコアの規則に従う）。
- `TRUNCATE [ TABLE ] [ IF EXISTS ] <名前>` はウェアハウスに振り分ける。

## 段階1A

```text
USE SECONDARY ROLES { ALL | NONE | <単純名> [, ...] }
ALTER SESSION { SET <パラメータ> = <値> [ , ... ] | UNSET <パラメータ> [, ...] }
ALTER ACCOUNT { SET <パラメータ> = <値> [ , ... ] | UNSET <パラメータ> [, ...] }
SHOW PARAMETERS [ LIKE '<型紙>' ] [ IN { SESSION | ACCOUNT | USER [ <単純名> ] | WAREHOUSE <単純名>
                                       | DATABASE <単純名> | SCHEMA <スキーマ名> | TABLE <名前> } ]
SHOW OPERATIONS [ LIKE '<型紙>' ] [ ID = '<操作ID>' ]

CREATE [ OR REPLACE ] USER [ IF NOT EXISTS ] <単純名> [ <ユーザーの属性> ... ]
CREATE USER <単純名> [ <ユーザーの属性> ... ] FROM REGISTRATION '<登録ID>'
ALTER USER [ IF EXISTS ] <単純名> { SET <ユーザーの属性> ... | UNSET <属性名> [, ...] | RENAME TO <単純名> }
DROP USER [ IF EXISTS ] <単純名>
DESCRIBE USER <単純名>
SHOW USERS [ LIKE '<型紙>' ]
SHOW REGISTRATIONS
<ユーザーの属性> ::= LOGIN_NAME = '<文字列>' | DISPLAY_NAME = '<文字列>' | EMAIL = '<文字列>'
                  | DISABLED = { TRUE | FALSE } | DEFAULT_ROLE = <単純名>
                  | DEFAULT_SECONDARY_ROLES = ( { 'ALL' } ) | DEFAULT_SECONDARY_ROLES = ()
                  | DEFAULT_WAREHOUSE = <単純名> | DEFAULT_NAMESPACE = <スキーマ名>
                  | EXTERNAL_ID = ( ISSUER = '<文字列>' SUBJECT = '<文字列>' )
                  | <パラメータ> = <値> | <コメント句>
                  -- PASSWORD などの資格情報の属性は受け付けない（仕様書 §9.2、§11）

ALTER ROLE [ IF EXISTS ] <単純名> RENAME TO <単純名>
SHOW ROLES [ LIKE '<型紙>' ]

ALTER WAREHOUSE [ IF EXISTS ] <単純名> { SET { <ウェアハウスの属性> | <パラメータ> = <値> } ... | UNSET <属性名> [, ...]
                                      | SUSPEND | RESUME [ IF SUSPENDED ] | ABORT ALL QUERIES
                                      | RENAME TO <単純名> }
SHOW LIMITS

ALTER DATABASE [ IF EXISTS ] <単純名> { RENAME TO <単純名> | SET <属性> ... | UNSET <属性名> [, ...] }
ALTER SCHEMA [ IF EXISTS ] <スキーマ名> { RENAME TO <スキーマ名> | SET <属性> ... | UNSET <属性名> [, ...]
                                       | { ENABLE | DISABLE } MANAGED ACCESS }

CREATE [ OR REPLACE ] TABLE [ IF NOT EXISTS ] <名前> [ ( <識別子> [, ...] ) ] [ <コメント句> ] AS <SELECT>
CREATE [ OR REPLACE ] TABLE [ IF NOT EXISTS ] <名前> LIKE <名前>
ALTER TABLE [ IF EXISTS ] <名前> RENAME TO <名前>
ALTER TABLE <名前> ADD [ COLUMN ] [ IF NOT EXISTS ] <列の定義>
ALTER TABLE <名前> DROP [ COLUMN ] [ IF EXISTS ] <識別子> [, ...]
ALTER TABLE <名前> RENAME COLUMN <識別子> TO <識別子>
ALTER TABLE <名前> { ALTER | MODIFY } [ COLUMN ] <識別子>
      { SET DATA TYPE <型> | TYPE <型> | SET NOT NULL | DROP NOT NULL | COMMENT '<文字列>' | UNSET COMMENT }

ALTER VIEW [ IF EXISTS ] <名前> { RENAME TO <名前> | SET SECURE | UNSET SECURE | SET <コメント句> | UNSET COMMENT }
SHOW POLICY REFERENCES FOR POLICY <名前>
```

- `SET DATA TYPE` は拡大だけ（仕様書 §9.6）。
- `CREATE TABLE ... AS` の `<SELECT>` はウェアハウスで実行する（仕様書 §9.6）。
- 実装済み（1A-01の1）: `USE SECONDARY ROLES`、`ALTER SESSION`、`ALTER ACCOUNT`、`SHOW PARAMETERS`、`ALTER USER` の既定値（`DEFAULT_ROLE`・`DEFAULT_SECONDARY_ROLES`・`DEFAULT_WAREHOUSE`・`DEFAULT_NAMESPACE`）とパラメータ。`ALTER USER` のほかの属性と `RENAME TO` は `FEATURE_NOT_SUPPORTED`（`SET DISABLED` は1A-01の4で入れた。残りは1A-02）。
  - `SET` の項目は `,` でも空白でも区切れる（Snowflakeと同じ）。`<値>` は文字列・整数（負の数を含む）・`TRUE`／`FALSE`。型と範囲はコアで検査し、誤りは `INVALID_PARAMETER_VALUE`。1つの文の項目は、すべて適用するか何も変えない。
  - `UNSET DEFAULT_SECONDARY_ROLES` は既定値（`('ALL')`）に戻す。
- 実装済み（1A-01の2）: `SHOW REGISTRATIONS`（列は `id`・`display_name`・`issuer`・`subject`・`created_on`・`expires_on`）と `CREATE USER <単純名> [ <ユーザーの属性> ... ] FROM REGISTRATION '<登録ID>'`。
  - `<登録ID>` はログインの応答（202）と `SHOW REGISTRATIONS` の `id`（32桁の16進数）。形の違うID・期限切れ・使用済みは、どれも `OBJECT_NOT_FOUND`。
  - 外部IDと表示名は登録待ちの記録から取る（`DISPLAY_NAME` を与えればそれを使う）。`EXTERNAL_ID` を与える作成、`FROM REGISTRATION` のない作成、`OR REPLACE`・`IF NOT EXISTS` は `FEATURE_NOT_SUPPORTED`（1A-02）。`PASSWORD` などの資格情報の属性は受け付けない。
- 実装済み（1A-01の4）: `ALTER USER <単純名> SET DISABLED = { TRUE | FALSE }` と `DROP USER [ IF EXISTS ] <単純名>`。
  - ログインできるACCOUNTADMINが0人になる `REVOKE ROLE ACCOUNTADMIN FROM USER`・`SET DISABLED = TRUE`・`DROP USER` は `LAST_ACCOUNTADMIN`（仕様書 §4.1）。
  - 無効にした・消した利用者のセッションの文は拒否する。消した利用者の外部IDは、次のログインで登録待ちになる。
  - `ALTER USER` のほかの識別の属性（`LOGIN_NAME`・`DISPLAY_NAME`・`EMAIL`・`COMMENT`）と `RENAME TO` は、引き続き `FEATURE_NOT_SUPPORTED`（1A-02）。外部IDの付け替えは1A-01の締めくくりで入れた（下）。
- 実装済み（1A-01の5）: `SHOW OPERATIONS [ LIKE '<型紙>' ] [ ID = '<操作ID>' ]`（仕様書 §3.6.7）。
  - 対象は制御プレーンの書き込み（ADMINの能力の文。`CREATE TABLE` を除く）。Account DOが同じログの記録で操作を残す。ウェアハウスの書き込みの操作は1A-04。
  - 列は `id`・`kind`（文の種類。例: `CREATE ROLE`）・`state`（`RUNNING`・`PUBLISH_PENDING`・`CHANGED_UNPUBLISHED`・`COMMITTED`・`FAILED`・`ENDED_UNPUBLISHED`・`UNKNOWN`）・`accepted_on`・`updated_on`・`next_action`（`RESEND`・`WAIT`・`ASK_ADMIN`・`RETRY_WITH_NEW_ID`・`NONE`）。`LIKE` は `kind` に当てる。
  - 本人の操作だけ。ほかの人の操作は `MONITOR EXECUTION`。見えない操作IDと、ない操作IDは、どちらも `OBJECT_NOT_FOUND`。
  - `ALTER TABLE` の列追加・削除・改名・型拡大・`SET NOT NULL`・`DROP NOT NULL` も操作IDに対応する。省略した名前の解決に使うデータベース・スキーマも再送時に照合する。送信開始から決着まで公開済みの定義で読み取り、同じ表への書き込みと構造変更を拒否する。証跡のない送信は `UNKNOWN`、物理変更の確定後に公開できなければ `CHANGED_UNPUBLISHED` とする。本人の再送または ACCOUNTADMIN の `ALTER OPERATION '<ID>' RECONCILE` は物理変更を送り直さず、証跡・元の実行者の権限・表の版を検証して公開する。
  - 操作IDは `/v1/sql` の `operation_id`（MCPの `run_sql` も同じ）で渡す。UUIDv7に限り、形が違えば `INVALID_PARAMETER_VALUE`。同じIDの再送は最初の結果（失敗も含む）を返し、同じIDで別の文は `OPERATION_ID_CONFLICT`。再送の同一性は文と主ロール・セカンダリロールで決め、現在のデータベース・スキーマは含めない（`CREATE DATABASE` などは文そのものがセッションの文脈を変えるため）。渡さなければサーバーが作り、成功した書き込みだけを残す。`INSERT INTO … VALUES` と `INSERT INTO … SELECT` では操作IDを指定でき、再送時も初回の挿入件数をArrowのInt64列で返す。SELECT の入力表・ビューの依存表・ポリシー参照表の版は受付時に固定する。再送時も対象表の INSERT 権限と入力の SELECT 権限を確認する。送信前にはポリシー参照表の版も再確認する。送信後は ACCOUNTADMIN が `ALTER OPERATION '<ID>' RECONCILE` で再送せずに照合できる。`INSERT OVERWRITE` と `MERGE` の操作IDについては[段階1B](#段階1b)を参照。結果不明なら `OPERATION_OUTCOME_UNKNOWN` を返し、同じIDで再照合する。単一表の `DELETE FROM t [WHERE ...]` は操作IDを指定すると対象と読み取り元の版を固定し、初回の削除件数を Arrow の Int64 列 `number of rows deleted` で返す。確定後に同じ条件の行が増えても、再送時はその行を削除せず初回の件数を返す。再送時も DELETE 権限と、WHERE がある場合は SELECT 権限を確認する。MCP は sql:read と sql:write を必要とする。`DELETE ... USING` は操作IDの対象外。単一表の `UPDATE t SET ... [WHERE ...]` も操作IDを受け付け、対象と読み取り元の版を固定する。再送時は式を再適用せず初回の更新件数を Arrow の Int64 列 `number of rows updated` で返す。再送時も UPDATE 権限と、WHERE または SET で列を読む場合の SELECT 権限を確認する。MCP は sql:read と sql:write が必要。`UPDATE ... FROM` は操作IDの対象外。単一表の `TRUNCATE TABLE [IF EXISTS]` も操作IDを受け付け、初回の `status` を返す。対象が存在しなかった `IF EXISTS` の成功も記録し、その後に同名表を作成して再送しても行を保つ。列を明示する空の `CREATE TABLE [IF NOT EXISTS]` と `CREATE TABLE [IF NOT EXISTS] dst LIKE src` も操作IDを受け付ける。作成時の結果を保存し、既存表について成功した操作は、その表を削除してから再送しても作り直さない。修飾を省いた名前は、補完に使うデータベース・スキーマも再送時に照合する。物理作成の結果が不明なら同じIDで作成の証跡を再照合する。ACCOUNTADMIN は自身が使用できるウェアハウスから `ALTER OPERATION '<ID>' RECONCILE` でも照合できる。物理作成を再送せず、証跡がなければ `UNKNOWN` を返す。証跡があれば元の作成者の権限で公開し、公開できなければ `ENDED_UNPUBLISHED` として物理表を回収対象にする。列定義または `LIKE` を指定した `CREATE OR REPLACE TABLE` も操作IDを受け付ける。受付時の旧表のID・版（または名前の空き）を記録し、物理作成後の公開時に再照合する。対象の変更や置換権限の喪失で公開できない場合、その時点の表と行を保つ。公開済みの再送では置換後に追加した行も保つ。`CREATE [OR REPLACE] TABLE dst AS SELECT ...` と `CREATE TABLE IF NOT EXISTS dst AS SELECT ...` も操作IDを受け付ける。OR REPLACE と IF NOT EXISTS は併用できない。既存表による成功は再送時にも保持する。入力と出力列を固定し、物理作成とデータコミットの証跡を確認してから公開する。その他のウェアハウスの文に操作IDを付けると `FEATURE_NOT_SUPPORTED`（1A-04）。
- 実装済み（1A-01の締めくくり）: `ALTER USER <単純名> SET EXTERNAL_ID = ( ISSUER = '<文字列>' SUBJECT = '<文字列>' )`（間の `,` は省ける。順は問わない）。
  - `ISSUER` と `SUBJECT` はどちらも必須で、空にできない（`INVALID_PARAMETER_VALUE`）。外部IDは必須の属性なので、`UNSET EXTERNAL_ID` も `INVALID_PARAMETER_VALUE`。
  - ほかの利用者の外部IDは `OBJECT_ALREADY_EXISTS`。ログインできるACCOUNTADMINが最後の1人なら `LAST_ACCOUNTADMIN`（仕様書 §4.1）。
  - 付け替えた利用者のSQLのセッションは終える（前の外部IDの人が使い続けないため）。文を実行したセッションは残す。終えたセッションで作りかけだったテーブルは、公開せずに放棄する。前の外部IDでのログインは登録待ちになる。
  - 最後の管理者の判定は文の前の状態で行う（同じ文の中で無効にしてから付け替え、有効に戻しても `LAST_ACCOUNTADMIN`）。
- 実装済み（1A-02の1）: 利用者とロールの残りの文。
  - `CREATE [ OR REPLACE ] USER [ IF NOT EXISTS ] <単純名> EXTERNAL_ID = (...) [ <ユーザーの属性> ... ]`。`FROM REGISTRATION` のない作成では `EXTERNAL_ID` が必須（なければ `INVALID_PARAMETER_VALUE`）。`FROM REGISTRATION` とは一緒に使えない。最後の管理者を `OR REPLACE` で置き換えると `LAST_ACCOUNTADMIN`。
  - `ALTER USER` の `SET｜UNSET LOGIN_NAME・DISPLAY_NAME・EMAIL・COMMENT`、`UNSET DISABLED`、`RENAME TO`。`UNSET LOGIN_NAME` は利用者の名前に戻す。
  - `DESCRIBE USER`（列は `property`・`value`・`default`・`description`。外部IDの `EXTERNAL_ID_ISSUER`・`EXTERNAL_ID_SUBJECT` はここだけに出す）と `SHOW USERS`（`OWNERSHIP` か `MONITOR` のある利用者だけ）。
  - `ALTER ROLE [ IF EXISTS ] <単純名> RENAME TO <単純名>`（システムロールは `SYSTEM_OBJECT_PROTECTED`）と `SHOW ROLES`。`SHOW ROLES` は使えるロールと権限のあるロールを返し、`MANAGE GRANTS` があればすべてのロールを返す。最後の列 `in_sysadmin_hierarchy` は、SYSADMINの下に付いていないロールが `N`（システムロールは空。仕様書 §4.1）。
- 実装済み（1A-02の2）: `ALTER WAREHOUSE [ IF EXISTS ] <単純名> { SET ... | UNSET ... | RENAME TO <単純名> }`。
  - `SET` はウェアハウスの属性と、ウェアハウスの段階のパラメータ（`STATEMENT_TIMEOUT_IN_SECONDS` など。仕様書 §6.1）。`MODIFY` が要る。値の誤りは何も変えずに拒否する（`AUTO_SUSPEND` の最小60秒、`MAX_CONCURRENCY_LEVEL` の最小1、`LARGE` 以上は `WAREHOUSE_SIZE_NOT_AVAILABLE`）。
  - `UNSET` は作成時の既定値に戻す（`WAREHOUSE_SIZE` は `XSMALL`、`AUTO_SUSPEND` は60、`AUTO_RESUME` は `TRUE`、`MAX_CONCURRENCY_LEVEL` は8）。
  - サイズの変更は、停止中ならカタログの値だけを変え、次の起動から使う。起動中なら `RESIZING` にし、新しいサイズのインスタンスへ切り替える（1A-03の3）。
  - `RENAME TO` は `OWNERSHIP`。
- 実装済み（1A-03の1）: `ALTER WAREHOUSE w SUSPEND | RESUME [ IF SUSPENDED ]`（`OPERATE` が要る）と、仕様書 §6.3の状態遷移。
  - 状態の正本はカタログ（Account DO）。ウェアハウスのDOが実体を起動・停止し、起きた事実（準備完了・停止完了・自動停止・クエリの到着・起動の失敗）を Account DO に記録として知らせるので、`SHOW WAREHOUSES` の `state` が実体を映す。
  - `SUSPEND` は `SUSPENDING` にし、実行中・キューの文が終わってから止めて `SUSPENDED` にする。止まっているウェアハウスの `SUSPEND`、動いているウェアハウスの `RESUME` は `INVALID_STATE`。`RESUME IF SUSPENDED` は動いていれば何もしない。
  - `RESUME` は実体の準備ができるまで待って返す。起動できなければ（費用の上限など）文はエラーになり、状態は `SUSPENDED` に戻る。結果が実体の起動で決まるので、`RESUME` は操作の台帳に記録せず、クライアントの操作IDも受け付けない（`FEATURE_NOT_SUPPORTED`。外の子要求を持つ操作として1A-04で入れる）。
  - `CREATE WAREHOUSE` は起動する（`INITIALLY_SUSPENDED = TRUE` なら起動しない）。`DROP` と改名は前の実体を止める。
- 実装済み（1A-03の2）: 同時実行・キュー・時間の上限と、`ALTER WAREHOUSE [ IF EXISTS ] w ABORT ALL QUERIES`（`OPERATE` が要る）。
  - 同時に実行する文の数は `MAX_CONCURRENCY_LEVEL`。超えた文はウェアハウスのDOのキューで先着順に待ち、`STATEMENT_QUEUED_TIMEOUT_IN_SECONDS` を超えたら `QUEUE_TIMEOUT`。上限を変えると、キューの文はすぐに新しい上限で流れる。
  - 実行が `STATEMENT_TIMEOUT_IN_SECONDS` を超えたら、エンジンが文を中断して `STATEMENT_TIMEOUT`。キューで待った時間は含めない。どちらの時間もセッションとウェアハウスの小さい方（仕様書 §5.2。0は無制限）で、認可を確定した版の値を使う。
  - `ABORT ALL QUERIES` は、そのウェアハウスの実行中・キューの文をすべて `QUERY_CANCELLED` にする。カタログは変えず、操作の台帳にも記録しない（クライアントの操作IDは `FEATURE_NOT_SUPPORTED`）。中断できなければ文はエラーになる。
  - 書き込みの文は、データファイルを書き終えてカタログへのコミットを送り始めた後は中断しない（送った書き込みの結果を不明にしない）。CREATE TABLE のIceberg側の作成と列の変更のコミットも中断しない。
  - 自動停止: 最後の文の終了から `AUTO_SUSPEND` 秒で止める（`NULL`・0は止めない）。自動起動: 停止中（`SUSPENDING` を含む）にクエリ・DMLが来たら起動する。`AUTO_RESUME = FALSE` なら `WAREHOUSE_SUSPENDED`。
  - 制御プレーンの文（`SHOW`・`DESCRIBE`・`USE` など）では起動しない。`CREATE TABLE` と列の変更（Iceberg側のコミットにエンジンを使う）は、クエリと同じく自動起動の規則に従う。
  - 開発用に `ENGINE_URL` で共有のエンジンにつないだ場合（Workers版と、`ENGINE_COMMAND` を与えないネイティブ版）は、実体の起動・停止をカタログの状態遷移だけで行う（同じ遷移になる）。
- 実装済み（1A-03の3）: サイズとサイズの変更（仕様書 §6.2）。
  - 実体はサイズごとに別（WorkersはサイズごとのContainerのDO、ネイティブ版は `ENGINE_COMMAND` を与えるとウェアハウスとサイズの組ごとのプロセス）。サイズとインスタンス種別・CPUとメモリの対応は仕様書 §6.2。
  - 起動中の `ALTER WAREHOUSE w SET WAREHOUSE_SIZE = ...` は、新しいサイズのインスタンスを起動して新しい文をそちらへ送り、実行中の文は元のサイズで完了させる。前のサイズのインスタンスは、その文が終わったら止める。文は新しいサイズの準備ができるまで待って返す。
  - 2つのインスタンスが同時に動く時間を `SHOW WAREHOUSES` の独自の列 `resize_overlap_since`・`last_resize_overlap_ms` に出す。
  - 費用の上限（Budget DO の同時稼働の数）で2つ目を起動できなければ、前のサイズの文が終わるのを待ち（状態は `RESIZING`。新しい文は待つ）、止めてから起動する（重ならない）。
  - 費用の上限で許されないサイズ（`ALLOW_LARGE_INSTANCE` のない `MEDIUM`）は、起動のときに `WAREHOUSE_SIZE_NOT_AVAILABLE`。サイズの変更なら文がエラーになり、元のサイズで動き続ける。
- 実装済み（1A-03の4）: 費用の上限（仕様書 §6.4）と `SHOW LIMITS`。
  - 同時に動くインスタンスの数・1日の実行時間・保存量の上限を、デプロイの設定（`MAX_RUNNING_INSTANCES`・`DAILY_RUN_SECONDS`・`STORAGE_LIMIT_BYTES`）からアカウントに記録する。起動を断ったとき・保存量の上限で書き込みを止めたときは `RESOURCE_LIMIT_EXCEEDED`。Budget DO の同時稼働の上限で断られたときも同じ（これまでは `WAREHOUSE_SUSPENDED`）。
  - `SHOW LIMITS` は ACCOUNTADMIN だけ（ほかは `INSUFFICIENT_PRIVILEGES`）。列は `name`・`limit`・`used`・`unit`。
- 実装済み（1A-03の4の後半）: 待機プール（仕様書 §6.3・§6.4）。
  - `WARM_POOL_SIZE`（既定0）個の `XSMALL` の実体を先に起動し、停止中のウェアハウスの起動で引き取る（引き取ったら補充する）。`SHOW LIMITS` の `warm_pool` の `used` は待機中の数。
  - 待機中の実体も同時に動く数と1日の実行時間に数える。ほかの起動が同時に動く数の上限で断られたら、待機中の実体を止めて枠を空ける。
  - 門が作り直された後は、実体が止まっていると確かめてから引き取る。Workersは待機プールの Durable Object（`WarmPoolDO`。デプロイでマイグレーション `v2` が当たる）、ネイティブ版は `ENGINE_COMMAND` を与えたときだけ。
- 実装済み（1A-02の3）: `ALTER DATABASE` と `ALTER SCHEMA`。
  - `SET` は `COMMENT` と、その段階のパラメータ（`DATA_RETENTION_TIME_IN_DAYS` など。仕様書 §6.1）。`UNSET` は値を外して上の段階の値に戻す。値の誤りは何も変えずに拒否する。
  - データベースの `SET｜UNSET` は `MODIFY`（`OWNERSHIP` でもよい）、改名は `OWNERSHIP`。スキーマはどの変更にも `OWNERSHIP` が要る（仕様書 §9.5）。
  - `{ ENABLE | DISABLE } MANAGED ACCESS` はスキーマだけ。有効にすると、中のオブジェクトの付与と取り消しはスキーマの所有者と `MANAGE GRANTS` のあるロールだけができる（オブジェクトの所有者はできなくなり、管理アクセスにする前に自分で付与した分も取り消せない。仕様書 §4.3の5）。
  - 改名してもIcebergの名前空間はオブジェクトIDで名付けているので、ストレージは動かない。新しい名前にデータベースがなければ、元のスキーマのデータベースで解く。スキーマを別のデータベースへ移す改名は `FEATURE_NOT_SUPPORTED`。
- 実装済み（1A-02の4a）: テーブルとビューのカタログだけの変更。
  - `ALTER TABLE [ IF EXISTS ] <名前> RENAME TO <名前>` と `ALTER VIEW [ IF EXISTS ] <名前> RENAME TO <名前>`。新しい名前に足りない前の部分（データベース・スキーマ）は元の名前から補う。同じデータベースの別のスキーマへは移せる。テーブルを別のデータベースへ移す改名は `FEATURE_NOT_SUPPORTED`（Icebergの名前空間がデータベースごとなので）。テーブルの物理名はオブジェクトIDなので、改名してもストレージは動かない。
  - `ALTER TABLE <名前> { ALTER | MODIFY } [ COLUMN ] <識別子> { COMMENT '<文字列>' | UNSET COMMENT }`。`CREATE TABLE` の列の `COMMENT` も保持し、`DESCRIBE TABLE`・`SHOW COLUMNS` の `comment` 列に出す。
  - `ALTER VIEW [ IF EXISTS ] <名前> { SET SECURE | UNSET SECURE | SET <コメント句> | UNSET COMMENT }`。`CREATE VIEW` の列の並びに `<識別子> <コメント句>` を書ける。
  - `CREATE [ OR REPLACE ] TABLE [ IF NOT EXISTS ] <名前> LIKE <名前>`。列の名前・型・NULLの可否・コメントだけを写す（データ・ポリシー・権限は写さない）。元のテーブルの `SELECT` が要る。操作ID付きの作成・置換では受付時の元表と列定義を固定する。元表への列追加は反映せず、元表の同名置換や必要な権限の取消しがあれば公開を中止する。置換先の表が受付後に変更された場合も公開を中止し、その時点の表と行を保つ。作成者の再送と管理者の再照合は同じ判定を使う。`COPY GRANTS` は段階1B。
  - どの変更も `OWNERSHIP` が要る。
- 実装済み（1A-02の4b）: 列の構造の変更と、`CREATE TABLE` の列のマスキングポリシー。
  - `ALTER TABLE <名前> ADD [ COLUMN ] [ IF NOT EXISTS ] <列の定義>`、`DROP [ COLUMN ] [ IF EXISTS ] <識別子> [, ...]`、`RENAME COLUMN <識別子> TO <識別子>`、`{ ALTER | MODIFY } [ COLUMN ] <識別子> { SET DATA TYPE <型> | TYPE <型> | SET NOT NULL | DROP NOT NULL }`。`OWNERSHIP` が要る。
  - 手順は `CREATE TABLE` と同じく、認可して意図を残す → エンジンがIcebergのメタデータにコミットする（証跡のプロパティと冪等キー付き。仕様書 §3.6.3）→ 公開する（認可とテーブルの版を確かめ直す。仕様書 §4.3の13）。公開できなければ公開しない。
  - カタログはテーブルごとに公開済みのIcebergのschema IDを持ち、エンジンはそのschema IDで読む（仕様書 §3.6.5）。公開できなかったIceberg側の変更は見えない。未公開の変更を照合して公開するまで同じ表の変更を `OPERATION_OUTCOME_UNKNOWN` で拒否する。
  - 追加する列はNULLを許すものだけ（既存の行に値がない。`NOT NULL`・`DEFAULT`・マスキングポリシー付きの追加は `FEATURE_NOT_SUPPORTED`）。ポリシーの引数に使っている列と、最後の列は落とせない（`INVALID_STATE`）。
  - `SET DATA TYPE` は拡大だけ: 数値は精度を上げる（尺度は同じ）、文字列は長さを延ばす（省略は最大）。それ以外は `INVALID_PARAMETER_VALUE`。文字列の長さだけの変更はIceberg側を変えない。
  - `SET NOT NULL` はウェアハウスでマスクや行フィルターを適用する前の全行を検査する。空表では成功し、NULL がある場合は `POLICY_VIOLATION` で拒否する。検査したスナップショットとスキーマが一致するときだけ制約をコミットする。上記の列変更にはUUIDv7の操作IDを指定できる。
  - `CREATE TABLE` の `<列の定義>` に `[ WITH ] MASKING POLICY <名前> [ USING ( <識別子> [, ...] ) ]` を書ける。割り当ては公開と同じ変更で行う（保護のない版を作らない）。認可と引数の検査は `ALTER TABLE ... SET MASKING POLICY` と同じで、誤りはIceberg側のテーブルを作る前に返す。
- 実装済み（1A-02の5）: 権限とポリシーの残りの文と、`SHOW` の絞り込み。
  - `REVOKE [ GRANT OPTION FOR ] <権限の並び> ON ALL <種類の複数形> IN { SCHEMA | DATABASE } <名前> FROM <ロール> [ RESTRICT | CASCADE ]`。いまあるオブジェクトのうち、そのロールが受け取っているものから取り消す（受け取っていないものは飛ばす。将来の付与は変えない）。取り消しの権限と `RESTRICT`・`CASCADE` の判定はオブジェクトごとに `REVOKE ... ON <種類> <名前>` と同じで、1つでも取り消せなければ何も変えない。
  - `SHOW FUTURE GRANTS TO ROLE <単純名>`。列は `SHOW FUTURE GRANTS IN ...` と同じで、`name` は `<データベース>[.<スキーマ>].<種類>`。`SHOW GRANTS TO ROLE` と同じく、そのロールを使えるか、所有しているか、`MANAGE GRANTS` が要る（なければ `OBJECT_NOT_FOUND`）。見えないスキーマ・データベースの将来の付与は返さない（`MANAGE GRANTS` ならすべて）。
  - `ALTER { MASKING | ROW ACCESS } POLICY [ IF EXISTS ] <名前> { RENAME TO <名前> | SET <コメント句> | UNSET COMMENT }`。どれも `OWNERSHIP` が要る。改名で別のスキーマへは移せない（本体の名前をポリシーのスキーマで補うため。`FEATURE_NOT_SUPPORTED`）。割り当てはオブジェクトIDで持つので、改名しても外れない。`SET TAG`・`UNSET TAG` は段階2。`IF EXISTS` は `SET BODY` にも使える。
  - `SHOW POLICY REFERENCES FOR POLICY <名前>`（仕様書 §7.2、§9.10）。列は `policy_name`・`policy_kind`・`ref_entity_id`（32桁の16進数）・`ref_entity_name`・`ref_entity_domain`・`ref_column_name`（マスクする列。行アクセスでは空）・`ref_arg_column_names`（`USING` の残りの列か、行アクセスの引数の列。`, ` 区切り）・`reason`（`ASSIGNED`・`INHERITED_BY_CLONE`）・`releasable_after`（対象が削除済みなら保持期限）。ポリシーの `OWNERSHIP` が要る。見えない対象はIDと理由と時期だけを返す（名前・種類・列は空）。名前が同じマスキングポリシーと行アクセスポリシーがあれば、両方の依存を返す。
  - `SHOW <種類の複数形> [ LIKE '<型紙>' ] [ IN ... ] [ STARTS WITH '<文字列>' ] [ LIMIT <整数> [ FROM '<文字列>' ] ]`（`SHOW COLUMNS` を除く）。どれも `name` の列に当てる。`STARTS WITH` は大文字小文字を区別する先頭の一致。`FROM` は名前が辞書順でその文字列より後ろの行だけを返す。`LIMIT` は1〜10000（範囲外は `INVALID_PARAMETER_VALUE`）。行の順は変えない（Snowflakeと同じく、`IN ACCOUNT` などでは名前の順にならないので、ページ送りは1つのスキーマの中で使う）。

- 実装済み（1A-02の6）: `SHOW`・`DESCRIBE` の結果の列をSnowflakeにそろえた。仕様書 §4.3の規則ごとの契約テスト（`tests/contracts/edge.test.ts` の「仕様書 §4.3 の判定の規則」）を両ターゲットで流す。
  - **結果の列の決まり**: Snowflakeの出力の列のうち主要なものを、Snowflakeと同じ順で返す（全部はそろえないので、列は名前で読む）。Snowflakeにない独自の列は末尾にだけ置く。`crates/sql/tests/control.rs` の `show_and_describe_columns_follow_snowflake` で確かめる。
  - `SHOW DATABASES`: `created_on`・`name`・`is_default`・`is_current`・`owner`・`comment`・`options`・`retention_time`・`kind`（`STANDARD`）。`is_default` は利用者の `DEFAULT_NAMESPACE` のデータベース。
  - `SHOW SCHEMAS`: `created_on`・`name`・`is_default`・`is_current`・`database_name`・`owner`・`comment`・`options`・`retention_time`。
  - `SHOW WAREHOUSES`: `name`・`state`・`type`・`size`・`is_current`・`auto_suspend`・`auto_resume`・`created_on`・`owner`・`comment`、独自の列 `max_concurrency_level`。
  - `SHOW TABLES`: `created_on`・`name`・`database_name`・`schema_name`・`kind`・`comment`・`owner`・`retention_time`。
  - `SHOW VIEWS`: `created_on`・`name`・`kind`・`database_name`・`schema_name`・`owner`・`comment`・`text`・`is_secure`・`is_materialized`（常に偽）。
  - `SHOW MASKING POLICIES`・`SHOW ROW ACCESS POLICIES`: `created_on`・`name`・`database_name`・`schema_name`・`kind`・`owner`・`comment`・`options`。
  - `SHOW COLUMNS`: `table_name`・`schema_name`・`column_name`・`data_type`・`null?`・`default`・`kind`・`expression`・`comment`・`database_name`。
  - `SHOW ROLES`: Snowflakeの10列と、独自の列 `in_sysadmin_hierarchy`。
  - `SHOW GRANTS ON ...`: `created_on`・`privilege`・`granted_on`・`name`・`granted_to`・`grantee_name`・`grant_option`・`granted_by_role_type`・`granted_by`。`SHOW GRANTS TO ROLE` は `granted_by_role_type` を除いた同じ列。所有権の行の `granted_by` は空。
  - `SHOW GRANTS`・`SHOW GRANTS TO USER`・`SHOW GRANTS OF ROLE`（ロールの付与）: `created_on`・`role`・`granted_to`・`grantee_name`・`granted_by`。
  - `DESCRIBE TABLE`・`DESCRIBE VIEW`: `name`・`type`・`kind`・`null?`・`default`・`primary key`・`unique key`・`check`・`expression`・`comment`・`policy name`・`privacy domain`（Snowflakeと同じ位置。`check`・`expression`・`privacy domain` は段階1Aでは空）。
  - `DESCRIBE` のデータベース・スキーマ・ウェアハウス: `created_on`・`name`・`kind`、独自の列 `owner`・`comment`。

## 段階1B

[1B-08 のクエリ再利用とメタデータ](../measurements/1b-08-metadata.md)で使える構文は次のとおり。

```sql
SHOW TERSE <オブジェクトの種類> [ LIKE '<型紙>' ] [ IN ... ]
SELECT COMMITTED_AT, OPERATION, USER_NAME, QUERY_ID
  FROM TABLE(INFORMATION_SCHEMA.TABLE_SNAPSHOTS('<テーブル名>'))
SELECT LAST_QUERY_ID()
SELECT GET_DDL('<種類>', '<名前>')
SELECT ... FROM TABLE(RESULT_SCAN({ '<クエリID>' | LAST_QUERY_ID() }))
SELECT ... FROM TABLE(GET_QUERY_OPERATOR_STATS({ '<クエリID>' | LAST_QUERY_ID() }))
SELECT ... FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(POLICY_NAME => '<名前>'))
SELECT ... FROM TABLE(INFORMATION_SCHEMA.POLICY_REFERENCES(
  REF_ENTITY_NAME => '<名前>', REF_ENTITY_DOMAIN => 'TABLE' | 'VIEW'))
```

`LAST_QUERY_ID()` はセッション内の直前の成功した文を指す。`SHOW` の小文字の列名は `SELECT "name" FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()))` のように引用する。`GET_DDL` の関数名には引数型を指定できる。例は `GET_DDL('FUNCTION', 'D.S.PLUS1(BIGINT)')`。メタデータ関数は読み取り専用の問い合わせで使う。

[1B-06 で確認済み](../measurements/1b-06-merge.md)の書き込みは次の形を受け付ける。

```sql
MERGE INTO <表> [ [ AS ] <別名> ]
  USING { <表またはビュー> | ( <問い合わせ> ) } [ [ AS ] <別名> ]
  ON <条件>
  <MERGEの句> [ <MERGEの句> ... ]

<MERGEの句> ::= WHEN MATCHED [ AND <条件> ] THEN DELETE
              | WHEN MATCHED [ AND <条件> ] THEN UPDATE SET <列> = <式> [, ...]
              | WHEN NOT MATCHED [ AND <条件> ] THEN INSERT [ ( <列> [, ...] ) ] VALUES ( <式> [, ...] )

INSERT OVERWRITE INTO <表> [ ( <列> [, ...] ) ] { VALUES ( <式> [, ...] ) [, ...] | <問い合わせ> }
```

- `MERGE` は対象表の `SELECT` と、書いた各句に応じて `UPDATE`、`DELETE`、`INSERT` を要求する。入力の表・ビューには `SELECT` が必要。各行で最初に条件を満たす句を使う。条件なしの句は同じ種類の最後に置く。複数の入力行が同じ対象行を変更する場合は文全体を拒否する。挿入・更新・削除の順で3列の件数を返す。
- `INSERT OVERWRITE` は対象表の `INSERT` と `DELETE` が必要。挿入件数を返す。入力が0行なら表は空になる。対象表に行アクセスポリシーがあると `FEATURE_NOT_SUPPORTED` になる。
- 両方とも UUIDv7 の操作IDを受け付ける。対象と入力、ポリシー参照表の版を固定し、結果不明のときは同じIDでカタログの証跡を照合する。確定後の再送では権限を再確認し、初回の件数を Arrow の Int64 で返す。

[1B-03 で確認済み](../measurements/1b-03-clone.md)の文は、テーブル・スキーマ・データベースの `CLONE`、`SWAP WITH`、`UNDROP`、`SHOW ... HISTORY`。過去指定はテーブル単体で、SELECT と同じ時点の構文と保持期間を使う。`COPY GRANTS` もテーブル単体に限る。`HISTORY` は末尾に `dropped_on` 列を加え、現在有効な対象には NULL を返す。

[1B-04 で確認済み](../measurements/1b-04-stages.md)の文は名前付きの内部・外部ステージと File Format の作成・変更・削除・表示、`LIST`／`LS`、`REMOVE`／`RM`、CLI の `PUT` と `GET`。外部ステージは `LIST` と取り込み元としての読み取りに対応する。

[1B-05 で確認済み](../measurements/1b-05-copy.md)の `COPY INTO <名前>` は、取り込み先の列リストと列名による照合のどちらかを指定できる。`FILES` のファイル名は指定したパスからの相対名で、`PATTERN` はステージのルートからの相対名に適用する。CSV の列名照合には `PARSE_HEADER=TRUE` が必要。JSON では `MATCH_BY_COLUMN_NAME` に `CASE_SENSITIVE` または `CASE_INSENSITIVE` を指定する。

[1B-07 で確認済み](../measurements/1b-07-routines.md)の `NEXTVAL` は正の増分に対応し、`USAGE` と書込スコープを必要とする。SQL UDF はスキーマ内の同名関数を1定義に限る。`DROP FUNCTION` と `DESCRIBE FUNCTION` では宣言した引数型を指定する。`GRANT USAGE ON FUNCTION f(BIGINT) TO ROLE r` のように権限の対象にも引数型を書ける。表を読む関数の引数はリテラルに限る。

実装済みの `ALTER TABLE` の保持日数は整数で0〜90日。`SET` はテーブルの所有権を確認し、範囲外は `INVALID_PARAMETER_VALUE` で拒否する。`UNSET` も同じ所有権を必要とし、スキーマ、データベース、アカウント、既定値（1日）の順で継承する。

```text
CREATE [ OR REPLACE ] { DATABASE | SCHEMA | TABLE } [ IF NOT EXISTS ] <名前> CLONE <名前>
      [ { AT | BEFORE } ( { TIMESTAMP => <式> | OFFSET => <式> | STATEMENT => '<クエリID>' } ) ]   -- 過去の時点はテーブルだけ（仕様書 §7.2）
      [ COPY GRANTS ]                                                                             -- テーブル単体だけ
ALTER { DATABASE | SCHEMA | TABLE } <名前> SWAP WITH <名前>
UNDROP { DATABASE | SCHEMA | TABLE } <名前>
SHOW { DATABASES | SCHEMAS | TABLES } HISTORY [ LIKE '<型紙>' ] [ IN ... ]
ALTER TABLE <名前> { SET DATA_RETENTION_TIME_IN_DAYS = <整数> | UNSET DATA_RETENTION_TIME_IN_DAYS }
SHOW TERSE <種類の複数形> [ LIKE '<型紙>' ] [ IN ... ]

CREATE [ OR REPLACE ] [ SECURE ] FUNCTION [ IF NOT EXISTS ] <名前> ( [ <識別子> <型> [, ...] ] )
      RETURNS <型> [ LANGUAGE SQL ] [ <コメント句> ] AS { '<式>' | $$<式>$$ }
DROP FUNCTION [ IF EXISTS ] <名前> ( [ <型> [, ...] ] )
SHOW USER FUNCTIONS [ LIKE '<型紙>' ] [ IN ... ]
DESCRIBE FUNCTION <名前> ( [ <型> [, ...] ] )

CREATE [ OR REPLACE ] FILE FORMAT [ IF NOT EXISTS ] <名前> TYPE = { CSV | PARQUET | JSON } [ <書式の属性> ... ]
ALTER FILE FORMAT [ IF EXISTS ] <名前> { SET <書式の属性> ... | RENAME TO <名前> }
DROP FILE FORMAT [ IF EXISTS ] <名前>
SHOW FILE FORMATS [ LIKE ] [ IN ... ]、DESCRIBE FILE FORMAT <名前>

CREATE [ OR REPLACE ] STAGE [ IF NOT EXISTS ] <名前>
      [ URL = '<URL>' CREDENTIALS = ( <鍵> = '<文字列>' ... ) ]
      [ FILE_FORMAT = { <名前> | ( <書式の属性> ... ) } ] [ <コメント句> ]
ALTER STAGE [ IF EXISTS ] <名前> { SET ... | RENAME TO <名前> }
DROP STAGE [ IF EXISTS ] <名前>
SHOW STAGES [ LIKE ] [ IN ... ]、DESCRIBE STAGE <名前>
<ステージの場所> ::= @<名前> [ /<パス> ]
LIST <ステージの場所> [ PATTERN = '<正規表現>' ]          -- LS も可
REMOVE <ステージの場所> [ PATTERN = '<正規表現>' ]        -- RM も可
PUT 'file://<パス>' <ステージの場所> [ <転送の属性> ... ]  -- 引用符なしの file://... も可
GET <ステージの場所> 'file://<パス>' [ OVERWRITE = <真偽値> ]
<転送の属性> ::= AUTO_COMPRESS = FALSE | OVERWRITE = <真偽値>
COPY INTO <名前> [ ( <識別子> [, ...] ) ] FROM <ステージの場所>
      [ FILES = ( '<文字列>' [, ...] ) | PATTERN = '<正規表現>' ]
      [ FILE_FORMAT = { ( FORMAT_NAME = <名前> ) | ( <書式の属性> ... ) } ]
      [ ON_ERROR = { ABORT_STATEMENT | CONTINUE | SKIP_FILE } ]
      [ MATCH_BY_COLUMN_NAME = { CASE_SENSITIVE | CASE_INSENSITIVE | NONE } ]
      [ FORCE = { TRUE | FALSE } ]

CREATE [ OR REPLACE ] SEQUENCE [ IF NOT EXISTS ] <名前> [ START [ WITH ] [ = ] <整数> ] [ INCREMENT [ BY ] [ = ] <整数> ] [ <コメント句> ]
ALTER SEQUENCE [ IF EXISTS ] <名前> { SET INCREMENT [ BY ] [ = ] <整数> | RENAME TO <名前> | SET <コメント句> }
DROP SEQUENCE [ IF EXISTS ] <名前>
SHOW SEQUENCES [ LIKE ] [ IN ... ]、DESCRIBE SEQUENCE <名前>
```

- `CREDENTIALS` の値は `DESCRIBE` で見せず、クエリ履歴・監査ログには取り除いた文を記録する（仕様書 §9.8）。パーサは資格情報の範囲を特定し、アカウントは永続化前にこの範囲を暗号化済みの値と再送照合用の値に置き換える。監査では資格情報を含む文全体を伏せる。
- `COPY INTO @st FROM ...`（書き出し）とステージの直接参照は段階2。

## 必要な能力

手書きの文の必要な能力（仕様書 §9）は、コマンドの種類で決まる（`Command::capabilities`）。

| 文 | 能力 |
|---|---|
| `USE`、`SHOW`、`DESCRIBE` | 読取 |
| `CREATE`・`ALTER`・`DROP`・`GRANT`・`REVOKE` | 管理 |
| `TRUNCATE` | 書込 |
| `COMMIT`・`ROLLBACK`・`BEGIN` | なし |
| `COPY INTO <テーブル>`、`PUT`、`REMOVE`（段階1B） | 書込 |
| `LIST`、`GET`（段階1B） | 読取 |
| `COPY INTO @ステージ`（段階2） | 読取＋外部送信（外部ステージの場合） |

ビューの定義やポリシーの本体の中の関数は、作る文では評価しないので、作る文の能力には含めない。そのビューを読む文や、ポリシーの掛かったテーブルを読み書きする文の能力に合成する（`crates/sql/src/classify.rs`）。
