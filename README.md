# ShirokumaLH

ShirokumaLH は、Snowflake に慣れた利用者が自分の環境に導入して使う分析基盤です。Iceberg のデータに SQL でアクセスし、ロール・権限・マスキング・行アクセスポリシー・監査を共通の制御経路で扱います。Web ワークベンチのほか、CLI、MCP、Python や BI ツールから同じ SQL API を利用できます。SaaS ではなく、1回の導入が1つの環境（シングルテナント）になります。

**ライセンス: Apache-2.0（Apache License 2.0）** — 全文は [LICENSE](LICENSE) を参照してください。配布物にも LICENSE と本表示を含め、配布スクリプトの検証で確認します。

## 状態と検証範囲

**公開リポジトリで個人開発中の実験的なプロジェクトです。** [段階3Fの開発手順とローカル試験](docs/plans/stage-3f-development.md)から、機能ごとに試せます。

**ローカル実験版を公開中です。本番環境は未公開です。** 3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照してください（3D 用の配布物には同梱しません）。このリポジトリの配布物・導入ガイド・ローカル回帰試験はローカル検証の範囲であり、本番配備・運用・公開を保証しません。今回のローカル実装・検証では実デプロイ・実アカウント操作を行っていません。計画は[段階3 実装計画](docs/plans/stage-3.md)を参照してください。

**導入前に** [データ保持・削除と個人 PAT の制約](docs/ops/stage3e-data-and-pat.md)を確認してください。初回の評価は合成データに限ります。個人データの完全消去保証と、個人に依存しないアプリの常時連携は初回サポート対象外です。

## ローカルQuickstart

