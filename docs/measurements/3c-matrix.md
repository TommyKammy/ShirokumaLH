# 3C 受入マトリクス（ローカル結合フック）

| 項目 | 内容 |
|---|---|
| 計画 | [段階3 の 3C](../plans/stage-3.md)（93-111行、ローカル範囲） |
| 日時 | 2026-12-26 |
| 判定 | **実機で再現した不整合修正後の構文・単体回帰は合格（Node 9件・Python 17件）。実エンジン/実エッジ結合は未実施**（利用者が実行） |
| 環境 | macOS、Node（組み込み `node:test`）、指定テスト用 Python 3.13.11（pyarrow 27、ADBC driver manager 1.13.0、ADBC Flight SQL 1.13.0）。ループバックの擬似 API もしくはヘルパー単体のみ使用 |
| 変更範囲 | `scripts/stage3c-matrix.mjs`、`scripts/stage3c-matrix-probe.py`、`scripts/stage3c-matrix.test.mjs`、`scripts/stage3c-matrix-probe.test.py`、本書のみを追加。既存差分・他担当ファイル・Git は変更していない |
| 秘密 | 認証情報は環境変数だけから読み、標準出力・標準エラー・ファイルへ保存しない。子プロセスへ渡す環境を限定し、出力は既知秘密値と Bearer を伏字化する |

## フックの契約

`scripts/stage3c-matrix.mjs` は実行可能な `SHIROKUMA_3C_HOOK` で、
`bash scripts/stage3c-live.sh --prebuilt` の子として `LH_URL`・`LH_TARGET=native|workers`・
`LH_PAT`・`LH_PAT2`・`LH_ADMIN_TOKEN`・`LH_TABLE` を受け取る。
`LH_USER_A_TOKEN`（PAT A 発行者の対話 SQL セッション）と `LH_ROLE_A`（その固定ロール名）が
追加された場合は検証して使い、未提供時は `LH_ADMIN_TOKEN` の現ロールで自前 PAT を発行する。
`SHIROKUMA_TEST_PYTHON` でテスト用 Python を指定し、未指定時は PATH の `python3` を使う。
固定 tmp パスは使わず、実行ごとに 0700 の一時ディレクトリを作って終了時に削除する。

- 子プロセスの環境は許可したシステム変数、`PYTHONPATH=clients/python`、`LH_*` の
  文書化された値だけに限定する（`SETUP_TOKEN`・`BETTER_AUTH_SECRET`・未知変数は渡さない）。
  Go ビルドとネイティブ Flight SQL 子プロセスには `LH_*` 認証情報を含まない環境を渡し、
  `GOPROXY=off`・`GOSUMDB=off`・`GOTOOLCHAIN=local` で外部取得をしない。
- 出力は検査ごとの進行、`verdict: PASS|FAIL`、`target`、`established`、`failed`、
  `not-established`、`未実施`、`out-of-scope`、`cleanup`、`exit` を必ず含む。
  必須検査がすべて成立した場合だけ `verdict: PASS` と終了コード 0 を返す。
  フック自体も子の終了コード 0 だけで合格扱いせず、`verdict: PASS` の明示がなければ失敗にする。
  `target=workers` のネイティブ Flight SQL は `out-of-scope` として明示する。
  前提不足・旧サーバー・曖昧な結果は未実施/失敗として扱い、合格にしない。

## 受入検査の内容

すべて合成識別子・合成データだけを使う。`LH_TABLE` と同スキーマの `RECORDS`・`TYPES` を
Web SQL API の直接応答（`POST /v1/sql`、Bearer PAT、各文に新しい小文字 UUIDv4 の
`client_request_id`）を基準にする。

1. **2ロールの Web 基準**: PAT A/B の `CURRENT_ROLE()`/`CURRENT_USER()`/`CURRENT_WAREHOUSE()`、
   固定ロールの `USE ROLE` 拒否、`LH_TABLE`（ID 整数列）、役割で結果が異なる `RECORDS`、
   `TYPES` の NULL・精度38/10の decimal・日付・UTC/セッションのタイムスタンプ・VARIANT を検証。
