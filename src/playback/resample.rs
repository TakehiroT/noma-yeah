//! Real-time playback DSP primitives: safe-Rust lock-free SPSC stereo ring
//! buffer, double-buffered zero-click stream switcher, 5 ms cosine ramps &
//! equal-power crossfade, clip-safe stereo downmix, and `rubato` streaming
//! sample-rate conversion.
//!
//! Zero `unsafe` code, zero heap allocations and zero locks inside the audio
//! render callback.

use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Indexing, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};

use crate::error::{AppError, AppResult};

/// Default click-prevention ramp / crossfade duration in milliseconds (design §3.3 #3).
pub const RAMP_DURATION_MS: u64 = 5;

/// Streaming resampler input chunk size in frames.
const RESAMPLE_CHUNK_FRAMES: usize = 512;

/// Number of output frames for a 5 ms ramp at `sample_rate` (at least 1 frame).
#[must_use]
pub fn ramp_frames_for_rate(sample_rate: u32) -> usize {
    ((u64::from(sample_rate).saturating_mul(RAMP_DURATION_MS)) / 1_000).max(1) as usize
}

/// Smooth raised-cosine fade-in gain (`0.0 -> 1.0`) over `len` frames.
#[must_use]
pub fn raised_cosine_fade_in(index: usize, len: usize) -> f32 {
    if len <= 1 || index + 1 >= len {
        return 1.0;
    }
    let t = (index + 1) as f32 / len as f32;
    0.5 * (1.0 - (PI * t).cos())
}

/// Smooth raised-cosine fade-out gain (`1.0 -> 0.0`) over `len` frames.
#[must_use]
pub fn raised_cosine_fade_out(index: usize, len: usize) -> f32 {
    if len <= 1 || index + 1 >= len {
        return 0.0;
    }
    let t = (index + 1) as f32 / len as f32;
    0.5 * (1.0 + (PI * t).cos())
}

