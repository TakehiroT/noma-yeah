//! End to end: the session reducer driving the real worker on the real fixture.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use wav_silence_normalizer_lib::pipeline::OutputFormatKind;
use wav_silence_normalizer_lib::selection;
use wav_silence_normalizer_lib::session::worker::Worker;
use wav_silence_normalizer_lib::session::{
    Command, FormatSet, Input, Phase, Session, Settings, Status,
};

const FIXTURE: &[u8] = include_bytes!("../fixtures/metadata.wav");
const TIMEOUT: Duration = Duration::from_secs(60);

struct Harness {
    session: Session,
    worker: Worker,
    wakeups: Receiver<()>,
}

/// With `pause_on_call = Some(n)` the worker thread blocks inside its n-th
/// `notify` until the returned sender fires, which makes "Stop while the first
/// item is in flight" deterministic.
fn harness(pause_on_call: Option<usize>) -> (Harness, Sender<()>) {
    let (wake, wakeups) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let calls = AtomicUsize::new(0);
    let worker = Worker::spawn(move || {
        let _ = wake.send(());
        if Some(calls.fetch_add(1, Ordering::SeqCst) + 1) == pause_on_call {
            let _ = released.recv();
        }
    });
    let harness = Harness {
        session: Session::default(),
        worker,
        wakeups,
    };
    (harness, release)
}

impl Harness {
    fn apply(&mut self, input: impl Into<Input>) {
        for effect in self.session.apply(input) {
            self.worker.execute(effect);
        }
    }

    fn add(&mut self, paths: &[PathBuf]) {
        let selection = selection::resolve(paths);
        assert!(selection.issues.is_empty(), "{:?}", selection.issues);
        self.apply(Command::Add(selection.items, selection.issues));
    }

    /// Feeds worker events to the session until `done` holds.
    fn pump_until(&mut self, done: impl Fn(&Session) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(&self.session) {
            let left = deadline.saturating_duration_since(Instant::now());
            self.wakeups.recv_timeout(left).expect("the worker stalled");
            while let Some(event) = self.worker.try_recv() {
                self.apply(event);
            }
        }
    }

    fn preview(&mut self, settings: &Settings) {
        self.apply(Command::ProcessAll(settings.clone()));
        self.pump_until(|session| matches!(session.phase, Phase::Ready(_)));
    }

    fn run_to_the_end(&mut self, settings: &Settings) {
        self.apply(Command::ProcessAll(settings.clone()));
        self.pump_until(|session| matches!(session.phase, Phase::Idle));
    }
}

fn fixture_copy(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, FIXTURE).unwrap();
    path
}

fn status_names(session: &Session) -> Vec<&'static str> {
    session
        .files
        .iter()
        .map(|file| match file.status {
            Status::Queued => "queued",
            Status::Processing => "processing",
            Status::Done(_) => "done",
            Status::Failed(_) => "failed",
        })
        .collect()
}

