//! Audio timeline sources for preview playback.
//!
//! Defines the [`AudioSource`] seam with two adapters:
//! - [`VirtualWavSource`]: zero-write streaming WAV timeline backed by our own
//!   byte-exact RIFF parser and `SampleCodec` (used for Convert `Before` /
//!   `AfterVirtual` / `AfterOutput(Wav)` and WAV tracks in Tag Edit).
//! - [`DecodedFileSource`]: read-only streaming decoder for MP3, OGG Vorbis,
//!   and FLAC backed by `symphonia` (lazy handle open, immediate handle release
//!   on Pause/Stop/EOF to prevent Windows sharing violations).
//!
//! Also hosts [`PlaybackSource`] and the pure coordinate mapping functions
//! shared with [`crate::session::playback`].

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as SymphoniaError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Duration as SymDuration, Timestamp as SymTimestamp};

use crate::audio::fade::{attenuate_sample_f32, cos_squared_gain};
use crate::audio::normalize::{frames_for_duration, NormalizeConfig};
use crate::audio::silence::SampleCodec;
use crate::error::{AppError, AppResult};
use crate::metadata::model::AudioFormat;
use crate::playback::analysis::{
    analyze_wav_streaming_cancellable, open_validated_readonly, project_after_envelope,
    WavAnalysis, ENVELOPE_BINS,
};

/// Read-only audio timeline source delivering interleaved `f32` samples at its
/// native sample rate and channel count.
pub trait AudioSource: Send {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    fn total_frames(&self) -> u64;
    fn position_frames(&self) -> u64;

    /// Seeks to `frame` (clamped to `0..=total_frames()`) and returns the
    /// resulting frame position.
    fn seek_frame(&mut self, frame: u64) -> AppResult<u64>;

    /// Fills `out_interleaved` with up to `out_interleaved.len() / channels`
    /// frames. Returns the number of **frames** written (`0` = end of stream).
    fn read_frames(&mut self, out_interleaved: &mut [f32]) -> AppResult<usize>;

    /// Drops any open OS file handle while retaining logical playback state
    /// and position (called on Pause/Stop to avoid Windows file locks).
    fn release_handle(&mut self);
}

/// Virtual timeline mode for a WAV track before conversion finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavTimelineMode {
    /// Original input WAV frames untouched (`0..original_frames`).
    Before,
    /// Virtual normalized timeline (`target_head + body [+ fade] + target_tail`)
    /// synthesized in memory with zero disk writes.
    AfterVirtual,
}

/// Maps a frame position from `Before` (original WAV) to `AfterVirtual`
/// (normalized virtual timeline), preserving the exact musical body frame
/// (design §1.2).
///
/// - Leading trimmed silence (`pos_before < detected_head`) snaps to `0` so the
///   listener immediately hears the tightened leading silence.
/// - Body (`detected_head ..= detected_head + body_frames`) maps 1:1 to
///   `target_head + (pos_before - detected_head)`.
/// - Trailing trimmed silence snaps to `target_head + body_frames` (start of
///   normalized tail silence).
#[must_use]
pub fn map_before_to_after(
    pos_before: u64,
    detected_head: u64,
    body_frames: u64,
    target_head: u64,
) -> u64 {
    if body_frames == 0 || pos_before < detected_head {
        return 0;
    }
    let body_offset = (pos_before - detected_head).min(body_frames);
    target_head.saturating_add(body_offset)
}

/// Inverse of [`map_before_to_after`]: maps a frame position from
/// `AfterVirtual` back to `Before`, keeping exact 1:1 round-trip identity
/// across the entire musical body.
///
/// - Leading synthetic silence (`pos_after < target_head`) snaps to `0` so the
///   listener can compare the original leading silence from the start.
/// - Body (`target_head ..= target_head + body_frames`) maps 1:1 to
///   `detected_head + (pos_after - target_head)`.
/// - Trailing synthetic silence snaps to `(detected_head + body_frames).min(original_frames)`.
#[must_use]
pub fn map_after_to_before(
    pos_after: u64,
    detected_head: u64,
    body_frames: u64,
    target_head: u64,
    original_frames: u64,
) -> u64 {
    if body_frames == 0 || pos_after < target_head {
        return 0;
    }
    let body_offset = (pos_after - target_head).min(body_frames);
    detected_head
        .saturating_add(body_offset)
        .min(original_frames)
}

/// Remaps the current position on an `AfterVirtual` timeline when target
/// head/tail silence lengths change live (O(1) ruler drag update), preserving
/// the exact musical body frame without interruption.
#[must_use]
pub fn remap_after_position_on_target_change(
    pos_after: u64,
    old_head: u64,
    body_frames: u64,
    new_head: u64,
    new_tail: u64,
) -> u64 {
    let new_total = new_head
        .saturating_add(body_frames)
        .saturating_add(new_tail);
    if pos_after < old_head {
        pos_after.min(new_head)
    } else if pos_after < old_head.saturating_add(body_frames) {
        new_head.saturating_add(pos_after - old_head)
    } else {
        let tail_offset = pos_after - old_head.saturating_add(body_frames);
        new_head
            .saturating_add(body_frames)
            .saturating_add(tail_offset.min(new_tail))
            .min(new_total)
    }
}

/// Parameters needed to compute the 1-click `[末尾]` jump target frame.
#[derive(Debug, Clone, Copy)]
pub struct TailJumpParams {
    pub mode: WavTimelineMode,
    pub sample_rate: u32,
    pub detected_head_frames: u64,
    pub body_frames: u64,
    pub target_head_frames: u64,
    pub target_tail_frames: u64,
    pub original_frames: u64,
    pub fade_out_applied: bool,
    pub fade_start_body_frame: u64,
}

/// Computes the 1-click `[末尾]` jump target frame on either `Before` or
/// `AfterVirtual` (design §1.2 #3):
///
/// - Fully silent track (`body_frames == 0`): `0`.
/// - Short clips (`body < 3 s`): clamps to `body_start`.
/// - Tracks where auto fade-out applies: `max(0, fade_start - 1000 ms)`.
/// - Otherwise: `max(0, body_end - 3000 ms)`.
#[must_use]
pub fn compute_jump_tail_frame(params: &TailJumpParams) -> u64 {
    if params.body_frames == 0 || params.sample_rate == 0 {
        return 0;
    }

    let (body_start, total_frames) = match params.mode {
        WavTimelineMode::Before => (params.detected_head_frames, params.original_frames),
        WavTimelineMode::AfterVirtual => (
            params.target_head_frames,
            params
                .target_head_frames
                .saturating_add(params.body_frames)
                .saturating_add(params.target_tail_frames),
        ),
    };
    let body_end = body_start
        .saturating_add(params.body_frames)
        .min(total_frames);
    let three_secs = frames_for_duration(3_000, u64::from(params.sample_rate));
    if params.body_frames < three_secs {
        return body_start.min(total_frames);
    }

    let target = if params.fade_out_applied {
        let fade_start = body_start.saturating_add(params.fade_start_body_frame);
        let one_sec = frames_for_duration(1_000, u64::from(params.sample_rate));
        fade_start.saturating_sub(one_sec)
    } else {
        body_end.saturating_sub(three_secs)
    };
    target.min(total_frames)
}

/// Zero-write streaming WAV source capable of instant A/B switching between
/// original audio (`Before`) and virtual silence-normalized + auto-faded audio
/// (`AfterVirtual`).
pub struct VirtualWavSource {
    path: PathBuf,
    analysis: WavAnalysis,
    codec: SampleCodec,
    mode: WavTimelineMode,
    target_head_frames: u64,
    target_tail_frames: u64,
    position: u64,
    /// Lazily opened read-only handle; dropped immediately on [`release_handle`].
    reader: Option<BufReader<File>>,
    /// Tracks the current file offset of `reader` to avoid redundant `seek` syscalls.
    reader_file_offset: Option<u64>,
    /// Reusable raw-byte read buffer to avoid per-chunk heap allocations.
    scratch_bytes: Vec<u8>,
}

impl VirtualWavSource {
    /// Analyzes `path` via streaming I/O and constructs a ready-to-read source.
    /// Does not retain an open file handle until audio frames are actually read.
    pub fn open(
        path: impl Into<PathBuf>,
        normalize: Option<&NormalizeConfig>,
        mode: WavTimelineMode,
    ) -> AppResult<Self> {
        Self::open_cancellable(path, normalize, mode, &|| false)?
            .ok_or_else(|| AppError::Playback("WAV open unexpectedly cancelled".into()))
    }

    /// Cancellable variant of [`Self::open`] used by `PlaybackWorker` so long
    /// streaming silence scans abort in `< 5 ms` on stop/close/track switch.
    pub(crate) fn open_cancellable(
        path: impl Into<PathBuf>,
        normalize: Option<&NormalizeConfig>,
        mode: WavTimelineMode,
        is_cancelled: &dyn Fn() -> bool,
    ) -> AppResult<Option<Self>> {
        let path = path.into();
        let Some(analysis) = analyze_wav_streaming_cancellable(&path, normalize, is_cancelled)?
        else {
            return Ok(None);
        };
        let (head_ms, tail_ms) = normalize.map_or((0, 0), |cfg| (cfg.head_ms, cfg.tail_ms));
        Self::from_analysis(path, analysis, head_ms, tail_ms, mode).map(Some)
    }

