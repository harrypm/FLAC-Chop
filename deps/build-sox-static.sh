#!/usr/bin/env bash
# Build a minimal static libSoX (+ static libFLAC + zlib) for self-contained
# FLAC-Chop builds. Produces $PREFIX/lib/libsox.a and friends, plus sox.h —
# and $PREFIX/bin/sox, a `sox` executable with FLAC support compiled IN.
#
# That executable is what the Linux AppImage bundles. The distribution's own
# `sox` (Debian/Ubuntu) cannot be bundled: it is built with its formats as
# separate plugins that libsox loads from a directory compiled into it
# (/usr/lib/<triplet>/sox/libsox_fmt_flac.so, package libsox-fmt-base). A
# copy of that binary runs and answers --version anywhere, but on a machine
# without those plugins it has no FLAC handler at all, and every cut fails
# with "no handler for detected file type `flac'".
#
# SoX is configured with only the FLAC format handler and the built-in effects
# (trim / sinc / rate / dither) — no ogg/vorbis/mpeg/mad/lame/png/sndfile/etc.,
# and no plugin loader, so the dep tree stays tiny and nothing is picked up
# from whatever happens to be installed on the build machine. FLAC-Chop only
# ever reads/writes FLAC (and raw/WAV, which are always built in) and uses
# those four effects, so this is sufficient.
#
# This file must keep LF line endings (.gitattributes pins it): with CRLF,
# bash stops at `set -euo pipefail` ("invalid option name").
#
# Usage: deps/build-sox-static.sh <prefix>
# Env:   CC, CXX, CFLAGS, CXXFLAGS, LDFLAGS, MAKEFLAGS (honored)
#
# Cacheable: re-runs are a no-op once $PREFIX/lib/libsox.a exists.
#
# Designed to run under:
#   - MSYS2 MINGW64      (mingw-w64-x86_64-gcc)
#   - MSYS2 CLANGARM64   (mingw-w64-clang-aarch64-clang)
#   - Linux              (system gcc)
#   - macOS              (Apple clang; what the macOS x86_64 CI leg bundles)
set -euo pipefail

PREFIX="${1:?usage: build-sox-static.sh <prefix>}"
mkdir -p "$PREFIX"
PREFIX="$(cd "$PREFIX" && pwd)"

WORKDIR="${SOX_BUILD_WORKDIR:-$PREFIX/build}"
mkdir -p "$WORKDIR"

# Fast path: already built.
if [ -f "$PREFIX/lib/libsox.a" ] && [ -f "$PREFIX/include/sox.h" ]; then
  echo "libsox static already present at $PREFIX — skipping"
  exit 0
fi

NJOBS="${SOX_BUILD_JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)}"

# Detect Windows / MSYS2.
IS_WINDOWS=0
if [[ "${OS:-}" == "Windows_NT" ]] || [[ "${MSYSTEM:-}" != "" ]]; then
  IS_WINDOWS=1
fi

# ---------------------------------------------------------------------------
# 1. zlib (sox links it for several format handlers; static, no shared).
# ---------------------------------------------------------------------------
build_zlib() {
  local src="$WORKDIR/zlib-src"
  if [ ! -d "$src" ]; then
    curl -fsSL "https://github.com/madler/zlib/releases/download/v1.3.1/zlib-1.3.1.tar.gz" -o "$WORKDIR/zlib.tgz"
    tar -C "$WORKDIR" -xzf "$WORKDIR/zlib.tgz"
    mv "$WORKDIR"/zlib-* "$src"
  fi
  cd "$src"
  if [ "$IS_WINDOWS" = "1" ]; then
    # Build with MinGW's Makefile.gcc, then install manually (the Makefile's
    # install target mangles paths when prefix is empty on MSYS2).
    make -f win32/Makefile.gcc -j"$NJOBS" CFLAGS="${CFLAGS:-} -fPIC" libz.a
    mkdir -p "$PREFIX/include" "$PREFIX/lib"
    cp zlib.h zconf.h "$PREFIX/include/"
    cp libz.a "$PREFIX/lib/"
  else
    ./configure --static --prefix="$PREFIX" ${CFLAGS:+CFLAGS="$CFLAGS"}
    make -j"$NJOBS"
    make install
  fi
}

