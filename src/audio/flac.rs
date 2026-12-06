//! Lossless FLAC export via pure-Rust [`flacenc`] (Apache-2.0) with optional
//! `VORBIS_COMMENT`, native `PICTURE`, and `PADDING` metadata blocks via `lofty`.
//!
//! Design constraints (design doc §2.4 D & §3.2):
//!
//! - **Strict losslessness**: only 8-, 16-, and 24-bit integer PCM WAV streams
//!   (including `WAVE_FORMAT_EXTENSIBLE` with the PCM SubFormat GUID) are
//!   accepted. 32-bit integer PCM, 32-bit IEEE float, and 64-bit IEEE float
//!   exceed FLAC's 24-bit integer sample ceiling and are explicitly rejected
//!   with [`AppError::UnsupportedFormat`] rather than silently quantized.
//! - **No silent resampling**: sample rates up to 96 kHz (matching `flacenc`
//!   0.5's verified ceiling) and 1..=8 channels are encoded verbatim.
//! - **Streaming input**: [`PcmSliceSource`] feeds blocks directly from the
//!   RIFF `data` payload without duplicating the entire clip into a heap
//!   `Vec<i32>`.
//! - **Metadata & padding**: when canonical metadata or artwork is present,
//!   [`write_to_flac_bytes`] attaches `VORBIS_COMMENT`, native `PICTURE`
//!   blocks (type 6), and `PADDING` (default 4096 B). When no tags are
//!   written, a standalone `PADDING` block is still appended so subsequent
//!   direct metadata edits remain fast.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr as _, Frame, MetadataBlockData, Stream};
use flacenc::config;
use flacenc::constant::MAX_CHANNELS;
use flacenc::error::{SourceError, Verified, Verify as _};
use flacenc::source::{Context, Fill, FrameBuf, Source};

use super::riff::FmtInfo;
use crate::error::{AppError, AppResult};
use crate::metadata::codec::flac::write_to_flac_bytes;
use crate::metadata::codec::vorbis::{has_any_text_fields, has_valid_vorbis_text_fields};
use crate::metadata::model::{MetadataWriteOptions, TrackMetadata};

/// Maximum sample rate accepted by `flacenc` 0.5 without resampling.
pub const FLAC_MAX_SAMPLE_RATE: u32 = 96_000;
/// Maximum channel count supported by the FLAC bitstream specification.
pub const FLAC_MAX_CHANNELS: u16 = MAX_CHANNELS as u16;
/// FLAC metadata block type 1 (`PADDING`, RFC 9639 §8.3).
const FLAC_BLOCK_TYPE_PADDING: u8 = 1;
/// Maximum payload length representable in a 24-bit FLAC metadata block header.
const FLAC_MAX_BLOCK_LEN: u32 = 0x00FF_FFFF;

/// Result of raw PCM → FLAC encoding (without Vorbis Comment / artwork tags).
#[derive(Debug)]
pub struct FlacEncodeResult {
    pub bytes: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

/// Result of PCM → FLAC encoding with optional `VORBIS_COMMENT` / native
/// `PICTURE` metadata injection.
#[derive(Debug)]
pub struct FlacMetadataEncodeResult {
    pub bytes: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub metadata_written: bool,
    pub artwork_embedded: bool,
    pub c2pa_removed: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct FlacPcmLayout {
    channels: usize,
    bits_per_sample: usize,
    bytes_per_sample: usize,
    sample_rate: usize,
    total_frames: usize,
}

/// Validates that `fmt` and `data` represent a lossless integer PCM stream
/// encodable by `flacenc` without quantization or resampling.
fn validate_flac_format(data: &[u8], fmt: &FmtInfo) -> AppResult<FlacPcmLayout> {
    match fmt.effective_tag() {
        FmtInfo::TAG_PCM => {}
        FmtInfo::TAG_IEEE_FLOAT => {
            return Err(AppError::UnsupportedFormat(format!(
                "FLAC lossless export does not support {}-bit IEEE float WAV; only 8/16/24-bit integer PCM is supported without silent quantization",
                fmt.bits_per_sample
            )));
        }
        other => {
            return Err(AppError::UnsupportedFormat(format!(
                "FLAC lossless export supports integer PCM WAV only (format tag 0x{other:04x} is unsupported)"
            )));
        }
    }

    match fmt.bits_per_sample {
        8 | 16 | 24 => {}
        32 => {
            return Err(AppError::UnsupportedFormat(
                "FLAC lossless export supports up to 24-bit integer PCM; 32-bit integer PCM WAV is rejected to avoid silent quantization loss".into(),
            ));
        }
        other => {
            return Err(AppError::UnsupportedFormat(format!(
                "FLAC lossless export supports 8/16/24-bit integer PCM only; input is {other}-bit"
            )));
        }
    }

    if !(1..=FLAC_MAX_CHANNELS).contains(&fmt.channels) {
        return Err(AppError::UnsupportedFormat(format!(
            "FLAC export supports 1..={FLAC_MAX_CHANNELS} channels; input has {} channels",
            fmt.channels
        )));
    }
    if fmt.sample_rate == 0 || fmt.sample_rate > FLAC_MAX_SAMPLE_RATE {
        return Err(AppError::UnsupportedFormat(format!(
            "FLAC export supports sample rates up to {FLAC_MAX_SAMPLE_RATE} Hz without resampling; input is {} Hz",
            fmt.sample_rate
        )));
    }

    let bytes_per_sample = usize::from(fmt.bits_per_sample / 8);
    let channels = usize::from(fmt.channels);
    let expected_frame_bytes = channels.checked_mul(bytes_per_sample).ok_or_else(|| {
        AppError::UnsupportedFormat("PCM frame byte size overflows platform address space".into())
    })?;
    if fmt.frame_bytes() != expected_frame_bytes {
        return Err(AppError::UnsupportedFormat(format!(
            "WAV block_align ({}) does not match {} ch × {} bytes/sample ({})",
            fmt.block_align, fmt.channels, bytes_per_sample, expected_frame_bytes
        )));
    }
    if !data.len().is_multiple_of(expected_frame_bytes) {
        return Err(AppError::UnsupportedFormat(
            "PCM data length is not a multiple of the frame size".into(),
        ));
    }

    Ok(FlacPcmLayout {
        channels,
        bits_per_sample: usize::from(fmt.bits_per_sample),
        bytes_per_sample,
        sample_rate: fmt.sample_rate as usize,
        total_frames: data.len() / expected_frame_bytes,
    })
}

/// Zero-copy streaming [`Source`] over an interleaved WAV PCM `data` slice.
///
/// - For 16-bit and 24-bit PCM, WAV uses signed little-endian samples matching
///   FLAC's MD5 and `fill_le_bytes` convention directly.
/// - For 8-bit PCM, WAV uses unsigned offset-binary (`0..=255`, zero = `0x80`),
///   which is converted bijectively to FLAC's signed two's-complement 8-bit
///   samples (`-128..=127`) per block into a bounded scratch buffer.
struct PcmSliceSource<'a> {
    data: &'a [u8],
    layout: FlacPcmLayout,
    offset_frames: usize,
    scratch_i32: Vec<i32>,
}

impl<'a> PcmSliceSource<'a> {
    fn new(data: &'a [u8], layout: FlacPcmLayout) -> Self {
        Self {
            data,
            layout,
            offset_frames: 0,
            scratch_i32: Vec::new(),
        }
    }
}

impl Source for PcmSliceSource<'_> {
    fn channels(&self) -> usize {
        self.layout.channels
    }

