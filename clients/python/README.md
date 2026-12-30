# ShirokumaLH Python クライアント

Python 標準ライブラリと `pyarrow` だけで動く DB-API 2.0 クライアントです。HTTPS の Arrow IPC API
（`POST /v1/sql`）と、対話デバイス認証・PAT の入口を使います。接続先は HTTPS、または開発用の
ループバック（`http://localhost`、`http://127.0.0.1`、`http://[::1]`）だけを指定できます。
環境変数・設定ファイルは読みません。HTTP リダイレクトは追従しません。

リバースプロキシ配下では `lh.connect("https://example.org", token=token, path_prefix="/proxy/lake")`
のように接頭辞をオリジンと分けて指定します。SQL・後続ページ・認証の各リクエストに適用されます。
接頭辞は英数字と `._~-` からなるパス要素を `/` で区切り、単独の `.` や `..` は使えません。

## ローカルインストール

リポジトリのルートでPython 3.11以上の仮想環境を有効にして実行します。PyPIへの公開は不要です。

```sh
python -m pip install ./clients/python
# DataFrame・NotebookとSQLAlchemy 1.4の方言も使う場合
python -m pip install './clients/python[frames,notebook]' ./clients/bi
```

インストール後は PYTHONPATH の設定は不要です。フレーム取得は
`cursor.execute_batches(sql, page_size=256)` の後に
`fetch_arrow_batches()`、`fetch_pandas_batches()`、`fetch_polars_batches()` のいずれかで行います。結果を別の形式でも読むときはクエリを再実行してください。
[Nativeの分析例](../../samples/quickstart/README.md)では一時環境に両パッケージを導入します。

## 使い方

```python
import shirokumalh as lh

# 既存の対話 SQL セッションの Bearer トークン、または PAT をそのまま渡す。
conn = lh.connect("http://localhost:8799", token=token)
try:
    cur = conn.cursor()
    cur.execute("SELECT 1 AS answer")
    print(cur.query_id)
    table = cur.fetch_arrow_table()  # pyarrow.Table
    print(cur.fetchall())            # [(1,)]
finally:
    conn.close()
```

`PYTHONPATH=clients/python` で import できます。標準の DB-API 属性とメソッド
（`apilevel="2.0"`、`threadsafety=2`、`paramstyle="qmark"`、`connect`、`Connection`、`Cursor`、
`description`、`rowcount`、`fetchone`/`fetchmany`/`fetchall`、`executemany`、`close`、コンテキスト
マネージャ）を備えています。文はサーバー側で自動コミットされるため、`commit()`/`rollback()` は
何もしません。`?`、`%s`、`%(name)s` のパラメータは文字列・コメントの外側だけで SQL リテラルに
変換します。

### ページングと長い結果

```python
conn = lh.connect(url, token=token, page_size=1000)
cur = conn.cursor().execute("SELECT ...")       # page_size を送る
# cursor.page_size = 500 または execute(..., page_size=500) でも指定できる
table = cur.fetch_arrow_table()                 # x-shirokuma-next-page を順に取得して結合
```

`fetch_arrow_table()` は全ページを読み終えてから 1 つの `pyarrow.Table` を返します。続きの
ページは同じ接続先の相対パスだけを、同じ Bearer トークンで取得します。ページのクエリ ID、
順序、スキーマ、Arrow ストリームの終端が一致しなければエラーにします。

### 型

Arrow IPC の論理型をそのまま保持します。`fetch_arrow_table()` は高精度数値（`decimal128`）、
NULL、日時とタイムゾーン、`BINARY`、`VARIANT`（JSON テキスト）、固定長リストなどを
`pyarrow` の型で返します。行取得（`fetchall()` など）では `pyarrow` の Python 変換に従い、
`Decimal`、`datetime`、`date`、`bytes`、`None`、`dict`/`list` などを返します。制御プレーンの
JSON 結果（`SHOW`・`DESCRIBE` など）も Arrow の型付きテーブルに変換します。

### エラーとクエリ ID

すべての例外は `lh.Error` を継承し、サーバーのエラーは `lh.DatabaseError` の適切なサブクラス
（`ProgrammingError`、`OperationalError`、`DataError`、`IntegrityError`、`InternalError`、
`NotSupportedError`）になります。例外は `code`、`sqlstate`、`message`、`status`（HTTP
ステータス）、`query_id` を持ちます。`query_id` は応答本文の値を優先し、なければ
`x-shirokuma-query-id` ヘッダー、それもなければ `None` です。`cursor.query_id` にも最後に
受け取ったクエリ ID を保持します。

### キャンセル

