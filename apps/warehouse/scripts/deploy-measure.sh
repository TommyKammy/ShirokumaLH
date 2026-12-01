#!/usr/bin/env bash
# 計画06b【本番】の測定のためのデプロイ（docs/ops/production-06b-containers.md）。
#
#   apps/warehouse/scripts/deploy-measure.sh          # workers.dev を開けてデプロイする（測定の間だけ）
#   apps/warehouse/scripts/deploy-measure.sh --close  # workers.dev を閉じてデプロイし直す（測定の後）
#   apps/warehouse/scripts/deploy-measure.sh --catalog  # 計画06c: カタログを渡し、standard-4 を許可して開ける
#
# --catalog は ~/.config/shirokumalh/basin.env（計画06a）の SHIROKUMA_CATALOG_URI・SHIROKUMA_WAREHOUSE・
# SHIROKUMA_CATALOG_TOKEN を secret として上げ、ALLOW_LARGE_INSTANCE=1、MAX_RUN_SECONDS=1800 にする。
# --close は wrangler.jsonc の値（standard-4 を許可しない、15分）に戻す。カタログの secret は残る（06cの間は使う）。
#
# - 制御のAPIのトークン（CONTROL_TOKEN）は ~/.config/shirokumalh/warehouse.env に作る（なければ）。値は表示しない。
# - wrangler.jsonc は変えず、workers_dev だけを変えた写し（wrangler.measure.jsonc、gitignore）でデプロイする。
# - デプロイはContainerを起動しない（起動はウェアハウスDOへの要求だけが行う）。イメージはCloudflareのレジストリに上がる。
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
open=true
catalog=false
case "${1:-}" in
  --close) open=false ;;
  --catalog) catalog=true ;;
  "") ;;
  *) echo "usage: $0 [--close|--catalog]" >&2; exit 2 ;;
esac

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
if $catalog; then
  sed -i.bak -e 's/"ALLOW_LARGE_INSTANCE": "0"/"ALLOW_LARGE_INSTANCE": "1"/' \
    -e 's/"MAX_RUN_SECONDS": "900"/"MAX_RUN_SECONDS": "1800"/' wrangler.measure.jsonc
  rm -f wrangler.measure.jsonc.bak
  grep -q '"ALLOW_LARGE_INSTANCE": "1"' wrangler.measure.jsonc && grep -q '"MAX_RUN_SECONDS": "1800"' wrangler.measure.jsonc ||
    { echo "could not set the 06c variables" >&2; exit 1; }
fi

secrets="$(mktemp)"
trap 'rm -f "$secrets"' EXIT
chmod 600 "$secrets"
if $catalog; then
  basin="$conf_dir/basin.env"
  [[ -f "$basin" ]] || { echo "missing $basin (docs/ops/production-06a-basin.md)" >&2; exit 1; }
  # 値は表示しない。JSONへの書き出しは python で行う（トークンに引用符などが入っても壊さない）。
  ( set -a; source "$basin"; set +a
    export CONTROL_TOKEN="$SHIROKUMA_CONTROL_TOKEN"
    : "${SHIROKUMA_CATALOG_URI:?missing in $basin}" "${SHIROKUMA_WAREHOUSE:?missing in $basin}" "${SHIROKUMA_CATALOG_TOKEN:?missing in $basin}"
    python3 -c 'import json,os; print(json.dumps({k: os.environ[k] for k in ("CONTROL_TOKEN","SHIROKUMA_CATALOG_URI","SHIROKUMA_WAREHOUSE","SHIROKUMA_CATALOG_TOKEN")}))' \
      >"$secrets" )
else
  CONTROL_TOKEN="$SHIROKUMA_CONTROL_TOKEN" python3 -c 'import json,os; print(json.dumps({"CONTROL_TOKEN": os.environ["CONTROL_TOKEN"]}))' >"$secrets"
fi

npx wrangler deploy -c wrangler.measure.jsonc --secrets-file "$secrets"

if $open; then
  echo
  echo "Next: put the workers.dev URL into $env_file as SHIROKUMA_WAREHOUSE_URL=https://shirokumalh-warehouse.<subdomain>.workers.dev"
fi
