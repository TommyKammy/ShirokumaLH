# 09 ネイティブ版のエッジと共通契約テスト（ローカル）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画09（ローカルで確かめる範囲） |
| 日時 | 2026-12-01 |
| 版 | ブランチ `feat/stage0-09-native-edge`。Node 26（CIは `lts/*`）、`@hono/node-server` 2.1.11、`node:sqlite`、esbuild 0.28.2、wrangler 4.168（workerd、ローカルのD1）、エンジンは `crates/server`（debug）、Lakekeeper v0.15.1・SeaweedFS（`deploy/native/compose.yaml`） |
| 環境 | ローカル。Apple M3 Ultra、macOS 27.2.1。CIは ubuntu-latest |
| 対象 | `apps/edge/src/node`（ネイティブ版のエッジ）、`apps/edge/src/engine/http.ts`、`tests/contracts`、`scripts/contracts.sh` |
| 条件 | 【本番】（Cloudflare上での同じ契約テスト）は行っていない |

## 結果

**合格**（ローカルの範囲）。`scripts/contracts.sh` が、ネイティブ版のエンジンを1つ立て、Workers版のエッジ（`wrangler dev`）とネイティブ版のエッジ（Node）に同じ契約テストを流し、**手順ごとの結果（29手順の、HTTPステータス・エラーコード・振り分け先・行）が2つのターゲットで同じ**であることを突き合わせる。CIのジョブ「契約テスト（Workers版とネイティブ版のエッジ）」で毎回流す。

契約テストの手順（`tests/contracts/edge.test.ts`。HTTPだけで行う）:

| 段 | 手順 | 結果（両ターゲットで同じ） |
|---|---|---|
| ログイン | Better Authで登録 → 管理者がSQLの利用者に結び付け、ロールを付与 → ログインのクッキーで `POST /v1/sessions` | 201、利用者と既定のロール |
| `USE` | 管理者の `USE ROLE`・`USE WAREHOUSE`・`USE SCHEMA`、利用者の `USE ROLE`・`USE WAREHOUSE` | 200、`control` |
| `CREATE`・`GRANT` | ウェアハウス・データベース・スキーマ・テーブル（Iceberg側はエンジンで作る）・マスキングポリシー、`USAGE`・`SELECT` の付与 | 200 |
| SQLの実行 | 管理者の `INSERT`（2行）、利用者の `SELECT` | 200、`warehouse`、Arrowの行が一致 |
| ポリシーの適用 | `ALTER TABLE ... SET MASKING POLICY` の後、利用者の `SELECT` は伏せた値、管理者は元の値 | `***` と元の値 |
| 権限のない文と誤り | 利用者の `CREATE DATABASE`、構文の誤り、ないテーブル、知らないセッション | 403 `INSUFFICIENT_PRIVILEGES`、400 `SYNTAX_ERROR`、404 `OBJECT_NOT_FOUND`、404 `OBJECT_NOT_FOUND` |
| `REVOKE` → 拒否 | `REVOKE SELECT` の後の `SELECT`、`REVOKE USAGE ON WAREHOUSE` の後の文 | 404 `OBJECT_NOT_FOUND`、400 `NO_CURRENT_WAREHOUSE` |

ローカルでは、ビルド済みの状態から全体が約11秒で終わる。

## 作ったもの

- **ネイティブ版のエッジ**（`apps/edge/src/node`）: Workers版と同じHonoのアプリ（`app.ts`）を、Nodeの1つのプロセスで動かす。esbuildで `dist/node-server.mjs` にまとめる（`pnpm --filter @shirokumalh/edge build:node`、依存は外に置く）。

  | Workers版 | ネイティブ版 |
  |---|---|
  | Account DO（記録はDOのSQLite） | プロセスの中の `AccountService`（記録は `node:sqlite` のファイル。同じ表 `authz_log`） |
  | ウェアハウスのDO（`WarehouseGate`） | プロセスの中の `WarehouseGate`（ウェアハウスごとに1つ） |
  | Better Auth（D1） | Better Auth（`node:sqlite` のファイル。表はD1と同じマイグレーション `migrations/0001_better_auth.sql`） |
  | ContainerのDO → エンジン | エンジンサーバー（`crates/server`）にHTTP（`HttpEngine`） |

  一貫性はWorkers版と同じ形で守る。記録の適用と書き込みは同期的（`node:sqlite` は同期のAPIで、`PRAGMA synchronous = FULL`。書き込みは戻る前に確定する）で、JSの1つのスレッドの中で別の要求が割り込まない。1つのアカウントに1つのプロセスだけを動かす（複数のプロセスが同じ記録のファイルに書く形は段階1で決める）。プロセスを作り直すと、記録から同じ状態に戻る（`apps/edge/test/node.test.ts`）。
