# 段階3D-03 配布用ローカルシナリオ

2026-12-26 JST ｜ [正式計画](../plans/stage-3.md) ｜ [3C ローカル統合ハーネス](../measurements/3c-live.md) ｜ [BI と SQL client](../measurements/3c-bi.md)

3D-03 の**配布用ローカルシナリオ**です。`scripts/stage3c-live.sh --prebuilt` の外部フックとして、両環境（ネイティブと Wrangler ローカル）に同じ版固定サンプルと期待値を投入し、隔離データベース・権限・Time Travel・CLONE・Stream 差分・再処理・復旧照合・BI の集計と再取得・自作資源の撤去までをループバック内で実行します。

この手順とフックは**合成データとループバック HTTP だけ**を使います。本番、Cloudflare 上の実配備、外部サービス、実資格情報、ブラウザー実機の証跡は扱いません。実移送・更新の復旧試験は別担当の [scripts/stage3b-restore-verify.mjs](../../scripts/stage3b-restore-verify.mjs) を参照し、このフックは実行しません。ブラウザー実機、統合起動、本番外の実環境試験は監督者が実施します。

## 配布先で使えるものと開発用試験の区別

| 区分 | 対象 | 扱い |
|---|---|---|
| 配布先で使えるもの | `samples/stage3d/v1/sample.json`・`expected.json` | 版固定の合成サンプルと期待値。秘密は含まない。配布先では利用者自身の環境・資格情報と、各環境の文書化された導入・更新・復旧手順で投入・照合する。 |
| 開発用試験 | `scripts/stage3d-scenario.mjs`、`scripts/stage3d-scenario.test.mjs`、`scripts/stage3c-live.sh --prebuilt` のフック実行 | リポジトリ開発・回帰確認専用。ローカル開発用の Lakekeeper/SeaweedFS（`deploy/native/env.sh` の固定ローカル開発資格情報）と、ハーネスが生成する一時的な合成 DB・ロール・PAT を使う。ループバック以外を拒否する。 |
| 実移送・更新試験 | `scripts/stage3b-restore-verify.mjs` | 別担当。本書は参照のみで、フックからは実行しない。 |

- **開発用固定資格情報は配布されません。** ローカル開発用 Lakekeeper/SeaweedFS などの固定資格情報はリポジトリ開発・試験専用であり、配布物・配布先・本番には含まれません。配布先では各環境の手順で用意した資格情報だけを使い、開発用固定資格情報を流用しません。
- `scripts/stage3d-scenario.mjs` は開発用ハーネスのフックであり、配布先向けの導入・更新・撤去コマンドではありません。配布先で使えるのは版固定サンプルと期待値、および各環境の導入手順です。

## 成果物

| パス | 役割 |
|---|---|
| `samples/stage3d/v1/sample.json` | スキーマ `stage3d-sample/v1` の版固定サンプル（`SALES` の初期5行と増分手順） |
| `samples/stage3d/v1/expected.json` | スキーマ `stage3d-expected/v1` の期待値（初期・最終行、Stream差分、再処理、復旧差分、BI前後） |
| `samples/stage3d/README.md` | サンプルの内容と版更新の注意 |
| `scripts/stage3d-scenario.mjs` | `SHIROKUMA_3C_HOOK` 用の実行可能フック本体。ループバック SQL API と BI Python を呼ぶ |
| `scripts/stage3d-scenario.test.mjs` | 実サービス不要のオフライン回帰試験（擬似 SQL、擬似 BI、ループバック模擬 HTTP） |
| `docs/ops/stage-3d-scenario.md` | 本書 |

フックは `CLIENT`/`ENGINE` などの内部実装に依存せず、`stage3c-live.sh` が文書化したフック子環境 `LH_URL`・`LH_TARGET`・`LH_PAT`・`LH_PAT2`・`LH_ADMIN_TOKEN`・`LH_TABLE`・`LH_ROLE_A`・`LH_ROLE_B`・`LH_USER_A_TOKEN` だけを受け取ります。

## 事前準備

