#ifndef FLACCHOP_FFI_H
#define FLACCHOP_FFI_H

// C ABI surface produced by the Rust staticlib `flac_chop_core`.
// Field order and types must match the `#[repr(C)]` structs in core/src/ffi.rs
// exactly. Keep these in sync when editing either side.

#include <cstdint>

#ifdef __cplusplus
extern "C" {
#endif

struct FcProbe {
    int32_t ok;
    uint64_t header_sample_rate;
    uint64_t declared_total_samples; // raw STREAMINFO, pre-wrap-correction
    uint64_t total_samples;          // after 36-bit wrap correction
    int32_t total_samples_known;
    uint32_t total_samples_wraps;    // # of 2^36 blocks added (0 = trusted)
    int32_t total_samples_estimated; // 1 if wrap count is an estimate
    int32_t total_samples_scanned;   // 1 if total was obtained by scanning frame headers
    int32_t total_samples_from_companion; // 1 if total was inferred from a sibling .log/.wav
    int32_t total_samples_from_vorbis;   // 1 if total was read from a Vorbis RF_TOTAL_SAMPLES tag
    int32_t rate_from_vorbis;            // 1 if RF rate was confirmed by a Vorbis RF_SAMPLE_RATE tag
    uint32_t bits_per_sample;
    uint32_t channels;
    uint64_t file_size;
    uint64_t audio_offset;
    double real_rate_hz;           // real rate in Hz (header*1000 for RF, or header for audio)
    int32_t is_rf;                 // 1 if treated as RF (rate was x1000 or msps hint used)
    double msps;
    int32_t msps_known;
    char error[256];
    // Non-fatal diagnostics (tag-unit corrections, scan misalignment, vorbis
    // mismatches), "; "-joined. Empty when everything checked out.
    char warnings[512];
    // Sniffed input container format (appended at the end — ABI-append-only):
    // 0=flac 1=wav 2=u8(raw) 3=s8(raw) 4=u16(raw) 5=s16(raw) 6=ogg-flac (.ldf)
    // 7=lds (DdD packed 10-bit .lds raw RF).
    uint32_t format;
    // 1 if the total came from the last Ogg page's granule position (Ogg FLAC
    // input: exact, valid even when STREAMINFO was never finalised).
    // Appended after `format` (ABI-append-only).
    int32_t total_samples_from_ogg;
};

struct FcPlan {
    int32_t ok;
    uint64_t start_samples;
    uint64_t length_samples;
    uint64_t end_sample;
    double real_sample_rate_hz;
    double real_total_seconds;
    char error[256];
};

struct FcChopResult {
    int32_t ok;
    int32_t exit_code;
    char stderr_buf[1024];
};

void fc_probe(const char* path, FcProbe* out);
void fc_plan(double start_sec, double len_sec, double real_rate_hz,
             uint64_t total_samples, int32_t total_known, FcPlan* out);
void fc_chop(const char* in_path, const char* out_path,
             uint64_t start_samples, uint64_t length_samples,
             uint64_t output_rate_hz, uint32_t output_bits,
             int32_t basic_rf_filter, int32_t is_rf, FcChopResult* out);
int fc_generate_output_path(const char* in_path, const char* out_dir,
                            const char* stem, char* out_buf, uintptr_t buf_len);
int fc_sox_available(void);  // 1 = a sox that starts AND handles FLAC was found
// Why SoX cannot be used: 0 = no problem (buf = ""), 1 = problem (reason +
// fix in buf — "not found" vs "found without FLAC support"). Appended ABI.
int fc_sox_problem(char* buf, uintptr_t buf_len);
void fc_chop_cancel(void);
// 0-100 = running (samples written / samples expected; holds at 99 until the
// cut finishes); 101 = idle. Single fc_chop cuts only — fc_chop_ex jobs do
// not report here.
uint32_t fc_chop_get_progress(void);

// Set the engine for whole-file `.lds` → FLAC conversions: 0 = auto (the GPU
// ld-compress-ng when resolvable beside the app or on PATH, the SoX streaming
// path as fallback), 1 = require GPU, 2 = SoX. Applies to every subsequent
// chop (partial .lds cuts always use SoX — ld-compress-ng is whole-file only).
void fc_set_lds_backend(uint32_t pref);
// 1 when the GPU-accelerated ld-compress-ng CLI is resolvable (beside the app
// exe, then PATH; FLAC_CHOP_LDC overrides).
int32_t fc_ldc_available(void);
// Enable/disable the bit-perfect output verification for non-FLAC
// conversions (default: enabled). After a plain conversion the output is
// decoded and compared against the source sample-for-sample; a PASS verdict
// (surfaced in the chop notes) means the output is a proven bit-perfect
// replacement — safe to delete the source. Processed conversions (rate/
// bit-depth changes) report an explicit skip (keep the source).
void fc_set_verify_output(int32_t on);

// Set the Vorbis comments embedded into the NEXT cut's output FLAC (the
// GUI's pre-conversion metadata editor rows for raw/packed sources, which
// cannot carry tags themselves). `comments` = n NUL-terminated "KEY=value"
// strings; replaces the previous pending set; n = 0 / NULL clears. The
// core's RF numeric tags are applied after these and win.
void fc_set_output_comments(const char* const* comments, uint32_t n);

// Per-job cancel variant of fc_chop for parallel batch processing: identical
// arguments plus `cancel_flag` — a pointer to a C++-owned std::atomic<int>
// (0 = keep running, nonzero = cancel this job; polled lock-free, never
// written by the core). The flag must stay alive for the whole call. NULL
// keeps the legacy global-cancel semantics (fc_chop / fc_chop_cancel), which
// must not be shared by parallel jobs: the global flag is cleared at the
// start of every chop. (Appended ABI — ABI-append-only like the structs.)
void fc_chop_ex(const char* in_path, const char* out_path,
                uint64_t start_samples, uint64_t length_samples,
                uint64_t output_rate_hz, uint32_t output_bits,
                int32_t basic_rf_filter, int32_t is_rf, FcChopResult* out,
                const int32_t* cancel_flag);

// --- Metadata editor (GUI Metadata Editor tab) -----------------------------
// Read/rewrite every Vorbis comment on a *source* FLAC in place. The read path
// packs comments into a little-endian blob: u32 LE count, then per comment
// u32 LE length + "KEY=value" bytes. The vendor string is preserved on write.
//
// fc_comments_blob_size returns the blob byte size (>= 4 on success, 0 on
// error with a message in err). fc_read_comments_blob fills buf (>= that
// size) and returns 1 on success, 0 on error. fc_replace_comments replaces
// ALL comments with the n NUL-terminated "KEY=value" strings in `comments`
// (vendor preserved); returns 1 on success, 0 on error (message in err).
uintptr_t fc_comments_blob_size(const char* path, char* err, uintptr_t err_len);
int fc_read_comments_blob(const char* path, char* buf, uintptr_t buf_len,
                          char* err, uintptr_t err_len);
int fc_replace_comments(const char* path, const char* const* comments,
                        uint32_t n, char* err, uintptr_t err_len);

// Compute the standard RF Vorbis-tag template (RF_SAMPLE_RATE_KHZ,
// RF_SAMPLE_RATE, RF_TOTAL_SAMPLES, DURATION_SECONDS, LENGTH) from the probe
// context, for a tagless RF FLAC. Packs into `buf` in the same blob format as
// fc_read_comments_blob (u32 LE count + per-comment u32 LE len + "KEY=value").
// Returns bytes written (>= 4; a non-RF probe yields a 4-byte count=0 blob) on
// success, 0 on error (null pointers / buffer too small — message in `err`).
// A 4096-byte buffer is always enough. The GUI merges the pairs into the
// editor table (only missing keys) and the user hits Save to write.
uintptr_t fc_rf_template_from_probe(const FcProbe* probe, char* buf, uintptr_t buf_len,
                                    char* err, uintptr_t err_len);

#ifdef __cplusplus
}
#endif

#endif // FLACCHOP_FFI_H
