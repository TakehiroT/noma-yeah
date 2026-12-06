//! Read-only audio preview and playback engine (design `2026-12-playback-preview-design.md`).
//!
//! Architecture (3 layers with explicit seams):
//! - Pure reducer: [`crate::session::playback::PlaybackSession`] (zero I/O, zero threads).
//! - Streaming sources & DSP: [`analysis`], [`source`], [`resample`].
//! - Dedicated worker & output seam: [`wasapi`] (production WASAPI via `cpal`),
//!   [`fake`] (deterministic headless test adapter), and [`worker`].

pub mod analysis;
pub mod fake;
pub mod resample;
pub mod source;
pub mod wasapi;
pub mod worker;
