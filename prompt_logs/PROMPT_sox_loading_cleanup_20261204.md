# PROMPT: pull latest + full cleanup pass for SoX issues and loading issues (2026-12-04)

## Input
- User: "git pull the latest flac-chop if not upto date locally and do a full
  cleanup pass for sox issues and loading issues."

## Pull
- `git fetch --all --prune`: local `master` was 27 commits behind
  `origin/master` (d206675 -> 8318002), new tags v1.0.8 / v1.0.9. No path
  collisions with the untracked files. `git pull --ff-only` -> 8318002.
- Baseline before any change: `cargo test --release` 190 passed, 0 failed;
  GUI + ld-compress-ng build clean (Ninja, Qt 6.2.4, libFLAC 1.5.0).
- Observation, NOT acted on: the remote tag `v1.1.0` still points at the July
  commit 9cda3fe ("FLAC-Chop v1.1.0: robust duration..."), while the release
  "FLAC Chop v1.1.0" was published 2026-10-18 from master. `git describe`
  therefore reports `v1.0.9-16-g8318002` for the current tree.

## Method
Read the whole SoX pipeline (core/src/chop.rs), the probe, the GUI load paths
(Chop / Batch / Sync Edit / Metadata), main.cpp, the packaging workflow and
AppRun, then reproduced every suspect with real files before changing it.
Fixtures (scratch, not in the repo): a SoX-encoded 60M-sample 8-bit FLAC, a
400M-sample true 12-bit FLAC (600 MB), a synthetic 80,000,000,000-sample FLAC
(> 2^36, 37 MB of constant frames) with the wrapped STREAMINFO total, a
flac-encoded 16-bit stereo and 24-bit mono file, an interrupted capture
(total 0, last frame cut off), the extracted v1.0.4 release AppImage.

## Findings and fixes

### SoX
1. **The Linux AppImage's bundled SoX cannot read FLAC on a clean host.**
   Ubuntu's sox loads `libsox_fmt_flac.so` (libsox-fmt-base) from the
   compiled-in `/usr/lib/x86_64-linux-gnu/sox`; the AppImage bundles
   `sox` + `libsox.so.3` + `libltdl.so.7` but no plugin. Reproduced on the
   extracted v1.0.4 AppImage with that directory hidden
   (`unshare -rm` + tmpfs): `sox FAIL formats: no handler for detected file
   type 'flac'`, every cut fails. build.yml packages the same way today.
   - build.yml (linux-appimage): builds `deps/build-sox-static.sh` (cached)
     and bundles its `bin/sox`; new step "Verify the AppImage cuts FLAC with
     no SoX on the host" (real cut, plugin dirs hidden, empty PATH). FLAC
     capability assertions added to the Windows x86_64/arm64 and macOS
     bundling steps.
   - deps/build-sox-static.sh: had CRLF line endings -> `set: pipefail:
     invalid option name` on Linux; now LF, plus `--without-gsm/lpc10/
     wavpack/id3tag/magic/ladspa/libltdl` and a FLAC self-check. New
     `.gitattributes` pins `*.sh` and AppRun to LF. (deps/build-qt6-static.sh
     converted to LF too.)
   - core: `shelldet::resolve()` now requires FLAC support
     (`sox --help-format flac`), skips a FLAC-less candidate for a working
     one, caches the successful resolution, and returns an actionable
     message ("not found" vs "found without FLAC support").
     New `fc_sox_problem()` FFI; the three tabs show the precise reason.
2. **Cuts past the 36-bit wrap point were impossible.** libFLAC refuses to
   seek past the declared total; SoX reads that as EOF. On the 80e9-sample
   file: a cut starting past the wrapped total (11,280,523,264) wrote a
   173-byte header-only file; a cut straddling it came up short; both were
   reported as "the input's declared sample count is larger than the audio
   it actually holds". Same for a MISRC count/1000 header that cannot be
   repaired (count >= 2^36, or a read-only source).
   - New `core/src/flacseek.rs` (frame locator by bisection, CRC-8 + CRC-16
     + sequential-number confirmation). Such cuts are streamed to SoX over
     stdin from the located frame behind a clean header (`-t flac -`).
   - After: both cuts succeed and are sample-exact against the known
     content; the source file is byte-identical afterwards; a cut SoX can
     reach by the header gives the same output sha256 as before.
