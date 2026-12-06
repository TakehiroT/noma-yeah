//! Removes C2PA manifest stores from the chunks we write out.
//!
//! Detection follows the embedding rules of the C2PA 2.2 specification
//! (Appendix A.3) and is always structural, never a byte search:
//!
//! - RIFF (A.3.6): a top-level chunk with the identifier `C2PA`.
//! - PNG (A.3.2): a chunk of type `caBX`.
//! - JPEG (A.3.1, 11.1.4.2): APP11 JUMBF segments (ISO 19566-5) whose
//!   superbox description carries the Manifest Store type UUID. A store
//!   larger than one segment continues in segments with the same box
//!   instance number (`En`).
//! - WebP (A.3.5): a top-level RIFF/WEBP chunk with the identifier `C2PA`.
//! - ID3 (A.3.4, 11.4): a GEOB frame whose MIME type is the C2PA media type.
//!
//! Only the matching chunk, segment or frame is dropped. Everything else,
//! including the pixel data of cover art, is copied byte for byte.

use crate::audio::riff::Chunk;

const RIFF_MAGIC: &[u8; 4] = b"RIFF";
const WEBP_MAGIC: &[u8; 4] = b"WEBP";
const RIFF_C2PA_ID: &[u8; 4] = b"C2PA";
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PNG_C2PA_TYPE: &[u8; 4] = b"caBX";
const JPEG_APP11: u8 = 0xEB;
/// JUMBF type UUID of the C2PA Manifest Store, 63327061-0011-0010-8000-00AA00389B71.
const C2PA_STORE_UUID: [u8; 16] = [
    0x63, 0x32, 0x70, 0x61, 0x00, 0x11, 0x00, 0x10, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
/// `application/c2pa`, plus the deprecated name used by earlier spec versions.
const C2PA_MEDIA_TYPES: [&[u8]; 2] = [b"application/c2pa", b"application/x-c2pa-manifest-store"];

/// Structural C2PA embedding kind detected in an image buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageC2paKind {
    PngCabx,
    JpegApp11,
    WebpC2pa,
}

impl ImageC2paKind {
    #[must_use]
    pub(crate) const fn location_tag(self) -> &'static str {
        match self {
            Self::PngCabx => "png_cabx",
            Self::JpegApp11 => "jpeg_app11",
            Self::WebpC2pa => "webp_c2pa",
        }
    }
}

/// Structural C2PA inspection result for a raw ID3v2 tag.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Id3C2paInspection {
    pub has_geob: bool,
    pub apic_c2pa: Vec<(usize, ImageC2paKind)>,
}

/// Structural C2PA inspection result for a RIFF/WAVE chunk list.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RiffC2paInspection {
    pub riff_chunk: bool,
    pub id3: Id3C2paInspection,
}

/// Returns `true` when `mime` is a C2PA manifest store MIME type.
#[must_use]
pub(crate) fn is_c2pa_media_type(mime: &str) -> bool {
    let raw = mime.as_bytes();
    C2PA_MEDIA_TYPES
        .iter()
        .any(|media_type| raw.eq_ignore_ascii_case(media_type))
}

/// What [`strip_chunks`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stripped {
    /// A top-level `C2PA` RIFF chunk.
    pub riff_chunk: bool,
    /// C2PA inside the embedded `id3 ` tag (cover art or a GEOB frame).
    pub id3: bool,
}

impl Stripped {
    pub fn any(self) -> bool {
        self.riff_chunk || self.id3
    }
}

/// Drops `C2PA` chunks and cleans the embedded ID3 tag in place. Chunks
/// that carry no C2PA are left untouched.
pub(crate) fn strip_chunks(chunks: &mut Vec<Chunk>) -> Stripped {
    let before = chunks.len();
    chunks.retain(|chunk| &chunk.id != RIFF_C2PA_ID);
    let mut id3 = false;
    for chunk in chunks
        .iter_mut()
        .filter(|chunk| &chunk.id == b"id3 " || &chunk.id == b"ID3 ")
    {
        if let Some(clean) = strip_id3(&chunk.payload) {
            chunk.payload = clean;
            id3 = true;
        }
    }
    Stripped {
        riff_chunk: chunks.len() != before,
        id3,
    }
}

