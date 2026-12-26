# ShirokumaLH 専用 CLI

端末からワークベンチと同じ SQL を実行する。ロールとウェアハウスの選択、権限の付与と取り消しには `USE`、`GRANT`、`REVOKE` を使う。

## ビルドとログイン

実行には Node.js 22.13 以降が必要。リポジトリのルートでビルドすると `apps/cli/dist/cli.mjs` ができる。

```sh
pnpm install --frozen-lockfile
pnpm --filter @shirokumalh/cli build
node apps/cli/dist/cli.mjs --help
export SHIROKUMALH_URL=http://localhost:8799
node apps/cli/dist/cli.mjs login
```

接続先は `--url`、`SHIROKUMALH_URL`、`http://localhost:8799` の順に決まる。ネイティブ版の開発環境では `http://localhost:8798` を指定する。HTTP は localhost とループバックアドレスだけで使える。公開環境では HTTPS のオリジンを指定する。エッジで設定した公開 URL と接続先は一致させる。

1. `verification_uri` に表示された URL をブラウザで開き、本人のアカウントでログインする。
2. 自分の端末に表示された `user_code` を入力する。他人から受け取ったコードは入力しない。
3. 利用者名、コードと権限を確認し、承認する。CLI は交換が終わると終了する。

既定で要求する権限は `sql:read`。書き込みと管理も必要なら、次のようにすべての権限を明示してログインする。外部送信の権限は `sql:egress`。承認した範囲内でも、実行時のロールに必要な権限がなければ実行できない。

```sh
node apps/cli/dist/cli.mjs login --scope 'sql:read sql:write sql:admin'
```

## SQL の実行

```sh
node apps/cli/dist/cli.mjs -e 'SHOW ROLES'
node apps/cli/dist/cli.mjs -e 'USE ROLE ANALYST; USE WAREHOUSE WH'
node apps/cli/dist/cli.mjs --format json -e 'SELECT 42 AS answer'
node apps/cli/dist/cli.mjs --format csv --page-size 100 -f report.sql >report.csv
printf '%s\n' 'SHOW DATABASES;' | node apps/cli/dist/cli.mjs
node apps/cli/dist/cli.mjs
```

- 名前は環境に合わせて変更する。接続先と保存先が同じなら、次の呼び出しでも同じ SQL セッションを使う。同じセッションを使う CLI は同時に1つだけ起動できる。
- 入力は `-e`（`--execute`）、`-f`（`--file`、UTF-8）、標準入力、または対話。引数で入力を指定しなければ端末で対話を始める。対話では `;` で文を実行し、Ctrl+D を押すと、入力済みの文を順に実行してから終了する。末尾の未完の文は実行しない。引数はシェル履歴やプロセス一覧に残るため、機密情報を含む文にはファイルや標準入力を使う。
- 複数の文は順に実行する。途中でエラーになるとその入力の残りの文を実行しない。完了済みの変更は取り消されない。対話では次の入力を受け付け、バッチでは終了コード1で終了する。
- 対話中に Ctrl+C を押すと、応答待ちを中断し、同じ行の後続文も送信せずに終了コード130で終了する。送信済みの文はサーバーで完了する場合がある。書き込みの結果は操作 ID で確認する。
- 結果は標準出力、コード承認と操作 ID、エラーは標準エラー出力に出す。`--format` で `table`（既定）、`csv`、`json` を指定できる。CSV は文ごとに見出しを付け、NULL は空欄、空文字は `""` にする。JSON は1文なら `columns` と `rows`、取得した場合は `query_id` と `operation_id` を持つオブジェクト、複数文ならその配列を全成功後に出す。Arrow の64ビット整数と固定小数は文字列で精度を保持する。
- CSV には元の値をそのまま出力する。表計算ソフトで読み込むときは、数式の実行や長整数の丸めを防ぐため、各列をテキストとして指定する。
- ページサイズは `--page-size`（1〜65536）を指定したときだけ送る。ページを取得するたびに再認可され、途中で失敗するとその文の部分結果は出力しない。文の全ページをメモリに保持するため、大きい表では `LIMIT` などで必要な範囲に絞る。

## PAT と CI の非対話実行

パスワードやセッションを共有せずに、CI や定期実行から SQL を実行するには PAT（Personal Access Token）を使う。PAT は読み取り専用で、固定したロールと期限を持つ。値は引数や保存先に書かず、環境変数 `SHIROKUMA_PAT` だけで指定する。`SHIROKUMA_PAT` が設定されているとき、SQL の実行と `status` は保存済みセッションより PAT を優先し、SQL API へ `Authorization: Bearer` で直接提示する。

