#!/usr/bin/env bash
# 計画08【本番】のためのエッジのデプロイ（docs/ops/production-08-auth.md）。本番と同じ設定で、登録だけを開ける。
#
#   apps/edge/scripts/deploy-auth.sh [--tag T]     # workers.devを開け、登録を許す（確かめる間だけ）
#   apps/edge/scripts/deploy-auth.sh --close       # workers.devを閉じ、登録を止める
#   （どちらも --dry-run で、生成する設定を表示するだけにする。wranglerに何も送らない）
#
# - wrangler.jsonc は変えず、写し（wrangler.auth.jsonc、gitignore）でデプロイする。写しでは:
#   ALLOW_DEV_SESSIONS=0・FIRST_ADMIN=setup（本番と同じ。開発用の入口は開けない）、ALLOW_SIGNUP=1（開けている間だけ）、
#   PUBLIC_URL を実際のURLにし、D1の database_id を実際の値にする（`env` の節は落とす）。
# - 最初の管理者を確かに作れるよう、Account DO は新しいインスタンス（`account-auth-<tag>`）を使う。計画07の
#   測定（`account-<tag>-<地域>`）とは別のDO。D1（shirokumalh-auth）は共有する。
# - 秘密: BETTER_AUTH_SECRET と SETUP_TOKEN を ~/.config/shirokumalh/edge.env に作り（なければ）、デプロイで送る。
#   確かめる手順で使う管理者のメールとパスワード（SHIROKUMA_ADMIN_EMAIL・SHIROKUMA_ADMIN_PASSWORD）も同じファイルに作る。
#   値は表示しない。
# - workers.dev は Cloudflare Access の後ろ。外部のMCPクライアントを通すかどうかは手順書の「Accessの範囲」。
# - デプロイはContainerを起動しない。
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"

tag="auth1"
close=false
dry=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag) tag="$2"; shift 2 ;;
    --close) close=true; shift ;;
    --dry-run) dry=true; shift ;;
    *) echo "usage: $0 [--tag T] [--close] [--dry-run]" >&2; exit 2 ;;
  esac
done
[[ "$tag" =~ ^[a-z0-9-]+$ ]] || { echo "the tag must be [a-z0-9-]" >&2; exit 2; }

conf_dir="$HOME/.config/shirokumalh"
env_file="$conf_dir/edge.env"
mkdir -p "$conf_dir" && chmod 700 "$conf_dir"
umask 077
touch "$env_file"
chmod 600 "$env_file"
ensure() { # 名前 値の作り方: なければ足す（値は表示しない）
  grep -q "^$1=" "$env_file" || printf '%s=%s\n' "$1" "$($2)" >>"$env_file"
}
ensure BETTER_AUTH_SECRET "openssl rand -hex 32"
ensure SETUP_TOKEN "openssl rand -hex 32"
ensure SHIROKUMA_ADMIN_EMAIL "echo admin-$(openssl rand -hex 4)@shirokumalh.invalid"
ensure SHIROKUMA_ADMIN_PASSWORD "openssl rand -base64 24"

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

CLOSE="$close" TAG="$tag" PUBLIC_URL="$public_url" DATABASE_ID="$database_id" python3 - <<'EOF'
import json, os, re
text = open("wrangler.jsonc").read()
# 行の頭の // だけを注釈として落とす（URLの // は残す）。
conf = json.loads("\n".join(l for l in text.splitlines() if not re.match(r"\s*//", l)))
conf.pop("env", None)
conf["d1_databases"][0]["database_id"] = os.environ["DATABASE_ID"]
v = conf["vars"]
v["PUBLIC_URL"] = os.environ["PUBLIC_URL"]
v["ALLOW_DEV_SESSIONS"] = "0"
v["FIRST_ADMIN"] = "setup"
v["ACCOUNT_INSTANCE"] = f"account-auth-{os.environ['TAG']}"
for k in ("ACCOUNT_LOCATION_HINT", "GATE_LOCATION_HINT"):
    v.pop(k, None)
if os.environ["CLOSE"] == "true":
    conf["workers_dev"] = False
    v["ALLOW_SIGNUP"] = "0"
else:
    conf["workers_dev"] = True
    v["ALLOW_SIGNUP"] = "1"
open("wrangler.auth.jsonc", "w").write(
    "// apps/edge/scripts/deploy-auth.sh が wrangler.jsonc から作る（gitに入れない）。\n"
    + json.dumps(conf, indent=2, ensure_ascii=False) + "\n")
EOF

if $dry; then
  cat wrangler.auth.jsonc
  echo "dry run: nothing was sent to Cloudflare"
  exit 0
fi

secrets="$(mktemp)"
trap 'rm -f "$secrets"' EXIT
chmod 600 "$secrets"
( set -a; source "$env_file"; set +a
  python3 -c 'import json,os; print(json.dumps({k: os.environ[k] for k in ("BETTER_AUTH_SECRET", "SETUP_TOKEN")}))' >"$secrets" )

# Better Auth の表（migrations/）を当てる。当て済みなら何もしない。
CI=true npx wrangler d1 migrations apply shirokumalh-auth --remote -c wrangler.auth.jsonc >/dev/null

npx wrangler deploy -c wrangler.auth.jsonc --secrets-file "$secrets"

if ! $close; then
  grep -q '^SHIROKUMA_EDGE_URL=' "$env_file" || printf 'SHIROKUMA_EDGE_URL=%s\n' "$public_url" >>"$env_file"
  echo
  echo "deployed: $public_url (production settings, sign-up open, Account DO account-auth-$tag)"
  echo "Next: cloudflared access login $public_url && apps/edge/scripts/verify-auth.sh <label>"
fi
