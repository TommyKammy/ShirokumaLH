#!/usr/bin/env bash
# エンジンのサーバーを x86_64-unknown-linux-musl に静的リンクし、container/ に置く（計画06b）。
# 要: zig と cargo-zigbuild（brew install zig cargo-zigbuild）、rustup target add x86_64-unknown-linux-musl
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
root="$(cd "$here/../.." && pwd)"
target=x86_64-unknown-linux-musl
cd "$root"
cargo zigbuild --profile container --target "$target" -p shirokuma-server
install -m 0755 "target/$target/container/shirokuma-server" "$here/container/shirokuma-server"
ls -l "$here/container/shirokuma-server"
