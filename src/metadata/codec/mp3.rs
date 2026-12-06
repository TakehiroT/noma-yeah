//! MP3 metadata codec backed by `lofty::mpeg::MpegFile`.
//!
//! - Primary container: ID3v2.3 / ID3v2.4 (ID3v2.2 read and upgraded on save).
//! - Fallback read containers: ID3v1, then APEv2 when ID3v2 is absent.
//! - Unknown ID3v2 frames (`PRIV`, `UFID`, `POPM`, `PCNT`, `SYLT`, `RVA2`, non-C2PA `GEOB`,
//!   etc.) and existing APEv2 tags are preserved untouched.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Seek as _};
use std::path::Path;

use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::id3::v1::{Id3v1Tag, GENRES as ID3V1_GENRES};
use lofty::id3::v2::Id3v2Tag;
use lofty::mpeg::MpegFile;
use lofty::tag::{Accessor as _, ItemKey, Tag, TagExt as _, TagType};

use crate::audio::c2pa;
use crate::error::{AppError, AppResult};
use crate::metadata::codec::id3v2::{
    apply_metadata_to_id3v2, dump_id3v2_bytes, parse_bpm, parse_id3v2_bytes, read_id3v2_tag,
    should_use_id3v23,
};
use crate::metadata::codec::{AudioTagCodec, WriteMetadataOutcome};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision,
    Id3v1Policy, MetadataWriteOptions, TrackMetadata,
};

/// MP3 metadata codec implementing [`AudioTagCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Mp3Codec;

impl AudioTagCodec for Mp3Codec {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mp3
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

/// Reads metadata, audio properties, revision, and container diagnostics from an MP3 file.
pub fn read_path(path: &Path) -> AppResult<FileMetadataSnapshot> {
    let revision = FileRevision::from_path(path)?;
    let file = File::open(path).map_err(|source| AppError::Filesystem {
        stage: "read",
        path: path.to_path_buf(),
        source,
    })?;
    let mut reader = BufReader::new(file);
    let mpeg = MpegFile::read_from(
        &mut reader,
        ParseOptions::new().parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| AppError::Metadata(format!("failed to parse MP3: {e}")).at_path("read", path))?;

    let props = mpeg.properties();
    let audio_info = AudioStreamInfo {
        sample_rate: Some(props.sample_rate()),
        channels: Some(u16::from(props.channels())),
        bits_per_sample: None,
        bitrate_kbps: Some(props.audio_bitrate()),
        duration_ms: Some(props.duration().as_millis() as u64),
    };

    let mut diagnostics = ContainerDiagnostics::default();

    let metadata = if let Some(id3v2) = mpeg.id3v2() {
        let res = read_id3v2_tag(id3v2);
        diagnostics
            .tag_containers
            .push(res.version_label.to_owned());
        if res.has_c2pa_geob {
            diagnostics.c2pa_locations.push("id3:GEOB".to_owned());
        }
        diagnostics.warnings.extend(res.warnings);
        if mpeg.id3v1().is_some() {
            diagnostics.tag_containers.push("ID3v1".to_owned());
        }
        if mpeg.ape().is_some() {
            diagnostics.tag_containers.push("APEv2".to_owned());
        }
        res.metadata
    } else if let Some(id3v1) = mpeg.id3v1() {
        diagnostics.tag_containers.push("ID3v1".to_owned());
        if mpeg.ape().is_some() {
            diagnostics.tag_containers.push("APEv2".to_owned());
        }
        read_id3v1_fallback(id3v1)
    } else if let Some(ape) = mpeg.ape() {
        diagnostics.tag_containers.push("APEv2".to_owned());
        read_ape_fallback(ape)
    } else {
        TrackMetadata::default()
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
        format: AudioFormat::Mp3,
        revision,
        audio_info,
        metadata,
        diagnostics,
    })
}

/// Writes canonical metadata to an MP3 file in place (targeted at temp copies by PR 2).
///
/// Existing unknown ID3v2 frames and APEv2 tags are preserved; ID3v1 behavior is controlled
/// by [`MetadataWriteOptions::id3v1_policy`].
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

    let mut mpeg = MpegFile::read_from(
        &mut file,
        ParseOptions::new()
            .read_properties(false)
            .parsing_mode(ParsingMode::Relaxed),
    )
    .map_err(|e| {
        AppError::Metadata(format!("failed to parse MP3 for write: {e}")).at_path("read", path)
    })?;

    let had_id3v1 = mpeg.id3v1().is_some();
    let (mut id3v2, existing_version) = match mpeg.remove_id3v2() {
        Some(existing) => {
            let ver = existing.original_version();
            (existing, Some(ver))
        }
        None => (Id3v2Tag::new(), None),
    };

    let id3_res = apply_metadata_to_id3v2(&mut id3v2, metadata, options, existing_version);

    file.rewind().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: path.to_path_buf(),
        source,
    })?;
    let mut write_opts = WriteOptions::new();
    write_opts = write_opts.use_id3v23(id3_res.use_id3v23);
    id3v2.save_to(&mut file, write_opts).map_err(|e| {
        AppError::Metadata(format!("failed to write ID3v2 tag to MP3: {e}")).at_path("write", path)
    })?;

    match options.id3v1_policy {
        Id3v1Policy::KeepUntouched => {}
        Id3v1Policy::Strip => {
            if had_id3v1 {
                file.rewind().map_err(|source| AppError::Filesystem {
                    stage: "write",
                    path: path.to_path_buf(),
                    source,
                })?;
                TagType::Id3v1.remove_from(&mut file).map_err(|e| {
                    AppError::Metadata(format!("failed to strip ID3v1 tag: {e}"))
                        .at_path("write", path)
                })?;
            }
        }
        Id3v1Policy::Sync => {
            file.rewind().map_err(|source| AppError::Filesystem {
                stage: "write",
                path: path.to_path_buf(),
                source,
            })?;
            let id3v1 = build_id3v1_tag(metadata);
            let mut v1_opts = WriteOptions::new();
            v1_opts = v1_opts.lossy_text_encoding(true);
            id3v1.save_to(&mut file, v1_opts).map_err(|e| {
                AppError::Metadata(format!("failed to sync ID3v1 tag: {e}")).at_path("write", path)
            })?;
        }
    }

    Ok(WriteMetadataOutcome {
        warnings: id3_res.warnings,
        c2pa_removed: id3_res.c2pa_removed,
    })
}

