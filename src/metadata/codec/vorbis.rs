//! Shared Vorbis Comment mapping for OGG Vorbis and FLAC codecs.

use std::collections::BTreeMap;

use lofty::ogg::{OggPictureStorage as _, VorbisComments};
use lofty::picture::{MimeType, Picture, PictureInformation};

use crate::audio::c2pa;
use crate::metadata::artwork;
use crate::metadata::codec::id3v2::{parse_bpm, parse_number_pair_str};
use crate::metadata::model::{PictureKind, PictureSlot, TrackMetadata};

/// Managed Vorbis Comment primary keys and read aliases (all uppercase).
const MANAGED_PRIMARY_KEYS: &[&str] = &[
    "TITLE",
    "ARTIST",
    "ALBUM",
    "ALBUMARTIST",
    "TRACKNUMBER",
    "TRACKTOTAL",
    "DISCNUMBER",
    "DISCTOTAL",
    "DATE",
    "GENRE",
    "COMPOSER",
    "COMMENT",
    "LYRICS",
    "BPM",
    "INITIALKEY",
    "COPYRIGHT",
    "ORGANIZATION",
    "ISRC",
    "ENCODER",
];

const MANAGED_ALIAS_KEYS: &[&str] = &[
    "ALBUM_ARTIST",
    "TOTALTRACKS",
    "TOTALDISCS",
    "YEAR",
    "DESCRIPTION",
    "UNSYNCEDLYRICS",
    "PUBLISHER",
    "LABEL",
];

/// Returns `true` when `key` conforms to the Xiph Vorbis Comment field name syntax
/// (printable ASCII `0x20..=0x7D`, excluding `'='`).
#[must_use]
pub(crate) fn is_valid_vorbis_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| (0x20..=0x7D).contains(&b) && b != b'=')
}

/// Returns `true` when any standard canonical text/numeric metadata field is populated.
#[must_use]
pub(crate) fn has_standard_text_fields(meta: &TrackMetadata) -> bool {
    meta.title.as_deref().is_some_and(|s| !s.is_empty())
        || meta.artist.as_deref().is_some_and(|s| !s.is_empty())
        || meta.album.as_deref().is_some_and(|s| !s.is_empty())
        || meta.album_artist.as_deref().is_some_and(|s| !s.is_empty())
        || meta.track_number.is_some()
        || meta.track_total.is_some()
        || meta.disc_number.is_some()
        || meta.disc_total.is_some()
        || meta.date.as_deref().is_some_and(|s| !s.is_empty())
        || meta.genre.as_deref().is_some_and(|s| !s.is_empty())
        || meta.composer.as_deref().is_some_and(|s| !s.is_empty())
        || meta.comment.as_deref().is_some_and(|s| !s.is_empty())
        || meta.lyrics.as_deref().is_some_and(|s| !s.is_empty())
        || meta.bpm.is_some()
        || meta.initial_key.as_deref().is_some_and(|s| !s.is_empty())
        || meta.copyright.as_deref().is_some_and(|s| !s.is_empty())
        || meta.publisher.as_deref().is_some_and(|s| !s.is_empty())
        || meta.isrc.as_deref().is_some_and(|s| !s.is_empty())
        || meta.encoder.as_deref().is_some_and(|s| !s.is_empty())
}

/// Returns `true` when any standard or custom text field (even one with an invalid
/// Vorbis key that will surface a warning) is populated.
#[must_use]
pub(crate) fn has_any_text_fields(meta: &TrackMetadata) -> bool {
    has_standard_text_fields(meta)
        || meta
            .custom
            .values()
            .any(|vals| vals.iter().any(|v| !v.is_empty()))
}

/// Returns `true` when at least one standard or valid Vorbis custom text field will be written.
#[must_use]
pub(crate) fn has_valid_vorbis_text_fields(meta: &TrackMetadata) -> bool {
    has_standard_text_fields(meta)
        || meta.custom.iter().any(|(raw_key, vals)| {
            let key = TrackMetadata::normalize_custom_key(raw_key);
            is_valid_vorbis_key(&key) && vals.iter().any(|v| !v.is_empty())
        })
}

