# ShirokumaLH HTTPS ADBC ドライバ

ShirokumaLH の Edge SQL API（HTTPS）を Arrow-native に扱う独立・軽量の ADBC
ネイティブドライバです。標準の `adbc_driver_manager` からロードできます。
ネイティブ版の Flight SQL アダプターや Cloudflare 用ビルドとは分離しており、
このディレクトリだけで独立した Cargo workspace としてビルドします。

## 接続

`uri` に Edge の URL、`token` に PAT（`Authorization: Bearer <PAT>`）を渡します。
PAT は SQL API・ページ取得・メタデータ照会の各リクエストに毎回提示し、クライアント側で
セッションや結果をキャッシュしません。そのため PAT の失効・期限切れは次の文または
次のページ取得からエラーとして反映されます。

```python
from adbc_driver_manager import dbapi

conn = dbapi.connect(
    driver="/usr/local/lib/libadbc_driver_shirokumalh.dylib",  # Linux は .so
    uri="https://your-shirokuma-edge.example",
    db_kwargs={"token": pat},
)
cur = conn.cursor()
cur.execute("SELECT * FROM ANALYTICS.PUBLIC.TYPED")
table = cur.fetch_arrow_table()  # pyarrow.Table
conn.close()
```

`driver` は共有ライブラリのパス、または下記の TOML マニフェストのパスを指定します。
標準のドライバー解決を使う場合は、ライブラリ名を `adbc_driver_shirokumalh` とすると
エントリポイント `AdbcDriverShirokumalhInit` が自動で選ばれます（別名
`AdbcDriverInit` もエクスポートします）。

### オプション

| キー | 場所 | 既定 | 説明 |
|---|---|---|---|
| `uri` | database | 必須 | `http://` または `https://` の Edge URL。認証情報・query・fragment 付きは拒否 |
| `token` | database | 必須 | PAT。Bearer ヘッダーにのみ使用し、エラーや get_option には返さない |
| `page_size` | database / connection / statement | `10000` | 1〜65536 行。SELECT に `page_size` を付けてページ保存させ、`x-shirokuma-next-page` を追跡 |

Python では `db_kwargs={"token": pat, "page_size": "2"}`、またはカーソル作成時の
`adbc_stmt_kwargs={"page_size": "2"}` で指定できます。

### 型・メタデータ・ページ・中断・エラー

- **型保持**: エンジンの Arrow IPC ストリームは型・スキーマメタデータ・フィールド
  メタデータ（`shirokuma.logical_type` など）を変換せず保持します。制御プレーンの
  JSON 結果はコア型（`text` / `int` / `bool` / `timestamp`）と実サーバーが返す
  SQL 型名の両方に対応します。`VARCHAR`、`INTEGER`、`BIGINT`、`BOOLEAN`、
  `DOUBLE`、`TIMESTAMP[_LTZ|_NTZ|_TZ]`、`DATE`、`TIME`、`BINARY`、および
  固定小数 `NUMBER(p,s)` / `DECIMAL(p,s)` を Arrow の対応型へ変換し、固定小数は
  文字列・数値とも十進文字列をそのまま精度を落とさず Decimal128 にします。
  int/timestamp の十進文字列（JS の安全整数外を含む）も受け付けます。
- **メタデータ**: `get_info`、`get_table_types`、`get_objects`、`get_table_schema`、
  `get_statistic_names`、`get_statistics` に対応します。オブジェクト一覧は
  `SHOW DATABASES` / `SHOW SCHEMAS IN ACCOUNT` / `SHOW TABLES IN ACCOUNT` /
  `SHOW VIEWS IN ACCOUNT` / `SHOW COLUMNS IN ACCOUNT` を、テーブルスキーマは
  `SHOW COLUMNS IN TABLE` を使うため、メタデータ取得でウェアハウスを起動しません。
- **ページ**: 最初の応答の `x-shirokuma-next-page` を同じサービスの相対リンクとして
  検証し、Bearer を付けてページを取得してスキーマ一致を確認しながら連結します。
  別オリジンや `/v1/query-results/` 以外のリンクは拒否します。
- **中断**: 各 `POST /v1/sql` の JSON に文ごとの新しい小文字 UUIDv4 の
  `client_request_id` を付けます。キャンセル時は `GET /v1/queries/active` の
  `queries[]` で `client_request_id` が厳密一致する1件だけを探し、その `query_id` に
  `SELECT SYSTEM$CANCEL_QUERY('<id>')` を発行します。応答でその文の `query_id` を
  直接取得済みならそちらを利用します。`cursor.adbc_cancel()` と `conn.adbc_cancel()`
  に対応し、共有 PAT の並列文でも他の文をキャンセルしません。セッションの
  `QUERY_TAG` は変更しません。旧サーバーで `client_request_id` が無い場合、一致が
  複数ある場合、一致しない場合は誤キャンセルせず明示エラーにし、実行側はローカル待機を
  打ち切ります（サーバーがキャンセルを返せば `QUERY_CANCELLED`、SQLSTATE `57014`）。
  キャンセル失敗直後に接続・カーソルを閉じても、中断した実行が完了してから閉じられる
  よう状態を確認します。