    fn bits_per_sample(&self) -> usize {
        self.layout.bits_per_sample
    }

    fn sample_rate(&self) -> usize {
        self.layout.sample_rate
    }

    fn read_samples<F: Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, SourceError> {
        let remaining = self.layout.total_frames.saturating_sub(self.offset_frames);
        let to_read = remaining.min(block_size);
        if to_read == 0 {
            return Ok(0);
        }

        let frame_bytes = self.layout.channels * self.layout.bytes_per_sample;
        let start = self.offset_frames * frame_bytes;
        let end = start + to_read * frame_bytes;
        let chunk = &self.data[start..end];

        if self.layout.bytes_per_sample == 1 {
            self.scratch_i32.clear();
            self.scratch_i32.reserve(chunk.len());
            self.scratch_i32
                .extend(chunk.iter().map(|&b| i32::from(b) - 128));
            dest.fill_interleaved(&self.scratch_i32)?;
        } else {
            dest.fill_le_bytes(chunk, self.layout.bytes_per_sample)?;
        }

        self.offset_frames += to_read;
        Ok(to_read)
    }

    fn len_hint(&self) -> Option<usize> {
        Some(self.layout.total_frames)
    }
}

/// Minimum block count before spawning scoped worker threads for parallel FLAC
/// frame encoding; tiny clips avoid thread-spawn overhead.
const PARALLEL_FLAC_MIN_BLOCKS: usize = 4;
/// Upper bound on concurrent frame-encoding threads per FLAC job.
const PARALLEL_FLAC_MAX_WORKERS: usize = 16;
/// Bare `fLaC` magic (4) + last `STREAMINFO` header (4) + payload (34) emitted
/// when `standalone_padding_bytes == 0`.
const FLAC_BARE_STREAMINFO_PREFIX: [u8; 8] = [b'f', b'L', b'a', b'C', 0x80, 0x00, 0x00, 0x22];
const FLAC_BARE_HEADER_LEN: usize = 42;

fn fill_framebuf_from_pcm(
    framebuf: &mut FrameBuf,
    chunk: &[u8],
    bytes_per_sample: usize,
    scratch_i32: &mut Vec<i32>,
) -> AppResult<()> {
    if bytes_per_sample == 1 {
        scratch_i32.clear();
        scratch_i32.reserve(chunk.len());
        scratch_i32.extend(chunk.iter().map(|&b| i32::from(b) - 128));
        framebuf
            .fill_interleaved(scratch_i32)
            .map_err(|err| AppError::FlacEncode(err.to_string()))?;
    } else {
        framebuf
            .fill_le_bytes(chunk, bytes_per_sample)
            .map_err(|err| AppError::FlacEncode(err.to_string()))?;
    }
    Ok(())
}

