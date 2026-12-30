# ShirokumaLH BI / SQL client 統合（3C-04）

`clients/bi/` は次の2つを提供します。

1. **SQLAlchemy 1.4 用 dialect**（`shirokumalh://`）と **Apache Superset 6.x 用 DB engine spec**
2. **実 Apache Superset 6.1.0 / 実 JupySQL / 実 IPython を使うローカル試験プログラム**

外部依存は追加しません。実行時は既存の `SQLAlchemy==1.4.54`、`pyarrow`、`clients/python/shirokumalh`（統合後）、および Superset が依存するパッケージだけを使います。

---

## 1. 構成

```text
clients/bi/
  .gitignore             # __pycache__ / *.pyc / egg-info / build / dist を無視
  pyproject.toml         # PEP 517/621 メタデータ・entry points・依存条件
  _build_backend.py      # stdlib だけで wheel/sdist を作る自己完結 PEP 517 backend
  shirokumalh_bi/
    __init__.py          # version / optional register()
    dbapi.py             # PEP 249 DB-API 2.0 adapter (Python client contract 経由)
    dialect.py           # SQLAlchemy 1.4 DefaultDialect
    superset_engine.py   # Superset BaseEngineSpec (catalogs/schemas/cross-catalog)
  README.md
  tests/
    bi_e2e.py            # fixture / live の E2E 試験プログラム
    browser_evidence.mjs # Playwright 表示証跡（既存ローカル Chrome）
    superset_server.py   # ローカル Superset 6.1.0 子プロセス
    superset_harness.py
    fixture_sql_api.py   # ローカル専用 fixture SQL API（SQLite + Arrow）
    stubs/shirokumalh.py # Python client contract のテスト用スタブ
    test_dialect.py
    test_sql_clients.py  # JupySQL / IPython 実パッケージ試験
    test_bi_flow.py
```

### 依存条件とローカル導入

- Python: `>=3.11`（ビルド backend が標準ライブラリ `tomllib` を使用）
- 実行時依存: `SQLAlchemy>=1.4,<2`、`pyarrow>=18`
- Superset 連携時: `apache-superset>=6,<7`（任意 extra `superset`）
- Python クライアント: 別管理の `clients/python/shirokumalh` を `PYTHONPATH` 等で import 可能にすること
- ビルド時依存: なし（`pyproject.toml` の `build-system.requires = []`、`_build_backend.py` が標準ライブラリのみで wheel を生成）

**正規のローカルインストール（外部取得なし）**:

```sh
# uv を使う場合（--offline で外部取得を禁止）
uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi

# 通常の pip を使う場合も同じ pyproject.toml / backend で導入できる
"$BI_PYTHON" -m pip install --no-deps --no-build-isolation clients/bi
```

- `--no-deps` は、上記の実行時依存が検証環境に既に導入済みで、外部取得を行わないため。
- インストールにより `shirokumalh_bi-0.1.0.dist-info` が環境側に生成され、次の entry points が登録される:
  - `sqlalchemy.dialects`: `shirokumalh`, `shirokumalh.pat`
  - `superset.db_engine_specs`: `shirokumalh`
- 配布ソース（`clients/bi/`）に手動の `.dist-info` や `__pycache__` は置かない。
- インストールせずソースツリーから SQLAlchemy dialect だけを登録したい場合は
  `from shirokumalh_bi import register; register()` も使えるが、Superset engine spec の検出には正規インストールを使う。

**entry point の確認**:

```sh
"$BI_PYTHON" -c "import sqlalchemy as sa; print(sa.engine.url.make_url('shirokumalh://127.0.0.1:1/DB/S').get_dialect())"
```

---

## 2. 認証（PAT）と秘密情報の扱い

SQL API の Bearer PAT をそのまま使います。**URI・SQL・ファイル・ログに token を入れません。**

