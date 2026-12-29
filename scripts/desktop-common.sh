# What the desktop builds in Go (build-desktop.sh) and in Rust
# (build-desktop-rust.sh) have in common. Sourced, with ROOT set.

# desktop_version: sets VERSION, NUMERIC_VERSION and COMMIT.
desktop_version() {
  VERSION="${VERSION:-$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null | sed 's/^v//' || echo 0.0.0)}"
  VERSION="${VERSION#v}"
  # Non-release builds (a branch name from workflow_dispatch, "dev", …) get a
  # version that package formats accept: 0.0.0-<name>.<short sha>.
  if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+ ]]; then
    VERSION="0.0.0-$(echo "$VERSION" | tr -c 'A-Za-z0-9.\n' '.' | sed 's/^\.*//;s/\.*$//').$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo 0)"
  fi
  # Installer metadata needs plain X.Y.Z; pre-release suffixes stay in file names and the window title.
  NUMERIC_VERSION="$(echo "$VERSION" | grep -oE '^[0-9]+\.[0-9]+\.[0-9]+')"
  # The commit is stamped too, so the "source" link in the UI leads to the
  # source this build was made from (AGPL).
  COMMIT="${COMMIT:-$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo "")}"
  echo "version $VERSION (package metadata $NUMERIC_VERSION)"
}

# package_linux BINARY BIN ASSET NAME: BINARY as .tar.gz, .deb and AppImage in
# $OUT. It is installed as BIN, listed in the menu as NAME, and the files are
# called ASSET-<version>-linux-x64.
package_linux() {
  local binary=$1 bin=$2 asset="$OUT/$3-$VERSION-linux-x64" name=$4
  local icon="$ROOT/go-server/build/linux/icon-512.png"
  local work="$ROOT/dist/linux-$bin"
  rm -rf "$work"
  mkdir -p "$work/tar"
  sed "s/^Name=.*/Name=$name/; s/^\(Exec\|Icon\|StartupWMClass\)=.*/\1=$bin/" \
    "$ROOT/go-server/build/linux/nats-explorer.desktop" >"$work/$bin.desktop"
  # tarball
  install -m 755 "$binary" "$work/tar/$bin"
  tar -C "$work/tar" -czf "$asset.tar.gz" "$bin"
  # .deb
  local deb="$work/deb"
  linux_tree "$deb"
  mkdir -p "$deb/DEBIAN"
  cat >"$deb/DEBIAN/control" <<CTRL
Package: $bin
Version: $VERSION
Section: net
Priority: optional
Architecture: amd64
Depends: libwebkit2gtk-4.1-0, libgtk-3-0
Maintainer: NATS Explorer contributors <noreply@example.invalid>
Homepage: https://github.com/blanpa/nats-explorer
Description: Desktop explorer for NATS
 Browse subjects, JetStream streams, Key-Value and Object Stores, micro
 services and server monitoring of NATS servers, clusters and leaf nodes.
CTRL
  dpkg-deb --build --root-owner-group "$deb" "$asset.deb"
  # AppImage
  local appdir="$work/AppDir"
  linux_tree "$appdir"
  cp "$work/$bin.desktop" "$appdir/"
  cp "$icon" "$appdir/$bin.png"
  ln -sf "usr/bin/$bin" "$appdir/AppRun"
  ln -sf "$bin.png" "$appdir/.DirIcon"
  # The pinned runtime from scripts/fetch-appimagetool.sh, when it lies next
  # to appimagetool; otherwise appimagetool downloads the newest itself.
  local runtime="${APPIMAGE_RUNTIME:-$(dirname "$(command -v appimagetool)")/appimage-runtime-x86_64}"
  local runtime_arg=()
  if [ -f "$runtime" ]; then
    runtime_arg=(--runtime-file "$runtime")
  else
    echo "no pinned AppImage runtime at $runtime: appimagetool downloads one (see scripts/fetch-appimagetool.sh)" >&2
  fi
  APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 appimagetool --no-appstream "${runtime_arg[@]}" "$appdir" "$asset.AppImage"
}

# linux_tree DIR: the files below /usr, with the names of package_linux.
linux_tree() {
  mkdir -p "$1/usr/bin" "$1/usr/share/applications" "$1/usr/share/icons/hicolor/512x512/apps"
  install -m 755 "$binary" "$1/usr/bin/$bin"
  cp "$work/$bin.desktop" "$1/usr/share/applications/"
  cp "$icon" "$1/usr/share/icons/hicolor/512x512/apps/$bin.png"
}

# package_macos APPBUNDLE ASSET NAME: the bundle as .dmg and .zip in $OUT.
package_macos() {
  local bundle=$1 asset="$OUT/$2-$VERSION-macos-universal" name=$3
  [ -d "$bundle" ] || { echo "no .app produced" >&2; exit 1; }
  ls "$bundle/Contents/MacOS"
  # Ad-hoc signature so the bundle is not reported as damaged; users still need right-click > Open (unsigned).
  codesign --force --deep --sign - "$bundle"
  local stage="$ROOT/dist/dmg"
  rm -rf "$stage"
  mkdir -p "$stage"
  cp -R "$bundle" "$stage/"
  ln -s /Applications "$stage/Applications"
  hdiutil create -volname "$name" -srcfolder "$stage" -ov -format UDZO "$asset.dmg"
  (cd "$(dirname "$bundle")" && zip -qry "$asset.zip" "$(basename "$bundle")")
}

# zip_windows EXE ASSET: the portable zip in $OUT.
zip_windows() {
  local zip="$OUT/$2-$VERSION-windows-x64.zip"
  # Git Bash on the Windows runner has no zip; 7-Zip is always there.
  if command -v zip >/dev/null; then
    (cd "$(dirname "$1")" && zip -q "$zip" "$(basename "$1")")
  else
    (cd "$(dirname "$1")" && 7z a -tzip -bso0 -bsp0 "$zip" "$(basename "$1")")
  fi
}