2. **Python クライアント**: `PYTHONPATH=clients/python`、`import shirokumalh as lh`、
   `lh.connect(url, token=...)`、`cursor.execute()` の戻り値、`fetch_arrow_table()` の
   `pyarrow.Table`、`cursor.query_id`、`conn.close()`。2ロールで Web 基準と生 Arrow の
   スキーマ（型・NULL許可・メタデータ）と行を厳密比較し、エラー契約を確認する。
3. **標準 ADBC ドライバーマネージャー**: `clients/adbc/target/debug/libadbc_driver_shirokumalh.dylib`
   をドライバーとして `adbc_driver_manager.dbapi` から接続し、同じ2ロール・型・行・
   ページング・メタデータ・エラーを Web 基準と厳密比較する。
4. **ネイティブ Flight SQL（native のみ）**: `native/flight` を `go build` して子プロセスを
   `-listen 127.0.0.1:28815 -edge $LH_URL -page-size 256` で起動し、標準
   `adbc_driver_flightsql.dbapi` から接続して同じ2ロール・型・行・メタデータを比較する。
   固定ポート使用中・ビルド失敗時は明示的に失敗する。
5. **10000行ページング**: 10値の `VALUES` 4重クロス結合で 10,000 行（ID と桁和）を作り、
   `page_size=256` で Web の複数ページ取得（相対リンク・同一クエリID・同一スキーマ・
   1ページ256行以下）と各クライアントの全行一致を確認する。ネイティブは sidecar の
   `-page-size 256` で取得する。
6. **メタデータ**: `SHOW TABLES IN ACCOUNT`・`SHOW COLUMNS IN TABLE` を Web 基準に、
   Python の `SHOW`、ADBC/Flight の `adbc_get_table_types`・`adbc_get_objects`・
   `adbc_get_table_schema` の可視表・列順・型名・Arrow 型/メタデータを2ロールで照合する。
   `GetTableSchema` は DESCRIBE 由来でストレージ内部の `PARQUET:field_id` のみ非公開のため、
   このキーだけをメタデータ比較から除外し、他の `shirokuma.logical_type`（VARIANT）や
   全列名・型は厳密一致を維持する（実データの Arrow 比較は引き続き完全一致）。
   標準 Flight ADBC 1.13.0 の `get_objects` が `xdbc_type_name=None` を返す場合は、
   Flight 経由の `SHOW COLUMNS IN TABLE` で同じ SQL 型名を Web 基準と厳密比較し、
   Arrow 型は `adbc_get_table_schema` で別途必ず厳密比較する。この欠落はメタデータ詳細に記録する。
7. **監査ID**: Web/Python/ADBC/Flight の各ロールの照会について、`LAST_QUERY_ID` または
   応答から query_id を取得し、`SHIROKUMA.ACCOUNT_USAGE.QUERY_HISTORY` で一意の行、
   EVENT_ID UUID、USER_NAME/ROLE_NAME、SUCCESS、SQL 本文一致を確認する。取消の監査は
   CANCELLED と EVENT_ID を確認する。
8. **PAT ライフサイクル（自前発行分のみ）**: 対話 SQL セッションの Bearer で
   `POST /v1/pats`（`{role,expires_at:Unixミリ秒,purpose:"read"}`）→201 を検証し、
   自前 PAT を SQL API へ直接 Bearer 提示する。`POST /v1/pats` の応答 JSON と、
   `GET /v1/queries/active`・保存ページ GET・`DELETE /v1/pats/:id` の応答は
   `parse_sql_response` で必要な JSON/エラーを解釈する。自前 PAT から追加発行は拒否。
   自前 PAT だけを `DELETE /v1/pats/:id` で失効し、次文・保存済みページ・RESULT_SCAN の
   拒否を Web/Python/ADBC/Flight で確認する。期限切れも 10 秒 TTL と有界待機で同じく
   次文・保存済みページ・RESULT_SCAN を拒否し、他 PAT の SQL が正常なことを確認する。
   ハーネス提供の `LH_PAT`/`LH_PAT2` は発行・取消の対象にしない。
