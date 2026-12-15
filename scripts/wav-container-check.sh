#!/usr/bin/env bash
# WAV container check for a BUILT flac-chop (the packaged app, any platform).
#
# Long captures do not fit a plain WAV header (4 GiB), so they arrive as
# RF64/BW64, as Sony Wave64, or as a plain WAV whose size field is 0 or
# 0xFFFFFFFF. FLAC-Chop reads those headers itself and feeds SoX the audio
# on stdin — a path that depends on the platform's pipes and on the SoX the
# package bundles, so it is exercised here through the real binaries rather
# than only in the core's unit tests.
#
# For every container: a whole-file conversion must exit 0, report a
# bit-perfect PASS that covers the whole source, and decode (with the given
# SoX) to exactly the bytes that went in. A partial cut must report a PASS
# that does NOT call the source safe to delete, and hold the right bytes.
#
# Usage: scripts/wav-container-check.sh <flac-chop binary> <sox binary> [workdir]
#   FC_RUN  optional command prefix for both binaries (e.g. "arch -x86_64").
# Needs only bash + coreutils (printf, head, cmp): no python, runs under
# Git Bash / MSYS2 on Windows, bash 3.2 on macOS.
set -euo pipefail

BIN="${1:?usage: wav-container-check.sh <flac-chop binary> <sox binary> [workdir]}"
SOX="${2:?usage: wav-container-check.sh <flac-chop binary> <sox binary> [workdir]}"
WORK="${3:-$(mktemp -d)}"
RUN="${FC_RUN:-}"
mkdir -p "$WORK"

le16() { printf "\\x$(printf %02x $(( $1 & 255 )))\\x$(printf %02x $(( ($1 >> 8) & 255 )))"; }
le32() { le16 $(( $1 & 65535 )); le16 $(( ($1 >> 16) & 65535 )); }
le64() { le32 $(( $1 & 4294967295 )); le32 $(( $1 >> 32 )); }
# The 16-byte body of a PCM fmt chunk: rate bits channels
fmt_body() {
  local rate=$1 bits=$2 ch=$3 block=$(( $3 * $2 / 8 ))
  le16 1; le16 "$ch"; le32 "$rate"; le32 $(( rate * block )); le16 "$block"; le16 "$bits"
}
riff_header() {   # rate bits channels stored-data-size real-data-size
  printf 'RIFF'; le32 $(( ($4 == $5 ? $5 : $4 - 36) + 36 & 4294967295 )); printf 'WAVE'
  printf 'fmt '; le32 16; fmt_body "$1" "$2" "$3"
  printf 'data'; le32 "$4"
}
rf64_header() {   # outer-id rate bits channels data-size
  local frames=$(( $5 / ($4 * $3 / 8) ))
  printf '%s' "$1"; le32 4294967295; printf 'WAVE'
  printf 'ds64'; le32 28; le64 $(( $5 + 72 )); le64 "$5"; le64 "$frames"; le32 0
  printf 'fmt '; le32 16; fmt_body "$2" "$3" "$4"
  printf 'data'; le32 4294967295
}
W64_TAIL='\xf3\xac\xd3\x11\x8c\xd1\x00\xc0\x4f\x8e\xdb\x8a'
w64_header() {    # rate bits channels data-size
  printf 'riff\x2e\x91\xcf\x11\xa5\xd6\x28\xdb\x04\xc1\x00\x00'; le64 $(( $4 + 104 ))
  printf "wave$W64_TAIL"
  printf "fmt $W64_TAIL"; le64 40; fmt_body "$1" "$2" "$3"
  printf "data$W64_TAIL"; le64 $(( $4 + 24 ))
}

FAILS=0
fail() { echo "FAIL: $*"; FAILS=$(( FAILS + 1 )); }

