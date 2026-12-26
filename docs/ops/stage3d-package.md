# 3D-02 版固定のローカル配布物と検証

| 項目 | 内容 |
|---|---|
| 対象 | 段階3D-02（初回導入と配布物）のローカル実装。3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照（配布物に同梱しない）。3D-03 の利用者シナリオは [stage-3d-scenario.md](stage-3d-scenario.md) |
| 状態 | ローカル実装と回帰試験。**本番リリース・一般公開は未公開**。今回のローカル検証では実配備・実アカウント操作を行っていない |
| 基準経路 | [ADR-0001](../adr/0001-platform-and-dependencies.md) の標準経路を維持する。Cloudflare を標準、ネイティブを第二ターゲットとし、`deploy/cloudflare/config.mjs`・Wrangler・`deploy/native/stack.yaml` の既存構成を変更しない |
| 前提 | 実装担当はリポジトリ外へ生成物を出し、Git は読み取り専用で扱う。外部通信・実サービス操作・公開・依存追加は行わない |

## 生成と検証

リポジトリのルートで、生成物を**リポジトリ外**のディレクトリへ出す。標準は両環境（`all`）で、Cloudflare 用とネイティブ用の版固定アーカイブをそれぞれ作る。`--out` がリポジトリ内なら拒否する。

```bash
out="$(mktemp -d /tmp/shirokumalh-stage3d.XXXXXX)"
node scripts/stage3d-package.mjs build --env all --out "$out"
node scripts/stage3d-package.mjs verify --dir "$out"
```

個別環境だけ作る場合は `--env cloudflare` または `--env native` を指定する。`build` は生成直後に自ら検証し、失敗したアーカイブとマニフェストを残さない。`verify` は終了コード0で合格、1で不一致・欠落・許可リスト外を報告する。

生成物:

- `shirokumalh-<env>-0.0.0-stage3d.<commit12>.<tree12>.tar.gz`
- `shirokumalh-<env>-0.0.0-stage3d.<commit12>.<tree12>.manifest.json`
- `SHA256SUMS`（同じ出力先の複数環境の生成物をまとめて記録）

版は Git のコミット（12桁）と、含めた全ファイルのパス・モード・SHA-256 から作るツリーダイジェスト（12桁）で固定する。未追跡の実装変更もツリーダイジェストに含まれるため、作業ツリーが変われば版も必ず変わる。Git がない展開先では `nogit` を使う。マニフェストにはコミット、ダーティ有無、ロックファイル（`pnpm-lock.yaml`、`Cargo.lock`、`clients/adbc/Cargo.lock`、`native/flight/go.sum`）のハッシュ、`deploy/native/stack.yaml` の固定イメージ参照、ファイル一覧と各ハッシュ、配布時リンク非リンク化の対象、Apache-2.0、`local-only-not-released` を記録する。マニフェスト自体は時刻やホスト名を含めないため、同じ作業ツリーからは同じ tar.gz・マニフェストが得られる。

## 許可リスト

配布物は Git 追跡ファイルの一覧ではなく、作業ツリーを許可リストで走査する。これにより **git に未追加の実装ファイルも含まれる**（例: 現在未追跡の `clients/` や `native/flight/` のソース）。一方で、許可リスト外のパスは内容を読む前に拒否する。シンボリックリンクは追跡しない。