/// Rewrites an ID3v2.3/2.4 tag without C2PA: only the picture bytes of an
/// affected APIC frame change and C2PA GEOB frames are dropped. Other
/// frames, padding and trailing bytes are copied verbatim. Returns `None`
/// when nothing was removed or the tag cannot be walked safely.
// shortcut: ID3v2.2, tag-level unsynchronisation, extended headers and frames with
// format flags (compression, encryption, unsynchronisation) are left untouched;
// support them if such tags show up in real files.
pub(crate) fn strip_id3(tag: &[u8]) -> Option<Vec<u8>> {
    // Fast structural check before allocating a copy of potentially multi-MB
    // ID3v2 tags carrying embedded cover artwork.
    let inspection = inspect_id3_c2pa(tag);
    if !inspection.has_geob && inspection.apic_c2pa.is_empty() {
        return None;
    }
    if tag.len() < 10 || &tag[..3] != b"ID3" {
        return None;
    }
    let v4 = match tag[3] {
        3 => false,
        4 => true,
        _ => return None,
    };
    let flags = tag[5];
    if flags & 0xC0 != 0 {
        return None;
    }
    let end = 10 + read_synchsafe(&tag[6..10])?;
    let frames = tag.get(10..end)?;

    let mut out = Vec::with_capacity(frames.len());
    let mut changed = false;
    let mut pos = 0;
    // A zero byte where a frame ID should start marks the padding.
    while pos + 10 <= frames.len() && frames[pos] != 0 {
        let header = &frames[pos..pos + 10];
        let size = if v4 {
            read_synchsafe(&header[4..8])?
        } else {
            u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize
        };
        let start = pos;
        let body = frames.get(pos + 10..(pos + 10).checked_add(size)?)?;
        pos += 10 + size;
        let plain = header[9] == 0;
        if plain && &header[..4] == b"GEOB" && is_c2pa_geob(body) {
            changed = true;
            continue;
        }
        if plain && &header[..4] == b"APIC" {
            if let Some(body) = strip_apic(body) {
                out.extend_from_slice(&header[..4]);
                if v4 {
                    out.extend_from_slice(&write_synchsafe(body.len())?);
                } else {
                    out.extend_from_slice(&u32::try_from(body.len()).ok()?.to_be_bytes());
                }
                out.extend_from_slice(&header[8..10]);
                out.extend_from_slice(&body);
                changed = true;
                continue;
            }
        }
        out.extend_from_slice(&frames[start..pos]);
    }
    if !changed {
        return None;
    }
    out.extend_from_slice(&frames[pos..]);

    let size = write_synchsafe(out.len())?;
    let mut rewritten = Vec::with_capacity(tag.len());
    rewritten.extend_from_slice(&tag[..6]);
    rewritten.extend_from_slice(&size);
    rewritten.extend_from_slice(&out);
    let mut rest = &tag[end..];
    if flags & 0x10 != 0 {
        // The v2.4 footer repeats the header with a "3DI" magic.
        rest = rest.get(10..)?;
        rewritten.extend_from_slice(b"3DI");
        rewritten.extend_from_slice(&tag[3..6]);
        rewritten.extend_from_slice(&size);
    }
    rewritten.extend_from_slice(rest);
    Some(rewritten)
}

/// APIC: text encoding, MIME type (Latin-1, NUL), picture type, description
/// (NUL-terminated in its encoding), then the picture bytes.
fn strip_apic(body: &[u8]) -> Option<Vec<u8>> {
    let encoding = *body.first()?;
    let description = 1 + body.get(1..)?.iter().position(|&b| b == 0)? + 2;
    let text = body.get(description..)?;
    let terminated = match encoding {
        0 | 3 => text.iter().position(|&b| b == 0)? + 1,
        1 | 2 => {
            text.as_chunks::<2>()
                .0
                .iter()
                .position(|&pair| pair == [0, 0])?
                * 2
                + 2
        }
        _ => return None,
    };
    let start = description + terminated;
    let (picture, _) = strip_image_bytes(&body[start..])?;
    Some([&body[..start], &picture[..]].concat())
}

/// Returns the picture payload slice inside an APIC frame body, if valid.
fn apic_picture_bytes(body: &[u8]) -> Option<&[u8]> {
    let encoding = *body.first()?;
    let description = 1 + body.get(1..)?.iter().position(|&b| b == 0)? + 2;
    let text = body.get(description..)?;
    let terminated = match encoding {
        0 | 3 => text.iter().position(|&b| b == 0)? + 1,
        1 | 2 => {
            text.as_chunks::<2>()
                .0
                .iter()
                .position(|&pair| pair == [0, 0])?
                * 2
                + 2
        }
        _ => return None,
    };
    body.get(description + terminated..)
}

/// GEOB: text encoding, then the MIME type (Latin-1, NUL-terminated).
fn is_c2pa_geob(body: &[u8]) -> bool {
    let Some(mime) = body
        .get(1..)
        .and_then(|rest| rest.split(|&b| b == 0).next())
    else {
        return false;
    };
    C2PA_MEDIA_TYPES
        .iter()
        .any(|media_type| mime.eq_ignore_ascii_case(media_type))
}

