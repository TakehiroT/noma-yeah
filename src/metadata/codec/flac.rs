//! FLAC metadata codec (`VORBIS_COMMENT` + native `PICTURE` + `PADDING` blocks).
//!
//! Preserves `STREAMINFO`, `SEEKTABLE`, `CUESHEET`, and `APPLICATION` blocks untouched.
//! Any non-standard `METADATA_BLOCK_PICTURE` comments inside `VORBIS_COMMENT` are absorbed
//! on read and normalized into native FLAC `PICTURE` blocks (type 6) on write.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Cursor, Read as _, Seek as _, Write as _};
use std::path::Path;

use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::flac::FlacFile;
use lofty::ogg::OggPictureStorage as _;
use lofty::tag::TagType;

use crate::audio::c2pa;
use crate::error::{AppError, AppResult};
use crate::metadata::codec::id3v2::read_id3v2_tag;
use crate::metadata::codec::vorbis::{
    apply_metadata_to_vorbis_comments, picture_from_lofty, picture_to_lofty, read_vorbis_comments,
};
use crate::metadata::codec::{AudioTagCodec, WriteMetadataOutcome};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision,
    MetadataWriteOptions, TrackMetadata,
};

/// FLAC metadata codec implementing [`AudioTagCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FlacCodec;

impl AudioTagCodec for FlacCodec {
    fn format(&self) -> AudioFormat {
        AudioFormat::Flac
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

/// Reads metadata, audio properties, revision, and container diagnostics from a FLAC file.
pub fn read_path(path: &Path) -> AppResult<FileMetadataSnapshot> {
    let revision = FileRevision::from_path(path)?;
    let file = File::open(path).map_err(|source| AppError::Filesystem {
        stage: "read",
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::new(file);
    let flac = FlacFile::read_from(
        &mut reader,
        ParseOptions::new().parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| AppError::Metadata(format!("failed to parse FLAC: {e}")).at_path("read", path))?;

    let props = flac.properties();
    let audio_info = AudioStreamInfo {
        sample_rate: Some(props.sample_rate()),
        channels: Some(u16::from(props.channels())),
        bits_per_sample: Some(u16::from(props.bit_depth())),
        bitrate_kbps: Some(props.audio_bitrate()),
        duration_ms: Some(props.duration().as_millis() as u64),
    };

    let mut diagnostics = ContainerDiagnostics::default();

    let mut metadata = if let Some(vc) = flac.vorbis_comments() {
        diagnostics
            .tag_containers
            .push("FLAC VORBIS_COMMENT".to_owned());
        let mut parsed = read_vorbis_comments(vc);
        // Move any non-standard METADATA_BLOCK_PICTURE entries after native PICTURE blocks.
        let vc_pics = std::mem::take(&mut parsed.pictures);
        if !vc_pics.is_empty() {
            diagnostics.warnings.push(
                "Non-standard METADATA_BLOCK_PICTURE inside FLAC VORBIS_COMMENT; saving will normalize to native PICTURE blocks"
                    .to_owned(),
            );
        }
        parsed.pictures = flac
            .pictures()
            .iter()
            .map(|(pic, _)| picture_from_lofty(pic))
            .collect();
        parsed.pictures.extend(vc_pics);
        parsed
    } else {
        TrackMetadata {
            pictures: flac
                .pictures()
                .iter()
                .map(|(pic, _)| picture_from_lofty(pic))
                .collect(),
            ..TrackMetadata::default()
        }
    };

    if !flac.pictures().is_empty() {
        diagnostics.tag_containers.push("FLAC PICTURE".to_owned());
    }

    if let Some(id3v2) = flac.id3v2() {
        let id3_res = read_id3v2_tag(id3v2);
        diagnostics.tag_containers.push(format!(
            "{} (non-standard FLAC prefix)",
            id3_res.version_label
        ));
        diagnostics.warnings.push(
            "Non-standard leading ID3v2 tag detected in FLAC file; enable strip_flac_id3v2 to repair"
                .to_owned(),
        );
        if id3_res.has_c2pa_geob {
            diagnostics.c2pa_locations.push("id3:GEOB".to_owned());
        }
        for (idx, pic) in id3_res.metadata.pictures.iter().enumerate() {
            if let Some(raw) = pic.raw_bytes.as_deref() {
                if let Some(kind) = c2pa::inspect_image_c2pa(raw) {
                    diagnostics
                        .c2pa_locations
                        .push(format!("id3_picture[{idx}]:{}", kind.location_tag()));
                }
            }
        }
        if flac.vorbis_comments().is_none() && metadata.is_empty() {
            metadata = id3_res.metadata;
        }
    }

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
        format: AudioFormat::Flac,
        revision,
        audio_info,
        metadata,
        diagnostics,
    })
}

/// Writes canonical metadata and native FLAC `PICTURE` blocks to a FLAC file.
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

    let mut flac = FlacFile::read_from(
        &mut file,
        ParseOptions::new()
            .read_properties(false)
            .parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| {
        AppError::Metadata(format!("failed to parse FLAC for write: {e}")).at_path("read", path)
    })?;

    let mut outcome = WriteMetadataOutcome::default();

    // Handle any non-standard leading ID3v2 tag before saving FLAC blocks:
    // lofty treats ID3v2 on FLAC as read-only and errors if left attached on FlacFile.
    let had_leading_id3 = flac.remove_id3v2();
    if let Some(ref leading_id3) = had_leading_id3 {
        if options.strip_flac_id3v2 {
            let inspected = read_id3v2_tag(leading_id3);
            if inspected.has_c2pa_geob {
                outcome.c2pa_removed.push("id3:GEOB".to_owned());
            }
            for (idx, pic) in inspected.metadata.pictures.iter().enumerate() {
                if let Some(raw) = pic.raw_bytes.as_deref() {
                    if let Some(kind) = c2pa::inspect_image_c2pa(raw) {
                        outcome
                            .c2pa_removed
                            .push(format!("id3_picture[{idx}]:{}", kind.location_tag()));
                    }
                }
            }
            file.rewind().map_err(|source| AppError::Filesystem {
                stage: "write",
                path: path.to_path_buf(),
                source,
            })?;
            TagType::Id3v2.remove_from(&mut file).map_err(|e| {
                AppError::Metadata(format!("failed to strip leading ID3v2 from FLAC: {e}"))
                    .at_path("write", path)
            })?;
        } else if options.strip_c2pa {
            strip_c2pa_from_leading_flac_id3(&mut file, &mut outcome)
                .map_err(|e| e.at_path("write", path))?;
        }
    }

    apply_metadata_to_flac_file(&mut flac, metadata, options, &mut outcome);

    file.rewind().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: path.to_path_buf(),
        source,
    })?;
    let write_opts = WriteOptions::new().preferred_padding(options.flac_padding_bytes);
    flac.save_to(&mut file, write_opts).map_err(|e| {
        AppError::Metadata(format!("failed to write FLAC metadata: {e}")).at_path("write", path)
    })?;

    Ok(outcome)
}

