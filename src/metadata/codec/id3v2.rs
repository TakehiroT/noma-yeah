//! Shared ID3v2.2 / v2.3 / v2.4 mapping over `lofty::id3::v2::Id3v2Tag`.
//!
//! Used by both the MP3 codec and the WAV `id3 ` chunk codec so both formats
//! share identical field mapping, unknown-frame preservation, ID3v2.3/v2.4
//! serialization policy, and C2PA inspection/removal semantics.

use std::borrow::Cow;
use std::io::Cursor;

use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::AudioFile as _;
use lofty::id3::v2::{
    AttachedPictureFrame, CommentFrame, ExtendedTextFrame, Frame, FrameId,
    GeneralEncapsulatedObject, Id3v2Tag, Id3v2Version, TextInformationFrame, TimestampFrame,
    UnsynchronizedTextFrame,
};
use lofty::iff::wav::WavFile;
use lofty::picture::{MimeType, Picture};
use lofty::tag::items::Timestamp;
use lofty::tag::{Accessor as _, TagExt as _};
use lofty::TextEncoding;

use crate::audio::c2pa;
use crate::error::{AppError, AppResult};
use crate::metadata::artwork;
use crate::metadata::model::{
    Id3v2VersionPolicy, MetadataWriteOptions, PictureKind, TrackMetadata,
};

const TITLE_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TIT2"));
const ARTIST_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TPE1"));
const ALBUM_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TALB"));
const ALBUM_ARTIST_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TPE2"));
const TRACK_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TRCK"));
const DISC_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TPOS"));
const DATE_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TDRC"));
const YEAR_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TYER"));
const TDAT_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TDAT"));
const TIME_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TIME"));
const GENRE_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TCON"));
const COMPOSER_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TCOM"));
const BPM_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TBPM"));
const INITIAL_KEY_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TKEY"));
const COPYRIGHT_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TCOP"));
const PUBLISHER_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TPUB"));
const ISRC_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TSRC"));
const ENCODER_ID: FrameId<'static> = FrameId::Valid(Cow::Borrowed("TSSE"));

const DEFAULT_LANGUAGE: [u8; 3] = *b"eng";

#[derive(Debug, Clone)]
pub(crate) struct Id3v2ReadOutcome {
    pub metadata: TrackMetadata,
    pub version_label: &'static str,
    pub has_c2pa_geob: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Id3v2WriteOutcome {
    pub use_id3v23: bool,
    pub warnings: Vec<String>,
    pub c2pa_removed: Vec<String>,
}

#[must_use]
pub(crate) const fn version_label(version: Id3v2Version) -> &'static str {
    match version {
        Id3v2Version::V2 => "ID3v2.2",
        Id3v2Version::V3 => "ID3v2.3",
        Id3v2Version::V4 => "ID3v2.4",
    }
}

/// Resolves whether to write ID3v2.3 (`true`) or ID3v2.4 (`false`).
///
/// Per design doc §2.4 A & §8 #2:
/// - `V24Utf8` -> ID3v2.4 (UTF-8)
/// - `V23Utf16` -> ID3v2.3 (UTF-16)
/// - `Preserve` -> preserve existing v2.3, otherwise write v2.4 (including newly created tags
///   and upgraded ID3v2.2 tags).
#[must_use]
pub(crate) fn should_use_id3v23(
    policy: Id3v2VersionPolicy,
    existing_version: Option<Id3v2Version>,
) -> bool {
    match policy {
        Id3v2VersionPolicy::V24Utf8 => false,
        Id3v2VersionPolicy::V23Utf16 => true,
        Id3v2VersionPolicy::Preserve => matches!(existing_version, Some(Id3v2Version::V3)),
    }
}

