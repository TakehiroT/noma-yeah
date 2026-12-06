//! Silence detection over raw PCM bytes.
//!
//! The detector only reads samples — it never rewrites them — so any
//! bit-depth / channel count the file advertises can be handed back to the
//! caller unchanged after trimming.

use byteorder::{ByteOrder, LittleEndian};

use crate::audio::riff::FmtInfo;
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy)]
pub struct SilenceConfig {
    pub threshold_dbfs: f32,
    pub window_ms: u32,
}

impl Default for SilenceConfig {
    fn default() -> Self {
        Self {
            threshold_dbfs: -60.0,
            window_ms: 10,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SilenceBoundaries {
    /// Number of leading silent frames (frame = one sample per channel).
    pub head_frames: u64,
    /// Number of trailing silent frames.
    pub tail_frames: u64,
    /// Total frames in the input stream.
    pub total_frames: u64,
}

pub fn detect_boundaries(
    data: &[u8],
    fmt: &FmtInfo,
    config: &SilenceConfig,
) -> AppResult<SilenceBoundaries> {
    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::Audio("frame size is zero".into()));
    }
    if !data.len().is_multiple_of(frame_bytes) {
        return Err(AppError::Audio(format!(
            "data chunk size {} is not a multiple of frame size {}",
            data.len(),
            frame_bytes
        )));
    }

    let total_frames = (data.len() / frame_bytes) as u64;
    if total_frames == 0 {
        return Ok(SilenceBoundaries {
            head_frames: 0,
            tail_frames: 0,
            total_frames: 0,
        });
    }

    let window_frames = window_size_frames(fmt.sample_rate, config.window_ms);
    let threshold_linear = dbfs_to_linear(config.threshold_dbfs);
    let decoder = SampleCodec::for_fmt(fmt)?;

    let head_frames = scan_head(data, fmt, &decoder, window_frames, threshold_linear);
    let tail_frames = if head_frames >= total_frames {
        0
    } else {
        scan_tail(
            data,
            fmt,
            &decoder,
            window_frames,
            threshold_linear,
            head_frames,
        )
    };

    // Tail and head cannot overlap. Clamp if the entire file is silence.
    let clamped_tail = if head_frames + tail_frames > total_frames {
        total_frames.saturating_sub(head_frames)
    } else {
        tail_frames
    };

    Ok(SilenceBoundaries {
        head_frames,
        tail_frames: clamped_tail,
        total_frames,
    })
}

pub(crate) fn window_size_frames(sample_rate: u32, window_ms: u32) -> u64 {
    let frames = u64::from(sample_rate) * u64::from(window_ms) / 1000;
    frames.max(1)
}

pub(crate) fn dbfs_to_linear(dbfs: f32) -> f32 {
    10_f32.powf(dbfs / 20.0)
}

fn scan_head(
    data: &[u8],
    fmt: &FmtInfo,
    decoder: &SampleCodec,
    window_frames: u64,
    threshold: f32,
) -> u64 {
    let frame_bytes = fmt.frame_bytes();
    let total_frames = (data.len() / frame_bytes) as u64;
    let mut frame_index: u64 = 0;
    while frame_index < total_frames {
        let end = (frame_index + window_frames).min(total_frames);
        let start_byte = (frame_index as usize) * frame_bytes;
        let end_byte = (end as usize) * frame_bytes;
        let rms = window_rms(&data[start_byte..end_byte], fmt, decoder);
        if rms >= threshold {
            return frame_index;
        }
        frame_index = end;
    }
    total_frames
}

fn scan_tail(
    data: &[u8],
    fmt: &FmtInfo,
    decoder: &SampleCodec,
    window_frames: u64,
    threshold: f32,
    stop_frame: u64,
) -> u64 {
    let frame_bytes = fmt.frame_bytes();
    let total_frames = (data.len() / frame_bytes) as u64;
    let mut trailing_silence: u64 = 0;
    let mut frame_cursor = total_frames;
    // Once `frame_cursor <= stop_frame`, `trailing_silence` already covers
    // `total_frames - stop_frame`, which `detect_boundaries` clamps anyway.
    while frame_cursor > stop_frame {
        let start = frame_cursor.saturating_sub(window_frames);
        let start_byte = (start as usize) * frame_bytes;
        let end_byte = (frame_cursor as usize) * frame_bytes;
        let rms = window_rms(&data[start_byte..end_byte], fmt, decoder);
        if rms >= threshold {
            break;
        }
        trailing_silence += frame_cursor - start;
        frame_cursor = start;
    }
    trailing_silence
}

/// RMS level (in dBFS) over the last `window_frames` frames of `data`.
///
/// Returns `f32::NEG_INFINITY` for a fully silent window, so callers can
/// compare against a threshold without special-casing the zero case.
/// If `data` is shorter than the requested window the whole payload is used.
pub fn compute_rms_dbfs(data: &[u8], fmt: &FmtInfo, window_frames: usize) -> AppResult<f32> {
    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::Audio("frame size is zero".into()));
    }
    if !data.len().is_multiple_of(frame_bytes) {
        return Err(AppError::Audio(format!(
            "data chunk size {} is not a multiple of frame size {}",
            data.len(),
            frame_bytes
        )));
    }

    let total_frames = data.len() / frame_bytes;
    if total_frames == 0 || window_frames == 0 {
        return Ok(f32::NEG_INFINITY);
    }
    let take = window_frames.min(total_frames);
    let start_byte = (total_frames - take) * frame_bytes;

    let decoder = SampleCodec::for_fmt(fmt)?;
    let linear = window_rms(&data[start_byte..], fmt, &decoder);
    if linear <= f32::EPSILON {
        return Ok(f32::NEG_INFINITY);
    }
    Ok(20.0_f32 * linear.log10())
}

