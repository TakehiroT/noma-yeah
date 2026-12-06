//! Behavior of the queue reducer, ported from `useWavProcessor.test.tsx`.
//!
//! Tests play the worker's part by feeding `WorkerEvent`s, so they assert
//! only on what `apply` returns and on the public session state.

use std::path::{Path, PathBuf};

use super::*;
use crate::pipeline::{OggQuality, OutputFormat, PlannedOutput};
use crate::selection::filename_from_path;

fn item(path: &str) -> WavItem {
    WavItem {
        path: PathBuf::from(path),
        name: filename_from_path(Path::new(path)),
        size: 1,
    }
}

fn queue(paths: &[&str]) -> Session {
    let mut session = Session::default();
    session.apply(Command::Add(
        paths.iter().map(|p| item(p)).collect(),
        Vec::new(),
    ));
    session
}

fn formats(kinds: &[OutputFormatKind]) -> FormatSet {
    kinds[1..]
        .iter()
        .fold(FormatSet::only(kinds[0]), |set, &kind| set.with(kind))
}

fn with_formats(kinds: &[OutputFormatKind]) -> Settings {
    Settings {
        formats: formats(kinds),
        ..Settings::default()
    }
}

fn failure(
    code: &'static str,
    stage: &'static str,
    path: Option<&str>,
    retryable: bool,
) -> ProcessingError {
    ProcessingError {
        code,
        stage,
        path: path.map(PathBuf::from),
        detail: "boom".to_owned(),
        retryable,
    }
}

fn report(input: &str, output: &str) -> ConvertAudioReport {
    ConvertAudioReport {
        output_size_bytes: 1024,
        ogg: None,
        input_path: input.to_owned(),
        output_path: output.to_owned(),
        original_duration_ms: 5_000,
        resulting_duration_ms: 4_000,
        sample_rate: 44_100,
        channels: 2,
        bits_per_sample: 16,
        preserved_chunks: vec!["bext".to_owned()],
        output_format: "wav".to_owned(),
        mp3_bitrate_kbps: None,
        mp3_vbr_quality: None,
        mp3_resampled_to_48khz: None,
        metadata_copied: false,
        metadata_written: false,
        artwork_embedded: false,
        c2pa_removed: false,
        metadata_warnings: Vec::new(),
        normalize_applied: true,
        detected_head_silence_ms: Some(200),
        detected_tail_silence_ms: Some(800),
        fade_out_applied: Some(false),
        fade_out_detect_rms_dbfs: None,
    }
}

fn success(job: &RunJob) -> Result<ConvertAudioReport, ProcessingError> {
    Ok(report(
        &job.job.input.display().to_string(),
        &job.job.output.display().to_string(),
    ))
}

/// What the planner names a file: `C:/a.wav` becomes `C:/a.nomayeah.wav`.
fn planned_name(input: &Path, kind: OutputFormatKind, append_suffix: bool) -> PathBuf {
    let input = input.to_str().unwrap();
    let stem = input.rsplit_once('.').unwrap().0;
    let suffix = if append_suffix { ".nomayeah" } else { "" };
    PathBuf::from(format!("{stem}{suffix}.{}", kind.extension()))
}

fn planned_name_in(
    input: &Path,
    kind: OutputFormatKind,
    append_suffix: bool,
    output_dir: Option<&Path>,
) -> PathBuf {
    let suffix = if append_suffix { ".nomayeah" } else { "" };
    if let Some(dir) = output_dir {
        let stem = input.file_stem().and_then(|s| s.to_str()).unwrap();
        dir.join(format!("{stem}{suffix}.{}", kind.extension()))
    } else {
        planned_name(input, kind, append_suffix)
    }
}

fn answer(request: &PlanRequest) -> Vec<PlannedBatch> {
    let dir = request.output_dir.as_deref();
    request
        .batches
        .iter()
        .map(|batch| PlannedBatch {
            format: batch.format,
            outputs: batch
                .inputs
                .iter()
                .map(|input| PlannedOutput {
                    input: input.clone(),
                    output: planned_name_in(input, batch.format, request.append_suffix, dir),
                })
                .collect(),
            metadata: Vec::new(),
        })
        .collect()
}

fn only_plan(effects: Vec<Effect>) -> PlanRequest {
    match <[Effect; 1]>::try_from(effects) {
        Ok([Effect::Plan(request)]) => request,
        other => panic!("expected exactly one Plan effect, got {other:?}"),
    }
}

fn only_run(effects: Vec<Effect>) -> RunRequest {
    match <[Effect; 1]>::try_from(effects) {
        Ok([Effect::Run(request)]) => request,
        other => panic!("expected exactly one Run effect, got {other:?}"),
    }
}

/// `ProcessAll` while idle, answered honestly by the planner: leaves the session Ready.
fn preview(session: &mut Session, settings: Settings) -> PlanRequest {
    let request = only_plan(session.apply(Command::ProcessAll(settings)));
    session.apply(WorkerEvent::Planned(Ok(answer(&request))));
    assert!(matches!(session.phase, Phase::Ready(_)));
    request
}

/// `ProcessAll` while ready, then the worker reporting the first `limit` items
/// (fewer than the jobs when it stopped early) and the end of the run.
fn run(
    session: &mut Session,
    limit: usize,
    outcome: impl Fn(usize, &RunJob) -> Result<ConvertAudioReport, ProcessingError>,
) -> RunRequest {
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));
    for (index, job) in request.jobs.iter().enumerate().take(limit) {
        session.apply(WorkerEvent::ItemStarted(job.id));
        session.apply(WorkerEvent::ItemFinished(job.id, outcome(index, job)));
    }
    session.apply(WorkerEvent::RunEnded);
    assert!(matches!(session.phase, Phase::Idle));
    request
}

fn run_all(session: &mut Session) -> RunRequest {
    run(session, usize::MAX, |_, job| success(job))
}

fn statuses(session: &Session) -> Vec<&'static str> {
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

fn error_codes(session: &Session) -> Vec<Option<&'static str>> {
    session
        .files
        .iter()
        .map(|file| match &file.status {
            Status::Failed(error) => Some(error.code),
            _ => None,
        })
        .collect()
}

fn summary(session: &Session) -> (usize, usize, usize, Option<&Path>) {
    let summary = session.last_summary.as_ref().expect("a summary");
    (
        summary.succeeded,
        summary.failed,
        summary.total,
        summary.output_path.as_deref(),
    )
}

// --- the queue ---------------------------------------------------------

#[test]
fn ids_are_deterministic_and_never_reused() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let ids: Vec<_> = session.files.iter().map(|file| file.id).collect();
    assert_eq!(ids, [EntryId(0), EntryId(1)]);

    session.apply(Command::Remove(ids[0]));
    session.apply(Command::Add(vec![item("C:/c.wav")], Vec::new()));

    let ids: Vec<_> = session.files.iter().map(|file| file.id).collect();
    assert_eq!(ids, [EntryId(1), EntryId(2)]);
}

#[test]
fn selection_failures_and_queue_duplicates_are_recorded_but_never_planned() {
    let mut session = queue(&[]);
    let issue = InputIssue {
        name: "bad.mp3".to_owned(),
        error: failure("invalid_extension", "selection", Some("C:/bad.mp3"), false),
    };
    session.apply(Command::Add(vec![item("C:/a.wav")], vec![issue]));
    session.apply(Command::Add(vec![item("c:/A.WAV")], Vec::new()));

    assert_eq!(
        error_codes(&session),
        [None, Some("invalid_extension"), Some("duplicate_input")]
    );
    let Status::Failed(duplicate) = &session.files[2].status else {
        panic!("duplicate row must be failed");
    };
    assert_eq!(duplicate.stage, "selection");
    assert!(!duplicate.retryable);
    assert_eq!(duplicate.detail, "このファイルはすでに一覧にあります。");
    assert_eq!(session.files[1].source.name, "bad.mp3");
    assert_eq!(session.files[1].size, 0);

    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));
    assert_eq!(request.batches.len(), 1);
    assert_eq!(request.batches[0].format, OutputFormatKind::Wav);
    assert_eq!(request.batches[0].inputs, [PathBuf::from("C:/a.wav")]);
    assert!(request.append_suffix);
}

#[test]
fn an_issue_without_a_path_becomes_a_row_without_a_source_path() {
    let mut session = queue(&[]);
    let mut error = failure("stat_error", "stat", None, true);
    error.path = None;
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "mystery.wav".to_owned(),
            error,
        }],
    ));

    assert_eq!(session.files[0].source.path, None);
    // No path, so there is nothing to replan.
    assert!(session
        .apply(Command::RetryFailed(Settings::default()))
        .is_empty());
}

#[test]
fn add_remove_and_reset_are_ignored_unless_idle() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let first = session.files[0].id;

    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));
    let during_planning = |session: &mut Session| {
        session.apply(Command::Add(vec![item("C:/new.wav")], Vec::new()));
        session.apply(Command::Remove(first));
        session.apply(Command::Reset);
        assert_eq!(
            session.files.len(),
            2,
            "queue changed while {:?}",
            session.phase
        );
    };
    during_planning(&mut session);

    session.apply(WorkerEvent::Planned(Ok(answer(&request))));
    during_planning(&mut session);

    let run = only_run(session.apply(Command::ProcessAll(Settings::default())));
    session.apply(WorkerEvent::ItemStarted(run.jobs[0].id));
    during_planning(&mut session);
    assert!(
        session.last_run_settings.is_some(),
        "reset must not clear a live run"
    );
}

#[test]
fn process_all_with_nothing_queued_does_nothing() {
    let mut session = queue(&[]);
    assert!(session
        .apply(Command::ProcessAll(Settings::default()))
        .is_empty());
    assert!(matches!(session.phase, Phase::Idle));
    assert!(session.last_run_settings.is_none());
}

// --- planning ------------------------------------------------------------

#[test]
fn each_input_expands_into_one_row_per_checked_format_without_the_suffix() {
    let mut session = queue(&["C:/audio/song.wav"]);
    let original = session.files[0].id;
    let settings = Settings {
        append_suffix: false,
        ..with_formats(&OutputFormatKind::ALL)
    };

    let request = preview(&mut session, settings);

    let batch_formats: Vec<_> = request.batches.iter().map(|batch| batch.format).collect();
    assert_eq!(batch_formats, OutputFormatKind::ALL);
    assert!(!request.append_suffix);
    let rows: Vec<_> = session
        .files
        .iter()
        .map(|file| file.output_format)
        .collect();
    assert_eq!(rows, OutputFormatKind::ALL.map(Some));
    let planned: Vec<_> = session
        .files
        .iter()
        .map(|file| file.planned_output.clone().unwrap())
        .collect();
    assert_eq!(
        planned,
        [
            "C:/audio/song.wav",
            "C:/audio/song.mp3",
            "C:/audio/song.ogg",
            "C:/audio/song.flac",
        ]
        .map(PathBuf::from)
    );
    let ids: HashSet<_> = session.files.iter().map(|file| file.id).collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(session.files[0].id, original, "the first row keeps the id");

    let run = run_all(&mut session);
    let kinds: Vec<_> = run.jobs.iter().map(|job| job.job.format.kind()).collect();
    assert_eq!(kinds, OutputFormatKind::ALL);
    assert_eq!(summary(&session).0, 4);
    assert_eq!(summary(&session).2, 4);
}

