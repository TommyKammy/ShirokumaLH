#!/usr/bin/env bash
# 1A-11 のローカル OIDC 結合試験。実在の発行者との本番接続は別途確認する。
set -euo pipefail
cd "$(dirname "$0")/.."
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# 試験した版に固定し、利用者の GOBIN にはインストールしない。
GOBIN="$work" go install github.com/ssojet/mock-idp@v0.1.1-0.20261022090552-2f03e2b377d7
apps/edge/scripts/build-core.sh
pnpm --filter @shirokumalh/edge build:node

# Wrangler に既存の .dev.vars やローカル D1 を読ませない。
mkdir "$work/edge"
cp -R apps/edge/{src,wasm,migrations,wrangler.jsonc,package.json} "$work/edge/"
ln -s "$PWD/apps/edge/node_modules" "$work/edge/node_modules"
node apps/web/test/mock-idp.mjs "$work"