    /// Constructs a source from a pre-computed [`WavAnalysis`].
    pub fn from_analysis(
        path: PathBuf,
        analysis: WavAnalysis,
        target_head_ms: u32,
        target_tail_ms: u32,
        mode: WavTimelineMode,
    ) -> AppResult<Self> {
        let codec = SampleCodec::for_fmt(&analysis.fmt)?;
        let sr = u64::from(analysis.fmt.sample_rate);
        let target_head_frames = frames_for_duration(u64::from(target_head_ms), sr);
        let target_tail_frames = frames_for_duration(u64::from(target_tail_ms), sr);
        Ok(Self {
            path,
            analysis,
            codec,
            mode,
            target_head_frames,
            target_tail_frames,
            position: 0,
            reader: None,
            reader_file_offset: None,
            scratch_bytes: Vec::new(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn analysis(&self) -> &WavAnalysis {
        &self.analysis
    }

    #[must_use]
    pub const fn mode(&self) -> WavTimelineMode {
        self.mode
    }

    #[must_use]
    pub const fn target_head_frames(&self) -> u64 {
        self.target_head_frames
    }

    #[must_use]
    pub const fn target_tail_frames(&self) -> u64 {
        self.target_tail_frames
    }

    #[must_use]
    pub fn has_open_handle(&self) -> bool {
        self.reader.is_some()
    }

    /// Returns the 160-bin waveform envelope for the active mode (O(1)).
    #[must_use]
    pub fn current_envelope(&self) -> [u8; ENVELOPE_BINS] {
        match self.mode {
            WavTimelineMode::Before => self.analysis.before_envelope,
            WavTimelineMode::AfterVirtual => project_after_envelope(
                &self.analysis.body_envelope,
                self.target_head_frames,
                self.analysis.body_frames,
                self.target_tail_frames,
                self.analysis.fade_out_applied,
                self.analysis.fade_start_body_frame,
                self.analysis.fade_len_frames,
            ),
        }
    }

    /// Switches between `Before` and `AfterVirtual` using body-synchronized
    /// coordinate mapping, returning the new frame position.
    pub fn set_mode_synced(&mut self, new_mode: WavTimelineMode) -> u64 {
        if self.mode == new_mode {
            return self.position;
        }
        let next_pos = match (self.mode, new_mode) {
            (WavTimelineMode::Before, WavTimelineMode::AfterVirtual) => map_before_to_after(
                self.position,
                self.analysis.boundaries.head_frames,
                self.analysis.body_frames,
                self.target_head_frames,
            ),
            (WavTimelineMode::AfterVirtual, WavTimelineMode::Before) => map_after_to_before(
                self.position,
                self.analysis.boundaries.head_frames,
                self.analysis.body_frames,
                self.target_head_frames,
                self.analysis.original_frames,
            ),
            _ => self.position,
        };
        self.mode = new_mode;
        self.position = next_pos.min(self.total_frames());
        self.position
    }

    /// Updates target head/tail silence durations in O(1) without disk I/O,
    /// preserving the musical body frame when playing `AfterVirtual`.
    pub fn update_target_silence(&mut self, head_ms: u32, tail_ms: u32) -> u64 {
        let sr = u64::from(self.analysis.fmt.sample_rate);
        let new_head = frames_for_duration(u64::from(head_ms), sr);
        let new_tail = frames_for_duration(u64::from(tail_ms), sr);
        if self.mode == WavTimelineMode::AfterVirtual {
            self.position = remap_after_position_on_target_change(
                self.position,
                self.target_head_frames,
                self.analysis.body_frames,
                new_head,
                new_tail,
            );
        }
        self.target_head_frames = new_head;
        self.target_tail_frames = new_tail;
        self.position = self.position.min(self.total_frames());
        self.position
    }

    /// Replaces the analysis after silence threshold or auto-fade settings
    /// change, keeping the current musical body position coherent.
    pub fn apply_reanalysis(
        &mut self,
        new_analysis: WavAnalysis,
        head_ms: u32,
        tail_ms: u32,
    ) -> u64 {
        let old_file_frame = match self.mode {
            WavTimelineMode::Before => self.position,
            WavTimelineMode::AfterVirtual => map_after_to_before(
                self.position,
                self.analysis.boundaries.head_frames,
                self.analysis.body_frames,
                self.target_head_frames,
                self.analysis.original_frames,
            ),
        };

        let sr = u64::from(new_analysis.fmt.sample_rate);
        let new_head = frames_for_duration(u64::from(head_ms), sr);
        let new_tail = frames_for_duration(u64::from(tail_ms), sr);

        self.analysis = new_analysis;
        self.target_head_frames = new_head;
        self.target_tail_frames = new_tail;

        self.position = match self.mode {
            WavTimelineMode::Before => old_file_frame.min(self.total_frames()),
            WavTimelineMode::AfterVirtual => map_before_to_after(
                old_file_frame,
                self.analysis.boundaries.head_frames,
                self.analysis.body_frames,
                self.target_head_frames,
            )
            .min(self.total_frames()),
        };
        self.position
    }

    /// Computes the `[末尾]` jump target frame for the current mode.
    #[must_use]
    pub fn jump_tail_frame(&self) -> u64 {
        compute_jump_tail_frame(&TailJumpParams {
            mode: self.mode,
            sample_rate: self.analysis.fmt.sample_rate,
            detected_head_frames: self.analysis.boundaries.head_frames,
            body_frames: self.analysis.body_frames,
            target_head_frames: self.target_head_frames,
            target_tail_frames: self.target_tail_frames,
            original_frames: self.analysis.original_frames,
            fade_out_applied: self.analysis.fade_out_applied,
            fade_start_body_frame: self.analysis.fade_start_body_frame,
        })
    }

    fn ensure_reader_at(&mut self, file_offset: u64) -> AppResult<()> {
        if self.reader.is_none() {
            let file = open_validated_readonly(&self.path)?;
            self.reader = Some(BufReader::with_capacity(64 * 1024, file));
            self.reader_file_offset = None;
        }
        let reader = self.reader.as_mut().expect("reader initialized above");
        if self.reader_file_offset != Some(file_offset) {
            reader
                .seek(SeekFrom::Start(file_offset))
                .map_err(|source| AppError::Filesystem {
                    stage: "playback",
                    path: self.path.clone(),
                    source,
                })?;
            self.reader_file_offset = Some(file_offset);
        }
        Ok(())
    }

    fn read_raw_frames_at(&mut self, src_frame: u64, frame_count: usize) -> AppResult<()> {
        let frame_bytes = self.analysis.fmt.frame_bytes();
        let byte_len = frame_count
            .checked_mul(frame_bytes)
            .ok_or_else(|| AppError::Audio("playback frame read overflow".into()))?;
        let file_offset = self
            .analysis
            .data_offset
            .checked_add(src_frame.saturating_mul(frame_bytes as u64))
            .ok_or_else(|| AppError::Audio("playback file offset overflow".into()))?;

        if self.scratch_bytes.len() < byte_len {
            self.scratch_bytes.resize(byte_len, 0);
        }

        self.ensure_reader_at(file_offset)?;
        let reader = self.reader.as_mut().expect("reader initialized above");
        reader
            .read_exact(&mut self.scratch_bytes[..byte_len])
            .map_err(|source| AppError::Filesystem {
                stage: "playback",
                path: self.path.clone(),
                source,
            })?;
        self.reader_file_offset = Some(file_offset.saturating_add(byte_len as u64));
        Ok(())
    }

    fn decode_scratch_plain(&self, frame_count: usize, out_interleaved: &mut [f32]) {
        let frame_bytes = self.analysis.fmt.frame_bytes();
        let sample_bytes = self.codec.sample_bytes();
        let channels = usize::from(self.analysis.fmt.channels);
        let raw = &self.scratch_bytes[..frame_count * frame_bytes];
        let mut out_idx = 0;

        for frame in raw.chunks_exact(frame_bytes) {
            for ch in 0..channels {
                let s = self
                    .codec
                    .decode(&frame[ch * sample_bytes..(ch + 1) * sample_bytes]);
                out_interleaved[out_idx] = if s.is_finite() { s } else { 0.0 };
                out_idx += 1;
            }
        }
    }

    fn decode_scratch_with_optional_fade(
        &self,
        body_start_offset: u64,
        frame_count: usize,
        out_interleaved: &mut [f32],
    ) {
        if !self.analysis.fade_out_applied || self.analysis.fade_len_frames == 0 {
            self.decode_scratch_plain(frame_count, out_interleaved);
            return;
        }
        let fade_start = self.analysis.fade_start_body_frame;
        let body_end_offset = body_start_offset.saturating_add(frame_count as u64);
        if body_end_offset <= fade_start {
            self.decode_scratch_plain(frame_count, out_interleaved);
            return;
        }

        let frame_bytes = self.analysis.fmt.frame_bytes();
        let sample_bytes = self.codec.sample_bytes();
        let channels = usize::from(self.analysis.fmt.channels);
        let fade_len = self.analysis.fade_len_frames as usize;
        let raw = &self.scratch_bytes[..frame_count * frame_bytes];
        let mut out_idx = 0;

        for (i, frame) in raw.chunks_exact(frame_bytes).enumerate() {
            let body_frame = body_start_offset + i as u64;
            if body_frame < fade_start {
                for ch in 0..channels {
                    let s = self
                        .codec
                        .decode(&frame[ch * sample_bytes..(ch + 1) * sample_bytes]);
                    out_interleaved[out_idx] = if s.is_finite() { s } else { 0.0 };
                    out_idx += 1;
                }
            } else {
                let fade_idx = (body_frame - fade_start) as usize;
                let gain = cos_squared_gain(fade_idx, fade_len);
                for ch in 0..channels {
                    let s = attenuate_sample_f32(
                        self.codec,
                        &frame[ch * sample_bytes..(ch + 1) * sample_bytes],
                        gain,
                    );
                    out_interleaved[out_idx] = if s.is_finite() { s } else { 0.0 };
                    out_idx += 1;
                }
            }
        }
    }
}

impl AudioSource for VirtualWavSource {
    fn sample_rate(&self) -> u32 {
        self.analysis.fmt.sample_rate
    }

    fn channels(&self) -> u16 {
        self.analysis.fmt.channels
    }

    fn total_frames(&self) -> u64 {
        match self.mode {
            WavTimelineMode::Before => self.analysis.original_frames,
            WavTimelineMode::AfterVirtual => self
                .target_head_frames
                .saturating_add(self.analysis.body_frames)
                .saturating_add(self.target_tail_frames),
        }
    }

    fn position_frames(&self) -> u64 {
        self.position
    }

    fn seek_frame(&mut self, frame: u64) -> AppResult<u64> {
        self.position = frame.min(self.total_frames());
        Ok(self.position)
    }

    fn read_frames(&mut self, out_interleaved: &mut [f32]) -> AppResult<usize> {
        let channels = usize::from(self.analysis.fmt.channels);
        if channels == 0 {
            return Ok(0);
        }
        let max_frames = out_interleaved.len() / channels;
        if max_frames == 0 {
            return Ok(0);
        }

        let total = self.total_frames();
        if self.position >= total {
            return Ok(0);
        }

        match self.mode {
            WavTimelineMode::Before => {
                let to_read = (total - self.position).min(max_frames as u64) as usize;
                self.read_raw_frames_at(self.position, to_read)?;
                self.decode_scratch_plain(to_read, &mut out_interleaved[..to_read * channels]);
                self.position += to_read as u64;
                Ok(to_read)
            }
            WavTimelineMode::AfterVirtual => {
                let mut written = 0_usize;
                let body_start = self.target_head_frames;
                let body_end = body_start.saturating_add(self.analysis.body_frames);

                while written < max_frames && self.position < total {
                    let remaining_out = (max_frames - written) as u64;
                    if self.position < body_start {
                        // Synthetic leading silence — zero disk I/O.
                        let take = (body_start - self.position).min(remaining_out) as usize;
                        let start_s = written * channels;
                        let end_s = (written + take) * channels;
                        out_interleaved[start_s..end_s].fill(0.0);
                        self.position += take as u64;
                        written += take;
                    } else if self.position < body_end {
                        // Trimmed body from original WAV (+ virtual fade at tail if active).
                        let body_offset = self.position - body_start;
                        let take = (body_end - self.position).min(remaining_out) as usize;
                        let src_frame = self
                            .analysis
                            .boundaries
                            .head_frames
                            .saturating_add(body_offset);
                        self.read_raw_frames_at(src_frame, take)?;
                        let start_s = written * channels;
                        let end_s = (written + take) * channels;
                        self.decode_scratch_with_optional_fade(
                            body_offset,
                            take,
                            &mut out_interleaved[start_s..end_s],
                        );
                        self.position += take as u64;
                        written += take;
                    } else {
                        // Synthetic trailing silence — zero disk I/O.
                        let take = (total - self.position).min(remaining_out) as usize;
                        let start_s = written * channels;
                        let end_s = (written + take) * channels;
                        out_interleaved[start_s..end_s].fill(0.0);
                        self.position += take as u64;
                        written += take;
                    }
                }
                Ok(written)
            }
        }
    }

    fn release_handle(&mut self) {
        self.reader = None;
        self.reader_file_offset = None;
    }
}

/// Maximum consecutive packet decode errors tolerated before failing playback
/// (absorbs minor malformed frames in third-party MP3 streams while failing fast
/// on genuinely corrupted inputs).
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 8;

/// Upper bound on header-only packet scans when a container omits total frame
/// count (e.g. raw CBR MP3 without Xing/Info header). At 1152 frames/packet @
/// 44.1 kHz, 500 000 packets covers > 3.6 hours without risking infinite loops.
const MAX_DURATION_SCAN_PACKETS: usize = 500_000;

struct SymphoniaReader {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    start_ts: SymTimestamp,
    /// When `Some(ts)`, decoded frames before `ts` are discarded after a seek
    /// so playback starts sample-accurately on packet-granularity formats.
    seek_target_ts: Option<SymTimestamp>,
    stream_eof: bool,
}

/// Provenance and reliability of [`DecodedFileSource::total_frames`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurationKind {
    /// Container header explicitly declared total frames (FLAC `STREAMINFO`,
    /// OGG EOS granule, or MP3 `Xing`/`Info`/`VBRI` header). Stopping short of
    /// `total_frames - eof_tolerance_frames` signals a truncated/corrupt file.
    DeclaredExact { eof_tolerance_frames: u64 },
    /// Duration was determined by scanning container packets to a clean EOF.
    ScannedExact,
    /// Unknown-duration stream exceeded `MAX_DURATION_SCAN_PACKETS`; `total_frames`
    /// is a lower bound and playback MUST continue until real container EOF.
    OpenEnded,
}

enum ScannedDuration {
    Exact(u64),
    AtLeast(u64),
    Cancelled,
}

/// Read-only streaming audio decoder for MP3, OGG Vorbis, and FLAC backed by
/// `symphonia`.
///
/// Matches [`VirtualWavSource`]'s handle lifecycle contract: `open()` probes
/// metadata and immediately closes the OS `File` handle, `read_frames()` opens
/// lazily and seeks to `position`, and `release_handle()` drops the demuxer and
/// `File` immediately on Pause / Stop / EOF so Windows file writes never hit
/// `ERROR_SHARING_VIOLATION` (`Gate A25`).
pub struct DecodedFileSource {
    path: PathBuf,
    sample_rate: u32,
    channels: u16,
    total_frames: u64,
    duration_kind: DurationKind,
    position: u64,
    reader: Option<SymphoniaReader>,
    pending_samples: Vec<f32>,
    pending_cursor: usize,
}

impl DecodedFileSource {
    /// Probes `path` (MP3 / OGG Vorbis / FLAC) via validated read-only I/O and
    /// immediately releases the OS file handle until audio frames are read.
    pub fn open(path: impl Into<PathBuf>) -> AppResult<Self> {
        Self::open_internal(path.into(), MAX_DURATION_SCAN_PACKETS, &|| false)?
            .ok_or_else(|| AppError::Playback("audio open unexpectedly cancelled".into()))
    }

    /// Cancellable variant of [`Self::open`] used by `PlaybackWorker` so packet
    /// duration scans abort immediately on stop/close/track switch.
    pub(crate) fn open_cancellable(
        path: impl Into<PathBuf>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> AppResult<Option<Self>> {
        Self::open_internal(path.into(), MAX_DURATION_SCAN_PACKETS, is_cancelled)
    }

    #[cfg(test)]
    pub(crate) fn open_with_scan_limit(
        path: impl Into<PathBuf>,
        max_scan_packets: usize,
    ) -> AppResult<Self> {
        Self::open_internal(path.into(), max_scan_packets, &|| false)?
            .ok_or_else(|| AppError::Playback("audio open unexpectedly cancelled".into()))
    }

    fn open_internal(
        path: PathBuf,
        max_scan_packets: usize,
        is_cancelled: &dyn Fn() -> bool,
    ) -> AppResult<Option<Self>> {
        if is_cancelled() {
            return Ok(None);
        }
        let opened = open_symphonia_reader(&path)?;
        let mut sym = opened.reader;
        let sample_rate = opened.sample_rate;
        let channels = opened.channels;
        let (total_frames, duration_kind) = match opened.exact_known_frames {
            Some((frames, eof_tolerance_frames)) => (
                frames,
                DurationKind::DeclaredExact {
                    eof_tolerance_frames,
                },
            ),
            None => match scan_packet_frame_total(&path, &mut sym, max_scan_packets, is_cancelled)?
            {
                ScannedDuration::Exact(frames) => (frames, DurationKind::ScannedExact),
                ScannedDuration::AtLeast(frames) => (frames, DurationKind::OpenEnded),
                ScannedDuration::Cancelled => {
                    drop(sym);
                    return Ok(None);
                }
            },
        };
        // Drop demuxer & underlying File handle immediately so paused loads
        // never retain an OS handle on Windows.
        drop(sym);

        Ok(Some(Self {
            path,
            sample_rate,
            channels,
            total_frames,
            duration_kind,
            position: 0,
            reader: None,
            pending_samples: Vec::new(),
            pending_cursor: 0,
        }))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn has_open_handle(&self) -> bool {
        self.reader.is_some()
    }

    fn clear_pending(&mut self) {
        self.pending_samples.clear();
        self.pending_cursor = 0;
    }

    fn ensure_reader_at_position(&mut self) -> AppResult<()> {
        if self.reader.is_some() {
            return Ok(());
        }
        let mut sym = open_symphonia_reader(&self.path)?.reader;
        if self.position > 0 {
            seek_symphonia_reader(
                &self.path,
                &mut sym,
                self.position,
                self.total_frames,
                self.duration_kind == DurationKind::OpenEnded,
                true,
            )?;
        }
        self.reader = Some(sym);
        Ok(())
    }

    /// Decodes the next non-empty packet of interleaved `f32` samples into
    /// `self.pending_samples`. Returns `Ok(false)` on clean EOF and `Err(...)`
    /// when a stream ends unexpectedly or prematurely (truncated/corrupt file).
    fn decode_next_packet(&mut self) -> AppResult<bool> {
        self.clear_pending();
        let Some(sym) = self.reader.as_mut() else {
            return Ok(false);
        };
        if sym.stream_eof {
            return Ok(false);
        }

        let expected_channels = usize::from(self.channels);
        let mut consecutive_errors = 0usize;

        loop {
            let packet = match sym.format.next_packet() {
                Ok(Some(pkt)) => pkt,
                Ok(None) => {
                    sym.stream_eof = true;
                    match self.duration_kind {
                        DurationKind::OpenEnded => {
                            self.total_frames = self.position;
                            self.duration_kind = DurationKind::ScannedExact;
                            return Ok(false);
                        }
                        DurationKind::DeclaredExact {
                            eof_tolerance_frames,
                        } => {
                            let min_expected =
                                self.total_frames.saturating_sub(eof_tolerance_frames);
                            if self.position < min_expected {
                                return Err(AppError::Playback(format!(
                                    "audio stream ended prematurely at frame {} of {} (truncated or corrupt file)",
                                    self.position, self.total_frames
                                ))
                                .at_path("playback", &self.path));
                            }
                            return Ok(false);
                        }
                        DurationKind::ScannedExact => {
                            if self.position < self.total_frames {
                                return Err(AppError::Playback(format!(
                                    "audio stream ended prematurely at frame {} of {} (truncated or corrupt file)",
                                    self.position, self.total_frames
                                ))
                                .at_path("playback", &self.path));
                            }
                            return Ok(false);
                        }
                    }
                }
                Err(SymphoniaError::ResetRequired) => {
                    // Chained OGG stream boundary: stop cleanly at the end of the
                    // primary logical track rather than crashing mid-playback.
                    sym.stream_eof = true;
                    if self.duration_kind == DurationKind::OpenEnded {
                        self.total_frames = self.position;
                        self.duration_kind = DurationKind::ScannedExact;
                    }
                    return Ok(false);
                }
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    return Err(AppError::Playback(
                        "audio stream ended unexpectedly before completion (truncated or corrupt file)"
                            .into(),
                    )
                    .at_path("playback", &self.path));
                }
                Err(err) => return Err(map_symphonia_error(&self.path, err)),
            };

            if packet.track_id != sym.track_id {
                continue;
            }

            let decoded = match sym.decoder.decode(&packet) {
                Ok(buf) => {
                    consecutive_errors = 0;
                    buf
                }
                Err(SymphoniaError::DecodeError(msg)) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        return Err(AppError::Playback(format!(
                            "audio decode failed after {consecutive_errors} corrupt packets: {msg}"
                        ))
                        .at_path("playback", &self.path));
                    }
                    continue;
                }
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    return Err(AppError::Playback(
                        "audio packet ended unexpectedly (truncated or corrupt file)".into(),
                    )
                    .at_path("playback", &self.path));
                }
                Err(err) => return Err(map_symphonia_error(&self.path, err)),
            };

            let decoded_frames = decoded.frames();
            if decoded_frames == 0 {
                continue;
            }
            if decoded.num_planes() != expected_channels {
                return Err(AppError::PlaybackUnsupported(format!(
                    "audio channel count changed mid-stream ({} -> {})",
                    expected_channels,
                    decoded.num_planes()
                ))
                .at_path("playback", &self.path));
            }

            let start_frame_in_pkt = if let Some(target_ts) = sym.seek_target_ts {
                let valid_start = packet.pts.saturating_add(packet.trim_start);
                match target_ts.duration_from(valid_start) {
                    Some(to_skip) => {
                        let skip = to_skip.get();
                        if skip >= decoded_frames as u64 {
                            // Whole packet precedes the accurate seek target.
                            continue;
                        }
                        sym.seek_target_ts = None;
                        skip as usize
                    }
                    None => {
                        sym.seek_target_ts = None;
                        0
                    }
                }
            } else {
                0
            };

            if start_frame_in_pkt == 0 {
                decoded.copy_to_vec_interleaved(&mut self.pending_samples);
            } else {
                let slice = decoded.slice(start_frame_in_pkt..);
                slice.copy_to_vec_interleaved(&mut self.pending_samples);
            }
            for s in &mut self.pending_samples {
                if !s.is_finite() {
                    *s = 0.0;
                }
            }
            self.pending_cursor = 0;
            if !self.pending_samples.is_empty() {
                return Ok(true);
            }
        }
    }
}

impl AudioSource for DecodedFileSource {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn total_frames(&self) -> u64 {
        self.total_frames
    }

