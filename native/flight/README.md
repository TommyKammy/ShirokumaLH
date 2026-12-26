# Native Flight SQL sidecar (3C-03)

Independent Go module for the native-only Arrow Flight SQL sidecar. It listens
only on `127.0.0.1` and forwards SQL/metadata requests to a fixed local Native
edge HTTP base URL.

## Start

```sh
cd native/flight
go run . -listen 127.0.0.1:28815 -edge http://127.0.0.1:<edge-port>
```

Optional flags:

- `-page-size N`（既定 `10000`、`0` で `page_size` を送らない。1〜65536）
- `-listen` は `127.0.0.1:<port>` のみ受け付ける
- `-edge` は資格情報・パス・クエリを含まないループバック URL のみ受け付ける

## Contract

- すべての Flight RPC は gRPC metadata の `authorization: Bearer <PAT>` を要求し、
  毎回 edge の `GET /v1/session` で PAT を照合する。結果はキャッシュしない。
  `ClosePreparedStatement` はローカルなハンドル解放だけを許可するが、所有 PAT の
  ハッシュ照合は行う（失効・期限切れ後の後片付けのため）。
- SQL は `POST /v1/sql`（`{"sql":...,"page_size":...}`）へ同じ Bearer PAT で転送する。
  制御プレーンの JSON 結果は Arrow に変換し、Arrow IPC ストリームはスキーマ・
  フィールドメタデータ（`shirokuma.logical_type` を含む）を保って中継する。
- 結果ページは `x-shirokuma-next-page` の相対 URL のみを受け入れ、ページごとに
  同じ PAT で `GET /v1/query-results/...` を呼び直して再認可する。外部 URL 等は拒否する。
- 実行は `DoGet` 時まで遅延する。`POST /v1/sql` の本文には文ごとに新しい小文字 UUIDv4 の
  `client_request_id` を付け、`CancelFlightInfo` / `CancelQuery` または gRPC context の
  中断時は `GET /v1/queries/active` の `queries[]` から同じ `client_request_id` が厳密に
  1件だけ一致する `query_id` を取り、その1件だけを `SELECT SYSTEM$CANCEL_QUERY('<query_id>')`
  で中止する。一致なし・複数一致・旧サーバーでは無関係な文を中止せず、明示エラーにして
  ローカル待機を打ち切る。ユーザーの `QUERY_TAG` は上書きしない。
- メタデータは `SHOW DATABASES` / `SHOW SCHEMAS IN ACCOUNT` /
  `SHOW TABLES IN ACCOUNT` / `SHOW VIEWS IN ACCOUNT` / `DESCRIBE ...` を使い、
  ウェアハウスを起こさない。テーブルスキーマは DESCRIBE の論理型から Arrow 型へ変換する。
- PAT、SQL 本文、edge 応答本文の秘密値はログ・エラー・保存ハンドルに残さない。
  ハンドルはランダムで PAT の SHA-256 に結び付ける。

## Tests

```sh
cd native/flight
go test -count=1 ./...
cd tests
"$SHIROKUMA_TEST_PYTHON" -m pytest -q test_flightsql.py
```

`tests/mock_edge.py` はリポジトリ本体に依存しないモック HTTP edge で、
PAT 発行・失効・期限切れ、SQL 結果、ページ、監査、実行中クエリの中断を模擬する。
`tests/test_flightsql.py` は実 `adbc_driver_flightsql.dbapi` から型・メタデータ・
ページング・中断・失効・権限変更を確認する。
