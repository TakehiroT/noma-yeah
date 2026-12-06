//! NomaYeah: an egui window ([`ui`]) over a queue reducer
//! ([`session`]) that drives the conversion [`pipeline`].
//!
//! The audio module intentionally avoids third-party WAV decoders on the
//! write path: every non-`data` RIFF chunk (fmt, bext, iXML, LIST/INFO,
//! id3, ...) is preserved byte-for-byte so user metadata never leaks.

pub mod audio;
pub mod error;
pub mod format;
pub mod mcp;
pub mod metadata;
pub mod pipeline;
pub mod playback;
pub mod preset;
pub mod selection;
pub mod session;
pub mod ui;
