//! MP3 encoding path for the `convert_audio` command.
//!
//! Decodes any supported PCM/float WAV `data` chunk to interleaved f32
//! via [`SampleCodec`], optionally downsamples to 48 kHz through
//! [`rubato::Fft`] when the source exceeds LAME's upper
//! bound, and emits a complete MP3 byte stream (ID3v2.4 header +
//! frames) through [`mp3lame_encoder`].
//!
//! Design notes:
//!
//! - Input shape: `data` chunk bytes + [`FmtInfo`]. Decoding uses the
//!   shared [`SampleCodec`] so 8/16/24/32-bit PCM and 32/64-bit float
//!   all map to the same f32 input for LAME.
//! - Channel support: mono and stereo only. Rejection of 3+ channels
//!   is deliberate — down-mixing has no single correct answer and
//!   silently picking one would surprise users.
//! - Sample rate policy: 8..=48 kHz is fed to LAME as-is; > 48 kHz
//!   is downsampled to 48 kHz (the LAME ceiling). Rates below 8 kHz
//!   are rejected because LAME will not initialize with them.
//! - `unsafe_code` gate: the `Vec::set_len` call after
//!   `encode`/`flush` is the single unsafe hop in the whole crate.
//!   See [`commit_written`] for the safety contract.

#[cfg(test)]
use id3::Tag;
use mp3lame_encoder::{
    max_required_buffer_size, Bitrate, Builder, DualPcm, FlushNoGap, MonoPcm, Quality, VbrMode,
};
use rubato::{audioadapter_buffers::direct::SequentialSliceOfVecs, Fft, FixedSync, Resampler};

#[cfg(test)]
use crate::audio::metadata::encode_tag_to_bytes;
use crate::audio::riff::FmtInfo;
use crate::audio::silence::SampleCodec;
use crate::error::{AppError, AppResult};

/// Bitrate modes supported by the encoder. CBR values are restricted
/// to the LAME-sanctioned allow-list; VBR quality is 0 (best) through
/// 9 (worst) matching LAME's convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp3BitrateMode {
    Cbr(Mp3CbrKbps),
    Vbr(Mp3VbrQuality),
}

/// User-facing CBR bitrate set. Restricted to the eight canonical
/// rates surfaced in the UI (plan `lame-mp3-mp3-mp3-serene-nova.md`),
/// all of which are supported by mp3lame-encoder. Keeping this as an
/// enum rather than a free `u16` makes invalid rates unrepresentable
/// at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp3CbrKbps {
    Kbps32,
    Kbps64,
    Kbps96,
    Kbps128,
    Kbps160,
    Kbps192,
    Kbps256,
    Kbps320,
}

impl Mp3CbrKbps {
    /// The allow-list in UI order.
    pub const ALL: [Self; 8] = [
        Self::Kbps32,
        Self::Kbps64,
        Self::Kbps96,
        Self::Kbps128,
        Self::Kbps160,
        Self::Kbps192,
        Self::Kbps256,
        Self::Kbps320,
    ];

    /// Parse a plain kbps integer into the corresponding variant.
    /// Rejects any rate outside the UI allow-list.
    pub fn from_kbps(kbps: u16) -> AppResult<Self> {
        Ok(match kbps {
            32 => Self::Kbps32,
            64 => Self::Kbps64,
            96 => Self::Kbps96,
            128 => Self::Kbps128,
            160 => Self::Kbps160,
            192 => Self::Kbps192,
            256 => Self::Kbps256,
            320 => Self::Kbps320,
            other => {
                return Err(AppError::Mp3Encode(format!(
                    "invalid CBR bitrate {other} kbps; allowed: 32/64/96/128/160/192/256/320"
                )));
            }
        })
    }

    pub fn as_kbps(self) -> u16 {
        match self {
            Self::Kbps32 => 32,
            Self::Kbps64 => 64,
            Self::Kbps96 => 96,
            Self::Kbps128 => 128,
            Self::Kbps160 => 160,
            Self::Kbps192 => 192,
            Self::Kbps256 => 256,
            Self::Kbps320 => 320,
        }
    }

    fn to_lame_bitrate(self) -> Bitrate {
        match self {
            Self::Kbps32 => Bitrate::Kbps32,
            Self::Kbps64 => Bitrate::Kbps64,
            Self::Kbps96 => Bitrate::Kbps96,
            Self::Kbps128 => Bitrate::Kbps128,
            Self::Kbps160 => Bitrate::Kbps160,
            Self::Kbps192 => Bitrate::Kbps192,
            Self::Kbps256 => Bitrate::Kbps256,
            Self::Kbps320 => Bitrate::Kbps320,
        }
    }
}

/// VBR quality parameter. 0 = best (highest bitrate), 9 = worst
/// (smallest file). Matches LAME's `-V` numeric scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp3VbrQuality(u8);

impl Mp3VbrQuality {
    pub fn new(value: u8) -> AppResult<Self> {
        if value > 9 {
            return Err(AppError::Mp3Encode(format!(
                "VBR quality {value} out of range [0, 9]"
            )));
        }
        Ok(Self(value))
    }

    pub fn value(self) -> u8 {
        self.0
    }

    fn to_lame_quality(self) -> Quality {
        match self.0 {
            0 => Quality::Best,
            1 => Quality::SecondBest,
            2 => Quality::NearBest,
            3 => Quality::VeryNice,
            4 => Quality::Nice,
            5 => Quality::Good,
            6 => Quality::Decent,
            7 => Quality::Ok,
            8 => Quality::SecondWorst,
            _ => Quality::Worst,
        }
    }
}

