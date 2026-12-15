#!/usr/bin/env bash
# Build static libogg + libFLAC 1.5.x into <prefix>, for the macOS x86_64 CI
# leg's copy-in ld-compress-ng (it needs the 1.5 chained-Ogg-FLAC decoder
# APIs and finds both libraries through pkg-config).
#
# Why not Homebrew: it stopped building Intel bottles (September 2026), so
# `brew install flac libogg sox` on the Intel runner compiles its way through
# their dependencies instead — including a 28-minute CMake upgrade and
# OpenSSL — and fails whenever one of those source downloads is gone. Two
# small libraries built here take about a minute and depend on nothing else.
#
# Static on purpose: ld-compress-ng then carries the code itself and there is
# no library to copy into the .app or to keep in step with the arm64 build.
#
# Usage: scripts/macos-build-flac.sh <prefix>
#   then: export PKG_CONFIG_PATH=<prefix>/lib/pkgconfig
#
# Nothing here is macOS-specific (it also runs on Linux, which is how it is
# tested locally). Re-runs are a no-op once both libraries exist, so the
# prefix can be cached.
#
# This file must keep LF line endings (.gitattributes pins *.sh).
set -euo pipefail

PREFIX="${1:?usage: macos-build-flac.sh <prefix>}"
OGG_VERSION="${OGG_VERSION:-1.3.6}"
FLAC_VERSION="${FLAC_VERSION:-1.5.0}"

mkdir -p "$PREFIX"
PREFIX="$(cd "$PREFIX" && pwd)"

if [ -f "$PREFIX/lib/libFLAC.a" ] && [ -f "$PREFIX/lib/libogg.a" ]; then
  echo "static libogg + libFLAC already present at $PREFIX - skipping"
  exit 0
fi

WORK="$PREFIX/build"
rm -rf "$WORK"
mkdir -p "$WORK"

fetch() {  # <url> <directory to unpack into>
  mkdir -p "$2"
  curl -fsSL --retry 3 "$1" -o "$WORK/src.tar.xz"
  tar -xJf "$WORK/src.tar.xz" -C "$2" --strip-components=1
  rm -f "$WORK/src.tar.xz"
}

# CMAKE_POLICY_VERSION_MINIMUM: CMake 4 refuses projects that still declare
# compatibility with CMake < 3.5; harmless where it is not needed.
COMMON=(
  -G Ninja
  -DCMAKE_BUILD_TYPE=Release
  -DBUILD_SHARED_LIBS=OFF
  -DBUILD_TESTING=OFF
  -DCMAKE_POSITION_INDEPENDENT_CODE=ON
  -DCMAKE_POLICY_VERSION_MINIMUM=3.5
  -DCMAKE_INSTALL_PREFIX="$PREFIX"
  -DCMAKE_INSTALL_LIBDIR=lib
)

fetch "https://github.com/xiph/ogg/releases/download/v${OGG_VERSION}/libogg-${OGG_VERSION}.tar.xz" "$WORK/ogg"
cmake -S "$WORK/ogg" -B "$WORK/ogg-build" "${COMMON[@]}" -DINSTALL_DOCS=OFF
cmake --build "$WORK/ogg-build"
cmake --install "$WORK/ogg-build"

# Ogg support ON: the 1.5 chained-stream API is the Ogg-FLAC decoder path.
fetch "https://github.com/xiph/flac/releases/download/${FLAC_VERSION}/flac-${FLAC_VERSION}.tar.xz" "$WORK/flac"
cmake -S "$WORK/flac" -B "$WORK/flac-build" "${COMMON[@]}" \
  -DCMAKE_PREFIX_PATH="$PREFIX" \
  -DWITH_OGG=ON \
  -DBUILD_CXXLIBS=OFF \
  -DBUILD_PROGRAMS=OFF \
  -DBUILD_EXAMPLES=OFF \
  -DBUILD_DOCS=OFF \
  -DINSTALL_MANPAGES=OFF
cmake --build "$WORK/flac-build"
cmake --install "$WORK/flac-build"

rm -rf "$WORK"
test -f "$PREFIX/lib/libogg.a"
test -f "$PREFIX/lib/libFLAC.a"
test -f "$PREFIX/lib/pkgconfig/flac.pc"
test -f "$PREFIX/lib/pkgconfig/ogg.pc"
echo "static libogg ${OGG_VERSION} + libFLAC ${FLAC_VERSION} installed at $PREFIX"
