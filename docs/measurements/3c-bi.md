# 3C-04 BI と SQL client（SQLAlchemy 1.4 / Apache Superset 6.1.0 / JupySQL・IPython）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の **3C-04（BI と SQL client）**。3C ローカル実装 |
| 判定 | **ローカル fixture 検証は合格**（実 Apache Superset 6.1.0・実 SQLAlchemy 1.4.54・実 JupySQL 0.11.1・実 IPython 9.19.1・実 `clients/python/shirokumalh` を使用し、SQL API はローカル fixture）。**live 統合（実エンジン/実エッジ + `scripts/stage3c-live*` hook）は未実行**（最終合流時に利用者が実演） |
| 日時 | 2026-12-26（作業環境の時計） |
| 基点 | HEAD `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c`。他担当の並行変更がある作業ツリーで、指定領域（`clients/bi/` とこの記録）だけを変更した |
| 環境 | macOS。BI/Superset 側 Python 環境（`$BI_PYTHON`）: Python 3.11.14、`apache-superset==6.1.0`、`SQLAlchemy==1.4.54`、`pyarrow==18.1.0`、`Flask==3.1.3`、`Flask-Caching==2.5.1`、`requests==2.34.2`。SQL client 側 Python 環境（`$SQL_PYTHON`）: `jupysql==0.11.1`（トップレベル module 名は `sql`）、`IPython==9.19.1`、`SQLAlchemy==1.4.54`、`pyarrow==27.0.0`。Playwright 1.66.0 は既存 `node_modules`、ブラウザは既存ローカル Chrome、Node 26.13.0 |
| 対象外 | 実エンジン/実エッジ/実 Lakekeeper/実 SeaweedFS の live 結合、本番・公開・外部サービス、既存 `.env` や秘密ファイルの参照、他担当領域の変更 |

## 実装した仕様

### SQLAlchemy 1.4 dialect と DB-API アダプタ

- **配置**: `clients/bi/`
  - `shirokumalh_bi/dbapi.py`: PEP 249 DB-API 2.0 アダプタ
  - `shirokumalh_bi/dialect.py`: SQLAlchemy 1.4 `DefaultDialect`
  - `shirokumalh_bi/superset_engine.py`: Superset 6.x `BaseEngineSpec`
  - `pyproject.toml`: PEP 621 メタデータ、依存条件、`sqlalchemy.dialects`（`shirokumalh`, `shirokumalh.pat`）と `superset.db_engine_specs`（`shirokumalh`）の entry points
  - `_build_backend.py`: 標準ライブラリだけで wheel/sdist を生成する自己完結 PEP 517 backend（ビルド時依存・外部取得なし）
  - `.gitignore`: `__pycache__/`、`*.py[cod]`、`*.egg-info/`、`build/`、`dist/` 等を除外。配布ソースに手動 `.dist-info` や `__pycache__` は置かない
- **依存条件と導入**:
  - Python `>=3.11`、実行時依存 `SQLAlchemy>=1.4,<2` と `pyarrow>=18`、任意 extra `superset = apache-superset>=6,<7`。Python クライアント `clients/python/shirokumalh` は別管理で import 可能にすること
  - 正規導入: `uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi`（または `"$BI_PYTHON" -m pip install --no-deps --no-build-isolation clients/bi`）。`build-system.requires = []` のためビルド時の外部取得なし
  - 導入後に環境側の dist-info が生成され、entry point が SQLAlchemy/Superset から検出される。検証では `$BI_PYTHON`/`$SQL_PYTHON` の両環境にローカル導入し、`importlib.metadata.version("shirokumalh-bi") == "0.1.0"`、SQLAlchemy `URL.get_dialect()` が `ShirokumaDialect` を返すこと、Superset 実フローで engine spec が使われることを確認した
- **Python 担当との契約**: `clients/python/shirokumalh` の
  `connect(url, token=...)` → `conn.cursor().execute(sql)`（cursor を返す）→
  `cursor.fetch_arrow_table()`（`pyarrow.Table`）、`cursor.query_id`、`cursor.cancel()`、`conn.close()`
  だけを使用する。DB-API adapter は `pyarrow.Table` を PEP 249 の `description`（論理型名）と
  `fetchone`/`fetchmany`/`fetchall` に変換する。`pyarrow` の decimal/timestamp/date/time/binary/bool/string/int/float/null/nested 型を SQLAlchemy/Superset が扱える型名に対応付ける。
