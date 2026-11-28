# 01 ローカルのContainers（wrangler dev）

| 項目 | 内容 |
|---|---|
| 計画 | 段階0の計画01（`wrangler dev` から空のContainerを起動できる） |
| 日時 | 2026-11-28 |
| 版 | wrangler 4.168.0、`@cloudflare/containers`、Docker 29.2.0、docker-buildx 0.39.1、Colima 0.9.1 |
| 環境 | ローカル。Colimaのプロファイル `shirokumalh`（`--vm-type vz --vz-rosetta`、4 CPU、8 GiB、60 GiB）。旧Shirokumaのプロファイルとは別 |
| 対象 | `tools/container-smoke`（busyboxのHTTPサーバーだけのContainer） |

## 結果

**合格**。`DOCKER_HOST` でColimaの `shirokumalh` を指して `wrangler dev` を起動すると、イメージをビルドしてContainerを起動し、Workerからの要求にContainerの応答が返った。

## 分かったこと

- wranglerはイメージのビルドに `docker build --load` を使うので、Dockerの `buildx` プラグインが必要。Homebrewの `docker-buildx` を入れ、`~/.docker/cli-plugins` にリンクした。
- ローカルのContainerは、`SYS_ADMIN` の権限と `/dev/fuse` を付けて起動される（wranglerが警告を出す）。本番の権限とは違うので、計画06bで本番の値を確かめる。
- この確認では、スナップショット、インスタンスのサイズの制限、`max_instances` の効き方は確かめていない（`max_instances` はローカルでは効かないと指摘されている。ADR-0001の「レビューで指摘された事実」）。計画06bで確かめる。

## 再現の手順

```bash
colima start shirokumalh --vm-type vz --vz-rosetta --cpu 4 --memory 8 --disk 60
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
pnpm install
pnpm --filter @shirokumalh/container-smoke dev
curl http://localhost:8787/   # → container-smoke ok
```
