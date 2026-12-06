//! RIFF / WAVE reader and writer that preserves every non-`data` chunk
//! byte-for-byte, including BWF `bext`, iXML, `LIST`/INFO, `id3 ` and any
//! vendor-specific chunk a DAW may have attached.
//!
//! Design constraints:
//! - Chunk order is preserved exactly as the input file.
//! - Pad bytes (RIFF requires even alignment: a single 0x00 follows a chunk
//!   with an odd payload length) are derived from payload length via
//!   `has_pad_byte()` and re-emitted on every write.
//! - `RF64` / `Wave64` / `BW64` files are rejected rather than silently
//!   truncated; they exceed the 4 GiB RIFF32 size field.
//! - No PCM decoding happens here: the data chunk payload is handed back as
//!   a raw byte slice. Decoding (for silence detection) is a separate step.

use byteorder::{ByteOrder, LittleEndian};
use std::fs::File;
use std::io::{BufReader, Read, Seek, Write};
use std::path::Path;

use crate::error::{AppError, AppResult};

pub const ID_RIFF: &[u8; 4] = b"RIFF";
pub const ID_WAVE: &[u8; 4] = b"WAVE";
pub const ID_FMT: &[u8; 4] = b"fmt ";
pub const ID_DATA: &[u8; 4] = b"data";
const ID_RIFF_64: &[u8; 4] = b"RF64";
const ID_BW64: &[u8; 4] = b"BW64";

/// A single top-level RIFF chunk.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub id: [u8; 4],
    pub payload: Vec<u8>,
}

impl Chunk {
    #[must_use]
    pub fn id_str(&self) -> String {
        String::from_utf8_lossy(&self.id).trim_end().to_string()
    }

    /// Returns `true` when the payload length is odd, meaning the RIFF spec
    /// requires a single 0x00 pad byte after the payload so the next chunk
    /// starts on an even boundary. Derived from `payload` length rather than
    /// tracked as a separate field — the only self-consistent state is the
    /// one the emitter will reproduce.
    #[must_use]
    pub fn has_pad_byte(&self) -> bool {
        self.payload.len() % 2 == 1
    }

    #[must_use]
    pub fn on_disk_size(&self) -> u64 {
        8 + self.payload.len() as u64 + u64::from(self.has_pad_byte())
    }
}

/// Parsed representation of a WAVE file.
#[derive(Debug, Clone)]
pub struct RiffFile {
    /// Preserved in input order. `fmt ` must come before `data` per spec,
    /// and we don't reorder anything: writing back produces byte-identical
    /// chunks for everything except the one we mutated (typically `data`).
    pub chunks: Vec<Chunk>,
}

/// Lightweight RIFF scan that skips loading the `data` chunk PCM payload into
/// memory while preserving chunk order, non-`data` metadata payloads, and the
/// exact `data` payload offset and length for duration calculation and
/// streaming playback (§8.2 #2, playback design §3.2).
#[derive(Debug, Clone)]
pub struct RiffMetadataScan {
    /// All top-level chunks in input order; `data` chunks hold empty payloads.
    pub chunks: Vec<Chunk>,
    /// File byte offset where the first `data` chunk payload starts, if present.
    pub data_offset: Option<u64>,
    /// Byte length of the first `data` chunk payload, if present.
    pub data_len: Option<u64>,
}

/// Minimal O(1)-memory RIFF audio layout extracted for streaming playback
/// preview (design §3.1–§3.2). Reads at most 40 bytes from the first `fmt `
/// chunk and seeks past `data` and every ancillary chunk (`JUNK`, `LIST`,
/// `id3 `, `bext`, `iXML`, etc.) without allocating or reading their payloads.
#[derive(Debug, Clone, Copy)]
pub struct RiffAudioLayout {
    pub fmt: FmtInfo,
    pub data_offset: u64,
    pub data_len: u64,
}

/// Parsed `fmt ` chunk describing the audio stream layout.
#[derive(Debug, Clone, Copy)]
pub struct FmtInfo {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub byte_rate: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    /// `WAVE_FORMAT_EXTENSIBLE` (0xFFFE) carries the real format tag inside
    /// a sub-format GUID whose first 2 bytes match a standard tag.
    pub sub_format_tag: Option<u16>,
}

impl FmtInfo {
    pub const TAG_PCM: u16 = 0x0001;
    pub const TAG_IEEE_FLOAT: u16 = 0x0003;
    pub const TAG_EXTENSIBLE: u16 = 0xFFFE;

    #[must_use]
    pub fn effective_tag(&self) -> u16 {
        if self.format_tag == Self::TAG_EXTENSIBLE {
            self.sub_format_tag.unwrap_or(self.format_tag)
        } else {
            self.format_tag
        }
    }

    #[must_use]
    pub fn frame_bytes(&self) -> usize {
        usize::from(self.block_align)
    }
}

impl RiffMetadataScan {
    pub fn fmt_info(&self) -> AppResult<FmtInfo> {
        let idx = self
            .chunks
            .iter()
            .position(|c| &c.id == ID_FMT)
            .ok_or_else(|| AppError::InvalidRiff("missing 'fmt ' chunk".into()))?;
        parse_fmt(&self.chunks[idx].payload)
    }

    pub fn data_offset(&self) -> AppResult<u64> {
        self.data_offset
            .ok_or_else(|| AppError::InvalidRiff("missing 'data' chunk".into()))
    }

    pub fn data_len(&self) -> AppResult<u64> {
        self.data_len
            .ok_or_else(|| AppError::InvalidRiff("missing 'data' chunk".into()))
    }
}

