# FLAC-Chop — developer notes

Historical development log, design rationale, and verification hard data.
The user-facing readme is `readme.md`; this file is the working journal kept
per the "make a prompt readme with all output/input/commands run" rule.

## Goal (original user request)
Cross-platform cutting tool for RF captures, using Rust + FLAC + SoX, with a
clean Qt6 GUI base. Based off the old C/Raylib work in
`/home/harry/Desktop/Lose-files/flac_chop_gui`. Lives in `/home/harry/FLAC-Chop`.

Rationale for Rust (user pointer): vhs-decode PR #260
(https://github.com/oyvind-ln/vhs-decode/pull/260, "Rust input file reader
(u8, s16 and flac supported)") — vhs-decode is porting its FLAC/raw reader to
Rust (libflac-sys). This tool keeps a Rust core for the same reason: native
FLAC metadata reading instead of shelling out to soxi/ffprobe.

## Reference extracted (per "extract from reference, then test on real data")
- Old C tool (`flac_chop_gui.c`): HH:MM:SS IN/Duration/OUT, MSPS-from-filename,
  decimation, RF /1000 header convention, `-cut` output naming, SoX/ffmpeg.
- `tape-decode-rust` FLAC reader: uses symphonia 0.6 (`symphonia-bundle-flac`).
- `ld-analyse` (ld-decode): QtWidgets + CMake, `Qt::Core/Gui/Widgets`,
  AUTOMOC/AUTOUIC, Qt5/6 dual find_package. Mirrored for the GUI.
- claxon API (docs.rs verified): `FlacReader::new_ext(file, FlacReaderOptions{
  metadata_only:true, read_vorbis_comment:false })` reads only STREAMINFO;
  `StreamInfo{ sample_rate:u32, channels:u32, bits_per_sample:u32,
  samples:Option<u64> }`. Pure Rust, cross-platform, no C deps.

## Toolchain (verified locally)
- rustc/cargo 1.87.0
- SoX v14.4.2 (`/usr/bin/sox`)
- Qt 6.2.4 (qt6-base-dev, qt6-widgets; qmake6)
- cmake 3.22.1, ninja
- cxx-qt would need cmake>=3.24 + mold/lld/gold → rejected; used the
  Rust-staticlib + Qt6-C++-Widgets + CMake approach instead (works on current
  toolchain, mirrors ld-analyse).
- Note: CI uses rustc 1.97.1 (runner default), not 1.87.0.

## Architecture deep-dive
```
FLAC-Chop/
├── CMakeLists.txt                 # Qt6 Widgets+Concurrent, AUTOMOC, adds gui/
├── .github/workflows/
│   ├── tests.yml                  # cargo test on push/PR (Linux/macOS/Windows)
│   └── build.yml                  # packaging pipeline (Linux AppImage / Win EXE / macOS DMG)
├── core/                          # Rust staticlib "flac_chop_core" (C ABI)
│   ├── Cargo.toml                 # claxon = "0.4", staticlib+rlib, LTO
│   ├── examples/probe_cli.rs      # headless STREAMINFO probe (validation)
│   ├── examples/chop_cli.rs       # headless probe->plan->sox cutter
│   ├── tests/ffi_plan.rs          # fc_plan FFI integration tests
│   └── src/{lib,probe,msps,rate,vorbis,companions,chop,ffi}.rs
└── gui/                           # Qt6 C++ QtWidgets
    ├── CMakeLists.txt             # cargo custom command + Qt6 link + per-platform Rust std deps
    ├── flacchop.h                 # C ABI header mirroring core/src/ffi.rs
    ├── main.cpp
    ├── rangeslider.{h,cpp}        # IN/OUT dual-handle slider
    └── mainwindow.{h,cpp}         # code-built UI, QtConcurrent SoX worker
```

Data flow: `fc_probe` (claxon STREAMINFO + Vorbis + companions + frame scan)
→ `fc_plan` (RF sample math) → `fc_chop` (SoX `trim <start>s <len>s`). The `s`
suffix = sample counts.

## RF /1000 convention (why durations need correction)
RF captures store the real 20 MSPS as 20 kHz in the FLAC header. If the filename
contains `Nmsps`, the plan uses `real_rate = N*1e6` Hz; otherwise it falls back
to the header rate. Cut samples = `round(seconds * real_rate)`.

This is refined in session 3: `/1000` is the DEFAULT — `real_rate = header_rate
* 1000` — except for standard audio rates (22050/24000/32000/44100/48000/64000/
88200/96000/176400/192000/352800/384000, ±5%) which are used as-is.

## Total-sample resolution priority order (v1.1.0)
1. Vorbis `RF_TOTAL_SAMPLES` tag (in-file, authoritative)
2. STREAMINFO header + 36-bit wrap correction (finalized files)
3. Companion `.log`/`.wav` (unknown-total files with a sibling)
4. Frame-header scan (unknown-total files, no sibling — slow, exact)

---

## 2026-07-11 (session 1) — initial build

### Commands run
```bash
# Rust core
cd /home/harry/FLAC-Chop/core
cargo build --release                       # -> target/release/libflac_chop_core.a (20M)
cargo test --release                        # 9 unit + 5 ffi integration, all pass
cargo run --release --example probe_cli -- <Tape_15.flac>
cargo run --release --example chop_cli -- <Tape_15.flac> /tmp/fc_verify_1s.flac 0 1

# GUI
cd /home/harry/FLAC-Chop
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build                         # -> build/gui/flac-chop (4.5M)
nohup ./build/gui/flac-chop >/tmp/flacchop.log 2>&1 &   # launched for user test
```

### Verification (hard data)
Source: `/media/harry/20TB HDD1/Lukas_etothepiisreal_Europe_2025/Tape_15/VHS_PAL_SP_Tape_15_2026.04.20_19.52.17_video_rf_8-bit_20msps.flac`

`soxi` (reference): Sample Rate 20000, Precision 8-bit, Channels 1,
49,528,274,364 samples.

Rust `probe_cli` output (matches soxi exactly):
- header_sample_rate: 20000
- bits_per_sample: 8
- channels: 1
- total_samples: 49,528,274,364 (known=true)
- msps_from_name: Some(20.0)
- real_total_seconds: 2476.414 (at real_rate 20,000,000 Hz)

`fc_plan` FFI test: 10 s @ 20 MSPS = exactly 200,000,000 samples (clamps to
total when request exceeds file; rejects zero rate / non-positive length).

`chop_cli` 1 s cut of Tape_15 → `/tmp/fc_verify_1s.flac`, verified by soxi:
- Channels 1, Sample Rate 20000 (header preserved), Precision 8-bit,
  20,000,000 samples. ✓ (engine verified end-to-end on real data)

GUI: builds and links Qt6 (`libQt6Widgets/Core/Gui.so.6`); launches without
crash (pid confirmed running). GUI button behavior confirmed by user (Browse →
probe values shown; Process → cut produced).

---

## 2026-07-11 (session 2) — fix: 36-bit total_samples wrap (real HH:MM:SS)

### Problem (user-reported)
A loaded file did not show its real HH:MM:SS duration. Tape_15 (a ~1h38 VHS
PAL SP capture) showed ~41:16 instead of 01:38:32. User hint: the FLAC header
`total_samples` had wrapped by one full 2^36 "base offset".

### Root cause (verified against hard data)
The FLAC STREAMINFO `total_samples` field is only 36 bits wide (max 2^36 =
68,719,476,736). Captures longer than 2^36 samples wrap modulo 2^36. vhs-decode
documents this exact bug at `vhs-decode/vhsdecode/hifi/utils.py:21-25`
(`FLAC_TOTAL_SAMPLES_FIELD_MOD = 2**36`, `check_flac_header_total_samples`).
The old probe trusted the wrapped header count; the /1000 MSPS->MHz math was
already correct.

Tape_15 hard data (soxi + claxon probe agree):
- header_sample_rate = 20000, bps = 8, channels = 1
- declared total_samples = 49,528,274,364  (the WRAPPED value)
- file_size = 115,365,932,987 bytes, audio_offset = 4,718,682 bytes
- true samples = 49,528,274,364 + 1 * 2^36 = 118,247,751,100
- real duration @ 20 MSPS = 118,247,751,100 / 20,000,000 = 5912.388 s = 01:38:32

The 115 GB file cannot fit the declared 49.5B 8-bit samples (~49.5 GB
uncompressed), proving the header count wrapped.

### Fix
`core/src/probe.rs` now:
1. stats the file size and walks the FLAC metadata block headers to find the
   audio offset (claxon's metadata-only reader does not expose where it
   stopped);
2. ports `check_flac_header_total_samples` from vhs-decode: if the compressed
   audio payload exceeds the bytes the declared count could occupy, the field
   wrapped; recover the true count as `declared + k*2^36` for the unique `k`
   that fits the frame-size [lower, upper] bounds;
3. falls back to the smallest `k>=1` with `declared + k*2^36 >= ceil(audio_bytes
   / bytes_per_sample)` when the frame-size bounds do not yield a unique `k`
   (happens when a silent block sets `min_frame` tiny — Tape_15 has
   min_frame=13). Correct for RF noise, which compresses poorly (Tape_15 is
   97.6% of uncompressed). Marked `estimated` in that case.

New `ProbeResult` / `FcProbe` fields: `declared_total_samples`,
`total_samples_wraps`, `total_samples_estimated`, `file_size`, `audio_offset`.
`total_samples` is now the CORRECTED value. Mirrored in `gui/flacchop.h`.

GUI `setProbeInfo()` shows the corrected duration and a
`(wrap-corrected +N x 2^36, raw <declared>)` tag when wraps > 0; the navigate
slider range now spans the true full-tape duration.

### Commands run
```bash
cd /home/harry/FLAC-Chop/core
cargo test --release                     # 12 unit + 5 ffi, all pass
cargo build --release --example probe_cli
./target/release/examples/probe_cli <Tape_15.flac>
# -> total_samples 118,247,751,100 (wraps=1), 01:38:32.39

cd /home/harry/FLAC-Chop
cmake --build build                      # GUI relinked against new core
nohup ./build/gui/flac-chop >/tmp/flacchop.log 2>&1 &
```

### Verification (hard data)
probe_cli on Tape_15:
```
declared_total     : 49528274364 (raw STREAMINFO, pre-correction)
total_samples      : 118247751100 (known=true, wraps=1, estimated=true)
real_total_seconds : 5912.388  = 01:38:32.39  (at real_rate 20000000 Hz)
```
Matches the user's known real duration 01:38:32. Unit test
`check_detects_wrap_and_recovers_precisely` asserts the +2^36 recovery on
synthetic Tape_15-like inputs.

GUI display CONFIRMED by user on Tape_15: "Total (real)" shows ~01:38:32 with
the wrap-corrected tag; Navigate slider max reaches ~01:38:32 (full tape).

---

## 2026-07-13 (session 3) — v1.1.0: robust duration, RF rate, GUI redesign

### Problems (user-reported)
1. A file loaded with both slider handles stuck at the left (0) — the duration
   was wrong, so the slider had no range.
2. The real-time math was broken for some `msps` files: a file showed "hundreds
   of hours" instead of its real ~35–100 min duration.
3. The GUI froze (then crashed) when loading a 70 GB file whose STREAMINFO
   total was unknown.
4. Loading a new file did not unload the previous file's state.
5. The IN/OUT dual edit boxes glitched on load (a recompute clobbered the
   load-time handle positions).

### Root causes (verified against hard data)
- The `/1000` MSPS->MHz correction was gated on the filename containing an
  `<n>msps` token; `extract_msps` is strict (no separators), so files whose
  name didn't match fell back to the raw 20000 Hz header -> 1000x too long.
- For files with an UNKNOWN STREAMINFO total (piped/streamed captures that
  couldn't finalize the header), the first attempt guessed the count from
  `audio_bytes / bytes_per_sample`. That assumed ~1:1 compression and was
  wrong by 1.74x on Tape_12 (RF noise compresses variably).
- `fc_probe` ran on the GUI thread; for unknown-total files it now scans the
  whole file, freezing the window, and a slice-index panic on a C++ thread
  aborted the process (Rust can't unwind through foreign threads).

### Fixes
**`core/src/rate.rs` (new):** central rate resolution. RF `/1000` is the
DEFAULT — `real_rate = header_rate * 1000`. Exception: standard audio rates
(22050/24000/32000/44100/48000/64000/88200/96000/176400/192000/352800/384000,
±5% tol) are used as-is. Filename `<n>msps` confirms the MSPS value. So a
20000 Hz header with no `msps` in the name now correctly resolves to 20 MSPS.

**`core/src/vorbis.rs` (new):** reads the MISRC/DdD pipeline's custom Vorbis
comment tags `RF_TOTAL_SAMPLES`, `RF_SAMPLE_RATE`, `DURATION_SECONDS` via
claxon (`metadata_only` + `read_vorbis_comment`). These are the capture tool's
authoritative in-file record. The tags are self-consistent:
`RF_TOTAL_SAMPLES / RF_SAMPLE_RATE = DURATION_SECONDS`. The pipeline used two
schemas (early: `RF_SAMPLE_RATE=20000` the /1000 value; later:
`RF_SAMPLE_RATE=20000000` the real Hz, with `RF_SAMPLE_RATE_KHZ` for /1000).
Both work because we divide total by the tag's rate directly — no ×1000
assumption. When present, the Vorbis total is the HIGHEST-priority source.

**`core/src/companions.rs` (new):** for unknown-total files with no Vorbis
tags, infers the duration from a sibling file sharing the capture base prefix
(through the `YYYY.MM.DD_HH.MM.SS` timestamp): a `*.log` with a
`duration=Ns` line, or a `.wav` RIFF header. Verified on Tape_12: the misrc
log says `duration=6120.27s` and the baseband WAV agrees at 6120.82s.

**`core/src/probe.rs` — FLAC frame-header scanner:** last-resort exact count
for unknown-total files with no companion. Walks every FLAC frame header
(mirrors claxon's `frame.rs` bit layout + CRC-8), summing each frame's block
size. Robust against false syncs: requires valid field encodings + CRC-8 match
+ sequential frame/sample-number cross-check. Speedup: 8 MiB read buffer +
skips `min_frame_size` bytes past each accepted frame. Sanity check: the
scanned count's uncompressed size must be >= the compressed audio payload
(FLAC never expands data); warns if not.

**`core/src/ffi.rs`:** `fc_probe` now wrapped in `catch_unwind` — a Rust panic
on the QtConcurrent thread becomes an error string instead of aborting the
process. `fc_plan` signature simplified to take the resolved `real_rate_hz`
directly (drops msps/msps_known/header_rate params).

**GUI (`gui/mainwindow.{h,cpp}`):**
- Probe runs async on a `QtConcurrent` worker thread with a busy indicator +
  "Probing…" status; the window stays responsive (no freeze).
- `unloadFile()` resets all per-file state at the top of `loadFile`, so
  dropping/loading a new file clears the old state first.
- Markers redesigned to one editable time box + Set IN / Set OUT buttons
  (drops the dual IN/Duration edit boxes that glitched). `m_inSec`/`m_outSec`
  are the single source of truth, mutated only by explicit actions (button or
  slider drag) — never by a `textChanged` signal, so load can't be clobbered.
- On load, IN/OUT handles go to each end of the tape (IN at start, OUT at full
  duration) with signals blocked so they stick.
- ld-analyse dark Fusion palette; IN (green) / OUT (red) slider handles.
- Total label shows provenance: `(vorbis RF_TOTAL_SAMPLES)`,
  `(companion file)`, `(scanned from frames)`, or `(wrap-corrected +N×2³⁶)`.

### Commands run
```bash
cd /home/harry/FLAC-Chop/core
cargo test --release                     # 30 unit + 5 ffi, all pass
cargo build --release --example probe_cli
./target/release/examples/probe_cli <metadata_test.flac>   # vorbis-tag path
./target/release/examples/probe_cli <Tape_12.flac>          # companion path

cd /home/harry/FLAC-Chop
cmake --build build                      # GUI relinked against new core
nohup ./build/gui/flac-chop >/tmp/flacchop.log 2>&1 &
```

### Verification (hard data)
metadata_test `09.19.56` (Vorbis tags: RF_TOTAL_SAMPLES=211811850,
RF_SAMPLE_RATE=20000000, DURATION_SECONDS=10.590592):
```
real_rate_hz       : 20000000  (is_rf=true)
total_samples      : 211811850 (known=true, provenance=vorbis-tag)
real_total_seconds : 10.591  = 00:00:10.59
```

Tape_12 (no Vorbis tags; companion misrc log duration=6120.27s):
```
real_rate_hz       : 20000000  (is_rf=true)
total_samples      : 122405400000 (known=true, provenance=companion-file)
real_total_seconds : 6120.270  = 01:42:00.27
```
Matches the user's absolute 01:42:00. Frame-scan fallback on the same file
independently gave 01:42:00.77 (29,886,592 frames scanned) — agrees.

Tape_15 (April-20, 115 GB, wrap path, user absolute 01:38:32):
```
total_samples      : 118247751100 (wraps=1, provenance=wrap-corrected)
real_total_seconds : 5912.388  = 01:38:32.39
```

### Honest caveats
- The GUI load of these files has NOT been confirmed end-to-end by the user at
  commit time; only the headless `probe_cli` path is verified above.
- Companion inference covers sibling `.log` (with `duration=Ns`) and `.wav`
  (RIFF, RF64 or BW64 header, read by the shared `core/src/wav.rs` reader; a
  companion longer than 4 GiB gives its real length, not the wrapped 32-bit
  one). `.tbc.json` companions are not handled — those fall through to the
  slow frame scan.
- The frame scan reads the whole file (I/O-heavy); it is the last-resort
  fallback only when no Vorbis tag and no companion exist.

---

## 2026-07-18 (session 4) — cross-platform GitHub Actions CI + binaries

### Goal (user request)
Make GH Actions for all platforms, mirroring the tbc-tools / MISRC GUI repos'
workflow setup; then actually build the binaries and verify them.

### What was added
`.github/workflows/tests.yml` — fast `cargo test --release` + `probe_cli` smoke
build on push/PR to master across ubuntu-22.04 / macos-14 / windows-2022.

`.github/workflows/build.yml` — full packaging pipeline (triggered on `v*` tags,
PRs, or manual `workflow_dispatch`):
- Linux AppImage (x86_64 + arm64) via apt qt6 + linuxdeploy + qmake6
- Windows EXE (x86_64) via MSYS2 MINGW64 Qt6 + windeployqt
- macOS APP (arm64 + x86_64) via brew qt@6 + macdeployqt, then a universal
  lipo-merged DMG
- Release job publishes assets to a GH Release on tag push

`gui/CMakeLists.txt` — cross-platform fixes: staticlib name `.a` vs `.lib` by
toolchain, per-platform Rust std native deps (Linux pthread/dl/m, macOS +iconv,
MinGW ws2_32/advapi32/userenv/bcrypt/ntdll).

### Fix sequence (10 issues, all on CI runners — local Linux build was already
green; details in git log `9a35916..c714009`)
1. Linux apt: Ubuntu 22.04 has no `qt6-widgets-dev` (ships in `qt6-base-dev`).
2. Windows rustup: `rustup-init.exe` ignored the MSYS2 POSIX `CARGO_HOME`;
   switched to `dtolnay/rust-toolchain` with `stable-x86_64-pc-windows-gnu`.
3. Linux linuxdeploy: `qmake` on PATH was Qt5; set `QMAKE=/usr/bin/qmake6`.
4. Linux icon: hand-embedded base64 PNG had a bad IDAT CRC; generate at runtime
   with ImageMagick `convert` instead.
5. macOS runners: `macos-13` retired 2025-12-04 (job queued forever); migrated
   to `macos-15` / `macos-15-intel`.
6. Windows C++ compiler: MSYS2 install list had cmake/qt6 but no gcc; added
   `mingw-w64-x86_64-gcc`.
7. Windows cargo PATH: ninja spawns `cargo` via `cmd.exe` which didn't inherit
   dtolnay's GITHUB_PATH under MSYS2; prepend `$(cygpath -u $CARGO_HOME)/bin`.
8. **FFI `stderr` macro collision (real source bug, not just CI):**
   `char stderr[1024]` in `gui/flacchop.h` collided with MinGW's `stderr` macro
   (`__acrt_iob_func(2)`). Linux/macOS don't define `stderr` as a macro so they
   built fine. Renamed the ABI field to `stderr_buf` across `gui/flacchop.h`,
   `core/src/ffi.rs`, and `gui/mainwindow.cpp`. Verified locally: `cargo test`
   (5 passed) + local CMake GUI build links clean.
9. Windows link: Rust std references NT Native API (`NtReadFile`,
   `NtCreateFile`, `RtlNtStatusToDosError`, ...); added `ntdll` to the CMake
   Windows link list.
10. macOS universal codesign: `codesign --deep` and signing framework *bundle
    dirs* both failed with "bundle format is ambiguous (could be app or
    framework)" on QtQmlMeta.framework. Re-sign leaf dylibs + each framework's
    inner `Versions/Current/<name>` binary, then the app bundle.

### Commands run (this session)
```bash
# local sanity checks after each source fix
cd /home/harry/FLAC-Chop
cargo test --release --manifest-path core/Cargo.toml          # 5 plan tests pass
cmake -S . -B build-verify -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build-verify && rm -rf build-verify

# dispatch CI build (no release)
gh workflow run build.yml --ref master -f create_release=false
gh run view <run-id> --json status,conclusion,jobs --jq '...'

# download + verify produced binaries
gh run download <run-id> -n linux-zip-x86_64 -d lx86
gh run download <run-id> -n linux-zip-arm64   -d larm
gh run download <run-id> -n windows-exe       -d win
file lx86/*.AppImage larm/*.AppImage win/flac-chop.exe
```

### Verification (hard data)
Final green run: `29633003940` (all 6 build jobs success, release skipped via
`create_release=false`). Built from `c714009`, so version string `dev-c714009`.

`file(1)` on the downloaded artifacts:
```
lx86/linux_FLAC-Chop_dev-c714009_x86.AppImage:
  ELF 64-bit LSB pie executable, x86-64, static-pie linked, stripped
larm/linux_FLAC-Chop_dev-c714009_arm64.AppImage:
  ELF 64-bit LSB pie executable, ARM aarch64, static-pie linked, stripped
win/flac-chop.exe:
  PE32+ executable (console) x86-64, for MS Windows
```

x86_64 AppImage inner binary (`--appimage-extract usr/bin/flac-chop`):
```
ELF 64-bit LSB pie executable, x86-64, dynamically linked,
interpreter /lib64/ld-linux-x86-64.so.2, stripped
```

Windows exe DLL imports (objdump): `KERNEL32, msvcrt, ntdll, USERENV, WS2_32,
Qt6Core, Qt6Gui, Qt6Widgets, bcryptprimitives` — confirms the `ntdll` link fix
landed and Qt6 DLLs are bundled.

macOS universal DMG (134 MB artifact `macos-app`): the universal job's lipo
arch check (`lipo -archs ... | grep arm64` AND `grep x86_64`) passed in CI
before `hdiutil create`, so `macos_FLAC-Chop_dev-c714009_universal.dmg` is a
verified arm64+x86_64 universal image. (Not downloaded locally — 134 MB; only
its artifact metadata + CI log assertions were checked.)

Artifact sizes:
```
linux-zip-x86_64   24 MB   (AppImage ~26 MB)
linux-zip-arm64    23 MB   (AppImage ~25 MB)
windows-exe        13 MB   (flac-chop.exe 5.5 MB + Qt6 DLLs)
macos-app         134 MB   (universal .dmg)
```

### Honest caveats
- These binaries are BUILT and format/arch-verified, NOT runtime-tested. The
  Linux GUI is the only one the user has actually launched (session 1–3).
  Running the Windows exe or macOS .app and loading a real RF file is still
  pending user confirmation.
- No SoX bundling on any platform — SoX remains a runtime dep the user installs
  (`apt install sox` / `brew install sox` / SoX for Windows on PATH). The
  release `body` in build.yml documents this.
- `cargo test` under CI uses rustc 1.97.1 (runner default), not the 1.87.0
  noted in the toolchain block above.
- The `actions/*@v4` steps emit Node.js 20 deprecation warnings (runner
  force-upgrades to Node 24). Non-blocking; bumping to `@v5` later clears them.

---

## 2026-07-18 (session 5) — fix Windows x86_64 runtime (missing MinGW DLLs) + add Windows arm64 build

### Goal / problem (user-reported)
The CI-built Windows x86_64 `flac-chop.exe` from session 4's green run
(`29633003940`, commit c714009) failed at runtime — it would not start
(missing-DLL / crash). Session 4 had explicitly caveatted that the Windows
binary was format/arch-verified but never runtime-tested. User also asked to
add a Windows arm64 build.

### Root cause (verified against hard data, not guessed)
Downloaded the green `windows-exe` artifact (run 29633003940) and dumped PE
import tables with `objdump -p`:
- `flac-chop.exe` itself imports only Windows system DLLs + Qt6Core/Gui/Widgets
  (all bundled by windeployqt). Qt6Concurrent is NOT imported —
  `QtConcurrent::run` is header-inline templates in Qt6. The MinGW runtime was
  statically linked INTO THE EXE (no libgcc_s_seh-1 / libwinpthread-1 /
  libstdc++-6 in its imports) thanks to CMakeLists `-static-libgcc
  -static-libstdc++ -static`.
- BUT the bundled Qt6 DLLs (Qt6Core/Gui/Network) each import a tree of MinGW
  runtime + MSYS2 third-party DLLs that windeployqt did NOT bundle:
  libgcc_s_seh-1, libwinpthread-1, libstdc++-6, libpcre2-16-0, zlib1, libzstd,
  libdouble-conversion, libb2-1, libicuin78 / libicuuc78, libfreetype-6,
  libharfbuzz-0, libmd4c, libpng16-16, libbrotlidec (+ libbrotlicommon), ...
  windeployqt is built for MSVC and has no knowledge of MSYS2 MinGW runtime
  DLLs, so it copies none of them.
- Result: the loader resolved Qt6Core.dll → its deps → missing libgcc_s_seh-1
  etc. → the "missing DLL / won't start" failure the user saw.

A local dry-run of a single-pass `ldd`-walk against the downloaded dist
(found 9 deps present in the local /mingw64/bin) proved a single pass MISSES
multi-level transitives: `libbrotlicommon` (dep of libbrotlidec) was only
revealed once libbrotlidec had been copied into dist/, because ldd only
recurses into deps that resolve from dist. It also proved a strict leak-check
over ALL dist DLLs gives FALSE POSITIVES (plugins in subdirs resolve their
runtime deps via PATH under ldd, even though at runtime the loader searches
the exe's directory first and finds them in dist/ root). `ldd` on the exe
alone was clean after the copy → that is the reliable gate.

### Fix
`gui/CMakeLists.txt`:
- staticlib extension now `if(MSVC)` (was `WIN32 AND NOT MINGW`) so the
  LLVM-mingw arm64 toolchain picks `.a` even if CMake doesn't set MINGW for
  clang. No-op for the existing MinGW-gcc x86_64 job (MSVC false → .a).
- MinGW static-link flags now gated on `CMAKE_CXX_COMPILER_ID STREQUAL "GNU"`
  (was `WIN32 AND MINGW`) so they're never passed to clang on arm64; for that
  build the runtime DLLs are bundled by the ldd-walk instead. No-op for gcc.

`.github/workflows/build.yml`:
- x86_64 job: after windeployqt, a FIXPOINT `ldd`-walk copies every
  /mingw64/bin DLL the exe + bundled Qt6 DLLs + plugins transitively need into
  dist/, iterating until a pass copies nothing new. Sanity gate: `ldd
  dist/flac-chop.exe` (exe tree only) must have no /mingw64/bin refs. Renamed
  the zip `..._x86.zip` → `..._x86_64.zip`.
- NEW `windows-arm64` job: `runs-on: windows-11-arm` (GA, free for public
  repos) + MSYS2 `CLANGARM64` (packages mingw-w64-clang-aarch64-{clang,cmake,
  ninja,pkgconf,qt6-base,qt6-tools}) + Rust `stable-aarch64-pc-windows-gnullvm`
  (LLVM-mingw arm64 ABI matches CLANGARM64 Qt6; MSVC would ABI-mismatch and
  fail to link) installed as the job's default toolchain so `cargo build
  --release` (no --target) lands the staticlib at core/target/release/
  libflac_chop_core.a (matching gui/CMakeLists.txt). Same fixpoint ldd-walk
  against /clangarm64/bin. Artifact `windows-exe-arm64` → `..._arm64.zip`.
- release job: `needs` += windows-arm64; `files` globs updated
  (windows_FLAC-Chop_*_x86_64.zip + windows_FLAC-Chop_*_arm64.zip).

Toolchain facts confirmed before writing the arm64 job: `windows-11-arm` is a
GA GitHub-hosted runner for public repos (actions/runner-images table);
MSYS2 CLANGARM64 packages exist (local pacman -Sl clangarm64):
mingw-w64-clang-aarch64-clang 22.1.4, -qt6-base 6.11.0, -qt6-tools 6.11.0,
-cmake 4.3.3, -ninja 1.13.2, -pkgconf; `aarch64-pc-windows-gnullvm` is a valid
Rust target (local `rustc --print target-list`).

### Commands run (this session)
```bash
# investigate the green CI artifact (downloaded via gh run download 29633003940)
objdump -p flac-chop.exe | grep 'DLL Name:'           # exe imports
objdump -p Qt6Core.dll | grep 'DLL Name:'             # Qt6 DLL deps -> the missing tree
# local dry-run of the ldd-walk logic (proved fixpoint + exe-only gate needed):
#   C:\Users\Harry\fc-win-inspect\test_ldd_walk.sh (MSYS2 MINGW64)

# local mirror of the CI x86_64 build (MSYS2 MINGW64 + gnu Rust toolchain):
#   installed: pacman -S mingw-w64-x86_64-qt6-base mingw-w64-x86_64-qt6-tools
#   installed: rustup toolchain install stable-x86_64-pc-windows-gnu
#   RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu \
#   cmake -S . -B build-local -G Ninja -DCMAKE_BUILD_TYPE=Release
#   cmake --build build-local
#   windeployqt --release --no-translations --no-system-d3d-compiler --no-opengl-sw dist/flac-chop.exe
#   <fixpoint ldd-walk, BINDIR=/mingw64/bin>
#   script: C:\Users\Harry\fc-win-inspect\local_build_x86_64.sh
```

### Verification (hard data) — x86_64
Local build (mirrors CI): cargo 1.97.1 (gnu), claxon 0.4.3, Qt 6.11.0, GNU
16.1.0 → `build-local/gui/flac-chop.exe`.

PE: `objdump -f dist/flac-chop.exe` → `file format pei-x86-64`,
`architecture: i386:x86-64`.

Fixpoint ldd-walk copied 28 DLLs into dist/ root (verbatim):
libb2-1, libbrotlicommon, libbrotlidec, libbz2-1, libdouble-conversion,
libffi-8, libfreetype-6, libgcc_s_seh-1, libgio-2.0-0, libglib-2.0-0,
libgmodule-2.0-0, libgobject-2.0-0, libgraphite2, libharfbuzz-0, libiconv-2,
libicudt78, libicuin78, libicuuc78, libintl-8, libjpeg-8, libmd4c,
libpcre2-16-0, libpcre2-8-0, libpng16-16, libstdc++-6, libwinpthread-1,
libzstd, zlib1. (MSYS2 Qt6 Gui's libharfbuzz is built WITH glib, so the whole
glib stack — glib/gobject/gio/gmodule + ffi/intl/iconv/pcre2-8/graphite2 +
bz2 — is pulled in transitively; the fixpoint loop captured all of it, which
a single-pass walk would have missed.)

Exe-tree leak gate: EXE_TREE_CLEAN (ldd dist/flac-chop.exe has no
/mingw64/bin refs after bundling).

USER RUN-TEST (real-world confirmation): launched
C:\Users\Harry\flac-chop\dist\flac-chop.exe — "It opens now without error
prompts." The missing-DLL runtime failure is FIXED. Restore-point snapshot
zipped at C:\Users\Harry\fc-restore-points\2026-07-18_windows-x86_64-runtime-fix\
(working dist + changed source + this log).

### Honest caveats
- arm64 CI-VERIFIED green on the first run (windows-11-arm + CLANGARM64 +
  gnullvm Rust linked cleanly, no iteration needed; see "CI verification" below).
  Still NOT runtime-tested on an arm64 device — only arch + dep-bundling
  verified. The risks flagged below (runner availability, dtolnay gnullvm
  toolchain spec, gnullvm link deps) did NOT materialize.
- The x86_64 run-test confirmed the GUI STARTS. An end-to-end cut (Process →
  sox trim) still needs SoX on PATH + a real RF file; not re-tested here.
- x86_64 dist grew: root ~82 MB uncompressed (dominated by libicudt78 ~32 MB),
  so the zip is now ~35-40 MB (was ~14 MB when it was broken/missing DLLs).
  Exact compressed size to be confirmed from the CI artifact.
- Committed as 22751a8 on fix/windows-x86_64-runtime-and-arm64, pushed to
  origin, and verified via CI run 29641872959 (create_release=false) — see
  "CI verification (hard data)" below.

### CI verification (hard data)
Dispatched build.yml on fix/windows-x86_64-runtime-and-arm64 (run 29641872959,
create_release=false). Result: run completed success; all 8 build jobs green
(Cargo tests, Windows EXE x86_64, Windows EXE arm64, macOS APP arm64/x86_64/
universal, Linux AppImage arm64/x86_64); Publish release assets correctly
skipped.

Downloaded both Windows artifacts (gh run download 29641872959) and inspected:
- windows-exe (x86_64): flac-chop.exe PE Machine 0x8664 (x86-64); 32 root
  DLLs = the 28 MinGW/third-party runtime DLLs + 4 Qt6 — matches the local
  build exactly. The fix landed on CI.
- windows-exe-arm64 (arm64): flac-chop.exe PE Machine 0xAA64 (a genuine
  aarch64 Windows PE); 25 root DLLs bundled, including libc++.dll (the
  LLVM-mingw C++ runtime — CLANGARM64 uses libc++, not libstdc++) plus
  ICU/freetype/harfbuzz/glib/pcre2/zlib/zstd/brotli. The fixpoint ldd-walk
  captured the arm64 dep tree (which differs from x86_64: no
  libgcc_s/libwinpthread/libstdc++-6; libc++.dll instead) correctly.

arm64 is CI-built + arch/dep-verified but NOT runtime-tested on an arm64
device locally. The windows-11-arm runner provisioned with no queue issue;
the dtolnay stable-aarch64-pc-windows-gnullvm toolchain + CLANGARM64 Qt6
linked cleanly on the first run.

---

## 2026-08-31 (session) — 6-bit profile: remove dither, pure MISRC-style requant

### Problem (user-reported)
"16msps 6-bit profile needs fixing ... massive bSNR diff and the quality is
noisyer, 40msps is clean 20msps is very slightly lower but 6-bit modes just
take a massive dip in quality ... make an adjusted PAL profile more in-line
with the original GUI radio script/math"; then: "remove dither entirely as it
affects compression efficiency".

### Root cause (verified against hard data)
- Old 6-bit impl: `sox ... -b 8 out trim sinc dither -p 6` — TPDF dither on
  a full-scale 6-bit grid. Measured on the 16 msps test cut (48M samples vs
  the 8-bit baseline): mean|dev| = 433.5 s16, rms dev = 527.8 s16 ≈ 2.06 int8
  LSB of pure added noise on a signal with rms 830 — and 29 distinct levels.
- MISRC-GUI reference math (extract.c / misrc_capture.c): bit-depth reduce is
  a pure arithmetic shift + saturate (`true12 >> 4`), NO dither; full ADC
  range maps to container full range (`pad` convention = <<4 fill; DdD 10-bit
  unpack in lddecode does the same: `(val-512) << 6`).
- SoX auto-dithers every 8-bit write by default (CLI -D disables it):
  measured 2,134,448 of 6,400,000 samples differ between -D and default on a
  1s real trim — so even plain 8-bit cuts were getting auto-dither noise.

### Fix (core/src/chop.rs, both backends)
- `-D` (global --no-dither) on every sox invocation: no dither anywhere.
- 6-bit = pure requantization onto a 64-level grid across the source full
  scale, stored filling the 8-bit container (values = 4·round(v/4), MISRC
  full-scale convention, never clipped). SoX has no mid-chain quantizer, so
  it is two passes: pass 1 `vol 0.25` + 8-bit sink rounding, pass 2 `vol 4`
  (lossless integer rescale). Same logic in shell-out (two sox runs + temp
  file, cancel-safe cleanup) and static-sox (two chains, temp file).
- `dither -p 6` removed everywhere; docs updated (readme.md, module docs).
- New `core/examples/chop_convert_cli.rs` exposes the GUI conversion path
  (rate + bits + sinc + is_rf) for headless validation.

### Validation (hard data)
Real source: India-wedding-pal 40 MSPS 8-bit 145 GB file, 4s→15s cut.

RF sample noise added vs the 16 msps 8-bit baseline (rms, s16 units):
- old `dither -p 6`: 527.8
- no-dither 6-bit grid (rust core output == manual reference): 341.97
  → 3.8 dB less injected noise; 29 distinct levels, all multiples of 4.

File sizes (11 s @ 16 msps): 8-bit 76.5 MB, dithered 6-bit 48.1 MB,
no-dither 6-bit 43.8 MB (−9% vs dithered, −43% vs 8-bit).

Decode bPSNR (vhs-decode --system PAL --tf VHS --ts SP -f N -t 4, n=451
fields, same command as the previous test set):
- 40 msps 6-bit: 29.82 → 32.13 dB (+2.31; 8-bit ref 32.69)
- 16 msps 6-bit: 27.53 → 30.22 dB (+2.69; 8-bit ref 32.12)

Validation: cargo test --release 62/62 pass; GUI relinks and runs; both
cuts generated through the actual core path (probe → plan → chop) with
RF_ Vorbis tags rewritten (metaflac verified).

---

## 2026-09-01 (session) — multi-format inputs: WAV / raw PCM / .ldf / magic sniffing

### Goal (user request)
"Test something practical, also add support for .u8/.u16/.s8/.s16 and
recognize .ldf as flac and for unknown file extensions check if they have
wav/flac headers."

### What was implemented
**`core/src/probe.rs`** — container-agnostic probe:
- `sniff_format()`: magic-based sniffing (`fLaC` → FLAC, `RIFF`+`WAVE` → WAV)
  with extension fallback (`.ldf` → FLAC, `.u8/.u16/.s8/.s16/.r8/.r16` → raw,
  `.raw`/`.bin` → u8). New `InputFormat` enum carried in `ProbeResult.format`.
- WAV parsing rewritten as a RIFF chunk walker (fmt + data, odd-byte padding,
  WAVE_FORMAT_EXTENSIBLE), replacing the incomplete parse.
- `probe()` dispatches FLAC / WAV / raw. Raw: total = file_size /
  bytes-per-sample; rate ONLY from the `<n>msps` filename hint (hard error
  without one). WAV rate rule: audio rates as-is, header >1 MHz = real RF,
  else /1000 (via `rate::resolve_wav_rate`).

**`core/src/chop.rs`** — `ChopOptions` gained `input_format`,
`input_rate_hz`, `input_channels` (None = sniff/derive). `sox_input_args()`
builds the pre-input-path SoX args: FLAC → none; WAV → `-r` pin only for
real-rate RF headers (>1 MHz, pinned to /1000 so sinc cutoffs keep
FLAC-path semantics); raw → `-t <type> -r <rate> -c <ch>` where rate =
real/1000 for RF (identical to the equivalent FLAC's stream rate) or the
real rate for audio. Both backends consume it (shell-out args; static-sox
passes encoding/signal hints to `sox_open_read`).

**`core/src/ffi.rs` + `gui/flacchop.h`** — `FcProbe.format: u32` appended
(ABI-append-only; 0=flac 1=wav 2=u8 3=s8 4=u16 5=s16). Header updated in
lockstep; `fc_chop` relies on chop-time auto-sniffing.

**GUI/CLI** — file dialog filters + drop acceptance extended
(`.flac .ldf .wav .u8 .u16 .s8 .s16 .r8 .r16 .raw .bin`; drops of any local
file are handed to the probe, which reports clear errors for junk). Probe
info label shows `raw PCM (rate from filename)` for format ≥ 2;
`flac-chop --probe` prints the sniffed format. `probe_cli` prints it too.

### Validation (hard data)
`cargo test` 70 unit + 6 ffi integration pass (incl. new sniff/WAV/raw/rate
tests). GUI relinks (cmake --build build: Built target flac-chop).

Real-data end-to-end (source: flac-chop-test/03_16msps_8bit.flac, an 11 s
16 MSPS RF cut; copies in flac-chop-test/fmt-test/):
- probe agreement across formats (all: real_rate 16000000 Hz, is_rf=true,
  total 176000000, 11.000 s): .xyz (FLAC magic) → flac; .wav (16000 kHz-
  convention header) → wav; .u8 (176000000 bytes) → raw u8, rate from the
  `16msps` filename hint, total from file size.
- identical 4 s→6 s cut through chop_cli on all four inputs (original FLAC,
  .xyz, .wav, .u8): plans identical (start 64,000,000 + len 32,000,000 at
  16e6 Hz, is_rf=true); decoded cut outputs (sox → u8) are byte-identical
  (md5 c3b0b967cc4ca5d07f5ade7d830723e9 for all four; explicit cmp PASS).
- raw-sourced cut carries rewritten RF tags: RF_SAMPLE_RATE=16000000,
  RF_TOTAL_SAMPLES=32000000000, RF_SAMPLE_RATE_KHZ=16000; soxi: 32,000,000
  samples = 2.000 real s at 16 MSPS.

### Honest caveats
- Raw inputs assume mono (cxadc/DdD convention); stereo raw needs an explicit
  channel override (GUI doesn't expose one yet — stereo raw must go via WAV).
- 16-bit raw files are treated as little-endian (cxadc/DdD convention); no
  big-endian detection.
- The static-sox backend passes the equivalent encoding/signal hints to
  `sox_open_read` and compiles, but is validated by unit tests only — a
  prebuilt static libsox isn't part of the default local build, so the
  end-to-end real-data test above ran the default shell-out backend.
- chop_cli now mirrors the GUI and passes `is_rf` from the probe (previously
  default options under-reported RF for headless runs).

## 2026-09-06 — STREAMINFO repair validation + lofty tag-write corruption fix

### Context
The MISRC HiFi writer never finalizes STREAMINFO: a 2,165,570,800-sample
capture declares 2,165,571 (real/1000). SoX trusts the declared total and
refuses every cut past it, and worse, exits 0 with a header-only output.
`streaminfo.rs` (added earlier this session) patches the 36-bit total in place
from the authoritative `RF_TOTAL_SAMPLES` tag before cutting.

### Bug found by validation: lofty 0.18 tag rewrite corrupts cut outputs
Ran the full pipeline on a real capture (VHS_PAL_SP_Tape_03 hifi_rf_8-bit
10msps, 972,426,305 B, declared 2,165,571 / tag 2,165,570,800, header rate
10000 Hz = /1000 convention). The cut + STREAMINFO repair worked, but the
lofty-based `rewrite_cut_tags` produced a file that FAILS `flac -t`
(LOST_SYNC). Hard data on the corrupt file (vs a manual sox reference of the
same cut):
- metadata blocks claim frames start at 1,295; they physically start at 1,296
  (stray 0x04 byte after the PADDING block, first frame sync 0xFF clobbered)
- `chop[1296:] == ref[221:]` over all 20,476,532 remaining bytes → the entire
  frame stream was intact but displaced by exactly one byte
- isolated repro: `tag_rewrite_cli` on a known-good sox output reproduces the
  corruption with no sox involved → the lofty `save_to_path` writer is at
  fault (second lofty defect after the padding-less panic).
Note: lofty reports success (no panic), so the existing catch_unwind guard
did not fire — silent corruption.

### Fix: manual FLAC metadata splice (tags.rs rewritten, lofty dropped)
`splice_vorbis_comment`: parse the metadata chain, replace the
VORBIS_COMMENT payload (drop owned keys, append fresh values from the output's
own STREAMINFO, keep vendor + all other comments), copy every other block and
the audio frames byte-for-byte, self-verify (chain re-parses to its own end;
file size == new metadata + original frames exactly; frame sync at the new
frame start), then atomic rename. lofty removed from Cargo.toml.

### Validation (hard data, copies in /tmp/fc-val — original untouched)
`cargo test`: 81 core + 6 ffi pass. GUI relinks (Built target flac-chop).
Real capture, cut 100 s + 5 s at the 10 MSPS HiFi profile (`sinc -n 2500
0-3050`):
- unrepaired copy: sox trim 1e9s → "Start position is after expected end of
  audio", exit 0, 220-byte header-only output (the bug the repair fixes)
- chop's in-place repair == independent python 36-bit patch: 0 differing
  bytes in the header
- 8-bit: `flac -t` ok; decoded audio md5 9e4211e7b276476ad37488640cdf89b6 ==
  manual sox reference (bit-identical)
- 6-bit: `flac -t` ok; 50,000,000 samples, zero non-multiples-of-4 (pure 6-bit
  grid, no dither), peak 40; RF tags rewritten
  (RF_TOTAL_SAMPLES=50000000000, RF_SAMPLE_RATE=10000000,
  RF_SAMPLE_RATE_KHZ=10000, DURATION_SECONDS=5000.000000, LENGTH=5000000)
- splice rewrite alone on a known-good sox output: `flac -t` ok, decoded
  audio unchanged, tags updated correctly

### MISRC-GUI in-place tag method adopted (same day, follow-up)
Copied the metadata writing method from MISRC-GUI (`misrc_tools/common/
flac_writer.c` reserves a 4096-byte PADDING right after the VORBIS_COMMENT;
`gui_record_finalize_flac_metadata` updates tags in place via
`FLAC__metadata_simple_iterator` with `use_padding=true` — explicitly
replacing "the old chain-write path which rewrote the entire multi-GB FLAC
file to a temp copy").

`rewrite_cut_tags` now updates the VC block in place (no temp file, no
full-file rewrite, frames never touched):
1. adjacent PADDING absorbs the delta (MISRC `set_block(use_padding=true)`
   equivalent) — applies to MISRC-GUI-written captures as-is;
2. SoX cut layout (STREAMINFO → VC → frames, no padding): the vendor string
   is trimmed by exactly the growth (or a PADDING block is inserted for the
   slack on shrink) so the region covers the same bytes;
3. only when nothing fits (huge growth, tiny vendor) does the full splice
   run — and it now leaves a MISRC-style 4096-byte PADDING after the VC so
   the fallback cannot recur on that file.
Two bugs caught by the new tests before any real data touched: the inserted
PADDING header was written as type 0 (0x80) instead of type 1 (0x81), and the
fallback path did not grow an existing too-small padding to 4096.

Validation (hard data, real capture copies in /tmp/fc-val):
- `cargo test`: 85 core + 6 ffi pass.
- In-place rewrite on the real sox cut: file size unchanged
  (20476753 B), no `.tmp-tagsplice` left, `flac -t` ok, decoded audio
  bit-identical to the manual reference, RF tags updated.
- Full end-to-end chop (repair + cut + in-place tags): `flac -t` ok, decoded
  md5 9e4211e7b276476ad37488640cdf89b6 == manual sox reference.
- GUI relinks (Built target flac-chop).

---

## 2026-09-30 (session) — Ogg FLAC `.ldf` support (user-reported .ldf failures)

### Problem
Users reported FLAC-Chop failing on `.ldf` files. Reproduced with a real
capture (`Opening to Pretty in Pink (US VHS, 1986).ldf`, 1.19 GiB, 40 kHz-header
mono 16-bit): `probe error: not a FLAC stream (missing fLaC marker)`.

### Root cause (verified)
Real `.ldf` files are **Ogg-wrapped FLAC** (`OggS` at byte 0; `fLaC` only inside
the first page). vhs-decode `scripts/ld-compress` and `scripts/windows/lds-compress.bat`
write them with `ffmpeg … -acodec flac -f ogg out.ldf`. Earlier code assumed
".ldf = native FLAC" (`sniff_format`, `find_audio_offset`, claxon, SoX). Also:
- `soxi`/`sox` without `-t flac`: "no handler for file extension `ldf'"
- the bundled static SoX is `--without-ogg` (libFLAC `WITH_OGG=OFF`), so passing
  `-t flac` would not have fixed release builds either.
- `generate_output_path` reused the input extension, naming cuts `x-cut.ldf`
  (SoX picks the OUTPUT format from that extension).
- The piped ffmpeg write leaves STREAMINFO `total_samples` = 0.

### Fix
New `core/src/ogg.rs` (+ wiring in probe.rs / chop.rs / vorbis.rs / ffi.rs / GUI):
- `sniff_ogg` / `InputFormat::OggFlac` (FFI format code 6, appended last).
- `read_header` (mapping header + metadata packets → native metadata chain so
  claxon reads STREAMINFO/Vorbis tags), CRC-32-verified page reader.
- `last_granule`: exact length from the last valid page (64-bit; survives a
  truncated tail by taking the last CRC-valid page).
- `remux_window`: binary search over granule positions (~25 probes for a deep
  cut), start at ANY page — packets routinely span pages, so a leading partial
  packet is skipped and the window's first sample is derived from the first full
  frame's header number, then cross-checked (last granule − start must equal the
  summed block sizes of the copied frames). Frame numbers rebased to 0 with
  CRC-8/CRC-16 recomputed so the temp file is a valid standalone FLAC (libFLAC
  seeks rely on frame numbers). Source Vorbis comments carried through.
- `chop_with_options` is now a wrapper: Ogg input → remux window → existing
  pipeline (SoX / 12-bit / static-sox) with start shifted by `first_sample`;
  temp file next to the output, removed by a drop guard.
- `total_samples_from_ogg` appended to `FcProbe` (+ `flacchop.h`).
- Extra fixes found on the way: output always `.flac`; `validate_cut_output`
  no longer rejects legitimate tiny cuts (<200 B, e.g. a 4-sample cut) — it now
  compares the file size to the real metadata end; clear errors for non-FLAC
  Ogg / `.lds` / ID3v2-prefixed FLAC; two pre-existing `static-sox` compile
  errors fixed (CString `?` conversion, moved `Option`).

### Validation (hard data)
- `cargo test --release`: 131 unit + 6 + 11 integration pass (incl. sample-exact
  windows over synthetic Ogg FLAC built from the in-tree enc12 encoder with real
  lacing, continued packets and granule-less pages; corrupt page → hard error;
  truncated tail; cancel).
- Real file, `probe_cli`: total 1890582528 samples (= ffprobe duration_ts = full
  ffmpeg decode byte count / 2), 47.265 s at 40 MSPS, provenance ogg-granule, 5 ms.
- Real-file cuts vs an independent `ffmpeg atrim=start_sample:end_sample`
  md5 of the decoded s16 (head, mid, 1 ms mid, near end, past end, last 4
  samples): all identical, `flac -t` ok, 0.1–2.6 s each.
- Conversion path: 20 MSPS + 8-bit + sinc from the .ldf has the same md5 as the
  same range from an equivalent native FLAC; 12-bit and 6-bit profiles ok.
- Shipped `flac-chop` binary: `--probe`, `--probe --json`, directory-output cut
  (`…-cut.flac`), md5 equal to the ffmpeg reference.
- `cargo check --features static-sox` passes; it could NOT be linked/run here
  (no static libsox in this environment).
- GUI behaviour NOT yet confirmed by the user (only built; CLI exercised).

### Known limits
- Ogg FLAC metadata is read-only in the editor (cannot rewrite Ogg headers).
- Multiplexed/chained Ogg streams: only the first logical FLAC stream is used.
- FLAC-with-ID3v2 and `.lds` get explicit errors, not support.

---

## 2026-12-04 (session) — SoX + loading cleanup pass

Full write-up with every command and result:
`prompt_logs/PROMPT_sox_loading_cleanup_20261204.md`. The design points worth
keeping in mind:

### The Linux AppImage's SoX could not read FLAC on a clean machine
Ubuntu builds SoX `--with-dyn-default`: the format handlers are separate
plugins (`libsox_fmt_flac.so`, package `libsox-fmt-base`) that libsox loads
with libltdl from a directory compiled into the library
(`/usr/lib/x86_64-linux-gnu/sox`). The AppImage job copied `/usr/bin/sox` and
let linuxdeploy bundle its DT_NEEDED libraries — the plugins are dlopen'ed, so
they were never bundled, and there is no environment override for the path.
Result: on any host without that package (no system SoX, a non-Debian
distribution, a different multiarch triplet) the bundled SoX starts, answers
`--version`, and fails every cut with `no handler for detected file type
'flac'`. CI never saw it: the runner has the plugins installed and only
`--version` was checked.

- The AppImage now bundles the `sox` built by `deps/build-sox-static.sh`
  (FLAC linked in, no plugin loader; libm/libgomp/libc are its only dynamic
  libraries). That script had CRLF line endings and could not run on Linux at
  all (`set: pipefail: invalid option name`); `.gitattributes` now pins `*.sh`
  to LF.
- CI runs a real cut through the packaged AppImage with every host SoX plugin
  directory hidden behind a tmpfs and nothing on PATH.
- The core asks every SoX candidate `--help-format flac` and skips one that
  cannot do FLAC (a broken bundled copy falls through to a working PATH one);
  with none left the message names the missing package.

### STREAMINFO `total_samples` is not something SoX can be handed
libFLAC refuses to seek to a sample at or past the declared total, and SoX
turns the failed seek into end-of-file. Three kinds of capture trip that:
36-bit wraps (anything past 2^36 samples: 57 min at 20 MSPS, 28.6 min at
40 MSPS), MISRC's count/1000 headers that cannot be repaired in place (the
real count does not fit the field, or the source is read-only), and
unfinalized captures (total 0) whose last frame was cut off mid-write —
libFLAC's first seek probe lands on the broken frame and the seek fails for
every start > 0.

`core/src/flacseek.rs` finds the frame holding a sample by bisecting the
file: a candidate is accepted only when its header matches STREAMINFO and the
next sequentially-numbered header follows at a distance where this frame's
CRC-16 checks out (or the frame runs to EOF with a valid CRC-16, or — for a
last frame followed by junk — it decodes). The cut then goes to SoX over
stdin as `-t flac -`: a synthesized header (total = 0, MD5 cleared, the
source's Vorbis comments) followed by the file's own bytes from that frame.
Nothing is decoded or re-encoded. Used only where the direct read cannot
work (cut end > declared total; or total 0 and start > 0); a cut SoX can
reach by the header still reads the file exactly as before (same output
hash).

The same locator gives:
- `tail_total`: the length of an unfinalized capture from its last complete
  frame, replacing the whole-file frame-header walk as the first choice
  (the walk stays as the fallback). It does not count a truncated last frame
  (the walk did — by header only — so a cut "to the end" ran into it).
- 12-bit cuts that start decoding at the cut (claxon cannot seek): both the
  pure-Rust trim and the s16 feed.

### Things that looked fine and were not
- The progress parser searched SoX's `-S` output for `overall:`, a field no
  SoX prints. Progress is now `Out:` samples over the expected output count
  (`In:` is the read position within the WHOLE input and is 0 for a pipe).
- The stdin feeders treated a closed pipe as a successful write and carried
  on to the end of the source.
- `verify.rs` never found the `data` chunk of an ordinary WAV (it re-skipped
  the `fmt ` chunk it had just read), and windowed multichannel sources in
  samples instead of frames.
- Sync Edit's run loop captured locals of a function that had returned; the
  `std::async` futures' destructors blocked the GUI thread until every job
  was done.

### SoX on Windows takes a pipe for seekable
The first Tests run on the push (3ea85cf) failed 5 of the new tests on
Windows: every streamed FLAC cut came out empty, and a 12-bit cut that ran
out of input was accepted. MSYS2 builds SoX from a git snapshot (f3094754)
whose `is_seekable()` is `!fseek(fp, 0, SEEK_CUR)`, and that succeeds on a
Windows pipe. When `trim` is the first effect and starts past 0, the `sox`
command then seeks the input instead of reading up to the start; the FLAC
reader accepts the seek and the decoder cannot carry it out on a pipe, so
no audio comes back. Ubuntu's libsox (a 2019 snapshot) still checks for a
regular file, which is why Linux never showed it. Piped inputs now get
`trim 0s <skip+len>s trim <skip>s <len>s` (nothing for the shortcut to
seek), and a piped FLAC cut is also checked against the output's sample
count rather than only SoX's warning text. Found by CI only; not reproduced
locally (it needs that SoX build).

### Status
Committed and pushed to master on 2026-12-04 (3ea85cf); the Windows fix
above and the tests.yml move from the retired macos-14 runner to macos-15
followed in the next commit, verified on Linux only when written. Still
unconfirmed: the GUI
changes on screen (they were driven only through the offscreen harness) and
the build.yml packaging changes on real runners. build.yml runs on PRs, `v*`
tags and manual dispatch, not on a push to master — a push only triggers
tests.yml. The first build.yml run after this commit is the one that proves
the plugin-free SoX build and the clean-host AppImage check.