/// Top-level encoder configuration. The bitrate types only hold allowed
/// values, so the configuration needs no further validation.
#[derive(Debug, Clone, Copy)]
pub struct Mp3Config {
    pub bitrate_mode: Mp3BitrateMode,
}

/// Result of the MP3 encode. The sample-rate flag lets the command
/// layer surface whether LAME saw the original rate or a resampled
/// 48 kHz stream.
#[derive(Debug)]
pub struct Mp3EncodeResult {
    pub bytes: Vec<u8>,
    pub resampled_to_48khz: bool,
    pub metadata_copied: bool,
}

/// LAME's supported sample rate range; outside this band we either
/// downsample (> upper) or reject (< lower).
const LAME_MIN_SAMPLE_RATE: u32 = 8_000;
const LAME_MAX_SAMPLE_RATE: u32 = 48_000;

/// Chunk size for the rubato resampler loop. 1024 is a common default
/// that keeps the internal FFT sizes reasonable.
const RESAMPLE_CHUNK_FRAMES: usize = 1024;

/// Bounded frame chunk size for streaming PCM → LAME encoding when no
/// resampling is needed. Keeps scratch memory to ~128 KiB regardless of clip
/// duration while producing identical LAME frames.
const LAME_STREAM_CHUNK_FRAMES: usize = 16_384;

/// Maximum LAME sample rate exported for sibling encoders (OGG Vorbis).
pub(crate) const MAX_DIRECT_SAMPLE_RATE: u32 = LAME_MAX_SAMPLE_RATE;

/// Encode a RIFF `data` chunk payload to a complete MP3 byte stream.
///
/// The returned bytes concatenate the ID3v2.4 tag (omitted if `id3_tag`
/// has no frames or `include_id3` is false) and the LAME MP3 frames,
/// yielding a self-contained `.mp3` file.
///
/// # Aborts
///
/// LAME's internal `assert()` failures (e.g. invalid channel count)
/// call C `abort()` which bypasses Rust's panic handler. Because the
/// release profile uses `panic = "abort"`, such a failure terminates
/// the process with SIGABRT. The typed bitrate values and the
/// pre-encode validation are the only defensive gates; do not remove
/// the pre-encode validation.
#[cfg(test)]
pub(crate) fn encode_pcm_chunk_to_mp3(
    data_payload: &[u8],
    fmt: &FmtInfo,
    config: &Mp3Config,
    id3_tag: &Tag,
    include_id3: bool,
) -> AppResult<Mp3EncodeResult> {
    let tag_bytes = if include_id3 && id3_tag.frames().next().is_some() {
        Some(encode_tag_to_bytes(id3_tag)?)
    } else {
        None
    };
    encode_pcm_chunk_to_mp3_with_id3_bytes(data_payload, fmt, config, tag_bytes.as_deref())
}

/// Encode a RIFF `data` chunk payload to a complete MP3 byte stream, optionally
/// prepending pre-serialized ID3v2 bytes produced by [`crate::metadata::codec::mp3`].
pub(crate) fn encode_pcm_chunk_to_mp3_with_id3_bytes(
    data_payload: &[u8],
    fmt: &FmtInfo,
    config: &Mp3Config,
    id3_bytes: Option<&[u8]>,
) -> AppResult<Mp3EncodeResult> {
    validate_format(fmt)?;
    let codec = SampleCodec::for_fmt(fmt)?;
    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::UnsupportedFormat(
            "zero-size frame in fmt chunk".into(),
        ));
    }
    if !data_payload.len().is_multiple_of(frame_bytes) {
        return Err(AppError::UnsupportedFormat(
            "PCM data length is not a multiple of the frame size".into(),
        ));
    }

    let prefix = id3_bytes.filter(|bytes| !bytes.is_empty());
    let metadata_copied = prefix.is_some();

    if fmt.sample_rate <= LAME_MAX_SAMPLE_RATE {
        let bytes = lame_encode_streaming(data_payload, fmt, codec, frame_bytes, config, prefix)?;
        Ok(Mp3EncodeResult {
            bytes,
            resampled_to_48khz: false,
            metadata_copied,
        })
    } else {
        let planar = decode_planar(data_payload, fmt)?;
        let (encoded_planar, encode_rate, resampled) = maybe_resample(planar, fmt)?;
        let bytes = lame_encode_planar(&encoded_planar, encode_rate, fmt.channels, config, prefix)?;
        Ok(Mp3EncodeResult {
            bytes,
            resampled_to_48khz: resampled,
            metadata_copied,
        })
    }
}

fn validate_format(fmt: &FmtInfo) -> AppResult<()> {
    if !(1..=2).contains(&fmt.channels) {
        return Err(AppError::UnsupportedFormat(format!(
            "MP3 encoder supports mono/stereo only; input has {} channels",
            fmt.channels
        )));
    }
    if fmt.sample_rate < LAME_MIN_SAMPLE_RATE {
        return Err(AppError::UnsupportedFormat(format!(
            "MP3 encoder requires sample rate >= {LAME_MIN_SAMPLE_RATE} Hz; input is {} Hz",
            fmt.sample_rate
        )));
    }
    Ok(())
}