impl RiffFile {
    pub fn read(path: &Path) -> AppResult<Self> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        Self::parse(&mut reader)
    }

    /// Reads top-level RIFF chunks while skipping the `data` chunk payload via
    /// seeking so metadata/duration scans of large WAV files do not allocate
    /// or read PCM audio into memory (§8.2 #2).
    pub fn read_without_data(path: &Path) -> AppResult<RiffMetadataScan> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut reader = BufReader::new(file);
        Self::parse_without_data(&mut reader, file_len)
    }

    pub(crate) fn parse_without_data<R: Read + Seek>(
        reader: &mut R,
        file_len: u64,
    ) -> AppResult<RiffMetadataScan> {
        let mut header = [0_u8; 12];
        reader.read_exact(&mut header)?;
        let form = &header[0..4];
        if form == ID_RIFF_64 || form == ID_BW64 {
            return Err(AppError::RiffTooLarge);
        }
        if form != ID_RIFF {
            return Err(AppError::InvalidRiff(format!(
                "expected 'RIFF', found {:?}",
                String::from_utf8_lossy(form)
            )));
        }
        let riff_size = LittleEndian::read_u32(&header[4..8]);
        let wave = &header[8..12];
        if wave != ID_WAVE {
            return Err(AppError::InvalidRiff(format!(
                "expected 'WAVE', found {:?}",
                String::from_utf8_lossy(wave)
            )));
        }

        let mut remaining = u64::from(riff_size).saturating_sub(4);
        let mut pos = 12_u64;
        let mut chunks = Vec::new();
        let mut data_offset = None;
        let mut data_len = None;

        while remaining >= 8 {
            let mut chunk_hdr = [0_u8; 8];
            reader.read_exact(&mut chunk_hdr)?;
            pos = pos.saturating_add(8);
            let mut id = [0_u8; 4];
            id.copy_from_slice(&chunk_hdr[0..4]);
            let size = LittleEndian::read_u32(&chunk_hdr[4..8]);

            let pad = u64::from(size % 2);
            let chunk_total = 8_u64 + u64::from(size) + pad;
            if chunk_total > remaining {
                return Err(AppError::InvalidRiff(format!(
                    "chunk '{}' declared size {} exceeds {} remaining bytes",
                    String::from_utf8_lossy(&id).trim_end(),
                    size,
                    remaining.saturating_sub(8)
                )));
            }

            if &id == ID_DATA {
                let payload_offset = pos;
                let skip = u64::from(size) + pad;
                if pos.checked_add(skip).is_none_or(|end| end > file_len) {
                    return Err(AppError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "truncated data chunk",
                    )));
                }
                let offset = i64::try_from(skip).map_err(|_| AppError::RiffTooLarge)?;
                reader.seek_relative(offset)?;
                pos = pos.saturating_add(skip);
                if data_len.is_none() {
                    data_offset = Some(payload_offset);
                    data_len = Some(u64::from(size));
                }
                chunks.push(Chunk {
                    id,
                    payload: Vec::new(),
                });
            } else {
                let mut payload = vec![0_u8; size as usize];
                reader.read_exact(&mut payload)?;
                if size % 2 == 1 {
                    let mut pad_byte = [0_u8; 1];
                    reader.read_exact(&mut pad_byte)?;
                }
                pos = pos.saturating_add(u64::from(size) + pad);
                chunks.push(Chunk { id, payload });
            }
            remaining = remaining.saturating_sub(chunk_total);
        }

        Ok(RiffMetadataScan {
            chunks,
            data_offset,
            data_len,
        })
    }

    /// Scans top-level RIFF chunks in O(1) memory and O(chunk_count) I/O by
    /// reading only the first 40 bytes of `fmt ` on the stack and seeking past
    /// `data` and all ancillary chunks (`JUNK`, `LIST`, `id3 `, artwork, etc.).
    pub(crate) fn parse_audio_layout<R: Read + Seek>(
        reader: &mut R,
        file_len: u64,
    ) -> AppResult<RiffAudioLayout> {
        let mut header = [0_u8; 12];
        reader.read_exact(&mut header)?;
        let form = &header[0..4];
        if form == ID_RIFF_64 || form == ID_BW64 {
            return Err(AppError::RiffTooLarge);
        }
        if form != ID_RIFF {
            return Err(AppError::InvalidRiff(format!(
                "expected 'RIFF', found {:?}",
                String::from_utf8_lossy(form)
            )));
        }
        let riff_size = LittleEndian::read_u32(&header[4..8]);
        let wave = &header[8..12];
        if wave != ID_WAVE {
            return Err(AppError::InvalidRiff(format!(
                "expected 'WAVE', found {:?}",
                String::from_utf8_lossy(wave)
            )));
        }

        let mut remaining = u64::from(riff_size).saturating_sub(4);
        let mut pos = 12_u64;
        let mut fmt: Option<FmtInfo> = None;
        let mut data_loc: Option<(u64, u64)> = None;

        while remaining >= 8 {
            let mut chunk_hdr = [0_u8; 8];
            reader.read_exact(&mut chunk_hdr)?;
            pos = pos.saturating_add(8);
            let mut id = [0_u8; 4];
            id.copy_from_slice(&chunk_hdr[0..4]);
            let size = LittleEndian::read_u32(&chunk_hdr[4..8]);

            let pad = u64::from(size % 2);
            let payload_and_pad = u64::from(size) + pad;
            let chunk_total = 8_u64 + payload_and_pad;
            if chunk_total > remaining {
                return Err(AppError::InvalidRiff(format!(
                    "chunk '{}' declared size {} exceeds {} remaining bytes",
                    String::from_utf8_lossy(&id).trim_end(),
                    size,
                    remaining.saturating_sub(8)
                )));
            }
            if pos
                .checked_add(payload_and_pad)
                .is_none_or(|end| end > file_len)
            {
                return Err(AppError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "truncated '{}' chunk",
                        String::from_utf8_lossy(&id).trim_end()
                    ),
                )));
            }

            if &id == ID_FMT && fmt.is_none() {
                let mut fmt_buf = [0_u8; 40];
                let to_read = (size as usize).min(fmt_buf.len());
                reader.read_exact(&mut fmt_buf[..to_read])?;
                let parsed = parse_fmt(&fmt_buf[..to_read])?;
                fmt = Some(parsed);
                let skip = payload_and_pad - (to_read as u64);
                if skip > 0 {
                    let offset = i64::try_from(skip).map_err(|_| AppError::RiffTooLarge)?;
                    reader.seek_relative(offset)?;
                }
            } else {
                if &id == ID_DATA && data_loc.is_none() {
                    data_loc = Some((pos, u64::from(size)));
                }
                let offset = i64::try_from(payload_and_pad).map_err(|_| AppError::RiffTooLarge)?;
                reader.seek_relative(offset)?;
            }

            pos = pos.saturating_add(payload_and_pad);
            remaining = remaining.saturating_sub(chunk_total);
        }

        let fmt = fmt.ok_or_else(|| AppError::InvalidRiff("missing 'fmt ' chunk".into()))?;
        let (data_offset, data_len) =
            data_loc.ok_or_else(|| AppError::InvalidRiff("missing 'data' chunk".into()))?;
        Ok(RiffAudioLayout {
            fmt,
            data_offset,
            data_len,
        })
    }

    pub(crate) fn parse<R: Read>(reader: &mut R) -> AppResult<Self> {
        let mut header = [0_u8; 12];
        reader.read_exact(&mut header)?;
        let form = &header[0..4];
        if form == ID_RIFF_64 || form == ID_BW64 {
            return Err(AppError::RiffTooLarge);
        }
        if form != ID_RIFF {
            return Err(AppError::InvalidRiff(format!(
                "expected 'RIFF', found {:?}",
                String::from_utf8_lossy(form)
            )));
        }
        let riff_size = LittleEndian::read_u32(&header[4..8]);
        let wave = &header[8..12];
        if wave != ID_WAVE {
            return Err(AppError::InvalidRiff(format!(
                "expected 'WAVE', found {:?}",
                String::from_utf8_lossy(wave)
            )));
        }

        let mut remaining = u64::from(riff_size).saturating_sub(4);
        let mut chunks = Vec::new();

        while remaining >= 8 {
            let mut header = [0_u8; 8];
            reader.read_exact(&mut header)?;
            let mut id = [0_u8; 4];
            id.copy_from_slice(&header[0..4]);
            let size = LittleEndian::read_u32(&header[4..8]);

            // Reject chunks whose declared size exceeds what the RIFF
            // envelope still contains. Without this guard a malformed
            // size field (up to u32::MAX) would cause the `vec!` below
            // to request ~4 GiB before `read_exact` is attempted, and
            // the allocator panics on failure — a DoS vector if the
            // parser ever runs on untrusted input.
            let chunk_total = 8_u64 + u64::from(size) + u64::from(size % 2);
            if chunk_total > remaining {
                return Err(AppError::InvalidRiff(format!(
                    "chunk '{}' declared size {} exceeds {} remaining bytes",
                    String::from_utf8_lossy(&id).trim_end(),
                    size,
                    remaining.saturating_sub(8)
                )));
            }

            let mut payload = vec![0_u8; size as usize];
            reader.read_exact(&mut payload)?;
            // Read and discard the alignment pad byte when payload is odd.
            // The spec says it should be 0x00 but does not enforce it, so
            // we neither inspect nor carry it forward.
            if size % 2 == 1 {
                let mut pad = [0_u8; 1];
                reader.read_exact(&mut pad)?;
            }

            chunks.push(Chunk { id, payload });
            remaining = remaining.saturating_sub(chunk_total);
        }

        Ok(Self { chunks })
    }

    /// Validates that the total RIFF envelope and every chunk fit in 32-bit
    /// RIFF size fields, returning the 4-byte RIFF size value to write.
    pub(crate) fn validate_riff32_size(&self) -> AppResult<u32> {
        self.validate_riff32_size_with_override(None)
    }

    fn validate_riff32_size_with_override(
        &self,
        override_chunk: Option<(usize, &[u8])>,
    ) -> AppResult<u32> {
        let mut total_payload = 0_u64;
        for (idx, chunk) in self.chunks.iter().enumerate() {
            let payload = chunk_payload(idx, chunk, override_chunk);
            if payload.len() > u32::MAX as usize {
                return Err(AppError::RiffTooLarge);
            }
            let padded = (payload.len() as u64) + u64::from(payload.len() % 2 == 1);
            total_payload = total_payload
                .checked_add(8 + padded)
                .ok_or(AppError::RiffTooLarge)?;
        }
        // "WAVE" + all chunks (each: 8 hdr + payload + optional pad).
        let riff_size = 4_u64
            .checked_add(total_payload)
            .ok_or(AppError::RiffTooLarge)?;
        u32::try_from(riff_size).map_err(|_| AppError::RiffTooLarge)
    }

    fn emit_with_override<W: Write>(
        &self,
        override_chunk: Option<(usize, &[u8])>,
        writer: &mut W,
    ) -> AppResult<()> {
        let riff_size = self.validate_riff32_size_with_override(override_chunk)?;

        let mut riff_header = [0_u8; 12];
        riff_header[0..4].copy_from_slice(ID_RIFF);
        LittleEndian::write_u32(&mut riff_header[4..8], riff_size);
        riff_header[8..12].copy_from_slice(ID_WAVE);
        writer.write_all(&riff_header)?;

        let mut chunk_header = [0_u8; 8];
        for (idx, chunk) in self.chunks.iter().enumerate() {
            let payload = chunk_payload(idx, chunk, override_chunk);
            chunk_header[0..4].copy_from_slice(&chunk.id);
            LittleEndian::write_u32(&mut chunk_header[4..8], payload.len() as u32);
            writer.write_all(&chunk_header)?;
            writer.write_all(payload)?;
            if payload.len() % 2 == 1 {
                writer.write_all(&[0_u8])?;
            }
        }
        Ok(())
    }

    pub(crate) fn emit<W: Write>(&self, writer: &mut W) -> AppResult<()> {
        self.emit_with_override(None, writer)
    }

    /// Emits the RIFF stream while substituting `data_payload` for the first
    /// `data` chunk so multi-format conversion can patch metadata chunks
    /// without cloning multi-MB PCM payloads or altering any subsequent
    /// `data` chunks.
    pub(crate) fn emit_with_data<W: Write>(
        &self,
        data_payload: &[u8],
        writer: &mut W,
    ) -> AppResult<()> {
        let data_idx = self.data_chunk_index()?;
        self.emit_with_override(Some((data_idx, data_payload)), writer)
    }

    pub fn fmt_chunk_index(&self) -> AppResult<usize> {
        self.chunks
            .iter()
            .position(|c| &c.id == ID_FMT)
            .ok_or_else(|| AppError::InvalidRiff("missing 'fmt ' chunk".into()))
    }

    pub fn data_chunk_index(&self) -> AppResult<usize> {
        self.chunks
            .iter()
            .position(|c| &c.id == ID_DATA)
            .ok_or_else(|| AppError::InvalidRiff("missing 'data' chunk".into()))
    }

    pub fn fmt_info(&self) -> AppResult<FmtInfo> {
        let idx = self.fmt_chunk_index()?;
        let payload = &self.chunks[idx].payload;
        parse_fmt(payload)
    }
}

