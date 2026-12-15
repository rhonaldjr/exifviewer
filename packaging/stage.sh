#!/usr/bin/env bash
# Lay out the installed file tree used by every package format.
#
#   packaging/stage.sh <amd64|arm64> <snapinfo binary> <root dir>
set -euo pipefail
arch="${1:?arch}"; bin="${2:?binary}"; root="${3:?root dir}"
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(dirname "$here")"
id=io.github.rhonaldjr.SnapInfo

rm -rf "$root"
install -Dm755 "$bin" "$root/usr/bin/snapinfo"
"$here/bundle-exiftool.sh" "$arch" "$root/usr/lib/snapinfo"
install -Dm644 "$here/linux/$id.desktop" "$root/usr/share/applications/$id.desktop"
install -Dm644 "$here/linux/$id.metainfo.xml" "$root/usr/share/metainfo/$id.metainfo.xml"
for s in 16 32 48 64 128 256 512; do
  install -Dm644 "$repo/assets/snapinfo-$s.png" "$root/usr/share/icons/hicolor/${s}x${s}/apps/$id.png"
done
install -Dm644 "$repo/assets/snapinfo.svg" "$root/usr/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 "$repo/README.md" "$root/usr/share/doc/snapinfo/README.md"
install -Dm644 "$repo/LICENSE" "$root/usr/share/doc/snapinfo/LICENSE"
echo "staged $(du -sh "$root" | cut -f1) in $root"