    fn position_frames(&self) -> u64 {
        self.position
    }

    fn seek_frame(&mut self, frame: u64) -> AppResult<u64> {
        let is_open_ended = self.duration_kind == DurationKind::OpenEnded;
        let clamped = if is_open_ended {
            frame
        } else {
            frame.min(self.total_frames)
        };
        self.clear_pending();
        self.position = clamped;

        // If the handle is currently closed (e.g. paused), retain the target
        // position without reopening the OS file handle.
        if let Some(sym) = self.reader.as_mut() {
            if !is_open_ended && clamped >= self.total_frames {
                sym.stream_eof = true;
                sym.seek_target_ts = None;
                sym.decoder.reset();
            } else {
                match seek_symphonia_reader(
                    &self.path,
                    sym,
                    clamped,
                    self.total_frames,
                    is_open_ended,
                    false,
                ) {
                    Ok(()) => {}
                    Err(AppError::Playback(_)) => {
                        // Truncation/corruption detected during seek — surface immediately.
                        self.reader = None;
                        return Err(AppError::Playback(
                            "audio seek failed: stream truncated before target position".into(),
                        )
                        .at_path("playback", &self.path));
                    }
                    Err(_) => {
                        // Fallback for forward-only/unindexed streams: drop and
                        // reopen lazily on the next read at `self.position`.
                        self.reader = None;
                    }
                }
            }
        }
        Ok(self.position)
    }

    fn read_frames(&mut self, out_interleaved: &mut [f32]) -> AppResult<usize> {
        let channels = usize::from(self.channels);
        if channels == 0 {
            return Ok(0);
        }
        let max_frames = out_interleaved.len() / channels;
        if max_frames == 0 {
            return Ok(0);
        }
        if self.duration_kind != DurationKind::OpenEnded && self.position >= self.total_frames {
            return Ok(0);
        }

        self.ensure_reader_at_position()?;

        let mut written_frames = 0usize;
        while written_frames < max_frames {
            let is_open_ended = self.duration_kind == DurationKind::OpenEnded;
            if !is_open_ended && self.position >= self.total_frames {
                break;
            }
            let avail_samples = self
                .pending_samples
                .len()
                .saturating_sub(self.pending_cursor);
            let avail_frames = avail_samples / channels;
            if avail_frames == 0 {
                if !self.decode_next_packet()? {
                    break;
                }
                continue;
            }
            let take = if is_open_ended {
                avail_frames.min(max_frames - written_frames)
            } else {
                avail_frames
                    .min(max_frames - written_frames)
                    .min((self.total_frames - self.position) as usize)
            };
            if take == 0 {
                break;
            }
            let src_start = self.pending_cursor;
            let src_end = src_start + take * channels;
            let dst_start = written_frames * channels;
            let dst_end = dst_start + take * channels;
            out_interleaved[dst_start..dst_end]
                .copy_from_slice(&self.pending_samples[src_start..src_end]);
            self.pending_cursor = src_end;
            self.position += take as u64;
            if is_open_ended && self.position > self.total_frames {
                self.total_frames = self.position;
            }
            written_frames += take;
        }

        Ok(written_frames)
    }

