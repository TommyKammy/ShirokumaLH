#!/usr/bin/env bash
# musl 用の静的エンジンを共有キャッシュするためのキーを計算する。
# OS・アーキテクチャ・ランナーイメージ系統・Rust/Cargo の版・対象パスとキー計算スクリプト自身の内容（パスを含む）を束ねる。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

os="$(uname -s)"
arch="$(uname -m)"
image_family="${ImageOS:-unknown}"
rustc_version="$(rustc -vV)"
cargo_version="$(cargo --version)"
tree="$(git ls-tree -r HEAD -- Cargo.toml Cargo.lock rust-toolchain.toml .cargo crates apps/warehouse/scripts/build-engine.sh scripts/ci-engine-key.sh .github/workflows/ci.yml)"
if [[ -z "$tree" ]]; then
  echo "NG: git ls-tree returned no entries for CI engine cache key" >&2
  exit 1
fi

digest() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 | awk '{print $1}'
  else
    openssl dgst -sha256 | awk '{print $NF}'
  fi
}

hash="$(
  {
    printf 'os=%s\n' "$os"
    printf 'arch=%s\n' "$arch"
    printf 'image_family=%s\n' "$image_family"
    printf 'rustc:\n%s\n' "$rustc_version"
    printf 'cargo:\n%s\n' "$cargo_version"
    printf 'tree:\n%s\n' "$tree"
  } | digest
)"
if [[ ! "$hash" =~ ^[0-9a-f]{64}$ ]]; then
  echo "NG: failed to compute CI engine cache key" >&2
  exit 1
fi
safe_family="${image_family//[^A-Za-z0-9._-]/_}"
printf 'shirokuma-musl-%s-%s\n' "$safe_family" "$hash"