/// Decodes a validated mono/stereo PCM byte slice into reusable planar `f32`
/// scratch vectors (`left`, and `right` when `channels == 2`).
///
/// Hoisting the codec + channel dispatch out of the sample loop removes
/// per-sample enum branching and slice bounds checks, and skips `is_finite`
/// checks on integer PCM where non-finite values are impossible.
pub(super) fn decode_planar_chunk(
    data: &[u8],
    codec: SampleCodec,
    channels: usize,
    left: &mut Vec<f32>,
    right: &mut Vec<f32>,
) -> AppResult<()> {
    left.clear();
    right.clear();
    if data.is_empty() {
        return Ok(());
    }

    match (codec, channels) {
        (SampleCodec::Pcm8, 1) => {
            left.reserve(data.len());
            left.extend(data.iter().map(|&b| (i32::from(b) - 128) as f32 / 128.0));
        }
        (SampleCodec::Pcm8, 2) => {
            let frames = data.len() / 2;
            left.reserve(frames);
            right.reserve(frames);
            for &[l, r] in data.as_chunks::<2>().0 {
                left.push((i32::from(l) - 128) as f32 / 128.0);
                right.push((i32::from(r) - 128) as f32 / 128.0);
            }
        }
        (SampleCodec::Pcm16, 1) => {
            let frames = data.len() / 2;
            left.reserve(frames);
            left.extend(
                data.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| f32::from(i16::from_le_bytes(b)) / 32_768.0),
            );
        }
        (SampleCodec::Pcm16, 2) => {
            let frames = data.len() / 4;
            left.reserve(frames);
            right.reserve(frames);
            for &frame in data.as_chunks::<4>().0 {
                left.push(f32::from(i16::from_le_bytes([frame[0], frame[1]])) / 32_768.0);
                right.push(f32::from(i16::from_le_bytes([frame[2], frame[3]])) / 32_768.0);
            }
        }
        (SampleCodec::Pcm24, 1) => {
            let frames = data.len() / 3;
            left.reserve(frames);
            left.extend(data.as_chunks::<3>().0.iter().map(|&b| {
                let signed = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                signed as f32 / 8_388_608.0
            }));
        }
        (SampleCodec::Pcm24, 2) => {
            let frames = data.len() / 6;
            left.reserve(frames);
            right.reserve(frames);
            for &frame in data.as_chunks::<6>().0 {
                let l = i32::from_le_bytes([0, frame[0], frame[1], frame[2]]) >> 8;
                let r = i32::from_le_bytes([0, frame[3], frame[4], frame[5]]) >> 8;
                left.push(l as f32 / 8_388_608.0);
                right.push(r as f32 / 8_388_608.0);
            }
        }
        (SampleCodec::Pcm32, 1) => {
            let frames = data.len() / 4;
            left.reserve(frames);
            left.extend(
                data.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| i32::from_le_bytes(b) as f32 / 2_147_483_648.0),
            );
        }
        (SampleCodec::Pcm32, 2) => {
            let frames = data.len() / 8;
            left.reserve(frames);
            right.reserve(frames);
            for &frame in data.as_chunks::<8>().0 {
                let l = i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                let r = i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                left.push(l as f32 / 2_147_483_648.0);
                right.push(r as f32 / 2_147_483_648.0);
            }
        }
        (SampleCodec::FloatF32, 1) => {
            let frames = data.len() / 4;
            left.reserve(frames);
            for &b in data.as_chunks::<4>().0 {
                let s = f32::from_le_bytes(b);
                if !s.is_finite() {
                    return Err(AppError::UnsupportedFormat("non-finite PCM sample".into()));
                }
                left.push(s);
            }
        }
        (SampleCodec::FloatF32, 2) => {
            let frames = data.len() / 8;
            left.reserve(frames);
            right.reserve(frames);
            for &frame in data.as_chunks::<8>().0 {
                let l = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
                let r = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
                if !l.is_finite() || !r.is_finite() {
                    return Err(AppError::UnsupportedFormat("non-finite PCM sample".into()));
                }
                left.push(l);
                right.push(r);
            }
        }
        (SampleCodec::FloatF64, 1) => {
            let frames = data.len() / 8;
            left.reserve(frames);
            for &b in data.as_chunks::<8>().0 {
                let s = f64::from_le_bytes(b) as f32;
                if !s.is_finite() {
                    return Err(AppError::UnsupportedFormat("non-finite PCM sample".into()));
                }
                left.push(s);
            }
        }
        (SampleCodec::FloatF64, 2) => {
            let frames = data.len() / 16;
            left.reserve(frames);
            right.reserve(frames);
            for &frame in data.as_chunks::<16>().0 {
                let l = f64::from_le_bytes([
                    frame[0], frame[1], frame[2], frame[3], frame[4], frame[5], frame[6], frame[7],
                ]) as f32;
                let r = f64::from_le_bytes([
                    frame[8], frame[9], frame[10], frame[11], frame[12], frame[13], frame[14],
                    frame[15],
                ]) as f32;
                if !l.is_finite() || !r.is_finite() {
                    return Err(AppError::UnsupportedFormat("non-finite PCM sample".into()));
                }
                left.push(l);
                right.push(r);
            }
        }
        _ => {
            return Err(AppError::UnsupportedFormat(format!(
                "unsupported channel count for planar decode: {channels}"
            )));
        }
    }
    Ok(())
}