| 対象 | 含める | 含めない |
|---|---|---|
| ルート | `README.md`、`LICENSE`、`package.json`、ロックファイル、Cargo/Rust 設定、`tsconfig.base.json` | `.env*`、秘密ファイル、ローカル設定、生成物 |
| `apps/` | `src/`・`test/`・`migrations/`・`scripts/`・`container/` のソースと設定、Dockerfile、`wrangler.jsonc` | `node_modules/`、`dist/`、`wasm/`、`.wrangler/`、`wrangler.release.json`・`wrangler.check.json`、`.dev.vars*`、実行バイナリ |
| `crates/` | Rust ソース・Cargo 定義・テスト・SQL | `target/`、バイナリ、生成物 |
| `clients/`、`native/` | クライアントと Flight SQL のソース・ロック・README・テスト | `target/`、`dist/`、ビルド済みバイナリ、仮想環境、キャッシュ |
| `deploy/cloudflare/` | 既存の設定生成・検査・復元・ガイド文書、`example.json`・`audit.json`、Deploy ボタン画像、`template/README.md`、独立配備可能な静的ガイドの `template/wrangler.jsonc`・`template/public/index.html` | 実アカウントの `site.json`/`warehouse.json`/`edge.json`、秘密 JSON、`.env*` |
| `deploy/native/` | `stack.yaml`、`stack.mjs`、`snapshot.mjs`、`reset.mjs`、`build.sh`、Dockerfile、配布用シェル、README | 開発用固定資格情報の `compose.yaml`、`up.sh`、`env.sh`、`s3.json`、`setup-lakekeeper.sh` |
| `docs/` | `docs/adr/`、`docs/plans/`、`docs/spec/`、`docs/ops/` の Markdown。`docs/measurements/` は主要ガイドからリンクされる14個の `.md` だけを個別許可 | 上記以外の `docs/measurements/`（画像・ローカル証跡・未リンク文書）、`docs/ui/mockups/` |
| `samples/` | `samples/stage3d/README.md`、`samples/stage3d/v1/sample.json`、`samples/stage3d/v1/expected.json` の3ファイルだけを個別許可・必須化 | それ以外の `samples/` |
| `scripts/`、`tests/`、`tools/` | 実装・検証スクリプトとテストのソース。`scripts/stage3d-scenario.mjs` と `scripts/stage3d-scenario.test.mjs` は両環境必須 | JSON の作業出力、ログ、画像、アーカイブ、秘密 |
| 共通拒否 | — | `.env*`、`.dev.vars*`、`*.pem`/`*.key`、鍵・秘密 JSON、`*.gcm`、SQLite/DB、ログ、画像、スクリーンショット、tar/zip/gz、`*.wasm`、`*.map`、`target/`、`node_modules/`、`dist/`、`build/`、`.DS_Store` |

両環境に共通して必須とするファイルには、上記のサンプル3ファイル、`docs/ops/stage-3d-scenario.md`、`scripts/stage3d-scenario.mjs`、`scripts/stage3d-scenario.test.mjs`、主要ガイドがリンクする14個の計測 Markdown を含む。Cloudflare 用には `deploy/cloudflare/template/README.md`、`deploy/cloudflare/template/wrangler.jsonc`、`deploy/cloudflare/template/public/index.html` も必須。個別許可した計測 Markdown は文書リンク用の本文だけで、画像・証跡ディレクトリ・スクリーンショットは含めない。`docs/measurements/stage-3d-exit.md` はソース版で参照し、配布物には同梱しない。

### Deploy テンプレート（静的 Workers Assets）の検証

`deploy/cloudflare/template/` は独立してデプロイできる**導入ガイド専用の静的 Workers Assets テンプレート**で、`wrangler.jsonc` と `public/index.html` からなる。Deploy ボタンが配備するのは**導入ガイドの HTML だけ**で、ShirokumaLH 本体（Worker/DO/D1/R2/Basin Catalog/Pipelines/ステージ/OIDC 構成）は配備しない。ガイドには設定確認・OIDC・Basin Catalog・Pipelines・名前付きステージ・本体のデプロイ順・疎通・撤去の順序と、ソース内手順へのリンク、費用・利用枠の注意、ローカルで同じ HTML を開ける旨、本体未配備を明記する。

`verify` とガイド付き CLI は、`wrangler.jsonc` が `assets.directory = "./public"` の静的 Assets のみで、`main`・`vars`・秘密・バインディング・外部サービス設定を持たないこと、`public/index.html` が秘密入力（form/input）・スクリプト・外部 CSS/フォント・画像・埋め込みオブジェクトを持たず、`href` が実 origin のソース内パスだけであることを検査する。ローカル検証では実デプロイ・wrangler による配備・dry-run を行わない。

### 配布時リンク非リンク化とリンク検証

パッケージ内で解決できない相対 Markdown リンク（リポジトリ外を指す誤った相対パスや、許可していない文書へのリンクなど）は、ビルド時に `ラベル（\`元のリンク先\`）` へ変換して非リンク化する。対象はマニフェストの `packaging.linkNeutralization` に記録する。これにより、配布物から除外した作業成果物やリポジトリ外パスへリンクしたままにしない。ソースツリー側の文書は変更しない。

`verify` はアーカイブ内の全 Markdown ファイルについて、相対リンクがアーカイブ内の許可済みファイルへ解決することを検査する（外部 URL・同一文書内アンカーは対象外）。主要ガイド（root README、`deploy/cloudflare/README.md`、`deploy/native/README.md`、`samples/stage3d/README.md`、`docs/ops/stage3d*.md`、`docs/ops/stage-3d-scenario.md`、`deploy/cloudflare/template/README.md`）もこの検査に含まれ、解決しないリンクがあれば `verify` は終了コード1で失敗する。

検証はアーカイブ内の全パスが許可リストに一致すること、マニフェストとのパス・サイズ・モード・SHA-256 の一致、余分なファイルやパス移動がないこと、シンボリックリンクでないこと、必須ファイル（両環境共通・Cloudflare 用・ネイティブ用）があることを確認する。さらに次を必須検査する。