#[test]
fn expansion_runs_each_input_through_all_its_formats_before_the_next_input() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(
        &mut session,
        with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]),
    );

    let Phase::Ready(plan) = &session.phase else {
        panic!("ready");
    };
    let order: Vec<_> = plan
        .entries
        .iter()
        .map(|entry| (entry.input.display().to_string(), entry.format))
        .collect();
    assert_eq!(
        order,
        [
            ("C:/a.wav".to_owned(), OutputFormatKind::Wav),
            ("C:/a.wav".to_owned(), OutputFormatKind::Mp3),
            ("C:/b.wav".to_owned(), OutputFormatKind::Wav),
            ("C:/b.wav".to_owned(), OutputFormatKind::Mp3),
        ]
    );
}

#[test]
fn cancelling_a_multi_format_preview_restores_the_unexpanded_queue() {
    let mut session = queue(&["C:/a.wav"]);
    preview(
        &mut session,
        with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]),
    );
    assert_eq!(session.files.len(), 2);

    assert!(session.apply(Command::CancelPlan).is_empty());
    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(session.files.len(), 1);
    assert_eq!(session.files[0].output_format, None);
    assert_eq!(session.files[0].planned_output, None);

    preview(&mut session, with_formats(&[OutputFormatKind::Ogg]));
    let rows: Vec<_> = session
        .files
        .iter()
        .map(|file| file.output_format)
        .collect();
    assert_eq!(rows, [Some(OutputFormatKind::Ogg)]);
}

#[test]
fn cancelling_a_preview_drops_the_plan_and_the_next_one_uses_the_new_settings() {
    let mut session = queue(&["C:/audio/source.wav"]);
    let ogg = |quality| Settings {
        formats: FormatSet::only(OutputFormatKind::Ogg),
        ogg_quality: OggQuality::new(quality).unwrap(),
        ogg_mono: true,
        normalize_enabled: false,
        ..Settings::default()
    };
    preview(&mut session, ogg(3));
    session.apply(Command::CancelPlan);
    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(session.files[0].planned_output, None);

    preview(&mut session, ogg(1));
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));

    let job = &request.jobs[0].job;
    assert!(job.normalize.is_none());
    assert_eq!(
        job.format,
        OutputFormat::Ogg {
            quality: OggQuality::new(1).unwrap(),
            mono: true
        }
    );
    assert_eq!(job.output, PathBuf::from("C:/audio/source.nomayeah.ogg"));
    assert!(!job.keep_c2pa);
}

#[test]
fn a_previewed_run_keeps_the_settings_it_was_planned_with() {
    let mut session = queue(&["C:/audio/source.wav"]);
    preview(&mut session, Settings::default());
    assert_eq!(
        session.files[0].planned_output,
        Some(PathBuf::from("C:/audio/source.nomayeah.wav"))
    );

    // Settings edited after the preview must not leak into the run.
    let edited = Settings {
        head_ms: SilenceMs::new(2_000),
        ..Settings::default()
    };
    let request = only_run(session.apply(Command::ProcessAll(edited)));

    let normalize = request.jobs[0].job.normalize.expect("normalize on");
    assert_eq!(normalize.head_ms, 500);
    assert_eq!(
        request.jobs[0].job.output,
        PathBuf::from("C:/audio/source.nomayeah.wav")
    );
}

#[test]
fn a_second_process_all_while_planning_does_not_plan_again() {
    let mut session = queue(&["C:/a.wav"]);
    assert_eq!(
        session
            .apply(Command::ProcessAll(Settings::default()))
            .len(),
        1
    );
    assert!(session
        .apply(Command::ProcessAll(Settings::default()))
        .is_empty());
    assert!(matches!(session.phase, Phase::Planning { .. }));
}

#[test]
fn a_plan_with_the_wrong_item_count_fails_every_target_and_returns_to_idle() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));
    let mut batches = answer(&request);
    batches[0].outputs.pop();

    session.apply(WorkerEvent::Planned(Ok(batches)));

    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(statuses(&session), ["failed", "failed"]);
    let Status::Failed(error) = &session.files[0].status else {
        panic!("failed");
    };
    assert_eq!(error.code, "invalid_plan");
    assert_eq!(error.stage, "planning");
    assert_eq!(error.path, None);
    assert!(error.retryable);
    assert_eq!(error.detail, "出力計画の項目数が一覧と一致しません。");
}

#[test]
fn a_plan_that_misses_an_input_fails_every_target_and_names_the_input() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));
    let mut batches = answer(&request);
    batches[0].outputs[1].input = PathBuf::from("C:/other.wav");

    session.apply(WorkerEvent::Planned(Ok(batches)));

    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(statuses(&session), ["failed", "failed"]);
    let Status::Failed(error) = &session.files[1].status else {
        panic!("failed");
    };
    assert_eq!(error.code, "invalid_plan");
    assert_eq!(error.path, Some(PathBuf::from("C:/b.wav")));
    assert_eq!(error.detail, "出力計画に入力ファイルが含まれていません。");
}

#[test]
fn a_planning_error_fails_only_the_planned_rows() {
    let mut session = queue(&["C:/a.wav"]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "bad.mp3".to_owned(),
            error: failure("invalid_extension", "selection", Some("C:/bad.mp3"), false),
        }],
    ));
    session.apply(Command::ProcessAll(Settings::default()));

    let error = failure("io_error", "planning", None, true);
    session.apply(WorkerEvent::Planned(Err(error.clone())));

    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(
        error_codes(&session),
        [Some("io_error"), Some("invalid_extension")]
    );
    assert!(session.last_summary.is_none());
}

#[test]
fn stop_during_planning_returns_to_idle_without_a_plan() {
    let mut session = queue(&["C:/a.wav"]);
    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));

    let effects = session.apply(Command::Stop);
    assert!(matches!(effects.as_slice(), [Effect::SignalStop]));
    assert!(matches!(
        session.phase,
        Phase::Planning {
            stop_requested: true,
            ..
        }
    ));
    assert!(
        session.apply(Command::Stop).is_empty(),
        "stop is signalled once"
    );

    session.apply(WorkerEvent::Planned(Ok(answer(&request))));

    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(statuses(&session), ["queued"]);
    assert_eq!(session.files[0].planned_output, None);
    assert_eq!(session.files[0].output_format, None);
}

#[test]
fn stop_and_cancel_plan_do_nothing_in_the_wrong_phase() {
    let mut session = queue(&["C:/a.wav"]);
    assert!(session.apply(Command::Stop).is_empty());
    assert!(session.apply(Command::CancelPlan).is_empty());

    preview(&mut session, Settings::default());
    assert!(
        session.apply(Command::Stop).is_empty(),
        "nothing is running"
    );
    assert!(matches!(session.phase, Phase::Ready(_)));
}

#[test]
fn cancel_plan_is_ignored_while_planning_or_running() {
    let mut session = queue(&["C:/a.wav"]);
    let request = only_plan(session.apply(Command::ProcessAll(Settings::default())));
    session.apply(Command::CancelPlan);
    assert!(matches!(session.phase, Phase::Planning { .. }));

    session.apply(WorkerEvent::Planned(Ok(answer(&request))));
    session.apply(Command::ProcessAll(Settings::default()));
    session.apply(Command::CancelPlan);
    assert!(matches!(session.phase, Phase::Running { .. }));
}

// --- running -------------------------------------------------------------

#[test]
fn a_run_starts_with_the_total_set_and_progress_follows_each_item() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));
    let progress = |session: &Session| match &session.phase {
        Phase::Running { progress, .. } => *progress,
        other => panic!("expected Running, got {other:?}"),
    };
    assert_eq!(
        progress(&session),
        Progress {
            done: 0,
            total: 2,
            succeeded: 0,
            failed: 0
        }
    );

    let (first, second) = (&request.jobs[0], &request.jobs[1]);
    session.apply(WorkerEvent::ItemStarted(first.id));
    assert_eq!(statuses(&session), ["processing", "queued"]);
    session.apply(WorkerEvent::ItemFinished(first.id, success(first)));
    assert_eq!(progress(&session).done, 1);
    assert_eq!(statuses(&session), ["done", "queued"]);

    session.apply(WorkerEvent::ItemStarted(second.id));
    session.apply(WorkerEvent::ItemFinished(second.id, success(second)));
    assert_eq!(
        progress(&session),
        Progress {
            done: 2,
            total: 2,
            succeeded: 2,
            failed: 0
        }
    );
}

#[test]
fn a_failed_item_counts_as_failed_and_the_run_continues() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));
    let rejected = failure("output_conflict", "commit", Some("C:/a.nomayeah.wav"), true);

    session.apply(WorkerEvent::ItemStarted(request.jobs[0].id));
    session.apply(WorkerEvent::ItemFinished(request.jobs[0].id, Err(rejected)));
    session.apply(WorkerEvent::ItemStarted(request.jobs[1].id));
    session.apply(WorkerEvent::ItemFinished(
        request.jobs[1].id,
        success(&request.jobs[1]),
    ));

    let Phase::Running { progress, .. } = &session.phase else {
        panic!("still running until the worker says so");
    };
    assert_eq!(
        *progress,
        Progress {
            done: 2,
            total: 2,
            succeeded: 1,
            failed: 1
        }
    );
    assert_eq!(statuses(&session), ["failed", "done"]);
}

#[test]
fn events_for_an_item_that_is_not_in_flight_are_ignored() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));
    let second = request.jobs[1].id;

    session.apply(WorkerEvent::ItemStarted(second));
    session.apply(WorkerEvent::ItemFinished(second, success(&request.jobs[1])));
    session.apply(WorkerEvent::ItemFinished(
        EntryId(999),
        success(&request.jobs[0]),
    ));

    assert_eq!(statuses(&session), ["queued", "queued"]);
    let Phase::Running {
        cursor, progress, ..
    } = &session.phase
    else {
        panic!("running");
    };
    assert_eq!((*cursor, progress.done), (0, 0));
}