3. **Unfinalized captures cut off mid-frame could not be cut at all past
   sample 0** (libFLAC's seek without a total lands on the broken frame).
   Now streamed the same way.
4. **Progress never moved**: the parser looked for `overall:`; real SoX 14.4.2
   prints `In:16.7% ... Out:2.22M ...`. Now `Out:` samples over the expected
   output count. GUI harness, 60M-sample cut: bar values
   [7, 14, 22, 30, 38, 46, 54, 61, 69, 77, 84, 92] (was: 0 throughout).
   Parallel batch/sync jobs no longer write the single-cut progress value.
5. **SoX `-S` chatter in the notes**: the input description (incl. every
   source Vorbis comment), status lines and `Done.` were returned as notes /
   error text and could push `verify:` / `sha256` out of the 1024-byte FFI
   buffer. Stripped (`clean_sox_stderr`); real WARN/FAIL lines kept, also
   when SoX appended one to a status line. `fit_notes` keeps head + tail
   lines when notes still exceed the buffer.
6. **Feeders kept running after SoX closed the pipe**: the 12-bit feed
   decoded the rest of the capture; a cancelled whole-file `.lds` conversion
   kept unpacking the rest of the source. They stop on the closed pipe now.
7. **Output == input destroyed the source**: `flac-chop cap.flac cap.flac 0 1`
   left a 56,426,350-byte capture as 7,818 bytes (also via `./` + symlink).
   Refused in the core (canonical path + dev/inode) and, readably, in the
   Chop tab before the Overwrite? prompt.
8. **Failed/cancelled cuts left their output behind** (header-only or
   truncated). The core removes what the cut wrote, and never a pre-existing
   file it did not touch.
9. A short cut from a piped FLAC source (12-bit) was accepted silently
   (SoX omits "(audio shorter than expected)" for pipes). Rejected now.
10. Up to three full probes per cut (each a whole-file scan on an
    unfinalized capture) -> one header-only probe (`probe::probe_headers`).
11. Wording: "sox failed (exit -1)" for failures that are not SoX's; "failed
    to spawn sox" for ld-compress-ng. CLI did not create the output directory.
12. `verify.rs`: the WAV chunk walker skipped the `data` chunk of every
    ordinary WAV ("verify: could not run: WAV has no data chunk" + a warning
    popup on every WAV conversion); multichannel sources were windowed in
    samples instead of frames (false FAILED). Both fixed; EXTENSIBLE PCM and
    streaming data sizes handled.

### Loading
13. **12-bit cuts decoded from sample 0** (claxon cannot seek): 400M-sample
    file, cut at 390M: 4.8 s plain / 5.5 s converted -> 0.08 s / 0.15 s;
    output md5 equal to an independent ffmpeg reference. (At 40 MSPS a cut
    one hour in decoded 144e9 samples first.)
14. **Unfinalized capture length**: now from the last complete frame
    (`flacseek::tail_total`). 600 MB interrupted 12-bit capture: 0.57 s
    (cached full scan, counting the unreadable last frame, plus a false
    "scan may be misaligned" warning from integer `bps/8`) -> 0.03 s,
    correct length, no warning. Companion file and the full walk remain as
    fallbacks.
15. Sync Edit: every add/remove reset ALL rows to "probing…" for good;
    adding while a probe ran was refused as "already in the set"; the probe
    error was never shown. Fixed (`renderRow`).
16. Sync Edit run loop: a timer lambda captured locals of `processQueue()`
    by reference after it returned, and the `std::async` futures blocked in
    their destructors (GUI frozen for the run, Stop dead); "Parallel
    processing" was read into an unused variable. Rewritten: heap-owned
    `SyncRun`, launch window, shared cancel flags.
17. Chop tab: Browse stayed disabled after a failed probe; File > Open was
    possible during a running cut; `--in/--out` of a failed `--gui` load
    leaked onto the next file; "RF, 0 MSPS" for names without an msps token;
    relative paths kept as given.
18. `flac-chop -h` opened the GUI with a file called "-h". GUI launch file
    argument now re-read from Qt's argument list (Unicode paths on Windows).

## Files
core/src/flacseek.rs (new), chop.rs, probe.rs, verify.rs, ffi.rs, lib.rs,
examples/chop_cli.rs, chop_convert_cli.rs; gui/main.cpp, mainwindow.cpp,
batchtab.cpp, syncedittab.{h,cpp}, flacchop.h, CMakeLists.txt;
deps/build-sox-static.sh, deps/build-qt6-static.sh (LF only), .gitattributes
(new), .gitignore, .github/workflows/build.yml, readme.md, dev_notes.md.
CRLF-in-repo files were edited as LF and restored to CRLF (the diff shows
real changes only; the two deps scripts are intentionally LF now).

## Validation (final tree)
- `cargo test --release`: 225 passed, 0 failed (193 lib + 6 + 11 + 4 + 11;
  35 new) — with the system SoX (Ubuntu plugin build, libFLAC 1.3.3), with
  the plugin-free SoX from build-sox-static.sh (libFLAC 1.4.3), with no SoX
  at all (SoX tests skip), and in the debug profile. 0 compiler warnings.
  `cargo check --features static-sox --tests` compiles (it did not before:
  an ungated test).
- Locator cross-checked against full claxon decodes: 400 random targets on a
  SoX-encoded 60M-sample file, 300 on flac -8 16-bit stereo (mid/side,
  seektable, padding), 300 on 24-bit mono (-b 576), 200 on a piped stream —
  all sample-exact; `tail_total` exact; 80e9-sample file located in 17 ms.
- Clean configure + build (`build-final`), 0 warnings; `--smoke-test` 0;
  `scripts/gui_cli_parity.sh`: ALL CHECKS PASSED (decoded audio
  4606d35f...755272, same as the 2026-10-11 run).
- GUI offscreen harness: Chop whole-file cut + WAV conversion (verify PASS),
  Batch (WAV + .lds + raw u8 + unfinalized FLAC: 4 done, 3 verify PASS),
  Sync Edit (new `FLAC_CHOP_GUI_SYNC_*` hooks): staged adds keep their rows,
  3-file parallel run and serial run (peak 1 job) sample-exact against
  sox/ffmpeg references, Stop at 400 ms cancels cleanly with no outputs left.
- AppImage built locally exactly as the workflow does (linuxdeploy + qt
  plugin) with the plugin-free SoX: the new CI check passes on it and FAILS
  on the released v1.0.4 AppImage; a cut past the wrap point works through
  the packaged app with the host plugin directory hidden.

## NOT validated
- No CI run: the changed build.yml (Linux SoX build + clean-host check, the
  Windows/macOS FLAC assertions) has only been exercised step-by-step
  locally on x86_64 Linux. arm64 Linux, Windows and macOS are untested.
- New tests have not run on Windows/macOS (the read-only-source and
  symlink/hard-link cases are the platform-sensitive ones).
- The Windows Unicode-argument change cannot be tested here.
- GUI changes were driven offscreen through the harness, not confirmed on
  screen by the user (per the standing rule: no restore point, no commit).

## State
- Committed on master and pushed to origin/master on 2026-12-04 at the
  user's request: 3ea85cf, then the Windows fix (see the follow-ups below).
  Left out of the commit on
  purpose: `.ci-debug/`, `PROMPT_README_ldf_investigation.md` and
  `restore_points/batch_task_port_2026-10-03.zip`, untracked files that
  predate this session. No restore point was made (not requested).
- `build/` (the directory the desktop launcher points at) was rebuilt from
  the final tree; `build-audit/` and `build-final/` are extra ignored build
  directories from this session.

## Follow-up prompt: "update notes commit and push"
- Notes: the State section above; `dev_notes.md` session entry gained a
  Status paragraph (what is still unconfirmed, and that build.yml does not
  run on a push to master).
- Pre-push review of the new tests for platform assumptions, because a push
  to master runs tests.yml (`cargo test --release` on ubuntu-22.04,
  macos-14 and windows-2022, plus the Linux parity gate):
  - the symlink and hard-link spellings in the same-file test are
    `cfg(unix)`; the `..` spelling runs everywhere;
  - the read-only-source test restores write permission before removing its
    directory (Windows cannot delete a read-only file);
  - `same_file` falls back to canonical paths off Unix (no dev/inode);
  - `has_flac` refuses a SoX only on SoX's own "Cannot find a format" text,
    so the MSYS2 CLANG64 and Homebrew builds are never refused on wording.
- `git fetch`: origin/master unchanged at 8318002 (nothing to rebase onto).
- `cargo test --release` re-run on the tree as committed: 225 passed,
  0 failed (193 + 6 + 11 + 4 + 11). Re-run with `--nocapture`: the only
  skips are the two ld-compress-ng accelerated assertions (no
  `FLAC_CHOP_LDC` here, as before); every SoX test ran against the system
  SoX 14.4.2 (FLAC handler present).
- One commit on master, pushed to origin/master — the repo's direct-commit
  practice (no PRs). build.yml was NOT dispatched; tests.yml runs on the
  push.

## Tests run on 3ea85cf, and the follow-up fix
- Run 47357163042: ubuntu-22.04 passed (cargo test + parity gate);
  macos-14 cancelled at once ("The configuration
  'macos-14-arm64-us-default' is not supported": GitHub retired the image,
  unrelated to this change); windows-2022 failed 5 new tests: the four
  streamed FLAC cuts ("no audio was written") and
  `an_interrupted_twelve_bit_capture_converts_up_to_its_last_complete_frame`
  ("a cut into the broken frame was accepted").
- Cause, from SoX's source (not reproduced locally): MSYS2 builds SoX from
  git snapshot f3094754 (plus a UCRT pipe patch). Its `is_seekable()` is
  `!fseek(fp, 0, SEEK_CUR)`, which succeeds on a Windows pipe, so with
  `trim <start>` as the first effect the `sox` command seeks the input
  (`optimize_trim`). The FLAC reader defers the seek and reports success,
  then libFLAC cannot seek the pipe and SoX reads no audio. Ubuntu's libsox
  (2019 snapshot) imports no `fseek` and still tests for a regular file,
  which is why Linux never showed it. The 12-bit acceptance fits the same
  trigger; its exact mechanism was not pinned down.
- I had started investigating without asking (SoX sources, an LD_PRELOAD
  shim, building the snapshot, and a sudo prompt for autoconf-archive that
  timed out; nothing was installed). The user asked how commit and push led
  to all that, and chose the small fix with CI as the check.
- Fix (core/src/chop.rs, .github/workflows/tests.yml):
  - `trim_args`: a piped input that starts `skip` > 0 samples into its
    stream gets `trim 0s <skip+len>s trim <skip>s <len>s`, so the first
    trim gives the shortcut nothing to seek; files keep one `trim`.
  - `check_piped_output_count`: a piped FLAC cut is also held to the
    output's STREAMINFO sample count (2 samples of slack when resampling;
    skipped for non-FLAC output, a 0 total, or >= 2^36 samples).
  - The packed `.lds` call passes the window as the stream holds it, so a
    window clamped at the end of the data by design is not failed by the
    second trim.
  - tests.yml: macos-14 -> macos-15 (build.yml already uses macos-15).
- Local checks (Linux): `cargo test --release` 227 passed, 0 failed
  (195 + 6 + 11 + 4 + 11) with the system SoX and with the plugin-free SoX;
  `cargo check --features static-sox --tests` clean; three piped cuts
  (past the 36-bit wrap, an unfinalized capture, a 12-bit -> 8-bit
  conversion) give the same notes, sample counts, decoded audio and output
  sha256 as before the change; the rebuilt app runs
  `trim 0s 5004070s trim 4070s 5000000s` for the unfinalized cut; parity
  gate ALL CHECKS PASSED (4606d35f...755272); an overlong `.lds` window
  with an unaligned start is still clamped (74999 samples, identical to
  the in-range cut, verify PASS).
- Not validated here: Windows and macOS, until tests.yml runs on the push.
