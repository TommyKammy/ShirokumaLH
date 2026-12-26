# 3B-04 実環境ローカル2回移送の仕様と検証記録

| 項目 | 内容 |
|---|---|
| 計画 | [段階3](../plans/stage-3.md) の 3B-04 復元後の機能照合（R3-05）のうち、実環境ローカル2回移送 |
| 日時 | 2026-12-26（UTC、ローカル実行） |
| 版 | 作業開始時 HEAD `dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c`。並行担当により native の `ACCOUNT_RESTORE_ID` 実装が入り、Codex が `apps/edge/dist/node-server.mjs` と `apps/edge/wasm/core.wasm` を再ビルド済みの作業ツリー。本検証では再ビルドせず既存成果物を使用した。既存差分・計画・共通仕様書は変更していない |
| 対象 | `scripts/stage3b-dual.mjs`（新規）、`scripts/stage3b-dual.d.mts`（新規）、`apps/edge/test/dual-transfer.test.ts`（新規）、本書（新規）のみ |
| 環境 | macOS、Node 26.13.0。既存の `apps/edge/dist/node-server.mjs` と `apps/edge/wasm/core.wasm`、既存 Wrangler 4.168.0、既存依存だけを使用 |
| 条件 | 合成データのみ。ローカルの一時ディレクトリと動的ポートだけを使用。外部アクセス、秘密・環境ファイルの参照、依存追加、コミット、デプロイは行っていない |
| 対象外 | 本番 Cloudflare、実 D1/R2、実 DO、実 IdP、実エンジン、Iceberg 物理データ、Task·Pipe·GC の実周期、利用者受入、全体フォーマット |

## 1. 目的と範囲

3B-04 の機能照合のうち、WASM harness による照合（別担当）とは独立に、実際のネイティブサーバー（`node dist/node-server.mjs`）と実際のローカル Workers ランタイム（`wrangler dev --local`）を**別々に起動**して、次を1本のローカル実行で確認する。

- 実 SQL と実認証（Better Auth のメール・パスワード登録/ログイン、`/v1/setup`、SQL セッション）で権限、操作台帳、再送結果を作る。
- プロセスを停止し、実 SQLite の Account 正本を [restore-account.mjs](../../deploy/cloudflare/restore-account.mjs) の分割 API（`exportAccountParts` / `importAccountParts`）で新規の空領域へ移送する。ディレクトリの単純コピーは使わない。
- 認証ストレージ（Workers の D1 ローカル SQLite、ネイティブの `auth.sqlite`）を SQLite の SQL で複製し、復元先だけに [clear-auth.sql](../../deploy/clear-auth.sql) を適用する。
- 復元先を凍結した状態で `ACCOUNT_RESTORE_ID` を指定して起動しても帳簿・復元記録・監査・認証が一切変化しないこと、凍結解除後の通常起動で実機能により失効追記が**一度だけ**入り、同じ復元 ID の再起動では重複しないことを、ネイティブと Wrangler の両方で確認する。
- 復元先で旧 SQL セッションと旧認証 Cookie を拒否し、再ログイン、権限、台帳・操作履歴、同じ操作 ID の再送、競合を照合する。
- `ACCOUNT_MAINTENANCE_FROZEN=1` で起動し、生存確認以外の HTTP が 503 `ACCOUNT_MAINTENANCE_FROZEN`（SQLSTATE `57P03`）になり、台帳・監査・セッション・復元記録・エンジン実行の増分が 0 であることを確認する。
- 復元先で新しい操作を追加した後、復元先を次の移送元にして2回目の移送を行い、同じ検証（凍結中の ID 指定でも無変更、解除後一度のみ失効を含む）を再度行う。

対象は制御プレーンの DDL と認証・台帳に限定する。実エンジンは使わず、ループバックの監査/エンジン用スタブで `/v1/audit` だけを受け付け、それ以外の経路への要求をエンジン要求として数える。公開の保守 API は追加・呼び出ししない。製品機能自体は編集していない。

## 2. 実行スクリプトの仕様（`scripts/stage3b-dual.mjs`）

### 2.1 起動と分離

```bash
node scripts/stage3b-dual.mjs --target native|wrangler|all
```