- 対話 SQL セッションの Bearer token で PAT を発行する（3C-02 契約）:

  ```sh
  # LH_SESSION_TOKEN / LH_URL はシェル環境に置き、コマンド履歴やファイルに token を書かない
  expires_at="$(( $(date +%s) * 1000 + 3600000 ))"
  curl -sS -X POST "$LH_URL/v1/pats" \
    -H "Authorization: Bearer $LH_SESSION_TOKEN" \
    -H 'Content-Type: application/json' \
    -d "{\"role\":\"ANALYST\",\"expires_at\":$expires_at,\"purpose\":\"read\"}"
  # -> HTTP 201 {"token":"...","id":"...",...}

  curl -sS -X DELETE "$LH_URL/v1/pats/$PAT_ID" \
    -H "Authorization: Bearer $LH_SESSION_TOKEN"
  ```

- 発行した token は **子プロセス環境だけ** に渡します。たとえば:

  ```sh
  LH_PAT="$(...)" "$BI_PYTHON" your_script.py
  ```

  または `LH_PAT` を子プロセスの環境に設定してから Superset / Python を起動します。

- dialect は接続時に `LH_PAT`（未設定なら `SHIROKUMA_PAT`、または URI の `token_env=...` で指定した別名）を読みます。URI に userinfo（`user:pass@`）や token 系 query parameter（`token`, `pat`, `password`, `access_token` 等）があると拒否します。
- Superset の metadata DB に保存されるのは token のない `shirokumalh://HOST:PORT/CATALOG/SCHEMA?...` だけです。
- DB-API 層は token を含む例外メッセージを `[REDACTED]` に置換し、token を `repr` に出しません。

---

## 3. SQLAlchemy 1.4 dialect の利用

### URI

```text
shirokumalh://HOST[:PORT]/CATALOG/SCHEMA?protocol=http|https&token_env=LH_PAT
```

例（ローカル HTTP、token なし）:

```text
shirokumalh://127.0.0.1:8080/LH_DEMO/PUBLIC?protocol=http
```

- `CATALOG` は ShirokumaLH の database、`SCHEMA` は schema に対応します。
- 既定プロトコルは `http`（ポート 443 なら `https`）。明示する場合は `protocol=https` を付ける。
- パス接頭辞は `path=/prefix` で指定できる。
- 接続先 API のベース URL は URI の host/port/protocol/path から構築する。token は環境変数からのみ読む。

### Python からの利用

```python
import os
os.environ["LH_PAT"] = pat  # 実際には子プロセス環境で渡す。ここに実値を書かない

from sqlalchemy import create_engine, text

engine = create_engine(
    "shirokumalh://127.0.0.1:8080/LH_DEMO/PUBLIC?protocol=http"
)
with engine.connect() as conn:
    rows = conn.execute(
        text(
            'SELECT "REGION", COUNT(*) AS "count", SUM("AMOUNT") AS "total" '
            'FROM "LH_DEMO"."PUBLIC"."SALES" GROUP BY "REGION" ORDER BY "REGION"'
        )
    ).fetchall()
    print(rows)
```

- SQL API 呼び出しは `clients/python/shirokumalh` の契約（`connect(url, token=...)` → `cursor().execute(sql)` → `fetch_arrow_table()`）を使う。`pyarrow.Table` を PEP 249 の `description` / `fetchone` / `fetchmany` / `fetchall` に変換する。
- `cursor.query_id`、`cursor.cancel()`、`conn.close()` も契約どおりにラップする。
- メタデータ参照は制御プレーンの `SHOW DATABASES` / `SHOW SCHEMAS IN DATABASE ...` / `SHOW TABLES IN SCHEMA ...` / `SHOW VIEWS` / `DESCRIBE TABLE ...` を使うため、一覧・列参照でウェアハウスを起動しない。
- 型は論理型から SQLAlchemy 型へ対応付ける（`BIGINT`/`INT`、`NUMBER(p,s)`/`DECIMAL`、`VARCHAR(n)`/`STRING`、`BOOLEAN`、`DATE`、`TIME`、`TIMESTAMP_NTZ`、`TIMESTAMP_TZ`/`TIMESTAMP_LTZ`、`BINARY`、`VARIANT`/`OBJECT`/`ARRAY` など）。
- BI 接続では read 専用 PAT を使い、Superset では `allow_dml=false` を推奨。トランザクションはサービス同様に文ごとの自動コミットで、`commit`/`rollback` は no-op。
- 時間・日・月・年の DATE_TRUNC と DATE・TIMESTAMP の期間条件に対応。時差付き入力は UTC に正規化して NTZ と比較。