/// Extracts canonical [`TrackMetadata`] from a [`VorbisComments`] tag (including any
/// embedded `METADATA_BLOCK_PICTURE` entries decoded by lofty).
pub(crate) fn read_vorbis_comments(vc: &VorbisComments) -> TrackMetadata {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in vc.items() {
        let key = TrackMetadata::normalize_custom_key(k);
        if key.is_empty() || v.is_empty() {
            continue;
        }
        grouped.entry(key).or_default().push(v.to_owned());
    }

    let title = take_single(&mut grouped, "TITLE", &[]);
    let artist = take_single(&mut grouped, "ARTIST", &[]);
    let album = take_single(&mut grouped, "ALBUM", &[]);
    let album_artist = take_single(&mut grouped, "ALBUMARTIST", &["ALBUM_ARTIST"]);

    let (track_number, mut track_total) = match take_single(&mut grouped, "TRACKNUMBER", &[]) {
        Some(raw) => parse_number_pair_str(&raw),
        None => (None, None),
    };
    if let Some(raw_total) = take_single(&mut grouped, "TRACKTOTAL", &["TOTALTRACKS"]) {
        if let Ok(total) = raw_total.trim().parse::<u32>() {
            track_total = Some(total);
        }
    }

    let (disc_number, mut disc_total) = match take_single(&mut grouped, "DISCNUMBER", &[]) {
        Some(raw) => parse_number_pair_str(&raw),
        None => (None, None),
    };
    if let Some(raw_total) = take_single(&mut grouped, "DISCTOTAL", &["TOTALDISCS"]) {
        if let Ok(total) = raw_total.trim().parse::<u32>() {
            disc_total = Some(total);
        }
    }

    let date = take_single(&mut grouped, "DATE", &["YEAR"]);
    let genre = take_joined(&mut grouped, "GENRE", "; ");
    let composer = take_single(&mut grouped, "COMPOSER", &[]);
    let comment = take_single(&mut grouped, "COMMENT", &["DESCRIPTION"]);
    let lyrics = take_single(&mut grouped, "LYRICS", &["UNSYNCEDLYRICS"]);
    let bpm = take_single(&mut grouped, "BPM", &[]).and_then(|s| parse_bpm(&s));
    let initial_key = take_single(&mut grouped, "INITIALKEY", &[]);
    let copyright = take_single(&mut grouped, "COPYRIGHT", &[]);
    let publisher = take_single(&mut grouped, "ORGANIZATION", &["PUBLISHER", "LABEL"]);
    let isrc = take_single(&mut grouped, "ISRC", &[]);
    let encoder = take_single(&mut grouped, "ENCODER", &[]);
    let pictures = vc
        .pictures()
        .iter()
        .map(|(pic, _)| picture_from_lofty(pic))
        .collect();

    TrackMetadata {
        title,
        artist,
        album,
        album_artist,
        track_number,
        track_total,
        disc_number,
        disc_total,
        date,
        genre,
        composer,
        comment,
        lyrics,
        bpm,
        initial_key,
        copyright,
        publisher,
        isrc,
        encoder,
        // Everything left in `grouped` becomes custom multi-value entries.
        custom: grouped,
        pictures,
    }
}