- `LICENSE` が Apache License 本文で、マニフェストの `license` が `Apache-2.0`、README に `Apache-2.0` の表示と未リリース/未公開の記載がある。
- `package.json` のライセンスと `packageManager` の固定版、ロックファイルハッシュ、Compose 固定イメージ参照がマニフェストと一致する。
- 配布状況が `local-only-not-released` で、ADR-0001 標準経路のメタデータ（Cloudflare 標準・ネイティブ第二・経路変更なし）と一致する。
- `SHA256SUMS` がアーカイブとマニフェストの両方を覆い、内容と一致する（`verify --dir`）。
- 配布後の全 Markdown 相対リンクがアーカイブ内で解決し、リンク非リンク化のメタデータも整合する。

失敗例は回帰試験 `scripts/stage3d-package.test.mjs` で扱う（改ざんアーカイブ、マニフェスト差し替え、許可リスト外パス、欠落ファイル、リポジトリ内出力、リンク非リンク化、パッケージ内リンク検証、シンボリックリンク経由の CLI 起動）。

## 環境別の内容確認

- **Cloudflare**: `deploy/cloudflare/README.md`、`template/README.md`、`config.mjs`、`example.json`、21列の `audit.json`、`check.sh`、`deploy-button.svg`、`deploy/clear-auth.sql`、両 Wrangler 設定を含む。実アカウント向けの検証・導入・疎通・撤去は [stage3d-onboarding.md](stage3d-onboarding.md) と既存の [Cloudflare 配布手順](../../deploy/cloudflare/README.md) を使う。
- **ネイティブ**: `deploy/native/stack.yaml`（配布用 Compose）、`stack.mjs`、`snapshot.mjs`、`reset.mjs`、`build.sh`、Dockerfile、初期化シェル、README を含む。開発用固定資格情報のファイルは含めない。Compose の必須変数・ループバック公開・秘密バインド・固定イメージは `scripts/stage3d-package-guide.mjs native` がローカル dry-run で確認する。

## 開発用ローカル試験と配布先のサンプル利用

- **開発用固定資格情報は引き続き配布しない**。`deploy/native/compose.yaml`・`up.sh`・`env.sh`・`s3.json`・`setup-lakekeeper.sh` は配布物から除外する。`deploy/native/env.sh` を追加して `scripts/stage3c-live.sh` を配布先で動かすことはしない。
- `scripts/stage3c-live.sh` は `deploy/native/env.sh` を必須とする開発用ローカル統合ハーネスなので、**3D-03 の開発用ローカル試験は元ソースツリーから実行する**（元ソースツリーで `bash scripts/stage3c-live.sh --prebuilt` 等を実行する）。配布物内では `stage3c-live.sh` の実行を前提にしない。
- **配布先ではサンプルを利用する**。利用者は [samples/stage3d/README.md](../../samples/stage3d/README.md) の版固定サンプルと期待値、[stage-3d-scenario.md](stage-3d-scenario.md) の手順を、自分の導入環境で参照する。シナリオ本体 `scripts/stage3d-scenario.mjs` とオフライン回帰試験 `scripts/stage3d-scenario.test.mjs` は両環境の配布物に必須で含めるが、開発用固定資格情報や `stage3c-live.sh` は前提にしない。

## 制約と範囲

- この配布物はローカル生成・検証用。正式な本番リリース・一般公開は未公開で、署名・レジストリ公開・GitHub Release は行っていない。生成物をリポジトリにコミットしない。
- リポジトリ origin（`https://github.com/TommyKammy/ShirokumaLH`）の公開状態は未確認。Deploy ボタンは実構成の [deploy/cloudflare/template/](../../deploy/cloudflare/template/README.md) にある独立した静的ガイドテンプレートを指し、配備するのは導入ガイド HTML だけ。非公開の間はボタンやガイド内リンクを利用できず、今回のローカル検証では実デプロイ・実配備を行っていない。
- 実 Cloudflare アカウント、実 IdP、実 Basin/Pipelines、実 Docker、実課金・撤去の操作はこのローカル実装の検証範囲外。ブラウザ実機、統合起動、本番外の実環境試験も本書のローカル範囲外。
- 3D ローカル判定はソース版の `docs/measurements/stage-3d-exit.md` を参照する（配布物に同梱しない）。3D-03 の利用者シナリオ手順は [stage-3d-scenario.md](stage-3d-scenario.md) と [samples/stage3d/README.md](../../samples/stage3d/README.md)。この文書では手順本文を扱わない。