/// Decode the interleaved byte stream into one `Vec<f32>` per channel
/// (planar layout). This is the format rubato and LAME's `DualPcm`
/// accept directly.
pub(crate) fn decode_planar(data: &[u8], fmt: &FmtInfo) -> AppResult<Vec<Vec<f32>>> {
    let codec = SampleCodec::for_fmt(fmt)?;
    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::UnsupportedFormat(
            "zero-size frame in fmt chunk".into(),
        ));
    }
    if !data.len().is_multiple_of(frame_bytes) {
        return Err(AppError::UnsupportedFormat(
            "PCM data length is not a multiple of the frame size".into(),
        ));
    }
    let frames = data.len() / frame_bytes;
    let channels = fmt.channels as usize;

    if channels == 1 {
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::new();
        decode_planar_chunk(data, codec, 1, &mut left, &mut right)?;
        return Ok(vec![left]);
    }
    if channels == 2 {
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        decode_planar_chunk(data, codec, 2, &mut left, &mut right)?;
        return Ok(vec![left, right]);
    }

    let sample_bytes = (fmt.bits_per_sample / 8) as usize;
    let mut planar: Vec<Vec<f32>> = (0..channels).map(|_| Vec::with_capacity(frames)).collect();
    for frame in data.chunks_exact(frame_bytes) {
        for (ch, channel_buf) in planar.iter_mut().enumerate() {
            let sample_start = ch * sample_bytes;
            let sample = codec.decode(&frame[sample_start..sample_start + sample_bytes]);
            if !sample.is_finite() {
                return Err(AppError::UnsupportedFormat("non-finite PCM sample".into()));
            }
            channel_buf.push(sample);
        }
    }
    Ok(planar)
}

/// Returns `(samples, encode_rate, resampled_flag)`. When the source
/// rate is ≤ 48 kHz the planar buffer is passed through unchanged.
pub(crate) fn maybe_resample(
    planar: Vec<Vec<f32>>,
    fmt: &FmtInfo,
) -> AppResult<(Vec<Vec<f32>>, u32, bool)> {
    if fmt.sample_rate <= LAME_MAX_SAMPLE_RATE {
        return Ok((planar, fmt.sample_rate, false));
    }
    let resampled = resample_to_48k(&planar, fmt.sample_rate, fmt.channels)?;
    Ok((resampled, LAME_MAX_SAMPLE_RATE, true))
}

fn resample_to_48k(
    source: &[Vec<f32>],
    source_rate: u32,
    channels: u16,
) -> AppResult<Vec<Vec<f32>>> {
    let channels = channels as usize;
    let total_frames = source.first().map(Vec::len).unwrap_or(0);
    if total_frames == 0 {
        return Ok((0..channels).map(|_| Vec::new()).collect());
    }

    let input = SequentialSliceOfVecs::new(source, channels, total_frames)
        .map_err(|e| AppError::Resample(format!("invalid input buffer: {e}")))?;
    let mut resampler = Fft::<f32>::new(
        source_rate as usize,
        LAME_MAX_SAMPLE_RATE as usize,
        RESAMPLE_CHUNK_FRAMES,
        channels,
        FixedSync::Both,
    )
    .map_err(|e| AppError::Resample(format!("init {source_rate}->48000: {e}")))?;

    let expected_out_frames =
        ((total_frames as u64) * u64::from(LAME_MAX_SAMPLE_RATE) / u64::from(source_rate)) as usize;
    let mut interleaved = resampler
        .process_all(&input, total_frames, None)
        .map_err(|e| AppError::Resample(format!("process clip: {e}")))?
        .take_data();

    // Rubato rounds its exact output length up. Preserve the previous
    // floor-based duration contract for MP3/OGG encoding.
    if channels == 1 {
        interleaved.truncate(expected_out_frames);
        return Ok(vec![interleaved]);
    }
    if channels == 2 {
        let out_frames = (interleaved.len() / 2).min(expected_out_frames);
        let mut left = Vec::with_capacity(out_frames);
        let mut right = Vec::with_capacity(out_frames);
        for &[l, r] in &interleaved.as_chunks::<2>().0[..out_frames] {
            left.push(l);
            right.push(r);
        }
        return Ok(vec![left, right]);
    }

    let output_frames = (interleaved.len() / channels).min(expected_out_frames);
    let mut output: Vec<Vec<f32>> = (0..channels)
        .map(|_| Vec::with_capacity(output_frames))
        .collect();
    for frame in interleaved.chunks_exact(channels).take(output_frames) {
        for (channel, sample) in output.iter_mut().zip(frame) {
            channel.push(*sample);
        }
    }
    Ok(output)
}

fn build_lame_encoder(
    sample_rate: u32,
    channels: u16,
    config: &Mp3Config,
) -> AppResult<mp3lame_encoder::Encoder> {
    let mut builder = Builder::new()
        .ok_or_else(|| AppError::Mp3Encode("LAME builder allocation failed".into()))?;
    builder
        .set_sample_rate(sample_rate)
        .map_err(|e| AppError::Mp3Encode(format!("set_sample_rate({sample_rate}): {e:?}")))?;
    builder
        .set_num_channels(
            u8::try_from(channels).expect(
                "channels must be 1 or 2 — enforced by validate_format earlier in this call",
            ),
        )
        .map_err(|e| AppError::Mp3Encode(format!("set_num_channels({channels}): {e:?}")))?;

    match config.bitrate_mode {
        Mp3BitrateMode::Cbr(kbps) => {
            builder.set_brate(kbps.to_lame_bitrate()).map_err(|e| {
                AppError::Mp3Encode(format!("set_brate({}): {e:?}", kbps.as_kbps()))
            })?;
        }
        Mp3BitrateMode::Vbr(quality) => {
            builder
                .set_vbr_mode(VbrMode::Mtrh)
                .map_err(|e| AppError::Mp3Encode(format!("set_vbr_mode: {e:?}")))?;
            builder
                .set_vbr_quality(quality.to_lame_quality())
                .map_err(|e| {
                    AppError::Mp3Encode(format!("set_vbr_quality({}): {e:?}", quality.value()))
                })?;
        }
    }

    builder
        .build()
        .map_err(|e| AppError::Mp3Encode(format!("encoder build: {e:?}")))
}

