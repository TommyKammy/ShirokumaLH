# Cloudflare 配布手順

1A-10 ではオフライン検証までを実施する。実リソースの作成、実アカウントへの反映、外部 IdP と復旧の検証は 1A-11 で扱う。

## ローカルで確認する

[ビルド環境](../native/README.md)を用意し、リポジトリのルートから実行する。Wrangler はロックファイルの版を使う。Wrangler のログには公開設定や識別子が出るため、CI では架空の [example.json](example.json) だけを使う。

```bash
pnpm install --frozen-lockfile
apps/edge/scripts/build-core.sh
apps/warehouse/scripts/build-engine.sh
pnpm --filter @shirokumalh/web build
deploy/cloudflare/check.sh
```

[設定生成](config.mjs) は両アプリの [Wrangler 設定](https://developers.cloudflare.com/workers/wrangler/configuration/) を読み、相対パスを保った検証用の `wrangler.check.json` を作る。Warehouse と Edge を dry-run し、一時ディレクトリの D1 に移行を2回適用する。復元用の認証消去 SQL と、停止中に複製したローカルの Account DO での失効も試す。API への公開や実カタログとの通信は行わない。Container のイメージビルドとサイズ検査は CI の別ステップで行う。

## 実アカウントでの手順（1A-11）

[費用のガード](../../docs/ops/cloudflare-cost-guard.md) に従い、対象アカウント、費用、削除対象と停止方法を確認してから進める。例の設定では同時起動1、1日の実行900秒、保存1 GiB、Budget DO の超過許容額0ドル。Cloudflare 全体の請求上限を保証する設定ではない。

1. 専用のプロジェクト名を `prefix` に決める。配布用ドメインを管理者に制限し、OIDC に `<origin>/api/auth/callback/oidc` を登録する。HTTPS の発行者、クライアントID、最初の管理者の検証済み `sub` を準備する。開発用登録と開発用セッションは無効のままにする。
2. D1 に `<prefix>-auth`、非公開の R2 に `<prefix>-results` を作る。結果用バケットの `query-results/` に1日後の削除規則を設定する。Iceberg は[専用の別バケットと Basin Catalog](../../docs/ops/production-06a-basin.md)を使う。自動回収と compaction は止める。結果の削除規則をデータバケットに適用しない。
3. [構造化ストリーム](https://developers.cloudflare.com/basin-pipelines/streams/manage-streams/)を [audit.json](audit.json) で作り、Worker のバインドだけを許可する。例は `pnpm --dir apps/edge exec wrangler pipelines streams create lh_audit --schema-file ../../deploy/cloudflare/audit.json --http-enabled=false`。乱数で決めた `audit_` + 小文字16進32桁の名前空間を固定し、同じ Basin Catalog の `events` 表を出力先にする。Pipelines の設定で Iceberg sink を作り、21列すべてを定義順に明示して転送する。転送 SQL で追加の列や型変換を入れない。[本番測定](../../docs/measurements/1a-11-exit.md)では Basin 側が先頭に `__ingest_ts` を追加し、同列で日ごとに分割した。これを含む22列から履歴を照会できた。[ネイティブの監査書き込み](../../crates/engine/src/audit.rs)は非分割・21列の表を必要とするため、同じ出力表へ混在させない。
4. 例をリポジトリ外にコピーし、設定を実値に置き換える。D1 の UUID とストリームの ID を使う。Warehouse 用の非公開 JSON に `CONTROL_TOKEN`、`SHIROKUMA_CATALOG_URI`、`SHIROKUMA_WAREHOUSE`、`SHIROKUMA_CATALOG_TOKEN` を入れる。Edge 用の別の非公開 JSON に乱数の `BETTER_AUTH_SECRET`（32文字以上）と秘密クライアントの場合の `OIDC_CLIENT_SECRET` を入れる。各ファイルは 0600 で保管し、コマンドラインや変数設定に秘密の値を直接書かない。
5. 対象アカウントと生成した2ファイルを確認する。初回は `ACCOUNT_RESTORE_ID` を未設定にする。[D1 の移行](https://developers.cloudflare.com/d1/reference/migrations/)を先に適用し、Container と Warehouse DO を持つ Worker、その名前を参照する Edge の順にデプロイする。公開は Edge の独自ドメインだけとし、[同一オリジンの静的資産](https://developers.cloudflare.com/workers/static-assets/routing/worker-script/)を配信する。

```bash
node deploy/cloudflare/config.mjs "$HOME/lh/site.json"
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

設定生成時に `SHIROKUMA_GC_ENGINE_URL` を指定すると、回収用の Workflow と Cron が構成に追加される。専用の管理プロセスと秘密の設定が別途必要になる。既定は無効。[回収の条件と復旧手順](../../docs/measurements/1b-02-gc.md#再現と運用)を確認する。

管理プロセスを公開せずに接続する場合は、Cloudflare Tunnel 経由でそのプロセスだけを宛先とする VPC Service を作り、設定生成時に `SHIROKUMA_GC_VPC_SERVICE_ID` にその UUID を指定する。エッジの `GC_SERVICE` バインディングを CLONE と回収の両方に使用する。Tunnel と同じホストのループバックに限定して待ち受ける場合は、例として `SHIROKUMA_GC_ENGINE_URL=http://127.0.0.1:18775` を指定し、VPC Service 側でも同じ宛先とポートを固定する。公開ホスト名や DNS ルートは不要。専用の `GC_TOKEN` は引き続き必要で、バインディング経由のリクエストが失敗しても公開経路には切り替わらない。

### CLONE の接続先

物理テーブルを含む CLONE は、上記のアカウント専用の管理プロセスに接続する。`SHIROKUMA_GC_ENGINE_URL` と `GC_TOKEN` を設定し、同じ版のサーバーを使う。この構成では定期回収も有効になるので、カタログの自動メンテナンスを停止してから使う。開発用の `ENGINE_URL` がある場合はローカルの共有エンジンでも試験できる。[操作の照合と復旧](../../docs/measurements/1b-03-clone.md#中断と復旧)を参照。

## 名前付きステージ

[ステージの運用設定](../../docs/measurements/1b-04-stages.md#運用設定)に従い、エッジに `STAGE_ENDPOINT`、`STAGE_REGION`、`STAGE_BUCKET` を設定する。内部用の `STAGE_ACCESS_KEY_ID`・`STAGE_SECRET_ACCESS_KEY` と外部用の `STAGE_ENCRYPTION_KEY` はWorkers のシークレットに登録する。暗号鍵は復元用に別途保管する。署名付き URL の接続先には CLI 端末からも到達できる必要がある。ローカルの再現手順は `bash scripts/stage-contracts.sh`。

自動取り込みを使う場合は [パイプと Storage Integration の設定例](../../docs/measurements/2-05-ingestion.md#自動取り込みの運用設定) に従う。