#[test]
fn stop_lets_the_current_item_settle_and_the_rest_stay_queued() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));
    session.apply(WorkerEvent::ItemStarted(request.jobs[0].id));

    let effects = session.apply(Command::Stop);

    assert!(matches!(effects.as_slice(), [Effect::SignalStop]));
    assert!(matches!(
        session.phase,
        Phase::Running {
            stop_requested: true,
            ..
        }
    ));
    session.apply(WorkerEvent::ItemFinished(
        request.jobs[0].id,
        success(&request.jobs[0]),
    ));
    session.apply(WorkerEvent::RunEnded);

    assert_eq!(statuses(&session), ["done", "queued"]);
    assert!(matches!(session.phase, Phase::Idle));
}

// --- summary ------------------------------------------------------------

#[test]
fn the_summary_aggregates_the_whole_queue_after_a_successful_run() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    assert!(session.last_summary.is_none());
    preview(&mut session, Settings::default());
    run_all(&mut session);

    assert_eq!(
        summary(&session),
        (2, 0, 2, Some(Path::new("C:/a.nomayeah.wav")))
    );
}

#[test]
fn a_partial_failure_summary_points_at_the_first_success() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure(
            "output_conflict",
            "commit",
            Some("C:/b.nomayeah.wav"),
            true,
        )),
    });

    assert_eq!(
        summary(&session),
        (1, 1, 2, Some(Path::new("C:/a.nomayeah.wav")))
    );
}

#[test]
fn the_summary_has_no_output_path_when_every_item_failed() {
    let mut session = queue(&["C:/a.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, usize::MAX, |_, _| {
        Err(failure(
            "output_conflict",
            "commit",
            Some("C:/a.nomayeah.wav"),
            true,
        ))
    });

    assert_eq!(summary(&session), (0, 1, 1, None));
}

#[test]
fn queued_items_left_by_stop_are_not_counted_in_the_summary() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, 1, |_, job| success(job));

    assert_eq!(statuses(&session), ["done", "queued"]);
    assert_eq!(
        summary(&session),
        (1, 0, 1, Some(Path::new("C:/a.nomayeah.wav")))
    );
}

#[test]
fn selection_stage_errors_are_not_counted_in_the_summary() {
    let mut session = queue(&["C:/a.wav"]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "bad.mp3".to_owned(),
            error: failure("invalid_extension", "selection", Some("C:/bad.mp3"), false),
        }],
    ));
    preview(&mut session, Settings::default());
    run_all(&mut session);

    assert_eq!(
        summary(&session),
        (1, 0, 1, Some(Path::new("C:/a.nomayeah.wav")))
    );
}

#[test]
fn a_stat_error_row_counts_as_a_failed_attempt() {
    let mut session = queue(&["C:/a.wav"]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "denied.wav".to_owned(),
            error: failure("stat_error", "stat", Some("C:/denied.wav"), true),
        }],
    ));
    preview(&mut session, Settings::default());
    run_all(&mut session);

    assert_eq!(summary(&session).1, 1);
    assert_eq!(summary(&session).2, 2);
}

#[test]
fn reset_clears_the_queue_the_summary_and_the_remembered_settings() {
    let mut session = queue(&["C:/a.wav"]);
    preview(&mut session, Settings::default());
    run_all(&mut session);
    assert!(session.last_summary.is_some());
    assert!(session.last_run_settings.is_some());

    session.apply(Command::Reset);

    assert!(session.files.is_empty());
    assert!(session.last_summary.is_none());
    assert!(session.last_run_settings.is_none());
}

#[test]
fn a_fresh_plan_clears_the_previous_summary() {
    let mut session = queue(&["C:/a.wav"]);
    preview(&mut session, Settings::default());
    run_all(&mut session);
    assert!(session.last_summary.is_some());

    session.apply(Command::Add(vec![item("C:/c.wav")], Vec::new()));
    session.apply(Command::ProcessAll(Settings::default()));

    assert!(matches!(session.phase, Phase::Planning { .. }));
    assert!(session.last_summary.is_none());
}

// --- retry --------------------------------------------------------------

#[test]
fn retry_keeps_successes_and_replans_only_retryable_failures() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure(
            "output_conflict",
            "commit",
            Some("C:/b.nomayeah.wav"),
            true,
        )),
    });
    assert_eq!(statuses(&session), ["done", "failed"]);

    let request = only_plan(session.apply(Command::RetryFailed(Settings::default())));
    assert_eq!(request.batches.len(), 1);
    assert_eq!(request.batches[0].format, OutputFormatKind::Wav);
    assert_eq!(request.batches[0].inputs, [PathBuf::from("C:/b.wav")]);
    assert!(request.append_suffix);
    let numbered = PlannedBatch {
        format: OutputFormatKind::Wav,
        outputs: vec![PlannedOutput {
            input: PathBuf::from("C:/b.wav"),
            output: PathBuf::from("C:/b.nomayeah (2).wav"),
        }],
        metadata: Vec::new(),
    };
    session.apply(WorkerEvent::Planned(Ok(vec![numbered])));
    assert_eq!(
        session.files[1].planned_output,
        Some(PathBuf::from("C:/b.nomayeah (2).wav"))
    );

    let retried = run_all(&mut session);

    assert_eq!(retried.jobs.len(), 1, "the success is not run again");
    assert_eq!(statuses(&session), ["done", "done"]);
}

#[test]
fn retry_plans_only_the_failed_format_of_a_multi_format_input() {
    let mut session = queue(&["C:/a.wav"]);
    let settings = with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]);
    preview(&mut session, settings.clone());
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure(
            "mp3_encode_error",
            "encode",
            Some("C:/a.wav"),
            true,
        )),
    });
    assert_eq!(statuses(&session), ["done", "failed"]);

    let request = only_plan(session.apply(Command::RetryFailed(settings)));

    assert_eq!(request.batches.len(), 1);
    assert_eq!(request.batches[0].format, OutputFormatKind::Mp3);
    assert_eq!(request.batches[0].inputs, [PathBuf::from("C:/a.wav")]);
    session.apply(WorkerEvent::Planned(Ok(answer(&request))));
    assert_eq!(session.files.len(), 2, "no extra row for a replan");
    let retried = run_all(&mut session);
    assert_eq!(retried.jobs[0].job.format.kind(), OutputFormatKind::Mp3);
    assert_eq!(statuses(&session), ["done", "done"]);
}

#[test]
fn retry_uses_the_settings_snapshot_of_the_last_fresh_run() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure(
            "output_conflict",
            "commit",
            Some("C:/b.nomayeah.wav"),
            true,
        )),
    });

    // Settings change after the run completed, before the retry.
    let edited = Settings {
        head_ms: SilenceMs::new(9_000),
        ..Settings::default()
    };
    let request = only_plan(session.apply(Command::RetryFailed(edited.clone())));
    session.apply(WorkerEvent::Planned(Ok(answer(&request))));
    let retried = only_run(session.apply(Command::ProcessAll(edited)));

    assert_eq!(retried.jobs[0].job.normalize.unwrap().head_ms, 500);
}

#[test]
fn a_retry_plan_keeps_the_previous_summary_visible() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    preview(&mut session, Settings::default());
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure(
            "output_conflict",
            "commit",
            Some("C:/b.nomayeah.wav"),
            true,
        )),
    });
    let before = summary(&session).0;

    session.apply(Command::RetryFailed(Settings::default()));

    assert!(matches!(session.phase, Phase::Planning { .. }));
    assert_eq!(summary(&session).0, before);
}

#[test]
fn retry_without_a_remembered_run_uses_the_given_settings() {
    let mut session = queue(&[]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "denied.wav".to_owned(),
            error: failure("stat_error", "stat", Some("C:/denied.wav"), true),
        }],
    ));

    let request =
        only_plan(session.apply(Command::RetryFailed(with_formats(&[OutputFormatKind::Mp3]))));

    assert_eq!(request.batches[0].format, OutputFormatKind::Mp3);
    assert!(
        session.last_run_settings.is_none(),
        "a retry never becomes the snapshot"
    );
}

#[test]
fn retry_ignores_non_retryable_failures_and_other_phases() {
    let mut session = queue(&["C:/a.wav"]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "bad.mp3".to_owned(),
            error: failure("invalid_extension", "selection", Some("C:/bad.mp3"), false),
        }],
    ));
    assert!(session
        .apply(Command::RetryFailed(Settings::default()))
        .is_empty());

    preview(&mut session, Settings::default());
    assert!(session
        .apply(Command::RetryFailed(Settings::default()))
        .is_empty());
}

// --- settings -------------------------------------------------------------

#[test]
fn settings_default_to_the_values_of_the_react_app() {
    let settings = Settings::default();
    assert_eq!(
        (settings.head_ms.get(), settings.tail_ms.get()),
        (500, 1000)
    );
    assert!(settings.normalize_enabled);
    assert!(settings.fade_out.is_none());
    assert_eq!(settings.formats, FormatSet::only(OutputFormatKind::Wav));
    assert!(settings.append_suffix);
    assert_eq!(settings.mp3_mode, Mp3Mode::Cbr);
    assert_eq!(settings.mp3_kbps.as_kbps(), 128);
    assert_eq!(settings.mp3_vbr_quality.value(), 4);
    assert_eq!(settings.ogg_quality.value(), 3);
    assert!(!settings.ogg_mono);
    assert!(settings.copy_metadata);
    assert!(!settings.keep_c2pa);
}

#[test]
fn silence_lengths_are_clamped_to_the_sixty_seconds_the_pipeline_accepts() {
    for (ms, expected) in [
        (0, 0),
        (60_000, 60_000),
        (60_001, 60_000),
        (u32::MAX, 60_000),
    ] {
        assert_eq!(SilenceMs::new(ms).get(), expected, "{ms} ms");
    }
}

#[test]
fn fade_out_values_are_clamped_into_the_ranges_the_fade_code_accepts() {
    let low = FadeOut::new(0, -500.0, 0).config();
    assert_eq!((low.fade_len_ms, low.detect_window_ms), (1, 1));
    assert_eq!(low.threshold_dbfs, -120.0);

    let high = FadeOut::new(u32::MAX, 5.0, 10_001).config();
    assert_eq!((high.fade_len_ms, high.detect_window_ms), (10_000, 10_000));
    assert_eq!(high.threshold_dbfs, 0.0);

    for odd in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let threshold = FadeOut::new(2_000, odd, 500).config().threshold_dbfs;
        assert!(
            (-120.0..=0.0).contains(&threshold),
            "{odd} became {threshold}"
        );
    }

    let kept = FadeOut::new(2_000, -30.0, 500).config();
    assert_eq!((kept.fade_len_ms, kept.detect_window_ms), (2_000, 500));
    assert_eq!(kept.threshold_dbfs, -30.0);
}

