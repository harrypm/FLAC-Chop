#!/usr/bin/env bash
# Build a self-contained .deb from a deployed FLAC-Chop AppDir.
#
# The AppDir that linuxdeploy fills for the AppImage is relocatable: every
# executable and library carries RUNPATH $ORIGIN/../lib and Qt finds its
# plugins through usr/bin/qt.conf. This script installs that same tree under
# /opt/flac-chop, so the .deb carries its own Qt6, its own FLAC-capable SoX
# and the ld-compress-ng CLI — exactly the binaries the AppImage ships and
# CI tests. It does NOT depend on the distribution's Qt6 or sox packages,
# which is what lets one .deb install on every current Debian, Ubuntu and
# Mint release instead of one per distribution version.
#
# What it does depend on is the short list of host libraries an AppImage
# never bundles (libc, libGL/EGL, X11/xcb, fontconfig, freetype, …).
# dpkg-shlibdeps works that list out from the binaries themselves.
#
# Layout:
#   /opt/flac-chop/{bin,lib,plugins,share}   the AppDir's usr/ tree
#   /usr/bin/flac-chop                       -> /opt/flac-chop/bin/flac-chop
#   /usr/share/applications/flac-chop.desktop
#   /usr/share/icons/hicolor/<N>x<N>/apps/flac-chop.png
#
# The symlink is enough: the core looks for sox / ld-compress-ng beside the
# real executable (/proc/self/exe), and so do the RUNPATH and qt.conf.
#
# Usage: scripts/build-deb.sh <AppDir> <version> <deb-arch> <output.deb>
#   <version>   release tag or git-describe string (v1.2.0, v1.2.0-3-gabc…)
#   <deb-arch>  amd64 | arm64
#
# This file must keep LF line endings (.gitattributes pins *.sh).
set -euo pipefail

APPDIR="${1:?usage: build-deb.sh <AppDir> <version> <deb-arch> <output.deb>}"
RAW_VERSION="${2:?missing version}"
DEB_ARCH="${3:?missing deb arch (amd64|arm64)}"
OUTPUT="${4:?missing output .deb path}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APPDIR="$(cd "$APPDIR" && pwd)"
mkdir -p "$(dirname "$OUTPUT")"
OUTPUT="$(cd "$(dirname "$OUTPUT")" && pwd)/$(basename "$OUTPUT")"

for bin in flac-chop sox ld-compress-ng; do
  if [ ! -x "$APPDIR/usr/bin/$bin" ]; then
    echo "error: $APPDIR/usr/bin/$bin is missing — pass the AppDir linuxdeploy filled" >&2
    exit 1
  fi
done
if [ ! -d "$APPDIR/usr/lib" ] || [ ! -f "$APPDIR/usr/bin/qt.conf" ]; then
  echo "error: $APPDIR is not a deployed AppDir (no usr/lib or usr/bin/qt.conf)" >&2
  exit 1
fi

# Debian versions must start with a digit and hold only [A-Za-z0-9.+~-].
DEB_VERSION="${RAW_VERSION#v}"
DEB_VERSION="$(printf '%s' "$DEB_VERSION" | tr -c 'A-Za-z0-9.+~-' '.')"
case "$DEB_VERSION" in
  [0-9]*) ;;
  *) DEB_VERSION="0~${DEB_VERSION}" ;;
esac

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
# dpkg-shlibdeps treats libraries under debian/<package>/ as the package's
# own, so the staging root lives there.
ROOT="$WORK/debian/flac-chop"
OPT="$ROOT/opt/flac-chop"
mkdir -p "$OPT" "$ROOT/usr/bin" "$ROOT/usr/share/applications" "$ROOT/DEBIAN"

cp -a "$APPDIR/usr/." "$OPT/"
# The menu entry and icons are installed system-wide below; the copies
# linuxdeploy left inside the tree would only be dead weight.
rm -rf "$OPT/share/applications" "$OPT/share/icons" "$OPT/share/pixmaps"
rmdir "$OPT/share" 2>/dev/null || true

ln -s /opt/flac-chop/bin/flac-chop "$ROOT/usr/bin/flac-chop"

# Same entry as the AppImage's, plus %f so "Open with" hands over a file
# (a single path argument is a GUI launch — see gui/main.cpp).
sed 's|^Exec=.*|Exec=flac-chop %f|' "$REPO_ROOT/assets/appimage/flac-chop.desktop" \
  > "$ROOT/usr/share/applications/flac-chop.desktop"
grep -q '^Exec=flac-chop %f$' "$ROOT/usr/share/applications/flac-chop.desktop"

for size in 16 32 64 128 256 512; do
  icon="$REPO_ROOT/assets/icons/flac-chop-icon-${size}.png"
  [ -f "$icon" ] || continue
  dest="$ROOT/usr/share/icons/hicolor/${size}x${size}/apps"
  mkdir -p "$dest"
  cp "$icon" "$dest/flac-chop.png"
