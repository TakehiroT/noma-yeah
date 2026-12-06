//! Equal-power cosine-squared fade-out applied directly to the PCM byte
//! stream of a WAV `data` chunk.
//!
//! The gain curve is `gain(t) = cos²(π/2 · t)` with `t = i / (fade_frames - 1)`
//! so that the first affected frame keeps its original amplitude (gain ≈ 1.0)
//! and the last affected frame is silenced (gain = 0.0). A cosine-squared
//! taper attenuates faster than a linear crossfade — useful for trimming
//! trailing room tone or breath noise without introducing an audible click.
//!
//! The input byte length is preserved exactly: this function rewrites the
//! trailing `fade_frames` frames in place. It never resizes the buffer.

use crate::audio::riff::FmtInfo;
use crate::audio::silence::SampleCodec;
use crate::error::{AppError, AppResult};

/// Apply an equal-power cosine² fade to the trailing `fade_frames` frames
/// of `data`. Leaves non-data chunks untouched because it operates on a
/// mutable slice of the data chunk payload only.
pub fn apply_fade_out(data: &mut [u8], fmt: &FmtInfo, fade_frames: usize) -> AppResult<()> {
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
    if fade_frames == 0 {
        return Ok(());
    }

    let total_frames = data.len() / frame_bytes;
    if total_frames == 0 {
        return Ok(());
    }
    let applied_frames = fade_frames.min(total_frames);
    let start_frame = total_frames - applied_frames;

    let codec = SampleCodec::for_fmt(fmt)?;
    let fade_region = &mut data[start_frame * frame_bytes..];

    // Hoist codec dispatch outside the frame loop so inner loops iterate fixed-size
    // sample chunks without bounds checks or per-sample enum matching.
    match codec {
        SampleCodec::Pcm8 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for byte in frame {
                    let v = (i32::from(*byte) - 128) as f32;
                    let scaled = (v * gain).round().clamp(-128.0, 127.0) as i32;
                    *byte = (scaled + 128) as u8;
                }
            }
        }
        SampleCodec::Pcm16 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for sample in frame.as_chunks_mut::<2>().0 {
                    let v = f32::from(i16::from_le_bytes(*sample));
                    let scaled = (v * gain).round().clamp(-32_768.0, 32_767.0) as i16;
                    *sample = scaled.to_le_bytes();
                }
            }
        }
        SampleCodec::Pcm24 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for sample in frame.as_chunks_mut::<3>().0 {
                    let signed = i32::from_le_bytes([0, sample[0], sample[1], sample[2]]) >> 8;
                    let scaled = (signed as f32 * gain)
                        .round()
                        .clamp(-8_388_608.0, 8_388_607.0) as i32;
                    let le = scaled.to_le_bytes();
                    sample[0] = le[0];
                    sample[1] = le[1];
                    sample[2] = le[2];
                }
            }
        }
        SampleCodec::Pcm32 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for sample in frame.as_chunks_mut::<4>().0 {
                    let normalized = i32::from_le_bytes(*sample) as f32 / 2_147_483_648.0;
                    let scaled = (f64::from(normalized * gain) * 2_147_483_648.0)
                        .round()
                        .clamp(-2_147_483_648.0, 2_147_483_647.0)
                        as i32;
                    *sample = scaled.to_le_bytes();
                }
            }
        }
        SampleCodec::FloatF32 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for sample in frame.as_chunks_mut::<4>().0 {
                    let attenuated = f32::from_le_bytes(*sample) * gain;
                    *sample = attenuated.to_le_bytes();
                }
            }
        }
        SampleCodec::FloatF64 => {
            for (i, frame) in fade_region.chunks_exact_mut(frame_bytes).enumerate() {
                let gain = cos_squared_gain(i, applied_frames);
                for sample in frame.as_chunks_mut::<8>().0 {
                    let attenuated = (f64::from_le_bytes(*sample) as f32) * gain;
                    *sample = f64::from(attenuated).to_le_bytes();
                }
            }
        }
    }
    Ok(())
}

