#!/usr/bin/env bash
# Basin Catalog（旧R2 Data Catalog）の設定を読むだけの確認（段階0の計画06a【本番】）。何も作らない・変えない。
#
#   set -a; source ~/.config/shirokumalh/basin.env; set +a
#   scripts/basin-probe.sh
#
# 必要な環境変数: SHIROKUMA_CATALOG_URI、SHIROKUMA_WAREHOUSE、SHIROKUMA_CATALOG_TOKEN。
# トークンは表示しない（curl には標準入力のヘッダーとして渡し、コマンドラインに出さない）。
set -euo pipefail
: "${SHIROKUMA_CATALOG_URI:?set SHIROKUMA_CATALOG_URI}"
: "${SHIROKUMA_WAREHOUSE:?set SHIROKUMA_WAREHOUSE}"
: "${SHIROKUMA_CATALOG_TOKEN:?set SHIROKUMA_CATALOG_TOKEN}"

base="${SHIROKUMA_CATALOG_URI%/}"
get() {
  printf 'Authorization: Bearer %s\n' "$SHIROKUMA_CATALOG_TOKEN" |
    curl -fsS -H @- "$base$1"
}

echo "== GET /v1/config?warehouse=…"
config="$(get "/v1/config?warehouse=$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1],safe=""))' "$SHIROKUMA_WAREHOUSE")")"
python3 - "$config" <<'EOF'
import json, sys
c = json.loads(sys.argv[1])
overrides = c.get("overrides", {})
defaults = c.get("defaults", {})
print("idempotency-key-lifetime:", c.get("idempotency-key-lifetime") or overrides.get("idempotency-key-lifetime") or defaults.get("idempotency-key-lifetime") or "(not advertised)")
print("prefix:", overrides.get("prefix") or defaults.get("prefix"))
endpoints = c.get("endpoints") or []
print(f"endpoints ({len(endpoints)}):")
for e in endpoints:
    print("  ", e)
wanted = ["POST /v1/{prefix}/namespaces/{namespace}/register", "POST /v1/{prefix}/namespaces/{namespace}/tables/{table}", "DELETE /v1/{prefix}/namespaces/{namespace}/tables/{table}"]
for w in wanted:
    print(("OK " if w in endpoints else "?? ") + w + ("" if endpoints else "  (endpoints not advertised)"))
# 資格情報や秘密に見えるキーは値を出さない
keys = sorted(set(overrides) | set(defaults))
print("config keys:", ", ".join(k for k in keys))
EOF