done
test -f "$ROOT/usr/share/icons/hicolor/512x512/apps/flac-chop.png"

mkdir -p "$ROOT/usr/share/doc/flac-chop"
cat > "$ROOT/usr/share/doc/flac-chop/copyright" <<'EOF'
FLAC-Chop — https://github.com/harrypm/FLAC-Chop

This package bundles, under /opt/flac-chop:
  - Qt 6 (LGPL-3.0)                         https://www.qt.io
  - SoX 14.4.2 (GPL-2.0+ / LGPL-2.1+)        https://sox.sourceforge.net
  - libFLAC (BSD-3-Clause)                  https://xiph.org/flac
  - ld-compress-ng (GPL-3.0)                https://github.com/JoeyLemur/ld-compress-ng

See the project repository for the full license texts and third-party
notices (ld-compress-ng/LICENSE, ld-compress-ng/LICENSES/,
ld-compress-ng/THIRD_PARTY_NOTICES.md).
EOF

# Normalise permissions: whatever umask the build ran under, a package must
# not ship group/world-writable or unreadable files.
find "$ROOT" -type d -exec chmod 755 {} +
find "$ROOT" -type f -exec chmod u+rw,go+r,go-w {} +

# --- Depends: the host libraries the bundle really links against ---------
cat > "$WORK/debian/control" <<EOF
Source: flac-chop

Package: flac-chop
Architecture: any
EOF

ELF_LIST="$WORK/elf-files"
: > "$ELF_LIST"
while IFS= read -r -d '' f; do
  # ELF magic: 0x7f 'E' 'L' 'F'.
  if [ "$(head -c 4 "$f" | od -An -c | tr -d ' ')" = '177ELF' ]; then
    printf '%s\n' "$f" >> "$ELF_LIST"
  fi
done < <(find "$OPT" -type f -print0)
if [ ! -s "$ELF_LIST" ]; then
  echo "error: no ELF files found under $OPT" >&2
  exit 1
fi

# --ignore-missing-info: the bundled libraries belong to no installed
# package's shlibs — they resolve inside the bundle and need no dependency.
SHLIBDEPS="$(cd "$WORK" && xargs -a "$ELF_LIST" dpkg-shlibdeps -O \
  --ignore-missing-info -l"$OPT/lib" 2>"$WORK/shlibdeps.log")" || {
  cat "$WORK/shlibdeps.log" >&2
  echo "error: dpkg-shlibdeps failed" >&2
  exit 1
}
DEPENDS="${SHLIBDEPS#shlibs:Depends=}"
if [ -z "$DEPENDS" ] || [ "$DEPENDS" = "$SHLIBDEPS" ]; then
  cat "$WORK/shlibdeps.log" >&2
  echo "error: dpkg-shlibdeps produced no Depends line: '$SHLIBDEPS'" >&2
  exit 1
fi
# A dependency on the distribution's SoX or Qt6 would mean the bundle is
# not self-contained: the whole point of this package is that it is.
if printf '%s' "$DEPENDS" | grep -qiE '(^|[ ,])(sox|libsox[^ ,]*|libqt6[^ ,]*|qt6-[^ ,]*)([ ,(]|$)'; then
  echo "error: the bundle depends on host SoX/Qt6 packages: $DEPENDS" >&2
  exit 1
fi

INSTALLED_KB="$(du -sk --exclude=DEBIAN "$ROOT" | cut -f1)"

cat > "$ROOT/DEBIAN/control" <<EOF
Package: flac-chop
Version: ${DEB_VERSION}
Architecture: ${DEB_ARCH}
Maintainer: harrypm <harrypm@users.noreply.github.com>
Installed-Size: ${INSTALLED_KB}
Depends: ${DEPENDS}
Section: sound
Priority: optional
Homepage: https://github.com/harrypm/FLAC-Chop
Description: Sample-exact RF FLAC cutter
 FLAC-Chop cuts, converts and verifies RF capture FLAC files (ld-decode /
 vhs-decode / MISRC workflows) with sample-exact positions.
 .
 This package is self-contained: it carries its own Qt 6 runtime, a SoX
 built with FLAC support, and the ld-compress-ng CLI under /opt/flac-chop.
 No separate SoX install is needed.
EOF

(cd "$ROOT" && find . -type f ! -path './DEBIAN/*' -printf '%P\0' \
  | LC_ALL=C sort -z | xargs -0 md5sum > DEBIAN/md5sums)
chmod 644 "$ROOT/DEBIAN/control" "$ROOT/DEBIAN/md5sums"

# -Zxz: Ubuntu's dpkg-deb defaults to zstd, which older Debian dpkg cannot
# unpack. xz installs everywhere.
dpkg-deb --root-owner-group -Zxz --build "$ROOT" "$OUTPUT" >/dev/null

echo ":: built $OUTPUT"
dpkg-deb --info "$OUTPUT" | sed -n '/^ Package:/,$p'