/// `cos²(π/2 · t)` with `t ∈ [0, 1]`. At i=0 gain is 1.0, at i=n-1 gain is 0.0.
///
/// For degenerate fades where `n ≤ 1` the single frame is silenced (gain 0.0).
/// Callers should ensure `fade_frames ≥ 2` for musically meaningful fades —
/// the normalize pipeline guards against `fade_len_ms ≤ 1000 / sample_rate`
/// indirectly via the UI slider's min of 500 ms, but this function remains
/// well-defined at the boundary.
///
/// The endpoint is snapped to exactly 0.0 to avoid `cos(π/2) ≈ 6e-8` leaving
/// a sub-ULP residue in float-formatted buffers.
pub(crate) fn cos_squared_gain(i: usize, n: usize) -> f32 {
    if n <= 1 || i + 1 >= n {
        return 0.0;
    }
    let t = i as f32 / (n - 1) as f32;
    let c = (std::f32::consts::FRAC_PI_2 * t).cos();
    c * c
}

/// Applies `gain` to one raw encoded sample and returns the resulting normalized
/// `f32` using the exact quantization/rounding rules of [`apply_fade_out`], so
/// virtual playback matches the decoded bytes of a normalized WAV bit-for-bit.
pub(crate) fn attenuate_sample_f32(codec: SampleCodec, bytes: &[u8], gain: f32) -> f32 {
    match codec {
        SampleCodec::Pcm8 => {
            let v = (i32::from(bytes[0]) - 128) as f32;
            let scaled = (v * gain).round().clamp(-128.0, 127.0) as i32;
            scaled as f32 / 128.0
        }
        SampleCodec::Pcm16 => {
            let v = f32::from(i16::from_le_bytes([bytes[0], bytes[1]]));
            let scaled = (v * gain).round().clamp(-32_768.0, 32_767.0) as i16;
            f32::from(scaled) / 32_768.0
        }
        SampleCodec::Pcm24 => {
            let signed = i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8;
            let scaled = (signed as f32 * gain)
                .round()
                .clamp(-8_388_608.0, 8_388_607.0) as i32;
            scaled as f32 / 8_388_608.0
        }
        SampleCodec::Pcm32 => {
            let normalized = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                / 2_147_483_648.0;
            let scaled = (f64::from(normalized * gain) * 2_147_483_648.0)
                .round()
                .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
            scaled as f32 / 2_147_483_648.0
        }
        SampleCodec::FloatF32 => {
            f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) * gain
        }
        SampleCodec::FloatF64 => {
            (f64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]) as f32)
                * gain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use byteorder::{ByteOrder, LittleEndian};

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

    fn pcm16_mono(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>()
    }

    #[test]
    fn cos_squared_gain_endpoints() {
        // Start gain is 1.0 (unchanged), end gain is 0.0 (silenced).
        assert!((cos_squared_gain(0, 100) - 1.0).abs() < 1e-6);
        assert!((cos_squared_gain(99, 100) - 0.0).abs() < 1e-6);
        // Midpoint for cos² at π/4 = 0.5.
        assert!((cos_squared_gain(1, 3) - 0.5).abs() < 1e-6);
        assert!((cos_squared_gain(50, 101) - 0.5).abs() < 0.01);
    }

    #[test]
    fn cos_squared_gain_n_one_is_silenced() {
        // A single-frame fade collapses to silence by design.
        assert_eq!(cos_squared_gain(0, 1), 0.0);
    }

    #[test]
    fn cos_squared_gain_is_monotonically_non_increasing() {
        let n = 1_000;
        let mut prev = cos_squared_gain(0, n);
        for i in 1..n {
            let g = cos_squared_gain(i, n);
            assert!(g <= prev + 1e-6, "gain rose at i={i}: prev={prev} g={g}");
            prev = g;
        }
    }

    #[test]
    fn apply_fade_out_preserves_byte_length() {
        let fmt = fmt_pcm16_mono(48_000);
        let samples: Vec<i16> = (0..4_800_i16).map(|i| i.wrapping_mul(100)).collect();
        let mut data = pcm16_mono(&samples);
        let original_len = data.len();
        apply_fade_out(&mut data, &fmt, 960).expect("fade");
        assert_eq!(data.len(), original_len);
    }

    #[test]
    fn apply_fade_out_silences_last_frame_pcm16() {
        let fmt = fmt_pcm16_mono(48_000);
        let samples: Vec<i16> = vec![i16::MAX; 4_800]; // 100 ms of full-scale DC
        let mut data = pcm16_mono(&samples);
        apply_fade_out(&mut data, &fmt, 480).expect("fade"); // 10 ms fade

        let last = i16::from_le_bytes([data[data.len() - 2], data[data.len() - 1]]);
        assert_eq!(last, 0, "last sample should be silenced, got {last}");

        // First pre-fade frame must remain untouched (gain = 1.0 at fade start).
        let fade_start_frame = 4_800 - 480;
        let off = fade_start_frame * 2;
        let fade_start = i16::from_le_bytes([data[off], data[off + 1]]);
        assert_eq!(
            fade_start,
            i16::MAX,
            "fade-start frame mutated: {fade_start}"
        );

        // And a frame well before the fade window is byte-exact to source.
        let pre_off = (fade_start_frame / 2) * 2;
        let pre = i16::from_le_bytes([data[pre_off], data[pre_off + 1]]);
        assert_eq!(pre, i16::MAX);
    }

    #[test]
    fn apply_fade_out_zero_frames_is_noop() {
        let fmt = fmt_pcm16_mono(48_000);
        let samples: Vec<i16> = (0..100_i16).collect();
        let original = pcm16_mono(&samples);
        let mut data = original.clone();
        apply_fade_out(&mut data, &fmt, 0).expect("fade");
        assert_eq!(data, original, "fade_frames=0 must not mutate bytes");
    }

    #[test]
    fn apply_fade_out_clamps_to_data_length() {
        let fmt = fmt_pcm16_mono(48_000);
        let samples = vec![i16::MAX; 10];
        let mut data = pcm16_mono(&samples);
        apply_fade_out(&mut data, &fmt, 1_000_000).expect("fade");
        // Entire buffer is within the fade window; first frame stays,
        // last frame is silenced. The body is monotonically attenuated.
        let first = i16::from_le_bytes([data[0], data[1]]);
        let last = i16::from_le_bytes([data[data.len() - 2], data[data.len() - 1]]);
        assert_eq!(first, i16::MAX);
        assert_eq!(last, 0);
    }

    #[test]
    fn apply_fade_out_pcm8_zeros_to_0x80() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 1,
            sample_rate: 48_000,
            byte_rate: 48_000,
            block_align: 1,
            bits_per_sample: 8,
            sub_format_tag: None,
        };
        let mut data = vec![0xFF_u8; 480]; // full-scale positive
        apply_fade_out(&mut data, &fmt, 480).expect("fade");
        assert_eq!(
            data[data.len() - 1],
            0x80,
            "PCM8 silent value must be 0x80, got 0x{:02X}",
            data[data.len() - 1]
        );
    }

    #[test]
    fn apply_fade_out_float32_zeros_to_zero_f32() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_IEEE_FLOAT,
            channels: 1,
            sample_rate: 48_000,
            byte_rate: 48_000 * 4,
            block_align: 4,
            bits_per_sample: 32,
            sub_format_tag: None,
        };
        let samples: Vec<f32> = vec![1.0; 480];
        let mut data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        apply_fade_out(&mut data, &fmt, 480).expect("fade");
        let last = LittleEndian::read_f32(&data[data.len() - 4..]);
        assert_eq!(last, 0.0);
    }

    #[test]
    fn apply_fade_out_stereo_applies_to_both_channels() {
        let fmt = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 2,
            sample_rate: 48_000,
            byte_rate: 48_000 * 4,
            block_align: 4,
            bits_per_sample: 16,
            sub_format_tag: None,
        };
        // Interleaved L/R at full scale.
        let samples: Vec<i16> = vec![i16::MAX; 960];
        let mut data = pcm16_mono(&samples);
        apply_fade_out(&mut data, &fmt, 240).expect("fade"); // 240 frames = 480 samples

        // Last frame: both L and R channels should be zero.
        let n = data.len();
        let r = i16::from_le_bytes([data[n - 2], data[n - 1]]);
        let l = i16::from_le_bytes([data[n - 4], data[n - 3]]);
        assert_eq!(l, 0, "left channel last sample not silenced");
        assert_eq!(r, 0, "right channel last sample not silenced");
    }
}
