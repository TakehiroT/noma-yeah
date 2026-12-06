//! Background thread that executes the session's [`Effect`]s.
//!
//! All threading of the queue lives here: one `std::thread` fed by an `mpsc`
//! channel, reporting back with [`WorkerEvent`]s, and an `AtomicBool` stop flag
//! checked between planning formats and between items, never inside a
//! conversion ("stop after the current item").

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
#[cfg(test)]
use std::time::{Duration, Instant};

use super::metadata::{
    ArtworkAttachMode, ArtworkOptimizeEstimate, MetadataEffect, MetadataWorkerEvent,
};
use super::{
    Effect, InputMetadata, PlanBatch, PlanRequest, PlannedBatch, RunJob, RunRequest, WorkerEvent,
};
use crate::error::ProcessingError;
use crate::metadata::{
    apply_batch_edit, extract_artwork, optimize_artwork, plan_draft_edit, prepare_picture_slot,
    read_metadata, AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot,
    FileRevision, ImageInput, OnErrorPolicy, PictureKind, TrackMetadata, UndoJournal,
};
use crate::pipeline::convert::SourceCache;
use crate::pipeline::plan::{probe_directory_writable, validate_artwork_path, windows_path_key};
use crate::pipeline::{
    plan_conversion_metadata_from_snapshots, plan_outputs_in_dir, plan_outputs_with_stems_in_dir,
    PlannedConversionMetadata,
};
use crate::selection::{resolve_for_mode, InputIssue, SelectionMode};

/// Tracks queued and running worker jobs until both event delivery and the
/// repaint `notify` callback have returned.
struct InFlight {
    count: Mutex<usize>,
    idle: Condvar,
}

impl InFlight {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(0),
            idle: Condvar::new(),
        })
    }

    fn begin(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
    }

    fn finish(&self) {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.idle.notify_all();
        }
    }

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) == 0
    }

    #[cfg(test)]
    fn wait_idle(&self, timeout: Duration) -> bool {
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while *count > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = self
                .idle
                .wait_timeout(count, remaining)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if result.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }
}

struct InFlightGuard<'a>(&'a InFlight);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.finish();
    }
}

enum Job {
    ReadMetadata(Vec<(super::EntryId, PathBuf)>),
    Plan(PlanRequest),
    Run(RunRequest),
}

pub struct Worker {
    jobs: Option<Sender<Job>>,
    events: Receiver<WorkerEvent>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<InFlight>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// `notify` runs on the worker thread after each event is queued, e.g. to
    /// request a repaint; drain the events with [`Worker::try_recv`].
    pub fn spawn(notify: impl Fn() + Send + 'static) -> Self {
        let (job_sender, jobs) = mpsc::channel();
        let (events_sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = InFlight::new();
        let thread = thread::Builder::new()
            .name("session-worker".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                let in_flight = Arc::clone(&in_flight);
                move || {
                    serve(&jobs, &stop, &in_flight, &|event| {
                        let delivered = events_sender.send(event).is_ok();
                        if delivered {
                            notify();
                        }
                        delivered
                    })
                }
            })
            .expect("the OS can start a thread");
        Self {
            jobs: Some(job_sender),
            events,
            stop,
            in_flight,
            thread: Some(thread),
        }
    }

    pub fn execute(&self, effect: Effect) {
        let job = match effect {
            Effect::SignalStop => {
                self.stop.store(true, Ordering::Relaxed);
                return;
            }
            Effect::ReadMetadata(targets) => {
                self.in_flight.begin();
                self.jobs
                    .as_ref()
                    .expect("the sender lives until drop")
                    .send(Job::ReadMetadata(targets))
                    .expect("the worker thread outlives its handle");
                return;
            }
            Effect::Plan(request) => Job::Plan(request),
            Effect::Run(request) => Job::Run(request),
        };
        // Cleared here, on the caller's thread, so a stop signalled right after
        // this call cannot be lost to a reset on the worker thread.
        self.stop.store(false, Ordering::Relaxed);
        self.in_flight.begin();
        self.jobs
            .as_ref()
            .expect("the sender lives until drop")
            .send(job)
            .expect("the worker thread outlives its handle");
    }

    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.events.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn wait_idle(&self, timeout: Duration) -> bool {
        self.in_flight.wait_idle(timeout)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The current item finishes, then the loop sees the flag and the closed channel.
        self.stop.store(true, Ordering::Relaxed);
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            // A join error only means the thread panicked; nothing to recover in drop.
            let _ = thread.join();
        }
    }
}