9. **権限変更**: `LH_TABLE` と同スキーマに自前の専用表を新設して3行を投入し、両ロールへ
   SELECT を付与する。PAT A の読取・読取専用拒否（書込 403）・保存ページ/RESULT_SCAN を
   確認後、その専用表についてだけロール A の SELECT を REVOKE し、PAT A の次文・保存ページ・
   RESULT_SCAN 拒否、PAT B と無関係な `LH_TABLE` の継続、各クライアントの正常動作を確認する。
   専用表は終了時に DROP し、他の権限・表には触れない。
10. **キャンセル（共通契約）**: 各遅延文は 8 秒の `STATEMENT_TIMEOUT_IN_SECONDS` と
    8〜15 秒の有界待機/join で囲む。`POST /v1/sql` の `client_request_id`（小文字 UUIDv4）が
    `GET /v1/queries/active` の `queries[]` で厳密一致する1件だけから query_id を取り、
    `SYSTEM$CANCEL_QUERY` を送る。`client_request_id` が無い旧サーバー、複数一致、欠落は
    取り違え防止のためキャンセルを送らず明示エラーにする。`query_tag` へのフォールバックや
    上書きはしない（利用者設定の `QUERY_TAG` が保持されることも確認する）。
    通常 SQL は重い文の完了を同期的に待たず、必ず別スレッドで発行する。
    Web は同一 PAT・同一タグの2本の並行遅延文を `client_request_id` で識別し、通常 SQL も
    別スレッドで発行したうえで狙った1本だけを順に中断し、他方の生存と通常 SQL の正常終了
    （結果一致）を中断後に検証する。取消監査（CANCELLED と EVENT_ID）の検証も維持する。
    Python は2カーソルを並行実行し、
    `cursor.cancel()` が一方だけを止め、他方が生存して後からも canceled になること、
    idle カーソルの `cancel()` が誤って止めないことを確認する。ADBC と Flight は
    `adbc_cancel()` の前に有界ポーリングで一意な `client_request_id` 付き・`QUERY_TAG`
    非改変の安定した1件を確認し、通常 SQL を別スレッドで発行した後は対象 query_id の生存だけを
    再確認して中断する（並行する通常 SQL を曖昧扱いしない）。中断後に通常 SQL の完了と成功、
    接続再利用、実行中の無関係 SQL の成功を必ず検証する。

## 実機再現不整合の修正

- `issue_pat` の `POST /v1/pats` 応答を `parse_sql_response` で JSON 解釈するよう修正した。
  `GET /v1/queries/active`・保存ページ GET は既に解釈済みで、`DELETE /v1/pats/:id`
  （失効・後始末）と拒否時の PAT 発行応答も同じく解釈して状態/エラーコードを扱うよう統一した。
- メタデータの `adbc_get_table_schema`（GetTableSchema）比較は `PARQUET:field_id` キーだけを
  除外し、VARIANT の `shirokuma.logical_type`、他の全メタデータ、全列名・型の厳密一致を維持した。
  実データ Arrow 比較は変更していない。Flight の `get_objects` が `xdbc_type_name=None` の
  場合は Flight 経由の `SHOW COLUMNS IN TABLE` で同じ SQL 型名を Web 基準と厳密比較し、
  Arrow 型は `adbc_get_table_schema` で別途比較し、欠落をメタデータ詳細に記録する。
- キャンセルでは通常 SQL を重い文と同期で待たず、必ず別スレッドで発行するよう修正した。
  `cancel-web-parallel` は通常 SQL スレッド起動後に2本の対象を `client_request_id` で識別して
  順に中断し、中断後に通常 SQL の完了・結果一致・別クエリIDを検証する。ADBC/Flight の再確認は
  「唯一の active」ではなく確認済み対象 query_id の生存・`client_request_id` 付き・
  `QUERY_TAG` 非改変を確認し（並行する通常 SQL を許容）、中断後に通常 SQL の完了と成功、
  接続再利用、無関係 SQL の正常を検証する。並列2件の識別と取消監査（CANCELLED/EVENT_ID）は維持する。