#[test]
fn one_file_becomes_wav_mp3_and_ogg_and_the_summary_counts_all_three() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_copy(dir.path(), "metadata.wav");
    let (mut harness, _release) = harness(None);
    let settings = Settings {
        formats: FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg),
        ..Settings::default()
    };

    harness.add(std::slice::from_ref(&input));
    harness.preview(&settings);
    assert_eq!(harness.session.files.len(), 3);
    harness.run_to_the_end(&settings);

    let session = &harness.session;
    assert_eq!(status_names(session), ["done", "done", "done"]);
    let wav = dir.path().join("metadata.nomayeah.wav");
    let mp3 = dir.path().join("metadata.nomayeah.mp3");
    let ogg = dir.path().join("metadata.nomayeah.ogg");
    let reports: Vec<_> = session
        .files
        .iter()
        .map(|file| match &file.status {
            Status::Done(report) => report,
            other => panic!("expected Done, got {other:?}"),
        })
        .collect();
    for (report, output) in reports.iter().zip([&wav, &mp3, &ogg]) {
        let bytes = std::fs::read(output).expect("the output exists");
        assert_eq!(report.output_path, output.display().to_string());
        assert_eq!(report.output_size_bytes, bytes.len() as u64);
        assert_eq!(report.resulting_duration_ms, 1900);
    }
    let formats: Vec<_> = reports.iter().map(|r| r.output_format.as_str()).collect();
    assert_eq!(formats, ["wav", "mp3", "ogg"]);
    assert_eq!(reports[0].preserved_chunks, ["fmt", "bext", "iXML", "data"]);
    let wav_bytes = std::fs::read(&wav).unwrap();
    assert!(wav_bytes.starts_with(b"RIFF") && &wav_bytes[8..12] == b"WAVE");
    let mp3_bytes = std::fs::read(&mp3).unwrap();
    assert!(mp3_bytes
        .windows(2)
        .any(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0));
    assert!(std::fs::read(&ogg).unwrap().starts_with(b"OggS"));
    assert_eq!(
        std::fs::read(&input).unwrap(),
        FIXTURE,
        "the source is never modified"
    );

    let summary = session.last_summary.as_ref().expect("a summary");
    assert_eq!(
        (summary.succeeded, summary.failed, summary.total),
        (3, 0, 3)
    );
    assert_eq!(summary.output_path.as_deref(), Some(wav.as_path()));
}

#[test]
fn one_file_becomes_wav_mp3_ogg_and_lossless_flac() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_copy(dir.path(), "metadata.wav");
    let (mut harness, _release) = harness(None);
    let settings = Settings {
        formats: FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac),
        ..Settings::default()
    };

    harness.add(std::slice::from_ref(&input));
    harness.preview(&settings);
    assert_eq!(harness.session.files.len(), 4);
    harness.run_to_the_end(&settings);

    let session = &harness.session;
    assert_eq!(status_names(session), ["done", "done", "done", "done"]);
    let reports: Vec<_> = session
        .files
        .iter()
        .map(|file| match &file.status {
            Status::Done(report) => report,
            other => panic!("expected Done, got {other:?}"),
        })
        .collect();
    let formats: Vec<_> = reports.iter().map(|r| r.output_format.as_str()).collect();
    assert_eq!(formats, ["wav", "mp3", "ogg", "flac"]);

    let flac_path = dir.path().join("metadata.nomayeah.flac");
    let flac_bytes = std::fs::read(&flac_path).expect("FLAC output exists");
    assert!(flac_bytes.starts_with(b"fLaC"));
    assert_eq!(reports[3].output_size_bytes, flac_bytes.len() as u64);
    assert_eq!(reports[3].resulting_duration_ms, 1900);

    let mut reader = claxon::FlacReader::open(&flac_path).unwrap();
    assert_eq!(reader.streaminfo().sample_rate, reports[3].sample_rate);
    assert_eq!(reader.streaminfo().channels, u32::from(reports[3].channels));
    assert_eq!(
        reader.streaminfo().bits_per_sample,
        u32::from(reports[3].bits_per_sample)
    );
    assert!(reader.samples().all(|s| s.is_ok()));

    let summary = session.last_summary.as_ref().expect("a summary");
    assert_eq!(
        (summary.succeeded, summary.failed, summary.total),
        (4, 0, 4)
    );
}