/// `emit` returns `false` once nobody is listening any more.
fn serve(
    jobs: &Receiver<Job>,
    stop: &AtomicBool,
    in_flight: &InFlight,
    emit: &dyn Fn(WorkerEvent) -> bool,
) {
    for job in jobs {
        let _done = InFlightGuard(in_flight);
        let listening = match job {
            Job::ReadMetadata(targets) => {
                emit(WorkerEvent::MetadataRead(read_wav_metadata_batch(targets)))
            }
            Job::Plan(request) => emit(WorkerEvent::Planned(plan_batches(&request, stop))),
            Job::Run(request) => run_jobs(request, stop, emit),
        };
        if !listening {
            return;
        }
    }
}

fn read_wav_metadata_batch(
    targets: Vec<(super::EntryId, PathBuf)>,
) -> Vec<(
    super::EntryId,
    Result<Box<crate::metadata::FileMetadataSnapshot>, String>,
)> {
    targets
        .into_iter()
        .map(|(id, path)| {
            let res = crate::metadata::codec::wav::read_path(&path)
                .map(Box::new)
                .map_err(|err| ProcessingError::from(&err).detail);
            (id, res)
        })
        .collect()
}

/// A WAV snapshot with no tags, for files whose tags are unknown or not inherited.
pub fn blank_wav_snapshot(path: &Path) -> FileMetadataSnapshot {
    FileMetadataSnapshot {
        path: path.to_path_buf(),
        format: AudioFormat::Wav,
        revision: FileRevision::from_bytes(&[], 0),
        audio_info: AudioStreamInfo::default(),
        metadata: TrackMetadata::default(),
        diagnostics: ContainerDiagnostics::default(),
    }
}

fn plan_batch_metadata(
    batch: &PlanBatch,
    request: &PlanRequest,
    disk_cache: &mut HashMap<String, Option<FileMetadataSnapshot>>,
) -> Result<Vec<PlannedConversionMetadata>, ProcessingError> {
    if batch.inputs.is_empty() {
        return Ok(Vec::new());
    }
    let mut snapshots = Vec::with_capacity(batch.inputs.len());
    let mut read_failed_flags = Vec::with_capacity(batch.inputs.len());
    for (idx, path) in batch.inputs.iter().enumerate() {
        let (snap, failed) = match batch.snapshots.get(idx) {
            Some(InputMetadata::Loaded(s)) => ((**s).clone(), false),
            Some(InputMetadata::Failed(_)) => (blank_wav_snapshot(path), true),
            Some(InputMetadata::Pending) | None => {
                let key = windows_path_key(path);
                let cached = disk_cache
                    .entry(key)
                    .or_insert_with(|| crate::metadata::codec::wav::read_path(path).ok());
                match cached {
                    Some(s) => (s.clone(), false),
                    None => (blank_wav_snapshot(path), true),
                }
            }
        };
        snapshots.push(snap);
        read_failed_flags.push(failed);
    }
    let patches: Vec<Option<crate::metadata::TagPatch>> = (0..batch.inputs.len())
        .map(|idx| batch.metadata_patches.get(idx).cloned().unwrap_or(None))
        .collect();

    let mut planned = plan_conversion_metadata_from_snapshots(
        &snapshots,
        batch.format,
        request.copy_metadata,
        request.keep_c2pa,
        &[],
        None,
        &patches,
        &request.metadata_options,
    )
    .map_err(|error| ProcessingError::from(&error))?;

    for (item, read_failed) in planned.iter_mut().zip(read_failed_flags) {
        if read_failed {
            let notice = "入力タグを読めませんでした（変換はそのまま行えます）".to_owned();
            if !item.warnings.contains(&notice) {
                item.warnings.push(notice.clone());
            }
            if !item.diff.warnings.contains(&notice) {
                item.diff.warnings.push(notice);
            }
        }
    }
    Ok(planned)
}