fn compute_pcm_md5(data: &[u8], layout: FlacPcmLayout) -> AppResult<[u8; 16]> {
    let mut context = Context::new(layout.bits_per_sample, layout.channels);
    if layout.bytes_per_sample == 1 {
        // WAV 8-bit unsigned offset-binary maps bijectively to FLAC signed
        // two's-complement 8-bit by flipping the sign bit (`b ^ 0x80`).
        let mut scratch = Vec::with_capacity(data.len().min(64 * 1024));
        for chunk in data.chunks(64 * 1024) {
            scratch.clear();
            scratch.extend(chunk.iter().map(|&b| b ^ 0x80));
            context
                .fill_le_bytes(&scratch, 1)
                .map_err(|err| AppError::FlacEncode(err.to_string()))?;
        }
    } else if !data.is_empty() {
        context
            .fill_le_bytes(data, layout.bytes_per_sample)
            .map_err(|err| AppError::FlacEncode(err.to_string()))?;
    }
    Ok(context.md5_digest())
}

trait FlacWorkerSpawner {
    fn spawn_worker<'scope, 'env, F, T>(
        &mut self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        idx: usize,
        f: F,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope;
}

struct OsThreadSpawner;

impl FlacWorkerSpawner for OsThreadSpawner {
    fn spawn_worker<'scope, 'env, F, T>(
        &mut self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        idx: usize,
        f: F,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        std::thread::Builder::new()
            .name(format!("flac-encode-{idx}"))
            .spawn_scoped(scope, f)
    }
}

/// Encodes fixed-size FLAC blocks in parallel across scoped OS threads using
/// `flacenc::encode_fixed_size_frame`, producing a bitstream 100% bit-exact
/// identical to [`flacenc::encode_with_fixed_block_size`].
fn encode_stream_parallel(
    encoder_config: &Verified<config::Encoder>,
    data: &[u8],
    layout: FlacPcmLayout,
    block_size: usize,
    workers: usize,
) -> AppResult<Stream> {
    encode_stream_parallel_with(
        encoder_config,
        data,
        layout,
        block_size,
        workers,
        &mut OsThreadSpawner,
    )
}

fn encode_stream_parallel_with<S: FlacWorkerSpawner>(
    encoder_config: &Verified<config::Encoder>,
    data: &[u8],
    layout: FlacPcmLayout,
    block_size: usize,
    workers: usize,
    spawner: &mut S,
) -> AppResult<Stream> {
    let mut stream = Stream::new(layout.sample_rate, layout.channels, layout.bits_per_sample)
        .map_err(|err| AppError::FlacEncode(err.to_string()))?;
    stream
        .stream_info_mut()
        .set_block_sizes(block_size, block_size)
        .map_err(|err| AppError::FlacEncode(err.to_string()))?;
    let stream_info = stream.stream_info().clone();

    let total_blocks = layout.total_frames.div_ceil(block_size);
    let frame_bytes = layout.channels * layout.bytes_per_sample;
    let next_block = AtomicUsize::new(0);

    type WorkerFrames = AppResult<Vec<(usize, Frame)>>;
    let (spawn_err, md5_res, worker_results): (
        Option<std::io::Error>,
        Option<AppResult<[u8; 16]>>,
        Vec<WorkerFrames>,
    ) = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let mut spawn_err = None;
        for idx in 0..workers {
            let next_block = &next_block;
            let stream_info = &stream_info;
            match spawner.spawn_worker(scope, idx, move || -> AppResult<Vec<(usize, Frame)>> {
                let mut framebuf = FrameBuf::with_size(layout.channels, block_size)
                    .map_err(|err| AppError::FlacEncode(err.to_string()))?;
                let mut scratch_i32 = Vec::new();
                let mut local_frames = Vec::new();
                const CLAIM_BATCH: usize = 2;

                loop {
                    let batch_start = next_block.fetch_add(CLAIM_BATCH, Ordering::Relaxed);
                    if batch_start >= total_blocks {
                        break;
                    }
                    let batch_end = (batch_start + CLAIM_BATCH).min(total_blocks);
                    for block_idx in batch_start..batch_end {
                        let start_frame = block_idx * block_size;
                        let end_frame = (start_frame + block_size).min(layout.total_frames);
                        let chunk = &data[start_frame * frame_bytes..end_frame * frame_bytes];
                        fill_framebuf_from_pcm(
                            &mut framebuf,
                            chunk,
                            layout.bytes_per_sample,
                            &mut scratch_i32,
                        )?;
                        let frame = flacenc::encode_fixed_size_frame(
                            encoder_config,
                            &framebuf,
                            block_idx,
                            stream_info,
                        )
                        .map_err(|err| AppError::FlacEncode(err.to_string()))?;
                        local_frames.push((block_idx, frame));
                    }
                }
                Ok(local_frames)
            }) {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    // Stop already-spawned workers after their current batch rather
                    // than panicking (which would abort under `panic = "abort"`).
                    next_block.store(total_blocks, Ordering::Relaxed);
                    spawn_err = Some(err);
                    break;
                }
            }
        }

        // Overlap linear MD5 hashing with parallel frame encoding unless spawning failed.
        let md5 = if spawn_err.is_none() {
            Some(compute_pcm_md5(data, layout))
        } else {
            None
        };
        let mut collected = Vec::with_capacity(handles.len());
        for handle in handles {
            collected.push(
                handle
                    .join()
                    .unwrap_or_else(|_| Err(AppError::FlacEncode("FLAC worker panicked".into()))),
            );
        }
        (spawn_err, md5, collected)
    });

    if let Some(err) = spawn_err {
        return Err(AppError::FlacEncode(format!(
            "failed to spawn FLAC worker thread: {err}"
        )));
    }

    let md5 = md5_res.expect("MD5 computed when all workers spawned")?;
    let mut ordered_frames: Vec<Option<Frame>> = (0..total_blocks).map(|_| None).collect();
    for worker_res in worker_results {
        for (idx, frame) in worker_res? {
            ordered_frames[idx] = Some(frame);
        }
    }
    for frame in ordered_frames {
        let frame =
            frame.ok_or_else(|| AppError::FlacEncode("missing encoded FLAC frame".into()))?;
        stream.add_frame(frame);
    }

    stream.stream_info_mut().set_md5_digest(&md5);
    stream
        .stream_info_mut()
        .set_total_samples(layout.total_frames);
    Ok(stream)
}