---

## 4. Apache Superset 6.1.0 での利用

### 前提

- `apache-superset==6.1.0`（SQLAlchemy `1.4.54`）
- 正規インストールした `shirokumalh-bi` が import 可能な環境
- `PYTHONPATH` に `clients/python`（`shirokumalh`）を入れる
- `LH_PAT` を Superset プロセスの子環境に渡す（URI には入れない）

### データベース登録

Superset の「Database」で token なし SQLAlchemy URI を登録する:

```text
shirokumalh://HOST:PORT/CATALOG/SCHEMA?protocol=http
```

`tests/bi_e2e.py --mode fixture` は REST API で次を実行する:

1. `POST /api/v1/database/` で token なし URI を登録（接続テストは `do_ping` → `SELECT 1`）
2. `GET /api/v1/database/<id>/catalogs/`
3. `GET /api/v1/database/<id>/schemas/?q=(catalog:CATALOG)`
4. `GET /api/v1/database/<id>/tables/?q=(schema_name:SCHEMA,catalog_name:CATALOG)` — **テーブル選択**
5. `POST /api/v1/dataset/` で `{database, catalog, schema, table_name}` を作成（`SHOW`/`DESCRIBE` で列・既定メトリクスを取得）
6. `POST /api/v1/chart/` で group 列 + `count` + 任意の数値列 `SUM` の table chart を作成
7. `POST /api/v1/chart/data` で集計を取得 — **集計表示**
8. 読み取り専用 PAT とは別に、管理者用 SQL セッション token で対象表へ1行 INSERT
9. `PUT /api/v1/dataset/<id>/refresh` → `POST /api/v1/chart/data` で強制再取得 — **データ更新後の再取得**
10. 独立に管理者 token で同じ集計 SQL を実行し、chart API の結果と一致することを確認

UI 表示は Playwright（既存ローカル Chrome）で `/explore/?slice_id=<id>` を開き、`before` / `after` のスクリーンショットと画面内の集計文字列を確認する。Chrome はテレメトリ/バックグラウンド通信フラグを無効化し、localhost 以外へのリクエストはルーティング段階で abort、外部ホスト名は DNS 解決不能にしている。

### ローカル試験の起動

```sh
# 1) 事前にローカルパッケージを導入（外部取得なし）
uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi

# 2) fixture モード（外部サービス・秘密不要。実 Superset 6.1.0 を起動）
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture

# 3) 同じ fixture SQL API に実際の clients/python/shirokumalh を使う場合
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture --fixture-client real
```

- 既定の画面証跡は `tempfile.mkdtemp` で作ったディレクトリに保存される。固定場所にする場合は `LH_BI_EVIDENCE_DIR` または `--evidence-dir` を指定する（認証情報は保存しない）。
- `--no-browser` でブラウザ証跡を省略可能。
- 終了コード 0 = 合格、1 = 失敗（失敗時も認証情報は表示しない）。

### 統合後の live モード（hook 環境）

`scripts/stage3c-live*` の hook が子環境に次を設定した状態で実行する:

```sh
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode live
```

