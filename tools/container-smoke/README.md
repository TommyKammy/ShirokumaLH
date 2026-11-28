# container-smoke

段階0の計画01の受け入れ条件「`wrangler dev` から空のContainerを起動できる」を確かめるための、最小のWorkerとContainer。
エンジンのContainer（計画06b）ができたら、このディレクトリは消す。

```bash
export DOCKER_HOST="unix://$HOME/.colima/shirokumalh/docker.sock"
pnpm --filter @shirokumalh/container-smoke dev
curl http://localhost:8787/
```

`/` がContainerの中のHTTPサーバーの応答（`container-smoke ok`）を返せば合格。
