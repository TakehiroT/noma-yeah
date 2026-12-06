//! Format-agnostic metadata codec abstraction and format dispatch across WAV, MP3, OGG, and FLAC.

pub mod flac;
pub(crate) mod id3v2;
pub mod mp3;
pub mod ogg;
#[cfg(test)]
mod tests;
pub(crate) mod vorbis;
pub mod wav;

use std::path::Path;

use crate::error::{AppError, AppResult};
use crate::metadata::model::{
    AudioFormat, FileMetadataSnapshot, MetadataWriteOptions, TrackMetadata,
};

/// Diagnostics returned by a codec write operation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WriteMetadataOutcome {
    pub warnings: Vec<String>,
    pub c2pa_removed: Vec<String>,
}

/// Common read/write interface implemented by every format codec.
pub trait AudioTagCodec {
    fn format(&self) -> AudioFormat;
    fn read_snapshot(&self, path: &Path) -> AppResult<FileMetadataSnapshot>;
    fn write_metadata(
        &self,
        path: &Path,
        metadata: &TrackMetadata,
        options: &MetadataWriteOptions,
    ) -> AppResult<WriteMetadataOutcome>;
}

/// Dispatches metadata reading by the file extension of `path`.
pub fn read_metadata(path: &Path) -> AppResult<FileMetadataSnapshot> {
    match detect_format(path)? {
        AudioFormat::Wav => wav::WavCodec.read_snapshot(path),
        AudioFormat::Mp3 => mp3::Mp3Codec.read_snapshot(path),
        AudioFormat::Ogg => ogg::OggCodec.read_snapshot(path),
        AudioFormat::Flac => flac::FlacCodec.read_snapshot(path),
    }
}

/// Dispatches metadata writing by the file extension of `path`.
pub fn write_metadata(
    path: &Path,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<WriteMetadataOutcome> {
    match detect_format(path)? {
        AudioFormat::Wav => wav::WavCodec.write_metadata(path, metadata, options),
        AudioFormat::Mp3 => mp3::Mp3Codec.write_metadata(path, metadata, options),
        AudioFormat::Ogg => ogg::OggCodec.write_metadata(path, metadata, options),
        AudioFormat::Flac => flac::FlacCodec.write_metadata(path, metadata, options),
    }
}

fn detect_format(path: &Path) -> AppResult<AudioFormat> {
    AudioFormat::from_path(path).ok_or_else(|| {
        AppError::UnsupportedFormat(format!(
            "unsupported audio metadata format for {}",
            path.display()
        ))
    })
}