#[test]
fn a_format_set_is_never_empty_and_iterates_in_ui_order() {
    let set = FormatSet::only(OutputFormatKind::Ogg).with(OutputFormatKind::Wav);
    assert_eq!(
        set.iter().collect::<Vec<_>>(),
        [OutputFormatKind::Wav, OutputFormatKind::Ogg]
    );
    assert!(!set.is_single());

    let set = set.without(OutputFormatKind::Wav);
    assert!(set.is_single());
    assert_eq!(
        set.without(OutputFormatKind::Ogg),
        set,
        "the last format stays"
    );
    assert_eq!(set.with(OutputFormatKind::Ogg), set);
    assert!(!set.contains(OutputFormatKind::Wav));
}

#[test]
fn jobs_carry_the_settings_snapshot_for_every_format() {
    let mut session = queue(&["C:/a.wav"]);
    let settings = Settings {
        head_ms: SilenceMs::new(250),
        tail_ms: SilenceMs::new(750),
        fade_out: Some(FadeOut::default()),
        mp3_mode: Mp3Mode::Vbr,
        ogg_quality: OggQuality::new(5).unwrap(),
        ogg_mono: true,
        copy_metadata: false,
        keep_c2pa: true,
        ..with_formats(&OutputFormatKind::ALL)
    };
    preview(&mut session, settings);

    let request = only_run(session.apply(Command::ProcessAll(Settings::default())));

    let jobs: Vec<_> = request.jobs.iter().map(|run| &run.job).collect();
    for job in &jobs {
        let normalize = job.normalize.expect("normalize on");
        assert_eq!((normalize.head_ms, normalize.tail_ms), (250, 750));
        assert_eq!(normalize.silence_threshold_dbfs, -60.0);
        assert_eq!(normalize.fade_out.unwrap().fade_len_ms, 2_000);
        assert!(!job.copy_metadata);
        assert!(job.keep_c2pa);
    }
    assert_eq!(jobs[0].format, OutputFormat::Wav);
    assert_eq!(
        jobs[1].format,
        OutputFormat::Mp3(crate::audio::mp3::Mp3BitrateMode::Vbr(
            crate::audio::mp3::Mp3VbrQuality::new(4).unwrap()
        ))
    );
    assert_eq!(
        jobs[2].format,
        OutputFormat::Ogg {
            quality: OggQuality::new(5).unwrap(),
            mono: true
        }
    );
    assert_eq!(jobs[3].format, OutputFormat::Flac);
}

#[test]
fn session_snapshots_conversion_metadata_patches_and_reuses_them_on_retry() {
    use crate::metadata::model::{
        FieldPatch, Id3v2VersionPolicy, OggMetadataMode, TagPatch, WavTagPolicy,
    };
    use crate::pipeline::OutputMetadataOptions;

    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);

    // Default empty patches keep ConvertJob.metadata_patch == None (WAV bypass contract).
    preview(&mut session, Settings::default());
    let default_run = only_run(session.apply(Command::ProcessAll(Settings::default())));
    assert!(default_run
        .jobs
        .iter()
        .all(|j| j.job.metadata_patch.is_none()));
    assert_eq!(
        default_run.jobs[0].job.metadata_options,
        OutputMetadataOptions::default()
    );
    // Reset to test patched multi-format run + retry.
    session.apply(WorkerEvent::RunEnded);
    session.apply(Command::Reset);
    session.apply(Command::Add(
        vec![item("C:/a.wav"), item("C:/b.wav")],
        Vec::new(),
    ));
    let id_a = session.files[0].id;
    let id_b = session.files[1].id;
    assert_ne!(id_a, id_b);

    let batch_patch = TagPatch {
        album: FieldPatch::Set("Winter EP".to_owned()),
        artist: FieldPatch::Set("Nayu".to_owned()),
        ..TagPatch::default()
    };
    let override_b = TagPatch {
        artist: FieldPatch::Set("Guest".to_owned()),
        title: FieldPatch::Set("Track B".to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::SetBatchMetadataPatch(Box::new(
        batch_patch.clone(),
    )));
    session.apply(Command::SetFileMetadataOverride(
        id_b,
        Some(Box::new(override_b.clone())),
    ));

    let custom_options = OutputMetadataOptions {
        wav_tag_policy: WavTagPolicy::Id3Only,
        id3v2_version: Id3v2VersionPolicy::V23Utf16,
        ogg_metadata_mode: OggMetadataMode::Full,
    };
    let settings = Settings {
        metadata_options: custom_options,
        ..with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3])
    };
    preview(&mut session, settings);

    // Mutating patches while Ready must be ignored and must not leak into the previewed Plan.
    session.apply(Command::ClearMetadataPatches);
    assert_eq!(session.batch_metadata_patch, batch_patch);
    assert_eq!(session.metadata_overrides.get(&id_b), Some(&override_b));

    // Fail the 4th job (b.wav -> MP3, expanded row with a freshly assigned EntryId) to test retry.
    let first_run = run(&mut session, usize::MAX, |index, job| match index {
        3 => Err(failure(
            "output_conflict",
            "commit",
            Some("C:/b.nomayeah.mp3"),
            true,
        )),
        _ => success(job),
    });

    // Jobs 0 & 1 are a.wav (WAV, MP3) -> batch_patch only.
    for job in &first_run.jobs[0..2] {
        let patch = job.job.metadata_patch.as_ref().expect("a.wav patch");
        assert_eq!(patch.album, FieldPatch::Set("Winter EP".to_owned()));
        assert_eq!(patch.artist, FieldPatch::Set("Nayu".to_owned()));
        assert_eq!(patch.title, FieldPatch::Keep);
        assert_eq!(job.job.metadata_options, custom_options);
    }
    // Jobs 2 & 3 are b.wav (WAV, MP3) -> override_b merged over batch_patch.
    for job in &first_run.jobs[2..4] {
        let patch = job.job.metadata_patch.as_ref().expect("b.wav patch");
        assert_eq!(patch.album, FieldPatch::Set("Winter EP".to_owned()));
        assert_eq!(patch.artist, FieldPatch::Set("Guest".to_owned()));
        assert_eq!(patch.title, FieldPatch::Set("Track B".to_owned()));
        assert_eq!(job.job.metadata_options, custom_options);
    }

    // Even if user clears live patches before retrying, RetryFailed reuses the snapshotted patch & options.
    session.apply(Command::ClearMetadataPatches);
    assert!(session.batch_metadata_patch.is_empty());
    assert!(session.metadata_overrides.is_empty());

    let retry_req = only_plan(session.apply(Command::RetryFailed(Settings::default())));
    session.apply(WorkerEvent::Planned(Ok(answer(&retry_req))));
    let retry_run = only_run(session.apply(Command::ProcessAll(Settings::default())));
    assert_eq!(retry_run.jobs.len(), 1);
    let retried_patch = retry_run.jobs[0]
        .job
        .metadata_patch
        .as_ref()
        .expect("retried expanded row must retain its snapshotted patch");
    assert_eq!(retried_patch.album, FieldPatch::Set("Winter EP".to_owned()));
    assert_eq!(retried_patch.artist, FieldPatch::Set("Guest".to_owned()));
    assert_eq!(retried_patch.title, FieldPatch::Set("Track B".to_owned()));
    assert_eq!(retry_run.jobs[0].job.metadata_options, custom_options);

    // Removing a file drops its override, and Reset clears all patches.
    session.apply(WorkerEvent::RunEnded);
    session.apply(Command::SetFileMetadataOverride(
        id_a,
        Some(Box::new(override_b)),
    ));
    session.apply(Command::Remove(id_a));
    assert!(!session.metadata_overrides.contains_key(&id_a));
    session.apply(Command::SetBatchMetadataPatch(Box::new(batch_patch)));
    session.apply(Command::Reset);
    assert!(session.batch_metadata_patch.is_empty());
    assert!(session.metadata_overrides.is_empty());
}

fn mock_snapshot(
    path: &str,
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
) -> crate::metadata::FileMetadataSnapshot {
    use crate::metadata::{
        AudioFormat, AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision,
        TrackMetadata,
    };
    FileMetadataSnapshot {
        path: PathBuf::from(path),
        format: AudioFormat::Wav,
        revision: FileRevision::from_bytes(path.as_bytes(), 0),
        audio_info: AudioStreamInfo {
            sample_rate: Some(48_000),
            channels: Some(2),
            bits_per_sample: Some(16),
            bitrate_kbps: None,
            duration_ms: Some(125_000),
        },
        metadata: TrackMetadata {
            title: title.map(ToOwned::to_owned),
            artist: artist.map(ToOwned::to_owned),
            album: album.map(ToOwned::to_owned),
            track_number: Some(1),
            ..TrackMetadata::default()
        },
        diagnostics: ContainerDiagnostics::default(),
    }
}

/// Quality gate A14 (§7.1, §8.2 #2): initial state without tag edits plans WAV
/// with `metadata_patch == None`, even after input metadata has loaded.
#[test]
fn a14_initial_untouched_wav_plans_with_no_metadata_patch_even_after_input_tags_load() {
    let mut session = Session::default();
    let effects = session.apply(Command::Add(vec![item("C:/song.wav")], Vec::new()));
    assert_eq!(effects.len(), 1);
    let id = match &effects[0] {
        Effect::ReadMetadata(entries) => {
            assert_eq!(entries.len(), 1);
            entries[0].0
        }
        other => panic!("expected Effect::ReadMetadata, got {other:?}"),
    };

    session.apply(WorkerEvent::MetadataRead(vec![(
        id,
        Ok(Box::new(mock_snapshot(
            "C:/song.wav",
            Some("Dawn"),
            Some("Nayu"),
            Some("Winter EP"),
        ))),
    )]));
    let rows = session.track_rows(&Settings::default());
    let resolved = session.resolve_track(&rows[0], &Settings::default());
    assert_eq!(resolved.title.value.as_deref(), Some("Dawn"));
    assert_eq!(resolved.changed_text_field_count(), 0);
    assert!(!resolved.artwork.is_changed());

    preview(&mut session, Settings::default());
    let run_req = only_run(session.apply(Command::ProcessAll(Settings::default())));
    assert_eq!(run_req.jobs.len(), 1);
    assert!(
        run_req.jobs[0].job.metadata_patch.is_none(),
        "untouched WAV must bypass Stage 4 (metadata_patch == None)"
    );
}