`POST /v1/sql` の JSON には、文ごとに新しい小文字 UUIDv4 の `client_request_id` を追加します
（利用者の SQL・`executemany` の各文・内部のキャンセル文を含む）。`conn.execute` 経由でも
`cursor.client_request_id` で送信した値を確認できます。

```python
# 別スレッドで実行中の cursor.cancel() は、既知の query_id がなければ
# GET /v1/queries/active の queries[] から client_request_id が厳密一致する
# 1 件だけを探し、その query_id に SELECT SYSTEM$CANCEL_QUERY('<query_id>') を送る。
# 実行スレッドには QUERY_CANCELLED と query_id が返る。
accepted = cursor.cancel()
```

- 応答の `x-shirokuma-query-id`（またはエラー本文）でその文の `query_id` を直接取得済みなら、
  その ID を使ってキャンセルします。
- 一致する `client_request_id` が 1 件だけならその 1 件だけをキャンセルします。他ユーザーの文や
  同じ `QUERY_TAG` の無関係な文は、たとえそれが唯一に見える文でもキャンセルしません。
- 一致が複数（曖昧）、旧サーバーで `client_request_id` が返らない、待機中に文が変わった場合は
  キャンセルを送らず `OperationalError`（`AMBIGUOUS_CLIENT_REQUEST_ID` /
  `CLIENT_REQUEST_ID_UNSUPPORTED` / `CANCEL_TARGET_CHANGED`）にします。`cancel_timeout`
  （既定 10 秒）までに対象が現れなければ `CANCEL_TARGET_NOT_FOUND` にします。
- 待機中にカーソル／接続が閉じられた場合はローカル待機を中断して `InterfaceError` にします。
  実行中の文が先に終了して `query_id` も得られなかった場合は `False` を返します。
- 利用者の `QUERY_TAG` は読み書きしません。`ALTER SESSION` は送りません。
- すでに終了したクエリに既知の `query_id` で `cancel()` した場合や、実行中の文がない場合は
  `False` を返します。

### 対話デバイスログイン

```python
token = lh.login(url, scope="sql:read", show=print)  # 端末に URL と user_code だけを表示
conn = lh.connect(url, token=token)
lh.logout(url, token)
```

`lh.login()` は `/v1/cli/device` → `/v1/cli/token` の RFC 8628 フローを実行します。
`device_code` と発行トークンは表示・ログ出力しません。`show` を省略すると標準エラーへ
`verification_uri`、`user_code`、`scope` を表示します。`lh.connect(url)`（`token` 省略）は
同じログインを実行してから接続します。`sleep` を差し替えられるため、試験でも待機なしで
確認できます。

### PAT

```python
# 対話 SQL セッションの Bearer トークンで、読み取り専用 PAT を発行する。
pat = lh.create_pat(url, session_token, role="ANALYST", expires_at=unix_ms, purpose="read")
# -> POST /v1/pats  JSON {"role","expires_at","purpose":"read"}  (201 {"token","id",...})

# PAT は SQL API へ Authorization: Bearer で直接提示する。
conn = lh.connect(url, token=pat["token"])

# 失効は DELETE /v1/pats/:id。
lh.revoke_pat(url, session_token, pat["id"])
```

`Connection.create_pat(...)` と `Connection.revoke_pat(...)` も同じ操作を行います。
`expires_at` は Unix ミリ秒の整数（または `datetime`）です。用途は `"read"` だけを受け付けます。

PAT を発行・失効できるのは**対話 SQL セッションの Bearer トークン**だけです。デバイスログイン
（`lh.login()`）が発行する `lhc.` トークンや既存の PAT は、SQL の実行には使えても
`POST /v1/pats` では拒否されます（401）。自動化・CI 用の資格情報が欲しい場合は、対話 SQL
セッションで PAT を発行してから PAT を Bearer として直接使います。

## 試験

```sh
PYTHONPATH=clients/python python3 -m pytest -q clients/python/tests
```

試験はローカルのループバックだけで動く独立した HTTP 契約サーバーを使い、外部サービスには
接続しません。DB-API、型、長い結果、ページング、エラーとクエリ ID、PAT、対話デバイス
ログイン、キャンセルを確認します。

## Experimental single-writer table session

Use a private development schema, one writer and one dedicated connection. The target must be a simple unprotected table with retained statement history. Use the yielded handle for **all** SQL inside the block.

```python
with conn.transaction("sales") as tx:
    tx.execute("UPDATE sales SET units=? WHERE id=?", (12, 17))
    tx.execute("DELETE FROM sales WHERE id=?", (18,))
    rows = tx.execute("SELECT * FROM sales ORDER BY id").fetchall()
    tx.commit()
```