/// Drops `caBX` chunks. Bytes after `IEND` are kept as they are.
pub(crate) fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    if !inspect_png_c2pa(data) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..8]);
    let mut removed = false;
    let mut pos = 8;
    while pos < data.len() {
        let length = u32::from_be_bytes(data.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let end = pos.checked_add(12)?.checked_add(length)?;
        let chunk = data.get(pos..end)?;
        let chunk_type = &chunk[4..8];
        if chunk_type == PNG_C2PA_TYPE {
            removed = true;
        } else {
            out.extend_from_slice(chunk);
        }
        pos = end;
        if chunk_type == b"IEND" {
            out.extend_from_slice(&data[pos..]);
            break;
        }
    }
    removed.then_some(out)
}

/// Drops the APP11 segments that hold a C2PA Manifest Store. Marker
/// segments are walked up to the first SOS; the entropy-coded data from
/// there on is copied without being inspected.
pub(crate) fn strip_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    if !inspect_jpeg_c2pa(data) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..2]);
    let mut store_instance = None;
    let mut removed = false;
    let mut pos = 2;
    loop {
        let header = data.get(pos..pos + 4)?;
        if header[0] != 0xFF {
            return None;
        }
        // SOS (start of scan) or EOI: no more marker segments to inspect.
        if header[1] == 0xDA || header[1] == 0xD9 {
            out.extend_from_slice(&data[pos..]);
            break;
        }
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if length < 2 {
            return None;
        }
        let end = pos + 2 + length;
        let segment = data.get(pos..end)?;
        if header[1] == JPEG_APP11 && is_c2pa_app11(&segment[4..], &mut store_instance) {
            removed = true;
        } else {
            out.extend_from_slice(segment);
        }
        pos = end;
    }
    removed.then_some(out)
}

/// APP11 payload per ISO 19566-5: CI "JP", box instance number En (2),
/// packet sequence number Z (4), then the box header LBox (4) + TBox (4),
/// repeated in every segment of the box. The first segment also holds the
/// superbox description box `jumd` whose first field is the type UUID.
fn is_c2pa_app11(payload: &[u8], store_instance: &mut Option<[u8; 2]>) -> bool {
    if payload.len() < 16 || &payload[..2] != b"JP" || &payload[12..16] != b"jumb" {
        return false;
    }
    let instance = [payload[2], payload[3]];
    if *store_instance == Some(instance) {
        return true;
    }
    let lbox = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
    // LBox == 1 means an 8-byte XLBox follows TBox.
    let description = if lbox == 1 { 24 } else { 16 };
    let is_store = payload
        .get(description..description + 24)
        .is_some_and(|jumd| &jumd[4..8] == b"jumd" && jumd[8..24] == C2PA_STORE_UUID);
    if is_store {
        *store_instance = Some(instance);
    }
    is_store
}

/// Drops top-level `C2PA` chunks from a WebP (RIFF/WEBP) image per
/// C2PA 2.2 Appendix A.3.5. All other chunks and any trailing bytes
/// after the RIFF envelope are copied byte for byte.
pub(crate) fn strip_webp(data: &[u8]) -> Option<Vec<u8>> {
    if !inspect_webp_c2pa(data) {
        return None;
    }
    if data.len() < 12 || &data[0..4] != RIFF_MAGIC || &data[8..12] != WEBP_MAGIC {
        return None;
    }
    let riff_size = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    if riff_size < 4 {
        return None;
    }
    let riff_end = 8_usize.checked_add(riff_size)?;
    if riff_end > data.len() {
        return None;
    }

    let mut body = Vec::with_capacity(riff_size - 4);
    let mut removed = false;
    let mut pos = 12;
    while pos < riff_end {
        let header = data.get(pos..pos.checked_add(8)?)?;
        let chunk_id = &header[0..4];
        let chunk_size = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
        let payload_end = pos.checked_add(8)?.checked_add(chunk_size)?;
        let pad = chunk_size % 2;
        let chunk_end = if payload_end == riff_end && pad == 1 {
            payload_end
        } else {
            let padded = payload_end.checked_add(pad)?;
            if padded > riff_end {
                return None;
            }
            padded
        };
        if chunk_id == RIFF_C2PA_ID {
            removed = true;
        } else {
            body.extend_from_slice(&data[pos..chunk_end]);
        }
        pos = chunk_end;
    }
    if !removed {
        return None;
    }

    let new_riff_size = u32::try_from(4_usize.checked_add(body.len())?).ok()?;
    let mut out = Vec::with_capacity(12 + body.len() + (data.len() - riff_end));
    out.extend_from_slice(RIFF_MAGIC);
    out.extend_from_slice(&new_riff_size.to_le_bytes());
    out.extend_from_slice(WEBP_MAGIC);
    out.extend_from_slice(&body);
    out.extend_from_slice(&data[riff_end..]);
    Some(out)
}