- **URI と秘密情報**: URI は `shirokumalh://HOST[:PORT]/CATALOG/SCHEMA?protocol=http|https[&token_env=LH_PAT][&path=/prefix]`。
  userinfo（`user:pass@`）と token 系 query parameter（`token`, `pat`, `password`, `access_token` 等）は URI 検証で拒否する。PAT は接続時に子プロセス環境 `LH_PAT`（または `SHIROKUMA_PAT` / `token_env` で指定した環境変数）から読み、URI・SQLAlchemy `connect_args`・Superset metadata DB には保存しない。例外メッセージに token が含まれても `[REDACTED]` に置換する。
- **メタデータ参照**: 制御プレーンの `SHOW DATABASES`、`SHOW SCHEMAS IN DATABASE "CAT"`、`SHOW TABLES IN SCHEMA "CAT"."SCH"`、`SHOW VIEWS IN SCHEMA ...`、`DESCRIBE TABLE "CAT"."SCH"."TBL"` を使用し、ウェアハウスを起動しない。`get_columns` は `DESCRIBE TABLE` の `name`/`type`/`null?`/`comment` を読み、`primary key` から `get_pk_constraint` を返す。存在しない表は SQLAlchemy の `NoSuchTableError` / `has_table=False` に変換する。
- **Superset engine spec**: `supports_catalog = supports_dynamic_catalog = supports_cross_catalog_queries = supports_dynamic_schema = True`。`adjust_engine_params` は選択された catalog/schema を URI の database 部分 `CATALOG/SCHEMA` に反映し、`get_catalog_names` は `SHOW DATABASES`、schema 一覧は catalog 指定の `SHOW SCHEMAS` を返す。既定メトリクスは `BaseEngineSpec` の `count`（`COUNT(*)`）を使い、テストでは任意の数値列の `SUM` を ad-hoc metric として使う。time grain 式は未定義（空）とし、未確認の式を登録しない。ファイル取り込み・DML・CTAS は engine spec で有効にしない。
- **エラー/状態**: DB-API はエラーに `code`/`sqlstate`/`status`/`query_id` を保持し、認証・認可系を `OperationalError`、構文・オブジェクト不在を `ProgrammingError` に分類する。read 専用 PAT の書き込みは SQL API 側の拒否（`INSUFFICIENT_PRIVILEGES`, HTTP 403）をそのままエラーとして扱う。`cursor.cancel()` は Python client の `cancel()` に委譲する。
- **追加依存**: なし。`clients/bi` は標準ライブラリ、既存の `SQLAlchemy`/`pyarrow`、テスト時のみ既存 `requests` と Superset を使う。

### BI 試験プログラム

- `clients/bi/tests/bi_e2e.py`
  - **fixture モード**: ローカル `fixture_sql_api.py`（SQLite + Arrow IPC + 制御 JSON、認証は in-memory PAT）と、別プロセスの実 Apache Superset 6.1.0 を起動する。Superset の metadata DB は一時 SQLite、token は子プロセスの `LH_PAT` だけに渡す。
  - フロー: Superset 管理 API ログイン（JWT はメモリのみ）→ token なし URI でデータベース作成（接続テストは `SELECT 1`）→ catalogs/schemas/tables API で **テーブル選択** → dataset 作成（`DESCRIBE` で列取得）→ table chart 作成 → `POST /api/v1/chart/data` で **集計表示** → 独立リファレンス集計と照合 → 管理者用 SQL セッション token を Python client 契約で使って対象表へ INSERT → `PUT /api/v1/dataset/<id>/refresh` → `POST /api/v1/chart/data` で **データ更新後の再取得** とリファレンス照合 → 必要なら Playwright で前後の画面表示を取得。
  - fixture モードは `--fixture-client stub`（既定、`tests/stubs/shirokumalh.py`）と `--fixture-client real`（実 `clients/python/shirokumalh`）を選択できる。両方成功を確認した。
  - **live モード**: `--mode live`。`scripts/stage3c-live*` の hook 子環境 `LH_URL`/`LH_TARGET`/`LH_PAT`/`LH_PAT2`/`LH_ADMIN_TOKEN`/`LH_TABLE` を消費し、実 `clients/python` と実 SQL API に対して同じフローを実行する設計。管理者 token はデータ更新（INSERT）だけに使い、Superset 子プロセスには `LH_PAT` のみを渡す。今回の作業では live 実行は未実施。
