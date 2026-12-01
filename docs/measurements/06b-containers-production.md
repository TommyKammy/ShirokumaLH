# 06b Containersの起動と待機（本番）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画06b【本番】（手順は `docs/ops/production-06b-containers.md`、ローカルは [06b-local-containers.md](06b-local-containers.md)） |
| 日時 | 2026-12-01 22:07:03Z〜22:09:06Z（日本時間 2026-12-02 07:07〜07:09） |
| 版 | main `616719d`（PR #18 のマージ）、wrangler 4.168.0。イメージ `shirokumalh-warehouse-warehouse-engine@sha256:533ebdb92b666b12a23c4a9032113f497c179bb5820afc1db7024fb539e4bd88` |
| 環境 | Cloudflare本番（Workers Paid）。手元は日本、要求を受けた拠点は KIX（`cf-ray`）。Containerが動いた拠点は記録していない |
| 対象 | `apps/warehouse`（Worker、ウェアハウスDO、Budget DO、エンジンのContainer）。インスタンスは `lite`（1/16 vCPU、256 MiB、2 GB）だけ |
| 条件 | エンジンはカタログなし（`/healthz` だけに答える）、`enableInternet: false`、`SLEEP_AFTER_SECONDS=60`。`scripts/containers-probe.sh --yes`（`PROBE_ROUNDS=3`） |

## 結果

**`lite` での起動・応答・スナップショットからの起動・アイドル停止は、すべて想定どおりに動いた**。失敗した要求はない。

| 項目 | 値（`server_ms` はDOの中で、許可の取得から `/healthz` が返るまで。`client_s` は手元からの往復） |
|---|---|
| コールド起動（1回目） | server 7,078 ms、client 7.13 s。その拠点へのイメージの取得を含むと見られる |
| コールド起動（2・3回目） | server 419、342 ms、client 0.487、0.385 s |
| 待機インスタンスへの要求（`/engine/healthz`、18回） | client 49〜84 ms（中央値 約59 ms）。大半は手元とエッジの往復 |
| スナップショットの作成（3回） | server 5,795、4,552、4,532 ms。`size` は 2059（3回とも同じ。ローカルでは約37 MB だった。単位と中身は確かめていない） |
| スナップショットからの起動（3回） | server 428、402、413 ms、client 0.474、0.461、0.492 s。イメージからの2回目以降の起動とほぼ同じで、速くはならない（エンジンはもう一度起動する） |
| アイドル停止 | 最後の要求から 91秒以内に台帳の稼働が閉じた（5秒ごとの確認。閉じるのは報告のalarm＝アイドル停止＋30秒）。実際の停止の時刻は確かめていない |
| アイドル停止の後 | 約4分後も `running: false`、`lease: null`、`schedules: []`。報告のalarmがContainerを起こしていない |

### Budget DO の台帳（測定の後）

| 項目 | 値 |
|---|---|
| vCPU | 7.392 vCPU秒（`lite` で約118秒の稼働） |
| メモリ | 29.568 GiB秒 |
| ディスク | 236.544 GB秒 |
| 無料分を超えた費用 | 0ドル |

台帳はリースの開始から終了までを数える（アイドル停止の分は、報告のalarmで閉じるまでの上限を含む）。請求の画面の値は、まだ記録していない（下記）。

## 本番で分かったこと

- **workers.dev は Cloudflare Access で守られていた**。アカウントの設定で、デプロイした Worker の workers.dev にも Access のログインが求められた（302）。手元から測るには `cloudflared access login <URL>` でログインし、`cf-access-token` ヘッダーを送る（`containers-probe.sh` を対応させた）。Access を通っても、制御のAPIはベアラートークンがなければ 401 を返す（2重に守られている）。
- **`lite` は `durable_object` の方式で起動できた**（`basic` を許可リストから外した判断と合う）。
- **初回のコールド起動は約7秒**。2回目以降は 0.3〜0.4秒で、ローカル（0.33秒）と同じくらい。初回の遅さはイメージの取得によると見られる。どの拠点で取得し直しが起きるかは確かめていない。
- **スナップショットからの起動は速くならない**。ファイルシステムだけが戻り、エンジンはもう一度起動するという文書の記述と合う。このエンジンはディスクに状態を持たないので、06b の時点ではスナップショットを使う理由がない。作成に4.5〜5.8秒かかる。
- **アイドル停止はDOの非活動で数える**ことが本番でも確かめられた（ローカルで直した設計のまま、91秒以内に台帳が閉じ、alarmで起こされなかった）。

## まだ確かめていないこと

- 請求の画面（Containersの vCPU・メモリ・ディスク）での値。反映を待って記録する。
- Containerが0以外で終わったときの再起動。
- アイドル停止の正確な時刻（ダッシュボードの Containers の画面）と、Containerが動いた拠点。

## 後片付け

- `deploy-measure.sh --close` で workers.dev を閉じた（以後 404）。Worker は06cで使うので残した。
- スナップショット（`PROBE` の3つ）は30日で消える。
