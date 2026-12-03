#!/usr/bin/env bash
# 計画07【本番】の測定のためのエッジのデプロイ（docs/ops/production-07-edge.md）。
#
#   apps/edge/scripts/deploy-measure.sh --placement near [--tag T]   # Account DOをapacに置いて開ける
#   apps/edge/scripts/deploy-measure.sh --placement far  [--tag T]   # Account DOをenam（北米東部）に置いて開ける
#   apps/edge/scripts/deploy-measure.sh --placement local [--tag T]  # ヒントなし（DOは最初の要求の拠点の近く）
#   apps/edge/scripts/deploy-measure.sh --close                      # workers.devを閉じ、開発用の入口を止める
#   （開ける形に --signup を足すと、メールとパスワードの登録も開ける。計画09の契約テスト。--close で止まる）
#   （どれも --dry-run で、生成する設定を表示するだけにする。wranglerに何も送らない）
#
# - wrangler.jsonc は変えず、写し（wrangler.measure.jsonc、gitignore）でデプロイする。写しでは:
#   workers.dev を開け、ALLOW_DEV_SESSIONS=1・FIRST_ADMIN=dev（測定の間だけ。Cloudflare Accessの後ろ）、
#   PUBLIC_URL を実際のURLにし、D1の database_id を実際の値にする（`env` の節は落とす）。
# - DOの配置は最初に作られたときに決まるので、配置ごとにAccount DOのインスタンスの名前を変える
#   （`account-<tag>-<地域>`）。ウェアハウスのDOは、どちらでも apac に置く（利用者の近く）。
# - D1（Better Authの保存先 shirokumalh-auth）がなければ作り、表（migrations/）を当てる（無料）。測定でも、
#   セッションを開くときにログインの有無を確かめるので要る。
# - BETTER_AUTH_SECRET は ~/.config/shirokumalh/edge.env に作る（なければ）。値は表示しない。
# - デプロイはContainerを起動しない。測定の経路(2)もエンジンに送らない。
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"

placement=""
tag="$(date -u +%Y%m%d)"
close=false
dry=false
signup=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --placement) placement="$2"; shift 2 ;;
    --tag) tag="$2"; shift 2 ;;
    --close) close=true; shift ;;
    --dry-run) dry=true; shift ;;
    --signup) signup=true; shift ;;
    *) echo "usage: $0 (--placement near|far|local [--tag T] [--signup] | --close) [--dry-run]" >&2; exit 2 ;;
  esac
done
if ! $close; then
  case "$placement" in
    near) account_hint=apac ;;
    far) account_hint=enam ;;
    local) account_hint=none ;;
    *) echo "pass --placement near|far|local (or --close)" >&2; exit 2 ;;
  esac
fi
[[ "$tag" =~ ^[a-z0-9-]+$ ]] || { echo "the tag must be [a-z0-9-]" >&2; exit 2; }

conf_dir="$HOME/.config/shirokumalh"
env_file="$conf_dir/edge.env"
mkdir -p "$conf_dir" && chmod 700 "$conf_dir"
if [[ ! -f "$env_file" ]]; then
  umask 077
  printf 'BETTER_AUTH_SECRET=%s\n' "$(openssl rand -hex 32)" >"$env_file"
fi
chmod 600 "$env_file"

# workers.dev のサブドメインは、計画06bで書いた warehouse.env のURLから取る。
warehouse_url="$(sed -n 's/^SHIROKUMA_WAREHOUSE_URL=//p' "$conf_dir/warehouse.env" 2>/dev/null | head -1)"
subdomain="$(printf '%s' "$warehouse_url" | sed -n 's#^https://shirokumalh-warehouse\.\(.*\)\.workers\.dev/*$#\1#p')"
[[ -n "$subdomain" ]] || { echo "SHIROKUMA_WAREHOUSE_URL is not in $conf_dir/warehouse.env (docs/ops/production-06b-containers.md)" >&2; exit 1; }
public_url="https://shirokumalh-edge.${subdomain}.workers.dev"

[[ -f wasm/core.wasm ]] || { echo "build core.wasm first: apps/edge/scripts/build-core.sh" >&2; exit 1; }

