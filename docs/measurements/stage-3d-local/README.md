# 3D ローカル試験の追試手順

[判定](../stage-3d-exit.md) ｜ [受入済みの画面案](../stage-3d-start.md) ｜ [計画](../../plans/stage-3.md#3d初回導入配布と一般公開)

2026-12-26 UTC。基点 dd713b67f03c3b99fb9aafe02e8bcfc4f70d192c と着手時の未コミット作業を前版として保全し、同じ基点に 3D 変更を加えた。前版は 3C ローカル受入後のスナップショットであり、公開タグではない。macOS 27.2.1 arm64、Colima 4 CPU・約 8 GiB、Node 26.13.0、pnpm 12.23.0、Rust 1.97.1、DataFusion 54.2.0、iceberg-rust 0.11.0。開発環境の Wrangler は 4.177.0、配布物内のロックは 4.168.0。合成データ専用。時刻は JSON で UTC、Chrome 画面で日本時間、グラフの日付で UTC。性能・本番費用は判定しない。

## 版と試験環境

- ソースの実行手順は [シナリオ](../../ops/stage-3d-scenario.md)、[更新](../../ops/stage3d-upgrade.md)、[配布検証](../../ops/stage3d-package.md) を参照する。開発用の固定設定は配布物に追加しない。
- 3B、3C/3D、Chrome の各試験には開発用 Compose の依存サービスを別プロジェクト・別ボリュームで起動。Lakekeeper と SeaweedFS は順にローカルの 28181/28333、38181/38333、48181/48333 を使用。実時間試験は既存の開発用依存サービスで専用の試験データを使用した。配布用の Compose 試験はさらに別の一時環境を使用する。
- 開発用フックには 3C の BI 環境の Python を指定する。Superset と SQLAlchemy による実接続と再取得を使い、Superset ブラウザー操作は省いた。Workbench と OAuth のブラウザー確認は下記で別途行う。

```bash
cargo fmt --all -- --check
cargo test --offline --locked -p shirokuma-contracts -p shirokuma-core -p shirokuma-sql
cargo test --offline --locked -p shirokuma-adapters-cloudflare --test ingest
(source deploy/native/env.sh && cargo test --locked -p shirokuma-engine --test recovery_resend recovery_after_real_lakekeeper_expiry -- --ignored --exact --nocapture)
bash apps/edge/scripts/build-core.sh
cargo build --locked -p shirokuma-server
bash apps/warehouse/scripts/build-engine.sh
pnpm --dir apps/edge build:node
pnpm --dir apps/cli build
for app in cli web edge; do pnpm --dir apps/$app typecheck && pnpm --dir apps/$app test || exit 1; done
node --test scripts/stage3d*.test.mjs scripts/stage3c-live.test.mjs
SHIROKUMA_3C_ISOLATED=1 SHIROKUMA_3C_HOOK=scripts/stage3d-scenario.mjs LH_3D_BI_PYTHON="$BI_PYTHON" bash scripts/stage3c-live.sh --prebuilt
node scripts/stage3b-restore-verify.mjs
bash scripts/stage3d-upgrade.sh --previous "$PREVIOUS" --prebuilt
```

実時間試験は 3D の画面・SQL 作業に並行して開始した。試験対象の engine と recovery_resend は 3D 変更なし。送信済み・応答喪失のケースは再送せず 1 行、未送信のケースは期限後も送信せず競合として処理する。更新試験のコールドコピー・論理復元と 3B の実プロセス移送は別の試験。

## Chrome 実画面の再確認

Playwright でローカル Google Chrome を操作。管理者と利用者は架空。認証用の IdP はローカルの試験用実装。人による受入の所要時間・詰まった手順・最終判断は未記入。

1. **同意**　アプリ名 Shirokuma Review、接続先は各エッジの `/mcp`。登録応答の公開クライアント ID と表示、要求範囲とトークンの許可範囲、接続後の whoami を照合。各構成でログイン中止、拒否、同意中止、許可を実施。最初の3件は state 一致・access_denied・コードなし、許可時のみコード発行・openid と sql:read・read のみ。Native の [メール](mail-allow.png)・[OIDC](oidc-allow.png)・[8件](native-consent.jsonl)、Workers の [メール](workers-mail.png)・[OIDC](workers-oidc.png)・[8件](workers-consent.jsonl)。
2. **複製**　Native で TEST_A.S に COUNTS への INSERT Task と、ステージの CSV を PIPE_T に COPY する自動 Pipe を作成。TEST_A.FORK はスキーマ複製、TEST_B.S はデータベース複製。試験では1分を15秒に短縮。起動後に各ステージへ別の合成 CSV を追加した。ADMIN と別に OIDC の REVIEWER に ACCOUNTADMIN を付与。登録待ちからの最初の予行で一度セッション取得に失敗。再ログインで回復し、依存環境を再作成した最終試験では登録待ち 202 → 承認 → 201 が初回で成功した。
3. **権限と費用**　停止状態で作った META_D を選択して [概要](overview.png)・[接続と復旧](connect.png)を閲覧し、セカンダリ NONE で [PUBLIC](public.png) に切り替えた。管理者で6件、PUBLIC に複製情報・操作ボタンなし。別倉庫から WAREHOUSE_EVENTS_HISTORY を META_D と START で絞った件数は 0 → 0。別途、両環境の SQL でも非許可ロールに対象なし、複製元との対応・停止・再開・再停止と起動差 0 を照合した。
4. **操作**　INSERT_CONTRACT に切り替えて一覧から複製先を個別に選択。再開と確認、更新、[Pipe](PIPE.png)・[Task](TASK.png) の最終成功、[再停止](stopped.png)の順で確認。[SHOW の抜粋](operations.jsonl) は時刻を epoch マイクロ秒で記録。Task は実行履歴の 23:56:39 JST と一致。Pipe は 23:56:16 に成功し、次の確認目安は 23:56:32。ファイルが増えなければ前回の目安が残る。停止後は両方とも予定 NULL、成功履歴保持。日別件数はそれぞれ2から3に増加。
5. **比較と幅**　[グラフ](trend.png)上の14点を確認し、最終点のホバー、左矢印、Esc を操作。[記録](chart.jsonl) のとおり当日39件・比較日0件から前日0件へ移動し、吹き出しを閉じた。[1280px](w1280.png)・[390px](w390.png) ともページ全体の横あふれなし。表内は横スクロール。28日間の連続運転はしていない。
6. **追跡**　REVIEWER で存在しない列を指定し、[CLI](trace-CLI.png) と [MCP](trace-MCP.png) から得た [ID](trace.jsonl) を入力。本人の SQL、起点、SYNTAX_ERROR が一致。[別ユーザー](trace-other.png) は記録なし。固定950ms待機で結果未確認の回があり、ID 表示を待つ再試験で3件とも確認した。

### 競合の記録

GC 周期を8秒に短縮した環境で、12月26日23:55:03 JST の Pipe 再開が CATALOG_VERSION_CHANGED で拒否された。状態は停止・予定なしのまま。履歴を確認し、新たな操作として再開した 23:55:29 は成功。別途、Task 再開後の試験側の SHOW が HTTP 409（GC publication fence active）となった。状態を確認して停止後にやり直した。最終試験は補助の読み取りだけ競合時に再照会し、Pipe と Task の再開・停止の4操作はすべて HTTP 200。書き込みの自動再送は行わなかった。

### 配布版との照合

[配布物ハッシュ](archives.sha256) は独立した出力先に2回生成して比較。展開した両版の apps と、作業ツリーの crates・Web/Edge ソースを比較し、ロック固定のオフラインインストールとビルドを実行した。Rust の成果物は同一ソースから作業ツリーでビルドしたものを使用。[更新40件](upgrade.txt) と [復元167件](restore.txt) は開発環境と固定版で同じチェック名・結果。[シナリオ](scenario.txt) の固定版試験だけ、展開先の別コピーから開発用 env.sh を参照した。配布物自体には含めていない。

## 展開先の起動と回帰

各アーカイブは768ファイル。作業ツリーの配布スクリプトでビルド・検証し、出力ディレクトリで `shasum -a 256 -c SHA256SUMS` を実行する。署名や外部への配布はしていない。展開後は各ルートで以下を実行した。Rust 成果物は先の手順で作成した core.wasm と Linux コンテナ用バイナリを対応するパスへ配置する。開発用 Compose と配布用 stack.yaml の設定は共用しない。

```bash
pnpm install --offline --frozen-lockfile
pnpm --dir apps/web build
# Cloudflare 版
node scripts/stage3d-package-guide.mjs cloudflare --config deploy/cloudflare/example.json --step validate --json
(cd deploy/cloudflare/template && node ../../../apps/edge/node_modules/wrangler/bin/wrangler.js deploy --dry-run --outdir ../../../target/guide)
bash deploy/cloudflare/check.sh
# Native 版。空環境での起動と前版のデータを使う更新を独立に実行
node scripts/stage3d-package-guide.mjs native --step compose --json
bash deploy/native/build.sh "$RC_IMAGE" --built
LH_IMAGE="$RC_IMAGE" LH_PORT=19879 bash deploy/native/test.sh
LH_IMAGE="$RC_IMAGE" LH_PREVIOUS_IMAGE="$PREVIOUS_IMAGE" LH_PORT=19879 bash deploy/native/test.sh
```

テスト用 Docker イメージのタグはローカル限定。前版イメージでは保全した 3C ソースと当時のビルド成果物を使った。初期の前版予行では Colima が一時ディレクトリをマウントできず、共有可能な作業場所に変更した。現在版は展開先から起動した。Workers の配布経路はガイドの静的アセットと両 Worker の設定をローカルで検証し、実際のボタン押下・クラウド配備は行っていない。

追加回帰は作業ツリーで Warehouse の型検査・82件、段階3の全スクリプト90件を実行。初回は既定 Python に PyArrow がなく CLI 比較が失敗し、隔離スタックの撤去後でカタログ移送がスキップされた。隔離先を再作成し、PyArrow 18.1.0 のある環境で `SHIROKUMA_TEST_PYTHON="$BI_PYTHON" node --test scripts/stage3*.test.mjs` を実行し、失敗0・スキップ0。90件は先の58件を含む。
