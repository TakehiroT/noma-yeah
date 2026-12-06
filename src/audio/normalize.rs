//! Orchestrates the full pipeline:
//!
//! 1. Parse the input RIFF file (all chunks preserved in place).
//! 2. Detect silent head/tail regions on raw PCM.
//! 3. Build a new `data` payload: `target_head_silence` + original body
//!    samples + `target_tail_silence`.
//! 4. Write the file back, emitting every non-`data` chunk byte-identical
//!    to the input.

use std::path::Path;

use crate::audio::atomic::write_noclobber;
use crate::audio::fade::apply_fade_out;
use crate::audio::riff::{FmtInfo, RiffFile};
use crate::audio::silence::{compute_rms_dbfs, detect_boundaries, SilenceConfig};
use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy)]
pub struct NormalizeConfig {
    pub head_ms: u32,
    pub tail_ms: u32,
    pub silence_threshold_dbfs: f32,
    /// Optional equal-power fade-out applied to the trimmed body before
    /// the tail padding is appended. `None` disables the feature.
    pub fade_out: Option<FadeOutConfig>,
}

impl Default for NormalizeConfig {
    fn default() -> Self {
        Self {
            head_ms: 500,
            tail_ms: 1000,
            silence_threshold_dbfs: -60.0,
            fade_out: None,
        }
    }
}

/// Parameters for the auto fade-out feature. When the RMS of the last
/// `detect_window_ms` of the trimmed body is at or above
/// `threshold_dbfs`, a cosine² fade spanning `fade_len_ms` is applied.
#[derive(Debug, Clone, Copy)]
pub struct FadeOutConfig {
    pub fade_len_ms: u32,
    pub threshold_dbfs: f32,
    pub detect_window_ms: u32,
}