/// Writes canonical metadata and native `PICTURE` blocks into an in-memory FLAC buffer.
pub fn write_to_flac_bytes(
    flac_bytes: Vec<u8>,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<(Vec<u8>, WriteMetadataOutcome)> {
    let mut cursor = Cursor::new(flac_bytes);
    let mut flac = FlacFile::read_from(
        &mut cursor,
        ParseOptions::new()
            .read_properties(false)
            .parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| AppError::Metadata(format!("failed to parse in-memory FLAC: {e}")))?;

    let mut outcome = WriteMetadataOutcome::default();
    let _ = flac.remove_id3v2();
    apply_metadata_to_flac_file(&mut flac, metadata, options, &mut outcome);

    cursor
        .rewind()
        .map_err(|e| AppError::Metadata(format!("failed to rewind FLAC buffer: {e}")))?;
    let write_opts = WriteOptions::new().preferred_padding(options.flac_padding_bytes);
    flac.save_to(&mut cursor, write_opts)
        .map_err(|e| AppError::Metadata(format!("failed to write in-memory FLAC metadata: {e}")))?;

    Ok((cursor.into_inner(), outcome))
}

fn apply_metadata_to_flac_file(
    flac: &mut FlacFile,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
    outcome: &mut WriteMetadataOutcome,
) {
    // Always keep a VorbisComments attached (even when empty) so lofty runs its FLAC
    // writer and removes old VORBIS_COMMENT / PICTURE blocks when clearing all tags.
    let mut vc = flac.remove_vorbis_comments().unwrap_or_default();
    let (warnings, _) =
        apply_metadata_to_vorbis_comments(&mut vc, metadata, false, options.strip_c2pa);
    outcome.warnings.extend(warnings);
    flac.set_vorbis_comments(vc);

    while !flac.pictures().is_empty() {
        let _ = flac.remove_picture(0);
    }
    for (idx, slot) in metadata.pictures.iter().enumerate() {
        if let Some((pic, info, removed_tag)) = picture_to_lofty(slot, options.strip_c2pa) {
            if let Some(tag) = removed_tag {
                outcome.c2pa_removed.push(format!("picture[{idx}]:{tag}"));
            }
            let _ = flac.insert_picture(pic, Some(info));
        }
    }
}

/// Structurally cleans C2PA from a non-standard leading ID3v2 header on a FLAC file
/// without altering the `fLaC` stream that follows it.
fn strip_c2pa_from_leading_flac_id3(
    file: &mut File,
    outcome: &mut WriteMetadataOutcome,
) -> AppResult<()> {
    file.rewind()?;
    let mut all = Vec::new();
    file.read_to_end(&mut all)?;
    if all.len() < 10 || &all[..3] != b"ID3" {
        return Ok(());
    }
    let Some(size) = read_synchsafe(&all[6..10]) else {
        return Ok(());
    };
    let footer_len = if all[5] & 0x10 != 0 { 10 } else { 0 };
    let Some(tag_end) = 10_usize
        .checked_add(size)
        .and_then(|v| v.checked_add(footer_len))
    else {
        return Ok(());
    };
    if tag_end > all.len() {
        return Ok(());
    }
    let inspected = c2pa::inspect_id3_c2pa(&all[..tag_end]);
    let Some(cleaned_id3) = c2pa::strip_id3(&all[..tag_end]) else {
        return Ok(());
    };

    if inspected.has_geob {
        outcome.c2pa_removed.push("id3:GEOB".to_owned());
    }
    for (idx, kind) in inspected.apic_c2pa {
        outcome
            .c2pa_removed
            .push(format!("id3_picture[{idx}]:{}", kind.location_tag()));
    }

    let mut rewritten = Vec::with_capacity(cleaned_id3.len() + (all.len() - tag_end));
    rewritten.extend_from_slice(&cleaned_id3);
    rewritten.extend_from_slice(&all[tag_end..]);

    file.rewind()?;
    file.set_len(0)?;
    file.write_all(&rewritten)?;
    Ok(())
}

fn read_synchsafe(bytes: &[u8]) -> Option<usize> {
    bytes.iter().try_fold(0_usize, |acc, &b| {
        (b & 0x80 == 0).then_some((acc << 7) | usize::from(b))
    })
}