    fn release_handle(&mut self) {
        self.reader = None;
        self.clear_pending();
    }
}

/// Read-only `MediaSource` wrapper that applies a 2-byte in-memory overlay
/// without touching the file on disk.
///
/// Used solely to normalize `STREAMINFO.min_block_size` for fixed-block FLAC
/// streams (like those written by `flacenc 0.5.1`) whose final frame is shorter
/// than `block_size`: `flacenc` sets `min_block_size = last_frame_size <
/// max_block_size` while encoding every frame with fixed blocking (`0xFFF8`),
/// whereas `symphonia-bundle-flac 0.6.1` strictly requires
/// `min_block_size == max_block_size` for fixed-block streams per RFC 9639 §8.2.
struct PatchedByteOverlayFile {
    file: File,
    byte_len: Option<u64>,
    pos: u64,
    patch_offset: u64,
    patch_bytes: [u8; 2],
}

impl Read for PatchedByteOverlayFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = self.pos;
        let n = self.file.read(buf)?;
        if n > 0 {
            let end = start.saturating_add(n as u64);
            for (i, &byte) in self.patch_bytes.iter().enumerate() {
                let target = self.patch_offset.saturating_add(i as u64);
                if target >= start && target < end {
                    buf[(target - start) as usize] = byte;
                }
            }
            self.pos = end;
        }
        Ok(n)
    }
}

impl Seek for PatchedByteOverlayFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = self.file.seek(pos)?;
        self.pos = new_pos;
        Ok(new_pos)
    }
}

impl MediaSource for PatchedByteOverlayFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.byte_len
    }
}

/// Inspects a FLAC file (skipping any optional leading ID3v2 header) to detect
/// fixed-block (`0xFF 0xF8`) streams whose `STREAMINFO.min_block_size` was set
/// below `max_block_size` due to a shorter final block. Always rewinds `file`
/// back to byte 0 before returning.
fn detect_flac_fixed_block_patch(file: &mut File) -> Option<(u64, [u8; 2])> {
    let result = (|| -> Option<(u64, [u8; 2])> {
        let mut head = [0_u8; 10];
        file.seek(SeekFrom::Start(0)).ok()?;
        let n = file.read(&mut head).ok()?;
        if n < 4 {
            return None;
        }

        // Skip optional leading ID3v2 tag if present before `fLaC`.
        let flac_offset: u64 = if &head[0..3] == b"ID3" && n == 10 {
            let syncsafe = ((u64::from(head[6] & 0x7F)) << 21)
                | ((u64::from(head[7] & 0x7F)) << 14)
                | ((u64::from(head[8] & 0x7F)) << 7)
                | u64::from(head[9] & 0x7F);
            let footer = if (head[5] & 0x10) != 0 { 10 } else { 0 };
            10_u64.checked_add(syncsafe)?.checked_add(footer)?
        } else {
            0
        };

        file.seek(SeekFrom::Start(flac_offset)).ok()?;
        let mut magic = [0_u8; 4];
        file.read_exact(&mut magic).ok()?;
        if &magic != b"fLaC" {
            return None;
        }

        let mut pos = flac_offset.checked_add(4)?;
        let mut candidate: Option<(u64, [u8; 2])> = None;
        for _ in 0..1024 {
            file.seek(SeekFrom::Start(pos)).ok()?;
            let mut hdr = [0_u8; 4];
            file.read_exact(&mut hdr).ok()?;
            let is_last = (hdr[0] & 0x80) != 0;
            let block_type = hdr[0] & 0x7F;
            let block_len = u64::from(u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]));

            if block_type == 0 && block_len >= 4 && candidate.is_none() {
                let mut sizes = [0_u8; 4];
                file.read_exact(&mut sizes).ok()?;
                let min_bs = u16::from_be_bytes([sizes[0], sizes[1]]);
                let max_bs = u16::from_be_bytes([sizes[2], sizes[3]]);
                if min_bs > 0 && min_bs < max_bs {
                    candidate = Some((pos.checked_add(4)?, [sizes[2], sizes[3]]));
                }
            }

            pos = pos.checked_add(4)?.checked_add(block_len)?;
            if is_last {
                break;
            }
        }

        let (patch_offset, replacement) = candidate?;
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut frame_sync = [0_u8; 2];
        file.read_exact(&mut frame_sync).ok()?;
        // 0xFF 0xF8 = FLAC fixed-block-size frame sync (`blocking_strategy = 0`).
        // Genuine variable-block streams start with 0xFF 0xF9 and remain untouched.
        if frame_sync == [0xFF, 0xF8] {
            Some((patch_offset, replacement))
        } else {
            None
        }
    })();

    let _ = file.seek(SeekFrom::Start(0));
    result
}

/// Inspects an MP3 file (skipping any optional leading ID3v2 header) to check
/// whether its first MPEG audio frame contains an explicit `Xing`, `Info`, or
/// `VBRI` header declaring exact total frame count. Always rewinds `file` to 0.
///
/// Headerless MP3 streams (such as raw CBR/VBR MP3s) lack a reliable container
/// duration field; Symphonia estimates `num_frames` from file size and the
/// first frame's bitrate, which can over- or under-estimate VBR streams.
fn detect_mp3_has_exact_duration_header(file: &mut File) -> bool {
    let found = (|| -> Option<bool> {
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut head = [0_u8; 10];
        let n = file.read(&mut head).ok()?;
        if n < 4 {
            return Some(false);
        }
        let mut offset: u64 = if &head[0..3] == b"ID3" && n == 10 {
            let syncsafe = ((u64::from(head[6] & 0x7F)) << 21)
                | ((u64::from(head[7] & 0x7F)) << 14)
                | ((u64::from(head[8] & 0x7F)) << 7)
                | u64::from(head[9] & 0x7F);
            let footer = if (head[5] & 0x10) != 0 { 10 } else { 0 };
            10_u64.checked_add(syncsafe)?.checked_add(footer)?
        } else {
            0
        };

        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut buf = [0_u8; 4096];
        let read = file.read(&mut buf).ok()?;
        if read < 4 {
            return Some(false);
        }
        // Locate the first MPEG audio frame sync (11 set bits) and inspect the
        // first 256 bytes of that frame for Xing/Info/VBRI markers.
        for i in 0..read.saturating_sub(3) {
            if buf[i] == 0xFF && (buf[i + 1] & 0xE0) == 0xE0 {
                let end = (i + 256).min(read);
                let frame_head = &buf[i..end];
                let has_tag = frame_head
                    .windows(4)
                    .any(|w| w == b"Xing" || w == b"Info" || w == b"VBRI");
                offset = offset.saturating_add(i as u64);
                let _ = offset;
                return Some(has_tag);
            }
        }
        Some(false)
    })()
    .unwrap_or(false);

    let _ = file.seek(SeekFrom::Start(0));
    found
}

/// Read-only seekable `MediaSource` wrapper that reports `byte_len() = None`.
///
/// Used exclusively for headerless MP3 streams (those lacking a `Xing`/`Info`/`VBRI`
/// frame count header) so Symphonia's `MpaReader` does not estimate a bogus
/// `track.num_frames` from the first frame's bitrate — which otherwise trims valid
/// trailing VBR frames to silence and rejects valid seeks past the estimate.
struct UnknownLenSeekableFile(File);

impl Read for UnknownLenSeekableFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for UnknownLenSeekableFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

impl MediaSource for UnknownLenSeekableFile {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

struct OpenedSymphonia {
    reader: SymphoniaReader,
    sample_rate: u32,
    channels: u16,
    exact_known_frames: Option<(u64, u64)>,
}

fn open_symphonia_reader(path: &Path) -> AppResult<OpenedSymphonia> {
    let mut file = open_validated_readonly(path)?;
    let format_hint = AudioFormat::from_path(path);
    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let flac_patch = if ext_lower.as_deref() == Some("flac") {
        detect_flac_fixed_block_patch(&mut file)
    } else {
        None
    };
    let mp3_exact_header = if format_hint == Some(AudioFormat::Mp3) {
        detect_mp3_has_exact_duration_header(&mut file)
    } else {
        false
    };

    let media: Box<dyn MediaSource> = match flac_patch {
        Some((patch_offset, patch_bytes)) => {
            let byte_len = file.metadata().ok().map(|m| m.len());
            Box::new(PatchedByteOverlayFile {
                file,
                byte_len,
                pos: 0,
                patch_offset,
                patch_bytes,
            })
        }
        None if format_hint == Some(AudioFormat::Mp3) && !mp3_exact_header => {
            Box::new(UnknownLenSeekableFile(file))
        }
        None => Box::new(file),
    };
    let mss = MediaSourceStream::new(media, MediaSourceStreamOptions::default());

    let mut hint = Hint::new();
    if let Some(ext) = ext_lower.as_deref() {
        hint.with_extension(ext);
    }

    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| match err {
            SymphoniaError::IoError(io_err) if io_err.kind() == ErrorKind::UnexpectedEof => {
                AppError::PlaybackUnsupported(
                    "audio stream ended before format could be recognized".into(),
                )
                .at_path("playback", path)
            }
            other => map_symphonia_error(path, other),
        })?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| {
            AppError::PlaybackUnsupported("no supported audio track found".into())
                .at_path("playback", path)
        })?
        .clone();

    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| {
            AppError::PlaybackUnsupported("missing audio codec parameters".into())
                .at_path("playback", path)
        })?;

    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|err| map_symphonia_error(path, err))?;

    let sample_rate = audio_params.sample_rate.ok_or_else(|| {
        AppError::PlaybackUnsupported("audio stream has unknown sample rate".into())
            .at_path("playback", path)
    })?;
    let channels_usize = audio_params
        .channels
        .as_ref()
        .map(|c| c.count())
        .unwrap_or(0);
    if sample_rate == 0 || channels_usize == 0 || channels_usize > usize::from(u16::MAX) {
        return Err(AppError::PlaybackUnsupported(format!(
            "unsupported audio layout: {sample_rate} Hz, {channels_usize} ch"
        ))
        .at_path("playback", path));
    }
    let channels = channels_usize as u16;

    let raw_known_frames = track.num_frames.or_else(|| {
        let dur = track.duration?;
        let tb = track.time_base?;
        let time = tb.calc_duration(dur)?;
        let nanos = u128::try_from(time.as_nanos()).ok()?;
        let frames = nanos
            .saturating_mul(u128::from(sample_rate))
            .saturating_add(500_000_000)
            / 1_000_000_000;
        u64::try_from(frames).ok()
    });

    // Only treat `raw_known_frames` as an authoritative declared duration when the
    // container header genuinely specifies exact frame counts (FLAC STREAMINFO,
    // OGG EOS page, or MP3 Xing/Info/VBRI). Headerless MP3s fall through to
    // packet scanning so VBR streams get exact duration without premature cutoff.
    let exact_known_frames = match format_hint {
        Some(AudioFormat::Mp3) if !mp3_exact_header => None,
        Some(AudioFormat::Mp3) => raw_known_frames.map(|f| (f, 1_152)),
        _ => raw_known_frames.map(|f| (f, 0)),
    };

    Ok(OpenedSymphonia {
        reader: SymphoniaReader {
            format,
            decoder,
            track_id: track.id,
            start_ts: track.start_ts,
            seek_target_ts: None,
            stream_eof: false,
        },
        sample_rate,
        channels,
        exact_known_frames,
    })
}

/// Counts playable frames by scanning container packet headers without running
/// PCM decoding (fallback for raw MP3 streams lacking a Xing/Info/VBRI header
/// or unknown-duration containers).
///
/// Never silently swallows read/EOF errors, and never caps long valid streams
/// at `max_packets`: when more packets remain past `max_packets`, returns
/// [`ScannedDuration::AtLeast`] so playback continues until real container EOF.
fn scan_packet_frame_total(
    path: &Path,
    sym: &mut SymphoniaReader,
    max_packets: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> AppResult<ScannedDuration> {
    let mut total_frames = 0_u64;
    let mut packets = 0usize;
    loop {
        if packets.is_multiple_of(256) && is_cancelled() {
            return Ok(ScannedDuration::Cancelled);
        }
        match sym.format.next_packet() {
            Ok(Some(pkt)) => {
                if pkt.track_id == sym.track_id {
                    if packets >= max_packets {
                        return Ok(ScannedDuration::AtLeast(total_frames));
                    }
                    total_frames = total_frames.saturating_add(pkt.dur.get());
                    packets += 1;
                }
            }
            Ok(None) | Err(SymphoniaError::ResetRequired) => {
                return Ok(ScannedDuration::Exact(total_frames));
            }
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                return Err(AppError::Playback(
                    "audio stream ended unexpectedly during duration scan (truncated or corrupt file)"
                        .into(),
                )
                .at_path("playback", path));
            }
            Err(err) => return Err(map_symphonia_error(path, err)),
        }
    }
}

