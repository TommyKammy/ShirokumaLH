# 3D-02 導入・疎通・撤去ガイド（Cloudflare / ネイティブ）

| 項目 | 内容 |
|---|---|
| 対象 | 段階3D-02 の初回導入案内。Cloudflare の Deploy ボタンとガイド付き CLI、ネイティブの Compose 再現 |
| 状態 | ローカル実装・検証用。**本番リリース・一般公開は未公開**。今回のローカル検証では実デプロイ・実アカウント操作を行っていない。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照（配布物に同梱しない） |
| 標準経路 | [ADR-0001](../adr/0001-platform-and-dependencies.md) を変更しない。Cloudflare（Workers/DO/D1/Containers/Basin Catalog/Pipelines/ステージ/OIDC）が標準、ネイティブ（単一ホストの Docker Compose）が第二ターゲット |
| 併設文書 | [配布物と検証](stage3d-package.md)、[更新・復旧・書込み再開後照合・撤去](stage3d-update-restore.md)、[3D-03 配布用ローカルシナリオ](stage-3d-scenario.md)、[版固定サンプル](../../samples/stage3d/README.md) |

配備を始める前に[保持期間表と個人 PAT の制約](stage3e-data-and-pat.md)を確認する。評価には合成データを使用し、期限内の完全消去や独立した連携アプリ主体を必要とする場合は導入判断を保留する。

## Cloudflare（標準経路）

### Deploy ボタン