/// Quality gate A17 (§7.1, §8.2 #2): typing the exact same value as the input tag
/// produces no change marker, stores no override, and still plans with `metadata_patch == None`.
#[test]
fn a17_entering_same_value_as_input_tag_produces_no_change_and_no_patch() {
    use crate::metadata::{FieldPatch, TagPatch};

    let mut session = queue(&["C:/song.wav"]);
    let id = session.files[0].id;
    session.apply(WorkerEvent::MetadataRead(vec![(
        id,
        Ok(Box::new(mock_snapshot(
            "C:/song.wav",
            Some("Dawn"),
            Some("Nayu"),
            Some("Winter EP"),
        ))),
    )]));

    // 1. Typing the exact input value on the selected track is pruned to no-op.
    let same_title = TagPatch {
        title: FieldPatch::Set("Dawn".to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::ApplyMetadataEdit {
        scope: EditScope::Tracks(vec![id]),
        patch: Box::new(same_title),
    });
    assert!(session.metadata_overrides.is_empty());
    let rows = session.track_rows(&Settings::default());
    let resolved = session.resolve_track(&rows[0], &Settings::default());
    assert!(!resolved.title.is_changed());
    assert_eq!(resolved.changed_text_field_count(), 0);

    // 2. Editing to a new value marks changed; editing back to the input value clears the change!
    let edited_title = TagPatch {
        title: FieldPatch::Set("Dusk".to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::ApplyMetadataEdit {
        scope: EditScope::Tracks(vec![id]),
        patch: Box::new(edited_title),
    });
    let rows = session.track_rows(&Settings::default());
    assert!(session
        .resolve_track(&rows[0], &Settings::default())
        .title
        .is_changed());

    let back_to_input = TagPatch {
        title: FieldPatch::Set("Dawn".to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::ApplyMetadataEdit {
        scope: EditScope::Tracks(vec![id]),
        patch: Box::new(back_to_input),
    });
    assert!(session.metadata_overrides.is_empty());
    let rows = session.track_rows(&Settings::default());
    assert_eq!(
        session
            .resolve_track(&rows[0], &Settings::default())
            .changed_text_field_count(),
        0
    );

    // 3. Batch edit matching the sole track's input value also prunes to None on plan!
    let batch_same = TagPatch {
        artist: FieldPatch::Set("Nayu".to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::ApplyMetadataEdit {
        scope: EditScope::Batch,
        patch: Box::new(batch_same),
    });
    let rows = session.track_rows(&Settings::default());
    let resolved = session.resolve_track(&rows[0], &Settings::default());
    assert!(!resolved.artist.is_changed());

    preview(&mut session, Settings::default());
    let run_req = only_run(session.apply(Command::ProcessAll(Settings::default())));
    assert!(
        run_req.jobs[0].job.metadata_patch.is_none(),
        "no-op batch edit matching input tag must prune to metadata_patch == None"
    );
}

#[test]
fn track_rows_groups_expanded_formats_into_one_row_per_track_and_removes_together() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let settings = with_formats(&[
        OutputFormatKind::Wav,
        OutputFormatKind::Mp3,
        OutputFormatKind::Ogg,
    ]);
    preview(&mut session, settings.clone());
    assert_eq!(
        session.files.len(),
        6,
        "underlying session has 2x3 expanded entries"
    );

    // 1 row = 1 track even in Ready / Running / Done!
    let rows = session.track_rows(&settings);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].formats.len(), 3);
    assert_eq!(rows[1].formats.len(), 3);

    // Run to completion: completed rows are no longer editable (A15)
    run(&mut session, usize::MAX, |_, job| success(job));
    let done_rows = session.track_rows(&settings);
    assert_eq!(done_rows.len(), 2);
    assert!(done_rows.iter().all(|r| r.is_completed && !r.editable));

    // Removing track 0 removes all 3 of its format entries together
    let first_track_id = done_rows[0].id;
    session.apply(Command::Remove(first_track_id));
    assert_eq!(session.files.len(), 3);
    assert_eq!(session.track_rows(&settings).len(), 1);
}

#[test]
fn track_selection_supports_single_toggle_range_all_clear_and_remove_selected() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav", "C:/c.wav"]);
    let ids: Vec<EntryId> = session.files.iter().map(|f| f.id).collect();

    session.apply(Command::SelectOnly(ids[0]));
    assert_eq!(session.selection.len(), 1);
    assert!(session.selection.contains(ids[0]));

    session.apply(Command::SelectRange(ids[2]));
    assert_eq!(session.selection.len(), 3);

    session.apply(Command::ToggleSelect(ids[1]));
    assert_eq!(session.selection.len(), 2);
    assert!(!session.selection.contains(ids[1]));

    session.apply(Command::RemoveSelected);
    assert_eq!(session.files.len(), 1);
    assert_eq!(session.files[0].id, ids[1]);
    assert!(session.selection.is_empty());

    session.apply(Command::SelectAll);
    assert_eq!(session.selection.len(), 1);
    session.apply(Command::ClearSelection);
    assert!(session.selection.is_empty());
}

// ---------------------------------------------------------------------------
// Stage 3: rule layer, conversion-side Undo, output name format (§4.6, §4.9)
// ---------------------------------------------------------------------------

fn load(session: &mut Session, path: &str, title: Option<&str>) {
    let id = session
        .files
        .iter()
        .find(|f| f.source.path.as_deref() == Some(Path::new(path)))
        .map(|f| f.source_id)
        .expect("queued");
    session.apply(WorkerEvent::MetadataRead(vec![(
        id,
        Ok(Box::new(mock_snapshot(path, title, Some("Nayu"), None))),
    )]));
}

fn filename_rule(pattern: &str) -> TagAction {
    TagAction::FilenameToTag {
        pattern: pattern.to_owned(),
        overwrite_existing: true,
    }
}

fn titles(session: &Session) -> Vec<Option<String>> {
    let settings = Settings::default();
    let rows = session.track_rows(&settings);
    rows.iter()
        .map(|row| session.resolve_track(row, &settings).title.value)
        .collect()
}

fn planned_patches(session: &Session) -> Vec<Option<TagPatch>> {
    match &session.phase {
        Phase::Ready(plan) => plan
            .entries
            .iter()
            .map(|e| e.metadata_patch.clone())
            .collect(),
        other => panic!("expected Ready, got {other:?}"),
    }
}

#[test]
fn a_rule_applies_to_tracks_added_later_and_reaches_the_plan() {
    let mut session = queue(&["C:/01_opening.wav", "C:/02_night drive.wav"]);
    load(&mut session, "C:/01_opening.wav", None);
    load(&mut session, "C:/02_night drive.wav", None);

    session.apply(Command::AddRule(filename_rule("%track%_%title%")));
    assert_eq!(
        titles(&session),
        [Some("opening".to_owned()), Some("night drive".to_owned())]
    );
    let rows = session.track_rows(&Settings::default());
    let first = session.resolve_track(&rows[0], &Settings::default());
    assert_eq!(first.title.layer, TagLayer::Rule);

    // Added after the rule: it applies too, and a name that does not fit says why in Japanese.
    session.apply(Command::Add(
        vec![item("C:/03_ending.wav"), item("C:/readme.wav")],
        Vec::new(),
    ));
    load(&mut session, "C:/03_ending.wav", None);
    load(&mut session, "C:/readme.wav", None);
    assert_eq!(titles(&session)[2].as_deref(), Some("ending"));
    assert_eq!(titles(&session)[3], None);
    let readme = session.track_ids()[3];
    assert_eq!(
        session.rule_skip_messages(readme),
        ["ルール「ファイル名 → タグ」: ファイル名が書式に合いません"]
    );

    preview(&mut session, Settings::default());
    let patches = planned_patches(&session);
    assert_eq!(
        patches[0].as_ref().map(|p| p.title.clone()),
        Some(FieldPatch::Set("opening".to_owned()))
    );
    assert_eq!(
        patches[0].as_ref().map(|p| p.track_number.clone()),
        Some(FieldPatch::Keep),
        "the track number from the rule equals the input, so it is pruned"
    );
    assert!(
        patches[3].is_none(),
        "a track the rule skipped keeps the WAV bypass (A14)"
    );
}

#[test]
fn a14_removing_the_only_rule_plans_without_a_patch_again() {
    let mut session = queue(&["C:/01_opening.wav"]);
    load(&mut session, "C:/01_opening.wav", None);
    session.apply(Command::AddRule(filename_rule("%track%_%title%")));
    session.apply(Command::RemoveRule(0));
    assert!(session.rules().is_empty());

    preview(&mut session, Settings::default());
    assert_eq!(planned_patches(&session), [None]);
}

#[test]
fn edits_over_a_rule_compare_against_the_rule_value() {
    let mut session = queue(&["C:/01_opening.wav"]);
    load(&mut session, "C:/01_opening.wav", Some("Old"));
    session.apply(Command::AddRule(filename_rule("%track%_%title%")));
    let id = session.track_ids()[0];
    let set_title = |value: &str| Command::ApplyMetadataEdit {
        scope: EditScope::Tracks(vec![id]),
        patch: Box::new(TagPatch {
            title: FieldPatch::Set(value.to_owned()),
            ..TagPatch::default()
        }),
    };

    // Re-entering the value the rule produced stores nothing (A17 against the layer beneath).
    session.apply(set_title("opening"));
    assert!(session.metadata_overrides.is_empty());

    // Typing the original input value back over the rule is a real override.
    session.apply(set_title("Old"));
    assert_eq!(titles(&session), [Some("Old".to_owned())]);
    let rows = session.track_rows(&Settings::default());
    assert_eq!(
        session
            .resolve_track(&rows[0], &Settings::default())
            .title
            .layer,
        TagLayer::Input
    );

    // Reverting the field returns to the value the rule produces.
    session.apply(Command::RevertMetadataField {
        scope: EditScope::Tracks(vec![id]),
        field: MetadataFieldKey::Title,
    });
    assert_eq!(titles(&session), [Some("opening".to_owned())]);
    assert!(session.metadata_overrides.is_empty());
}