/// Estimates initial MP3 output buffer capacity (ID3 prefix + compressed audio)
/// so streaming encode rarely reallocates while avoiding over-allocation.
fn estimate_mp3_capacity(
    total_frames: usize,
    sample_rate: u32,
    config: &Mp3Config,
    prefix_len: usize,
) -> usize {
    let kbps = match config.bitrate_mode {
        Mp3BitrateMode::Cbr(k) => usize::from(k.as_kbps()),
        Mp3BitrateMode::Vbr(_) => 256,
    };
    let est_audio = total_frames.saturating_mul(kbps)
        / (usize::try_from(sample_rate).unwrap_or(48_000).max(1) * 8 / 1000).max(1);
    prefix_len
        .saturating_add(est_audio)
        .saturating_add(max_required_buffer_size(
            LAME_STREAM_CHUNK_FRAMES.min(total_frames),
        ))
        .saturating_add(16_384)
}

fn lame_encode_streaming(
    data: &[u8],
    fmt: &FmtInfo,
    codec: SampleCodec,
    frame_bytes: usize,
    config: &Mp3Config,
    id3_prefix: Option<&[u8]>,
) -> AppResult<Vec<u8>> {
    let mut encoder = build_lame_encoder(fmt.sample_rate, fmt.channels, config)?;
    let total_frames = data.len() / frame_bytes;
    let channels = usize::from(fmt.channels);
    let prefix_len = id3_prefix.map_or(0, <[u8]>::len);

    let mut buf = Vec::with_capacity(estimate_mp3_capacity(
        total_frames,
        fmt.sample_rate,
        config,
        prefix_len,
    ));
    if let Some(tag) = id3_prefix {
        buf.extend_from_slice(tag);
    }

    let chunk_cap = total_frames.min(LAME_STREAM_CHUNK_FRAMES);
    let mut left = Vec::with_capacity(chunk_cap);
    let mut right = Vec::with_capacity(if channels == 2 { chunk_cap } else { 0 });

    if total_frames == 0 {
        buf.reserve(max_required_buffer_size(0) + 7_200);
        let empty: &[f32] = &[];
        let written = match channels {
            1 => encoder
                .encode(MonoPcm(empty), buf.spare_capacity_mut())
                .map_err(|e| AppError::Mp3Encode(format!("encode mono: {e:?}")))?,
            2 => encoder
                .encode(
                    DualPcm {
                        left: empty,
                        right: empty,
                    },
                    buf.spare_capacity_mut(),
                )
                .map_err(|e| AppError::Mp3Encode(format!("encode stereo: {e:?}")))?,
            other => {
                return Err(AppError::UnsupportedFormat(format!(
                    "unreachable: validated channels must be 1 or 2, got {other}"
                )));
            }
        };
        commit_written(&mut buf, written);
    } else {
        let chunk_bytes = LAME_STREAM_CHUNK_FRAMES * frame_bytes;
        for chunk in data.chunks(chunk_bytes) {
            decode_planar_chunk(chunk, codec, channels, &mut left, &mut right)?;
            buf.reserve(max_required_buffer_size(left.len()));
            let written = match channels {
                1 => encoder
                    .encode(MonoPcm(&left), buf.spare_capacity_mut())
                    .map_err(|e| AppError::Mp3Encode(format!("encode mono: {e:?}")))?,
                2 => encoder
                    .encode(
                        DualPcm {
                            left: &left,
                            right: &right,
                        },
                        buf.spare_capacity_mut(),
                    )
                    .map_err(|e| AppError::Mp3Encode(format!("encode stereo: {e:?}")))?,
                other => {
                    return Err(AppError::UnsupportedFormat(format!(
                        "unreachable: validated channels must be 1 or 2, got {other}"
                    )));
                }
            };
            commit_written(&mut buf, written);
        }
    }

    buf.reserve(7_200);
    let flushed = encoder
        .flush::<FlushNoGap>(buf.spare_capacity_mut())
        .map_err(|e| AppError::Mp3Encode(format!("flush: {e:?}")))?;
    commit_written(&mut buf, flushed);

    Ok(buf)
}