fn encode_stream_bytes(
    data: &[u8],
    fmt: &FmtInfo,
    standalone_padding_bytes: u32,
) -> AppResult<FlacEncodeResult> {
    let layout = validate_flac_format(data, fmt)?;
    let encoder_config = config::Encoder::default()
        .into_verified()
        .map_err(|(_, err)| AppError::FlacEncode(format!("invalid encoder config: {err}")))?;

    let block_size = encoder_config.block_size;
    let total_blocks = layout.total_frames.div_ceil(block_size);
    let workers = if total_blocks >= PARALLEL_FLAC_MIN_BLOCKS {
        std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1)
            .min(total_blocks / 2)
            .clamp(1, PARALLEL_FLAC_MAX_WORKERS)
    } else {
        1
    };

    let mut stream = if workers >= 2 {
        encode_stream_parallel(&encoder_config, data, layout, block_size, workers)?
    } else {
        let source = PcmSliceSource::new(data, layout);
        flacenc::encode_with_fixed_block_size(&encoder_config, source, block_size)
            .map_err(|err| AppError::FlacEncode(err.to_string()))?
    };

    let padding_len = standalone_padding_bytes.min(FLAC_MAX_BLOCK_LEN) as usize;
    if padding_len > 0 {
        let pad_block =
            MetadataBlockData::new_unknown(FLAC_BLOCK_TYPE_PADDING, &vec![0_u8; padding_len])
                .map_err(|err| AppError::FlacEncode(format!("invalid padding block: {err}")))?;
        stream.add_metadata_block(pad_block);
    }

    let mut sink = ByteSink::with_capacity(stream.count_bits());
    stream
        .write(&mut sink)
        .map_err(|err| AppError::FlacEncode(format!("bitstream write failed: {err}")))?;
    let mut bytes = sink.into_inner();

    // RFC 9639 §8.2: when a stream contains zero audio frames, flacenc leaves
    // `min_frame_size` at its sentinel `u32::MAX` (written as 0xFFFFFF) while
    // `max_frame_size` is 0. Normalize both 24-bit fields (bytes 12..18 right
    // after `fLaC` + 4-byte STREAMINFO header + 4-byte min/max block sizes)
    // to 0 ("unknown / none") so strict decoders accept 0-frame streams.
    if layout.total_frames == 0 && bytes.len() >= 18 {
        bytes[12..18].fill(0);
    }

    Ok(FlacEncodeResult {
        bytes,
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        bits_per_sample: fmt.bits_per_sample,
    })
}

/// Encodes an integer PCM WAV `data` payload losslessly to FLAC bytes (with a
/// standard 4096-byte `PADDING` block and no Vorbis Comment / picture tags).
pub fn encode_pcm_chunk_to_flac(data: &[u8], fmt: &FmtInfo) -> AppResult<FlacEncodeResult> {
    encode_stream_bytes(
        data,
        fmt,
        MetadataWriteOptions::default().flac_padding_bytes,
    )
}