[![Deploy to Cloudflare](../../deploy/cloudflare/deploy-button.svg)](https://deploy.workers.cloudflare.com/?url=https://github.com/TommyKammy/ShirokumaLH/tree/main/deploy/cloudflare/template)

ボタンはこのリポジトリの実 origin にある独立配備可能な静的 Workers Assets テンプレート [`deploy/cloudflare/template/`](../../deploy/cloudflare/template/README.md)（[wrangler.jsonc](../../deploy/cloudflare/template/wrangler.jsonc) と [public/index.html](../../deploy/cloudflare/template/public/index.html)）を指す。ボタンが配備するのは**導入ガイドの HTML だけ**で、ShirokumaLH 本体の Worker、DO、D1、R2、Basin Catalog、Pipelines、ステージ、OIDC 構成は配備しない。本体は複数 Worker 構成でルートに単一の Wrangler 設定がないため、下の前提設定を用意し、既存の `config.mjs`・Wrangler 手順で別途デプロイする。ガイド Worker の配備・リクエスト・転送にも Cloudflare アカウントの費用・利用枠がかかる場合があるため[費用のガード](cloudflare-cost-guard.md)を確認し、不要になったガイド Worker は撤去する。同じガイド HTML は [public/index.html](../../deploy/cloudflare/template/public/index.html) をローカルで直接開いて確認できる（秘密入力・外部スクリプト・外部 CSS・画像読み込みなし）。**origin の公開状態は未確認**であり、非公開の間は Deploy ボタン・ガイド内のソースリンクを利用できない。外部環境でのボタン操作・デプロイ完了は未検証で、今回のローカル検証では実デプロイを行わない。架空の配布 URL や実在しないデモ環境は記載しない。

前提設定（詳細は [Deploy テンプレート案内](../../deploy/cloudflare/template/README.md)）:

- 対象アカウントで Workers、Durable Objects、D1、Containers、R2、Workflows、Pipelines、Basin Catalog が使えること。費用と停止方法を[費用のガード](cloudflare-cost-guard.md)で確認する。
- 秘密を含まないリポジトリ外の `site.json`（`prefix`・HTTPS の `origin`/`issuer`・`clientId`・`adminSubject`・D1 UUID の `databaseId`・ストリームの `streamId`・`audit_` + 32桁16進の `auditNamespace`）。
- 専用 D1 `<prefix>-auth`、非公開の結果用 R2 `<prefix>-results`（`query-results/` に1日後の削除規則）、専用 Basin Catalog とデータ用 R2、21列の監査ストリームと Iceberg sink、名前付きステージを使う場合の変数・秘密。
- OIDC のコールバック `<origin>/api/auth/callback/oidc`、`OIDC_CLIENT_SECRET`・`BETTER_AUTH_SECRET` 等は 0600 のリポジトリ外秘密ファイルまたは秘密管理機構だけに置く。開発用登録・セッションは無効のままにする。
- 既存の `config.mjs` で設定生成 → D1 移行 → Warehouse（MaintenanceDO v2・管理用イメージ）→ Edge の順にデプロイする（[Cloudflare 配布手順](../../deploy/cloudflare/README.md)）。

ボタンから開いた後は、下のガイド付き CLI で設定を検証し、既存手順に従って Basin・Pipelines・ステージ・OIDC を構成する。標準経路の設定生成は既存の `deploy/cloudflare/config.mjs` と Wrangler を使い、別の経路へ切り替えない。

### ガイド付き CLI（標準はローカル dry-run）

`scripts/stage3d-package-guide.mjs` は設定ファイル（秘密を含まない `site.json`）を検証し、構成・疎通・撤去の手順を表示する。引数なしの実行は**ローカル dry-run**で、ネットワーク通信もサービス変更もしない。秘密は環境変数または 0600 のリポジトリ外ファイルだけに置き、`site.json` にトークン・パスワード・クライアント秘密を入れない（余分なフィールドは検証で拒否する）。

```bash
# ローカル dry-run（既定）。例示設定で手順を確認する
node scripts/stage3d-package-guide.mjs cloudflare --config deploy/cloudflare/example.json

# 実設定ファイル（リポジトリ外、秘密を含めない）で構成手順を確認する
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json"

# 工程ごとに表示する
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step oidc
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step basin
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step pipelines
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step stage
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step deploy
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step teardown
```

検証内容は既存の `deploy/cloudflare/config.mjs` に合わせ、`prefix`、`origin`（HTTPS のオリジン）、`issuer`（HTTPS）、`clientId`、`adminSubject`、`databaseId`（UUID）、`streamId`（32桁16進）、`auditNamespace`（`audit_` + 32桁16進）の必須・形式・前後空白を確認する。あわせて手元の `deploy/cloudflare/audit.json` が21列の監査スキーマであること、Wrangler 設定に AccountDO/Warehouse/MaintenanceDO と v1/v2 移行があること、既存 `config.mjs` の標準経路（`workers_dev = false`、名前付き `MaintenanceEntrypoint`）を確認する。例示用の予約ドメインは dry-run では警告にとどめ、`--live` では拒否する。

案内する構成:

- **OIDC**: IdP に `<origin>/api/auth/callback/oidc` を登録し、`OIDC_ISSUER`・`OIDC_CLIENT_ID`・検証済み `FIRST_ADMIN_SUBJECT` を設定する。`OIDC_CLIENT_SECRET` は秘密管理機構または 0600 ファイルだけに置く。開発用の登録・セッションは無効のままにする。
- **Basin Catalog / R2**: 専用の非公開バケットと Basin Catalog を作り、自動メンテナンス（compaction・snapshot expiration）を無効にする。カタログ URI・ウェアハウス・トークン・任意の S3 設定は 0600 のリポジトリ外ファイルに保管し、結果用バケットや利用者へ渡さない。
- **Pipelines / 監査**: D1 `<prefix>-auth`、非公開の結果用 R2 `<prefix>-results`（`query-results/` に1日後の削除規則）、`audit.json` から作る構造化ストリーム、21列を順に定義した Iceberg sink を案内する。作成した D1 UUID・ストリーム ID・監査名前空間を `site.json` に記録し、初回と新規の書き込みが履歴へ現れることを確認する。
- **ステージ**: `STAGE_ENDPOINT`・`STAGE_REGION`・`STAGE_BUCKET` をエッジの変数に、`STAGE_ACCESS_KEY_ID`・`STAGE_SECRET_ACCESS_KEY`・`STAGE_ENCRYPTION_KEY` を Worker の秘密だけに設定する。暗号鍵は復元用に別保管し、署名 URL の到達先を CLI 端末からも確認する。
- **設定生成とデプロイ**: 既存の `config.mjs` で設定を生成し、D1 移行 → Warehouse（MaintenanceDO の v2 移行と管理用イメージを含む）→ Edge の順にデプロイする。内部管理用経路を使う場合だけ既存手順どおり `SHIROKUMA_GC_INTERNAL=1` を使う。
- **疎通**: dry-run では対象（エッジの `/healthz`、OIDC の discovery）と認証付き読み取り確認の手順を表示する。外部への GET は `--step connectivity --live` を明示したときだけ実行し、HTTPS・リダイレクト追従なし・タイムアウトあり・認証情報送信なしで確認する。
- **撤去**: 稼働停止・監査配送完了・未決着確認・共有資源を除く専用資源だけの削除順を案内する。詳細は[安全な撤去](stage3d-update-restore.md#teardown)。

結果は `--json` でも得られる。終了コードは 0（検証・dry-run 合格）、1（設定・検査・疎通の失敗）、2（引数・使用法の誤り）。`--live` は `--step connectivity` とだけ併用できる。

## ネイティブ（Compose 再現）

配布用の Compose は `deploy/native/stack.yaml` で、開発用の固定資格情報を含む `compose.yaml`・`up.sh`・`env.sh`・`s3.json`・`setup-lakekeeper.sh` は配布物に含めず、導入先で使わない。既存の [単一ホスト版の導入と復元](../../deploy/native/README.md) の `init` → `up` → `status` の手順をそのまま使う。

```bash
# ローカル dry-run: stack.yaml のサービス・必須変数・ループバック公開・秘密バインド・固定イメージを確認する（Docker は操作しない）
node scripts/stage3d-package-guide.mjs native --step compose
node scripts/stage3d-package-guide.mjs native --step compose --json

# 既存インスタンスの権限だけを確認する（config.json の中身は読まない・表示しない）
node scripts/stage3d-package-guide.mjs native --instance "$HOME/lake" --step compose
```

再現する構成:

- サービスは `postgres`・`seaweedfs`・`create-bucket`・`migrate`・`lakekeeper`・`setup`・`audit`・`edge`。PostgreSQL 17、SeaweedFS 4.55、Lakekeeper v0.15.1、curl 8.16.0 と、版固定タグのローカルエンジンイメージ `${LH_IMAGE:?}` を使う（`:latest` は拒否する）。
- 必須設定は `${VAR:?}` で要求し、既存の `stack.mjs init` が 0700 のインスタンスディレクトリと 0600 の `config.json`/`s3.json`、乱数鍵を生成する。`LH_ACCESS`・`LH_SECRET`・`LH_PG`・`LH_KEY`・`BETTER_AUTH_SECRET` などを固定値で埋め込まない。
- 公開ポートはエッジの `127.0.0.1:${LH_PORT:?}:8798` だけ。DB・SeaweedFS・Lakekeeper・監査エンジンは内部ネットワークだけで、Docker ソケットをコンテナへ渡さない。
- SeaweedFS の S3 設定は 0700/0600 のホスト秘密ファイルを読み取り専用でマウントし、コンテナ内の tmpfs に `umask 077`・`chmod 0400` でコピーする。監査用エンジンとエッジは別サービスで、`ENGINE_COMMAND` と `SHIROKUMA_GC_COMMAND` を配布用 `stack.yaml` で設定する。
- 実起動は既存 README の `node deploy/native/stack.mjs init "$instance"` → `up` → `status` と `curl` の確認を使う。ガイドは Docker を起動せず、コマンドと検証だけを表示する。バックアップ・更新・空環境への復元・撤去は既存 README と[更新・復旧・照合・撤去](stage3d-update-restore.md)を参照する。

## 開発用ローカル試験と配布先のサンプル利用

- **開発用固定資格情報は配布しない**。`deploy/native/env.sh` 等は配布物に含めない。`scripts/stage3c-live.sh` は `deploy/native/env.sh` を必須とするため、3D-03 の開発用ローカル統合試験は元ソースツリーから実行する（配布先で `stage3c-live.sh` を動かさない）。
- **配布先ではサンプルを利用する**。版固定サンプルは [samples/stage3d/README.md](../../samples/stage3d/README.md)（`v1/sample.json` と `v1/expected.json`）、3D-03 の手順は [stage-3d-scenario.md](stage-3d-scenario.md) を参照し、利用者自身の導入環境で利用する。サンプル3ファイル、シナリオ文書、シナリオ本体 `scripts/stage3d-scenario.mjs`、オフライン回帰試験 `scripts/stage3d-scenario.test.mjs` は両環境の配布物に必須で含まれる。

## ローカル実装の範囲

- この文書とローカルスクリプトはローカル検証の範囲であり、今回のローカル検証では実デプロイ・実配備・実サービス操作を行わない。**本番リリース・一般公開は未公開**。
- 実ブラウザー、統合起動、本番外の実環境試験は本書のローカル範囲外。
- 3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照する（配布物に同梱しない）。3D-03 の利用者シナリオは [stage-3d-scenario.md](stage-3d-scenario.md) を参照する。