/// Parses raw ID3v2 bytes (e.g. from a WAV `id3 ` chunk) into a lofty [`Id3v2Tag`].
pub(crate) fn parse_id3v2_bytes(payload: &[u8]) -> AppResult<Id3v2Tag> {
    if payload.len() < 10 || &payload[..3] != b"ID3" {
        return Err(AppError::Metadata(
            "invalid ID3v2 header in embedded tag bytes".into(),
        ));
    }
    let pad = payload.len() % 2;
    let riff_size = u32::try_from(4 + 8 + payload.len() + pad)
        .map_err(|_| AppError::Metadata("ID3v2 tag exceeds RIFF32 size limit".into()))?;
    let chunk_size = u32::try_from(payload.len())
        .map_err(|_| AppError::Metadata("ID3v2 tag exceeds RIFF32 chunk size limit".into()))?;

    let mut envelope = Vec::with_capacity(12 + 8 + payload.len() + pad);
    envelope.extend_from_slice(b"RIFF");
    envelope.extend_from_slice(&riff_size.to_le_bytes());
    envelope.extend_from_slice(b"WAVE");
    envelope.extend_from_slice(b"id3 ");
    envelope.extend_from_slice(&chunk_size.to_le_bytes());
    envelope.extend_from_slice(payload);
    if pad == 1 {
        envelope.push(0);
    }

    let mut cursor = Cursor::new(envelope);
    let parse_opts = ParseOptions::new()
        .read_properties(false)
        .parsing_mode(ParsingMode::Relaxed);
    let mut wav = WavFile::read_from(&mut cursor, parse_opts)
        .map_err(|e| AppError::Metadata(format!("failed to parse ID3v2 tag: {e}")))?;
    wav.remove_id3v2()
        .ok_or_else(|| AppError::Metadata("ID3v2 tag missing after parse".into()))
}

/// Serializes an [`Id3v2Tag`] to raw ID3v2 bytes with the chosen version and padding.
pub(crate) fn dump_id3v2_bytes(
    tag: &Id3v2Tag,
    use_id3v23: bool,
    padding_bytes: u32,
) -> AppResult<Vec<u8>> {
    if tag.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut write_opts = WriteOptions::new().preferred_padding(padding_bytes);
    write_opts = write_opts.use_id3v23(use_id3v23);
    tag.dump_to(&mut out, write_opts)
        .map_err(|e| AppError::Metadata(format!("failed to serialize ID3v2 tag: {e}")))?;
    Ok(out)
}

/// Extracts canonical [`TrackMetadata`] and structural diagnostics from an [`Id3v2Tag`].
pub(crate) fn read_id3v2_tag(tag: &Id3v2Tag) -> Id3v2ReadOutcome {
    let mut meta = TrackMetadata::default();
    let mut warnings = Vec::new();

    let version = tag.original_version();
    if version == Id3v2Version::V2 {
        warnings.push("ID3v2.2 tag detected; saving will upgrade it to ID3v2.4/v2.3".to_owned());
    }

    meta.title = get_non_empty_text(tag, &TITLE_ID);
    meta.artist = get_non_empty_text(tag, &ARTIST_ID);
    meta.album = get_non_empty_text(tag, &ALBUM_ID);
    meta.album_artist = get_non_empty_text(tag, &ALBUM_ARTIST_ID);

    let (track_num, track_tot) = parse_number_pair_frame(tag, &TRACK_ID);
    meta.track_number = track_num;
    meta.track_total = track_tot;

    let (disc_num, disc_tot) = parse_number_pair_frame(tag, &DISC_ID);
    meta.disc_number = disc_num;
    meta.disc_total = disc_tot;

    meta.date = extract_date(tag);
    meta.genre = tag
        .genre()
        .map(|g| g.into_owned())
        .filter(|s| !s.is_empty());
    meta.composer = get_non_empty_text(tag, &COMPOSER_ID);
    meta.comment = tag
        .comments()
        .next()
        .map(|c| c.content.to_string())
        .filter(|s| !s.is_empty());
    meta.lyrics = tag
        .unsync_text()
        .find(|u| u.description.is_empty())
        .map(|u| u.content.to_string())
        .filter(|s| !s.is_empty());
    meta.bpm = get_non_empty_text(tag, &BPM_ID).and_then(|s| parse_bpm(&s));
    meta.initial_key = get_non_empty_text(tag, &INITIAL_KEY_ID);
    meta.copyright = get_non_empty_text(tag, &COPYRIGHT_ID);
    meta.publisher = get_non_empty_text(tag, &PUBLISHER_ID);
    meta.isrc = get_non_empty_text(tag, &ISRC_ID);
    meta.encoder = get_non_empty_text(tag, &ENCODER_ID);

    let mut has_c2pa_geob = false;
    for frame in tag {
        match frame {
            Frame::UserText(ExtendedTextFrame {
                description,
                content,
                ..
            }) => {
                let key = TrackMetadata::normalize_custom_key(description);
                if key.is_empty() {
                    continue;
                }
                let values: Vec<String> = content
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                if !values.is_empty() {
                    meta.custom.entry(key).or_default().extend(values);
                }
            }
            Frame::Picture(AttachedPictureFrame { picture, .. }) => {
                let slot = artwork::picture_slot_from_embedded(
                    PictureKind::from_lofty(picture.pic_type()),
                    picture.mime_type().map(MimeType::as_str),
                    picture.description().unwrap_or_default().to_owned(),
                    picture.data().to_vec(),
                );
                meta.pictures.push(slot);
            }
            Frame::Binary(bin) if frame.id_str() == "GEOB" && is_c2pa_geob_frame(bin) => {
                has_c2pa_geob = true;
            }
            _ => {}
        }
    }

    if meta.date.is_none() {
        if let Some(fallback_dates) = meta.custom.remove("DATE") {
            meta.date = fallback_dates.into_iter().next();
        }
    }

    Id3v2ReadOutcome {
        metadata: meta,
        version_label: version_label(version),
        has_c2pa_geob,
        warnings,
    }
}

