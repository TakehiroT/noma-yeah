//! RIFF → ID3v2 metadata bridge for MP3 output, delegated to [`crate::metadata`].
//!
//! The normalizer preserves every non-`data` RIFF chunk byte-exact for
//! WAV output. When converting to MP3, metadata extraction and ID3v2
//! serialization delegate to the unified multi-format metadata codecs
//! (`crate::metadata::codec::{wav, mp3}`) so conversion output and direct
//! metadata editing share the exact same field mappings, version policy
//! (ID3v2.4 UTF-8 default / ID3v2.3 UTF-16 option / Preserve), unknown-frame
//! preservation, and C2PA stripping semantics.

#[cfg(test)]
use std::io::Cursor;

#[cfg(test)]
use id3::{Tag, Version};

use crate::audio::riff::Chunk;
#[cfg(test)]
use crate::error::AppError;
use crate::error::AppResult;
use crate::metadata::codec::mp3::encode_id3v2_bytes;
#[cfg(test)]
use crate::metadata::codec::wav::{find_list_info_chunk, parse_list_info_metadata};
use crate::metadata::codec::WriteMetadataOutcome;
#[cfg(test)]
use crate::metadata::model::Id3v2VersionPolicy;
use crate::metadata::model::{MetadataWriteOptions, TrackMetadata};

/// Returns the raw ID3v2 payload bytes of the first valid embedded `id3 ` / `ID3 `
/// RIFF chunk, if present.
pub(crate) fn extract_riff_id3_payload(chunks: &[Chunk]) -> Option<&[u8]> {
    chunks
        .iter()
        .filter(|chunk| chunk.id == *b"id3 " || chunk.id == *b"ID3 ")
        .map(|chunk| chunk.payload.as_slice())
        .find(|payload| payload.len() >= 10 && &payload[..3] == b"ID3")
}

/// Serializes resolved canonical [`TrackMetadata`] to standalone ID3v2 bytes for
/// prepending to freshly encoded MP3 frames, delegating to [`crate::metadata::codec::mp3`].
///
/// Unknown frames (e.g. `PRIV`, `UFID`, `POPM`, non-C2PA `GEOB`, `TIPL`) from
/// `existing_id3_bytes` are carried forward when provided.
pub(crate) fn encode_id3v2_for_mp3(
    existing_id3_bytes: Option<&[u8]>,
    metadata: &TrackMetadata,
    options: &MetadataWriteOptions,
) -> AppResult<(Vec<u8>, WriteMetadataOutcome)> {
    encode_id3v2_bytes(existing_id3_bytes, metadata, options)
}

/// Build an ID3v2.4 [`Tag`] from RIFF chunks (legacy compatibility bridge for tests).
///
/// Delegates `LIST/INFO` parsing and ID3v2.4 serialization to [`crate::metadata`]
/// while preserving priority 1 (`id3 ` / `ID3 ` chunk) over priority 2 (`LIST/INFO`).
#[cfg(test)]
pub(crate) fn riff_metadata_to_id3_tag(chunks: &[Chunk]) -> Tag {
    if let Some(tag) = chunks.iter().find_map(extract_id3_chunk) {
        return tag;
    }
    extract_list_info(chunks).unwrap_or_default()
}

/// Serialize a [`Tag`] to an ID3v2.4 byte stream suitable for
/// prepending to raw MP3 frame bytes.
#[cfg(test)]
pub(crate) fn encode_tag_to_bytes(tag: &Tag) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    tag.write_to(&mut out, Version::Id3v24)
        .map_err(|e| AppError::Mp3Encode(format!("id3 tag serialize: {e}")))?;
    Ok(out)
}

#[cfg(test)]
fn extract_id3_chunk(chunk: &Chunk) -> Option<Tag> {
    if chunk.id != *b"id3 " && chunk.id != *b"ID3 " {
        return None;
    }
    if chunk.payload.len() < 10 || &chunk.payload[..3] != b"ID3" {
        return None;
    }
    Tag::read_from2(Cursor::new(&chunk.payload)).ok()
}