/// Removes C2PA from PNG (`caBX`), JPEG (APP11 JUMBF), or WebP (`C2PA`)
/// image bytes, returning the cleaned bytes and which container matched.
/// Returns `None` when no C2PA store is present or the image is malformed.
pub(crate) fn strip_image_bytes(data: &[u8]) -> Option<(Vec<u8>, ImageC2paKind)> {
    if data.starts_with(PNG_SIGNATURE) {
        strip_png(data).map(|clean| (clean, ImageC2paKind::PngCabx))
    } else if data.starts_with(&[0xFF, 0xD8]) {
        strip_jpeg(data).map(|clean| (clean, ImageC2paKind::JpegApp11))
    } else if data.len() >= 12 && &data[0..4] == RIFF_MAGIC && &data[8..12] == WEBP_MAGIC {
        strip_webp(data).map(|clean| (clean, ImageC2paKind::WebpC2pa))
    } else {
        None
    }
}

/// Structurally inspects image bytes (PNG, JPEG, or WebP) for a C2PA
/// manifest store without allocating a rewritten copy.
#[must_use]
pub(crate) fn inspect_image_c2pa(data: &[u8]) -> Option<ImageC2paKind> {
    if data.starts_with(PNG_SIGNATURE) {
        inspect_png_c2pa(data).then_some(ImageC2paKind::PngCabx)
    } else if data.starts_with(&[0xFF, 0xD8]) {
        inspect_jpeg_c2pa(data).then_some(ImageC2paKind::JpegApp11)
    } else if data.len() >= 12 && &data[0..4] == RIFF_MAGIC && &data[8..12] == WEBP_MAGIC {
        inspect_webp_c2pa(data).then_some(ImageC2paKind::WebpC2pa)
    } else {
        None
    }
}

fn inspect_png_c2pa(data: &[u8]) -> bool {
    if !data.starts_with(PNG_SIGNATURE) {
        return false;
    }
    let mut found = false;
    let mut pos = 8;
    while pos < data.len() {
        let Some(len_bytes) = data.get(pos..pos + 4) else {
            return false;
        };
        let length =
            u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        let Some(end) = pos.checked_add(12).and_then(|p| p.checked_add(length)) else {
            return false;
        };
        let Some(chunk) = data.get(pos..end) else {
            return false;
        };
        let chunk_type = &chunk[4..8];
        if chunk_type == PNG_C2PA_TYPE {
            found = true;
        }
        pos = end;
        if chunk_type == b"IEND" {
            break;
        }
    }
    found
}

fn inspect_jpeg_c2pa(data: &[u8]) -> bool {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut store_instance = None;
    let mut found = false;
    let mut pos = 2;
    loop {
        let Some(header) = data.get(pos..pos + 4) else {
            return false;
        };
        if header[0] != 0xFF {
            return false;
        }
        if header[1] == 0xDA || header[1] == 0xD9 {
            break;
        }
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if length < 2 {
            return false;
        }
        let end = pos + 2 + length;
        let Some(segment) = data.get(pos..end) else {
            return false;
        };
        if header[1] == JPEG_APP11 && is_c2pa_app11(&segment[4..], &mut store_instance) {
            found = true;
        }
        pos = end;
    }
    found
}

fn inspect_webp_c2pa(data: &[u8]) -> bool {
    if data.len() < 12 || &data[0..4] != RIFF_MAGIC || &data[8..12] != WEBP_MAGIC {
        return false;
    }
    let riff_size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if riff_size < 4 {
        return false;
    }
    let Some(riff_end) = 8_usize.checked_add(riff_size) else {
        return false;
    };
    if riff_end > data.len() {
        return false;
    }
    let mut found = false;
    let mut pos = 12;
    while pos < riff_end {
        let Some(header) = pos.checked_add(8).and_then(|end| data.get(pos..end)) else {
            return false;
        };
        let chunk_id = &header[0..4];
        let chunk_size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let Some(payload_end) = pos.checked_add(8).and_then(|p| p.checked_add(chunk_size)) else {
            return false;
        };
        let pad = chunk_size % 2;
        let chunk_end = if payload_end == riff_end && pad == 1 {
            payload_end
        } else {
            let Some(padded) = payload_end.checked_add(pad) else {
                return false;
            };
            if padded > riff_end {
                return false;
            }
            padded
        };
        if chunk_id == RIFF_C2PA_ID {
            found = true;
        }
        pos = chunk_end;
    }
    found
}