PAT の発行と失効には、対話 SQL セッションのトークンを専用の環境変数 `SHIROKUMA_SQL_SESSION_TOKEN` へ明示的に設定する。**通常の `login`（デバイス認証）が保存する `lhc.` トークンは、API の `interactiveSqlAccess` が PAT 管理を受け付けない設計なので使えない。** 発行結果には秘密のトークンが含まれるため、標準出力や標準エラーには出さず、新規の 0600 ファイルへ JSON で書き出す。既存のファイルや `-` は上書きせず拒否する。

### 対話 SQL セッションの取得手順（API の正規経路）

1. Web のログイン（メール・パスワードまたは OIDC の Better Auth Cookie セッション）を確立する。CLI の `login` のデバイス認証トークンではない。
2. Web ワークベンチと同じく、同じオリジンで Cookie と `Origin` ヘッダーを付けて `POST /v1/sessions` を呼ぶ。201 応答の `{token, session}` の `token` が対話 SQL セッションの Bearer トークン。
3. PAT を発行・失効する CLI を実行するときだけ、そのトークンを `SHIROKUMA_SQL_SESSION_TOKEN` に設定する。値は CLI の保存先へ書かず、標準出力・標準エラー・エラー文にも出さない。`lhc.`（通常の CLI login）と `lhp.`（PAT）を設定した場合は、要求を送る前に拒否する。

```sh
# Web ログイン後の POST /v1/sessions が返した token を、履歴に残さない入力で環境変数へ
read -rs SHIROKUMA_SQL_SESSION_TOKEN && export SHIROKUMA_SQL_SESSION_TOKEN
node apps/cli/dist/cli.mjs pat issue --role ANALYST --expires-in 3600 --out ./analyst-pat.json
unset SHIROKUMA_SQL_SESSION_TOKEN

export SHIROKUMA_PAT="$(node -p 'JSON.parse(require("fs").readFileSync("./analyst-pat.json","utf8")).token')"
node apps/cli/dist/cli.mjs --format json -e 'SELECT 42 AS answer'
node apps/cli/dist/cli.mjs --format json -f report.sql
printf '%s\n' 'SELECT 1;' | node apps/cli/dist/cli.mjs --format json
unset SHIROKUMA_PAT
```

- `--role` は必須で、`--expires-at`（Unix ミリ秒）または `--expires-in`（秒）の期限も必須。送信する JSON は `{role, expires_at, purpose: "read"}`。`--out` のファイルは新規作成だけで、権限は 0600。発行後の標準エラーには ID だけを表示する。
- `SHIROKUMA_PAT` 利用時は対話用の SQLite 保存先を開かず、排他ロックも取らない。同じ接続先・保存先を指定した複数の CLI を並行実行できる。ただし `SHIROKUMA_PAT` は読み取り専用のため、書き込みや `resume` は拒否される。書き込みには `login` のセッションを使う。
- `login` と `logout` は保存済みの対話セッションを使う。`pat issue` と `pat revoke` は `SHIROKUMA_SQL_SESSION_TOKEN` だけを使い、保存先もロックも参照しない。`SHIROKUMA_PAT` を設定していても管理操作には使わない。`DELETE /v1/pats/:id` は `pat revoke PAT_ID`。
- 対話 SQL セッション用の環境変数が未設定のときは、通常の `login` では発行できないことと上記の取得手順を標準エラーへ説明して終了コード 1 になる。通常 `login` 後に管理コマンドを実行しても同じ。
- CI では `-e`、`-f`、標準入力のいずれかで入力を渡す。非対話ではプロンプトを出さない。成功は終了コード 0、SQL や認証の失敗は 1、対話中の Ctrl+C は 130。エラーは標準エラーへ `コード (HTTP 状態) query_id: ...` の形で出し、PAT や SQL、サーバー本文は表示しない。
- 失効・期限切れの PAT は次の文とページ取得を拒否し、`SESSION_EXPIRED SHIROKUMA_PAT が無効か期限切れです。` で終了する。途中まで取得した結果は出力しない。

## ステージへの転送

内部ステージでは `PUT` と `REMOVE` に `sql:write` とステージの `WRITE`、`LIST` と `GET` に `sql:read` と `READ` が必要。管理者は先に `READ` を付与し、取り消すときは `WRITE` から取り消す。外部ステージでは `USAGE` で `LIST` と `COPY INTO` の読み取りができる。

現在のスキーマに内部ステージ `LOAD_ST` があり、ダウンロード先のディレクトリが存在する場合の例。