#[test]
fn undo_takes_back_one_field_typed_keystroke_by_keystroke_and_rules() {
    let mut session = queue(&["C:/a.wav"]);
    load(&mut session, "C:/a.wav", None);
    for text in ["W", "Wi", "Win"] {
        session.apply(Command::ApplyMetadataEdit {
            scope: EditScope::Batch,
            patch: Box::new(TagPatch {
                album: FieldPatch::Set(text.to_owned()),
                ..TagPatch::default()
            }),
        });
    }
    assert!(session.can_undo());
    session.apply(Command::Undo);
    assert!(
        session.batch_metadata_patch.album.is_keep(),
        "three keystrokes in one field are one step"
    );
    assert!(!session.can_undo());

    session.apply(Command::Redo);
    assert_eq!(
        session.batch_metadata_patch.album,
        FieldPatch::Set("Win".to_owned())
    );

    session.apply(Command::AddRule(filename_rule("%title%")));
    assert_eq!(titles(&session), [Some("a".to_owned())]);
    session.apply(Command::Undo);
    assert!(session.rules().is_empty());
    assert_eq!(
        titles(&session),
        [None],
        "the rule layer goes with the rule"
    );
    session.apply(Command::Redo);
    assert_eq!(session.rules().len(), 1);

    // A new edit drops the redo history; Undo is unavailable outside Idle.
    session.apply(Command::Undo);
    session.apply(Command::SetOutputNameTemplate(Some(
        "%_filename%".to_owned(),
    )));
    assert!(!session.can_redo());
    preview(&mut session, Settings::default());
    assert!(!session.can_undo());
    session.apply(Command::Undo);
    assert_eq!(session.output_name_template(), Some("%_filename%"));
}

#[test]
fn a_tool_result_is_one_undo_step_across_tracks() {
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    load(&mut session, "C:/a.wav", None);
    load(&mut session, "C:/b.wav", None);
    let ids = session.track_ids();
    let titled = |value: &str| TagPatch {
        title: FieldPatch::Set(value.to_owned()),
        ..TagPatch::default()
    };
    session.apply(Command::ApplyTrackPatches(vec![
        (ids[0], titled("One")),
        (ids[1], titled("Two")),
    ]));
    assert_eq!(
        titles(&session),
        [Some("One".to_owned()), Some("Two".to_owned())]
    );
    session.apply(Command::Undo);
    assert_eq!(titles(&session), [None, None]);
}

#[test]
fn the_output_name_format_renders_stems_and_blocks_tracks_it_cannot_name() {
    let mut session = queue(&["C:/01_opening.wav"]);
    load(&mut session, "C:/01_opening.wav", None);
    session.apply(Command::AddRule(filename_rule("%track%_%title%")));
    session.apply(Command::SetOutputNameTemplate(Some(
        "$num(%track%,2) %title%".to_owned(),
    )));
    let request = preview(&mut session, Settings::default());
    assert_eq!(
        request.batches[0].output_stems,
        Some(vec!["01 opening".to_owned()])
    );
    session.apply(Command::CancelPlan);

    // A track with no title cannot be named by `%title%`: nothing is planned until fixed.
    session.apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
    session.apply(Command::Add(vec![item("C:/x.wav")], Vec::new()));
    load(&mut session, "C:/x.wav", None);
    let x = session.track_ids()[1];
    assert_eq!(
        session.output_name_problems(&Settings::default()),
        [(x, OutputNameError::Empty)]
    );
    assert!(session
        .apply(Command::ProcessAll(Settings::default()))
        .is_empty());
    assert!(matches!(session.phase, Phase::Idle));

    // A format that does not parse never gets in.
    session.apply(Command::SetOutputNameTemplate(Some("$num(".to_owned())));
    assert_eq!(session.output_name_template(), Some("%title%"));
}

#[test]
fn preset_rules_are_checked_and_a_wav_sync_rule_forces_a_wav_rewrite() {
    let mut session = queue(&["C:/a.wav"]);
    load(&mut session, "C:/a.wav", None);
    session.apply(Command::SetRules {
        rules: vec![filename_rule("")],
        output_name_template: None,
    });
    assert!(session.rules().is_empty(), "an empty pattern is rejected");

    session.apply(Command::SetRules {
        rules: vec![TagAction::SyncWavTags],
        output_name_template: None,
    });
    preview(
        &mut session,
        with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]),
    );
    assert_eq!(planned_patches(&session), [Some(TagPatch::default()), None]);
}

#[test]
fn rules_read_blank_tags_when_outputs_do_not_inherit_input_tags() {
    let mut session = queue(&["C:/a.wav"]);
    load(&mut session, "C:/a.wav", None);
    session.apply(Command::AddRule(TagAction::TagToTag {
        target: crate::metadata::TagField::Album,
        format: "%artist%".to_owned(),
        skip_if_empty: true,
    }));
    let album = |session: &Session, settings: &Settings| {
        let rows = session.track_rows(settings);
        session.resolve_track(&rows[0], settings).album.value
    };
    assert_eq!(
        album(&session, &Settings::default()).as_deref(),
        Some("Nayu")
    );

    let mp3_only = Settings {
        copy_metadata: false,
        ..with_formats(&[OutputFormatKind::Mp3])
    };
    session.apply(Command::SetInputTagsInherited(false));
    assert_eq!(
        album(&session, &mp3_only),
        None,
        "no inherited artist, so the rule has nothing to copy"
    );
}

/// B9: the UI keeps whole-queue results (a tool's preview, the confirmation model)
/// while the revision stays; the inherited-tags flag the UI re-sends every frame
/// must not move it unless it changes.
#[test]
fn revision_moves_with_every_input_but_not_with_an_unchanged_inherited_flag() {
    let mut session = queue(&["C:/a.wav"]);
    let start = session.revision();
    session.apply(Command::SetInputTagsInherited(true));
    session.apply(Command::SetInputTagsInherited(true));
    assert_eq!(session.revision(), start, "the flag did not change");

    session.apply(Command::SetInputTagsInherited(false));
    assert_eq!(session.revision(), start + 1, "the flag changed");
    session.apply(Command::SetInputTagsInherited(false));
    assert_eq!(session.revision(), start + 1);

    session.apply(Command::SelectAll);
    assert_eq!(session.revision(), start + 2, "any other input counts");
}

#[test]
fn replan_output_dir_updates_ready_plan_and_keeps_cancel_restore_intact() {
    let mut session = queue(&["C:/in/a.wav", "C:/in/b.wav"]);
    let mut settings = with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]);
    settings.output_dir = None;
    preview(&mut session, settings);

    let custom_dir = PathBuf::from("D:/exports/album");
    let req = only_plan(session.apply(Command::ReplanOutputDir(Some(custom_dir.clone()))));
    assert_eq!(req.output_dir.as_ref(), Some(&custom_dir));
    session.apply(WorkerEvent::Planned(Ok(answer(&req))));

    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.settings.output_dir.as_ref(), Some(&custom_dir));
            assert_eq!(plan.entries.len(), 4);
            for entry in &plan.entries {
                assert_eq!(entry.output.parent(), Some(custom_dir.as_path()));
            }
        }
        other => panic!("expected Ready after replan, got {other:?}"),
    }
    assert_eq!(
        session
            .last_run_settings
            .as_ref()
            .and_then(|s| s.output_dir.as_ref()),
        Some(&custom_dir)
    );

    // Same folder is a no-op.
    assert!(session
        .apply(Command::ReplanOutputDir(Some(custom_dir)))
        .is_empty());

    // Resetting back to None replans next to each input file.
    let reset_req = only_plan(session.apply(Command::ReplanOutputDir(None)));
    assert_eq!(reset_req.output_dir, None);
    session.apply(WorkerEvent::Planned(Ok(answer(&reset_req))));
    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.settings.output_dir, None);
            assert_eq!(
                plan.entries[0].output,
                PathBuf::from("C:/in/a.nomayeah.wav")
            );
        }
        other => panic!("expected Ready after reset replan, got {other:?}"),
    }

    // CancelPlan still restores the original pre-expansion 2-row queue.
    session.apply(Command::CancelPlan);
    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(session.files.len(), 2);
    assert!(session.files.iter().all(|f| f.output_format.is_none()));
}

#[test]
fn replan_output_dir_rolls_back_to_previous_ready_plan_on_error_or_stop() {
    let mut session = queue(&["C:/in/a.wav"]);
    preview(&mut session, Settings::default());

    let bad_dir = PathBuf::from("Z:/too_deep");
    let _req = only_plan(session.apply(Command::ReplanOutputDir(Some(bad_dir.clone()))));
    let plan_err = ProcessingError {
        code: "invalid_path",
        stage: "planning",
        path: Some(bad_dir),
        detail: "planned output path exceeds 240 UTF-16 units".to_owned(),
        retryable: false,
    };
    session.apply(WorkerEvent::Planned(Err(plan_err)));

    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.settings.output_dir, None);
            assert_eq!(
                plan.entries[0].output,
                PathBuf::from("C:/in/a.nomayeah.wav")
            );
        }
        other => panic!("expected previous Ready plan restored on error, got {other:?}"),
    }
    assert!(matches!(session.files[0].status, Status::Queued));
    assert_eq!(
        session.take_last_plan_error().map(|e| e.code),
        Some("invalid_path")
    );
    assert!(session.take_last_plan_error().is_none());

    // Stop during replan also restores the previous Ready plan cleanly.
    let stop_req =
        only_plan(session.apply(Command::ReplanOutputDir(Some(PathBuf::from("D:/exports")))));
    let _ = session.apply(Command::Stop);
    session.apply(WorkerEvent::Planned(Ok(answer(&stop_req))));
    match &session.phase {
        Phase::Ready(plan) => assert_eq!(plan.settings.output_dir, None),
        other => panic!("expected previous Ready plan restored on stop, got {other:?}"),
    }
}

#[test]
fn retry_failed_reuses_and_can_replan_output_dir() {
    let mut session = queue(&["C:/in/a.wav", "C:/in/b.wav"]);
    let dir_a = PathBuf::from("D:/out_a");
    let dir_b = PathBuf::from("D:/out_b");
    let settings = Settings {
        output_dir: Some(dir_a.clone()),
        ..Settings::default()
    };
    preview(&mut session, settings.clone());
    let run_req = only_run(session.apply(Command::ProcessAll(settings.clone())));
    let first_id = run_req.jobs[0].id;
    let second_id = run_req.jobs[1].id;
    session.apply(WorkerEvent::ItemStarted(first_id));
    session.apply(WorkerEvent::ItemFinished(
        first_id,
        Ok(report("C:/in/a.wav", "D:/out_a/a.nomayeah.wav")),
    ));
    session.apply(WorkerEvent::ItemStarted(second_id));
    session.apply(WorkerEvent::ItemFinished(
        second_id,
        Err(ProcessingError {
            code: "output_exists",
            stage: "write",
            path: Some(PathBuf::from("D:/out_a/b.nomayeah.wav")),
            detail: "exists".to_owned(),
            retryable: true,
        }),
    ));
    session.apply(WorkerEvent::RunEnded);

    // Retry with the same live output_dir keeps dir_a.
    let retry_req = only_plan(session.apply(Command::RetryFailed(settings)));
    assert_eq!(retry_req.output_dir.as_ref(), Some(&dir_a));
    session.apply(WorkerEvent::Planned(Ok(answer(&retry_req))));

    // Replan on the retry confirmation screen moves only the failed target into dir_b.
    let replan_req = only_plan(session.apply(Command::ReplanOutputDir(Some(dir_b.clone()))));
    assert_eq!(replan_req.output_dir.as_ref(), Some(&dir_b));
    assert_eq!(
        replan_req.batches[0].inputs,
        vec![PathBuf::from("C:/in/b.wav")]
    );
    session.apply(WorkerEvent::Planned(Ok(answer(&replan_req))));
    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.entries.len(), 1);
            assert_eq!(plan.entries[0].output, dir_b.join("b.nomayeah.wav"));
        }
        other => panic!("expected Ready after retry replan, got {other:?}"),
    }
}