- **Playwright**: `clients/bi/tests/browser_evidence.mjs`。既存ローカル Chrome を headless 起動し、`/login/` → `/explore/?slice_id=<id>` を操作。Chrome のテレメトリ/バックグラウンド通信フラグを無効化し、`--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost` と Playwright route で localhost 以外を送信前に abort。画面内の集計文字列を確認し `before.png`/`after.png` を保存する。保存先は `--evidence-dir` / `LH_BI_EVIDENCE_DIR` で指定でき、未指定時は `tempfile.mkdtemp` の一時ディレクトリ。認証情報は子環境変数のみで、ブラウザ証跡出力・画面テキストに含まれないことを検査する。
- **秘密情報・外部送信の検査**: fixture サーバーは token/ヘッダー/SQL 本文をログに保存しない。E2E は Superset の metadata DB バイト列、Superset サーバー出力、API 応答、ブラウザ出力に PAT/管理者 token/管理者パスワード/Superset secret が含まれないことを検査し、Superset の読取フェーズでは fixture の認証種別がすべて `read`（Authorization Bearer PAT）であることを確認する。

### SQL クライアント（JupySQL / IPython）

- **事前確認（実装前、実パッケージ）**:
  - `$SQL_PYTHON` 環境で JupySQL `0.11.1`・IPython `9.19.1`・SQLAlchemy `1.4.54` を確認。トップレベル module は `jupysql` ではなく `sql` であることを確認（`import sql; sql.__version__ == "0.11.1"`）。SQLite のインメモリ表に対し `%load_ext sql`、`%sql sqlite:///:memory:`、`%sql CREATE/INSERT/SELECT` を実行し、集計表が返ることを確認した。
  - 同じ環境で IPython から SQLAlchemy `create_engine('sqlite:///:memory:')` + `text()` 実行が動くことを確認した。
  - 実装後に同じ実パッケージで、`shirokumalh://` dialect を使う `%sql` 接続・集計表示、更新後の再取得、IPython からの直接 SQLAlchemy 実行を確認した（`test_sql_clients.py`）。
  - 実 `clients/python/shirokumalh` も fixture SQL API に対して `connect` → `cursor().execute` → `fetch_arrow_table()`（SELECT/DESCRIBE/INSERT）、`query_id` を確認した。この確認で fixture の制御結果 timestamp が実際の契約（Unix マイクロ秒整数）ではなく文字列だったため、fixture を実契約に合わせて修正し、再実行で成功した。
- **採用と利用手順**: `clients/bi/README.md` に JupySQL `%sql` と IPython + SQLAlchemy の両方の利用手順、PAT 発行/失効（`POST /v1/pats`、`DELETE /v1/pats/:id`）の注意、URI/token の扱い、正規インストールと試験コマンドを記載した。JupySQL は `%sql` の対話表示、IPython は SQLAlchemy 直接実行の両方を回帰試験に残した。

## レビュー修正で対応したこと

- `clients/bi/` と本記録から固定の一時ディレクトリ・開発者パスを排除した。コマンドは相対パスと環境変数（`$BI_PYTHON`, `$SQL_PYTHON`, `$LH_BI_EVIDENCE_DIR`）で再現し、画面証跡は未指定時に `tempfile.mkdtemp` を使う。
- ソース内の手動 `shirokumalh_bi-0.1.0.dist-info/` を削除し、`pyproject.toml` の正規インストールで entry points が生成される方式に変更した。`_build_backend.py` は標準ライブラリのみで wheel/sdist を作り、ビルド時の外部取得を不要にした。依存条件（`SQLAlchemy>=1.4,<2`, `pyarrow>=18`, 任意 extra `superset`）と導入手順を README と pyproject に明示した。
- `clients/bi/.gitignore` を追加し、`__pycache__/`、`*.py[cod]`、`*.egg-info/`、`build/`、`dist/` 等を除外した。ソースツリー内の `__pycache__` と手動 dist-info は残していない。
- 検証環境 `$BI_PYTHON` と `$SQL_PYTHON` にローカルパッケージを正規インストール（`uv pip install --no-deps --no-build-isolation --offline clients/bi`、終了コード 0）し、インストール済み metadata からの entry point 検出を追加回帰試験で確認した。既存の実 Superset フローは維持し、全試験を再実行して合格した。
- 外部依存追加・既存追跡ファイル変更・他担当領域変更・コミットは行っていない。