impl Default for FadeOutConfig {
    fn default() -> Self {
        Self {
            fade_len_ms: 2_000,
            threshold_dbfs: -30.0,
            detect_window_ms: 500,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NormalizeReport {
    pub input_path: String,
    pub output_path: String,
    pub original_duration_ms: u64,
    pub resulting_duration_ms: u64,
    pub detected_head_silence_ms: u64,
    pub detected_tail_silence_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub preserved_chunks: Vec<String>,
    /// `true` when an auto fade-out was applied. `false` when the feature
    /// was enabled but skipped because the measured RMS was below the
    /// threshold, or when the feature was disabled altogether.
    pub fade_out_applied: bool,
    /// RMS level (dBFS) measured over the detect window. `None` means the
    /// feature was disabled and no measurement was taken. `Some(-inf)` is
    /// possible on a fully silent tail.
    pub fade_out_detect_rms_dbfs: Option<f32>,
}

/// Pure in-memory counterpart of [`normalize_file`]. Mutates `riff` in
/// place so callers can chain further transforms (e.g. encoding the
/// normalized `data` payload to a different container) without a
/// round-trip through the filesystem.
#[derive(Debug, Clone)]
pub(crate) struct TransformReport {
    pub original_duration_ms: u64,
    pub resulting_duration_ms: u64,
    pub detected_head_silence_ms: u64,
    pub detected_tail_silence_ms: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub preserved_chunks: Vec<String>,
    pub fade_out_applied: bool,
    pub fade_out_detect_rms_dbfs: Option<f32>,
}

/// Apply the silence trim / pad / fade pipeline to a RIFF already held
/// in memory. Factored out of [`normalize_file`] so additional output
/// formats (e.g. MP3) can reuse the exact same transform without
/// duplicating the orchestration.
pub(crate) fn transform_in_memory(
    riff: &mut RiffFile,
    config: &NormalizeConfig,
) -> AppResult<TransformReport> {
    let fmt = riff.fmt_info()?;
    let data_index = riff.data_chunk_index()?;

    let frame_bytes = fmt.frame_bytes();
    let original_data_len = riff.chunks[data_index].payload.len();
    let original_frames = (original_data_len / frame_bytes) as u64;

    let silence_config = SilenceConfig {
        threshold_dbfs: config.silence_threshold_dbfs,
        window_ms: 10,
    };
    let boundaries = detect_boundaries(&riff.chunks[data_index].payload, &fmt, &silence_config)?;

    let head_trim_bytes = (boundaries.head_frames as usize) * frame_bytes;
    let tail_trim_bytes = (boundaries.tail_frames as usize) * frame_bytes;

    // Defensive clamp: detection already protects against overlap, but the
    // arithmetic below assumes head_trim + tail_trim <= payload.len().
    if head_trim_bytes + tail_trim_bytes > original_data_len {
        return Err(AppError::Audio(
            "detected silence exceeds total audio length".into(),
        ));
    }

    let body_start = head_trim_bytes;
    let body_end = original_data_len - tail_trim_bytes;

    // Apply fade-out directly to the trimmed body slice (preserves byte length)
    // before building the padded output payload in a single allocation.
    let (fade_out_applied, fade_out_detect_rms_dbfs) = maybe_apply_fade(
        &mut riff.chunks[data_index].payload[body_start..body_end],
        &fmt,
        config.fade_out.as_ref(),
    )?;

    let target_head_frames =
        frames_for_duration(u64::from(config.head_ms), u64::from(fmt.sample_rate));
    let target_tail_frames =
        frames_for_duration(u64::from(config.tail_ms), u64::from(fmt.sample_rate));

    let head_pad_bytes = silent_pad_len(&fmt, target_head_frames)?;
    let tail_pad_bytes = silent_pad_len(&fmt, target_tail_frames)?;

    if body_start != 0
        || body_end != original_data_len
        || head_pad_bytes != 0
        || tail_pad_bytes != 0
    {
        let zero_byte = silent_zero_byte(&fmt);
        let body_len = body_end - body_start;
        let total_len = head_pad_bytes
            .checked_add(body_len)
            .and_then(|v| v.checked_add(tail_pad_bytes))
            .ok_or_else(|| AppError::Audio("normalized payload size overflow".into()))?;

        // Build the rebuilt `data` payload in one allocation rather than cloning
        // `body` and separate head/tail silence Vecs (keeps peak memory at 2x
        // instead of 3x while avoiding in-place head+tail buffer shifts).
        let mut new_payload = Vec::with_capacity(total_len);
        new_payload.resize(head_pad_bytes, zero_byte);
        new_payload.extend_from_slice(&riff.chunks[data_index].payload[body_start..body_end]);
        new_payload.resize(total_len, zero_byte);
        riff.chunks[data_index].payload = new_payload;
    }

    let preserved_chunks: Vec<String> = riff
        .chunks
        .iter()
        .map(crate::audio::riff::Chunk::id_str)
        .collect();

    let resulting_frames = (riff.chunks[data_index].payload.len() / frame_bytes) as u64;
    let original_duration_ms = ms_for_frames(original_frames, u64::from(fmt.sample_rate));
    let resulting_duration_ms = ms_for_frames(resulting_frames, u64::from(fmt.sample_rate));
    let detected_head_ms = ms_for_frames(boundaries.head_frames, u64::from(fmt.sample_rate));
    let detected_tail_ms = ms_for_frames(boundaries.tail_frames, u64::from(fmt.sample_rate));

    Ok(TransformReport {
        original_duration_ms,
        resulting_duration_ms,
        detected_head_silence_ms: detected_head_ms,
        detected_tail_silence_ms: detected_tail_ms,
        sample_rate: fmt.sample_rate,
        channels: fmt.channels,
        bits_per_sample: fmt.bits_per_sample,
        preserved_chunks,
        fade_out_applied,
        // -inf / nan would print as such in a queue row, so drop them and
        // let the UI treat the field as "no measurement".
        fade_out_detect_rms_dbfs: fade_out_detect_rms_dbfs.filter(|v| v.is_finite()),
    })
}

fn write_riff_buffered<W: std::io::Write>(
    output: &Path,
    target: W,
    riff: &RiffFile,
) -> AppResult<()> {
    use std::io::Write as _;
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, target);
    riff.emit(&mut writer)
        .map_err(|error| error.at_path("write", output))?;
    writer.flush().map_err(|source| AppError::Filesystem {
        stage: "write",
        path: output.to_path_buf(),
        source,
    })?;
    Ok(())
}

pub fn normalize_file(
    input: &Path,
    output: &Path,
    config: &NormalizeConfig,
) -> AppResult<NormalizeReport> {
    let mut riff = RiffFile::read(input).map_err(|error| error.at_path("read", input))?;
    let transform =
        transform_in_memory(&mut riff, config).map_err(|error| error.at_path("convert", input))?;
    write_noclobber(output, |file| write_riff_buffered(output, file, &riff))?;

    Ok(NormalizeReport {
        input_path: input.display().to_string(),
        output_path: output.display().to_string(),
        original_duration_ms: transform.original_duration_ms,
        resulting_duration_ms: transform.resulting_duration_ms,
        detected_head_silence_ms: transform.detected_head_silence_ms,
        detected_tail_silence_ms: transform.detected_tail_silence_ms,
        sample_rate: transform.sample_rate,
        channels: transform.channels,
        bits_per_sample: transform.bits_per_sample,
        preserved_chunks: transform.preserved_chunks,
        fade_out_applied: transform.fade_out_applied,
        fade_out_detect_rms_dbfs: transform.fade_out_detect_rms_dbfs,
    })
}

/// Evaluate the auto fade-out feature and mutate `body` in place when the
/// threshold is reached. Returns `(applied, detect_rms_dbfs)` so callers
/// can surface both the decision and the measurement in the report.
fn maybe_apply_fade(
    body: &mut [u8],
    fmt: &FmtInfo,
    cfg: Option<&FadeOutConfig>,
) -> AppResult<(bool, Option<f32>)> {
    let Some(cfg) = cfg else {
        return Ok((false, None));
    };
    let window_frames =
        frames_for_duration(u64::from(cfg.detect_window_ms), u64::from(fmt.sample_rate)) as usize;
    let rms = compute_rms_dbfs(body, fmt, window_frames)?;
    if !rms.is_finite() || rms < cfg.threshold_dbfs {
        return Ok((false, Some(rms)));
    }
    let fade_frames =
        frames_for_duration(u64::from(cfg.fade_len_ms), u64::from(fmt.sample_rate)) as usize;
    if fade_frames == 0 {
        return Ok((false, Some(rms)));
    }
    apply_fade_out(body, fmt, fade_frames)?;
    Ok((true, Some(rms)))
}

pub(crate) fn frames_for_duration(duration_ms: u64, sample_rate: u64) -> u64 {
    // `saturating_mul` keeps the core panic-free even for a caller that
    // skips the 10 s cap `session::FadeOut` puts on durations.
    duration_ms.saturating_mul(sample_rate) / 1000
}

pub(crate) fn ms_for_frames(frames: u64, sample_rate: u64) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    frames * 1000 / sample_rate
}

/// Byte length of `frames` silent frames in the input format.
fn silent_pad_len(fmt: &FmtInfo, frames: u64) -> AppResult<usize> {
    let frame_bytes = fmt.frame_bytes();
    usize::try_from(frames)
        .ok()
        .and_then(|f| f.checked_mul(frame_bytes))
        .ok_or_else(|| AppError::Audio("silent padding size overflow".into()))
}

/// Zero-valued fill byte for the input format.
///
/// 8-bit PCM uses 0x80 (unsigned offset-binary zero); every other format
/// uses 0x00 bytes which corresponds to +0.0 / signed-zero respectively.
fn silent_zero_byte(fmt: &FmtInfo) -> u8 {
    match (fmt.effective_tag(), fmt.bits_per_sample) {
        (FmtInfo::TAG_PCM, 8) => 0x80_u8,
        _ => 0x00_u8,
    }
}

#[cfg(test)]
fn silent_bytes(fmt: &FmtInfo, frames: u64) -> AppResult<Vec<u8>> {
    Ok(vec![silent_zero_byte(fmt); silent_pad_len(fmt, frames)?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::riff::{Chunk, RiffFile};
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn fmt_payload_pcm16_mono(sample_rate: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        p.extend_from_slice(&1_u16.to_le_bytes()); // channels
        p.extend_from_slice(&sample_rate.to_le_bytes()); // sample_rate
        p.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte_rate
        p.extend_from_slice(&2_u16.to_le_bytes()); // block_align
        p.extend_from_slice(&16_u16.to_le_bytes()); // bits_per_sample
        p
    }

    fn fmt_pcm_mono(sample_rate: u32, bits_per_sample: u16) -> FmtInfo {
        let sample_bytes = bits_per_sample / 8;
        FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 1,
            sample_rate,
            byte_rate: sample_rate * u32::from(sample_bytes),
            block_align: sample_bytes,
            bits_per_sample,
            sub_format_tag: None,
        }
    }

    fn build_riff_with(chunks: Vec<Chunk>) -> Vec<u8> {
        let riff = RiffFile { chunks };
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        riff.emit_to_cursor(&mut cursor).unwrap();
        out
    }

    impl RiffFile {
        fn emit_to_cursor<W: Write>(&self, w: &mut W) -> std::io::Result<()> {
            use byteorder::{ByteOrder, LittleEndian};
            let total_payload: u64 = self.chunks.iter().map(Chunk::on_disk_size).sum();
            let riff_size = 4 + total_payload;
            w.write_all(b"RIFF")?;
            let mut size_le = [0_u8; 4];
            LittleEndian::write_u32(&mut size_le, riff_size as u32);
            w.write_all(&size_le)?;
            w.write_all(b"WAVE")?;
            for chunk in &self.chunks {
                w.write_all(&chunk.id)?;
                let mut len_le = [0_u8; 4];
                LittleEndian::write_u32(&mut len_le, chunk.payload.len() as u32);
                w.write_all(&len_le)?;
                w.write_all(&chunk.payload)?;
                if chunk.payload.len() % 2 == 1 {
                    w.write_all(&[0_u8])?;
                }
            }
            Ok(())
        }
    }

    fn write_test_wav(
        sample_rate: u32,
        head_silence_frames: usize,
        body_frames: usize,
        tail_silence_frames: usize,
        metadata: Option<(&[u8; 4], &[u8])>,
    ) -> NamedTempFile {
        let mut data: Vec<u8> = Vec::new();
        data.extend(std::iter::repeat_n(0_u8, head_silence_frames * 2));
        let active: Vec<u8> = (0..body_frames)
            .flat_map(|i| ((i as i16).wrapping_mul(1000) ^ 0x1234).to_le_bytes())
            .collect();
        data.extend_from_slice(&active);
        data.extend(std::iter::repeat_n(0_u8, tail_silence_frames * 2));

        let mut chunks: Vec<Chunk> = Vec::new();
        chunks.push(Chunk {
            id: *b"fmt ",
            payload: fmt_payload_pcm16_mono(sample_rate),
        });
        if let Some((id, payload)) = metadata {
            chunks.push(Chunk {
                id: *id,
                payload: payload.to_vec(),
            });
        }
        chunks.push(Chunk {
            id: *b"data",
            payload: data.clone(),
        });

        let bytes = build_riff_with(chunks);
        let mut tmp = NamedTempFile::new().expect("tmp");
        tmp.write_all(&bytes).expect("write");
        tmp
    }

    #[test]
    fn round_trips_and_normalizes_head_tail() {
        let sample_rate = 48_000_u32;
        let input = write_test_wav(
            sample_rate,
            24_000, // 500 ms silence (matches target)
            48_000, // 1000 ms body
            12_000, // 250 ms silence
            None,
        );
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");

        let report = normalize_file(input.path(), &output_path, &NormalizeConfig::default())
            .expect("normalize");

        // Target: 500 ms head + 1000 ms body + 1000 ms tail.
        let expected_ms = 500 + 1000 + 1000;
        assert_eq!(report.original_duration_ms, 500 + 1000 + 250);
        assert_eq!(report.detected_head_silence_ms, 500);
        assert_eq!(report.detected_tail_silence_ms, 250);
        assert_eq!(report.resulting_duration_ms, expected_ms);
        assert_eq!(report.sample_rate, sample_rate);
        assert_eq!(report.channels, 1);
        assert_eq!(report.bits_per_sample, 16);
    }

    #[test]
    fn fully_silent_input_is_replaced_with_target_padding() {
        let input = write_test_wav(1_000, 20, 0, 0, None);
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");

        let report = normalize_file(input.path(), &output_path, &NormalizeConfig::default())
            .expect("normalize fully silent input");

        assert_eq!(report.original_duration_ms, 20);
        assert_eq!(report.detected_head_silence_ms, 20);
        assert_eq!(report.detected_tail_silence_ms, 0);
        assert_eq!(report.resulting_duration_ms, 1_500);
    }

    #[test]
    fn normalization_accepts_more_trailing_than_leading_silence() {
        let input = write_test_wav(1_000, 10, 100, 20, None);
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");

        let report = normalize_file(input.path(), &output_path, &NormalizeConfig::default())
            .expect("normalize asymmetric silence");

        assert_eq!(report.detected_head_silence_ms, 10);
        assert_eq!(report.detected_tail_silence_ms, 20);
    }

    fn write_wav_with_body_samples(sample_rate: u32, body: &[i16]) -> NamedTempFile {
        // Build a minimal WAV with a loud body flanked by short silences
        // so head/tail silence detection trims only the zero regions. The
        // body is emitted verbatim so callers can control its loudness.
        let mut data: Vec<u8> = Vec::new();
        data.extend(std::iter::repeat_n(0_u8, 4_800 * 2)); // 100 ms silence head
        data.extend(body.iter().flat_map(|s| s.to_le_bytes()));
        data.extend(std::iter::repeat_n(0_u8, 4_800 * 2)); // 100 ms silence tail

        let chunks = vec![
            Chunk {
                id: *b"fmt ",
                payload: fmt_payload_pcm16_mono(sample_rate),
            },
            Chunk {
                id: *b"data",
                payload: data.clone(),
            },
        ];
        let bytes = build_riff_with(chunks);
        let mut tmp = NamedTempFile::new().expect("tmp");
        tmp.write_all(&bytes).expect("write");
        tmp
    }

    #[test]
    fn fade_out_applied_when_tail_exceeds_threshold() {
        let sample_rate = 48_000_u32;
        // 1 s of full-scale positive DC: trivially loud, RMS = 0 dBFS.
        let body: Vec<i16> = vec![i16::MAX; sample_rate as usize];
        let input = write_wav_with_body_samples(sample_rate, &body);
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");

        let cfg = NormalizeConfig {
            fade_out: Some(FadeOutConfig {
                fade_len_ms: 200,
                threshold_dbfs: -30.0,
                detect_window_ms: 100,
            }),
            ..Default::default()
        };
        let report = normalize_file(input.path(), &output_path, &cfg).expect("normalize");

        assert!(report.fade_out_applied, "fade should have been applied");
        let rms = report.fade_out_detect_rms_dbfs.expect("rms measured");
        assert!(rms >= -30.0, "measured rms should be ≥ threshold: {rms}");

        // Inspect output: the last audible frame before the tail pad must
        // be silenced by the fade. The tail pad region is tail_ms = 1000 ms
        // of 0-valued PCM16, so the frame just before it should be ~0 too.
        let out_bytes = std::fs::read(&output_path).expect("read");
        // data chunk is at the end; tail is all zeros regardless, but the
        // frame immediately before the tail pad is where the fade lands.
        // We only assert the feature was applied; byte-level position
        // verification is covered by fade.rs unit tests.
        let _ = out_bytes;
    }

    #[test]
    fn fade_out_skipped_when_tail_below_threshold() {
        let sample_rate = 48_000_u32;
        // Body amplitude = i16::MAX / 256 ≈ -48 dBFS RMS (quiet but not
        // silent enough to be trimmed by the default -60 dBFS threshold).
        let quiet = i16::MAX / 256;
        let body: Vec<i16> = vec![quiet; sample_rate as usize];
        let input = write_wav_with_body_samples(sample_rate, &body);
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");

        let cfg = NormalizeConfig {
            fade_out: Some(FadeOutConfig {
                fade_len_ms: 200,
                threshold_dbfs: -30.0,
                detect_window_ms: 100,
            }),
            ..Default::default()
        };
        let report = normalize_file(input.path(), &output_path, &cfg).expect("normalize");

        assert!(!report.fade_out_applied, "fade should have been skipped");
        let rms = report.fade_out_detect_rms_dbfs.expect("rms measured");
        assert!(rms < -30.0, "measured rms should be below threshold: {rms}");
    }

    #[test]
    fn fade_out_disabled_leaves_flags_cleared() {
        let input = write_test_wav(48_000, 24_000, 48_000, 12_000, None);
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");
        let report = normalize_file(input.path(), &output_path, &NormalizeConfig::default())
            .expect("normalize");
        assert!(!report.fade_out_applied);
        assert!(report.fade_out_detect_rms_dbfs.is_none());
    }

    #[test]
    fn fade_out_is_applied_when_rms_equals_the_threshold() {
        let fmt = fmt_pcm_mono(1_000, 16);
        let mut body = [i16::MAX.to_le_bytes(), i16::MAX.to_le_bytes()].concat();
        let rms = compute_rms_dbfs(&body, &fmt, 2).expect("rms");
        let config = FadeOutConfig {
            fade_len_ms: 1,
            threshold_dbfs: rms,
            detect_window_ms: 2,
        };

        let (applied, detected_rms) =
            maybe_apply_fade(&mut body, &fmt, Some(&config)).expect("fade");

        assert!(applied);
        assert_eq!(detected_rms, Some(rms));
    }

    #[test]
    fn silent_bytes_uses_unsigned_pcm_zero_only_for_pcm8() {
        let pcm8 = fmt_pcm_mono(8_000, 8);
        let pcm16 = fmt_pcm_mono(8_000, 16);

        assert_eq!(silent_bytes(&pcm8, 3).expect("pcm8 silence"), [0x80; 3]);
        assert_eq!(silent_bytes(&pcm16, 3).expect("pcm16 silence"), [0; 6]);
    }

    #[test]
    fn preserves_bext_metadata_chunk() {
        let payload = b"bext-sample-payload-for-preservation-testing".as_ref();
        let input = write_test_wav(44_100, 10_000, 20_000, 10_000, Some((b"bext", payload)));
        let output = NamedTempFile::new().expect("tmp");
        let output_path = output.path().to_path_buf();
        output.close().expect("remove placeholder");
        let report = normalize_file(input.path(), &output_path, &NormalizeConfig::default())
            .expect("normalize");

        assert!(report.preserved_chunks.iter().any(|c| c == "bext"));

        // The bext chunk must appear in the output byte-exactly.
        let out_bytes = std::fs::read(&output_path).expect("read");
        let needle = payload;
        let found = out_bytes.windows(needle.len()).any(|w| w == needle);
        assert!(found, "bext payload not found in output");
    }

    #[test]
    fn existing_final_and_input_are_byte_unchanged_after_conflict() {
        let input = write_test_wav(48_000, 10_000, 20_000, 10_000, None);
        let input_before = std::fs::read(input.path()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("protected.wav");
        std::fs::write(&output, b"sentinel").unwrap();

        let error = normalize_file(input.path(), &output, &NormalizeConfig::default()).unwrap_err();
        assert!(matches!(error, AppError::OutputConflict(_)));
        assert_eq!(std::fs::read(input.path()).unwrap(), input_before);
        assert_eq!(std::fs::read(&output).unwrap(), b"sentinel");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_riff_buffered_attaches_write_stage_and_output_path_on_flush_error() {
        struct FailOnWrite;
        impl std::io::Write for FailOnWrite {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated disk full during flush"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = std::path::PathBuf::from("C:/out/normalized.wav");
        let riff = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_payload_pcm16_mono(48_000),
                },
                Chunk {
                    id: *b"data",
                    payload: vec![0_u8; 64],
                },
            ],
        };

        let err = write_riff_buffered(&output, FailOnWrite, &riff).unwrap_err();
        assert_eq!(err.code(), "io_error");
        assert_eq!(err.stage(), "write");
        assert_eq!(err.path(), Some(output.as_path()));
        assert!(err.to_string().contains("simulated disk full during flush"));
    }
}