fn lame_encode_planar(
    planar: &[Vec<f32>],
    sample_rate: u32,
    channels: u16,
    config: &Mp3Config,
    id3_prefix: Option<&[u8]>,
) -> AppResult<Vec<u8>> {
    let mut encoder = build_lame_encoder(sample_rate, channels, config)?;
    let samples_per_channel = planar.first().map(Vec::len).unwrap_or(0);
    let prefix_len = id3_prefix.map_or(0, <[u8]>::len);
    let reserve = prefix_len + max_required_buffer_size(samples_per_channel) + 7_200;
    let mut buf: Vec<u8> = Vec::with_capacity(reserve);
    if let Some(tag) = id3_prefix {
        buf.extend_from_slice(tag);
    }

    let written = match channels {
        1 => encoder
            .encode(MonoPcm(&planar[0]), buf.spare_capacity_mut())
            .map_err(|e| AppError::Mp3Encode(format!("encode mono: {e:?}")))?,
        2 => encoder
            .encode(
                DualPcm {
                    left: &planar[0],
                    right: &planar[1],
                },
                buf.spare_capacity_mut(),
            )
            .map_err(|e| AppError::Mp3Encode(format!("encode stereo: {e:?}")))?,
        other => {
            return Err(AppError::UnsupportedFormat(format!(
                "unreachable: validated channels must be 1 or 2, got {other}"
            )));
        }
    };
    commit_written(&mut buf, written);

    buf.reserve(7_200);
    let flushed = encoder
        .flush::<FlushNoGap>(buf.spare_capacity_mut())
        .map_err(|e| AppError::Mp3Encode(format!("flush: {e:?}")))?;
    commit_written(&mut buf, flushed);

    Ok(buf)
}

