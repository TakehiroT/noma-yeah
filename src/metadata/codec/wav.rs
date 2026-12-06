//! WAV metadata codec built directly over our byte-exact [`RiffFile`] I/O layer.
//!
//! `lofty` is never allowed to read or write WAV files directly: only the payload of an
//! embedded `id3 ` / `ID3 ` RIFF chunk is handed to the shared ID3v2 mapper in memory.
//! All non-tag chunks (`fmt `, `data`, `bext`, `iXML`, `cue `, `smpl`, `LIST/adtl`,
//! vendor-specific chunks, chunk ordering, and odd-length 0x00 pad bytes) remain
//! 100% byte-exact.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;

use lofty::id3::v2::Id3v2Tag;
use lofty::tag::TagExt as _;

use crate::audio::c2pa;
use crate::audio::riff::{Chunk, RiffFile};
use crate::error::{AppError, AppResult};
use crate::metadata::codec::id3v2::{
    apply_metadata_to_id3v2, dump_id3v2_bytes, parse_id3v2_bytes, parse_number_pair_str,
    read_id3v2_tag,
};
use crate::metadata::codec::{AudioTagCodec, WriteMetadataOutcome};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision,
    MetadataWriteOptions, TrackMetadata, WavTagPolicy,
};

const ID3_LOWER: [u8; 4] = *b"id3 ";
const ID3_UPPER: [u8; 4] = *b"ID3 ";
const LIST_ID: [u8; 4] = *b"LIST";
const C2PA_ID: [u8; 4] = *b"C2PA";

/// WAV metadata codec implementing [`AudioTagCodec`].
#[derive(Debug, Default, Clone, Copy)]
pub struct WavCodec;