fn plan_batches(
    request: &PlanRequest,
    stop: &AtomicBool,
) -> Result<Vec<PlannedBatch>, ProcessingError> {
    let mut planned = Vec::with_capacity(request.batches.len());
    let mut disk_cache: HashMap<String, Option<FileMetadataSnapshot>> = HashMap::new();
    let mut probed_dirs: HashSet<String> = HashSet::new();
    let output_dir = request.output_dir.as_deref();
    for batch in &request.batches {
        let outputs = match &batch.output_stems {
            Some(stems) => plan_outputs_with_stems_in_dir(
                &batch.inputs,
                batch.format,
                request.append_suffix,
                stems,
                output_dir,
            ),
            None => plan_outputs_in_dir(
                &batch.inputs,
                batch.format,
                request.append_suffix,
                output_dir,
            ),
        }
        .map_err(|error| ProcessingError::from(&error))?;
        if output_dir.is_none() {
            for item in &outputs {
                if let Some(parent) = item.output.parent() {
                    let key = windows_path_key(parent);
                    if probed_dirs.insert(key) {
                        probe_directory_writable(parent)
                            .map_err(|error| ProcessingError::from(&error))?;
                    }
                }
            }
        }
        let metadata = plan_batch_metadata(batch, request, &mut disk_cache)?;
        planned.push(PlannedBatch {
            format: batch.format,
            outputs,
            metadata,
        });
        if stop.load(Ordering::Relaxed) {
            break;
        }
    }
    Ok(planned)
}

fn run_jobs(request: RunRequest, stop: &AtomicBool, emit: &dyn Fn(WorkerEvent) -> bool) -> bool {
    let mut source_cache = SourceCache::default();
    let mut jobs = request.jobs.into_iter().peekable();
    while let Some(RunJob { id, job }) = jobs.next() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !emit(WorkerEvent::ItemStarted(id)) {
            return false;
        }
        let retain_for_next = jobs
            .peek()
            .is_some_and(|next| SourceCache::jobs_share_source(&job, &next.job));
        let result = source_cache
            .convert_with_hint(&job, retain_for_next)
            .map_err(|error| ProcessingError::from(&error));
        // Release the completed job (including any cloned artwork bytes in `metadata_patch`)
        // before emitting completion and starting the next queued item.
        drop(job);
        if !emit(WorkerEvent::ItemFinished(id, result)) {
            return false;
        }
    }
    emit(WorkerEvent::RunEnded)
}

/// RAII guard returned by [`MetadataWorker::pause_for_test`] that holds the worker thread
/// paused at the job gate until dropped, allowing deterministic timeout testing without
/// depending on CPU speed (H12).
#[cfg(test)]
pub(crate) struct MetadataWorkerPauseGuard {
    hold: Arc<(Mutex<bool>, Condvar)>,
}

#[cfg(test)]
impl Drop for MetadataWorkerPauseGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.hold;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
        cvar.notify_all();
    }
}