**[v0.1.0-preview.4](https://github.com/TommyKammy/ShirokumaLH/releases/tag/v0.1.0-preview.4)** はApple Silicon Mac・Linux x86_64向けの単一Nativeソース実験版です。ReleaseのAssetsから同じ名前の `.tar.gz` と `.sha256` を取得し、[導入手順](samples/quickstart/PREVIEW.md)に従って `make preview-check` を実行します。

SQL・Python Notebook・dbt・Supersetに加え、`make demo-numeric` で38桁整数と桁あふれ、`make demo-generation` で50万件の明細・カテゴリ別集計・総額の世代固定と再送を確認できます。各工程は独立した一時環境で動きます。整数は既定で64ビットです。作業表を直接読む場合は世代固定が適用されません。

[互換仕様](docs/spec/snowflake-native.md) ｜ [残存Gap](docs/measurements/stage-3f-gap-refresh.md) ｜ [段階7の判定](docs/measurements/stage-7-06.md) ｜ [段階8以降のロードマップ](docs/plans/stage-8.md)

初回は [Nativeデモ](samples/quickstart/README.md) で合成売上を使います。Docker Compose、Rust、Node.js・pnpm、uv が必要です。クラウドアカウントは不要です。

```sh
make demo
make demo-test
make demo-python  # 合成売上のNotebookを実行
make demo-dbt  # 合成売上のdbtマートと品質レポート
# 任意で公開データを取得
make demo-tlc
make demo-python-tlc  # NYC TLCのNotebookを実行
make demo-dbt-tlc  # NYC TLCのdbtマートと品質レポート
# 大規模な測定は必要時のみ個別に実行
# make demo-dbt-1m-tlc
# make demo-dbt-10m-tlc
# Superset 環境の準備手順は samples/quickstart/README.md を参照
# make demo-bi
# make demo-bi-tlc
# make demo-bi-10m-tlc
make demo-clean
```

[段階4の検証結果](docs/measurements/stage-4-07.md) · [段階4の開発計画](docs/plans/stage-4.md) · [互換範囲と残る差](docs/measurements/stage-3f-gap-refresh.md) · [3Nのローカル検証結果](docs/measurements/stage-3n-07.md)

## Cloudflare 構成（3E実環境検証は凍結中）

[![Deploy to Cloudflare](deploy/cloudflare/deploy-button.svg)](https://deploy.workers.cloudflare.com/?url=https://github.com/TommyKammy/ShirokumaLH/tree/main/deploy/cloudflare/template)

[ADR-0001](docs/adr/0001-platform-and-dependencies.md) の標準経路は Cloudflare です（Workers、Durable Objects、D1、Containers、R2 Data Catalog/Basin Catalog、Workflows、Pipelines、ステージ、OIDC）。上の Deploy ボタンは、このリポジトリの実 origin にある独立配備可能な静的 Workers Assets テンプレート [`deploy/cloudflare/template/`](deploy/cloudflare/template/README.md)（[wrangler.jsonc](deploy/cloudflare/template/wrangler.jsonc) と [public/index.html](deploy/cloudflare/template/public/index.html)）を指します。ボタンが配備するのは**導入ガイドの HTML だけ**で、ShirokumaLH 本体の Worker、DO、D1、R2、Basin Catalog、Pipelines、ステージ、OIDC 構成は配備しません。本体は複数 Worker 構成でルートに単一の Wrangler 設定がないため、下の前提設定を用意し、既存の `config.mjs`・Wrangler 手順で別途デプロイします。

同じガイド HTML は [public/index.html](deploy/cloudflare/template/public/index.html) をローカルで直接開いて確認できます（秘密入力・外部スクリプト・外部 CSS・外部フォント・画像読み込みなし）。ガイド Worker の配備・リクエスト・転送にも Cloudflare アカウントの利用枠や料金がかかる場合があるため、[費用のガード](docs/ops/cloudflare-cost-guard.md)を確認し、不要になったガイド Worker は撤去してください。

[3Dの導入記録](docs/ops/stage3d-onboarding.md)では origin の公開状態は未確認でした。今回のローカル検証では外部の配備ボタンを操作していません。

**前提設定**: リポジトリ origin の公開（外部環境でのボタン操作・デプロイ完了は未検証）、専用 D1 `<prefix>-auth` と結果用 R2 `<prefix>-results`、専用 Basin Catalog とデータバケット、21列の監査ストリーム、OIDC クライアントとコールバック、秘密を含まない `site.json`（`prefix`・`origin`・`issuer`・`clientId`・`adminSubject`・`databaseId`・`streamId`・`auditNamespace`）、0600 の Warehouse/Edge 秘密ファイル、使う場合のステージ設定が必要です。詳細は [Deploy テンプレート案内](deploy/cloudflare/template/README.md) に記載しています。今回のローカル検証では実デプロイを行わず、架空の配布 URL や実在しないデモ環境は使いません。

ボタンでガイドを開いた後、または手元から導入する場合は、既存の [Cloudflare 配布手順](deploy/cloudflare/README.md) とガイド付き CLI を使います。ガイド付き CLI の既定は**ローカル dry-run**で、外部通信もサービス変更も行いません。

```bash
# 例示設定で構成手順を確認する（ローカル dry-run）
node scripts/stage3d-package-guide.mjs cloudflare --config deploy/cloudflare/example.json

# 実設定ファイル（秘密を含めない site.json）で検証・案内を確認する
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json"
node scripts/stage3d-package-guide.mjs cloudflare --config "$HOME/lh/site.json" --step connectivity
```

ガイドは設定検証、OIDC、Basin Catalog、Pipelines（21列の監査ストリーム）、名前付きステージ、設定生成・デプロイ順、疎通、撤去を案内します。設定にトークンやパスワードを入れると拒否し、秘密は環境変数または 0600 のリポジトリ外ファイルだけに置きます。外部への HTTPS GET による疎通確認は `--step connectivity --live` を明示した場合だけ実行します（リダイレクト追従なし・認証情報送信なし）。詳細は [導入・疎通ガイド](docs/ops/stage3d-onboarding.md) を参照してください。

## 実行環境を選ぶ

両環境で同じ公開 API、エラーコード、権限判定、SQL の結果を提供する設計です（[ADR-0001](docs/adr/0001-platform-and-dependencies.md)）。標準経路を変更する場合は ADR-0001 の追補を先に必要とし、今回の実装では標準経路を変更していません。

| 環境 | 位置付けと構成 | 導入資料 |
|---|---|---|
| Cloudflare（標準・推奨） | Workers、Durable Objects、D1、Containers、R2/Basin Catalog、Pipelines、Workflows を使う。 | [Cloudflare 配布手順](deploy/cloudflare/README.md)、[導入・疎通ガイド](docs/ops/stage3d-onboarding.md) |
| ネイティブ（第二ターゲット） | Rust エンジンと Node エッジを単一ホストの Docker Compose で動かし、S3 互換ストレージと Iceberg REST カタログ（Lakekeeper など）を使う。大きな計算や AWS/GCP のデータを直接扱う用途、開発・テスト向け。 | [単一ホスト版の導入と復元](deploy/native/README.md)、[Compose 再現の検証](docs/ops/stage3d-onboarding.md) |

ネイティブの配布用 Compose は `deploy/native/stack.yaml` です。開発用の `compose.yaml`・`up.sh`・`env.sh`・`s3.json`・`setup-lakekeeper.sh` は固定資格情報を含むため配布先で使わず、配布物からも除外します。`node scripts/stage3d-package-guide.mjs native --step compose` で、必須変数・ループバック公開・秘密バインド・固定イメージを Docker を起動せずに確認できます。

## 3D-03 版固定サンプルとローカルシナリオ

- [版固定サンプル](samples/stage3d/README.md): `samples/stage3d/v1/sample.json` と `samples/stage3d/v1/expected.json` を含みます。3ファイル（README と v1 の2 JSON）は両環境の配布物に必須です。
- [3D-03 配布用ローカルシナリオ](docs/ops/stage-3d-scenario.md): シナリオ本体 `scripts/stage3d-scenario.mjs` とオフライン回帰試験 `scripts/stage3d-scenario.test.mjs` も両環境の配布物に必須で含まれます。
- **開発用固定資格情報は配布しません。** `deploy/native/env.sh` 等は配布物から除外したままです。`scripts/stage3c-live.sh` は `deploy/native/env.sh` を必須とする開発用ハーネスなので、3D-03 の開発用ローカル統合試験は元ソースツリーから実行します。配布先では `stage3c-live.sh` や固定資格情報を前提にせず、上記サンプルとシナリオ手順を利用者自身の環境で利用します（詳細は [配布物と検証](docs/ops/stage3d-package.md)）。

## 版固定のローカル配布物

配布物はリポジトリ外へ生成し、ローカルで自己検証します。正式なリリース・署名・公開は未実施です。

```bash
out="$(mktemp -d /tmp/shirokumalh-stage3d.XXXXXX)"
node scripts/stage3d-package.mjs build --env all --out "$out"
node scripts/stage3d-package.mjs verify --dir "$out"
```

- Cloudflare 用とネイティブ用の版固定アーカイブ、マニフェスト、`SHA256SUMS` を生成します。`--out` がリポジトリ内なら拒否します。
- 版は Git コミットと、含めた全ファイルのパス・モード・SHA-256 から固定します。マニフェストにはロックファイル、Compose の固定イメージ、Apache-2.0、`local-only-not-released`、全ファイルのハッシュを記録します。
- 許可リストは Git 追跡ファイルだけでなく作業ツリーを走査するため、**git 未追跡の実装も含めます**。`.env*`、`.dev.vars*`、鍵・秘密 JSON、`deploy/cloudflare` の実設定 JSON、開発用 Compose の固定資格情報、画面写真・ローカル証跡などの作業成果物、`target/`・`node_modules/`・`dist/`・`wasm/` などの生成物は含めません。`docs/measurements/` は原則除外し、主要ガイドからリンクされる14個の `.md` だけを個別許可します。`docs/measurements/stage-3d-exit.md` はソース版で参照し、配布物には同梱しません。`samples/stage3d/` は指定の3ファイルだけを個別許可します。
- `verify` は許可リスト外パス、マニフェスト/アーカイブ改ざん、欠落、Apache License と README の表示、未リリース表記、固定ロック/イメージ、必須ファイル、`SHA256SUMS` を検査します。Deploy テンプレートの `wrangler.jsonc` が静的 Workers Assets 専用（`assets.directory=./public`、秘密・バインディング・本体設定なし）であること、`public/index.html` が秘密入力・外部スクリプト・外部 CSS・埋め込みオブジェクトを持たず、実 origin のソース内手順へのリンクだけを持つことも検査します。配布時に解決できない相対 Markdown リンクは非リンク化し、**配布後のパッケージ内 Markdown リンクがすべて解決すること**も検証します。仕様と失敗時の例は [配布物と検証](docs/ops/stage3d-package.md) を参照してください。

## 導入・更新・復旧・撤去

導入手順の正本は環境別 README、横断的な手順は 3D の運用文書です。実アカウントや本番に近い環境で作業する前に、費用のガード（[cloudflare-cost-guard.md](docs/ops/cloudflare-cost-guard.md)）と各手順を確認してください。

| 環境 | 導入 | 更新 | 復旧 | 書込み再開後の照合 | 撤去 |
|---|---|---|---|---|---|
| ネイティブ | [単一ホスト版の導入と復元](deploy/native/README.md) | [バックアップと更新](deploy/native/README.md#バックアップと更新)、[横断手順](docs/ops/stage3d-update-restore.md#update) | [空の環境へ復元](deploy/native/README.md#空の環境へ復元)、[横断手順](docs/ops/stage3d-update-restore.md#restore) | [書込み再開後照合](docs/ops/stage3d-update-restore.md#resume-reconcile) | [安全な撤去](docs/ops/stage3d-update-restore.md#teardown) |
| Cloudflare | [Cloudflare 配布手順](deploy/cloudflare/README.md)、[導入ガイド](docs/ops/stage3d-onboarding.md) | [更新・障害復旧の確認項目](deploy/cloudflare/README.md#更新障害復旧の確認項目)、[横断手順](docs/ops/stage3d-update-restore.md#update) | [元環境を保持する復元手順](docs/ops/cloudflare-restore.md)、[横断手順](docs/ops/stage3d-update-restore.md#restore) | [書込み再開後照合](docs/ops/stage3d-update-restore.md#resume-reconcile) | [安全な撤去](docs/ops/stage3d-update-restore.md#teardown) |

更新・復旧・撤去の要点:

- **更新**: 版固定配布物を検証し、書き込みを止め、実行中・Container・未決着操作を確認してからバックアップを取る。Cloudflare は D1 移行 → Warehouse（MaintenanceDO v2・管理用イメージ）→ Edge の順、ネイティブは固定タグのイメージで配布用 `stack.yaml` を更新する。未知の版・不一致では起動・公開を止め、旧版で新形式ファイルを開かない。
- **復旧**: 元環境を保持し、空の復元先へ新しい ID・名前で戻す。認証秘密を更新し旧セッションを失効させ、入口を閉じたまま権限・表・行・履歴・監査・操作 ID を照合する。失敗しても元環境を削除しない。
- **書込み再開後**: 再開した環境を正本とし、**旧環境へ単純に戻さない**。両環境の操作 ID・監査イベント・Iceberg スナップショット/メタデータ・行数/チェックサムを照合し、`SHOW OPERATIONS` と `ALTER OPERATION '<ID>' RECONCILE` を含めて未決着を解消する。不明な間は削除・GC・公開・旧環境の撤去を保留する。
- **撤去**: 書き込み・定期実行・Container を停止し、監査配送を終え、証跡・鍵・バックアップを保全してから、専用の Worker/D1/R2/Basin/Pipelines/Workflows/秘密や、専用の Compose プロジェクト資源だけを順に削除する。共有カタログ・共有バケット・他環境には触れない。手順は [更新・復旧・書込み再開後照合・撤去](docs/ops/stage3d-update-restore.md) とガイド付きチェックリスト（`node scripts/stage3d-package-guide.mjs lifecycle --env cloudflare --phase teardown` など）を参照。

## 互換仕様

Snowflake 互換の範囲と差異の正本は[Snowflake 互換仕様](docs/spec/snowflake-compat.md)です。完全互換を目指さず、機能ごとの対応と差異は同仕様を確認してください。実装状況は互換仕様と各段階の出口判定を照合してください。

## 準備済み環境での CLI 読み取り確認

リポジトリのルートで、CLI のビルドとログインが済み、接続先を `SHIROKUMALH_URL` に設定した環境での最小確認例です。保存したログインを使う場合は `SHIROKUMA_PAT` を未設定にしてください（設定されていると PAT が優先されます）。読み取り専用のメタデータ照会で、書き込みは行いません。

```sh
node apps/cli/dist/cli.mjs --format json -e 'SHOW ROLES'
```

1文の結果が、`columns` と `rows` を含む JSON オブジェクトで出力されることを確認します。取得できた場合は `query_id` と `operation_id` も含みます。接続先は `--url`、`SHIROKUMALH_URL`、既定値の順に決まります。公開環境では HTTPS のオリジンを指定し、HTTP は localhost とループバックアドレスだけで使えます。ビルド、ログイン、権限、エラー時の扱いは [CLI の説明](apps/cli/README.md)を参照してください。

## 3C クライアントの対応表と制限

2026-12-26 時点のローカル検証結果です。本番 Cloudflare の HTTPS 実接続と SF10 性能測定は今回の受入範囲外で、別途合意します。詳細と測定条件は[3C 出口判定](docs/measurements/stage-3c-exit.md)を参照してください。

| クライアント / ツール | 接続経路 | 確認済みの範囲 | 主な制限 |
|---|---|---|---|
| Python DB-API / PyArrow（[clients/python](clients/python/README.md)） | 共通 HTTPS SQL API（ローカルはループバック HTTP） | 両環境のローカルで NULL、高精度数値、日時・タイムゾーン、VARIANT、長い結果、キャンセル、監査、デバイスログイン、PAT、ページングを照合。 | 本番 Cloudflare の HTTPS 実接続は未検証。トランザクションは文ごとの自動コミットで、`commit`/`rollback` は何もしない。 |
| ADBC HTTPS ドライバ（[clients/adbc](clients/adbc/README.md)） | 共通 HTTPS SQL API | 標準 `adbc-driver-manager` 1.13.0 からロード。Rust 11件、HTTP fixture 22件、macOS arm64 配布物の SHA-256 を確認。 | 単文の自動コミットのみ。パラメータバインド、書き込み系 `execute_update`、Substrait、パーティション実行、`read_partition`、`execute_schema` は未実装。Linux 配布物は未検証。署名・公証・公開配布は未実施。 |
| ネイティブ Flight SQL サイドカー（[native/flight](native/flight/README.md)） | ネイティブ版限定。ローカル `127.0.0.1` の gRPC を標準 ADBC Flight SQL 1.13.0 から利用 | Go の試験・vet と標準ドライバー試験9件に合格。ローカルのループバック接続のみ。 | Cloudflare 版では利用不可。GetObjects の `xdbc_type_name` は未設定のため、型名だけに依存するツールは `SHOW COLUMNS` 等での確認が必要。 |
| SQLAlchemy / Superset / JupySQL（[clients/bi](clients/bi/README.md)） | 共通 SQL API（SQLAlchemy 1.4.54 dialect 経由） | 両環境のローカルで SQLAlchemy 1.4.54、JupySQL 0.11.1、Apache Superset 6.1.0 を確認。表の選択、集計表示、更新後の再取得を照合。 | 読み取り専用 PAT と Superset の `allow_dml=false` を推奨。トランザクションは文ごとの自動コミット。time grain 式は未定義で、検証はカテゴリ集計が中心。 |
| CLI（[apps/cli](apps/cli/README.md)） | 共通 SQL API（デバイスログイン / PAT） | 両環境のローカルで通常ログインと PAT を区別し、非対話実行、エラー、並行実行、Python との結果一致を確認。 | Node.js 22.13 以降が必要。通常の対話セッションは同じ保存先で同時に1つだけ起動できる。PAT は読み取り専用で並行実行できるが、通常の `login` トークンは PAT の発行・失効に使えない。 |
| MCP（[3C-04 MCP 測定記録](docs/measurements/3c-mcp.md)） | ローカルの単体試験 | 実 Arrow で日時（UTC・LTZ・NTZ、負 epoch、秒未満、DATE）、高精度数値（64ビット整数・Decimal）、NULL、複数バッチを Web 表示と照合。既存の行・列・UTF-8 バイト上限、切り詰め、精度・NULL・重複列の回帰も確認（最大6ファイル71試験と型検査）。 | 実サーバー・OAuth・MCP SDK を通す契約試験、本番、外部サービス、ADBC・BI との比較は未実施。 |