/// Equal-power crossfade gains `(old_gain, new_gain)` over `len` frames.
/// Satisfies `old_gain² + new_gain² == 1.0` so continuous music experiences
/// neither a click nor a volume dip on A/B switching (design §1.2).
#[must_use]
pub fn equal_power_crossfade_gains(index: usize, len: usize) -> (f32, f32) {
    if len <= 1 || index + 1 >= len {
        return (0.0, 1.0);
    }
    let t = (index + 1) as f32 / len as f32;
    let angle = FRAC_PI_2 * t;
    (angle.cos(), angle.sin())
}

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Converts interleaved audio of any channel count (`1`, `2`, `6` [5.1], or
/// arbitrary `>= 3`) into clip-safe interleaved stereo (`out_stereo.len() >= frames * 2`).
///
/// Non-finite samples (NaN / Inf) are replaced with `0.0` to protect speakers.
pub fn mix_to_stereo(src_interleaved: &[f32], channels: u16, out_stereo: &mut [f32]) -> usize {
    let ch = usize::from(channels);
    if ch == 0 {
        return 0;
    }
    let frames = (src_interleaved.len() / ch).min(out_stereo.len() / 2);
    match ch {
        1 => {
            for i in 0..frames {
                let s = sanitize_sample(src_interleaved[i]);
                out_stereo[i * 2] = s;
                out_stereo[i * 2 + 1] = s;
            }
        }
        2 => {
            for i in 0..frames {
                out_stereo[i * 2] = sanitize_sample(src_interleaved[i * 2]);
                out_stereo[i * 2 + 1] = sanitize_sample(src_interleaved[i * 2 + 1]);
            }
        }
        6 => {
            // Standard WAVE 5.1 layout: FL, FR, FC, LFE, BL, BR.
            // Normalize by peak sum (1 + 2 * 1/sqrt(2)) so [-1, 1] inputs never clip.
            const NORM: f32 = 1.0 / (1.0 + FRAC_1_SQRT_2 + FRAC_1_SQRT_2);
            for i in 0..frames {
                let base = i * 6;
                let fl = sanitize_sample(src_interleaved[base]);
                let fr = sanitize_sample(src_interleaved[base + 1]);
                let fc = sanitize_sample(src_interleaved[base + 2]);
                let bl = sanitize_sample(src_interleaved[base + 4]);
                let br = sanitize_sample(src_interleaved[base + 5]);
                let l = (fl + FRAC_1_SQRT_2 * fc + FRAC_1_SQRT_2 * bl) * NORM;
                let r = (fr + FRAC_1_SQRT_2 * fc + FRAC_1_SQRT_2 * br) * NORM;
                out_stereo[i * 2] = sanitize_sample(l);
                out_stereo[i * 2 + 1] = sanitize_sample(r);
            }
        }
        _ => {
            let max_side = ch.div_ceil(2) as f32;
            let norm = 1.0 / max_side;
            for i in 0..frames {
                let base = i * ch;
                let mut l = 0.0_f32;
                let mut r = 0.0_f32;
                for c in 0..ch {
                    let s = sanitize_sample(src_interleaved[base + c]);
                    if c % 2 == 0 {
                        l += s;
                    } else {
                        r += s;
                    }
                }
                out_stereo[i * 2] = sanitize_sample(l * norm);
                out_stereo[i * 2 + 1] = sanitize_sample(r * norm);
            }
        }
    }
    frames
}

/// Safe-Rust single-producer / single-consumer stereo `f32` ring buffer.
///
/// Uses `AtomicU32` sample slots with acquire/release index synchronization so
/// the real-time audio callback performs zero locks, zero heap allocations, and
/// zero `unsafe` operations.
pub struct StereoRingBuffer {
    slots: Box<[AtomicU32]>,
    mask: usize,
    capacity_samples: usize,
    /// Consumer read cursor (sample units, monotonically wrapping).
    head: AtomicUsize,
    /// Producer write cursor (sample units, monotonically wrapping).
    tail: AtomicUsize,
}

impl StereoRingBuffer {
    /// Allocates a power-of-two ring capable of holding at least `min_frames`
    /// interleaved stereo frames.
    #[must_use]
    pub fn with_min_frames(min_frames: usize) -> Self {
        let frames = min_frames.max(64).next_power_of_two();
        let capacity_samples = frames * 2;
        debug_assert!(capacity_samples.is_power_of_two());
        let mut vec = Vec::with_capacity(capacity_samples);
        vec.resize_with(capacity_samples, || AtomicU32::new(0));
        Self {
            slots: vec.into_boxed_slice(),
            mask: capacity_samples - 1,
            capacity_samples,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        self.capacity_samples / 2
    }

    #[must_use]
    pub fn len_frames(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head) / 2
    }

    #[must_use]
    pub fn free_frames(&self) -> usize {
        self.capacity_frames().saturating_sub(self.len_frames())
    }

    /// Resets cursors when the caller owns exclusive access (no concurrent
    /// consumer reading this ring).
    pub fn reset_exclusive(&self) {
        self.head.store(0, Ordering::Relaxed);
        self.tail.store(0, Ordering::Release);
    }

    /// Producer side: writes up to `interleaved.len() / 2` stereo frames and
    /// returns the number of frames pushed.
    pub fn push_stereo(&self, interleaved: &[f32]) -> usize {
        let req_frames = interleaved.len() / 2;
        if req_frames == 0 {
            return 0;
        }
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Relaxed);
        let free_samples = self.capacity_samples - tail.wrapping_sub(head);
        let write_frames = req_frames.min(free_samples / 2);
        let write_samples = write_frames * 2;
        for (i, &sample) in interleaved[..write_samples].iter().enumerate() {
            let idx = tail.wrapping_add(i) & self.mask;
            self.slots[idx].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.tail
            .store(tail.wrapping_add(write_samples), Ordering::Release);
        write_frames
    }

    /// Consumer side (real-time audio callback): pops up to `out.len() / 2`
    /// stereo frames and returns the number of frames read.
    pub fn pop_stereo(&self, out_interleaved: &mut [f32]) -> usize {
        let req_frames = out_interleaved.len() / 2;
        if req_frames == 0 {
            return 0;
        }
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Relaxed);
        let avail_samples = tail.wrapping_sub(head);
        let read_frames = req_frames.min(avail_samples / 2);
        let read_samples = read_frames * 2;
        for (i, dst) in out_interleaved[..read_samples].iter_mut().enumerate() {
            let idx = head.wrapping_add(i) & self.mask;
            *dst = f32::from_bits(self.slots[idx].load(Ordering::Relaxed));
        }
        self.head
            .store(head.wrapping_add(read_samples), Ordering::Release);
        read_frames
    }
}

/// One half of the double-buffered playback transport.
pub struct TransportSlot {
    pub ring: StereoRingBuffer,
    /// Timeline frame at which this slot started feeding samples.
    pub base_source_frame: AtomicU64,
    /// Total source frames of the timeline for clamping reported position.
    pub total_source_frames: AtomicU64,
    /// Source timeline sample rate (for converting output frames -> source frames).
    pub source_sample_rate: AtomicU32,
    /// Number of output frames consumed by the audio callback from this slot.
    pub played_output_frames: AtomicU64,
    /// Set by producer once the source reaches EOF and all resampled samples
    /// have been pushed into `ring`.
    pub eof_pushed: AtomicBool,
    /// Set by consumer once `eof_pushed` is observed and `ring` has drained.
    pub eof_drained: AtomicBool,
    /// Playback token owning this slot (prevents stale EOF events).
    pub token: AtomicU64,
}

impl TransportSlot {
    #[must_use]
    pub fn new(min_frames: usize) -> Self {
        Self {
            ring: StereoRingBuffer::with_min_frames(min_frames),
            base_source_frame: AtomicU64::new(0),
            total_source_frames: AtomicU64::new(0),
            source_sample_rate: AtomicU32::new(48_000),
            played_output_frames: AtomicU64::new(0),
            eof_pushed: AtomicBool::new(false),
            eof_drained: AtomicBool::new(false),
            token: AtomicU64::new(0),
        }
    }