/// Commit `written` bytes that LAME wrote into the spare capacity
/// region of `buf`.
#[allow(unsafe_code)]
fn commit_written(buf: &mut Vec<u8>, written: usize) {
    let spare = buf.spare_capacity_mut().len();
    debug_assert!(
        written <= spare,
        "LAME wrote {written} bytes but spare capacity was only {spare}"
    );
    // SAFETY: `written` is bounded by `spare_capacity_mut().len()` —
    // verified by the debug_assert above in dev/test builds, trusted
    // in release builds per LAME's documented outbuf_size contract.
    // `buf.len() + written` therefore addresses memory that is:
    //   (a) allocated  — within reserved capacity (checked above)
    //   (b) initialized — LAME initialized exactly `written` bytes
    unsafe {
        buf.set_len(buf.len() + written);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CBR_128: Mp3Config = Mp3Config {
        bitrate_mode: Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps128),
    };

    fn make_fmt_pcm16(sample_rate: u32, channels: u16) -> FmtInfo {
        FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels,
            sample_rate,
            byte_rate: sample_rate * u32::from(channels) * 2,
            block_align: channels * 2,
            bits_per_sample: 16,
            sub_format_tag: None,
        }
    }

    #[test]
    fn decode_rejects_invalid_frame_alignment_and_partial_frames() {
        let mut fmt = make_fmt_pcm16(48_000, 2);
        fmt.block_align = 1;
        assert!(matches!(
            decode_planar(&[0; 4], &fmt),
            Err(AppError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            crate::audio::fade::apply_fade_out(&mut [0; 4], &fmt, 4),
            Err(AppError::UnsupportedFormat(_))
        ));
        fmt.block_align = 8;
        assert!(matches!(
            decode_planar(&[0; 8], &fmt),
            Err(AppError::UnsupportedFormat(_))
        ));
        fmt.block_align = 4;
        assert!(matches!(
            decode_planar(&[0; 5], &fmt),
            Err(AppError::UnsupportedFormat(_))
        ));
    }

    fn sine_pcm16_stereo(sample_rate: u32, seconds: f32, freq: f32) -> Vec<u8> {
        let total_frames = (sample_rate as f32 * seconds) as usize;
        let mut data = Vec::with_capacity(total_frames * 4);
        for i in 0..total_frames {
            let t = i as f32 / sample_rate as f32;
            let v = (t * freq * std::f32::consts::TAU).sin();
            let sample = (v * i16::MAX as f32) as i16;
            data.extend_from_slice(&sample.to_le_bytes()); // L
            data.extend_from_slice(&sample.to_le_bytes()); // R
        }
        data
    }

    fn sine_pcm16_mono(sample_rate: u32, seconds: f32, freq: f32) -> Vec<u8> {
        let total_frames = (sample_rate as f32 * seconds) as usize;
        let mut data = Vec::with_capacity(total_frames * 2);
        for i in 0..total_frames {
            let t = i as f32 / sample_rate as f32;
            let v = (t * freq * std::f32::consts::TAU).sin();
            let sample = (v * i16::MAX as f32) as i16;
            data.extend_from_slice(&sample.to_le_bytes());
        }
        data
    }

    #[test]
    fn mp3_cbr_kbps_parses_allowlisted_values() {
        for kbps in [32_u16, 64, 128, 192, 320] {
            let parsed = Mp3CbrKbps::from_kbps(kbps).expect("allowed");
            assert_eq!(parsed.as_kbps(), kbps);
        }
    }

    #[test]
    fn mp3_cbr_kbps_rejects_invalid_rates() {
        for bad in [0_u16, 1, 100, 300, 321, 10_000] {
            assert!(Mp3CbrKbps::from_kbps(bad).is_err(), "{bad} should reject");
        }
    }

    #[test]
    fn mp3_vbr_quality_range() {
        for good in 0_u8..=9 {
            let q = Mp3VbrQuality::new(good).expect("in range");
            assert_eq!(q.value(), good);
        }
        for bad in [10_u8, 50, 255] {
            assert!(Mp3VbrQuality::new(bad).is_err(), "{bad} should reject");
        }
    }

    #[test]
    fn encode_stereo_pcm16_cbr_produces_valid_mp3_stream() {
        let data = sine_pcm16_stereo(44_100, 0.5, 440.0);
        let fmt = make_fmt_pcm16(44_100, 2);
        let tag = Tag::new();
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false).expect("encode");
        assert!(!out.resampled_to_48khz);
        assert!(!out.metadata_copied);
        assert!(out.bytes.len() > 1024, "expected meaningful MP3 output");

        // MP3 frame sync: 11 bits of 1 followed by 0xB or 0xA upper nibble.
        // Find first frame sync in output.
        let sync_found = out
            .bytes
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0);
        assert!(sync_found, "no MP3 frame sync found");
    }

    #[test]
    fn encode_mono_pcm16_cbr_produces_valid_mp3() {
        let data = sine_pcm16_mono(44_100, 0.3, 1000.0);
        let fmt = make_fmt_pcm16(44_100, 1);
        let tag = Tag::new();
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false).expect("encode");
        assert!(!out.resampled_to_48khz);
        assert!(out.bytes.len() > 256);
        let sync_found = out
            .bytes
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0);
        assert!(sync_found);
    }

    #[test]
    fn encode_vbr_quality_works() {
        let data = sine_pcm16_stereo(44_100, 0.3, 440.0);
        let fmt = make_fmt_pcm16(44_100, 2);
        let cfg = Mp3Config {
            bitrate_mode: Mp3BitrateMode::Vbr(Mp3VbrQuality::new(4).unwrap()),
        };
        let tag = Tag::new();
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &cfg, &tag, false).expect("encode");
        assert!(out.bytes.len() > 1024);
        let sync_found = out
            .bytes
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0);
        assert!(sync_found);
    }

    #[test]
    fn encode_with_id3_tag_prepends_header() {
        let data = sine_pcm16_stereo(44_100, 0.2, 880.0);
        let fmt = make_fmt_pcm16(44_100, 2);
        let mut tag = Tag::new();
        use id3::TagLike;
        tag.set_title("Unit Test");
        tag.set_artist("Test Suite");
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, true).expect("encode");
        assert!(out.metadata_copied);
        assert_eq!(&out.bytes[..3], b"ID3", "ID3 header must lead the stream");
        assert_eq!(out.bytes[3], 4, "version byte = ID3v2.4");
    }

    #[test]
    fn encode_rejects_five_channel_input() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 6,
            sample_rate: 48_000,
            byte_rate: 48_000 * 6 * 2,
            block_align: 6 * 2,
            bits_per_sample: 16,
            sub_format_tag: None,
        };
        let data = vec![0_u8; 48_000 * 6 * 2];
        let tag = Tag::new();
        let err = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false).unwrap_err();
        match err {
            AppError::UnsupportedFormat(msg) => {
                assert!(
                    msg.contains("6 channels"),
                    "message should mention channel count: {msg}"
                );
            }
            other => panic!("expected UnsupportedFormat, got {other:?}"),
        }
    }

    #[test]
    fn encode_rejects_subsonic_sample_rate() {
        let fmt = make_fmt_pcm16(4_000, 2);
        let data = vec![0_u8; 4_000 * 4];
        let tag = Tag::new();
        let err = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false).unwrap_err();
        match err {
            AppError::UnsupportedFormat(msg) => {
                assert!(
                    msg.contains("4000"),
                    "message should mention input rate: {msg}"
                );
            }
            other => panic!("expected UnsupportedFormat, got {other:?}"),
        }
    }

    #[test]
    fn encode_resamples_96khz_to_48khz_and_reports_flag() {
        let data = sine_pcm16_stereo(96_000, 0.3, 1000.0);
        let fmt = make_fmt_pcm16(96_000, 2);
        let tag = Tag::new();
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false).expect("encode");
        assert!(out.resampled_to_48khz, "96 kHz must trigger downsample");
        assert!(out.bytes.len() > 1024);
        let sync_found = out
            .bytes
            .windows(2)
            .any(|w| w[0] == 0xFF && (w[1] & 0xE0) == 0xE0);
        assert!(sync_found);
    }

    #[test]
    fn decode_planar_preserves_sample_count() {
        let frames = 100_usize;
        let data = sine_pcm16_stereo(44_100, frames as f32 / 44_100.0, 440.0);
        let fmt = make_fmt_pcm16(44_100, 2);
        let planar = decode_planar(&data, &fmt).unwrap();
        assert_eq!(planar.len(), 2, "two channels");
        // allow 1-frame rounding difference in test data generator
        assert!((planar[0].len() as isize - frames as isize).abs() <= 1);
        assert_eq!(planar[0].len(), planar[1].len());
    }

    #[test]
    fn resample_96k_to_48k_halves_frame_count() {
        let frames = 4096_usize;
        let planar: Vec<Vec<f32>> = (0..2)
            .map(|_| (0..frames).map(|i| (i as f32 / 100.0).sin()).collect())
            .collect();
        let out = resample_to_48k(&planar, 96_000, 2).unwrap();
        assert_eq!(out.len(), 2);
        let expected = frames / 2;
        // Rubato's FFT resampler matches the ideal ratio; we truncate
        // in the caller so the length is deterministic.
        assert_eq!(out[0].len(), expected);
        assert_eq!(out[1].len(), expected);
    }

    #[test]
    fn resample_preserves_stereo_channels_without_startup_padding() {
        let frames = 4096_usize;
        let left: Vec<f32> = (0..frames)
            .map(|i| (i as f32 * std::f32::consts::TAU * 1000.0 / 96_000.0).sin())
            .collect();
        let planar = vec![left, vec![0.0; frames]];

        let out = resample_to_48k(&planar, 96_000, 2).unwrap();

        assert!(out[0].iter().take(256).any(|sample| sample.abs() > 0.5));
        assert!(out[1].iter().all(|sample| sample.abs() < f32::EPSILON));
    }

    #[test]
    fn encode_includes_id3_only_when_requested_and_frames_present() {
        let data = sine_pcm16_stereo(44_100, 0.1, 440.0);
        let fmt = make_fmt_pcm16(44_100, 2);
        let tag = Tag::new(); // empty
        let out = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, true).expect("encode");
        // include_id3=true but tag has zero frames -> still skip prepending
        assert!(!out.metadata_copied);
        assert!(out.bytes[..3] != *b"ID3");
    }

    /// Zero-frame encode must not panic. LAME's behaviour on empty input
    /// (0 frames) is: encode() returns 0 written bytes, flush() emits only
    /// the Xing/Info frame. The call must return either `Ok` (with whatever
    /// bytes LAME produces) or an explicit `AppError`, never a panic or
    /// memory-safety violation.
    #[test]
    fn encode_empty_input_does_not_panic() {
        // An empty data_payload means 0 frames decoded by decode_planar.
        let data: Vec<u8> = Vec::new();
        let fmt = make_fmt_pcm16(44_100, 2);
        let tag = Tag::new();
        // The call must not panic. We accept both Ok and Err outcomes
        // because LAME may or may not treat 0-frame input as an error.
        let result = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false);
        match result {
            Ok(out) => {
                // LAME's flush typically emits a Xing/Info VBR header frame
                // (~417 bytes) even for zero-input. This is specific to the
                // LAME version bundled by mp3lame-sys 0.1.11; a future
                // upstream version bump may change the exact byte count.
                // If this assertion starts failing after a dependency bump,
                // relax it to `let _ = out.bytes` and re-record the expected
                // behaviour in the test docstring.
                assert!(
                    !out.bytes.is_empty(),
                    "expected LAME flush to emit at least one MP3 frame for zero-input"
                );
            }
            Err(AppError::Mp3Encode(_) | AppError::UnsupportedFormat(_)) => {
                // Explicit error path is also acceptable.
            }
            Err(other) => {
                panic!("unexpected error variant for zero-frame input: {other:?}");
            }
        }
    }

    /// Same as above but for mono input, ensuring both channel paths are
    /// exercised at 0 frames.
    #[test]
    fn encode_empty_input_mono_does_not_panic() {
        let data: Vec<u8> = Vec::new();
        let fmt = make_fmt_pcm16(44_100, 1);
        let tag = Tag::new();
        let result = encode_pcm_chunk_to_mp3(&data, &fmt, &CBR_128, &tag, false);
        match result {
            Ok(out) => {
                // LAME's flush typically emits a Xing/Info VBR header frame
                // (~417 bytes) even for zero-input. This is specific to the
                // LAME version bundled by mp3lame-sys 0.1.11; a future
                // upstream version bump may change the exact byte count.
                // If this assertion starts failing after a dependency bump,
                // relax it to `let _ = out.bytes` and re-record the expected
                // behaviour in the test docstring.
                assert!(
                    !out.bytes.is_empty(),
                    "expected LAME flush to emit at least one MP3 frame for zero-input"
                );
            }
            Err(AppError::Mp3Encode(_) | AppError::UnsupportedFormat(_)) => {}
            Err(other) => {
                panic!("unexpected error variant for zero-frame mono input: {other:?}");
            }
        }
    }

    /// Verifies that chunked streaming LAME encoding produces byte-for-byte
    /// identical MP3 output to full-buffer planar encoding for CBR and VBR,
    /// mono and stereo, with and without an ID3v2 prefix, across multi-chunk
    /// inputs with non-aligned trailing frames.
    #[test]
    fn streaming_mp3_matches_full_planar_bit_exact() {
        let frames = LAME_STREAM_CHUNK_FRAMES * 2 + 137;
        let id3_prefix = b"ID3\x04\x00\x00\x00\x00\x00\x0A0123456789";

        for channels in [1_u16, 2_u16] {
            let fmt = make_fmt_pcm16(48_000, channels);
            let mut pcm = Vec::with_capacity(frames * fmt.frame_bytes());
            for i in 0..frames {
                for ch in 0..usize::from(channels) {
                    let s = ((i as f32 * (440.0 + ch as f32 * 220.0) * std::f32::consts::TAU
                        / 48_000.0)
                        .sin()
                        * 20_000.0) as i16;
                    pcm.extend_from_slice(&s.to_le_bytes());
                }
            }
            let planar = decode_planar(&pcm, &fmt).unwrap();
            for mode in [
                Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192),
                Mp3BitrateMode::Vbr(Mp3VbrQuality::new(2).unwrap()),
            ] {
                let cfg = Mp3Config { bitrate_mode: mode };
                for prefix in [None, Some(id3_prefix.as_slice())] {
                    let expected =
                        lame_encode_planar(&planar, fmt.sample_rate, fmt.channels, &cfg, prefix)
                            .unwrap();
                    let streamed =
                        encode_pcm_chunk_to_mp3_with_id3_bytes(&pcm, &fmt, &cfg, prefix).unwrap();
                    assert_eq!(
                        streamed.bytes,
                        expected,
                        "streaming MP3 mismatch for ch={channels} mode={mode:?} prefix={}",
                        prefix.is_some()
                    );
                }
            }
        }
    }
}
