#!/usr/bin/env bash
# Build only from explicit artifacts. Never copy local .env, .dev.vars or data into the image.
set -euo pipefail
cd "$(dirname "$0")/../.."
tag=${1:-shirokumalh-native:local}
mkdir -p target
stage=$(mktemp -d target/native.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
if [[ ${2:-} != --built ]]; then
  apps/edge/scripts/build-core.sh
  apps/warehouse/scripts/build-engine.sh
fi
pnpm --filter @shirokumalh/web build
pnpm --dir apps/edge exec esbuild src/node/server.ts --bundle --platform=node --target=node24 --format=esm \
  --banner:js='import{createRequire as nodeRequire}from"node:module";const require=nodeRequire(import.meta.url);' \
  --outfile="../../$stage/apps/edge/dist/node-server.mjs"
mkdir -p "$stage/apps/edge/wasm" "$stage/apps/web"
cp apps/edge/wasm/core.wasm "$stage/apps/edge/wasm/"
cp -R apps/edge/migrations "$stage/apps/edge/"
cp -R apps/web/dist "$stage/apps/web/"
cp apps/warehouse/container/shirokuma-server "$stage/"
cp deploy/native/Dockerfile "$stage/"
# The container runs as node. A restrictive host umask must not hide the
# bundled application from that user. The private staging root stays 0700.
chmod -R a+rX "$stage/apps"
docker build -t "$tag" "$stage"
