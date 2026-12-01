#!/usr/bin/env bash
# 計画06b【本番】の測定のためのデプロイ（docs/ops/production-06b-containers.md）。
#
#   apps/warehouse/scripts/deploy-measure.sh          # workers.dev を開けてデプロイする（測定の間だけ）
#   apps/warehouse/scripts/deploy-measure.sh --close  # workers.dev を閉じてデプロイし直す（測定の後）
#
# - 制御のAPIのトークン（CONTROL_TOKEN）は ~/.config/shirokumalh/warehouse.env に作る（なければ）。値は表示しない。
# - wrangler.jsonc は変えず、workers_dev だけを変えた写し（wrangler.measure.jsonc、gitignore）でデプロイする。
# - デプロイはContainerを起動しない（起動はウェアハウスDOへの要求だけが行う）。イメージはCloudflareのレジストリに上がる。
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
open=true
[[ "${1:-}" == "--close" ]] && open=false

conf_dir="$HOME/.config/shirokumalh"
env_file="$conf_dir/warehouse.env"
mkdir -p "$conf_dir" && chmod 700 "$conf_dir"
if [[ ! -f "$env_file" ]]; then
  umask 077
  printf 'SHIROKUMA_CONTROL_TOKEN=%s\n' "$(openssl rand -hex 32)" >"$env_file"
fi
chmod 600 "$env_file"
# shellcheck source=/dev/null
source "$env_file"
: "${SHIROKUMA_CONTROL_TOKEN:?missing in $env_file}"

[[ -x container/shirokuma-server ]] || { echo "build the engine first: pnpm --filter @shirokumalh/warehouse build:engine" >&2; exit 1; }

sed "s/\"workers_dev\": false/\"workers_dev\": $open/" wrangler.jsonc >wrangler.measure.jsonc
grep -q "\"workers_dev\": $open" wrangler.measure.jsonc || { echo "could not set workers_dev" >&2; exit 1; }

secrets="$(mktemp)"
trap 'rm -f "$secrets"' EXIT
chmod 600 "$secrets"
printf '{"CONTROL_TOKEN":"%s"}\n' "$SHIROKUMA_CONTROL_TOKEN" >"$secrets"

npx wrangler deploy -c wrangler.measure.jsonc --secrets-file "$secrets"

if $open; then
  echo
  echo "Next: put the workers.dev URL into $env_file as SHIROKUMA_WAREHOUSE_URL=https://shirokumalh-warehouse.<subdomain>.workers.dev"
fi
