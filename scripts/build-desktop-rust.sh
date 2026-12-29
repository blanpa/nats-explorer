#!/usr/bin/env bash
# Builds the desktop app of the Rust server for the current platform and
# packages it like the one in Go (build-desktop.sh).
#
#   scripts/build-desktop-rust.sh linux      -> dist/desktop/*.AppImage, *.deb, *.tar.gz
#   scripts/build-desktop-rust.sh windows    -> dist/desktop/*-setup.exe, *.zip (Windows only)
#   scripts/build-desktop-rust.sh macos      -> dist/desktop/*.dmg, *.zip (macOS only)
#   scripts/build-desktop-rust.sh --docker linux   run the Linux build in the builder image
#
# Expects client/dist to exist (bun run --filter client build). VERSION defaults
# to the last git tag. Windows and macOS need Node for the Tauri CLI.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${1:-linux}"
TAURI_CLI=@tauri-apps/cli@2.12.6

if [ "$TARGET" = "--docker" ]; then
  docker build -t nats-explorer-desktop-builder -f "$ROOT/scripts/desktop-builder.Dockerfile" "$ROOT/scripts"
  exec docker run --rm -v "$ROOT:/src" -w /src -e VERSION="${VERSION:-}" nats-explorer-desktop-builder scripts/build-desktop-rust.sh "${2:-linux}"
fi

. "$ROOT/scripts/desktop-common.sh"
desktop_version
APP="NATS Explorer Rust"
BIN=nats-explorer-rust
ASSET=nats-explorer-rust-desktop
OUT="$ROOT/dist/desktop"
mkdir -p "$OUT"
[ -d "$ROOT/client/dist" ] || { echo "client/dist missing: run bun run --filter client build first" >&2; exit 1; }
export NE_VERSION="$VERSION" NE_COMMIT="$COMMIT"

cd "$ROOT/rust-server"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
tauri_build() {
  npx --yes "$TAURI_CLI" build --features desktop --config "{\"version\":\"$NUMERIC_VERSION\"}" "$@" -- --locked
}

case "$TARGET" in
  linux)
    cargo build --release --locked --features desktop,tauri/custom-protocol
    package_linux "$TARGET_DIR/release/nats-explorer" "$BIN" "$ASSET" "$APP"
    ;;
  windows)
    tauri_build --bundles nsis
    zip_windows "$TARGET_DIR/release/$BIN.exe" "$ASSET"
    mv "$TARGET_DIR"/release/bundle/nsis/*-setup.exe "$OUT/$ASSET-$VERSION-windows-x64-setup.exe"
    ;;
  macos)
    rustup target add x86_64-apple-darwin aarch64-apple-darwin
    tauri_build --target universal-apple-darwin --bundles app
    package_macos "$TARGET_DIR/universal-apple-darwin/release/bundle/macos/$APP.app" "$ASSET" "$APP"
    ;;
  *)
    echo "unknown target $TARGET" >&2; exit 2;;
esac
ls -la "$OUT"