# check <label> <wav> <pcm> <bits> <channels>
#   whole-file conversion + a partial cut of the middle, both compared
#   against the PCM bytes the WAV was built from.
check() {
  local label="$1" wav="$2" pcm="$3" bits="$4" ch="$5"
  local fb=$(( ch * bits / 8 ))
  local frames=$(( $(wc -c < "$pcm") / fb ))
  local out="$WORK/$label.flac" log="$WORK/$label.log" dec="$WORK/$label.dec"
  local enc="signed-integer"; [ "$bits" = 8 ] && enc="unsigned-integer"
  rm -f "$out" "$dec"

  # --- the whole file
  local rc=0
  $RUN "$BIN" "$wav" "$out" 0 "$frames" --units samples > "$log" 2>&1 || rc=$?
  if [ "$rc" != 0 ] || [ ! -s "$out" ]; then
    fail "$label: whole-file conversion exited $rc"; sed 's/^/    /' "$log"; return 0
  fi
  if ! grep -q "verify: PASS ($frames samples, bit-perfect)" "$log" \
     || ! grep -q "safe to delete the source" "$log"; then
    fail "$label: no whole-source PASS verdict"; sed 's/^/    /' "$log"; return 0
  fi
  $RUN "$SOX" "$out" -t raw -e "$enc" -b "$bits" -L "$dec"
  if ! cmp -s "$dec" "$pcm"; then
    fail "$label: the decoded output is not the audio that went in"; return 0
  fi

  # --- a cut of the middle third
  local start=$(( frames / 3 )) len=$(( frames / 3 ))
  rm -f "$out" "$dec"; rc=0
  $RUN "$BIN" "$wav" "$out" "$start" "$len" --units samples > "$log" 2>&1 || rc=$?
  if [ "$rc" != 0 ] || [ ! -s "$out" ]; then
    fail "$label: partial cut exited $rc"; sed 's/^/    /' "$log"; return 0
  fi
  if ! grep -q "verify: PASS ($len samples, bit-perfect)" "$log"; then
    fail "$label: partial cut has no PASS verdict"; sed 's/^/    /' "$log"; return 0
  fi
  if grep -q "safe to delete the source" "$log"; then
    fail "$label: a partial cut called the source safe to delete"; return 0
  fi
  $RUN "$SOX" "$out" -t raw -e "$enc" -b "$bits" -L "$dec"
  head -c $(( (start + len) * fb )) "$pcm" | tail -c $(( len * fb )) > "$WORK/$label.want"
  if ! cmp -s "$dec" "$WORK/$label.want"; then
    fail "$label: the partial cut is not the requested span"; return 0
  fi
  echo "PASS: $label ($frames frames, ${bits}-bit, ${ch} ch: whole file + partial cut)"
}

# 30,000 frames of noise per case (every sample distinct enough to place).
head -c 120000 /dev/urandom > "$WORK/s16.pcm"      # 16-bit stereo
head -c 180000 /dev/urandom > "$WORK/s24.pcm"      # 24-bit stereo: > 64 KiB
head -c 30000  /dev/urandom > "$WORK/u8.pcm"       # 8-bit mono

{ riff_header 48000 16 2 120000 120000; cat "$WORK/s16.pcm"; } > "$WORK/plain.wav"
{ rf64_header RF64 48000 16 2 120000;   cat "$WORK/s16.pcm"; } > "$WORK/rf64.wav"
{ rf64_header BW64 48000 16 2 120000;   cat "$WORK/s16.pcm"; } > "$WORK/bw64.wav"
{ riff_header 48000 16 2 0 120000;      cat "$WORK/s16.pcm"; } > "$WORK/size-zero.wav"
{ riff_header 48000 16 2 4294967295 120000; cat "$WORK/s16.pcm"; } > "$WORK/size-ffff.wav"
{ w64_header 48000 16 2 120000;         cat "$WORK/s16.pcm"; } > "$WORK/wave64.w64"
{ riff_header 48000 24 2 180000 180000; cat "$WORK/s24.pcm"; } > "$WORK/plain24.wav"
{ rf64_header RF64 48000 24 2 180000;   cat "$WORK/s24.pcm"; } > "$WORK/rf64-24.wav"
{ rf64_header RF64 28600 8 1 30000;     cat "$WORK/u8.pcm";  } > "$WORK/rf64-8bit-rf.wav"

check plain        "$WORK/plain.wav"        "$WORK/s16.pcm" 16 2
check rf64         "$WORK/rf64.wav"         "$WORK/s16.pcm" 16 2
check bw64         "$WORK/bw64.wav"         "$WORK/s16.pcm" 16 2
check size-zero    "$WORK/size-zero.wav"    "$WORK/s16.pcm" 16 2
check size-ffff    "$WORK/size-ffff.wav"    "$WORK/s16.pcm" 16 2
check wave64       "$WORK/wave64.w64"       "$WORK/s16.pcm" 16 2
check plain24      "$WORK/plain24.wav"      "$WORK/s24.pcm" 24 2
check rf64-24      "$WORK/rf64-24.wav"      "$WORK/s24.pcm" 24 2
check rf64-8bit-rf "$WORK/rf64-8bit-rf.wav" "$WORK/u8.pcm"  8 1

if [ "$FAILS" != 0 ]; then
  echo "WAV container check: $FAILS FAILED ($WORK)"
  exit 1
fi
echo "WAV container check: ALL PASSED"
