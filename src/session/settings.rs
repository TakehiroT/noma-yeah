//! Run settings: the App.tsx state that a run snapshots when it is planned.
//!
//! Every field is valid by construction, so no UI value can build a job the
//! pipeline would reject.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use crate::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
use crate::audio::normalize::{FadeOutConfig, NormalizeConfig};
use crate::pipeline::{OggQuality, OutputFormat, OutputFormatKind, OutputMetadataOptions};

/// Non-empty set of output formats, always iterated as WAV, MP3, OGG, FLAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatSet(u8);

impl FormatSet {
    const fn bit(kind: OutputFormatKind) -> u8 {
        1 << kind as u8
    }

    pub const fn only(kind: OutputFormatKind) -> Self {
        Self(Self::bit(kind))
    }

    pub const fn contains(self, kind: OutputFormatKind) -> bool {
        self.0 & Self::bit(kind) != 0
    }

    pub const fn with(self, kind: OutputFormatKind) -> Self {
        Self(self.0 | Self::bit(kind))
    }

    /// Unchanged when `kind` is the only member: the last format cannot be unchecked.
    pub const fn without(self, kind: OutputFormatKind) -> Self {
        let rest = self.0 & !Self::bit(kind);
        if rest == 0 {
            self
        } else {
            Self(rest)
        }
    }

    pub const fn is_single(self) -> bool {
        self.0.count_ones() == 1
    }

    pub fn iter(self) -> impl Iterator<Item = OutputFormatKind> {
        OutputFormatKind::ALL
            .into_iter()
            .filter(move |&kind| self.contains(kind))
    }
}

impl Default for FormatSet {
    fn default() -> Self {
        Self::only(OutputFormatKind::Wav)
    }
}

/// Head or tail silence in ms, clamped to the 60 s the pipeline accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilenceMs(u32);

impl SilenceMs {
    pub const MAX: u32 = 60_000;

    pub const fn new(ms: u32) -> Self {
        Self(if ms > Self::MAX { Self::MAX } else { ms })
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Auto fade-out parameters, clamped to the ranges the fade code accepts.
#[derive(Debug, Clone, Copy, Default)]
pub struct FadeOut(FadeOutConfig);

impl FadeOut {
    pub const LEN_MS: RangeInclusive<u32> = 1..=10_000;
    pub const WINDOW_MS: RangeInclusive<u32> = 1..=10_000;
    pub const THRESHOLD_DBFS: RangeInclusive<f32> = -120.0..=0.0;

    pub fn new(fade_len_ms: u32, threshold_dbfs: f32, detect_window_ms: u32) -> Self {
        let clamp = |ms: u32, range: RangeInclusive<u32>| ms.clamp(*range.start(), *range.end());
        Self(FadeOutConfig {
            fade_len_ms: clamp(fade_len_ms, Self::LEN_MS),
            // `f32::max` ignores NaN, so a NaN threshold lands on the lower bound.
            threshold_dbfs: threshold_dbfs
                .max(*Self::THRESHOLD_DBFS.start())
                .min(*Self::THRESHOLD_DBFS.end()),
            detect_window_ms: clamp(detect_window_ms, Self::WINDOW_MS),
        })
    }

    pub const fn config(self) -> FadeOutConfig {
        self.0
    }
}

/// Which MP3 rate control is selected; both values below are kept so that
/// switching back restores what the user had chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mp3Mode {
    #[default]
    Cbr,
    Vbr,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub head_ms: SilenceMs,
    pub tail_ms: SilenceMs,
    pub normalize_enabled: bool,
    pub fade_out: Option<FadeOut>,
    pub formats: FormatSet,
    pub append_suffix: bool,
    /// Optional custom destination directory for conversion outputs. `None` writes
    /// next to each input file ("入力と同じフォルダー"). Resets to `None` on next launch.
    pub output_dir: Option<PathBuf>,
    pub mp3_mode: Mp3Mode,
    pub mp3_kbps: Mp3CbrKbps,
    pub mp3_vbr_quality: Mp3VbrQuality,
    pub ogg_quality: OggQuality,
    pub ogg_mono: bool,
    pub copy_metadata: bool,
    pub keep_c2pa: bool,
    pub metadata_options: OutputMetadataOptions,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            head_ms: SilenceMs::new(500),
            tail_ms: SilenceMs::new(1000),
            normalize_enabled: true,
            fade_out: None,
            formats: FormatSet::default(),
            append_suffix: true,
            output_dir: None,
            mp3_mode: Mp3Mode::Cbr,
            mp3_kbps: Mp3CbrKbps::Kbps128,
            mp3_vbr_quality: Mp3VbrQuality::new(4).expect("4 is within 0..=9"),
            ogg_quality: OggQuality::new(3).expect("3 is within 0..=10"),
            ogg_mono: false,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_options: OutputMetadataOptions::default(),
        }
    }
}

impl Settings {
    pub fn mp3_bitrate_mode(&self) -> Mp3BitrateMode {
        match self.mp3_mode {
            Mp3Mode::Cbr => Mp3BitrateMode::Cbr(self.mp3_kbps),
            Mp3Mode::Vbr => Mp3BitrateMode::Vbr(self.mp3_vbr_quality),
        }
    }

    /// `None` when silence normalization is switched off (pure format conversion).
    pub fn normalize_config(&self) -> Option<NormalizeConfig> {
        self.normalize_enabled.then(|| NormalizeConfig {
            head_ms: self.head_ms.get(),
            tail_ms: self.tail_ms.get(),
            fade_out: self.fade_out.map(FadeOut::config),
            ..NormalizeConfig::default()
        })
    }

    pub fn output_format(&self, kind: OutputFormatKind) -> OutputFormat {
        match kind {
            OutputFormatKind::Wav => OutputFormat::Wav,
            OutputFormatKind::Mp3 => OutputFormat::Mp3(self.mp3_bitrate_mode()),
            OutputFormatKind::Ogg => OutputFormat::Ogg {
                quality: self.ogg_quality,
                mono: self.ogg_mono,
            },
            OutputFormatKind::Flac => OutputFormat::Flac,
        }
    }
}