- `--target all` はネイティブと Wrangler を**同時にではなく順番に**、それぞれ独立した一時ディレクトリ（`mkdtemp`）と動的ポートで実行する。既定は `all`。
- 各ターゲットで監査/エンジンスタブはポート0のループバック HTTP サーバー、エッジは `freePort()` で取得した動的ポートを使う。
- 同一ターゲット内では、移送元・復元先1（凍結確認・通常起動・再起動・凍結確認）・復元先2（同様）を同じ動的ポート（同じ `PUBLIC_URL`）で順番に起動する。Better Auth のメール認証の発行者は `PUBLIC_URL` に依存するため、移送前後で発行者を維持する既存手順に合わせている。プロセスは必ず停止・終了待ちをしてから次を起動する。
- Wrangler には空の一時 env ファイルだけを `--env-file` で渡し、`--local`、`--inspector-port 0`、`WRANGLER_SEND_METRICS=false`、`CI=true` を使う。既存の `.dev.vars` は参照しない。子プロセスには外部の秘密になり得る環境変数を渡さず、必要な `PATH`/`HOME`/`TMPDIR` 等だけを引き継ぐ。
- 既存の `apps/edge/dist/node-server.mjs`、`apps/edge/wasm/core.wasm`、Wrangler の存在だけを確認し、ビルド・依存追加は行わない。ネイティブは環境変数 `ACCOUNT_RESTORE_ID`、Wrangler は `--var ACCOUNT_RESTORE_ID:<値>` を渡す。
- 実行結果は標準出力へ JSON で出す。トークン・パスワード・秘密値は出力に含めない。標準エラーには開始/完了の進捗だけを出す。一時ディレクトリ・子プロセス・スタブは `finally` で片付ける。

### 2.2 実 SQL・認証・権限・再送の作成

- `FIRST_ADMIN=setup` と実行ごとの一時 `SETUP_TOKEN` で起動し、Better Auth の `/api/auth/sign-up/email` で `admin@example.test` と `analyst@example.test` の2人を実登録する。管理者は `/v1/setup` で ADMIN にする。
- 実認証 Cookie で `POST /v1/sessions` を呼んで SQL セッショントークンを得る。`/v1/dev/users`（ローカルのみ `ALLOW_DEV_SESSIONS=1`）で2人目を SQL 利用者 `ANALYST1` に結び付け、`GRANT ROLE analyst TO USER analyst1` を行う。
- 管理者の制御プレーン SQL で `USE ROLE ACCOUNTADMIN`、`CREATE ROLE analyst`、`CREATE DATABASE sales`、`CREATE SCHEMA sales.raw`、`GRANT USAGE ON DATABASE sales TO ROLE analyst`、`GRANT USAGE ON SCHEMA sales.raw TO ROLE analyst` を実行する。
- `CREATE ROLE dual_ops_role` を UUIDv7 の操作 ID 付きで実行し、同じ操作 ID・同じ文の再送が 200 で同じ正規化結果を返し、台帳版を進めないこと、同じ操作 ID・違う文が 409 `OPERATION_ID_CONFLICT` になることを確認する。
- 利用者 ANALYST1 で `USE DATABASE sales`、`USE SCHEMA sales.raw`、`SHOW TABLES IN SCHEMA sales.raw` が許可され、`CREATE ROLE denied_role` が 403 `INSUFFICIENT_PRIVILEGES` になることを確認する。
- 移送前のスナップショットとして `SHOW GRANTS TO ROLE analyst`、`SHOW DATABASES`、`SHOW SCHEMAS IN DATABASE sales`、`SHOW ROLES`、`SHOW OPERATIONS ID = '<操作ID>'` を保存する。`SHOW` の `is_current` 列だけは新しいセッションの選択状態に依存するため比較から除き、それ以外の列・行と SQLite の `authz_log` 生の版・JSON 文字列を照合する。

### 2.3 停止と分割移送