/// Background worker dedicated to direct metadata scanning, artwork optimization,
/// atomic saving, extraction, and disk Undo journal operations (design doc §3.4).
pub struct MetadataWorker {
    jobs: Option<Sender<MetadataEffect>>,
    events: Receiver<MetadataWorkerEvent>,
    stop: Arc<AtomicBool>,
    in_flight: Arc<InFlight>,
    #[cfg(test)]
    test_hold: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl MetadataWorker {
    pub fn spawn(notify: impl Fn() + Send + 'static) -> Self {
        let (job_sender, jobs) = mpsc::channel();
        let (events_sender, events) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let in_flight = InFlight::new();
        #[cfg(test)]
        let test_hold = Arc::new((Mutex::new(false), Condvar::new()));
        let thread = thread::Builder::new()
            .name("metadata-worker".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                let in_flight = Arc::clone(&in_flight);
                #[cfg(test)]
                let test_hold = Arc::clone(&test_hold);
                move || {
                    serve_metadata(
                        &jobs,
                        &stop,
                        &in_flight,
                        #[cfg(test)]
                        &test_hold,
                        &|event| {
                            let delivered = events_sender.send(event).is_ok();
                            if delivered {
                                notify();
                            }
                            delivered
                        },
                    )
                }
            })
            .expect("the OS can start a metadata worker thread");
        Self {
            jobs: Some(job_sender),
            events,
            stop,
            in_flight,
            #[cfg(test)]
            test_hold,
            thread: Some(thread),
        }
    }

    pub fn execute(&self, effect: MetadataEffect) {
        if matches!(effect, MetadataEffect::SignalStop) {
            self.stop.store(true, Ordering::Relaxed);
            return;
        }
        self.stop.store(false, Ordering::Relaxed);
        self.in_flight.begin();
        self.jobs
            .as_ref()
            .expect("the metadata worker sender lives until drop")
            .send(effect)
            .expect("the metadata worker thread outlives its handle");
    }

    pub fn try_recv(&self) -> Option<MetadataWorkerEvent> {
        self.events.try_recv().ok()
    }

    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        self.in_flight.is_idle()
    }

    #[cfg(test)]
    pub(crate) fn wait_idle(&self, timeout: Duration) -> bool {
        self.in_flight.wait_idle(timeout)
    }

    #[cfg(test)]
    pub(crate) fn pause_for_test(&self) -> MetadataWorkerPauseGuard {
        let (lock, _) = &*self.test_hold;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        MetadataWorkerPauseGuard {
            hold: Arc::clone(&self.test_hold),
        }
    }
}