1. `scripts/stage3c-live.sh --prebuilt` の前提（実行可能な `target/debug/shirokuma-server`、`apps/edge/dist/node-server.mjs`、`apps/edge/wasm/core.wasm`、Wrangler とマイグレーション、ローカル開発用 Lakekeeper/SeaweedFS または `SHIROKUMA_3C_ISOLATED=1` の隔離ローカルスタック）を用意します。これらは開発用試験専用で、固定の開発用資格情報は配布されません。
2. BI 用 Python 環境に既存の `clients/bi` を正規導入し、`apache-superset`、`SQLAlchemy` 1.4 系、`pyarrow`、`clients/python/shirokumalh` が使えるようにします。外部取得はしません。

```bash
uv pip install --python "$BI_PYTHON" --no-deps --no-build-isolation --offline clients/bi
```

3. フックへ BI 用 Python を `LH_3D_BI_PYTHON` で渡します。未指定時は `BI_PYTHON`、`LH_BI_SUPERSET_PYTHON`、`python3` の順に選択します。`clients/bi/tests/bi_e2e.py` と `clients/python/shirokumalh` がリポジトリに存在することも実行前に確認します。

## 実行方法

リポジトリのルートから実行します。両ターゲットで同じ `samples/stage3d/v1/` が読み込まれます。

```bash
LH_3D_BI_PYTHON="$BI_PYTHON" \
SHIROKUMA_3C_HOOK=scripts/stage3d-scenario.mjs \
bash scripts/stage3c-live.sh --prebuilt
```

隔離ローカル試験スタック（Lakekeeper `localhost:38181/catalog`、SeaweedFS `localhost:38333`）を使う場合:

```bash
LH_3D_BI_PYTHON="$BI_PYTHON" \
SHIROKUMA_3C_HOOK=scripts/stage3d-scenario.mjs \
SHIROKUMA_3C_ISOLATED=1 \
bash scripts/stage3c-live.sh --prebuilt
```

`stage3c-live.sh` は各ターゲットの組み込み 3C 検査を通った後、合成データベースとウェアハウスを片付ける前にフックを非同期で起動して終了を待ちます。フックの子環境には上記の `LH_*` だけが渡され、内部の `LH3C_*`・`SETUP_TOKEN`・`BETTER_AUTH_SECRET` は渡されません。トークンはコマンドライン引数にもファイルにも書きません。上記のコマンドは開発用ハーネスによる試験実行であり、配布先の導入コマンドではありません。

## フックが行うこと

処理は各ターゲットで独立した一意名 `S3D_DB_<tag>` とスキーマ `S` を使います。フック先頭で `LH_URL` がループバック HTTP オリジンであること、`LH_*` の形式、サンプルと期待値の整合（初期行、増分後の最終行、Stream差分、復旧差分、BI集計）を検査し、不正なら SQL を 1 回も発行せず終了コード 2 で終わります。