- 移送・凍結の前にプロセスを SIGTERM で停止し、終了を待つ。実行中はループバックの `/v1/audit` に監査イベントを配送させ、SQLite の `audit_outbox` / `audit_inflight` が空で `audit_sink` が存在するまで待つ。
- Account 正本の SQLite を読み取り専用で開き、`ACCOUNT_MAINTENANCE_FROZEN=1` と停止確認7項目を付けて `exportAccountParts` を呼ぶ。分割幅は3件とし、複数パートになること、マニフェストの停止点（正本件数・版・SHA-256、監査名前空間、キュー0、GC読取リーズ0、凍結変数と値）を確認する。出力の `physical` は `null`（物理データ変換は対象外）。移送元 SQLite は読み取りのみで変更しないことを前後の正本ダイジェストで確認する。
- 復元先は新規ファイルに、product の Account スキーマと同じ空の表（`account_schema` 版1、空の `authz_log`、監査3表、空のチェックポイント表）を作り、`account_restores` を持たない状態で `importAccountParts` を実行する。移送元のディレクトリやファイルをそのままコピーすることはしない。読み戻しで全版・JSON 文字列が一致し、監査名前空間が同じで新しい監査キューが `cutoff = 0` で始まること、`account_restores` がなく失効追記もまだ入っていないことを確認する。
- Wrangler ローカルの Account DO SQLite は、一時 persist 配下の `v3/do/*AccountDO/*.sqlite` から `account_schema` と `authz_log` を持つファイルをスキーマ検査で特定する。復元先の新規 persist には、同じ相対パスに空の Account SQLite を product 互換の表構成（`__miniflare_do_name` を含む）で作成して分割パートをインポートする。既存の `test-restore.mjs` のような persist ディレクトリの `cpSync` は使わない。
- 認証ストレージは移送元の SQLite（Wrangler はローカル D1 の SQLite、ネイティブは `auth.sqlite`）を SQLite の `VACUUM INTO` で新しいファイルへ写し（単一 DB の SQL コピーであり、ディレクトリコピーではない）、復元先にだけ [clear-auth.sql](../../deploy/clear-auth.sql) を適用する。Wrangler は `wrangler d1 execute --local --persist-to <復元先> --file deploy/clear-auth.sql` で適用する。ネイティブは同じ SQL ファイルを `node:sqlite` で `PRAGMA foreign_keys=ON` のトランザクション内で実行する。適用前後で `user` / `account` が保持（各2件、パスワード列も保持）され、`session`・OAuth トークン・`verification`・`jwks`・`cli_device`・`cli_attempts` が0、`account` のアクセストークン等が NULL になることを確認する。

### 2.4 実機能による復元時の旧セッション失効（`ACCOUNT_RESTORE_ID`）

- 本スクリプトは手動の `applyRestoreInvalidation` を**持たない**。復元先の Account SQLite は分割インポート直後には `account_restores` 表も `invalidate_sessions` 追記も持たず、失効はネイティブ・Wrangler の実装に任せる。
  - ネイティブは [runtime.ts](../../apps/edge/src/node/runtime.ts) の起動処理（`accountRestoreId ?? restoreId ?? process.env.ACCOUNT_RESTORE_ID`）が、凍結されていないときだけ `accountDb` のトランザクション内で [schema.ts](../../apps/edge/src/account/schema.ts) の `invalidateAfterRestore` を呼ぶ。
  - Wrangler は [do.ts](../../apps/edge/src/account/do.ts) の AccountDO コンストラクタが、凍結されていないときだけ `ctx.storage.transactionSync` 内で同じ `invalidateAfterRestore` を呼ぶ。
- **凍結中は ID 指定でも無変更**: 復元先を `ACCOUNT_MAINTENANCE_FROZEN=1` かつ `ACCOUNT_RESTORE_ID=<新しい32桁小文字16進>` で起動し、`GET /healthz` が 200、その他の HTTP が 503 になることを確認したうえで、停止後の SQLite を調べ、`authz_log` の件数・ダイジェスト、`account_restores` 表の有無/行、監査・チェックポイント・認証表・監査スタブ・エンジン要求がすべて前後で不変で、失効追記も復元 ID 記録も入っていないことを確認する。
- **解除後一度のみ失効**: 同じ復元 ID のまま凍結を外して通常起動すると、ネイティブは起動時に、Wrangler は最初の Account アクセス（旧トークン拒否の確認）で、実装が `invalidate_sessions` を正本の版 N+1 に1件だけ追記し、`account_restores` にその ID を1件記録する。移送元の版1〜Nの内容がすべて保持され、旧 SQL トークンが 404 `OBJECT_NOT_FOUND` になることを確認する。さらに同じ復元 ID で通常再起動し、新しいセッションが 200 のまま、正本の版・ダイジェスト・`account_restores` が増えないこと（重複しないこと）を確認する。
- 2回目の移送先でも同じ新しい復元 ID を使い、凍結中の無変更、解除後の失効追記が版 M+1 に1件だけ、旧セッション拒否、`account_restores` がその ID 1件であることを確認する。

### 2.5 復元後の照合と凍結確認