/// Applies canonical [`TrackMetadata`] onto an [`Id3v2Tag`] in place, preserving all
/// unmapped / unknown frames (`PRIV`, `UFID`, `POPM`, `PCNT`, `SYLT`, `RVA2`, non-C2PA `GEOB`,
/// `TIPL`, non-empty-description `COMM`/`USLT`, etc.).
pub(crate) fn apply_metadata_to_id3v2(
    tag: &mut Id3v2Tag,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
    existing_version: Option<Id3v2Version>,
) -> Id3v2WriteOutcome {
    let use_id3v23 = should_use_id3v23(options.id3v2_version, existing_version);
    let mut warnings = Vec::new();
    let mut c2pa_removed = Vec::new();

    if existing_version == Some(Id3v2Version::V2) {
        let target = if use_id3v23 { "ID3v2.3" } else { "ID3v2.4" };
        warnings.push(format!("Upgraded ID3v2.2 tag to {target}"));
    }

    set_or_remove_text(tag, TITLE_ID, metadata.title.as_deref());
    set_or_remove_text(tag, ARTIST_ID, metadata.artist.as_deref());
    set_or_remove_text(tag, ALBUM_ID, metadata.album.as_deref());
    set_or_remove_text(tag, ALBUM_ARTIST_ID, metadata.album_artist.as_deref());

    let track_str = format_number_pair(metadata.track_number, metadata.track_total);
    set_or_remove_text(tag, TRACK_ID, track_str.as_deref());

    let disc_str = format_number_pair(metadata.disc_number, metadata.disc_total);
    set_or_remove_text(tag, DISC_ID, disc_str.as_deref());

    // Replace all TXXX frames with the canonical custom map (preserving a free-text DATE
    // fallback if `set_date` stored a non-ISO date in TXXX:DATE).
    let free_text_date_written = !set_date(tag, metadata.date.as_deref());
    set_or_remove_text(tag, GENRE_ID, metadata.genre.as_deref());
    set_or_remove_text(tag, COMPOSER_ID, metadata.composer.as_deref());
    set_comment(tag, metadata.comment.as_deref());
    set_lyrics(tag, metadata.lyrics.as_deref());

    let bpm_str = metadata.bpm.map(|v| v.to_string());
    set_or_remove_text(tag, BPM_ID, bpm_str.as_deref());
    set_or_remove_text(tag, INITIAL_KEY_ID, metadata.initial_key.as_deref());
    set_or_remove_text(tag, COPYRIGHT_ID, metadata.copyright.as_deref());
    set_or_remove_text(tag, PUBLISHER_ID, metadata.publisher.as_deref());
    set_or_remove_text(tag, ISRC_ID, metadata.isrc.as_deref());
    set_or_remove_text(tag, ENCODER_ID, metadata.encoder.as_deref());

    tag.retain(|frame| !matches!(frame, Frame::UserText(_)));
    if free_text_date_written {
        if let Some(raw_date) = metadata.date.as_deref().filter(|s| !s.is_empty()) {
            let _ = tag.insert(Frame::UserText(ExtendedTextFrame::new(
                TextEncoding::UTF8,
                "DATE".to_owned(),
                raw_date.to_owned(),
            )));
        }
    }
    for (raw_key, values) in &metadata.custom {
        let key = TrackMetadata::normalize_custom_key(raw_key);
        if key.is_empty() || (free_text_date_written && key == "DATE") {
            continue;
        }
        let non_empty: Vec<&str> = values
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            continue;
        }
        let joined = non_empty.join("\0");
        let _ = tag.insert(Frame::UserText(ExtendedTextFrame::new(
            TextEncoding::UTF8,
            key,
            joined,
        )));
    }

    // Replace APIC frames while honoring C2PA stripping on embedded image payloads.
    tag.retain(|frame| !matches!(frame, Frame::Picture(_)));
    for (idx, slot) in metadata.pictures.iter().enumerate() {
        let Some(raw) = slot.raw_bytes.as_deref() else {
            continue;
        };
        let bytes = if options.strip_c2pa {
            match c2pa::strip_image_bytes(raw) {
                Some((clean, kind)) => {
                    c2pa_removed.push(format!("picture[{idx}]:{}", kind.location_tag()));
                    clean
                }
                None => raw.to_vec(),
            }
        } else {
            raw.to_vec()
        };
        let pic = Picture::unchecked(bytes)
            .pic_type(slot.picture_type.to_lofty())
            .mime_type(MimeType::from_str(&slot.mime_type))
            .description(slot.description.clone())
            .build();
        let _ = tag.insert_picture(pic);
    }

    // Structurally remove C2PA GEOB frames when strip_c2pa is enabled, keeping all other GEOBs.
    if options.strip_c2pa {
        let mut removed_geob = false;
        tag.retain(|frame| {
            if let Frame::Binary(bin) = frame {
                if frame.id_str() == "GEOB" && is_c2pa_geob_frame(bin) {
                    removed_geob = true;
                    return false;
                }
            }
            true
        });
        if removed_geob {
            c2pa_removed.push("id3:GEOB".to_owned());
        }
    }

    Id3v2WriteOutcome {
        use_id3v23,
        warnings,
        c2pa_removed,
    }
}