## 実装ハーネス上の環境差分（外部依存追加なし）

この検証環境の Superset Python 環境で Superset 6.1.0 をローカル起動する際、次の既存環境差分があった。いずれも **テスト用 Superset 子プロセス（`tests/superset_server.py`）内だけ** の互換処理で、リポジトリの依存・site-packages・環境ファイルは変更していない（ローカルパッケージ導入を除く）。

- `superset` CLI は未導入の `rich` を import するため CLI を使わず、Flask `create_app` + Werkzeug ローカルサーバーを子プロセスで起動した。
- `superset/db_engine_specs/aws_iam.py` が import する `cachetools` が未導入で `load_engine_specs()` が失敗するため、未使用の AWS IAM 用 `TTLCache` の最小代替をプロセス内 `sys.modules` に登録した。
- `Flask-Caching 2.5.1` と Superset 6.1.0 の `_memoize_make_cache_key` 呼び出し引数の差をテストサーバー内の shim で吸収し、ローカルキャッシュは `NullCache`/`SimpleCache` にした。`SupersetMetastoreCache` は 2.5.1 のコンストラクタ引数差で起動できないため、ローカル試験では使用しない。
- Superset 6.1.0 のフロントエンド静的アセットには Scarf の計測ピクセル（`https://apachesuperset.gateway.scarf.sh/pixel/...`）が埋め込まれている。Playwright では localhost 以外を送信前に abort し、外部ホスト名も DNS 解決不能にしたため、**ブラウザからの外部送信は 0 件**（試行は blocked として記録）。この計測ピクセルは Superset 側のフロントエンド実装であり、本番相当で別途ネットワーク遮断が必要な点を制約に残す。

## 検証記録（ローカル実行）

すべて合成データのみ。秘密値は実行時生成し、子環境でのみ使用。出力・保存物に認証情報なし（E2E で検査）。終了コードは各シェルコマンドの実際の終了コード。正規インストール後の `$BI_PYTHON` / `$SQL_PYTHON` で実行した（テストコードは `PYTHONPATH` でソースを差し替えず、インストール済みパッケージの entry points を使う）。