    pub fn prepare_exclusive(
        &self,
        token: u64,
        base_source_frame: u64,
        total_source_frames: u64,
        source_sample_rate: u32,
    ) {
        self.ring.reset_exclusive();
        self.token.store(token, Ordering::Relaxed);
        self.base_source_frame
            .store(base_source_frame, Ordering::Relaxed);
        self.total_source_frames
            .store(total_source_frames, Ordering::Relaxed);
        self.source_sample_rate
            .store(source_sample_rate.max(1), Ordering::Relaxed);
        self.played_output_frames.store(0, Ordering::Relaxed);
        self.eof_drained.store(false, Ordering::Relaxed);
        self.eof_pushed.store(false, Ordering::Release);
    }

    /// Current audible frame position on the source timeline (lock-free).
    #[must_use]
    pub fn current_source_frame(&self, output_sample_rate: u32) -> u64 {
        let base = self.base_source_frame.load(Ordering::Acquire);
        let total = self.total_source_frames.load(Ordering::Acquire);
        let src_rate = u64::from(self.source_sample_rate.load(Ordering::Acquire));
        let played_out = self.played_output_frames.load(Ordering::Acquire);
        let out_rate = u64::from(output_sample_rate.max(1));
        let advanced =
            (u128::from(played_out) * u128::from(src_rate) / u128::from(out_rate)) as u64;
        base.saturating_add(advanced).min(total)
    }
}

/// Shared lock-free state between the `PlaybackWorker` producer thread and the
/// real-time audio output callback consumer.
///
/// Double-buffered slots (`0` and `1`) enable instant seek and click-free 5 ms
/// equal-power A/B crossfades directly from the live audible waveform without
/// mutating a ring while the callback is reading it.
pub struct AudioTransport {
    pub slots: [TransportSlot; 2],
    /// Slot index (`0` or `1`) published by the producer.
    pub desired_slot: AtomicUsize,
    /// Slot index currently owned exclusively by the consumer (after any
    /// crossfade from the previous slot has finished).
    pub consumer_slot: AtomicUsize,
    /// Whether the next switch to `desired_slot` should crossfade (true) or
    /// fade in cleanly from silence (false).
    pub switch_crossfade: AtomicBool,
    /// Target linear volume gain (`0.0..=1.0`, bits of `f32`).
    pub target_gain_bits: AtomicU32,
    /// Producer sets `true` to request a 5 ms smooth fade-out to silence
    /// (used before Pause / Stop).
    pub fade_out_requested: AtomicBool,
    /// Consumer sets `true` once the requested fade-out reaches silence.
    pub faded_out: AtomicBool,
    /// Output device sample rate.
    pub output_sample_rate: u32,
}

impl AudioTransport {
    /// Creates a transport with ~340 ms per slot at 48 kHz (16 384 stereo frames).
    #[must_use]
    pub fn new(output_sample_rate: u32, initial_gain: f32) -> Self {
        let min_frames = ((u64::from(output_sample_rate.max(8_000)) * 250) / 1_000) as usize;
        Self {
            slots: [
                TransportSlot::new(min_frames),
                TransportSlot::new(min_frames),
            ],
            desired_slot: AtomicUsize::new(0),
            consumer_slot: AtomicUsize::new(0),
            switch_crossfade: AtomicBool::new(false),
            target_gain_bits: AtomicU32::new(initial_gain.clamp(0.0, 1.0).to_bits()),
            fade_out_requested: AtomicBool::new(false),
            faded_out: AtomicBool::new(false),
            output_sample_rate: output_sample_rate.max(1),
        }
    }

    pub fn set_target_gain(&self, gain: f32) {
        self.target_gain_bits
            .store(gain.clamp(0.0, 1.0).to_bits(), Ordering::Release);
    }

    #[must_use]
    pub fn target_gain(&self) -> f32 {
        f32::from_bits(self.target_gain_bits.load(Ordering::Acquire))
    }

