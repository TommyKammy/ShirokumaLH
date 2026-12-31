#!/usr/bin/env bash
# Package only reviewed, committed sources. Never upload or tag the result.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(git rev-parse --show-toplevel)" == "$(pwd -P)" ]] || exit 2
rev=$(git rev-parse --verify HEAD)
name=ShirokumaLH-${rev:0:12}
out=target/preview
[[ ! -L target && ! -L "$out" ]] || exit 2
mkdir -p "$out"
stage=$(mktemp -d "$out/pack.XXXXXXXX")
cleanup() {
  trap '' INT TERM
  rm -rf "$stage"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
git archive --format=tar.gz --prefix="$name/" -o "$stage/$name.tar.gz" "$rev" -- \
  .cargo .gitignore Cargo.lock Cargo.toml LICENSE Makefile README.md apps clients \
  crates deploy docs native package.json pnpm-lock.yaml pnpm-workspace.yaml \
  rust-toolchain.toml samples scripts tests tools tsconfig.base.json \
  ':(exclude,glob)docs/measurements/**/*.png'
(
  cd "$stage"
  tar tzf "$name.tar.gz" > "$name.files"
  if grep -Ei '/(node_modules|target|\.git|\.venv|__pycache__)/|/(\.env|\.dev\.vars)(\.|$)|\.(parquet|wasm|db|sqlite|pem|key|log|pyc|whl)$' "$name.files"; then
    echo 'Unexpected generated or private file in source archive' >&2
    exit 1
  fi
  for path in LICENSE Cargo.lock pnpm-lock.yaml samples/quickstart/locks/compose.yaml scripts/preview-check.sh; do
    grep -Fxq "$name/$path" "$name.files"
  done
  shasum -a 256 "$name.tar.gz" > "$name.sha256"
)
python3 -B scripts/test_preview.py "$stage/$name.tar.gz"
mv "$stage/$name".* "$out/"
echo "$out/$name.tar.gz ($rev)"
