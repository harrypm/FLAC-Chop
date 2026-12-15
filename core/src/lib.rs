//! FLAC-Chop Rust core.
//!
//! Three concerns, kept separate:
//!  - [`probe`]: read a FLAC file's STREAMINFO via claxon (metadata-only, so the
//!    audio frames are never touched — important for 100+ GB RF captures).
//!  - [`msps`]: pull an `<n>msps` hint out of a filename so we can undo the
//!    RF-capture header convention where the real 20 MSPS rate is stored as
//!    20 kHz in the FLAC header.
//!  - [`chop`]: drive SoX to do the actual sample-exact `trim` cut.
//!  - [`lds`]: unpack DdD/ld-decode packed 10-bit `.lds` raw RF (the format
//!    tbc-tools' ld-lds-converter handles) into the s16 stream the rest of
//!    the pipeline consumes.
//!  - [`wav`]: one reader for PCM WAV headers (RIFF, RF64, BW64), including
//!    the sizes a plain WAV cannot hold once a capture passes 4 GiB.
//!  - [`flacseek`]: find the FLAC frame holding a given sample by bisecting
//!    the file — independent of STREAMINFO's 36-bit `total_samples`, which
//!    long RF captures overflow.
//!
//! [`ffi`] re-exports those as a plain C ABI so the Qt6 C++ GUI can link the
//! staticlib directly.

pub mod chop;
pub mod companions;
pub mod enc12;
pub mod ffi;
pub mod flacseek;
pub mod lds;
pub mod msps;
pub mod ogg;
pub mod probe;
pub mod rate;
pub mod sha256;
pub mod streaminfo;
pub mod vorbis;
pub mod tags;
pub mod verify;
pub mod wav;

#[cfg(feature = "static-sox")]
pub mod sox_ffi;