    /// Returns `true` when the inactive slot (`1 - desired_slot`) is free for
    /// exclusive producer reuse.
    #[must_use]
    pub fn inactive_slot_available(&self) -> bool {
        self.consumer_slot.load(Ordering::Acquire) == self.desired_slot.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn active_slot_index(&self) -> usize {
        self.desired_slot.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn current_source_frame(&self) -> u64 {
        let slot = self.desired_slot.load(Ordering::Acquire);
        self.slots[slot].current_source_frame(self.output_sample_rate)
    }

    /// Returns the active playback session token published on the current slot (lock-free).
    #[must_use]
    pub fn current_token(&self) -> u64 {
        let slot = self.desired_slot.load(Ordering::Acquire);
        self.slots[slot].token.load(Ordering::Acquire)
    }

    /// Lock-free, tear-free read of `(session_token, current_source_frame)` from
    /// the active transport slot. Used by the UI thread so the real-time audio
    /// callback never acquires a mutex (design §3.3 #2).
    #[must_use]
    pub fn current_token_and_frame(&self) -> (u64, u64) {
        for _ in 0..4 {
            let slot = self.desired_slot.load(Ordering::Acquire);
            let token = self.slots[slot].token.load(Ordering::Acquire);
            let frame = self.slots[slot].current_source_frame(self.output_sample_rate);
            if self.desired_slot.load(Ordering::Acquire) == slot {
                return (token, frame);
            }
        }
        let slot = self.desired_slot.load(Ordering::Acquire);
        (
            self.slots[slot].token.load(Ordering::Acquire),
            self.slots[slot].current_source_frame(self.output_sample_rate),
        )
    }
}

/// Real-time consumer state owned exclusively by the audio output callback.
pub struct AudioRenderConsumer {
    current_slot: usize,
    ramp_len: usize,
    fade_in_pos: usize,
    fade_out_pos: Option<usize>,
    /// Active crossfade `(from_slot, to_slot, frame_pos)`.
    crossfade: Option<(usize, usize, usize)>,
    current_gain: f32,
    gain_step_per_frame: f32,
}

impl AudioRenderConsumer {
    #[must_use]
    pub fn new(output_sample_rate: u32, initial_gain: f32) -> Self {
        let ramp_len = ramp_frames_for_rate(output_sample_rate);
        Self {
            current_slot: 0,
            ramp_len,
            fade_in_pos: 0,
            fade_out_pos: None,
            crossfade: None,
            current_gain: initial_gain.clamp(0.0, 1.0),
            gain_step_per_frame: 1.0 / (ramp_len as f32),
        }
    }

    /// Fills `out_stereo` (interleaved stereo `f32`) with lock-free, allocation-free
    /// audio from `transport`.
    pub fn render(&mut self, transport: &AudioTransport, out_stereo: &mut [f32]) {
        let total_frames = out_stereo.len() / 2;
        if total_frames == 0 {
            return;
        }

        // Check for a newly published producer slot if no crossfade is already running.
        let desired = transport.desired_slot.load(Ordering::Acquire);
        if desired != self.current_slot && self.crossfade.is_none() {
            if transport.switch_crossfade.load(Ordering::Acquire) {
                self.crossfade = Some((self.current_slot, desired, 0));
            } else {
                self.current_slot = desired;
                self.fade_in_pos = 0;
                self.fade_out_pos = None;
                transport.faded_out.store(false, Ordering::Release);
                transport.consumer_slot.store(desired, Ordering::Release);
            }
        }

        // Check for producer fade-out request (Pause / Stop).
        let want_fade_out = transport.fade_out_requested.load(Ordering::Acquire);
        if want_fade_out && self.fade_out_pos.is_none() {
            self.fade_out_pos = Some(0);
        } else if !want_fade_out && self.fade_out_pos.is_some() {
            self.fade_out_pos = None;
            self.fade_in_pos = 0;
            transport.faded_out.store(false, Ordering::Release);
        }

        let target_gain = transport.target_gain();

        // Process in small fixed stack chunks to avoid any heap allocation.
        const CHUNK: usize = 256;
        let mut old_buf = [0.0_f32; CHUNK * 2];
        let mut new_buf = [0.0_f32; CHUNK * 2];

        let mut frame_offset = 0;
        while frame_offset < total_frames {
            let n = (total_frames - frame_offset).min(CHUNK);
            let out_slice = &mut out_stereo[frame_offset * 2..(frame_offset + n) * 2];

            if let Some((from_slot, to_slot, mut xfade_pos)) = self.crossfade {
                let old_read = transport.slots[from_slot]
                    .ring
                    .pop_stereo(&mut old_buf[..n * 2]);
                old_buf[old_read * 2..n * 2].fill(0.0);
                let new_read = transport.slots[to_slot]
                    .ring
                    .pop_stereo(&mut new_buf[..n * 2]);
                new_buf[new_read * 2..n * 2].fill(0.0);

                if new_read > 0 {
                    transport.slots[to_slot]
                        .played_output_frames
                        .fetch_add(new_read as u64, Ordering::Release);
                }

                let mut finished = false;
                for i in 0..n {
                    let (l, r) = if xfade_pos < self.ramp_len {
                        let (g_old, g_new) = equal_power_crossfade_gains(xfade_pos, self.ramp_len);
                        xfade_pos += 1;
                        if xfade_pos >= self.ramp_len {
                            finished = true;
                        }
                        (
                            old_buf[i * 2] * g_old + new_buf[i * 2] * g_new,
                            old_buf[i * 2 + 1] * g_old + new_buf[i * 2 + 1] * g_new,
                        )
                    } else {
                        finished = true;
                        (new_buf[i * 2], new_buf[i * 2 + 1])
                    };
                    let gain = self.step_envelope_and_volume(transport, target_gain);
                    out_slice[i * 2] = sanitize_sample(l * gain);
                    out_slice[i * 2 + 1] = sanitize_sample(r * gain);
                }

                if finished {
                    self.current_slot = to_slot;
                    self.crossfade = None;
                    self.fade_in_pos = self.ramp_len; // crossfade already transitioned smoothly
                    transport.consumer_slot.store(to_slot, Ordering::Release);
                } else {
                    self.crossfade = Some((from_slot, to_slot, xfade_pos));
                }
            } else {
                let slot = &transport.slots[self.current_slot];
                let read = slot.ring.pop_stereo(&mut new_buf[..n * 2]);
                new_buf[read * 2..n * 2].fill(0.0);

                if read > 0 {
                    slot.played_output_frames
                        .fetch_add(read as u64, Ordering::Release);
                } else if slot.eof_pushed.load(Ordering::Acquire) && slot.ring.len_frames() == 0 {
                    slot.eof_drained.store(true, Ordering::Release);
                }

                for i in 0..n {
                    let gain = self.step_envelope_and_volume(transport, target_gain);
                    out_slice[i * 2] = sanitize_sample(new_buf[i * 2] * gain);
                    out_slice[i * 2 + 1] = sanitize_sample(new_buf[i * 2 + 1] * gain);
                }
            }

            frame_offset += n;
        }
    }

    #[inline]
    fn step_envelope_and_volume(&mut self, transport: &AudioTransport, target_gain: f32) -> f32 {
        // Smooth volume changes over 5 ms to prevent zipper noise.
        let diff = target_gain - self.current_gain;
        if diff.abs() <= self.gain_step_per_frame {
            self.current_gain = target_gain;
        } else {
            self.current_gain += diff.signum() * self.gain_step_per_frame;
        }

        let fade_in = if self.fade_in_pos < self.ramp_len {
            let g = raised_cosine_fade_in(self.fade_in_pos, self.ramp_len);
            self.fade_in_pos += 1;
            g
        } else {
            1.0
        };

        let fade_out = match self.fade_out_pos {
            Some(pos) if pos < self.ramp_len => {
                let g = raised_cosine_fade_out(pos, self.ramp_len);
                let next = pos + 1;
                self.fade_out_pos = Some(next);
                if next >= self.ramp_len {
                    transport.faded_out.store(true, Ordering::Release);
                }
                g
            }
            Some(_) => {
                transport.faded_out.store(true, Ordering::Release);
                0.0
            }
            None => 1.0,
        };

        self.current_gain * fade_in * fade_out
    }
}

enum ResamplerBackend {
    Passthrough,
    Fft(Box<Fft<f32>>),
    Sinc(Box<Async<f32>>),
}

/// Real-time stereo streaming sample-rate converter powered by `rubato`.
///
/// - When `source_rate == output_rate`, runs as zero-latency passthrough.
/// - For standard rational rate pairs (44.1 / 48 / 88.2 / 96 / 176.4 / 192 kHz,
///   etc.) uses `rubato::Fft` for high-speed anti-aliased conversion.
/// - For unusual coprime rate ratios falls back to `rubato::Async::new_sinc`
///   to avoid huge FFT block sizes while preserving anti-aliasing quality.
pub struct StreamingResampler {
    source_rate: u32,
    output_rate: u32,
    backend: ResamplerBackend,
    /// Interleaved stereo input accumulation queue.
    in_queue: Vec<f32>,
    /// Pre-allocated interleaved stereo output scratch buffer.
    out_scratch: Vec<f32>,
    /// Remaining startup delay output frames to trim after init/reset.
    delay_to_skip: usize,
    /// Total input frames fed since last reset (for exact EOF flush length).
    total_in_frames: u64,
    /// Total output frames emitted since last reset (after delay trimming).
    total_out_frames: u64,
}

impl StreamingResampler {
    pub fn new(source_rate: u32, output_rate: u32) -> AppResult<Self> {
        if source_rate == 0 || output_rate == 0 {
            return Err(AppError::Resample(format!(
                "invalid sample rate pair {source_rate} -> {output_rate}"
            )));
        }
        if source_rate == output_rate {
            return Ok(Self {
                source_rate,
                output_rate,
                backend: ResamplerBackend::Passthrough,
                in_queue: Vec::new(),
                out_scratch: Vec::new(),
                delay_to_skip: 0,
                total_in_frames: 0,
                total_out_frames: 0,
            });
        }

        let g = gcd_u32(source_rate, output_rate);
        let reduced_in = source_rate / g;
        let reduced_out = output_rate / g;

        let (backend, delay, max_out) = if reduced_in <= 2048 && reduced_out <= 2048 {
            let fft = Fft::<f32>::new(
                source_rate as usize,
                output_rate as usize,
                RESAMPLE_CHUNK_FRAMES,
                2,
                FixedSync::Input,
            )
            .map_err(|e| {
                AppError::Resample(format!("fft init {source_rate}->{output_rate}: {e}"))
            })?;
            let delay = fft.output_delay();
            let max_out = fft.output_frames_max();
            (ResamplerBackend::Fft(Box::new(fft)), delay, max_out)
        } else {
            let ratio = f64::from(output_rate) / f64::from(source_rate);
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: Some(0.925),
                oversampling_factor: 128,
                interpolation: SincInterpolationType::Linear,
                window: WindowFunction::BlackmanHarris2,
            };
            let sinc = Async::<f32>::new_sinc(
                ratio,
                1.0,
                &params,
                RESAMPLE_CHUNK_FRAMES,
                2,
                FixedAsync::Input,
            )
            .map_err(|e| {
                AppError::Resample(format!("sinc init {source_rate}->{output_rate}: {e}"))
            })?;
            let delay = sinc.output_delay();
            let max_out = sinc.output_frames_max();
            (ResamplerBackend::Sinc(Box::new(sinc)), delay, max_out)
        };

        Ok(Self {
            source_rate,
            output_rate,
            backend,
            in_queue: Vec::with_capacity(RESAMPLE_CHUNK_FRAMES * 4),
            out_scratch: vec![0.0_f32; max_out.max(RESAMPLE_CHUNK_FRAMES) * 2],
            delay_to_skip: delay,
            total_in_frames: 0,
            total_out_frames: 0,
        })
    }

    #[must_use]
    pub const fn source_rate(&self) -> u32 {
        self.source_rate
    }

    #[must_use]
    pub const fn output_rate(&self) -> u32 {
        self.output_rate
    }

    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        matches!(self.backend, ResamplerBackend::Passthrough)
    }