- **エラー**: サーバーの `code`、`sqlstate`、`message`、`query_id` を保持します。
  `query_id` は ADBC エラーメッセージの `(query_id=...)`、ADBC の詳細メタデータ、
  SQLSTATE フィールドに反映します。本文に無い場合は
  `x-shirokuma-query-id` ヘッダーから補います。
- **PAT 失効**: 各リクエストで最新の Bearer をサーバーに提示するため、失効・期限切れの
  PAT では次の文・メタデータ照会・未取得ページが失敗します。トークンはログ・エラー・
  URL に含めません。

### 対応範囲と制限

単文の自動コミットのみです。`commit`/`rollback` は成功する no-op、autocommit オプションは
受け付けます。カタログ・スキーマの接続オプション（`CurrentCatalog`、`CurrentSchema`）の
取得・設定は未対応です。テーブルは完全修飾名で指定してください。
バインドパラメータ、`execute_update` の書き込み系インジェスト、Substrait、
パーティション実行、`read_partition`、`execute_schema` は明示的に
`NOT_IMPLEMENTED`／`NotSupported` を返します。HTTP リダイレクトは追従しません。

## ビルド

Rust 1.88 以上（edition 2024）が必要です。TLS は `rustls`（OS のネイティブルート）を
使い、OpenSSL には依存しません。

```sh
cd clients/adbc
cargo build --release --locked
# macOS: target/release/libadbc_driver_shirokumalh.dylib
# Linux: target/release/libadbc_driver_shirokumalh.so
```

デバッグビルドは `cargo build --locked` です。

## 配布手順

`scripts/package.sh` はリリースビルド、ライブラリ、プラットフォーム別マニフェスト、
SHA-256 チェックサム、tar.gz を生成します。

```sh
cd clients/adbc
# 既定: dist/ 以下に生成し、マニフェストは /usr/local/lib/... を指す
scripts/package.sh
# 出力先とインストール先を指定する場合
scripts/package.sh dist /opt/shirokumalh
```

出力例:

```text
dist/lib/libadbc_driver_shirokumalh.dylib
dist/share/adbc_driver_shirokumalh.toml
dist/SHA256SUMS
dist/shirokumalh-adbc-0.1.0-macos_arm64.tar.gz
```

マニフェストは次の形式です（`Driver.shared` の値は実際の絶対パスに置き換えてください）。

```toml
manifest_version = 1
name = "ShirokumaLH ADBC"
version = "0.1.0"
source = "https://github.com/TommyKammy/ShirokumaLH"

[Driver]
entrypoint = "AdbcDriverShirokumalhInit"
shared = { macos_arm64 = "/usr/local/lib/libadbc_driver_shirokumalh.dylib" }
```

1. `SHA256SUMS` を検証してから、ライブラリを `lib/`（例: `/usr/local/lib/`）、
   マニフェストを ADBC のマニフェスト探索パス（例: `/usr/local/share/adbc/`）へ置きます。
2. `Driver.shared` のパスが配置先と一致していることを確認します。
3. `dbapi.connect(driver="/path/to/adbc_driver_shirokumalh.toml", uri=..., db_kwargs=...)`
   または共有ライブラリのパス指定で接続します。`clients/adbc/adbc_driver_shirokumalh.toml.example`
   に各プラットフォーム用の記入例があります。
4. 配布物にはこの README と Apache-2.0 のライセンス表示（`LICENSE`）を含めます。

## 試験

HTTP fixture は `tests/fixture.py` にあり、PAT 発行・失効、SQL API、ページ、
`client_request_id` を含む `/v1/queries/active` と `SYSTEM$CANCEL_QUERY`、
`VARCHAR` や固定小数を含む `SHOW` / `DESCRIBE` 制御応答を模擬します。
標準の `adbc_driver_manager.dbapi.connect` から実ライブラリをロードして検証し、
共有 PAT の並列文の非干渉、`QUERY_TAG` 非上書き、旧サーバー・曖昧応答で誤キャンセル
しないこと、キャンセル失敗後の同時クローズも回帰試験します。

```sh
cd clients/adbc
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
PYTHONPATH=tests "${PYTHON:-python3}" -m pytest tests -q
```

実エッジへの接続試験は、このローカル fixture 試験とは別に、合流後の環境で行います。
