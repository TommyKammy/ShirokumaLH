# 計画06c【本番】TPC-H SF10 を Containers で流す手順書

段階0の計画06cの本番の確認（`docs/plans/stage-0.md` の06c、[ローカルの記録](../measurements/06c-tpch-local.md)）。
TPC-H SF10 を Basin Catalog（R2）に取り込み、エンジンを Containers の `standard-4`（4 vCPU、12 GiB、20 GB）で起動して、
保護なし・保護ありの22本ずつを流し、参照（DuckDB）と比べる。

| 測ること | 方法 |
|---|---|
| 22本の完走と一致（保護なし・保護あり） | `crates/server/tests/tpch_replay.rs`（`scripts/tpch-container.sh` が呼ぶ） |
| 最初の結果までの時間 | 起動（`POST /start?size=standard-4`、DOの中の `elapsedMs`）＋最初のクエリ（Q1）の往復 |
| メモリと退避（spill）の最大値 | クエリごとに `POST /v1/stats/reset` → 実行 → `GET /v1/stats`（`memory_peak`・`spill_peak`・`rss_peak`） |
| 2〜4本の並行 | 同じクエリ（既定 Q1・Q9・Q18・Q21）を2・3・4本同時に送り、全体の時間と最も遅い1本 |
| イメージがディスクの1割以下 | イメージ（圧縮 約37 MB、非圧縮 約96 MB）と `standard-4` のディスク 20 GB を比べる |
| ネイティブ版 | 同じ22本を、開発機のローカルの構成（`deploy/native`）で SF10 に流す（`tpch.rs`） |

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用の見込み |
|---|---|---|
| SF10 を Basin に取り込む | 開発機のエンジンから R2 へ書く（Parquet 約3.7 GB、8表）。テーブルの作成と取り込みでカタログの操作は数十回 | R2の保存は無料枠（10 GB-月）の内。Class A は数千回 |
| デプロイ（`--catalog`） | カタログの3つの値（`basin.env`）を Worker の secret に上げ、`ALLOW_LARGE_INSTANCE=1`・`MAX_RUN_SECONDS=1800` にして workers.dev を開ける | なし |
| **Containerの起動（standard-4）** | `scripts/tpch-container.sh --yes`。1回で、22本×2と並行（4クエリ×3段）。外への通信を開ける（R2とカタログ） | 1時間あたり約0.40ドル（cost-guard §3.4）。1回は30分以内の見込みで、無料分の内 |
| 後片付け | `deploy-measure.sh --close`。SF10 のテーブルは測定が終わるまで残し、最後に `catalog-cleanup.py` で消す | なし |

ContainerからR2への読み込みは、Containerへの入りの通信。Containersの通信料は出る方（応答など）に掛かるので、
結果の数MBだけと見込む。請求の画面で確かめる。

## 1. ローカルで確かめる（費用なし）

```bash
tpchgen-cli parquet -s 10 -o target/tpch/sf10
tools/tpch/reference.sh target/tpch/sf10
deploy/native/up.sh && source deploy/native/env.sh
# ネイティブ版の測定（エンジンはテストのプロセス内、開発機のCPUとメモリをすべて使う）
SHIROKUMA_TPCH_DIR=$PWD/target/tpch/sf10 SHIROKUMA_TPCH_EXPORT=$PWD/target/tpch/sf10/requests-native \
  cargo test --release -p shirokuma-server --test tpch -- --nocapture
# standard-4 と同じ上限（8 GiB、並列度4）のサーバーに、同じ要求を流す（予行）
SHIROKUMA_LISTEN=127.0.0.1:18080 SHIROKUMA_MEMORY_LIMIT=8192M SHIROKUMA_TARGET_PARTITIONS=4 \
  SHIROKUMA_SPILL_DIR=/tmp/shirokuma-spill target/release/shirokuma-server --max-lifetime 3600 &
SHIROKUMA_TPCH_REPLAY=$PWD/target/tpch/sf10/requests-native SHIROKUMA_TPCH_DIR=$PWD/target/tpch/sf10 \
  SHIROKUMA_ENGINE_URL=http://127.0.0.1:18080 \
  cargo test --release -p shirokuma-server --test tpch_replay -- --nocapture
```

予行で分かったこと（2026-12-02、開発機）:

- ネイティブ版（上限なし、32コア）で SF10 の44本がすべて一致した。Q18 はメモリの予約が約8 GiBまで伸びる。
- `standard-4` と同じ上限（8 GiB、並列度4）でも、1本ずつなら44本すべて一致した（Q18 は約0.3 GiBを退避）。
- **同時に流すと失敗した**: Q18・Q21 を2〜4本同時に流すと `Resources exhausted`（`HashJoinInput`）。DataFusion 54 の
  ハッシュ結合の構築側は退避できない。エンジンに文の待ち行列を入れ（`SHIROKUMA_MAX_CONCURRENT_STATEMENTS`、Workerの
  `ENGINE_MAX_CONCURRENT_STATEMENTS` 既定1）、同時の要求は順に待たせた。待ち行列ありでは並行の12通りがすべて一致した。
- イメージ（`linux/amd64`）を開発機で Basin に向けて動かし、R2 から読めること（TLS、払い出しの資格情報、マスク）を確かめた。

## 2. SF10 を Basin に取り込み、要求を書き出す

```bash
set -a; source ~/.config/shirokumalh/basin.env; set +a
started="$(date -u +%FT%TZ)"   # 後片付けの起点
SHIROKUMA_TPCH_DIR=$PWD/target/tpch/sf10 SHIROKUMA_TPCH_EXPORT=$PWD/target/tpch/sf10/requests-basin \
  SHIROKUMA_TPCH_RUN=0 cargo test --release -p shirokuma-server --test tpch -- --nocapture
```

書き出した要求には、テーブルの物理名とポリシーが入る（資格情報は入らない）。

R2 は、マルチパートのアップロードで最後以外のパートの大きさがそろっていないと完了を `InvalidPart` で断る。エンジンは
書き込みを16 MiBずつのパートに分ける（`crates/engine/src/uniform_parts.rs`）。これがないと、`partsupp`（約545 MB）以上の
ファイルで取り込みが失敗する（2026-12-02に起きた）。開発機からの取り込みは約7.5分。

## 3. デプロイして流す

```bash
pnpm --filter @shirokumalh/warehouse build:engine
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
apps/warehouse/scripts/deploy-measure.sh --catalog
set -a; source ~/.config/shirokumalh/warehouse.env; set +a
cloudflared access login "$SHIROKUMA_WAREHOUSE_URL"     # workers.dev が Access で守られている場合
scripts/tpch-container.sh                               # 確認だけ
scripts/tpch-container.sh --yes                         # 流す（了承の後）
```

結果は `target/tpch/sf10/container-<時刻>/`（`replay.tsv`、`start.json`、`summary.tsv`、`budget-after.json`）。
止めたいときは `production-06b-containers.md` の停止の手順（ウェアハウスの名前は `TPCH`）。

## 4. 記録と後片付け

- 結果は `docs/measurements/06c-tpch-production.md` に書く。
- `apps/warehouse/scripts/deploy-measure.sh --close` で workers.dev を閉じ、standard-4 の許可を戻す。
- 06cを終えたら、`scripts/catalog-cleanup.py --since "$started"` で SF10 のテーブルとR2のファイルを消す（一覧 → `--yes` → 0件の確認 → `--orphans` で残りがないことの確認）。
- 請求の画面で、Containers（vCPU・メモリ・ディスク・通信）と R2 の値を確かめる。