pub(crate) fn window_rms(window: &[u8], fmt: &FmtInfo, decoder: &SampleCodec) -> f32 {
    let frame_bytes = fmt.frame_bytes();
    let frame_count = window.len() / frame_bytes;
    if frame_count == 0 {
        return 0.0;
    }

    // `SampleCodec::for_fmt` guarantees `frame_bytes == channels * sample_bytes`,
    // so the aligned slice is a contiguous stream of `frame_count * channels` samples.
    // Hoisting the codec match outside the sample loop removes per-sample dispatch and
    // bounds checks while keeping exact f64 sum-of-squares scaling (all PCM scale factors
    // are exact powers of two).
    let aligned = &window[..frame_count * frame_bytes];
    let sample_count = (frame_count * usize::from(fmt.channels)) as f64;
    if sample_count == 0.0 {
        return 0.0;
    }

    let (sum_sq, scale_sq) = match decoder {
        SampleCodec::Pcm8 => {
            let mut sum = 0.0_f64;
            for &b in aligned {
                let v = f64::from(i32::from(b) - 128);
                sum += v * v;
            }
            (sum, 128.0_f64 * 128.0_f64)
        }
        SampleCodec::Pcm16 => {
            let mut sum = 0.0_f64;
            for &bytes in aligned.as_chunks::<2>().0 {
                let v = f64::from(i16::from_le_bytes(bytes));
                sum += v * v;
            }
            (sum, 32_768.0_f64 * 32_768.0_f64)
        }
        SampleCodec::Pcm24 => {
            let mut sum = 0.0_f64;
            for &bytes in aligned.as_chunks::<3>().0 {
                let signed = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
                let v = f64::from(signed);
                sum += v * v;
            }
            (sum, 8_388_608.0_f64 * 8_388_608.0_f64)
        }
        SampleCodec::Pcm32 => {
            let mut sum = 0.0_f64;
            for &bytes in aligned.as_chunks::<4>().0 {
                let v = f64::from(i32::from_le_bytes(bytes) as f32);
                sum += v * v;
            }
            (sum, 2_147_483_648.0_f64 * 2_147_483_648.0_f64)
        }
        SampleCodec::FloatF32 => {
            let mut sum = 0.0_f64;
            for &bytes in aligned.as_chunks::<4>().0 {
                let v = f64::from(f32::from_le_bytes(bytes));
                sum += v * v;
            }
            (sum, 1.0_f64)
        }
        SampleCodec::FloatF64 => {
            let mut sum = 0.0_f64;
            for &bytes in aligned.as_chunks::<8>().0 {
                let v = f64::from(f64::from_le_bytes(bytes) as f32);
                sum += v * v;
            }
            (sum, 1.0_f64)
        }
    };

    ((sum_sq / scale_sq) / sample_count).sqrt() as f32
}

/// A branch-free sample codec selected once per file. Decode and encode
/// must stay paired: both use the same scale factor `2^(bits-1)` so a
/// round-trip of an unattenuated sample is value-identical modulo the
/// rounding inherent to PCM quantization. Adding a new variant here is
/// the single change needed to cover a new format across silence
/// detection, RMS measurement, and fade-out rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SampleCodec {
    Pcm8,
    Pcm16,
    Pcm24,
    Pcm32,
    FloatF32,
    FloatF64,
}