The handle accepts simple UPDATE, DELETE, INSERT INTO and SELECT * on the named table. Use parameters for values. A separate CTAS work table holds edits. Explicit rollback or leaving without committing discards the edits. A failed statement aborts the session. Commit rewrites the whole target using INSERT OVERWRITE, so row identities and downstream Stream images can change even for unchanged rows. Allow for the cost of a full copy.

This is a client-side API. Direct connection and cursor statements retain server autocommit behavior. The snapshot checks detect prior drift but cannot protect against writes racing the final overwrite. Do not share the connection or allow concurrent writers. On an uncertain result, inspect the operation identified by `tx.operation_id` before resolving the retained work table. A process crash can leave work tables behind.

## 大量の結果を順に処理する

```python
with conn.cursor() as cur:
    cur.execute_batches("SELECT * FROM sales", page_size=65536)
    for batch in cur.fetch_arrow_batches():
        print(batch.num_rows)
```

通常の `execute` は全件を保持します。`execute_batches` は後続ページを必要時に取得します。
行単位なら `fetchmany(1000)` を繰り返せます。取得方法は結果ごとに一つだけ選びます。
バッチの保存や `fetchall()` はメモリを消費します。後続ページのエラーは反復中にも発生します。
カーソルを閉じるか再実行すると前の反復は無効です。サーバー側での結果生成は先に完了します。

必要に応じて `pip install pandas polars` で追加し、上例の取得部分を
`cur.fetch_pandas_batches()` または `cur.fetch_polars_batches()` に変更します。
Pandas は ArrowDtype を使用します。時差が混在する列は UTC 時刻とオフセット分の
構造体（`__lh_utc_us` と `__lh_offset_minutes`）で渡します。
Polars では最上位列の固定時差（例 +05:45）もこの構造体に変換します。

## ローカルの小口INSERTをまとめる

専用の自動コミットカーソルと、入力元ごとに固定した非公開のSQLiteファイルを使う。例の入力は一意のイベントキーと、表の列順に並べた値の組。

```python
from shirokumalh.batch import InsertQueue

queue = InsertQueue(path, cursor, "CD.S.EVENTS", scope="source-v1", size=32, wait_ms=100)
try:
    queue.poll()
    for key, values in events:
        queue.add(key, values)
    queue.flush()
finally:
    queue.close()
```

- 件数到達時または最古の行の待ち時間を過ぎた後の add / poll で送信する。入力が途切れる場合は同じスレッドのタイマーから poll を呼ぶ。バックグラウンド送信はしない。close は送信しない。
- 送信前に値と操作IDを永続化。プロセス再起動後は同じ接続先・スコープ・表で開き、poll で中断分を再開する。入力も同一キーで再配信できる。キーの値を変更すると拒否される。確定競合時のみ新IDで1回再試行し、結果不明・期限切れではIDを維持して例外を返す。
- 単一実行者、固定の表定義・接続主体を前提とする。行データと送信済みキーは平文で残る。表再作成やファイル消失、サーバー側の操作履歴期限超過をまたぐ重複防止は保証しない。ファイルをリポジトリに含めないこと。

### 低頻度入力と台帳の整理

入力を別スレッドから渡す場合は、カーソルを作成したスレッドで `queue.consume(inbox)` を呼ぶ。`inbox` は標準ライブラリの `queue.SimpleQueue` で、要素は `(key, values)`、終端は `None`。呼出しは終端までブロックし、最古の未送信行の残り待ち時間で入力待ちを打ち切って送信する。再起動時も元の登録時刻を使う。終端では残りを送信し、今回の送信行数を返す。待ち時間は送信を開始する目安で、応答期限ではない。入力キュー自体はメモリ上にあるので、SQLiteへの登録前に停止した場合に備えて入力元から再配信できるようにする。

非稼働時に `queue.compact()` を呼ぶと、確認済みの行から操作IDと登録時刻を除き、32バイトを超えるSQL値の文字列をSHA-256ダイジェストに置き換える。短い値とイベントキーは残る。未確認の行・操作IDは変更しない。戻り値は今回整理した件数。SQLiteのVACUUMが一時領域と排他時間を使うため、送信ごとには実行しない。キー数に応じたファイル増加は続く。

### Rejected INSERT batches

Use a single consumer per file. If the **first** execution returns
`SYNTAX_ERROR`, `OBJECT_NOT_FOUND` or `INVALID_PARAMETER_VALUE`, the queue
stops at that batch. After checking the input, call
`queue.correct_rejected(key, corrected_row)` (the original row is also valid
after fixing the destination), or explicitly abandon one event with
`queue.discard_rejected(key)`. Then call `queue.flush()`. The remaining rows
retain FIFO order and are batched under a new operation ID. Discard removes
the local key, so do not feed it again. These APIs refuse acknowledged or
uncertain events, including validation errors received on replay. Keep the
original queue for reconciliation after timeout or ID expiry.
