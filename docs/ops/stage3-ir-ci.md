# 段階3 IR-05 CI 接続と未実行検出

| 項目 | 内容 |
|---|---|
| 対象 | [段階3 追加是正 IR-05](../plans/stage-3.md#段階3-追加是正工程2026-12-27-jst) と[独立レビュー](../measurements/stage-3-independent-review.md) 5 |
| 変更範囲 | [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)、`scripts/ci-stage3*`（新規）、本書のみ |
| 方針 | 既存ジョブを変更・弱体化せず、単体試験と隔離スタック統合試験を別ジョブにする。必須試験の skip・未実行・件数不足は失敗にする |

## CI ジョブ

既存の `rust`・`wasm`・`typescript`・`contracts-*`・`contracts`・`musl`・`container` はそのまま残す。追加したジョブは次の4つで、すべて `push`（main）と `pull_request` で実行される。

| ジョブ | 種別 | 実行内容 | 必須件数（最低） |
|---|---|---|---:|
| `stage3-unit` | 単体 | CI 定義の回帰、`scripts/stage3*.test.mjs` のうち隔離スタック不要な10ファイル（新規 `scripts/stage3b-restore*.test.mjs` を含む）、`scripts/stage3b-physical.test.py`、`scripts/stage3c-matrix-probe.test.py`、`clients/python/tests` | Node 99、Python 3B 5、Python 3C 17、Python クライアント 68 |
| `stage3-isolated` | 隔離スタック統合 | 専用 Compose プロジェクト（PostgreSQL・Lakekeeper v0.15.1・SeaweedFS 4.55）を起動し、`scripts/stage3b-catalog.test.mjs` を実行して `down -v` で撤去 | 2（各ファイル1件以上） |
| `stage3-adbc` | 単体（独立ドライバー） | 独立 Cargo workspace `clients/adbc` の単体試験とライブラリビルド、実ライブラリをロードする Python fixture 試験 | Rust 11、Python 22 |
| `stage3-flightsql` | 単体（独立サイドカー） | `native/flight` の Go 試験と、実 Go サイドカーを起動する Python Flight SQL 試験 | Go 16、Python 9 |

`stage3-unit` の Node 単体ファイルは `scripts/stage3*.test.mjs` のうち `stage3b-catalog.test.mjs` を除いたもの。新規 `scripts/stage3b-restore*.test.mjs` は単体側で自動的に実行し、1ファイル以上あることを必須にする。隔離スタック統合は `stage3b-catalog.test.mjs` を必須にし、単体の restore 試験は隔離スタックへ出さない。restore 試験ファイルが1つもない場合や catalog 試験がない場合は失敗する。

## 必要環境・ビルド・ポートの突き合わせ

- **単体（`stage3-unit`）**　既存 CI と同じ Node `lts/*`、pnpm `--frozen-lockfile`、Rust/TS の派生ビルドは不要。Python は3.12に `pytest==9.2.0`・`pyarrow==27.0.0`・`fastavro==1.14.0` をバイナリ wheel だけで導入する。3B 物理検証の DuckDB 試験は `docs/measurements/3b-phys.md` の DuckDB v2.0.1 に合わせ、公式リリースの CLI を `$RUNNER_TEMP` に展開して PATH に追加する。`SHIROKUMA_TEST_PYTHON` には setup-python の実行パスを渡す。
- **隔離スタック（`stage3-isolated`）**　`docs/measurements/stage-3b-local/README.md` と `docs/measurements/stage-3d-local/README.md` の手順に合わせ、`pnpm install --frozen-lockfile`、`apps/edge/scripts/build-core.sh`、`cargo build -p shirokuma-server`、`pnpm --dir apps/edge build:node` を先に完了する。Python 3.12 に `pip install --only-binary=:all: uv==0.9.28` で uv を導入し、隔離試験の実行前にランナーと同じ HOME・PATH・既定キャッシュで `uv run --with fastavro==1.14.0 python -B -c 'import fastavro'` を実行して準備し、同じ引数に `--offline` を追加した事前検証を通す。隔離試験本体（`scripts/stage3b-catalog.mjs` の stage）は `UV_OFFLINE=1` と `--offline` のまま実行する。`scripts/ci-stage3-isolated.sh` は同 README と同じ変換で `deploy/native/compose.yaml` から一時 Compose を生成し、Lakekeeper を `127.0.0.1:28181:8181`、SeaweedFS を `127.0.0.1:28333:8333` に固定する。ポートは `scripts/stage3b-catalog.test.mjs` と `scripts/stage3b-restore-verify.mjs` の固定値と一致させ、毎回ランダムなプロジェクト名（`lh3ci-<12桁16進>`）と新規ボリュームを使う。`lakekeeper-setup` の終了コード0と両ホストポートの応答を確認してから試験を実行し、成功・失敗とも `trap` で `down -v --remove-orphans` と一時ディレクトリ削除を行う。CI は新しいランナーなので `--pull never` は使わない。このジョブはローカル Docker Compose の PostgreSQL・Lakekeeper・SeaweedFS（ループバック 28181/28333）と合成データだけを使うローカルサービス依存の統合ジョブであり、既存の開発用スタックや本番・Cloudflare・実 IdP には接続しない。
- **独立 ADBC（`stage3-adbc`）**　`clients/adbc/README.md` と `docs/measurements/3c-04.md` に合わせ、独立 workspace を `cargo test --manifest-path clients/adbc/Cargo.toml --locked` と `cargo build ... --locked` でビルドし、デバッグ共有ライブラリ（Linux は `libadbc_driver_shirokumalh.so`）を `LH_ADBC_LIB` で指定する。Python 環境は `adbc-driver-manager==1.13.0`・`pyarrow==27.0.0`・`pytest==9.2.0`。
- **Flight SQL（`stage3-flightsql`）**　`native/flight/README.md` と `docs/measurements/3c-03.md` に合わせ、Go は `native/flight/go.mod` の版（1.26.0）を `actions/setup-go` で導入し、`go test -count=1 -v ./...` と、テスト自身が `go build` する実サイドカーに対する Python 試験を実行する。Python 環境は `adbc-driver-manager==1.13.0`・`adbc-driver-flightsql==1.13.0`・`pyarrow==27.0.0`・`pytest==9.2.0`。

リポジトリの依存ファイル（`package.json`、Cargo、`pyproject.toml`）や既存スクリプトは変更・追加していない。CI ランナー内のテストツール導入だけを上記に限定した。

## skip・未実行・件数の検出

`scripts/ci-stage3-run.mjs` がすべての新規ジョブの試験を実行し、次を検査する。

- Node 試験は各ファイルを個別に `node --test --test-reporter=tap` で実行し、ファイルごとに `tests > 0`、`fail=0`、`cancelled=0`、`skipped=0`、`todo=0`、`pass=tests` を要求する。単体はファイル数下限（10）と `stage3b-restore*.test.mjs` の必須一致、隔離は `stage3b-catalog.test.mjs` の必須一致を検査する。
- pytest は `passed >= 最低件数`、`failed=0`、`errors=0`、`skipped=0`、`xfailed=0`、`xpassed=0`、`deselected=0`、終了コード0を要求する。
- unittest は `Ran >= 最低件数`、`OK`、`skipped=0`、failures/errors=0、終了コード0を要求する。
- Cargo は `passed >= 最低件数`、`failed=0`、`ignored=0`、終了コード0を要求する。
- Go は `passed >= 最低件数`、`failed=0`、`skipped=0`、パッケージ `ok`、終了コード0を要求する。
- 各実行は `CI-STAGE3-RESULT {...}` の JSON 行を標準出力へ出し、`GITHUB_STEP_SUMMARY` に件数を追記する。`CI_STAGE3_RECORD` を設定した場合は JSON Lines をファイルへ保存する。失敗時も解析できた件数を記録して非0で終了する。

## CI 自体の単体回帰

`scripts/ci-stage3-ci.test.mjs` を `stage3-unit` の先頭で `node --test scripts/ci-stage3*.test.mjs` として実行する。実サービス・Docker・実 CI は起動せず、次を確認する。

- 既存10ジョブと主要コマンド（fmt、ゼロ依存、clippy、workspace test、wasm、型検査、契約、musl サイズ、配布検証）が残っていること。
- 4つの新規ジョブに、必要なアクション・ビルド・Python/Go/Rust 環境・ポート・件数指定・実行コマンドがあること。隔離スタックでは Python 3.12・`uv==0.9.28` の導入、既定キャッシュでの fastavro 準備、`--offline` 事前検証が、隔離試験本体より先に並ぶこと。
- 隔離スタックスクリプトのポート（28181/28333）、Compose 変換、ランダムプロジェクト、`down -v` 撤去、準備待ちが既存手順と一致すること。
- `stage3b-restore*.test.mjs` が単体分類へ自動的に含まれ、restore 試験欠落・catalog 欠落・単体件数不足を失敗にすること。
- TAP・pytest・unittest・Cargo・Go の集計が、skip/fail/ignored/未実行/最低件数不足を失敗として検出し、件数を返すこと。
- runner を一時フィクスチャに対して実行し、合格時の件数記録 JSON と、skip・restore 欠落・catalog 欠落・コマンド最低件数不足で終了コード1になること。

## ローカル検証（実装時）

実 CI（GitHub Actions）と隔離スタックの起動は行っていない。ローカルでは次を実行し、すべて終了コード0だった（Python は既存のオフライン uv キャッシュの pyarrow 27.0.0 等を使用）。

| 実行 | 結果 |
|---|---|
| `node --test scripts/ci-stage3-ci.test.mjs` | 9件合格、skip 0 |
| `node scripts/ci-stage3-run.mjs node unit --min-tests 99` | 10ファイル99件合格（新規 `stage3b-restore-verify.test.mjs` 8件を含む）、skip 0 |
| `node scripts/ci-stage3-run.mjs unittest stage3b-physical --min 5 -- ...` | 5件合格 |
| `node scripts/ci-stage3-run.mjs unittest stage3c-matrix-probe --min 17 -- ...` | 17件合格 |
| `node scripts/ci-stage3-run.mjs pytest python-client --min 68 -- ...` | 68件合格、skip 0 |
| `node scripts/ci-stage3-run.mjs cargo adbc-rust --min 11 -- cargo test --manifest-path clients/adbc/Cargo.toml --locked --offline` | 11件合格、ignored 0 |
| `node scripts/ci-stage3-run.mjs pytest adbc-python --min 22 -- ...` | 22件合格、skip 0 |
| `node scripts/ci-stage3-run.mjs go flightsql-go --min 16 --cwd native/flight -- go test -count=1 -v ./...` | 16件合格 |
| `node scripts/ci-stage3-run.mjs pytest flightsql-python --min 9 --cwd native/flight/tests -- ...` | 9件合格、skip 0 |
| `bash -n scripts/ci-stage3-isolated.sh`、`node --check`（新規スクリプト） | 構文合格 |
| workflow YAML のロード（Ruby YAML） | 4ジョブ追加を含め構文合格 |

## 除外と未実施

- ローカルでは実 CI（GitHub Actions）を起動していない。workflow の構文・ジョブ定義とスクリプトはローカルの単体回帰で検査する。外部サービス・本番接続を必要とするジョブは追加していない（`stage3-isolated` はローカル Docker Compose の隔離サービスのみ使用）。CI のどのジョブも本番・Cloudflare・SF10・実 IdP へ接続しない。
- IR-05 の CI は、単体（`stage3-unit`・`stage3-adbc`・`stage3-flightsql`、隔離スタック不要）と隔離スタック統合（`stage3-isolated`、ローカル Compose の Lakekeeper/SeaweedFS/PostgreSQL を使用）に分かれた構成を保つ。次のものは IR-05 の CI 必須試験に含めない。
  - ブラウザー（Chrome/Playwright）実画面、実 Superset/JupySQL の BI E2E、`stage3b-restore-verify.mjs` の全経路実行。
  - `scripts/stage3d-scenario.mjs` を `SHIROKUMA_3C_HOOK` として `scripts/stage3c-live.sh` に渡す 3D 配布ローカルシナリオ（両エッジ実結合・BI フック）。
  - `scripts/stage3d-upgrade.sh`（`--previous <dir>` で前版成果物を指定し、前版エンジン／エッジでの書き込み・停止後に現版エンジン／エッジへ切り替えて再開・コールドバックアップ復元・差分再適用を確認する前版／現版エンジン切替の更新試験。Docker イメージの更新ではない）。
  - `deploy/native/test.sh` の Native Compose イメージ更新（`LH_IMAGE`／`LH_PREVIOUS_IMAGE` で前版・現版コンテナイメージを切り替える新規起動・再起動・暗号化バックアップ・別環境復元）。
- 除外した項目は前版成果物・ブラウザー・実時間待機を必要とするため、既存のローカル手順と 3D 受入証跡を維持する。
- 新規 `scripts/stage3b-restore*.test.mjs` は並行是正（IR-01）の追加をパターンで必須化している。ファイルが未追加の状態や削除時は `stage3-unit` が「required unit test pattern did not match」で失敗し、未実行を合格にしない。
