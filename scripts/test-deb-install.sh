#!/bin/sh
# Install the FLAC-Chop .deb in a CLEAN Debian/Ubuntu container and make a
# real cut with it. Run by build.yml (and by hand) as:
#
#   docker run --rm -v "$DIR:/t:ro" -v "$PWD/scripts/test-deb-install.sh:/test.sh:ro" \
#       debian:12 sh /test.sh "FLAC-Chop v1.2.3"
#
# $DIR holds flac-chop.deb and in_8-bit_20msps.flac (40000 samples).
#
# The container starts with no SoX, no Qt and no graphics libraries: apt has
# to pull everything the package needs from its Depends line alone, and the
# cut has to work with the SoX the package carries. A --version check would
# not prove that — the AppImages through v1.0.9 passed one and could not
# open a FLAC.
#
# This file must keep LF line endings (.gitattributes pins *.sh).
set -eu

EXPECTED_VERSION="${1:-}"
export DEBIAN_FRONTEND=noninteractive

. /etc/os-release
echo ":: testing on ${PRETTY_NAME}"

apt-get update -qq
cp /t/flac-chop.deb /tmp/flac-chop.deb
apt-get install -y -qq --no-install-recommends /tmp/flac-chop.deb

# Self-contained means apt did not have to bring in the distribution's own
# SoX or Qt6 to satisfy the package.
if command -v sox >/dev/null 2>&1; then
  echo "error: a host sox is on PATH — the package is not self-contained" >&2
  exit 1
fi
if dpkg-query -W -f='${Package} ${Status}\n' 2>/dev/null \
    | grep -E '^(sox|libsox[^ ]*|libqt6[^ ]*) install ok installed$'; then
  echo "error: the package pulled in host SoX/Qt6 packages (listed above)" >&2
  exit 1
fi

VERSION_OUT="$(flac-chop --version)"
echo "installed binary reports: ${VERSION_OUT}"
if [ -n "$EXPECTED_VERSION" ] && [ "$VERSION_OUT" != "$EXPECTED_VERSION" ]; then
  echo "error: expected '${EXPECTED_VERSION}'" >&2
  exit 1
fi

LDC_OUT="$(/opt/flac-chop/bin/ld-compress-ng --version)"
echo "bundled ld-compress-ng reports: ${LDC_OUT}"
case "$LDC_OUT" in
  ld-compress-ng*) ;;
  *) echo "error: bundled ld-compress-ng did not answer --version" >&2; exit 1 ;;
esac

grep -q '^Exec=flac-chop %f$' /usr/share/applications/flac-chop.desktop
test -f /usr/share/icons/hicolor/512x512/apps/flac-chop.png

cp /t/in_8-bit_20msps.flac /tmp/in_8-bit_20msps.flac
cd /tmp
env -i HOME=/tmp PATH=/usr/bin:/bin \
  flac-chop /tmp/in_8-bit_20msps.flac /tmp/out.flac 10000 20000 --units samples
GOT="$(/opt/flac-chop/bin/sox --i -s /tmp/out.flac)"
echo "cut holds ${GOT} samples (expected 20000)"
[ "$GOT" = "20000" ]

apt-get remove -y -qq flac-chop
if [ -e /opt/flac-chop ] || [ -e /usr/bin/flac-chop ]; then
  echo "error: files left behind after removing the package" >&2
  exit 1
fi
echo ":: PASS on ${PRETTY_NAME}"