- 復元先1の分割移送・認証消去の直後に、**凍結 + 復元 ID 指定**の事前確認を行う（旧トークンは送るが入口で 503 になる）。その後、同じ復元 ID で通常起動し、旧 SQL トークン（移送元の管理者・利用者）が `GET /v1/session` と `POST /v1/sql` で 404 `OBJECT_NOT_FOUND` になること、旧 Better Auth Cookie が `/api/auth/get-session` で利用者を返さないことを確認する。
- メール・パスワードで管理者と利用者を再ログインし、新しい SQL セッションの役割が `ACCOUNTADMIN` / `ANALYST` であること、移送前の権限スナップショット（グラント、データベース、スキーマ、ロール）、分析者の許可/拒否、操作履歴スナップショットが一致することを確認する。操作 ID の再送は同じ正規化結果を返し、版を進めず、競合は 409、正本の版が変わらないことを確認する。
- 復元先1では追加の操作 `CREATE ROLE post_restore_role`（新しい UUIDv7 操作 ID）を実行し、`SHOW OPERATIONS ID` の結果を保存する。2回目の移送後にこの操作も再送・照合する。
- 停止後に同じ復元 ID で通常再起動し、新しい管理者セッションが 200 のままであること、正本の版・ダイジェストと `account_restores` が増えないことを確認する。
- 復元後の凍結確認では、有効な復元後トークンを使って `ACCOUNT_MAINTENANCE_FROZEN=1`（同じ復元 ID を指定）で起動し、`GET /healthz` が 200、`POST /v1/sessions`、`POST /v1/sql`、`GET /v1/session`、`POST /api/auth/sign-in/email`、`POST /v1/dev/users` がすべて 503 で、本文が `code=ACCOUNT_MAINTENANCE_FROZEN`・`sqlstate=57P03`・既存メッセージと一致し、`cache-control: no-store` であることを確認する。前後で Account 正本ダイジェスト/件数、監査 sink/outbox/inflight、`account_restores`、チェックポイント行、認証 DB の各表件数とアカウントトークン、ネイティブの結果ページ数（通常起動済みのため 0 件）、監査スタブのリクエスト/受付イベント、エンジン要求がすべて増分0であることを確認する（実行0）。なお凍結解除前の事前確認では復元直後の結果ページ DB がまだ存在しないため、ページ数は比較対象外（`null`）とする。
- 2回目の移送では、復元先1の停止後 SQLite から同じ分割 API で復元先2の新規空領域へ移送し、認証 DB を再度 SQL コピーして `clear-auth.sql` を適用する。復元先2でも凍結 + 新復元 ID の事前確認（無変更）→ 通常起動（一度のみ失効）→ 検証 → 復元後の凍結確認の順に行う。復元先2の通常起動では、移送元と復元先1の両方の旧 SQL トークン・旧 Cookie を拒否し、再ログイン、権限、復元先1で追加した操作を含む台帳の先頭一致と操作再送、競合、失効追記1件（版は移送元件数+1）を確認する。

### 2.6 補助関数と回帰試験

`scripts/stage3b-dual.mjs` は回帰試験用に、空の Account DB 作成、SQLite ストレージアダプタ、`applyClearAuthSql`、`copySqliteByVacuum`、`splitTransferAccount` をエクスポートする。手動の失効追記関数は持たない。`scripts/stage3b-dual.d.mts` はその型定義、`apps/edge/test/dual-transfer.test.ts` は4件の回帰試験を提供する。

1. 実 SQLite の複数行を分割 API で3パートに移送し、新規空の復元先で全行・監査名前空間と `cutoff=0`・`account_restores` なし・チェックポイント/監査キュー空を確認。移送元の不変、既存の復元先を上書きしないことを確認。
2. 分割移送直後の復元先に `account_restores` 表も失効追記もないことを確認し、凍結解除後に実行される製品の `invalidateAfterRestore`（[schema.ts](../../apps/edge/src/account/schema.ts)）を同じ復元 ID で2回適用しても追記は1回だけで、別 ID では追加されることを確認。凍結中に呼ばれないことは実スクリプト側で確認する。
3. 実際の Better Auth マイグレーション2本で作った認証 SQLite に [clear-auth.sql](../../deploy/clear-auth.sql) を適用し、利用者・アカウント・パスワードを保持しつつセッション・OAuth トークン・検証・JWKS・CLI 表とアカウントのトークン列を消すことを確認。
4. `copySqliteByVacuum` が単一 SQLite ファイルを SQL で複製し、同じディレクトリの無関係なファイルをコピーせず、移送元の内容を変えず、既存の出力先を拒否することを確認。