/// Structurally inspects a raw ID3v2.3/2.4 tag for C2PA GEOB frames and
/// C2PA inside embedded APIC picture payloads.
#[must_use]
pub(crate) fn inspect_id3_c2pa(tag: &[u8]) -> Id3C2paInspection {
    let mut result = Id3C2paInspection::default();
    if tag.len() < 10 || &tag[..3] != b"ID3" {
        return result;
    }
    let v4 = match tag[3] {
        3 => false,
        4 => true,
        _ => return result,
    };
    let flags = tag[5];
    if flags & 0xC0 != 0 {
        return result;
    }
    let Some(tag_size) = read_synchsafe(&tag[6..10]) else {
        return result;
    };
    let Some(frames) = tag.get(10..10 + tag_size) else {
        return result;
    };

    let mut pos = 0;
    let mut apic_index = 0_usize;
    while pos + 10 <= frames.len() && frames[pos] != 0 {
        let header = &frames[pos..pos + 10];
        let Some(size) = (if v4 {
            read_synchsafe(&header[4..8])
        } else {
            Some(u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize)
        }) else {
            break;
        };
        let Some(body_end) = (pos + 10).checked_add(size) else {
            break;
        };
        let Some(body) = frames.get(pos + 10..body_end) else {
            break;
        };
        pos = body_end;
        let plain = header[9] == 0;
        if plain && &header[..4] == b"GEOB" && is_c2pa_geob(body) {
            result.has_geob = true;
        } else if plain && &header[..4] == b"APIC" {
            if let Some(pic) = apic_picture_bytes(body) {
                if let Some(kind) = inspect_image_c2pa(pic) {
                    result.apic_c2pa.push((apic_index, kind));
                }
            }
            apic_index += 1;
        }
    }
    result
}

/// Structurally inspects a RIFF/WAVE chunk list for top-level `C2PA`
/// chunks and C2PA inside embedded `id3 ` / `ID3 ` chunks.
#[must_use]
pub(crate) fn inspect_c2pa(chunks: &[Chunk]) -> RiffC2paInspection {
    let riff_chunk = chunks.iter().any(|c| &c.id == RIFF_C2PA_ID);
    let mut id3 = Id3C2paInspection::default();
    for chunk in chunks
        .iter()
        .filter(|chunk| &chunk.id == b"id3 " || &chunk.id == b"ID3 ")
    {
        let found = inspect_id3_c2pa(&chunk.payload);
        id3.has_geob |= found.has_geob;
        id3.apic_c2pa.extend(found.apic_c2pa);
    }
    RiffC2paInspection { riff_chunk, id3 }
}

fn read_synchsafe(bytes: &[u8]) -> Option<usize> {
    bytes.iter().try_fold(0_usize, |acc, &b| {
        (b & 0x80 == 0).then_some((acc << 7) | usize::from(b))
    })
}

