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
#   閉じるデプロイが失敗したときは、エッジが開いたまま（開発用の入口と登録が開いている）と表示し、0以外で終わる。
# - 契約テストが Basin Catalog に作った namespace とテーブルは残る。エッジが作る namespace の名前（`d_<ID>`）からは
#   作った時刻が分からないので、実行の前後の namespace の一覧の差を target/contracts/<時刻>-namespaces.txt に残し、
#   消すコマンド（scripts/catalog-cleanup.py --namespace ...）を表示する。消すのは開発者の了承の後。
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
created="$out/$ts-namespaces.txt"
before="$(mktemp)"
baseline=false   # 実行の前の一覧が取れたときだけ、差を「この回が作った」とする

namespaces() { ( set -a; source "$HOME/.config/shirokumalh/basin.env"; set +a; python3 scripts/catalog-cleanup.py --list-namespaces ); }

close() {
  local ok=true
  echo "== close"
  apps/edge/scripts/deploy-measure.sh --close >"$out/$ts-close.log" 2>&1 || ok=false
  grep -E "Version ID|rror" "$out/$ts-close.log" || true
  if ! $ok; then
    echo "ERROR: closing the edge failed: workers.dev may still be open with development sessions and sign-up." >&2
    echo "       run apps/edge/scripts/deploy-measure.sh --close again (log: $out/$ts-close.log)" >&2
  fi
  echo "== wait for the warehouse Container to stop"
  for _ in $(seq 1 30); do
    live="$(cd apps/warehouse && npx wrangler containers list --json 2>/dev/null |
      python3 -c 'import json,sys; print(sum(int(c.get("instances") or 0) for c in json.load(sys.stdin)))' 2>/dev/null || echo "?")"
    if [[ "$live" == 0 ]]; then echo "live Container instances: 0"; break; fi
    sleep 10
  done
  [[ "$live" == 0 ]] || echo "warning: live Container instances are $live after 5 minutes: check the dashboard" >&2
  echo "== namespaces created by this run"
  if ! $baseline; then
    echo "warning: the namespace list before the run is missing; this run's namespaces are not recorded" >&2
  elif namespaces 2>/dev/null | sort >"$before.after"; then
    comm -13 "$before" "$before.after" >"$created"
    cat "$created"
    if [[ -s "$created" ]]; then
      echo "catalog cleanup (after approval): scripts/catalog-cleanup.py$(sed 's/^/ --namespace /' "$created" | tr -d '\n')"
    else
      echo "(none)"
    fi
  else
    echo "warning: could not list the namespaces; this run's namespaces are not recorded" >&2
  fi
  rm -f "$before" "$before.after"
  $ok
}
on_exit() {
  local rc=$?
  close || { [[ $rc -eq 0 ]] && rc=1; }
  exit "$rc"
}
trap on_exit EXIT

mkdir -p "$out"
namespaces | sort >"$before" || { echo "could not list the catalog's namespaces (basin.env)" >&2; exit 1; }
baseline=true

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
import json, os, sys, urllib.error, urllib.request
base, access = os.environ["SHIROKUMA_EDGE_URL"], os.environ["SHIROKUMA_ACCESS_TOKEN"]
def post(path, body, token=None):
    # urllib の既定の User-Agent は Cloudflare に403で止められる（2026-12-04）。
    h = {"content-type": "application/json", "cf-access-token": access, "user-agent": "shirokumalh-contracts"}
    if token: h["authorization"] = f"Bearer {token}"
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers=h, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.status, json.load(r)
try:
    _, s = post("/v1/sessions", {"user": "ADMIN"})
    print(post("/v1/sql", {"sql": "USE ROLE ACCOUNTADMIN"}, s["token"])[0])
except urllib.error.HTTPError as e:
    print(e.code)
    print(f"{e.code}: {e.read()[:200]!r}", file=sys.stderr)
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
