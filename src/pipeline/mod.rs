//! The conversion pipeline: output-name planning ([`plan`]) and one-file
//! conversion ([`convert`]). The session worker calls into it with
//! already-validated core types.

pub mod convert;
pub mod plan;

pub use convert::{
    compose_conversion_patch, convert, plan_conversion_metadata,
    plan_conversion_metadata_from_snapshots, ConvertAudioReport, ConvertJob, OggQuality,
    OggSummary, OutputFormat, OutputMetadataOptions, PlannedConversionMetadata,
};
pub use plan::{
    plan_outputs, plan_outputs_in_dir, plan_outputs_with_stems, plan_outputs_with_stems_in_dir,
    plan_outputs_with_template, validate_artwork_path, validate_input, validate_output_dir,
    validate_output_path, PlannedOutput,
};

/// Output container of a queue row. Declaration order is the UI order
/// (WAV, MP3, OGG, FLAC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OutputFormatKind {
    Wav,
    Mp3,
    Ogg,
    Flac,
}

impl OutputFormatKind {
    pub const ALL: [Self; 4] = [Self::Wav, Self::Mp3, Self::Ogg, Self::Flac];

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
            Self::Ogg => "ogg",
            Self::Flac => "flac",
        }
    }
}
