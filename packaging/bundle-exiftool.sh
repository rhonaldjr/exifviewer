#!/usr/bin/env bash
# Assemble the ExifTool + Perl bundle shipped inside SnapInfo packages.
#
#   packaging/bundle-exiftool.sh <amd64|arm64> <output dir>
#
# The output dir becomes .../lib/snapinfo and will contain:
#   perl/       relocatable Perl runtime (skaji/relocatable-perl)
#   exiftool/   ExifTool script + lib/
#   LICENSES/   licence texts
# Every download is verified against the SHA-256 pinned in versions.env.
set -euo pipefail

arch="${1:?usage: $0 <amd64|arm64> <output dir>}"
out="${2:?usage: $0 <amd64|arm64> <output dir>}"
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=versions.env
source "$here/versions.env"

case "$arch" in
  amd64) perl_url="$PERL_URL_AMD64"; perl_sha="$PERL_SHA256_AMD64" ;;
  arm64) perl_url="$PERL_URL_ARM64"; perl_sha="$PERL_SHA256_ARM64" ;;
  *) echo "unknown arch: $arch" >&2; exit 2 ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fetch() { # url sha256 dest
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$3" "$1"
  echo "$2  $3" | sha256sum -c --quiet -
}

fetch "$perl_url" "$perl_sha" "$work/perl.tar.xz"
fetch "$EXIFTOOL_URL" "$EXIFTOOL_SHA256" "$work/exiftool.tar.gz"

rm -rf "$out"
mkdir -p "$out/exiftool" "$out/LICENSES" "$work/x"

# Perl runtime, trimmed to what is needed to *run* scripts: no docs,
# developer tools, C headers or static libraries.
tar -xJf "$work/perl.tar.xz" -C "$work/x"
mv "$work/x/perl-linux-$arch" "$out/perl"
rm -rf "$out/perl/man" "$out/perl/lib/perl5/pod"
find "$out/perl/bin" -mindepth 1 ! -name perl -delete
find "$out/perl" \( -name '*.pod' -o -name '*.a' -o -name '*.h' -o -name '.packlist' \) -delete
find "$out/perl" -type d -name CORE -prune -exec rm -rf {} +

# ExifTool: only the program, its library and documentation of licence.
tar -xzf "$work/exiftool.tar.gz" -C "$work/x"
src="$work/x/exiftool-$EXIFTOOL_VERSION"
cp "$src/exiftool" "$out/exiftool/exiftool"
cp -r "$src/lib" "$out/exiftool/lib"
cp "$src/README" "$out/exiftool/README"

cat > "$out/LICENSES/README" <<TXT
SnapInfo bundles third-party software in this directory:

* ExifTool $EXIFTOOL_VERSION by Phil Harvey - https://exiftool.org
  "This is free software; you can redistribute it and/or modify it under
  the same terms as Perl itself." (see exiftool/README)

* Perl $PERL_VERSION (relocatable build by Shoichi Kaji,
  https://github.com/skaji/relocatable-perl), distributed under the
  Artistic License or the GNU General Public License, at your option:
  https://dev.perl.org/licenses/
TXT

chmod -R u+rwX,go+rX,go-w "$out"

# Smoke test: the bundle must run on its own with an empty environment and
# decode maker notes of ExifTool's own FujiFilm sample image.
ver="$(env -i "$out/perl/bin/perl" "$out/exiftool/exiftool" -config '' -ver)"
[ "$ver" = "$EXIFTOOL_VERSION" ] || { echo "bundle smoke test failed: '$ver'" >&2; exit 1; }
json="$(env -i "$out/perl/bin/perl" "$out/exiftool/exiftool" -config '' -json -G1 -a -s \
  "$src/t/images/FujiFilm.jpg")"
grep -q '"FujiFilm:' <<<"$json" || { echo "bundle smoke test failed: $json" >&2; exit 1; }
echo "ExifTool $ver + Perl $PERL_VERSION bundled in $out ($(du -sh "$out" | cut -f1))"
