# UIモックアップ

**3D-01（Loopo 版を2026-12-26に正式受入）**　[運用と MCP 同意の操作モック](stage-3d.html) は下記の採用済み15画面とは別に採用しました。[確認項目と画面例](../../measurements/stage-3d-start.md)を参照してください。

2026-11-28に採用したワークベンチのUIモックアップに、2026-12-13に「操作の確認」を追加して採用した。ワークベンチ（`apps/web`）は、[段階1](../../plans/stage-1.md)の計画1A-07と1B-09で、この画面のとおりに実装する。

ブラウザで [index.html](index.html) を開くと、15画面と、ユーザー画面の別の状態（外部IDの直接入力）の一覧が表示される。各画面は単独で開けるHTMLで、ビルドは要らない（一部の画面はフォントだけGoogle Fontsから読み込む）。サイドバーのメニューから画面同士を行き来できる。

| ファイル | 画面 | 対象 |
|---|---|---|
| [worksheet.html](worksheet.html) | ワークシート | 利用者 |
| [worksheet-assistant.html](worksheet-assistant.html) | AIアシスタント（[停止時](worksheet-assistant.html#disabled)） | 利用者 |
| [query-history.html](query-history.html) | クエリ履歴 | 利用者 |
| [operations.html](operations.html) | 操作の確認と再照合 | 本人・監視者・管理者 |
| [table-detail.html](table-detail.html) | テーブル詳細 | 利用者 |
| [warehouses.html](warehouses.html) | ウェアハウス | 管理者 |
| [roles-and-users.html](roles-and-users.html) | ロールとユーザー | 管理者 |
| [policies.html](policies.html) | ポリシー | 管理者 |
| [audit-log.html](audit-log.html) | 監査ログ | 管理者 |
| [login.html](login.html) | ログインと最初の管理者のセットアップ | 全員 |
| [query-history-empty.html](query-history-empty.html) | クエリ履歴（照会前） | 利用者 |
| [upload.html](upload.html) | ファイルの取り込み | 利用者 |
| [errors.html](errors.html) | エラーの表示（5つの例） | 利用者 |
| [users.html](users.html) | ユーザー（作成と外部IDのひも付け） | 管理者 |
| [users-direct.html](users-direct.html) | ユーザー（外部IDを直接入力して作成） | 管理者 |
| [audit-log-empty.html](audit-log-empty.html) | 監査ログ（照会前） | 管理者 |

どの画面もスタイルを各ファイルに持ち、ほかのファイルに依存しない。

[動作するワークベンチ](../../../apps/web/src/main.ts)の起動方法、取り込みの上限、再送時の条件は[1A-07の検証記録](../../measurements/1a-07-workbench.md)を参照。

## 画面の原則

- 設計書（[ADR-0001](../../adr/0001-platform-and-dependencies.md)、[Snowflake互換仕様](../../spec/snowflake-compat.md)）にある機能だけを載せる。
- 管理操作の画面には、実行されるSQLを表示する。ワークベンチは独自の管理APIを持たず、SQL文を送るクライアントにする（仕様書 §1の1）。
- オブジェクトの閲覧は `SHOW`／`DESCRIBE` だけで行い、ウェアハウスを起こさない。クエリ履歴・監査ログ・過去の時点のデータは、利用者が明示的に実行したときだけウェアハウスで照会する（仕様書 §1の6）。サイドバーの「クエリ履歴」「監査ログ」は照会前の画面（`*-empty.html`）を開き、「照会する」を押すと照会した後の画面に移る。
- 管理メニューは、現在の有効なロールが管理の権限を持つときに、その権限で使える項目だけを表示する（システムロールに限らない）。
- ポリシーの内側の情報（スキャンした行数など）は、ポリシーの所有者以外に表示しない（仕様書 §8.5）。
- 見た目はモダンでクリーンな方向（Inter・Noto Sans JP、中間色の背景、アクセントは藍色 `#4F5BD5` の1色）。

## 画面の操作とSQLの対応

ワークベンチの操作は、すべてこの表のSQLを発行して行う。表にない操作は実装しない。WHは、ウェアハウスを起こすかどうか。

| 画面 | 操作 | 発行するSQL | 必要な権限 | 段階 | WH |
|---|---|---|---|---|---|
| 共通 | セッションの確認とメニューの絞り込み | `GET /v1/session`（認証済みセッションの状態） | 本人 | 1A | 起こさない |
| ワークシート | 文の事前判定 | `POST /v1/sql/classify`（操作 ID の要否だけを判定） | 本人 | 1A | 起こさない |
| ワークシート | AIアシスタント | SHOW による表選択と提案の取得、コピー | 表の可視性と親権限、モデル USAGE、用途別送信範囲 | 2-24 | 起こさない |
| ワークシート | 実行計画 | `EXPLAIN` | 対象の照会権限 | 1A | 起こす |
| 操作の確認 | 未決着の一覧・個別照会 | `SHOW OPERATIONS`／`SHOW OPERATIONS ID = '…'` | 本人、他人の操作には MONITOR EXECUTION | 1A | 起こさない |
| 操作の確認 | 保護中のバイト数・最古の経過秒数 | `SHOW LIMITS` | ACCOUNTADMIN | 1A | 起こさない |
| 操作の確認 | 台帳と物理状態の再照合 | `ALTER OPERATION '…' RECONCILE`（確認後のみ） | ACCOUNTADMIN | 1A | 物理照合では起こす |
| 操作の確認 | 送信の再開 | 同じ文または取り込みと同じ操作 ID | 元の操作と同じ | 1A | 文による |
| ワークシート | コンテキストの切り替え | `USE ROLE`／`USE SECONDARY ROLES`／`USE WAREHOUSE`／`USE DATABASE`／`USE SCHEMA` | ロールの付与、各 `USAGE` | 0〜1A | 起こさない |
| ワークシート | オブジェクトブラウザ | `SHOW DATABASES`／`SHOW SCHEMAS`／`SHOW TABLES`／`SHOW VIEWS` | 見える権限のあるものだけ | 0 | 起こさない |
| ワークシート | 実行 | 利用者が書いたSQL | 文による | 0〜 | 文による |
| 履歴・監査ログ | 停止と自動起動の設定の確認 | `SHOW WAREHOUSES` | 閲覧可能なもの | 1A | 起こさない |
| クエリ履歴 | 実行中の一覧 | `GET /v1/queries/active` | 本人またはウェアハウスの `OPERATE` | 1A | 起こさない |
| クエリ履歴 | 一覧の照会（明示的な実行） | `INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER()` | 本人のもの | 1A | 起こす |
| クエリ履歴 | プラン | 実行時に保存したプランを表示する（現在の定義で `EXPLAIN` し直すのではない）。可視性の規則（仕様書 §8.5）を当てる | 本人、または監視者・所有者 | 1A | 起こす（履歴の照会と同じ） |
| クエリ履歴 | 中断 | `SYSTEM$CANCEL_QUERY` | 本人、またはウェアハウスの `OPERATE` | 1A | 起こさない |
| クエリ履歴 | 結果を開く・プロファイル | `RESULT_SCAN`／`GET_QUERY_OPERATOR_STATS` | 本人（読むたびに再認可） | 1B | 起こす |
| テーブル詳細 | 列・ポリシー・権限 | `DESCRIBE TABLE`／`SHOW GRANTS ON TABLE` | いずれかの権限 | 0 | 起こさない |
| テーブル詳細 | Time Travel（明示的な実行） | `INFORMATION_SCHEMA.TABLE_SNAPSHOTS`／`AT(STATEMENT => …)` | `SELECT` | 1B | 起こす |
| データ一覧 | 削除済み・UNDROP | `SHOW TABLES HISTORY IN ACCOUNT`／`UNDROP TABLE` | 復元は所有者だけ | 1B | 起こさない |
| テーブル詳細 | CLONE・DROP・DDLの表示 | `CREATE TABLE ... CLONE`／`DROP TABLE`／`GET_DDL` | 仕様書 §9.6 | 1A〜1B | `GET_DDL` は起こす |
| ウェアハウス | 一覧と状態 | `SHOW WAREHOUSES` | いずれかの権限 | 0 | 起こさない |
| ウェアハウス | 作成 | `CREATE WAREHOUSE` | `CREATE WAREHOUSE` | 0 | 起こさない（`INITIALLY_SUSPENDED` でなければ作成後に起動する） |
| ウェアハウス | 実行中のクエリ | `GET /v1/queries/active`（仕様書 §9.12） | 本人または `OPERATE` | 1A | 起こさない |
| ウェアハウス | 設定の確認 | `SHOW PARAMETERS IN WAREHOUSE` | `MODIFY` | 1A | 起こさない
| ウェアハウス | 設定の変更・停止・起動・中断 | `ALTER WAREHOUSE ... SET`／`SUSPEND`／`RESUME`／`ABORT ALL QUERIES` | `MODIFY`／`OPERATE` | 1A | 起動・稼働中のサイズ変更は起こす |
| ロールとユーザー | 階層・権限・将来の付与 | `SHOW ROLES`／`SHOW GRANTS TO ROLE`／`SHOW FUTURE GRANTS IN SCHEMA` | 仕様書 §9.2〜9.3 | 0〜1A | 起こさない |
| ロールとユーザー | ユーザーと上位ロールへの付与先 | `SHOW GRANTS OF ROLE` | 対象の所有者または MANAGE GRANTS 等 | 1A | 起こさない |
| ロールとユーザー | ロールへの将来の付与 | `SHOW FUTURE GRANTS TO ROLE` | 対象の所有者または MANAGE GRANTS 等 | 1A | 起こさない |
| ロールとユーザー | 付与・取り消し | `GRANT`／`REVOKE` | 仕様書 §4.3 | 0 | 起こさない |
| ロールとユーザー | ロールの作成 | `CREATE ROLE` | `CREATE ROLE` | 0 | 起こさない |
| ロールとユーザー | ユーザーの付与を外す | `REVOKE ROLE ... FROM USER` | ロールの `OWNERSHIP` または `MANAGE GRANTS` | 0 | 起こさない |
| ポリシー | 一覧・本体 | `SHOW MASKING POLICIES`／`DESCRIBE MASKING POLICY` など | 所有者または `APPLY` | 0 | 起こさない |
| ポリシー | 割り当ての逆引き | `SHOW POLICY REFERENCES FOR POLICY ...`（削除済みの複製先を含む。権限のない人には見えない複製先の名前を返さない） | ポリシーの所有者 | 1A | 起こさない |
| ポリシー | 割り当て・解除 | `ALTER TABLE ... SET｜UNSET MASKING POLICY`／`ADD｜DROP ROW ACCESS POLICY` | 仕様書 §4.3の14 | 0 | 起こさない |
| ポリシー | 作成 | `CREATE MASKING POLICY`／`CREATE ROW ACCESS POLICY` | スキーマの `CREATE MASKING POLICY` など | 0 | 起こさない |
| ポリシー | 本体の編集 | `ALTER MASKING POLICY ... SET BODY` など | ポリシーの `OWNERSHIP` | 0 | 起こさない |
| ポリシー | DROP | `DROP MASKING POLICY` など（割り当て中は拒否） | ポリシーの `OWNERSHIP` | 1A | 起こさない |
| テーブル詳細 | ワークシートで照会 | ワークシートを開くだけ（SQLは発行しない） | ― | 1A | 起こさない |
| ワークシート | CSVで保存 | 結果のページを取り直す（読むたびに再認可。仕様書 §9.12）。時刻に依存するポリシーで保護された結果は、ページを取り直さず、受信済みの最初のストリームから保存する。切断した後は再実行が必要と表示する | 本人 | 1A | 起こさない |
| 監査ログ | 照会（明示的な実行） | `SELECT ... FROM SHIROKUMA.ACCOUNT_USAGE.*` | ウェアハウスの `USAGE` と、監査ログの閲覧権限（既定はACCOUNTADMIN） | 1A | 起こす |
| 履歴・監査ログ | 停止中で自動起動がオフのウェアハウスを起動 | `ALTER WAREHOUSE ... RESUME` | ウェアハウスの `OPERATE`（ない人には切り替えだけを出す） | 1A | 起こす |
| ログイン | サインインとセッションの開始 | Better Auth と `POST /v1/sessions`。ログインを監査ログに記録する | 本人 | 1A-07 | 起こさない |
| ログイン | ログアウト | Better Auth の `POST /api/auth/sign-out` | 本人 | 1A-07 | 起こさない |
| ログイン | CLIの承認 | 端末に表示したコードと権限の確認・承認・拒否 | 本人 | 1A-08 | 起こさない |
| ログイン | 最初の管理者の確定 | なし（セットアップ用の資格情報の検証と、ACCOUNTADMINの付与） | セットアップ用の資格情報 | 1A | 起こさない |
| ユーザー | 一覧 | `SHOW USERS` | `OWNERSHIP` または `MONITOR` | 1A | 起こさない |
| ユーザー | 外部 ID の確認 | `DESCRIBE USER` | 表示を許された利用者 | 1A | 起こさない |
| ユーザー | 作成 | `CREATE USER ... EXTERNAL_ID = (ISSUER = ..., SUBJECT = ...)`＋`GRANT ROLE ... TO USER` | `CREATE USER`、付与するロールの `OWNERSHIP` または `MANAGE GRANTS`（2文目だけが失敗したら「作成済み・付与未完了」と表示し、付与から再開） | 1A | 起こさない |
| ユーザー | 登録待ちの一覧 | `SHOW REGISTRATIONS` | `CREATE USER` | 1A | 起こさない |
| ユーザー | 登録待ちからユーザーを作成 | `CREATE USER ... FROM REGISTRATION 'reg_id'`（サーバーが保持する組を使う） | `CREATE USER` | 1A | 起こさない |
| ユーザー | 無効にする・有効にする | `ALTER USER ... SET DISABLED = TRUE｜FALSE`（最後の管理者は拒否） | `OWNERSHIP` | 1A | 起こさない |
| ファイルの取り込み | 取り込む | `POST /v1/uploads`（エッジ経由のバルク書き込み。`INSERT` と同じ認可・書き込み後の検査。監査ログには実行主体・対象のID・操作ID・結果を残す。仕様書 §8.4・§9.8） | テーブルの `INSERT` | 1A | 起こす |
| エラーの表示 | 書き込みの状態の確認 | `SHOW OPERATIONS ID = '...'` | 本人の操作 | 1A | 起こさない |

## 操作の確認（2026-12-13 採用）

- 本人は再読み込み・再ログイン後も同じ ID で状態を確認する。ブラウザには利用者 ID にひも付けて操作 ID と要求・実行条件の照合用ハッシュを保存し、取り込み時には表 ID も記録する。SQL やファイルの内容は保存しない。応答が途切れても、新しい ID で自動再送しない。再開時に元の要求が手元にない場合は、本人が再入力し、同じ ID でサーバーが一致を確認する。
- 管理者だけに `SHOW LIMITS` の2つの値と再照合の操作を表示する。対象がないときの経過時間は「該当なし」。SQL と選択中のウェアハウスを確認してから実行する。確認画面はキャンセルに初期フォーカスを置き、Esc でも戻れる。
- 状態は台帳から取得する。履歴の受信遅延や監査の `UNKNOWN` では再照合対象と決めない。

## レビューを受けて追加した画面

段階1Aで必要な次の6画面を追加し、2026-11-28に採用した。

- ログインと最初の管理者のセットアップ（[login.html](login.html)）
- ユーザーの作成と外部IDのひも付け（[users.html](users.html)）
- ファイルの取り込み（[upload.html](upload.html)）
- 権限のエラー、書き込み後の検査、停止中のウェアハウス、セッション切れ、書き込みの結果不明の表示（[errors.html](errors.html)）
- クエリ履歴と監査ログの照会前の状態（[query-history-empty.html](query-history-empty.html)、[audit-log-empty.html](audit-log-empty.html)）

Time Travel の変更一覧は[互換仕様 §7.1](../../spec/snowflake-compat.md#71-time-travel)に記載。タブを開いた時点では実行せず、「変更を照会」で取得する。

## 2-24 の採用記録

2026-12-25（日本時間）に [AIアシスタント](worksheet-assistant.html) を実装の基準として採用。通常幅の右ペイン、狭幅の縦積み、4 用途、送信範囲、コピー専用の提案、Esc とフォーカス復帰、[停止時の表示](worksheet-assistant.html#disabled) を確認した。開いた状態を示す見本であり、実装では初期状態を閉じ、質問は空欄にする。見本のエラーコード切替と固定の構造表示は、実装で直前のエラーと現在のエディターから [許可した項目](../../spec/workbench-assistant.md) に置き換える。設計レビューでの採用であり、利用者による最終受け入れは別に扱う。

## 更新の規則

- 画面を変えるときは、先にモックアップを直して採用し直してから実装する。段階2のAIアシスタント（計画2-24）のように新しい画面要素を加える場合も同じ。
- 人名・メールアドレス・数値は架空のサンプルで、実在の人物やデータではない。
- 元のデザインはデザインキャンバスで作った。このディレクトリのHTMLは、キャンバスの各画面を単独で開ける形に書き出したもの。