fn seek_symphonia_reader(
    path: &Path,
    sym: &mut SymphoniaReader,
    target_frame: u64,
    total_frames: u64,
    is_open_ended: bool,
    already_at_start: bool,
) -> AppResult<()> {
    let target_ts = sym.start_ts.saturating_add(SymDuration::new(target_frame));
    let seek_res = sym.format.seek(
        SeekMode::Accurate,
        SeekTo::Timestamp {
            ts: target_ts,
            track_id: sym.track_id,
        },
    );

    match seek_res {
        Ok(seeked) => {
            sym.decoder.reset();
            sym.stream_eof = false;
            sym.seek_target_ts = if seeked.actual_ts < target_ts {
                Some(target_ts)
            } else {
                None
            };
            Ok(())
        }
        Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => {
            if !is_open_ended && target_frame < total_frames {
                return Err(AppError::Playback(
                    "audio seek failed: stream truncated before target position".into(),
                )
                .at_path("playback", path));
            }
            sym.decoder.reset();
            sym.stream_eof = true;
            sym.seek_target_ts = None;
            Ok(())
        }
        Err(SymphoniaError::SeekError(SeekErrorKind::Unseekable | SeekErrorKind::ForwardOnly))
            if already_at_start =>
        {
            // Forward-scan fallback: freshly opened at frame 0, so decode and
            // skip packets until `target_ts`.
            sym.decoder.reset();
            sym.stream_eof = false;
            sym.seek_target_ts = Some(target_ts);
            Ok(())
        }
        Err(err) => Err(map_symphonia_error(path, err)),
    }
}

