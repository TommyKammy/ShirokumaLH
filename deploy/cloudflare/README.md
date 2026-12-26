# Cloudflare 配布手順

1A-10 ではオフライン検証までを実施する。実リソースの作成、実アカウントへの反映、外部 IdP と復旧の検証は 1A-11 で扱う。

[導入・疎通ガイド](../../docs/ops/stage3d-onboarding.md) と [更新・復旧・書込み再開後照合・撤去](../../docs/ops/stage3d-update-restore.md) を参照する。段階3D-02 のガイド付き CLI と Deploy ボタン用の静的ガイドテンプレートはローカル実装・検証用で、今回のローカル検証では実デプロイ・実アカウント操作を行っていない。**本番リリース・一般公開は未公開**。リポジトリ origin の公開状態は未確認。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照する（配布物に同梱しない）。

## Deploy ボタン（3D-02）

[![Deploy to Cloudflare](deploy-button.svg)](https://deploy.workers.cloudflare.com/?url=https://github.com/TommyKammy/ShirokumaLH/tree/main/deploy/cloudflare/template)

ボタンはこのリポジトリの実 origin にある独立配備可能な静的 Workers Assets テンプレート [`template/`](template/README.md)（[wrangler.jsonc](template/wrangler.jsonc) と [public/index.html](template/public/index.html)）を指す。ボタンが配備するのは**導入ガイドの HTML だけ**で、ShirokumaLH 本体の Worker、DO、D1、R2、Basin Catalog、Pipelines、ステージ、OIDC 構成は配備しない。本体は複数 Worker 構成でルートに単一の Wrangler 設定がないため、前提設定を用意して既存の `config.mjs`・Wrangler 手順で別途デプロイする。ガイド Worker の配備・リクエスト・転送にも費用・利用枠がかかる場合があるため[費用のガード](../../docs/ops/cloudflare-cost-guard.md)を確認し、不要になったガイド Worker は撤去する。同じガイド HTML は [template/public/index.html](template/public/index.html) をローカルで開いて確認できる（秘密入力・外部スクリプト・外部 CSS・画像読み込みなし）。

標準経路は [ADR-0001](../../docs/adr/0001-platform-and-dependencies.md) のとおり Cloudflare。前提設定は [テンプレート案内](template/README.md) に記載する（公開状態未確認の origin、D1/R2/Basin/Pipelines/監査ストリーム/ステージ/OIDC、秘密を含まないリポジトリ外の `site.json`、0600 の秘密ファイル、D1 移行後に Warehouse → Edge の順でデプロイ）。origin が公開されているかは未確認のため非公開の間は利用できず、外部環境でのボタン操作・デプロイ完了は未検証。今回のローカル検証では実デプロイを行わない。架空の環境 URL は記載しない。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照する。

## ガイド付き CLI（3D-02、標準はローカル dry-run）

`scripts/stage3d-package-guide.mjs` は秘密を含まない `site.json` を検証し、OIDC・Basin Catalog・Pipelines（21列の監査ストリーム）・名前付きステージ・設定生成/デプロイ順・疎通・安全な撤去を案内する。既定は**ローカル dry-run**で、ネットワーク通信・サービス変更・秘密ファイルの読み取りを行わない。`site.json` にトークンやパスワードを書くと余分なフィールドとして拒否する。

```bash
# 例示設定（example.json）で手順を確認するローカル dry-run
node scripts/stage3d-package-guide.mjs cloudflare --config deploy/cloudflare/example.json
# 実設定（リポジトリ外・秘密なし）
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json"
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step basin
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step pipelines
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step stage
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step oidc
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step connectivity
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step teardown
```

- 検証は `deploy/cloudflare/config.mjs` と同じ必須項目・HTTPS・識別子形式に加え、`audit.json` の21列、Wrangler 設定の AccountDO/Warehouse/MaintenanceDO・v1/v2 移行、既存 `config.mjs` の標準経路（`workers_dev = false`・名前付き `MaintenanceEntrypoint`）を確認する。
- 疎通の実通信は `--step connectivity --live` を明示したときだけ、HTTPS GET（リダイレクト追従なし・タイムアウト・認証情報なし）で行う。例示用の予約ドメインでは `--live` を拒否する。エッジ `/healthz` は 200 または Access 保護の 302/401/403 を到達として記録し、OIDC discovery は 200 と issuer 一致を確認する。
- 撤去は `--step teardown` か `node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase teardown` で、稼働停止・監査配送完了・未決着確認・専用資源だけの削除順を確認する。詳細は [導入・疎通ガイド](../../docs/ops/stage3d-onboarding.md) と [更新・復旧・書込み再開後照合・撤去](../../docs/ops/stage3d-update-restore.md)。
- 配布物の生成・検証は `node scripts/stage3d-package.mjs build --env all --out <リポジトリ外>` と `verify --dir <同ディレクトリ>`。許可リスト・未追跡実装・秘密/作業成果物の除外、配布時のリンク非リンク化と主要ガイドのリンク検証は [配布物と検証](../../docs/ops/stage3d-package.md) を参照。
- 3D-03 の版固定サンプル（[samples/stage3d](../../samples/stage3d/README.md)）と [配布用ローカルシナリオ](../../docs/ops/stage-3d-scenario.md) は両環境の配布物に必須で含まれる。開発用固定資格情報（`deploy/native/env.sh` 等）は配布せず、`scripts/stage3c-live.sh` は `deploy/native/env.sh` 必須の開発用ハーネスなので、3D-03 の開発用ローカル試験は元ソースツリーから実行する。配布先ではサンプルとシナリオ手順を利用者環境で参照する。

## ローカルで確認する

[ビルド環境](../native/README.md)を用意し、リポジトリのルートから実行する。Wrangler はロックファイルの版を使う。Wrangler のログには公開設定や識別子が出るため、CI では架空の [example.json](example.json) だけを使う。

```bash
pnpm install --frozen-lockfile
apps/edge/scripts/build-core.sh
apps/warehouse/scripts/build-engine.sh
pnpm --filter @shirokumalh/web build
deploy/cloudflare/check.sh
```

[設定生成](config.mjs) は両アプリの [Wrangler 設定](https://developers.cloudflare.com/workers/wrangler/configuration/) を読み、相対パスを保った検証用の `wrangler.check.json` を作る。Warehouse と Edge を dry-run し、内部の管理用経路（`SHIROKUMA_GC_INTERNAL=1`）と凍結設定の生成・バインディング・移行も検査する。さらに一時ディレクトリの D1 に移行を2回適用する。復元用の認証消去 SQL と、停止中に複製したローカルの Account DO での失効も試す。API への公開や実カタログとの通信は行わない。Container のイメージビルドとサイズ検査は CI の別ステップで行う。

## 実アカウントでの手順（1A-11）

[費用のガード](../../docs/ops/cloudflare-cost-guard.md) に従い、対象アカウント、費用、削除対象と停止方法を確認してから進める。例の設定では同時起動1、1日の実行900秒、保存1 GiB、Budget DO の超過許容額0ドル。Cloudflare 全体の請求上限を保証する設定ではない。

1. 専用のプロジェクト名を `prefix` に決める。配布用ドメインを管理者に制限し、OIDC に `<origin>/api/auth/callback/oidc` を登録する。HTTPS の発行者、クライアントID、最初の管理者の検証済み `sub` を準備する。開発用登録と開発用セッションは無効のままにする。
2. D1 に `<prefix>-auth`、非公開の R2 に `<prefix>-results` を作る。結果用バケットの `query-results/` に1日後の削除規則を設定する。Iceberg は[専用の別バケットと Basin Catalog](../../docs/ops/production-06a-basin.md)を使う。自動回収と compaction は止める。結果の削除規則をデータバケットに適用しない。
3. [構造化ストリーム](https://developers.cloudflare.com/basin-pipelines/streams/manage-streams/)を [audit.json](audit.json) で作り、Worker のバインドだけを許可する。例は `pnpm --dir apps/edge exec wrangler pipelines streams create lh_audit --schema-file ../../deploy/cloudflare/audit.json --http-enabled=false`。乱数で決めた `audit_` + 小文字16進32桁の名前空間を固定し、同じ Basin Catalog の `events` 表を出力先にする。Pipelines の設定で Iceberg sink を作り、21列すべてを定義順に明示して転送する。転送 SQL で追加の列や型変換を入れない。[本番測定](../../docs/measurements/1a-11-exit.md)では Basin 側が先頭に `__ingest_ts` を追加し、同列で日ごとに分割した。これを含む22列から履歴を照会できた。[ネイティブの監査書き込み](../../crates/engine/src/audit.rs)は非分割・21列の表を必要とするため、同じ出力表へ混在させない。
4. 例をリポジトリ外にコピーし、設定を実値に置き換える。D1 の UUID とストリームの ID を使う。Warehouse 用の非公開 JSON に `CONTROL_TOKEN`、`SHIROKUMA_CATALOG_URI`、`SHIROKUMA_WAREHOUSE`、`SHIROKUMA_CATALOG_TOKEN` を入れる。内部の管理用経路（下記）を有効にする場合は、さらにエッジと同じ値の `GC_TOKEN`（32文字以上）、専用バケット名 `SHIROKUMA_GC_BUCKET`、専用 R2/S3 の `SHIROKUMA_S3_ACCESS_KEY_ID` と `SHIROKUMA_S3_SECRET_ACCESS_KEY`（必要なら `SHIROKUMA_S3_ENDPOINT`、`SHIROKUMA_S3_REGION`、`SHIROKUMA_S3_PATH_STYLE`）を入れる。Edge 用の別の非公開 JSON に乱数の `BETTER_AUTH_SECRET`（32文字以上）、秘密クライアントの場合の `OIDC_CLIENT_SECRET`、内部経路を使う場合は Warehouse と同じ `GC_TOKEN` を入れる。各ファイルは 0600 で保管し、コマンドラインや変数設定に秘密の値を直接書かない。
5. 対象アカウントと生成した2ファイルを確認する。初回は `ACCOUNT_RESTORE_ID` を未設定にする。内部の管理用経路を使う場合は `SHIROKUMA_GC_INTERNAL=1` を付けて設定を生成し、`GC_SERVICE` が Warehouse の名前付き入口 `MaintenanceEntrypoint` を指すこと、`vpc_services` がなく `GC_WORKFLOW` と 17 18 Cron があること、Warehouse に `MaintenanceDO` の v2 移行と管理用イメージがあることを確認する。旧外部経路から移行するときは下記の凍結・停止・照合の順を守る。[D1 の移行](https://developers.cloudflare.com/d1/reference/migrations/)を先に適用し、Container と Warehouse DO（および `MaintenanceDO`）を持つ Worker、その名前を参照する Edge の順にデプロイする。公開は Edge の独自ドメインだけとし、[同一オリジンの静的資産](https://developers.cloudflare.com/workers/static-assets/routing/worker-script/)を配信する。

```bash
SHIROKUMA_GC_INTERNAL=1 node deploy/cloudflare/config.mjs "$HOME/lh/site.json"
pnpm --dir apps/edge exec wrangler d1 migrations apply DB --remote --config wrangler.release.json
pnpm --dir apps/warehouse exec wrangler deploy --config wrangler.release.json --secrets-file "$HOME/lh/warehouse.json"
pnpm --dir apps/edge exec wrangler deploy --config wrangler.release.json --secrets-file "$HOME/lh/edge.json"
```

6. 外部公開前に OIDC、Web・CLI・MCP、ポリシー、監査履歴の反映遅延、停止・再開、上限、未決着操作を確認する。途中で失敗したら入口を閉じ、必要に応じて Warehouse の `CONTAINERS_HALT` を有効にする。鍵とデータを保持し、移行後の版と互換なコードだけを使う。

## 更新・障害復旧の確認項目

- 書き込みを止め、実行と監査配送の完了を確認する。アラーム、外部書き込み、回収が進まない時間帯で、[Account DO の復旧地点](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/)、D1 の復旧地点とエクスポート、Iceberg の表 UUID・メタデータの位置・スナップショット、参照中の R2 オブジェクト、監査名前空間、配布版と鍵の版を同じ記録に対応させる。更新後も戻せるよう独立した保管先で参照先を保全する。
- 隔離した復旧先で正本とカタログ、データ、D1 を同じ時点へ戻し、外部入口を閉じたまま移行を適用する。D1 の復旧先にだけ [clear-auth.sql](../clear-auth.sql) を適用し、認証秘密を交換する。結果バケットには新しい空のものを使う。`ACCOUNT_RESTORE_ID` に復旧のたびに新しい16バイトの乱数を小文字16進で渡し、設定を生成する。Account DO は正本に旧セッション失効を一度だけ追記する。同じ復旧作業中は同じ値を使う。
- 旧トークンが拒否され、新しいログインが再起動後も有効であること、権限とレコードの一致、操作台帳とコミット証跡、履歴の可視性を照合してから公開と回収を再開する。
- [1A-11 の復元試験](../../docs/measurements/1a-11-restore.md)で、同一アカウントに別の空の環境を作り、合成データを復元した。移送元と同じ表 UUID の登録は、元カタログとの併存時に409になった。復元に失敗しても元カタログは削除せず、元の正本とファイルを保持して中止する。[元環境を保持する復元手順](../../docs/ops/cloudflare-restore.md)では、復元先に新しい表 UUID を割り当てる。未決着の操作がなく、監査配送を終えた小規模な停止移送で確認した。
- メール認証では発行者を維持するため `PUBLIC_URL` を切替前後で同じ値にする。新ホストで「登録待ち」になった場合は、権限の再付与を行う前に発行者と利用者 ID を照合する。Pipelines は既存表への接続に制約があるので、過去の履歴だけでなく、新規書き込みが履歴に現れることも確認する。

## スナップショットの期限切れとファイルの回収

設定生成時に `SHIROKUMA_GC_INTERNAL=1` を指定すると、Cloudflare 内で完結する管理用の経路、回収用の Workflow、毎日 UTC 18時17分 の Cron が構成に追加される。既定は無効。[ADR-0003](../../docs/adr/0003-maintenance.md) と[回収の条件・切替手順](../../docs/measurements/3b-01.md)を確認する。

- エッジの Account は既存の `GC_SERVICE`（Fetcher）と `GC_TOKEN` で、Warehouse Worker の**名前付き WorkerEntrypoint `MaintenanceEntrypoint`** にだけ `POST /gc` を送る。サービスバインディングは `{ binding: "GC_SERVICE", service: "<prefix>-warehouse", entrypoint: "MaintenanceEntrypoint" }` で、Warehouse の default export の `fetch` は `/gc` を 404 で拒否する（公開測定構成でも管理用入口にならない）。`GC_ENGINE_URL` には既存 Account の HTTPS 検証を通すための解決しないマーカー（`https://account-maintenance.invalid`）だけを置き、実通信はバインディングで行う。
- Warehouse の `MaintenanceDO`（`account-maintenance` の1つ）が管理専用イメージ `container/Dockerfile.maintenance` を要求ごとにオンデマンド起動する。起動は `--gc-http --max-lifetime <秒>` で、寿命は Budget の許可から求め、Container 自身も期限で終了する。既存の保守プロトコル（`clone` / `plan` / `sweep`）だけを転送し、SQLの実行や任意のHTTP転送は通さない。
- 起動はすべて Budget DO の `management` 稼働として記録し（管理用の識別子は `account-maintenance`、種別は `lite`）、同時1台・停止スイッチ・月の上限・連続稼働の上限・台帳不能を既存の規則で強制する。設定不足・停止中・上限時は起動しない。要求の完了・失敗時は必ず停止し、停止を確認できない間は台帳の枠を残して alarm と次の要求で再確認する。起動・処理・停止・失敗は秘密を含まない識別子（稼働 ID・段階・状態など）の構造化ログと台帳で追跡する。
- Warehouse にはカタログ設定（`SHIROKUMA_CATALOG_URI`・`SHIROKUMA_WAREHOUSE`・`SHIROKUMA_CATALOG_TOKEN` と任意の type/version）、`GC_TOKEN`、`SHIROKUMA_GC_BUCKET`、専用 S3 の `SHIROKUMA_S3_ACCESS_KEY_ID` / `SHIROKUMA_S3_SECRET_ACCESS_KEY`（と任意の endpoint・region・path style）が必要。`GC_TOKEN` はエッジと Warehouse で同じ値にする。Edge の `GC_TOKEN` と Warehouse の秘密はそれぞれの非公開 JSON で配備する。
- カタログの自動メンテナンス（期限切れ・compaction・孤児ファイル削除）は止め、専用バケットと明示的な S3 権限を使う。共有ファイルは参照を確認してから回収し、GC・CLONE の既存の台帳・保護対象・公開停止はそのまま使う。

### 旧 HTTPS / VPC 経路からの移行

旧外部常駐プロセス向けの `SHIROKUMA_GC_ENGINE_URL` と `SHIROKUMA_GC_VPC_SERVICE_ID` の生成結果は明示的な移行用に残す。内部経路との混在は設定生成で拒否する。移行は **切替前は凍結 → 旧経路停止 → 対象照合 → 凍結解除** の順で行う。

1. `ACCOUNT_MAINTENANCE_FROZEN=1` を付けて設定を生成（または両 Worker の変数を `1` にする）し、新しい GC・CLONE・Task/Pipe・ウェアハウス起動を止める。`gc-workflow` は定期 Workflow と再試行中の GC Workflow を起動・実行せず、Warehouse の `/gc` も 503 で拒否する。実行中の保守が終わるまで待つ。
2. 外部の管理プロセスと Tunnel / VPC 接続を停止し、旧経路の設定・資格情報を外す。カタログとデータは保持する。
3. Warehouse に上記の秘密・変数を設定し、`MaintenanceDO` の v2 移行と管理用イメージを含む版を配備する。`SHIROKUMA_GC_INTERNAL=1` と凍結を維持したままエッジ設定を生成・配備し、`GC_SERVICE` が `MaintenanceEntrypoint` を指すこと、`vpc_services` と旧外部 URL がないこと、対象のカタログ・専用バケット・S3 の向き先が Account の正本と参照中の表に一致することを照合する。
4. 凍結を解除し、次の定期 GC または制御した CLONE で、構造化ログの `maintenance_started` / `maintenance_request` / `maintenance_stopped`、Budget 台帳の `kind: "management"` の終了、Container の停止、共有行の保持と不要分の保存量減少を確認する。異常時は再凍結して戻す。

### CLONE の接続先

物理テーブルを含む CLONE も、同じ内部の管理用経路（`SHIROKUMA_GC_INTERNAL=1`、`GC_SERVICE` → `MaintenanceEntrypoint`、`GC_TOKEN`）を使う。同じ版のサーバーを焼いた管理用イメージを使い、カタログの自動メンテナンスを停止してから使う。旧外部経路は上記の移行手順でのみ使う。開発用の `ENGINE_URL` がある場合はローカルの共有エンジンでも試験できる。[操作の照合と復旧](../../docs/measurements/1b-03-clone.md#中断と復旧)を参照。

## 名前付きステージ

[ステージの運用設定](../../docs/measurements/1b-04-stages.md#運用設定)に従い、エッジに `STAGE_ENDPOINT`、`STAGE_REGION`、`STAGE_BUCKET` を設定する。内部用の `STAGE_ACCESS_KEY_ID`・`STAGE_SECRET_ACCESS_KEY` と外部用の `STAGE_ENCRYPTION_KEY` はWorkers のシークレットに登録する。暗号鍵は復元用に別途保管する。署名付き URL の接続先には CLI 端末からも到達できる必要がある。ローカルの再現手順は `bash scripts/stage-contracts.sh`。

自動取り込みを使う場合は [パイプと Storage Integration の設定例](../../docs/measurements/2-05-ingestion.md#自動取り込みの運用設定) に従う。