    /// Clears internal filter history for a fresh seek or track switch.
    pub fn reset(&mut self) {
        self.in_queue.clear();
        self.total_in_frames = 0;
        self.total_out_frames = 0;
        match &mut self.backend {
            ResamplerBackend::Passthrough => self.delay_to_skip = 0,
            ResamplerBackend::Fft(r) => {
                r.reset();
                self.delay_to_skip = r.output_delay();
            }
            ResamplerBackend::Sinc(r) => {
                r.reset();
                self.delay_to_skip = r.output_delay();
            }
        }
    }

    /// Feeds interleaved stereo `in_stereo` frames and appends resampled
    /// interleaved stereo frames into `out_stereo`.
    pub fn process(&mut self, in_stereo: &[f32], out_stereo: &mut Vec<f32>) -> AppResult<()> {
        let in_frames = in_stereo.len() / 2;
        if in_frames == 0 {
            return Ok(());
        }
        self.total_in_frames = self.total_in_frames.saturating_add(in_frames as u64);

        if matches!(self.backend, ResamplerBackend::Passthrough) {
            out_stereo.extend_from_slice(&in_stereo[..in_frames * 2]);
            self.total_out_frames = self.total_out_frames.saturating_add(in_frames as u64);
            return Ok(());
        }

        self.in_queue.extend_from_slice(&in_stereo[..in_frames * 2]);

        loop {
            let needed = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.input_frames_next(),
                ResamplerBackend::Sinc(r) => r.input_frames_next(),
            };
            let avail_frames = self.in_queue.len() / 2;
            if avail_frames < needed {
                break;
            }
            let out_need = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.output_frames_next(),
                ResamplerBackend::Sinc(r) => r.output_frames_next(),
            };
            if self.out_scratch.len() < out_need * 2 {
                self.out_scratch.resize(out_need * 2, 0.0);
            }
            let (consumed, produced) = {
                let in_adapter = InterleavedSlice::new(&self.in_queue[..needed * 2], 2, needed)
                    .map_err(|e| AppError::Resample(format!("in adapter: {e}")))?;
                let mut out_adapter =
                    InterleavedSlice::new_mut(&mut self.out_scratch[..out_need * 2], 2, out_need)
                        .map_err(|e| AppError::Resample(format!("out adapter: {e}")))?;
                match &mut self.backend {
                    ResamplerBackend::Passthrough => unreachable!(),
                    ResamplerBackend::Fft(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, None)
                    }
                    ResamplerBackend::Sinc(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, None)
                    }
                }
                .map_err(|e| AppError::Resample(format!("process chunk: {e}")))?
            };
            self.in_queue.drain(..consumed * 2);
            self.emit_trimmed_output(produced, out_stereo);
        }

        Ok(())
    }

    /// Flushes remaining buffered frames and filter delay at end-of-stream so
    /// trailing audio is never truncated.
    pub fn flush(&mut self, out_stereo: &mut Vec<f32>) -> AppResult<()> {
        if matches!(self.backend, ResamplerBackend::Passthrough) {
            return Ok(());
        }

        let expected_total_out = (u128::from(self.total_in_frames) * u128::from(self.output_rate)
            / u128::from(self.source_rate)) as u64;

        // First flush any partial queued input frames.
        let mut partial_frames = self.in_queue.len() / 2;
        if partial_frames > 0 {
            let needed = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.input_frames_next(),
                ResamplerBackend::Sinc(r) => r.input_frames_next(),
            };
            if self.in_queue.len() < needed * 2 {
                self.in_queue.resize(needed * 2, 0.0);
            }
            let out_need = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.output_frames_next(),
                ResamplerBackend::Sinc(r) => r.output_frames_next(),
            };
            if self.out_scratch.len() < out_need * 2 {
                self.out_scratch.resize(out_need * 2, 0.0);
            }
            let indexing = Indexing::new().partial_len(partial_frames);
            let (_, produced) = {
                let in_adapter = InterleavedSlice::new(&self.in_queue[..needed * 2], 2, needed)
                    .map_err(|e| AppError::Resample(format!("flush in adapter: {e}")))?;
                let mut out_adapter =
                    InterleavedSlice::new_mut(&mut self.out_scratch[..out_need * 2], 2, out_need)
                        .map_err(|e| AppError::Resample(format!("flush out adapter: {e}")))?;
                match &mut self.backend {
                    ResamplerBackend::Passthrough => unreachable!(),
                    ResamplerBackend::Fft(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
                    }
                    ResamplerBackend::Sinc(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
                    }
                }
                .map_err(|e| AppError::Resample(format!("flush partial: {e}")))?
            };
            self.in_queue.clear();
            partial_frames = 0;
            self.emit_capped_output(produced, expected_total_out, out_stereo);
        }
        let _ = partial_frames;

        // Drain the remaining internal filter delay with zero-filled chunks until
        // `expected_total_out` frames have been emitted.
        let mut guard = 0_usize;
        while self.total_out_frames < expected_total_out && guard < 16 {
            guard += 1;
            let needed = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.input_frames_next(),
                ResamplerBackend::Sinc(r) => r.input_frames_next(),
            };
            self.in_queue.resize(needed * 2, 0.0);
            let out_need = match &self.backend {
                ResamplerBackend::Passthrough => unreachable!(),
                ResamplerBackend::Fft(r) => r.output_frames_next(),
                ResamplerBackend::Sinc(r) => r.output_frames_next(),
            };
            if self.out_scratch.len() < out_need * 2 {
                self.out_scratch.resize(out_need * 2, 0.0);
            }
            let indexing = Indexing::new().partial_len(0);
            let (_, produced) = {
                let in_adapter = InterleavedSlice::new(&self.in_queue[..needed * 2], 2, needed)
                    .map_err(|e| AppError::Resample(format!("drain in adapter: {e}")))?;
                let mut out_adapter =
                    InterleavedSlice::new_mut(&mut self.out_scratch[..out_need * 2], 2, out_need)
                        .map_err(|e| AppError::Resample(format!("drain out adapter: {e}")))?;
                match &mut self.backend {
                    ResamplerBackend::Passthrough => unreachable!(),
                    ResamplerBackend::Fft(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
                    }
                    ResamplerBackend::Sinc(r) => {
                        r.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
                    }
                }
                .map_err(|e| AppError::Resample(format!("drain delay: {e}")))?
            };
            self.emit_capped_output(produced, expected_total_out, out_stereo);
        }
        self.in_queue.clear();
        Ok(())
    }

    fn emit_trimmed_output(&mut self, produced_frames: usize, out_stereo: &mut Vec<f32>) {
        if produced_frames == 0 {
            return;
        }
        let skip = self.delay_to_skip.min(produced_frames);
        self.delay_to_skip -= skip;
        let emit = produced_frames - skip;
        if emit > 0 {
            out_stereo.extend_from_slice(&self.out_scratch[skip * 2..(skip + emit) * 2]);
            self.total_out_frames = self.total_out_frames.saturating_add(emit as u64);
        }
    }

    fn emit_capped_output(
        &mut self,
        produced_frames: usize,
        expected_total_out: u64,
        out_stereo: &mut Vec<f32>,
    ) {
        if produced_frames == 0 {
            return;
        }
        let skip = self.delay_to_skip.min(produced_frames);
        self.delay_to_skip -= skip;
        let avail = produced_frames - skip;
        let remaining = expected_total_out.saturating_sub(self.total_out_frames) as usize;
        let emit = avail.min(remaining);
        if emit > 0 {
            out_stereo.extend_from_slice(&self.out_scratch[skip * 2..(skip + emit) * 2]);
            self.total_out_frames = self.total_out_frames.saturating_add(emit as u64);
        }
    }
}

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_wraparound_preserves_exact_stereo_samples() {
        let ring = StereoRingBuffer::with_min_frames(64);
        assert_eq!(ring.capacity_frames(), 64);

        let mut next_val = 1_u32;
        for _ in 0..20 {
            let mut input = Vec::with_capacity(45 * 2);
            for _ in 0..45 {
                let l = next_val as f32 * 0.001;
                let r = -(next_val as f32) * 0.001;
                next_val += 1;
                input.push(l);
                input.push(r);
            }
            let pushed = ring.push_stereo(&input);
            assert_eq!(pushed, 45);
            assert_eq!(ring.len_frames(), 45);

            let mut out = vec![0.0_f32; 45 * 2];
            let popped = ring.pop_stereo(&mut out);
            assert_eq!(popped, 45);
            assert_eq!(out, input);
            assert_eq!(ring.len_frames(), 0);
        }
    }

    #[test]
    fn equal_power_crossfade_preserves_constant_power_and_avoids_clicks() {
        let len = ramp_frames_for_rate(48_000);
        assert_eq!(len, 240);
        for i in 0..len {
            let (a, b) = equal_power_crossfade_gains(i, len);
            let power = a * a + b * b;
            assert!((power - 1.0).abs() < 1e-5, "power={power} at {i}");
        }
        assert_eq!(equal_power_crossfade_gains(len - 1, len), (0.0, 1.0));
        assert_eq!(raised_cosine_fade_in(len - 1, len), 1.0);
        assert_eq!(raised_cosine_fade_out(len - 1, len), 0.0);
    }

    #[test]
    fn transport_crossfade_switches_slots_without_waveform_discontinuity() {
        let sr = 48_000_u32;
        let transport = AudioTransport::new(sr, 1.0);
        let mut consumer = AudioRenderConsumer::new(sr, 1.0);

        // Slot 0 carries a continuous 440 Hz sine wave; Slot 1 carries the same
        // continuous sine wave phase-aligned (simulating a body-synced A/B switch).
        let sine = |start: usize, count: usize| -> Vec<f32> {
            let mut v = Vec::with_capacity(count * 2);
            for i in start..start + count {
                let s = (2.0 * PI * 440.0 * (i as f32) / (sr as f32)).sin() * 0.5;
                v.push(s);
                v.push(s);
            }
            v
        };

        transport.slots[0].prepare_exclusive(1, 0, 48_000, sr);
        assert_eq!(transport.slots[0].ring.push_stereo(&sine(0, 2_000)), 2_000);

        // Render 512 frames from slot 0 (completes initial 5 ms fade-in).
        let mut first = vec![0.0_f32; 512 * 2];
        consumer.render(&transport, &mut first);

        // Publish slot 1 starting at frame 512 with crossfade enabled.
        transport.slots[1].prepare_exclusive(1, 512, 48_000, sr);
        assert_eq!(
            transport.slots[1].ring.push_stereo(&sine(512, 2_000)),
            2_000
        );
        transport.switch_crossfade.store(true, Ordering::Release);
        transport.desired_slot.store(1, Ordering::Release);

        let mut switched = vec![0.0_f32; 512 * 2];
        consumer.render(&transport, &mut switched);
        assert_eq!(transport.consumer_slot.load(Ordering::Acquire), 1);

        // Verify adjacent sample step across the boundary has zero click spike.
        let mut prev = first[first.len() - 2];
        for chunk in switched.as_chunks::<2>().0 {
            let delta = (chunk[0] - prev).abs();
            assert!(
                delta < 0.06,
                "audible click detected across crossfade boundary: delta={delta}"
            );
            prev = chunk[0];
        }
    }

    #[test]
    fn stereo_downmix_sanitizes_non_finite_and_prevents_clipping_on_surround() {
        let mono = [0.5_f32, f32::NAN, f32::INFINITY, -2.5];
        let mut out = [0.0_f32; 8];
        assert_eq!(mix_to_stereo(&mono, 1, &mut out), 4);
        assert_eq!(out, [0.5, 0.5, 0.0, 0.0, 0.0, 0.0, -1.0, -1.0]);

        // 5.1 full-scale input must stay within [-1.0, 1.0].
        let surround = [1.0_f32; 12]; // 2 frames * 6 ch
        let mut st = [0.0_f32; 4];
        assert_eq!(mix_to_stereo(&surround, 6, &mut st), 2);
        for s in st {
            assert!((-1.0..=1.0).contains(&s), "clipped sample: {s}");
            assert!(s > 0.9);
        }
    }

    #[test]
    fn streaming_resampler_handles_passthrough_standard_and_coprime_rates() {
        for (src_sr, out_sr) in [
            (48_000, 48_000),
            (44_100, 48_000),
            (96_000, 48_000),
            (192_000, 48_000),
            (44_101, 48_000),
        ] {
            let mut rs = StreamingResampler::new(src_sr, out_sr).expect("init resampler");
            let total_in_frames = (src_sr / 4) as usize; // 250 ms
            let mut input = Vec::with_capacity(total_in_frames * 2);
            for i in 0..total_in_frames {
                let s = (2.0 * PI * 440.0 * (i as f32) / (src_sr as f32)).sin() * 0.5;
                input.push(s);
                input.push(-s);
            }

            let mut output = Vec::new();
            for chunk in input.chunks(512 * 2) {
                rs.process(chunk, &mut output).expect("process");
            }
            rs.flush(&mut output).expect("flush");

            let out_frames = output.len() / 2;
            let expected = (u64::from(total_in_frames as u32) * u64::from(out_sr)
                / u64::from(src_sr)) as usize;
            assert!(
                out_frames.abs_diff(expected) <= 4,
                "{src_sr}->{out_sr}: out_frames={out_frames} expected≈{expected}"
            );
            // Energy must survive resampling without NaN or collapse.
            assert!(output.iter().all(|s| s.is_finite()));
            let peak = output.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
            assert!(
                peak > 0.35 && peak < 0.65,
                "{src_sr}->{out_sr}: peak={peak}"
            );
        }
    }
}