#[test]
fn stop_lets_the_current_file_finish_and_a_later_run_picks_up_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let inputs: Vec<_> = ["one.wav", "two.wav", "three.wav"]
        .map(|name| fixture_copy(dir.path(), name))
        .into();
    // Call 1 is `MetadataRead`, call 2 is `Planned`, call 3 is `ItemStarted` of the first file.
    let (mut harness, release) = harness(Some(3));
    let settings = Settings::default();
    harness.add(&inputs);
    harness.preview(&settings);

    harness.apply(Command::ProcessAll(settings.clone()));
    harness.pump_until(|session| matches!(session.files[0].status, Status::Processing));
    harness.apply(Command::Stop);
    release.send(()).unwrap();
    harness.pump_until(|session| matches!(session.phase, Phase::Idle));

    assert_eq!(status_names(&harness.session), ["done", "queued", "queued"]);
    assert!(dir.path().join("one.nomayeah.wav").is_file());
    assert!(!dir.path().join("two.nomayeah.wav").exists());
    assert!(!dir.path().join("three.nomayeah.wav").exists());
    let summary = harness.session.last_summary.as_ref().expect("a summary");
    assert_eq!(
        (summary.succeeded, summary.failed, summary.total),
        (1, 0, 1)
    );

    // The two files the stop left behind run normally afterwards.
    harness.preview(&settings);
    harness.run_to_the_end(&settings);
    assert_eq!(status_names(&harness.session), ["done", "done", "done"]);
    assert!(dir.path().join("three.nomayeah.wav").is_file());
    let summary = harness.session.last_summary.as_ref().expect("a summary");
    assert_eq!(
        (summary.succeeded, summary.failed, summary.total),
        (3, 0, 3)
    );
}

#[test]
fn worker_reloads_input_when_replaced_with_same_size_and_mtime_between_jobs() {
    use wav_silence_normalizer_lib::pipeline::convert::{
        ConvertJob, OutputFormat, OutputMetadataOptions,
    };
    use wav_silence_normalizer_lib::session::{Effect, EntryId, RunJob, RunRequest, WorkerEvent};

    fn make_mono_pcm16_wav(sample: i16, frames: usize) -> Vec<u8> {
        let mut fmt_payload = Vec::with_capacity(16);
        fmt_payload.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        fmt_payload.extend_from_slice(&1_u16.to_le_bytes()); // mono
        fmt_payload.extend_from_slice(&48_000_u32.to_le_bytes());
        fmt_payload.extend_from_slice(&(48_000_u32 * 2).to_le_bytes());
        fmt_payload.extend_from_slice(&2_u16.to_le_bytes());
        fmt_payload.extend_from_slice(&16_u16.to_le_bytes());

        let mut pcm = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }

        let riff_size = 4_u32 + (8 + fmt_payload.len() as u32) + (8 + pcm.len() as u32);
        let mut out = Vec::with_capacity(8 + riff_size as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt_payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt_payload);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        out.extend_from_slice(&pcm);
        out
    }

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.wav");
    let replacement = dir.path().join("replacement.wav");
    let wav_out = dir.path().join("input.nomayeah.wav");
    let flac_out = dir.path().join("input.nomayeah.flac");

    // Regression fixture: 16-bit mono PCM, 16,000 samples (1234 -> 4321),
    // identical file length and modification timestamp, replaced via rename right after
    // the first job finishes.
    let frames = 16_000_usize;
    let first_bytes = make_mono_pcm16_wav(1234, frames);
    let second_bytes = make_mono_pcm16_wav(4321, frames);
    assert_eq!(first_bytes.len(), second_bytes.len());

    std::fs::write(&input, &first_bytes).unwrap();
    let orig_mtime = std::fs::metadata(&input).unwrap().modified().unwrap();
    std::fs::write(&replacement, &second_bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();

    let (wake, wakeups) = mpsc::channel();
    let calls = AtomicUsize::new(0);
    let input_for_hook = input.clone();
    let replacement_for_hook = replacement.clone();
    let worker = Worker::spawn(move || {
        // Event 1: ItemStarted(WAV), Event 2: ItemFinished(WAV).
        // `notify` runs synchronously on the worker thread before the loop starts
        // Job 2 (FLAC), so moving the replacement here is 100% deterministic.
        if calls.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
            std::fs::rename(&replacement_for_hook, &input_for_hook).unwrap();
            let meta = std::fs::metadata(&input_for_hook).unwrap();
            assert_eq!(meta.len(), first_bytes.len() as u64);
            assert_eq!(meta.modified().unwrap(), orig_mtime);
        }
        let _ = wake.send(());
    });

    worker.execute(Effect::Run(RunRequest {
        jobs: vec![
            RunJob {
                id: EntryId(1),
                job: ConvertJob {
                    input: input.clone(),
                    output: wav_out.clone(),
                    normalize: None,
                    format: OutputFormat::Wav,
                    copy_metadata: false,
                    keep_c2pa: false,
                    metadata_patch: None,
                    metadata_options: OutputMetadataOptions::default(),
                },
            },
            RunJob {
                id: EntryId(2),
                job: ConvertJob {
                    input: input.clone(),
                    output: flac_out.clone(),
                    normalize: None,
                    format: OutputFormat::Flac,
                    copy_metadata: false,
                    keep_c2pa: false,
                    metadata_patch: None,
                    metadata_options: OutputMetadataOptions::default(),
                },
            },
        ],
    }));

    let deadline = Instant::now() + TIMEOUT;
    let mut finished = Vec::new();
    let mut ended = false;
    while !ended {
        let left = deadline.saturating_duration_since(Instant::now());
        wakeups.recv_timeout(left).expect("worker stalled");
        while let Some(ev) = worker.try_recv() {
            match ev {
                WorkerEvent::ItemFinished(id, res) => {
                    assert!(res.is_ok(), "job {id:?} failed: {res:?}");
                    finished.push(id);
                }
                WorkerEvent::RunEnded => ended = true,
                _ => {}
            }
        }
    }
    assert_eq!(finished, vec![EntryId(1), EntryId(2)]);

    // Verify Job 1 (WAV) received the original 1234 samples.
    let wav_riff = wav_silence_normalizer_lib::audio::riff::RiffFile::read(&wav_out).unwrap();
    let wav_data = &wav_riff.chunks[wav_riff.data_chunk_index().unwrap()].payload;
    assert_eq!(i16::from_le_bytes([wav_data[0], wav_data[1]]), 1234);

    // Verify Job 2 (FLAC) reloaded the replaced 4321 samples rather than stale cache.
    let mut flac_reader = claxon::FlacReader::open(&flac_out).unwrap();
    let decoded: Vec<i32> = flac_reader.samples().map(Result::unwrap).collect();
    assert_eq!(decoded.len(), frames);
    assert_eq!(decoded[0], 4321);
    assert!(
        decoded.iter().all(|&s| s == 4321),
        "all decoded FLAC samples must reflect the replaced input"
    );
}