1. **管理者セッションと隔離DB**: `LH_ADMIN_TOKEN` で `CURRENT_ROLE() = ACCOUNTADMIN` と現在のウェアハウスを確認し、`CREATE DATABASE S3D_DB_<tag>` が HTTP 200 で成功したことを確認してから帰属が確定した自作 DB として記録し、`CREATE SCHEMA ...S` を作ります。`CREATE DATABASE` が名前衝突・権限拒否・通信失敗・応答不明などで成功を確認できない場合は、帰属が確定しないため `DROP DATABASE` を発行せずに失敗し、確認手順（`SHOW DATABASES LIKE 'S3D_DB_<tag>'` と、この実行の資源だと確認できた合成 DB だけを手動で削除する旨）をエラーに示します。既存のハーネス用 DB・ロール・ユーザー・ウェアハウスは作り直しません。
2. **サンプル投入と複製**: `SALES (ID BIGINT NOT NULL, REGION VARCHAR, AMOUNT BIGINT)` に版固定の初期5行を投入し、期待値の初期行と照合します。変更前の `SALES_BASELINE`、増分の適用先 `SALES_TARGET`、BI 用の `BI_SALES` を `CLONE` で複製し、それぞれ初期行を照合します。
3. **権限設定**: ハーネスが渡すロール A/B に `USAGE ON DATABASE`・`USAGE ON SCHEMA` を付与します。付与前は `LH_PAT`・`LH_PAT2`・`LH_USER_A_TOKEN` が拒否されることを確認し、ロール A にのみ `SELECT ON TABLE SALES` を付与して PAT A とユーザー A の一致、PAT B の拒否と分離を確認した後、ロール B にも付与して両 PAT の初期行一致を確認します。BI 用 `BI_SALES` の SELECT はロール A にだけ付与します。
4. **Time Travel と CLONE**: 変更前に Stream を作成します。サンプルの増分手順（挿入・更新・更新・削除）を実行し、期待値の最終行と照合します。初期投入・最初の変更・最後の変更のクエリ ID を使って `AT(STATEMENT => ...)`・`BEFORE(STATEMENT => ...)` が固定の初期行・最終行を返すことを確認します。現在時点の CLONE の行一致と独立更新（元表に影響しないこと）、シード時点の過去 CLONE の初期行を確認します。
5. **Stream 差分と Task**: `SALES_STREAM` の `SYSTEM$STREAM_HAS_DATA` と差分行（ID・REGION・AMOUNT・`METADATA$ACTION`・`METADATA$ISUPDATE`・`METADATA$ROW_ID`）を期待値と照合します。更新は旧値 DELETE・新値 INSERT の対で、同じ行 ID を共有することを確認します。`SELECT` では消費されないこと、変更ログ表へ書き込む Task を `EXECUTE TASK` で 1 回実行し、`TASK_HISTORY()` が `SUCCEEDED` になること、Stream が消費されて `SYSTEM$STREAM_HAS_DATA = FALSE` になること、変更ログが Stream の行 ID を保持することを確認します。
6. **再処理と差分/復旧照合**: 変更ログを `DELETE` と `MERGE` で `SALES_TARGET` に適用し、期待値の最終行と差分0件（`sourceOnly/targetOnly/valueDiff`）を確認します。同じ適用を繰り返しても行・差分が変わらないことを確認します。`SALES_BASELINE` から `SALES_RECOVERED` を CLONE し、再適用前の差分が期待値（`sourceOnly=2, targetOnly=1, valueDiff=2`）、変更ログ再適用後は最終行一致・差分全0件になることを確認します。ロール A の PAT が最終行を読めることも確認します。
7. **BI SQLAlchemy 集計と再取得**: `BI_SALES` の初期行をロール A の PAT で確認し、最小の子環境で既存の `clients/bi/tests/bi_e2e.py --mode live --no-browser` を実行します。実 Apache Superset 6.1.0 と SQLAlchemy dialect と `clients/python` が、管理者トークンで1行追加し、データセット更新後にチャートを再取得します。フックは返却された `RESULT` の前後集計が期待値（追加行 `[6,"lh",7]`、`lh [1,7]` が加わる）と一致すること、`BI_SALES` の更新後行が期待値どおりであること、元の `SALES` が影響を受けないことを確認します。ブラウザーは起動しません。
8. **自作資源だけの撤去**: `CREATE DATABASE` の成功が確認できた場合だけ、成功・途中失敗・BI 失敗のいずれでも `finally` で自作の `S3D_DB_<tag>` だけを `DROP DATABASE IF EXISTS` し、`SHOW DATABASES LIKE` で一覧から消えたことを確認します。`CREATE DATABASE` の成功が確認できない場合は `DROP DATABASE` も `SHOW DATABASES LIKE` も発行せず、前記の確認手順をエラーに示して終了します。ハーネスの DB・テーブル・ロール・ユーザー・ウェアハウス・PAT は削除・変更しません。フックが作る一時ディレクトリも削除します。

### 期待値と版固定

`scripts/stage3d-scenario.mjs` は `samples/stage3d/v1/sample.json` と `expected.json` を固定で読み込み、実行前に整合を機械検査します。サンプルだけを書き換えて期待値を更新し忘れた場合や、別版のスキーマを混ぜた場合は SQL を発行せず終了コード 2 になります。版を上げるときは `v1/` を書き換えず、`v2/` を追加してスクリプト側の版固定値と試験を一緒に更新します。

### 秘密情報の扱い

- `LH_PAT`・`LH_PAT2`・`LH_ADMIN_TOKEN`・`LH_USER_A_TOKEN` は環境変数からのみ読み、HTTP の `Authorization: Bearer` ヘッダーと BI 子プロセスの環境変数にだけ渡します。端末出力・エラー・SQL 本文・サンプル・文書には書きません。
- BI の子環境は `LH_URL`・`LH_TARGET`・`LH_PAT`・`LH_ADMIN_TOKEN`・`LH_TABLE` と実行に必要なシステム変数だけに限定し、`LH_PAT2`・`LH_USER_A_TOKEN`・ハーネス内部秘密・親環境の未知の変数を渡しません。
- フックのログとエラーは既知の秘密値と `Bearer ...` を伏せます。BI 子プロセスの出力に秘密値が含まれていれば内容を出さずに失敗にします。`clients/bi` 側も Superset の metadata DB・サーバーログ・API 応答・ブラウザー出力に秘密が入らないことを検査します。