impl SampleCodec {
    pub(crate) fn for_fmt(fmt: &FmtInfo) -> AppResult<Self> {
        if fmt.channels == 0
            || fmt.frame_bytes() != usize::from(fmt.channels) * usize::from(fmt.bits_per_sample / 8)
        {
            return Err(AppError::UnsupportedFormat(
                "PCM frame alignment does not match the channel/sample layout".into(),
            ));
        }
        match (fmt.effective_tag(), fmt.bits_per_sample) {
            (FmtInfo::TAG_PCM, 8) => Ok(Self::Pcm8),
            (FmtInfo::TAG_PCM, 16) => Ok(Self::Pcm16),
            (FmtInfo::TAG_PCM, 24) => Ok(Self::Pcm24),
            (FmtInfo::TAG_PCM, 32) => Ok(Self::Pcm32),
            (FmtInfo::TAG_IEEE_FLOAT, 32) => Ok(Self::FloatF32),
            (FmtInfo::TAG_IEEE_FLOAT, 64) => Ok(Self::FloatF64),
            (tag, bits) => Err(AppError::UnsupportedFormat(format!(
                "format tag 0x{tag:04X} with {bits}-bit samples is not supported"
            ))),
        }
    }

    #[must_use]
    pub(crate) const fn sample_bytes(self) -> usize {
        match self {
            Self::Pcm8 => 1,
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
            Self::Pcm32 | Self::FloatF32 => 4,
            Self::FloatF64 => 8,
        }
    }

    pub(crate) fn decode(self, bytes: &[u8]) -> f32 {
        match self {
            // 8-bit WAV PCM is *unsigned* with 0x80 as zero.
            Self::Pcm8 => {
                let v = i32::from(bytes[0]) - 128;
                v as f32 / 128.0
            }
            Self::Pcm16 => {
                let v = LittleEndian::read_i16(bytes);
                f32::from(v) / 32_768.0
            }
            Self::Pcm24 => {
                // Sign-extend a 24-bit little-endian integer to i32.
                let b0 = u32::from(bytes[0]);
                let b1 = u32::from(bytes[1]);
                let b2 = u32::from(bytes[2]);
                let raw = b0 | (b1 << 8) | (b2 << 16);
                let signed = if raw & 0x0080_0000 != 0 {
                    (raw | 0xFF00_0000) as i32
                } else {
                    raw as i32
                };
                signed as f32 / 8_388_608.0
            }
            Self::Pcm32 => {
                let v = LittleEndian::read_i32(bytes);
                v as f32 / 2_147_483_648.0
            }
            Self::FloatF32 => LittleEndian::read_f32(bytes),
            Self::FloatF64 => LittleEndian::read_f64(bytes) as f32,
        }
    }