## ローカル検証

実施は `rtk` 前置のシェルと、指定のテスト用 Python（`"$SHIROKUMA_TEST_PYTHON"`）で
行った。実エンジン・実エッジ・Lakekeeper/SeaweedFS・外部サービス・認証情報は使用していない。

| 実行 | 終了コード | 結果 |
|---|---:|---|
| `rtk node --check scripts/stage3c-matrix.mjs && rtk node --check scripts/stage3c-matrix.test.mjs` | 0 | 構文合格 |
| `rtk env PYTHONDONTWRITEBYTECODE=1 "$SHIROKUMA_TEST_PYTHON" -c 'compile(...)'`（probe と probe テスト） | 0 | Python 構文合格 |
| `rtk env SHIROKUMA_TEST_PYTHON="$SHIROKUMA_TEST_PYTHON" node --test scripts/stage3c-matrix.test.mjs` | 0 | 9 件合格（0 失敗、約 0.9 秒）。実行可能フック、URL/表/環境検証、秘密値・Bearer 伏字、子環境の限定、`SHIROKUMA_TEST_PYTHON` 選択、preflight 失敗表示、子の `verdict: PASS` 必須、偽 Python での環境・伏字・終了コード伝播 |
| `rtk env PYTHONDONTWRITEBYTECODE=1 "$SHIROKUMA_TEST_PYTHON" scripts/stage3c-matrix-probe.test.py` | 0 | 17 件合格（`Ran 17 tests ... OK`、約 0.2 秒）。既存12件に加え、`issue_pat`/`get_active`/`cleanup` DELETE の生 JSON 応答の解釈、`GetTableSchema` の `PARQUET:field_id` のみ除外と VARIANT 他メタデータ・列名型厳密性、Flight `get_objects` の `xdbc_type_name=None` 時の Flight 経由 SHOW COLUMNS 厳密比較と欠落記録、並行通常 SQL を含む再確認、通常 SQL スレッド結果検証を追加 |
| `rtk chmod +x scripts/stage3c-matrix.mjs` と `rtk ls -l` | 0 | モード 755 を確認 |
| `rtk git status --short -- scripts/stage3c-matrix* docs/measurements/3c-matrix.md` | 0 | 本担当の追加ファイルのみ表示。他担当差分は変更なし |

## 未実施・実施手順（利用者）

- **実結合は未実施**: `scripts/stage3c-live.sh --prebuilt` と実エンジン/両エッジに対する
  実行は利用者が行う。本担当では実機再現不整合の修正、構文・単体回帰のみを実施した。
  結果未確認の検査を合格とは記録しない。
- 実施例:
  `SHIROKUMA_TEST_PYTHON="$SHIROKUMA_TEST_PYTHON" SHIROKUMA_3C_HOOK=scripts/stage3c-matrix.mjs bash scripts/stage3c-live.sh --prebuilt`
  実行後は終了コードと、出力の `verdict`・`established`・`not-established`/`未実施`・
  `out-of-scope`・`cleanup` をそのまま証跡にする。`target=native` は Flight SQL を含み、
  `target=workers` は Flight SQL を対象外として表示する。
- 前提: `clients/adbc/target/debug/libadbc_driver_shirokumalh.dylib`、
  `SHIROKUMA_TEST_PYTHON` の pyarrow/ADBC パッケージ、native では Go ツールチェーンと
  ローカルモジュールキャッシュ（`GOPROXY=off`）、空いている `127.0.0.1:28815`。
  前提不足や旧サーバー・曖昧なアクティブ一覧ではその段階を失敗/残りを未実施として終了し、
  合格扱いにはならない。
- 対象外: 本番 Cloudflare 接続、SF10、外部 SQL/BI ツール比較、Iceberg 最適化、Git 操作、
  外部サービス利用。本記録は受入用フックの追加とローカル回帰のみを対象とする。