### 終了コード

| 終了コード | 意味 |
|---|---|
| 0 | そのターゲットの全検査と自作 DB の撤去確認に成功 |
| 1 | 実行時の検査失敗、BI 失敗、`CREATE DATABASE` の成功未確認、または自作 DB の撤去/確認失敗（失敗内容は秘密を伏せて表示） |
| 2 | 使い方・環境変数・ループバック URL・固定サンプル/期待値・BI スクリプトの事前検査失敗（SQL 未発行） |

`stage3c-live.sh` は両ターゲットを順に実行し、どちらかが非0なら全体も非0で終了します。

## オフラインテスト（CI 用）

実エンジン・実エッジ・Lakekeeper・SeaweedFS・Superset を起動せず、外部通信も行わずに実行できます。Node.js と既存の `apps/edge/node_modules/apache-arrow` だけを使います。

```bash
node --test scripts/stage3d-scenario.test.mjs
```

現在の回帰試験は 16 件で、次を確認します。

- フックの実行ビットと `--help`（環境変数、版固定、終了コード）、ループバック URL と完全修飾名の拒否
- シンボリックリンク経由の起動でも `main` が実行され、ヘルプ・不正引数・事前検査の終了コードが維持されること
- `LH_*` 検証、秘密値の収集、既知秘密値と Bearer の伏字
- `samples/stage3d/v1` の読み込みと期待値の整合検査（改ざんでの失敗を含む）
- SQL 組み立ての識別子検証と文字列エスケープ、実行タグの一意性
- 擬似 SQL バックエンドによる全フェーズ完走（権限、Time Travel、CLONE、Stream、Task、MERGE、再処理、復旧照合、BI 期待値、自作 DB のみの撤去）
- 実行時失敗・BI 失敗・撤去失敗での非0終了と、`CREATE DATABASE` 成功後は失敗時も自作 DB を撤去すること、秘密を表示しないこと
- `CREATE DATABASE` の名前衝突・権限拒否・通信失敗（応答不明）では `DROP DATABASE` を発行せず、確認手順を表示して非0終了すること
- 事前検査失敗（終了コード 2）と CLI 実行時の秘密非表示
- ループバック模擬 HTTP サーバーでの Arrow IPC / JSON / エラー応答、認証ヘッダー、トークン非表示
- BI 子環境の最小化、BI Python 選択の検証、BI 結果の期待値照合、擬似実行ファイルでの `RESULT` 解析と出力内秘密値の拒否

CI のワークフローへのジョブ追加はこの担当の編集範囲外です。上記コマンドを CI に組み込む場合は、`pnpm install` 後に実行する既存の Node テスト手順へ追加してください。

## scripts/stage3b-restore-verify.mjs との関係

3D-03 のうち実際のカタログ物理移送と更新・復旧の検証は、別担当の `scripts/stage3b-restore-verify.mjs` が担当します。このフックとローカルシナリオは、その実移送試験の代替ではなく、配布利用者向けの同じ版固定サンプル・期待値・権限・Time Travel・CLONE・Stream・再処理・BI・撤去の一連の流れを両環境で確認するためのものです。

実移送・更新試験を実施するときは、同スクリプトのヘッダーと [3B-04 の記録](../measurements/3b-04.md) に従って別途実行し、このシナリオの実行結果と分けて記録します。本フックからは呼び出しません。

## 対象外と未済

- ブラウザー実機での画面証跡、ネイティブ Compose の実起動、本番・Cloudflare 上の実配備、実アカウントでの OIDC/外部接続、本番外の実環境試験は監督者が実施します。
- `scripts/stage3b-restore-verify.mjs` の実移送・更新試験は別担当です。
- このフックの実エンジン/両エッジ/実 Superset での通し実行は、上記のとおりオフライン回帰試験とは分けて監督者が行います。オフライン試験の成功は実環境での合格を意味しません。