#[test]
fn repro_must_fix_2_retry_failed_uses_current_output_dir_including_reset_while_keeping_snapshot() {
    let mut session = queue(&["C:/in/a.wav", "C:/in/b.wav"]);
    let dir_a = PathBuf::from("D:/locked_a");
    let dir_b = PathBuf::from("D:/writable_b");
    let initial = Settings {
        formats: FormatSet::only(OutputFormatKind::Mp3),
        head_ms: SilenceMs::new(500),
        output_dir: Some(dir_a.clone()),
        ..Settings::default()
    };
    preview(&mut session, initial.clone());
    let run_req = only_run(session.apply(Command::ProcessAll(initial)));
    let first_id = run_req.jobs[0].id;
    let second_id = run_req.jobs[1].id;
    session.apply(WorkerEvent::ItemStarted(first_id));
    session.apply(WorkerEvent::ItemFinished(
        first_id,
        Ok(report("C:/in/a.wav", "D:/locked_a/a.nomayeah.mp3")),
    ));
    session.apply(WorkerEvent::ItemStarted(second_id));
    session.apply(WorkerEvent::ItemFinished(
        second_id,
        Err(ProcessingError {
            code: "io_error",
            stage: "prepare",
            path: Some(dir_a),
            detail: "access denied".to_owned(),
            retryable: true,
        }),
    ));
    session.apply(WorkerEvent::RunEnded);

    // User switches destination to `dir_b` on the track sheet (and also tweaks head_ms).
    // Retry must adopt `dir_b` while keeping the previous run's format & head_ms snapshot.
    let live_with_b = Settings {
        formats: FormatSet::only(OutputFormatKind::Flac),
        head_ms: SilenceMs::new(9_000),
        output_dir: Some(dir_b.clone()),
        ..Settings::default()
    };
    let retry_req_b = only_plan(session.apply(Command::RetryFailed(live_with_b.clone())));
    assert_eq!(
        retry_req_b.output_dir.as_ref(),
        Some(&dir_b),
        "RetryFailed must plan into the newly chosen live output_dir"
    );
    assert_eq!(retry_req_b.batches.len(), 1);
    assert_eq!(retry_req_b.batches[0].format, OutputFormatKind::Mp3);
    session.apply(WorkerEvent::Planned(Ok(answer(&retry_req_b))));
    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.settings.output_dir.as_ref(), Some(&dir_b));
            assert_eq!(plan.settings.head_ms.get(), 500);
            assert_eq!(plan.entries.len(), 1);
            assert_eq!(plan.entries[0].output, dir_b.join("b.nomayeah.mp3"));
        }
        other => panic!("expected Ready targeting dir_b, got {other:?}"),
    }

    // Back to sheet, user clicks 「入力と同じに戻す」 (`output_dir = None`), then retries again.
    session.apply(Command::CancelPlan);
    let live_default = Settings {
        head_ms: SilenceMs::new(9_000),
        output_dir: None,
        ..Settings::default()
    };
    let retry_req_default = only_plan(session.apply(Command::RetryFailed(live_default)));
    assert_eq!(
        retry_req_default.output_dir, None,
        "RetryFailed must honor resetting output_dir back to default (None)"
    );
    session.apply(WorkerEvent::Planned(Ok(answer(&retry_req_default))));
    match &session.phase {
        Phase::Ready(plan) => {
            assert_eq!(plan.settings.output_dir, None);
            assert_eq!(plan.settings.head_ms.get(), 500);
            assert_eq!(plan.entries.len(), 1);
            assert_eq!(
                plan.entries[0].output,
                PathBuf::from("C:/in/b.nomayeah.mp3")
            );
        }
        other => panic!("expected Ready targeting input folder, got {other:?}"),
    }
}

#[test]
fn begin_plan_auto_start_transitions_directly_to_running_and_handles_errors_and_stop() {
    // 1. Clean direct plan immediately transitions to Running and emits Effect::Run.
    let mut session = queue(&["C:/a.wav", "C:/b.wav"]);
    let settings = Settings {
        head_ms: SilenceMs::new(250),
        tail_ms: SilenceMs::new(500),
        formats: FormatSet::only(OutputFormatKind::Wav).with(OutputFormatKind::Mp3),
        ..Settings::default()
    };
    let plan_req = only_plan(session.apply(Command::BeginPlan {
        settings: settings.clone(),
        auto_start: true,
    }));
    assert!(matches!(session.phase, Phase::Planning { .. }));

    let run_req = only_run(session.apply(WorkerEvent::Planned(Ok(answer(&plan_req)))));
    assert!(matches!(session.phase, Phase::Running { .. }));
    assert_eq!(run_req.jobs.len(), 4);
    assert_eq!(run_req.jobs[0].job.normalize.unwrap().head_ms, 250);
    assert_eq!(run_req.jobs[0].job.normalize.unwrap().tail_ms, 500);
    assert_eq!(
        session.last_run_settings.as_ref().unwrap().head_ms.get(),
        250
    );

    // 2. Planning error under auto_start returns to Idle, marks rows failed, and records last_plan_error.
    let mut session = queue(&["C:/locked/a.wav"]);
    let _ = only_plan(session.apply(Command::BeginPlan {
        settings: Settings::default(),
        auto_start: true,
    }));
    let effects = session.apply(WorkerEvent::Planned(Err(failure(
        "permission_denied",
        "planning",
        Some("C:/locked"),
        true,
    ))));
    assert!(effects.is_empty());
    assert!(matches!(session.phase, Phase::Idle));
    assert_eq!(statuses(&session), ["failed"]);
    assert!(session.take_last_plan_error().is_some());

    // 3. Stop during direct planning discards the plan without starting a run.
    let mut session = queue(&["C:/a.wav"]);
    let plan_req = only_plan(session.apply(Command::BeginPlan {
        settings: Settings::default(),
        auto_start: true,
    }));
    session.apply(Command::Stop);
    let effects = session.apply(WorkerEvent::Planned(Ok(answer(&plan_req))));
    assert!(effects.is_empty());
    assert!(matches!(session.phase, Phase::Idle));

    // 4. RetryFailedDirect snapshots previous settings with live output_dir and starts immediately.
    let mut session = queue(&["C:/in/a.wav", "C:/in/b.wav"]);
    let initial = Settings {
        head_ms: SilenceMs::new(250),
        formats: FormatSet::only(OutputFormatKind::Mp3),
        ..Settings::default()
    };
    preview(&mut session, initial);
    run(&mut session, usize::MAX, |index, job| match index {
        0 => success(job),
        _ => Err(failure("io_error", "commit", Some("C:/in/b.mp3"), true)),
    });
    let dir_b = PathBuf::from("D:/Exports/B");
    let retry_req = only_plan(session.apply(Command::RetryFailedDirect(Settings {
        head_ms: SilenceMs::new(9_000),
        output_dir: Some(dir_b.clone()),
        ..Settings::default()
    })));
    assert_eq!(retry_req.output_dir.as_ref(), Some(&dir_b));
    let retry_run = only_run(session.apply(WorkerEvent::Planned(Ok(answer(&retry_req)))));
    assert!(matches!(session.phase, Phase::Running { .. }));
    assert_eq!(retry_run.jobs.len(), 1);
    assert_eq!(retry_run.jobs[0].job.normalize.unwrap().head_ms, 250);
    assert_eq!(retry_run.jobs[0].job.output, dir_b.join("b.nomayeah.mp3"));
}

