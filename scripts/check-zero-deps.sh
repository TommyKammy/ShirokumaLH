#!/usr/bin/env bash
# ゼロ依存の境界を検査する（ADR-0001 §3、段階0の計画01）。
#   - shirokuma-core: 依存（通常・開発・ビルド）が0個
#   - shirokuma-application: 依存は shirokuma-core だけ
#   - 両方: src/ の中で `extern crate std` を使わない（no_std を崩さない）
set -euo pipefail
cd "$(dirname "$0")/.."

meta="$(cargo metadata --format-version 1 --no-deps)"
fail=0

check() {
  local pkg="$1" allowed="$2"
  local deps
  deps="$(jq -r --arg p "$pkg" '.packages[] | select(.name == $p) | .dependencies[].name' <<<"$meta" | sort -u)"
  local bad
  bad="$(comm -23 <(printf '%s\n' "$deps" | sed '/^$/d') <(printf '%s\n' $allowed | sort -u))"
  if [[ -n "$bad" ]]; then
    echo "NG: $pkg に許されていない依存があります:" >&2
    printf '  - %s\n' $bad >&2
    fail=1
  else
    echo "OK: $pkg の依存（${deps:-なし}）"
  fi
}

check shirokuma-core ""
check shirokuma-application "shirokuma-core"

for dir in crates/core/src crates/application/src; do
  # 行頭に固定しない: `pub extern crate std;`、`pub(crate) extern crate std as s;`、
  # `#[macro_use] extern crate std;` など、可視性や属性が前に付く宣言も見逃さない。
  # コメントの中の記述にも反応するが、境界を緩めるより安全側に倒す。
  if grep -rnE '(^|[^[:alnum:]_])extern[[:space:]]+crate[[:space:]]+std([^[:alnum:]_]|$)' "$dir"; then
    echo "NG: $dir で extern crate std を使っています（テストは tests/ に置く）" >&2
    fail=1
  fi
  if ! grep -q '^#!\[no_std\]' "$dir/lib.rs"; then
    echo "NG: $dir/lib.rs に #![no_std] がありません" >&2
    fail=1
  fi
done

exit "$fail"