/// Applies canonical [`TrackMetadata`] onto a [`VorbisComments`] tag in place,
/// preserving the original vendor string and optionally updating `METADATA_BLOCK_PICTURE`.
pub(crate) fn apply_metadata_to_vorbis_comments(
    vc: &mut VorbisComments,
    metadata: &TrackMetadata,
    include_pictures: bool,
    strip_c2pa: bool,
) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut c2pa_removed = Vec::new();

    // Preserve vendor string; replace text items cleanly.
    let _ = vc.take_items().count();

    push_opt(vc, "TITLE", metadata.title.as_deref());
    push_opt(vc, "ARTIST", metadata.artist.as_deref());
    push_opt(vc, "ALBUM", metadata.album.as_deref());
    push_opt(vc, "ALBUMARTIST", metadata.album_artist.as_deref());
    if let Some(n) = metadata.track_number {
        vc.push("TRACKNUMBER".to_owned(), n.to_string());
    }
    if let Some(t) = metadata.track_total {
        vc.push("TRACKTOTAL".to_owned(), t.to_string());
    }
    if let Some(n) = metadata.disc_number {
        vc.push("DISCNUMBER".to_owned(), n.to_string());
    }
    if let Some(t) = metadata.disc_total {
        vc.push("DISCTOTAL".to_owned(), t.to_string());
    }
    push_opt(vc, "DATE", metadata.date.as_deref());
    push_opt(vc, "GENRE", metadata.genre.as_deref());
    push_opt(vc, "COMPOSER", metadata.composer.as_deref());
    push_opt(vc, "COMMENT", metadata.comment.as_deref());
    push_opt(vc, "LYRICS", metadata.lyrics.as_deref());
    if let Some(bpm) = metadata.bpm {
        vc.push("BPM".to_owned(), bpm.to_string());
    }
    push_opt(vc, "INITIALKEY", metadata.initial_key.as_deref());
    push_opt(vc, "COPYRIGHT", metadata.copyright.as_deref());
    push_opt(vc, "ORGANIZATION", metadata.publisher.as_deref());
    push_opt(vc, "ISRC", metadata.isrc.as_deref());
    push_opt(vc, "ENCODER", metadata.encoder.as_deref());

    for (raw_key, values) in &metadata.custom {
        let key = TrackMetadata::normalize_custom_key(raw_key);
        if key.is_empty() || MANAGED_PRIMARY_KEYS.contains(&key.as_str()) {
            continue;
        }
        // Only write alias keys if explicitly present in `custom` (e.g., file originally had both
        // COMMENT and DESCRIPTION, so DESCRIPTION survived in custom).
        let _ = MANAGED_ALIAS_KEYS;
        if !is_valid_vorbis_key(&key) {
            warnings.push(format!(
                "Skipped custom Vorbis comment key `{key}` containing invalid characters"
            ));
            continue;
        }
        for val in values {
            if !val.is_empty() {
                vc.push(key.clone(), val.clone());
            }
        }
    }

    // Clear existing Vorbis pictures before re-populating (or leaving empty for FLAC native blocks).
    while !vc.pictures().is_empty() {
        let _ = vc.remove_picture(0);
    }
    if include_pictures {
        for (idx, slot) in metadata.pictures.iter().enumerate() {
            if let Some((pic, info, removed_tag)) = picture_to_lofty(slot, strip_c2pa) {
                if let Some(tag) = removed_tag {
                    c2pa_removed.push(format!("picture[{idx}]:{tag}"));
                }
                let _ = vc.insert_picture(pic, Some(info));
            }
        }
    }

    (warnings, c2pa_removed)
}

pub(crate) fn picture_from_lofty(pic: &Picture) -> PictureSlot {
    artwork::picture_slot_from_embedded(
        PictureKind::from_lofty(pic.pic_type()),
        pic.mime_type().map(MimeType::as_str),
        pic.description().unwrap_or_default().to_owned(),
        pic.data().to_vec(),
    )
}

pub(crate) fn picture_to_lofty(
    slot: &PictureSlot,
    strip_c2pa: bool,
) -> Option<(Picture, PictureInformation, Option<&'static str>)> {
    let raw = slot.raw_bytes.as_deref()?;
    let (bytes, removed_tag) = if strip_c2pa {
        match c2pa::strip_image_bytes(raw) {
            Some((clean, kind)) => (clean, Some(kind.location_tag())),
            None => (raw.to_vec(), None),
        }
    } else {
        (raw.to_vec(), None)
    };
    let pic = Picture::unchecked(bytes)
        .pic_type(slot.picture_type.to_lofty())
        .mime_type(MimeType::from_str(&slot.mime_type))
        .description(slot.description.clone())
        .build();
    let mut info = PictureInformation::from_picture(&pic).unwrap_or_default();
    if info.width == 0 && info.height == 0 {
        info.width = slot.width.unwrap_or(0);
        info.height = slot.height.unwrap_or(0);
    }
    Some((pic, info, removed_tag))
}

fn take_single(
    grouped: &mut BTreeMap<String, Vec<String>>,
    primary: &str,
    aliases: &[&str],
) -> Option<String> {
    if let Some(values) = grouped.remove(primary) {
        return values.into_iter().next();
    }
    for alias in aliases {
        if let Some(values) = grouped.remove(*alias) {
            return values.into_iter().next();
        }
    }
    None
}

fn take_joined(
    grouped: &mut BTreeMap<String, Vec<String>>,
    primary: &str,
    sep: &str,
) -> Option<String> {
    grouped.remove(primary).map(|vals| vals.join(sep))
}

fn push_opt(vc: &mut VorbisComments, key: &str, value: Option<&str>) {
    if let Some(val) = value.filter(|s| !s.is_empty()) {
        vc.push(key.to_owned(), val.to_owned());
    }
}