fn write_synchsafe(value: usize) -> Option<[u8; 4]> {
    (value < 1 << 28).then(|| [21, 14, 7, 0].map(|shift| ((value >> shift) & 0x7F) as u8))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use id3::frame::{EncapsulatedObject, Picture, PictureType};
    use id3::{Content, Encoder, Frame, Tag, TagLike, Version};
    use proptest::prelude::*;

    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // CRC is not checked here
        out
    }

    /// A PNG whose IDAT happens to contain the bytes "caBX" and a JUMBF
    /// header, which must survive as pixel data.
    pub(crate) fn clean_png() -> Vec<u8> {
        [
            PNG_SIGNATURE.to_vec(),
            png_chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
            png_chunk(b"IDAT", b"x\x9ccaBXjumbc2pa\x00\x11"),
            png_chunk(b"IEND", b""),
        ]
        .concat()
    }

    /// [`clean_png`] with a `caBX` chunk before IDAT, as AI image tools write it.
    pub(crate) fn png_with_c2pa() -> Vec<u8> {
        let clean = clean_png();
        let ihdr_end = 8 + 12 + 13;
        [
            &clean[..ihdr_end],
            &png_chunk(b"caBX", &jumbf_store())[..],
            &clean[ihdr_end..],
        ]
        .concat()
    }

    /// Size of the `jumb` header plus the `jumd` box in [`jumbf_box`].
    const JUMBF_DESCRIPTION_END: usize = 8 + 30;

    /// Minimal JUMBF superbox: `jumb` with a `jumd` carrying the given UUID,
    /// followed by one child box.
    fn jumbf_box(uuid: [u8; 16]) -> Vec<u8> {
        let mut body = 30_u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"jumd");
        body.extend_from_slice(&uuid);
        body.extend_from_slice(&[0x03]); // toggles: requestable + label
        body.extend_from_slice(b"c2pa\0");
        body.extend_from_slice(&12_u32.to_be_bytes());
        body.extend_from_slice(b"json{}{}");
        let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(b"jumb");
        out.extend_from_slice(&body);
        out
    }

    pub(crate) fn jumbf_store() -> Vec<u8> {
        jumbf_box(C2PA_STORE_UUID)
    }

    fn jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, marker];
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// APP11 JPEG XT segment; continuation segments repeat LBox + TBox.
    fn app11(instance: u16, sequence: u32, box_header: &[u8], rest: &[u8]) -> Vec<u8> {
        let mut payload = b"JP".to_vec();
        payload.extend_from_slice(&instance.to_be_bytes());
        payload.extend_from_slice(&sequence.to_be_bytes());
        payload.extend_from_slice(box_header);
        payload.extend_from_slice(rest);
        jpeg_segment(JPEG_APP11, &payload)
    }

    fn jpeg(segments: &[Vec<u8>], scan: &[u8]) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        for segment in segments {
            out.extend_from_slice(segment);
        }
        out.extend_from_slice(&jpeg_segment(0xDA, &[1, 1, 0, 0, 0x3F, 0]));
        out.extend_from_slice(scan);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn png_drops_only_the_cabx_chunk() {
        assert_eq!(strip_png(&png_with_c2pa()), Some(clean_png()));
    }

    #[test]
    fn png_leaves_cabx_bytes_inside_pixel_data_alone() {
        assert_eq!(strip_png(&clean_png()), None);
    }

    #[test]
    fn png_keeps_bytes_after_iend() {
        let mut input = png_with_c2pa();
        input.extend_from_slice(b"trailer");
        let mut expected = clean_png();
        expected.extend_from_slice(b"trailer");
        assert_eq!(strip_png(&input), Some(expected));
    }

    #[test]
    fn jpeg_drops_every_segment_of_the_store_and_keeps_other_app11() {
        let store = jumbf_store();
        let (head, tail) = store.split_at(JUMBF_DESCRIPTION_END);
        let app0 = jpeg_segment(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        let other_jumbf = jumbf_box([0x11; 16]);
        let other = app11(1, 1, &other_jumbf[..8], &other_jumbf[8..]);
        // The scan data contains a byte-for-byte copy of a C2PA APP11 segment.
        let scan = [
            &[0x12, 0x34][..],
            &app11(9, 1, &store[..8], &store[8..])[..],
        ]
        .concat();
        let input = jpeg(
            &[
                app0.clone(),
                app11(0x0211, 1, &head[..8], &head[8..]),
                app11(0x0211, 2, &store[..8], tail),
                other.clone(),
            ],
            &scan,
        );
        assert_eq!(strip_jpeg(&input), Some(jpeg(&[app0, other], &scan)));
    }

    #[test]
    fn jpeg_without_a_store_is_unchanged() {
        let other_jumbf = jumbf_box([0x11; 16]);
        let input = jpeg(
            &[app11(1, 1, &other_jumbf[..8], &other_jumbf[8..])],
            b"jumb",
        );
        assert_eq!(strip_jpeg(&input), None);
    }

    #[test]
    fn jpeg_store_with_extended_box_length_is_detected() {
        let store = jumbf_store();
        let mut header = 1_u32.to_be_bytes().to_vec();
        header.extend_from_slice(b"jumb");
        header.extend_from_slice(&((store.len() + 8) as u64).to_be_bytes());
        let input = jpeg(&[app11(7, 1, &header, &store[8..])], &[0x55]);
        assert_eq!(strip_jpeg(&input), Some(jpeg(&[], &[0x55])));
    }

    fn picture(data: Vec<u8>, picture_type: PictureType, description: &str) -> Picture {
        Picture {
            mime_type: "image/png".into(),
            picture_type,
            description: description.into(),
            data,
        }
    }

    fn geob(mime_type: &str, description: &str) -> Frame {
        Frame::with_content(
            "GEOB",
            Content::EncapsulatedObject(EncapsulatedObject {
                mime_type: mime_type.into(),
                filename: "manifest.c2pa".into(),
                description: description.into(),
                data: jumbf_store(),
            }),
        )
    }

    /// An ID3 tag carrying C2PA in the cover art and in a GEOB frame.
    pub(crate) fn id3_tag_with_c2pa(version: Version) -> Vec<u8> {
        let mut tag = Tag::new();
        tag.set_title("Fleur");
        tag.add_frame(picture(png_with_c2pa(), PictureType::CoverFront, ""));
        tag.add_frame(geob("application/c2pa", "c2pa"));
        tag.add_frame(geob("application/octet-stream", "keep"));
        let mut out = Vec::new();
        Encoder::new()
            .version(version)
            .padding(32)
            .encode(&tag, &mut out)
            .expect("encode tag");
        out
    }

    #[test]
    fn id3_cover_and_geob_are_cleaned_and_other_frames_kept_verbatim() {
        for version in [Version::Id3v23, Version::Id3v24] {
            let input = id3_tag_with_c2pa(version);
            let output = strip_id3(&input).expect("C2PA removed");

            let tag = Tag::read_from2(std::io::Cursor::new(&output)).expect("parse output");
            assert_eq!(tag.version(), version);
            assert_eq!(tag.title(), Some("Fleur"));
            let pictures: Vec<_> = tag.pictures().collect();
            assert_eq!(pictures.len(), 1);
            assert_eq!(pictures[0].data, clean_png());
            let objects: Vec<_> = tag.encapsulated_objects().collect();
            assert_eq!(objects.len(), 1);
            assert_eq!(objects[0].description, "keep");

            // TIT2 is byte-identical and the padding survives.
            assert_eq!(&input[10..14], b"TIT2");
            let tit2 = &input[10..20 + usize::from(input[17])];
            assert!(output.windows(tit2.len()).any(|w| w == tit2));
            assert_eq!(&output[output.len() - 32..], &[0_u8; 32]);
            assert_eq!(strip_id3(&output), None, "nothing left to strip");
        }
    }

    #[test]
    fn id3_without_c2pa_is_unchanged() {
        let mut tag = Tag::new();
        tag.set_title("plain");
        tag.add_frame(picture(clean_png(), PictureType::CoverFront, "cover"));
        tag.add_frame(geob("application/octet-stream", "keep"));
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, Version::Id3v24).expect("encode");
        assert_eq!(strip_id3(&bytes), None);
    }

    #[test]
    fn id3_with_tag_level_unsynchronisation_is_left_alone() {
        let mut input = id3_tag_with_c2pa(Version::Id3v23);
        input[5] |= 0x80;
        assert_eq!(strip_id3(&input), None);
    }

    #[test]
    fn id3_utf16_description_is_skipped_to_reach_the_picture() {
        let mut body = vec![1]; // UTF-16 with BOM
        body.extend_from_slice(b"image/png\0");
        body.push(3);
        body.extend_from_slice(&[0xFF, 0xFE, b'a', 0, 0, 0]);
        let start = body.len();
        body.extend_from_slice(&png_with_c2pa());
        let cleaned = strip_apic(&body).expect("picture cleaned");
        assert_eq!(&cleaned[..start], &body[..start]);
        assert_eq!(&cleaned[start..], &clean_png()[..]);
    }

    #[test]
    fn strip_chunks_removes_the_riff_chunk_and_cleans_id3() {
        let chunk = |id: &[u8; 4], payload: &[u8]| Chunk {
            id: *id,
            payload: payload.to_vec(),
        };
        let mut chunks = vec![
            chunk(b"fmt ", &[1, 2, 3]),
            chunk(b"data", &[4, 5]),
            chunk(b"C2PA", &jumbf_store()),
            chunk(b"LIST", b"INFOjunk"),
            chunk(b"id3 ", &id3_tag_with_c2pa(Version::Id3v23)),
        ];
        let stripped = strip_chunks(&mut chunks);
        assert_eq!(
            stripped,
            Stripped {
                riff_chunk: true,
                id3: true
            }
        );
        let ids: Vec<_> = chunks.iter().map(|c| c.id).collect();
        assert_eq!(ids, [*b"fmt ", *b"data", *b"LIST", *b"id3 "]);
        assert_eq!(chunks[1].payload, [4, 5]);
        assert_eq!(chunks[2].payload, b"INFOjunk");
        assert_eq!(strip_chunks(&mut chunks), Stripped::default());
    }

    fn webp_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len() + (payload.len() % 2));
        out.extend_from_slice(id);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn webp_container(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let riff_size = (4 + body.len()) as u32;
        let mut out = Vec::with_capacity(12 + body.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&body);
        out
    }

    pub(crate) fn clean_webp() -> Vec<u8> {
        // Odd-length VP8X + VP8L payload literally containing "C2PA" bytes.
        webp_container(&[
            webp_chunk(b"VP8X", &[0x00; 10]),
            webp_chunk(b"VP8L", b"\x2fC2PA-pixels!"),
        ])
    }

    pub(crate) fn webp_with_c2pa() -> Vec<u8> {
        webp_container(&[
            webp_chunk(b"VP8X", &[0x00; 10]),
            webp_chunk(b"VP8L", b"\x2fC2PA-pixels!"),
            webp_chunk(b"C2PA", &jumbf_store()),
        ])
    }

    #[test]
    fn webp_drops_only_the_c2pa_chunk_and_preserves_odd_sibling_chunks() {
        let input = webp_with_c2pa();
        assert_eq!(inspect_image_c2pa(&input), Some(ImageC2paKind::WebpC2pa));
        let cleaned = strip_webp(&input).expect("C2PA removed");
        assert_eq!(cleaned, clean_webp());
        assert_eq!(inspect_image_c2pa(&cleaned), None);
        assert_eq!(strip_webp(&cleaned), None);
    }

    #[test]
    fn webp_leaves_c2pa_bytes_inside_pixel_chunk_alone() {
        let clean = clean_webp();
        assert_eq!(inspect_image_c2pa(&clean), None);
        assert_eq!(strip_webp(&clean), None);
    }

    #[test]
    fn webp_keeps_trailing_bytes_after_riff_envelope() {
        let mut input = webp_with_c2pa();
        input.extend_from_slice(b"trailer");
        let mut expected = clean_webp();
        expected.extend_from_slice(b"trailer");
        assert_eq!(strip_webp(&input), Some(expected));
    }

    #[test]
    fn strip_and_inspect_image_bytes_dispatch_png_jpeg_and_webp() {
        let png = png_with_c2pa();
        assert_eq!(inspect_image_c2pa(&png), Some(ImageC2paKind::PngCabx));
        let (clean, kind) = strip_image_bytes(&png).expect("png stripped");
        assert_eq!(kind, ImageC2paKind::PngCabx);
        assert_eq!(clean, clean_png());

        let store = jumbf_store();
        let jpg = jpeg(&[app11(1, 1, &store[..8], &store[8..])], &[0x42]);
        assert_eq!(inspect_image_c2pa(&jpg), Some(ImageC2paKind::JpegApp11));
        let (clean, kind) = strip_image_bytes(&jpg).expect("jpeg stripped");
        assert_eq!(kind, ImageC2paKind::JpegApp11);
        assert_eq!(clean, jpeg(&[], &[0x42]));

        let webp = webp_with_c2pa();
        assert_eq!(inspect_image_c2pa(&webp), Some(ImageC2paKind::WebpC2pa));
        let (clean, kind) = strip_image_bytes(&webp).expect("webp stripped");
        assert_eq!(kind, ImageC2paKind::WebpC2pa);
        assert_eq!(clean, clean_webp());

        assert_eq!(inspect_image_c2pa(b"not an image"), None);
        assert_eq!(strip_image_bytes(b"not an image"), None);
    }

    #[test]
    fn inspect_c2pa_reports_riff_geob_and_apic_locations() {
        let chunks = vec![
            Chunk {
                id: *b"fmt ",
                payload: vec![1, 2],
            },
            Chunk {
                id: *b"C2PA",
                payload: jumbf_store(),
            },
            Chunk {
                id: *b"id3 ",
                payload: id3_tag_with_c2pa(Version::Id3v24),
            },
        ];
        let report = inspect_c2pa(&chunks);
        assert!(report.riff_chunk);
        assert!(report.id3.has_geob);
        assert_eq!(report.id3.apic_c2pa, vec![(0, ImageC2paKind::PngCabx)]);
    }

    proptest! {
        #[test]
        fn parsers_never_panic_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..=512)
        ) {
            for prefix in [
                &b"ID3\x04\x00\x00"[..],
                &PNG_SIGNATURE[..],
                &[0xFF, 0xD8][..],
                &b"RIFF\x10\x00\x00\x00WEBP"[..],
            ] {
                let input = [prefix, &bytes[..]].concat();
                let _ = strip_id3(&input);
                let _ = inspect_id3_c2pa(&input);
                let _ = strip_png(&input);
                let _ = strip_jpeg(&input);
                let _ = strip_webp(&input);
                let inspected = inspect_image_c2pa(&input);
                let stripped = strip_image_bytes(&input).map(|(_, k)| k);
                prop_assert_eq!(inspected, stripped);
            }
        }
    }
}