/// Encodes a standalone ID3v2 tag byte stream (for prepending to freshly encoded MP3 frames),
/// optionally carrying forward unknown frames from `existing_id3_bytes`.
pub fn encode_id3v2_bytes(
    existing_id3_bytes: Option<&[u8]>,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<(Vec<u8>, WriteMetadataOutcome)> {
    let (mut tag, existing_version) = match existing_id3_bytes {
        Some(raw) => match parse_id3v2_bytes(raw) {
            Ok(parsed) => {
                let ver = parsed.original_version();
                (parsed, Some(ver))
            }
            Err(_) => (Id3v2Tag::new(), None),
        },
        None => (Id3v2Tag::new(), None),
    };

    let res = apply_metadata_to_id3v2(&mut tag, metadata, options, existing_version);
    let use_v23 = should_use_id3v23(options.id3v2_version, existing_version);
    let bytes = dump_id3v2_bytes(&tag, use_v23, 0)?;

    Ok((
        bytes,
        WriteMetadataOutcome {
            warnings: res.warnings,
            c2pa_removed: res.c2pa_removed,
        },
    ))
}

fn read_id3v1_fallback(tag: &Id3v1Tag) -> TrackMetadata {
    TrackMetadata {
        title: tag.title.clone().filter(|s| !s.is_empty()),
        artist: tag.artist.clone().filter(|s| !s.is_empty()),
        album: tag.album.clone().filter(|s| !s.is_empty()),
        date: tag.year.map(|y| format!("{y:04}")),
        comment: tag.comment.clone().filter(|s| !s.is_empty()),
        track_number: tag.track_number.map(u32::from),
        genre: tag
            .genre
            .and_then(|idx| ID3V1_GENRES.get(usize::from(idx)))
            .map(|&s| s.to_owned()),
        ..TrackMetadata::default()
    }
}

fn read_ape_fallback(ape: &lofty::ape::ApeTag) -> TrackMetadata {
    let tag: Tag = ape.clone().into();
    let get = |key: ItemKey| {
        tag.get_string(key)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    TrackMetadata {
        title: tag
            .title()
            .map(std::borrow::Cow::into_owned)
            .filter(|s| !s.is_empty()),
        artist: tag
            .artist()
            .map(std::borrow::Cow::into_owned)
            .filter(|s| !s.is_empty()),
        album: tag
            .album()
            .map(std::borrow::Cow::into_owned)
            .filter(|s| !s.is_empty()),
        album_artist: get(ItemKey::AlbumArtist),
        track_number: tag.track(),
        track_total: tag.track_total(),
        disc_number: tag.disk(),
        disc_total: tag.disk_total(),
        date: tag
            .date()
            .map(|ts| ts.to_string())
            .or_else(|| get(ItemKey::Year)),
        genre: tag
            .genre()
            .map(std::borrow::Cow::into_owned)
            .filter(|s| !s.is_empty()),
        composer: get(ItemKey::Composer),
        comment: tag
            .comment()
            .map(std::borrow::Cow::into_owned)
            .filter(|s| !s.is_empty()),
        lyrics: get(ItemKey::Lyrics),
        bpm: get(ItemKey::Bpm).and_then(|s| parse_bpm(&s)),
        initial_key: get(ItemKey::InitialKey),
        copyright: get(ItemKey::CopyrightMessage),
        publisher: get(ItemKey::Publisher),
        isrc: get(ItemKey::Isrc),
        encoder: get(ItemKey::EncoderSoftware),
        ..TrackMetadata::default()
    }
}

fn build_id3v1_tag(metadata: &TrackMetadata) -> Id3v1Tag {
    let year = metadata
        .date
        .as_deref()
        .and_then(|s| s.trim().get(..4))
        .and_then(|y| y.parse::<u16>().ok());
    let track = metadata
        .track_number
        .and_then(|n| u8::try_from(n).ok())
        .filter(|&n| n > 0);
    let genre = metadata.genre.as_deref().and_then(|g| {
        ID3V1_GENRES
            .iter()
            .position(|known| known.eq_ignore_ascii_case(g.trim()))
            .and_then(|i| u8::try_from(i).ok())
    });

    Id3v1Tag {
        title: metadata.title.clone(),
        artist: metadata.artist.clone(),
        album: metadata.album.clone(),
        year,
        comment: metadata.comment.clone(),
        track_number: track,
        genre,
    }
}
