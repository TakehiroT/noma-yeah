//! Audio processing primitives.
//!
//! The module is organized around these concerns:
//!
//! - [`riff`] parses a WAV file into a list of chunks preserving every byte
//!   of non-data chunks. Only the `data` chunk payload is ever rewritten.
//! - [`silence`] detects silent regions in PCM sample streams using a
//!   deterministic windowed RMS algorithm with a dBFS threshold.
//! - [`fade`] applies an equal-power cosine² fade-out on the trailing
//!   frames of a data chunk. Byte length is preserved.
//! - [`normalize`] orchestrates the silence pipeline: detect → trim →
//!   fade → pad → emit, returning a [`NormalizeReport`] with diagnostics
//!   surfaced to the UI.
//! - [`metadata`] maps RIFF LIST/INFO and embedded `id3 ` chunks to
//!   ID3v2.4 tags suitable for MP3 output.
//! - [`mp3`] encodes the normalized PCM stream to MP3 via libmp3lame,
//!   optionally downsampling to 48 kHz through rubato.
//! - [`flac`] encodes 8/16/24-bit integer PCM WAV streams losslessly to
//!   FLAC via pure-Rust `flacenc` with optional Vorbis Comment, native
//!   `PICTURE`, and `PADDING` blocks.
//! - [`c2pa`] removes C2PA manifest stores (RIFF chunk, cover art, ID3
//!   GEOB) before anything is written.

pub(crate) mod atomic;
pub(crate) mod c2pa;
pub mod fade;
pub mod flac;
pub mod metadata;
pub mod mp3;
pub mod normalize;
pub mod ogg;
pub mod riff;
pub mod silence;

pub use flac::{FlacEncodeResult, FlacMetadataEncodeResult};
pub use mp3::{Mp3BitrateMode, Mp3CbrKbps, Mp3Config, Mp3EncodeResult, Mp3VbrQuality};
pub use normalize::{normalize_file, NormalizeConfig, NormalizeReport};