impl Drop for MetadataWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(test)]
        {
            let (lock, cvar) = &*self.test_hold;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
            cvar.notify_all();
        }
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_metadata(
    jobs: &Receiver<MetadataEffect>,
    stop: &AtomicBool,
    in_flight: &InFlight,
    #[cfg(test)] test_hold: &Arc<(Mutex<bool>, Condvar)>,
    emit: &dyn Fn(MetadataWorkerEvent) -> bool,
) {
    for effect in jobs {
        let _done = InFlightGuard(in_flight);
        #[cfg(test)]
        {
            let (lock, cvar) = &**test_hold;
            let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
            while *held {
                held = cvar.wait(held).unwrap_or_else(|e| e.into_inner());
            }
        }
        let keep_listening = match effect {
            MetadataEffect::SignalStop => true,
            MetadataEffect::Scan { paths, recursive } => {
                run_metadata_scan(&paths, recursive, stop, emit)
            }
            MetadataEffect::Reload { targets } => {
                let reloaded = targets
                    .into_iter()
                    .map(|(id, path)| (id, read_snapshot_with_size(&path)))
                    .collect();
                emit(MetadataWorkerEvent::ReloadFinished { reloaded })
            }
            MetadataEffect::PlanSave { targets, options } => {
                let res = plan_draft_edit(&targets, &options)
                    .map(Box::new)
                    .map_err(|err| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::SavePlanned(res))
            }
            MetadataEffect::ApplySave { plan, summary } => {
                let event = run_metadata_save(&plan, &summary);
                emit(event)
            }
            MetadataEffect::DiskUndo { batch_id } => {
                let event = run_disk_undo(&batch_id);
                emit(event)
            }
            MetadataEffect::ListHistory => {
                let res = UndoJournal::open_default()
                    .and_then(|j| j.list_batches(20))
                    .map_err(|err| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::HistoryLoaded(res))
            }
            MetadataEffect::AttachArtwork {
                targets,
                mode,
                input,
                optimize,
                strip_c2pa,
            } => {
                let (picture_type, description) = match &mode {
                    ArtworkAttachMode::ReplaceFront => (PictureKind::CoverFront, String::new()),
                    ArtworkAttachMode::Add {
                        picture_type,
                        description,
                    } => (*picture_type, description.clone()),
                };
                let result = (|| {
                    if let ImageInput::Path { path } = &input {
                        validate_artwork_path(path)?;
                    }
                    let (slot, removed) = prepare_picture_slot(
                        picture_type,
                        description,
                        &input,
                        optimize.as_ref(),
                        strip_c2pa,
                    )?;
                    Ok((slot, removed.map(str::to_owned)))
                })()
                .map_err(|err: crate::error::AppError| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::ArtworkAttached {
                    targets,
                    mode,
                    result,
                })
            }
            MetadataEffect::OptimizeArtwork { targets, spec } => {
                let mut before_total = 0_usize;
                let mut after_total = 0_usize;
                let result: Result<Vec<_>, ProcessingError> = (|| {
                    let mut out = Vec::with_capacity(targets.len());
                    for (id, pics) in targets {
                        let mut next_pics = Vec::with_capacity(pics.len());
                        for mut pic in pics {
                            if let Some(raw) = pic.raw_bytes.as_deref() {
                                before_total = before_total.saturating_add(raw.len());
                                let opt = optimize_artwork(raw, &spec)?;
                                after_total = after_total.saturating_add(opt.bytes.len());
                                pic.mime_type = opt.mime_type;
                                pic.width = Some(opt.width);
                                pic.height = Some(opt.height);
                                pic.byte_len = opt.bytes.len();
                                pic.sha256 = opt.sha256;
                                pic.has_c2pa =
                                    crate::metadata::inspect_image_c2pa(&opt.bytes).is_some();
                                pic.raw_bytes = Some(opt.bytes);
                            }
                            next_pics.push(pic);
                        }
                        out.push((id, next_pics));
                    }
                    Ok(out)
                })()
                .map_err(|err: crate::error::AppError| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::ArtworkOptimized {
                    result,
                    before_total_bytes: before_total,
                    after_total_bytes: after_total,
                })
            }
            MetadataEffect::EstimateArtworkOptimize {
                source_sha256,
                bytes,
                spec,
            } => {
                let before_bytes = bytes.len();
                let res = optimize_artwork(&bytes, &spec)
                    .map(|opt| ArtworkOptimizeEstimate {
                        source_sha256: source_sha256.clone(),
                        spec: spec.clone(),
                        before_bytes,
                        after_bytes: opt.bytes.len(),
                        width: opt.width,
                        height: opt.height,
                        mime_type: opt.mime_type,
                        c2pa_will_strip: opt.c2pa_stripped,
                    })
                    .map_err(|err| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::ArtworkOptimizeEstimated {
                    source_sha256,
                    spec,
                    result: res,
                })
            }
            MetadataEffect::ExtractArtwork { paths, options } => {
                let res =
                    extract_artwork(&paths, &options).map_err(|err| ProcessingError::from(&err));
                emit(MetadataWorkerEvent::ArtworkExtracted(res))
            }
        };
        if !keep_listening {
            return;
        }
    }
}

fn read_snapshot_with_size(
    path: &std::path::Path,
) -> Result<(crate::metadata::FileMetadataSnapshot, u64), ProcessingError> {
    let snap = read_metadata(path).map_err(|err| ProcessingError::from(&err))?;
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok((snap, size))
}

