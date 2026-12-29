#!/usr/bin/env bash
# Builds the desktop app for the current platform (or cross-compiles Windows)
# and packages it the way the release workflow does.
#
#   scripts/build-desktop.sh linux      -> dist/desktop/*.AppImage, *.deb, *.tar.gz
#   scripts/build-desktop.sh windows    -> dist/desktop/*-setup.exe (needs makensis), *.zip
#   scripts/build-desktop.sh macos      -> dist/desktop/*.dmg (macOS only)
#   scripts/build-desktop.sh --docker linux|windows   run the Linux/Windows build in the builder image
#
# Expects client/dist to exist (bun run --filter client build). VERSION defaults to
# the last git tag; set VERSION=1.2.3 to override.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${1:-linux}"

if [ "$TARGET" = "--docker" ]; then
  shift
  docker build -t nats-explorer-desktop-builder -f "$ROOT/scripts/desktop-builder.Dockerfile" "$ROOT/scripts"
  exec docker run --rm -v "$ROOT:/src" -w /src -e VERSION="${VERSION:-}" nats-explorer-desktop-builder scripts/build-desktop.sh "${1:-linux}"
fi

. "$ROOT/scripts/desktop-common.sh"
desktop_version
APP="NATS Explorer"
BIN=nats-explorer
OUT="$ROOT/dist/desktop"
LDFLAGS="-s -w -X main.version=$VERSION -X main.commit=$COMMIT"
mkdir -p "$OUT"

# Installer metadata (NSIS version info, Info.plist) comes from wails.json; stamp the version there for this build.
WAILS_JSON="$ROOT/go-server/wails.json"
cp "$WAILS_JSON" "$WAILS_JSON.orig"
trap 'mv "$WAILS_JSON.orig" "$WAILS_JSON"' EXIT
sed -i.bak "s/\"productVersion\": \"[^\"]*\"/\"productVersion\": \"$NUMERIC_VERSION\"/" "$WAILS_JSON" && rm -f "$WAILS_JSON.bak"

[ -d "$ROOT/client/dist" ] || { echo "client/dist missing: run bun run --filter client build first" >&2; exit 1; }
rm -rf "$ROOT/go-server/frontend/dist"
mkdir -p "$ROOT/go-server/frontend"
cp -r "$ROOT/client/dist" "$ROOT/go-server/frontend/dist"

cd "$ROOT/go-server"
wails_build() {
  # -s: frontend is prebuilt; -skipbindings: the app exposes no Go bindings, the UI talks HTTP/WS.
  wails build -s -skipbindings -clean -trimpath -tags desktop -ldflags "$LDFLAGS" "$@"
}

case "$TARGET" in
  linux)
    # Ubuntu 24.04 and the GitHub runner ship webkit2gtk 4.1; Wails defaults to 4.0 without this tag.
    wails_build -platform linux/amd64 -tags desktop,webkit2_41 -o "$BIN"
    BINARY="build/bin/$BIN"
    file "$BINARY"
    package_linux "$BINARY" "$BIN" nats-explorer-desktop "$APP"
    ;;
  windows)
    # Cross-compiles from Linux too (no CGO on Windows). -nsis needs makensis on PATH.
    NSIS=""
    command -v makensis >/dev/null && NSIS="-nsis"
    wails_build -platform windows/amd64 -o "$BIN.exe" -webview2 download $NSIS
    zip_windows "build/bin/$BIN.exe" nats-explorer-desktop
    if [ -n "$NSIS" ]; then
      mv build/bin/*-installer.exe "$OUT/nats-explorer-desktop-$VERSION-windows-x64-setup.exe"
    else
      echo "makensis not found: installer skipped, portable zip only" >&2
    fi
    ;;
  macos)
    wails_build -platform darwin/universal
    package_macos "$(ls -d build/bin/*.app | head -1)" nats-explorer-desktop "$APP"
    ;;
  *)
    echo "unknown target $TARGET" >&2; exit 2;;
esac
ls -la "$OUT"