fn chunk_payload<'a>(
    idx: usize,
    chunk: &'a Chunk,
    override_chunk: Option<(usize, &'a [u8])>,
) -> &'a [u8] {
    match override_chunk {
        Some((target_idx, payload)) if idx == target_idx => payload,
        _ => chunk.payload.as_slice(),
    }
}

fn parse_fmt(payload: &[u8]) -> AppResult<FmtInfo> {
    if payload.len() < 16 {
        return Err(AppError::UnsupportedFormat(format!(
            "fmt chunk too small: {} bytes",
            payload.len()
        )));
    }
    let format_tag = LittleEndian::read_u16(&payload[0..2]);
    let channels = LittleEndian::read_u16(&payload[2..4]);
    let sample_rate = LittleEndian::read_u32(&payload[4..8]);
    let byte_rate = LittleEndian::read_u32(&payload[8..12]);
    let block_align = LittleEndian::read_u16(&payload[12..14]);
    let bits_per_sample = LittleEndian::read_u16(&payload[14..16]);

    let sub_format_tag = if format_tag == FmtInfo::TAG_EXTENSIBLE {
        if payload.len() < 40 {
            return Err(AppError::UnsupportedFormat(
                "WAVE_FORMAT_EXTENSIBLE fmt chunk too short".into(),
            ));
        }
        // cbSize at [16..18], wValidBitsPerSample at [18..20],
        // dwChannelMask at [20..24], SubFormat GUID at [24..40].
        // First 2 bytes of the GUID mirror the real format tag.
        Some(LittleEndian::read_u16(&payload[24..26]))
    } else {
        None
    };

    if channels == 0 {
        return Err(AppError::UnsupportedFormat("zero channels".into()));
    }
    if sample_rate == 0 {
        return Err(AppError::UnsupportedFormat("zero sample rate".into()));
    }
    if block_align == 0 {
        return Err(AppError::UnsupportedFormat("zero block align".into()));
    }

    Ok(FmtInfo {
        format_tag,
        channels,
        sample_rate,
        byte_rate,
        block_align,
        bits_per_sample,
        sub_format_tag,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Shared payload cap for all property-based test generators.
    /// 512 bytes keeps per-case allocations small enough for a fast
    /// CI while still exercising multi-chunk RIFF layouts.
    const MAX_TEST_PAYLOAD: usize = 512;

    fn make_fixture(data_payload: &[u8], extra_chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        // Build a minimal valid WAVE file in memory with a 16-bit mono PCM
        // fmt chunk followed by optional metadata chunks and a data chunk.
        let fmt_payload: Vec<u8> = vec![
            0x01, 0x00, // format_tag PCM
            0x01, 0x00, // channels 1
            0x44, 0xAC, 0x00, 0x00, // sample_rate 44100
            0x88, 0x58, 0x01, 0x00, // byte_rate
            0x02, 0x00, // block_align
            0x10, 0x00, // bits_per_sample 16
        ];

        let mut file: Vec<u8> = Vec::new();
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&[0, 0, 0, 0]); // placeholder size
        file.extend_from_slice(b"WAVE");

        let mut append_chunk = |id: &[u8; 4], payload: &[u8]| {
            file.extend_from_slice(id);
            file.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            file.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                file.push(0);
            }
        };

        append_chunk(b"fmt ", &fmt_payload);
        for (id, payload) in extra_chunks {
            append_chunk(id, payload);
        }
        append_chunk(b"data", data_payload);

        let total_size = (file.len() - 8) as u32;
        file[4..8].copy_from_slice(&total_size.to_le_bytes());
        file
    }

    #[test]
    fn parses_minimal_wav() {
        let raw = make_fixture(&[0x00, 0x00, 0x10, 0x20], &[]);
        let mut cursor = std::io::Cursor::new(raw);
        let riff = RiffFile::parse(&mut cursor).expect("parse");
        assert_eq!(riff.chunks.len(), 2);
        assert_eq!(&riff.chunks[0].id, ID_FMT);
        assert_eq!(&riff.chunks[1].id, ID_DATA);

        let fmt = riff.fmt_info().expect("fmt");
        assert_eq!(fmt.channels, 1);
        assert_eq!(fmt.sample_rate, 44100);
        assert_eq!(fmt.bits_per_sample, 16);
    }

    #[test]
    fn preserves_bext_chunk_round_trip() {
        let bext_payload = vec![0x41_u8; 601]; // odd length forces pad byte
        let raw = make_fixture(
            &[0x00, 0x00, 0x10, 0x20, 0xFF, 0x7F, 0xFE, 0x7F],
            &[(b"bext", &bext_payload)],
        );
        let mut cursor = std::io::Cursor::new(raw.clone());
        let riff = RiffFile::parse(&mut cursor).expect("parse");
        assert_eq!(riff.chunks.len(), 3);
        let bext = &riff.chunks[1];
        assert_eq!(&bext.id, b"bext");
        assert_eq!(bext.payload.len(), 601);
        assert!(bext.has_pad_byte());

        let mut out: Vec<u8> = Vec::new();
        riff.emit(&mut out).expect("emit");
        assert_eq!(out, raw);
    }

    #[test]
    fn rejects_rf64() {
        let mut raw = vec![0_u8; 12];
        raw[0..4].copy_from_slice(b"RF64");
        raw[8..12].copy_from_slice(b"WAVE");
        let mut cursor = std::io::Cursor::new(raw);
        let result = RiffFile::parse(&mut cursor);
        assert!(matches!(result, Err(AppError::RiffTooLarge)));
    }

    #[test]
    fn rejects_chunk_size_exceeding_remaining_envelope() {
        // Construct a RIFF whose envelope says 32 bytes of chunks
        // follow, but the first (and only) chunk's size field claims
        // 0xFFFF_FFFF (~4 GiB). Before the chunk_total <= remaining
        // guard, this would drive `vec![0_u8; u32::MAX as usize]`
        // and panic on allocation. The fix returns InvalidRiff first.
        let mut raw: Vec<u8> = Vec::new();
        raw.extend_from_slice(b"RIFF");
        raw.extend_from_slice(&36_u32.to_le_bytes()); // riff_size = "WAVE" (4) + 8 header + 24 "payload"
        raw.extend_from_slice(b"WAVE");
        raw.extend_from_slice(b"junk"); // chunk id
        raw.extend_from_slice(&u32::MAX.to_le_bytes()); // size = u32::MAX
        raw.extend_from_slice(&[0_u8; 24]); // arbitrary bytes, less than size claims

        let mut cursor = std::io::Cursor::new(raw);
        let result = RiffFile::parse(&mut cursor);
        match result {
            Err(AppError::InvalidRiff(msg)) => {
                assert!(
                    msg.contains("exceeds") && msg.contains("junk"),
                    "error should mention the oversize chunk: {msg}"
                );
            }
            other => panic!("expected InvalidRiff, got {other:?}"),
        }
    }

    // =============================================================
    // Property-based tests — byte-exact round-trip invariants for
    // arbitrary chunk layouts. Fixed-data tests above cover known
    // cases (bext, minimal fmt+data); these exercise the contract
    // across the full generator space.
    // =============================================================

    /// Generate a Chunk with bounded payload. `has_pad_byte()` is derived
    /// from payload length — the only self-consistent state the emitter
    /// will reproduce (emit always writes a pad byte when payload is odd).
    fn arbitrary_chunk(max_payload: usize) -> impl Strategy<Value = Chunk> {
        (
            any::<[u8; 4]>(),
            prop::collection::vec(any::<u8>(), 0..=max_payload),
        )
            .prop_map(|(id, payload)| Chunk { id, payload })
    }

    proptest! {
        /// Any `RiffFile` that `emit` accepts must round-trip through
        /// `parse` with every `Chunk` field preserved byte-for-byte.
        /// This is the direct type-level statement of `docs/WAV_PRESERVATION.md`'s
        /// "RIFF non-data chunks are preserved byte-exact" contract.
        #[test]
        fn round_trip_preserves_all_chunks(
            chunks in prop::collection::vec(arbitrary_chunk(MAX_TEST_PAYLOAD), 0..=8)
        ) {
            let riff = RiffFile { chunks: chunks.clone() };
            let mut out = Vec::new();
            riff.emit(&mut out).expect("emit bounded input");

            let mut cursor = std::io::Cursor::new(&out);
            let reparsed = RiffFile::parse(&mut cursor).expect("parse emitted bytes");

            prop_assert_eq!(reparsed.chunks.len(), chunks.len());
            for (i, (a, b)) in reparsed.chunks.iter().zip(chunks.iter()).enumerate() {
                prop_assert_eq!(a.id, b.id, "chunk {} id mismatch", i);
                prop_assert_eq!(&a.payload, &b.payload, "chunk {} payload mismatch", i);
            }
        }

        /// An opaque chunk (unknown 4-CC id, arbitrary payload) round-
        /// trips byte-for-byte. The parser never inspects the payload,
        /// so any byte sequence — including ones that look like a
        /// nested RIFF header — must be preserved verbatim.
        #[test]
        fn unknown_chunks_are_opaque_passthrough(
            id in any::<[u8; 4]>(),
            payload in prop::collection::vec(any::<u8>(), 0..=MAX_TEST_PAYLOAD),
        ) {
            let chunk = Chunk {
                id,
                payload: payload.clone(),
            };
            let riff = RiffFile { chunks: vec![chunk] };
            let mut out = Vec::new();
            riff.emit(&mut out).expect("emit");

            let mut cursor = std::io::Cursor::new(&out);
            let reparsed = RiffFile::parse(&mut cursor).expect("parse");
            prop_assert_eq!(reparsed.chunks.len(), 1);
            prop_assert_eq!(reparsed.chunks[0].id, id);
            prop_assert_eq!(&reparsed.chunks[0].payload, &payload);
        }

        /// Parser must never panic on arbitrary byte streams up to
        /// 64 KiB. This bound was originally 512 bytes while the
        /// parser still pre-allocated `vec![0_u8; size]` unchecked
        /// (issue #45). After the `chunk_total > remaining` guard
        /// landed, malformed size fields return `InvalidRiff` before
        /// any allocation, so the bound can safely exceed the input
        /// length.
        #[test]
        fn parse_never_panics_on_arbitrary_inputs(
            bytes in prop::collection::vec(any::<u8>(), 0..=65_536)
        ) {
            let mut cursor = std::io::Cursor::new(&bytes);
            let _ = RiffFile::parse(&mut cursor);
        }

        /// Verifies that `on_disk_size` exactly predicts the byte count
        /// that `emit` writes for any arbitrary set of chunks. This is the
        /// key invariant broken by the old `had_pad_byte` field: if the field
        /// was set inconsistently with the payload length, `on_disk_size` and
        /// the actual emitted size would diverge.
        #[test]
        fn on_disk_size_matches_emitted_length(
            chunks in prop::collection::vec(arbitrary_chunk(MAX_TEST_PAYLOAD), 0..=8)
        ) {
            let riff = RiffFile { chunks };
            let expected: u64 = 12 + riff.chunks.iter().map(Chunk::on_disk_size).sum::<u64>();
            let mut out = Vec::new();
            riff.emit(&mut out).expect("emit");
            prop_assert_eq!(out.len() as u64, expected);
        }

        /// A chunk with an odd-length payload must be followed by exactly
        /// one 0x00 pad byte in the emitted stream.
        #[test]
        fn odd_payload_emits_single_zero_pad_for_odd_chunks(
            id in any::<[u8; 4]>().prop_filter(
                "avoid ids that parse() rejects as top-level magic (RIFF/RF64/BW64/WAVE)",
                |b| b != b"RIFF" && b != b"WAVE" && b != b"RF64" && b != b"BW64",
            ),
            payload in prop::collection::vec(any::<u8>(), 1..=MAX_TEST_PAYLOAD)
                .prop_filter("odd only", |v| v.len() % 2 == 1),
        ) {
            let chunk = Chunk {
                id,
                payload: payload.clone(),
            };
            let riff = RiffFile { chunks: vec![chunk] };
            let mut out = Vec::new();
            riff.emit(&mut out).expect("emit");
            let pad_index = 12 + 8 + payload.len();
            prop_assert_eq!(out.len(), pad_index + 1);
            prop_assert_eq!(out[pad_index], 0x00);
        }
    }

    // =============================================================
    // Mutation-hardening tests added in Phase 2-a-2.
    // Each test targets a specific survived mutant identified by the
    // cargo-mutants baseline run (2026-04-22, cargo-mutants 27.0.0).
    // =============================================================

    // --- FmtInfo::effective_tag (riff.rs:88) ---
    // Mutants survived: "replace -> u16 with 1" and "replace == with !="
    // Both survive because no test previously asserted the return value
    // of effective_tag directly.

    /// PCM format: effective_tag must equal TAG_PCM (0x0001), not a
    /// constant like 1 and not the TAG_EXTENSIBLE sentinel.
    #[test]
    fn effective_tag_returns_format_tag_for_pcm() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 1,
            sample_rate: 44100,
            byte_rate: 88200,
            block_align: 2,
            bits_per_sample: 16,
            sub_format_tag: None,
        };
        assert_eq!(fmt.effective_tag(), FmtInfo::TAG_PCM);
    }

    /// IEEE float format: effective_tag must equal TAG_IEEE_FLOAT (0x0003),
    /// which is distinct from TAG_PCM (0x0001) — catches "replace with 1".
    #[test]
    fn effective_tag_returns_format_tag_for_ieee_float() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_IEEE_FLOAT,
            channels: 2,
            sample_rate: 48000,
            byte_rate: 384000,
            block_align: 8,
            bits_per_sample: 32,
            sub_format_tag: None,
        };
        assert_eq!(fmt.effective_tag(), FmtInfo::TAG_IEEE_FLOAT);
    }

    /// WAVE_FORMAT_EXTENSIBLE: effective_tag must return the sub_format_tag
    /// value, not TAG_EXTENSIBLE (0xFFFE) and not a constant 1.
    /// Catches "replace == with !=" (wrong branch taken).
    #[test]
    fn effective_tag_returns_sub_format_tag_for_extensible() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_EXTENSIBLE,
            channels: 2,
            sample_rate: 96000,
            byte_rate: 768000,
            block_align: 8,
            bits_per_sample: 32,
            sub_format_tag: Some(FmtInfo::TAG_IEEE_FLOAT),
        };
        // Must equal the sub-format tag, not TAG_EXTENSIBLE and not 1.
        assert_eq!(fmt.effective_tag(), FmtInfo::TAG_IEEE_FLOAT);
        assert_ne!(fmt.effective_tag(), FmtInfo::TAG_EXTENSIBLE);
    }

    /// WAVE_FORMAT_EXTENSIBLE without a sub-format tag falls back to
    /// format_tag itself — effective_tag must not return 1 in this case.
    #[test]
    fn effective_tag_falls_back_to_format_tag_when_sub_format_is_none() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_EXTENSIBLE,
            channels: 1,
            sample_rate: 44100,
            byte_rate: 352800,
            block_align: 8,
            bits_per_sample: 32,
            sub_format_tag: None,
        };
        assert_eq!(fmt.effective_tag(), FmtInfo::TAG_EXTENSIBLE);
    }

    // --- parse_fmt boundary checks ---
    // Mutants survived: "replace < with >" at line 233, and three operator
    // replacements at line 247.  All survive because the existing tests use
    // a 16-byte PCM fmt and a 40-byte extensible fmt, never probing the
    // boundary exactly (15 bytes, 39 bytes, exactly 40 bytes).

    /// A fmt chunk of exactly 15 bytes (one below the minimum of 16) must
    /// return UnsupportedFormat.  Catches "replace < with >" at line 233,
    /// which would wrongly accept 15-byte payloads.
    #[test]
    fn parse_fmt_rejects_payload_shorter_than_16_bytes() {
        let too_short = vec![0u8; 15];
        let result = parse_fmt(&too_short);
        assert!(
            matches!(result, Err(AppError::UnsupportedFormat(_))),
            "15-byte fmt payload must be rejected"
        );
    }

    /// A fmt chunk of exactly 16 bytes with valid fields must succeed.
    /// Confirms the lower boundary is inclusive: `< 16` should fail at
    /// length 15 but pass at length 16.
    #[test]
    fn parse_fmt_accepts_minimum_16_byte_payload() {
        let mut payload = vec![0u8; 16];
        // format_tag = PCM (0x0001)
        payload[0..2].copy_from_slice(&0x0001_u16.to_le_bytes());
        // channels = 1
        payload[2..4].copy_from_slice(&1_u16.to_le_bytes());
        // sample_rate = 44100
        payload[4..8].copy_from_slice(&44100_u32.to_le_bytes());
        // byte_rate = 88200
        payload[8..12].copy_from_slice(&88200_u32.to_le_bytes());
        // block_align = 2
        payload[12..14].copy_from_slice(&2_u16.to_le_bytes());
        // bits_per_sample = 16
        payload[14..16].copy_from_slice(&16_u16.to_le_bytes());

        let result = parse_fmt(&payload);
        assert!(result.is_ok(), "16-byte PCM fmt payload must succeed");
        let fmt = result.unwrap();
        assert_eq!(fmt.format_tag, FmtInfo::TAG_PCM);
        assert_eq!(fmt.channels, 1);
        assert_eq!(fmt.sample_rate, 44100);
    }

    /// A WAVE_FORMAT_EXTENSIBLE fmt chunk of exactly 39 bytes (one below the
    /// required 40) must return UnsupportedFormat.
    /// Catches all three operator-replacement mutants at line 247:
    /// "replace < with ==", "replace < with >", "replace < with <=".
    #[test]
    fn parse_fmt_rejects_extensible_payload_shorter_than_40_bytes() {
        let mut payload = vec![0u8; 39];
        // format_tag = EXTENSIBLE (0xFFFE)
        payload[0..2].copy_from_slice(&FmtInfo::TAG_EXTENSIBLE.to_le_bytes());
        // channels = 2: non-zero so parse_fmt doesn't short-circuit on
        // the channels==0 check (line 261), allowing execution to reach
        // the payload.len() < 40 length check (line 248). If parse_fmt's
        // internal order changes, adjust the fixture so it remains
        // focused on the length boundary.
        payload[2..4].copy_from_slice(&2_u16.to_le_bytes());
        // sample_rate = 48000
        payload[4..8].copy_from_slice(&48000_u32.to_le_bytes());
        // byte_rate = 384000
        payload[8..12].copy_from_slice(&384000_u32.to_le_bytes());
        // block_align = 4
        payload[12..14].copy_from_slice(&4_u16.to_le_bytes());
        // bits_per_sample = 16
        payload[14..16].copy_from_slice(&16_u16.to_le_bytes());

        let result = parse_fmt(&payload);
        assert!(
            matches!(result, Err(AppError::UnsupportedFormat(_))),
            "39-byte EXTENSIBLE fmt payload must be rejected"
        );
    }

    /// A WAVE_FORMAT_EXTENSIBLE fmt chunk of exactly 40 bytes must succeed
    /// (boundary is strictly < 40, so 40 bytes are allowed).
    /// Catches "replace < with <=" (would wrongly reject 40-byte payloads).
    #[test]
    fn parse_fmt_accepts_minimum_40_byte_extensible_payload() {
        let mut payload = vec![0u8; 40];
        // format_tag = EXTENSIBLE
        payload[0..2].copy_from_slice(&FmtInfo::TAG_EXTENSIBLE.to_le_bytes());
        // channels = 2
        payload[2..4].copy_from_slice(&2_u16.to_le_bytes());
        // sample_rate = 48000
        payload[4..8].copy_from_slice(&48000_u32.to_le_bytes());
        // byte_rate = 384000
        payload[8..12].copy_from_slice(&384000_u32.to_le_bytes());
        // block_align = 4
        payload[12..14].copy_from_slice(&4_u16.to_le_bytes());
        // bits_per_sample = 16
        payload[14..16].copy_from_slice(&16_u16.to_le_bytes());
        // cbSize at [16..18] = 22 (standard extensible extension size)
        payload[16..18].copy_from_slice(&22_u16.to_le_bytes());
        // Sub-format GUID at [24..40]: first 2 bytes = PCM tag
        payload[24..26].copy_from_slice(&FmtInfo::TAG_PCM.to_le_bytes());

        let result = parse_fmt(&payload);
        assert!(
            result.is_ok(),
            "40-byte EXTENSIBLE fmt payload must succeed"
        );
        let fmt = result.unwrap();
        assert_eq!(fmt.format_tag, FmtInfo::TAG_EXTENSIBLE);
        assert_eq!(fmt.sub_format_tag, Some(FmtInfo::TAG_PCM));
        // effective_tag resolves through the sub-format
        assert_eq!(fmt.effective_tag(), FmtInfo::TAG_PCM);
    }

    #[test]
    fn read_without_data_skips_pcm_and_preserves_trailing_chunks_and_data_len() {
        // Place an odd-length metadata chunk BEFORE data and an id3-like chunk AFTER data
        // with an odd-length data payload to verify alignment across seek_relative.
        let mut bytes = make_fixture(&[1, 2, 3, 4, 5], &[(b"bext", b"abc")]);
        // Append a trailing metadata chunk after `data`
        let trailing = b"trailing-tag-data";
        bytes.extend_from_slice(b"id3 ");
        bytes.extend_from_slice(&(trailing.len() as u32).to_le_bytes());
        bytes.extend_from_slice(trailing);
        if trailing.len() % 2 == 1 {
            bytes.push(0);
        }
        let riff_size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.wav");
        std::fs::write(&path, &bytes).unwrap();

        let full = RiffFile::read(&path).unwrap();
        let scan = RiffFile::read_without_data(&path).unwrap();

        let full_ids: Vec<[u8; 4]> = full.chunks.iter().map(|c| c.id).collect();
        let scan_ids: Vec<[u8; 4]> = scan.chunks.iter().map(|c| c.id).collect();
        assert_eq!(scan_ids, full_ids);
        assert_eq!(scan.data_len().unwrap(), 5);
        // Verify data_offset points to the exact start of the PCM payload even
        // after an odd-length preceding chunk (`bext` of 3 bytes + 1 pad byte).
        let data_offset = scan.data_offset().unwrap() as usize;
        assert_eq!(&bytes[data_offset..data_offset + 5], &[1, 2, 3, 4, 5]);
        assert_eq!(
            scan.chunks
                .iter()
                .find(|c| &c.id == b"bext")
                .unwrap()
                .payload,
            b"abc"
        );
        assert_eq!(
            scan.chunks
                .iter()
                .find(|c| &c.id == b"id3 ")
                .unwrap()
                .payload,
            trailing
        );
        assert!(
            scan.chunks
                .iter()
                .find(|c| &c.id == ID_DATA)
                .unwrap()
                .payload
                .is_empty(),
            "data payload must not be allocated during metadata scan"
        );
    }

    #[test]
    fn read_without_data_rejects_truncated_data_chunk() {
        let mut bytes = make_fixture(&[0_u8; 100], &[]);
        bytes.truncate(bytes.len() - 20);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trunc.wav");
        std::fs::write(&path, &bytes).unwrap();

        let err = RiffFile::read_without_data(&path).unwrap_err();
        assert!(matches!(err, AppError::Io(_)));
    }

    #[test]
    fn emit_with_data_replaces_only_first_data_chunk() {
        let first_pcm: Vec<u8> = [1_i16, 2_i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let second_pcm: Vec<u8> = [3_i16, 4_i16, 5_i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let junk = b"ODD-JUNK!".to_vec(); // 9 bytes (odd length) exercises pad-byte size math.
        let skeleton = RiffFile {
            chunks: vec![
                Chunk {
                    id: *ID_FMT,
                    payload: vec![
                        0x01, 0x00, 0x01, 0x00, 0x44, 0xAC, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00,
                        0x02, 0x00, 0x10, 0x00,
                    ],
                },
                Chunk {
                    id: *ID_DATA,
                    payload: Vec::new(),
                },
                Chunk {
                    id: *b"JUNK",
                    payload: junk.clone(),
                },
                Chunk {
                    id: *ID_DATA,
                    payload: second_pcm.clone(),
                },
            ],
        };

        let mut emitted = Vec::new();
        skeleton
            .emit_with_data(&first_pcm, &mut emitted)
            .expect("emit_with_data");

        let declared_riff_size = LittleEndian::read_u32(&emitted[4..8]) as usize;
        assert_eq!(
            declared_riff_size + 8,
            emitted.len(),
            "RIFF envelope size must match actual emitted byte length"
        );

        let mut cursor = std::io::Cursor::new(&emitted);
        let parsed = RiffFile::parse(&mut cursor).expect("reparse emitted WAV");
        assert_eq!(parsed.chunks.len(), 4);
        assert_eq!(&parsed.chunks[1].id, ID_DATA);
        assert_eq!(parsed.chunks[1].payload, first_pcm);
        assert_eq!(&parsed.chunks[2].id, b"JUNK");
        assert_eq!(parsed.chunks[2].payload, junk);
        assert_eq!(&parsed.chunks[3].id, ID_DATA);
        assert_eq!(
            parsed.chunks[3].payload, second_pcm,
            "subsequent data chunks must not be overwritten by the first data payload"
        );
    }

    #[test]
    fn parse_audio_layout_skips_large_ancillary_junk_chunks_with_o1_reads() {
        struct CountingCursor<'a> {
            inner: std::io::Cursor<&'a [u8]>,
            bytes_read: u64,
        }
        impl Read for CountingCursor<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.bytes_read += n as u64;
                Ok(n)
            }
        }
        impl Seek for CountingCursor<'_> {
            fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        // Build a valid WAV containing an 8 MiB JUNK chunk before `data` and a 1 MiB PAD chunk after `data`.
        let pcm = [0x12_u8, 0x34, 0x56, 0x78].repeat(1_024);
        let big_junk = vec![0xAA_u8; 8 * 1024 * 1024];
        let mut bytes = make_fixture(&pcm, &[(b"JUNK", &big_junk)]);
        let pad_chunk = vec![0xBB_u8; 1024 * 1024];
        bytes.extend_from_slice(b"PAD ");
        bytes.extend_from_slice(&(pad_chunk.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&pad_chunk);
        let riff_size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());

        let mut reader = CountingCursor {
            inner: std::io::Cursor::new(&bytes),
            bytes_read: 0,
        };
        let layout = RiffFile::parse_audio_layout(&mut reader, bytes.len() as u64)
            .expect("parse_audio_layout must succeed with 8 MiB JUNK");
        assert_eq!(layout.fmt.sample_rate, 44_100);
        assert_eq!(layout.fmt.channels, 1);
        assert_eq!(layout.data_len, pcm.len() as u64);
        assert_eq!(
            &bytes[layout.data_offset as usize..(layout.data_offset + layout.data_len) as usize],
            pcm.as_slice()
        );
        // Header (12) + 4 chunk headers (32) + fmt payload (16) = 60 bytes read total (never touches 8 MiB JUNK!).
        assert!(
            reader.bytes_read <= 128,
            "parse_audio_layout read {} bytes instead of skipping JUNK/PAD/data",
            reader.bytes_read
        );

        // Truncated ancillary chunk must still be rejected as UnexpectedEof.
        let truncated = &bytes[..bytes.len() - 64];
        let mut trunc_cursor = std::io::Cursor::new(truncated);
        let err = RiffFile::parse_audio_layout(&mut trunc_cursor, truncated.len() as u64)
            .expect_err("truncated PAD chunk must fail");
        assert!(matches!(err, AppError::Io(_)));
    }
}
