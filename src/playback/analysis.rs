//! Streaming read-only WAV analysis for preview playback.
//!
//! Performs silence boundary detection, auto fade-out evaluation, and 160-bin
//! waveform envelope extraction without loading the full PCM `data` chunk into
//! memory. Uses the exact window framing, RMS threshold, and codec math of
//! [`crate::audio::silence`] and [`crate::audio::normalize`] so virtual
//! preview matches real conversion bit-for-bit.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use crate::audio::fade::cos_squared_gain;
use crate::audio::normalize::{frames_for_duration, FadeOutConfig, NormalizeConfig};
use crate::audio::riff::{FmtInfo, RiffAudioLayout, RiffFile};
use crate::audio::silence::{
    compute_rms_dbfs, dbfs_to_linear, window_rms, window_size_frames, SampleCodec,
    SilenceBoundaries, SilenceConfig,
};
use crate::error::{AppError, AppResult};
use crate::pipeline::plan::is_reparse_or_symlink;

/// Number of bins in the lightweight seek-bar waveform envelope (design §3.2).
pub const ENVELOPE_BINS: usize = 160;

/// Short seek window sampled per envelope bin for long WAV files (design §3.2).
const ENVELOPE_WINDOW_FRAMES: u64 = 1024;

/// Streaming read chunk size (64 KiB) for head/tail silence scanning.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum fade-detection window read in one shot before switching to chunked
/// sum-of-squares accumulation (caps peak memory at ~1 MiB even for extreme
/// 10 s / 192 kHz / multi-channel inputs).
const MAX_SINGLE_RMS_BYTES: usize = 1024 * 1024;

/// Result of lightweight streaming WAV analysis for preview playback.
#[derive(Debug, Clone)]
pub struct WavAnalysis {
    pub fmt: FmtInfo,
    pub data_offset: u64,
    pub data_len: u64,
    pub original_frames: u64,
    pub boundaries: SilenceBoundaries,
    pub body_frames: u64,
    pub fade_out_applied: bool,
    pub fade_out_detect_rms_dbfs: Option<f32>,
    /// Start frame of the fade-out relative to the trimmed body (`0..=body_frames`).
    pub fade_start_body_frame: u64,
    /// Number of body frames spanned by the fade-out (`0` when not applied).
    pub fade_len_frames: u64,
    /// 160-bin peak envelope (`0..=255`) over the original unedited WAV timeline.
    pub before_envelope: [u8; ENVELOPE_BINS],
    /// 160-bin peak envelope (`0..=255`) over the trimmed body `[detected_head .. detected_head + body_frames)`.
    pub body_envelope: [u8; ENVELOPE_BINS],
}

impl WavAnalysis {
    #[must_use]
    pub const fn is_all_silent(&self) -> bool {
        self.body_frames == 0
    }
}

/// Opens `path` read-only after rejecting symlinks, NTFS reparse points, and
/// non-regular files (`docs/ARCHITECTURE.md` §6 & §30).
pub(crate) fn open_validated_readonly(path: &Path) -> AppResult<File> {
    let meta = std::fs::symlink_metadata(path).map_err(|source| map_open_error(path, source))?;
    if is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
        return Err(AppError::InvalidPath {
            path: path.to_path_buf(),
            detail: "playback requires a regular file (symlinks and reparse points are rejected)"
                .into(),
        });
    }
    let file = File::open(path).map_err(|source| map_open_error(path, source))?;
    let opened_meta = file
        .metadata()
        .map_err(|source| map_open_error(path, source))?;
    if !opened_meta.file_type().is_file() {
        return Err(AppError::InvalidPath {
            path: path.to_path_buf(),
            detail: "opened playback target is not a regular file".into(),
        });
    }
    Ok(file)
}