d1_id() {
  npx wrangler d1 list --json 2>/dev/null |
    python3 -c 'import json,sys; print(next((d["uuid"] for d in json.load(sys.stdin) if d["name"]=="shirokumalh-auth"), ""))'
}
if $dry; then
  database_id="<shirokumalh-auth の database_id>"
else
  database_id="$(d1_id)"
  if [[ -z "$database_id" ]]; then
    npx wrangler d1 create shirokumalh-auth >/dev/null
    database_id="$(d1_id)"
  fi
  [[ -n "$database_id" ]] || { echo "could not find or create the D1 database shirokumalh-auth" >&2; exit 1; }
fi

SIGNUP="$signup" CLOSE="$close" PLACEMENT="$placement" HINT="${account_hint:-}" TAG="$tag" PUBLIC_URL="$public_url" DATABASE_ID="$database_id" \
  python3 - <<'EOF'
import json, os, re
text = open("wrangler.jsonc").read()
# 行の頭の // だけを注釈として落とす（URLの // は残す）。
conf = json.loads("\n".join(l for l in text.splitlines() if not re.match(r"\s*//", l)))
conf.pop("env", None)
conf["d1_databases"][0]["database_id"] = os.environ["DATABASE_ID"]
v = conf["vars"]
v["PUBLIC_URL"] = os.environ["PUBLIC_URL"]
if os.environ["CLOSE"] == "true":
    conf["workers_dev"] = False
    v["ALLOW_DEV_SESSIONS"] = "0"
    v["FIRST_ADMIN"] = "setup"
    v["ALLOW_SIGNUP"] = "0"
else:
    conf["workers_dev"] = True
    v["ALLOW_DEV_SESSIONS"] = "1"
    v["FIRST_ADMIN"] = "dev"
    v["ALLOW_SIGNUP"] = "1" if os.environ["SIGNUP"] == "true" else "0"
    hint = os.environ["HINT"]
    v["ACCOUNT_INSTANCE"] = f"account-{os.environ['TAG']}-{hint}"
    if hint == "none":
        # ヒントなし: どちらのDOも、最初の要求を受けた拠点の近くに作られる（同じ拠点に並ぶ見込み）。
        v.pop("ACCOUNT_LOCATION_HINT", None)
        v.pop("GATE_LOCATION_HINT", None)
    else:
        v["ACCOUNT_LOCATION_HINT"] = hint
        v["GATE_LOCATION_HINT"] = "apac"
open("wrangler.measure.jsonc", "w").write(
    "// apps/edge/scripts/deploy-measure.sh が wrangler.jsonc から作る（gitに入れない）。\n"
    + json.dumps(conf, indent=2, ensure_ascii=False) + "\n")
EOF

if $dry; then
  cat wrangler.measure.jsonc
  echo "dry run: nothing was sent to Cloudflare"
  exit 0
fi

secrets="$(mktemp)"
trap 'rm -f "$secrets"' EXIT
chmod 600 "$secrets"
( set -a; source "$env_file"; set +a
  python3 -c 'import json,os; print(json.dumps({"BETTER_AUTH_SECRET": os.environ["BETTER_AUTH_SECRET"]}))' >"$secrets" )

# Better Auth の表（migrations/）を当てる。当てていないと、セッションを開く要求がスキーマの不一致で失敗し、
# その失敗を覚えたisolateはデプロイし直すまで直らない（2026-12-02）。当て済みなら何もしない。
CI=true npx wrangler d1 migrations apply shirokumalh-auth --remote -c wrangler.measure.jsonc >/dev/null

npx wrangler deploy -c wrangler.measure.jsonc --secrets-file "$secrets"

if ! $close; then
  grep -q '^SHIROKUMA_EDGE_URL=' "$env_file" || printf 'SHIROKUMA_EDGE_URL=%s\n' "$public_url" >>"$env_file"
  echo
  gate_hint=apac
  [[ "$placement" == local ]] && gate_hint="no hint"
  echo "deployed: $public_url (placement $placement: Account DO account-$tag-$account_hint, gate $gate_hint$($signup && echo ", sign-up open"))"
  echo "Next: cloudflared access login $public_url"
fi