fn run_metadata_scan(
    paths: &[PathBuf],
    recursive: bool,
    stop: &AtomicBool,
    emit: &dyn Fn(MetadataWorkerEvent) -> bool,
) -> bool {
    let resolved = resolve_for_mode(paths, SelectionMode::MetadataEdit { recursive });
    let total = resolved.items.len();
    let mut issues = resolved.issues;
    let mut loaded = Vec::with_capacity(total);

    for (index, item) in resolved.items.into_iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match read_metadata(&item.path) {
            Ok(snap) => loaded.push((snap, item.size)),
            Err(err) => issues.push(InputIssue {
                name: item.name,
                error: ProcessingError::from(&err),
            }),
        }
        if ((index + 1) % 8 == 0 || index + 1 == total)
            && !emit(MetadataWorkerEvent::ScanProgress {
                done: index + 1,
                total,
            })
        {
            return false;
        }
    }

    emit(MetadataWorkerEvent::ScanFinished { loaded, issues })
}

fn run_metadata_save(plan: &crate::metadata::BatchEditPlan, summary: &str) -> MetadataWorkerEvent {
    let journal = match UndoJournal::open_default() {
        Ok(j) => j,
        Err(err) => {
            return MetadataWorkerEvent::SaveFinished {
                result: Err(ProcessingError::from(&err)),
                reloaded: Vec::new(),
                history: Vec::new(),
            };
        }
    };
    let exec_result = apply_batch_edit(plan, Some(&journal), Some(summary))
        .map_err(|err| ProcessingError::from(&err));
    let mut reloaded = Vec::new();
    if let Ok(exec) = &exec_result {
        for applied in &exec.results {
            reloaded.push((
                applied.after_path.clone(),
                read_snapshot_with_size(&applied.after_path),
            ));
        }
    }
    let history = journal.list_batches(20).unwrap_or_default();
    MetadataWorkerEvent::SaveFinished {
        result: exec_result,
        reloaded,
        history,
    }
}