fn map_open_error(path: &Path, source: std::io::Error) -> AppError {
    if source.kind() == ErrorKind::NotFound {
        AppError::PlaybackFileMissing {
            path: path.to_path_buf(),
            detail: source.to_string(),
        }
    } else {
        AppError::Filesystem {
            stage: "playback",
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Scans top-level RIFF layout (`fmt ` + first `data` range) directly from an
/// already-validated read-only `File` without reading or allocating any `data`
/// or ancillary (`JUNK`, `LIST`, `id3 `, `bext`, etc.) chunk payloads.
fn scan_riff_from_file(file: &mut File) -> AppResult<RiffAudioLayout> {
    let file_len = file.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    RiffFile::parse_audio_layout(file, file_len)
}

/// Analyzes a WAV file via read-only streaming seeks (~256 KiB peak memory).
///
/// When `normalize` is `Some(cfg)`, head/tail silence boundaries and optional
/// auto fade-out are evaluated with exact mathematical parity to
/// [`crate::audio::normalize::transform_in_memory`]. When `normalize` is
/// `None`, no trimming or fade is applied and the full audio forms the body.
pub fn analyze_wav_streaming(
    path: &Path,
    normalize: Option<&NormalizeConfig>,
) -> AppResult<WavAnalysis> {
    analyze_wav_streaming_cancellable(path, normalize, &|| false)?
        .ok_or_else(|| AppError::Playback("WAV analysis unexpectedly cancelled".into()))
}

/// Cancellable variant of [`analyze_wav_streaming`].
///
/// Checks `is_cancelled()` on every 64 KiB scan chunk and every envelope bin so
/// closing the app (`guard_close`), switching tracks, or stopping playback
/// aborts even a multi-GiB all-silent WAV scan in `< 5 ms` and immediately
/// releases the OS `File` handle (design §2.5).
pub(crate) fn analyze_wav_streaming_cancellable(
    path: &Path,
    normalize: Option<&NormalizeConfig>,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<WavAnalysis>> {
    if is_cancelled() {
        return Ok(None);
    }
    let mut file = open_validated_readonly(path)?;
    let layout = scan_riff_from_file(&mut file).map_err(|err| err.at_path("playback", path))?;
    if is_cancelled() {
        return Ok(None);
    }
    let fmt = layout.fmt;
    let data_offset = layout.data_offset;
    let data_len = layout.data_len;

    let frame_bytes = fmt.frame_bytes();
    if frame_bytes == 0 {
        return Err(AppError::Audio("frame size is zero".into()).at_path("playback", path));
    }
    if !data_len.is_multiple_of(frame_bytes as u64) {
        return Err(AppError::Audio(format!(
            "data chunk size {data_len} is not a multiple of frame size {frame_bytes}"
        ))
        .at_path("playback", path));
    }
    let codec = SampleCodec::for_fmt(&fmt).map_err(|err| err.at_path("playback", path))?;
    let original_frames = data_len / (frame_bytes as u64);

    let (boundaries, body_frames, fade_out_applied, fade_out_detect_rms_dbfs, fade_start, fade_len) =
        if let Some(cfg) = normalize {
            let silence_cfg = SilenceConfig {
                threshold_dbfs: cfg.silence_threshold_dbfs,
                window_ms: 10,
            };
            let Some(boundaries) = detect_boundaries_streaming(
                &mut file,
                data_offset,
                original_frames,
                &fmt,
                codec,
                &silence_cfg,
                is_cancelled,
            )?
            else {
                return Ok(None);
            };
            let body_frames = original_frames
                .saturating_sub(boundaries.head_frames)
                .saturating_sub(boundaries.tail_frames);
            let Some(fade) = detect_fade_streaming(
                &mut file,
                data_offset,
                boundaries.head_frames,
                body_frames,
                &fmt,
                codec,
                cfg.fade_out.as_ref(),
                is_cancelled,
            )?
            else {
                return Ok(None);
            };
            (
                boundaries,
                body_frames,
                fade.applied,
                fade.detect_rms_dbfs,
                fade.start_body_frame,
                fade.len_frames,
            )
        } else {
            (
                SilenceBoundaries {
                    head_frames: 0,
                    tail_frames: 0,
                    total_frames: original_frames,
                },
                original_frames,
                false,
                None,
                original_frames,
                0,
            )
        };

    let Some(before_envelope) = extract_envelope_streaming(
        &mut file,
        data_offset,
        0,
        original_frames,
        &fmt,
        codec,
        is_cancelled,
    )?
    else {
        return Ok(None);
    };
    let body_envelope = if boundaries.head_frames == 0 && boundaries.tail_frames == 0 {
        before_envelope
    } else {
        let Some(env) = extract_envelope_streaming(
            &mut file,
            data_offset,
            boundaries.head_frames,
            body_frames,
            &fmt,
            codec,
            is_cancelled,
        )?
        else {
            return Ok(None);
        };
        env
    };

    Ok(Some(WavAnalysis {
        fmt,
        data_offset,
        data_len,
        original_frames,
        boundaries,
        body_frames,
        fade_out_applied,
        fade_out_detect_rms_dbfs,
        fade_start_body_frame: fade_start,
        fade_len_frames: fade_len,
        before_envelope,
        body_envelope,
    }))
}

/// Projects the trimmed body's 160-bin waveform envelope onto a virtual
/// normalized timeline (`target_head + body + target_tail`) in O(1) time with
/// zero disk I/O, applying the `cos²` fade curve to bins inside the fade zone.
#[must_use]
pub fn project_after_envelope(
    body_envelope: &[u8; ENVELOPE_BINS],
    target_head_frames: u64,
    body_frames: u64,
    target_tail_frames: u64,
    fade_out_applied: bool,
    fade_start_body_frame: u64,
    fade_len_frames: u64,
) -> [u8; ENVELOPE_BINS] {
    let mut out = [0_u8; ENVELOPE_BINS];
    let total_frames = target_head_frames
        .saturating_add(body_frames)
        .saturating_add(target_tail_frames);
    if total_frames == 0 || body_frames == 0 {
        return out;
    }

    let body_end_in_timeline = target_head_frames.saturating_add(body_frames);
    let bins = ENVELOPE_BINS as u64;

    for (bin_idx, slot) in out.iter_mut().enumerate() {
        let bin_start = (bin_idx as u64).saturating_mul(total_frames) / bins;
        let bin_end = ((bin_idx as u64 + 1).saturating_mul(total_frames) / bins)
            .max(bin_start.saturating_add(1))
            .min(total_frames);

        // Intersection with [target_head_frames, body_end_in_timeline).
        let overlap_start = bin_start.max(target_head_frames);
        let overlap_end = bin_end.min(body_end_in_timeline);
        if overlap_start >= overlap_end {
            continue;
        }

        let rel_start = overlap_start - target_head_frames;
        let rel_end = overlap_end - target_head_frames;

        let src_bin_start = ((rel_start.saturating_mul(bins)) / body_frames).min(bins - 1) as usize;
        let src_bin_end = (((rel_end.saturating_sub(1)).saturating_mul(bins)) / body_frames)
            .min(bins - 1) as usize;

        let mut peak = 0_u8;
        for &v in &body_envelope[src_bin_start..=src_bin_end] {
            if v > peak {
                peak = v;
            }
        }

        if fade_out_applied && fade_len_frames > 0 {
            let rel_mid = rel_start + (rel_end - rel_start) / 2;
            if rel_mid >= fade_start_body_frame {
                let fade_idx = (rel_mid - fade_start_body_frame) as usize;
                let gain = cos_squared_gain(fade_idx, fade_len_frames as usize);
                peak = ((f32::from(peak) * gain).round().clamp(0.0, 255.0)) as u8;
            }
        }

        *slot = peak;
    }

    out
}

fn detect_boundaries_streaming(
    file: &mut File,
    data_offset: u64,
    total_frames: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    config: &SilenceConfig,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<SilenceBoundaries>> {
    if total_frames == 0 {
        return Ok(Some(SilenceBoundaries {
            head_frames: 0,
            tail_frames: 0,
            total_frames: 0,
        }));
    }

    let window_frames = window_size_frames(fmt.sample_rate, config.window_ms);
    let threshold_linear = dbfs_to_linear(config.threshold_dbfs);

    let Some(head_frames) = scan_head_streaming(
        file,
        data_offset,
        total_frames,
        fmt,
        codec,
        window_frames,
        threshold_linear,
        is_cancelled,
    )?
    else {
        return Ok(None);
    };

    let tail_frames = if head_frames >= total_frames {
        0
    } else {
        let Some(tail) = scan_tail_streaming(
            file,
            data_offset,
            total_frames,
            fmt,
            codec,
            window_frames,
            threshold_linear,
            head_frames,
            is_cancelled,
        )?
        else {
            return Ok(None);
        };
        tail
    };

    let clamped_tail = if head_frames.saturating_add(tail_frames) > total_frames {
        total_frames.saturating_sub(head_frames)
    } else {
        tail_frames
    };

    Ok(Some(SilenceBoundaries {
        head_frames,
        tail_frames: clamped_tail,
        total_frames,
    }))
}

fn windows_per_chunk(window_frames: u64, frame_bytes: usize) -> AppResult<u64> {
    let win_bytes = usize::try_from(window_frames)
        .ok()
        .and_then(|w| w.checked_mul(frame_bytes))
        .ok_or_else(|| AppError::Audio("silence window size overflow".into()))?;
    if win_bytes == 0 {
        return Err(AppError::Audio("silence window size is zero".into()));
    }
    Ok((STREAM_CHUNK_BYTES / win_bytes).max(1) as u64)
}

#[allow(clippy::too_many_arguments)]
fn scan_head_streaming(
    file: &mut File,
    data_offset: u64,
    total_frames: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    window_frames: u64,
    threshold: f32,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<u64>> {
    let frame_bytes = fmt.frame_bytes();
    let per_chunk = windows_per_chunk(window_frames, frame_bytes)?;
    let chunk_frames_cap = window_frames.saturating_mul(per_chunk);
    let buf_cap = usize::try_from(chunk_frames_cap)
        .ok()
        .and_then(|f| f.checked_mul(frame_bytes))
        .ok_or_else(|| AppError::Audio("streaming buffer size overflow".into()))?;

    let mut buf = vec![0_u8; buf_cap];
    file.seek(SeekFrom::Start(data_offset))?;

    let mut frame_index = 0_u64;
    while frame_index < total_frames {
        if is_cancelled() {
            return Ok(None);
        }
        let frames_to_read = (total_frames - frame_index).min(chunk_frames_cap);
        let bytes_to_read = (frames_to_read as usize) * frame_bytes;
        file.read_exact(&mut buf[..bytes_to_read])?;

        let mut local_frame = 0_u64;
        while local_frame < frames_to_read {
            let local_end = (local_frame + window_frames).min(frames_to_read);
            let start_byte = (local_frame as usize) * frame_bytes;
            let end_byte = (local_end as usize) * frame_bytes;
            let rms = window_rms(&buf[start_byte..end_byte], fmt, &codec);
            if rms >= threshold {
                return Ok(Some(frame_index + local_frame));
            }
            local_frame = local_end;
        }
        frame_index += frames_to_read;
    }

    Ok(Some(total_frames))
}

#[allow(clippy::too_many_arguments)]
fn scan_tail_streaming(
    file: &mut File,
    data_offset: u64,
    total_frames: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    window_frames: u64,
    threshold: f32,
    stop_frame: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<u64>> {
    let frame_bytes = fmt.frame_bytes();
    let per_chunk = windows_per_chunk(window_frames, frame_bytes)?;
    let chunk_frames_cap = window_frames.saturating_mul(per_chunk);
    let buf_cap = usize::try_from(chunk_frames_cap)
        .ok()
        .and_then(|f| f.checked_mul(frame_bytes))
        .ok_or_else(|| AppError::Audio("streaming buffer size overflow".into()))?;

    let mut buf = vec![0_u8; buf_cap];
    let mut trailing_silence = 0_u64;
    let mut frame_cursor = total_frames;

    // Mirror `silence.rs::scan_tail` window alignment strictly from the end:
    // every window covers `[frame_cursor.saturating_sub(window_frames) .. frame_cursor)`.
    while frame_cursor > stop_frame {
        if is_cancelled() {
            return Ok(None);
        }
        let windows_until_stop = (frame_cursor - stop_frame).div_ceil(window_frames);
        let batch_windows = windows_until_stop.min(per_chunk).max(1);
        let batch_span = batch_windows.saturating_mul(window_frames);
        let block_start = frame_cursor.saturating_sub(batch_span);
        let block_frames = frame_cursor - block_start;
        let bytes_to_read = (block_frames as usize) * frame_bytes;

        let seek_pos = data_offset
            .checked_add(block_start.saturating_mul(frame_bytes as u64))
            .ok_or_else(|| AppError::Audio("file offset overflow".into()))?;
        file.seek(SeekFrom::Start(seek_pos))?;
        file.read_exact(&mut buf[..bytes_to_read])?;

        let mut local_cursor = block_frames;
        while frame_cursor > stop_frame && local_cursor > 0 {
            let win_len = window_frames.min(frame_cursor);
            let local_start = local_cursor - win_len;
            let start_byte = (local_start as usize) * frame_bytes;
            let end_byte = (local_cursor as usize) * frame_bytes;
            let rms = window_rms(&buf[start_byte..end_byte], fmt, &codec);
            if rms >= threshold {
                return Ok(Some(trailing_silence));
            }
            trailing_silence += win_len;
            frame_cursor -= win_len;
            local_cursor = local_start;
        }
    }

    Ok(Some(trailing_silence))
}

struct FadeDecision {
    applied: bool,
    detect_rms_dbfs: Option<f32>,
    start_body_frame: u64,
    len_frames: u64,
}

#[allow(clippy::too_many_arguments)]
fn detect_fade_streaming(
    file: &mut File,
    data_offset: u64,
    body_start_frame: u64,
    body_frames: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    cfg: Option<&FadeOutConfig>,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<FadeDecision>> {
    if is_cancelled() {
        return Ok(None);
    }
    let Some(cfg) = cfg else {
        return Ok(Some(FadeDecision {
            applied: false,
            detect_rms_dbfs: None,
            start_body_frame: body_frames,
            len_frames: 0,
        }));
    };

    let window_frames =
        frames_for_duration(u64::from(cfg.detect_window_ms), u64::from(fmt.sample_rate));
    if body_frames == 0 || window_frames == 0 {
        // Matches `normalize.rs::transform_in_memory`, which drops non-finite `-inf` RMS.
        return Ok(Some(FadeDecision {
            applied: false,
            detect_rms_dbfs: None,
            start_body_frame: body_frames,
            len_frames: 0,
        }));
    }

    let take_frames = window_frames.min(body_frames);
    let rms_start_file_frame = body_start_frame + (body_frames - take_frames);
    let Some(rms) = compute_trailing_rms_dbfs_streaming(
        file,
        data_offset,
        rms_start_file_frame,
        take_frames,
        fmt,
        codec,
        is_cancelled,
    )?
    else {
        return Ok(None);
    };

    let reported_rms = rms.is_finite().then_some(rms);
    if !rms.is_finite() || rms < cfg.threshold_dbfs {
        return Ok(Some(FadeDecision {
            applied: false,
            detect_rms_dbfs: reported_rms,
            start_body_frame: body_frames,
            len_frames: 0,
        }));
    }

    let requested_fade_frames =
        frames_for_duration(u64::from(cfg.fade_len_ms), u64::from(fmt.sample_rate));
    if requested_fade_frames == 0 {
        return Ok(Some(FadeDecision {
            applied: false,
            detect_rms_dbfs: reported_rms,
            start_body_frame: body_frames,
            len_frames: 0,
        }));
    }

    let applied_frames = requested_fade_frames.min(body_frames);
    Ok(Some(FadeDecision {
        applied: true,
        detect_rms_dbfs: reported_rms,
        start_body_frame: body_frames - applied_frames,
        len_frames: applied_frames,
    }))
}

fn compute_trailing_rms_dbfs_streaming(
    file: &mut File,
    data_offset: u64,
    start_frame: u64,
    frame_count: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<f32>> {
    if is_cancelled() {
        return Ok(None);
    }
    let frame_bytes = fmt.frame_bytes();
    let total_bytes = frame_count.saturating_mul(frame_bytes as u64);
    let seek_pos = data_offset
        .checked_add(start_frame.saturating_mul(frame_bytes as u64))
        .ok_or_else(|| AppError::Audio("file offset overflow".into()))?;
    file.seek(SeekFrom::Start(seek_pos))?;

    if total_bytes <= MAX_SINGLE_RMS_BYTES as u64 {
        let mut buf = vec![0_u8; total_bytes as usize];
        file.read_exact(&mut buf)?;
        return compute_rms_dbfs(&buf, fmt, frame_count as usize).map(Some);
    }

    // Bounded-memory fallback for extreme windows (> 1 MiB).
    let chunk_frames = (STREAM_CHUNK_BYTES / frame_bytes).max(1) as u64;
    let mut buf = vec![0_u8; (chunk_frames as usize) * frame_bytes];
    let mut remaining = frame_count;
    let mut sum_sq = 0.0_f64;
    let sample_bytes = codec.sample_bytes();
    let channels = usize::from(fmt.channels);

    while remaining > 0 {
        if is_cancelled() {
            return Ok(None);
        }
        let take = remaining.min(chunk_frames);
        let bytes = (take as usize) * frame_bytes;
        file.read_exact(&mut buf[..bytes])?;
        for frame in buf[..bytes].chunks_exact(frame_bytes) {
            for ch in 0..channels {
                let s = codec.decode(&frame[ch * sample_bytes..(ch + 1) * sample_bytes]);
                let v = f64::from(s);
                sum_sq += v * v;
            }
        }
        remaining -= take;
    }

    let sample_count = (frame_count as f64) * (channels as f64);
    let linear = (sum_sq / sample_count).sqrt() as f32;
    if linear <= f32::EPSILON {
        return Ok(Some(f32::NEG_INFINITY));
    }
    Ok(Some(20.0_f32 * linear.log10()))
}

fn extract_envelope_streaming(
    file: &mut File,
    data_offset: u64,
    region_start_frame: u64,
    region_frames: u64,
    fmt: &FmtInfo,
    codec: SampleCodec,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<Option<[u8; ENVELOPE_BINS]>> {
    if is_cancelled() {
        return Ok(None);
    }
    let mut envelope = [0_u8; ENVELOPE_BINS];
    if region_frames == 0 {
        return Ok(Some(envelope));
    }

    let frame_bytes = fmt.frame_bytes();
    let sample_bytes = codec.sample_bytes();
    let channels = usize::from(fmt.channels);
    let bins = ENVELOPE_BINS as u64;

    // Fast path for short files (<= 64 KiB): read the region in one sequential
    // I/O rather than issuing 160 small seeks.
    let region_bytes = region_frames.saturating_mul(frame_bytes as u64);
    if region_bytes <= STREAM_CHUNK_BYTES as u64 {
        let seek_pos = data_offset
            .checked_add(region_start_frame.saturating_mul(frame_bytes as u64))
            .ok_or_else(|| AppError::Audio("file offset overflow".into()))?;
        file.seek(SeekFrom::Start(seek_pos))?;
        let mut buf = vec![0_u8; region_bytes as usize];
        file.read_exact(&mut buf)?;

        for (bin_idx, slot) in envelope.iter_mut().enumerate() {
            let start_f = (bin_idx as u64).saturating_mul(region_frames) / bins;
            let end_f = ((bin_idx as u64 + 1).saturating_mul(region_frames) / bins)
                .max(start_f.saturating_add(1))
                .min(region_frames);
            let slice = &buf[(start_f as usize) * frame_bytes..(end_f as usize) * frame_bytes];
            *slot = peak_u8(slice, frame_bytes, sample_bytes, channels, codec);
        }
        return Ok(Some(envelope));
    }

    // Long file path: sample up to ENVELOPE_WINDOW_FRAMES per bin (~300 KB total I/O).
    let max_window_frames = (region_frames / bins).clamp(1, ENVELOPE_WINDOW_FRAMES);
    let mut buf = vec![0_u8; (max_window_frames as usize) * frame_bytes];

    for (bin_idx, slot) in envelope.iter_mut().enumerate() {
        if is_cancelled() {
            return Ok(None);
        }
        let bin_start = (bin_idx as u64).saturating_mul(region_frames) / bins;
        let bin_end = ((bin_idx as u64 + 1).saturating_mul(region_frames) / bins)
            .max(bin_start.saturating_add(1))
            .min(region_frames);
        let bin_span = bin_end - bin_start;
        let sample_frames = bin_span.min(max_window_frames);
        // Center the probe window inside the bin.
        let probe_rel = bin_start + (bin_span - sample_frames) / 2;
        let file_frame = region_start_frame + probe_rel;
        let seek_pos = data_offset
            .checked_add(file_frame.saturating_mul(frame_bytes as u64))
            .ok_or_else(|| AppError::Audio("file offset overflow".into()))?;
        let bytes_to_read = (sample_frames as usize) * frame_bytes;
        file.seek(SeekFrom::Start(seek_pos))?;
        file.read_exact(&mut buf[..bytes_to_read])?;
        *slot = peak_u8(
            &buf[..bytes_to_read],
            frame_bytes,
            sample_bytes,
            channels,
            codec,
        );
    }

    Ok(Some(envelope))
}

fn peak_u8(
    slice: &[u8],
    frame_bytes: usize,
    sample_bytes: usize,
    channels: usize,
    codec: SampleCodec,
) -> u8 {
    let mut peak = 0.0_f32;
    for frame in slice.chunks_exact(frame_bytes) {
        for ch in 0..channels {
            let s = codec.decode(&frame[ch * sample_bytes..(ch + 1) * sample_bytes]);
            if s.is_finite() {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
        }
    }
    (peak.clamp(0.0, 1.0) * 255.0).round() as u8
}