#[test]
fn worker_single_wav_job_without_normalize_or_patch_preserves_bytes() {
    use wav_silence_normalizer_lib::pipeline::convert::{
        ConvertJob, OutputFormat, OutputMetadataOptions,
    };
    use wav_silence_normalizer_lib::session::{Effect, EntryId, RunJob, RunRequest, WorkerEvent};

    let dir = tempfile::tempdir().unwrap();
    let input = fixture_copy(dir.path(), "single.wav");
    let output = dir.path().join("single.nomayeah.wav");

    let (wake, wakeups) = mpsc::channel();
    let worker = Worker::spawn(move || {
        let _ = wake.send(());
    });

    worker.execute(Effect::Run(RunRequest {
        jobs: vec![RunJob {
            id: EntryId(1),
            job: ConvertJob {
                input: input.clone(),
                output: output.clone(),
                normalize: None,
                format: OutputFormat::Wav,
                copy_metadata: true,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: OutputMetadataOptions::default(),
            },
        }],
    }));

    let deadline = Instant::now() + TIMEOUT;
    let mut finished = Vec::new();
    let mut ended = false;
    while !ended {
        let left = deadline.saturating_duration_since(Instant::now());
        wakeups.recv_timeout(left).expect("worker stalled");
        while let Some(ev) = worker.try_recv() {
            match ev {
                WorkerEvent::ItemFinished(id, res) => {
                    assert!(res.is_ok(), "job {id:?} failed: {res:?}");
                    finished.push(id);
                }
                WorkerEvent::RunEnded => ended = true,
                _ => {}
            }
        }
    }
    assert_eq!(finished, vec![EntryId(1)]);
    assert_eq!(std::fs::read(&output).unwrap(), FIXTURE);
}