| # | コマンド | 結果 | 終了コード |
|---|---|---|---|
| 0a | `uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi` | ローカルパッケージ導入成功（`shirokumalh-bi==0.1.0`）。外部取得なし | 0 |
| 0b | `uv pip install --python "$SQL_PYTHON" --no-deps --no-build-isolation --offline clients/bi` | ローカルパッケージ導入成功（`shirokumalh-bi==0.1.0`）。外部取得なし | 0 |
| 0c | `"$BI_PYTHON" -c "import sqlalchemy as sa; print(sa.engine.url.make_url('shirokumalh://127.0.0.1:1/DB/S').get_dialect())"` | `<class 'shirokumalh_bi.dialect.ShirokumaDialect'>`（インストール済み metadata の `sqlalchemy.dialects` entry point 経由） | 0 |
| 1 | `"$BI_PYTHON" clients/bi/tests/test_dialect.py -v` | **10 tests OK**（15.950 s。インストール済み entry points（`shirokumalh`, `shirokumalh.pat`, `superset.db_engine_specs`）の確認を含む）。URI の userinfo/token 拒否、PAT 未設定、reflection/SHOW/DESCRIBE、PK、動的 catalog/schema、read PAT 書き込み拒否と `code/sqlstate/status/query_id`、PAT 失効、Arrow 型/`cancel`/`query_id`/token リダクション、qmark バインドと論理型対応 | 0 |
| 2 | `"$BI_PYTHON" clients/bi/tests/test_bi_flow.py -v` | **2 tests OK**（6.296 s）。汎用フローを ID のみの表（dimension なし、`SUM(ID)`）で実行し、更新前 `count=2,sum=3` → 更新後 `count=3,sum=6`、Superset 読取は `read` のみ、秘密情報なしを確認 | 0 |
| 3 | `"$SQL_PYTHON" clients/bi/tests/test_sql_clients.py -v` | **3 tests OK**（12.155 s）。実 JupySQL 0.11.1 `%sql` 集計表示 + 更新後再取得、実 IPython 9.19.1 + SQLAlchemy 直接実行、実バージョン確認 | 0 |
| 4 | `"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture`（stub client） | **OK**（全ステップ OK、RESULT 出力）。catalogs=1/schemas=2/tables=3、dataset columns `ID,REGION,AMOUNT`、chart id=1、初期集計 `EAST: count=2,sum=30 / WEST: count=1,sum=5`、管理者 INSERT 後 `lh: count=1,sum=7`、dataset refresh + chart API 再取得で一致、Superset 読取フェーズの fixture auth は `read` のみ、metadata DB/ログ/API/ブラウザに秘密なし。画面証跡: `before.png` 96,334 bytes / SHA-256 `98af91615d9eef884aeee5a1c5b5a4ebe170b9c2d0206e69abb3a0299fc15f95`、`after.png` 97,233 bytes / SHA-256 `f1a9248065ffdb246fe46b965bc8c85ca7c512c99f02430a35d7cf65e734c6b4` | 0 |
| 5 | `"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture --fixture-client real` | **OK**（全ステップ OK）。実 `clients/python/shirokumalh` を使用して同じフローが成功。画面証跡: `before.png` 96,611 bytes / SHA-256 `0191227bba274b9ea24d20d55e07019804006d8f1289bbf59afe7f7c385ca9a0`、`after.png` 97,084 bytes / SHA-256 `03882de255b4c795995240a541ac1077f91d97cc6f414d427506f3964c36aa2c`（いずれも 1440x1000 RGB） | 0 |

補足:

- 画面証跡は `--evidence-dir` 未指定時の `tempfile.mkdtemp`（`LH_BI_EVIDENCE_DIR` で上書き可能）に保存され、E2E 出力に保存先とハッシュが表示される。認証情報は含まれない。
- 画面 DOM 確認文字列: 更新前は `EAST 2 30` / `WEST 1 5`、更新後は `lh 1 7` を含む `EAST 2 30 / WEST 1 5 / lh 1 7`。外部リクエスト試行は `https://apachesuperset.gateway.scarf.sh/pixel/0d3461e1-abb1-4691-a0aa-5ed50de66af0/6.1.0//null` の1件のみで、すべて送信前に block。
- fixture の認証ログ集計は `auth_kinds=["admin","read"]`（管理者 token は独立リファレンス集計と INSERT のみ、Superset の読取フェーズは `read` のみ）。
- `test_dialect.py` は fixture サーバーをテストごとに起動し、`test_bi_flow.py` は実 Superset 6.1.0 を1回子プロセス起動する。`bi_e2e.py` は実 Superset 6.1.0 を子プロセス起動し、Playwright は既存ローカル Chrome を起動する。いずれも外部サービス・インターネット接続なし。

## 変更ファイル（専用領域）

- `clients/bi/.gitignore`
- `clients/bi/README.md`
- `clients/bi/_build_backend.py`
- `clients/bi/pyproject.toml`
- `clients/bi/shirokumalh_bi/__init__.py`
- `clients/bi/shirokumalh_bi/dbapi.py`
- `clients/bi/shirokumalh_bi/dialect.py`
- `clients/bi/shirokumalh_bi/superset_engine.py`
- `clients/bi/tests/bi_e2e.py`
- `clients/bi/tests/browser_evidence.mjs`
- `clients/bi/tests/fixture_sql_api.py`
- `clients/bi/tests/stubs/shirokumalh.py`
- `clients/bi/tests/superset_harness.py`
- `clients/bi/tests/superset_server.py`
- `clients/bi/tests/test_bi_flow.py`
- `clients/bi/tests/test_dialect.py`
- `clients/bi/tests/test_sql_clients.py`
- `docs/measurements/3c-bi.md`（本記録）