- **エンジンへのHTTP**（`apps/edge/src/engine/http.ts`）: ネイティブ版はいつも使う。Workers版は、開発用に `ENGINE_URL` を与えたときだけ使い、ContainerのDOを通らずに手元のネイティブ版のエンジンへ送る（両ターゲットに同じエンジンで同じ契約テストを流すため。Containerを通る経路は計画06b・07で確かめた）。エンジンは常に動いているプロセスなので、起動の代わりに生存確認をする（届かなければ `WAREHOUSE_SUSPENDED`）。
- **共通契約テスト**（`tests/contracts`、パッケージ `@shirokumalh/contracts`）: エッジのURLだけを受け取り、HTTPで手順を流す。名前は実行ごとに変える（エッジの記録とカタログは実行をまたいで残る）。手順ごとの結果を、版の数や時刻を除いた形でJSONに書き、`scripts/contracts.sh` が2つのターゲットのJSONを `diff` で突き合わせる。

## 分かったこと

- **workerdの `fetch`**: グローバルの `fetch` をオブジェクトのプロパティに入れてメソッドとして呼ぶと、workerdでは `Illegal invocation` になる（Nodeでは動く）。両ターゲットに同じ契約テストを流したことで見つかった。関数で包んで呼ぶ。
- **Better Authの `origin` の検査**: 公開のURL（`PUBLIC_URL`）と違うホスト名（`127.0.0.1` と `localhost`）で呼ぶと、登録やログインが403になる。契約テストは公開のURLで呼ぶ。
- **ポートの衝突**: 開発機の8080は別のプログラムが使っていることがあるので、契約テストのエンジンは18080で立てる（`SHIROKUMA_ENGINE_PORT` で変えられる）。

## 【本番】（2026-12-03）

**合格**。Cloudflare上のWorkers版のエッジに同じ契約テストを流し、**29手順の結果がネイティブ版（ローカル）と同じ**だった。

| 項目 | 内容 |
|---|---|
| 日時 | 2026-12-03 23:22〜23:24Z（日本時間 12-04 08:22〜08:24） |
| 版 | ブランチ `feat/stage0-09-prod-prep`（PR #28）。ウェアハウスのイメージは同じ版のエンジン（計画05bの修正を含む）で上げ直した |
| 経路 | エッジ（Workers、Account DO `account-c20261203-apac`）→ 門のDO → `apps/warehouse` の ContainerのDO（lite）→ エンジン → Basin Catalog・R2。`ENGINE_URL` なし |
| ログインの段 | 開発用の設定（`ALLOW_DEV_SESSIONS=1`・`ALLOW_SIGNUP=1`、Accessの後ろ）。本番の設定でのログインは計画08【本番】で確かめた |
| 突き合わせ | `scripts/contracts-prod.sh`。ローカルの `native.json`（`scripts/contracts.sh` の結果）と `diff` で一致 |
| かかった時間 | 契約テスト全体で18秒（Containerの起動を含む） |
| 後片付け | エッジは閉じた（404）。Containerの稼働は0。Basin Catalog に、この回の namespace（1つ、テーブル1つ）が残る |

- エンジンの経路を本番で通したのは、この回が初めて。`CREATE TABLE` のIceberg側の作成（Account DO → ContainerのDO）と、`INSERT`・`SELECT`・マスキングポリシー（門のDO → ContainerのDO）が、Basin Catalog と R2 の上でローカルと同じ結果になった。
- 最初の試み（23:15Z）は、契約テストの前の準備の確認で止まった。確認に使った Python の `urllib` の既定の User-Agent が、Cloudflare に403（error 1010）で止められた。独自の User-Agent を付けて直した（`measure-authz.sh` も同じ）。

## 本番（09）に向けて

- 同じ契約テストを、本番のWorkers（`ENGINE_URL` なし。Containerのエンジン）に流す。手順は `docs/ops/production-09-contracts.md`（`scripts/contracts-prod.sh`）。
- ログインの段は、本番でも開発用の設定（Accessの後ろ）で流す。登録した人をSQLの利用者に結び付ける本番の文（`CREATE USER ... FROM REGISTRATION`）は段階1Aで、まだない。本番の設定でのログインは計画08【本番】で確かめた。

## 再現の手順

```bash
deploy/native/up.sh
pnpm install
scripts/contracts.sh
```
