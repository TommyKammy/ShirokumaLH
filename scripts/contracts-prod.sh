#!/usr/bin/env bash
# 計画09【本番】: 共通の契約テスト（tests/contracts）を、Cloudflare本番のWorkers版のエッジに流し、ネイティブ版の結果と
# 突き合わせる（docs/ops/production-09-contracts.md）。
#
#   SHIROKUMA_CONTRACT_SAVE=$PWD/target/contracts scripts/contracts.sh   # 先に、ローカルの両ターゲット（費用なし）
#   scripts/contracts-prod.sh [--tag T]                                   # 本番: デプロイ → 契約テスト → 突き合わせ → 閉じる
#
# - エッジは `deploy-measure.sh --placement near --tag <T> --signup` で開ける（Accessの後ろ、開発用の入口と登録を開ける。
#   本番の設定でのログインは計画08【本番】で確かめた。契約テストの利用者の結び付けは、開発用の入口でしかできない）。
#   Account DO は新しいインスタンス（`account-<T>-apac`）。`ENGINE_URL` は与えないので、SQLは apps/warehouse の
#   ContainerのDO（lite）でエンジンに届き、エンジンは Basin Catalog と R2 を使う（計画06cの secret）。
# - 終わったら（失敗しても）`deploy-measure.sh --close` で閉じ、Containerの稼働が0になるまで見届ける（最長5分）。
# - 契約テストが Basin Catalog に作った namespace とテーブルは残る。消すのは scripts/catalog-cleanup.py（--since は
#   この手順が表示する時刻）。消すのは開発者の了承の後。
# - 結果は target/contracts/<UTCの時刻>-production.json。Accessのトークンと秘密の値は表示しない。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

tag="c$(date -u +%Y%m%d)"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag) tag="$2"; shift 2 ;;
    *) echo "usage: $0 [--tag T]" >&2; exit 2 ;;
  esac
done

out="$root/target/contracts"
native="$out/native.json"
[[ -f "$native" ]] || { echo "missing $native: run SHIROKUMA_CONTRACT_SAVE=$out scripts/contracts.sh first" >&2; exit 1; }
ts="$(date -u +%Y%m%dT%H%M%SZ)"
started="$(date -u +%FT%TZ)"
result="$out/$ts-production.json"

close() {
  echo "== close"
  apps/edge/scripts/deploy-measure.sh --close 2>&1 | grep -E "Version ID|rror" || true
  echo "== wait for the warehouse Container to stop"
  for _ in $(seq 1 30); do
    live="$(cd apps/warehouse && npx wrangler containers list --json 2>/dev/null |
      python3 -c 'import json,sys; print(sum(int(c.get("instances") or 0) for c in json.load(sys.stdin)))' 2>/dev/null || echo "?")"
    if [[ "$live" == 0 ]]; then echo "live Container instances: 0"; break; fi
    sleep 10
  done
  [[ "$live" == 0 ]] || echo "warning: live Container instances are $live after 5 minutes: check the dashboard" >&2
  echo "catalog cleanup (after approval): scripts/catalog-cleanup.py --since $started"
}
trap close EXIT

echo "== deploy the edge (tag $tag, started $started)"
apps/edge/scripts/deploy-measure.sh --placement near --tag "$tag" --signup 2>&1 | grep -E "deployed:|rror"
url="$(sed -n 's/^SHIROKUMA_EDGE_URL=//p' "$HOME/.config/shirokumalh/edge.env" | head -1)"
[[ -n "$url" ]] || { echo "SHIROKUMA_EDGE_URL is not in ~/.config/shirokumalh/edge.env" >&2; exit 1; }

# workers.dev を開け直した直後は、Access がまだ Worker を見つけず、トークンが空になる（計画07・08【本番】）。
for _ in $(seq 1 30); do
  SHIROKUMA_ACCESS_TOKEN="$(cloudflared access token -app="$url" 2>/dev/null || true)"
  [[ -n "$SHIROKUMA_ACCESS_TOKEN" ]] && break
  sleep 10
done
[[ -n "$SHIROKUMA_ACCESS_TOKEN" ]] || { echo "no Access token (run: cloudflared access login $url)" >&2; exit 1; }
export SHIROKUMA_ACCESS_TOKEN

# デプロイし直した直後は旧版と新版の要求が混ざる（計画07【本番】）。開発用のセッション → USE ROLE が5回続けて通るまで待つ。
ready=0
code=000
for _ in $(seq 1 60); do
  code="$(SHIROKUMA_EDGE_URL="$url" python3 - <<'EOF'
import json, os, urllib.error, urllib.request
base, access = os.environ["SHIROKUMA_EDGE_URL"], os.environ["SHIROKUMA_ACCESS_TOKEN"]
def post(path, body, token=None):
    h = {"content-type": "application/json", "cf-access-token": access}
    if token: h["authorization"] = f"Bearer {token}"
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers=h, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.status, json.load(r)
try:
    _, s = post("/v1/sessions", {"user": "ADMIN"})
    print(post("/v1/sql", {"sql": "USE ROLE ACCOUNTADMIN"}, s["token"])[0])
except urllib.error.HTTPError as e:
    print(e.code)
except Exception:
    print("000")
EOF
)"
  if [[ "$code" == 200 ]]; then ready=$((ready + 1)); [[ $ready -ge 5 ]] && break; else ready=0; sleep 5; fi
done
[[ $ready -ge 5 ]] || { echo "the edge is not ready (last $code)" >&2; exit 1; }

echo "== contracts on production"
t0=$(date +%s)
status=0
SHIROKUMA_CONTRACT_URL="$url" SHIROKUMA_CONTRACT_OUT="$result" SHIROKUMA_CONTRACT_TIMEOUT_MS=900000 \
  pnpm --filter @shirokumalh/contracts test || status=$?
echo "contracts took $(( $(date +%s) - t0 ))s"

if [[ $status -eq 0 ]]; then
  echo "== compare with the native target"
  if diff -u "$native" "$result"; then
    echo "OK: production gave the same results as the native target ($(grep -c '"step"' "$result") steps)"
  else
    echo "NG: production differs from the native target" >&2
    status=1
  fi
fi
echo "result: $result"
exit $status
