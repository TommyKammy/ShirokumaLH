# Cloudflare Deploy テンプレート案内（3D-02）

このディレクトリは、ルートに単一の Wrangler 設定がない ShirokumaLH の**複数 Worker 構成**（Warehouse Worker + Edge Worker、D1、結果用 R2、Basin Catalog、監査 Pipelines、名前付きステージ、OIDC）に合わせた、Deploy ボタンで配備する独立した静的 Workers Assets テンプレートです。[wrangler.jsonc](wrangler.jsonc) と [public/index.html](public/index.html) を含み、ボタンが配備するのは**導入ガイドの HTML だけ**です。ShirokumaLH 本体の Worker、DO、D1、R2、Basin Catalog、Pipelines、ステージ、OIDC 構成は配備しません。

- ガイドは秘密入力・環境変数・外部スクリプト・外部 CSS・外部フォント・画像読み込みを持たない単一の静的 HTML です。同じ HTML は配布物・ソースの [public/index.html](public/index.html) をブラウザーで直接開いてローカルでも確認できます。
- このガイド Worker の配備・リクエスト・転送にも Cloudflare アカウントの利用枠や料金が発生する場合があります。事前に[費用のガード](../../../docs/ops/cloudflare-cost-guard.md)を確認し、不要になったガイド Worker は撤去してください。
- **本番リリース・一般公開は未公開**です。リポジトリ origin の公開状態は未確認のため、非公開の間は Deploy ボタンやガイド内のソースリンクを利用できません。今回のローカル検証では実デプロイ・実配備を行いません。
- 標準経路は [ADR-0001](../../../docs/adr/0001-platform-and-dependencies.md) の Cloudflare。本体の導入は下記の前提設定を用意し、既存の `deploy/cloudflare/config.mjs` と Wrangler の経路で行います。
- 開発用の固定資格情報（`deploy/native/env.sh` など）は配布・利用しません。3D-03 の開発用ローカル統合試験は元ソースツリーから実行し、配布先では [samples/stage3d](../../../samples/stage3d/README.md) と [3D-03 配布用ローカルシナリオ](../../../docs/ops/stage-3d-scenario.md) を利用者環境で参照します（[配布物と検証](../../../docs/ops/stage3d-package.md)）。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照します（配布物に同梱しません）。

## 必要な前提設定

1. **アカウントと公開状態**: Cloudflare アカウントで Workers、Durable Objects、D1、Containers、R2、Workflows、Pipelines、Basin Catalog を使えること。費用と停止方法を [費用のガード](../../../docs/ops/cloudflare-cost-guard.md) で確認する。リポジトリ origin が公開されている必要がある（公開状態は未確認）。新規アカウントでの初回導入は対象外。
2. **秘密を含まない `site.json`**: [example.json](../example.json) をリポジトリ外（0600）へコピーし、`prefix`、`origin`（HTTPS の独自ドメイン）、`issuer`（HTTPS の OIDC 発行者）、`clientId`、`adminSubject`、`databaseId`、`streamId`、`auditNamespace` を実値に置き換える。トークン・パスワード・クライアント秘密を `site.json` に書かない（ガイド付き CLI が余分なフィールドとして拒否する）。
3. **D1 と結果用 R2**: 専用 D1 `<prefix>-auth` と非公開の結果用 R2 `<prefix>-results` を作り、結果バケットの `query-results/` に1日後の削除規則を設定する。D1 UUID を `databaseId` に記録する。結果用バケットをデータ用バケットと共有しない。
4. **Basin Catalog と専用データバケット**: 専用の非公開 R2 バケットと Basin Catalog を別に用意し、自動メンテナンス（compaction・snapshot expiration）を無効にする。カタログ URI・ウェアハウス・トークン・任意の S3 設定を 0600 のリポジトリ外 JSON（例: `$HOME/lh/warehouse.json`）へ保管する。詳細は [Basin Catalog の手順](../../../docs/ops/production-06a-basin.md)。
5. **監査 Pipelines**: [audit.json](../audit.json) の21列から構造化ストリームを作り、Iceberg sink の出力表に21列を定義順で明示する（追加列・型変換を入れない）。`streamId` と `auditNamespace`（`audit_` + 32桁16進）を `site.json` に記録し、Worker のバインドだけを許可する。
6. **OIDC**: IdP に `<origin>/api/auth/callback/oidc` を登録し、発行者・クライアント ID・最初の管理者の検証済み `sub` を設定する。機密クライアントの `OIDC_CLIENT_SECRET` は秘密管理機構または 0600 のリポジトリ外ファイルだけに置く。開発用サインアップと開発用セッションは無効のままにする。
7. **秘密ファイル**: Warehouse 用と Edge 用の非公開 JSON（0600、リポジトリ外）に `CONTROL_TOKEN`、カタログ設定、`BETTER_AUTH_SECRET`（32文字以上）、必要な `OIDC_CLIENT_SECRET` を入れる。内部の管理用経路を使う場合だけ、既存 README に従い `SHIROKUMA_GC_INTERNAL=1`、共通の `GC_TOKEN`（32文字以上）、専用 `SHIROKUMA_GC_BUCKET`・S3 資格情報を追加する。秘密をコマンドライン引数や Git に書かない。
8. **ステージ（使う場合）**: `STAGE_ENDPOINT`・`STAGE_REGION`・`STAGE_BUCKET` をエッジの変数に、`STAGE_ACCESS_KEY_ID`・`STAGE_SECRET_ACCESS_KEY`・`STAGE_ENCRYPTION_KEY` を Worker の秘密だけに設定する。暗号鍵は復元用に別途保管する。

## 設定検証とデプロイ順序

リポジトリのルートで、まずローカル dry-run のガイド付き CLI で設定を検証する（外部通信・サービス変更なし）。

```bash
node scripts/stage3d-package.mjs verify --dir <検証済み配布物ディレクトリ>
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json"
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step oidc
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step basin
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step pipelines
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step stage
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step deploy
```

実デプロイは上記 dry-run と [Cloudflare 配布手順](../README.md) の確認後、既存経路で行う。ルートに単一の Wrangler 設定を置かず、次の順序を守る。

1. `node deploy/cloudflare/config.mjs "$HOME/lh/site.json"`（内部管理用経路を使う場合だけ `SHIROKUMA_GC_INTERNAL=1`）で設定を生成する。
2. `pnpm --dir apps/edge exec wrangler d1 migrations apply DB --remote --config wrangler.release.json` で D1 移行を適用する。
3. Warehouse Worker（MaintenanceDO の v2 移行と管理用イメージを含む）→ Edge Worker の順にデプロイする。
4. 入口を管理者に制限した状態で OIDC、Web/CLI/MCP、監査履歴、権限、停止・再開、上限、未決着操作を確認する。途中で失敗したら入口を閉じ、鍵とデータを保持する。

## 制約

- Deploy ボタンが配備するのは導入ガイドの静的 HTML だけであり、ShirokumaLH 本体や実 IdP/Basin/Pipelines/ステージは配備・設定しない。実デプロイ・実アカウント操作はこのローカルテンプレートの範囲外であり、成功を保証しない。
- トラブル時の更新・復旧・書込み再開後照合・安全な撤去は [更新・復旧・書込み再開後照合・撤去](../../../docs/ops/stage3d-update-restore.md) を参照する。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照する（同梱しない）。
