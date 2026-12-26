# 3B ローカル検証の証跡

[出口判定](../stage-3b-exit.md) に対応する Codex 再実行分。2026-12-26 JST。対象は合成データとローカル開発環境。認証情報・鍵・生台帳・移送ファイル・外部委任ログは含めない。

- [replay.json](replay.json) の bench は初回、bench2 は区間キャッシュを既定無効にした後の比較。各方式は独立プロセスで実行した。
- [dual.json](dual.json) は実サーバーでの認証と制御台帳。監査名前空間を除外した。監査の送信先はローカルの代替サービスで、実 Pipelines 到達を主張しない。
- [cloudflare-local.txt](cloudflare-local.txt) は設定生成・dry-run・D1 ローカル移行を行う check.sh の移送試験部分。大規模ケースは合成 SQLite。
- [gc-clone.txt](gc-clone.txt) と [ingest.txt](ingest.txt) は両エッジの契約試験から成功行を抜粋。別々の試験であり、同一復元先を通して実行した記録ではない。
- [rehearsal.json](rehearsal.json) は合成予行。実測形式を模した入力が判定器の正例に含まれる。全体の evidence は synthetic。
- [automation.txt](automation.txt) は実プロセスの Stream・Task・再起動・利用上限の契約結果。
- [physical.json](physical.json) は実エンジンで作成した表と複製のオブジェクトを2回変換し、各回で共有参照と行を照合した結果。[catalog.txt](catalog.txt) は独立した移送先への登録と再移送の再試験。
- [restore.json](restore.json) は実行 0C0FC557 の対象、必須件数、確認名と成否、失敗・未実施の一覧。応答本文は除外した。Native と Wrangler ローカルの各環境で、元から復元先、復元先から3台目へ移送した。

## 実行方法

リポジトリのルートで、既存のローカル依存、ビルド済みの Worker 用 WASM・ネイティブ版・CLI・Web・コンテナ検査用バイナリを使った。通常の開発用 Lakekeeper と SeaweedFS は localhost:8181 と localhost:8333。固定ポートを使う契約は順番に実行する。

```bash
rtk proxy bash scripts/stage3b-checkpoint.sh
rtk proxy node scripts/stage3b-dual.mjs
rtk proxy bash deploy/cloudflare/check.sh
rtk proxy uv run --offline --with fastavro==1.14.0 python -B deploy/cloudflare/test_restore_iceberg.py -v
rtk proxy node --test scripts/stage3b-observe.test.mjs
rtk proxy node scripts/stage3b-observe.mjs rehearse
rtk proxy node --test scripts/stage3b-physical.test.mjs
rtk proxy uv run --offline --with fastavro==1.14.0 python -B scripts/stage3b-physical.test.py
rtk proxy node scripts/stage3b-physical.mjs
rtk proxy env SHIROKUMA_GC_PREBUILT=1 LH_TEST=gc bash scripts/gc-contracts.sh
rtk proxy env SHIROKUMA_GC_PREBUILT=1 LH_TEST=clone bash scripts/gc-contracts.sh
rtk proxy env SHIROKUMA_GC_PREBUILT=1 LH_TEST=ingest bash scripts/stage-contracts.sh
rtk proxy env SHIROKUMA_GC_PREBUILT=1 SHIROKUMA_BROWSER_TEST=1 CHROME_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" bash scripts/contracts.sh
```

ingest は既存サービスで新規バケットへの PUT に失敗したため、[出口判定](../stage-3b-exit.md) の一時環境で再検証した。上記は通常環境での起動方法。

## 隔離カタログ

別の Compose プロジェクトに限り [開発用構成](../../../deploy/native/compose.yaml) のホスト公開先を 127.0.0.1:28181 と 127.0.0.1:28333 に変更した。SeaweedFS はテスト用に 32 MB、最終確認で最大1,000ボリューム。既存スタックの名前やボリュームを流用しない。ローカルにイメージがある状態で、リポジトリのルートから次のように起動する。テスト専用スタックは実行終了後に同じ識別子で撤去する。

```bash
set -eu
work=$(rtk proxy mktemp -d)
project="lh3b-$(rtk proxy openssl rand -hex 6)"
rtk proxy sed -e 's/"8333:8333"/"127.0.0.1:28333:8333"/' \
  -e 's/"8181:8181"/"127.0.0.1:28181:8181"/' \
  -e 's/1024"/32", "-volume.max=1000"/' \
  -e "s|\./s3.json:|$PWD/deploy/native/s3.json:|" \
  -e "s|\./setup-lakekeeper.sh:|$PWD/deploy/native/setup-lakekeeper.sh:|" \
  deploy/native/compose.yaml > "$work/compose.yaml"
localStack() { rtk proxy docker compose -p "$project" -f "$work/compose.yaml" "$@"; }
trap 'localStack down -v' EXIT
localStack up -d --pull never
localStack wait lakekeeper-setup
rtk proxy node --test scripts/stage3b-catalog.test.mjs
rtk proxy node scripts/stage3b-restore-verify.mjs
```

カタログ試験はローカル基盤を認識できないとスキップされる。実行数とスキップ数を必ず確認する。