## 3. 変更したファイル

- `scripts/stage3b-dual.mjs`（新規・今回更新）— 独立実行スクリプト本体と回帰試験用の補助関数。手動の失効適用を削除し、両ターゲットの実 `ACCOUNT_RESTORE_ID` を使う。凍結中の ID 指定無変更確認を追加。
- `scripts/stage3b-dual.d.mts`（新規・今回更新）— 上記スクリプトの型宣言から手動失効関数を削除。
- `apps/edge/test/dual-transfer.test.ts`（新規・今回更新）— 4件の回帰試験。手動関数の試験を、製品の `invalidateAfterRestore` が復元先で一度だけ効くことの試験に更新。
- `docs/measurements/3b-dual.md`（本書、新規・今回更新）。

既存のソース、テスト、`dist/node-server.mjs`、`wasm/core.wasm`、既存差分、計画、共通仕様書は変更していない。製品機能の実装・修正は行っていない。

## 4. ローカル検証記録

### 4.1 実行コマンドと結果

すべてローカルの合成データのみ。シェルは `rtk` を前置して実行した。

| 実行 | 結果 |
|---|---|
| `rtk node scripts/stage3b-dual.mjs --target all` | 終了コード0。`ok: true`、`targets` 2件（`native` / `wrangler`）とも `status: "ok"`。ネイティブ所要 19,981 ms、Wrangler 所要 30,755 ms |
| `rtk proxy pnpm --filter @shirokumalh/edge exec vitest run test/dual-transfer.test.ts` | 1ファイル、**4件合格**、失敗0（407 ms） |
| `rtk node --check scripts/stage3b-dual.mjs` | 合格 |
| `rtk proxy pnpm --filter @shirokumalh/edge exec tsc -p .` | 本変更のファイルに型エラーなし。並行担当の未コミット `test/restore-maintenance-worker.ts`・`test/restore-physical-fixture.ts`・`test/restore-storage.ts`・`test/restore-verification.test.ts` の既存エラーのみ（対象外のため未変更） |
| `rtk git status --short -- scripts/stage3b-dual* apps/edge/test/dual-transfer* docs/measurements/3b-dual.md`（読取） | 本変更の新規4ファイルだけが対象として現れる（Git への書き込みなし） |

### 4.2 観測値

両ターゲットで同じ流れを実測した。

| 項目 | ネイティブ | Wrangler ローカル |
|---|---|---|
| 起動 | `node dist/node-server.mjs`（既存再ビルド版） | `wrangler dev --local --env dev` |
| 認証 | Better Auth 実登録/再ログイン、2利用者、Cookie、`/v1/setup`、SQL セッション | 同左（D1 ローカル） |
| 移送元の正本 | 14件（版1〜14）、監査名前空間固定、監査 `cutoff` 25 | 同左 |
| 認証 DB の `clear-auth.sql` 後 | user 2 / account 2 保持、session 0、トークン/検証/JWKS/CLI 0、account トークン NULL | 同左 |
| 1回目移送 | 分割パート5件（3行/パート）、14行、停止点確認合格、`physical: null`、移送直後は `account_restores` なし・失効追記なし | 同左 |
| 凍結中（ID 指定） | 5要求すべて503、`restoreIdRecorded: false`、`account_restores` 表なし、正本・監査・認証・エンジンの増分0 | 同左 |
| 解除後の失効 | ネイティブ runtime の `ACCOUNT_RESTORE_ID` で版15に失効1件、`account_restores` に ID 1件 | 実 AccountDO の `ACCOUNT_RESTORE_ID` で版15に失効1件、ID 1件 |
| 同じ復元 ID の再起動 | 新セッション200、正本の版・ダイジェスト・`account_restores` 不変 | 同左 |
| 復元先1の追加操作 | `CREATE ROLE post_restore_role` を追加後、正本22件 | 同左 |
| 2回目移送 | 分割パート8件（3行/パート）、22行、同様に凍結中 ID 指定で無変更、解除後は版23に失効1件 | 同左 |
| 旧 SQL セッション拒否 | 旧2トークンの `/v1/session` と `/v1/sql` が404 `OBJECT_NOT_FOUND`、再ログイン後も旧拒否 | 同左 |
| 旧認証 Cookie | `/api/auth/get-session` で利用者を返さない | 同左 |
| 権限・台帳・再送 | グラント/DB/スキーマ/ロール/操作スナップショット一致、同一操作 ID 再送200で版不変、競合409、復元先1追加操作も2回目移送後に再送一致 | 同左 |
| 復元後の凍結中 HTTP | `dest1`・`dest2` 各5要求がすべて503 `ACCOUNT_MAINTENANCE_FROZEN` / `57P03` / `no-store`、`/healthz` 200、`restoreIdRecorded: true` のまま不変 | 同左 |
| 復元後の凍結中の実行0 | 台帳・監査 outbox/inflight/sink・`account_restores`・チェックポイント・認証セッション・結果ページ・監査スタブ配送・エンジン要求の増分すべて0（`dest1`・`dest2`） | 同左（結果ページは対象外、その他はすべて0） |
| 監査/エンジンスタブ | 監査 `/v1/audit` 3回・受付77イベント、それ以外のエンジン要求0（全実行中） | 同左 |
| 施行時間 | 19,981 ms | 30,755 ms |