/// Encodes an integer PCM WAV `data` payload losslessly to FLAC and optionally
/// writes `VORBIS_COMMENT`, native `PICTURE` blocks, and `PADDING` via `lofty`.
///
/// When `metadata` is `None` or contains neither text fields nor pictures,
/// `VORBIS_COMMENT` / `PICTURE` blocks are omitted (only `STREAMINFO` +
/// `PADDING` are emitted) and `metadata_written` is `false`.
pub fn encode_pcm_chunk_to_flac_with_metadata(
    data: &[u8],
    fmt: &FmtInfo,
    metadata: Option<&TrackMetadata>,
    write_options: &MetadataWriteOptions,
) -> AppResult<FlacMetadataEncodeResult> {
    let Some(meta) = metadata else {
        let encoded = encode_stream_bytes(data, fmt, write_options.flac_padding_bytes)?;
        return Ok(FlacMetadataEncodeResult {
            bytes: encoded.bytes,
            sample_rate: encoded.sample_rate,
            channels: encoded.channels,
            bits_per_sample: encoded.bits_per_sample,
            metadata_written: false,
            artwork_embedded: false,
            c2pa_removed: Vec::new(),
            warnings: Vec::new(),
        });
    };

    let has_any_text = has_any_text_fields(meta);
    let has_valid_text = has_valid_vorbis_text_fields(meta);
    let has_pictures = meta.pictures.iter().any(|pic| pic.raw_bytes.is_some());

    if !has_any_text && !has_pictures {
        let encoded = encode_stream_bytes(data, fmt, write_options.flac_padding_bytes)?;
        return Ok(FlacMetadataEncodeResult {
            bytes: encoded.bytes,
            sample_rate: encoded.sample_rate,
            channels: encoded.channels,
            bits_per_sample: encoded.bits_per_sample,
            metadata_written: false,
            artwork_embedded: false,
            c2pa_removed: Vec::new(),
            warnings: Vec::new(),
        });
    }

    // Skip standalone padding here because `write_to_flac_bytes` writes the
    // configured `PADDING` block alongside `VORBIS_COMMENT` and `PICTURE`.
    let encoded = encode_stream_bytes(data, fmt, 0)?;
    // When `encode_stream_bytes(..., 0)` emits the bare 42-byte `fLaC` +
    // `STREAMINFO` header followed by raw audio frames (no SEEKTABLE), rewrite
    // only the 42-byte header through `lofty` and splice the raw audio frames
    // directly behind it so multi-MB audio payloads are not re-shifted in memory.
    let (bytes, outcome) = if encoded.bytes.len() >= FLAC_BARE_HEADER_LEN
        && encoded.bytes[..8] == FLAC_BARE_STREAMINFO_PREFIX
    {
        let (header, outcome) = write_to_flac_bytes(
            encoded.bytes[..FLAC_BARE_HEADER_LEN].to_vec(),
            meta,
            write_options,
        )?;
        let audio_frames = &encoded.bytes[FLAC_BARE_HEADER_LEN..];
        let mut combined = Vec::with_capacity(header.len() + audio_frames.len());
        combined.extend_from_slice(&header);
        combined.extend_from_slice(audio_frames);
        (combined, outcome)
    } else {
        write_to_flac_bytes(encoded.bytes, meta, write_options)?
    };
    let artwork_embedded = has_pictures;
    let metadata_written = has_valid_text || artwork_embedded;

    Ok(FlacMetadataEncodeResult {
        bytes,
        sample_rate: encoded.sample_rate,
        channels: encoded.channels,
        bits_per_sample: encoded.bits_per_sample,
        metadata_written,
        artwork_embedded,
        c2pa_removed: outcome.c2pa_removed,
        warnings: outcome.warnings,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;

    use super::*;
    use crate::audio::c2pa::tests::{clean_png, png_with_c2pa};
    use crate::metadata::artwork::picture_slot_from_embedded;
    use crate::metadata::codec::flac as flac_codec;
    use crate::metadata::model::PictureKind;

    fn make_pcm_fmt(sample_rate: u32, channels: u16, bits_per_sample: u16) -> FmtInfo {
        let block_align = channels * (bits_per_sample / 8);
        FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels,
            sample_rate,
            byte_rate: sample_rate * u32::from(block_align),
            block_align,
            bits_per_sample,
            sub_format_tag: None,
        }
    }

    fn decode_all_samples_claxon(bytes: &[u8]) -> (claxon::metadata::StreamInfo, Vec<i32>) {
        let mut reader = claxon::FlacReader::new(Cursor::new(bytes)).expect("valid FLAC stream");
        let info = reader.streaminfo();
        let samples: Vec<i32> = reader
            .samples()
            .map(|res| res.expect("lossless sample decode"))
            .collect();
        (info, samples)
    }

    #[test]
    fn lossless_round_trip_16bit_stereo_44100_matches_every_sample_and_md5() {
        let fmt = make_pcm_fmt(44_100, 2, 16);
        let frames = 10_000_usize;
        let mut expected = Vec::with_capacity(frames * 2);
        let mut pcm = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let l = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 24_000.0) as i16;
            let r = ((i as f32 * 660.0 * std::f32::consts::TAU / 44_100.0).cos() * 18_000.0) as i16;
            expected.push(i32::from(l));
            expected.push(i32::from(r));
            pcm.extend_from_slice(&l.to_le_bytes());
            pcm.extend_from_slice(&r.to_le_bytes());
        }

        let res = encode_pcm_chunk_to_flac(&pcm, &fmt).expect("encode 16-bit FLAC");
        assert_eq!(&res.bytes[..4], b"fLaC");
        assert_eq!(res.sample_rate, 44_100);
        assert_eq!(res.channels, 2);
        assert_eq!(res.bits_per_sample, 16);
        assert!(res.bytes.len() < pcm.len(), "FLAC should compress sine PCM");

        let (info, decoded) = decode_all_samples_claxon(&res.bytes);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.samples, Some(frames as u64));
        assert_ne!(info.md5sum, [0_u8; 16], "STREAMINFO MD5 must be populated");
        assert_eq!(decoded, expected, "every decoded 16-bit sample must match");
    }

    #[test]
    fn lossless_round_trip_24bit_96khz_and_extensible_pcm_match_every_sample() {
        let mut fmt = make_pcm_fmt(96_000, 2, 24);
        fmt.format_tag = FmtInfo::TAG_EXTENSIBLE;
        fmt.sub_format_tag = Some(FmtInfo::TAG_PCM);

        let frames = 6_000_usize;
        let mut expected = Vec::with_capacity(frames * 2);
        let mut pcm = Vec::with_capacity(frames * 6);
        for i in 0..frames {
            // Exercise full signed 24-bit dynamic range including negative extremes.
            let l: i32 = match i % 4 {
                0 => 8_388_607,  // +2^23 - 1
                1 => -8_388_608, // -2^23
                _ => {
                    ((i as f64 * 1000.0 * std::f64::consts::TAU / 96_000.0).sin() * 7_000_000.0)
                        as i32
                }
            };
            let r: i32 = -l / 2;
            expected.push(l);
            expected.push(r);
            pcm.extend_from_slice(&l.to_le_bytes()[..3]);
            pcm.extend_from_slice(&r.to_le_bytes()[..3]);
        }

        let res = encode_pcm_chunk_to_flac(&pcm, &fmt).expect("encode 24-bit 96 kHz FLAC");
        let (info, decoded) = decode_all_samples_claxon(&res.bytes);
        assert_eq!(info.sample_rate, 96_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, 24);
        assert_eq!(info.samples, Some(frames as u64));
        assert_eq!(decoded, expected, "every decoded 24-bit sample must match");
    }

    #[test]
    fn lossless_round_trip_8bit_unsigned_wav_maps_bijectively_to_signed_flac() {
        let fmt = make_pcm_fmt(22_050, 1, 8);
        // Include all 256 byte values (0x00 -> -128, 0x80 -> 0, 0xFF -> +127).
        let pcm: Vec<u8> = (0..512).map(|i| (i % 256) as u8).collect();
        let expected: Vec<i32> = pcm.iter().map(|&b| i32::from(b) - 128).collect();

        let res = encode_pcm_chunk_to_flac(&pcm, &fmt).expect("encode 8-bit FLAC");
        let (info, decoded) = decode_all_samples_claxon(&res.bytes);
        assert_eq!(info.sample_rate, 22_050);
        assert_eq!(info.channels, 1);
        assert_eq!(info.bits_per_sample, 8);
        assert_eq!(info.samples, Some(512));
        assert_eq!(decoded, expected);
    }

    #[test]
    fn supports_multichannel_up_to_8_channels_and_zero_frame_streams() {
        // 6-channel 5.1 surround PCM16
        let fmt_6ch = make_pcm_fmt(48_000, 6, 16);
        let frames = 256_usize;
        let mut expected = Vec::with_capacity(frames * 6);
        let mut pcm = Vec::with_capacity(frames * 12);
        for f in 0..frames {
            for ch in 0..6_i16 {
                let sample = (f as i16).wrapping_mul(37) + ch * 1000 - 3000;
                expected.push(i32::from(sample));
                pcm.extend_from_slice(&sample.to_le_bytes());
            }
        }
        let res = encode_pcm_chunk_to_flac(&pcm, &fmt_6ch).expect("encode 6ch FLAC");
        let (info, decoded) = decode_all_samples_claxon(&res.bytes);
        assert_eq!(info.channels, 6);
        assert_eq!(decoded, expected);

        // 0-frame empty stream must not panic and must parse cleanly in claxon & lofty.
        let fmt_empty = make_pcm_fmt(48_000, 2, 16);
        let empty = encode_pcm_chunk_to_flac(&[], &fmt_empty).expect("encode empty FLAC");
        let (empty_info, empty_samples) = decode_all_samples_claxon(&empty.bytes);
        // RFC 9639 §8.2: total_samples == 0 in STREAMINFO is decoded by claxon as None.
        assert_eq!(empty_info.samples, None);
        assert_eq!(empty_info.min_frame_size, None);
        assert_eq!(empty_info.max_frame_size, None);
        assert!(empty_samples.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let empty_path = dir.path().join("empty.flac");
        std::fs::write(&empty_path, &empty.bytes).unwrap();
        let snap = flac_codec::read_path(&empty_path).expect("lofty reads empty FLAC");
        assert_eq!(snap.audio_info.sample_rate, Some(48_000));
        assert_eq!(snap.audio_info.channels, Some(2));
        assert_eq!(snap.audio_info.bits_per_sample, Some(16));
        assert!(snap.metadata.is_empty());
        assert_eq!(scan_flac_block_types(&empty.bytes), vec![0, 1]);
    }

    #[test]
    fn rejects_float_32bit_pcm_excessive_rate_channels_and_misaligned_frames() {
        let cases = [
            (
                "32-bit float",
                FmtInfo {
                    format_tag: FmtInfo::TAG_IEEE_FLOAT,
                    channels: 2,
                    sample_rate: 48_000,
                    byte_rate: 48_000 * 8,
                    block_align: 8,
                    bits_per_sample: 32,
                    sub_format_tag: None,
                },
                vec![0_u8; 64],
            ),
            (
                "64-bit float",
                FmtInfo {
                    format_tag: FmtInfo::TAG_IEEE_FLOAT,
                    channels: 2,
                    sample_rate: 48_000,
                    byte_rate: 48_000 * 16,
                    block_align: 16,
                    bits_per_sample: 64,
                    sub_format_tag: None,
                },
                vec![0_u8; 64],
            ),
            (
                "extensible 32-bit float",
                FmtInfo {
                    format_tag: FmtInfo::TAG_EXTENSIBLE,
                    channels: 2,
                    sample_rate: 48_000,
                    byte_rate: 48_000 * 8,
                    block_align: 8,
                    bits_per_sample: 32,
                    sub_format_tag: Some(FmtInfo::TAG_IEEE_FLOAT),
                },
                vec![0_u8; 64],
            ),
            ("32-bit PCM", make_pcm_fmt(48_000, 2, 32), vec![0_u8; 64]),
            ("192 kHz", make_pcm_fmt(192_000, 2, 24), vec![0_u8; 96]),
            ("9 channels", make_pcm_fmt(48_000, 9, 16), vec![0_u8; 180]),
            ("partial frame", make_pcm_fmt(48_000, 2, 16), vec![0_u8; 5]),
        ];

        for (label, fmt, data) in cases {
            let err = encode_pcm_chunk_to_flac(&data, &fmt).unwrap_err();
            assert!(
                matches!(err, AppError::UnsupportedFormat(_)),
                "{label} must fail with UnsupportedFormat, got {err:?}"
            );
            assert!(!err.retryable(), "{label} error must not be retryable");
        }
    }

    #[test]
    fn encodes_with_vorbis_comment_native_picture_padding_and_strips_c2pa() {
        let fmt = make_pcm_fmt(48_000, 2, 16);
        let frames = 2048_usize;
        let mut expected = Vec::with_capacity(frames * 2);
        let mut pcm = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let s =
                ((i as f32 * 523.25 * std::f32::consts::TAU / 48_000.0).sin() * 15_000.0) as i16;
            expected.push(i32::from(s));
            expected.push(i32::from(-s));
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&(-s).to_le_bytes());
        }

        let meta = TrackMetadata {
            title: Some("Lossless Master".to_owned()),
            artist: Some("Nayu".to_owned()),
            album: Some("Winter EP".to_owned()),
            track_number: Some(1),
            track_total: Some(6),
            custom: BTreeMap::from([
                ("MOOD".to_owned(), vec!["Warm".to_owned()]),
                ("BAD=KEY".to_owned(), vec!["Ignored".to_owned()]),
            ]),
            pictures: vec![picture_slot_from_embedded(
                PictureKind::CoverFront,
                Some("image/png"),
                "Cover".to_owned(),
                png_with_c2pa(),
            )],
            ..TrackMetadata::default()
        };

        let opts = MetadataWriteOptions::default();
        let res =
            encode_pcm_chunk_to_flac_with_metadata(&pcm, &fmt, Some(&meta), &opts).expect("encode");
        assert!(res.metadata_written);
        assert!(res.artwork_embedded);
        assert_eq!(res.c2pa_removed, vec!["picture[0]:png_cabx"]);
        assert!(
            !res.warnings.is_empty(),
            "invalid Vorbis key must surface a warning"
        );

        // Verify bit-exact audio survival after lofty metadata injection.
        let (info, decoded) = decode_all_samples_claxon(&res.bytes);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(decoded, expected);

        // Verify metadata blocks (VORBIS_COMMENT, native PICTURE, PADDING) via lofty.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tagged.flac");
        std::fs::write(&path, &res.bytes).unwrap();
        let snap = flac_codec::read_path(&path).unwrap();
        assert_eq!(snap.metadata.title.as_deref(), Some("Lossless Master"));
        assert_eq!(snap.metadata.artist.as_deref(), Some("Nayu"));
        assert_eq!(snap.metadata.album.as_deref(), Some("Winter EP"));
        assert_eq!(snap.metadata.track_number, Some(1));
        assert_eq!(snap.metadata.track_total, Some(6));
        assert_eq!(
            snap.metadata.custom.get("MOOD"),
            Some(&vec!["Warm".to_owned()])
        );
        assert_eq!(snap.metadata.pictures.len(), 1);
        assert_eq!(
            snap.metadata.pictures[0].raw_bytes.as_deref(),
            Some(clean_png().as_slice())
        );
        assert!(!snap.metadata.pictures[0].has_c2pa);
        assert!(snap
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c == "FLAC VORBIS_COMMENT"));
        assert!(snap
            .diagnostics
            .tag_containers
            .iter()
            .any(|c| c == "FLAC PICTURE"));
        assert!(snap.diagnostics.c2pa_locations.is_empty());

        // Verify a PADDING block (block type 1) is present in the FLAC metadata block chain.
        let block_types = scan_flac_block_types(&res.bytes);
        assert!(
            block_types.contains(&1),
            "expected PADDING block (type 1) in {block_types:?}"
        );
        assert!(
            block_types.contains(&4),
            "expected VORBIS_COMMENT block (type 4) in {block_types:?}"
        );
        assert!(
            block_types.contains(&6),
            "expected native PICTURE block (type 6) in {block_types:?}"
        );
    }

    #[test]
    fn none_or_empty_metadata_omits_vorbis_comment_while_keeping_padding() {
        let fmt = make_pcm_fmt(44_100, 1, 16);
        let pcm = vec![0_u8; 4096];
        let opts = MetadataWriteOptions::default();

        for meta in [None, Some(TrackMetadata::default())] {
            let res = encode_pcm_chunk_to_flac_with_metadata(&pcm, &fmt, meta.as_ref(), &opts)
                .expect("encode without metadata");
            assert!(!res.metadata_written);
            assert!(!res.artwork_embedded);
            assert!(res.c2pa_removed.is_empty());
            assert!(res.warnings.is_empty());
            assert_eq!(scan_flac_block_types(&res.bytes), vec![0, 1]);
            let (_, decoded) = decode_all_samples_claxon(&res.bytes);
            assert_eq!(decoded.len(), 2048);
        }
    }

    #[test]
    fn parallel_flac_and_header_splice_match_sequential_bit_exact() {
        // Exercise multiple blocks + a partial final block across 8/16/24-bit PCM.
        let cases = [
            (make_pcm_fmt(48_000, 2, 16), 4096 * 5 + 317),
            (make_pcm_fmt(96_000, 2, 24), 4096 * 4 + 123),
            (make_pcm_fmt(22_050, 1, 8), 4096 * 4 + 77),
        ];
        let cfg = config::Encoder::default().into_verified().unwrap();
        let meta = TrackMetadata {
            title: Some("Parity".to_owned()),
            artist: Some("Tester".to_owned()),
            pictures: vec![picture_slot_from_embedded(
                PictureKind::CoverFront,
                Some("image/png"),
                "Cover".to_owned(),
                clean_png(),
            )],
            ..TrackMetadata::default()
        };
        let opts = MetadataWriteOptions::default();

        for (fmt, frames) in cases {
            let layout = validate_flac_format(&vec![0_u8; frames * fmt.frame_bytes()], &fmt)
                .expect("valid layout");
            let mut pcm = Vec::with_capacity(frames * fmt.frame_bytes());
            for i in 0..frames {
                for ch in 0..usize::from(fmt.channels) {
                    let phase = (i as f64 * (330.0 + ch as f64 * 110.0) * std::f64::consts::TAU
                        / f64::from(fmt.sample_rate))
                    .sin();
                    match fmt.bits_per_sample {
                        8 => pcm.push(((phase * 100.0).round() as i32 + 128) as u8),
                        16 => pcm.extend_from_slice(&((phase * 20_000.0) as i16).to_le_bytes()),
                        24 => {
                            let s = (phase * 5_000_000.0) as i32;
                            pcm.extend_from_slice(&s.to_le_bytes()[..3]);
                        }
                        _ => unreachable!(),
                    }
                }
            }

            let seq_stream = flacenc::encode_with_fixed_block_size(
                &cfg,
                PcmSliceSource::new(&pcm, layout),
                cfg.block_size,
            )
            .expect("sequential flac");
            let mut seq_sink = ByteSink::with_capacity(seq_stream.count_bits());
            seq_stream.write(&mut seq_sink).unwrap();
            let seq_bytes = seq_sink.into_inner();

            let par_stream =
                encode_stream_parallel(&cfg, &pcm, layout, cfg.block_size, 4).expect("parallel");
            let mut par_sink = ByteSink::with_capacity(par_stream.count_bits());
            par_stream.write(&mut par_sink).unwrap();
            let par_bytes = par_sink.into_inner();

            assert_eq!(
                par_bytes, seq_bytes,
                "parallel FLAC bitstream must match sequential byte-for-byte ({} Hz {} ch {}-bit)",
                fmt.sample_rate, fmt.channels, fmt.bits_per_sample
            );

            // Also confirm 42-byte metadata header splice matches full-buffer lofty rewrite.
            let (full_tagged, _) = write_to_flac_bytes(seq_bytes, &meta, &opts).unwrap();
            let spliced_tagged =
                encode_pcm_chunk_to_flac_with_metadata(&pcm, &fmt, Some(&meta), &opts).unwrap();
            assert_eq!(
                spliced_tagged.bytes, full_tagged,
                "spliced FLAC metadata bytes must match full lofty rewrite byte-for-byte"
            );
        }
    }

    #[test]
    fn parallel_flac_returns_flac_encode_error_when_thread_spawn_fails() {
        struct FailingSpawner {
            fail_on_idx: usize,
        }

        impl FlacWorkerSpawner for FailingSpawner {
            fn spawn_worker<'scope, 'env, F, T>(
                &mut self,
                scope: &'scope std::thread::Scope<'scope, 'env>,
                idx: usize,
                f: F,
            ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
            where
                F: FnOnce() -> T + Send + 'scope,
                T: Send + 'scope,
            {
                if idx == self.fail_on_idx {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "simulated OS thread limit",
                    ));
                }
                OsThreadSpawner.spawn_worker(scope, idx, f)
            }
        }

        let fmt = make_pcm_fmt(48_000, 2, 16);
        let frames = 4096 * 6;
        let pcm = vec![0_u8; frames * fmt.frame_bytes()];
        let layout = validate_flac_format(&pcm, &fmt).unwrap();
        let cfg = config::Encoder::default().into_verified().unwrap();

        for fail_on_idx in [0_usize, 2] {
            let mut spawner = FailingSpawner { fail_on_idx };
            let err = match encode_stream_parallel_with(
                &cfg,
                &pcm,
                layout,
                cfg.block_size,
                4,
                &mut spawner,
            ) {
                Ok(_) => panic!("fail_on_idx={fail_on_idx}: expected thread spawn failure"),
                Err(err) => err,
            };
            assert!(
                matches!(err, AppError::FlacEncode(ref msg) if msg.contains("simulated OS thread limit")),
                "fail_on_idx={fail_on_idx}: expected FlacEncode with spawn cause, got {err:?}"
            );
            assert_eq!(err.code(), "flac_encode_error");
            assert_eq!(err.stage(), "encode");
            assert!(err.retryable());
        }
    }

    fn scan_flac_block_types(bytes: &[u8]) -> Vec<u8> {
        assert_eq!(&bytes[..4], b"fLaC");
        let mut pos = 4_usize;
        let mut types = Vec::new();
        while pos + 4 <= bytes.len() {
            let hdr = bytes[pos];
            let is_last = (hdr & 0x80) != 0;
            let block_type = hdr & 0x7F;
            let len = ((usize::from(bytes[pos + 1])) << 16)
                | ((usize::from(bytes[pos + 2])) << 8)
                | usize::from(bytes[pos + 3]);
            types.push(block_type);
            pos += 4 + len;
            if is_last {
                break;
            }
        }
        types
    }
}