fn get_non_empty_text(tag: &Id3v2Tag, id: &FrameId<'_>) -> Option<String> {
    tag.get_text(id)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub(crate) fn parse_number_pair_str(raw: &str) -> (Option<u32>, Option<u32>) {
    let mut parts = raw.split(['/', '\0']);
    let first = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u32>().ok());
    let second = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u32>().ok());
    (first, second)
}

fn parse_number_pair_frame(tag: &Id3v2Tag, id: &FrameId<'_>) -> (Option<u32>, Option<u32>) {
    match tag.get_text(id) {
        Some(raw) => parse_number_pair_str(raw),
        None => (None, None),
    }
}

fn format_number_pair(number: Option<u32>, total: Option<u32>) -> Option<String> {
    match (number, total) {
        (Some(n), Some(t)) => Some(format!("{n}/{t}")),
        (Some(n), None) => Some(n.to_string()),
        (None, Some(t)) => Some(format!("/{t}")),
        (None, None) => None,
    }
}

pub(crate) fn parse_bpm(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(int_val) = trimmed.parse::<u32>() {
        return Some(int_val);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= f64::from(u32::MAX))
        .map(|v| v.round() as u32)
}

fn extract_date(tag: &Id3v2Tag) -> Option<String> {
    if let Some(frame) = tag.get(&DATE_ID) {
        match frame {
            Frame::Timestamp(TimestampFrame { timestamp, .. }) => {
                let s = timestamp.to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
            Frame::Text(TextInformationFrame { value, .. }) if !value.is_empty() => {
                return Some(value.to_string());
            }
            _ => {}
        }
    }
    if let Some(year) = get_non_empty_text(tag, &YEAR_ID) {
        if let Some(tdat) = get_non_empty_text(tag, &TDAT_ID) {
            if tdat.len() == 4
                && tdat.is_ascii()
                && year.len() == 4
                && year.chars().all(|c| c.is_ascii_digit())
            {
                let day = &tdat[0..2];
                let month = &tdat[2..4];
                if day.chars().all(|c| c.is_ascii_digit())
                    && month.chars().all(|c| c.is_ascii_digit())
                {
                    return Some(format!("{year}-{month}-{day}"));
                }
            }
        }
        return Some(year);
    }
    None
}

/// Writes an ISO-8601 `date` into `TDRC` (which lofty splits into `TYER`+`TDAT` for ID3v2.3)
/// and returns `true`. Returns `false` when `date` is a non-ISO free string so the caller can
/// store it safely in `TXXX:DATE` instead of emitting an invalid timestamp frame.
fn set_date(tag: &mut Id3v2Tag, date: Option<&str>) -> bool {
    let _ = tag.remove(&DATE_ID);
    let _ = tag.remove(&YEAR_ID);
    let _ = tag.remove(&TDAT_ID);
    let _ = tag.remove(&TIME_ID);

    let Some(raw) = date.filter(|s| !s.is_empty()) else {
        return true;
    };
    let trimmed = raw.trim();
    if let Ok(ts) = trimmed.parse::<Timestamp>() {
        if ts.to_string() == trimmed {
            let _ = tag.insert(Frame::Timestamp(TimestampFrame::new(
                DATE_ID,
                TextEncoding::UTF8,
                ts,
            )));
            return true;
        }
    }
    false
}

fn set_or_remove_text(tag: &mut Id3v2Tag, id: FrameId<'static>, value: Option<&str>) {
    let _ = tag.remove(&id);
    if let Some(val) = value.filter(|s| !s.is_empty()) {
        let _ = tag.insert(Frame::Text(TextInformationFrame::new(
            id,
            TextEncoding::UTF8,
            val.to_owned(),
        )));
    }
}

fn set_comment(tag: &mut Id3v2Tag, comment: Option<&str>) {
    let existing_lang = tag
        .comments()
        .next()
        .map(|c| c.language)
        .unwrap_or(DEFAULT_LANGUAGE);
    tag.retain(|frame| !matches!(frame, Frame::Comment(c) if c.description.is_empty()));
    if let Some(val) = comment.filter(|s| !s.is_empty()) {
        let _ = tag.insert(Frame::Comment(CommentFrame::new(
            TextEncoding::UTF8,
            existing_lang,
            "",
            val.to_owned(),
        )));
    }
}

fn set_lyrics(tag: &mut Id3v2Tag, lyrics: Option<&str>) {
    let existing_lang = tag
        .unsync_text()
        .find(|u| u.description.is_empty())
        .map(|u| u.language)
        .unwrap_or(DEFAULT_LANGUAGE);
    tag.retain(|frame| !matches!(frame, Frame::UnsynchronizedText(u) if u.description.is_empty()));
    if let Some(val) = lyrics.filter(|s| !s.is_empty()) {
        let _ = tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            existing_lang,
            "",
            val.to_owned(),
        )));
    }
}

pub(crate) fn is_c2pa_geob_frame(bin: &lofty::id3::v2::BinaryFrame<'_>) -> bool {
    if let Ok(geob) = GeneralEncapsulatedObject::parse(&bin.data, bin.flags()) {
        if let Some(mime) = geob.mime_type.as_deref() {
            return c2pa::is_c2pa_media_type(mime);
        }
    }
    // Fallback structural MIME prefix check (encoding byte + Latin-1 NUL-terminated MIME).
    bin.data
        .get(1..)
        .and_then(|rest| rest.split(|&b| b == 0).next())
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .is_some_and(c2pa::is_c2pa_media_type)
}
