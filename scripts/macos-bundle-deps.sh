#!/bin/bash
# Make programs inside a macOS .app self-contained: copy every Homebrew
# library they need — directly OR through another library — into
# Contents/Frameworks and point all references at the copies.
#
# Usage: scripts/macos-bundle-deps.sh <App.app/Contents> <program>...
#   <program>  Mach-O files already copied into Contents/MacOS (sox,
#              ld-compress-ng). Every *.dylib already in Contents/Frameworks
#              is processed as well.
#
# Why this exists: build.yml used to copy only the libraries `otool -L sox`
# lists — one level. Homebrew's sox links libsndfile, libmp3lame, libopusfile
# and friends, and THOSE link libopus, libmpg123, … by absolute path
# (/opt/homebrew/opt/opus/lib/libopus.0.dylib). The copies in the bundle kept
# pointing at Homebrew, so on any Mac without those formulae the bundled sox
# died in dyld before main() ("Library not loaded: …/libmpg123.0.dylib") and
# the app could not make a single cut. The build machine has Homebrew, so
# `sox --version` there always passed; the universal job, which runs on a
# machine without those formulae, is what finally showed it.
#
# What it does:
#   1. Closure: repeat until nothing new turns up — for every program and
#      every Frameworks/*.dylib, copy each dependency that lives under
#      /opt/homebrew or /usr/local (and each @loader_path / @rpath sibling
#      of a library copied here) into Frameworks/.
#   2. Rewrite: every Frameworks/*.dylib gets the id
#      @executable_path/../Frameworks/<name>, and every reference to a
#      bundled library is changed to that form.
#   3. Verify: no program and no Frameworks/*.dylib may still reference
#      /opt/homebrew or /usr/local. If one does, the build fails here
#      instead of on a user's Mac.
#
# install_name_tool invalidates code signatures; the caller re-signs.
#
# Must run under macOS's /bin/bash 3.2: no mapfile, no associative arrays.
# This file must keep LF line endings (.gitattributes pins *.sh).
set -euo pipefail

APP_ROOT="${1:?usage: macos-bundle-deps.sh <App.app/Contents> <program>...}"
shift
if [ "$#" -lt 1 ]; then
  echo "usage: macos-bundle-deps.sh <App.app/Contents> <program>..." >&2
  exit 1
fi

FW="$APP_ROOT/Frameworks"
mkdir -p "$FW"

for prog in "$@"; do
  if [ ! -f "$prog" ]; then
    echo "error: $prog does not exist" >&2
    exit 1
  fi
done

# Where each library copied by this script came from ("<name>\t<dir>"), so
# its @loader_path / @rpath references can be resolved against the
# directory it was built to live in.
ORIGINS="$(mktemp)"
trap 'rm -f "$ORIGINS"' EXIT

origin_of() {
  awk -F '\t' -v name="$1" '$1 == name { print $2; exit }' "$ORIGINS"
}

# The install names a Mach-O file references. For a dylib the first one is
# its own id; callers skip a reference to the file itself by name.
deps_of() {
  otool -L "$1" | awk 'NR > 1 { print $1 }'
}

# Print where a dependency of $1 can be copied from, or nothing when it is
# a system library, already bundle-relative, or cannot be found.
source_of_dep() {
  local owner="$1" dep="$2" origin rest
  case "$dep" in
    /opt/homebrew/*|/usr/local/*)
      printf '%s\n' "$dep"
      ;;
    @loader_path/*|@rpath/*)
      # Only for libraries this script copied: Qt's own @rpath references
      # were already dealt with by macdeployqt.
      origin="$(origin_of "$(basename "$owner")")"
      [ -n "$origin" ] || return 0
      rest="${dep#@loader_path/}"
      rest="${rest#@rpath/}"
      if [ -f "$origin/$rest" ]; then
        printf '%s\n' "$origin/$rest"
      fi
      ;;
  esac
  return 0
}

# --- 1. Closure -----------------------------------------------------------
pass=0
changed=1
while [ "$changed" = "1" ]; do
  changed=0
  pass=$((pass + 1))
  if [ "$pass" -gt 30 ]; then
    echo "error: dependency closure did not settle after 30 passes" >&2
    exit 1
  fi
  for bin in "$@" "$FW"/*.dylib; do
    [ -f "$bin" ] || continue
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      src="$(source_of_dep "$bin" "$dep")"
      [ -n "$src" ] || continue
      base="$(basename "$src")"
      if [ -f "$FW/$base" ]; then
        continue
      fi
      if [ ! -f "$src" ]; then
        echo "error: $bin needs $dep, which is not on this machine" >&2
        exit 1
      fi
      cp -f "$src" "$FW/$base"
      chmod u+w "$FW/$base"
      printf '%s\t%s\n' "$base" "$(cd "$(dirname "$src")" && pwd -P)" >> "$ORIGINS"
      echo "bundled $base (needed by $(basename "$bin"))"
      changed=1
    done < <(deps_of "$bin")
  done
done

# --- 2. Rewrite -----------------------------------------------------------
for lib in "$FW"/*.dylib; do
  [ -f "$lib" ] || continue
  chmod u+w "$lib"
  install_name_tool -id "@executable_path/../Frameworks/$(basename "$lib")" "$lib"
done

for bin in "$@" "$FW"/*.dylib; do
  [ -f "$bin" ] || continue
  chmod u+w "$bin"
  self="$(basename "$bin")"
  copied_here="$(origin_of "$self")"
  while IFS= read -r dep; do
    [ -n "$dep" ] || continue
    base="$(basename "$dep")"
    [ -f "$FW/$base" ] || continue
    want="@executable_path/../Frameworks/$base"
    [ "$dep" != "$want" ] || continue
    case "$dep" in
      /opt/homebrew/*|/usr/local/*)
        install_name_tool -change "$dep" "$want" "$bin"
        ;;
      @loader_path/*|@rpath/*)
        # Libraries copied here sat in a Homebrew lib directory; their
        # relative references mean nothing in Frameworks/ unless rewritten.
        if [ -n "$copied_here" ] && [ "$base" != "$self" ]; then
          install_name_tool -change "$dep" "$want" "$bin"
        fi
        ;;
    esac
  done < <(deps_of "$bin")
done

# --- 3. Verify ------------------------------------------------------------
PROBLEMS=0
for bin in "$@" "$FW"/*.dylib; do
  [ -f "$bin" ] || continue
  while IFS= read -r dep; do
    case "$dep" in
      /opt/homebrew/*|/usr/local/*)
        echo "error: $bin still references $dep" >&2
        PROBLEMS=1
        ;;
      @executable_path/../Frameworks/*)
        if [ ! -f "$FW/${dep#@executable_path/../Frameworks/}" ]; then
          echo "error: $bin references $dep, which is not in the bundle" >&2
          PROBLEMS=1
        fi
        ;;
    esac
  done < <(deps_of "$bin")
done
if [ "$PROBLEMS" != "0" ]; then
  echo "error: the bundle is not self-contained (see above)" >&2
  exit 1
fi

echo ":: $(ls "$FW"/*.dylib 2>/dev/null | wc -l | tr -d ' ') libraries in $FW, none referencing Homebrew"
