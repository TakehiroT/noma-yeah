//! Regression test for Perf review item 12:
//! `Worker`'s `run_jobs` must consume jobs one by one (`into_iter().peekable()`)
//! so completed jobs — including multi-MB cover artwork bytes cloned into each
//! job's `metadata_patch` — are freed as soon as each item finishes rather than
//! staying allocated until the entire batch completes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use wav_silence_normalizer_lib::metadata::{ImageInput, PicturePatch, TagPatch};
use wav_silence_normalizer_lib::pipeline::convert::{
    ConvertJob, OutputFormat, OutputMetadataOptions,
};
use wav_silence_normalizer_lib::session::worker::Worker;
use wav_silence_normalizer_lib::session::{Effect, EntryId, RunJob, RunRequest, WorkerEvent};

struct CountingAlloc;

static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);

#[allow(unsafe_code)]
// SAFETY: Thin pass-through to `std::alloc::System` that only updates an atomic
// byte counter around each allocation/deallocation/reallocation in this isolated
// integration-test binary.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Delegated directly to `System::alloc` with the caller's layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: `ptr` and `layout` come directly from the matching allocation.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Delegated directly to `System::alloc_zeroed` with the caller's layout.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Delegated directly to `System::realloc` with caller-validated args.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            let delta = new_size as isize - layout.size() as isize;
            LIVE_BYTES.fetch_add(delta, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

const FIXTURE: &[u8] = include_bytes!("fixtures/metadata.wav");

/// Builds a valid PNG whose total size exceeds `target_bytes` by inserting a
/// standard CRC-verified `tEXt` chunk before `IEND`. Image decoding stays
/// instant (8x8 pixels) while reproducing multi-MB pasted cover artwork.
fn build_large_valid_png(target_bytes: usize) -> Vec<u8> {
    let mut base = Vec::new();
    let rgba = vec![0x40_u8; 8 * 8 * 4];
    let encoder = image::codecs::png::PngEncoder::new(&mut base);
    image::ImageEncoder::write_image(encoder, &rgba, 8, 8, image::ExtendedColorType::Rgba8)
        .expect("encode 8x8 base PNG");

    // Split off the trailing 12-byte IEND chunk (`00 00 00 00 "IEND" crc32`).
    assert!(base.len() >= 12);
    let iend_pos = base.len() - 12;
    assert_eq!(&base[iend_pos + 4..iend_pos + 8], b"IEND");
    let iend = base.split_off(iend_pos);

    // Construct a valid `tEXt` chunk: keyword "Pad\0" + deterministic bytes.
    let pad_len = target_bytes.saturating_sub(base.len() + iend.len() + 16);
    let mut data = Vec::with_capacity(4 + pad_len);
    data.extend_from_slice(b"Pad\0");
    data.resize(4 + pad_len, b'A');

    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(b"tEXt");
    crc_input.extend_from_slice(&data);
    let crc = crc32_ieee(&crc_input);

    let mut out = base;
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&crc_input);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&iend);
    assert!(out.len() >= target_bytes);
    out
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn write_fixture(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, FIXTURE).expect("write fixture wav");
    path
}

#[test]
fn worker_releases_completed_job_artwork_before_batch_finishes() {
    const ARTWORK_JOBS: usize = 24;
    const ARTWORK_BYTES: usize = 1024 * 1024; // 1 MiB per job -> 24 MiB total queued

    let dir = tempfile::tempdir().expect("tempdir");
    let png = build_large_valid_png(ARTWORK_BYTES);
    let total_queued_art_bytes = ARTWORK_JOBS * png.len();

    let mut jobs = Vec::with_capacity(ARTWORK_JOBS + 1);
    for i in 0..ARTWORK_JOBS {
        let input = write_fixture(dir.path(), &format!("art_{i:02}.wav"));
        let output = dir.path().join(format!("art_{i:02}.nomayeah.wav"));
        let patch = TagPatch {
            pictures: PicturePatch::ReplaceFront {
                image: ImageInput::Bytes {
                    bytes: png.clone(),
                    mime_type: Some("image/png".to_owned()),
                },
                optimize: None,
            },
            ..TagPatch::default()
        };
        jobs.push(RunJob {
            id: EntryId(i as u64 + 1),
            job: ConvertJob {
                input,
                output,
                normalize: None,
                format: OutputFormat::Wav,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: Some(patch),
                metadata_options: OutputMetadataOptions::default(),
            },
        });
    }

    // Final job without artwork: when its `ItemStarted` fires, all 24 prior jobs
    // (24 MiB of cloned PNGs) have completed and must already be dropped.
    let tail_input = write_fixture(dir.path(), "tail_no_art.wav");
    let tail_output = dir.path().join("tail_no_art.nomayeah.wav");
    jobs.push(RunJob {
        id: EntryId(ARTWORK_JOBS as u64 + 1),
        job: ConvertJob {
            input: tail_input,
            output: tail_output.clone(),
            normalize: None,
            format: OutputFormat::Wav,
            copy_metadata: false,
            keep_c2pa: false,
            metadata_patch: None,
            metadata_options: OutputMetadataOptions::default(),
        },
    });
    // Drop the local template PNG so only the queued jobs own artwork buffers.
    drop(png);

    let (wake, wakeups) = mpsc::channel();
    let event_count = AtomicUsize::new(0);
    // Events 1..=48 are ItemStarted/ItemFinished for jobs 1..=24.
    // Event 49 is ItemStarted for job 25 (tail_no_art.wav).
    let target_event = ARTWORK_JOBS * 2 + 1;
    let live_at_tail_start = std::sync::Arc::new(AtomicIsize::new(0));
    let live_at_tail_start_hook = std::sync::Arc::clone(&live_at_tail_start);

    let worker = Worker::spawn(move || {
        let seq = event_count.fetch_add(1, Ordering::SeqCst) + 1;
        if seq == target_event {
            live_at_tail_start_hook.store(LIVE_BYTES.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        let _ = wake.send(());
    });

    // Baseline live bytes right before submitting the 24 MiB job vector.
    let live_before_jobs = LIVE_BYTES.load(Ordering::SeqCst) - total_queued_art_bytes as isize;
    worker.execute(Effect::Run(RunRequest { jobs }));

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut succeeded = 0usize;
    let mut ended = false;
    while !ended {
        let left = deadline.saturating_duration_since(Instant::now());
        wakeups.recv_timeout(left).expect("worker stalled");
        while let Some(ev) = worker.try_recv() {
            match ev {
                WorkerEvent::ItemFinished(id, res) => {
                    assert!(res.is_ok(), "job {id:?} failed: {res:?}");
                    succeeded += 1;
                }
                WorkerEvent::RunEnded => ended = true,
                _ => {}
            }
        }
    }
    assert_eq!(succeeded, ARTWORK_JOBS + 1);
    assert!(tail_output.is_file());

    let retained_at_tail = live_at_tail_start.load(Ordering::SeqCst) - live_before_jobs;
    eprintln!(
        "perf-12 live delta at final ItemStarted: {} bytes ({:.2} MiB) vs queued artwork {} bytes ({:.2} MiB)",
        retained_at_tail,
        retained_at_tail as f64 / (1024.0 * 1024.0),
        total_queued_art_bytes,
        total_queued_art_bytes as f64 / (1024.0 * 1024.0),
    );
    assert!(
        retained_at_tail < (4 * 1024 * 1024) as isize,
        "completed jobs retained {retained_at_tail} bytes (>= 4 MiB) of cover artwork at final ItemStarted (queued {total_queued_art_bytes} bytes)"
    );
}