手動 `shirokumalh_bi-0.1.0.dist-info/` と `__pycache__` はソースから削除した。既存の追跡ファイル・他担当の並行変更（`crates/`、`apps/`、`clients/python/`、`clients/adbc/`、`scripts/stage3c-live*` 等）は変更していない。Git は読み取りのみで、コミットしていない。

## 利用手順（要約）

詳細は `clients/bi/README.md`。実演・統合時のコマンド:

```sh
# 0) ローカルパッケージを正規インストール（外部取得なし）
uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi
uv pip install --python "$SQL_PYTHON" --no-deps --no-build-isolation --offline clients/bi

# 1) ローカル fixture（既定 stub、外部依存なし）
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture

# 2) ローカル fixture + 実 clients/python/shirokumalh
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode fixture --fixture-client real

# 3) 最終合流時 live（scripts/stage3c-live* の hook が子環境に
#    LH_URL/LH_TARGET/LH_PAT/LH_PAT2/LH_ADMIN_TOKEN/LH_TABLE を設定した状態で）
"$BI_PYTHON" clients/bi/tests/bi_e2e.py --mode live
```

Superset へは token なし URI `shirokumalh://HOST:PORT/CATALOG/SCHEMA?protocol=http|https` を登録し、`LH_PAT` を Superset 子プロセスの環境だけに渡す。PAT 発行は対話 SQL セッション Bearer で `POST /v1/pats`（`{role, expires_at: Unix ミリ秒, purpose:"read"}` → 201 `{token,id,...}`）、失効は `DELETE /v1/pats/:id`。token は URI・ファイル・ログ・metadata DB に置かない。JupySQL は `%load_ext sql` → `%sql shirokumalh://...`、IPython は SQLAlchemy `create_engine` + `text()` で利用する。

## 未済・制約

- **live 統合は未実行**: 実エンジン/実エッジ（native/workers）と `scripts/stage3c-live*` の hook を使う実 PAT・実 SQL API・実 `LH_TABLE` での実行は、統合先が準備中のため実施していない。`--mode live` のコードと URI 変換は用意し、fixture 上で汎用経路（ID のみの表、`SUM(ID)`、更新後再取得）を `test_bi_flow.py` で検証したが、実サーバーに対する実演は最終合流時に利用者が行う。
- **Superset の環境差分**: 検証環境は `rich` 不在で `superset` CLI が起動できず、`cachetools` 不在で engine spec 全読み込みが失敗し、Flask-Caching 2.5.1 と Superset 6.1.0 の API 差がある。テストハーネス内のプロセス限定 shim で吸収した。製品コード（dialect/engine spec）自体はこれらに依存しないが、実 Superset を CLI で起動する環境では Superset 6.1.0 と整合する既存依存の組み合わせが必要。
- **Scarf 計測ピクセル**: Superset 6.1.0 のフロントエンド静的アセットに埋め込まれており、テストでは送信前に block して外部送信 0 件を確認した。テスト外の通常ブラウザでは Superset 側の設定/ネットワーク遮断が別途必要。
- **Superset 機能範囲**: time grain 式は未実装（空）。SQL Lab の UI 操作、ダッシュボード表示、CSV/XLSX エクスポート、ファイル取り込み、DML/CTAS、SSH/OAuth2、キャッシュ backend の永続設定は対象外。テストは table chart の `POST /api/v1/chart/data` と `PUT /api/v1/dataset/<id>/refresh` を使用した。
- **PAT の権限差**: BI テストは `LH_PAT` の読取専用利用のみ。2 ロール/2 PAT の比較、PAT 発行・失効 API の実サーバー結合は 3C-02/03 担当の試験に委ねる（`bi_e2e.py --mode live` は `LH_PAT2` を消費しない）。
- **live のデータ更新**: 汎用 live フローは対象表の `DESCRIBE TABLE` から列型を取得し、`ID` の最大値+1 と必須列・代表 group 列・数値 metric 列に決定的な既定値を入れて1行 INSERT する。対象合成表が特殊な制約・型（未対応の NOT NULL 列など）を持つ場合は INSERT が失敗し得るため、最終合流時の実演で確認する。
- **変更管理**: コミット、本番配備、公開、外部サービス利用は行っていない。並行担当の未コミット差分は保全している。
