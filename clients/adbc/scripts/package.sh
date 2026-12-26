#!/bin/sh
# Build and package the standalone HTTPS ADBC driver.
# Usage: scripts/package.sh [output-dir] [install-prefix]
#   output-dir defaults to <clients/adbc>/dist
#   install-prefix defaults to /usr/local (used in the generated manifest)
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
OUT=${1:-"$ROOT/dist"}
PREFIX=${2:-/usr/local}

case "$(uname -s)" in
  Darwin)
    OS=macos
    LIB_NAME=libadbc_driver_shirokumalh.dylib
    ;;
  Linux)
    OS=linux
    LIB_NAME=libadbc_driver_shirokumalh.so
    ;;
  *)
    echo "unsupported OS for packaging: $(uname -s)" >&2
    exit 1
    ;;
esac

case "$(uname -m)" in
  arm64|aarch64)
    ARCH=arm64
    ;;
  x86_64|amd64)
    ARCH=amd64
    ;;
  *)
    echo "unsupported architecture for packaging: $(uname -m)" >&2
    exit 1
    ;;
esac

PLATFORM="${OS}_${ARCH}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)

cargo build --release --locked --manifest-path "$ROOT/Cargo.toml"
BUILT="$ROOT/target/release/$LIB_NAME"
if [ ! -f "$BUILT" ]; then
  echo "release library was not built: $BUILT" >&2
  exit 1
fi

mkdir -p "$OUT/lib" "$OUT/share"
cp "$BUILT" "$OUT/lib/$LIB_NAME"
cp "$ROOT/adbc_driver_shirokumalh.toml.example" "$OUT/share/adbc_driver_shirokumalh.toml.example"
cp "$ROOT/README.md" "$OUT/share/README.md"
cp "$ROOT/LICENSE" "$OUT/share/LICENSE"

INSTALLED="$PREFIX/lib/$LIB_NAME"
cat > "$OUT/share/adbc_driver_shirokumalh.toml" <<EOF
manifest_version = 1
name = "ShirokumaLH ADBC"
version = "$VERSION"
source = "https://github.com/TommyKammy/ShirokumaLH"

[Driver]
entrypoint = "AdbcDriverShirokumalhInit"
shared = { $PLATFORM = "$INSTALLED" }
EOF

if command -v shasum >/dev/null 2>&1; then
  (
    cd "$OUT"
    shasum -a 256 "lib/$LIB_NAME" "share/adbc_driver_shirokumalh.toml" \
      "share/README.md" "share/LICENSE" > SHA256SUMS
  )
else
  (
    cd "$OUT"
    sha256sum "lib/$LIB_NAME" "share/adbc_driver_shirokumalh.toml" \
      "share/README.md" "share/LICENSE" > SHA256SUMS
  )
fi

ARCHIVE="$OUT/shirokumalh-adbc-${VERSION}-${PLATFORM}.tar.gz"
tar -czf "$ARCHIVE" -C "$OUT" "lib/$LIB_NAME" share/adbc_driver_shirokumalh.toml \
  share/README.md share/LICENSE SHA256SUMS

echo "packaged: $OUT"
echo "library:  $OUT/lib/$LIB_NAME"
echo "manifest: $OUT/share/adbc_driver_shirokumalh.toml"
echo "archive:  $ARCHIVE"