# ---------------------------------------------------------------------------
# 2. libFLAC (static, no ogg). CMake build.
# ---------------------------------------------------------------------------
build_flac() {
  local src="$WORKDIR/flac-src"
  if [ ! -d "$src" ]; then
    curl -fsSL "https://github.com/xiph/flac/releases/download/1.4.3/flac-1.4.3.tar.xz" -o "$WORKDIR/flac.txz"
    tar -C "$WORKDIR" -xJf "$WORKDIR/flac.txz"
    mv "$WORKDIR"/flac-* "$src"
  fi
  cmake -S "$src" -B "$WORKDIR/flac-build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF \
    -DWITH_OGG=OFF \
    -DBUILD_PROGRAMS=OFF \
    -DBUILD_EXAMPLES=OFF \
    -DBUILD_TESTING=OFF \
    -DINSTALL_MANPAGES=OFF \
    -DCMAKE_INSTALL_PREFIX="$PREFIX" \
    ${CC:+-DCMAKE_C_COMPILER="$CC"} \
    ${CFLAGS:+-DCMAKE_C_FLAGS="$CFLAGS"} \
    ${LDFLAGS:+-DCMAKE_EXE_LINKER_FLAGS="$LDFLAGS" -DCMAKE_SHARED_LINKER_FLAGS="$LDFLAGS"}
  cmake --build "$WORKDIR/flac-build" --parallel "$NJOBS"
  cmake --install "$WORKDIR/flac-build"
  # Ensure the installed static FLAC headers do NOT declare FLAC_API as
  # __declspec(dllimport) — that would make SoX's flac.o reference __imp_FLAC__*
  # import stubs (which don't exist in a static libFLAC). Patch export.h in place.
  # (`sed -i.bak`, then drop the backup: plain `sed -i <script>` is GNU-only —
  # macOS's sed takes the script for the backup suffix and fails.)
  if [ -f "$PREFIX/include/FLAC/export.h" ]; then
    sed -i.bak 's/__declspec(dllimport)//g' "$PREFIX/include/FLAC/export.h"
    rm -f "$PREFIX/include/FLAC/export.h.bak"
  fi
}

# ---------------------------------------------------------------------------
# 3. SoX 14.4.2 (static, FLAC-only, built-in effects).
# ---------------------------------------------------------------------------
build_sox() {
  local src="$WORKDIR/sox-src"
  if [ ! -d "$src" ]; then
    curl -fsSL "https://downloads.sourceforge.net/project/sox/sox/14.4.2/sox-14.4.2.tar.gz" \
      -o "$WORKDIR/sox.tgz"
    tar -C "$WORKDIR" -xzf "$WORKDIR/sox.tgz"
    mv "$WORKDIR"/sox-* "$src"
  fi
  cd "$src"
  # Point sox at our static zlib + libFLAC. MUST set PKG_CONFIG_PATH to our
  # prefix first, otherwise SoX's configure finds the MSYS2 system's SHARED
  # flac.pc and links against the import stubs (__imp_FLAC__*) instead of
  # our static libFLAC.a — producing undefined-reference errors at link time.
  local fp="$PREFIX"
  export PKG_CONFIG_PATH="$fp/lib/pkgconfig:$fp/share/pkgconfig:${PKG_CONFIG_PATH:-}"
  export CFLAGS="${CFLAGS:-} -I$fp/include"
  export CXXFLAGS="${CXXFLAGS:-} -I$fp/include"
  export LDFLAGS="${LDFLAGS:-} -L$fp/lib"
  # SoX 14.4.2 is old C code; modern GCC (14+) treats implicit function
  # declarations, int-conversion, and incompatible pointer types as errors by
  # default, which breaks the build. Downgrade them to warnings.
  export CFLAGS="$CFLAGS -Wno-error=implicit-function-declaration -Wno-error=int-conversion -Wno-error=incompatible-pointer-types"
  # The two ac_cv_* settings at the end stop configure from adding -lgsm /
  # -llpc10 to the link line just because the build machine has them (it does
  # so even with the formats disabled), so the result depends only on this
  # script.
  ./configure \
    --enable-static \
    --disable-shared \
    --prefix="$PREFIX" \
    --with-flac \
    --without-ogg \
    --without-vorbis \
    --without-opus \
    --without-mpeg \
    --without-mad \
    --without-lame \
    --without-twolame \
    --without-png \
    --without-sndfile \
    --without-alsa \
    --without-coreaudio \
    --without-ao \
    --without-oss \
    --without-sndio \
    --without-amr \
    --without-pulseaudio \
    --without-sun-audio \
    --without-gsm \
    --without-lpc10 \
    --without-wavpack \
    --without-id3tag \
    --without-magic \
    --without-ladspa \
    --without-libltdl \
    ac_cv_lib_gsm_gsm_create=no \
    ac_cv_lib_lpc10_create_lpc10_encoder_state=no
  make -j"$NJOBS"
  make install
  # SoX installs libsox.a as libsox.a (and on some platforms libsox.la).
  test -f "$PREFIX/lib/libsox.a"
  test -f "$PREFIX/include/sox.h"
  # The executable must handle FLAC by itself (no plugin, no host library).
  local sox_bin="$PREFIX/bin/sox"
  [ -x "$sox_bin" ] || sox_bin="$PREFIX/bin/sox.exe"
  if [ -x "$sox_bin" ]; then
    # Captured, not piped into `grep -q`: under pipefail a grep that exits on
    # its first match makes the pipeline "fail" with SIGPIPE.
    local fmt_info
    fmt_info="$("$sox_bin" --help-format flac 2>&1 || true)"
    case "$fmt_info" in
      *"Format: flac"*) ;;
      *)
        echo "::error::the built sox has no FLAC support" >&2
        exit 1
        ;;
    esac
  fi
}

build_zlib
build_flac
build_sox

echo ":: libsox static build complete at $PREFIX"
ls -la "$PREFIX/lib"/libsox.a "$PREFIX/lib"/libFLAC.a "$PREFIX/lib"/libz.a 2>/dev/null || true
echo ":: set SOX_STATIC_PREFIX=$PREFIX"
echo ":: set SOX_STATIC_LIBS=\"FLAC z\""
