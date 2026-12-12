# 1A-06 監査ログとクエリ履歴

## 監査イベントの流れ

SQL・Web・MCP・CLI の入口でログイン、セットアップ・管理者の復旧、文の実行を記録する。付与・取り消しと管理者再照合には専用のイベント種別を付ける。履歴の単位は要求であり、同じ操作 ID の再送は別のイベントとして残る。配信の再試行は同じイベント ID を使う。経路のうち SQL 入口の Web・CLI はクライアントの自己申告で、認可には使わない。

- [入口の処理](../../apps/edge/src/audit.ts)でリテラルとコメントを取り除き、資格情報の指定や字句の判別に不安がある文は全体を伏せる。未加工の例外や認証情報を監査の送信待ちキューに入れない。エラーはコードで記録する。タグは安全な文字と長さに制限する。
- 応答前に Account DO またはネイティブ版のアカウント用 SQLite へ保存する。送信単位は最大64件、約512 KiB。送信中の区切りを永続化し、成功応答を受け取った範囲だけを削除する。送信先が停止している間はキューが増えるため、ディスク使用量と再送の失敗を監視する。
- ネイティブでは内部専用の `POST /v1/audit` が Iceberg に追記する。文の実行に使うエンジンと同じカタログを設定する。外部からこのポートへ接続させない。`AUDIT_ENGINE_URL` の既定値は共有エンジンの `ENGINE_URL`。`ENGINE_COMMAND` で個別に起動する場合は監査送信用に常駐するエンジンの URL を明示する。
- Cloudflare ではアカウント専用の Pipelines ストリームを `AUDIT_PIPELINE` にバインドし、`AUDIT_NAMESPACE` に `audit_` と小文字16進32桁を指定する。[イベントの定義](../../crates/engine/src/audit.rs)に合わせ、同じ名前空間の `events` を Iceberg の出力先にする。時刻は Unix ミリ秒。未設定時は送信を保留し、履歴の照会は失敗する。Wrangler の契約試験は開発用の `ENGINE_URL` を使い、ネイティブとは別の名前空間で実行する。
- 読み取り前にキューを書き出し、書き出しを待った後に権限を再確認する。Pipelines が受理した時点から Iceberg への反映までには遅延がある。同じ内容・イベント ID の再配信はビュー側でも重複を除く。処理の確定と監査キューの追記は別の操作であり、両者の間の異常終了は検出できない。

## SQL からの利用

```sql
SELECT QUERY_ID, USER_NAME, ROLE_NAME, WAREHOUSE_NAME, START_TIME, END_TIME,
       QUERY_TAG, QUERY_TEXT, EXECUTION_STATUS, ERROR_CODE, BYTES_SCANNED
FROM SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY ORDER BY END_TIME DESC LIMIT 20;

SELECT EVENT_TYPE, USER_NAME, ROUTE, EXECUTION_STATUS
FROM SHIROKUMA.ACCOUNT_USAGE.LOGIN_HISTORY ORDER BY END_TIME DESC;

SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 20));
SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_USER(USER_NAME => 'ANALYST'));
SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY_BY_WAREHOUSE(WAREHOUSE_NAME => 'WH'));
```

`ACCOUNT_USAGE` の4ビュー（上記2つと `GRANTS_TO_ROLES`、`GRANTS_TO_USERS`）には ACCOUNTADMIN が必要。付与・取り消しは失敗も含むため、成功した変更だけを調べるときは `EXECUTION_STATUS = 'SUCCESS'` で絞る。

表関数は過去7日間。本人のユーザー ID、MONITOR を持つウェアハウスの ID で絞り、ACCOUNTADMIN・MONITOR EXECUTION には全員の履歴を返す。件数の既定は100、範囲は1〜10000。オブジェクトを同名で作り直しても ID は引き継がない。スキャン量を測定できないときは NULL。

`INFORMATION_SCHEMA` の8ビューはカタログと有効なロールから読める行を組み立ててウェアハウスに渡す。システムビューと履歴は直接の読み取りに限定し、CTAS、所有者権限のビュー、書き込み、保存ページからの再取得には使えない。

## 本番確認の範囲

2026-12-12 に [Cloudflare の料金表](https://developers.cloudflare.com/basin-pipelines/platform/pricing/)を確認した。Workers Paid で取り込みは無料、SQL 変換・出力はそれぞれ月50 GBまでを含む。超過時は変換が 0.04 米ドル/GB、Iceberg 出力が 0.06 米ドル/GB。R2 とカタログは別に見積もる。今回は有料リソースを作成しない。実ストリームの設定・デプロイは1A-10、本番での費用と反映遅延の測定は1A-11で扱う。

## プロファイルとプランの開示

```sql
SELECT QUERY_ID, QUERY_PLAN, PROFILE, BYTES_SCANNED, ERROR_CODE, ERROR_MESSAGE
FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY(RESULT_LIMIT => 100))
WHERE QUERY_TAG = 'profile.nested.1a06';
```

通常の SELECT では、エンジンが実行した物理プランを先頭から深さ優先で記録する。演算子名は許可リストに限定し、式、リテラル、オブジェクト名、ファイルパス、例外の原文は保存しない。プロファイルは最大6 KiBで、長いプランでは外側の演算子を優先する。

- `QUERY_PLAN` は演算子と深さ、`PROFILE` はそれに加えて取得できた行数とスキャン量を返す。Iceberg のスキャン量は、読み取った Arrow 列のバッファの合計バイト数。圧縮されたファイルのサイズや請求対象の通信量には使えない。測定できないとき、全体を記録できないとき、開示できない部分があるときの合計は NULL。
- Secure View の内側にはビュー、ポリシーの内側には適用された行アクセス・マスキングポリシーのオブジェクト ID と所有ロール ID が対応する。閲覧時にも同じ組が有効で、外から内まで全所有ロールが有効な範囲を表示する。ロールの取り消し、所有権の移転、削除・同名での再作成を区別する。権限のない境界には `Protected` とだけ表示する。履歴の閲覧権だけでは開示しない。
- 保護された SELECT の実行エラーは、履歴には全所有者向けの固定の分類と、それ以外向けの保護メッセージを用意する。実行中に返すエラーは実行者の権限で判定する。制御文や解析段階のエラーはコードを用い、未加工の SQL やエラーを再掲しない。
- 初回のストリーム、ページ、MCP に内部の計測用ヘッダーを公開しない。直接参照した表の版情報は維持し、ビュー内部やポリシーのマッピング表を除く。書き込みと CTAS では、過去の台帳の再生に用いる束縛にプロファイル用の情報を追加しない。

### 再現手順

`bash scripts/contracts.sh` で両ターゲットに共通の契約試験を流す。[監査](../../apps/edge/test/insert-contract/audit.mjs)では権限の変更、管理者の復旧、資格情報の除去と再起動後の履歴を確認する。[可視性](../../apps/edge/test/insert-contract/profile.mjs)ではテーブル、行アクセス、マスキング、Secure View を別のロールに所有させる。実行者、監視者、内側のポリシーだけを所有する監視者、すべての境界を所有する監視者で同じ履歴を照会し、ロールを取り消した後、再付与した後、ビューの所有権を移した後にも照会する。