impl AudioTagCodec for WavCodec {
    fn format(&self) -> AudioFormat {
        AudioFormat::Wav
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

/// Output of reading metadata directly from a parsed [`RiffFile`].
#[derive(Debug, Clone)]
pub struct WavReadOutcome {
    pub audio_info: AudioStreamInfo,
    pub metadata: TrackMetadata,
    pub diagnostics: ContainerDiagnostics,
}

/// Reads metadata, stream info, revision, and diagnostics from a WAV file on disk.
/// Uses [`RiffFile::read_without_data`] so PCM audio bytes are skipped rather than
/// allocated in memory (§8.2 #2).
pub fn read_path(path: &Path) -> AppResult<FileMetadataSnapshot> {
    let revision = FileRevision::from_path(path)?;
    let scan = RiffFile::read_without_data(path).map_err(|e| e.at_path("read", path))?;
    let fmt = scan.fmt_info().map_err(|e| e.at_path("validate", path))?;
    let data_len = scan.data_len().map_err(|e| e.at_path("validate", path))?;
    let outcome = read_from_chunks(&scan.chunks, fmt, data_len);
    Ok(FileMetadataSnapshot {
        path: path.to_path_buf(),
        format: AudioFormat::Wav,
        revision,
        audio_info: outcome.audio_info,
        metadata: outcome.metadata,
        diagnostics: outcome.diagnostics,
    })
}

/// Reads metadata and diagnostics from an in-memory [`RiffFile`].
pub fn read_from_riff(riff: &RiffFile) -> AppResult<WavReadOutcome> {
    let fmt = riff.fmt_info()?;
    let data_idx = riff.data_chunk_index()?;
    let data_len = riff.chunks[data_idx].payload.len() as u64;
    Ok(read_from_chunks(&riff.chunks, fmt, data_len))
}

fn read_from_chunks(
    chunks: &[Chunk],
    fmt: crate::audio::riff::FmtInfo,
    data_len: u64,
) -> WavReadOutcome {
    let frame_bytes = fmt.frame_bytes() as u64;
    let duration_ms = if frame_bytes > 0 && fmt.sample_rate > 0 {
        let frames = data_len / frame_bytes;
        frames
            .saturating_mul(1000)
            .checked_div(u64::from(fmt.sample_rate))
    } else {
        None
    };
    let bitrate_kbps = (fmt.byte_rate > 0).then(|| (u64::from(fmt.byte_rate) * 8 / 1000) as u32);

    let audio_info = AudioStreamInfo {
        sample_rate: Some(fmt.sample_rate),
        channels: Some(fmt.channels),
        bits_per_sample: Some(fmt.bits_per_sample),
        bitrate_kbps,
        duration_ms,
    };

    let mut diagnostics = ContainerDiagnostics {
        riff_chunks: chunks.iter().map(Chunk::id_str).collect(),
        ..ContainerDiagnostics::default()
    };

    let riff_c2pa = c2pa::inspect_c2pa(chunks);
    if riff_c2pa.riff_chunk {
        diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
    }

    // 1. Parse embedded `id3 ` / `ID3 ` chunk if present.
    let id3_parsed = if let Some(id3_chunk) = find_id3_chunk(chunks) {
        match parse_id3v2_bytes(&id3_chunk.payload) {
            Ok(tag) => {
                let res = read_id3v2_tag(&tag);
                diagnostics.tag_containers.push(format!(
                    "RIFF {} ({})",
                    id3_chunk.id_str(),
                    res.version_label
                ));
                if res.has_c2pa_geob {
                    diagnostics.c2pa_locations.push("id3:GEOB".to_owned());
                }
                diagnostics.warnings.extend(res.warnings);
                Some(res.metadata)
            }
            Err(_) => {
                diagnostics
                    .warnings
                    .push("RIFF id3 chunk could not be parsed".to_owned());
                None
            }
        }
    } else {
        None
    };

    // 2. Parse `LIST/INFO` chunk if present.
    let info_parsed = if let Some(list_chunk) = find_list_info_chunk(chunks) {
        diagnostics.tag_containers.push("RIFF LIST/INFO".to_owned());
        Some(parse_list_info_metadata(&list_chunk.payload))
    } else {
        None
    };

    // 3. Merge with `id3 ` as canonical source and detect sync mismatches against `LIST/INFO`.
    let metadata = match (id3_parsed, info_parsed) {
        (Some(mut id3_meta), Some(info_meta)) => {
            detect_wav_sync_mismatches(&id3_meta, &info_meta, &mut diagnostics.wav_sync_mismatches);
            merge_info_fallbacks(&mut id3_meta, info_meta);
            id3_meta
        }
        (Some(id3_meta), None) => id3_meta,
        (None, Some(info_meta)) => info_meta,
        (None, None) => TrackMetadata::default(),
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

    WavReadOutcome {
        audio_info,
        metadata,
        diagnostics,
    }
}

/// Applies canonical metadata onto a [`RiffFile`] in memory according to `options`,
/// leaving all non-tag chunks (`fmt `, `data`, `bext`, `iXML`, `cue `, `smpl`, `LIST/adtl`,
/// vendor chunks, etc.) and their ordering 100% untouched.
pub fn apply_to_riff(
    riff: &mut RiffFile,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<WriteMetadataOutcome> {
    let mut outcome = WriteMetadataOutcome::default();

    if options.strip_c2pa {
        let before = riff.chunks.len();
        riff.chunks.retain(|c| c.id != C2PA_ID);
        if riff.chunks.len() != before {
            outcome.c2pa_removed.push("riff:C2PA".to_owned());
        }
    }

    match options.wav_tag_policy {
        WavTagPolicy::Id3AndListInfoSync => {
            update_riff_id3_chunk(riff, metadata, options, &mut outcome)?;
            update_riff_list_info_chunk(riff, metadata);
        }
        WavTagPolicy::Id3Only => {
            update_riff_id3_chunk(riff, metadata, options, &mut outcome)?;
        }
        WavTagPolicy::ListInfoOnly => {
            if !metadata.pictures.is_empty() {
                outcome.warnings.push(
                    "RIFF LIST/INFO does not support embedded artwork; pictures were not written"
                        .to_owned(),
                );
            }
            update_riff_list_info_chunk(riff, metadata);
            if options.strip_c2pa {
                for chunk in riff
                    .chunks
                    .iter_mut()
                    .filter(|c| c.id == ID3_LOWER || c.id == ID3_UPPER)
                {
                    let inspected = c2pa::inspect_id3_c2pa(&chunk.payload);
                    if let Some(clean) = c2pa::strip_id3(&chunk.payload) {
                        chunk.payload = clean;
                        if inspected.has_geob {
                            outcome.c2pa_removed.push("id3:GEOB".to_owned());
                        }
                        for (idx, kind) in inspected.apic_c2pa {
                            outcome
                                .c2pa_removed
                                .push(format!("picture[{idx}]:{}", kind.location_tag()));
                        }
                    }
                }
            }
        }
    }

    Ok(outcome)
}

/// Rewrites metadata in a WAV file on disk using [`RiffFile::read`] and [`RiffFile::emit`].
///
/// Validates the 4 GiB RIFF32 envelope before truncating `path`, then streams
/// directly through a `BufWriter` without duplicating the WAV payload in memory.
pub fn write_path(
    path: &Path,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<WriteMetadataOutcome> {
    let mut riff = RiffFile::read(path).map_err(|e| e.at_path("read", path))?;
    let outcome = apply_to_riff(&mut riff, metadata, options)?;

    // Validate the 32-bit RIFF envelope before truncating the target file.
    riff.validate_riff32_size()
        .map_err(|e| e.at_path("write", path))?;

    let file = File::create(path).map_err(|source| AppError::Filesystem {
        stage: "write",
        path: path.to_path_buf(),
        source,
    })?;
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
    riff.emit(&mut writer)
        .map_err(|e| e.at_path("write", path))?;
    writer.flush().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: path.to_path_buf(),
        source,
    })?;

    Ok(outcome)
}

pub(crate) fn find_id3_chunk(chunks: &[Chunk]) -> Option<&Chunk> {
    chunks
        .iter()
        .find(|c| c.id == ID3_LOWER || c.id == ID3_UPPER)
}

fn find_id3_chunk_index(chunks: &[Chunk]) -> Option<usize> {
    chunks
        .iter()
        .position(|c| c.id == ID3_LOWER || c.id == ID3_UPPER)
}

pub(crate) fn is_list_info_chunk(chunk: &Chunk) -> bool {
    chunk.id == LIST_ID && chunk.payload.len() >= 4 && &chunk.payload[..4] == b"INFO"
}

pub(crate) fn find_list_info_chunk(chunks: &[Chunk]) -> Option<&Chunk> {
    chunks.iter().find(|c| is_list_info_chunk(c))
}

fn find_list_info_chunk_index(chunks: &[Chunk]) -> Option<usize> {
    chunks.iter().position(is_list_info_chunk)
}

/// Removes existing WAV metadata tag chunks (`id3 `, `ID3 `, and `LIST/INFO`) while
/// leaving all non-tag chunks (`fmt `, `data`, `bext`, `iXML`, `cue `, `smpl`,
/// `LIST/adtl`, vendor chunks, etc.) and their ordering untouched.
pub(crate) fn strip_tag_chunks(chunks: &mut Vec<Chunk>) {
    chunks.retain(|c| c.id != ID3_LOWER && c.id != ID3_UPPER && !is_list_info_chunk(c));
}

fn update_riff_id3_chunk(
    riff: &mut RiffFile,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
    outcome: &mut WriteMetadataOutcome,
) -> AppResult<()> {
    let existing_idx = find_id3_chunk_index(&riff.chunks);
    let (mut tag, existing_version) = if let Some(idx) = existing_idx {
        match parse_id3v2_bytes(&riff.chunks[idx].payload) {
            Ok(existing) => {
                let ver = existing.original_version();
                (existing, Some(ver))
            }
            Err(_) => {
                outcome.warnings.push(
                    "Replaced malformed RIFF id3 chunk with freshly serialized ID3v2 tag"
                        .to_owned(),
                );
                (Id3v2Tag::new(), None)
            }
        }
    } else {
        (Id3v2Tag::new(), None)
    };

    let write_res = apply_metadata_to_id3v2(&mut tag, metadata, options, existing_version);
    outcome.warnings.extend(write_res.warnings);
    outcome.c2pa_removed.extend(write_res.c2pa_removed);

    if tag.is_empty() {
        if let Some(idx) = existing_idx {
            riff.chunks.remove(idx);
        }
        return Ok(());
    }

    let bytes = dump_id3v2_bytes(&tag, write_res.use_id3v23, 0)?;
    if let Some(idx) = existing_idx {
        // Keep existing chunk position and FourCC (`id3 ` vs `ID3 `).
        riff.chunks[idx].payload = bytes;
    } else {
        riff.chunks.push(Chunk {
            id: ID3_LOWER,
            payload: bytes,
        });
    }
    Ok(())
}

/// Raw `LIST/INFO` subchunk `(FourCC, payload_bytes)`.
struct InfoSubchunk {
    id: [u8; 4],
    raw: Vec<u8>,
}

fn parse_info_subchunks(payload: &[u8]) -> Vec<InfoSubchunk> {
    let mut subchunks = Vec::new();
    if payload.len() < 4 || &payload[..4] != b"INFO" {
        return subchunks;
    }
    let mut cursor = 4;
    while cursor + 8 <= payload.len() {
        let Ok(id): Result<[u8; 4], _> = payload[cursor..cursor + 4].try_into() else {
            break;
        };
        let Ok(len_bytes): Result<[u8; 4], _> = payload[cursor + 4..cursor + 8].try_into() else {
            break;
        };
        let sub_len = u32::from_le_bytes(len_bytes) as usize;
        cursor += 8;
        let Some(end) = cursor.checked_add(sub_len) else {
            break;
        };
        if end > payload.len() {
            break;
        }
        subchunks.push(InfoSubchunk {
            id,
            raw: payload[cursor..end].to_vec(),
        });
        cursor = end;
        if sub_len % 2 == 1 && cursor < payload.len() {
            cursor += 1;
        }
    }
    subchunks
}

fn decode_info_text(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn encode_info_text(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 1);
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    out
}

pub(crate) fn parse_list_info_metadata(payload: &[u8]) -> TrackMetadata {
    let mut meta = TrackMetadata::default();
    let mut album_from_ialb: Option<String> = None;
    let mut track_from_iprt: Option<(Option<u32>, Option<u32>)> = None;

    for sub in parse_info_subchunks(payload) {
        let text = decode_info_text(&sub.raw);
        if text.is_empty() {
            continue;
        }
        match &sub.id {
            b"INAM" => meta.title = Some(text),
            b"IART" => meta.artist = Some(text),
            b"IPRD" => meta.album = Some(text),
            b"IALB" => album_from_ialb = Some(text),
            b"ITRK" => {
                let (num, total) = parse_number_pair_str(&text);
                meta.track_number = num;
                meta.track_total = total;
            }
            b"IPRT" => {
                track_from_iprt = Some(parse_number_pair_str(&text));
            }
            b"ICRD" => meta.date = Some(text),
            b"IGNR" => meta.genre = Some(text),
            b"ICMT" => meta.comment = Some(text),
            b"ICOP" => meta.copyright = Some(text),
            b"ISRC" => meta.isrc = Some(text),
            b"ISFT" => meta.encoder = Some(text),
            b"IENG" => {
                meta.custom
                    .entry("ENGINEER".to_owned())
                    .or_default()
                    .push(text);
            }
            _ => {}
        }
    }

    if meta.album.is_none() {
        meta.album = album_from_ialb;
    }
    if meta.track_number.is_none() {
        if let Some((num, total)) = track_from_iprt {
            meta.track_number = num;
            if meta.track_total.is_none() {
                meta.track_total = total;
            }
        }
    }
    meta
}

fn detect_wav_sync_mismatches(
    id3_meta: &TrackMetadata,
    info_meta: &TrackMetadata,
    mismatches: &mut Vec<String>,
) {
    let mut check_str = |name: &str, a: Option<&str>, b: Option<&str>| {
        if a.map(str::trim) != b.map(str::trim) {
            mismatches.push(name.to_owned());
        }
    };
    check_str(
        "title",
        id3_meta.title.as_deref(),
        info_meta.title.as_deref(),
    );
    check_str(
        "artist",
        id3_meta.artist.as_deref(),
        info_meta.artist.as_deref(),
    );
    check_str(
        "album",
        id3_meta.album.as_deref(),
        info_meta.album.as_deref(),
    );
    check_str("date", id3_meta.date.as_deref(), info_meta.date.as_deref());
    check_str(
        "genre",
        id3_meta.genre.as_deref(),
        info_meta.genre.as_deref(),
    );
    check_str(
        "comment",
        id3_meta.comment.as_deref(),
        info_meta.comment.as_deref(),
    );
    check_str(
        "copyright",
        id3_meta.copyright.as_deref(),
        info_meta.copyright.as_deref(),
    );
    check_str("isrc", id3_meta.isrc.as_deref(), info_meta.isrc.as_deref());
    check_str(
        "encoder",
        id3_meta.encoder.as_deref(),
        info_meta.encoder.as_deref(),
    );
    if id3_meta.track_number != info_meta.track_number {
        mismatches.push("track_number".to_owned());
    }
}

fn merge_info_fallbacks(canonical: &mut TrackMetadata, info: TrackMetadata) {
    if canonical.title.is_none() {
        canonical.title = info.title;
    }
    if canonical.artist.is_none() {
        canonical.artist = info.artist;
    }
    if canonical.album.is_none() {
        canonical.album = info.album;
    }
    if canonical.track_number.is_none() {
        canonical.track_number = info.track_number;
    }
    if canonical.track_total.is_none() {
        canonical.track_total = info.track_total;
    }
    if canonical.date.is_none() {
        canonical.date = info.date;
    }
    if canonical.genre.is_none() {
        canonical.genre = info.genre;
    }
    if canonical.comment.is_none() {
        canonical.comment = info.comment;
    }
    if canonical.copyright.is_none() {
        canonical.copyright = info.copyright;
    }
    if canonical.isrc.is_none() {
        canonical.isrc = info.isrc;
    }
    if canonical.encoder.is_none() {
        canonical.encoder = info.encoder;
    }
    for (k, v) in info.custom {
        canonical.custom.entry(k).or_insert(v);
    }
}

fn update_riff_list_info_chunk(riff: &mut RiffFile, metadata: &TrackMetadata) {
    let existing_idx = find_list_info_chunk_index(&riff.chunks);
    let existing_payload = existing_idx.map(|i| riff.chunks[i].payload.as_slice());

    let new_payload = build_updated_list_info_payload(existing_payload, metadata);
    match (existing_idx, new_payload) {
        (Some(idx), Some(payload)) => {
            riff.chunks[idx].payload = payload;
        }
        (Some(idx), None) => {
            riff.chunks.remove(idx);
        }
        (None, Some(payload)) => {
            let new_chunk = Chunk {
                id: LIST_ID,
                payload,
            };
            // Place before an existing `id3 ` chunk if present, else at the end.
            if let Some(id3_idx) = find_id3_chunk_index(&riff.chunks) {
                riff.chunks.insert(id3_idx, new_chunk);
            } else {
                riff.chunks.push(new_chunk);
            }
        }
        (None, None) => {}
    }
}

/// Returns field keys in `metadata` that cannot be stored in RIFF `LIST/INFO`
/// when writing with [`WavTagPolicy::ListInfoOnly`].
pub(crate) fn unsupported_list_info_fields(metadata: &TrackMetadata) -> Vec<String> {
    let mut unsupported = Vec::new();
    if metadata.album_artist.is_some() {
        unsupported.push("album_artist".to_owned());
    }
    if metadata.track_total.is_some() {
        unsupported.push("track_total".to_owned());
    }
    if metadata.disc_number.is_some() {
        unsupported.push("disc_number".to_owned());
    }
    if metadata.disc_total.is_some() {
        unsupported.push("disc_total".to_owned());
    }
    if metadata.composer.is_some() {
        unsupported.push("composer".to_owned());
    }
    if metadata.lyrics.is_some() {
        unsupported.push("lyrics".to_owned());
    }
    if metadata.bpm.is_some() {
        unsupported.push("bpm".to_owned());
    }
    if metadata.initial_key.is_some() {
        unsupported.push("initial_key".to_owned());
    }
    if metadata.publisher.is_some() {
        unsupported.push("publisher".to_owned());
    }
    for key in metadata.custom.keys() {
        if key != "ENGINEER" {
            unsupported.push(format!("custom.{key}"));
        }
    }
    unsupported
}

/// Updates only the managed `LIST/INFO` FourCCs while preserving every non-managed subchunk
/// (such as vendor/DAW custom `DISP`, `ITCH`, `IMED`, etc.) byte-for-byte in its original order.
fn build_updated_list_info_payload(
    existing_payload: Option<&[u8]>,
    metadata: &TrackMetadata,
) -> Option<Vec<u8>> {
    let mut subchunks = existing_payload
        .map(parse_info_subchunks)
        .unwrap_or_default();

    let track_str = metadata.track_number.map(|n| n.to_string());
    let engineer_str = metadata
        .custom
        .get("ENGINEER")
        .and_then(|vals| vals.first())
        .map(String::as_str);

    struct ManagedInfoField<'a> {
        fourcc: [u8; 4],
        value: Option<&'a str>,
        legacy_alias: Option<[u8; 4]>,
    }

    let managed = [
        ManagedInfoField {
            fourcc: *b"INAM",
            value: metadata.title.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"IART",
            value: metadata.artist.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"IPRD",
            value: metadata.album.as_deref(),
            legacy_alias: Some(*b"IALB"),
        },
        ManagedInfoField {
            fourcc: *b"ITRK",
            value: track_str.as_deref(),
            legacy_alias: Some(*b"IPRT"),
        },
        ManagedInfoField {
            fourcc: *b"ICRD",
            value: metadata.date.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"IGNR",
            value: metadata.genre.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"ICMT",
            value: metadata.comment.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"ICOP",
            value: metadata.copyright.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"ISRC",
            value: metadata.isrc.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"ISFT",
            value: metadata.encoder.as_deref(),
            legacy_alias: None,
        },
        ManagedInfoField {
            fourcc: *b"IENG",
            value: engineer_str,
            legacy_alias: None,
        },
    ];

    for ManagedInfoField {
        fourcc,
        value,
        legacy_alias,
    } in managed
    {
        if let Some(alias) = legacy_alias {
            subchunks.retain(|s| s.id != alias);
        }
        match value.filter(|s| !s.is_empty()) {
            Some(text) => {
                let encoded = encode_info_text(text);
                if let Some(existing) = subchunks.iter_mut().find(|s| s.id == fourcc) {
                    existing.raw = encoded;
                } else {
                    subchunks.push(InfoSubchunk {
                        id: fourcc,
                        raw: encoded,
                    });
                }
            }
            None => {
                subchunks.retain(|s| s.id != fourcc);
            }
        }
    }

    if subchunks.is_empty() {
        return None;
    }

    let mut payload = b"INFO".to_vec();
    for sub in subchunks {
        payload.extend_from_slice(&sub.id);
        payload.extend_from_slice(&(sub.raw.len() as u32).to_le_bytes());
        payload.extend_from_slice(&sub.raw);
        if sub.raw.len() % 2 == 1 {
            payload.push(0);
        }
    }
    Some(payload)
}