期待する環境変数: `LH_URL`, `LH_TARGET`（`native`/`workers`）, `LH_PAT`, `LH_PAT2`, `LH_ADMIN_TOKEN`, `LH_TABLE`（完全修飾名）。`LH_ADMIN_TOKEN` は書き込み可能な SQL セッション token で、データ更新（INSERT）にだけ使う。Superset 側の接続には `LH_PAT` だけが渡される。live モードは正規インストールした `shirokumalh-bi` と実 `clients/python/shirokumalh` を必要とする。

### 環境差分のメモ（テストハーネス内で吸収）

この検証環境の Superset Python 環境には一部の周辺依存がありませんでした。テストハーネス `tests/superset_server.py` は **テストプロセス内だけ** で次を吸収しており、リポジトリの依存や site-packages は変更していません。

- Superset CLI は未導入の `rich` を読み込むため、テストでは Flask `create_app` + Werkzeug サーバーを子プロセスで起動
- `superset/db_engine_specs/aws_iam.py` が import する `cachetools` がないため、未使用の AWS IAM 用 `TTLCache` の最小代替をインメモリ登録
- `Flask-Caching 2.5.1` と Superset 6.1.0 の `_memoize_make_cache_key` シグネチャ差を互換 shim で吸収し、ローカルキャッシュは `NullCache` / `SimpleCache` を使用
- Superset 6.1.0 のフロントエンドには Scarf の計測ピクセルが埋め込まれているが、Playwright で外部リクエストを送信前に abort（DNS も外部名を解決不能）し、外部送信は行わない

---

## 5. SQL クライアント（JupySQL / IPython）

事前に実パッケージ（JupySQL `0.11.1`、IPython `9.19.1`、SQLAlchemy `1.4.54`）で動作を確認済み。JupySQL のトップレベルモジュール名は `sql`。

### JupySQL

```python
# 子プロセス環境に LH_PAT があること
%load_ext sql
%sql shirokumalh://127.0.0.1:8080/LH_DEMO/PUBLIC?protocol=http
%sql SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION
```

- `%sql` の接続先には token を含めない。
- 実行結果は JupySQL の表形式表示になる（テストでは集計表示・データ更新後の再取得を確認）。

### IPython（SQLAlchemy 経由）

```python
# 子プロセス環境に LH_PAT があること
from sqlalchemy import create_engine, text

eng = create_engine("shirokumalh://127.0.0.1:8080/LH_DEMO/PUBLIC?protocol=http")
with eng.connect() as conn:
    rows = conn.execute(text(
        'SELECT REGION, COUNT(*) AS cnt, SUM(AMOUNT) AS total '
        'FROM LH_DEMO.PUBLIC.SALES GROUP BY REGION ORDER BY REGION'
    )).fetchall()
rows
eng.dispose()
```

### SQL クライアントの回帰試験

```sh
uv pip install --python "$SQL_PYTHON" --no-deps --no-build-isolation --offline clients/bi
"$SQL_PYTHON" clients/bi/tests/test_sql_clients.py -v
```

---

## 6. 回帰試験コマンド一覧

```sh
# 正規インストール（各検証環境に対して。外部取得なし）
uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi
uv pip install --python "$SQL_PYTHON" --no-deps --no-build-isolation --offline clients/bi

# dialect / DB-API 単体・fixture 結合（10 tests; entry point 検証を含む）
"$BI_PYTHON" clients/bi/tests/test_dialect.py -v

# 汎用 live 経路（ID のみの表、ブラウザなし）（2 tests）
"$BI_PYTHON" clients/bi/tests/test_bi_flow.py -v

# JupySQL / IPython 実パッケージ（3 tests）
"$SQL_PYTHON" clients/bi/tests/test_sql_clients.py -v

# 実 Superset 6.1.0 + Playwright の E2E（stub / real client）
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture --fixture-client real

# live（統合後、hook の子環境で）
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode live
```

測定結果・未済・制約は `docs/measurements/3c-bi.md` に記録している。
