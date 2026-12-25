#!/usr/bin/env bash
# Disposable projects only. Supply LH_PREVIOUS_IMAGE to rehearse an actual upgrade.
set -euo pipefail
cd "$(dirname "$0")/../.."
sh deploy/native/test-setup-bucket.sh
mkdir -p target
root=$(mktemp -d "$PWD/target/rehearsal.XXXXXXXX")
export LH_IMAGE=${LH_IMAGE:-shirokumalh-native:local}
export LH_PORT=${LH_PORT:-19879}
export PUBLIC_URL=http://localhost:$LH_PORT OIDC_ISSUER=http://localhost:18090
export OIDC_CLIENT_ID=contracts FIRST_ADMIN_SUBJECT=owner
unset OIDC_CLIENT_SECRET
cleanup() {
  local status=$? instance project
  if (( status != 0 )); then
    for instance in source restored; do
      [[ -f $root/$instance/project ]] || continue
      project=$(cat "$root/$instance/project")
      [[ $project =~ ^lh-[0-9a-f]{20}$ ]] || continue
      if docker inspect "$project-create-bucket-1" >/dev/null 2>&1; then
        echo "--- $instance create-bucket logs (tail 50) ---" >&2
        docker logs --tail 50 "$project-create-bucket-1" 2>&1 | sed 's/^/[create-bucket] /' >&2 || true
      fi
    done
  fi
  for instance in source restored; do
    [[ -f $root/$instance/project ]] || continue
    project=$(cat "$root/$instance/project")
    [[ $project =~ ^lh-[0-9a-f]{20}$ ]] || exit 1
    # Only volumes and containers created by this invocation.
    docker ps -aq --filter "label=com.docker.compose.project=$project" | while read -r id; do
      docker rm -f "$id" >/dev/null
    done
    docker volume ls -q --filter "label=com.docker.compose.project=$project" | while read -r id; do
      docker volume rm "$id" >/dev/null
    done
    docker network ls -q --filter "label=com.docker.compose.project=$project" | while read -r id; do
      docker network rm "$id" >/dev/null
    done
  done
  rm -rf "$root"
}
trap cleanup EXIT
stack() { node deploy/native/stack.mjs "$@"; }
probe() {
  local project
  project=$(cat "$root/$1/project")
  test "$(docker exec "$project-seaweedfs-1" stat -c '%a:%U' /run/lake/s3.json)" = "400:seaweed"
  export TEST_EDGE="$project-edge-1"
  docker cp tests/contracts/oidc-issuer.mjs "$TEST_EDGE:/tmp/issuer.mjs"
  docker exec -d "$TEST_EDGE" node /tmp/issuer.mjs
  for i in {1..30}; do
    docker exec "$TEST_EDGE" wget -qO /dev/null http://127.0.0.1:18090/.well-known/openid-configuration 2>/dev/null && break
    sleep 1
  done
  docker exec "$TEST_EDGE" wget -qO /dev/null http://127.0.0.1:18090/.well-known/openid-configuration
  node apps/edge/dist/deploy-probe.mjs "$2" "$PUBLIC_URL" "$root/session.json"
}
pnpm --dir apps/edge exec esbuild test/deploy-probe.mjs --bundle --platform=node --format=esm --packages=external --outfile=dist/deploy-probe.mjs
stack init "$root/source"
LH_IMAGE=${LH_PREVIOUS_IMAGE:-$LH_IMAGE} stack up "$root/source"
probe source seed
stack backup "$root/source" "$root/cold" "$root/key"
stack up "$root/source"
probe source check
stack stop "$root/source"
if stack restore "$root/source" "$root/cold" "$root/key" 2>/dev/null; then exit 1; fi
cp "$root/cold" "$root/broken"
printf 'x' >> "$root/broken"
if stack restore "$root/rejected" "$root/broken" "$root/key" 2>/dev/null; then exit 1; fi
test -e "$root/rejected/RESTORING"
if stack up "$root/rejected" 2>/dev/null; then exit 1; fi
echo "OK refused overwrite, corrupt archive and incomplete restore"
stack restore "$root/restored" "$root/cold" "$root/key"
stack up "$root/restored"
probe restored restore
