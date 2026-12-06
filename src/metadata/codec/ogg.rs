//! OGG Vorbis metadata codec (`VorbisComment` + `METADATA_BLOCK_PICTURE`).

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Cursor, Seek as _};
use std::path::Path;

use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::ogg::VorbisFile;
use lofty::tag::TagExt as _;

use crate::audio::c2pa;
use crate::error::{AppError, AppResult};
use crate::metadata::codec::vorbis::{apply_metadata_to_vorbis_comments, read_vorbis_comments};
use crate::metadata::codec::{AudioTagCodec, WriteMetadataOutcome};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision,
    MetadataWriteOptions, OggMetadataMode, TrackMetadata,
};

/// OGG Vorbis metadata codec implementing [`AudioTagCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OggCodec;

impl AudioTagCodec for OggCodec {
    fn format(&self) -> AudioFormat {
        AudioFormat::Ogg
    }

    fn read_snapshot(&self, path: &Path) -> AppResult<FileMetadataSnapshot> {
        read_path(path)
    }

    fn write_metadata(
        &self,
        path: &Path,
        metadata: &TrackMetadata,
        options: &MetadataWriteOptions,
    ) -> AppResult<WriteMetadataOutcome> {
        write_path(path, metadata, options)
    }
}

/// Reads metadata, audio properties, revision, and diagnostics from an OGG Vorbis file.
pub fn read_path(path: &Path) -> AppResult<FileMetadataSnapshot> {
    let revision = FileRevision::from_path(path)?;
    let file = File::open(path).map_err(|source| AppError::Filesystem {
        stage: "read",
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::new(file);
    let vorbis = VorbisFile::read_from(
        &mut reader,
        ParseOptions::new().parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| {
        AppError::Metadata(format!("failed to parse OGG Vorbis: {e}")).at_path("read", path)
    })?;

    let props = vorbis.properties();
    let audio_info = AudioStreamInfo {
        sample_rate: Some(props.sample_rate()),
        channels: Some(u16::from(props.channels())),
        bits_per_sample: None,
        bitrate_kbps: Some(props.audio_bitrate()),
        duration_ms: Some(props.duration().as_millis() as u64),
    };

    let metadata = read_vorbis_comments(vorbis.vorbis_comments());
    let mut diagnostics = ContainerDiagnostics {
        tag_containers: vec!["VorbisComment".to_owned()],
        ..ContainerDiagnostics::default()
    };

    for (idx, pic) in metadata.pictures.iter().enumerate() {
        if let Some(raw) = pic.raw_bytes.as_deref() {
            if let Some(kind) = c2pa::inspect_image_c2pa(raw) {
                diagnostics
                    .c2pa_locations
                    .push(format!("picture[{idx}]:{}", kind.location_tag()));
            }
        }
    }

    Ok(FileMetadataSnapshot {
        path: path.to_path_buf(),
        format: AudioFormat::Ogg,
        revision,
        audio_info,
        metadata,
        diagnostics,
    })
}

/// Writes canonical metadata and `METADATA_BLOCK_PICTURE` entries to an OGG Vorbis file.
pub fn write_path(
    path: &Path,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<WriteMetadataOutcome> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|source| AppError::Filesystem {
            stage: "write",
            path: path.to_path_buf(),
            source,
        })?;

    let mut vorbis = VorbisFile::read_from(
        &mut file,
        ParseOptions::new()
            .read_properties(false)
            .parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| {
        AppError::Metadata(format!("failed to parse OGG Vorbis for write: {e}"))
            .at_path("read", path)
    })?;

    let (warnings, c2pa_removed) = apply_metadata_to_vorbis_comments(
        vorbis.vorbis_comments_mut(),
        metadata,
        true,
        options.strip_c2pa,
    );

    file.rewind().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: path.to_path_buf(),
        source,
    })?;
    vorbis
        .vorbis_comments()
        .save_to(&mut file, WriteOptions::new())
        .map_err(|e| {
            AppError::Metadata(format!("failed to write OGG Vorbis comments: {e}"))
                .at_path("write", path)
        })?;

    Ok(WriteMetadataOutcome {
        warnings,
        c2pa_removed,
    })
}

/// Writes metadata into an in-memory OGG Vorbis byte buffer according to [`OggMetadataMode`].
///
/// Used by the conversion pipeline (PR 3) so lightweight OGG output (`None`)
/// stays untouched while `TextOnly` and `Full` share the exact direct-edit codec path.
pub fn write_to_ogg_bytes(
    ogg_bytes: Vec<u8>,
    metadata: &TrackMetadata,
    mode: OggMetadataMode,
    strip_c2pa: bool,
) -> AppResult<(Vec<u8>, WriteMetadataOutcome)> {
    let include_pictures = match mode {
        OggMetadataMode::None => return Ok((ogg_bytes, WriteMetadataOutcome::default())),
        OggMetadataMode::TextOnly => false,
        OggMetadataMode::Full => true,
    };

    let mut cursor = Cursor::new(ogg_bytes);
    let mut vorbis = VorbisFile::read_from(
        &mut cursor,
        ParseOptions::new()
            .read_properties(false)
            .parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| AppError::Metadata(format!("failed to parse in-memory OGG Vorbis: {e}")))?;

    let (warnings, c2pa_removed) = apply_metadata_to_vorbis_comments(
        vorbis.vorbis_comments_mut(),
        metadata,
        include_pictures,
        strip_c2pa,
    );

    cursor
        .rewind()
        .map_err(|e| AppError::Metadata(format!("failed to rewind OGG buffer: {e}")))?;
    vorbis
        .vorbis_comments()
        .save_to(&mut cursor, WriteOptions::new())
        .map_err(|e| {
            AppError::Metadata(format!(
                "failed to write in-memory OGG Vorbis comments: {e}"
            ))
        })?;

    Ok((
        cursor.into_inner(),
        WriteMetadataOutcome {
            warnings,
            c2pa_removed,
        },
    ))
}