    /// Inverse of [`Self::decode`]. The normalized `sample` is scaled by
    /// `2^(bits-1)` (matching the decoder's divisor) and clamped to the
    /// target integer range before little-endian encoding. Float formats
    /// round-trip losslessly within the f32 range.
    #[cfg(test)]
    pub(super) fn encode(self, bytes: &mut [u8], sample: f32) {
        match self {
            Self::Pcm8 => {
                let scaled = (sample * 128.0).round().clamp(-128.0, 127.0) as i32;
                bytes[0] = (scaled + 128) as u8;
            }
            Self::Pcm16 => {
                let scaled = (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
                LittleEndian::write_i16(bytes, scaled);
            }
            Self::Pcm24 => {
                let scaled = (sample * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                bytes[0] = (scaled & 0xFF) as u8;
                bytes[1] = ((scaled >> 8) & 0xFF) as u8;
                bytes[2] = ((scaled >> 16) & 0xFF) as u8;
            }
            Self::Pcm32 => {
                // f32 lacks the resolution for the full i32 range; promote
                // to f64 for the scale multiply to keep parity with the
                // decoder's divisor.
                let scaled = (f64::from(sample) * 2_147_483_648.0)
                    .round()
                    .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
                LittleEndian::write_i32(bytes, scaled);
            }
            Self::FloatF32 => LittleEndian::write_f32(bytes, sample),
            Self::FloatF64 => LittleEndian::write_f64(bytes, f64::from(sample)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm16_mono(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>()
    }

    fn fmt_pcm16_mono(sample_rate: u32) -> FmtInfo {
        FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 1,
            sample_rate,
            byte_rate: sample_rate * 2,
            block_align: 2,
            bits_per_sample: 16,
            sub_format_tag: None,
        }
    }

    fn fmt_pcm16_stereo(sample_rate: u32) -> FmtInfo {
        FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 2,
            sample_rate,
            byte_rate: sample_rate * 4,
            block_align: 4,
            bits_per_sample: 16,
            sub_format_tag: None,
        }
    }

    fn assert_f32_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1.0e-7,
            "actual={actual}, expected={expected}"
        );
    }

    #[test]
    fn detects_leading_and_trailing_silence() {
        let fmt = fmt_pcm16_mono(48_000);
        let head_silence_frames = 4_800; // 100 ms
        let body_frames = 24_000; // 500 ms
        let tail_silence_frames = 9_600; // 200 ms

        let mut samples: Vec<i16> = Vec::new();
        samples.extend(std::iter::repeat_n(0_i16, head_silence_frames));
        samples.extend(std::iter::repeat_n(8_000_i16, body_frames));
        samples.extend(std::iter::repeat_n(0_i16, tail_silence_frames));

        let data = pcm16_mono(&samples);
        let boundaries = detect_boundaries(&data, &fmt, &SilenceConfig::default()).expect("detect");

        // Window alignment is allowed to round by one window boundary.
        let tolerance = 480_u64; // 10 ms worth of frames
        assert!(
            boundaries.head_frames.abs_diff(head_silence_frames as u64) <= tolerance,
            "head_frames={} expected≈{}",
            boundaries.head_frames,
            head_silence_frames
        );
        assert!(
            boundaries.tail_frames.abs_diff(tail_silence_frames as u64) <= tolerance,
            "tail_frames={} expected≈{}",
            boundaries.tail_frames,
            tail_silence_frames
        );
    }

    #[test]
    fn compute_rms_dbfs_is_neg_infinity_for_silence() {
        let fmt = fmt_pcm16_mono(48_000);
        let data = pcm16_mono(&vec![0_i16; 4_800]);
        let rms = compute_rms_dbfs(&data, &fmt, 4_800).expect("rms");
        assert!(rms.is_infinite() && rms.is_sign_negative(), "got {rms}");
    }

    #[test]
    fn compute_rms_dbfs_matches_full_scale_dc() {
        let fmt = fmt_pcm16_mono(48_000);
        // i16::MAX ≈ full-scale positive. Linear RMS ≈ 1.0 → ~0 dBFS.
        let data = pcm16_mono(&vec![i16::MAX; 4_800]);
        let rms = compute_rms_dbfs(&data, &fmt, 4_800).expect("rms");
        assert!((rms - 0.0).abs() < 0.01, "expected ~0 dBFS, got {rms}");
    }

    #[test]
    fn compute_rms_dbfs_is_about_minus_3_for_full_scale_sine() {
        let fmt = fmt_pcm16_mono(48_000);
        let freq = 440.0_f32;
        let samples: Vec<i16> = (0..4_800)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let v = (2.0 * std::f32::consts::PI * freq * t).sin();
                (v * (i16::MAX as f32)) as i16
            })
            .collect();
        let data = pcm16_mono(&samples);
        let rms = compute_rms_dbfs(&data, &fmt, 4_800).expect("rms");
        // Sine RMS = 1/sqrt(2) ≈ -3.01 dBFS
        assert!((rms - (-3.01)).abs() < 0.1, "expected ~-3 dBFS, got {rms}");
    }

    #[test]
    fn compute_rms_dbfs_only_reads_trailing_window() {
        let fmt = fmt_pcm16_mono(48_000);
        let mut samples: Vec<i16> = vec![i16::MAX; 48_000]; // 1 s loud
        samples.extend(std::iter::repeat_n(0_i16, 4_800)); // 100 ms silence at tail
        let data = pcm16_mono(&samples);
        let rms = compute_rms_dbfs(&data, &fmt, 4_800).expect("rms");
        assert!(rms.is_infinite() && rms.is_sign_negative(), "got {rms}");
    }

    #[test]
    fn fully_silent_file_has_all_head_no_tail() {
        let fmt = fmt_pcm16_mono(48_000);
        let data = pcm16_mono(&vec![0_i16; 48_000]);
        let b = detect_boundaries(&data, &fmt, &SilenceConfig::default()).expect("detect");
        assert_eq!(b.head_frames, 48_000);
        assert_eq!(b.tail_frames, 0);
        assert_eq!(b.total_frames, 48_000);
    }

    #[test]
    fn window_size_uses_sample_rate_and_milliseconds_with_a_one_frame_floor() {
        assert_eq!(window_size_frames(48_000, 10), 480);
        assert_eq!(window_size_frames(44_100, 1), 44);
        assert_eq!(window_size_frames(8_000, 0), 1);
    }

    #[test]
    fn detection_reports_exact_window_aligned_boundaries() {
        let fmt = fmt_pcm16_mono(1_000);
        let samples = [0, 0, 8_000, 8_000, 0, 0, 0, 0];
        let data = pcm16_mono(&samples);
        let config = SilenceConfig {
            threshold_dbfs: -60.0,
            window_ms: 2,
        };

        let boundaries = detect_boundaries(&data, &fmt, &config).expect("detect");

        assert_eq!(boundaries.head_frames, 2);
        assert_eq!(boundaries.tail_frames, 4);
        assert_eq!(boundaries.total_frames, 8);
    }

    #[test]
    fn head_scan_uses_frame_aligned_byte_offsets() {
        let fmt = fmt_pcm16_mono(1_000);
        let data = pcm16_mono(&[0, i16::MAX, 0]);
        let decoder = SampleCodec::for_fmt(&fmt).expect("codec");

        let head_frames = scan_head(&data, &fmt, &decoder, 1, 0.75);

        assert_eq!(head_frames, 1);
    }

    #[test]
    fn compute_rms_dbfs_treats_empty_data_or_zero_window_as_silence() {
        let mut fmt = fmt_pcm16_mono(48_000);
        fmt.format_tag = 0xFFFF;
        let empty = compute_rms_dbfs(&[], &fmt, 1).expect("empty rms");
        let zero_window =
            compute_rms_dbfs(&pcm16_mono(&[i16::MAX]), &fmt, 0).expect("zero-window rms");

        assert!(empty.is_infinite() && empty.is_sign_negative());
        assert!(zero_window.is_infinite() && zero_window.is_sign_negative());
    }

    #[test]
    fn window_rms_reads_every_channel_of_every_frame() {
        let fmt = fmt_pcm16_stereo(48_000);
        let data = [
            16_384_i16.to_le_bytes(),
            0_i16.to_le_bytes(),
            0_i16.to_le_bytes(),
            8_192_i16.to_le_bytes(),
        ]
        .concat();
        let decoder = SampleCodec::for_fmt(&fmt).expect("codec");

        let rms = window_rms(&data, &fmt, &decoder);

        assert_f32_close(rms, 0.078_125_f32.sqrt());
    }

    #[test]
    fn integer_codecs_decode_exact_little_endian_values() {
        assert_f32_close(SampleCodec::Pcm8.decode(&[0]), -1.0);
        assert_f32_close(SampleCodec::Pcm8.decode(&[128]), 0.0);
        assert_f32_close(SampleCodec::Pcm8.decode(&[255]), 127.0 / 128.0);

        let pcm24_scale = 8_388_608.0_f32;
        assert_f32_close(
            SampleCodec::Pcm24.decode(&[0x56, 0x34, 0x12]),
            1_193_046.0 / pcm24_scale,
        );
        assert_f32_close(
            SampleCodec::Pcm24.decode(&[0xAA, 0xCB, 0xED]),
            -1_193_046.0 / pcm24_scale,
        );

        assert_f32_close(SampleCodec::Pcm32.decode(&[0x00, 0x00, 0x00, 0x20]), 0.25);
    }

    #[test]
    fn integer_codecs_encode_exact_little_endian_values_and_limits() {
        let mut pcm8 = [0_u8; 1];
        SampleCodec::Pcm8.encode(&mut pcm8, -0.5);
        assert_eq!(pcm8, [64]);
        SampleCodec::Pcm8.encode(&mut pcm8, 0.5);
        assert_eq!(pcm8, [192]);

        let pcm24_scale = 8_388_608.0_f32;
        let mut pcm24 = [0_u8; 3];
        SampleCodec::Pcm24.encode(&mut pcm24, 1_193_046.0 / pcm24_scale);
        assert_eq!(pcm24, [0x56, 0x34, 0x12]);
        SampleCodec::Pcm24.encode(&mut pcm24, -1_193_046.0 / pcm24_scale);
        assert_eq!(pcm24, [0xAA, 0xCB, 0xED]);
        SampleCodec::Pcm24.encode(&mut pcm24, -1.0);
        assert_eq!(pcm24, [0x00, 0x00, 0x80]);

        let mut pcm32 = [0_u8; 4];
        SampleCodec::Pcm32.encode(&mut pcm32, 0.25);
        assert_eq!(pcm32, [0x00, 0x00, 0x00, 0x20]);
        SampleCodec::Pcm32.encode(&mut pcm32, -1.0);
        assert_eq!(pcm32, i32::MIN.to_le_bytes());
    }
}