### 4.3 再実行手順

リポジトリ直下で実行する。既存の `dist/node-server.mjs` と `wasm/core.wasm`（Codex が再ビルド済みのもの）が必要で、ビルドは行わない。一時ディレクトリと子プロセスは終了時に片付ける。

```bash
rtk node scripts/stage3b-dual.mjs --target all
rtk proxy pnpm --filter @shirokumalh/edge exec vitest run test/dual-transfer.test.ts
```

依存追加、外部通信、本番資格情報、`.dev.vars` の参照は不要。Wrangler には空の一時 env ファイルだけを渡す。

## 5. 未済・制限

- **別担当の WASM harness 照合**は本書の範囲外で、重複して実施していない。本書は実ネイティブ/Wrangler の制御プレーン・認証・台帳の2回移送を対象とする。Iceberg 物理データ、CLONE、Time Travel、Stream、WAP、GC の物理状態は対象外（`physical: null`、[3b-03](3b-03.md)/[3b-ice](3b-ice.md)/別担当の記録を参照）。
- **`ACCOUNT_RESTORE_ID` の実機能**: 前回の手動 `applyRestoreInvalidation` は実経路から外して削除した。ネイティブは再ビルド済み `dist/node-server.mjs` の runtime 実装、Wrangler は実 AccountDO 実装で、凍結中の無変更・解除後一回のみの失効・同一 ID 再起動の冪等性を確認した。製品機能自体の変更・修正は行っていない。
- **D1 のローカル移送**: `wrangler d1 export --local` は `--persist-to` を受け付けないため、ローカル D1 の SQLite ファイルを SQLite の `VACUUM INTO` で SQL コピーし、`wrangler d1 execute --local --persist-to ... --file deploy/clear-auth.sql` で認証消去を適用した。実 D1 のエクスポート/インポート、実 IdP、実認証秘密の交換は行っていない。`BETTER_AUTH_SECRET` は1シナリオ内の一時乱数で、移送前後で同一の値を使った（旧 Cookie は `clear-auth.sql` のセッション削除で拒否されることを確認した）。
- **凍結の実行0**: 実エンジン・Task・Pipe・GC・ウェアハウスを構成せず、制御プレーン DDL だけを使った。凍結中の「実行0」は、HTTP 503 とループバックのエンジン要求0、台帳・監査・セッション・復元記録・結果ページの増分0で確認した。Task/Pipe/GC の実周期・実コンテナ起動・凍結解除後の再開は [3b-freeze](3b-freeze.md) 等の別試験の範囲で、本書では再現していない。
- **移送件数**: 制御プレーン操作の小規模合成ログ（14件→22件）で確認した。2,999・3,000・3,001・20,000件の台帳移送は [3b-03](3b-03.md) の範囲で、本書では実施していない。
- **`SHOW` の比較**: `is_current` は移送後の新しいセッションの選択状態に依存するため比較から除外した。権限・カタログ・ロール・操作履歴の他の列/行と SQLite の正本全行は比較している。
- **並行作業**: 他の担当が追加中の `restore-*` テスト群には型エラーが残っているが、指定領域外のため変更していない。全体フォーマット、全試験スイート、コミット、デプロイは実行していない。完了判定は Codex 担当。
