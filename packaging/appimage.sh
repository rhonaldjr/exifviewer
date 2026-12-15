#!/usr/bin/env bash
# Build an AppImage from the staged tree.
#
#   packaging/appimage.sh <amd64|arm64> <root dir from stage.sh> <output .AppImage>
set -euo pipefail
arch="${1:?arch}"; root="${2:?root}"; out="${3:?output}"
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=versions.env
source "$here/versions.env"
id=io.github.rhonaldjr.SnapInfo
case "$arch" in
  amd64) a=x86_64;  tool_sha="$APPIMAGETOOL_SHA256_AMD64"; rt_sha="$APPIMAGE_RUNTIME_SHA256_AMD64" ;;
  arm64) a=aarch64; tool_sha="$APPIMAGETOOL_SHA256_ARM64"; rt_sha="$APPIMAGE_RUNTIME_SHA256_ARM64" ;;
  *) echo "unknown arch: $arch" >&2; exit 2 ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fetch() { # url sha256 dest
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c --quiet -
}
fetch "https://github.com/AppImage/appimagetool/releases/download/$APPIMAGETOOL_VERSION/appimagetool-$a.AppImage" \
  "$tool_sha" "$work/appimagetool"
fetch "https://github.com/AppImage/type2-runtime/releases/download/$APPIMAGE_RUNTIME_VERSION/runtime-$a" \
  "$rt_sha" "$work/runtime"
chmod +x "$work/appimagetool"

appdir="$work/SnapInfo.AppDir"
mkdir -p "$appdir"
cp -a "$root/usr" "$appdir/usr"
cp "$root/usr/share/applications/$id.desktop" "$appdir/$id.desktop"
cp "$root/usr/share/icons/hicolor/256x256/apps/$id.png" "$appdir/$id.png"
ln -s "$id.png" "$appdir/.DirIcon"
cat > "$appdir/AppRun" <<'RUN'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/snapinfo" "$@"
RUN
chmod 755 "$appdir/AppRun"

# Run appimagetool without FUSE (CI containers often lack it).
APPIMAGE_EXTRACT_AND_RUN=1 ARCH="$a" "$work/appimagetool" --no-appstream \
  --runtime-file "$work/runtime" "$appdir" "$out"
echo "built $out ($(du -h "$out" | cut -f1))"
