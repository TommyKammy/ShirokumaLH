# 計画06b【本番】Containersの起動と待機の測定の手順書

段階0の計画06bの本番の確認（`docs/plans/stage-0.md` の06b、[ローカルの記録](../measurements/06b-local-containers.md)）。
`apps/warehouse`（ウェアハウスDO、Budget DO、エンジンのContainer）をデプロイし、`lite` だけで次を測る。

| 測ること | 方法（`scripts/containers-probe.sh`） |
|---|---|
| コールド起動 | 止まった状態から `POST /start`。DOの中で、許可の取得からエンジンの `/healthz` が返るまで（`server_ms`）と、手元からの往復（`client_s`）。1回目はその拠点へのイメージの取得を含みうる |
| 待機インスタンスからの応答 | 動いているContainerへの `/engine/healthz` の往復 |
| スナップショットからの起動 | `POST /snapshot` で作り、止めてから `POST /start?from=snapshot`。ファイルシステムだけが戻り、エンジンはもう一度起動する（文書どおりか確かめる） |
| アイドル停止 | 要求を止めてから、台帳（Budget DO）の稼働が閉じるまで。台帳が閉じるのは報告のalarm（アイドル停止＋30秒）なので上限の値。正確な停止の時刻はダッシュボードの Containers の画面で確かめる |
| アイドル時と待機の費用 | 測定の前後で、ダッシュボードの請求（Containersの vCPU・メモリ・ディスク）を記録する |

`standard-4` と R2・カタログへの接続（`enableInternet`）は使わない（計画06c）。

## 0. 了承が要る操作（実行の前に、開発者に確かめる）

| 操作 | 内容 | 費用の見込み |
|---|---|---|
| Workers Paid | Containersに必要（月5ドル）。契約はダッシュボードで開発者が行う（コネクタからは送れない） | 月5ドル |
| `wrangler login` | 開発者がブラウザーで認可する | なし |
| デプロイ | `apps/warehouse/scripts/deploy-measure.sh`。Worker・DO・Containerのイメージ（圧縮で約37 MB）を上げ、測定の間だけ workers.dev を開ける。Containerは起動しない | なし（無料分の内） |
| **Containerの起動** | `scripts/containers-probe.sh --yes`。`lite`（1/16 vCPU、256 MiB、2 GB）を3回×（コールド＋スナップショットからの起動）＋アイドル停止1回。合計の稼働は10分未満 | 無料分（メモリ25 GiB時など）の1%未満 |
| 後片付け | workers.devを閉じる（`deploy-measure.sh --close`）。06c で使うので Worker は残す。スナップショットは30日で消える | なし |

費用の備えは `docs/ops/cloudflare-cost-guard.md` のとおり（Budget DO、連続稼働15分、エンジンの `--max-lifetime`、停止スイッチ）。

## 1. 準備

```bash
npx wrangler whoami                                   # 未ログインなら: npx wrangler login（開発者がブラウザーで）
pnpm --filter @shirokumalh/warehouse build:engine     # イメージに入れるエンジン（約7〜9分）
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"   # イメージのビルドに使う
```

## 2. デプロイ（workers.dev を開ける）

```bash
apps/warehouse/scripts/deploy-measure.sh
```

制御のAPIのトークンは `~/.config/shirokumalh/warehouse.env`（モード600）に作られ、secret の `CONTROL_TOKEN` として上がる。値はチャットにもリポジトリにも書かない。表示された workers.dev のURLを、同じファイルに `SHIROKUMA_WAREHOUSE_URL=...` として足す。

## 3. 確かめてから測る

```bash
set -a; source ~/.config/shirokumalh/warehouse.env; set +a
# workers.dev が Cloudflare Access で守られている場合（302 が返る）。開発者がブラウザーでログインする。
# containers-probe.sh は cloudflared access token のトークンを cf-access-token ヘッダーで送る。
cloudflared access login "$SHIROKUMA_WAREHOUSE_URL"
printf 'cf-access-token: %s\n' "$(cloudflared access token -app="$SHIROKUMA_WAREHOUSE_URL")" |
  curl -s -o /dev/null -w '%{http_code}\n' -H @- "$SHIROKUMA_WAREHOUSE_URL/v1/budget"   # ベアラートークンなし → 401
scripts/containers-probe.sh                                                     # 確認だけ（Containerを起動しない）
scripts/containers-probe.sh --yes | tee /tmp/06b-probe.tsv                      # 測る（了承の後）
```

止めたいときは停止スイッチ（次の報告で止まる）か、直接止める。

```bash
h() { printf 'Authorization: Bearer %s\ncf-access-token: %s\n' "$SHIROKUMA_CONTROL_TOKEN" "$(cloudflared access token -app="$SHIROKUMA_WAREHOUSE_URL")"; }
h | curl -sS -H @- -X POST "$SHIROKUMA_WAREHOUSE_URL/v1/warehouses/PROBE/stop"
h | curl -sS -H @- -H 'content-type: application/json' -d '{"halted":true}' "$SHIROKUMA_WAREHOUSE_URL/v1/budget/halt"
```

## 4. 本番で、あわせて確かめること

- `lite` で起動できること（`basic` は `durable_object` の方式では起動時に受け付けられないと文書にあるので、許可リストから外した）。
- Containerが0以外で終わったときに再起動されるか（ローカルは `restart=on-failure`）。ダッシュボードの Containers の画面とログで見る。
- アイドル停止の後、DOの報告のalarm（90秒ごと）でContainerが起こされないこと（台帳が閉じた後に `active` に戻らない）。

## 5. 記録と後片付け

- 結果は `docs/measurements/06b-containers-production.md` に書く（TSVの値、請求の画面の値、拠点）。
- `apps/warehouse/scripts/deploy-measure.sh --close` で workers.dev を閉じる。
- 月末までの請求の見込みを、ダッシュボードの請求の画面で確かめる。