fn run_disk_undo(batch_id: &str) -> MetadataWorkerEvent {
    let journal = match UndoJournal::open_default() {
        Ok(j) => j,
        Err(err) => {
            return MetadataWorkerEvent::DiskUndoFinished {
                batch_id: batch_id.to_owned(),
                result: Err(ProcessingError::from(&err)),
                restored_paths: Vec::new(),
                reloaded: Vec::new(),
                history: Vec::new(),
            };
        }
    };

    let restored_paths: Vec<(PathBuf, PathBuf)> = journal
        .load_batch(batch_id)
        .map(|record| {
            record
                .entries
                .into_iter()
                .map(|e| (e.after_path, e.before_path))
                .collect()
        })
        .unwrap_or_default();

    let result = journal
        .undo_batch(batch_id, OnErrorPolicy::Continue)
        .map_err(|err| ProcessingError::from(&err));

    let mut reloaded = Vec::new();
    for (_, before_path) in &restored_paths {
        if before_path.exists() {
            reloaded.push((before_path.clone(), read_snapshot_with_size(before_path)));
        }
    }
    let history = journal.list_batches(20).unwrap_or_default();

    MetadataWorkerEvent::DiskUndoFinished {
        batch_id: batch_id.to_owned(),
        result,
        restored_paths,
        reloaded,
        history,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;

    use super::*;
    use crate::pipeline::OutputFormatKind;
    use crate::session::{EntryId, PlanBatch};

    fn wav(dir: &std::path::Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"RIFF").unwrap();
        path
    }

    #[test]
    fn planning_stops_after_the_format_in_progress_when_the_flag_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let input = wav(dir.path(), "a.wav");
        let batch = |format| PlanBatch {
            format,
            inputs: vec![input.clone()],
            snapshots: Vec::new(),
            metadata_patches: Vec::new(),
            output_stems: None,
        };
        let request = PlanRequest {
            batches: OutputFormatKind::ALL.map(batch).to_vec(),
            append_suffix: true,
            output_dir: None,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_options: crate::pipeline::OutputMetadataOptions::default(),
        };

        let unstopped = plan_batches(&request, &AtomicBool::new(false)).unwrap();
        let stopped = plan_batches(&request, &AtomicBool::new(true)).unwrap();

        assert_eq!(unstopped.len(), OutputFormatKind::ALL.len());
        assert_eq!(
            stopped.len(),
            1,
            "the first format finishes, the rest are skipped"
        );
        assert_eq!(stopped[0].format, OutputFormatKind::Wav);
    }

    #[test]
    fn a_planning_failure_is_reported_as_a_processing_error() {
        let request = PlanRequest {
            batches: vec![PlanBatch {
                format: OutputFormatKind::Wav,
                inputs: vec![PathBuf::from("relative.wav")],
                snapshots: Vec::new(),
                metadata_patches: Vec::new(),
                output_stems: None,
            }],
            append_suffix: true,
            output_dir: None,
            copy_metadata: true,
            keep_c2pa: false,
            metadata_options: crate::pipeline::OutputMetadataOptions::default(),
        };

        let error = plan_batches(&request, &AtomicBool::new(false)).unwrap_err();

        assert_eq!(error.code, "invalid_path");
        assert_eq!(error.stage, "planning");
        assert!(!error.retryable);
    }

    #[test]
    fn a_run_stops_before_the_next_item_once_the_flag_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let job = |index: u64| RunJob {
            id: EntryId(index),
            job: crate::pipeline::ConvertJob {
                input: dir.path().join("missing.wav"),
                output: dir.path().join(format!("out{index}.wav")),
                normalize: None,
                format: crate::pipeline::OutputFormat::Wav,
                copy_metadata: false,
                keep_c2pa: false,
                metadata_patch: None,
                metadata_options: crate::pipeline::OutputMetadataOptions::default(),
            },
        };
        let stop = AtomicBool::new(false);
        let events = RefCell::new(Vec::new());
        // The flag flips while the first item is being reported, like a Stop click.
        let emit = |event: WorkerEvent| {
            if matches!(event, WorkerEvent::ItemStarted(_)) {
                stop.store(true, Ordering::Relaxed);
            }
            events.borrow_mut().push(event);
            true
        };

        let listening = run_jobs(
            RunRequest {
                jobs: vec![job(0), job(1), job(2)],
            },
            &stop,
            &emit,
        );

        assert!(listening);
        let names: Vec<_> = events
            .borrow()
            .iter()
            .map(|event| match event {
                WorkerEvent::ItemStarted(id) => format!("started {}", id.0),
                WorkerEvent::ItemFinished(id, result) => {
                    format!("finished {} ok={}", id.0, result.is_ok())
                }
                WorkerEvent::RunEnded => "ended".to_owned(),
                WorkerEvent::Planned(_) => "planned".to_owned(),
                WorkerEvent::MetadataRead(_) => "metadata_read".to_owned(),
            })
            .collect();
        assert_eq!(names, ["started 0", "finished 0 ok=false", "ended"]);
    }

    #[test]
    fn a_run_gives_up_when_nobody_is_listening() {
        let request = RunRequest { jobs: Vec::new() };
        assert!(!run_jobs(request, &AtomicBool::new(false), &|_| false));
    }

    #[test]
    fn metadata_worker_wait_idle_waits_for_notify_and_reports_timeout() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let worker = MetadataWorker::spawn(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });

        worker.execute(MetadataEffect::ListHistory);
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("notify callback should be entered after sending HistoryLoaded");

        // Even after the event has already been received from the channel, the
        // worker must NOT report idle until `notify()` finishes returning.
        assert!(matches!(
            worker.try_recv(),
            Some(MetadataWorkerEvent::HistoryLoaded(_))
        ));
        assert!(!worker.is_idle());
        assert!(!worker.wait_idle(Duration::from_millis(20)));

        release_tx.send(()).unwrap();
        assert!(worker.wait_idle(Duration::from_secs(5)));
        assert!(worker.is_idle());
    }
}