```sql
PUT 'file:///tmp/orders.csv' @LOAD_ST/in AUTO_COMPRESS=FALSE;
LIST @LOAD_ST/in/ PATTERN='.*[.]csv$';
GET @LOAD_ST/in/orders.csv 'file:///tmp/download/';
```

- 1文で1ファイルを転送する。自動圧縮は行わない。PUT は指定したプレフィックスの下に元のファイル名で保存する。GET ではファイル名か既存のディレクトリを指定する。上書きには `OVERWRITE=TRUE` が必要。
- **署名付きURLは発行から15分間、発行後にロールや権限を取り消しても有効。** 対象ファイルと HTTP メソッドは固定され、期限までは同じ操作に再使用できる。CLI は URL を表示しない。
- `REMOVE` はプレフィックスで対象を選ぶ。完全一致で削除する例は `REMOVE @LOAD_ST/in/ PATTERN='^in/orders[.]csv$'`。同じ条件で先に `LIST` して対象を確認できる。転送と削除は操作 ID による再送の対象外。中断時は `LIST` で保存先を確認する。
- サーバーの監査は署名発行までを記録する。直接転送の完了は CLI の `UPLOADED`／`DOWNLOADED` とバイト数で確認する。

### ステージからテーブルへの取り込み

実行には `sql:write`、ウェアハウスの `USAGE`、表の `INSERT`、内部ステージの `READ` または外部ステージの `USAGE` が必要。名前付きの File Format を使う場合はその `USAGE` も必要。次の例では、選択中のスキーマに `ORDERS` があり、CSV の先頭行に列名があるものとする。

```sql
USE WAREHOUSE WH;
COPY INTO ORDERS FROM @LOAD_ST/in
  FILES = ('orders.csv')
  FILE_FORMAT = (TYPE = CSV PARSE_HEADER = TRUE)
  MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE
  ON_ERROR = ABORT_STATEMENT;
SELECT FILE_NAME, STATUS, ROW_COUNT, ERROR_COUNT, QUERY_ID
  FROM INFORMATION_SCHEMA.LOAD_HISTORY
  WHERE TABLE_NAME = 'ORDERS' ORDER BY LAST_LOAD_TIME DESC;
```

取り込み済みの同じファイルは64日間スキップする。全件スキップなら結果は0行。応答を受け取れなかったときは、保存済みの操作 ID で再送する。`FORCE=TRUE` は意図的に再取り込みするときだけ使う。[エラー処理、対応書式、復旧の説明](../../docs/measurements/1b-05-copy.md)も参照。

## 書き込みの結果を確認する

書き込みには送信前に UUIDv7 を作り、操作 ID と要求の照合用ハッシュを保存する。呼び出し側で用意する場合は1文に対して `--operation-id` を指定する。実行文と結果の値は保存しない。

```sh
node apps/cli/dist/cli.mjs --operation-id "$ID" -f insert.sql
node apps/cli/dist/cli.mjs status "$ID"
node apps/cli/dist/cli.mjs resume "$ID" -f insert.sql
```

上の `ID` は初回の UUIDv7。自動採番した場合は標準エラー出力の `operation_id` を使う。

1. 応答が途切れたら `status` で `SHOW OPERATIONS` を実行し、状態と次の操作を確認する。元の書き込みは自動送信しない。
2. `COMMITTED` ならすでに確定している。`WAIT` なら待って再照会し、`ASK_ADMIN` なら管理者に操作 ID を伝える。
3. 再送が必要なら、同じ接続先と保存先で `resume` に元の ID と SQL 1文を渡す。受付を確認できない場合も新しい操作 ID を作らない。再ログイン後は利用者、ロール、ウェアハウス、データベース、スキーマ、タイムゾーン、日時・バイナリの入出力書式を元に戻す。初回の記録がない場合や内容が違う場合、`resume` は送信前に停止する。

## ログアウトと保存先

```sh
node apps/cli/dist/cli.mjs logout
```

サーバーでトークンの失効を確認してからローカルのトークンを削除する。通信に失敗した場合は `logout` を再実行する。Web のログアウトとは独立している。再ログインが成功すると同じ保存先・接続先の以前のトークンは失効する。

保存先は `SHIROKUMALH_HOME` または `~/.shirokumalh`。接続先ごとに SQLite ファイルを作成する。トークンは有効期間内に利用できる機密情報で、ファイル内では暗号化されない。POSIX 環境では本人だけが使えるディレクトリ（0700）とファイル（0600）を使う。書き込みの照合記録はログアウト後も保持する。`SHIROKUMA_PAT` と `SHIROKUMA_SQL_SESSION_TOKEN` の値はこの保存先にも書き出さない。

[端末の認可・検証手順](../../docs/measurements/1a-08-cli.md)も参照。