#[test]
fn track_row_silence_result_preserves_per_run_targets_and_four_states() {
    let mut session = queue(&["C:/in/trim.wav", "C:/in/pad.wav", "C:/in/same.wav"]);
    let run1 = Settings {
        head_ms: SilenceMs::new(500),
        tail_ms: SilenceMs::new(1000),
        normalize_enabled: true,
        ..Settings::default()
    };
    preview(&mut session, run1.clone());
    run(&mut session, usize::MAX, |index, job| {
        let mut rep = report(
            &job.job.input.display().to_string(),
            &job.job.output.display().to_string(),
        );
        match index {
            0 => {
                rep.original_duration_ms = 22_000;
                rep.resulting_duration_ms = 3_600;
                rep.detected_head_silence_ms = Some(1_400);
                rep.detected_tail_silence_ms = Some(18_500);
                rep.fade_out_applied = Some(false);
            }
            1 => {
                rep.original_duration_ms = 2_120;
                rep.resulting_duration_ms = 3_500;
                rep.detected_head_silence_ms = Some(0);
                rep.detected_tail_silence_ms = Some(120);
                rep.fade_out_applied = Some(true);
            }
            _ => {
                rep.original_duration_ms = 3_500;
                rep.resulting_duration_ms = 3_500;
                rep.detected_head_silence_ms = Some(500);
                rep.detected_tail_silence_ms = Some(1_000);
                rep.fade_out_applied = Some(false);
            }
        }
        Ok(rep)
    });

    // Add a 4th track and run with normalization disabled + different target values;
    // tracks 0..3 must retain their own 500/1000 ms targets even after run 2 overwrites `last_run_settings`.
    session.apply(Command::Add(vec![item("C:/in/off.wav")], Vec::new()));
    let run2 = Settings {
        head_ms: SilenceMs::new(250),
        tail_ms: SilenceMs::new(500),
        normalize_enabled: false,
        ..Settings::default()
    };
    preview(&mut session, run2.clone());
    run(&mut session, usize::MAX, |_index, job| {
        let mut rep = report(
            &job.job.input.display().to_string(),
            &job.job.output.display().to_string(),
        );
        rep.original_duration_ms = 4_000;
        rep.resulting_duration_ms = 4_000;
        rep.normalize_applied = false;
        rep.detected_head_silence_ms = None;
        rep.detected_tail_silence_ms = None;
        rep.fade_out_applied = None;
        Ok(rep)
    });

    let rows = session.track_rows(&run2);
    assert_eq!(rows.len(), 4);

    let r0 = rows[0]
        .silence_result(session.last_run_settings.as_ref())
        .expect("trim silence result");
    assert_eq!(r0.original_duration_ms, 22_000);
    assert_eq!(r0.resulting_duration_ms, 3_600);
    assert_eq!(
        r0.outcome,
        SilenceOutcome::Normalized {
            head: SilenceEdgeResult {
                detected_ms: 1_400,
                target_ms: 500,
            },
            tail: SilenceEdgeResult {
                detected_ms: 18_500,
                target_ms: 1_000,
            },
            fade_out_applied: false,
        }
    );
    if let SilenceOutcome::Normalized { head, tail, .. } = r0.outcome {
        assert_eq!(head.kind(), SilenceChangeKind::Trimmed);
        assert_eq!(tail.kind(), SilenceChangeKind::Trimmed);
    }

    let r1 = rows[1]
        .silence_result(session.last_run_settings.as_ref())
        .expect("pad silence result");
    assert_eq!(
        r1.outcome,
        SilenceOutcome::Normalized {
            head: SilenceEdgeResult {
                detected_ms: 0,
                target_ms: 500,
            },
            tail: SilenceEdgeResult {
                detected_ms: 120,
                target_ms: 1_000,
            },
            fade_out_applied: true,
        }
    );
    if let SilenceOutcome::Normalized { head, tail, .. } = r1.outcome {
        assert_eq!(head.kind(), SilenceChangeKind::Padded);
        assert_eq!(tail.kind(), SilenceChangeKind::Padded);
    }

    let r2 = rows[2]
        .silence_result(session.last_run_settings.as_ref())
        .expect("same silence result");
    if let SilenceOutcome::Normalized { head, tail, .. } = r2.outcome {
        assert_eq!(head.kind(), SilenceChangeKind::Unchanged);
        assert_eq!(tail.kind(), SilenceChangeKind::Unchanged);
    } else {
        panic!("expected Normalized outcome");
    }

    let r3 = rows[3]
        .silence_result(session.last_run_settings.as_ref())
        .expect("skipped silence result");
    assert_eq!(r3.outcome, SilenceOutcome::Skipped);
}

#[test]
fn requeue_track_and_requeue_all_collapse_expanded_rows_and_preserve_selection_errors() {
    let mut session = queue(&["C:/in/a.wav", "C:/in/b.wav"]);
    session.apply(Command::Add(
        Vec::new(),
        vec![InputIssue {
            name: "bad.txt".to_owned(),
            error: failure("unsupported_extension", "selection", None, false),
        }],
    ));
    let ids = session.track_ids();
    assert_eq!(ids.len(), 3);

    let settings = with_formats(&[OutputFormatKind::Wav, OutputFormatKind::Mp3]);
    preview(&mut session, settings.clone());
    run(&mut session, usize::MAX, |_index, job| success(job));
    assert!(!session.can_plan());
    assert!(session.last_summary.is_some());
    assert_eq!(session.files.len(), 5); // 2 formats x 2 tracks + 1 selection error

    // Requeue a single track -> collapses its 2 expanded rows back into 1 Queued row.
    session.apply(Command::RequeueTrack(ids[0]));
    assert!(session.can_plan());
    assert!(session.last_summary.is_some()); // track B is still completed
    let rows = session.track_rows(&settings);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].editable);
    assert!(!rows[0].can_requeue());
    assert!(rows[0]
        .silence_result(session.last_run_settings.as_ref())
        .is_none());
    assert!(rows[1].is_completed);
    assert!(rows[1].can_requeue());
    assert!(rows[2].is_selection_error());
    assert!(!rows[2].can_requeue());

    // RequeueAllCompleted collapses remaining finished tracks, clears last_summary, keeps selection error.
    session.apply(Command::RequeueAllCompleted);
    assert!(session.can_plan());
    assert!(session.last_summary.is_none());
    let rows = session.track_rows(&settings);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].editable);
    assert!(rows[1].editable);
    assert!(rows[2].is_selection_error());
    assert_eq!(session.files.len(), 3);
}

#[test]
fn output_dir_plan_error_marks_failure_retryable_while_missing_input_stays_non_retryable() {
    let custom_dir = PathBuf::from("D:/Exports/OutTarget");
    assert!(super::is_output_dir_plan_error(
        Some(custom_dir.as_path()),
        &failure(
            "invalid_path",
            "planning",
            Some("D:/Exports/OutTarget"),
            false,
        ),
    ));
    assert!(super::is_output_dir_plan_error(
        Some(custom_dir.as_path()),
        &failure("output_dir_not_writable", "planning", None, true),
    ));
    assert!(!super::is_output_dir_plan_error(
        Some(custom_dir.as_path()),
        &failure("invalid_path", "planning", Some("C:/in/missing.wav"), false),
    ));
    assert!(!super::is_output_dir_plan_error(
        None,
        &failure("invalid_path", "planning", Some("C:/in/missing.wav"), false),
    ));

    // Custom output dir replaced by a file (InvalidPath with retryable=false) becomes retryable
    // so the user can change/reset output_dir and click 「失敗した曲だけ再変換」.
    let mut session = queue(&["C:/in/sample.wav"]);
    let settings = Settings {
        output_dir: Some(custom_dir.clone()),
        ..Settings::default()
    };
    let _ = only_plan(session.apply(Command::BeginPlan {
        settings: settings.clone(),
        auto_start: true,
    }));
    let effects = session.apply(WorkerEvent::Planned(Err(failure(
        "invalid_path",
        "planning",
        Some("D:/Exports/OutTarget"),
        false,
    ))));
    assert!(effects.is_empty());
    assert!(matches!(session.phase, Phase::Idle));
    assert!(
        session.can_retry(),
        "output-dir planning error must become retryable"
    );
    let plan_err = session.take_last_plan_error().expect("last plan error");
    assert!(plan_err.retryable);
    assert!(super::is_output_dir_plan_error(
        Some(custom_dir.as_path()),
        &plan_err
    ));

    // Switching output_dir back to input folder (None) and invoking RetryFailedDirect plans cleanly.
    let retry_req = only_plan(session.apply(Command::RetryFailedDirect(Settings {
        output_dir: None,
        ..settings
    })));
    assert_eq!(retry_req.output_dir, None);
    let total_retry_inputs: usize = retry_req.batches.iter().map(|b| b.inputs.len()).sum();
    assert_eq!(total_retry_inputs, 1);

    // Missing input WAV with no custom output_dir stays non-retryable.
    let mut missing = queue(&["C:/in/missing.wav"]);
    let _ = only_plan(missing.apply(Command::BeginPlan {
        settings: Settings::default(),
        auto_start: true,
    }));
    missing.apply(WorkerEvent::Planned(Err(failure(
        "invalid_path",
        "planning",
        Some("C:/in/missing.wav"),
        false,
    ))));
    assert!(
        !missing.can_retry(),
        "missing input WAV must remain non-retryable"
    );
}

#[test]
fn mid_run_stop_sets_stopped_summary_and_counts_partially_completed_track_remaining_formats() {
    let mut session = queue(&["C:/in/long1.wav", "C:/in/long2.wav", "C:/in/long3.wav"]);
    let mut settings = Settings::default();
    for fmt in OutputFormatKind::ALL {
        settings.formats = settings.formats.with(fmt);
    }

    // Start direct run for 3 tracks × 4 formats = 12 entries.
    let plan_req = only_plan(session.apply(Command::BeginPlan {
        settings: settings.clone(),
        auto_start: true,
    }));
    let run_req = only_run(session.apply(WorkerEvent::Planned(Ok(answer(&plan_req)))));
    assert_eq!(run_req.jobs.len(), 12);

    // Finish long1.wav's first 3 formats (WAV, MP3, OGG), leaving long1.wav FLAC + long2/long3 queued.
    let mut long1_jobs: Vec<_> = run_req
        .jobs
        .iter()
        .filter(|j| j.job.input == Path::new("C:/in/long1.wav"))
        .collect();
    assert_eq!(long1_jobs.len(), 4);
    for job in long1_jobs.drain(..3) {
        session.apply(WorkerEvent::ItemStarted(job.id));
        session.apply(WorkerEvent::ItemFinished(job.id, success(job)));
    }
    session.apply(Command::Stop);
    session.apply(WorkerEvent::RunEnded);

    let summary = session
        .last_summary
        .as_ref()
        .expect("stopped summary must be present");
    assert!(
        summary.stopped,
        "mid-run stop with remaining items must set stopped=true"
    );
    assert_eq!(summary.succeeded, 3);
    assert_eq!(summary.failed, 0);
    assert!(session.can_plan());

    // TrackRow::queued_format_count() must include long1's remaining 1 FLAC alongside long2(4) + long3(4).
    let rows = session.track_rows(&settings);
    assert_eq!(rows.len(), 3);
    assert!(
        !rows[0].editable,
        "partially completed track is not editable"
    );
    assert_eq!(rows[0].queued_format_count(), 1);
    assert_eq!(rows[1].queued_format_count(), 4);
    assert_eq!(rows[2].queued_format_count(), 4);
    let pending_tracks = rows.iter().filter(|r| r.queued_format_count() > 0).count();
    let pending_files: usize = rows.iter().map(|r| r.queued_format_count()).sum();
    assert_eq!(pending_tracks, 3);
    assert_eq!(pending_files, 9);

    // Resuming plans ONLY the remaining 9 files and clears stopped=false once all 12 complete.
    let resume_plan = only_plan(session.apply(Command::BeginPlan {
        settings: settings.clone(),
        auto_start: true,
    }));
    let total_resume_inputs: usize = resume_plan.batches.iter().map(|b| b.inputs.len()).sum();
    assert_eq!(total_resume_inputs, 9);
    let resume_run = only_run(session.apply(WorkerEvent::Planned(Ok(answer(&resume_plan)))));
    assert_eq!(resume_run.jobs.len(), 9);
    for job in &resume_run.jobs {
        session.apply(WorkerEvent::ItemStarted(job.id));
        session.apply(WorkerEvent::ItemFinished(job.id, success(job)));
    }
    session.apply(WorkerEvent::RunEnded);

    let done = session.last_summary.as_ref().expect("done summary");
    assert!(!done.stopped);
    assert_eq!(done.succeeded, 12);
    assert_eq!(done.failed, 0);
    assert!(!session.can_plan());
}