#[cfg(test)]
fn extract_list_info(chunks: &[Chunk]) -> Option<Tag> {
    let list_chunk = find_list_info_chunk(chunks)?;
    let metadata = parse_list_info_metadata(&list_chunk.payload);
    if metadata.is_empty() {
        return None;
    }
    let options = MetadataWriteOptions {
        id3v2_version: Id3v2VersionPolicy::V24Utf8,
        strip_c2pa: false,
        ..MetadataWriteOptions::default()
    };
    let (bytes, _) = encode_id3v2_bytes(None, &metadata, &options).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Tag::read_from2(Cursor::new(bytes)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use id3::TagLike;

    fn chunk(id: &[u8; 4], payload: Vec<u8>) -> Chunk {
        Chunk { id: *id, payload }
    }

    fn info_subchunk(id: &[u8; 4], text: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut data = text.as_bytes().to_vec();
        data.push(0); // NUL terminate
        bytes.extend_from_slice(id);
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        if data.len() % 2 == 1 {
            bytes.push(0);
        }
        bytes
    }

    fn list_info_chunk(entries: &[(&[u8; 4], &str)]) -> Chunk {
        let mut payload = b"INFO".to_vec();
        for (id, text) in entries {
            payload.extend(info_subchunk(id, text));
        }
        chunk(b"LIST", payload)
    }

    #[test]
    fn empty_chunks_produce_empty_tag() {
        let tag = riff_metadata_to_id3_tag(&[]);
        assert_eq!(tag.frames().count(), 0);
    }

    #[test]
    fn list_info_with_single_field_maps_to_tit2() {
        let c = list_info_chunk(&[(b"INAM", "Test Title")]);
        let tag = riff_metadata_to_id3_tag(&[c]);
        assert_eq!(tag.title(), Some("Test Title"));
    }

    #[test]
    fn list_info_full_set_maps_all_seven_core_fields() {
        let c = list_info_chunk(&[
            (b"INAM", "My Song"),
            (b"IART", "My Artist"),
            (b"IALB", "My Album"),
            (b"ICRD", "2026"),
            (b"IGNR", "Electronic"),
            (b"ICMT", "My Comment"),
            (b"ITRK", "3"),
        ]);
        let tag = riff_metadata_to_id3_tag(&[c]);

        assert_eq!(tag.title(), Some("My Song"));
        assert_eq!(tag.artist(), Some("My Artist"));
        assert_eq!(tag.album(), Some("My Album"));
        assert_eq!(tag.genre(), Some("Electronic"));

        // TDRC (year / recording time)
        let tdrc = tag
            .get("TDRC")
            .and_then(|f| f.content().text())
            .unwrap_or_default();
        assert_eq!(tdrc, "2026");

        // COMM (comment) — emitted as a COMM frame with language
        let comm_count = tag.frames().filter(|f| f.id() == "COMM").count();
        assert!(comm_count >= 1, "COMM frame expected for ICMT");

        // TRCK
        let trck = tag
            .get("TRCK")
            .and_then(|f| f.content().text())
            .unwrap_or_default();
        assert_eq!(trck, "3");
    }

    #[test]
    fn id3_chunk_takes_priority_over_list_info() {
        // Build a valid minimal ID3v2.4 tag with just a TIT2.
        let embedded_tag = {
            let mut t = Tag::new();
            t.set_title("Embedded");
            let mut buf = Vec::new();
            t.write_to(&mut buf, Version::Id3v24).expect("serialize");
            buf
        };
        let id3_chunk = chunk(b"id3 ", embedded_tag);
        let list_chunk = list_info_chunk(&[(b"INAM", "From LIST")]);

        // Order: LIST first, id3 second. Both present, id3 wins.
        let tag = riff_metadata_to_id3_tag(&[list_chunk, id3_chunk]);
        assert_eq!(tag.title(), Some("Embedded"));
    }

    #[test]
    fn id3_chunk_uppercase_variant_is_recognized() {
        let embedded_tag = {
            let mut t = Tag::new();
            t.set_artist("Uppercase Parser");
            let mut buf = Vec::new();
            t.write_to(&mut buf, Version::Id3v24).expect("serialize");
            buf
        };
        let uppercase = chunk(b"ID3 ", embedded_tag);
        let tag = riff_metadata_to_id3_tag(&[uppercase]);
        assert_eq!(tag.artist(), Some("Uppercase Parser"));
    }

    #[test]
    fn malformed_id3_chunk_falls_through_to_list_info() {
        // An empty payload also verifies that the length guard short-circuits
        // before the three-byte magic check.
        let bogus = chunk(b"id3 ", Vec::new());
        let list_chunk = list_info_chunk(&[(b"INAM", "Fallback")]);
        let tag = riff_metadata_to_id3_tag(&[bogus, list_chunk]);
        assert_eq!(tag.title(), Some("Fallback"));
    }

    #[test]
    fn empty_id3_header_still_takes_priority_over_list_info() {
        let mut empty_id3 = Vec::new();
        Tag::new()
            .write_to(&mut empty_id3, Version::Id3v24)
            .expect("serialize empty tag");
        assert_eq!(empty_id3.len(), 10, "empty ID3v2.4 tag is header-only");

        let embedded = chunk(b"id3 ", empty_id3);
        let list_chunk = list_info_chunk(&[(b"INAM", "Must not be selected")]);
        let tag = riff_metadata_to_id3_tag(&[embedded, list_chunk]);
        assert_eq!(tag.frames().count(), 0);
    }

    #[test]
    fn list_info_ignores_unknown_subchunks() {
        let c = list_info_chunk(&[(b"XXXX", "unknown field"), (b"INAM", "Known title")]);
        let tag = riff_metadata_to_id3_tag(&[c]);
        assert_eq!(tag.title(), Some("Known title"));
        // Exactly one frame survived.
        assert_eq!(tag.frames().count(), 1);
    }

    #[test]
    fn list_info_empty_values_are_skipped() {
        let c = list_info_chunk(&[(b"INAM", ""), (b"IART", "Only Artist")]);
        let tag = riff_metadata_to_id3_tag(&[c]);
        assert_eq!(tag.title(), None);
        assert_eq!(tag.artist(), Some("Only Artist"));
    }

    #[test]
    fn list_chunk_without_info_type_is_rejected() {
        let c = chunk(b"LIST", b"adtl".to_vec()); // LIST of type "adtl" (cue labels)
        let tag = riff_metadata_to_id3_tag(&[c]);
        assert_eq!(tag.frames().count(), 0);
    }

    #[test]
    fn list_chunk_with_empty_payload_is_rejected_without_panicking() {
        let tag = riff_metadata_to_id3_tag(&[chunk(b"LIST", Vec::new())]);
        assert_eq!(tag.frames().count(), 0);
    }

    #[test]
    fn list_info_with_truncated_declared_payload_is_rejected() {
        let mut payload = b"INFOINAM".to_vec();
        payload.extend_from_slice(&100_u32.to_le_bytes());
        let tag = riff_metadata_to_id3_tag(&[chunk(b"LIST", payload)]);
        assert_eq!(tag.frames().count(), 0);
    }

    #[test]
    fn encode_tag_to_bytes_produces_id3v2_header() {
        let mut tag = Tag::new();
        tag.set_title("Header Check");
        let bytes = encode_tag_to_bytes(&tag).expect("encode");
        assert!(bytes.len() >= 10, "ID3v2 header is 10 bytes minimum");
        assert_eq!(&bytes[..3], b"ID3", "magic bytes");
        assert_eq!(bytes[3], 4, "major version = 2.4");
    }

    #[test]
    fn encode_empty_tag_still_produces_valid_header() {
        let tag = Tag::new();
        let bytes = encode_tag_to_bytes(&tag).expect("encode");
        assert!(bytes.len() >= 10);
        assert_eq!(&bytes[..3], b"ID3");
    }
}