fn map_symphonia_error(path: &Path, err: SymphoniaError) -> AppError {
    match err {
        SymphoniaError::IoError(source) => {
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
        SymphoniaError::Unsupported(msg) => {
            AppError::PlaybackUnsupported(msg.to_owned()).at_path("playback", path)
        }
        other => AppError::Playback(other.to_string()).at_path("playback", path),
    }
}

/// Concrete multi-format source held by [`crate::playback::worker::PlaybackWorker`].
pub enum PlaybackSource {
    Wav(Box<VirtualWavSource>),
    Decoded(DecodedFileSource),
}

impl PlaybackSource {
    #[must_use]
    pub fn as_wav(&self) -> Option<&VirtualWavSource> {
        match self {
            Self::Wav(wav) => Some(wav),
            Self::Decoded(_) => None,
        }
    }

    #[must_use]
    pub fn as_wav_mut(&mut self) -> Option<&mut VirtualWavSource> {
        match self {
            Self::Wav(wav) => Some(wav),
            Self::Decoded(_) => None,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Wav(wav) => wav.path(),
            Self::Decoded(dec) => dec.path(),
        }
    }

    #[must_use]
    pub fn has_open_handle(&self) -> bool {
        match self {
            Self::Wav(wav) => wav.has_open_handle(),
            Self::Decoded(dec) => dec.has_open_handle(),
        }
    }
}

impl AudioSource for PlaybackSource {
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Wav(s) => s.sample_rate(),
            Self::Decoded(s) => s.sample_rate(),
        }
    }

    fn channels(&self) -> u16 {
        match self {
            Self::Wav(s) => s.channels(),
            Self::Decoded(s) => s.channels(),
        }
    }

    fn total_frames(&self) -> u64 {
        match self {
            Self::Wav(s) => s.total_frames(),
            Self::Decoded(s) => s.total_frames(),
        }
    }

    fn position_frames(&self) -> u64 {
        match self {
            Self::Wav(s) => s.position_frames(),
            Self::Decoded(s) => s.position_frames(),
        }
    }

    fn seek_frame(&mut self, frame: u64) -> AppResult<u64> {
        match self {
            Self::Wav(s) => s.seek_frame(frame),
            Self::Decoded(s) => s.seek_frame(frame),
        }
    }

    fn read_frames(&mut self, out_interleaved: &mut [f32]) -> AppResult<usize> {
        match self {
            Self::Wav(s) => s.read_frames(out_interleaved),
            Self::Decoded(s) => s.read_frames(out_interleaved),
        }
    }

    fn release_handle(&mut self) {
        match self {
            Self::Wav(s) => s.release_handle(),
            Self::Decoded(s) => s.release_handle(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::normalize::{transform_in_memory, FadeOutConfig};
    use crate::audio::riff::{Chunk, FmtInfo, RiffFile};
    use crate::audio::silence::detect_boundaries;
    use tempfile::TempDir;

    #[derive(Clone, Copy, Debug)]
    enum SampleFormatCase {
        Pcm8,
        Pcm16,
        Pcm24,
        Pcm32,
        FloatF32,
        FloatF64,
    }

    impl SampleFormatCase {
        const ALL: [Self; 6] = [
            Self::Pcm8,
            Self::Pcm16,
            Self::Pcm24,
            Self::Pcm32,
            Self::FloatF32,
            Self::FloatF64,
        ];

        fn fmt_info(self, sample_rate: u32, channels: u16) -> FmtInfo {
            let (tag, bits) = match self {
                Self::Pcm8 => (FmtInfo::TAG_PCM, 8),
                Self::Pcm16 => (FmtInfo::TAG_PCM, 16),
                Self::Pcm24 => (FmtInfo::TAG_PCM, 24),
                Self::Pcm32 => (FmtInfo::TAG_PCM, 32),
                Self::FloatF32 => (FmtInfo::TAG_IEEE_FLOAT, 32),
                Self::FloatF64 => (FmtInfo::TAG_IEEE_FLOAT, 64),
            };
            let block_align = channels * (bits / 8);
            FmtInfo {
                format_tag: tag,
                channels,
                sample_rate,
                byte_rate: sample_rate * u32::from(block_align),
                block_align,
                bits_per_sample: bits,
                sub_format_tag: None,
            }
        }

        fn encode_sample(self, value: f32, out: &mut Vec<u8>) {
            match self {
                Self::Pcm8 => {
                    let scaled = (value * 128.0).round().clamp(-128.0, 127.0) as i32;
                    out.push((scaled + 128) as u8);
                }
                Self::Pcm16 => {
                    let scaled = (value * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
                    out.extend_from_slice(&scaled.to_le_bytes());
                }
                Self::Pcm24 => {
                    let scaled = (value * 8_388_608.0)
                        .round()
                        .clamp(-8_388_608.0, 8_388_607.0) as i32;
                    let le = scaled.to_le_bytes();
                    out.extend_from_slice(&le[0..3]);
                }
                Self::Pcm32 => {
                    let scaled = (f64::from(value) * 2_147_483_648.0)
                        .round()
                        .clamp(-2_147_483_648.0, 2_147_483_647.0)
                        as i32;
                    out.extend_from_slice(&scaled.to_le_bytes());
                }
                Self::FloatF32 => out.extend_from_slice(&value.to_le_bytes()),
                Self::FloatF64 => out.extend_from_slice(&f64::from(value).to_le_bytes()),
            }
        }
    }

    fn fmt_chunk_payload(fmt: &FmtInfo) -> Vec<u8> {
        let mut p = Vec::with_capacity(16);
        p.extend_from_slice(&fmt.format_tag.to_le_bytes());
        p.extend_from_slice(&fmt.channels.to_le_bytes());
        p.extend_from_slice(&fmt.sample_rate.to_le_bytes());
        p.extend_from_slice(&fmt.byte_rate.to_le_bytes());
        p.extend_from_slice(&fmt.block_align.to_le_bytes());
        p.extend_from_slice(&fmt.bits_per_sample.to_le_bytes());
        p
    }

    struct WavFixtureSpec<'a> {
        name: &'a str,
        case: SampleFormatCase,
        sample_rate: u32,
        channels: u16,
        head_silence: usize,
        body_frames: usize,
        tail_silence: usize,
        body_amplitude: f32,
    }

    fn write_wav_fixture(dir: &TempDir, spec: &WavFixtureSpec<'_>) -> PathBuf {
        let fmt = spec.case.fmt_info(spec.sample_rate, spec.channels);
        let mut data = Vec::with_capacity(
            (spec.head_silence + spec.body_frames + spec.tail_silence) * fmt.frame_bytes(),
        );
        for _ in 0..spec.head_silence {
            for _ in 0..spec.channels {
                spec.case.encode_sample(0.0, &mut data);
            }
        }
        for i in 0..spec.body_frames {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (spec.sample_rate as f32);
            for ch in 0..spec.channels {
                let sign = if ch % 2 == 0 { 1.0 } else { -0.75 };
                let s = (phase.sin() * spec.body_amplitude * sign).clamp(-1.0, 0.99);
                spec.case.encode_sample(s, &mut data);
            }
        }
        for _ in 0..spec.tail_silence {
            for _ in 0..spec.channels {
                spec.case.encode_sample(0.0, &mut data);
            }
        }

        // Include an odd-length metadata chunk before `data` to exercise `data_offset`
        // alignment across pad bytes.
        let riff = RiffFile {
            chunks: vec![
                Chunk {
                    id: *b"fmt ",
                    payload: fmt_chunk_payload(&fmt),
                },
                Chunk {
                    id: *b"bext",
                    payload: b"odd-bext-meta".to_vec(), // 13 bytes -> +1 pad byte
                },
                Chunk {
                    id: *b"data",
                    payload: data,
                },
            ],
        };
        let path = dir.path().join(spec.name);
        let mut file = File::create(&path).expect("create wav fixture");
        riff.emit(&mut file).expect("emit wav fixture");
        path
    }

    fn decode_riff_data_f32(riff: &RiffFile) -> Vec<f32> {
        let fmt = riff.fmt_info().expect("fmt");
        let idx = riff.data_chunk_index().expect("data");
        let codec = SampleCodec::for_fmt(&fmt).expect("codec");
        let frame_bytes = fmt.frame_bytes();
        let sample_bytes = codec.sample_bytes();
        let channels = usize::from(fmt.channels);
        let data = &riff.chunks[idx].payload;
        let frames = data.len() / frame_bytes;
        let mut out = Vec::with_capacity(frames * channels);
        for frame in data.chunks_exact(frame_bytes) {
            for ch in 0..channels {
                out.push(codec.decode(&frame[ch * sample_bytes..(ch + 1) * sample_bytes]));
            }
        }
        out
    }

    fn drain_source(src: &mut VirtualWavSource, chunk_frames: usize) -> Vec<f32> {
        let ch = usize::from(src.channels());
        let mut buf = vec![0.0_f32; chunk_frames * ch];
        let mut out = Vec::new();
        loop {
            let n = src.read_frames(&mut buf).expect("read_frames");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n * ch]);
        }
        out
    }

    /// Gate A26: VirtualWavSource boundaries, total frame count, fade decision,
    /// Shared Gate A26 parity validator (used by both the full 6-format test and
    /// its negative canary so any boundary, fade, length, or 1-ULP sample drift is
    /// caught by the exact same code path).
    #[allow(clippy::too_many_arguments)]
    fn validate_a26_virtual_parity(
        tag: &str,
        actual_head: u64,
        expected_head: u64,
        actual_tail: u64,
        expected_tail: u64,
        actual_total: u64,
        expected_total: u64,
        actual_fade_applied: bool,
        expected_fade_applied: bool,
        actual_fade_rms: Option<f32>,
        expected_fade_rms: Option<f32>,
        actual_out_frames: u64,
        expected_out_frames: u64,
        actual_samples: &[f32],
        expected_samples: &[f32],
    ) -> Result<(), String> {
        if actual_head != expected_head
            || actual_tail != expected_tail
            || actual_total != expected_total
        {
            return Err(format!(
                "[A26-BOUNDARY] {tag}: boundaries mismatch actual=({actual_head}, {actual_tail}, {actual_total}) expected=({expected_head}, {expected_tail}, {expected_total})"
            ));
        }
        if actual_fade_applied != expected_fade_applied || actual_fade_rms != expected_fade_rms {
            return Err(format!(
                "[A26-FADE] {tag}: fade mismatch actual=({actual_fade_applied}, {actual_fade_rms:?}) expected=({expected_fade_applied}, {expected_fade_rms:?})"
            ));
        }
        if actual_out_frames != expected_out_frames
            || actual_samples.len() != expected_samples.len()
        {
            return Err(format!(
                "[A26-FRAMES] {tag}: output length mismatch frames=({actual_out_frames} vs {expected_out_frames}) samples=({} vs {})",
                actual_samples.len(),
                expected_samples.len()
            ));
        }
        for (s_idx, (a, e)) in actual_samples
            .iter()
            .zip(expected_samples.iter())
            .enumerate()
        {
            if a.to_bits() != e.to_bits() {
                return Err(format!(
                    "[A26-SAMPLE] {tag} sample {s_idx}: bit drift virtual={a} ({:#010x}) expected={e} ({:#010x})",
                    a.to_bits(),
                    e.to_bits()
                ));
            }
        }
        Ok(())
    }

    /// and every rendered sample must match `normalize::transform_in_memory` with
    /// zero error across all 6 PCM/IEEE-float formats (both with and without fade).
    #[test]
    fn a26_virtual_wav_matches_transform_in_memory_bit_exact_all_six_formats() {
        let dir = TempDir::new().expect("tempdir");
        let configs = [
            NormalizeConfig {
                head_ms: 120,
                tail_ms: 180,
                silence_threshold_dbfs: -60.0,
                fade_out: None,
            },
            NormalizeConfig {
                head_ms: 50,
                tail_ms: 90,
                silence_threshold_dbfs: -60.0,
                fade_out: Some(FadeOutConfig {
                    fade_len_ms: 80,
                    threshold_dbfs: -30.0,
                    detect_window_ms: 40,
                }),
            },
            // Fade enabled, but threshold unreachable (fade must NOT trigger).
            NormalizeConfig {
                head_ms: 0,
                tail_ms: 40,
                silence_threshold_dbfs: -60.0,
                fade_out: Some(FadeOutConfig {
                    fade_len_ms: 80,
                    threshold_dbfs: -1.0,
                    detect_window_ms: 40,
                }),
            },
        ];

        for (case_idx, case) in SampleFormatCase::ALL.into_iter().enumerate() {
            let channels = if case_idx % 2 == 0 { 1 } else { 2 };
            let sample_rate = 16_000_u32;
            // Deliberately non-window-aligned head/body/tail frame counts to
            // stress window boundary parity between streaming and in-memory scans.
            let name = format!("fmt_{case_idx}.wav");
            let path = write_wav_fixture(
                &dir,
                &WavFixtureSpec {
                    name: &name,
                    case,
                    sample_rate,
                    channels,
                    head_silence: 2_137, // ~133.5 ms leading silence
                    body_frames: 4_321,  // ~270.0 ms body
                    tail_silence: 3_019, // ~188.7 ms trailing silence
                    body_amplitude: 0.7,
                },
            );

            for (cfg_idx, cfg) in configs.iter().enumerate() {
                let mut riff = RiffFile::read(&path).expect("read riff");
                let fmt = riff.fmt_info().expect("fmt");
                let data_idx = riff.data_chunk_index().expect("data");
                let expected_bounds = detect_boundaries(
                    &riff.chunks[data_idx].payload,
                    &fmt,
                    &crate::audio::silence::SilenceConfig {
                        threshold_dbfs: cfg.silence_threshold_dbfs,
                        window_ms: 10,
                    },
                )
                .expect("in-memory boundaries");

                let report = transform_in_memory(&mut riff, cfg).expect("transform");
                let expected_samples = decode_riff_data_f32(&riff);
                let expected_frames = (expected_samples.len() / usize::from(channels)) as u64;

                let mut src =
                    VirtualWavSource::open(&path, Some(cfg), WavTimelineMode::AfterVirtual)
                        .expect("open virtual source");
                let analysis = src.analysis();
                let actual_head = analysis.boundaries.head_frames;
                let actual_tail = analysis.boundaries.tail_frames;
                let actual_total = analysis.boundaries.total_frames;
                let actual_fade_applied = analysis.fade_out_applied;
                let actual_fade_rms = analysis.fade_out_detect_rms_dbfs;
                let actual_out_frames = src.total_frames();

                // Read in deliberately awkward chunk size (73 frames) spanning
                // head silence, body, fade region, and tail silence boundaries.
                let actual_samples = drain_source(&mut src, 73);
                let tag = format!("{case:?} cfg {cfg_idx}");
                validate_a26_virtual_parity(
                    &tag,
                    actual_head,
                    expected_bounds.head_frames,
                    actual_tail,
                    expected_bounds.tail_frames,
                    actual_total,
                    expected_bounds.total_frames,
                    actual_fade_applied,
                    report.fade_out_applied,
                    actual_fade_rms,
                    report.fade_out_detect_rms_dbfs,
                    actual_out_frames,
                    expected_frames,
                    &actual_samples,
                    &expected_samples,
                )
                .unwrap_or_else(|e| panic!("{e}"));
            }
        }
    }

    /// Negative canary for Gate A26: proves 1-frame boundary drift, fade flag
    /// mismatch, output length mismatch, and 1-ULP sample drift are all rejected.
    #[test]
    fn a26_canary_detects_boundary_fade_frame_and_sample_drift() {
        let base_samples = [0.0_f32, 0.25_f32, -0.5_f32, 0.75_f32];
        assert!(validate_a26_virtual_parity(
            "ok",
            100,
            100,
            200,
            200,
            1000,
            1000,
            true,
            true,
            Some(-18.0),
            Some(-18.0),
            2,
            2,
            &base_samples,
            &base_samples,
        )
        .is_ok());

        // 1. 1-frame boundary drift
        let err = validate_a26_virtual_parity(
            "canary-boundary",
            101,
            100,
            200,
            200,
            1000,
            1000,
            true,
            true,
            Some(-18.0),
            Some(-18.0),
            2,
            2,
            &base_samples,
            &base_samples,
        )
        .expect_err("1-frame boundary drift must fail A26");
        assert!(err.contains("[A26-BOUNDARY]"), "got: {err}");

        // 2. Fade decision drift
        let err = validate_a26_virtual_parity(
            "canary-fade",
            100,
            100,
            200,
            200,
            1000,
            1000,
            false,
            true,
            Some(-18.0),
            Some(-18.0),
            2,
            2,
            &base_samples,
            &base_samples,
        )
        .expect_err("fade decision mismatch must fail A26");
        assert!(err.contains("[A26-FADE]"), "got: {err}");

        // 3. Output frame count drift
        let err = validate_a26_virtual_parity(
            "canary-frames",
            100,
            100,
            200,
            200,
            1000,
            1000,
            true,
            true,
            Some(-18.0),
            Some(-18.0),
            3,
            2,
            &base_samples,
            &base_samples,
        )
        .expect_err("frame length mismatch must fail A26");
        assert!(err.contains("[A26-FRAMES]"), "got: {err}");

        // 4. Single-ULP sample drift
        let mut drifted = base_samples;
        drifted[2] = f32::from_bits(drifted[2].to_bits() ^ 1);
        let err = validate_a26_virtual_parity(
            "canary-sample",
            100,
            100,
            200,
            200,
            1000,
            1000,
            true,
            true,
            Some(-18.0),
            Some(-18.0),
            2,
            2,
            &drifted,
            &base_samples,
        )
        .expect_err("1-ULP sample drift must fail A26");
        assert!(err.contains("[A26-SAMPLE]"), "got: {err}");
    }

    #[test]
    fn a26_handles_all_silent_empty_and_short_edge_cases() {
        let dir = TempDir::new().expect("tempdir");
        let cfg = NormalizeConfig {
            head_ms: 100,
            tail_ms: 200,
            silence_threshold_dbfs: -60.0,
            fade_out: Some(FadeOutConfig {
                fade_len_ms: 500,
                threshold_dbfs: -30.0,
                detect_window_ms: 100,
            }),
        };

        // 1) Fully silent WAV across multiple 64 KiB streaming chunks (~1.5 s at 48 kHz stereo PCM16).
        let silent_path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "all_silent.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 48_000,
                channels: 2,
                head_silence: 72_000,
                body_frames: 0,
                tail_silence: 0,
                body_amplitude: 0.0,
            },
        );
        let mut riff = RiffFile::read(&silent_path).expect("read");
        let report = transform_in_memory(&mut riff, &cfg).expect("transform");
        let expected = decode_riff_data_f32(&riff);
        let mut src =
            VirtualWavSource::open(&silent_path, Some(&cfg), WavTimelineMode::AfterVirtual)
                .expect("open");
        assert!(src.analysis().is_all_silent());
        assert!(!src.analysis().fade_out_applied);
        assert_eq!(src.analysis().fade_out_applied, report.fade_out_applied);
        let actual = drain_source(&mut src, 512);
        assert_eq!(actual, expected);
        assert!(actual.iter().all(|&s| s == 0.0));
        // Synthetic-only playback never needed to open the file handle during reads.
        assert!(!src.has_open_handle());

        // 2) Short clip whose body is shorter than fade_len_ms (fade clamps to body length).
        let short_path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "short.wav",
                case: SampleFormatCase::Pcm24,
                sample_rate: 16_000,
                channels: 2,
                head_silence: 17,
                body_frames: 111,
                tail_silence: 23,
                body_amplitude: 0.8,
            },
        );
        let mut short_riff = RiffFile::read(&short_path).expect("read");
        let short_report = transform_in_memory(&mut short_riff, &cfg).expect("transform");
        let short_expected = decode_riff_data_f32(&short_riff);
        let mut short_src =
            VirtualWavSource::open(&short_path, Some(&cfg), WavTimelineMode::AfterVirtual)
                .expect("open");
        assert_eq!(
            short_src.analysis().fade_out_applied,
            short_report.fade_out_applied
        );
        let short_actual = drain_source(&mut short_src, 19);
        assert_eq!(short_actual, short_expected);

        // 3) Zero-frame empty data chunk.
        let empty_path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "empty.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 48_000,
                channels: 1,
                head_silence: 0,
                body_frames: 0,
                tail_silence: 0,
                body_amplitude: 0.0,
            },
        );
        let mut empty_src =
            VirtualWavSource::open(&empty_path, Some(&cfg), WavTimelineMode::AfterVirtual)
                .expect("open");
        assert!(empty_src.analysis().is_all_silent());
        assert_eq!(empty_src.total_frames(), 4_800 + 9_600);
        assert_eq!(drain_source(&mut empty_src, 1024).len(), 4_800 + 9_600);
    }

    #[test]
    fn a26_streaming_tail_scan_matches_across_multi_chunk_64kib_boundary() {
        let dir = TempDir::new().expect("tempdir");
        // 3 seconds of tail silence at 48 kHz stereo PCM16 = 576 KiB (~9 streaming chunks).
        let path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "long_tail.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 48_000,
                channels: 2,
                head_silence: 80_000,  // > 64 KiB head silence (320 KiB)
                body_frames: 12_345,   // non-aligned body
                tail_silence: 144_321, // > 576 KiB tail silence
                body_amplitude: 0.5,
            },
        );
        let cfg = NormalizeConfig::default();
        let mut riff = RiffFile::read(&path).expect("read");
        let fmt = riff.fmt_info().expect("fmt");
        let idx = riff.data_chunk_index().expect("data");
        let mem_bounds = detect_boundaries(
            &riff.chunks[idx].payload,
            &fmt,
            &crate::audio::silence::SilenceConfig::default(),
        )
        .expect("mem bounds");
        let src =
            VirtualWavSource::open(&path, Some(&cfg), WavTimelineMode::AfterVirtual).expect("open");
        assert_eq!(
            src.analysis().boundaries.head_frames,
            mem_bounds.head_frames
        );
        assert_eq!(
            src.analysis().boundaries.tail_frames,
            mem_bounds.tail_frames
        );
        assert_eq!(
            src.analysis().boundaries.total_frames,
            mem_bounds.total_frames
        );
        // Envelope must have non-zero bins in the body and zero in long silence tails.
        assert!(src.analysis().before_envelope.iter().any(|&v| v > 50));
        assert_eq!(src.analysis().before_envelope[0], 0);
        assert_eq!(src.analysis().before_envelope[ENVELOPE_BINS - 1], 0);
        // After projection should place zero bins at head/tail padding and non-zero in body.
        let after_env = src.current_envelope();
        assert_eq!(after_env[0], 0);
        assert_eq!(after_env[ENVELOPE_BINS - 1], 0);
        assert!(after_env.iter().any(|&v| v > 50));
        let _ = transform_in_memory(&mut riff, &cfg).expect("transform");
    }

    #[test]
    fn ab_mapping_is_bijective_over_body_and_snaps_safely_in_silence() {
        let detected_head = 67_200; // 1.4 s @ 48k
        let body = 480_000; // 10 s
        let target_head = 24_000; // 0.5 s
        let original = detected_head + body + 120_000;

        // Leading silence snaps to 0 in both directions.
        assert_eq!(map_before_to_after(0, detected_head, body, target_head), 0);
        assert_eq!(
            map_before_to_after(detected_head - 1, detected_head, body, target_head),
            0
        );
        assert_eq!(
            map_after_to_before(0, detected_head, body, target_head, original),
            0
        );
        assert_eq!(
            map_after_to_before(target_head - 1, detected_head, body, target_head, original),
            0
        );

        // Body round-trips with zero drift at start, middle, and end.
        for offset in [0, 1, 48_000, body / 2, body - 1, body] {
            let before = detected_head + offset;
            let after = map_before_to_after(before, detected_head, body, target_head);
            assert_eq!(after, target_head + offset);
            let round_trip = map_after_to_before(after, detected_head, body, target_head, original);
            assert_eq!(round_trip, before);
        }

        // Trailing silence snaps to body end.
        assert_eq!(
            map_before_to_after(original - 1, detected_head, body, target_head),
            target_head + body
        );
        assert_eq!(
            map_after_to_before(
                target_head + body + 10_000,
                detected_head,
                body,
                target_head,
                original
            ),
            detected_head + body
        );
    }

    #[test]
    fn target_silence_update_is_o1_and_preserves_body_frame() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "live.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 10_000,
                channels: 1,
                head_silence: 5_000,
                body_frames: 20_000,
                tail_silence: 5_000,
                body_amplitude: 0.6,
            },
        );
        let cfg = NormalizeConfig {
            head_ms: 500,
            tail_ms: 1_000,
            ..Default::default()
        };
        let mut src =
            VirtualWavSource::open(&path, Some(&cfg), WavTimelineMode::AfterVirtual).expect("open");
        // Seek 3000 frames into body (5000 head + 3000 = 8000).
        src.seek_frame(8_000).unwrap();
        let new_pos = src.update_target_silence(200, 1_500);
        // New head is 2000 frames -> body offset 3000 must land at 5000.
        assert_eq!(new_pos, 5_000);
        assert_eq!(src.position_frames(), 5_000);
        assert_eq!(src.total_frames(), 2_000 + 20_000 + 15_000);
    }

    #[test]
    fn jump_tail_frame_handles_normal_fade_short_and_silent_clips() {
        let sr = 48_000;
        // Normal 10 s body, no fade -> body_end - 3 s.
        let pos_no_fade = compute_jump_tail_frame(&TailJumpParams {
            mode: WavTimelineMode::AfterVirtual,
            sample_rate: sr,
            detected_head_frames: 48_000,
            body_frames: 480_000,
            target_head_frames: 24_000,
            target_tail_frames: 48_000,
            original_frames: 600_000,
            fade_out_applied: false,
            fade_start_body_frame: 480_000,
        });
        assert_eq!(pos_no_fade, 24_000 + 480_000 - 144_000);

        // 10 s body with 2 s fade (starts at body frame 384_000) -> fade_start - 1 s.
        let pos_fade = compute_jump_tail_frame(&TailJumpParams {
            mode: WavTimelineMode::AfterVirtual,
            sample_rate: sr,
            detected_head_frames: 48_000,
            body_frames: 480_000,
            target_head_frames: 24_000,
            target_tail_frames: 48_000,
            original_frames: 600_000,
            fade_out_applied: true,
            fade_start_body_frame: 384_000,
        });
        assert_eq!(pos_fade, 24_000 + 384_000 - 48_000);

        // Short 1.5 s clip -> clamps to body_start.
        let pos_short = compute_jump_tail_frame(&TailJumpParams {
            mode: WavTimelineMode::AfterVirtual,
            sample_rate: sr,
            detected_head_frames: 48_000,
            body_frames: 72_000,
            target_head_frames: 24_000,
            target_tail_frames: 48_000,
            original_frames: 150_000,
            fade_out_applied: false,
            fade_start_body_frame: 72_000,
        });
        assert_eq!(pos_short, 24_000);

        // All silent -> 0.
        let pos_silent = compute_jump_tail_frame(&TailJumpParams {
            mode: WavTimelineMode::AfterVirtual,
            sample_rate: sr,
            detected_head_frames: 48_000,
            body_frames: 0,
            target_head_frames: 24_000,
            target_tail_frames: 48_000,
            original_frames: 48_000,
            fade_out_applied: false,
            fade_start_body_frame: 0,
        });
        assert_eq!(pos_silent, 0);
    }

    #[test]
    fn release_handle_drops_os_file_lock_and_resume_reopens_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let path = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "lock.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 16_000,
                channels: 1,
                head_silence: 0,
                body_frames: 1_600,
                tail_silence: 0,
                body_amplitude: 0.5,
            },
        );
        let mut src = VirtualWavSource::open(&path, None, WavTimelineMode::Before).expect("open");
        assert!(!src.has_open_handle());

        let mut first = vec![0.0_f32; 256];
        assert_eq!(src.read_frames(&mut first).expect("read 1"), 256);
        assert!(src.has_open_handle());

        src.release_handle();
        assert!(!src.has_open_handle());

        // On Windows, overwriting or renaming a file succeeds only once all handles are closed.
        let bytes = std::fs::read(&path).expect("read bytes");
        std::fs::write(&path, &bytes).expect("write must succeed after release_handle");

        // Continuing reads seamlessly reopens at the exact saved position.
        let mut second = vec![0.0_f32; 256];
        assert_eq!(src.read_frames(&mut second).expect("read 2"), 256);
        assert_eq!(src.position_frames(), 512);
    }

    #[test]
    fn rejects_symlink_and_missing_file_with_structured_errors() {
        let dir = TempDir::new().expect("tempdir");
        let missing = dir.path().join("does_not_exist.wav");
        let err = VirtualWavSource::open(&missing, None, WavTimelineMode::Before)
            .err()
            .expect("missing file must error");
        assert_eq!(err.code(), "playback_file_missing");

        let target = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "real.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 16_000,
                channels: 1,
                head_silence: 0,
                body_frames: 160,
                tail_silence: 0,
                body_amplitude: 0.5,
            },
        );
        let link = dir.path().join("link.wav");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(windows))]
        let linked = std::os::unix::fs::symlink(&target, &link);
        if linked.is_ok() {
            let err = VirtualWavSource::open(&link, None, WavTimelineMode::Before)
                .err()
                .expect("symlink must be rejected");
            assert_eq!(err.code(), "invalid_path");
        }
    }

    #[test]
    fn project_after_envelope_attenuates_fade_region_with_cos_squared_curve() {
        let body = [200_u8; ENVELOPE_BINS];
        let env = project_after_envelope(&body, 0, 16_000, 0, true, 8_000, 8_000);
        // First half is unattenuated (~200); final bin is near zero.
        assert_eq!(env[0], 200);
        assert_eq!(env[ENVELOPE_BINS / 4], 200);
        assert!(
            env[ENVELOPE_BINS - 1] < 10,
            "last bin should fade out: {}",
            env[ENVELOPE_BINS - 1]
        );
        assert!(env[ENVELOPE_BINS * 3 / 4] < 130 && env[ENVELOPE_BINS * 3 / 4] > 70);
    }

    fn encode_via_pipeline(
        dir: &TempDir,
        wav_path: &Path,
        out_name: &str,
        format: crate::pipeline::OutputFormat,
        metadata_patch: Option<crate::metadata::model::TagPatch>,
    ) -> PathBuf {
        let out_path = dir.path().join(out_name);
        let job = crate::pipeline::ConvertJob {
            input: wav_path.to_path_buf(),
            output: out_path.clone(),
            normalize: None,
            format,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch,
            metadata_options: crate::pipeline::OutputMetadataOptions::default(),
        };
        crate::pipeline::convert(&job).expect("pipeline convert for test fixture");
        out_path
    }

    #[test]
    fn decoded_file_source_decodes_seeks_and_releases_handle_across_mp3_ogg_flac() {
        use crate::audio::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
        use crate::metadata::encode_rgba_to_png;
        use crate::metadata::model::{FieldPatch, ImageInput, PicturePatch, TagPatch};
        use crate::pipeline::{OggQuality, OutputFormat};

        let dir = TempDir::new().expect("tempdir");
        // 1.5s stereo 48 kHz sine wave with clear non-zero energy throughout.
        let wav_48k = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "src_48k.wav",
                case: SampleFormatCase::Pcm16,
                sample_rate: 48_000,
                channels: 2,
                head_silence: 0,
                body_frames: 72_000,
                tail_silence: 0,
                body_amplitude: 0.6,
            },
        );
        // 1.0s stereo 96 kHz 24-bit WAV for Hi-Res FLAC.
        let wav_96k = write_wav_fixture(
            &dir,
            &WavFixtureSpec {
                name: "src_96k.wav",
                case: SampleFormatCase::Pcm24,
                sample_rate: 96_000,
                channels: 2,
                head_silence: 0,
                body_frames: 96_000,
                tail_silence: 0,
                body_amplitude: 0.5,
            },
        );

        // Attach ID3v2 + PNG cover art to MP3 to verify id3v2 probe skipping.
        let rgba = [14_u8, 165, 233, 255].repeat(32 * 32);
        let png_bytes = encode_rgba_to_png(32, 32, &rgba).expect("encode cover png");
        let patch = TagPatch {
            title: FieldPatch::Set("Multi-Format Test".into()),
            artist: FieldPatch::Set("NomaYeah".into()),
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: png_bytes,
                    mime_type: Some("image/png".into()),
                },
                optimize: None,
            },
            ..TagPatch::default()
        };

        let mp3_cbr = encode_via_pipeline(
            &dir,
            &wav_48k,
            "out_cbr.mp3",
            OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
            Some(patch.clone()),
        );
        let mp3_vbr = encode_via_pipeline(
            &dir,
            &wav_48k,
            "out_vbr.mp3",
            OutputFormat::Mp3(Mp3BitrateMode::Vbr(Mp3VbrQuality::new(2).unwrap())),
            Some(patch),
        );
        let ogg_stereo = encode_via_pipeline(
            &dir,
            &wav_48k,
            "out_stereo.ogg",
            OutputFormat::Ogg {
                quality: OggQuality::new(6).unwrap(),
                mono: false,
            },
            None,
        );
        let ogg_mono = encode_via_pipeline(
            &dir,
            &wav_48k,
            "out_mono.ogg",
            OutputFormat::Ogg {
                quality: OggQuality::new(5).unwrap(),
                mono: true,
            },
            None,
        );
        let flac_48k =
            encode_via_pipeline(&dir, &wav_48k, "out_48k.flac", OutputFormat::Flac, None);
        let flac_96k =
            encode_via_pipeline(&dir, &wav_96k, "out_96k.flac", OutputFormat::Flac, None);

        let cases: &[(&str, &Path, u32, u16, u64)] = &[
            ("mp3_cbr", &mp3_cbr, 48_000, 2, 72_000),
            ("mp3_vbr", &mp3_vbr, 48_000, 2, 72_000),
            ("ogg_stereo", &ogg_stereo, 48_000, 2, 72_000),
            ("ogg_mono", &ogg_mono, 48_000, 1, 72_000),
            ("flac_48k", &flac_48k, 48_000, 2, 72_000),
            ("flac_96k", &flac_96k, 96_000, 2, 96_000),
        ];

        for &(label, path, exp_sr, exp_ch, exp_frames) in cases {
            let mut src = DecodedFileSource::open(path)
                .unwrap_or_else(|e| panic!("{label}: open failed: {e}"));
            assert_eq!(src.sample_rate(), exp_sr, "{label} sample_rate");
            assert_eq!(src.channels(), exp_ch, "{label} channels");
            // Open must release the OS handle immediately (lazy reopen on read).
            assert!(!src.has_open_handle(), "{label} handle held after open");
            // Duration should closely match source length (within 200 ms for lossy framing).
            let tol = u64::from(exp_sr) / 5;
            assert!(
                src.total_frames().abs_diff(exp_frames) <= tol,
                "{label}: total_frames={} expected≈{exp_frames}",
                src.total_frames()
            );

            // Decode full stream linearly and verify audible finite PCM.
            let mut buf = vec![0.0_f32; 2048 * usize::from(exp_ch)];
            let mut total_read = 0_u64;
            let mut peak = 0.0_f32;
            loop {
                let n = src
                    .read_frames(&mut buf)
                    .unwrap_or_else(|e| panic!("{label}: read failed: {e}"));
                if n == 0 {
                    break;
                }
                for &s in &buf[..n * usize::from(exp_ch)] {
                    assert!(s.is_finite(), "{label}: non-finite sample");
                    peak = peak.max(s.abs());
                }
                total_read += n as u64;
            }
            assert!(src.has_open_handle(), "{label} handle should open on read");
            assert!(
                total_read > exp_frames / 2,
                "{label}: too few frames decoded: {total_read}"
            );
            // Stereo fixture uses L=+1.0, R=-0.75 so mono fold-down has expected peak ~0.075.
            let min_peak = if exp_ch == 1 { 0.05 } else { 0.2 };
            assert!(
                peak > min_peak,
                "{label}: decoded audio silent (peak={peak}, min={min_peak})"
            );

            // Seek back to midpoint and forward near end, verifying audible frames.
            let mid = src.total_frames() / 2;
            let actual_mid = src.seek_frame(mid).expect("seek midpoint");
            assert_eq!(actual_mid, mid, "{label} seek midpoint pos");
            let n_mid = src.read_frames(&mut buf).expect("read after mid seek");
            assert!(n_mid > 0, "{label}: read after midpoint seek returned 0");
            let mid_peak = buf[..n_mid * usize::from(exp_ch)]
                .iter()
                .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            assert!(
                mid_peak > min_peak,
                "{label}: midpoint read silent (peak={mid_peak}, min={min_peak})"
            );

            // For lossless FLAC, also verify seeking into the shorter final block works cleanly.
            if label.starts_with("flac_") {
                let tail_target = src.total_frames().saturating_sub(512);
                assert_eq!(
                    src.seek_frame(tail_target).expect("seek flac tail"),
                    tail_target
                );
                let n_tail = src.read_frames(&mut buf).expect("read flac tail");
                assert!(n_tail > 0, "{label}: tail read returned 0 frames");
            }

            // Seek to 0 (backward) and read.
            assert_eq!(src.seek_frame(0).expect("seek 0"), 0);
            let n_start = src.read_frames(&mut buf).expect("read after seek 0");
            assert!(n_start > 0, "{label}: read after seek 0 returned 0");

            // Release handle and verify Windows allows exclusive rewrite/rename while paused.
            src.release_handle();
            assert!(!src.has_open_handle(), "{label}: handle still open");
            let renamed = path.with_extension("tmp_lock_check");
            std::fs::rename(path, &renamed)
                .unwrap_or_else(|e| panic!("{label}: Windows file lock still held: {e}"));
            std::fs::rename(&renamed, path).expect("restore renamed file");

            // Lazy reopen at retained position after release_handle must succeed.
            assert_eq!(src.position_frames(), n_start as u64);
            let n_resume = src
                .read_frames(&mut buf)
                .unwrap_or_else(|e| panic!("{label}: resume after release failed: {e}"));
            assert!(n_resume > 0, "{label}: resume read returned 0");
            src.release_handle();
        }
    }

    #[test]
    fn decoded_file_source_rejects_missing_corrupt_and_symlink() {
        let dir = TempDir::new().expect("tempdir");

        let missing = dir.path().join("missing.mp3");
        let err = DecodedFileSource::open(&missing)
            .err()
            .expect("missing mp3 must fail");
        assert_eq!(err.code(), "playback_file_missing");

        let corrupt = dir.path().join("corrupt.mp3");
        std::fs::write(&corrupt, b"ID3fake").expect("write corrupt mp3");
        let err = DecodedFileSource::open(&corrupt)
            .err()
            .expect("corrupt mp3 must fail");
        assert_eq!(err.code(), "playback_unsupported");

        let link = dir.path().join("link.mp3");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&corrupt, &link);
        #[cfg(not(windows))]
        let linked = std::os::unix::fs::symlink(&corrupt, &link);
        if linked.is_ok() {
            let err = DecodedFileSource::open(&link)
                .err()
                .expect("symlink must be rejected");
            assert_eq!(err.code(), "invalid_path");
        }
    }

    #[test]
    fn decoded_file_source_rejects_truncated_flac_and_ogg_and_handles_vbr_and_open_ended_scan() {
        use crate::audio::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
        use crate::pipeline::{
            convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions,
        };

        let dir = TempDir::new().expect("tempdir");
        let sr = 48_000_u32;
        let frames = (sr * 3) as usize; // 144,000 frames
        let wav_path = dir.path().join("src_trunc.wav");
        {
            let mut raw = Vec::with_capacity(44 + frames * 4);
            let data_bytes = (frames * 4) as u32;
            raw.extend_from_slice(b"RIFF");
            raw.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            raw.extend_from_slice(b"WAVEfmt ");
            raw.extend_from_slice(&16_u32.to_le_bytes());
            raw.extend_from_slice(&1_u16.to_le_bytes());
            raw.extend_from_slice(&2_u16.to_le_bytes());
            raw.extend_from_slice(&sr.to_le_bytes());
            raw.extend_from_slice(&(sr * 4).to_le_bytes());
            raw.extend_from_slice(&4_u16.to_le_bytes());
            raw.extend_from_slice(&16_u16.to_le_bytes());
            raw.extend_from_slice(b"data");
            raw.extend_from_slice(&data_bytes.to_le_bytes());
            for i in 0..frames {
                // Loud first second then quieter body so VBR bitrates vary sharply.
                let amp = if i < sr as usize { 0.8 } else { 0.05 };
                let s = ((i as f32 / sr as f32 * 440.0 * std::f32::consts::TAU).sin()
                    * amp
                    * i16::MAX as f32) as i16;
                raw.extend_from_slice(&s.to_le_bytes());
                raw.extend_from_slice(&s.to_le_bytes());
            }
            std::fs::write(&wav_path, raw).expect("write wav");
        }

        let flac_path = dir.path().join("full.flac");
        let ogg_path = dir.path().join("full.ogg");
        let mp3_cbr_path = dir.path().join("full_cbr.mp3");
        let mp3_vbr_path = dir.path().join("full_vbr.mp3");

        for (out, fmt) in [
            (&flac_path, OutputFormat::Flac),
            (
                &ogg_path,
                OutputFormat::Ogg {
                    quality: OggQuality::new(5).unwrap(),
                    mono: false,
                },
            ),
            (
                &mp3_cbr_path,
                OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
            ),
            (
                &mp3_vbr_path,
                OutputFormat::Mp3(Mp3BitrateMode::Vbr(Mp3VbrQuality::new(2).unwrap())),
            ),
        ] {
            convert(&ConvertJob {
                input: wav_path.clone(),
                output: out.clone(),
                normalize: None,
                format: fmt,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: OutputMetadataOptions::default(),
            })
            .expect("convert fixture");
        }

        // 1) Valid FLAC, OGG, MP3 CBR, and VBR (with sharp bitrate transition!) all decode all 144,000 frames cleanly.
        let mut buf = vec![0.0_f32; 4096 * 2];
        for (label, path) in [
            ("flac", &flac_path),
            ("ogg", &ogg_path),
            ("mp3_cbr", &mp3_cbr_path),
            ("mp3_vbr", &mp3_vbr_path),
        ] {
            let mut src = DecodedFileSource::open(path).expect("open valid");
            assert_eq!(
                src.total_frames(),
                144_000,
                "{label}: exact total_frames expected"
            );
            let mut decoded = 0_u64;
            loop {
                let n = src
                    .read_frames(&mut buf)
                    .unwrap_or_else(|e| panic!("{label}: valid stream errored at {decoded}: {e}"));
                if n == 0 {
                    break;
                }
                decoded += n as u64;
            }
            assert_eq!(
                decoded, 144_000,
                "{label}: must decode full track without premature cutoff"
            );
        }

        // 2) Truncated FLAC (25% copy) declares 144,000 frames in STREAMINFO and MUST fail with error (never clean EOF).
        let flac_bytes = std::fs::read(&flac_path).expect("read flac");
        let trunc_flac = dir.path().join("trunc.flac");
        std::fs::write(&trunc_flac, &flac_bytes[..flac_bytes.len() / 4]).expect("write trunc flac");
        let mut tflac = DecodedFileSource::open(&trunc_flac).expect("open trunc flac");
        assert_eq!(tflac.total_frames(), 144_000);
        let mut flac_err = None;
        loop {
            match tflac.read_frames(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    flac_err = Some(e);
                    break;
                }
            }
        }
        assert!(
            flac_err.is_some(),
            "truncated FLAC must return an error instead of silent EOF"
        );

        // Seeking into the missing tail of a truncated FLAC must also error (never silent EOF).
        let mut tflac_seek = DecodedFileSource::open(&trunc_flac).expect("open trunc flac seek");
        let _ = tflac_seek.seek_frame(120_000);
        let seek_read_res = tflac_seek.read_frames(&mut buf);
        assert!(
            seek_read_res.is_err(),
            "reading past truncation point after seek must fail, got {seek_read_res:?}"
        );

        // 3) Truncated OGG (50% & 75% copies, missing EOS page) MUST fail during open/scan or read.
        let ogg_bytes = std::fs::read(&ogg_path).expect("read ogg");
        for pct in [50usize, 75] {
            let trunc_ogg = dir.path().join(format!("trunc_{pct}.ogg"));
            std::fs::write(&trunc_ogg, &ogg_bytes[..ogg_bytes.len() * pct / 100])
                .expect("write trunc ogg");
            let open_or_read_err = match DecodedFileSource::open(&trunc_ogg) {
                Err(e) => Some(e),
                Ok(mut s) => loop {
                    match s.read_frames(&mut buf) {
                        Ok(0) => break None,
                        Ok(_) => {}
                        Err(e) => break Some(e),
                    }
                },
            };
            assert!(
                open_or_read_err.is_some(),
                "truncated OGG ({pct}%) must fail instead of ending cleanly"
            );
        }

        // 4) Unknown-duration stream exceeding packet scan budget (`OpenEnded`) MUST NOT stop early!
        let mut open_ended =
            DecodedFileSource::open_with_scan_limit(&mp3_cbr_path, 5).expect("open with 5-pkt cap");
        let initial_estimate = open_ended.total_frames();
        assert_eq!(
            initial_estimate,
            5 * 1_152,
            "initial scan estimate must stop at scan budget (5 packets)"
        );
        let mut decoded_all = 0_u64;
        loop {
            let n = open_ended
                .read_frames(&mut buf)
                .expect("open-ended playback must continue cleanly past scan limit");
            if n == 0 {
                break;
            }
            decoded_all += n as u64;
        }
        assert_eq!(
            decoded_all, 144_000,
            "open-ended stream must decode all 144,000 frames instead of cutting off at {initial_estimate}"
        );
        assert_eq!(open_ended.total_frames(), 144_000);
    }
}
