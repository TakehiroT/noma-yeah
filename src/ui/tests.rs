//! What a user sees and can do in the window, ported from the Vitest suites
//! (`App`, `SettingsPanel`, `AdvancedSettings`, `RadioGroup`, `FileList`,
//! `ProgressStatus`, `RunSummary`, `DropZone`, `useSafeClose`).
//!
//! Widgets are found by their Japanese accessible names. Queue phases that a
//! test needs to hold still are set up by feeding the session reducer
//! directly, the same events the worker would send; user actions always go
//! through the widgets.

use std::path::{Path, PathBuf};

use egui::accesskit::{Action, ActionRequest, Role, Toggled};
use egui::{vec2, Key, ViewportCommand, ViewportEvent, ViewportId};
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use egui_kittest::Harness;

use super::ConvertNotice;
use crate::error::ProcessingError;
use crate::pipeline::{ConvertAudioReport, OggSummary, OutputFormatKind, PlannedOutput};
use crate::selection::{InputIssue, WavItem};
use crate::session::{
    Command, Effect, EntryId, Phase, PlanRequest, PlannedBatch, Settings, Status, WorkerEvent,
};

type App<'a> = Harness<'a, super::App>;

fn harness() -> App<'static> {
    sized(960.0, 1600.0)
}

fn sized(width: f32, height: f32) -> App<'static> {
    Harness::builder()
        .with_size(vec2(width, height))
        .build_eframe(|cc| super::App::new(cc))
}

fn item(name: &str) -> WavItem {
    WavItem {
        path: PathBuf::from(format!("C:/audio/{name}")),
        name: name.to_owned(),
        size: 2048,
    }
}

/// Queues rows without touching the worker, as `Command::Add` from a drop would.
fn queue(h: &mut App<'_>, names: &[&str]) {
    let items = names.iter().map(|name| item(name)).collect();
    h.state_mut().session.apply(Command::Add(items, Vec::new()));
    h.run();
}

fn settings(h: &App<'_>) -> Settings {
    h.state().settings.clone()
}

/// Starts planning and keeps the request; the worker never sees it.
fn start_planning(h: &mut App<'_>) -> PlanRequest {
    let settings = settings(h);
    match h
        .state_mut()
        .session
        .apply(Command::ProcessAll(settings))
        .pop()
    {
        Some(Effect::Plan(request)) => request,
        other => panic!("expected a plan, got {other:?}"),
    }
}

fn answer(request: &PlanRequest) -> Vec<PlannedBatch> {
    request
        .batches
        .iter()
        .map(|batch| {
            let snapshots: Vec<crate::metadata::FileMetadataSnapshot> = batch
                .inputs
                .iter()
                .enumerate()
                .map(|(idx, input)| match batch.snapshots.get(idx) {
                    Some(crate::session::InputMetadata::Loaded(snap)) => (**snap).clone(),
                    _ => crate::metadata::FileMetadataSnapshot {
                        path: input.clone(),
                        format: crate::metadata::AudioFormat::Wav,
                        revision: crate::metadata::FileRevision::from_bytes(&[], 0),
                        audio_info: crate::metadata::AudioStreamInfo::default(),
                        metadata: crate::metadata::TrackMetadata::default(),
                        diagnostics: crate::metadata::ContainerDiagnostics::default(),
                    },
                })
                .collect();
            let mut metadata = crate::pipeline::plan_conversion_metadata_from_snapshots(
                &snapshots,
                batch.format,
                request.copy_metadata,
                request.keep_c2pa,
                &[],
                None,
                &batch.metadata_patches,
                &request.metadata_options,
            )
            .unwrap_or_default();
            for (idx, item) in metadata.iter_mut().enumerate() {
                if matches!(
                    batch.snapshots.get(idx),
                    Some(crate::session::InputMetadata::Failed(_))
                ) {
                    let notice = "入力タグを読めませんでした（変換はそのまま行えます）".to_owned();
                    item.warnings.push(notice.clone());
                    item.diff.warnings.push(notice);
                }
            }
            PlannedBatch {
                format: batch.format,
                outputs: batch
                    .inputs
                    .iter()
                    .map(|input| {
                        let out_name =
                            input.with_extension(format!("nomayeah.{}", batch.format.extension()));
                        let output = match &request.output_dir {
                            Some(dir) => dir.join(out_name.file_name().unwrap_or_default()),
                            None => out_name,
                        };
                        PlannedOutput {
                            input: input.clone(),
                            output,
                        }
                    })
                    .collect(),
                metadata,
            }
        })
        .collect()
}

fn to_ready(h: &mut App<'_>) {
    let request = start_planning(h);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(answer(&request))));
    h.run();
}

/// Ready, then running, with the worker's part played by the test.
fn to_running(h: &mut App<'_>) -> Vec<EntryId> {
    to_ready(h);
    let settings = settings(h);
    let effects = h.state_mut().session.apply(Command::ProcessAll(settings));
    let Some(Effect::Run(request)) = effects.into_iter().next() else {
        panic!("expected a run");
    };
    h.run();
    request.jobs.iter().map(|job| job.id).collect()
}

fn report(output: &str) -> ConvertAudioReport {
    ConvertAudioReport {
        output_size_bytes: 1024,
        ogg: None,
        input_path: "C:/audio/in.wav".to_owned(),
        output_path: output.to_owned(),
        original_duration_ms: 6_000,
        resulting_duration_ms: 5_500,
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 16,
        preserved_chunks: Vec::new(),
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
        detected_head_silence_ms: Some(0),
        detected_tail_silence_ms: Some(0),
        fade_out_applied: None,
        fade_out_detect_rms_dbfs: None,
    }
}

fn failure(detail: &str, retryable: bool) -> ProcessingError {
    ProcessingError {
        code: "output_conflict",
        stage: "commit",
        path: Some(PathBuf::from("C:/audio/out.wav")),
        detail: detail.to_owned(),
        retryable,
    }
}

fn finish(h: &mut App<'_>, id: EntryId, result: Result<ConvertAudioReport, ProcessingError>) {
    let session = &mut h.state_mut().session;
    session.apply(WorkerEvent::ItemStarted(id));
    session.apply(WorkerEvent::ItemFinished(id, result));
}

fn end_run(h: &mut App<'_>) {
    h.state_mut().session.apply(WorkerEvent::RunEnded);
    h.run();
}

fn checkbox<'t>(h: &'t App<'_>, name: &'t str) -> egui_kittest::Node<'t> {
    h.get_by_role_and_label(Role::CheckBox, name)
}

fn is_checked(h: &App<'_>, name: &str) -> bool {
    checkbox(h, name).accesskit_node().toggled() == Some(Toggled::True)
}

fn is_disabled(h: &App<'_>, name: &str) -> bool {
    h.get_by_label(name).accesskit_node().is_disabled()
}

/// Track rows of the sheet; the header row is a row too (§6.4).
fn sheet_rows(h: &App<'_>) -> usize {
    h.get_all_by_role(Role::Row)
        .filter(|node| {
            node.accesskit_node().label().as_deref() != Some(super::queue::HEADER_ROW_LABEL)
        })
        .count()
}

fn shows(h: &App<'_>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// An inspector line that holds `key` and its `value` and nothing else (C8).
fn shows_row(h: &App<'_>, key: &str, value: &str) -> bool {
    let rows = |text: &str| -> Vec<f32> {
        h.query_all_by_label(text)
            .map(|node| node.rect().center().y)
            .collect()
    };
    let values = rows(value);
    rows(key)
        .iter()
        .any(|k| values.iter().any(|v| (k - v).abs() < 2.0))
}

fn open_advanced(h: &mut App<'_>) {
    h.get_by_label("詳細設定…").click();
    h.run();
}

fn check(h: &mut App<'_>, name: &str) {
    checkbox(h, name).click();
    h.run();
}

/// Switches Convert workspace into TagAdjust mode (expanded tag columns + inspector + tools).
fn enter_tag_adjust(h: &mut App<'_>) {
    h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
    h.run();
    h.run();
}

/// Opens the right-hand conversion output detail drawer for a completed row in ConvertFocus.
fn open_detail_row(h: &mut App<'_>, name: &str) {
    h.get_by_role_and_label(Role::Cell, name).click();
    h.run();
    h.run();
}

// --- layout -----------------------------------------------------------------

#[test]
fn an_empty_window_offers_the_silence_ruler_prompt_and_disabled_primary_action() {
    let h = harness();

    assert!(shows(&h, "ここに WAV ファイルをドロップ"));
    assert!(!is_disabled(&h, "WAV ファイルを選ぶ"));
    assert!(shows(
        &h,
        "処理はこの PC の中だけで行います。元のファイルは変更しません。"
    ));
    // C6: No centered slogan; C10: no permanent footer duplicate wording.
    assert!(!shows(&h, "音声素材を、使いやすく。"));
    assert!(!shows(&h, "軽量化には OGG にチェック"));
    assert!(is_disabled(&h, "変換を開始"));
    assert!(h.query_by_label("出力内容を確認…").is_none());
    assert!(!shows(&h, "処理中 "));
    assert!(!shows(&h, "変換しました"));
}

#[test]
fn the_window_keeps_export_strip_track_sheet_and_primary_button_in_view_at_the_minimum_size() {
    let mut h = sized(720.0, 560.0);
    queue(&mut h, &["a.wav"]);

    let settings = h.get_by_label("無音・詳細を設定…").rect();
    let process = h.get_by_label("変換を開始").rect();
    assert!(
        settings.bottom() < process.top(),
        "narrow settings bar sits above the execution bar"
    );
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 560.0));
    assert!(screen.contains_rect(process), "{process:?} is off screen");
}

#[test]
fn tab_walks_the_controls_in_visual_order() {
    // Wide 2-pane ConvertFocus: Left Settings Panel -> Right Sheet -> Bottom Execution Bar.
    let mut h = sized(1120.0, 1600.0);
    queue(&mut h, &["a.wav"]);

    let mut order = Vec::new();
    for _ in 0..55 {
        h.key_press(Key::Tab);
        h.run();
        let focused = h
            .root()
            .children_recursive()
            .find(|node| node.accesskit_node().is_focused());
        if let Some(label) = focused.and_then(|node| node.accesskit_node().label()) {
            order.push(label);
        }
    }
    let position = |name: &str| {
        order
            .iter()
            .position(|label| label == name)
            .unwrap_or_else(|| panic!("{name} never got focus: {order:?}"))
    };
    let expected = [
        "標準 (WAV)",
        "無音正規化を適用",
        "冒頭の無音",
        "末尾の無音",
        "冒頭の無音 (ms)",
        "末尾の無音 (ms)",
        "短め 250/500",
        "MP3",
        "詳細設定…",
        "出力先フォルダーを変更",
        "WAV を追加",
        "変換を開始",
    ];
    let positions: Vec<usize> = expected.iter().map(|name| position(name)).collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{order:?}"
    );
}

// --- output formats -----------------------------------------------------------

#[test]
fn wav_is_the_default_and_the_last_checked_format_cannot_be_unchecked() {
    let mut h = harness();
    assert!(is_checked(&h, "WAV"));
    assert!(checkbox(&h, "WAV").accesskit_node().is_disabled());
    assert!(!is_checked(&h, "MP3"));

    check(&mut h, "MP3");
    assert!(!checkbox(&h, "WAV").accesskit_node().is_disabled());
    check(&mut h, "WAV");

    assert!(!is_checked(&h, "WAV"));
    assert!(checkbox(&h, "MP3").accesskit_node().is_disabled());
    let formats: Vec<_> = settings(&h).formats.iter().collect();
    assert_eq!(formats, [OutputFormatKind::Mp3]);
}

/// The only chosen format is drawn as chosen, not greyed out; a click on it is
/// refused and the reason is in its description (§4.9, §6.5).
#[test]
fn clicking_the_only_chosen_format_keeps_it_and_says_why() {
    let mut h = harness();
    checkbox(&h, "WAV").click();
    h.run();
    assert!(is_checked(&h, "WAV"));
    let description = checkbox(&h, "WAV")
        .accesskit_node()
        .description()
        .map(|text| text.to_string())
        .unwrap_or_default();
    assert!(
        description.contains("ほかの形式を選ぶと外せます")
            && description.contains("出力形式は 1 つ以上必要です"),
        "{description}"
    );
}

#[test]
fn space_toggles_the_focused_format_and_the_guard_follows() {
    let mut h = harness();
    checkbox(&h, "MP3").focus();
    h.run();
    h.key_press(Key::Space);
    h.run();
    assert!(is_checked(&h, "MP3"));
    assert!(!checkbox(&h, "WAV").accesskit_node().is_disabled());

    h.key_press(Key::Space);
    h.run();
    assert!(!is_checked(&h, "MP3"));
    assert!(checkbox(&h, "MP3").is_focused());
    assert!(checkbox(&h, "WAV").accesskit_node().is_disabled());
}

#[test]
fn checked_formats_keep_the_display_order() {
    let mut h = harness();
    check(&mut h, "FLAC");
    check(&mut h, "OGG");
    check(&mut h, "MP3");
    let formats: Vec<_> = settings(&h).formats.iter().collect();
    assert_eq!(formats, OutputFormatKind::ALL);
}

#[test]
fn flac_checkbox_controls_advanced_options_and_finished_row_shows_bit_depth() {
    let mut h = harness();
    check(&mut h, "FLAC");
    check(&mut h, "WAV");
    assert_eq!(
        settings(&h).formats.iter().collect::<Vec<_>>(),
        [OutputFormatKind::Flac]
    );
    assert!(checkbox(&h, "FLAC").accesskit_node().is_disabled());

    open_advanced(&mut h);
    assert!(is_checked(&h, "WAV メタデータをコピー"));
    assert!(!is_checked(&h, "C2PA を残す"));
    assert!(shows(&h, "8、16、24-bit の整数 PCM（96 kHz、8 ch まで）"));
    assert!(h
        .query_by_role_and_label(Role::RadioButton, "CBR")
        .is_none());
    // Close advanced panel so the inspector shows the completed output report.
    open_advanced(&mut h);

    // Track sheet displays FLAC stamp and finished inspector reports bit-depth + metadata status.
    queue(&mut h, &["master.wav"]);
    assert!(h
        .query_by_role_and_label(Role::Label, "FLAC、待機中")
        .is_some());

    let ids = to_running(&mut h);
    let mut flac_report = report("C:/audio/master.nomayeah.flac");
    flac_report.output_format = "flac".to_owned();
    flac_report.bits_per_sample = 24;
    flac_report.metadata_written = true;
    flac_report.artwork_embedded = true;
    flac_report.c2pa_removed = true;
    finish(&mut h, ids[0], Ok(flac_report));
    end_run(&mut h);

    open_detail_row(&mut h, "master.wav");
    for (key, value) in [
        ("標本化周波数", "48 kHz"),
        ("ビット深度", "24-bit"),
        ("チャンネル", "2 ch"),
    ] {
        assert!(shows_row(&h, key, value), "missing {key} {value}");
    }
    assert!(shows(&h, "書き込み済み"));
    assert!(shows(&h, "埋め込み済み"));
    assert!(shows(&h, "除去済み"));

    // Built-in "配信マスター" quick-purpose preset selects WAV + MP3 + FLAC.
    h.get_by_label("配信マスター").click();
    h.run();
    assert_eq!(
        settings(&h).formats.iter().collect::<Vec<_>>(),
        [
            OutputFormatKind::Wav,
            OutputFormatKind::Mp3,
            OutputFormatKind::Flac,
        ]
    );
}

#[test]
fn the_ogg_box_appears_with_ogg_and_offers_quality_presets_and_mono() {
    let mut h = harness();
    open_advanced(&mut h);
    assert!(h.query_by_label("OGG 音質").is_none());

    check(&mut h, "OGG");
    assert!(shows(&h, "48 kHz を超える音源は 48 kHz に変換します。"));
    assert!(shows(&h, "ループ素材は「無音正規化」をオフにすると"));
    let quality = h.get_by_role_and_label(Role::ComboBox, "OGG 音質");
    assert_eq!(quality.value().as_deref(), Some("バランス（q3、推奨）"));
    quality.click();
    h.run();
    h.get_by_label("容量優先（q1）").click();
    h.run();
    check(&mut h, "モノラルにする");

    let settings = settings(&h);
    assert_eq!(settings.ogg_quality.value(), 1);
    assert!(settings.ogg_mono);
}

#[test]
fn the_nomayeah_suffix_is_on_by_default_and_can_be_switched_off() {
    let mut h = harness();
    open_advanced(&mut h);
    let name = "ファイル名に「.nomayeah」を付ける";
    assert!(is_checked(&h, name));
    check(&mut h, name);
    assert!(!settings(&h).append_suffix);
}

// --- silence normalization ------------------------------------------------------

#[test]
fn switching_normalization_off_disables_the_lengths_presets_and_fade() {
    let mut h = harness();
    open_advanced(&mut h);
    assert!(!is_disabled(&h, "冒頭の無音 (ms)"));

    check(&mut h, "無音正規化を適用");

    assert!(!settings(&h).normalize_enabled);
    for name in [
        "冒頭の無音 (ms)",
        "末尾の無音 (ms)",
        "短め 250/500",
        "標準 500/1000",
        "ゆったり 1000/2000",
        "自動フェードアウト",
    ] {
        assert!(is_disabled(&h, name), "{name} stays enabled");
    }
}

#[test]
fn silence_lengths_step_by_fifty_and_clamp_to_the_allowed_range() {
    let mut h = harness();
    h.get_by_label("冒頭の無音 (ms)").increment_accesskit();
    h.run();
    assert_eq!(settings(&h).head_ms.get(), 550);

    h.get_by_label("末尾の無音 (ms)")
        .set_value_accesskit(99_999.0);
    h.run();
    assert_eq!(settings(&h).tail_ms.get(), 60_000);

    h.get_by_label("冒頭の無音 (ms)").set_value_accesskit(-5.0);
    h.run();
    assert_eq!(settings(&h).head_ms.get(), 0);
}

#[test]
fn presets_set_both_lengths() {
    let mut h = harness();
    h.get_by_label("短め 250/500").click();
    h.run();
    let tight = settings(&h);
    assert_eq!((tight.head_ms.get(), tight.tail_ms.get()), (250, 500));

    h.get_by_label("ゆったり 1000/2000").click();
    h.run();
    let relaxed = settings(&h);
    assert_eq!((relaxed.head_ms.get(), relaxed.tail_ms.get()), (1000, 2000));

    h.get_by_label("標準 500/1000").click();
    h.run();
    let standard = settings(&h);
    assert_eq!(
        (standard.head_ms.get(), standard.tail_ms.get()),
        (500, 1000)
    );
}

// --- advanced settings ----------------------------------------------------------

#[test]
fn the_advanced_section_starts_collapsed_and_opens_on_click_or_a_ui_automation_expand() {
    let mut h = harness();
    let toggle = h.get_by_label("詳細設定…");
    assert_eq!(toggle.accesskit_node().data().is_expanded(), Some(false));
    assert!(h.query_by_label("自動フェードアウト").is_none());

    open_advanced(&mut h);
    assert_eq!(
        h.get_by_label("詳細設定…")
            .accesskit_node()
            .data()
            .is_expanded(),
        Some(true)
    );
    assert!(h.query_by_label("自動フェードアウト").is_some());

    open_advanced(&mut h);
    assert!(h.query_by_label("自動フェードアウト").is_none());
    let (target_node, target_tree) = h.get_by_label("詳細設定…").accesskit_node().locate();
    h.event(egui::Event::AccessKitActionRequest(ActionRequest {
        action: Action::Expand,
        target_tree,
        target_node,
        data: None,
    }));
    h.run();
    assert!(h.query_by_label("自動フェードアウト").is_some());
}

#[test]
fn mp3_controls_appear_only_with_mp3_and_switch_between_cbr_and_vbr() {
    let mut h = harness();
    open_advanced(&mut h);
    assert!(h
        .query_by_role_and_label(Role::RadioButton, "CBR")
        .is_none());
    assert!(h.query_by_label("WAV メタデータをコピー").is_none());

    check(&mut h, "MP3");
    let bitrate = h.get_by_role_and_label(Role::ComboBox, "ビットレート");
    assert_eq!(bitrate.value().as_deref(), Some("128 kbps"));
    assert!(h.query_by_label("VBR 音質").is_none());
    assert!(is_checked(&h, "WAV メタデータをコピー"));
    assert!(shows(&h, "CBR（固定ビットレート）は再生互換性重視"));

    h.get_by_role_and_label(Role::RadioButton, "VBR").click();
    h.run();
    assert!(h.query_by_label("ビットレート").is_none());
    let quality = h.get_by_role_and_label(Role::Slider, "VBR 音質");
    assert_eq!(quality.accesskit_node().numeric_value(), Some(4.0));
    assert!(shows(&h, "（0 が最高、9 が最低）"));
}

#[test]
fn arrow_keys_move_the_bitrate_mode_and_the_focus_and_wrap_around() {
    let mut h = harness();
    check(&mut h, "MP3");
    open_advanced(&mut h);
    let selected = |h: &App<'_>, name| {
        h.get_by_role_and_label(Role::RadioButton, name)
            .accesskit_node()
            .toggled()
            == Some(Toggled::True)
    };

    h.get_by_role_and_label(Role::RadioButton, "CBR").focus();
    h.run();
    h.key_press(Key::ArrowRight);
    h.run();
    assert!(selected(&h, "VBR"));
    assert!(h
        .get_by_role_and_label(Role::RadioButton, "VBR")
        .is_focused());

    h.key_press(Key::ArrowRight);
    h.run();
    assert!(selected(&h, "CBR"), "wraps at the end");
    h.key_press(Key::ArrowLeft);
    h.run();
    assert!(selected(&h, "VBR"), "wraps at the start");
    h.key_press(Key::Tab);
    h.run();
    assert!(selected(&h, "VBR"), "other keys leave it alone");
}

#[test]
fn only_the_selected_bitrate_mode_is_a_tab_stop() {
    let mut h = harness();
    check(&mut h, "MP3");
    open_advanced(&mut h);
    let cbr = h.get_by_role_and_label(Role::RadioButton, "CBR");
    let vbr = h.get_by_role_and_label(Role::RadioButton, "VBR");
    let tab_stop =
        |node: &egui_kittest::Node<'_>| node.accesskit_node().data().supports_action(Action::Focus);
    assert!(tab_stop(&cbr));
    assert!(!tab_stop(&vbr));
}

#[test]
fn the_fade_out_starts_off_and_switching_it_on_uses_the_react_defaults() {
    let mut h = harness();
    open_advanced(&mut h);
    assert!(!is_checked(&h, "自動フェードアウト"));
    assert!(h.query_by_label("フェード長").is_none());

    check(&mut h, "自動フェードアウト");

    let fade = settings(&h).fade_out.expect("fade on").config();
    assert_eq!(
        (fade.fade_len_ms, fade.threshold_dbfs, fade.detect_window_ms),
        (2000, -30.0, 500)
    );
    let value = |name| {
        h.get_by_role_and_label(Role::Slider, name)
            .accesskit_node()
            .numeric_value()
    };
    assert_eq!(value("フェード長"), Some(2000.0));
    assert_eq!(value("検出しきい値"), Some(-30.0));
    assert_eq!(value("検出区間"), Some(500.0));
    let threshold = h.get_by_role_and_label(Role::Slider, "検出しきい値");
    assert!(threshold
        .accesskit_node()
        .description()
        .is_some_and(|text| text.starts_with("dBFS = デシベルフルスケール")));
}

#[test]
fn c2pa_is_offered_for_wav_or_mp3_but_not_for_ogg_alone() {
    let mut h = harness();
    open_advanced(&mut h);
    assert!(!is_checked(&h, "C2PA を残す"));
    assert!(shows(
        &h,
        "WAV 出力時は C2PA 以外のチャンクをバイト単位で保持します。"
    ));
    check(&mut h, "C2PA を残す");
    assert!(settings(&h).keep_c2pa);

    check(&mut h, "OGG");
    check(&mut h, "WAV");
    assert!(h.query_by_label("C2PA を残す").is_none());
    let ogg_meta = h.get_by_role_and_label(Role::ComboBox, "OGG タグ出力");
    assert_eq!(ogg_meta.value().as_deref(), Some("なし（軽量出力の既定）"));
}

// --- queue ------------------------------------------------------------------------

#[test]
fn a_drop_resolves_paths_like_the_dialog_and_lists_problems_as_error_rows() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("song.wav");
    let text = dir.path().join("notes.txt");
    std::fs::write(&wav, [0_u8; 2048]).unwrap();
    std::fs::write(&text, b"x").unwrap();
    let mut h = harness();

    drop_files(&mut h, &[&wav, &text, &wav]);

    let named = |h: &App<'_>, name| h.get_all_by_role_and_label(Role::Cell, name).count();
    assert_eq!(named(&h, "song.wav"), 2, "the file and its duplicate");
    assert_eq!(named(&h, "notes.txt"), 1);
    assert!(shows(&h, "WAV ファイルだけを追加できます。"));
    assert!(shows(&h, "同じファイルが選択内で重複しています。"));
    assert!(shows(
        &h,
        "この項目を外し、入力を確認して追加し直してください。"
    ));
    assert_eq!(sheet_rows(&h), 3);

    drop_files(&mut h, &[&wav]);
    assert!(shows(&h, "このファイルはすでに一覧にあります。"));
}

fn drop_files(h: &mut App<'_>, paths: &[&Path]) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("not read".to_owned())
        }
    }
    for path in paths {
        h.input_mut()
            .dropped_files
            .push(std::sync::Arc::new(Dropped(path.to_path_buf())));
    }
    h.run();
}

/// Clicks and runs just the frames of the click, so the worker's answer to
/// whatever the click started has not been applied yet.
fn click_only(h: &mut App<'_>, name: &str) {
    h.get_by_label(name).click();
    h.step();
}

#[test]
fn the_primary_button_follows_the_phase() {
    // Immediate execution via 「変換を開始」 starts auto-running planning.
    let mut h = harness();
    queue(&mut h, &["a.wav"]);
    assert!(!is_disabled(&h, "変換を開始"));
    assert!(!is_disabled(&h, "出力内容を確認…"));
    click_only(&mut h, "変換を開始");
    assert!(matches!(h.state().session.phase, Phase::Planning { .. }));

    // Optional confirmation preview via 「出力内容を確認…」 stops at Phase::Ready.
    let mut h = harness();
    queue(&mut h, &["a.wav"]);
    let request = start_planning(&mut h);
    h.run();
    assert!(is_disabled(&h, "変換を準備中…"));
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(answer(&request))));
    h.run();
    assert!(shows(&h, "出力先"));
    assert!(shows(&h, "a.nomayeah.wav"));
    click_only(&mut h, "この内容で変換を開始");
    assert!(matches!(h.state().session.phase, Phase::Running { .. }));

    let mut h = harness();
    queue(&mut h, &["a.wav"]);
    to_running(&mut h);
    assert!(h.query_by_label("この内容で変換を開始").is_none());
    h.get_by_label("変換を停止").click();
    h.run();
    assert!(is_disabled(&h, "現在の処理後に停止します"));
}

#[test]
fn going_back_to_the_settings_restores_the_unplanned_queue() {
    let mut h = harness();
    check(&mut h, "MP3");
    queue(&mut h, &["a.wav"]);
    to_ready(&mut h);
    // Stage 1: 1 row = 1 track even with multiple output formats selected.
    assert_eq!(h.get_all_by_role(Role::ListItem).count(), 1);
    assert!(shows(&h, "a.nomayeah.wav"));
    assert!(shows(&h, "a.nomayeah.mp3"));

    h.get_by_label("設定に戻る").click();
    h.run();

    assert_eq!(sheet_rows(&h), 1);
    assert!(h.query_by_label("設定に戻る").is_none());
    assert!(!shows(&h, "出力予定: "));
}

#[test]
fn nothing_but_the_run_controls_can_be_used_while_planning_or_running() {
    let mut h = harness();
    queue(&mut h, &["a.wav", "b.wav"]);
    open_advanced(&mut h);
    let replaced_settings_controls = [
        (Role::CheckBox, "MP3"),
        (Role::CheckBox, "無音正規化を適用"),
        (Role::TextInput, "冒頭の無音 (ms)"),
        (Role::Button, "標準 500/1000"),
        (Role::CheckBox, "自動フェードアウト"),
        (Role::CheckBox, "C2PA を残す"),
    ];
    let locked_toolbar = ["WAV を追加", "クリア"];

    start_planning(&mut h);
    h.run();
    assert!(shows(&h, "変換中の設定"));
    assert!(shows(
        &h,
        "変換が終わるか停止するまで設定は変更できません。"
    ));
    for (role, name) in replaced_settings_controls {
        assert!(
            h.query_by_role_and_label(role, name).is_none(),
            "{name} ({role:?}) must be replaced by read-only summary while planning (AC9)"
        );
    }
    for name in locked_toolbar {
        assert!(is_disabled(&h, name), "{name} is usable while planning");
    }
    assert!(shows(&h, "ファイル名に「.nomayeah」を付ける"));

    h.state_mut().session.apply(Command::CancelPlan);
    let mut h = harness();
    queue(&mut h, &["a.wav", "b.wav"]);
    open_advanced(&mut h);
    to_running(&mut h);
    assert!(shows(&h, "変換中の設定"));
    assert!(shows(
        &h,
        "変換が終わるか停止するまで設定は変更できません。"
    ));
    for (role, name) in replaced_settings_controls {
        assert!(
            h.query_by_role_and_label(role, name).is_none(),
            "{name} ({role:?}) must be replaced by read-only summary while running (AC9)"
        );
    }
    for name in locked_toolbar {
        assert!(is_disabled(&h, name), "{name} is usable while running");
    }
}

#[test]
fn a_processing_row_says_so_in_words_and_the_progress_counts_the_run() {
    let mut h = harness();
    queue(&mut h, &["a.wav", "b.wav", "c.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/a.nomayeah.wav")));
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(ids[1]));
    h.run_steps(2);

    assert!(h
        .query_by_role_and_label(Role::Label, "WAV、処理中")
        .is_some());
    assert!(shows(&h, "1 / 3"));
    assert!(shows(&h, "b.wav を処理中"));
}

#[test]
fn a_finished_row_reports_sizes_lengths_format_details_and_c2pa_removal() {
    let mut h = harness();
    check(&mut h, "MP3");
    check(&mut h, "WAV");
    queue(&mut h, &["source.wav"]);
    let ids = to_running(&mut h);
    let mp3 = ConvertAudioReport {
        output_format: "mp3".to_owned(),
        mp3_bitrate_kbps: Some(128),
        mp3_resampled_to_48khz: Some(true),
        c2pa_removed: true,
        fade_out_applied: Some(true),
        fade_out_detect_rms_dbfs: Some(-12.34),
        ..report("C:/audio/source.nomayeah.mp3")
    };
    finish(&mut h, ids[0], Ok(mp3));
    end_run(&mut h);
    // The settings moving on to WAV must not relabel a row that was made as MP3.
    check(&mut h, "WAV");
    check(&mut h, "MP3");
    open_detail_row(&mut h, "source.wav");

    for text in [
        "2.0 KB → 1.0 KB（50%削減）",
        "00:06.000 → 00:05.500",
        "CBR 128 kbps",
        "48 kHz にリサンプル済み",
        "適用 (-12.3 dBFS)",
        "除去済み",
    ] {
        assert!(shows(&h, text), "missing {text}");
    }
    assert!(shows_row(&h, "標本化周波数", "48 kHz"));
    assert!(shows_row(&h, "チャンネル", "2 ch"));
    assert!(
        !shows(&h, "ビット深度"),
        "only WAV and FLAC rows show the bit depth"
    );
    assert!(h
        .query_by_role_and_label(Role::Label, "MP3、完了")
        .is_some());
    assert!(h
        .query_by_role_and_label(Role::Label, "WAV、完了")
        .is_none());
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());
}

#[test]
fn an_ogg_row_reports_the_vorbis_stream() {
    let mut h = harness();
    check(&mut h, "OGG");
    check(&mut h, "WAV");
    queue(&mut h, &["loop.wav"]);
    let ids = to_running(&mut h);
    let ogg = ConvertAudioReport {
        output_format: "ogg".to_owned(),
        ogg: Some(OggSummary {
            quality: 3,
            sample_rate: 44_100,
            channels: 1,
        }),
        fade_out_applied: Some(false),
        fade_out_detect_rms_dbfs: Some(-70.0),
        ..report("C:/audio/loop.nomayeah.ogg")
    };
    finish(&mut h, ids[0], Ok(ogg));
    end_run(&mut h);
    open_detail_row(&mut h, "loop.wav");

    assert!(shows_row(&h, "標本化周波数", "44.1 kHz"));
    assert!(shows_row(&h, "チャンネル", "1 ch"));
    assert!(shows(&h, "Vorbis q3"));
    assert!(shows(&h, "スキップ (-70.0 dBFS)"));
}

/// C8: one selected track lists its stream one item per line with Tag Edit's labels,
/// and the C2PA note states the fact and what the export does with it.
#[test]
fn a_selected_track_lists_its_stream_one_item_per_line_like_tag_edit() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01.wav", "02.wav"]);
    let id = h.state().session.track_ids()[0];
    let mut snap = make_snapshot(
        "01.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        None,
        None,
    );
    snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(vec![(id, Ok(Box::new(snap)))]));
    enter_tag_adjust(&mut h);
    checkbox(&h, "01.wav を選択").click();
    h.run();

    for (key, value) in [
        ("標本化周波数", "48 kHz"),
        ("ビット深度", "16-bit"),
        ("チャンネル", "2 ch"),
        ("長さ", "1:30"),
    ] {
        assert!(shows_row(&h, key, value), "missing {key} {value}");
    }
    assert!(!shows(&h, "kHz /"));
    assert!(shows(&h, "AI 来歴情報（C2PA）を除去（1 曲）"));
    h.state_mut().settings.keep_c2pa = true;
    h.run();
    assert!(shows(
        &h,
        "注意: 1 曲の AI 来歴情報（C2PA）を変換後も保持します"
    ));
}

#[test]
fn retry_is_offered_only_for_retryable_failures_once_idle() {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = ["a.wav", "b.wav"].map(|name| dir.path().join(name)).into();
    let fixture = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/metadata.wav"
    ));
    for path in &paths {
        std::fs::write(path, fixture).unwrap();
    }
    let mut h = harness();
    let selection = crate::selection::resolve(&paths);
    h.state_mut()
        .session
        .apply(Command::Add(selection.items, selection.issues));
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Err(failure("already exists", true)));
    h.run();
    assert!(
        h.query_by_label("失敗した曲だけ再変換").is_none(),
        "not while running"
    );

    finish(&mut h, ids[1], Err(failure("locked", false)));
    end_run(&mut h);
    assert!(shows(&h, "「失敗した曲だけ再変換」からやり直せます。"));
    assert!(shows(
        &h,
        "この項目を外し、入力を確認して追加し直してください。"
    ));

    // Clicking 「失敗した曲だけ再変換」 directly retries only the retryable row (a.wav),
    // leaving the non-retryable row (b.wav) failed without overwriting or converting it.
    h.get_by_label("失敗した曲だけ再変換").click();
    wait_for(&mut h, "成功 1、失敗 1");
    assert!(
        dir.path().join("a.nomayeah.wav").exists(),
        "retryable row a.wav must be converted"
    );
    assert!(
        !dir.path().join("b.nomayeah.wav").exists(),
        "non-retryable row b.wav must not be retried"
    );
    assert!(matches!(h.state().session.files[0].status, Status::Done(_)));
    assert!(matches!(
        h.state().session.files[1].status,
        Status::Failed(_)
    ));
}

/// Steps until `text` shows: the real worker answers on its own thread.
fn wait_for(h: &mut App<'_>, text: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        // The worker's repaints can outlast a frame budget while it works.
        h.run_ok();
        if shows(h, text) {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .unwrap_or_default();
            assert!(
                h.state().worker.wait_idle(remaining)
                    && h.state().metadata_worker.wait_idle(remaining),
                "worker did not settle after {text} showed"
            );
            h.run();
            if shows(h, text) {
                return;
            }
        }
        assert!(std::time::Instant::now() < deadline, "{text} never showed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_non_retryable_failure_points_at_re_adding_the_input() {
    let mut h = harness();
    let issue = InputIssue {
        name: "broken.wav".to_owned(),
        error: ProcessingError {
            code: "stat_error",
            stage: "stat",
            path: None,
            detail: "読めません".to_owned(),
            retryable: true,
        },
    };
    h.state_mut()
        .session
        .apply(Command::Add(Vec::new(), vec![issue]));
    h.run();
    // Retryable, but there is no path to replan.
    assert!(h.query_by_label("失敗した曲だけ再変換").is_none());
    assert!(shows(
        &h,
        "この項目を外し、入力を確認して追加し直してください。"
    ));
}

#[test]
fn the_summary_wording_tells_all_some_and_none_apart() {
    for (results, wording, folder) in [
        (vec![true, true], "2 ファイルを変換しました", true),
        (vec![true, false], "成功 1、失敗 1", true),
        (vec![false, false], "2 件すべて失敗しました", false),
    ] {
        let mut h = harness();
        queue(&mut h, &["a.wav", "b.wav"]);
        let ids = to_running(&mut h);
        for (id, ok) in ids.into_iter().zip(results) {
            let result = if ok {
                Ok(report("C:/audio/out.wav"))
            } else {
                Err(failure("boom", true))
            };
            finish(&mut h, id, result);
        }
        end_run(&mut h);

        assert!(shows(&h, wording), "{wording}");
        assert_eq!(
            h.query_by_label("出力先フォルダーを開く").is_some(),
            folder,
            "{wording}"
        );
        assert!(!shows(&h, "処理中 "));
    }
}

#[test]
fn a_reveal_failure_is_shown_and_cleared_by_the_next_run() {
    let missing = tempfile::tempdir().unwrap().path().join("gone.wav");
    let mut h = harness();
    queue(&mut h, &["a.wav", "b.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report(&missing.display().to_string())));
    finish(&mut h, ids[1], Err(failure("boom", true)));
    end_run(&mut h);

    h.get_by_label("出力先フォルダーを開く").click();
    wait_for(
        &mut h,
        "出力先フォルダーを開けませんでした。フォルダーが移動または削除されていないか確認してください。",
    );

    click_only(&mut h, "失敗した曲だけ再変換");
    h.step();
    assert!(!shows(&h, "出力先フォルダーを開けませんでした"));
}

// --- closing (#116) ---------------------------------------------------------------

fn request_close(h: &mut App<'_>) {
    h.input_mut()
        .viewports
        .entry(ViewportId::ROOT)
        .or_default()
        .events
        .push(ViewportEvent::Close);
    h.step();
}

fn sent(h: &App<'_>, command: &ViewportCommand) -> bool {
    h.output()
        .viewport_output
        .get(&ViewportId::ROOT)
        .is_some_and(|viewport| viewport.commands.contains(command))
}

#[test]
fn closing_an_idle_window_is_not_held_back() {
    let mut h = harness();
    queue(&mut h, &["a.wav"]);
    request_close(&mut h);
    assert!(!sent(&h, &ViewportCommand::CancelClose));
}

#[test]
fn closing_while_running_stops_after_the_current_file_and_then_closes() {
    let mut h = harness();
    queue(&mut h, &["a.wav", "b.wav"]);
    let ids = to_running(&mut h);
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(ids[0]));

    request_close(&mut h);
    assert!(sent(&h, &ViewportCommand::CancelClose));
    h.run();
    assert!(is_disabled(&h, "現在の処理後に停止します"));
    request_close(&mut h);
    assert!(
        sent(&h, &ViewportCommand::CancelClose),
        "a second × still waits"
    );
    assert!(!sent(&h, &ViewportCommand::Close));

    h.state_mut().session.apply(WorkerEvent::ItemFinished(
        ids[0],
        Ok(report("C:/audio/out.wav")),
    ));
    h.state_mut().session.apply(WorkerEvent::RunEnded);
    h.step();
    assert!(sent(&h, &ViewportCommand::Close));
    assert!(matches!(h.state().session.files[1].status, Status::Queued));

    // The close it sent comes back as a close request; it must go through.
    request_close(&mut h);
    assert!(!sent(&h, &ViewportCommand::CancelClose));
    assert!(!sent(&h, &ViewportCommand::Close), "the close is sent once");
}

#[test]
fn closing_while_planning_discards_the_plan_and_then_closes() {
    let mut h = harness();
    queue(&mut h, &["a.wav"]);
    let request = start_planning(&mut h);
    h.run();

    request_close(&mut h);
    assert!(sent(&h, &ViewportCommand::CancelClose));
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(answer(&request))));
    h.step();

    assert!(sent(&h, &ViewportCommand::Close));
    assert!(h.state().session.files[0].planned_output.is_none());
}

#[test]
fn the_window_is_titled_and_sized_per_design_spec() {
    let options = super::native_options();
    let viewport = &options.viewport;
    assert_eq!(viewport.title.as_deref(), Some("NomaYeah"));
    assert_eq!(viewport.inner_size, Some(vec2(1120.0, 760.0)));
    assert_eq!(viewport.min_inner_size, Some(vec2(720.0, 560.0)));
    let icon = viewport.icon.as_ref().expect("a window icon (#117)");
    assert_eq!((icon.width, icon.height), (128, 128));
}

#[test]
fn a_wide_window_fills_track_sheet_alongside_fixed_320px_inspector() {
    let mut h = sized(1920.0, 1080.0);
    queue(&mut h, &["a.wav"]);
    // Default 2-pane ConvertFocus: fixed 344 pt left settings panel + right track sheet.
    let add_btn_focus = h.get_by_label("WAV を追加").rect();
    let process = h.get_by_label("変換を開始").rect();
    assert!(
        add_btn_focus.left() >= 344.0 && add_btn_focus.left() < 400.0,
        "track sheet begins right after the 344 pt settings panel: {add_btn_focus:?}"
    );
    assert!(process.right() > 1700.0 && process.right() <= 1920.0);

    // TagAdjust mode: track sheet fills the left expanse alongside the fixed 320 px right inspector.
    enter_tag_adjust(&mut h);
    let add_btn = h.get_by_label("WAV を追加").rect();
    let title_input = h.get_by_label("タイトル").rect();
    assert!(add_btn.left() < 64.0);
    assert!(
        title_input.left() > 1550.0,
        "inspector sits at right 320 px: {title_input:?}"
    );
}

#[test]
fn silence_lengths_read_the_full_width_digits_the_japanese_ime_types() {
    let mut h = harness();
    h.get_by_label("冒頭の無音 (ms)").click();
    h.run();
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::A]);
    h.get_by_label("冒頭の無音 (ms)").type_text("１２００");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(settings(&h).head_ms.get(), 1200);
}

#[test]
fn tab_scrolls_a_control_below_the_fold_into_view() {
    let mut h = sized(960.0, 720.0);
    for _ in 0..20 {
        if h.get_by_label("冒頭の無音 (ms)").is_focused() {
            break;
        }
        h.key_press(Key::Tab);
        h.run();
    }
    assert!(h.get_by_label("冒頭の無音 (ms)").is_focused());
    let field = h.get_by_label("冒頭の無音 (ms)").rect();
    let exec_btn = h.get_by_label("変換を開始").rect();
    assert!(
        field.bottom() <= exec_btn.top(),
        "{field:?} overlaps execution bar at {exec_btn:?}"
    );
}

// --- PR 5: Metadata Editor Workspace & Conversion Tag Inspector -----------------

fn metadata_harness() -> App<'static> {
    sized(1120.0, 1400.0)
}

/// Waits for `MetadataWorker` to finish all queued jobs (including repaint
/// notifications), drains the delivered events with egui_kittest's default
/// `max_steps` (4), and fails if the timeout expires or the expected revision
/// was not reached.
fn wait_metadata_worker(h: &mut App<'_>, min_revision: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .unwrap_or_default();
        assert!(
            h.state().metadata_worker.wait_idle(remaining),
            "timed out waiting for MetadataWorker to finish background work \
             (revision={}, expected>={min_revision}, busy={})",
            h.state().metadata.revision(),
            h.state().metadata.is_busy(),
        );
        h.run();
        if h.state().metadata_worker.is_idle() {
            assert!(
                h.state().metadata.revision() >= min_revision && !h.state().metadata.is_busy(),
                "MetadataWorker finished without reaching expected state \
                 (revision={}, expected>={min_revision}, busy={})",
                h.state().metadata.revision(),
                h.state().metadata.is_busy(),
            );
            return;
        }
    }
}

fn switch_to_metadata(h: &mut App<'_>) {
    let expects_history =
        h.state().view.mode != super::AppMode::Metadata && h.state().metadata.history.is_empty();
    let rev_before = h.state().metadata.revision();
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    if expects_history {
        h.step();
        wait_metadata_worker(h, rev_before + 2);
    } else {
        h.run();
    }
}

fn make_snapshot(
    name: &str,
    format: crate::metadata::AudioFormat,
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
) -> crate::metadata::FileMetadataSnapshot {
    use crate::metadata::{
        AudioStreamInfo, ContainerDiagnostics, FileMetadataSnapshot, FileRevision, TrackMetadata,
    };
    FileMetadataSnapshot {
        path: PathBuf::from(format!("C:/music/{name}")),
        format,
        revision: FileRevision::from_bytes(name.as_bytes(), 0),
        audio_info: AudioStreamInfo {
            sample_rate: Some(48_000),
            channels: Some(2),
            bits_per_sample: Some(16),
            bitrate_kbps: None,
            duration_ms: Some(90_000),
        },
        metadata: TrackMetadata {
            title: title.map(ToOwned::to_owned),
            artist: artist.map(ToOwned::to_owned),
            album: album.map(ToOwned::to_owned),
            ..TrackMetadata::default()
        },
        diagnostics: ContainerDiagnostics::default(),
    }
}

fn seed_metadata_tracks(
    h: &mut App<'_>,
    snapshots: Vec<crate::metadata::FileMetadataSnapshot>,
) -> Vec<crate::session::metadata::MetadataEntryId> {
    let mut ids = Vec::with_capacity(snapshots.len());
    for snap in snapshots {
        ids.push(h.state_mut().metadata.push_snapshot(snap, 4096));
    }
    h.run();
    ids
}

fn sample_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let rgba = [32_u8, 150, 240, 255].repeat((width * height) as usize);
    crate::metadata::encode_rgba_to_png(width, height, &rgba).unwrap()
}

#[test]
fn header_mode_tabs_follow_wai_aria_tablist_and_arrow_key_navigation() {
    let mut h = metadata_harness();

    let tab_convert = h.get_by_role_and_label(Role::Tab, "変換");
    let tab_meta = h.get_by_role_and_label(Role::Tab, "タグ編集");
    assert_eq!(tab_convert.accesskit_node().is_selected(), Some(true));
    assert_eq!(tab_meta.accesskit_node().is_selected(), Some(false));
    assert!(tab_convert
        .accesskit_node()
        .data()
        .supports_action(Action::Focus));
    assert!(
        !tab_meta
            .accesskit_node()
            .data()
            .supports_action(Action::Focus),
        "roving tabindex: only selected tab is a Tab stop"
    );

    tab_convert.focus();
    h.run();
    let rev_before = h.state().metadata.revision();
    h.key_press(Key::ArrowRight);
    h.step();
    wait_metadata_worker(&mut h, rev_before + 2);
    assert_eq!(h.state().view.mode, super::AppMode::Metadata);
    assert!(shows(&h, "音声ファイルやフォルダーをここへドロップ"));
    assert!(shows(&h, "選んだファイルを書き換えます。"));

    h.key_press(Key::ArrowLeft);
    h.run();
    assert_eq!(h.state().view.mode, super::AppMode::Convert);
}

#[test]
fn multi_select_three_state_edit_fullwidth_digits_and_undo_redo() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let ids = seed_metadata_tracks(
        &mut h,
        vec![
            make_snapshot(
                "01_op.wav",
                AudioFormat::Wav,
                Some("Opening"),
                Some("Nayu"),
                None,
            ),
            make_snapshot(
                "02_ed.mp3",
                AudioFormat::Mp3,
                Some("Ending"),
                Some("Nayu"),
                None,
            ),
        ],
    );

    // Select both rows via header select-all checkbox
    checkbox(&h, "表示中の全ファイルを選択").click();
    h.run();
    assert!(shows(&h, "選択した 2 曲"));
    assert_eq!(
        h.get_by_label("アーティスト").value().as_deref(),
        Some("Nayu")
    );
    assert_eq!(
        h.get_by_label("タイトル").value().as_deref(),
        Some(""),
        "mixed values leave input blank with <複数値 — 維持> placeholder"
    );

    // Type Album into multi-selection: sets album on both while preserving distinct titles
    h.get_by_label("アルバム").click();
    h.run();
    h.get_by_label("アルバム").type_text("Winter EP");
    h.run();

    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .album
            .as_deref(),
        Some("Winter EP")
    );
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[1])
            .unwrap()
            .draft
            .album
            .as_deref(),
        Some("Winter EP")
    );
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Opening")
    );
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[1])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Ending")
    );
    assert!(
        shows(&h, "2 ファイル"),
        "the execution bar counts the files to save"
    );

    // Type full-width Japanese digits into track_total (§4.4), under 「そのほかの項目」
    h.get_by_label("そのほかの項目").click();
    h.run();
    h.get_by_label("総トラック").click();
    h.run();
    h.get_by_label("総トラック").type_text("１２");
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[0]).unwrap().draft.track_total,
        Some(12)
    );
    assert_eq!(
        h.state().metadata.entry(ids[1]).unwrap().draft.track_total,
        Some(12)
    );

    // The other tags, custom tags and diagnostics open and close like Convert's sections
    assert!(h.query_by_label("BPM").is_some());
    assert!(h.query_by_label("歌詞").is_some());

    // 「元に戻す」 in a field's menu puts each file's own value back (§4.5)
    h.get_by_label("総トラック の操作").click();
    h.run();
    h.get_by_label("総トラック を元に戻す").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[0]).unwrap().draft.track_total,
        None
    );
    // That was one step: the bar's 「元に戻す」 brings 12 back.
    h.get_by_label("元に戻す").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[1]).unwrap().draft.track_total,
        Some(12)
    );
    h.get_by_label("そのほかの項目").click();
    h.run();

    h.get_by_label("拡張タグ (0 件)").click();
    h.run();
    assert!(h.query_by_label("拡張タグを追加").is_some());
    h.get_by_label("拡張タグ (0 件)").click();
    h.run();

    h.get_by_label("ファイルの診断").click();
    h.run();
    assert!(shows(&h, "C2PA は見つかりませんでした。"));

    // Undo and Redo buttons work across multi-file draft deltas
    h.get_by_label("元に戻す").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[0]).unwrap().draft.track_total,
        None
    );
    h.get_by_label("やり直す").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[0]).unwrap().draft.track_total,
        Some(12)
    );

    // 「このタグを消す」 in the field menu clears album on all selected tracks (§4.5)
    h.get_by_label("アルバム の操作").click();
    h.run();
    h.get_by_label("アルバム を消す").click();
    h.run();
    assert_eq!(h.state().metadata.entry(ids[0]).unwrap().draft.album, None);
    assert_eq!(h.state().metadata.entry(ids[1]).unwrap().draft.album, None);
}

#[test]
fn filter_chips_search_and_sorting_narrow_and_order_the_metadata_table() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);

    let mut c2pa_ogg = make_snapshot("03_se.ogg", AudioFormat::Ogg, Some("SE"), None, None);
    c2pa_ogg
        .diagnostics
        .c2pa_locations
        .push("picture[0]:png_cabx".into());
    seed_metadata_tracks(
        &mut h,
        vec![
            make_snapshot(
                "01_op.wav",
                AudioFormat::Wav,
                Some("Opening"),
                Some("Nayu"),
                None,
            ),
            make_snapshot(
                "02_ed.flac",
                AudioFormat::Flac,
                Some("Ending"),
                Some("Nayu"),
                None,
            ),
            c2pa_ogg,
        ],
    );
    assert!(shows(&h, "3 曲"));
    assert!(!shows(&h, " / 3 曲"), "nothing filtered yet");
    // The filter row opens from 「絞り込み」 in the toolbar (§4.2).
    assert!(h.query_by_label("C2PA あり").is_none());
    h.get_by_label("絞り込み").click();
    h.run();

    h.get_by_label("C2PA あり").click();
    h.run();
    assert!(shows(&h, "1 / 3 曲"));
    assert!(shows(&h, "03_se.ogg"));

    h.get_by_label("絞り込みを解除").click();
    h.run();
    assert!(!shows(&h, " / 3 曲"));

    h.get_by_label("曲を検索して絞り込む").click();
    h.run();
    h.get_by_label("曲を検索して絞り込む").type_text("Ending");
    h.run();
    assert!(shows(&h, "1 / 3 曲"));
    assert!(shows(&h, "02_ed.flac"));
}

#[test]
fn pattern_transform_autonumber_and_quick_clean_live_preview_and_stage() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let ids = seed_metadata_tracks(
        &mut h,
        vec![
            make_snapshot(
                "01 - Dawn.wav",
                AudioFormat::Wav,
                None,
                Some("  nayu  "),
                None,
            ),
            make_snapshot(
                "02 - Dusk.mp3",
                AudioFormat::Mp3,
                None,
                Some("  nayu  "),
                None,
            ),
            make_snapshot("readme_no_dash.ogg", AudioFormat::Ogg, None, None, None),
        ],
    );

    // Select all 3 tracks so batch tools target the entire table
    checkbox(&h, "表示中の全ファイルを選択").click();
    h.run();

    // 1. Filename -> Tag: directly on the toolbar at default 1120×760 (v3 §3.5, S1)
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.run();
    assert!(shows(&h, "変わる曲 2、当てはまらない曲 1"));
    assert!(shows(&h, "Dawn、ツールの結果（未適用）"));
    assert!(shows(
        &h,
        "readme_no_dash.ogg の状態: ファイル名が書式に合いません"
    ));
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Dawn")
    );
    assert_eq!(
        h.state().metadata.entry(ids[0]).unwrap().draft.track_number,
        Some(1)
    );
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[1])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Dusk")
    );

    // 2. Track list -> Tag (in 「ほかのツール…」 at this width, §4.2, S1)
    h.get_by_label("ほかのツール…").click();
    h.run();
    h.get_by_label("曲名リスト…").click();
    h.run();
    h.state_mut().view.tools.textlist_text = "Track One\nTrack Two\nTrack Three".to_owned();
    h.run();
    h.run();
    assert!(shows(&h, "変わる曲 3"));
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[2])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Track Three")
    );

    // 3. Auto-number
    h.get_by_label("ほかのツール…").click();
    h.run();
    h.get_by_label("連番…（Ctrl+K）").click();
    h.run();
    h.run();
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[2]).unwrap().draft.track_number,
        Some(3)
    );
    assert_eq!(
        h.state().metadata.entry(ids[2]).unwrap().draft.track_total,
        Some(3)
    );

    // 4. Quick Cleaning (trim whitespace) applies at once
    h.get_by_label("ほかのツール…").click();
    h.run();
    h.get_by_label("置換・整形…").click();
    h.run();
    h.get_by_label("前後空白トリム").click();
    h.run();
    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .artist
            .as_deref(),
        Some("nayu")
    );
}

#[test]
fn inline_f2_editing_commits_title_on_enter() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let ids = seed_metadata_tracks(
        &mut h,
        vec![make_snapshot(
            "01.wav",
            AudioFormat::Wav,
            Some("Old"),
            None,
            None,
        )],
    );

    // Ensure focus is not on a TextEdit, then press F2 to edit title inline
    h.key_press(Key::F2);
    h.run();
    let inline = h.get_by_label("01.wav のタイトルを編集");
    inline.click();
    h.run();
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::A]);
    h.get_by_label("01.wav のタイトルを編集")
        .type_text("Renamed Inline");
    h.key_press(Key::Enter);
    h.run();

    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .title
            .as_deref(),
        Some("Renamed Inline")
    );
}

#[test]
fn clipboard_artwork_paste_and_optimization_popover_stage_artwork() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let ids = seed_metadata_tracks(
        &mut h,
        vec![make_snapshot(
            "01.wav",
            AudioFormat::Wav,
            Some("Cover Test"),
            None,
            None,
        )],
    );

    let png = sample_png_bytes(64, 64);
    h.state_mut().apply_artwork_png_bytes(
        super::ArtworkPickerTarget::MetadataSelected(
            crate::session::metadata::ArtworkAttachMode::ReplaceFront,
        ),
        png,
    );
    wait_for(&mut h, "64×64");
    assert!(shows(&h, "PNG "), "size and format on their own lines (C8)");

    assert_eq!(
        h.state()
            .metadata
            .entry(ids[0])
            .unwrap()
            .draft
            .pictures
            .len(),
        1
    );
    assert_eq!(h.state().metadata.dirty_file_count(), 1);

    // Open the optimization panel from the artwork menu, check the estimate, apply
    h.get_by_label("ジャケットの操作").click();
    h.run();
    h.get_by_label("最適化…").click();
    wait_for(&mut h, "ジャケット最適化");
    h.get_by_label("軽量 800px").click();
    wait_for(&mut h, "推定サイズ");
    // The estimate wraps between its two sizes, never between a number and its unit.
    let estimate = h
        .query_all_by_role(Role::Label)
        .find(|node| {
            node.accesskit_node()
                .value()
                .is_some_and(|v| v.contains('→'))
        })
        .expect("the estimate")
        .rect();
    let lines: Vec<String> = h
        .root()
        .children_recursive()
        .filter(|node| {
            node.accesskit_node().role() == Role::TextRun
                && node.accesskit_node().has_bounds()
                && estimate.contains_rect(node.rect())
        })
        .map(|node| node.accesskit_node().value().unwrap_or_default())
        .collect();
    assert!(lines.len() > 1, "the estimate fits one line: {lines:?}");
    for line in lines {
        assert!(
            line.starts_with(|c: char| c.is_ascii_digit() || c == '（'),
            "a line of the estimate starts with {line:?}"
        );
    }

    h.get_by_label("最適化を適用").click();
    wait_for(&mut h, "JPEG ");
}

#[test]
fn save_diff_modal_explicitly_surfaces_c2pa_removal_and_toggles_cleanly() {
    use crate::metadata::{
        AudioFormat, AudioStreamInfo, BatchEditOptions, BatchEditPlan, ContainerDiagnostics,
        FileDiff, FileRevision, PlannedFileEdit, TrackMetadata,
    };
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let mut snap = make_snapshot("c2pa_sample.wav", AudioFormat::Wav, Some("Old"), None, None);
    snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
    seed_metadata_tracks(&mut h, vec![snap.clone()]);

    let before = snap.metadata.clone();
    let after = TrackMetadata {
        title: Some("New Title".into()),
        ..before.clone()
    };
    let diff = FileDiff::compute(
        snap.path.clone(),
        &before,
        &after,
        vec!["riff:C2PA".into()],
        Vec::new(),
    );
    let plan = BatchEditPlan {
        items: vec![PlannedFileEdit {
            path: snap.path.clone(),
            format: AudioFormat::Wav,
            expected_revision: FileRevision::from_bytes(b"c2pa_sample", 0),
            audio_info: AudioStreamInfo::default(),
            before_metadata: before,
            after_metadata: after,
            diff,
            needs_metadata_write: true,
            rename_to: None,
            is_case_only_rename: false,
            warnings: Vec::new(),
            diagnostics: ContainerDiagnostics {
                c2pa_locations: vec!["riff:C2PA".into()],
                ..ContainerDiagnostics::default()
            },
        }],
        affected_count: 1,
        unchanged_count: 0,
        rename_count: 0,
        c2pa_removal_count: 1,
        warnings: Vec::new(),
        options: BatchEditOptions::default(),
    };

    h.state_mut().metadata.phase =
        crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(plan));
    h.run();

    // Design doc §8 #5, §2.4 #3 & §4.7: inline Confirmation View MUST explicitly disclose C2PA
    // removal using plain Japanese (no raw `riff:C2PA` in unexpanded summary), while showing
    // the plain-Japanese annotated location inside the auto-expanded single-row detail.
    assert!(shows(&h, "変更を確認して上書き保存"));
    assert!(
        shows(&h, "C2PA 除去 1"),
        "the execution bar counts it like Convert's"
    );
    assert!(shows(
        &h,
        "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します。残す場合は下のチェックを外してください。"
    ));
    assert!(
        !shows(&h, "C2PA 除去: riff:C2PA"),
        "raw identifier syntax must not appear in summary"
    );
    assert!(shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"));
    assert!(shows(&h, "タイトル"));
    assert!(shows(&h, "Old → New Title"));
    assert!(is_checked(&h, "上書き保存時に C2PA を除去する（既定 ON）"));
    assert!(
        h.query_by_label("確認ダイアログ背景").is_none(),
        "Stage 2 replaces the old modal backdrop with the inline Confirmation View (U14)"
    );

    // Collapsing the single row hides the raw container identifier while keeping plain disclosure.
    h.get_by_label("c2pa_sample.wav の詳細を閉じる").click();
    h.run();
    assert!(
        !shows(&h, "riff:C2PA"),
        "collapsed confirmation row must hide raw C2PA identifier"
    );
    assert!(shows(&h, "自動処理: AI 来歴情報（C2PA）を除去"));

    // Expand save options inside confirmation header to check AccessKit labels & glyphs
    h.get_by_label("詳細上書き保存オプション（バックアップ・WAV / ID3 方式）")
        .click();
    h.run();
    assert!(h.query_by_label("フルバックアップ (.bak)").is_some());

    // Return to editing restores Idle
    h.get_by_label("戻って直す").click();
    h.run();
    assert!(h.state().metadata.phase.is_idle());
}

#[test]
fn conversion_tag_drawer_sets_batch_and_per_file_patches_and_previews_in_ready_state() {
    let mut h = metadata_harness();
    queue(&mut h, &["track.wav"]);
    enter_tag_adjust(&mut h);

    // Permanent right-hand inspector starts scoped to "すべての曲" (batch common layer)
    assert!(shows(&h, "すべての曲"));

    h.get_by_label("アルバム").click();
    h.run();
    h.get_by_label("アルバム").type_text("Overlay Album");
    h.run();
    assert_eq!(
        h.state().session.batch_metadata_patch.album,
        crate::metadata::FieldPatch::Set("Overlay Album".into())
    );
    assert!(shows(&h, "タグ変更 1"));

    // Ready confirmation view surfaces planned tag change count, filename, and album diff (§4.7)
    to_ready(&mut h);
    assert!(shows(&h, "タグ変更 1"));
    assert!(shows(&h, "track.nomayeah.wav"));
    assert!(shows(&h, "Overlay Album"));

    // Back to settings and select track.wav to target the individual override layer
    h.get_by_label("設定に戻る").click();
    h.run();
    checkbox(&h, "track.wav を選択").click();
    h.run();
    assert!(shows(&h, "選択した 1 曲") || shows(&h, "track.wav"));
    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Solo Title");
    h.run();
    let track_id = h.state().session.files[0].id;
    assert_eq!(
        h.state()
            .session
            .metadata_overrides
            .get(&track_id)
            .map(|p| &p.title),
        Some(&crate::metadata::FieldPatch::Set("Solo Title".into()))
    );
}

#[test]
fn header_preset_dropdown_applies_builtin_convert_preset_and_cross_mode_handoff_works() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("handoff.wav");
    std::fs::write(&wav, b"RIFF").unwrap();

    let mut h = metadata_harness();
    // Apply built-in "軽量 OGG" quick-purpose preset from Left Settings Panel
    h.get_by_label("軽量 OGG").click();
    h.run();
    assert!(settings(&h).formats.contains(OutputFormatKind::Ogg));
    assert!(!settings(&h).formats.contains(OutputFormatKind::Wav));

    // Switch to Metadata mode, verify header preset dropdown works there, load WAV, and send to Convert
    switch_to_metadata(&mut h);
    let preset_combo = h.get_by_role_and_label(Role::ComboBox, "プリセットを選択");
    preset_combo.click();
    h.run();
    h.get_by_label("[変換] 軽量 OGG").click();
    h.run();
    switch_to_metadata(&mut h);
    let mut snap = make_snapshot(
        "handoff.wav",
        crate::metadata::AudioFormat::Wav,
        Some("H"),
        None,
        None,
    );
    snap.path = wav.clone();
    seed_metadata_tracks(&mut h, vec![snap]);

    h.get_by_label("変換へ送る").click();
    h.run();
    assert_eq!(h.state().view.mode, super::AppMode::Convert);
    assert_eq!(h.state().session.files.len(), 1);
    assert_eq!(h.state().session.files[0].source.name, "handoff.wav");
}

#[test]
fn metadata_workspace_collapses_inspector_into_toggleable_drawer_below_900px() {
    let mut h = sized(720.0, 560.0);
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        vec![make_snapshot(
            "narrow.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Narrow"),
            None,
            None,
        )],
    );

    // 「編集」 opens the inspector over the sheet, as in Convert (§4.2).
    assert!(h.query_by_label("編集").is_some());
    assert!(h.query_by_label("アーティスト").is_none());

    h.get_by_label("編集").click();
    h.run();
    assert!(h.query_by_label("アーティスト").is_some());
    assert!(shows(&h, "タグの編集"));
    assert!(!shows(&h, "インスペクタ"));
    assert!(h.query_by_label("タグの編集を閉じる").is_some());
}

#[test]
fn metadata_keyboard_shortcuts_select_all_toggle_autonum_undo_redo_and_escape() {
    use crate::metadata::AudioFormat;
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let ids = seed_metadata_tracks(
        &mut h,
        vec![
            make_snapshot("01.wav", AudioFormat::Wav, Some("A"), None, None),
            make_snapshot("02.wav", AudioFormat::Wav, Some("B"), None, None),
        ],
    );
    assert_eq!(h.state().metadata.selection.len(), 1);

    // Ctrl+A selects all visible rows
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::A]);
    h.run();
    assert_eq!(h.state().metadata.selection.len(), 2);

    // Ctrl+K opens the numbering tool in the inspector's place; Esc closes it
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::K]);
    h.run();
    assert!(h.query_by_label("ツールを閉じる").is_some());
    h.key_press(Key::Escape);
    h.run();
    assert!(h.query_by_label("ツールを閉じる").is_none());

    // Ctrl+K again, then プレビューを適用 stages the numbering and closes the panel
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::K]);
    h.run();
    h.run();
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[1]).unwrap().draft.track_number,
        Some(2)
    );
    assert!(h.query_by_label("ツールを閉じる").is_none());

    // Ctrl+Z undoes and Ctrl+Y redoes
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Z]);
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[1]).unwrap().draft.track_number,
        None
    );

    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Y]);
    h.run();
    assert_eq!(
        h.state().metadata.entry(ids[1]).unwrap().draft.track_number,
        Some(2)
    );
}

// --- Stage 0: Ink/Paper theme switcher, OS follow & A6 coverage -----------------

#[test]
fn theme_defaults_to_system_switches_between_ink_and_paper_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let prefs_path = dir.path().join("ui_prefs.json");
    let path_for_app = prefs_path.clone();

    let mut h = Harness::builder()
        .with_size(vec2(1120.0, 760.0))
        .build_eframe(move |cc| super::App::new_with_prefs_path(cc, path_for_app.clone()));

    assert_eq!(h.state().view.prefs.theme, super::theme::ThemeMode::System);

    // Switch explicitly to Paper ("紙") via the header "表示設定" popup menu (A6).
    h.get_by_label("表示設定").click();
    h.run();
    h.get_by_label("紙").click();
    h.run();
    assert_eq!(h.state().view.prefs.theme, super::theme::ThemeMode::Paper);
    assert_eq!(h.ctx.theme(), egui::Theme::Light);

    // Exercise Convert queue + advanced settings + Metadata editor in Paper mode (A6 unnamed check).
    queue(&mut h, &["paper_track.wav"]);
    open_advanced(&mut h);
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        vec![make_snapshot(
            "01_paper.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Paper Track"),
            Some("Nayu"),
            Some("Quiet Instrument"),
        )],
    );
    assert!(shows(&h, "Paper Track"));

    // Persisted preference reloads as Paper in a fresh App instance.
    let reloaded_prefs = super::theme::load_ui_preferences_from(&prefs_path);
    assert_eq!(reloaded_prefs.theme, super::theme::ThemeMode::Paper);

    // Switch explicitly to Ink ("墨").
    h.get_by_label("表示設定").click();
    h.run();
    h.get_by_label("墨").click();
    h.run();
    assert_eq!(h.state().view.prefs.theme, super::theme::ThemeMode::Ink);
    assert_eq!(h.ctx.theme(), egui::Theme::Dark);

    // Switch back to "OS に合わせる" and confirm it tracks OS Light/Dark.
    h.get_by_label("表示設定").click();
    h.run();
    h.get_by_label("OS に合わせる").click();
    h.run();
    assert_eq!(h.state().view.prefs.theme, super::theme::ThemeMode::System);

    h.input_mut().system_theme = Some(egui::Theme::Light);
    h.step();
    assert_eq!(h.ctx.theme(), egui::Theme::Light);

    h.input_mut().system_theme = Some(egui::Theme::Dark);
    h.step();
    assert_eq!(h.ctx.theme(), egui::Theme::Dark);
}

// --- Stage 1 Quality Gates (A7, A10, A13, A15, B2, B3, §4.9, §8.2 #6) ----------

fn assert_all_controls_at_least_32x32(h: &App<'_>, context: &str) {
    let mut violations = Vec::new();
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden() {
            continue;
        }
        let is_control = matches!(
            ak.role(),
            Role::Button
                | Role::CheckBox
                | Role::RadioButton
                | Role::Tab
                | Role::ComboBox
                | Role::Slider
                | Role::TextInput
                | Role::SpinButton
        );
        if !is_control {
            continue;
        }
        let rect = node.rect();
        if rect.width() < 31.5 || rect.height() < 31.5 {
            violations.push(format!(
                "{:?} {:?} -> {:.1}x{:.1}",
                ak.role(),
                ak.label().unwrap_or_default(),
                rect.width(),
                rect.height()
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "A7 violation in {context} (controls < 32x32):\n{}",
        violations.join("\n")
    );
}

/// Quality gate A7 (§5.5, §7.1): every clickable/focusable control is >= 32x32 px.
#[test]
fn a7_all_interactive_controls_are_at_least_32x32() {
    // 1. Convert empty (1120x760 and 720x560)
    let h = sized(1120.0, 760.0);
    assert_all_controls_at_least_32x32(&h, "convert-empty-1120x760");
    let h_small = sized(720.0, 560.0);
    assert_all_controls_at_least_32x32(&h_small, "convert-empty-720x560");

    // 2. Convert loaded + selected + inspector
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_dawn.wav", "02_dusk.wav"]);
    checkbox(&h, "01_dawn.wav を選択").click();
    h.run();
    assert_all_controls_at_least_32x32(&h, "convert-loaded-selected");

    // 3. Convert detail settings panel (all formats + fade enabled)
    check(&mut h, "MP3");
    check(&mut h, "OGG");
    check(&mut h, "FLAC");
    open_advanced(&mut h);
    checkbox(&h, "自動フェードアウト").scroll_to_me();
    h.run();
    check(&mut h, "自動フェードアウト");
    assert_all_controls_at_least_32x32(&h, "convert-advanced-all-formats");
    open_advanced(&mut h);

    // 3b. Convert TagAdjust mode + narrow settings drawer (SC-15)
    enter_tag_adjust(&mut h);
    assert_all_controls_at_least_32x32(&h, "convert-tag-adjust");
    h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
    h.run();
    let mut h_narrow = sized(720.0, 560.0);
    queue(&mut h_narrow, &["01_dawn.wav"]);
    h_narrow.get_by_label("無音・詳細を設定…").click();
    h_narrow.run();
    assert_all_controls_at_least_32x32(&h_narrow, "convert-narrow-settings-drawer");

    // 4. Convert Ready, Running, and Done
    to_ready(&mut h);
    assert_all_controls_at_least_32x32(&h, "convert-ready");

    let mut h_run = sized(1120.0, 760.0);
    queue(&mut h_run, &["01_dawn.wav"]);
    let ids = to_running(&mut h_run);
    assert_all_controls_at_least_32x32(&h_run, "convert-running");
    finish(
        &mut h_run,
        ids[0],
        Ok(report("C:/audio/01_dawn.nomayeah.wav")),
    );
    end_run(&mut h_run);
    assert_all_controls_at_least_32x32(&h_run, "convert-done");

    // 5. Tag Edit workspace loaded + inline Save Confirmation View (Stage 2)
    let mut h_meta = sized(1120.0, 760.0);
    switch_to_metadata(&mut h_meta);
    let snap = make_snapshot(
        "01_op.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Opening"),
        Some("Nayu"),
        Some("Winter EP"),
    );
    seed_metadata_tracks(&mut h_meta, vec![snap.clone()]);
    assert_all_controls_at_least_32x32(&h_meta, "metadata-loaded");

    let mut after = snap.metadata.clone();
    after.title = Some("Opening (Remaster)".to_owned());
    let diff = crate::metadata::FileDiff::compute(
        snap.path.clone(),
        &snap.metadata,
        &after,
        Vec::new(),
        Vec::new(),
    );
    h_meta.state_mut().metadata.phase = crate::session::metadata::MetadataPhase::PreviewingSave(
        Box::new(crate::metadata::BatchEditPlan {
            items: vec![crate::metadata::PlannedFileEdit {
                path: snap.path.clone(),
                format: crate::metadata::AudioFormat::Wav,
                expected_revision: snap.revision.clone(),
                audio_info: snap.audio_info.clone(),
                before_metadata: snap.metadata.clone(),
                after_metadata: after,
                diff,
                needs_metadata_write: true,
                rename_to: None,
                is_case_only_rename: false,
                warnings: Vec::new(),
                diagnostics: snap.diagnostics.clone(),
            }],
            affected_count: 1,
            unchanged_count: 0,
            rename_count: 0,
            c2pa_removal_count: 0,
            warnings: Vec::new(),
            options: crate::metadata::BatchEditOptions::default(),
        }),
    );
    h_meta.run();
    assert_all_controls_at_least_32x32(&h_meta, "metadata-confirm-view");
    h_meta
        .get_by_label("詳細上書き保存オプション（バックアップ・WAV / ID3 方式）")
        .click();
    h_meta.run();
    assert_all_controls_at_least_32x32(&h_meta, "metadata-confirm-view-options-open");
}

/// Quality gate A10 (§6.1, §7.1): every state defined in §6.1 carries a clear accessible label.
#[test]
fn a10_all_section_6_1_states_have_required_accessible_names() {
    // 1. 待機中, 変更あり, 注意 (C2PA + metadata read failed), 選択済み
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["c2pa_song.wav", "unreadable.wav"]);
    let id0 = h.state().session.files[0].id;
    let id1 = h.state().session.files[1].id;
    let mut snap0 = make_snapshot(
        "c2pa_song.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Original"),
        Some("Nayu"),
        None,
    );
    snap0.diagnostics.c2pa_locations.push("riff:C2PA".into());
    h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![
        (id0, Ok(Box::new(snap0))),
        (id1, Err("壊れたチャンク".into())),
    ]));
    h.run();

    // Select row 0 in TagAdjust and edit its title so 選択済み + 変更あり + 注意 (C2PA & read error) + 待機中 all render
    enter_tag_adjust(&mut h);
    checkbox(&h, "c2pa_song.wav を選択").click();
    h.run();
    h.get_by_label("タイトル").click();
    h.run();
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::A]);
    h.get_by_label("タイトル").type_text("Edited");
    h.run();

    assert!(shows(&h, "待機中"), "missing 待機中 accessible label");
    assert!(shows(&h, "変更あり"), "missing 変更あり accessible label");
    assert!(shows(&h, "注意"), "missing 注意 accessible label");
    assert!(shows(&h, "選択済み"), "missing 選択済み accessible label");

    // 2. 処理中, 完了, 失敗 (sequential cursor order: 0=done, 1=failed, 2=processing)
    let mut h2 = sized(1120.0, 760.0);
    queue(&mut h2, &["ok.wav", "ng.wav", "busy.wav"]);
    let ids = to_running(&mut h2);
    finish(&mut h2, ids[0], Ok(report("C:/audio/ok.nomayeah.wav")));
    finish(&mut h2, ids[1], Err(failure("disk full", true)));
    h2.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(ids[2]));
    h2.run_steps(2);

    assert!(shows(&h2, "完了"), "missing 完了 accessible label");
    assert!(shows(&h2, "処理中"), "missing 処理中 accessible label");
    assert!(shows(&h2, "失敗"), "missing 失敗 accessible label");
}

/// Quality gate A13 (§6.5, §7.1): dropping files while Running shows a persistent Japanese reason.
#[test]
fn a13_dropping_files_while_running_shows_persistent_reason_and_dismisses() {
    let dir = tempfile::tempdir().unwrap();
    let extra = dir.path().join("extra.wav");
    std::fs::write(&extra, [0_u8; 256]).unwrap();

    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["running.wav"]);
    let _ids = to_running(&mut h);

    drop_files(&mut h, &[&extra]);
    assert!(
        shows(&h, "変換を実行中のため、ファイルを追加できません。"),
        "expected persistent Japanese drop rejection notice"
    );
    // Persists across subsequent frames (does not auto-vanish)
    h.run_steps(3);
    assert!(shows(&h, "変換を実行中のため、ファイルを追加できません。"));
    assert_eq!(h.state().session.files.len(), 1);

    // Dismissing clears the notice cleanly
    h.get_by_label("通知を閉じる").click();
    h.run();
    assert!(!shows(&h, "変換を実行中のため、ファイルを追加できません。"));
}

/// Quality gate A15 (§7.1, §8.2 #3): completed rows have no editable tag inputs or dead edit entries.
#[test]
fn a15_completed_rows_have_no_editable_tag_controls() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["done.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/done.nomayeah.wav")));
    end_run(&mut h);

    // 1. Immediately after finishing (no selection): zero TextInput widgets anywhere in Convert mode
    assert_eq!(
        h.query_all_by_role(Role::TextInput).count(),
        0,
        "completed queue must not show editable tag inputs"
    );

    // 2. Clicking the completed row opens read-only output details drawer with zero TextInputs
    open_detail_row(&mut h, "done.wav");
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 0);
    assert!(shows(&h, "変換済み（再編集不可）"));
    h.get_by_label("変換結果の詳細を閉じる").click();
    h.run();

    // 3. Pressing F2 on a completed row must NOT open inline cell editing
    h.key_press(Key::F2);
    h.run();
    assert!(h.state().view.convert_table.inline_edit.is_none());
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 0);

    // 4. Row menu offers output folder / edit output tags / edit source directly, no dead tag edit button
    //    (Both the execution bar and the open row menu now use the canonical v2 label.)
    h.get_by_label("done.wav の操作メニュー").click();
    h.run();
    assert_eq!(h.query_all_by_label("出力ファイルのタグを編集").count(), 2);
    assert!(h.query_by_label("元のファイルのタグを直接編集…").is_some());
    assert!(h.query_by_label("タグを編集").is_none());
}

/// Quality gate B2 (§4.2, §7.2, v2 §2.1): at minimum size 720x560 (100%), narrow compact bar
/// shows formats, silence summary, settings drawer trigger, destination trigger, primary button,
/// and at least 5 table rows without scrolling.
#[test]
fn b2_minimum_size_720x560_shows_formats_silence_primary_and_five_rows_without_scroll() {
    let mut h = sized(720.0, 560.0);
    queue(
        &mut h,
        &["01.wav", "02.wav", "03.wav", "04.wav", "05.wav", "06.wav"],
    );
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(720.0, 560.0));

    for label in [
        "WAV",
        "MP3",
        "OGG",
        "FLAC",
        "無音・詳細を設定…",
        "出力先フォルダーを変更",
        "変換を開始",
    ] {
        let rect = h.get_by_label(label).rect();
        assert!(
            screen.contains_rect(rect),
            "B2: {label} rect {rect:?} is outside 720x560 viewport"
        );
    }
    assert!(shows(&h, "冒頭 500 ms ／ 末尾 1000 ms"));

    let exec_top = h.get_by_label("変換を開始").rect().top();
    let visible_area = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(720.0, exec_top));
    let mut visible_rows = 0;
    for name in ["01.wav", "02.wav", "03.wav", "04.wav", "05.wav", "06.wav"] {
        let cb_rect = checkbox(&h, &format!("{name} を選択")).rect();
        if visible_area.contains_rect(cb_rect) {
            visible_rows += 1;
        }
    }
    assert!(
        visible_rows >= 5,
        "B2: expected >= 5 fully visible rows above execution bar at 720x560, got {visible_rows}"
    );

    // Opening the narrow settings drawer brings the full silence controls cleanly into view.
    h.get_by_label("無音・詳細を設定…").click();
    h.run();
    for label in ["無音正規化を適用", "冒頭の無音 (ms)", "末尾の無音 (ms)"] {
        let rect = h.get_by_label(label).rect();
        assert!(
            screen.contains_rect(rect),
            "B2 drawer: {label} rect {rect:?} is outside 720x560 viewport"
        );
    }
}

/// Quality gate B1 (§7.2, v2 §2.1): the settings panel (wide >= 900 pt) and narrow bar + drawer
/// (< 900 pt) keep every control inside the window at every size and zoom.
#[test]
fn b1_export_strip_stays_inside_the_window_at_every_size_and_zoom() {
    for (w, h_px, ppp) in [
        (720.0_f32, 560.0_f32, 1.0_f32),
        (720.0 / 1.5, 560.0 / 1.5, 1.5),
        (1120.0 / 1.5, 760.0 / 1.5, 1.5),
        (1120.0, 760.0, 1.0),
    ] {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        queue(&mut h, &["01.wav", "02.wav"]);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h_px));
        if w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
            for label in [
                "WAV",
                "FLAC",
                "無音正規化を適用",
                "冒頭の無音 (ms)",
                "末尾の無音 (ms)",
                "標準 500/1000",
                "出力先フォルダーを変更",
                "詳細設定…",
            ] {
                let rect = h.get_by_label(label).rect();
                assert!(
                    screen.contains_rect(rect),
                    "B1 ({w}x{h_px} @{ppp}x): {label} {rect:?} runs past the window"
                );
            }
            let tail = h.get_by_label("末尾の無音 (ms)").rect();
            let has_ms = h.query_all_by_label("ms").any(|node| {
                (node.rect().center().y - tail.center().y).abs() < 4.0
                    && node.rect().left() >= tail.right()
            });
            assert!(
                has_ms,
                "B1 ({w}x{h_px} @{ppp}x): ms label is not beside the tail value {tail:?}"
            );
        } else {
            for label in ["WAV", "FLAC", "無音・詳細を設定…", "出力先フォルダーを変更"]
            {
                let rect = h.get_by_label(label).rect();
                assert!(
                    screen.contains_rect(rect),
                    "B1 narrow ({w}x{h_px} @{ppp}x): {label} {rect:?} runs past the window"
                );
            }
            h.get_by_label("無音・詳細を設定…").click();
            h.run();
            for label in ["無音正規化を適用", "冒頭の無音 (ms)", "末尾の無音 (ms)"]
            {
                let rect = h.get_by_label(label).rect();
                assert!(
                    rect.left() >= 0.0 && rect.right() <= w + 0.5,
                    "B1 drawer ({w}x{h_px} @{ppp}x): {label} {rect:?} runs past window width"
                );
            }
        }
    }
}

/// Quality gate B1 (§7.2) for Tag Edit: at the smallest window and 150%, the toolbar's
/// buttons stay inside the window without touching each other (§6.6: 4 apart), and
/// each row's `⋯` menu ends inside it.
#[test]
fn b1_tag_edit_toolbar_and_rows_stay_inside_the_window_at_150_percent() {
    let (w, h_px) = (720.0 / 1.5, 560.0 / 1.5);
    let mut h = Harness::builder()
        .with_size(vec2(w, h_px))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        ["01_opening.mp3", "02_night_drive.flac"]
            .into_iter()
            .map(|name| {
                make_snapshot(
                    name,
                    crate::metadata::AudioFormat::Mp3,
                    Some("Title"),
                    Some("Nayu"),
                    None,
                )
            })
            .collect(),
    );
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h_px));
    let toolbar: Vec<egui::Rect> = [
        "追加",
        "フォルダーを追加…",
        "クリア",
        "ツール…",
        "上書き保存の履歴",
        "絞り込み",
        "編集",
    ]
    .iter()
    .map(|label| h.get_by_label(label).rect())
    .collect();
    for (i, rect) in toolbar.iter().enumerate() {
        assert!(screen.contains_rect(*rect), "toolbar item {i} {rect:?}");
        for other in &toolbar[i + 1..] {
            assert!(
                !rect
                    .expand(super::theme::SPACE_1 / 2.0 - 0.01)
                    .intersects(*other),
                "{rect:?} and {other:?} are closer than 4"
            );
        }
    }
    let menu = h.get_by_label("01_opening.mp3 の操作メニュー").rect();
    assert!(screen.contains_rect(menu), "row menu {menu:?}");
}

/// Turns the mouse wheel over `at`, as a pointer reaching for what lies below would.
fn wheel_down(h: &mut App<'_>, at: egui::Pos2, points: f32) {
    h.hover_at(at);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -points),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    // egui spreads a wheel step over a few frames.
    h.run_steps(30);
}

const DISPLAY_MENU_NOTE: &str =
    "処理はこの PC の中で行います。音声ファイルはアップロードされません。";

/// Quality gate B1 (§7.2) for the 表示 menu: at 150% it is taller than a short window.
/// Its note stays inside the window, and the wheel and the arrow keys both bring the
/// last items into view above that note.
#[test]
fn b1_display_menu_reaches_every_item_inside_the_window_at_150_percent() {
    for (w, h_px) in [(720.0 / 1.5, 560.0 / 1.5), (1120.0 / 1.5, 760.0 / 1.5)] {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h_px));
        let open = || {
            let mut h = Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(1.5)
                .build_eframe(|cc| super::App::new(cc));
            h.get_by_label("表示設定").focus();
            h.run();
            press(&mut h, Key::Enter);
            h
        };
        let in_view = |h: &App<'_>, rect: egui::Rect| {
            let note = h.get_by_label(DISPLAY_MENU_NOTE).rect();
            screen.contains_rect(note) && screen.contains_rect(rect) && rect.bottom() <= note.top()
        };

        // The pointer: the wheel over the menu.
        let mut h = open();
        let at = h.get_by_label("表示倍率 100%").rect().center();
        wheel_down(&mut h, at, 2000.0);
        for rect in [
            checkbox(&h, "動きを減らす").rect(),
            h.get_by_label("キーボードショートカット (F1)").rect(),
        ] {
            assert!(
                in_view(&h, rect),
                "{w}x{h_px} @1.5x: wheel left {rect:?} out of view"
            );
        }

        // The keyboard: ↓ through every item to the last one.
        let mut h = open();
        for _ in 0..12 {
            if h.get_by_label("キーボードショートカット (F1)").is_focused() {
                break;
            }
            press(&mut h, Key::ArrowDown);
        }
        let last = h.get_by_label("キーボードショートカット (F1)");
        assert!(
            last.is_focused(),
            "{w}x{h_px} @1.5x: ↓ never reached the last item"
        );
        let rect = last.rect();
        assert!(
            in_view(&h, rect),
            "{w}x{h_px} @1.5x: ↓ left {rect:?} out of view"
        );
    }
}

/// B1 for an empty state's always-shown note: shown without scrolling, it ends a step of
/// air (§6.6) above the execution bar, under the button that `above` names, and the sheet
/// has nothing to scroll (a bar would say there is more). With `fits == false` the sheet
/// scrolls, and the wheel must bring the note up that far.
fn assert_empty_note_above_bar(h: &mut App<'_>, note: &str, above: &str, fits: bool, case: &str) {
    let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
    let check = |h: &App<'_>, when: &str| {
        let rect = h.get_by_label(note).rect();
        let button = h.get_by_label(above).rect();
        assert!(
            rect.bottom() + super::theme::SPACE_2 <= bar_top && button.bottom() <= rect.top(),
            "{case}, {when}: note {rect:?} under {button:?}, bar at {bar_top}"
        );
    };
    if fits {
        check(h, "as shown");
    }
    let shown = h.get_by_label(note).rect();
    let at = h.get_by_label(above).rect().center();
    wheel_down(h, at, 400.0);
    check(h, "wheeled down");
    let wheeled = h.get_by_label(note).rect();
    assert!(
        !fits || wheeled == shown,
        "{case}: the sheet scrolled from {shown:?} to {wheeled:?} although its note fits"
    );
}

const SIZES_AND_ZOOMS: [(f32, f32, f32); 4] = [
    (720.0, 560.0, 1.0),
    (720.0 / 1.5, 560.0 / 1.5, 1.5),
    (1120.0 / 1.5, 760.0 / 1.5, 1.5),
    (1120.0, 760.0, 1.0),
];

/// Quality gate B1 (§7.2) for Tag Edit's empty state: its note, which says the chosen
/// files are rewritten (§4.1), shows above the execution bar at every size and zoom
/// under none, one or both of the notice bands the app can raise, two lines tall at
/// most. When a very long file name makes a band taller, the sheet scrolls to it.
#[test]
fn b1_tag_edit_empty_state_note_stays_above_the_bar() {
    let note = "WAV、MP3、OGG、FLAC のタグとジャケットを編集します。選んだファイルを書き換えます。";
    let short = "07_lanterns.flac";
    let long = "07_lanterns_winter_night_quiet_instrument_final_master_0123456789.flac";
    // Long enough for three lines at the smallest window at 150% (B8).
    let longest = "冬の夜の静かな計器マスタリング最終確認トラック_Winter_Night_Quiet_Instrument_Mastering_Final_Verification_Track_0123456789_ABCDEFGHIJKLMNOPQRSTUVWX.flac";
    let locked = ProcessingError::from(&crate::error::AppError::FileLocked {
        path: PathBuf::from("C:/audio/07_lanterns.flac"),
        detail: "x".into(),
    });
    let history = format!("保存履歴を読み込めませんでした。{}", locked.reason_ja());
    let undo = "一部を元に戻せませんでした（元に戻した 12 件、戻せなかった 3 件）。ほかのアプリがファイルを使っています。";
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        for (issue, error, fits) in [
            (None, None, true),
            (Some(short), None, true),
            (Some(short), Some(history.as_str()), true),
            (Some(long), Some(history.as_str()), true),
            (Some(longest), Some(undo), false),
        ] {
            let mut h = Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc));
            switch_to_metadata(&mut h);
            h.state_mut().metadata.issues = issue
                .map(|name| InputIssue {
                    name: name.into(),
                    error: locked.clone(),
                })
                .into_iter()
                .collect();
            h.state_mut().metadata.last_error = error.map(ToOwned::to_owned);
            h.run();
            let case = format!("{w}x{h_px} @{ppp}x, issue {issue:?}, error {error:?}");
            assert_empty_note_above_bar(&mut h, note, "フォルダーを選ぶ", fits, &case);
        }
    }
}

/// Quality gate B1 (§7.2) for Convert's empty state: its note shows above the execution
/// bar at every size and zoom, also under a preset's notice two lines tall. When a very
/// long preset name makes the notice taller, the sheet scrolls to it.
#[test]
fn b1_convert_empty_state_note_stays_above_the_bar() {
    let note = "処理はこの PC の中だけで行います。元のファイルは変更しません。";
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let compact_height = h_px < 420.0;
        for (notice, fits) in [
            (None, !compact_height),
            (Some("変換プリセット「冬の EP」を適用しました。"), !compact_height),
            (
                Some("変換プリセット「冬の EP」を適用しました。ルール 2 件と出力ファイル名の書式も適用しました。"),
                !compact_height,
            ),
            (
                Some("変換プリセット「冬の夜の静かな計器マスタリング最終確認用_Winter_Night_Quiet_Instrument_Mastering_Final_Verification_2026-11-30」を適用しました。このプリセットのルールは書式を読み取れないため、使っていません。"),
                false,
            ),
        ] {
            let mut h = Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc));
            h.state_mut().view.preset_notice = notice.map(ToOwned::to_owned);
            h.run();
            let case = format!("{w}x{h_px} @{ppp}x, notice {notice:?}");
            assert_empty_note_above_bar(&mut h, note, "WAV ファイルを選ぶ", fits, &case);
        }
    }
}

/// B1 for the notice band both workspaces share (§6.5): a message too long for one line
/// wraps before the close button, so no word runs under it.
#[test]
fn b1_a_long_notice_wraps_before_its_close_button() {
    let long = "変換プリセット「冬の EP」を適用しました。ルール 2 件と出力ファイル名の書式も適用しました。";
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        h.state_mut().view.preset_notice = Some(long.to_owned());
        h.run();
        let text = h.get_by_label(long).rect();
        let close = h.get_by_label("プリセット通知を閉じる").rect();
        assert!(
            text.right() <= close.left(),
            "{w}x{h_px} @{ppp}x: message {text:?} runs under the close button {close:?}"
        );
    }
}

/// B1 for the execution bar (§5.2): with tag, artwork and C2PA counts at once, no count
/// runs under ⋯ or the save button. Tag Edit's bar is the widest, as its button says
/// 「変更を確認して保存 (Ctrl+S)」.
#[test]
fn b1_the_change_counts_stay_clear_of_the_bar_buttons() {
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        switch_to_metadata(&mut h);
        let mut snap = make_snapshot(
            "01_op.mp3",
            crate::metadata::AudioFormat::Mp3,
            Some("Opening"),
            None,
            None,
        );
        snap.diagnostics.c2pa_locations.push("id3:GEOB".into());
        let first = seed_metadata_tracks(&mut h, vec![snap])[0];
        h.state_mut().metadata.selection.clear();
        h.state_mut()
            .apply_metadata(crate::session::metadata::MetadataCommand::ToggleSelect(
                first,
            ));
        h.state_mut().apply_metadata(
            crate::session::metadata::MetadataCommand::ApplyPatchToSelection {
                patch: Box::new(crate::metadata::TagPatch {
                    album: crate::metadata::FieldPatch::Set("Winter EP".into()),
                    ..crate::metadata::TagPatch::default()
                }),
                description: "album".into(),
                coalesce_key: None,
            },
        );
        let rev_before = h.state().metadata.revision();
        h.state_mut().apply_artwork_png_bytes(
            super::ArtworkPickerTarget::MetadataSelected(
                crate::session::metadata::ArtworkAttachMode::ReplaceFront,
            ),
            sample_png_bytes(64, 64),
        );
        wait_metadata_worker(&mut h, rev_before + 2);
        let bar = h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").rect();
        let in_bar = |role: Role| {
            h.query_all_by_role(role)
                .filter(|node| node.accesskit_node().has_bounds())
                .map(|node| {
                    (
                        node.accesskit_node().value().unwrap_or_default(),
                        node.rect(),
                    )
                })
                .filter(|(_, rect)| rect.y_range().intersects(bar.y_range()))
                .collect::<Vec<_>>()
        };
        let first_button = in_bar(Role::Button)
            .iter()
            .map(|(_, rect)| rect.left())
            .fold(f32::INFINITY, f32::min);
        for (text, rect) in in_bar(Role::Label) {
            if rect.left() < first_button {
                assert!(
                    rect.right() <= first_button,
                    "{w}x{h_px} @{ppp}x: {text:?} ends at {} under a button at {first_button}",
                    rect.right()
                );
            }
        }
        // What fits stays: the first count always, and every count in the default window.
        let kept: &[&str] = if w == 1120.0 {
            &["タグ変更 1", "ジャケット 1", "C2PA 除去 1"]
        } else {
            &["タグ変更 1"]
        };
        for count in kept {
            assert!(shows(&h, count), "{w}x{h_px} @{ppp}x: {count} is gone");
        }
    }
}

/// The idle Convert bar has no actions to fold into ⋯, so its counts keep the width the
/// row gives them: at 720 x 560 and 130%, 「C2PA 除去 1」 still shows.
#[test]
fn an_idle_convert_bar_keeps_its_counts_where_they_fit() {
    let mut h = Harness::builder()
        .with_size(vec2(720.0 / 1.3, 560.0 / 1.3))
        .with_pixels_per_point(1.3)
        .build_eframe(|cc| super::App::new(cc));
    queue(&mut h, &["01.wav", "02.wav"]);
    let id = h.state().session.track_ids()[0];
    let mut snap = make_snapshot(
        "01.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        None,
        None,
    );
    snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(vec![(id, Ok(Box::new(snap)))]));
    h.run();
    h.run();
    assert!(shows(&h, "C2PA 除去 1"));
}

/// B1 for the bar while converting: the file being written is named as fully as the
/// room beside the stop button allows, and never runs under it.
#[test]
fn b1_the_running_line_names_the_file_up_to_the_stop_button() {
    let long = "06_aurora_winter_night_quiet_instrument_final_master.wav";
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        for name in ["06_aurora.wav", long] {
            let mut h = Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc));
            queue(&mut h, &[name, "07.wav"]);
            let ids = to_running(&mut h);
            h.state_mut()
                .session
                .apply(WorkerEvent::ItemStarted(ids[0]));
            h.run_steps(3);
            let stop = h.get_by_label("変換を停止").rect();
            let line = h
                .query_all_by_role(Role::Label)
                .filter(|node| node.accesskit_node().has_bounds())
                .find(|node| {
                    node.accesskit_node()
                        .value()
                        .is_some_and(|v| v.ends_with("を処理中"))
                })
                .expect("the running line");
            let text = line.accesskit_node().value().unwrap_or_default();
            assert!(
                line.rect().right() <= stop.left(),
                "{w}x{h_px} @{ppp}x: {text:?} ends at {} under the button at {}",
                line.rect().right(),
                stop.left()
            );
            if name != long {
                assert_eq!(text, format!("{name} を処理中"), "{w}x{h_px} @{ppp}x");
            }
        }
    }
}

/// B1 for both tables: at every size and zoom, and with one to four output formats in
/// Convert, a row ends inside the window, so its ⋯ is never pushed out of view.
#[test]
fn b1_a_row_menu_stays_inside_the_window_with_every_format() {
    use crate::pipeline::OutputFormatKind;
    let more = [
        OutputFormatKind::Mp3,
        OutputFormatKind::Ogg,
        OutputFormatKind::Flac,
    ];
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let build = || {
            Harness::builder()
                .with_size(vec2(w, h_px))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc))
        };
        for extra in 0..=more.len() {
            let mut h = build();
            for kind in &more[..extra] {
                let formats = h.state().settings.formats.with(*kind);
                h.state_mut().settings.formats = formats;
            }
            queue(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
            h.run();
            let menu = h.get_by_label("01_opening.wav の操作メニュー").rect();
            assert!(
                menu.right() <= w,
                "{w}x{h_px} @{ppp}x, {} formats: ⋯ ends at {}",
                extra + 1,
                menu.right()
            );
        }
        let mut h = build();
        switch_to_metadata(&mut h);
        let snap = make_snapshot(
            "01_op.mp3",
            crate::metadata::AudioFormat::Mp3,
            Some("Opening"),
            None,
            None,
        );
        seed_metadata_tracks(&mut h, vec![snap]);
        let menu = h.get_by_label("01_op.mp3 の操作メニュー").rect();
        assert!(
            menu.right() <= w,
            "{w}x{h_px} @{ppp}x, Tag Edit: ⋯ ends at {}",
            menu.right()
        );
    }
}

/// Where the width leaves the artist no column (the smallest window at 150% with every
/// output format), an edit started on it, as F2 does, is dropped, not left unseen.
#[test]
fn an_edit_on_a_column_the_width_leaves_out_is_dropped() {
    use crate::pipeline::OutputFormatKind;
    for (w, h_px, ppp, kept) in [(480.0, 373.33, 1.5, false), (1120.0, 760.0, 1.0, true)] {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        for kind in [
            OutputFormatKind::Mp3,
            OutputFormatKind::Ogg,
            OutputFormatKind::Flac,
        ] {
            let formats = h.state().settings.formats.with(kind);
            h.state_mut().settings.formats = formats;
        }
        queue(&mut h, &["01_opening.wav"]);
        enter_tag_adjust(&mut h);
        let app = h.state_mut();
        let rows = app.session.track_rows(&app.settings);
        let resolved = app.session.resolve_track(&rows[0], &app.settings);
        app.view.convert_table.start_inline_edit(
            rows[0].id,
            super::queue::ConvertInlineColumn::Artist,
            &resolved,
        );
        h.run();
        assert_eq!(
            h.state().view.convert_table.inline_edit.is_some(),
            kept,
            "{w}x{h_px} @{ppp}x"
        );
    }
}

/// §4.6 at the smallest window: the tool panel shows its first format candidate and
/// 「適用」 without scrolling, above the execution bar.
#[test]
fn the_tool_panel_shows_a_candidate_and_apply_at_720x560() {
    let mut h = sized(720.0, 560.0);
    queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
    enter_tag_adjust(&mut h);
    h.get_by_label("ツール…").click();
    h.run();
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.run();
    let bar_top = h.get_by_label("変換を開始").rect().top();
    let candidate = h
        .get_all_by_label_contains("%track%_%title%")
        .next()
        .expect("a format candidate")
        .rect();
    let apply = h.get_by_label("プレビューを適用").rect();
    // The form scrolls above the result; a candidate laid out below its view ends past it.
    let result_top = h
        .get_all_by_label_contains("変わる曲")
        .next()
        .expect("the result line")
        .rect()
        .top();
    assert!(
        candidate.bottom() <= result_top && apply.bottom() <= bar_top,
        "candidate {candidate:?} (result at {result_top}) and 適用 {apply:?} (bar at {bar_top})"
    );
}

/// §5.6 U9 in Tag Edit: a failed save says why and what to do on a line under the
/// row, and the row menu's 「ファイルを読み込み直す」 reloads a file changed elsewhere.
#[test]
fn a_failed_tag_edit_row_explains_itself_and_reloads_from_its_menu() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale.wav");
    std::fs::write(
        &path,
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/metadata.wav"
        )),
    )
    .unwrap();
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let mut snap = make_snapshot(
        "stale.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Before"),
        None,
        None,
    );
    snap.path = path.clone();
    let ids = seed_metadata_tracks(&mut h, vec![snap]);
    let stale = ProcessingError::from(&crate::error::AppError::StaleFile {
        path,
        detail: "modified externally".into(),
    });
    h.state_mut().metadata.items[0].status =
        crate::session::metadata::MetadataEntryStatus::Failed(stale);
    h.run();

    assert!(shows(
        &h,
        "上書き保存できませんでした。読み込んだあとに、ファイルがほかのアプリで変更されました。行のメニューから「ファイルを読み込み直す」を選んでください。"
    ));
    assert!(shows(&h, "stale.wav の状態: 外部で更新"));
    assert!(shows(&h, "WAV、失敗"));
    assert!(!shows(&h, "modified externally"));

    h.get_by_label("stale.wav の操作メニュー").click();
    h.run();
    let rev_before = h.state().metadata.revision();
    h.get_by_label("ファイルを読み込み直す").click();
    h.step();
    wait_metadata_worker(&mut h, rev_before + 2);
    assert!(
        !shows(&h, "上書き保存できませんでした。"),
        "the row never reloaded"
    );
    let entry = h.state().metadata.entry(ids[0]).unwrap();
    assert!(!matches!(
        entry.status,
        crate::session::metadata::MetadataEntryStatus::Failed(_)
    ));
}

/// §4.6 below 900 px: the tool panel covers the status column, so the reason a tool
/// skips a file goes on the line under its row, left of the panel.
#[test]
fn a_narrow_tag_edit_sheet_shows_tool_reasons_beside_the_panel() {
    let mut h = sized(720.0, 560.0);
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        vec![make_snapshot(
            "readme.wav",
            crate::metadata::AudioFormat::Wav,
            None,
            None,
            None,
        )],
    );
    h.get_by_label("ツール…").click();
    h.run();
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.run();
    let panel_left = h.get_by_label("ツールを閉じる").rect().left() - 280.0;
    let reason = h
        .get_all_by_label("ファイル名が書式に合いません")
        .next()
        .expect("the reason under the row")
        .rect();
    assert!(
        reason.left() < panel_left,
        "the reason {reason:?} starts under the panel (left edge about {panel_left})"
    );
}

/// §6.5: a folder that cannot be opened from Tag Edit is reported in Tag Edit.
#[test]
fn opening_a_missing_files_folder_from_tag_edit_says_so_there() {
    let mut h = metadata_harness();
    switch_to_metadata(&mut h);
    let mut snap = make_snapshot(
        "gone.mp3",
        crate::metadata::AudioFormat::Mp3,
        None,
        None,
        None,
    );
    snap.path = tempfile::tempdir().unwrap().path().join("gone.mp3");
    seed_metadata_tracks(&mut h, vec![snap]);
    h.get_by_label("gone.mp3 の操作メニュー").click();
    h.run();
    h.get_by_label("ファイルの場所を開く").click();
    wait_for(
        &mut h,
        "ファイルの場所を開けませんでした。ファイルが移動または削除されていないか確認してください。",
    );
    assert!(h.state().view.open_folder_error.is_none());
}

/// §4.6 at the smallest window and 150%: the form scrolls, and 「適用」 stays in view
/// above the execution bar instead of scrolling away with it.
#[test]
fn the_tool_panel_keeps_apply_in_view_at_720x560_and_150_percent() {
    let (w, h_px) = (720.0 / 1.5, 560.0 / 1.5);
    let mut h = Harness::builder()
        .with_size(vec2(w, h_px))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
    enter_tag_adjust(&mut h);
    h.get_by_label("ツール…").click();
    h.run();
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.run();
    let bar_top = h.get_by_label("変換を開始").rect().top();
    let apply = h.get_by_label("プレビューを適用").rect();
    let close = h.get_by_label("ツールを閉じる").rect();
    assert!(
        apply.top() > close.bottom() && apply.bottom() <= bar_top,
        "適用 {apply:?} must sit under the panel heading {close:?} and above the bar at {bar_top}"
    );
}

/// Adds every part on screen whose outline is off the 4 px grid to `bad`. Only text
/// (it has no outline) and the containers that span what the window leaves are skipped,
/// so a part added later is measured without being named here.
fn collect_off_grid_parts(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    let off_grid = |v: f32| (v - (v / 4.0).round() * 4.0).abs() > 0.01;
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden()
            || !ak.has_bounds()
            || matches!(
                ak.role(),
                Role::Label | Role::TextRun | Role::GenericContainer | Role::Window
            )
        {
            continue;
        }
        let rect = node.rect();
        if off_grid(rect.width()) || off_grid(rect.height()) {
            bad.push(format!(
                "{state}: {:?} {:?} {:.1}x{:.1}",
                ak.role(),
                ak.label().unwrap_or_default(),
                rect.width(),
                rect.height()
            ));
        }
    }
    // A dialog's node has no bounds, so its frame is measured as the layer it opens on.
    for (layer, rect) in open_layers(h) {
        if off_grid(rect.width()) || off_grid(rect.height()) {
            bad.push(format!(
                "{state}: layer {:?} {:.1}x{:.1}",
                layer.id,
                rect.width(),
                rect.height()
            ));
        }
    }
    collect_touching_controls(h, state, bad);
}

/// Every layer open over the window (dialogs, menus, dropdowns, the narrow inspector)
/// with the rect it took, found without naming any of them.
fn open_layers(h: &App<'_>) -> Vec<(egui::LayerId, egui::Rect)> {
    h.ctx.memory(|memory| {
        memory
            .areas()
            .visible_layer_ids()
            .into_iter()
            .filter(|layer| layer.order != egui::Order::Background)
            .filter_map(|layer| memory.area_rect(layer.id).map(|rect| (layer, rect)))
            .collect()
    })
}

/// Adds every two controls of the inspector (at 1120 wide) that sit side by side closer
/// than the grid's smallest gap (§5.5: 4, 8, 12, 16, 24, 32) to `bad`: two fields that
/// touch read as one, and a field's ⋯ that touches the next field reads as that one's.
fn collect_touching_controls(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    let controls: Vec<_> = h
        .root()
        .children_recursive()
        .filter(|node| {
            let ak = node.accesskit_node();
            !ak.is_hidden()
                && ak.has_bounds()
                && node.rect().left() >= 1120.0 - super::INSPECTOR_WIDTH
                && matches!(
                    ak.role(),
                    Role::Button
                        | Role::ComboBox
                        | Role::TextInput
                        | Role::MultilineTextInput
                        | Role::CheckBox
                        | Role::RadioButton
                )
        })
        .map(|node| {
            (
                node.accesskit_node().label().unwrap_or_default(),
                node.rect(),
            )
        })
        .collect();
    for (a_label, a) in &controls {
        for (b_label, b) in &controls {
            let gap = b.left() - a.right();
            if a.y_range().intersects(b.y_range())
                && (0.0..super::theme::SPACE_1 - 0.01).contains(&gap)
            {
                bad.push(format!(
                    "{state}: {a_label:?} {a:?} touches {b_label:?} {b:?}"
                ));
            }
        }
    }
}

/// Quality gate B3 (§5.5, §7.2) for every part, not a sample: at 1120x760 and 100%, each
/// field, button, box, table cell and scroll bar of both workspaces has an outline on the
/// 4 px grid. The states open what the inspectors fold away (そのほかの項目, 拡張タグ,
/// ファイルの診断), every tool, the inline editor, the filters, the save history, the
/// 詳細設定 panel and the preset dialog.
#[test]
fn b3_every_part_outline_lands_on_the_4px_grid_at_1120x760() {
    use super::tools::ToolKind;
    const TOOLS: [ToolKind; 6] = [
        ToolKind::FilenameToTag,
        ToolKind::TextList,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];
    // A state set from outside takes two passes to lay out.
    fn settle(h: &mut App<'_>) {
        h.run();
        h.run();
    }
    let mut bad = Vec::new();

    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01.wav", "02.wav"]);
    // Default ConvertFocus has zero tag TextInputs (A22); measure its 2-pane parts first.
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 0);
    collect_off_grid_parts(&h, "変換・既定2ペイン", &mut bad);
    // Enter TagAdjust so the inspector's fields and tools are measured on the 4 px grid too.
    enter_tag_adjust(&mut h);
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 4);
    collect_off_grid_parts(&h, "変換・すべての曲", &mut bad);
    checkbox(&h, "01.wav を選択").click();
    h.run();
    collect_off_grid_parts(&h, "変換・1 曲", &mut bad);
    h.state_mut().view.inspector.convert_advanced_open = true;
    h.state_mut().view.inspector.convert_custom_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "変換・項目を開いた", &mut bad);
    h.key_press(Key::F2);
    h.run();
    assert!(h.query_by_label("01.wav のタイトルを編集").is_some());
    collect_off_grid_parts(&h, "変換・表の編集", &mut bad);
    h.key_press(Key::Escape);
    h.run();
    for kind in TOOLS {
        h.state_mut().view.convert_tools.active_tool = Some(kind);
        settle(&mut h);
        collect_off_grid_parts(&h, &format!("変換・{kind:?}"), &mut bad);
    }
    h.state_mut().view.convert_tools.active_tool = None;
    h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
    settle(&mut h);
    {
        use crate::pipeline::OutputFormatKind;
        let settings = &mut h.state_mut().settings;
        settings.formats = settings
            .formats
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
        settings.mp3_mode = crate::session::Mp3Mode::Vbr;
    }
    h.state_mut().view.advanced_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "変換・詳細設定", &mut bad);
    let slider = h.get_by_role_and_label(Role::Slider, "VBR 音質").rect();
    let signal = super::theme::palette(&h.ctx).signal;
    let handle = h
        .output()
        .shapes
        .iter()
        .find_map(|clip| match &clip.shape {
            egui::Shape::Rect(shape)
                if shape.stroke.color == signal && slider.contains_rect(shape.rect) =>
            {
                Some(shape.rect)
            }
            _ => None,
        })
        .expect("the painted VBR handle");
    assert!(
        (handle.width() - 20.0).abs() < 0.01 && (handle.height() - 24.0).abs() < 0.01,
        "VBR handle must be 20 × 24, got {handle:?}"
    );
    h.state_mut().view.advanced_open = false;
    h.state_mut().view.preset_modal_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "変換・プリセット", &mut bad);

    let mut h = sized(1120.0, 760.0);
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        vec![
            make_snapshot(
                "01_op.wav",
                crate::metadata::AudioFormat::Wav,
                Some("Opening"),
                Some("Nayu"),
                None,
            ),
            make_snapshot(
                "02_ed.mp3",
                crate::metadata::AudioFormat::Mp3,
                Some("Ending"),
                Some("Nayu"),
                None,
            ),
        ],
    );
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 4);
    collect_off_grid_parts(&h, "タグ編集・選択なし", &mut bad);
    checkbox(&h, "表示中の全ファイルを選択").click();
    h.run();
    collect_off_grid_parts(&h, "タグ編集・2 曲", &mut bad);
    checkbox(&h, "02_ed.mp3 を選択").click();
    h.run();
    h.state_mut().view.inspector.advanced_open = true;
    h.state_mut().view.inspector.custom_open = true;
    h.state_mut().view.inspector.diagnostics_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "タグ編集・項目を開いた", &mut bad);
    h.key_press(Key::F2);
    h.run();
    assert!(h.query_by_label("01_op.wav のタイトルを編集").is_some());
    collect_off_grid_parts(&h, "タグ編集・表の編集", &mut bad);
    h.key_press(Key::Escape);
    h.run();
    h.state_mut().view.table.filter_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "タグ編集・絞り込み", &mut bad);
    for kind in TOOLS {
        h.state_mut().view.tools.active_tool = Some(kind);
        settle(&mut h);
        collect_off_grid_parts(&h, &format!("タグ編集・{kind:?}"), &mut bad);
    }
    h.state_mut().view.tools.active_tool = None;
    h.state_mut().view.tools.history_open = true;
    settle(&mut h);
    collect_off_grid_parts(&h, "タグ編集・保存履歴", &mut bad);

    assert!(
        bad.is_empty(),
        "B3: {} outlines off the 4 px grid at 1120x760:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// A save preview of one WAV file whose title changes and whose C2PA is removed.
fn one_file_save_plan() -> crate::metadata::BatchEditPlan {
    use crate::metadata::{
        AudioFormat, AudioStreamInfo, BatchEditOptions, BatchEditPlan, ContainerDiagnostics,
        FileDiff, FileRevision, PlannedFileEdit, TrackMetadata,
    };
    let path = PathBuf::from("C:/music/01_op.wav");
    let before = TrackMetadata {
        title: Some("Opening".into()),
        ..TrackMetadata::default()
    };
    let after = TrackMetadata {
        title: Some("New".into()),
        ..before.clone()
    };
    BatchEditPlan {
        items: vec![PlannedFileEdit {
            path: path.clone(),
            format: AudioFormat::Wav,
            expected_revision: FileRevision::from_bytes(b"x", 0),
            audio_info: AudioStreamInfo::default(),
            diff: FileDiff::compute(path, &before, &after, vec!["riff:C2PA".into()], Vec::new()),
            before_metadata: before,
            after_metadata: after,
            needs_metadata_write: true,
            rename_to: None,
            is_case_only_rename: false,
            warnings: Vec::new(),
            diagnostics: ContainerDiagnostics {
                c2pa_locations: vec!["riff:C2PA".into()],
                ..ContainerDiagnostics::default()
            },
        }],
        affected_count: 1,
        unchanged_count: 0,
        rename_count: 0,
        c2pa_removal_count: 1,
        warnings: Vec::new(),
        options: BatchEditOptions::default(),
    }
}

/// Opens a menu or dropdown, measures everything on screen with it open, and closes it.
fn collect_off_grid_parts_with_open(
    h: &mut App<'_>,
    role: Role,
    label: &str,
    state: &str,
    bad: &mut Vec<String>,
) {
    h.query_by_role_and_label(role, label)
        .unwrap_or_else(|| panic!("{state}: no {label}"))
        .click();
    h.run();
    h.run();
    collect_off_grid_parts(h, &format!("{state}・{label}"), bad);
    // A second click closes it; Esc would also close the panel or selection behind it.
    h.get_by_role_and_label(role, label).click();
    h.run();
}

/// Quality gate B3 for what the first walk leaves shut: every menu and dropdown open
/// (each ⋯, ほかのツール…, フォルダーを追加…, the presets, the silence lengths, the
/// tools' and 詳細設定's choices, the artwork's kind and optimisation), the §7.2 states
/// past the inspector (empty, a notice, F1, ready, running, done with a failure, the
/// save preview with its options). The menus used to grow as wide as the window let
/// them (586 px) and the dropdowns' items sat 2 px off the box that opened them.
#[test]
fn b3_open_menus_and_the_run_states_land_on_the_4px_grid_at_1120x760() {
    use super::tools::ToolKind;
    let mut bad = Vec::new();

    let mut h = sized(1120.0, 760.0);
    collect_off_grid_parts(&h, "変換・空", &mut bad);
    let outline_color = super::theme::palette(&h.ctx).line_control;
    let ruler_outline = h
        .output()
        .shapes
        .iter()
        .find_map(|clip| match &clip.shape {
            egui::Shape::Rect(shape)
                if shape.stroke.color == outline_color && shape.rect.width() > 260.0 =>
            {
                Some(shape.rect)
            }
            _ => None,
        })
        .expect("painted empty sheet drop-zone or ruler outline");
    assert!(
        (ruler_outline.width() % 4.0).abs() < 0.01,
        "empty sheet outline: {ruler_outline:?}"
    );
    collect_off_grid_parts_with_open(&mut h, Role::Button, "表示設定", "変換・空", &mut bad);
    h.state_mut().view.preset_notice = Some("変換プリセット「冬の EP」を適用しました。".into());
    h.run();
    collect_off_grid_parts(&h, "変換・通知", &mut bad);
    h.state_mut().view.preset_notice = None;
    h.state_mut().view.keys_open = true;
    h.run();
    h.run();
    collect_off_grid_parts(&h, "変換・F1", &mut bad);
    h.state_mut().view.keys_open = false;
    h.run();

    queue(&mut h, &["01.wav", "02.wav"]);
    collect_off_grid_parts_with_open(
        &mut h,
        Role::Button,
        "01.wav の操作メニュー",
        "変換・追加",
        &mut bad,
    );
    enter_tag_adjust(&mut h);
    for label in [
        "01.wav の操作メニュー",
        "タイトル の操作",
        "ジャケットの操作",
        "ほかのツール…",
    ] {
        collect_off_grid_parts_with_open(&mut h, Role::Button, label, "変換・タグ調整", &mut bad);
    }
    for (kind, label) in [
        (ToolKind::TagToTag, "変更する項目"),
        (ToolKind::ReplaceClean, "置換の対象"),
    ] {
        h.state_mut().view.convert_tools.active_tool = Some(kind);
        h.run();
        h.run();
        collect_off_grid_parts_with_open(&mut h, Role::ComboBox, label, "変換・ツール", &mut bad);
    }
    h.state_mut().view.convert_tools.active_tool = None;
    h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
    h.run();
    {
        use crate::pipeline::OutputFormatKind;
        let settings = &mut h.state_mut().settings;
        settings.formats = settings
            .formats
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
    }
    for label in [
        "ビットレート",
        "OGG 音質",
        "OGG タグ出力",
        "WAV タグ書き込み方式",
        "ID3v2 バージョン",
    ] {
        // Esc closes 詳細設定 along with the dropdown.
        h.state_mut().view.advanced_open = true;
        h.run();
        h.run();
        collect_off_grid_parts_with_open(&mut h, Role::ComboBox, label, "変換・詳細設定", &mut bad);
    }
    to_ready(&mut h);
    collect_off_grid_parts(&h, "変換・出力先の確認", &mut bad);

    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01.wav", "02.wav", "03.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/01.nomayeah.wav")));
    collect_off_grid_parts(&h, "変換・実行中", &mut bad);
    finish(&mut h, ids[1], Err(failure("x", true)));
    finish(&mut h, ids[2], Ok(report("C:/audio/03.nomayeah.wav")));
    end_run(&mut h);
    collect_off_grid_parts(&h, "変換・完了", &mut bad);
    collect_off_grid_parts_with_open(
        &mut h,
        Role::Button,
        "01.wav の操作メニュー",
        "変換・完了",
        &mut bad,
    );
    open_detail_row(&mut h, "01.wav");
    collect_off_grid_parts(&h, "変換・完了の 1 曲", &mut bad);

    let mut h = sized(1120.0, 760.0);
    switch_to_metadata(&mut h);
    collect_off_grid_parts(&h, "タグ編集・空", &mut bad);
    collect_off_grid_parts_with_open(
        &mut h,
        Role::ComboBox,
        "プリセットを選択",
        "タグ編集・空",
        &mut bad,
    );
    collect_off_grid_parts_with_open(
        &mut h,
        Role::Button,
        "フォルダーを追加…",
        "タグ編集・空",
        &mut bad,
    );
    let mut snap = make_snapshot(
        "01_op.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Opening"),
        Some("Nayu"),
        None,
    );
    snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
    let second = make_snapshot(
        "02_ed.mp3",
        crate::metadata::AudioFormat::Mp3,
        Some("Ending"),
        None,
        None,
    );
    let first = seed_metadata_tracks(&mut h, vec![snap, second])[0];
    // Esc may clear Tag Edit's selection along with a menu, so it is set again where it counts.
    let select_first = |h: &mut App<'_>| {
        h.state_mut().metadata.selection.clear();
        h.state_mut()
            .apply_metadata(crate::session::metadata::MetadataCommand::ToggleSelect(
                first,
            ));
        h.run();
    };
    select_first(&mut h);
    for label in [
        "タイトル の操作",
        "01_op.wav の操作メニュー",
        "ほかのツール…",
    ] {
        select_first(&mut h);
        collect_off_grid_parts_with_open(&mut h, Role::Button, label, "タグ編集・1 曲", &mut bad);
    }
    h.state_mut().view.tools.active_tool = Some(ToolKind::TagToFilename);
    h.run();
    h.run();
    collect_off_grid_parts_with_open(
        &mut h,
        Role::ComboBox,
        "名前が重なったとき",
        "タグ編集・ツール",
        &mut bad,
    );
    h.state_mut().view.tools.active_tool = None;
    h.state_mut().view.table.filter_open = true;
    h.run();
    h.run();
    collect_off_grid_parts_with_open(
        &mut h,
        Role::ComboBox,
        "形式で絞り込む",
        "タグ編集・絞り込み",
        &mut bad,
    );
    h.state_mut().view.table.filter_open = false;
    select_first(&mut h);
    h.state_mut().apply_artwork_png_bytes(
        super::ArtworkPickerTarget::MetadataSelected(
            crate::session::metadata::ArtworkAttachMode::ReplaceFront,
        ),
        sample_png_bytes(64, 64),
    );
    wait_for(&mut h, "64×64");
    // 裏表紙や追加の画像… opens the strip that holds the kind dropdown.
    h.state_mut().view.inspector.show_picture_strip = true;
    h.run();
    h.run();
    collect_off_grid_parts_with_open(
        &mut h,
        Role::ComboBox,
        "種類",
        "タグ編集・ジャケット",
        &mut bad,
    );
    select_first(&mut h);
    h.get_by_label("ジャケットの操作").click();
    h.run();
    h.get_by_label("最適化…").click();
    wait_for(&mut h, "ジャケット最適化");
    collect_off_grid_parts(&h, "タグ編集・最適化", &mut bad);
    // B1: the optimisation rows fit the inspector, so no field, ⋯ or dropdown is pushed
    // past its inner edge (they used to run 32 px over).
    let edge = 1120.0 - super::theme::SPACE_4;
    for role in [Role::Button, Role::ComboBox, Role::TextInput] {
        for node in h.query_all_by_role(role) {
            assert!(
                node.rect().right() <= edge + 0.01,
                "{:?} ends at {}",
                node.accesskit_node().label(),
                node.rect().right()
            );
        }
    }
    // Its sibling, 画像を抽出…, takes the same place.
    h.get_by_label("ジャケットの操作").click();
    h.run();
    h.get_by_label("画像を抽出…").click();
    h.run();
    h.run();
    collect_off_grid_parts(&h, "タグ編集・画像の抽出", &mut bad);
    h.key_press(Key::Escape);
    h.run();

    let plan = one_file_save_plan();
    h.state_mut().metadata.phase =
        crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(plan));
    h.run();
    collect_off_grid_parts(&h, "タグ編集・保存前", &mut bad);
    h.get_by_label("詳細上書き保存オプション（バックアップ・WAV / ID3 方式）")
        .click();
    h.run();
    h.run();
    for label in ["フルバックアップ (.bak)", "WAV 方式", "ID3v2", "MP3 ID3v1"] {
        collect_off_grid_parts_with_open(
            &mut h,
            Role::ComboBox,
            label,
            "タグ編集・保存前",
            &mut bad,
        );
    }
    // The B1 walk's dialogs, menus and panels too, so a frame no node bounds is measured.
    walk_every_overlay(1120.0, 760.0, 1.0, &mut |h, state| {
        collect_off_grid_parts(h, &format!("一巡・{state}"), &mut bad);
    });

    assert!(
        bad.is_empty(),
        "B3: {} outlines off the 4 px grid at 1120x760:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// §4.9 OGG-only tag-less guard + C10 single quick button.
#[test]
fn ogg_only_tagless_bar_disables_inspector_and_quick_button_enables_tags() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["bgm.wav"]);
    check(&mut h, "OGG");
    check(&mut h, "WAV");
    enter_tag_adjust(&mut h);

    assert!(shows(
        &h,
        "OGG にはタグを書き込まない設定（既定）のため、ここでの編集は出力に反映されません。"
    ));
    assert!(shows(&h, "タグ編集オフ"));
    assert_eq!(h.query_all_by_role(Role::TextInput).count(), 0);
    // C10: exactly one switch button on screen (not duplicated between bar and inspector)
    assert_eq!(h.get_all_by_label("タグを書き込む設定へ切替").count(), 1);

    h.get_by_label("タグを書き込む設定へ切替").click();
    h.run();
    assert_eq!(
        settings(&h).metadata_options.ogg_metadata_mode,
        crate::metadata::OggMetadataMode::TextOnly
    );
    assert!(h.query_by_label("タイトル").is_some());
}

/// §4.2 narrow viewport (< 900 px) collapses inspector in TagAdjust and opens overlay on "編集" or Alt+Enter.
#[test]
fn narrow_viewport_opens_convert_inspector_via_edit_button_and_alt_enter() {
    let mut h = sized(720.0, 560.0);
    queue(&mut h, &["narrow.wav"]);
    enter_tag_adjust(&mut h);
    assert!(h.query_by_label("タイトル").is_none());

    h.get_by_label("編集").click();
    h.run();
    assert!(h.query_by_label("タイトル").is_some());

    h.key_press(Key::Escape);
    h.run();
    assert!(h.query_by_label("タイトル").is_none());

    h.key_combination_modifiers(egui::Modifiers::ALT, &[Key::Enter]);
    h.run();
    assert!(h.query_by_label("タイトル").is_some());
}

/// §8.2 #6, G5: a preset's rules reach the session, and the notice says so.
#[test]
fn preset_rules_are_applied_to_the_session_and_announced_in_convert_mode() {
    use crate::metadata::actions::{FieldScope, TagAction};
    use crate::preset::{ConvertPresetPayload, Preset, PresetKind, PresetPayload};

    let mut h = sized(1120.0, 760.0);
    let mut payload = ConvertPresetPayload::default();
    payload.transform_actions.push(TagAction::TrimWhitespace {
        fields: FieldScope::AllTextFields,
        collapse_internal_spaces: false,
    });
    h.state_mut().presets.push(Preset {
        name: "ルール付きプリセット".to_owned(),
        kind: PresetKind::Convert,
        description: None,
        builtin: false,
        payload: PresetPayload::Convert(Box::new(payload)),
    });
    h.run();

    // Open Preset Management modal from Left Panel and apply the custom preset.
    h.get_by_label("プリセットの登録・管理").click();
    h.run();
    h.run();
    let apply_btn = h
        .query_all_by_role_and_label(Role::Button, "適用")
        .last()
        .expect("custom preset apply button");
    apply_btn.scroll_to_me();
    h.run();
    h.query_all_by_role_and_label(Role::Button, "適用")
        .last()
        .unwrap()
        .click();
    h.run();
    assert!(shows(
        &h,
        "変換プリセット「ルール付きプリセット」を適用しました。ルール 1 件も適用しました。"
    ));
    assert_eq!(
        h.state().session.rules(),
        [TagAction::TrimWhitespace {
            fields: FieldScope::AllTextFields,
            collapse_internal_spaces: false,
        }]
    );

    // Saving the current setup keeps the rules and the output name format (G5).
    h.state_mut()
        .session
        .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
    let payload = h.state().current_convert_preset();
    assert_eq!(payload.transform_actions.len(), 1);
    assert_eq!(payload.filename_template.as_deref(), Some("%title%"));
}

// --- Stage 2 Quality Gates & Features (A8, B8, §4.3, §4.7, §8.2 #5) --------------

/// §4.7 & §8.2 #5: Convert Confirmation View groups identical changes once at the top,
/// isolates per-track diffs, surfaces empty-title & format-limitation notices, and expands rows.
#[test]
fn stage2_confirm_view_groups_common_changes_shows_unique_diffs_and_format_notices() {
    let mut h = sized(1120.0, 760.0);
    // Select WAV + OGG (default tag-less) so OGG format notice is exercised alongside WAV tags
    check(&mut h, "OGG");
    queue(&mut h, &["01_opening.wav", "02_night.wav", "03_ending.wav"]);
    let ids: Vec<EntryId> = h.state().session.files.iter().map(|f| f.id).collect();
    let mut s0 = make_snapshot(
        "01_opening.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        Some("Nayu"),
        None,
    );
    s0.path = PathBuf::from("C:/audio/01_opening.wav");
    s0.diagnostics.c2pa_locations.push("riff:C2PA".into());
    let mut s1 = make_snapshot(
        "02_night.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        Some("Nayu"),
        None,
    );
    s1.path = PathBuf::from("C:/audio/02_night.wav");
    s1.diagnostics.c2pa_locations.push("riff:C2PA".into());
    let mut s2 = make_snapshot(
        "03_ending.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        Some("Nayu"),
        None,
    );
    s2.path = PathBuf::from("C:/audio/03_ending.wav");
    s2.diagnostics.c2pa_locations.push("riff:C2PA".into());
    h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![
        (ids[0], Ok(Box::new(s0))),
        (ids[1], Ok(Box::new(s1))),
        (ids[2], Ok(Box::new(s2))),
    ]));
    enter_tag_adjust(&mut h);

    // Common Album across all 3 tracks ("すべての曲" batch layer)
    h.get_by_label("アルバム").click();
    h.run();
    h.get_by_label("アルバム").type_text("Winter EP");
    h.run();

    // Per-track Title on Track 1 and Track 2; leave Track 3 title empty
    checkbox(&h, "01_opening.wav を選択").click();
    h.run();
    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Opening");
    h.run();

    checkbox(&h, "01_opening.wav、選択済み").click();
    h.run();
    checkbox(&h, "02_night.wav を選択").click();
    h.run();
    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Night Drive");
    h.run();

    to_ready(&mut h);

    // 1. Common folder and common changes hoisted once above the confirmation table
    assert!(shows(&h, "出力先"));
    assert!(shows(&h, "全 3 曲に共通"));
    let common_album = h.get_by_label("アルバム").rect();
    let common_value = h.get_by_label("Winter EP").rect();
    assert_eq!(common_album.left(), common_value.left());
    assert!(common_album.bottom() <= common_value.top());
    assert!(shows(&h, "[自動] AI 来歴情報（C2PA）を除去"));

    // 2. 1 row = 1 track (even with WAV + OGG)
    assert_eq!(h.get_all_by_role(Role::ListItem).count(), 3);
    assert!(shows(&h, "01_opening.nomayeah.wav / .ogg"));
    assert!(shows(&h, "タイトル  未入力 → Opening"));
    assert!(shows(&h, "タイトル  未入力 → Night Drive"));
    assert!(shows(&h, "この曲だけの変更なし"));
    assert!(shows(&h, "タイトルが空です"));
    assert!(shows(&h, "OGG はタグなし設定のためタグを書き込みません"));

    // 3. Expanding Track 1 shows full vertical before -> after diff including common Album + C2PA
    h.get_by_label("01_opening.nomayeah.wav / .ogg の詳細を開く")
        .click();
    h.run();
    assert!(shows(&h, "未入力 → Winter EP"));
    assert!(shows(&h, "riff:C2PA"));

    // 4. Switching WAV policy to LIST/INFO only surfaces unsupported-field notice
    h.get_by_label("設定に戻る").click();
    h.run();
    h.state_mut().settings.metadata_options.wav_tag_policy =
        crate::metadata::WavTagPolicy::ListInfoOnly;
    let patch = crate::metadata::TagPatch {
        composer: crate::metadata::FieldPatch::Set("Composer X".into()),
        ..crate::metadata::TagPatch::default()
    };
    h.state_mut().session.apply(Command::ApplyMetadataEdit {
        scope: crate::session::EditScope::Batch,
        patch: Box::new(patch),
    });
    h.run();
    to_ready(&mut h);
    assert!(shows(
        &h,
        "WAV (LIST/INFO) に入らない項目があります（作曲者）"
    ));
}

/// §4.7: when tracks come from multiple folders, header says mixed folders and each row
/// prefixes its trailing two directory segments.
#[test]
fn stage2_confirm_view_handles_mixed_folders_with_trailing_two_dirs() {
    let mut h = sized(1120.0, 760.0);
    #[cfg(windows)]
    let (p1, p2) = (
        PathBuf::from(r"C:\Music\WinterEP\01_opening.wav"),
        PathBuf::from(r"D:\Archive\2026\Bonus\02_bonus.wav"),
    );
    #[cfg(not(windows))]
    let (p1, p2) = (
        PathBuf::from("/Music/WinterEP/01_opening.wav"),
        PathBuf::from("/Archive/2026/Bonus/02_bonus.wav"),
    );
    let items = vec![
        WavItem {
            path: p1,
            name: "01_opening.wav".to_owned(),
            size: 1024,
        },
        WavItem {
            path: p2,
            name: "02_bonus.wav".to_owned(),
            size: 1024,
        },
    ];
    h.state_mut().session.apply(Command::Add(items, Vec::new()));
    h.run();

    to_ready(&mut h);
    assert!(shows(&h, "複数のフォルダー"));
    #[cfg(windows)]
    {
        assert!(shows(&h, r"Music\WinterEP\01_opening.nomayeah.wav"));
        assert!(shows(&h, r"2026\Bonus\02_bonus.nomayeah.wav"));
    }
    #[cfg(not(windows))]
    {
        assert!(shows(&h, "Music/WinterEP/01_opening.nomayeah.wav"));
        assert!(shows(&h, "2026/Bonus/02_bonus.nomayeah.wav"));
    }
}

/// §4.7: Tag Edit save confirmation shares the inline Confirmation View (no modal backdrop),
/// hoists common changes across 2+ files, and supports Esc / Ctrl+Enter keyboard actions.
#[test]
fn stage2_tag_edit_confirm_view_hoists_common_changes_and_responds_to_esc() {
    use crate::metadata::{
        AudioFormat, BatchEditOptions, BatchEditPlan, FileDiff, PlannedFileEdit, TrackMetadata,
    };
    let mut h = sized(1120.0, 760.0);
    switch_to_metadata(&mut h);
    let s1 = make_snapshot("01.wav", AudioFormat::Wav, Some("Old1"), None, None);
    let s2 = make_snapshot("02.wav", AudioFormat::Wav, Some("Old2"), None, None);
    seed_metadata_tracks(&mut h, vec![s1.clone(), s2.clone()]);

    let a1 = TrackMetadata {
        title: Some("Track One".into()),
        album: Some("Shared EP".into()),
        ..s1.metadata.clone()
    };
    let a2 = TrackMetadata {
        title: Some("Track Two".into()),
        album: Some("Shared EP".into()),
        ..s2.metadata.clone()
    };
    let d1 = FileDiff::compute(s1.path.clone(), &s1.metadata, &a1, Vec::new(), Vec::new());
    let d2 = FileDiff::compute(s2.path.clone(), &s2.metadata, &a2, Vec::new(), Vec::new());
    let plan = BatchEditPlan {
        items: vec![
            PlannedFileEdit {
                path: s1.path.clone(),
                format: AudioFormat::Wav,
                expected_revision: s1.revision.clone(),
                audio_info: s1.audio_info.clone(),
                before_metadata: s1.metadata.clone(),
                after_metadata: a1,
                diff: d1,
                needs_metadata_write: true,
                rename_to: None,
                is_case_only_rename: false,
                warnings: Vec::new(),
                diagnostics: s1.diagnostics.clone(),
            },
            PlannedFileEdit {
                path: s2.path.clone(),
                format: AudioFormat::Wav,
                expected_revision: s2.revision.clone(),
                audio_info: s2.audio_info.clone(),
                before_metadata: s2.metadata.clone(),
                after_metadata: a2,
                diff: d2,
                needs_metadata_write: true,
                rename_to: None,
                is_case_only_rename: false,
                warnings: Vec::new(),
                diagnostics: s2.diagnostics.clone(),
            },
        ],
        affected_count: 2,
        unchanged_count: 0,
        rename_count: 0,
        c2pa_removal_count: 0,
        warnings: Vec::new(),
        options: BatchEditOptions::default(),
    };

    h.state_mut().metadata.phase =
        crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(plan));
    h.run();

    assert!(shows(&h, "変更を確認して上書き保存"));
    assert!(shows(&h, "全 2 ファイルに共通"));
    assert!(shows(&h, "アルバム"));
    assert!(shows(&h, "Shared EP"));
    assert!(shows(&h, "タイトル  Old1 → Track One"));
    assert!(shows(&h, "タイトル  Old2 → Track Two"));
    assert!(h.query_by_label("確認ダイアログ背景").is_none());

    // Pressing Esc cancels save preview and returns cleanly to Tag Edit table
    h.key_press(Key::Escape);
    h.run();
    assert!(h.state().metadata.phase.is_idle());
}

/// §4.3 #1 & #2: header shows live conversion progress in BOTH workspaces; finished track can be
/// sent to Tag Edit while remaining tracks keep converting; busy Tag Edit notifies instead of dropping.
#[test]
fn stage2_header_shows_live_progress_across_workspaces_and_sends_finished_row_while_running() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01.wav", "02.wav", "03.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/01.nomayeah.wav")));
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(ids[1]));
    h.run_steps(2);

    // 1. Header shows "変換中 1 / 3" while in Convert mode
    assert!(shows(&h, "変換中 1 / 3"));

    // 2. Send finished row 01.wav to Tag Edit while 02.wav and 03.wav are still converting
    h.get_by_label("01.wav の操作メニュー").click();
    h.run();
    let rev_before = h.state().metadata.revision();
    h.get_by_label("出力ファイルのタグを編集").click();
    h.step();
    // SendPathsToMetadata triggers both ListHistory and ScanPaths on MetadataWorker;
    // wait for both jobs (and their repaint notifications) to finish before running.
    wait_metadata_worker(&mut h, rev_before + 4);

    // 3. Switched to Tag Edit, conversion still Running, header STILL displays "変換中 1 / 3"
    assert_eq!(h.state().view.mode, super::AppMode::Metadata);
    assert!(matches!(h.state().session.phase, Phase::Running { .. }));
    assert!(shows(&h, "変換中 1 / 3"));

    // 4. Clicking the header status indicator jumps back to Convert workspace
    h.get_by_label("変換中 1 / 3（クリックして表示）").click();
    h.run();
    assert_eq!(h.state().view.mode, super::AppMode::Convert);

    // 5. While Tag Edit is busy, attempting to send outputs shows a clear notice instead of silently dropping
    h.state_mut().metadata.phase = crate::session::metadata::MetadataPhase::Saving {
        done: 0,
        total: 1,
        stop_requested: false,
    };
    h.run();
    h.get_by_label("01.wav の操作メニュー").click();
    h.run();
    h.get_by_label("出力ファイルのタグを編集").click();
    h.run();
    assert_eq!(h.state().view.mode, super::AppMode::Convert);
    assert!(shows(&h, "タグ編集が処理中のため送れませんでした。"));

    // 6. Finish conversion while viewing Tag Edit -> header reflects "変換完了 3 件";
    //    when idle Convert views an active Tag Edit save, header shows "上書き保存中 0 / 1"
    finish(&mut h, ids[1], Ok(report("C:/audio/02.nomayeah.wav")));
    finish(&mut h, ids[2], Ok(report("C:/audio/03.nomayeah.wav")));
    end_run(&mut h);
    assert!(shows(&h, "上書き保存中 0 / 1"));
    h.state_mut().metadata.phase = crate::session::metadata::MetadataPhase::Idle;
    switch_to_metadata(&mut h);
    assert!(shows(&h, "変換完了 3 件"));
}

/// Quality gate A8 (§7.1): keyboard-only Tab/F2/Enter/Ctrl+Enter/Esc navigation reaches
/// tag editing, confirmation row expansion, return, and start without mouse clicks.
#[test]
fn a8_keyboard_only_controls_cover_tag_edit_confirm_expand_back_and_start() {
    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("01_key.wav");
    let p2 = dir.path().join("02_key.wav");
    std::fs::write(&p1, b"stub").unwrap();
    std::fs::write(&p2, b"stub").unwrap();

    let mut h = sized(1120.0, 760.0);
    h.state_mut().session.apply(Command::Add(
        vec![
            WavItem {
                path: p1.clone(),
                name: "01_key.wav".to_owned(),
                size: 2048,
            },
            WavItem {
                path: p2.clone(),
                name: "02_key.wav".to_owned(),
                size: 2048,
            },
        ],
        Vec::new(),
    ));
    let ids: Vec<EntryId> = h.state().session.files.iter().map(|f| f.id).collect();
    let mut s0 = make_snapshot(
        "01_key.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Key 1"),
        Some("Nayu"),
        None,
    );
    s0.path = p1;
    let mut s1 = make_snapshot(
        "02_key.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Key 2"),
        Some("Nayu"),
        None,
    );
    s1.path = p2;
    h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![
        (ids[0], Ok(Box::new(s0))),
        (ids[1], Ok(Box::new(s1))),
    ]));
    h.run();

    // 1. Tab through ConvertFocus to 「タグも整える」, open TagAdjust via Enter, then Tab
    //    to the inspector "アルバム" TextEdit (zero mouse clicks!).
    let mut reached_tag_adjust = false;
    for _ in 0..45 {
        h.key_press(Key::Tab);
        h.run();
        if h.query_by_label("タグも整える")
            .is_some_and(|node| node.is_focused())
        {
            reached_tag_adjust = true;
            break;
        }
    }
    assert!(
        reached_tag_adjust,
        "A8: Tab must reach the 「タグも整える」 button"
    );
    h.key_press(Key::Enter);
    h.run();
    h.run();

    let mut reached_album = false;
    for _ in 0..40 {
        h.key_press(Key::Tab);
        h.run();
        if h.get_by_label("アルバム").is_focused() {
            reached_album = true;
            break;
        }
    }
    assert!(
        reached_album,
        "A8: Tab must reach the inspector アルバム field"
    );

    // 2. Type common album via keyboard, then Tab to 「出力内容を確認…」 and press Enter
    //    to plan on the real worker and enter Confirmation View without any mouse clicks.
    h.get_by_label("アルバム").type_text("Keyboard EP");
    h.run();
    assert_eq!(
        h.state().session.batch_metadata_patch.album,
        crate::metadata::FieldPatch::Set("Keyboard EP".into())
    );

    let mut reached_confirm = false;
    for _ in 0..40 {
        h.key_press(Key::Tab);
        h.run();
        if h.query_by_label("出力内容を確認…")
            .is_some_and(|node| node.is_focused())
        {
            reached_confirm = true;
            break;
        }
    }
    assert!(
        reached_confirm,
        "A8: Tab must reach 「出力内容を確認…」 in the execution bar"
    );
    h.key_press(Key::Enter);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        h.run_steps(2);
        if matches!(h.state().session.phase, Phase::Ready(_)) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "A8: Enter on 「出力内容を確認…」 did not reach Confirmation View (phase: {:?})",
            h.state().session.phase
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        h.state()
            .worker
            .wait_idle(std::time::Duration::from_secs(5)),
        "A8: conversion worker did not finish notifying after Plan"
    );
    h.run();
    assert!(shows(&h, "全 2 曲に共通"));
    assert!(shows(&h, "アルバム"));
    assert!(shows(&h, "Keyboard EP"));

    // 3. Keyboard Tab to row 1 expand button and press Enter to open vertical diff
    let toggle_label = "01_key.nomayeah.wav の詳細を開く";
    let mut reached_toggle = false;
    for _ in 0..40 {
        h.key_press(Key::Tab);
        h.run();
        if h.get_by_label(toggle_label).is_focused() {
            reached_toggle = true;
            break;
        }
    }
    assert!(
        reached_toggle,
        "A8: Tab must reach confirmation row expand button"
    );
    h.key_press(Key::Enter);
    h.run();
    assert!(h
        .query_by_label("01_key.nomayeah.wav の詳細を閉じる")
        .is_some());

    // 4. Esc returns to Track Sheet; Ctrl+Enter starts Running directly without mouse
    h.key_press(Key::Escape);
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Idle));
    assert!(h.query_by_label("設定に戻る").is_none());

    // 5. Ready -> Ctrl+Enter starts Running without mouse (real worker may finish fast on stub files)
    to_ready(&mut h);
    assert!(h.state().session.last_summary.is_none());
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Enter]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        h.run_steps(2);
        if matches!(h.state().session.phase, Phase::Running { .. })
            || h.state().session.last_summary.is_some()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "A8: Ctrl+Enter in Ready did not start execution (phase: {:?})",
            h.state().session.phase
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Quality gate B8 (§7.2): 120-character title and 200-character nested path never push
/// buttons offscreen or collapse interactive controls across 720x560, 1120x760, and 150% zoom.
#[test]
fn b8_long_120_char_title_and_200_char_path_never_break_layout() {
    let long_title_120 = "冬の夜の静かな計器マスタリング最終確認トラック_Winter_Night_Quiet_Instrument_Mastering_Final_Verification_Track_0123456789_ABCDEFGHIJKLMNOPQRSTUVWX";
    assert!(
        long_title_120.chars().count() >= 120,
        "test fixture must be >= 120 chars"
    );
    let long_dir = r"C:\Users\user\Music\2026_Winter_Soundtrack_Mastering_Archive\Session_04_Final_Remaster_Deliverables_For_Distribution\Disc_01_Bonus_Instrumental_Edition\HighRes_96kHz_24bit_Masters";
    let long_name =
        "01_very_long_mastered_track_filename_without_spaces_for_b8_layout_verification.wav";
    let long_path = PathBuf::from(long_dir).join(long_name);
    assert!(
        long_path.display().to_string().chars().count() >= 200,
        "test fixture path must be >= 200 chars, got {}",
        long_path.display().to_string().chars().count()
    );

    for (w, h_px, ppp) in [
        (720.0_f32, 560.0_f32, 1.0_f32),
        (1120.0, 760.0, 1.0),
        (1120.0, 760.0, 1.5),
    ] {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        check(&mut h, "MP3");
        let items = vec![
            WavItem {
                path: long_path.clone(),
                name: long_name.to_owned(),
                size: 4096,
            },
            WavItem {
                path: PathBuf::from(long_dir)
                    .join("02_second_very_long_mastered_track_filename_for_b8_check.wav"),
                name: "02_second_very_long_mastered_track_filename_for_b8_check.wav".to_owned(),
                size: 4096,
            },
        ];
        h.state_mut().session.apply(Command::Add(items, Vec::new()));
        let ids: Vec<EntryId> = h.state().session.files.iter().map(|f| f.id).collect();
        let mut snap0 = make_snapshot(
            long_name,
            crate::metadata::AudioFormat::Wav,
            Some(long_title_120),
            Some("Nayu"),
            Some(long_title_120),
        );
        snap0.path = long_path.clone();
        let mut snap1 = make_snapshot(
            "02_second_very_long_mastered_track_filename_for_b8_check.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Short"),
            Some("Nayu"),
            Some(long_title_120),
        );
        snap1.path = PathBuf::from(long_dir)
            .join("02_second_very_long_mastered_track_filename_for_b8_check.wav");
        h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![
            (ids[0], Ok(Box::new(snap0))),
            (ids[1], Ok(Box::new(snap1))),
        ]));
        // Apply a 120-char common album + 120-char track title diff
        let batch = crate::metadata::TagPatch {
            album: crate::metadata::FieldPatch::Set(format!("{long_title_120}_NEW")),
            ..crate::metadata::TagPatch::default()
        };
        h.state_mut().session.apply(Command::ApplyMetadataEdit {
            scope: crate::session::EditScope::Batch,
            patch: Box::new(batch),
        });
        let ov = crate::metadata::TagPatch {
            title: crate::metadata::FieldPatch::Set(format!("{long_title_120}_EDITED")),
            ..crate::metadata::TagPatch::default()
        };
        h.state_mut().session.apply(Command::ApplyMetadataEdit {
            scope: crate::session::EditScope::Tracks(vec![ids[0]]),
            patch: Box::new(ov),
        });
        h.run();

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h_px));
        let confirm_btn = h.get_by_label("変換を開始").rect();
        assert!(
            screen.contains_rect(confirm_btn),
            "B8 ({w}x{h_px} @{ppp}x) Track Sheet: primary button {confirm_btn:?} overflowed viewport"
        );

        // Enter Ready Confirmation View and expand row 1 with 200-char path + 120-char title
        to_ready(&mut h);
        let export_btn = h.get_by_label("この内容で変換を開始").rect();
        let back_btn = h.get_by_label("設定に戻る").rect();
        assert!(
            screen.contains_rect(export_btn) && screen.contains_rect(back_btn),
            "B8 ({w}x{h_px} @{ppp}x) Confirm View collapsed: buttons overflowed {export_btn:?} / {back_btn:?}"
        );

        h.get_all_by_label_contains("の詳細を開く")
            .next()
            .expect("expand toggle button")
            .click();
        h.run();
        let export_btn_exp = h.get_by_label("この内容で変換を開始").rect();
        let back_btn_exp = h.get_by_label("設定に戻る").rect();
        assert!(
            screen.contains_rect(export_btn_exp) && screen.contains_rect(back_btn_exp),
            "B8 ({w}x{h_px} @{ppp}x) Confirm View expanded: buttons overflowed {export_btn_exp:?} / {back_btn_exp:?}"
        );
        assert_all_controls_at_least_32x32(&h, &format!("b8-confirm-{w}x{h_px}@{ppp}"));

        // Also verify Tag Edit PreviewingSave with expanded save options + expanded row keeps bottom bar visible
        let mut h_meta = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        let mut meta_snap = make_snapshot(
            "01_extremely_long_mastered_track_filename_with_many_segments_for_b8_check.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Old"),
            Some("Nayu"),
            Some("Old Album"),
        );
        meta_snap.path = long_path.clone();
        meta_snap
            .diagnostics
            .c2pa_locations
            .push("riff:C2PA".into());
        let mut meta_after = meta_snap.metadata.clone();
        meta_after.title = Some(format!("{long_title_120}_EDITED"));
        meta_after.album = Some(format!("{long_title_120}_NEW"));
        let meta_diff = crate::metadata::FileDiff::compute(
            long_path.clone(),
            &meta_snap.metadata,
            &meta_after,
            vec!["riff:C2PA".into()],
            Vec::new(),
        );
        let meta_plan = crate::metadata::BatchEditPlan {
            items: vec![crate::metadata::PlannedFileEdit {
                path: long_path.clone(),
                format: crate::metadata::AudioFormat::Wav,
                expected_revision: meta_snap.revision.clone(),
                audio_info: meta_snap.audio_info.clone(),
                before_metadata: meta_snap.metadata.clone(),
                after_metadata: meta_after,
                diff: meta_diff,
                needs_metadata_write: true,
                rename_to: None,
                is_case_only_rename: false,
                warnings: Vec::new(),
                diagnostics: meta_snap.diagnostics.clone(),
            }],
            affected_count: 1,
            unchanged_count: 0,
            rename_count: 0,
            c2pa_removal_count: 1,
            warnings: Vec::new(),
            options: crate::metadata::BatchEditOptions::default(),
        };
        h_meta.state_mut().view.mode = super::AppMode::Metadata;
        h_meta.state_mut().metadata.phase =
            crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(meta_plan));
        h_meta.state_mut().view.tools.save_options_open = true;
        h_meta.run();

        let save_btn = h_meta.get_by_label("上書き保存を実行").rect();
        let meta_back_btn = h_meta.get_by_label("戻って直す").rect();
        assert!(
            screen.contains_rect(save_btn) && screen.contains_rect(meta_back_btn),
            "B8 ({w}x{h_px} @{ppp}x) Tag Edit Confirm expanded options: buttons overflowed {save_btn:?} / {meta_back_btn:?}"
        );
    }
}

// --- Stage 3: tools, rules, output name, conversion Undo (§4.6, §4.9, A11) ---------

/// Queues `names` and delivers their tags (artist only), as the worker would.
fn queue_with_tags(h: &mut App<'_>, names: &[&str]) {
    let before = h.state().session.track_ids();
    queue(h, names);
    let reads = h
        .state()
        .session
        .track_ids()
        .into_iter()
        .filter(|id| !before.contains(id))
        .zip(names)
        .map(|(id, name)| {
            let snapshot = make_snapshot(
                name,
                crate::metadata::AudioFormat::Wav,
                None,
                Some("Nayu"),
                None,
            );
            (id, Ok(Box::new(snapshot)))
        })
        .collect();
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(reads));
    h.run();
}

fn convert_titles(h: &App<'_>) -> Vec<Option<String>> {
    let app = h.state();
    let rows = app.session.track_rows(&app.settings);
    rows.iter()
        .map(|row| app.session.resolve_track(row, &app.settings).title.value)
        .collect()
}

fn titles_of(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|v| Some((*v).to_owned())).collect()
}

/// A11: when a file does not fit, the table says why in Japanese, in both workspaces,
/// for a name that does not match and for a number that is not a number.
#[test]
fn a11_tool_reasons_shown_in_the_table_are_japanese_in_both_workspaces() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(
        &mut h,
        &["01_opening.wav", "readme.wav", "Intro - Song.wav"],
    );
    enter_tag_adjust(&mut h);
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.run();

    // Candidates are ranked by how many files fit; the underscore one fits 1 of 3.
    h.get_by_label("番号_曲名（%track%_%title%） 1 / 3 曲に一致")
        .click();
    h.run();
    h.run();
    assert!(shows(&h, "opening、ツールの結果（未適用）"));
    assert!(shows(&h, "ファイル名が書式に合いません"));

    h.get_by_label("番号 - 曲名（%track% - %title%） 0 / 3 曲に一致")
        .click();
    h.run();
    h.run();
    assert!(shows(&h, "番号の部分が数字ではありません"));
    for english in ["did not match", "not a valid", "skipped", "fewer directory"] {
        assert!(!shows(&h, english), "English detail leaked: {english}");
    }

    let mut m = metadata_harness();
    switch_to_metadata(&mut m);
    seed_metadata_tracks(
        &mut m,
        vec![
            make_snapshot(
                "readme.wav",
                crate::metadata::AudioFormat::Wav,
                None,
                None,
                None,
            ),
            make_snapshot(
                "01 - Dawn.wav",
                crate::metadata::AudioFormat::Wav,
                None,
                None,
                None,
            ),
        ],
    );
    checkbox(&m, "表示中の全ファイルを選択").click();
    m.run();
    m.get_by_label("ファイル名からタグ…").click();
    m.run();
    m.run();
    assert!(shows(&m, "readme.wav の状態: ファイル名が書式に合いません"));
    assert!(!shows(&m, "did not match"));
}

#[test]
fn convert_tool_results_go_into_each_track_and_ctrl_z_takes_them_back() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav", "02_night drive.wav"]);
    enter_tag_adjust(&mut h);
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.get_by_label("番号_曲名（%track%_%title%） 2 / 2 曲に一致")
        .click();
    h.run();
    h.run();
    assert!(shows(&h, "変わる曲 2"));
    assert_eq!(
        convert_titles(&h),
        [None, None],
        "nothing changes before 適用"
    );

    h.get_by_label("プレビューを適用").click();
    h.run();
    assert_eq!(convert_titles(&h), titles_of(&["opening", "night drive"]));
    assert!(
        h.state().session.rules().is_empty(),
        "without the checkbox it is not a rule"
    );
    assert!(h.query_by_label("ツールを閉じる").is_none());

    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Z]);
    h.run();
    assert_eq!(convert_titles(&h), [None, None]);
    h.get_by_label("やり直す").click();
    h.run();
    assert_eq!(convert_titles(&h), titles_of(&["opening", "night drive"]));
}

#[test]
fn a_convert_rule_reaches_tracks_added_later_and_its_chip_removes_it() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav"]);
    enter_tag_adjust(&mut h);
    h.get_by_label("ファイル名からタグ…").click();
    h.run();
    h.get_by_label("番号_曲名（%track%_%title%） 1 / 1 曲に一致")
        .click();
    h.run();
    check(&mut h, "あとから追加する曲にも適用する");
    h.run();
    assert!(shows(&h, "すべての曲（あとから追加した曲にも）"));
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert!(shows(&h, "ルール: ファイル名 → タグ"));

    queue_with_tags(&mut h, &["02_night.wav", "notes.wav"]);
    assert_eq!(
        convert_titles(&h),
        [Some("opening".to_owned()), Some("night".to_owned()), None]
    );
    assert!(shows(
        &h,
        "ルール「ファイル名 → タグ」: ファイル名が書式に合いません"
    ));

    h.get_by_label("ルール「ファイル名 → タグ」を外す").click();
    h.run();
    assert!(h.state().session.rules().is_empty());
    assert_eq!(convert_titles(&h), [None, None, None]);
}

#[test]
fn the_output_name_tool_previews_names_and_its_format_reaches_the_plan() {
    use crate::metadata::actions::TagAction;
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav"]);
    h.state_mut()
        .session
        .apply(Command::AddRule(TagAction::FilenameToTag {
            pattern: "%track%_%title%".to_owned(),
            overwrite_existing: true,
        }));
    enter_tag_adjust(&mut h);

    h.get_by_label("ほかのツール…").click();
    h.run();
    h.get_by_label("出力ファイル名…").click();
    h.run();
    h.run();
    assert!(shows(
        &h,
        "01 - opening.nomayeah.wav、ツールの結果（未適用）"
    ));
    h.get_by_label("プレビューを適用").click();
    h.run();
    assert!(shows(&h, "出力名: $num(%track%,2) - %title%"));

    let request = start_planning(&mut h);
    assert_eq!(
        request.batches[0].output_stems,
        Some(vec!["01 - opening".to_owned()])
    );
}

#[test]
fn a_track_that_cannot_be_named_holds_the_primary_action_and_says_why() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["a.wav"]);
    h.state_mut()
        .session
        .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
    h.run();

    assert!(is_disabled(&h, "変換を開始"));
    assert!(is_disabled(&h, "出力内容を確認…"));
    assert!(shows(&h, "出力ファイル名を作れない曲が 1 曲あります"));
    assert!(shows(
        &h,
        "出力ファイル名が空になります。書式かタグを直してください。"
    ));
}

#[test]
fn file_diagnostics_keeps_the_findings_beside_a_long_filename() {
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        switch_to_metadata(&mut h);
        let file = format!("{}.wav", "WinterNightMastering".repeat(6));
        let mut snap = make_snapshot(&file, crate::metadata::AudioFormat::Wav, None, None, None);
        snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
        snap.diagnostics.wav_sync_mismatches.push("album".into());
        let id = seed_metadata_tracks(&mut h, vec![snap])[0];
        h.state_mut()
            .metadata
            .apply(crate::session::metadata::MetadataCommand::SelectOnly(id));
        h.state_mut().view.metadata_inspector_open = true;
        h.state_mut().view.inspector.diagnostics_open = true;
        h.run_steps(3);
        h.get_by_label("C2PA を取り除く").scroll_to_me();
        h.run_steps(3);

        let state = format!("file diagnostics at width {w}, scale {ppp}");
        let mut bad = Vec::new();
        collect_layers_past_the_window(&h, &state, &mut bad);
        collect_cut_text(&h, &state, &mut bad);
        assert!(bad.is_empty(), "{}", bad.join("\n"));
        let c2pa = h.get_by_label("WAV チャンク（riff:C2PA）").rect();
        assert!(
            h.ctx.content_rect().contains_rect(c2pa),
            "{state}: {c2pa:?}"
        );
        let key = h
            .query_all_by_label(&file)
            .find(|node| (node.rect().center().y - c2pa.center().y).abs() < 4.0)
            .expect("diagnostic filename beside C2PA location");
        assert!(key.rect().width() <= 96.0, "{state}: {:?}", key.rect());
    }
}

#[test]
fn artwork_c2pa_warnings_fit_in_both_inspectors() {
    use crate::metadata::{artwork::prepare_picture_slot, AudioFormat, ImageInput, PictureKind};

    let mut bad = Vec::new();
    for (w, h_px, ppp) in SIZES_AND_ZOOMS {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc));
        queue(&mut h, &["opening.wav"]);
        let id = h.state().session.track_ids()[0];
        let mut snap = make_snapshot("opening.wav", AudioFormat::Wav, None, None, None);
        snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
        let image = ImageInput::Bytes {
            bytes: sample_png_bytes(32, 32),
            mime_type: Some("image/png".into()),
        };
        let (mut picture, _) =
            prepare_picture_slot(PictureKind::CoverFront, String::new(), &image, None, false)
                .unwrap();
        picture.has_c2pa = true;
        snap.metadata.pictures.push(picture);
        h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![(
            id,
            Ok(Box::new(snap.clone())),
        )]));
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.state_mut().view.convert_narrow_inspector_open = true;
        h.state_mut().view.inspector.convert_advanced_open = true;
        h.run_steps(3);
        let convert = "AI 来歴情報（C2PA）を除去（1 曲）";
        assert!(shows(&h, convert));
        let state = format!("Convert C2PA at width {w}, scale {ppp}");
        collect_layers_past_the_window(&h, &state, &mut bad);
        collect_cut_text(&h, &state, &mut bad);
        if w == 1120.0 && ppp == 1.0 {
            collect_off_grid_parts(&h, &state, &mut bad);
        }

        switch_to_metadata(&mut h);
        let id = seed_metadata_tracks(&mut h, vec![snap])[0];
        h.state_mut()
            .metadata
            .apply(crate::session::metadata::MetadataCommand::SelectOnly(id));
        h.state_mut().view.metadata_inspector_open = true;
        h.state_mut().view.inspector.advanced_open = true;
        h.run_steps(3);
        let edit = "画像内の AI 来歴情報（C2PA）を除去";
        assert!(shows(&h, edit));
        let state = format!("Tag Edit C2PA at width {w}, scale {ppp}");
        collect_layers_past_the_window(&h, &state, &mut bad);
        collect_cut_text(&h, &state, &mut bad);
        if w == 1120.0 && ppp == 1.0 {
            collect_off_grid_parts(&h, &state, &mut bad);
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn convert_warnings_leave_the_execution_controls_in_view() {
    use crate::metadata::TagAction;
    use crate::pipeline::OutputFormatKind;

    let mut h = Harness::builder()
        .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    queue_with_tags(&mut h, &["01.wav", "02.wav"]);
    enter_tag_adjust(&mut h);
    for format in OutputFormatKind::ALL {
        h.state_mut().settings.formats = h.state().settings.formats.with(format);
    }
    h.state_mut()
        .session
        .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
    h.run_steps(3);
    let warning = "出力ファイル名を作れない曲が 2 曲あります";
    let primary = "変換を開始";
    let mut bad = Vec::new();
    collect_labels_under_controls(&h, "unnamed warning with Undo", &mut bad);
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    let first = h.get_by_label("01.wav");
    assert!(first.rect().bottom() <= h.get_by_label(warning).rect().top());
    first.click();
    h.run();
    press(&mut h, Key::ArrowRight);
    press(&mut h, Key::F2);
    h.get_by_label("01.wav のタイトルを編集")
        .type_text("Opening");
    h.key_press(Key::Enter);
    h.run();
    assert_eq!(convert_titles(&h), [Some("Opening".to_owned()), None]);
    let warning = "出力ファイル名を作れない曲が 1 曲あります";

    for rule in [
        TagAction::SyncWavTags,
        TagAction::StripC2pa,
        TagAction::AutoNumber {
            start: 1,
            set_total: false,
            reset_per_directory: false,
            reset_per_disc: false,
            disc_number: None,
            disc_total: None,
        },
    ] {
        h.state_mut().session.apply(Command::AddRule(rule));
    }
    let error = format!(
        "フォルダーを開けませんでした: C:\\output\\{}\\01.wav",
        "LongestFolderSegment".repeat(10)
    );
    h.state_mut().view.open_folder_error = Some(error.clone());
    h.run_steps(3);
    let screen = h.ctx.content_rect();
    let primary_rect = h.get_by_label(primary).rect();
    let warning_rect = h.get_by_label(warning).rect();
    let error_rect = h.get_by_label(&error).rect();
    assert!(h.get_by_label("01.wav、選択済み").rect().bottom() <= warning_rect.top());
    for rect in [primary_rect, warning_rect, error_rect] {
        assert!(
            screen.expand(0.1).contains_rect(rect),
            "{rect:?} outside {screen:?}"
        );
    }
    assert!(!warning_rect.intersects(primary_rect));
    assert!(!warning_rect.intersects(error_rect));
    assert!(error_rect.bottom() < primary_rect.top());
    collect_cut_text(&h, "long reveal error with unnamed tracks", &mut bad);
    assert!(bad.is_empty(), "{}", bad.join("\n"));

    let first_chip = h.get_by_label("ルール「WAV タグの同期」を外す").rect();
    let remove_label = "出力ファイル名の書式を外す";
    assert!(h.get_by_label(remove_label).rect().top() >= first_chip.bottom());
    wheel_down(&mut h, first_chip.center(), 120.0);
    let remove = h.get_by_label(remove_label);
    let remove_rect = remove.rect();
    remove.click();
    h.run_steps(3);
    assert!(
        h.state().session.output_name_template().is_none(),
        "click at {remove_rect:?} did not remove the template"
    );
    assert!(!shows(&h, warning));
    assert!(shows(&h, &error));
    assert!(!is_disabled(&h, primary));
    assert!(screen
        .expand(0.1)
        .contains_rect(h.get_by_label(primary).rect()));
}

#[test]
fn rule_chip_outlines_and_remove_buttons_fit_long_templates() {
    use crate::metadata::TagAction;

    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01.wav", "02.wav"]);
    h.state_mut()
        .session
        .apply(Command::AddRule(TagAction::FilenameToTag {
            pattern: "%track%_%title%".to_owned(),
            overwrite_existing: true,
        }));
    let template = format!("{}%title%", "WinterNightMastering".repeat(10));
    h.state_mut()
        .session
        .apply(Command::SetOutputNameTemplate(Some(template.clone())));
    h.run_steps(3);

    let strip_buttons = [
        "ルール「ファイル名 → タグ」を外す",
        "出力ファイル名の書式を外す",
    ];
    let outline_color = super::theme::palette(&h.ctx).line_control;
    let screen = h.ctx.content_rect();
    for name in strip_buttons {
        let remove = h.get_by_label(name).rect();
        let outline = h
            .output()
            .shapes
            .iter()
            .find_map(|clip| match &clip.shape {
                egui::Shape::Rect(shape)
                    if shape.stroke.color == outline_color
                        && shape.rect.contains_rect(remove)
                        && shape.rect.width() > remove.width() =>
                {
                    Some(shape.rect)
                }
                _ => None,
            })
            .expect("painted rule chip outline");
        assert!(screen.contains_rect(outline), "{name}: {outline:?}");
        for dimension in [outline.width(), outline.height()] {
            assert!((dimension % 4.0).abs() < 0.01, "{name}: {outline:?}");
        }
        assert_eq!(remove.size(), vec2(32.0, 32.0));
    }
    let mut bad = Vec::new();
    collect_cut_text(&h, "long output name chip", &mut bad);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(shows(&h, &format!("出力名: {template}")));
    h.get_by_label(strip_buttons[1]).click();
    h.run_steps(3);
    assert!(h.state().session.output_name_template().is_none());
}

/// A7: every tool panel and the rule chips keep 32 × 32 targets in both workspaces.
#[test]
fn a7_tool_panels_and_rule_chips_are_at_least_32x32() {
    use super::tools::ToolKind;
    use crate::metadata::actions::TagAction;
    let kinds = [
        ToolKind::FilenameToTag,
        ToolKind::TextList,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];

    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav", "02_night.wav"]);
    h.state_mut()
        .session
        .apply(Command::AddRule(TagAction::FilenameToTag {
            pattern: "%track%_%title%".to_owned(),
            overwrite_existing: true,
        }));
    for kind in kinds {
        h.state_mut().view.convert_tools.active_tool = Some(kind);
        h.run();
        h.run();
        assert_all_controls_at_least_32x32(&h, &format!("convert-tool-{kind:?}"));
    }

    let mut m = metadata_harness();
    switch_to_metadata(&mut m);
    seed_metadata_tracks(
        &mut m,
        vec![make_snapshot(
            "01 - Dawn.wav",
            crate::metadata::AudioFormat::Wav,
            None,
            None,
            None,
        )],
    );
    for kind in kinds {
        m.state_mut().view.tools.active_tool = Some(kind);
        m.run();
        m.run();
        assert_all_controls_at_least_32x32(&m, &format!("tag-edit-tool-{kind:?}"));
    }
}

/// §4.6: a tool's change to a field the table has no column for still shows in the
/// table before 適用, with the field names and values in separate columns.
#[test]
fn tool_changes_to_fields_without_a_column_still_show_in_the_table() {
    use super::tools::ToolKind;
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav"]);
    enter_tag_adjust(&mut h);
    {
        let tools = &mut h.state_mut().view.convert_tools;
        tools.active_tool = Some(ToolKind::TagToTag);
        tools.tag2tag_field_idx = 5;
        tools.tag2tag_format = "Ambient".to_owned();
    }
    h.run();
    h.run();
    assert!(shows(&h, "ほかの項目（未適用）"));
    assert!(shows_row(&h, "ジャンル", "Ambient"));

    let mut m = metadata_harness();
    switch_to_metadata(&mut m);
    seed_metadata_tracks(
        &mut m,
        vec![
            make_snapshot(
                "01 - Dawn.wav",
                crate::metadata::AudioFormat::Wav,
                None,
                None,
                None,
            ),
            make_snapshot(
                "02 - Dusk.wav",
                crate::metadata::AudioFormat::Wav,
                None,
                None,
                None,
            ),
        ],
    );
    checkbox(&m, "表示中の全ファイルを選択").click();
    m.run();
    let tools = &mut m.state_mut().view.tools;
    tools.active_tool = Some(ToolKind::AutoNumber);
    tools.autonum_disc_num = "7".to_owned();
    tools.autonum_disc_total = "9".to_owned();
    m.run();
    m.run();
    assert!(shows(&m, "変更前"));
    assert!(shows(&m, "変更後"));
    assert!(shows_row(&m, "総トラック数", "2"));
    assert!(shows_row(&m, "ディスク番号", "7"));
    assert!(shows_row(&m, "総ディスク数", "9"));
}

// --- stage 4: the table's cell cursor (§6.3) and roles (§6.4) -----------------

/// The node that has the keyboard focus: its role and name.
fn focused(h: &App<'_>) -> Option<(Role, String)> {
    h.root()
        .children_recursive()
        .find(|node| node.accesskit_node().is_focused())
        .map(|node| {
            let ak = node.accesskit_node();
            (ak.role(), ak.label().unwrap_or_default())
        })
}

/// Whether a cell of either track sheet has the keyboard focus.
fn table_has_focus(h: &App<'_>) -> bool {
    let view = &h.state().view;
    view.convert_table.grid.has_focus(&h.ctx) || view.table.grid.has_focus(&h.ctx)
}

/// Tabs until a cell of a table takes the focus.
fn tab_into_table(h: &mut App<'_>) {
    for _ in 0..60 {
        h.key_press(Key::Tab);
        h.run();
        if table_has_focus(h) {
            return;
        }
    }
    panic!("no table cell took the focus: {:?}", focused(h));
}

fn press(h: &mut App<'_>, key: Key) {
    h.key_press(key);
    h.run();
}

#[test]
fn the_convert_sheet_is_one_tab_stop_and_its_cells_answer_arrows_space_shift_and_enter() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["a.wav", "b.wav", "c.wav"]);
    enter_tag_adjust(&mut h);
    let ids = h.state().session.track_ids();

    tab_into_table(&mut h);
    assert_eq!(focused(&h), Some((Role::Cell, "トラック 01".to_owned())));
    // One Tab leaves the table, Shift+Tab comes back to the same cell.
    press(&mut h, Key::Tab);
    assert!(!table_has_focus(&h));
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::Tab);
    h.run();
    assert_eq!(focused(&h), Some((Role::Cell, "トラック 01".to_owned())));

    // Down a row and right across 試聴列 and ジャケット列 to the file name.
    press(&mut h, Key::ArrowDown);
    press(&mut h, Key::ArrowRight);
    press(&mut h, Key::ArrowRight);
    press(&mut h, Key::ArrowRight);
    assert_eq!(focused(&h), Some((Role::Cell, "b.wav".to_owned())));

    // Space toggles the row; Shift+Down extends to the next one.
    press(&mut h, Key::Space);
    assert!(h.state().session.selection.contains(ids[1]));
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::ArrowDown);
    h.run();
    let selected: Vec<_> = h.state().session.selection.iter().collect();
    assert_eq!(selected, [ids[1], ids[2]]);
    assert_eq!(focused(&h), Some((Role::Cell, "c.wav".to_owned())));

    // With nothing selected, Shift+Up selects the row it starts on and the next one.
    press(&mut h, Key::Escape);
    assert!(h.state().session.selection.is_empty());
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::ArrowUp);
    h.run();
    let selected: Vec<_> = h.state().session.selection.iter().collect();
    assert_eq!(selected, [ids[1], ids[2]]);

    // Enter edits the title cell; Enter again commits and the focus comes back.
    press(&mut h, Key::ArrowRight);
    press(&mut h, Key::Enter);
    let editor = "b.wav のタイトルを編集";
    assert!(h.query_by_label(editor).is_some(), "Enter opens the editor");
    h.get_by_label(editor).type_text("Night");
    press(&mut h, Key::Enter);
    h.run();
    assert!(h.query_by_label(editor).is_none());
    assert_eq!(
        h.state()
            .session
            .metadata_overrides
            .get(&ids[1])
            .map(|patch| &patch.title),
        Some(&crate::metadata::FieldPatch::Set("Night".to_owned()))
    );
    assert_eq!(
        focused(&h),
        Some((Role::Cell, "Night、変更あり".to_owned()))
    );
}

#[test]
fn the_keyboard_scrolls_the_cursor_row_into_view_and_keeps_the_focus() {
    let mut h = sized(1120.0, 760.0);
    let names: Vec<String> = (1..=60).map(|i| format!("t{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    queue_with_tags(&mut h, &names);
    // Only the rows in view are laid out (B9).
    assert!(sheet_rows(&h) < 30, "{} rows drawn", sheet_rows(&h));

    tab_into_table(&mut h);
    for _ in 0..40 {
        press(&mut h, Key::ArrowDown);
    }
    h.run();
    assert_eq!(focused(&h), Some((Role::Cell, "トラック 41".to_owned())));
    let cell = h.get_by_label("トラック 41").rect();
    assert!(
        cell.top() >= 0.0 && cell.bottom() <= 760.0,
        "the cursor row is in view: {cell:?}"
    );
}

#[test]
fn enter_on_a_completed_row_opens_no_editor() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["done.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/done.nomayeah.wav")));
    end_run(&mut h);

    tab_into_table(&mut h);
    for _ in 0..3 {
        press(&mut h, Key::ArrowRight);
    }
    press(&mut h, Key::Enter);
    assert!(h.query_by_label("done.wav のタイトルを編集").is_none());
    press(&mut h, Key::F2);
    assert!(h.query_by_label("done.wav のタイトルを編集").is_none());
}

#[test]
fn tag_edit_cells_toggle_with_space_without_pressing_the_row_button_and_keep_a_tab_stop() {
    let mut h = sized(1120.0, 760.0);
    switch_to_metadata(&mut h);
    seed_metadata_tracks(
        &mut h,
        ["a.mp3", "b.mp3", "c.mp3"]
            .into_iter()
            .map(|name| {
                make_snapshot(
                    name,
                    crate::metadata::AudioFormat::Mp3,
                    Some(name),
                    None,
                    None,
                )
            })
            .collect(),
    );
    let ids: Vec<_> = h.state().metadata.items.iter().map(|e| e.id).collect();

    tab_into_table(&mut h);
    // The first cell is the track number, as in Convert's sheet.
    assert_eq!(focused(&h), Some((Role::Cell, "トラック、空".to_owned())));
    // End goes to the row menu; Space selects the row instead of opening it.
    press(&mut h, Key::End);
    assert_eq!(
        focused(&h),
        Some((Role::Button, "a.mp3 の操作メニュー".to_owned()))
    );
    let selected_before = h.state().metadata.selection.contains(ids[0]);
    press(&mut h, Key::Space);
    assert!(h.query_by_label("一覧から外す").is_none());
    assert_ne!(
        h.state().metadata.selection.contains(ids[0]),
        selected_before
    );

    // Enter opens the menu, and 「一覧から外す」 takes the row out.
    press(&mut h, Key::Enter);
    h.run();
    h.get_by_label("一覧から外す").click();
    h.run();
    assert_eq!(h.state().metadata.items.len(), 2);

    // Taking another row out from its menu still leaves the table a Tab stop.
    h.get_by_label("c.mp3 の操作メニュー").click();
    h.run();
    h.get_by_label("一覧から外す").click();
    h.run();
    h.run();
    assert_eq!(h.state().metadata.items.len(), 1);
    h.get_by_role_and_label(Role::Tab, "変換").click();
    h.run();
    switch_to_metadata(&mut h);
    tab_into_table(&mut h);
}

#[test]
fn a_confirmation_row_below_the_fold_is_reached_with_tab() {
    let mut h = sized(1120.0, 760.0);
    let names: Vec<String> = (1..=30).map(|i| format!("t{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    queue(&mut h, &names);
    to_ready(&mut h);
    let last = "t30.nomayeah.wav の詳細を開く";
    assert!(
        h.query_by_label(last).is_none(),
        "the last row starts out of view"
    );
    let mut reached = false;
    for _ in 0..120 {
        press(&mut h, Key::Tab);
        if h.query_by_label(last).is_some_and(|node| node.is_focused()) {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches the last confirmation row");
    let toggle = h.get_by_label(last).rect();
    assert!(
        toggle.bottom() <= 760.0,
        "and it scrolls into view: {toggle:?}"
    );
}

#[test]
fn both_track_sheets_are_tables_with_column_headers_rows_and_cells() {
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["01_opening.wav"]);
    // Default ConvertFocus shows conversion-only columns (no タイトル列; Gate A22).
    let table = h.get_by_role_and_label(Role::Table, "変換トラック一覧");
    assert_eq!(table.accesskit_node().data().row_count(), Some(2));
    for header in ["番号列", "ファイル名列", "長さ列", "出力列", "操作列"] {
        assert!(
            h.query_by_role_and_label(Role::ColumnHeader, header)
                .is_some(),
            "missing ConvertFocus column header {header}"
        );
    }
    assert!(
        h.query_by_role_and_label(Role::ColumnHeader, "タイトル列")
            .is_none(),
        "A22: ConvertFocus must hide タイトル列"
    );

    // TagAdjust expands the tag columns alongside the track sheet.
    enter_tag_adjust(&mut h);
    let table = h.get_by_role_and_label(Role::Table, "変換トラック一覧");
    assert_eq!(table.accesskit_node().data().row_count(), Some(2));
    for header in [
        "番号列",
        "試聴列",
        "ファイル名列",
        "タイトル列",
        "長さ列",
        "出力列",
        "操作列",
    ] {
        assert!(
            h.query_by_role_and_label(Role::ColumnHeader, header)
                .is_some(),
            "missing TagAdjust column header {header}"
        );
    }
    // The row reads number, title, artist, length and each output's state (§6.4).
    assert!(h
        .query_by_role_and_label(
            Role::Row,
            "01、01_opening.wav、Nayu、1 分 30 秒、WAV 待機中"
        )
        .is_some());
    let header = h.get_by_role_and_label(Role::ColumnHeader, "ファイル名列");
    let cell = h.get_by_role_and_label(Role::Cell, "01_opening.wav");
    assert_eq!(cell.accesskit_node().data().column_index(), Some(4));
    assert_eq!(header.accesskit_node().data().column_index(), Some(4));

    let mut m = sized(1120.0, 760.0);
    switch_to_metadata(&mut m);
    seed_metadata_tracks(
        &mut m,
        vec![make_snapshot(
            "song.flac",
            crate::metadata::AudioFormat::Flac,
            Some("Song"),
            None,
            None,
        )],
    );
    assert!(m
        .query_by_role_and_label(Role::Table, "タグ編集一覧")
        .is_some());
    assert!(m
        .query_by_role_and_label(Role::ColumnHeader, "タイトル列")
        .is_some());
    assert!(m
        .query_by_role_and_label(Role::Row, "song.flac、選択済み")
        .is_some());
    assert!(m.query_by_role_and_label(Role::Cell, "FLAC").is_some());
}

// --- stage 4: the silence ruler (§4.8, C13) -------------------------------------

fn knob<'t>(h: &'t App<'_>, name: &'t str) -> egui_kittest::Node<'t> {
    h.get_by_role_and_label(Role::Slider, name)
}

fn silence(h: &App<'_>) -> (u32, u32) {
    let s = settings(h);
    (s.head_ms.get(), s.tail_ms.get())
}

#[test]
fn the_ruler_knobs_are_sliders_that_read_their_length_in_milliseconds() {
    let h = sized(1120.0, 760.0);
    assert!(h.query_by_role_and_label(Role::Group, "無音定規").is_some());
    let head = knob(&h, "冒頭の無音");
    assert_eq!(head.accesskit_node().value().as_deref(), Some("500 ミリ秒"));
    assert_eq!(head.accesskit_node().numeric_value(), Some(500.0));
    assert_eq!(
        knob(&h, "末尾の無音").accesskit_node().value().as_deref(),
        Some("1000 ミリ秒")
    );
    // A 32 × 32 hit area (A7).
    let rect = head.rect();
    assert!(rect.width() >= 32.0 && rect.height() >= 32.0, "{rect:?}");
}

#[test]
fn the_arrow_keys_move_a_knob_by_50_ms_and_by_250_with_shift_the_way_they_point() {
    let mut h = sized(1120.0, 760.0);
    knob(&h, "冒頭の無音").focus();
    h.run();
    press(&mut h, Key::ArrowRight);
    assert_eq!(silence(&h), (550, 1000));
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::ArrowRight);
    h.run();
    assert_eq!(silence(&h), (800, 1000));
    press(&mut h, Key::ArrowLeft);
    assert_eq!(silence(&h), (750, 1000));
    assert!(
        knob(&h, "冒頭の無音").is_focused(),
        "the arrows keep the focus"
    );

    // The tail knob moves right when its silence gets shorter.
    knob(&h, "末尾の無音").focus();
    h.run();
    press(&mut h, Key::ArrowRight);
    assert_eq!(silence(&h), (750, 950));
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::ArrowLeft);
    h.run();
    assert_eq!(silence(&h), (750, 1200));

    // A screen reader's increment always lengthens, on either knob.
    knob(&h, "末尾の無音").increment_accesskit();
    h.run();
    assert_eq!(silence(&h), (750, 1250));
    knob(&h, "冒頭の無音").decrement_accesskit();
    h.run();
    assert_eq!(silence(&h), (700, 1250));
    knob(&h, "冒頭の無音").set_value_accesskit(120.0);
    h.run();
    assert_eq!(silence(&h), (120, 1250));
}

#[test]
fn a_length_past_the_ruler_stays_until_the_knob_really_moves() {
    let mut h = sized(1120.0, 760.0);
    h.get_by_label("冒頭の無音 (ms)")
        .set_value_accesskit(3000.0);
    h.run();
    assert_eq!(silence(&h).0, 3000);
    knob(&h, "冒頭の無音").click();
    h.run();
    knob(&h, "冒頭の無音").focus();
    h.run();
    assert_eq!(silence(&h).0, 3000, "a click or focus changes nothing");
    press(&mut h, Key::ArrowLeft);
    assert_eq!(silence(&h).0, 2950);
}

#[test]
fn dragging_a_knob_sets_the_length_in_50_ms_steps() {
    let mut h = sized(1120.0, 760.0);
    let from = knob(&h, "冒頭の無音").rect().center();
    // Drag left to the left end of the labeled silence ruler in the Left Panel.
    let start = h.get_by_label("無音正規化を適用").rect().left();
    let to = egui::pos2(start + 4.0, from.y);
    h.event(egui::Event::PointerMoved(from));
    h.event(egui::Event::PointerButton {
        pos: from,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();
    for step in 1..=4 {
        let t = step as f32 / 4.0;
        h.event(egui::Event::PointerMoved(from + (to - from) * t));
        h.run();
    }
    h.event(egui::Event::PointerButton {
        pos: to,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();
    assert_eq!(silence(&h).0, 0, "dragged to the left end");
    assert_eq!(silence(&h).1, 1000, "the other knob stays");
}

#[test]
fn with_normalization_off_the_ruler_is_all_sound_and_says_so_once() {
    let mut h = sized(1120.0, 760.0);
    check(&mut h, "無音正規化を適用");
    assert!(h
        .query_by_role_and_label(Role::Slider, "冒頭の無音")
        .is_none());
    assert_eq!(h.query_all_by_label("無音はそのまま").count(), 0);
    let ruler = h.get_by_role_and_label(Role::Group, "無音定規");
    assert!(ruler
        .accesskit_node()
        .description()
        .is_some_and(|text| text.contains("無音はそのまま")));
}

/// B1/B2 for the settings panel (>= 900 pt) and narrow bar + drawer (< 900 pt):
/// from 720 to 1920 px, nothing overlaps or leaves the window, and the ruler keeps >= 240 pt width.
#[test]
fn the_export_strip_fits_with_the_ruler_at_every_width() {
    for width in [720.0, 900.0, 960.0, 1000.0, 1040.0, 1120.0, 1920.0] {
        let mut h = sized(width, 760.0);
        queue(&mut h, &["a.wav"]);
        h.run();
        let wide = width >= super::RESPONSIVE_INSPECTOR_BREAKPOINT;
        if !wide {
            // Check narrow compact bar first before opening the foreground settings drawer.
            for name in [
                "WAV",
                "MP3",
                "OGG",
                "FLAC",
                "無音・詳細を設定…",
                "出力先フォルダーを変更",
            ] {
                let rect = h.get_by_label(name).rect();
                assert!(
                    rect.left() >= 0.0 && rect.right() <= width,
                    "{width} narrow bar: {name} {rect:?} leaves the window"
                );
            }
            h.get_by_label("無音・詳細を設定…").click();
            h.run();
        }
        let names: &[&str] = if wide {
            &[
                "MP3",
                "FLAC",
                "無音正規化を適用",
                "冒頭の無音 (ms)",
                "末尾の無音 (ms)",
                "標準 500/1000",
                "出力先フォルダーを変更",
                "詳細設定…",
            ]
        } else {
            &[
                "無音正規化を適用",
                "冒頭の無音 (ms)",
                "末尾の無音 (ms)",
                "標準 500/1000",
                "詳細設定…",
            ]
        };
        let mut rects: Vec<(&str, egui::Rect)> = names
            .iter()
            .map(|name| (*name, h.get_by_label(name).rect()))
            .collect();
        for name in ["冒頭の無音", "末尾の無音"] {
            rects.push((name, knob(&h, name).rect()));
        }
        for (name, rect) in &rects {
            assert!(
                rect.left() >= 0.0 && rect.right() <= width,
                "{width}: {name} {rect:?} leaves the window"
            );
        }
        for (i, (a, ra)) in rects.iter().enumerate() {
            for (b, rb) in &rects[i + 1..] {
                assert!(
                    !ra.shrink(1.0).intersects(rb.shrink(1.0)),
                    "{width}: {a} {ra:?} overlaps {b} {rb:?}"
                );
            }
        }
        let head_x = knob(&h, "冒頭の無音").rect().center().x;
        let tail_x = knob(&h, "末尾の無音").rect().center().x;
        let ruler_span = tail_x - head_x;
        assert!(
            ruler_span >= 120.0,
            "{width}: ruler knob separation {ruler_span:.1} too narrow"
        );
    }
}

// --- stage 4: F1, F6, zoom and reduced motion (§5.5, §6.2, §6.3) ---------------

#[test]
fn f1_opens_the_key_list_as_a_dialog_that_keeps_the_keys_and_the_focus_until_closed() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["a.wav"]);
    press(&mut h, Key::F1);
    assert!(h
        .query_by_role_and_label(Role::Dialog, "キーボードショートカット")
        .is_some());
    assert!(shows(&h, "F6、Shift+F6"));
    assert!(shows(&h, "セルを移動"));

    // Global shortcuts wait: Ctrl+Enter does not plan behind the dialog.
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Enter]);
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Idle));

    // Tab stays inside the dialog.
    for _ in 0..4 {
        press(&mut h, Key::Tab);
        assert_eq!(
            focused(&h),
            Some((Role::Button, "キーボードショートカットを閉じる".to_owned()))
        );
    }

    press(&mut h, Key::Escape);
    assert!(h
        .query_by_role_and_label(Role::Dialog, "キーボードショートカット")
        .is_none());
    press(&mut h, Key::F1);
    assert!(h
        .query_by_role_and_label(Role::Dialog, "キーボードショートカット")
        .is_some());
    press(&mut h, Key::F1);
    assert!(h
        .query_by_role_and_label(Role::Dialog, "キーボードショートカット")
        .is_none());

    // The 表示 menu opens it too.
    h.get_by_label("表示設定").click();
    h.run();
    h.get_by_label("キーボードショートカット (F1)").click();
    h.run();
    assert!(h
        .query_by_role_and_label(Role::Dialog, "キーボードショートカット")
        .is_some());
}

#[test]
fn f6_moves_through_the_regions_in_order_and_shift_f6_goes_back() {
    // 1. Default 2-pane ConvertFocus: Header -> Settings -> Tools -> Table -> ExecBar -> Header.
    let mut h = sized(1120.0, 760.0);
    queue_with_tags(&mut h, &["a.wav"]);
    let mut visited = Vec::new();
    for _ in 0..6 {
        press(&mut h, Key::F6);
        h.run();
        visited.push(focused(&h).map(|(_, name)| name).unwrap_or_default());
    }
    assert_eq!(visited[0], "変換", "header: the workspace tab");
    assert_eq!(
        visited[1], "プリセットの登録・管理",
        "left settings panel first control"
    );
    assert_eq!(visited[2], "WAV を追加", "sheet toolbar");
    assert_eq!(visited[3], "トラック 01", "table: its cell cursor");
    assert_eq!(visited[4], "変換を開始", "execution bar");
    assert_eq!(visited[5], "変換", "and round again");

    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::F6);
    h.run();
    h.run();
    assert_eq!(
        focused(&h).map(|(_, name)| name).as_deref(),
        Some("変換を開始")
    );

    // 2. TagAdjust mode adds the right Inspector region between Table and ExecBar.
    let mut h_tag = sized(1120.0, 760.0);
    queue_with_tags(&mut h_tag, &["a.wav"]);
    enter_tag_adjust(&mut h_tag);
    let mut tag_visited = Vec::new();
    for _ in 0..7 {
        press(&mut h_tag, Key::F6);
        h_tag.run();
        tag_visited.push(focused(&h_tag).map(|(_, name)| name).unwrap_or_default());
    }
    assert_eq!(tag_visited[0], "変換", "header");
    assert_eq!(tag_visited[1], "変換設定に戻る", "tag adjust summary bar");
    assert_eq!(tag_visited[2], "WAV を追加", "tools");
    assert_eq!(tag_visited[3], "トラック 01", "table");
    assert!(
        ![
            "変換",
            "変換設定に戻る",
            "WAV を追加",
            "トラック 01",
            "変換を開始"
        ]
        .contains(&tag_visited[4].as_str()),
        "inspector: {tag_visited:?}"
    );
    assert_eq!(tag_visited[5], "変換を開始", "execution bar");
    assert_eq!(tag_visited[6], "変換", "and round again");
}

#[test]
fn the_display_menu_keeps_the_size_and_reduced_motion_for_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let prefs_path = dir.path().join("ui_prefs.json");
    let path_for_app = prefs_path.clone();
    let mut h = Harness::builder()
        .with_size(vec2(1120.0, 760.0))
        .build_eframe(move |cc| super::App::new_with_prefs_path(cc, path_for_app.clone()));
    assert!((h.ctx.zoom_factor() - 1.0).abs() < 0.001);

    h.get_by_label("表示設定").click();
    h.run();
    h.get_by_label("表示倍率 130%").click();
    h.run();
    h.run();
    assert!((h.ctx.zoom_factor() - 1.3).abs() < 0.001);
    let saved = super::theme::load_ui_preferences_from(&prefs_path);
    assert!((saved.zoom_factor - 1.3).abs() < 0.001);

    // Ctrl+＋ zooms through egui; the new size is kept as well.
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Plus]);
    h.run();
    h.run();
    let saved = super::theme::load_ui_preferences_from(&prefs_path);
    assert!(
        (saved.zoom_factor - 1.4).abs() < 0.001,
        "{}",
        saved.zoom_factor
    );

    h.get_by_label("表示設定").click();
    h.run();
    checkbox(&h, "動きを減らす").click();
    h.run();
    assert!(super::theme::load_ui_preferences_from(&prefs_path).reduce_motion);
    assert!(super::theme::reduced_motion(&h.ctx));

    // A new start reads both back.
    let path_for_app = prefs_path.clone();
    let mut again = Harness::builder()
        .with_size(vec2(1120.0, 760.0))
        .build_eframe(move |cc| super::App::new_with_prefs_path(cc, path_for_app.clone()));
    again.run();
    assert!((again.ctx.zoom_factor() - 1.4).abs() < 0.001);
    assert!(super::theme::reduced_motion(&again.ctx));
}

#[test]
fn transitions_and_the_progress_line_ease_out_and_stop_at_once_with_reduced_motion() {
    use super::theme::{eased_value, transition, MOTION_SLOW, MOTION_STANDARD};
    let ctx = egui::Context::default();
    let id = egui::Id::unique("test-transition");
    let frame = |time: f64, f: &mut dyn FnMut(&egui::Context)| {
        let input = egui::RawInput {
            time: Some(time),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| f(ui.ctx()));
        out.textures_delta.clear();
    };
    let mut seen = Vec::new();
    // The first key shows at once; a new key starts at 0 and eases to 1 in 160 ms.
    frame(0.0, &mut |ctx| {
        seen.push(transition(ctx, id, 1, MOTION_STANDARD))
    });
    frame(1.0, &mut |ctx| {
        seen.push(transition(ctx, id, 2, MOTION_STANDARD))
    });
    frame(1.08, &mut |ctx| {
        seen.push(transition(ctx, id, 2, MOTION_STANDARD))
    });
    frame(1.2, &mut |ctx| {
        seen.push(transition(ctx, id, 2, MOTION_STANDARD))
    });
    assert_eq!(seen[0], 1.0);
    assert_eq!(seen[1], 0.0);
    assert!(
        seen[2] > 0.5 && seen[2] < 1.0,
        "eased past half: {}",
        seen[2]
    );
    assert_eq!(seen[3], 1.0);

    // The progress line closes in on a larger value over 280 ms, jumps back for a new run.
    let line = egui::Id::unique("test-line");
    let mut values = Vec::new();
    for (time, target) in [(0.0, 0.25), (2.0, 0.5), (2.14, 0.5), (2.3, 0.5), (3.0, 0.1)] {
        frame(time, &mut |ctx| {
            values.push(eased_value(ctx, line, target, MOTION_SLOW))
        });
    }
    assert_eq!(values[0], 0.25);
    assert_eq!(values[1], 0.25);
    assert!(values[2] > 0.25 && values[2] < 0.5);
    assert_eq!(values[3], 0.5);
    assert_eq!(values[4], 0.1);

    // Reduced motion: no transition at all.
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut reduced = Vec::new();
    frame(4.0, &mut |ctx| {
        reduced.push(transition(ctx, id, 3, MOTION_STANDARD))
    });
    frame(5.0, &mut |ctx| {
        reduced.push(eased_value(ctx, line, 0.9, MOTION_SLOW))
    });
    assert_eq!(reduced, [1.0, 0.9]);
}

#[test]
fn tab_stays_inside_the_preset_dialog_while_it_is_open() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["a.wav"]);
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::A]);
    h.run();
    assert_eq!(h.state().session.selection.len(), 1);
    h.state_mut().view.preset_modal_open = true;
    h.run();

    // The sheet behind the dialog takes no global keys.
    press(&mut h, Key::Delete);
    press(&mut h, Key::F6);
    press(&mut h, Key::F1);
    h.key_combination_modifiers(egui::Modifiers::COMMAND, &[Key::Enter]);
    h.run();
    assert_eq!(h.state().session.files.len(), 1);
    assert_eq!(h.state().session.selection.len(), 1);
    assert!(matches!(h.state().session.phase, Phase::Idle));
    assert!(!h.state().view.keys_open);

    let mut seen = Vec::new();
    for _ in 0..20 {
        press(&mut h, Key::Tab);
        seen.push(focused(&h).map(|(_, name)| name).unwrap_or_default());
    }
    assert!(
        seen.contains(&"プリセット管理を閉じる".to_owned()),
        "{seen:?}"
    );
    for outside in ["変換", "表示設定", "MP3", "出力先を確認"] {
        assert!(
            !seen.contains(&outside.to_owned()),
            "{outside} took the focus: {seen:?}"
        );
    }
}

/// Presses Tab through `h` and adds each control the focus reaches out of view to `bad`:
/// under the execution bar, or past the window's edge.
fn collect_focus_out_of_view(h: &mut App<'_>, state: &str, bad: &mut Vec<String>) {
    let screen = h.ctx.content_rect();
    let bar_top = screen.bottom() - super::theme::EXEC_BAR_HEIGHT;
    let mut reached = 0;
    for _ in 0..60 {
        press(h, Key::Tab);
        // egui eases a scroll over a few frames.
        h.run_steps(20);
        let Some(node) = h.root().children_recursive().find(|node| node.is_focused()) else {
            continue;
        };
        reached += 1;
        let rect = node.rect();
        let in_bar = rect.top() >= bar_top - 0.5;
        if !screen.expand(0.5).contains_rect(rect) || (!in_bar && rect.bottom() > bar_top + 0.5) {
            bad.push(format!(
                "{state}: {:?} {:?} at {rect:?}, the bar at {bar_top}",
                node.accesskit_node().role(),
                node.accesskit_node().label().unwrap_or_default()
            ));
        }
    }
    assert!(reached > 20, "{state}: Tab reached only {reached} controls");
}

/// B1 and §6.4 at the smallest window and 150%, where the panels scroll: each control Tab
/// moves to is brought into view above the execution bar. In the narrow inspector the
/// fields under the fold used to take the focus while staying under the bar.
#[test]
fn b1_tab_brings_each_control_into_view_at_720x560_and_150_percent() {
    let build = || {
        Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc))
    };

    let bad: Vec<String> = std::thread::scope(|scope| {
        let handles = [
            scope.spawn(|| {
                let mut local = Vec::new();
                let mut h = build();
                queue_with_tags(&mut h, &["01.wav", "02.wav"]);
                checkbox(&h, "01.wav を選択").click();
                h.state_mut().view.convert_narrow_inspector_open = true;
                h.run();
                h.run();
                collect_focus_out_of_view(&mut h, "変換・インスペクタ", &mut local);
                local
            }),
            scope.spawn(|| {
                let mut local = Vec::new();
                let mut h = build();
                queue_with_tags(&mut h, &["01.wav", "02.wav"]);
                {
                    use crate::pipeline::OutputFormatKind;
                    let settings = &mut h.state_mut().settings;
                    settings.formats = settings
                        .formats
                        .with(OutputFormatKind::Mp3)
                        .with(OutputFormatKind::Ogg)
                        .with(OutputFormatKind::Flac);
                }
                h.state_mut().view.advanced_open = true;
                h.run();
                h.run();
                collect_focus_out_of_view(&mut h, "変換・詳細設定", &mut local);
                local
            }),
            scope.spawn(|| {
                let mut local = Vec::new();
                let mut h = build();
                queue_with_tags(&mut h, &["01.wav", "02.wav"]);
                h.state_mut().view.convert_tools.active_tool =
                    Some(super::tools::ToolKind::AutoNumber);
                h.run();
                h.run();
                collect_focus_out_of_view(&mut h, "変換・連番", &mut local);
                local
            }),
            scope.spawn(|| {
                let mut local = Vec::new();
                let mut h = build();
                switch_to_metadata(&mut h);
                let first = seed_metadata_tracks(
                    &mut h,
                    vec![
                        make_snapshot(
                            "01_op.wav",
                            crate::metadata::AudioFormat::Wav,
                            Some("Opening"),
                            Some("Nayu"),
                            None,
                        ),
                        make_snapshot(
                            "02_ed.mp3",
                            crate::metadata::AudioFormat::Mp3,
                            Some("Ending"),
                            None,
                            None,
                        ),
                    ],
                )[0];
                h.state_mut().metadata.selection.clear();
                h.state_mut().apply_metadata(
                    crate::session::metadata::MetadataCommand::ToggleSelect(first),
                );
                h.state_mut().view.metadata_inspector_open = true;
                h.run();
                h.run();
                collect_focus_out_of_view(&mut h, "タグ編集・インスペクタ", &mut local);
                // Keep the original transition on the same harness so focus and scroll
                // state from the inspector walk carry into the save-preview check.
                h.state_mut().view.metadata_inspector_open = false;
                h.state_mut().metadata.phase =
                    crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(
                        one_file_save_plan(),
                    ));
                h.state_mut().view.tools.save_options_open = true;
                h.run();
                h.run();
                collect_focus_out_of_view(&mut h, "タグ編集・保存前", &mut local);
                local
            }),
        ];

        let mut all = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(mut local) => all.append(&mut local),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        all
    });

    assert!(
        bad.is_empty(),
        "B1: {} controls took the focus out of view:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// A field of the narrow inspector over the sheet is not in a row of the sheet: when it
/// takes the focus, the sheet stays put. The sheet used to take the field for its own
/// focus by position alone and scroll a row in, so Tab through the inspector at 720x560
/// and 150% made the rows behind it jump.
#[test]
fn the_sheet_stays_put_while_a_field_of_the_narrow_inspector_over_it_takes_the_focus() {
    let mut h = Harness::builder()
        .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    let names: Vec<String> = (1..=12).map(|i| format!("{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    queue_with_tags(&mut h, &names);
    enter_tag_adjust(&mut h);
    let ids = h.state().session.track_ids();
    h.state_mut().apply(Command::SelectOnly(ids[2]));
    h.state_mut().view.convert_narrow_inspector_open = true;
    h.run();
    h.run();
    let rows = |h: &App<'_>| -> Vec<(String, f32)> {
        h.query_all_by_role(Role::Cell)
            .filter_map(|node| {
                let label = node.accesskit_node().label()?.to_string();
                label
                    .starts_with("トラック ")
                    .then(|| (label, node.rect().top()))
            })
            .collect()
    };
    let before = rows(&h);
    // The last row in view is the third; bring the title field over its middle.
    let last = before
        .iter()
        .find(|(label, _)| label == "トラック 03")
        .expect("row 03 is drawn")
        .1
        + super::theme::TABLE_ROW_HEIGHT / 2.0;
    let title = h.get_by_role_and_label(Role::TextInput, "タイトル").rect();
    // The wheel goes over the inspector's top, where it is in view.
    let over_inspector = egui::pos2(title.center().x, h.ctx.content_rect().center().y);
    wheel_down(&mut h, over_inspector, title.center().y - last);
    let title = h.get_by_role_and_label(Role::TextInput, "タイトル").rect();
    assert!(
        (title.center().y - last).abs() < super::theme::TABLE_ROW_HEIGHT / 2.0,
        "the title field {title:?} is not over row 03 at {last}"
    );
    let before = rows(&h);
    h.get_by_role_and_label(Role::TextInput, "タイトル").focus();
    h.run_steps(10);
    assert_eq!(rows(&h), before, "the sheet behind the inspector scrolled");
}

/// A click on a field the inspector's edge partly hides puts the cursor where it lands and
/// leaves the field where it is, so what is typed next goes in beside the value. Brought
/// into view as it took the focus, the field moved under the held button, which dragged a
/// selection from the press to the line's end: at 60 frames a second a click of 0.1 s and
/// a typed Z turned "Nayu" into "NZ".
#[test]
fn a_click_on_a_partly_hidden_field_keeps_the_field_still_and_its_value() {
    for hold in [2, 3, 6, 30] {
        let mut h = Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .with_step_dt(1.0 / 60.0)
            .build_eframe(|cc| super::App::new(cc));
        queue_with_tags(&mut h, &["01.wav", "02.wav"]);
        enter_tag_adjust(&mut h);
        checkbox(&h, "01.wav を選択").click();
        h.state_mut().view.convert_narrow_inspector_open = true;
        h.run();
        h.run();
        let screen = h.ctx.content_rect();
        let bar_top = screen.bottom() - super::theme::EXEC_BAR_HEIGHT;
        fn artist<'h>(h: &'h App<'_>) -> egui_kittest::Node<'h> {
            h.get_by_role_and_label(Role::TextInput, "アーティスト")
        }
        // The field's lower part runs under the inspector's bottom edge, its top shows.
        let field = artist(&h).rect();
        let over = egui::pos2(field.center().x, screen.center().y);
        wheel_down(&mut h, over, field.top() - (bar_top - 30.0));
        h.event(egui::Event::PointerGone);
        h.run_steps(5);
        let field = artist(&h).rect();
        assert!(
            field.top() < bar_top && field.bottom() > bar_top,
            "hold {hold}: the field {field:?} is not partly under the bar at {bar_top}"
        );
        let at = egui::pos2(field.left() + 24.0, field.top() + 7.0);
        h.hover_at(at);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        h.event(button(true));
        h.run_steps(hold);
        assert_eq!(
            artist(&h).rect(),
            field,
            "hold {hold}: the field moved under the pressed button"
        );
        h.event(button(false));
        h.run_steps(60);
        assert!(
            artist(&h).is_focused(),
            "hold {hold}: the click left no focus"
        );
        assert_eq!(
            artist(&h).rect(),
            field,
            "hold {hold}: the field moved after the click"
        );
        h.event(egui::Event::Text("Z".into()));
        h.run_steps(30);
        // egui scrolls a field's cursor into view as it types, so the typed text shows.
        let typed = artist(&h).rect();
        assert!(
            typed.bottom() <= bar_top,
            "hold {hold}: the field {typed:?} is still under the bar at {bar_top} after typing"
        );
        let value = artist(&h)
            .accesskit_node()
            .value()
            .unwrap_or_default()
            .to_owned();
        assert_eq!(
            value.replacen('Z', "", 1),
            "Nayu",
            "hold {hold}: typing after the click made {value:?}"
        );
    }
}

/// The cell `label` of the row the execution bar partly hides, the last row in view.
fn partly_hidden_cell(h: &App<'_>, label: &str) -> egui::Rect {
    let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
    let cells: Vec<(String, egui::Rect)> = h
        .query_all_by_role(Role::Cell)
        .filter_map(|node| Some((node.accesskit_node().label()?.to_string(), node.rect())))
        .collect();
    let row_top = cells
        .iter()
        .map(|(_, rect)| rect.top())
        .filter(|top| *top < bar_top)
        .fold(f32::MIN, f32::max);
    let cell = cells
        .iter()
        .filter(|(text, rect)| text == label && rect.top() == row_top)
        .map(|(_, rect)| *rect)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .unwrap_or_else(|| panic!("no {label} in the row at {row_top}"));
    assert!(
        cell.bottom() > bar_top,
        "the row at {cell:?} is not partly under the bar at {bar_top}"
    );
    cell
}

/// The number of the track whose file name ("07.wav") the sheet's row at `top` shows.
fn track_at(h: &App<'_>, top: f32) -> usize {
    h.query_all_by_role(Role::Cell)
        .find_map(|node| {
            let label = node.accesskit_node().label()?.to_string();
            let number = label.strip_suffix(".wav")?.parse().ok()?;
            (node.rect().top() == top).then_some(number)
        })
        .expect("a file name")
}

/// Double-clicks `cell` at 60 frames a second, a press of 3 frames, 6 frames up, another
/// press of 3, and says whether the cells stayed put between the two clicks.
fn double_click(h: &mut App<'_>, cell: egui::Rect) -> bool {
    let cells = |h: &App<'_>| -> Vec<egui::Rect> {
        h.query_all_by_role(Role::Cell)
            .map(|node| node.rect())
            .collect()
    };
    let at = egui::pos2(cell.center().x, cell.top() + 6.0);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let before = cells(h);
    h.hover_at(at);
    // Past egui's 0.3 s, so a click made in the setup does not turn these into a triple.
    h.run_steps(30);
    h.event(button(true));
    h.run_steps(3);
    h.event(button(false));
    h.run_steps(6);
    let still = cells(h) == before;
    h.event(button(true));
    h.run_steps(3);
    h.event(button(false));
    h.run_steps(20);
    still
}

/// A double click on a title the execution bar partly hides edits that track's title in
/// both sheets. The first click used to scroll the clicked row into view and the next one
/// in after it, so the second press landed rows further down and opened another title.
#[test]
fn a_double_click_on_a_partly_hidden_row_edits_that_row() {
    let build = |height: f32| {
        Harness::builder()
            .with_size(vec2(1120.0, height))
            .with_step_dt(1.0 / 60.0)
            .build_eframe(|cc| super::App::new(cc))
    };
    let names: Vec<String> = (1..=30).map(|i| format!("{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();

    // 748 px places the bottom row squarely half under the execution bar (760 lands flush at 704).
    let mut h = build(748.0);
    queue_with_tags(&mut h, &names);
    enter_tag_adjust(&mut h);
    // The first empty cell of a row is its title.
    let title = partly_hidden_cell(&h, "空");
    let track = track_at(&h, title.top());
    let still = double_click(&mut h, title);
    let editing = h
        .state()
        .view
        .convert_table
        .inline_edit
        .as_ref()
        .map(|edit| edit.track_id);
    assert!(still, "変換: the sheet moved between the two clicks");
    assert_eq!(
        editing,
        Some(h.state().session.track_ids()[track - 1]),
        "変換: the double click on track {track} edits another"
    );

    let mut h = build(760.0);
    switch_to_metadata(&mut h);
    let snaps = names
        .iter()
        .map(|name| {
            make_snapshot(
                name,
                crate::metadata::AudioFormat::Wav,
                Some("Song"),
                Some("Nayu"),
                None,
            )
        })
        .collect();
    let ids = seed_metadata_tracks(&mut h, snaps);
    let title = partly_hidden_cell(&h, "Song");
    let track = track_at(&h, title.top());
    let still = double_click(&mut h, title);
    let editing = h
        .state()
        .view
        .table
        .inline_edit
        .as_ref()
        .map(|edit| edit.entry_id);
    assert!(still, "タグ編集: the sheet moved between the two clicks");
    assert_eq!(
        editing,
        Some(ids[track - 1]),
        "タグ編集: the double click on track {track} edits another"
    );
}

#[test]
fn tab_back_to_a_clicked_partly_hidden_row_brings_it_into_view() {
    let names: Vec<String> = (1..=30).map(|i| format!("{i:02}.wav")).collect();
    for metadata in [false, true] {
        let height = if metadata { 760.0 } else { 748.0 };
        let mut h = Harness::builder()
            .with_size(vec2(1120.0, height))
            .with_step_dt(1.0 / 60.0)
            .build_eframe(|cc| super::App::new(cc));
        let title_label = if metadata {
            switch_to_metadata(&mut h);
            seed_metadata_tracks(
                &mut h,
                names
                    .iter()
                    .map(|name| {
                        make_snapshot(
                            name,
                            crate::metadata::AudioFormat::Wav,
                            Some("Song"),
                            None,
                            None,
                        )
                    })
                    .collect(),
            );
            "Song"
        } else {
            queue_with_tags(
                &mut h,
                &names.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            enter_tag_adjust(&mut h);
            "空"
        };
        let title = partly_hidden_cell(&h, title_label);
        let number = track_at(&h, title.top());
        let bar = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        let at = egui::pos2(title.center().x, 0.5 * (title.top() + bar));
        h.hover_at(at);
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            h.run();
        }
        h.run_steps(5);
        assert!(
            table_has_focus(&h),
            "metadata={metadata}: click missed the cell"
        );
        assert_eq!(partly_hidden_cell(&h, title_label), title);

        press(&mut h, Key::Tab);
        h.run_steps(5);
        assert!(
            !table_has_focus(&h),
            "metadata={metadata}: Tab did not leave the table"
        );
        h.key_press_modifiers(egui::Modifiers::SHIFT, Key::Tab);
        h.run_steps(8);
        assert_eq!(focused(&h), Some((Role::Cell, title_label.to_owned())));
        let file = h
            .get_by_role_and_label(Role::Cell, &format!("{number:02}.wav"))
            .rect();
        assert!(
            file.bottom() <= bar,
            "metadata={metadata}: row {number} is still partly hidden"
        );
    }
}

/// B9 at 720x560 and 150%, where the confirmation is lower than its summary and rows and
/// scrolls as one: of 1000 tracks only the rows in view (and one past each edge) are laid
/// out, as in a taller window. All 1000 used to be laid out every frame, 140 ms a frame
/// while the wheel scrolled them.
#[test]
fn b9_a_confirmation_of_1000_tracks_lays_out_only_the_rows_in_view_when_it_scrolls_as_one() {
    let mut h = Harness::builder()
        .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    let names: Vec<String> = (1..=1000).map(|i| format!("t{i:04}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    queue(&mut h, &names);
    to_ready(&mut h);
    let rows = |h: &App<'_>| h.query_all_by_role(Role::ListItem).count();
    assert!(
        rows(&h) <= 24,
        "{} confirmation rows are laid out at the top",
        rows(&h)
    );
    let at = h.ctx.content_rect().center();
    wheel_down(&mut h, at, 20_000.0);
    assert!(
        rows(&h) <= 24,
        "{} confirmation rows are laid out further down",
        rows(&h)
    );
    assert!(
        h.query_by_label("t0001.nomayeah.wav の詳細を開く")
            .is_none()
            && h.query_by_label("t1000.nomayeah.wav の詳細を開く")
                .is_none(),
        "the wheel went 20000 pt down, past the first rows and short of the last"
    );
}

/// The confirmation that scrolls as one (720x560 at 150%) lays out only the rows in view,
/// and Tab still reaches every row: the next one comes into view above the execution bar
/// as the focus gets to the edge, and Shift+Tab walks back up to the first.
#[test]
fn tab_walks_every_row_of_a_confirmation_that_scrolls_as_one() {
    let mut h = Harness::builder()
        .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    let names: Vec<String> = (1..=30).map(|i| format!("t{i:02}.wav")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    queue(&mut h, &names);
    to_ready(&mut h);
    let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
    let walk = |h: &mut App<'_>, key: &str, modifiers: egui::Modifiers| {
        for _ in 0..200 {
            h.key_press_modifiers(modifiers, Key::Tab);
            // The row past the edge scrolls in, and its height is measured, over a few frames.
            h.run_steps(10);
            if h.query_by_label(key).is_some_and(|node| node.is_focused()) {
                let rect = h.get_by_label(key).rect();
                assert!(
                    rect.top() >= 0.0 && rect.bottom() <= bar_top + 0.5,
                    "{key} took the focus out of view at {rect:?}"
                );
                return;
            }
        }
        panic!("Tab never reached {key}");
    };
    walk(
        &mut h,
        "t30.nomayeah.wav の詳細を開く",
        egui::Modifiers::NONE,
    );
    walk(
        &mut h,
        "t01.nomayeah.wav の詳細を開く",
        egui::Modifiers::SHIFT,
    );
}

/// B1 for the preset dialog in the smallest window at 150%, which is lower than the
/// dialog: the title and its close button stay in view, and what is under them scrolls
/// under a bar, the wheel and Tab both bringing the last preset's 適用 into view. The
/// dialog used to sit centred past both edges, its title and later presets out of reach.
#[test]
fn b1_the_preset_dialog_reaches_its_last_preset_at_720x560_and_150_percent() {
    let (w, h_px) = (720.0 / 1.5, 560.0 / 1.5);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(w, h_px));
    let open = || {
        let mut h = Harness::builder()
            .with_size(vec2(w, h_px))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc));
        h.state_mut().view.preset_modal_open = true;
        h.run();
        h.run();
        h
    };
    let last_apply = |h: &App<'_>| {
        h.query_all_by_role_and_label(Role::Button, "適用")
            .map(|node| node.rect())
            .max_by(|a, b| a.top().total_cmp(&b.top()))
            .expect("no 適用")
    };

    let mut h = open();
    for (role, label) in [
        (Role::Label, "プリセットの登録・管理"),
        (Role::Button, "プリセット管理を閉じる"),
    ] {
        let rect = h.get_by_role_and_label(role, label).rect();
        assert!(
            screen.contains_rect(rect),
            "{label} {rect:?} is out of view"
        );
    }
    assert!(
        !screen.contains_rect(last_apply(&h)),
        "the dialog fits now; this no longer tests its scrolling"
    );
    let at = h.get_by_label("プリセット名").rect().center();
    wheel_down(&mut h, at, 2000.0);
    let rect = last_apply(&h);
    assert!(
        screen.contains_rect(rect),
        "wheel left the last 適用 at {rect:?}"
    );
    let close = h.get_by_label("プリセット管理を閉じる").rect();
    assert!(
        screen.contains_rect(close),
        "the wheel took the close button {close:?} along"
    );

    let mut h = open();
    for _ in 0..40 {
        press(&mut h, Key::Tab);
        h.run_steps(30);
        let rect = last_apply(&h);
        let last_has_focus = h
            .query_all_by_role_and_label(Role::Button, "適用")
            .any(|node| node.rect() == rect && node.is_focused());
        if last_has_focus {
            assert!(
                screen.contains_rect(rect),
                "Tab left the last 適用 at {rect:?}"
            );
            return;
        }
    }
    panic!("Tab never reached the last 適用");
}

/// Adds every layer open over the window (a dialog, menu, dropdown or the narrow
/// inspector) that runs past the window to `bad`: what is past it cannot be read, and a
/// dialog does not scroll as a whole.
fn collect_layers_past_the_window(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    // egui rounds what it lays out to 1/32 pt, so an edge at the window's edge can land that
    // far past it (0.04 physical px at 130%) and show nothing there.
    let screen = h.ctx.content_rect().expand(egui::emath::GUI_ROUNDING);
    for (layer, rect) in open_layers(h) {
        if !screen.contains_rect(rect) {
            bad.push(format!(
                "{state}: layer {:?} at {rect:?} past {screen:?}",
                layer.id
            ));
        }
    }
}

/// Adds every text painted wider than what shows it to `bad`: its end is cut off with no
/// "…" (B1). A text only scrolled past the top or bottom of a list is not cut across, so
/// a short window's scroll edges do not count.
fn collect_cut_text(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    fn texts(
        shape: &egui::Shape,
        clip: egui::Rect,
        out: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    texts(shape, clip, out);
                }
            }
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
                clip,
            )),
            _ => {}
        }
    }
    let screen = h.ctx.content_rect();
    let fields: Vec<egui::Rect> = h
        .query_all_by_role(Role::TextInput)
        .map(|node| node.rect())
        .collect();
    let mut found = Vec::new();
    for clipped in &h.output().shapes {
        texts(&clipped.shape, clipped.clip_rect, &mut found);
    }
    for (text, rect, clip) in found {
        let shown = clip.intersect(screen);
        let across = rect.left() < shown.left() - 0.5 || rect.right() > shown.right() + 0.5;
        // A value longer than its field scrolls inside it after the cursor, as in any field.
        let in_field = fields
            .iter()
            .any(|field| field.expand(2.0).contains_rect(clip));
        if across
            && !in_field
            && shown.y_range().contains(rect.center().y)
            && shown.x_range().intersects(rect.x_range())
        {
            bad.push(format!("{state}: {text:?} at {rect:?} cut to {shown:?}"));
        }
    }
}

/// Adds each scroll bar on screen that is not drawn to `bad`: a list or panel a short
/// window cuts off shows that it goes on, not only once the pointer is over it (B1).
/// egui's default bar is drawn transparent until then; an area under the pointer shows
/// its bar either way, so the walk's pointer can only hide a miss, never invent one.
fn collect_hidden_scroll_bars(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    fn fills(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    fills(shape, out);
                }
            }
            egui::Shape::Rect(rect) if rect.fill.a() > 0 => out.push(rect.rect),
            _ => {}
        }
    }
    let mut drawn = Vec::new();
    for clipped in &h.output().shapes {
        fills(&clipped.shape, &mut drawn);
    }
    for node in h.query_all_by_role(Role::ScrollBar) {
        let bar = node.rect();
        // The thin bar is a 2 px handle at the bar's outer edge, inside its 8 px rect.
        let shown = drawn
            .iter()
            .any(|rect| rect.width() <= bar.width() + 0.01 && bar.expand(0.5).contains_rect(*rect));
        if !shown {
            bad.push(format!("{state}: the scroll bar at {bar:?} is not drawn"));
        }
    }
}

/// Adds each status word the status column shortened to "…" to `bad`: the column holds
/// its longest word, so every word reads in full (B1).
fn collect_shortened_status_words(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    const WORDS: [&str; 7] = [
        "WAV 不整合",
        "C2PA",
        "変更 1",
        "保存中…",
        "保存済み",
        "外部で更新",
        "失敗",
    ];
    fn walk(shape: &egui::Shape, state: &str, bad: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, state, bad);
                }
            }
            egui::Shape::Text(text)
                if text.galley.elided && WORDS.contains(&text.galley.text()) =>
            {
                bad.push(format!("{state}: {:?} is shortened", text.galley.text()));
            }
            _ => {}
        }
    }
    for clipped in &h.output().shapes {
        walk(&clipped.shape, state, bad);
    }
}

/// Adds each label that runs into a control of its own layer to `bad`: a long preset name
/// used to be drawn on under the 適用 and 削除 beside it, cut by them with no "…" (B1,
/// B8). Labels and controls are matched by their place in the last pass, clipped to what
/// shows, so a row scrolled under a list's edge does not count.
fn collect_labels_under_controls(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    let widgets: std::collections::HashMap<u64, egui::WidgetRect> = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .filter(|rect| rect.visible && rect.interact_rect.is_positive())
            .map(|rect| (rect.id.value(), *rect))
            .collect()
    });
    let controls: Vec<&egui::WidgetRect> = widgets
        .values()
        .filter(|rect| rect.sense.senses_click())
        .collect();
    for node in h.query_all_by_role(Role::Label) {
        let Some(label) = widgets.get(&node.accesskit_node().locate().0 .0) else {
            continue;
        };
        for control in &controls {
            let overlap = label.interact_rect.intersect(control.interact_rect);
            if control.layer_id == label.layer_id
                && overlap.width() > 1.0
                && overlap.height() > 1.0
                && !control.interact_rect.contains_rect(label.interact_rect)
            {
                let text = node.accesskit_node();
                bad.push(format!(
                    "{state}: {:?} at {:?} runs under a control at {:?}",
                    text.label().or_else(|| text.value()).unwrap_or_default(),
                    label.interact_rect,
                    control.interact_rect
                ));
            }
        }
    }
}

/// A user's preset names at the longest the app takes (100 characters), in Japanese and
/// in ASCII with no space to break at.
const LONG_PRESET_NAMES: [&str; 2] = [
    "冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット",
    "Winter_Night_Quiet_Instrument_Mastering_Final_Delivery_Preset_2026_Extended_Edition_For_Distribution",
];

#[test]
fn preset_menu_names_that_fit_the_popup_are_drawn_in_full() {
    fn draws_full_text(shape: &egui::Shape, label: &str) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|shape| draws_full_text(shape, label)),
            egui::Shape::Text(text) => text.galley.text() == label && !text.galley.elided,
            _ => false,
        }
    }

    let mut h = sized(1120.0, 760.0);
    let base = crate::preset::builtin_presets()
        .into_iter()
        .find(|preset| preset.kind == crate::preset::PresetKind::Convert)
        .expect("a built-in convert preset");
    let names = [
        "冬の夜の静かな計器マスタリング確認用甲",
        "冬の夜の静かな計器マスタリング確認用乙",
    ];
    for name in names {
        h.state_mut().presets.push(crate::preset::Preset {
            name: name.to_owned(),
            description: None,
            builtin: false,
            ..base.clone()
        });
    }
    h.run();
    switch_to_metadata(&mut h);
    visit_with_open(
        &mut h,
        Role::ComboBox,
        "プリセットを選択",
        "中程度の名前",
        &mut |h, _| {
            for name in names {
                let label = format!("[変換] {name}");
                let item_width = h.get_by_label(&label).rect().width();
                assert!(
                    item_width < super::PRESET_LIST_MAX_W,
                    "the menu expanded to {item_width} for {label:?}"
                );
                assert!(
                    h.output()
                        .shapes
                        .iter()
                        .any(|shape| draws_full_text(&shape.shape, &label)),
                    "the menu shortened {label:?}"
                );
            }
        },
    );
}

/// An extended tag as long as a file may carry: a Vorbis comment's name and value have no
/// length limit.
const LONG_TAG_KEY: &str = "MUSICBRAINZ_RELEASE_GROUP_ID_FOR_THE_WINTER_NIGHT_EP_DELUXE_EDITION";
const LONG_TAG_VALUE: &str = "Winter Night EP (Deluxe Edition) — remastered for the 2026 distribution, with the quiet instrumental takes and the live recordings";

/// Adds two presets the user saved under the longest names to `h`, as the dialog's save
/// would (the test never writes the real presets.json).
fn add_long_user_presets(h: &mut App<'_>) {
    let base = crate::preset::builtin_presets()
        .into_iter()
        .find(|preset| preset.kind == crate::preset::PresetKind::Convert)
        .expect("a built-in convert preset");
    for name in LONG_PRESET_NAMES {
        assert_eq!(name.chars().count(), crate::preset::MAX_PRESET_NAME_LEN);
        h.state_mut().presets.push(crate::preset::Preset {
            name: name.to_owned(),
            description: Some("配布サイト向けの組み合わせ".to_owned()),
            builtin: false,
            ..base.clone()
        });
    }
    h.run();
}

/// Scrolls the menu or dropdown `label` into view and opens it, hands the state to `visit`
/// and closes it again.
fn visit_with_open(
    h: &mut App<'_>,
    role: Role,
    label: &str,
    state: &str,
    visit: &mut dyn FnMut(&App<'_>, &str),
) {
    let before = open_layers(h).len();
    let rect = h
        .query_by_role_and_label(role, label)
        .unwrap_or_else(|| panic!("{state}: no {label}"))
        .rect();
    let screen = h.ctx.content_rect();
    h.get_by_role_and_label(role, label).scroll_to_me();
    h.run();
    h.run();
    h.get_by_role_and_label(role, label).click_accesskit();
    h.run();
    h.run();
    assert!(
        open_layers(h).len() > before,
        "{state}: {label} at {rect:?} -> {:?} in {screen:?} opened nothing",
        h.get_by_role_and_label(role, label).rect()
    );
    visit(h, &format!("{state}・{label}"));
    egui::Popup::close_all(&h.ctx);
    h.run();
}

/// The toolbar's tool menu: a narrow window puts every tool in it, so it is just ツール….
fn tool_menu_label(h: &App<'_>) -> &'static str {
    if h.query_by_label("ほかのツール…").is_some() {
        "ほかのツール…"
    } else {
        "ツール…"
    }
}

/// Opens every dialog, menu and dropdown of both workspaces in turn, each tool, the
/// 詳細設定 panel and the §7.2 states past the sheet, and hands each to `visit`. A window
/// too narrow for the inspector opens it over the sheet first, so its menus are there too.
fn walk_every_overlay(w: f32, hgt: f32, ppp: f32, visit: &mut dyn FnMut(&App<'_>, &str)) {
    use super::tools::ToolKind;
    const TOOLS: [ToolKind; 6] = [
        ToolKind::FilenameToTag,
        ToolKind::TextList,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];
    let build = || {
        Harness::builder()
            .with_size(vec2(w, hgt))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc))
    };
    let settle = |h: &mut App<'_>| {
        h.run();
        h.run();
    };

    let mut h = build();
    visit(&h, "変換・空");
    visit_with_open(&mut h, Role::Button, "表示設定", "変換・空", visit);
    if w < super::RESPONSIVE_INSPECTOR_BREAKPOINT {
        h.state_mut().view.convert_narrow_settings_open = true;
        settle(&mut h);
        visit(&h, "変換・狭幅設定ドロワー");
        h.state_mut().view.convert_narrow_settings_open = false;
        settle(&mut h);
    }
    h.state_mut().view.keys_open = true;
    settle(&mut h);
    visit(&h, "変換・F1");
    h.state_mut().view.keys_open = false;
    h.state_mut().view.preset_modal_open = true;
    settle(&mut h);
    visit(&h, "変換・プリセット管理");
    h.state_mut().view.preset_modal_open = false;
    settle(&mut h);
    // The user's presets under the longest names, and the notice of saving one.
    add_long_user_presets(&mut h);
    h.state_mut().view.preset_notice = Some(format!(
        "プリセット「{}」を登録しました。",
        LONG_PRESET_NAMES[0]
    ));
    h.state_mut().view.preset_modal_open = true;
    settle(&mut h);
    visit(&h, "変換・長い名前のプリセット管理");
    let at = h.get_by_label("プリセット名").rect().center();
    wheel_down(&mut h, at, 2000.0);
    visit(&h, "変換・長い名前のプリセット管理の下");
    // A cut name reads whole in its tooltip, which wraps inside the window.
    let name = h
        .query_all_by_role(Role::Label)
        .find(|node| {
            let node = node.accesskit_node();
            node.label().or_else(|| node.value()).as_deref() == Some(LONG_PRESET_NAMES[0])
        })
        .expect("the long name's label")
        .rect();
    h.hover_at(name.center());
    h.run_steps(6);
    assert!(
        open_layers(&h)
            .iter()
            .any(|(layer, _)| layer.order == egui::Order::Tooltip),
        "the cut name shows no tooltip"
    );
    visit(&h, "変換・長い名前のツールチップ");
    h.state_mut().view.preset_modal_open = false;
    h.state_mut().view.preset_notice = None;
    settle(&mut h);

    // Header preset dropdown lives in Tag Edit mode; verify long names + tooltips there.
    switch_to_metadata(&mut h);
    visit_with_open(
        &mut h,
        Role::ComboBox,
        "プリセットを選択",
        "タグ編集・長い名前",
        visit,
    );
    h.get_by_role_and_label(Role::ComboBox, "プリセットを選択")
        .click_accesskit();
    settle(&mut h);
    let item = h
        .get_by_role_and_label(Role::Button, &format!("[変換] {}", LONG_PRESET_NAMES[1]))
        .rect();
    h.hover_at(item.center());
    h.run_steps(6);
    assert!(
        open_layers(&h)
            .iter()
            .any(|(layer, _)| layer.order == egui::Order::Tooltip),
        "the cut item shows no tooltip"
    );
    visit(&h, "タグ編集・長い名前の一覧のツールチップ");
    egui::Popup::close_all(&h.ctx);
    h.event(egui::Event::PointerGone);
    h.get_by_role_and_label(Role::Tab, "変換").click();
    settle(&mut h);

    queue_with_tags(&mut h, &["01.wav", "02.wav"]);
    visit_with_open(
        &mut h,
        Role::Button,
        "01.wav の操作メニュー",
        "変換・追加",
        visit,
    );
    enter_tag_adjust(&mut h);
    let tools = tool_menu_label(&h);
    visit_with_open(&mut h, Role::Button, tools, "変換・タグ調整", visit);
    checkbox(&h, "01.wav を選択").click();
    h.state_mut().view.convert_narrow_inspector_open = true;
    settle(&mut h);
    visit(&h, "変換・1 曲");
    for label in ["タイトル の操作", "ジャケットの操作", "トラック の操作"] {
        visit_with_open(&mut h, Role::Button, label, "変換・1 曲", visit);
    }
    // An extended tag with a long name and value, in the inspector's last section.
    let first = h.state().session.track_ids()[0];
    let mut snap = make_snapshot(
        "01.wav",
        crate::metadata::AudioFormat::Wav,
        None,
        Some("Nayu"),
        None,
    );
    snap.metadata
        .custom
        .insert(LONG_TAG_KEY.to_owned(), vec![LONG_TAG_VALUE.to_owned()]);
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(vec![(first, Ok(Box::new(snap)))]));
    h.state_mut().view.inspector.convert_advanced_open = true;
    h.state_mut().view.inspector.convert_custom_open = true;
    settle(&mut h);
    h.get_by_label(&format!("{LONG_TAG_KEY} の操作"))
        .scroll_to_me();
    settle(&mut h);
    visit(&h, "変換・拡張タグ");
    visit_with_open(
        &mut h,
        Role::Button,
        &format!("{LONG_TAG_KEY} の操作"),
        "変換・拡張タグ",
        visit,
    );
    h.state_mut().view.inspector.convert_advanced_open = false;
    h.state_mut().view.inspector.convert_custom_open = false;
    h.state_mut().view.convert_narrow_inspector_open = false;
    for kind in TOOLS {
        h.state_mut().view.convert_tools.active_tool = Some(kind);
        settle(&mut h);
        visit(&h, &format!("変換・{kind:?}"));
        let combo = match kind {
            ToolKind::TagToTag => Some("変更する項目"),
            ToolKind::ReplaceClean => Some("置換の対象"),
            _ => None,
        };
        if let Some(label) = combo {
            visit_with_open(&mut h, Role::ComboBox, label, "変換・ツール", visit);
        }
    }
    h.state_mut().view.convert_tools.active_tool = None;
    h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
    settle(&mut h);
    {
        use crate::pipeline::OutputFormatKind;
        let settings = &mut h.state_mut().settings;
        settings.formats = settings
            .formats
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
    }
    h.state_mut().view.advanced_open = true;
    settle(&mut h);
    visit(&h, "変換・詳細設定");
    for label in [
        "ビットレート",
        "OGG 音質",
        "OGG タグ出力",
        "WAV タグ書き込み方式",
        "ID3v2 バージョン",
    ] {
        visit_with_open(&mut h, Role::ComboBox, label, "変換・詳細設定", visit);
    }
    h.state_mut().view.advanced_open = false;
    to_ready(&mut h);
    visit(&h, "変換・出力先の確認");

    let mut h = build();
    queue_with_tags(&mut h, &["01.wav", "02.wav", "03.wav"]);
    let ids = to_running(&mut h);
    finish(&mut h, ids[0], Ok(report("C:/audio/01.nomayeah.wav")));
    h.run();
    visit(&h, "変換・実行中");
    // The header shows the other workspace's run, in the room the tabs leave it.
    switch_to_metadata(&mut h);
    visit(&h, "タグ編集・変換の実行中");
    h.get_by_role_and_label(Role::Tab, "変換").click();
    h.run();
    finish(&mut h, ids[1], Err(failure("x", true)));
    finish(&mut h, ids[2], Ok(report("C:/audio/03.nomayeah.wav")));
    end_run(&mut h);
    visit(&h, "変換・完了");
    visit_with_open(
        &mut h,
        Role::Button,
        "01.wav の操作メニュー",
        "変換・完了",
        visit,
    );
    switch_to_metadata(&mut h);
    visit(&h, "タグ編集・変換の完了");
    h.state_mut().metadata.phase = crate::session::metadata::MetadataPhase::Saving {
        done: 3,
        total: 12,
        stop_requested: false,
    };
    h.get_by_role_and_label(Role::Tab, "変換").click();
    settle(&mut h);
    visit(&h, "変換・タグの保存中");

    // Every word the status column can show, with the rows' reasons under them.
    let mut h = build();
    switch_to_metadata(&mut h);
    let snaps = (1..=7)
        .map(|i| {
            let mut snap = make_snapshot(
                &format!("0{i}_song.wav"),
                crate::metadata::AudioFormat::Wav,
                Some("Song"),
                Some("Nayu"),
                None,
            );
            match i {
                1 => snap.diagnostics.wav_sync_mismatches.push("title".into()),
                2 => snap.diagnostics.c2pa_locations.push("riff:C2PA".into()),
                _ => {}
            }
            snap
        })
        .collect();
    let ids = seed_metadata_tracks(&mut h, snaps);
    {
        use crate::error::AppError;
        use crate::session::metadata::{MetadataCommand, MetadataEntryStatus};
        let app = h.state_mut();
        app.metadata.selection.clear();
        app.apply_metadata(MetadataCommand::ToggleSelect(ids[2]));
        app.apply_metadata(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(crate::metadata::TagPatch {
                album: crate::metadata::model::FieldPatch::Set("Winter EP".into()),
                ..crate::metadata::TagPatch::default()
            }),
            description: "walk".into(),
            coalesce_key: None,
        });
        let path = |i: usize| app.metadata.items[i].path.clone();
        let stale = AppError::StaleFile {
            path: path(5),
            detail: "x".into(),
        };
        let locked = AppError::FileLocked {
            path: path(6),
            detail: "x".into(),
        };
        app.metadata.items[3].status = MetadataEntryStatus::Saving;
        app.metadata.items[4].status = MetadataEntryStatus::Saved;
        app.metadata.items[5].status = MetadataEntryStatus::Failed((&stale).into());
        app.metadata.items[6].status = MetadataEntryStatus::Failed((&locked).into());
    }
    settle(&mut h);
    visit(&h, "タグ編集・状態");
    // A short window shows the failures (and their reasons) only once the sheet scrolls.
    let at = h
        .get_by_label("01_song.wav の状態: WAV 不整合")
        .rect()
        .center();
    wheel_down(&mut h, at, 2000.0);
    visit(&h, "タグ編集・状態の下");

    let mut h = build();
    switch_to_metadata(&mut h);
    visit(&h, "タグ編集・空");
    visit_with_open(
        &mut h,
        Role::Button,
        "フォルダーを追加…",
        "タグ編集・空",
        visit,
    );
    let mut snap = make_snapshot(
        "01_op.wav",
        crate::metadata::AudioFormat::Wav,
        Some("Opening"),
        Some("Nayu"),
        None,
    );
    snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
    snap.metadata
        .custom
        .insert(LONG_TAG_KEY.to_owned(), vec![LONG_TAG_VALUE.to_owned()]);
    let second = make_snapshot(
        "02_ed.mp3",
        crate::metadata::AudioFormat::Mp3,
        Some("Ending"),
        None,
        None,
    );
    let first = seed_metadata_tracks(&mut h, vec![snap, second])[0];
    let select_first = |h: &mut App<'_>| {
        h.state_mut().metadata.selection.clear();
        h.state_mut()
            .apply_metadata(crate::session::metadata::MetadataCommand::ToggleSelect(
                first,
            ));
        h.state_mut().view.metadata_inspector_open = true;
        h.run();
        h.run();
    };
    select_first(&mut h);
    visit(&h, "タグ編集・1 曲");
    visit_with_open(
        &mut h,
        Role::Button,
        "タイトル の操作",
        "タグ編集・1 曲",
        visit,
    );
    h.state_mut().view.inspector.advanced_open = true;
    h.state_mut().view.inspector.custom_open = true;
    select_first(&mut h);
    h.get_by_label(&format!("{LONG_TAG_KEY} の操作"))
        .scroll_to_me();
    settle(&mut h);
    visit(&h, "タグ編集・拡張タグ");
    visit_with_open(
        &mut h,
        Role::Button,
        &format!("{LONG_TAG_KEY} の操作"),
        "タグ編集・拡張タグ",
        visit,
    );
    h.state_mut().view.inspector.advanced_open = false;
    h.state_mut().view.inspector.custom_open = false;
    select_first(&mut h);
    // The narrow inspector covers the rows' ⋯ and the toolbar.
    h.state_mut().view.metadata_inspector_open = false;
    settle(&mut h);
    let tools = tool_menu_label(&h);
    for label in ["01_op.wav の操作メニュー", tools] {
        visit_with_open(&mut h, Role::Button, label, "タグ編集・1 曲", visit);
    }
    for kind in TOOLS {
        h.state_mut().view.tools.active_tool = Some(kind);
        settle(&mut h);
        visit(&h, &format!("タグ編集・{kind:?}"));
        if kind == ToolKind::TagToFilename {
            visit_with_open(
                &mut h,
                Role::ComboBox,
                "名前が重なったとき",
                "タグ編集・ツール",
                visit,
            );
        }
    }
    h.state_mut().view.tools.active_tool = None;
    h.state_mut().view.tools.history_open = true;
    settle(&mut h);
    visit(&h, "タグ編集・保存履歴");
    h.state_mut().view.tools.history_open = false;
    h.state_mut().view.table.filter_open = true;
    settle(&mut h);
    visit_with_open(
        &mut h,
        Role::ComboBox,
        "形式で絞り込む",
        "タグ編集・絞り込み",
        visit,
    );
    h.state_mut().view.table.filter_open = false;
    select_first(&mut h);
    h.state_mut().apply_artwork_png_bytes(
        super::ArtworkPickerTarget::MetadataSelected(
            crate::session::metadata::ArtworkAttachMode::ReplaceFront,
        ),
        sample_png_bytes(64, 64),
    );
    wait_for(&mut h, "64×64");
    h.state_mut().view.inspector.show_picture_strip = true;
    select_first(&mut h);
    visit_with_open(
        &mut h,
        Role::ComboBox,
        "種類",
        "タグ編集・ジャケット",
        visit,
    );
    select_first(&mut h);
    visit_with_open(
        &mut h,
        Role::Button,
        "ジャケットの操作",
        "タグ編集・ジャケット",
        visit,
    );
    select_first(&mut h);
    h.state_mut().view.inspector.optimize_open = true;
    wait_for(&mut h, "ジャケット最適化");
    visit(&h, "タグ編集・最適化");
    for label in ["出力形式", "正方形"] {
        select_first(&mut h);
        visit_with_open(&mut h, Role::ComboBox, label, "タグ編集・最適化", visit);
    }
    h.state_mut().view.inspector.optimize_open = false;
    h.state_mut().view.inspector.extract_open = true;
    settle(&mut h);
    visit(&h, "タグ編集・画像の書き出し");
    h.state_mut().view.inspector.extract_open = false;

    h.state_mut().metadata.phase =
        crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(one_file_save_plan()));
    settle(&mut h);
    visit(&h, "タグ編集・保存前");
    h.state_mut().view.tools.save_options_open = true;
    settle(&mut h);
    visit(&h, "タグ編集・保存前の詳細");
    for label in ["フルバックアップ (.bak)", "WAV 方式", "ID3v2", "MP3 ID3v1"] {
        visit_with_open(
            &mut h,
            Role::ComboBox,
            label,
            "タグ編集・保存前の詳細",
            visit,
        );
    }
}

/// Adds each 適用 of the open tool that is not in view above the execution bar to `bad`:
/// the tool's form scrolls, and 適用 stays where it can be pressed (§4.6).
fn collect_apply_out_of_view(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
    for node in h.query_all_by_role_and_label(Role::Button, "プレビューを適用") {
        let rect = node.rect();
        if rect.top() < 0.0 || rect.bottom() > bar_top + 0.01 {
            bad.push(format!("{state}: 適用 at {rect:?}, the bar at {bar_top}"));
        }
    }
}

/// Quality gate B1 (§7.2) for what opens over the window: at each window size of §7.2 at
/// 100% and 150%, and the smallest at 115% and 130% too, every dialog, menu and dropdown
/// of both workspaces, the narrow inspector and each tool's panel stay inside the window,
/// no text in them, the sheets or the status column is cut off, and each tool's 適用
/// stays in view above the execution bar.
#[test]
fn b1_every_dialog_menu_and_dropdown_stays_inside_the_window() {
    const CASES: [(f32, f32, f32); 8] = [
        (720.0, 560.0, 1.0),
        (720.0, 560.0, 1.15),
        (720.0, 560.0, 1.3),
        (720.0, 560.0, 1.5),
        (1120.0, 760.0, 1.0),
        (1120.0, 760.0, 1.5),
        (1920.0, 1080.0, 1.0),
        (1920.0, 1080.0, 1.5),
    ];
    let bad: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = CASES
            .into_iter()
            .map(|(w, hgt, ppp)| {
                scope.spawn(move || {
                    let mut local = Vec::new();
                    let case = format!("{w}x{hgt} @{ppp}x");
                    walk_every_overlay(w / ppp, hgt / ppp, ppp, &mut |h, state| {
                        let state = format!("{case} {state}");
                        collect_layers_past_the_window(h, &state, &mut local);
                        collect_cut_text(h, &state, &mut local);
                        collect_labels_under_controls(h, &state, &mut local);
                        collect_shortened_status_words(h, &state, &mut local);
                        collect_hidden_scroll_bars(h, &state, &mut local);
                        let tools = [
                            "FilenameToTag",
                            "TextList",
                            "AutoNumber",
                            "TagToTag",
                            "TagToFilename",
                            "ReplaceClean",
                        ];
                        if tools.iter().any(|tool| state.ends_with(tool)) {
                            collect_apply_out_of_view(h, &state, &mut local);
                        }
                    });
                    local
                })
            })
            .collect();

        let mut all = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(mut local) => all.append(&mut local),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        all
    });
    assert!(
        bad.is_empty(),
        "B1: {} layers past the window:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

#[test]
fn ui_harness_keeps_default_max_steps_of_four() {
    struct RepaintProbe {
        remaining: usize,
    }
    impl egui::Plugin for RepaintProbe {
        fn debug_name(&self) -> &'static str {
            "repaint_probe"
        }
        fn on_end_pass(&mut self, ui: &mut egui::Ui) {
            if self.remaining > 0 {
                self.remaining -= 1;
                ui.ctx().request_repaint();
            }
        }
    }

    let mut h = sized(720.0, 560.0);
    // 5 immediate repaint requests settle on step 7 (egui schedules one extra
    // settling pass after the final immediate request). With the default
    // max_steps = 4 preserved, try_run() must reject this sequence.
    h.ctx.add_plugin(RepaintProbe { remaining: 5 });
    let err = h
        .try_run()
        .expect_err("a 7-step repaint sequence must fail under default max_steps = 4");
    assert_eq!(err.max_steps, 4);
    assert_eq!(err.steps_to_settle, Some(7));
}

// --- Round 7 regression tests (R1–R5 & adjacent states) ----------------------

/// Checks every painted stroked rectangle (>= 12 pt on either side) for 4 px grid alignment
/// at 1120x760 @ 100% (B3 all-components reading).
fn collect_off_grid_painted_outlines(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    fn walk(shape: &egui::Shape, out: &mut Vec<(egui::Rect, egui::Color32, f32)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Rect(rect) if rect.stroke.width > 0.0 && rect.stroke.color.a() > 0 => {
                out.push((rect.rect, rect.stroke.color, rect.stroke.width));
            }
            _ => {}
        }
    }
    let mut rects = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut rects);
    }
    for (rect, color, sw) in rects {
        if rect.width() < 12.0 && rect.height() < 12.0 {
            continue;
        }
        let w_rem = (rect.width() / 4.0 - (rect.width() / 4.0).round()).abs() * 4.0;
        let h_rem = (rect.height() / 4.0 - (rect.height() / 4.0).round()).abs() * 4.0;
        if w_rem > 0.05 || h_rem > 0.05 {
            bad.push(format!(
                "{state}: painted outline {:.3}x{:.3} at {rect:?} stroke={sw:.1} #{:02X}{:02X}{:02X}{:02X}",
                rect.width(),
                rect.height(),
                color.r(),
                color.g(),
                color.b(),
                color.a()
            ));
        }
    }
}

/// Checks painted text even if scrolled vertically out of view whenever its horizontal
/// span runs past its own clip rect (catches unwrapped/widened content inside ScrollArea).
fn collect_horizontal_text_overflow(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    fn walk(
        shape: &egui::Shape,
        clip: egui::Rect,
        out: &mut Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, clip, out);
                }
            }
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
                clip,
            )),
            _ => {}
        }
    }
    let screen = h.ctx.content_rect();
    let fields: Vec<egui::Rect> = h
        .query_all_by_role(Role::TextInput)
        .map(|node| node.rect())
        .collect();
    let mut found = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, clipped.clip_rect, &mut found);
    }
    for (text, rect, clip) in found {
        let shown = clip.intersect(screen);
        let in_field = fields
            .iter()
            .any(|field| field.expand(2.0).contains_rect(clip));
        if in_field || shown.width() <= 20.0 {
            continue;
        }
        if rect.left() < shown.left() - 0.5 || rect.right() > shown.right() + 0.5 {
            bad.push(format!(
                "{state}: {:?} at {rect:?} exceeds horizontal clip {shown:?}",
                text.chars().take(60).collect::<String>()
            ));
        }
    }
}

/// Inspects every painted format stamp (`height == 24`) and verifies its label glyphs
/// sit inside the stamp's left and right borders with positive clearance and no icon collision.
fn collect_stamp_glyph_issues(h: &App<'_>, state: &str, bad: &mut Vec<String>) {
    fn walk(
        shape: &egui::Shape,
        stamps: &mut Vec<egui::Rect>,
        texts: &mut Vec<(String, egui::Rect)>,
        strokes: &mut Vec<egui::Rect>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, stamps, texts, strokes);
                }
            }
            egui::Shape::Rect(r) => {
                if r.stroke.width > 0.0
                    && (r.rect.height() - 24.0).abs() < 0.2
                    && (36.0..=56.0).contains(&r.rect.width())
                {
                    stamps.push(r.rect);
                }
            }
            egui::Shape::Text(t) => {
                let txt = t.galley.text();
                if matches!(txt, "WAV" | "MP3" | "OGG" | "FLAC" | "失敗") {
                    texts.push((txt.to_owned(), t.galley.rect.translate(t.pos.to_vec2())));
                }
            }
            egui::Shape::Path(path) if path.points.len() >= 2 => {
                let mut bounds = egui::Rect::NOTHING;
                for &pt in &path.points {
                    bounds.extend_with(pt);
                }
                if bounds.is_positive() {
                    strokes.push(bounds.expand(path.stroke.width * 0.5));
                }
            }
            egui::Shape::LineSegment { points, stroke } => {
                let bounds = egui::Rect::from_two_pos(points[0], points[1]);
                strokes.push(bounds.expand(stroke.width * 0.5));
            }
            _ => {}
        }
    }
    let mut stamps = Vec::new();
    let mut texts = Vec::new();
    let mut strokes = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut stamps, &mut texts, &mut strokes);
    }
    // v2 AC6: Convert row output statuses are borderless 24 px badges; include their AccessKit
    // bounds alongside bordered Tag Edit stamps so glyph clearance and icon non-overlap are
    // verified with identical strictness.
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden() || !ak.has_bounds() || ak.role() != Role::Label {
            continue;
        }
        let Some(label) = ak.label().or_else(|| ak.value()) else {
            continue;
        };
        let is_fmt_status = label.starts_with("WAV、")
            || label.starts_with("MP3、")
            || label.starts_with("OGG、")
            || label.starts_with("FLAC、")
            || label == "失敗";
        if !is_fmt_status {
            continue;
        }
        let rect = node.rect();
        if (rect.height() - 24.0).abs() < 0.5
            && (32.0..=72.0).contains(&rect.width())
            && !stamps
                .iter()
                .any(|existing| existing.center().distance(rect.center()) < 2.0)
        {
            stamps.push(rect);
        }
    }
    assert!(!stamps.is_empty(), "{state}: expected at least one stamp");
    for (txt, tr) in &texts {
        let Some(sr) = stamps.iter().find(|s| s.contains(tr.center())) else {
            continue;
        };
        let left_margin = tr.left() - sr.left();
        let right_margin = sr.right() - tr.right();
        if left_margin < 2.0 || right_margin < 2.0 {
            bad.push(format!(
                "{state}: stamp {txt:?} text ({:.2}..{:.2}, w={:.2}) in stamp ({:.2}..{:.2}, w={:.2}) left_m={left_margin:.2} right_m={right_margin:.2}",
                tr.left(),
                tr.right(),
                tr.width(),
                sr.left(),
                sr.right(),
                sr.width()
            ));
        }
        for icon in &strokes {
            if sr.expand(0.5).contains_rect(*icon)
                && icon.width() < 16.0
                && icon.height() < 16.0
                && icon.right() > tr.left() - 0.5
            {
                bad.push(format!(
                    "{state}: stamp {txt:?} icon {icon:?} collides with text {tr:?} in {sr:?}"
                ));
            }
        }
    }
}

/// R1: Enabling Auto Fade-Out in Detail Settings must not cause cascading horizontal growth
/// across any size, zoom, theme, format/bitrate combination, or scroll position, and must
/// satisfy all-components B3 at 1120x760 @ 100%.
#[test]
fn r1_advanced_settings_fade_out_keeps_width_controls_and_b3_grid() {
    use crate::metadata::model::OggMetadataMode;
    use crate::session::{FadeOut, Mp3Mode};

    let mut bad = Vec::new();
    let cases = [
        (1120.0_f32, 760.0_f32, 1.0_f32),
        (720.0, 560.0, 1.0),
        (720.0, 560.0, 1.15),
        (720.0, 560.0, 1.3),
        (720.0, 560.0, 1.5),
        (1120.0, 760.0, 1.5),
        (1920.0, 1080.0, 1.5),
    ];

    for (w, hgt, ppp) in cases {
        let check_b3 = (w - 1120.0).abs() < 0.1 && (ppp - 1.0).abs() < 0.01;
        let themes: &[super::theme::ThemeMode] = if check_b3 || (w == 720.0 && ppp == 1.5) {
            &[super::theme::ThemeMode::Ink, super::theme::ThemeMode::Paper]
        } else {
            &[super::theme::ThemeMode::Ink]
        };

        for &theme_mode in themes {
            for variant in [
                "wav-fade-on",
                "all-vbr-fade-on",
                "all-cbr-fade-off",
                "all-fade-disabled",
            ] {
                let mut h = Harness::builder()
                    .with_size(vec2(w / ppp, hgt / ppp))
                    .with_pixels_per_point(ppp)
                    .build_eframe(|cc| super::App::new(cc));
                h.state_mut().view.prefs.theme = theme_mode;
                let prefs = h.state().view.prefs.clone();
                super::theme::apply_preferences(&h.ctx, &prefs);
                {
                    let s = &mut h.state_mut().settings;
                    match variant {
                        "wav-fade-on" => {
                            s.fade_out = Some(FadeOut::default());
                        }
                        "all-vbr-fade-on" => {
                            for f in OutputFormatKind::ALL {
                                s.formats = s.formats.with(f);
                            }
                            s.mp3_mode = Mp3Mode::Vbr;
                            s.metadata_options.ogg_metadata_mode = OggMetadataMode::Full;
                            s.fade_out = Some(FadeOut::default());
                        }
                        "all-cbr-fade-off" => {
                            for f in OutputFormatKind::ALL {
                                s.formats = s.formats.with(f);
                            }
                            s.mp3_mode = Mp3Mode::Cbr;
                            s.metadata_options.ogg_metadata_mode = OggMetadataMode::TextOnly;
                            s.fade_out = None;
                        }
                        _ => {
                            for f in OutputFormatKind::ALL {
                                s.formats = s.formats.with(f);
                            }
                            s.mp3_mode = Mp3Mode::Vbr;
                            s.normalize_enabled = false;
                            s.fade_out = Some(FadeOut::default());
                        }
                    }
                }
                h.state_mut().view.advanced_open = true;
                h.run_steps(4);

                let tag = format!("{w}x{hgt}@{ppp}x {theme_mode:?} {variant}");
                let screen = h.ctx.content_rect();
                let check_now = |h: &App<'_>, suffix: &str, bad: &mut Vec<String>| {
                    let s = format!("{tag} {suffix}");
                    collect_layers_past_the_window(h, &s, bad);
                    collect_cut_text(h, &s, bad);
                    collect_horizontal_text_overflow(h, &s, bad);
                    collect_hidden_scroll_bars(h, &s, bad);
                    if check_b3 {
                        collect_off_grid_parts(h, &s, bad);
                        collect_off_grid_painted_outlines(h, &s, bad);
                    }
                    // Heading must never be shifted left past clip or out of the viewport.
                    let heading = h.get_by_role_and_label(Role::Label, "詳細設定").rect();
                    if heading.left() < 0.0 || heading.right() > screen.right() + 0.5 {
                        bad.push(format!(
                            "{s}: heading out of bounds {heading:?} in {screen:?}"
                        ));
                    }
                    // Every slider and combobox in the panel must stay inside the viewport horizontally.
                    for role in [Role::Slider, Role::ComboBox, Role::CheckBox] {
                        for node in h.query_all_by_role(role) {
                            let r = node.rect();
                            if r.left() >= screen.right() - super::INSPECTOR_WIDTH - 4.0
                                && (r.right() > screen.right() + 0.5 || r.width() > 280.5)
                            {
                                bad.push(format!(
                                    "{s}: {role:?} {:?} at {r:?} exceeds panel width/right ({screen:?})",
                                    node.accesskit_node().label().unwrap_or_default()
                                ));
                            }
                        }
                    }
                };

                check_now(&h, "top", &mut bad);

                // Scroll all the way to the bottom (C2PA, WAV tag policy, ID3v2, format reference).
                let close_rect = h.get_by_label("詳細設定を閉じる").rect();
                let over_panel = egui::pos2(close_rect.left() - 60.0, screen.center().y);
                wheel_down(&mut h, over_panel, 3000.0);
                h.run_steps(4);
                check_now(&h, "bottom", &mut bad);
                // Bottom controls must actually be reachable inside the viewport.
                let id3_rect = h
                    .get_by_role_and_label(Role::ComboBox, "ID3v2 バージョン")
                    .rect();
                if id3_rect.right() > screen.right() + 0.5 || id3_rect.left() < 0.0 {
                    bad.push(format!(
                        "{tag} bottom: ID3v2 combo out of view {id3_rect:?}"
                    ));
                }
                let c2pa_rect = h
                    .get_by_role_and_label(Role::CheckBox, "C2PA を残す")
                    .rect();
                if c2pa_rect.right() > screen.right() + 0.5 || c2pa_rect.left() < 0.0 {
                    bad.push(format!(
                        "{tag} bottom: C2PA checkbox out of view {c2pa_rect:?}"
                    ));
                }
            }
        }
    }

    assert!(
        bad.is_empty(),
        "R1: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// R2: Common changes in both Convert and Tag Edit Confirmation Views must wrap within the
/// available width even with a 120-char common value + multiple fields, keeping the notice
/// column, row diffs, C2PA controls, save options, C8 structure, and full-value access intact.
#[test]
fn r2_confirm_common_changes_wrap_within_viewport_for_convert_and_tag_edit() {
    use crate::metadata::{
        AudioFormat, AudioStreamInfo, BatchEditOptions, BatchEditPlan, ContainerDiagnostics,
        FieldPatch, FileDiff, FileRevision, PlannedFileEdit, TagPatch, TrackMetadata,
    };

    let long_val_120 = "冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル";
    assert_eq!(long_val_120.chars().count(), 120);
    let mut bad = Vec::new();
    let cases = [
        (720.0_f32, 560.0_f32, 1.5_f32),
        (720.0, 560.0, 1.3),
        (720.0, 560.0, 1.15),
        (720.0, 560.0, 1.0),
        (1120.0, 760.0, 1.0),
        (1120.0, 760.0, 1.5),
        (1920.0, 1080.0, 1.5),
    ];

    for (w, hgt, ppp) in cases {
        let check_b3 = (w - 1120.0).abs() < 0.1 && (ppp - 1.0).abs() < 0.01;
        let tag = format!("{w}x{hgt}@{ppp}x");
        let build = || {
            Harness::builder()
                .with_size(vec2(w / ppp, hgt / ppp))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc))
        };

        // 1. Convert Confirmation with 120-char Album + Artist + Genre + C2PA + cleared Comment
        {
            let mut h = build();
            queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
            let ids = h.state().session.track_ids();
            let mut updates = Vec::new();
            for (idx, id) in ids.iter().enumerate() {
                let mut snap = make_snapshot(
                    if idx == 0 {
                        "01_opening.wav"
                    } else {
                        "02_night_drive.wav"
                    },
                    AudioFormat::Wav,
                    None,
                    Some("OldArtist"),
                    None,
                );
                snap.metadata.comment = Some("OldComment".into());
                snap.diagnostics.c2pa_locations.push("riff:C2PA".into());
                updates.push((*id, Ok(Box::new(snap))));
            }
            h.state_mut()
                .session
                .apply(WorkerEvent::MetadataRead(updates));
            let patch = TagPatch {
                album: FieldPatch::Set(long_val_120.to_owned()),
                artist: FieldPatch::Set("Nayu / Mastering Studio".to_owned()),
                genre: FieldPatch::Set("Electronic Ambient".to_owned()),
                comment: FieldPatch::Clear,
                ..TagPatch::default()
            };
            h.state_mut()
                .session
                .apply(Command::SetBatchMetadataPatch(Box::new(patch)));
            to_ready(&mut h);
            h.run_steps(4);

            let state = format!("{tag} convert-confirm-120");
            let screen = h.ctx.content_rect();
            collect_layers_past_the_window(&h, &state, &mut bad);
            collect_cut_text(&h, &state, &mut bad);
            collect_horizontal_text_overflow(&h, &state, &mut bad);
            if check_b3 {
                collect_off_grid_parts(&h, &state, &mut bad);
                collect_off_grid_painted_outlines(&h, &state, &mut bad);
            }
            // C8: common field label sits directly above its value (not "アルバム → ...").
            let album_lbl = h.get_by_role_and_label(Role::Label, "アルバム").rect();
            let album_val = h.get_by_role_and_label(Role::Label, long_val_120).rect();
            if (album_lbl.left() - album_val.left()).abs() > 0.5
                || album_val.top() < album_lbl.bottom() - 0.5
            {
                bad.push(format!(
                    "{state}: C8 album label {album_lbl:?} and value {album_val:?} not stacked"
                ));
            }
            if album_val.right() > screen.right() + 0.5 {
                bad.push(format!(
                    "{state}: album value {album_val:?} overflows {screen:?}"
                ));
            }
            // Deletion common change ("（削除）") stays in bounds and stacked under "コメント".
            let comment_lbl = h.get_by_role_and_label(Role::Label, "コメント").rect();
            let deleted_val = h.get_by_role_and_label(Role::Label, "（削除）").rect();
            if deleted_val.right() > screen.right() + 0.5
                || (comment_lbl.left() - deleted_val.left()).abs() > 0.5
            {
                bad.push(format!(
                    "{state}: comment deletion {comment_lbl:?} / {deleted_val:?} out of bounds"
                ));
            }
            // "注意" table column header must be painted inside the viewport.
            let notice_hdr = h.output().shapes.iter().find_map(|c| {
                fn find_text(s: &egui::Shape, target: &str) -> Option<egui::Rect> {
                    match s {
                        egui::Shape::Vec(v) => v.iter().find_map(|x| find_text(x, target)),
                        egui::Shape::Text(t) if t.galley.text() == target => {
                            Some(t.galley.rect.translate(t.pos.to_vec2()))
                        }
                        _ => None,
                    }
                }
                find_text(&c.shape, "注意")
            });
            match notice_hdr {
                Some(r) if r.right() <= screen.right() + 0.5 => {}
                other => bad.push(format!(
                    "{state}: 注意 header {other:?} missing or past {screen:?}"
                )),
            }
            // Full value remains reachable via hover tooltip on the truncated common value.
            if w == 720.0 && ppp == 1.5 {
                h.hover_at(album_val.center());
                h.run_steps(6);
                let has_tip = open_layers(&h)
                    .iter()
                    .any(|(layer, _)| layer.order == egui::Order::Tooltip);
                if !has_tip {
                    bad.push(format!(
                        "{state}: hovering truncated 120-char value showed no tooltip"
                    ));
                }
                h.event(egui::Event::PointerGone);
                h.run_steps(2);
            }
        }

        // 2. Tag Edit Confirmation with 120-char Album + Artist + Genre + C2PA + Save Options
        {
            let mut h = build();
            switch_to_metadata(&mut h);
            let mut items = Vec::new();
            for (fname, title) in [("01_op.wav", "Opening"), ("02_ed.mp3", "Ending")] {
                let path = PathBuf::from(format!("C:/music/{fname}"));
                let before = TrackMetadata {
                    title: Some(title.into()),
                    ..TrackMetadata::default()
                };
                let after = TrackMetadata {
                    title: Some(title.into()),
                    album: Some(long_val_120.to_owned()),
                    artist: Some("Nayu / Mastering Studio".to_owned()),
                    genre: Some("Electronic Ambient".to_owned()),
                    ..before.clone()
                };
                items.push(PlannedFileEdit {
                    path: path.clone(),
                    format: if fname.ends_with(".wav") {
                        AudioFormat::Wav
                    } else {
                        AudioFormat::Mp3
                    },
                    expected_revision: FileRevision::from_bytes(b"x", 0),
                    audio_info: AudioStreamInfo::default(),
                    diff: FileDiff::compute(
                        path,
                        &before,
                        &after,
                        Vec::new(),
                        vec!["riff:C2PA".into()],
                    ),
                    before_metadata: before,
                    after_metadata: after,
                    needs_metadata_write: true,
                    rename_to: None,
                    is_case_only_rename: false,
                    warnings: Vec::new(),
                    diagnostics: ContainerDiagnostics::default(),
                });
            }
            let plan = BatchEditPlan {
                items,
                affected_count: 2,
                unchanged_count: 0,
                rename_count: 0,
                c2pa_removal_count: 2,
                warnings: Vec::new(),
                options: BatchEditOptions::default(),
            };
            h.state_mut().metadata.phase =
                crate::session::metadata::MetadataPhase::PreviewingSave(Box::new(plan));
            h.run_steps(4);

            let state = format!("{tag} tag-confirm-120");
            let screen = h.ctx.content_rect();
            collect_layers_past_the_window(&h, &state, &mut bad);
            collect_cut_text(&h, &state, &mut bad);
            collect_horizontal_text_overflow(&h, &state, &mut bad);
            if check_b3 {
                collect_off_grid_parts(&h, &state, &mut bad);
                collect_off_grid_painted_outlines(&h, &state, &mut bad);
            }
            let opt_btn = h
                .get_by_role_and_label(
                    Role::Button,
                    "詳細上書き保存オプション（バックアップ・WAV / ID3 方式）",
                )
                .rect();
            if opt_btn.right() > screen.right() + 0.5 || opt_btn.left() < 0.0 {
                bad.push(format!(
                    "{state}: 詳細上書き保存オプション button {opt_btn:?} past {screen:?}"
                ));
            }
            // Open detailed save options and verify they stay inside the viewport horizontally too.
            h.state_mut().view.tools.save_options_open = true;
            h.run_steps(4);
            let opt_state = format!("{state}-opts-open");
            collect_cut_text(&h, &opt_state, &mut bad);
            collect_horizontal_text_overflow(&h, &opt_state, &mut bad);
        }
    }

    assert!(
        bad.is_empty(),
        "R2: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// R3: Format stamps (especially FLAC) must keep all glyphs inside their borders with positive
/// clearance across all 4 formats in Queued / Running / Stopping / Done / Failed / Mixed states
/// at narrow and wide viewports, while keeping row menus and inline Title editing reachable.
#[test]
fn r3_four_format_stamps_keep_glyphs_inside_border_across_states_and_widths() {
    let mut bad = Vec::new();
    let cases = [
        (720.0_f32, 560.0_f32, 1.5_f32),
        (720.0, 560.0, 1.3),
        (720.0, 560.0, 1.15),
        (720.0, 560.0, 1.0),
        (1120.0, 760.0, 1.0),
        (1120.0, 760.0, 1.5),
        (1920.0, 1080.0, 1.5),
    ];

    for (w, hgt, ppp) in cases {
        let check_b3 = (w - 1120.0).abs() < 0.1 && (ppp - 1.0).abs() < 0.01;
        let tag = format!("{w}x{hgt}@{ppp}x");
        let build = || {
            Harness::builder()
                .with_size(vec2(w / ppp, hgt / ppp))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc))
        };

        // 1. Convert 4 formats: Queued -> Running (incl. Stopping) -> Done / Failed / Mixed
        let mut h = build();
        for f in OutputFormatKind::ALL {
            h.state_mut().settings.formats = h.state().settings.formats.with(f);
        }
        queue_with_tags(&mut h, &["01_opening.wav", "02_night.wav", "03_ending.wav"]);
        h.run_steps(3);
        let screen = h.ctx.content_rect();
        collect_stamp_glyph_issues(&h, &format!("{tag} 4fmt-queued"), &mut bad);
        let menu = h.get_by_label("01_opening.wav の操作メニュー").rect();
        if menu.right() > screen.right() + 0.5 {
            bad.push(format!("{tag} 4fmt-queued: menu {menu:?} past {screen:?}"));
        }
        if check_b3 {
            collect_off_grid_parts(&h, &format!("{tag} 4fmt-queued"), &mut bad);
            collect_off_grid_painted_outlines(&h, &format!("{tag} 4fmt-queued"), &mut bad);
        }

        // Running + Stopping
        let ids = to_running(&mut h);
        h.state_mut()
            .session
            .apply(WorkerEvent::ItemStarted(ids[3]));
        h.run_steps(3);
        collect_stamp_glyph_issues(&h, &format!("{tag} 4fmt-running"), &mut bad);
        h.state_mut().session.apply(Command::Stop);
        h.run_steps(3);
        collect_stamp_glyph_issues(&h, &format!("{tag} 4fmt-stopping"), &mut bad);

        // Row 1: all 4 Done, Row 2: all 4 Failed, Row 3: Mixed (WAV/OGG Done, MP3/FLAC Failed)
        let exts = ["wav", "mp3", "ogg", "flac"];
        for (idx, eid) in ids.iter().enumerate() {
            let ext = exts[idx % 4];
            let res = if idx < 4 || (idx >= 8 && idx % 2 == 0) {
                let mut rep = report(&format!("C:/audio/out_{idx}.{ext}"));
                rep.output_format = ext.to_owned();
                Ok(rep)
            } else {
                Err(failure("書き込みに失敗しました", true))
            };
            finish(&mut h, *eid, res);
        }
        end_run(&mut h);
        h.run_steps(3);
        collect_stamp_glyph_issues(&h, &format!("{tag} 4fmt-done-failed-mixed"), &mut bad);
        collect_cut_text(&h, &format!("{tag} 4fmt-done-failed-mixed"), &mut bad);
        let menu = h.get_by_label("01_opening.wav の操作メニュー").rect();
        if menu.right() > screen.right() + 0.5 {
            bad.push(format!("{tag} 4fmt-done: menu {menu:?} past {screen:?}"));
        }
        for expected in ["FLAC、完了", "FLAC、失敗", "WAV、完了", "MP3、失敗"] {
            if h.query_all_by_label(expected).next().is_none() {
                bad.push(format!(
                    "{tag} 4fmt-done: missing accessible stamp {expected:?}"
                ));
            }
        }
        if check_b3 {
            collect_off_grid_parts(&h, &format!("{tag} 4fmt-done"), &mut bad);
            collect_off_grid_painted_outlines(&h, &format!("{tag} 4fmt-done"), &mut bad);
        }

        // 2. Tag Edit stamps for all 4 formats in Clean / Saving / Saved / Failed
        let mut m = build();
        switch_to_metadata(&mut m);
        let snaps = vec![
            make_snapshot(
                "01.wav",
                crate::metadata::AudioFormat::Wav,
                Some("A"),
                None,
                None,
            ),
            make_snapshot(
                "02.mp3",
                crate::metadata::AudioFormat::Mp3,
                Some("B"),
                None,
                None,
            ),
            make_snapshot(
                "03.ogg",
                crate::metadata::AudioFormat::Ogg,
                Some("C"),
                None,
                None,
            ),
            make_snapshot(
                "04.flac",
                crate::metadata::AudioFormat::Flac,
                Some("D"),
                None,
                None,
            ),
        ];
        seed_metadata_tracks(&mut m, snaps);
        {
            use crate::session::metadata::MetadataEntryStatus;
            let items = &mut m.state_mut().metadata.items;
            items[0].status = MetadataEntryStatus::Saved;
            items[1].status = MetadataEntryStatus::Saving;
            items[2].status = MetadataEntryStatus::Failed(failure("err", true));
            items[3].status = MetadataEntryStatus::Saved;
        }
        m.run_steps(3);
        collect_stamp_glyph_issues(&m, &format!("{tag} tag-4fmt-saved"), &mut bad);
        m.state_mut().metadata.items[3].status =
            crate::session::metadata::MetadataEntryStatus::Failed(failure("err", true));
        m.run_steps(3);
        collect_stamp_glyph_issues(&m, &format!("{tag} tag-4fmt-flac-failed"), &mut bad);
    }

    assert!(
        bad.is_empty(),
        "R3: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// R4: Drag-hover outlines in both workspaces (empty and non-empty, Ink and Paper) must align
/// to the 4 px grid at 1120x760 @ 100% and stay inside their pane.
#[test]
fn r4_drop_hover_outlines_align_to_4px_grid_in_both_workspaces() {
    let mut bad = Vec::new();
    let hovered = egui::HoveredFile {
        path: Some(PathBuf::from("C:/audio/01.wav")),
        mime: String::new(),
    };

    for theme_mode in [super::theme::ThemeMode::Ink, super::theme::ThemeMode::Paper] {
        let build = || {
            let mut h = sized(1120.0, 760.0);
            h.state_mut().view.prefs.theme = theme_mode;
            let prefs = h.state().view.prefs.clone();
            super::theme::apply_preferences(&h.ctx, &prefs);
            h.run_steps(2);
            h
        };
        let th = format!("{theme_mode:?}");

        // Tag Edit empty: normal + hover
        let mut h = build();
        switch_to_metadata(&mut h);
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} tag-empty-normal"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} tag-empty-normal"), &mut bad);

        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} tag-empty-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} tag-empty-hover"), &mut bad);
        let signal = super::theme::palette(&h.ctx).signal;
        let outline = h.output().shapes.iter().find_map(|c| match &c.shape {
            egui::Shape::Rect(r)
                if r.stroke.color == signal
                    && (r.stroke.width - super::theme::STROKE_FOCUS).abs() < 0.01
                    && r.rect.width() > 500.0 =>
            {
                Some(r.rect)
            }
            _ => None,
        });
        match outline {
            Some(r) => {
                if r.right() > 1120.0 - super::INSPECTOR_WIDTH {
                    bad.push(format!(
                        "{th} tag-empty-hover: outline {r:?} crosses divider"
                    ));
                }
            }
            None => bad.push(format!("{th} tag-empty-hover: drop outline not painted")),
        }

        // Tag Edit non-empty: hover
        let mut h = build();
        switch_to_metadata(&mut h);
        seed_metadata_tracks(
            &mut h,
            vec![make_snapshot(
                "01.wav",
                crate::metadata::AudioFormat::Wav,
                Some("A"),
                None,
                None,
            )],
        );
        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} tag-nonempty-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} tag-nonempty-hover"), &mut bad);

        // Convert empty (normal, hover, normalize off + hover, advanced open + hover)
        let mut h = build();
        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} conv-empty-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} conv-empty-hover"), &mut bad);
        h.state_mut().settings.normalize_enabled = false;
        h.state_mut().view.advanced_open = true;
        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} conv-empty-adv-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} conv-empty-adv-hover"), &mut bad);

        // Convert non-empty: hover (idle + running/locked)
        let mut h = build();
        queue_with_tags(&mut h, &["01.wav", "02.wav"]);
        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} conv-nonempty-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} conv-nonempty-hover"), &mut bad);
        h.input_mut().hovered_files.clear();
        h.state_mut().view.prefs.reduce_motion = true;
        h.run_steps(2);
        let _ = to_running(&mut h);
        h.input_mut().hovered_files.push(hovered.clone());
        h.run_steps(2);
        collect_off_grid_parts(&h, &format!("{th} conv-running-hover"), &mut bad);
        collect_off_grid_painted_outlines(&h, &format!("{th} conv-running-hover"), &mut bad);
    }

    assert!(
        bad.is_empty(),
        "R4: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// R5: Stacked preset notice, convert notice, OGG notice, rule chips, folder error, and
/// unnamed warning must keep the table header and at least one full track row unobstructed,
/// scrollable, and editable even at 720x560 @ 150% (and 130%/115%), while preserving 5 rows
/// at 720x560 @ 100%.
#[test]
fn r5_stacked_notices_and_warnings_keep_header_and_first_row_visible() {
    use crate::metadata::actions::TagAction;
    use crate::metadata::model::OggMetadataMode;

    let mut bad = Vec::new();
    let long_path = format!(
        "フォルダーを開けませんでした: C:\\output\\{}\\01.wav",
        "LongestFolderSegment".repeat(10)
    );

    let check_sheet_visible = |h: &App<'_>,
                               state: &str,
                               first_row_label: &str,
                               bar_top_label: &str,
                               bad: &mut Vec<String>| {
        let screen = h.ctx.content_rect();
        let header = h
            .query_all_by_role(Role::ColumnHeader)
            .filter(|n| n.accesskit_node().has_bounds())
            .fold(egui::Rect::NOTHING, |acc, n| acc.union(n.rect()));
        let header = header.is_positive().then_some(header);
        let first_row = h.query_by_label(first_row_label).map(|n| n.rect());
        let bar_top = h
            .query_by_label(bar_top_label)
            .map(|n| n.rect().top())
            .unwrap_or(screen.bottom() - super::theme::EXEC_BAR_HEIGHT);

        let Some(header) = header else {
            bad.push(format!("{state}: header row missing"));
            return;
        };
        let Some(first_row) = first_row else {
            bad.push(format!("{state}: first row {first_row_label:?} missing"));
            return;
        };
        if header.bottom() > bar_top + 0.5 {
            bad.push(format!(
                "{state}: header {header:?} overlaps bottom notice/bar at y={bar_top:.1}"
            ));
        }
        if first_row.top() < header.bottom() - 0.5 {
            bad.push(format!(
                "{state}: first row {first_row:?} overlaps header {header:?}"
            ));
        }
        if first_row.bottom() > bar_top + 0.5 {
            bad.push(format!(
                "{state}: first row {first_row:?} clipped below y={bar_top:.1} (net visible {:.1}pt)",
                (bar_top - first_row.top()).max(0.0)
            ));
        }
        collect_cut_text(h, state, bad);
        collect_labels_under_controls(h, state, bad);
        collect_hidden_scroll_bars(h, state, bad);
    };

    for (w, hgt, ppp) in [
        (720.0_f32, 560.0_f32, 1.5_f32),
        (720.0, 560.0, 1.3),
        (720.0, 560.0, 1.15),
    ] {
        let tag = format!("{w}x{hgt}@{ppp}x");
        let build = || {
            Harness::builder()
                .with_size(vec2(w / ppp, hgt / ppp))
                .with_pixels_per_point(ppp)
                .build_eframe(|cc| super::App::new(cc))
        };

        // Case A: Exact R5 repro — preset_notice + %title% + unnamed_band
        {
            let mut h = build();
            queue_with_tags(&mut h, &["01.wav", "02.wav", "03.wav"]);
            enter_tag_adjust(&mut h);
            h.state_mut().view.preset_notice = Some(
                "変換プリセット「配布マスター」を適用しました。ルールと出力名の書式も適用しました。"
                    .to_owned(),
            );
            h.state_mut()
                .session
                .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
            h.run_steps(4);
            let warn = "出力ファイル名を作れない曲が 3 曲あります";
            check_sheet_visible(
                &h,
                &format!("{tag} A-preset+unnamed"),
                "01.wav",
                warn,
                &mut bad,
            );

            // At 720x560@150%, verify first row can be edited inline, scrolled to row 2,
            // notice can be dismissed, and template removal button is reachable.
            if (ppp - 1.5).abs() < 0.01 && bad.is_empty() {
                h.get_by_label("01.wav").click();
                h.run();
                press(&mut h, Key::ArrowRight);
                press(&mut h, Key::F2);
                h.get_by_label("01.wav のタイトルを編集")
                    .type_text("Opening");
                h.key_press(Key::Enter);
                h.run_steps(3);
                assert_eq!(convert_titles(&h), [Some("Opening".to_owned()), None, None]);
                let first_rect = h.get_by_label("01.wav").rect();
                wheel_down(&mut h, first_rect.center(), 120.0);
                h.run_steps(3);
                if h.query_by_label("02.wav").is_none() {
                    bad.push(format!(
                        "{tag} A-preset+unnamed: scrolling sheet did not reach 02.wav"
                    ));
                }
                h.get_by_label("プリセット通知を閉じる").click();
                h.run_steps(3);
                if h.state().view.preset_notice.is_some() {
                    bad.push(format!(
                        "{tag} A-preset+unnamed: preset notice close button failed"
                    ));
                }
                h.get_by_label("出力ファイル名の書式を外す").click();
                h.run_steps(3);
                if h.state().session.output_name_template().is_some() {
                    bad.push(format!(
                        "{tag} A-preset+unnamed: template remove button failed"
                    ));
                }
            }
        }

        // Case B: Worst-case all stacked — convert_notice + preset_notice + OGG notice +
        // 3 rules + %title% + folder_error + unnamed_band
        {
            let mut h = build();
            queue_with_tags(&mut h, &["01.wav", "02.wav"]);
            enter_tag_adjust(&mut h);
            h.state_mut().settings.formats = crate::session::FormatSet::only(OutputFormatKind::Ogg);
            h.state_mut().settings.metadata_options.ogg_metadata_mode = OggMetadataMode::None;
            h.state_mut().view.convert_notice =
                Some(ConvertNotice::warning("実行中はファイルを追加できません"));
            h.state_mut().view.preset_notice = Some(
                "変換プリセット「配布マスター」を適用しました。ルールと出力名の書式も適用しました。"
                    .to_owned(),
            );
            h.state_mut().view.open_folder_error = Some(long_path.clone());
            for rule in [TagAction::SyncWavTags, TagAction::StripC2pa] {
                h.state_mut().session.apply(Command::AddRule(rule));
            }
            h.state_mut()
                .session
                .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
            h.run_steps(4);
            let warn = "出力ファイル名を作れない曲が 2 曲あります";
            check_sheet_visible(
                &h,
                &format!("{tag} B-all-stacked"),
                "01.wav",
                warn,
                &mut bad,
            );
        }

        // Case C: Adjacent Tag Edit — 2 notices + filter bar open at 720x560 @ 150%/130%/115%
        {
            let mut h = build();
            switch_to_metadata(&mut h);
            let snaps = vec![
                make_snapshot(
                    "01.wav",
                    crate::metadata::AudioFormat::Wav,
                    Some("A"),
                    None,
                    None,
                ),
                make_snapshot(
                    "02.mp3",
                    crate::metadata::AudioFormat::Mp3,
                    Some("B"),
                    None,
                    None,
                ),
            ];
            seed_metadata_tracks(&mut h, snaps);
            h.state_mut().metadata.last_error = Some(long_path.clone());
            h.state_mut().metadata.issues.push(InputIssue {
                name: "locked.wav".to_owned(),
                error: failure("locked", false),
            });
            h.state_mut().view.table.filter_open = true;
            h.run_steps(4);
            let bar_top_lbl = "変更を確認して上書き保存 (Ctrl+S)";
            check_sheet_visible(
                &h,
                &format!("{tag} C-tag-2notices+filter"),
                "01.wav",
                bar_top_lbl,
                &mut bad,
            );
        }
    }

    assert!(
        bad.is_empty(),
        "R5: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Collects every painted text shape `(full_text, painted_rect, elided)` whose rendered
/// bounds lie inside the exposed sheet region (`x <= exposed_right + 0.5`, above `bar_top`)
/// and within its own clip rect, proving the user can actually see it beside an opaque
/// foreground drawer (not merely read an obscured node from AccessKit).
fn painted_texts_in_exposed_region(
    h: &App<'_>,
    exposed_right: f32,
    bar_top: f32,
) -> Vec<(String, egui::Rect, bool)> {
    fn walk(
        shape: &egui::Shape,
        clip: egui::Rect,
        out: &mut Vec<(String, egui::Rect, egui::Rect, bool)>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, clip, out);
                }
            }
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
                clip,
                text.galley.elided,
            )),
            _ => {}
        }
    }
    let screen = h.ctx.content_rect();
    let exposed_box = egui::Rect::from_min_max(
        egui::pos2(screen.left() - 0.5, screen.top() - 0.5),
        egui::pos2(exposed_right + 0.5, bar_top + 0.5),
    );
    let mut found = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, clipped.clip_rect, &mut found);
    }
    found
        .into_iter()
        .filter_map(|(text, rect, clip, elided)| {
            let shown = clip.intersect(screen);
            let visible = rect.intersect(shown);
            (visible.is_positive()
                && rect.left() >= exposed_box.left()
                && rect.right() <= exposed_box.right()
                && visible.top() >= exposed_box.top()
                && visible.bottom() <= exposed_box.bottom())
            .then_some((text, rect, elided))
        })
        .collect()
}

/// Adjacent defect (narrow tool overlay): at 720x560 @ 150%, opening a tool puts an opaque
/// drawer over the right part of the sheet (x >= 160). Any previewed column whose cell runs
/// under that drawer (Title, Artist, FileName/OutputName) and any skip reason must be painted
/// in the exposed left region with uncut 3-column headings, C8 separation, and full-value
/// tooltips, without duplicating already-exposed columns (#) or breaking wide-mode tables.
#[test]
fn narrow_tool_preview_renders_hidden_columns_and_reasons_in_exposed_area() {
    use super::tools::ToolKind;

    let mut bad = Vec::new();
    let build_narrow = || {
        Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc))
    };
    let overlay_left = |h: &App<'_>, id_name: &str| -> f32 {
        open_layers(h)
            .into_iter()
            .find(|(layer, _)| layer.id == egui::Id::unique(id_name))
            .map(|(_, rect)| rect.left())
            .unwrap_or_else(|| panic!("expected narrow overlay {id_name}"))
    };

    // 1. Convert single-format (WAV), 720x560@150%, TextList changing Title (exposed x < 160,
    //    while the Title column starts around x = 192 under the opaque drawer).
    {
        let mut h = build_narrow();
        queue_with_tags(
            &mut h,
            &["01.wav", "02.wav", "03.wav", "04.wav", "05.wav", "06.wav"],
        );
        enter_tag_adjust(&mut h);
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::TextList);
            tools.textlist_text = "Dawn\nDusk\nNoon\nEcho\nHaze\nGlow".to_owned();
        }
        h.run_steps(4);
        let left = overlay_left(&h, "convert-narrow-inspector-overlay");
        let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        let exposed = painted_texts_in_exposed_region(&h, left, bar_top);
        let find_exposed = |needle: &str| -> Option<(egui::Rect, bool)> {
            exposed
                .iter()
                .find(|(t, _, _)| t == needle)
                .map(|(_, r, elided)| (*r, *elided))
        };
        let item_hdr = find_exposed("項目");
        let before_hdr = find_exposed("変更前");
        let after_hdr = find_exposed("変更後");
        let title_lbl = find_exposed("タイトル");
        let dawn = find_exposed("Dawn");
        for (name, found) in [
            ("項目", item_hdr),
            ("変更前", before_hdr),
            ("変更後", after_hdr),
        ] {
            match found {
                Some((_, false)) => {}
                Some((r, true)) => bad.push(format!(
                    "Convert TextList 720x560@1.5x: heading {name:?} elided at {r:?}"
                )),
                None => bad.push(format!(
                    "Convert TextList 720x560@1.5x (overlay_left={left:.1}): missing exposed heading {name:?}"
                )),
            }
        }
        if title_lbl.is_none() || dawn.is_none() {
            bad.push(format!(
                "Convert TextList 720x560@1.5x (overlay_left={left:.1}): missing exposed preview texts (タイトル={title_lbl:?}, Dawn={dawn:?})"
            ));
        } else if let (Some((lbl, _)), Some((val, _))) = (title_lbl, dawn) {
            // C8: field label and proposed value sit on the same row in separate columns.
            if (lbl.center().y - val.center().y).abs() > 3.0 || lbl.right() > val.left() {
                bad.push(format!(
                    "Convert TextList C8 separation broken: タイトル={lbl:?}, Dawn={val:?}"
                ));
            }
        }
        collect_cut_text(&h, "Convert TextList 720x560@1.5x", &mut bad);
        collect_horizontal_text_overflow(&h, "Convert TextList 720x560@1.5x", &mut bad);

        // Derive the exposed row-body viewport from the painted "#" header and bar_top,
        // then wheel down to verify later candidate ("Glow") is reachable and wheel back up.
        let header_bottom = find_exposed("#")
            .map(|(r, _)| r.bottom())
            .expect("painted # column header left of drawer");
        assert!(
            header_bottom + 20.0 < bar_top,
            "Convert exposed row viewport too short: header_bottom={header_bottom:.1}, bar_top={bar_top:.1}"
        );
        let scroll_pt = egui::pos2(left * 0.5, (header_bottom + bar_top) * 0.5);
        wheel_down(&mut h, scroll_pt, 900.0);
        h.run_steps(4);
        let exposed_bottom = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_bottom
            .iter()
            .any(|(t, r, _)| t == "Glow" && r.bottom() <= bar_top + 0.5)
        {
            bad.push(format!(
                "Convert TextList 720x560@1.5x: scrolling exposed sheet did not reveal candidate \"Glow\" (left<{left:.1})"
            ));
        }

        // Long proposed title truncates inside exposed region and exposes full value via tooltip.
        wheel_down(&mut h, scroll_pt, -900.0);
        h.run_steps(4);
        let exposed_top = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_top.iter().any(|(t, _, _)| t == "Dawn") {
            bad.push(format!(
                "Convert TextList 720x560@1.5x: wheeling back up did not return to \"Dawn\" (left<{left:.1})"
            ));
        }
        h.state_mut().view.convert_tools.textlist_text =
            "VeryLongProposedTrackTitleForTooltipCheck2026".to_owned();
        h.run_steps(4);
        collect_cut_text(&h, "Convert TextList long value 720x560@1.5x", &mut bad);
        let val_rect = h
            .query_all_by_label("VeryLongProposedTrackTitleForTooltipCheck2026")
            .find(|n| {
                let r = n.rect();
                r.right() <= left + 0.5 && r.top() >= 0.0 && r.bottom() <= bar_top
            })
            .map(|n| n.rect());
        if let Some(val_rect) = val_rect {
            h.hover_at(val_rect.center());
            h.run_steps(6);
            let has_tip = open_layers(&h)
                .iter()
                .any(|(layer, _)| layer.order == egui::Order::Tooltip);
            if !has_tip {
                bad.push(
                    "Convert TextList long value: hovering truncated exposed preview showed no tooltip"
                        .to_owned(),
                );
            }
            h.event(egui::Event::PointerGone);
            h.run_steps(2);
        } else {
            bad.push(
                "Convert TextList long value: no exposed preview node found left of drawer"
                    .to_owned(),
            );
        }

        // Fully exposed column (# at x=44..80 < 160) must NOT duplicate under the row.
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::AutoNumber);
            tools.autonum_start = "5".to_owned();
            tools.autonum_set_total = false;
        }
        h.run_steps(4);
        if shows(&h, "ほかの項目（未適用）") || shows(&h, "プレビュー（未適用）")
        {
            bad.push(
                "Convert AutoNumber 720x560@1.5x: visible # column duplicated below row".to_owned(),
            );
        }
    }

    // 2. Convert 720x560@150%: TagToFilename with existing %artist% template & FLAC
    //    (must show output candidate without mislabeling source filename readme.wav as 変更前),
    //    plus FilenameToTag skip reason wrapping inside exposed strip.
    {
        let mut h = build_narrow();
        h.state_mut().settings.formats =
            crate::session::FormatSet::only(crate::pipeline::OutputFormatKind::Flac);
        queue_with_tags(&mut h, &["readme.wav"]);
        enter_tag_adjust(&mut h);
        let id = h.state().session.track_ids()[0];
        let snap = make_snapshot(
            "readme.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Opening"),
            Some("Nayu"),
            None,
        );
        h.state_mut()
            .session
            .apply(WorkerEvent::MetadataRead(vec![(id, Ok(Box::new(snap)))]));
        h.state_mut()
            .session
            .apply(Command::SetOutputNameTemplate(Some("%artist%".to_owned())));
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::TagToFilename);
            tools.tag2fn_pattern = "%title%".to_owned();
        }
        h.run_steps(4);
        let left = overlay_left(&h, "convert-narrow-inspector-overlay");
        let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        // With the existing %artist% rule chip shown above the sheet, wheel down inside the
        // exposed row body if needed so the row's output-name preview is scrolled fully in view.
        let initial_exposed = painted_texts_in_exposed_region(&h, left, bar_top);
        if let Some((_, hdr, _)) = initial_exposed.iter().find(|(t, _, _)| t == "#") {
            let scroll_pt = egui::pos2(left * 0.5, (hdr.bottom() + bar_top) * 0.5);
            wheel_down(&mut h, scroll_pt, 120.0);
            h.run_steps(4);
        }
        let exposed = painted_texts_in_exposed_region(&h, left, bar_top);
        let has_candidate_lbl = exposed
            .iter()
            .any(|(t, _, elided)| t == "出力名の候補" && !elided);
        let has_proposed = exposed
            .iter()
            .any(|(t, r, _)| t == "Opening.nomayeah.flac" && r.right() <= left + 0.5);
        let has_wrong_before_hdr = exposed.iter().any(|(t, _, _)| t == "変更前");
        let has_source_as_before = exposed
            .iter()
            .any(|(t, _, _)| t == "readme.wav" || t.starts_with("readme."));
        if !has_candidate_lbl || !has_proposed {
            bad.push(format!(
                "Convert TagToFilename 720x560@1.5x: hidden output candidate not painted in exposed area (出力名の候補={has_candidate_lbl}, Opening.nomayeah.flac={has_proposed})"
            ));
        }
        if has_wrong_before_hdr || has_source_as_before {
            bad.push(format!(
                "Convert TagToFilename 720x560@1.5x: source filename mislabeled as 変更前 in exposed area (変更前={has_wrong_before_hdr}, readme={has_source_as_before})"
            ));
        }
        collect_cut_text(&h, "Convert TagToFilename 720x560@1.5x", &mut bad);
        collect_horizontal_text_overflow(&h, "Convert TagToFilename 720x560@1.5x", &mut bad);

        // Long output candidate truncates inside exposed strip and opens full-text tooltip.
        h.state_mut().view.convert_tools.tag2fn_pattern =
            "VeryLongProposedOutputCandidatePrefix_%title%_2026".to_owned();
        h.run_steps(4);
        collect_cut_text(&h, "Convert TagToFilename long 720x560@1.5x", &mut bad);
        let long_out = "VeryLongProposedOutputCandidatePrefix_Opening_2026.nomayeah.flac";
        let long_rect = h
            .query_all_by_label(long_out)
            .find(|n| {
                let r = n.rect();
                r.right() <= left + 0.5 && r.top() >= 0.0 && r.bottom() <= bar_top
            })
            .map(|n| n.rect());
        if let Some(long_rect) = long_rect {
            h.hover_at(long_rect.center());
            h.run_steps(6);
            let has_tip = open_layers(&h)
                .iter()
                .any(|(layer, _)| layer.order == egui::Order::Tooltip);
            if !has_tip {
                bad.push(
                    "Convert TagToFilename long value: hovering truncated candidate showed no tooltip"
                        .to_owned(),
                );
            }
            h.event(egui::Event::PointerGone);
            h.run_steps(2);
        } else {
            bad.push(
                "Convert TagToFilename long value: no exposed candidate node found left of drawer"
                    .to_owned(),
            );
        }

        // Skip reason under narrow tool drawer must wrap completely inside x < overlay_left.
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::FilenameToTag);
            tools.fn2tag_pattern = "%track% - %title%".to_owned();
        }
        h.run_steps(4);
        let exposed_reason = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_reason
            .iter()
            .any(|(t, _, _)| t == "ファイル名が書式に合いません")
        {
            bad.push(format!(
                "Convert FilenameToTag 720x560@1.5x: skip reason not painted inside exposed x<{left:.1}"
            ));
        }
        let reason = h
            .query_all_by_label("ファイル名が書式に合いません")
            .find(|n| n.rect().top() > 150.0)
            .map(|n| n.rect());
        match reason {
            Some(r) if r.right() <= left + 0.5 => {}
            other => bad.push(format!(
                "Convert FilenameToTag 720x560@1.5x: skip reason {other:?} runs under drawer at x={left:.1}"
            )),
        }
    }

    // 3a. Tag Edit 720x560@150%: TextList (hidden Title across all 6 tracks + wheel reachability).
    {
        let mut h = build_narrow();
        switch_to_metadata(&mut h);
        let snaps: Vec<_> = (1..=6)
            .map(|i| {
                make_snapshot(
                    &format!("0{i}_track.wav"),
                    crate::metadata::AudioFormat::Wav,
                    Some(&format!("Old{i}")),
                    Some("Nayu"),
                    None,
                )
            })
            .collect();
        seed_metadata_tracks(&mut h, snaps);
        // `seed_metadata_tracks` selects the first track; clear selection so TextList targets all 6.
        h.state_mut().metadata.selection.clear();
        {
            let tools = &mut h.state_mut().view.tools;
            tools.active_tool = Some(ToolKind::TextList);
            tools.textlist_text = "Dawn\nDusk\nNoon\nEcho\nHaze\nGlow".to_owned();
        }
        h.run_steps(4);
        let left = overlay_left(&h, "metadata-narrow-inspector-overlay");
        let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        let exposed = painted_texts_in_exposed_region(&h, left, bar_top);
        for name in ["項目", "変更前", "変更後"] {
            if !exposed.iter().any(|(t, _, elided)| t == name && !elided) {
                bad.push(format!(
                    "TagEdit TextList 720x560@1.5x (overlay_left={left:.1}): heading {name:?} missing or elided"
                ));
            }
        }
        let has_title = exposed.iter().any(|(t, _, _)| t == "タイトル");
        let has_dawn = exposed.iter().any(|(t, _, _)| t == "Dawn");
        if !has_title || !has_dawn {
            bad.push(format!(
                "TagEdit TextList 720x560@1.5x (overlay_left={left:.1}): missing exposed preview (タイトル={has_title}, Dawn={has_dawn})"
            ));
        }
        collect_cut_text(&h, "TagEdit TextList 720x560@1.5x", &mut bad);
        collect_horizontal_text_overflow(&h, "TagEdit TextList 720x560@1.5x", &mut bad);

        // Derive the exposed row-body viewport from the painted "#" header and bar_top,
        // then wheel down to reach candidate #6 ("Glow") and wheel back up to "Dawn".
        let header_bottom = exposed
            .iter()
            .find(|(t, _, _)| t == "#")
            .map(|(_, r, _)| r.bottom())
            .expect("painted # column header left of Tag Edit drawer");
        assert!(
            header_bottom + 20.0 < bar_top,
            "TagEdit exposed row viewport too short: header_bottom={header_bottom:.1}, bar_top={bar_top:.1}"
        );
        let scroll_pt = egui::pos2(left * 0.5, (header_bottom + bar_top) * 0.5);
        wheel_down(&mut h, scroll_pt, 900.0);
        h.run_steps(4);
        let exposed_bottom = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_bottom
            .iter()
            .any(|(t, r, _)| t == "Glow" && r.bottom() <= bar_top + 0.5)
        {
            bad.push(format!(
                "TagEdit TextList 720x560@1.5x: scrolling exposed sheet did not reveal \"Glow\" (left<{left:.1})"
            ));
        }
        wheel_down(&mut h, scroll_pt, -900.0);
        h.run_steps(4);
        let exposed_top = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_top.iter().any(|(t, _, _)| t == "Dawn") {
            bad.push(format!(
                "TagEdit TextList 720x560@1.5x: wheeling back up did not return to \"Dawn\" (left<{left:.1})"
            ));
        }
    }

    // 3b. Tag Edit 720x560@150% (fresh tempdir fixture): TagToFilename (obscured filename column)
    //     and FilenameToTag (skip reason wrapping inside exposed strip).
    {
        let dir = tempfile::tempdir().expect("tempdir for Tag Edit rename preview");
        let mut h = build_narrow();
        switch_to_metadata(&mut h);
        let snaps: Vec<_> = (1..=6)
            .map(|i| {
                let mut snap = make_snapshot(
                    &format!("0{i}_track.wav"),
                    crate::metadata::AudioFormat::Wav,
                    Some(&format!("Old{i}")),
                    Some("Nayu"),
                    None,
                );
                snap.path = dir.path().join(format!("0{i}_track.wav"));
                snap
            })
            .collect();
        seed_metadata_tracks(&mut h, snaps);
        h.state_mut().metadata.selection.clear();
        {
            let tools = &mut h.state_mut().view.tools;
            tools.active_tool = Some(ToolKind::TagToFilename);
            tools.tag2fn_pattern = "%title%".to_owned();
        }
        h.run_steps(4);
        let left = overlay_left(&h, "metadata-narrow-inspector-overlay");
        let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        let exposed_fn = painted_texts_in_exposed_region(&h, left, bar_top);
        let has_fn_lbl = exposed_fn.iter().any(|(t, _, _)| t == "ファイル名");
        let has_new_fn = exposed_fn
            .iter()
            .any(|(t, r, _)| t == "Old1.wav" && r.right() <= left + 0.5);
        if !has_fn_lbl || !has_new_fn {
            bad.push(format!(
                "TagEdit TagToFilename 720x560@1.5x: hidden rename preview not painted in exposed area (lbl={has_fn_lbl}, new={has_new_fn})"
            ));
        }

        let header_bottom = exposed_fn
            .iter()
            .find(|(t, _, _)| t == "#")
            .map(|(_, r, _)| r.bottom())
            .expect("painted # column header left of Tag Edit rename drawer");
        let scroll_pt = egui::pos2(left * 0.5, (header_bottom + bar_top) * 0.5);
        wheel_down(&mut h, scroll_pt, 900.0);
        h.run_steps(4);
        let exposed_fn_bottom = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_fn_bottom
            .iter()
            .any(|(t, r, _)| t == "Old6.wav" && r.bottom() <= bar_top + 0.5)
        {
            bad.push(format!(
                "TagEdit TagToFilename 720x560@1.5x: scrolling exposed sheet did not reveal \"Old6.wav\" (left<{left:.1})"
            ));
        }

        // FilenameToTag skip reason must wrap inside exposed left area
        wheel_down(&mut h, scroll_pt, -900.0);
        {
            let tools = &mut h.state_mut().view.tools;
            tools.active_tool = Some(ToolKind::FilenameToTag);
            tools.fn2tag_pattern = "%track% - %title%".to_owned();
        }
        h.run_steps(4);
        let exposed_reason = painted_texts_in_exposed_region(&h, left, bar_top);
        if !exposed_reason
            .iter()
            .any(|(t, _, _)| t == "ファイル名が書式に合いません")
        {
            bad.push(format!(
                "TagEdit FilenameToTag 720x560@1.5x: skip reason not painted inside exposed x<{left:.1}"
            ));
        }
        let reason = h
            .query_all_by_label("ファイル名が書式に合いません")
            .next()
            .map(|n| n.rect());
        match reason {
            Some(r) if r.right() <= left + 0.5 => {}
            other => bad.push(format!(
                "TagEdit FilenameToTag 720x560@1.5x: skip reason {other:?} runs under drawer at x={left:.1}"
            )),
        }
    }

    // 4. Wide mode (1120x760 @ 100%): visible Title column shows proposal directly and must
    //    NOT duplicate an under-row preview.
    {
        let mut h = sized(1120.0, 760.0);
        queue_with_tags(&mut h, &["01.wav"]);
        enter_tag_adjust(&mut h);
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::TextList);
            tools.textlist_text = "Dawn".to_owned();
        }
        h.run_steps(4);
        if !shows(&h, "Dawn") {
            bad.push("Wide Convert TextList did not show proposed title in table".to_owned());
        }
        if shows(&h, "ほかの項目（未適用）") || shows(&h, "プレビュー（未適用）")
        {
            bad.push(
                "Wide Convert TextList unexpectedly rendered hidden-changes sub-row".to_owned(),
            );
        }
        collect_cut_text(&h, "Wide Convert TextList", &mut bad);
        collect_horizontal_text_overflow(&h, "Wide Convert TextList", &mut bad);
    }

    assert!(
        bad.is_empty(),
        "narrow tool preview: {} issues found:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

fn click_rect_real_pointer(h: &mut App<'_>, rect: egui::Rect) {
    let center = rect.center();
    h.hover_at(center);
    h.event(egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    h.event(egui::Event::PointerButton {
        pos: center,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_ok();
    h.run_ok();
}

fn drop_real_file(h: &mut App<'_>, path: &std::path::Path) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("path drop".to_owned())
        }
    }
    h.input_mut()
        .dropped_files
        .push(std::sync::Arc::new(Dropped(path.to_path_buf())));
    h.run_ok();
}

#[test]
fn repro_issue1_detail_settings_button_on_confirm_screen_opens_readonly_panel() {
    // Must-fix 1: verify via REAL UI flow (drop real WAV -> click 「出力内容を確認…」 ->
    // real worker planning -> click 「詳細設定…」 on SC-11) on both wide (1120×760) and
    // narrow (720×560@100% and 720×560@150%) without injecting Phase::Ready directly.
    for (label, w, hgt, ppp) in [
        ("V6-1120x760", 1120.0_f32, 760.0_f32, 1.0_f32),
        ("V1-720x560", 720.0_f32, 560.0_f32, 1.0_f32),
        ("V4-720x560@150", 720.0_f32 / 1.5, 560.0_f32 / 1.5, 1.5_f32),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("01_demo.wav");
        write_test_pcm_wav(&wav, 16_000, 500, 1_000, 1_000);

        let mut h = Harness::builder()
            .with_size(vec2(w, hgt))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| {
                let mut app = super::App::new(cc);
                app.view.prefs.theme = super::theme::ThemeMode::Ink;
                app.view.prefs.zoom_factor = 1.0;
                super::theme::apply_preferences(&cc.egui_ctx, &app.view.prefs);
                app
            });
        h.run_ok();
        drop_real_file(&mut h, &wav);
        wait_for(&mut h, "01_demo.wav");

        // Enter optional confirmation via the real 「出力内容を確認…」 button (goes through App::handle + Worker).
        let confirm_rect = h
            .get_by_role_and_label(Role::Button, "出力内容を確認…")
            .rect();
        click_rect_real_pointer(&mut h, confirm_rect);
        wait_for(&mut h, "変換内容の確認");
        assert!(
            matches!(h.state().session.phase, Phase::Ready(_)),
            "{label}: clicking 出力内容を確認… must reach Phase::Ready"
        );
        assert!(
            h.query_by_role_and_label(Role::Dialog, "詳細設定")
                .is_none(),
            "{label}: detail settings starts closed on SC-11"
        );

        // Real pointer click on the 「詳細設定…」 toggle button right inside SC-11.
        let adv_btn = h.get_by_role_and_label(Role::Button, "詳細設定…");
        assert!(
            !is_disabled(&h, "詳細設定…"),
            "{label}: 詳細設定… must be enabled"
        );
        let adv_rect = adv_btn.rect();
        click_rect_real_pointer(&mut h, adv_rect);
        h.run_steps(4);

        assert!(
            h.state().view.advanced_open,
            "{label}: clicking 詳細設定… on SC-11 must set advanced_open"
        );
        assert!(
            h.query_by_role_and_label(Role::Dialog, "詳細設定")
                .is_some(),
            "{label}: clicking 詳細設定… on SC-11 must open read-only 詳細設定 dialog"
        );
        assert!(
            shows(
                &h,
                "確認画面では出力先フォルダーのみ「変更…」から変更できます。ほかの設定を変更するには「設定に戻る」を使ってください。"
            ),
            "{label}: read-only detail settings must show SC-11 guidance"
        );
        assert!(
            shows(&h, "ファイル名に「.nomayeah」を付ける"),
            "{label}: read-only detail settings must display active suffix policy"
        );
        assert_eq!(
            h.query_all_by_role(Role::CheckBox).count(),
            0,
            "{label}: read-only detail settings on SC-11 must not render gray disabled checkboxes (AC9)"
        );

        // First Esc closes 詳細設定 while staying on SC-11.
        press(&mut h, Key::Escape);
        assert!(
            h.query_by_role_and_label(Role::Dialog, "詳細設定")
                .is_none(),
            "{label}: Esc must close 詳細設定"
        );
        assert!(
            matches!(h.state().session.phase, Phase::Ready(_)),
            "{label}: first Esc must stay on SC-11"
        );

        // Re-open via click and close via the drawer's 「詳細設定を閉じる」 button.
        let adv_rect2 = h.get_by_role_and_label(Role::Button, "詳細設定…").rect();
        click_rect_real_pointer(&mut h, adv_rect2);
        h.run_steps(4);
        assert!(h
            .query_by_role_and_label(Role::Dialog, "詳細設定")
            .is_some());
        let close_rect = h
            .get_by_role_and_label(Role::Button, "詳細設定を閉じる")
            .rect();
        click_rect_real_pointer(&mut h, close_rect);
        h.run_ok();
        assert!(h
            .query_by_role_and_label(Role::Dialog, "詳細設定")
            .is_none());
        assert!(matches!(h.state().session.phase, Phase::Ready(_)));

        // Second Esc cancels plan and returns to Idle.
        press(&mut h, Key::Escape);
        assert!(
            matches!(h.state().session.phase, Phase::Idle),
            "{label}: second Esc must cancel plan back to Idle"
        );
    }
}

#[test]
fn repro_issue2_output_folder_is_visible_and_changeable_in_convert_flow() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_demo.wav"]);

    assert!(
        shows(&h, "入力と同じフォルダー"),
        "settings panel must visibly display the current output destination"
    );
    assert!(
        h.query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
            .is_some(),
        "settings panel must provide an output folder picker button"
    );

    to_ready(&mut h);
    assert!(
        h.query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
            .is_some(),
        "confirmation screen (SC-11) must provide an output folder picker button"
    );
}

#[test]
fn issue1_detail_settings_on_confirm_screen_works_in_narrow_and_unlocks_on_back() {
    // Narrow 720x560 @ 100%: open settings drawer -> open 詳細設定… -> enter Ready -> read-only overlay.
    let mut h = sized(720.0, 560.0);
    queue(&mut h, &["01_demo.wav"]);
    h.get_by_label("無音・詳細を設定…").click();
    h.run();
    h.get_by_label("詳細設定…").scroll_to_me();
    h.run();
    h.get_by_label("詳細設定…").click();
    h.run();
    assert!(h
        .query_by_role_and_label(Role::Dialog, "詳細設定")
        .is_some());

    to_ready(&mut h);
    assert!(h
        .query_by_role_and_label(Role::Dialog, "詳細設定")
        .is_some());
    assert!(shows(&h, "ファイル名に「.nomayeah」を付ける"));
    assert_eq!(h.query_all_by_role(Role::CheckBox).count(), 0);
    // R7: output folder picker is consolidated into Left Panel / Narrow Bar, never duplicated in Detail Settings.
    assert!(h.query_by_label("フォルダーを選ぶ…").is_none());

    // Clicking 「設定に戻る」 returns to Track Sheet and unlocks 詳細設定 immediately.
    h.get_by_label("設定に戻る").click();
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Idle));
    assert!(h
        .query_by_role_and_label(Role::Dialog, "詳細設定")
        .is_some());
    assert!(!is_disabled(&h, "ファイル名に「.nomayeah」を付ける"));
}

#[test]
fn issue2_output_folder_updates_track_sheet_detail_settings_empty_state_and_confirm_live() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("custom_out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let missing_dir = dir.path().join("no_such_dir");

    let mut h = sized(1120.0, 760.0);
    // v2 §2.4 #2: Output folder picker is permanently visible in the Left Panel from the empty state.
    assert!(shows(&h, "入力と同じフォルダー"));
    assert!(h.query_by_label("出力先フォルダーを変更").is_some());

    queue(&mut h, &["01_demo.wav"]);
    assert!(shows(&h, "入力と同じフォルダー"));
    assert!(h.query_by_label("入力と同じに戻す").is_none());

    // Deliver folder selection via the exact Notice channel used by rfd::FileDialog.
    h.state()
        .view
        .notices
        .0
        .send(super::Notice::PickedOutputDir(Some(out_dir.clone())))
        .unwrap();
    h.run();
    assert_eq!(h.state().settings.output_dir.as_ref(), Some(&out_dir));
    assert!(shows(&h, "custom_out"));
    assert!(h.query_by_label("入力と同じに戻す").is_some());

    // R7: Detail Settings no longer duplicates the output folder picker.
    open_advanced(&mut h);
    assert!(h.query_by_label("フォルダーを選ぶ…").is_none());
    assert!(h.query_by_label("出力先を既定に戻す").is_none());
    open_advanced(&mut h);

    // Invalid picked folder surfaces a Japanese notice without mutating settings.
    h.state()
        .view
        .notices
        .0
        .send(super::Notice::PickedOutputDir(Some(missing_dir)))
        .unwrap();
    h.run();
    assert_eq!(h.state().settings.output_dir.as_ref(), Some(&out_dir));
    assert!(shows(&h, "出力先フォルダーを設定できませんでした。"));

    // Confirm screen displays custom destination note and allows resetting live.
    to_ready(&mut h);
    assert!(shows(&h, "custom_out"));
    assert!(shows(
        &h,
        "指定したフォルダー。既存のファイルは上書きしません"
    ));
    assert!(h.query_by_label("出力先フォルダーを変更").is_some());
    assert!(h.query_by_label("入力と同じに戻す").is_some());

    // Clearing the queue keeps the active custom folder visible on the empty state.
    h.get_by_label("設定に戻る").click();
    h.run();
    h.get_by_label("クリア").click();
    h.run();
    assert!(h.state().session.files.is_empty());
    assert_eq!(h.state().settings.output_dir.as_ref(), Some(&out_dir));
    assert!(shows(&h, "custom_out"));
    assert!(h.query_by_label("出力先フォルダーを変更").is_some());

    // Fresh app launch resets output_dir back to default (None).
    let fresh = sized(1120.0, 760.0);
    assert_eq!(fresh.state().settings.output_dir, None);
}

#[test]
fn repro_must_fix_3_v4_track_sheet_keeps_destination_and_change_button_visible() {
    use crate::pipeline::OutputFormatKind;
    use crate::session::FormatSet;
    use crate::ui::tools::ToolKind;

    let build_v4 = || {
        Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc))
    };

    // State 1: 720x560 @ 150%, default output folder (`None`) with tracks added.
    {
        let mut h = build_v4();
        queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
        h.run_steps(3);
        let screen = h.ctx.content_rect();
        assert!(
            shows(&h, "入力と同じフォルダー"),
            "V4 default track sheet must visibly display 「入力と同じフォルダー」"
        );
        let change_btn = h
            .query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
            .expect("V4 default track sheet must render the 「出力先フォルダーを変更」 button");
        assert!(
            screen.expand(0.5).contains_rect(change_btn.rect()),
            "V4 default track sheet change button {:?} must lie inside viewport {screen:?}",
            change_btn.rect()
        );
        let first_row = h.get_by_label("01_opening.wav").rect();
        let bar_top = screen.bottom() - super::theme::EXEC_BAR_HEIGHT;
        assert!(
            first_row.bottom() <= bar_top + 0.5,
            "V4 default track sheet must still keep row 1 ({first_row:?}) visible above bar {bar_top:.1}"
        );
    }

    // State 2: 720x560 @ 150%, custom output folder `D:\Exports\WinterEP` with TagToFilename
    // output-candidate preview open in TagAdjust.
    {
        let mut h = build_v4();
        h.state_mut().settings.output_dir = Some(PathBuf::from(r"D:\Exports\WinterEP"));
        h.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Flac);
        queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
        enter_tag_adjust(&mut h);
        let id = h.state().session.track_ids()[0];
        let snap = make_snapshot(
            "01_opening.wav",
            crate::metadata::AudioFormat::Wav,
            Some("Opening"),
            Some("Nayu"),
            None,
        );
        h.state_mut()
            .session
            .apply(WorkerEvent::MetadataRead(vec![(id, Ok(Box::new(snap)))]));
        {
            let tools = &mut h.state_mut().view.convert_tools;
            tools.active_tool = Some(ToolKind::TagToFilename);
            tools.tag2fn_pattern = "%title%".to_owned();
        }
        h.run_steps(4);

        let screen = h.ctx.content_rect();
        let bar_top = screen.bottom() - super::theme::EXEC_BAR_HEIGHT;
        let left = open_layers(&h)
            .into_iter()
            .find(|(layer, _)| layer.id == egui::Id::unique("convert-narrow-inspector-overlay"))
            .map(|(_, rect)| rect.left())
            .expect("expected narrow overlay convert-narrow-inspector-overlay");

        // Left exposed strip must keep 「出力名の候補」 and the proposed filename visible.
        let exposed = painted_texts_in_exposed_region(&h, left, bar_top);
        assert!(
            exposed
                .iter()
                .any(|(t, _, elided)| t == "出力名の候補" && !elided),
            "V4 output candidate preview must remain visible left of drawer"
        );
        assert!(
            exposed
                .iter()
                .any(|(t, r, _)| t == "Opening.nomayeah.flac" && r.right() <= left + 0.5),
            "V4 proposed filename must remain visible left of drawer"
        );

        // Current output folder and its change button must also be visibly shown & unobstructed.
        assert!(
            shows(&h, r"D:\Exports\WinterEP"),
            "V4 output candidate preview must still display the current output folder"
        );
        let change_btn = h
            .query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
            .expect("V4 output candidate preview must keep 「出力先フォルダーを変更」 visible");
        assert!(
            screen.expand(0.5).contains_rect(change_btn.rect()),
            "change button {:?} must lie inside viewport {screen:?}",
            change_btn.rect()
        );
        // Must NOT be hidden underneath the foreground tool overlay.
        assert!(
            change_btn.rect().left() >= left - 0.5 || change_btn.rect().right() <= left + 0.5,
            "change button {:?} must not straddle or sit behind the drawer edge {left:.1}",
            change_btn.rect()
        );
    }
}

#[test]
fn repro_should_fix_2_v4_confirm_screen_shows_first_output_filename_without_scrolling() {
    use crate::metadata::{FieldPatch, TagPatch};

    let build_v4 = || {
        Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc))
    };

    for custom in [None, Some(PathBuf::from(r"D:\Exports\WinterEP"))] {
        let mut h = build_v4();
        h.state_mut().settings.output_dir = custom.clone();
        queue_with_tags(&mut h, &["01_opening.wav", "02_night_drive.wav"]);
        h.state_mut()
            .session
            .apply(Command::SetBatchMetadataPatch(Box::new(TagPatch {
                album: FieldPatch::Set("Winter EP".to_owned()),
                ..TagPatch::default()
            })));
        to_ready(&mut h);
        h.run_steps(4);

        let screen = h.ctx.content_rect();
        let bar_top = screen.bottom() - super::theme::EXEC_BAR_HEIGHT;
        let has_first_output = h.output().shapes.iter().any(|clipped| {
            let vis = clipped.clip_rect.intersect(screen);
            if vis.height() <= 0.0 {
                return false;
            }
            let mut stack = vec![&clipped.shape];
            while let Some(shape) = stack.pop() {
                match shape {
                    egui::epaint::Shape::Vec(v) => stack.extend(v.iter()),
                    egui::epaint::Shape::Text(ts) => {
                        let rect = ts.galley.rect.translate(ts.pos.to_vec2());
                        let t = ts.galley.text();
                        if t.contains("nomayeah.wav")
                            && rect.top() >= vis.top() - 0.5
                            && rect.bottom() <= vis.bottom().min(bar_top) + 0.5
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            false
        });
        assert!(
            has_first_output,
            "V4 SC-11 (custom={custom:?}) must visibly show the first output filename above the execution bar (y <= {bar_top:.1}) without scrolling"
        );
    }
}

#[test]
fn output_folder_buttons_emit_pick_output_dir_across_all_entry_points() {
    use super::tools::{
        DestinationContext, PanelContext, ToolKind, ToolPreview, ToolsState, Workspace,
    };
    use crate::session::Session;

    // 1. Left Convert Settings panel 「変更…」 -> Action::PickOutputDir
    {
        let mut actions = Vec::new();
        let session = Session::default();
        let mut settings = Settings::default();
        let mut adv_open = false;
        let mut format_guard_hint = false;
        let mut installed = false;
        let mut h = Harness::builder()
            .with_size(vec2(344.0, 680.0))
            .build_ui(|ui| {
                if !installed {
                    super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                    installed = true;
                }
                super::settings::show_convert_settings_panel(
                    ui,
                    &session,
                    &mut settings,
                    super::Run::Idle,
                    &mut adv_open,
                    None,
                    &mut format_guard_hint,
                    &mut actions,
                );
            });
        h.get_by_label("出力先フォルダーを変更").click();
        h.run();
        drop(h);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, super::Action::PickOutputDir)),
            "Convert settings panel output folder button must emit Action::PickOutputDir"
        );
    }

    // 2. Detail Settings must NOT duplicate the output folder picker (v2 §2.4 #2, R7)
    {
        let mut settings = Settings::default();
        let mut open = true;
        let mut installed = false;
        let h = Harness::builder()
            .with_size(vec2(320.0, 480.0))
            .build_ui(|ui| {
                if !installed {
                    super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                    installed = true;
                }
                super::settings::show_advanced_panel(
                    ui,
                    &mut settings,
                    super::Run::Idle,
                    &mut open,
                );
            });
        assert!(
            h.query_by_label("フォルダーを選ぶ…").is_none(),
            "Detail Settings must not duplicate output folder picker (consolidated in left panel)"
        );
    }

    // 3. Narrow Convert tool drawer 「変更…」 -> PanelOutcome::pick_output_dir == true
    {
        let mut tools_state = ToolsState::default();
        let preview: ToolPreview<crate::session::EntryId> = ToolPreview::default();
        let custom_dir = PathBuf::from(r"D:\Exports\WinterEP");
        let mut picked = false;
        let mut installed = false;
        let mut h = Harness::builder()
            .with_size(vec2(320.0, 320.0))
            .build_ui(|ui| {
                if !installed {
                    super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                    installed = true;
                }
                let ctx = PanelContext {
                    workspace: Workspace::Convert,
                    scope_label: "すべての曲（あとから追加した曲にも）".to_owned(),
                    paths: Vec::new(),
                    enabled: true,
                    destination: Some(DestinationContext {
                        output_dir: Some(custom_dir.as_path()),
                        default_tooltip: "入力ファイルと同じフォルダーに出力します".to_owned(),
                    }),
                };
                let outcome = super::tools::show_tool_panel(
                    ui,
                    ToolKind::TagToFilename,
                    &mut tools_state,
                    &preview,
                    &ctx,
                );
                if outcome.pick_output_dir {
                    picked = true;
                }
            });
        h.get_by_label("出力先フォルダーを変更").click();
        h.run();
        drop(h);
        assert!(
            picked,
            "narrow Convert tool drawer destination button must set PanelOutcome::pick_output_dir"
        );
    }

    // 4. Confirmation screen (SC-11) 「変更…」 -> Action::PickOutputDir (both wide & V4 compact)
    for (w, hgt, ppp) in [(1120.0, 760.0, 1.0), (720.0 / 1.5, 560.0 / 1.5, 1.5)] {
        let mut session = Session::default();
        session.apply(Command::Add(vec![item("01_opening.wav")], Vec::new()));
        let req = session
            .apply(Command::ProcessAll(Settings::default()))
            .into_iter()
            .find_map(|e| match e {
                crate::session::Effect::Plan(req) => Some(req),
                _ => None,
            })
            .expect("plan request");
        session.apply(WorkerEvent::Planned(Ok(vec![
            crate::session::PlannedBatch {
                format: req.batches[0].format,
                outputs: vec![crate::pipeline::PlannedOutput {
                    input: req.batches[0].inputs[0].clone(),
                    output: PathBuf::from(r"C:\Music\WinterEP\01_opening.nomayeah.wav"),
                }],
                metadata: Vec::new(),
            },
        ])));
        let plan = match &session.phase {
            Phase::Ready(plan) => plan.clone(),
            other => panic!("expected Ready, got {other:?}"),
        };
        let rows = session.track_rows(&plan.settings);
        let playback = crate::session::playback::PlaybackSession::default();
        let mut confirm_state = super::confirm::ConfirmViewState::default();
        let mut advanced_open = false;
        let mut actions = Vec::new();
        let mut installed = false;
        let mut h = Harness::builder()
            .with_size(vec2(w, hgt))
            .with_pixels_per_point(ppp)
            .build_ui(|ui| {
                if !installed {
                    super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                    installed = true;
                }
                super::confirm::show_convert_confirm_view(
                    ui,
                    &session,
                    &rows,
                    &plan,
                    &playback,
                    &mut advanced_open,
                    &mut confirm_state,
                    &mut actions,
                );
            });
        h.get_by_label("出力先フォルダーを変更").click();
        h.run();
        drop(h);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, super::Action::PickOutputDir)),
            "SC-11 ({w}x{hgt}@{ppp}) destination button must emit Action::PickOutputDir"
        );
    }

    // 5. V4 narrow top bar destination 「変更…」 -> Action::PickOutputDir
    {
        let mut actions = Vec::new();
        let session = Session::default();
        let mut settings = Settings::default();
        let mut drawer_open = false;
        let mut adv_open = false;
        let mut format_guard_hint = false;
        let mut installed = false;
        let mut h = Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_ui(|ui| {
                if !installed {
                    super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                    installed = true;
                }
                super::settings::show_narrow_convert_bar(
                    ui,
                    &session,
                    &mut settings,
                    super::Run::Idle,
                    false,
                    &mut drawer_open,
                    &mut adv_open,
                    &mut format_guard_hint,
                    &mut actions,
                );
            });
        h.get_by_label("出力先フォルダーを変更").click();
        h.run();
        drop(h);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, super::Action::PickOutputDir)),
            "V4 narrow convert bar destination button must emit Action::PickOutputDir"
        );
    }
}

// --- UX Redesign v2 Phase 1 Unit Tests ---------------------------------------

fn painted_text_list(h: &App<'_>) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

#[test]
fn ux_v2_phase1_quick_purpose_presets_update_settings_live_and_preserve_output_dir() {
    let custom_dir = PathBuf::from(r"D:\Exports\Phase1Test");
    let mut h = sized(1120.0, 760.0);
    h.state_mut().settings.output_dir = Some(custom_dir.clone());
    h.run();

    // 1. 配信マスター selects WAV + MP3 (320 kbps CBR) + FLAC and preserves output_dir.
    h.get_by_label("配信マスター").click();
    h.run();
    let s = settings(&h);
    assert_eq!(
        s.formats.iter().collect::<Vec<_>>(),
        [
            OutputFormatKind::Wav,
            OutputFormatKind::Mp3,
            OutputFormatKind::Flac,
        ]
    );
    assert_eq!(s.mp3_kbps.as_kbps(), 320);
    assert_eq!(s.output_dir.as_ref(), Some(&custom_dir));
    assert!(
        painted_text_list(&h)
            .iter()
            .any(|t| t == "無音正規化（冒頭 500 ms ／ 末尾 1000 ms）＋ WAV、MP3、FLAC 出力"),
        "empty preview should reflect 配信マスター formats"
    );

    // 2. 軽量 OGG selects OGG only (tag-less default, q3) and preserves output_dir.
    h.get_by_label("軽量 OGG").click();
    h.run();
    let s = settings(&h);
    assert_eq!(
        s.formats.iter().collect::<Vec<_>>(),
        [OutputFormatKind::Ogg]
    );
    assert_eq!(
        s.metadata_options.ogg_metadata_mode,
        crate::metadata::OggMetadataMode::None
    );
    assert_eq!(s.ogg_quality.value(), 3);
    assert_eq!(s.output_dir.as_ref(), Some(&custom_dir));
    assert!(
        painted_text_list(&h)
            .iter()
            .any(|t| t == "無音正規化（冒頭 500 ms ／ 末尾 1000 ms）＋ OGG 出力"),
        "empty preview should reflect 軽量 OGG format"
    );

    // 3. 標準 (WAV) restores WAV-only 500/1000 ms normalization while keeping output_dir.
    h.get_by_label("標準 (WAV)").click();
    h.run();
    let s = settings(&h);
    assert_eq!(
        s.formats.iter().collect::<Vec<_>>(),
        [OutputFormatKind::Wav]
    );
    assert!(s.normalize_enabled);
    assert_eq!((s.head_ms.get(), s.tail_ms.get()), (500, 1000));
    assert_eq!(s.output_dir.as_ref(), Some(&custom_dir));
    assert!(
        painted_text_list(&h)
            .iter()
            .any(|t| t == "無音正規化（冒頭 500 ms ／ 末尾 1000 ms）＋ WAV 出力"),
        "empty preview should reflect 標準 (WAV) format"
    );
}

#[test]
fn ux_v2_phase1_labeled_ruler_chips_and_live_example_filename() {
    let mut h = sized(1120.0, 760.0);

    // 3-zone labeled silence ruler paints zone names cleanly without duplicating the ms
    // values already shown in the inputs directly below (v3 §3.3).
    let texts = painted_text_list(&h);
    for expected in ["冒頭の無音", "曲の音", "末尾の無音", "500", "1000"] {
        assert!(
            texts.iter().any(|t| t == expected),
            "labeled ruler missing {expected:?} in {texts:?}"
        );
    }

    // Values past 2000 ms display 「上限超」 indicator on the ruler.
    h.get_by_label("冒頭の無音 (ms)")
        .set_value_accesskit(3000.0);
    h.run();
    let texts = painted_text_list(&h);
    assert!(
        texts.iter().any(|t| t.contains("上限超")),
        "ruler must flag values > 2000 ms with 上限超: {texts:?}"
    );

    // Value-explicit silence chips update both lengths and empty-state preview labels.
    h.get_by_label("短め 250/500").click();
    h.run();
    assert_eq!(silence(&h), (250, 500));
    let texts = painted_text_list(&h);
    assert!(texts.iter().any(|t| t == "250"));
    assert!(texts.iter().any(|t| t == "500"));
    assert!(texts.iter().any(|t| t == "冒頭 250 ms"));
    assert!(texts.iter().any(|t| t == "末尾 500 ms"));

    // Off-state ruler prints calm Japanese explanation instead of silence knobs.
    check(&mut h, "無音正規化を適用");
    let texts = painted_text_list(&h);
    assert!(
        texts
            .iter()
            .any(|t| t == "無音はそのまま（長さは変えません）"),
        "off-state ruler text missing: {texts:?}"
    );
    check(&mut h, "無音正規化を適用");

    // Live output filename example reflects loaded track, multi-format selection, and suffix toggle.
    let example_desc = |h: &App<'_>| {
        h.query_all_by_label_contains("出力名の例: ")
            .next()
            .expect("live example output filename label")
            .accesskit_node()
            .description()
    };
    assert!(shows(&h, "出力名の例: song.nomayeah.wav"));
    queue(&mut h, &["opening_take.wav"]);
    assert!(shows(&h, "出力名の例: opening_take.nomayeah.wav"));
    check(&mut h, "MP3");
    assert_eq!(
        example_desc(&h).as_deref(),
        Some("出力名の例: opening_take.nomayeah.wav（ほか 1 形式）")
    );
    assert!(shows(&h, ".nomayeah.wav（ほか 1 形式）"));
    open_advanced(&mut h);
    check(&mut h, "ファイル名に「.nomayeah」を付ける");
    assert_eq!(
        example_desc(&h).as_deref(),
        Some("出力名の例: opening_take (2).wav（ほか 1 形式）")
    );
    assert!(shows(&h, "(2).wav（ほか 1 形式）"));
}

#[test]
fn ux_v2_phase1_empty_state_diagram_reacts_and_narrow_drawer_reaches_detail_settings() {
    // 1. Wide empty state (SC-01): 1-sentence heading, reactive diagram, quiet Tag Edit guide.
    let mut h = sized(1120.0, 760.0);
    assert!(shows(
        &h,
        "WAV の前後の無音をそろえて、選んだ形式に変換します"
    ));
    assert!(shows(
        &h,
        "既存ファイルの曲名・ジャケットだけを書き換えたい場合は、上部の「タグ編集」を使います。"
    ));
    assert!(h
        .query_by_role_and_label(
            Role::Image,
            "無音正規化の仕上がりイメージ: 冒頭 500 ミリ秒、末尾 1000 ミリ秒、出力形式 WAV"
        )
        .is_some());
    check(&mut h, "MP3");
    h.get_by_label("短め 250/500").click();
    h.run();
    assert!(h
        .query_by_role_and_label(
            Role::Image,
            "無音正規化の仕上がりイメージ: 冒頭 250 ミリ秒、末尾 500 ミリ秒、出力形式 WAV、MP3"
        )
        .is_some());

    // 2. Narrow (< 900 pt) compact 2-row top bar + foreground settings drawer (SC-15) -> Detail Settings.
    let mut hn = sized(720.0, 560.0);
    queue(&mut hn, &["narrow_demo.wav"]);
    assert!(hn.query_by_label("無音正規化を適用").is_none());
    hn.get_by_label("無音・詳細を設定…").click();
    hn.run();
    assert!(hn.query_by_label("無音正規化を適用").is_some());
    assert!(hn.query_by_label("変換設定を閉じる").is_some());
    hn.get_by_label("短め 250/500").click();
    hn.run();
    assert_eq!(silence(&hn), (250, 500));
    hn.get_by_label("詳細設定…").scroll_to_me();
    hn.run();
    hn.get_by_label("詳細設定…").click();
    hn.run();
    assert!(hn
        .query_by_role_and_label(Role::Dialog, "詳細設定")
        .is_some());
    press(&mut hn, Key::Escape);
    assert!(hn
        .query_by_role_and_label(Role::Dialog, "詳細設定")
        .is_none());
}

#[test]
fn ux_v2_phase1_immediate_convert_start_and_optional_confirm_preview() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("01_demo.wav");
    std::fs::write(
        &src,
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/metadata.wav"
        )),
    )
    .unwrap();

    let mut h = sized(1120.0, 760.0);
    let sel = crate::selection::resolve(&[src]);
    h.state_mut()
        .session
        .apply(Command::Add(sel.items, sel.issues));
    h.run();

    // 1. Optional preview via 「出力内容を確認…」 stops at Phase::Ready without writing output.
    h.get_by_label("出力内容を確認…").click();
    wait_for(&mut h, "この内容で変換を開始");
    assert!(matches!(h.state().session.phase, Phase::Ready(_)));
    assert!(shows(&h, "01_demo.nomayeah.wav"));
    // Gate A22: unedited confirm view omits tag diff columns and empty-title warnings.
    assert!(!shows(&h, "タイトルが空です"));
    assert!(!shows(&h, "この曲だけの変更"));
    assert!(!dir.path().join("01_demo.nomayeah.wav").exists());

    // Returning via 「設定に戻る」 restores Idle.
    h.get_by_label("設定に戻る").click();
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Idle));

    // 2. Immediate execution via 「変換を開始」 runs straight to completion and writes output.
    h.get_by_label("変換を開始").click();
    wait_for(&mut h, "1 ファイルを変換しました");
    assert!(
        dir.path().join("01_demo.nomayeah.wav").exists(),
        "direct convert must write 01_demo.nomayeah.wav"
    );
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());
    assert!(h.query_by_label("新しい曲を変換").is_some());

    // Clicking 「新しい曲を変換」 resets cleanly back to empty state (SC-01).
    h.get_by_label("新しい曲を変換").click();
    h.run();
    assert!(h.state().session.files.is_empty());
    assert!(shows(&h, "ここに WAV ファイルをドロップ"));
}

#[test]
fn ux_v2_phase2_tag_adjust_scope_switch_indicator_and_metadata_empty_selection() {
    use super::ConvertViewMode;
    use crate::metadata::{AudioFormat, FieldPatch, TagPatch};
    use crate::session::EditScope;

    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_dawn.wav", "02_noon.wav"]);

    // Initially in ConvertFocus with no pending tag changes.
    assert_eq!(h.state().view.convert_mode, ConvertViewMode::ConvertFocus);
    assert!(!shows(&h, "タグ変更"));

    // Enter TagAdjust and verify explicit Batch scope segmented control.
    h.get_by_role_and_label(Role::Button, "タグも整える")
        .click();
    h.run();
    assert_eq!(h.state().view.convert_mode, ConvertViewMode::TagAdjust);
    assert!(shows(&h, "全 2 曲に共通"));
    assert!(shows(&h, "選択中の曲だけ"));
    assert!(shows(&h, "すべての曲（全 2 曲）にまとめて反映"));

    // Switch to selected-track scope via segmented radio button -> selects first track & shows banner.
    h.get_by_role_and_label(Role::RadioButton, "選択中の曲だけ")
        .click();
    h.run();
    assert_eq!(h.state().session.selection.len(), 1);
    assert!(shows(&h, "01_dawn.wav だけを編集中"));
    assert!(h
        .query_by_role_and_label(Role::Button, "全曲共通に戻る")
        .is_some());

    // Edit a track tag, return to ConvertFocus, and confirm subtle pending tag indicator appears.
    let id = h.state().session.files[0].id;
    let patch = TagPatch {
        album: FieldPatch::Set("Morning EP".to_owned()),
        ..TagPatch::default()
    };
    h.state_mut().session.apply(Command::ApplyMetadataEdit {
        scope: EditScope::Tracks(vec![id]),
        patch: Box::new(patch),
    });
    h.get_by_role_and_label(Role::Button, "変換設定に戻る")
        .click();
    h.run();
    assert_eq!(h.state().view.convert_mode, ConvertViewMode::ConvertFocus);
    assert!(shows(&h, "タグ変更 1"));

    // Tag Edit 0-selection state shows plain guidance and ZERO text input fields.
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    h.run();
    let snaps = vec![
        make_snapshot(
            "01_dawn.flac",
            AudioFormat::Flac,
            Some("Dawn"),
            Some("Nayu"),
            None,
        ),
        make_snapshot(
            "02_noon.flac",
            AudioFormat::Flac,
            Some("Noon"),
            Some("Nayu"),
            None,
        ),
    ];
    let _ = seed_metadata_tracks(&mut h, snaps);
    h.state_mut().metadata.selection.clear();
    h.run();
    assert!(shows(
        &h,
        "編集したい曲を表から選んでください。複数選ぶとまとめて編集できます。"
    ));
    let inputs = h
        .query_all_by_role(Role::TextInput)
        .filter(|n| !n.accesskit_node().is_hidden())
        .count();
    assert_eq!(
        inputs, 0,
        "Tag Edit 0-selection must render 0 tag TextInputs"
    );
}

#[test]
fn ux_v2_phase2_tag_edit_permanent_direct_edit_mode_band_across_states() {
    use crate::metadata::{
        AudioFormat, BatchEditOptions, BatchEditPlan, FieldPatch, FileDiff, PlannedFileEdit,
        TagPatch,
    };
    use crate::session::metadata::{MetadataCommand, MetadataPhase};

    let mut h = sized(1120.0, 760.0);
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    h.run();

    // SM-01 Empty state: permanent Direct Edit Mode band is present.
    assert!(shows(&h, "直接編集モード"));
    assert!(shows(&h, "選んだファイル自体を書き換えます"));

    // SM-03 Loaded state: permanent band stays present.
    let snaps = vec![make_snapshot(
        "01_dawn.flac",
        AudioFormat::Flac,
        Some("Dawn"),
        Some("Nayu"),
        None,
    )];
    let ids = seed_metadata_tracks(&mut h, snaps.clone());
    h.run();
    assert!(shows(&h, "直接編集モード"));

    // SM-06 Selected & editing: permanent band stays present.
    h.state_mut().metadata.selection.select_only(ids[0]);
    h.run();
    assert!(shows(&h, "直接編集モード"));

    // SM-12 Save confirmation: permanent band stays present.
    let patch = TagPatch {
        album: FieldPatch::Set("Edited".to_owned()),
        ..TagPatch::default()
    };
    h.state_mut()
        .metadata
        .apply(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(patch),
            description: "アルバムを設定".to_owned(),
            coalesce_key: None,
        });
    let mut after = snaps[0].metadata.clone();
    after.album = Some("Edited".to_owned());
    let diff = FileDiff::compute(
        snaps[0].path.clone(),
        &snaps[0].metadata,
        &after,
        Vec::new(),
        Vec::new(),
    );
    let plan = BatchEditPlan {
        affected_count: 1,
        items: vec![PlannedFileEdit {
            path: snaps[0].path.clone(),
            format: snaps[0].format,
            expected_revision: snaps[0].revision.clone(),
            audio_info: snaps[0].audio_info.clone(),
            before_metadata: snaps[0].metadata.clone(),
            after_metadata: after,
            diff,
            needs_metadata_write: true,
            rename_to: None,
            is_case_only_rename: false,
            warnings: Vec::new(),
            diagnostics: snaps[0].diagnostics.clone(),
        }],
        unchanged_count: 0,
        rename_count: 0,
        c2pa_removal_count: 0,
        warnings: Vec::new(),
        options: BatchEditOptions::default(),
    };
    h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
    h.run();
    assert!(shows(&h, "直接編集モード"));

    // Narrow viewport still shows compact Direct Edit Mode band without clipping.
    let mut h_narrow = sized(480.0, 380.0);
    h_narrow
        .get_by_role_and_label(Role::Tab, "タグ編集")
        .click();
    h_narrow.run();
    assert!(shows(&h_narrow, "直接編集モード"));
}

#[test]
fn ux_v2_phase2_semantic_c2pa_auto_neutral_and_plain_japanese_explanations() {
    use super::tools::ToolKind;
    use super::ConvertViewMode;
    use crate::metadata::AudioFormat;
    use crate::session::InputMetadata;

    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_ai_bgm.wav"]);
    let mut snap = make_snapshot(
        "01_ai_bgm.wav",
        AudioFormat::Wav,
        Some("AI BGM"),
        Some("Nayu"),
        None,
    );
    snap.path = h.state().session.files[0].source.path.clone().unwrap();
    snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
    h.state_mut().session.files[0].input_metadata = InputMetadata::Loaded(Box::new(snap));
    h.state_mut().view.convert_mode = ConvertViewMode::TagAdjust;
    h.run();

    // Neutral [自動] badge and plain-Japanese C2PA removal explanation.
    assert!(shows(&h, "自動"));
    assert!(shows(&h, "AI 来歴情報（C2PA）を除去"));

    // Detail settings exposes plain-Japanese explanations for -60 dBFS, CBR/VBR, WAV & OGG tags.
    h.state_mut().settings.formats = h.state().settings.formats.with(OutputFormatKind::Ogg);
    h.state_mut().view.advanced_open = true;
    h.run();
    assert!(shows(&h, "無音の判定しきい値（-60 dBFS）"));
    assert!(shows(&h, "標準は ID3 と LIST INFO の両方"));
    assert!(shows(
        &h,
        "ファイル容量を抑えるため、既定は「なし（書き込まない）」です。"
    ));

    // Filename-to-tag tool displays readable Japanese headings alongside patterns.
    h.state_mut().view.advanced_open = false;
    h.state_mut().view.convert_tools.active_tool = Some(ToolKind::FilenameToTag);
    h.run();
    assert!(shows(&h, "番号_曲名"));
    assert!(shows(&h, "番号 - 曲名"));
}

#[test]
fn ux_v2_phase2_confirm_and_running_readonly_summaries_and_tool_primary_focus() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_dawn.wav", "02_noon.wav"]);

    // 1. Optional confirm (SC-11) shows read-only summary + 設定に戻って変更 button.
    let req = start_planning(&mut h);
    let planned = answer(&req);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned)));
    h.run();
    assert!(shows(&h, "変換内容の確認"));
    assert!(h
        .query_by_role_and_label(Role::Button, "設定に戻って変更")
        .is_some());
    // Clicking 設定に戻って変更 returns to Idle.
    h.get_by_role_and_label(Role::Button, "設定に戻って変更")
        .click();
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Idle));

    // 2. Running (SC-12) replaces left settings controls with read-only 変換中の設定.
    let s = settings(&h);
    let effects = h.state_mut().session.apply(Command::BeginPlan {
        settings: s,
        auto_start: true,
    });
    let req = match effects.into_iter().next() {
        Some(Effect::Plan(req)) => req,
        other => panic!("expected Effect::Plan, got {other:?}"),
    };
    let planned = answer(&req);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned)));
    h.run();
    assert!(matches!(h.state().session.phase, Phase::Running { .. }));
    assert!(shows(&h, "変換中の設定"));
    assert!(shows(
        &h,
        "変換が終わるか停止するまで設定は変更できません。"
    ));
}

fn write_test_pcm_wav(
    path: &std::path::Path,
    sample_rate: u32,
    head_ms: u32,
    body_ms: u32,
    tail_ms: u32,
) {
    let frames = |ms: u32| (u64::from(sample_rate) * u64::from(ms) / 1000) as usize;
    let h_f = frames(head_ms);
    let b_f = frames(body_ms);
    let t_f = frames(tail_ms);
    let data_bytes = ((h_f + b_f + t_f) * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out.resize(out.len() + h_f * 2, 0);
    for i in 0..b_f {
        let t = i as f32 / sample_rate as f32;
        let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out.resize(out.len() + t_f * 2, 0);
    std::fs::write(path, out).unwrap();
}

#[test]
fn ux_v2_phase3_completion_detail_drawer_requeue_and_multi_run_silence_retention() {
    let dir = tempfile::tempdir().unwrap();
    let p_trim = dir.path().join("final_mix_take3.wav");
    let p_same = dir.path().join("track (master).wav");
    write_test_pcm_wav(&p_trim, 16_000, 1_400, 2_000, 2_400);
    write_test_pcm_wav(&p_same, 16_000, 500, 2_000, 1_000);

    let mut h = sized(1120.0, 760.0);
    let sel = crate::selection::resolve(&[p_trim.clone(), p_same]);
    h.state_mut().apply(Command::Add(sel.items, sel.issues));
    h.run();

    // 1. Run default conversion (500 / 1000 ms) -> completion band + silence columns appear immediately.
    h.get_by_label("変換を開始").click();
    wait_for(&mut h, "2 ファイルを変換しました");
    assert!(shows(&h, "2 曲の変換が完了しました（全 2 ファイル）"));
    assert!(shows(
        &h,
        "無音を整えた曲：2 / 2 曲（冒頭 500 ms ／ 末尾 1000 ms に統一）"
    ));
    assert!(h
        .query_by_role_and_label(Role::ColumnHeader, "冒頭無音列")
        .is_some());
    assert!(h
        .query_by_role_and_label(Role::ColumnHeader, "末尾無音列")
        .is_some());
    assert!(h
        .query_by_role_and_label(Role::ColumnHeader, "結果列")
        .is_some());
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());
    assert!(h.query_by_label("出力ファイルのタグを編集").is_some());
    assert!(h.query_by_label("新しい曲を変換").is_some());
    assert!(h.query_by_label("同じ曲をもう一度変換対象にする").is_some());

    // 2. Clicking a completed row opens the right detail drawer with silence breakdown, full output path, and requeue.
    h.get_by_role_and_label(Role::Cell, "final_mix_take3.wav")
        .click();
    h.run();
    assert!(shows(&h, "変換結果の詳細"));
    assert!(shows(&h, "1400 → 500 ms（900 ms 短縮）"));
    assert!(shows(&h, "2400 → 1000 ms（1400 ms 短縮）"));
    let expected_out = dir
        .path()
        .join("final_mix_take3.nomayeah.wav")
        .display()
        .to_string();
    assert!(shows(&h, &expected_out));
    // Verify the foreground drawer stays anchored at x >= 800 (1120 - 320) without left-shift clipping.
    let drawer_left = 1120.0 - super::INSPECTOR_WIDTH;
    for label in [
        "変換結果の詳細",
        "変換結果の詳細を閉じる",
        "1400 → 500 ms（900 ms 短縮）",
        "この曲のフォルダーを開く",
        "この曲のタグを編集",
        "変換待ちに戻す",
        "一覧から外す",
    ] {
        let node = h
            .query_by_label(label)
            .unwrap_or_else(|| panic!("expected detail drawer node `{label}`"));
        let r = node.rect();
        assert!(
            r.left() >= drawer_left && r.right() <= 1120.0,
            "detail drawer node `{label}` escaped drawer bounds [{drawer_left}, 1120]: rect={r:?}"
        );
    }

    // 3. Clicking 「変換待ちに戻す」 inside the detail drawer requeues ONLY that track and closes the drawer.
    h.get_by_role_and_label(Role::Button, "変換待ちに戻す")
        .click();
    h.run();
    assert!(!h.state().view.convert_detail_open);
    assert!(h.state().session.can_plan());
    assert!(h.query_by_label("変換を開始").is_some());

    // 4. Switch to 短め 250/500 and re-convert track 1 -> track 1 gets 250/500 while track 2 keeps 500/1000!
    h.get_by_label("短め 250/500").click();
    h.run();
    h.get_by_label("変換を開始").click();
    wait_for(&mut h, "2 ファイルを変換しました");
    assert!(dir
        .path()
        .join("final_mix_take3.nomayeah (2).wav")
        .is_file());
    assert!(shows(&h, "1400 ミリ秒から 250 ミリ秒に短縮"));
    assert!(shows(&h, "500 ミリ秒（変更なし）"));
    assert!(shows(&h, "曲ごとの目標値に統一"));

    // 5. 「同じ曲をもう一度変換対象にする」 requeues all tracks back to ready-to-convert state.
    h.get_by_role_and_label(Role::Button, "同じ曲をもう一度変換対象にする")
        .click();
    h.run();
    assert!(h.state().session.can_plan());
    assert!(h.state().session.last_summary.is_none());
    assert!(h.query_by_label("変換を開始").is_some());
}

#[test]
fn ux_v2_phase3_partial_and_all_failed_completion_summary_bands() {
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["01_ok.wav", "02_fail.wav"]);
    let req = start_planning(&mut h);
    let planned = answer(&req);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned)));
    let s = settings(&h);
    let run_req = match h.state_mut().session.apply(Command::ProcessAll(s)).pop() {
        Some(Effect::Run(r)) => r,
        other => panic!("expected Run, got {other:?}"),
    };
    let jobs = run_req.jobs;

    // Partial failure: track 0 succeeds, track 1 fails with retryable conflict.
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(jobs[0].id));
    let mut rep = report(&jobs[0].job.output.display().to_string());
    rep.detected_head_silence_ms = Some(1200);
    rep.detected_tail_silence_ms = Some(300);
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemFinished(jobs[0].id, Ok(rep)));
    h.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(jobs[1].id));
    h.state_mut().session.apply(WorkerEvent::ItemFinished(
        jobs[1].id,
        Err(ProcessingError::from(
            &crate::error::AppError::OutputConflict(jobs[1].job.output.clone()),
        )),
    ));
    h.state_mut().session.apply(WorkerEvent::RunEnded);
    h.run();

    assert!(shows(
        &h,
        "成功 1 曲、失敗 1 曲（出力 1 ファイル、失敗 1 件）"
    ));
    assert!(shows(&h, "失敗した曲だけ再変換"));
    assert!(h.query_by_label("新しい曲を変換").is_some());

    // All-failed run still offers failure summary band + 「新しい曲を変換」.
    let mut h2 = sized(1120.0, 760.0);
    queue(&mut h2, &["only_fail.wav"]);
    let req2 = start_planning(&mut h2);
    let planned2 = answer(&req2);
    h2.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned2)));
    let s2 = settings(&h2);
    let run_req2 = match h2.state_mut().session.apply(Command::ProcessAll(s2)).pop() {
        Some(Effect::Run(r)) => r,
        other => panic!("expected Run, got {other:?}"),
    };
    let job = &run_req2.jobs[0];
    h2.state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(job.id));
    h2.state_mut().session.apply(WorkerEvent::ItemFinished(
        job.id,
        Err(ProcessingError::from(
            &crate::error::AppError::OutputConflict(job.job.output.clone()),
        )),
    ));
    h2.state_mut().session.apply(WorkerEvent::RunEnded);
    h2.run();

    assert!(shows(&h2, "1 曲の変換に失敗しました（1 件）"));
    assert!(h2.query_by_label("新しい曲を変換").is_some());
}

#[test]
fn ux_v2_phase4_fix1_p1_foreground_drawers_sit_flush_with_execution_bar_on_high_dpi() {
    let build = |phys_w: f32, phys_h: f32, ppp: f32| {
        Harness::builder()
            .with_size(vec2(phys_w / ppp, phys_h / ppp))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| super::App::new(cc))
    };
    let assert_flush = |h: &App<'_>, layer_name: &str, label: &str| {
        let bar_top = h.ctx.content_rect().bottom() - super::theme::EXEC_BAR_HEIGHT;
        let rect = open_layers(h)
            .into_iter()
            .find(|(layer, _)| layer.id == egui::Id::unique(layer_name))
            .map(|(_, rect)| rect)
            .unwrap_or_else(|| panic!("{label}: expected foreground overlay `{layer_name}`"));
        let gap = (bar_top - rect.bottom()).abs();
        assert!(
            gap <= 0.5,
            "{label}: overlay bottom {:.2} not flush with execution bar top {:.2} (gap={:.2} pt, rect={rect:?})",
            rect.bottom(),
            bar_top,
            gap
        );
    };

    // High-DPI narrow viewports where logical height is not a multiple of 4 pt (V4, V8, V3).
    for (tag, phys_w, phys_h, ppp) in [
        ("V4-150%", 720.0, 560.0, 1.5),
        ("V8-150%", 1120.0, 760.0, 1.5),
        ("V3-130%", 720.0, 560.0, 1.3),
    ] {
        // Site 3a: SC-15 narrow conversion settings drawer
        let mut h = build(phys_w, phys_h, ppp);
        queue(&mut h, &["01.wav", "02.wav", "03.wav", "04.wav"]);
        h.state_mut().view.convert_narrow_settings_open = true;
        h.run_steps(3);
        assert_flush(
            &h,
            "convert-narrow-settings-overlay",
            &format!("{tag} SC-15 narrow settings"),
        );

        // Site 3b: SC-09 narrow detail settings drawer
        h.state_mut().view.convert_narrow_settings_open = false;
        h.state_mut().view.advanced_open = true;
        h.run_steps(3);
        assert_flush(
            &h,
            "convert-narrow-settings-overlay",
            &format!("{tag} SC-09 narrow detail settings"),
        );

        // Site 1: SC-11 Ready confirm narrow read-only detail settings drawer
        let mut h_ready = build(phys_w, phys_h, ppp);
        queue(&mut h_ready, &["01.wav", "02.wav"]);
        let req = start_planning(&mut h_ready);
        let planned = answer(&req);
        h_ready
            .state_mut()
            .session
            .apply(WorkerEvent::Planned(Ok(planned)));
        h_ready.state_mut().view.advanced_open = true;
        h_ready.run_steps(3);
        assert_flush(
            &h_ready,
            "convert-narrow-inspector-overlay",
            &format!("{tag} SC-11 confirm narrow detail settings"),
        );

        // Site 3c: SC-12 Running narrow read-only settings drawer
        let mut h_run = build(phys_w, phys_h, ppp);
        queue(&mut h_run, &["01.wav", "02.wav", "03.wav", "04.wav"]);
        let req = start_planning(&mut h_run);
        let planned = answer(&req);
        h_run
            .state_mut()
            .session
            .apply(WorkerEvent::Planned(Ok(planned)));
        let s = settings(&h_run);
        let _ = h_run.state_mut().session.apply(Command::ProcessAll(s));
        h_run.state_mut().view.convert_narrow_settings_open = true;
        h_run.run_steps(3);
        assert_flush(
            &h_run,
            "convert-narrow-settings-overlay",
            &format!("{tag} SC-12 running narrow settings"),
        );

        // Site 4: TagAdjust narrow inspector drawer
        let mut h_tag = build(phys_w, phys_h, ppp);
        queue_with_tags(&mut h_tag, &["01.wav", "02.wav", "03.wav", "04.wav"]);
        enter_tag_adjust(&mut h_tag);
        h_tag.state_mut().view.convert_narrow_inspector_open = true;
        h_tag.run_steps(3);
        assert_flush(
            &h_tag,
            "convert-narrow-inspector-overlay",
            &format!("{tag} SC-05 TagAdjust narrow inspector"),
        );

        // Site 5: Tag Edit narrow inspector drawer
        let mut h_meta = build(phys_w, phys_h, ppp);
        h_meta.state_mut().view.mode = super::AppMode::Metadata;
        seed_metadata_tracks(
            &mut h_meta,
            vec![
                make_snapshot(
                    "01.wav",
                    crate::metadata::AudioFormat::Wav,
                    Some("One"),
                    Some("Art"),
                    Some("Alb"),
                ),
                make_snapshot(
                    "02.wav",
                    crate::metadata::AudioFormat::Wav,
                    Some("Two"),
                    Some("Art"),
                    Some("Alb"),
                ),
            ],
        );
        h_meta.state_mut().view.metadata_inspector_open = true;
        h_meta.run_steps(3);
        assert_flush(
            &h_meta,
            "metadata-narrow-inspector-overlay",
            &format!("{tag} SM-06 Tag Edit narrow inspector"),
        );
    }

    // Site 2: Wide ConvertFocus right foreground drawer on fractional high-DPI and V6 reference.
    for (tag, phys_w, phys_h, ppp) in [
        ("Wide-130%", 1280.0, 760.0, 1.3),
        ("V6-100%", 1120.0, 760.0, 1.0),
    ] {
        let mut h_wide = build(phys_w, phys_h, ppp);
        queue(&mut h_wide, &["01.wav", "02.wav"]);
        h_wide.state_mut().view.advanced_open = true;
        h_wide.run_steps(3);
        assert_flush(
            &h_wide,
            "convert-focus-right-drawer",
            &format!("{tag} SC-09 wide detail drawer"),
        );
    }
}

#[test]
fn ux_v2_phase4_fix1_p2_f1_shortcut_dialog_uses_plain_v2_terms_and_matches_alt_enter() {
    // No legacy "インスペクタ" jargon remains in F1 shortcut descriptions.
    for (keys, desc) in super::keyboard::KEYS {
        assert!(
            !desc.contains("インスペクタ"),
            "F1 shortcut `{keys}` still contains legacy term インスペクタ: {desc}"
        );
    }

    // F1 modal shows plain v2 wording for both F6 and Alt+Enter.
    let mut h = sized(1120.0, 760.0);
    queue(&mut h, &["a.wav"]);
    press(&mut h, Key::F1);
    assert!(shows(
        &h,
        "各エリアを順に移動（ヘッダー、変換設定、ツール、表、詳細・編集パネル、試聴バー、実行バー）"
    ));
    assert!(shows(
        &h,
        "折りたたまれた変換設定・編集パネルを開く / 閉じる（幅が狭いとき）"
    ));
    press(&mut h, Key::Escape);

    // Alt+Enter actually toggles the folded 変換設定 drawer in narrow ConvertFocus,
    // the tag panel in narrow TagAdjust, and the edit panel in narrow Tag Edit.
    let mut h_narrow = Harness::builder()
        .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
        .with_pixels_per_point(1.5)
        .build_eframe(|cc| super::App::new(cc));
    queue_with_tags(&mut h_narrow, &["a.wav"]);
    assert!(!h_narrow.state().view.convert_narrow_settings_open);
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(h_narrow.state().view.convert_narrow_settings_open);
    assert!(shows(&h_narrow, "変換設定"));
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(!h_narrow.state().view.convert_narrow_settings_open);

    enter_tag_adjust(&mut h_narrow);
    assert!(!h_narrow.state().view.convert_narrow_inspector_open);
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(h_narrow.state().view.convert_narrow_inspector_open);
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(!h_narrow.state().view.convert_narrow_inspector_open);

    h_narrow.state_mut().view.mode = super::AppMode::Metadata;
    h_narrow.run_steps(2);
    assert!(!h_narrow.state().view.metadata_inspector_open);
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(h_narrow.state().view.metadata_inspector_open);
    h_narrow.key_press_modifiers(egui::Modifiers::ALT, Key::Enter);
    h_narrow.run_steps(2);
    assert!(!h_narrow.state().view.metadata_inspector_open);
}

#[test]
fn ux_v2_phase4_fix2_narrow_drawer_headings_use_plain_v2_terms() {
    let build_v4 = || {
        Harness::builder()
            .with_size(vec2(720.0 / 1.5, 560.0 / 1.5))
            .with_pixels_per_point(1.5)
            .build_eframe(|cc| super::App::new(cc))
    };

    // 1. Narrow Convert TagAdjust drawer (editable tracks) -> 「タグ調整」 / 「タグ調整を閉じる」
    let mut h_tag = build_v4();
    queue_with_tags(&mut h_tag, &["01.wav", "02.wav"]);
    enter_tag_adjust(&mut h_tag);
    h_tag.state_mut().view.convert_narrow_inspector_open = true;
    h_tag.run_steps(3);
    assert!(shows(&h_tag, "タグ調整"));
    assert!(!shows(&h_tag, "インスペクタ"));
    assert!(h_tag.query_by_label("インスペクタを閉じる").is_none());
    h_tag.get_by_label("タグ調整を閉じる").click();
    h_tag.run_steps(2);
    assert!(!h_tag.state().view.convert_narrow_inspector_open);

    // 2. Narrow Convert TagAdjust drawer (completed / read-only tracks) -> 「変換結果の詳細」
    let mut h_done = build_v4();
    queue(&mut h_done, &["01_done.wav"]);
    let req = start_planning(&mut h_done);
    let planned = answer(&req);
    h_done
        .state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned)));
    let s = settings(&h_done);
    let run_req = match h_done
        .state_mut()
        .session
        .apply(Command::ProcessAll(s))
        .pop()
    {
        Some(Effect::Run(r)) => r,
        other => panic!("expected Run, got {other:?}"),
    };
    let job = &run_req.jobs[0];
    h_done
        .state_mut()
        .session
        .apply(WorkerEvent::ItemStarted(job.id));
    let rep = report(&job.job.output.display().to_string());
    h_done
        .state_mut()
        .session
        .apply(WorkerEvent::ItemFinished(job.id, Ok(rep)));
    h_done.state_mut().session.apply(WorkerEvent::RunEnded);
    h_done.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
    h_done.state_mut().view.convert_narrow_inspector_open = true;
    h_done.run_steps(3);
    assert!(shows(&h_done, "変換結果の詳細"));
    assert!(!shows(&h_done, "インスペクタ"));
    assert!(h_done.query_by_label("インスペクタを閉じる").is_none());
    h_done.get_by_label("変換結果の詳細を閉じる").click();
    h_done.run_steps(2);
    assert!(!h_done.state().view.convert_narrow_inspector_open);

    // 3. Narrow Tag Edit drawer -> 「タグの編集」 / 「タグの編集を閉じる」
    let mut h_meta = build_v4();
    h_meta.state_mut().view.mode = super::AppMode::Metadata;
    seed_metadata_tracks(
        &mut h_meta,
        vec![make_snapshot(
            "01.wav",
            crate::metadata::AudioFormat::Wav,
            Some("One"),
            Some("Art"),
            Some("Alb"),
        )],
    );
    h_meta.state_mut().view.metadata_inspector_open = true;
    h_meta.run_steps(3);
    assert!(shows(&h_meta, "タグの編集"));
    assert!(!shows(&h_meta, "インスペクタ"));
    assert!(h_meta.query_by_label("インスペクタを閉じる").is_none());
    h_meta.get_by_label("タグの編集を閉じる").click();
    h_meta.run_steps(2);
    assert!(!h_meta.state().view.metadata_inspector_open);
}

#[test]
fn ux_v2_phase4_fix2_no_legacy_inspector_term_in_production_ui_strings() {
    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    let mut files = Vec::new();
    collect_rs_files(
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
        &mut files,
    );
    files.sort();

    let string_re = regex::Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
    let mut violations = Vec::new();
    let mut mod_rs_scanned_lines = 0usize;
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(name, "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs") {
            continue;
        }
        let is_ui_mod = path.ends_with(std::path::Path::new("ui").join("mod.rs"));
        let src = std::fs::read_to_string(&path).expect("read rs file");
        let lines: Vec<&str> = src.lines().collect();
        let mut in_block_comment = false;
        let mut skip_cfg_test_item = false;
        let mut skip_brace_depth = 0usize;
        let mut saw_open_brace = false;
        for (idx, raw) in lines.iter().enumerate() {
            let mut code = String::with_capacity(raw.len());
            let chars: Vec<char> = raw.chars().collect();
            let mut i = 0;
            let mut in_str = false;
            let mut esc = false;
            while i < chars.len() {
                if !in_str
                    && !in_block_comment
                    && i + 1 < chars.len()
                    && chars[i] == '/'
                    && chars[i + 1] == '*'
                {
                    in_block_comment = true;
                    i += 2;
                    continue;
                }
                if in_block_comment {
                    if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '/' {
                        in_block_comment = false;
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if !in_str && i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '/' {
                    break;
                }
                let ch = chars[i];
                if ch == '"' && !esc {
                    in_str = !in_str;
                }
                esc = ch == '\\' && in_str && !esc;
                code.push(ch);
                i += 1;
            }

            let trimmed = code.trim();
            if skip_cfg_test_item {
                // Skip attributes stacked under #[cfg(test)] (e.g. #[allow(...)])
                if !saw_open_brace && (trimmed.is_empty() || trimmed.starts_with("#[")) {
                    continue;
                }
                let mut s_in_str = false;
                let mut s_esc = false;
                for ch in code.chars() {
                    if ch == '"' && !s_esc {
                        s_in_str = !s_in_str;
                        continue;
                    }
                    s_esc = ch == '\\' && s_in_str && !s_esc;
                    if s_in_str {
                        continue;
                    }
                    match ch {
                        '{' => {
                            saw_open_brace = true;
                            skip_brace_depth += 1;
                        }
                        '}' => {
                            skip_brace_depth = skip_brace_depth.saturating_sub(1);
                        }
                        _ => {}
                    }
                }
                if (saw_open_brace && skip_brace_depth == 0)
                    || (!saw_open_brace && trimmed.ends_with(';'))
                {
                    skip_cfg_test_item = false;
                    saw_open_brace = false;
                }
                continue;
            }
            if trimmed.starts_with("#[cfg(test)]") {
                skip_cfg_test_item = true;
                skip_brace_depth = 0;
                saw_open_brace = false;
                continue;
            }

            if is_ui_mod {
                mod_rs_scanned_lines += 1;
            }
            for m in string_re.find_iter(&code) {
                let lit = m.as_str();
                if lit.contains("インスペクタ") {
                    violations.push(format!("{}:{}: {lit}", path.display(), idx + 1));
                }
            }
        }
    }

    assert!(
        mod_rs_scanned_lines > 2000,
        "expected scanner to inspect src/ui/mod.rs production body past `#[cfg(test)] mod tests;`, got only {mod_rs_scanned_lines} lines"
    );
    assert!(
        violations.is_empty(),
        "Legacy user-facing term インスペクタ remains in production source:\n{}",
        violations.join("\n")
    );
}

fn write_test_pcm_wav_with_title_and_c2pa(path: &std::path::Path, title: &str, with_c2pa: bool) {
    write_test_pcm_wav(path, 16_000, 500, 1_000, 1_000);
    // Append LIST/INFO INAM + optional riff:C2PA chunk via RiffFile so metadata & C2PA are valid.
    let raw = std::fs::read(path).unwrap();
    let mut riff = crate::audio::riff::RiffFile::parse(&mut std::io::Cursor::new(raw)).unwrap();
    let mut info_payload = b"INFO".to_vec();
    let mut title_bytes = title.as_bytes().to_vec();
    title_bytes.push(0);
    info_payload.extend_from_slice(b"INAM");
    info_payload.extend_from_slice(&(title_bytes.len() as u32).to_le_bytes());
    info_payload.extend_from_slice(&title_bytes);
    if title_bytes.len() % 2 == 1 {
        info_payload.push(0);
    }
    riff.chunks.push(crate::audio::riff::Chunk {
        id: *b"LIST",
        payload: info_payload,
    });
    if with_c2pa {
        riff.chunks.push(crate::audio::riff::Chunk {
            id: *b"C2PA",
            payload: b"test-c2pa-manifest-payload".to_vec(),
        });
    }
    let mut out = Vec::new();
    riff.emit(&mut out).unwrap();
    std::fs::write(path, out).unwrap();
}

/// Clicks the 「適用」 button belonging to the named preset row inside the open preset modal.
fn click_preset_modal_apply(h: &mut App<'_>, preset_name: &str) {
    let name_y = h
        .query_all_by_label_contains(preset_name)
        .find(|n| {
            !n.accesskit_node().is_hidden()
                && n.accesskit_node().has_bounds()
                && n.accesskit_node().role() != Role::Button
        })
        .unwrap_or_else(|| panic!("preset label {preset_name:?} not found in preset modal"))
        .rect()
        .center()
        .y;
    let apply_rect = h
        .query_all_by_role_and_label(Role::Button, "適用")
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .min_by(|a, b| {
            (a.rect().center().y - name_y)
                .abs()
                .total_cmp(&(b.rect().center().y - name_y).abs())
        })
        .expect("適用 button in preset modal")
        .rect();
    assert!(
        (apply_rect.center().y - name_y).abs() <= 16.0,
        "closest 適用 button ({:?}) is not aligned with preset {preset_name:?} (y={name_y})",
        apply_rect
    );
    click_rect_real_pointer(h, apply_rect);
}

#[test]
fn ux_v2_phase4_fix3_tag_adjust_conversion_shows_progress_not_failure_and_completion_silence_columns(
) {
    // Must-fix 2: real WAV flow starting conversion from 「タグも整える」 must:
    // (1) never miscount an in-progress track as "失敗",
    // (2) switch back to ConvertFocus read-only running summary during conversion, and
    // (3) immediately display the completion band and before->after silence comparison columns
    //     without requiring an extra click on 「変換設定に戻る」.
    let dir = tempfile::tempdir().unwrap();
    let short_wav = dir.path().join("short_track.wav");
    let long_wav = dir.path().join("long_track.wav");
    write_test_pcm_wav(&short_wav, 16_000, 1_400, 1_000, 3_000);
    // 20 s 44.1 kHz WAV so conversion stays in flight across observable frames while fast in debug.
    write_test_pcm_wav(&long_wav, 44_100, 1_200, 18_000, 2_000);

    let mut h = sized(1120.0, 760.0);
    drop_real_file(&mut h, &short_wav);
    drop_real_file(&mut h, &long_wav);
    wait_for(&mut h, "long_track.wav");

    // Enter TagAdjust via real pointer click.
    let tag_btn = h.get_by_role_and_label(Role::Button, "タグも整える").rect();
    click_rect_real_pointer(&mut h, tag_btn);
    assert_eq!(
        h.state().view.convert_mode,
        super::ConvertViewMode::TagAdjust
    );

    // Start conversion from TagAdjust via real pointer click on 「変換を開始」.
    let start_btn = h.get_by_label("変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        h.run_ok();
        if shows(&h, "変換を停止") {
            assert!(
                !shows(&h, "失敗"),
                "in-progress conversion from TagAdjust must never report a running track as 失敗"
            );
            assert_eq!(
                h.state().view.convert_mode,
                super::ConvertViewMode::ConvertFocus,
                "running conversion must switch back to ConvertFocus read-only summary"
            );
        }
        if shows(&h, "2 曲の変換が完了しました（全 2 ファイル）") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for TagAdjust-started conversion to finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Both output files must exist and 0-click silence comparison columns must appear immediately.
    assert!(dir.path().join("short_track.nomayeah.wav").is_file());
    assert!(dir.path().join("long_track.nomayeah.wav").is_file());
    assert_eq!(
        h.state().view.convert_mode,
        super::ConvertViewMode::ConvertFocus
    );
    assert!(
        h.query_by_role_and_label(Role::ColumnHeader, "冒頭無音列")
            .is_some(),
        "冒頭無音 column must appear immediately on completion without clicking 変換設定に戻る"
    );
    assert!(
        h.query_by_role_and_label(Role::ColumnHeader, "末尾無音列")
            .is_some(),
        "末尾無音 column must appear immediately on completion without clicking 変換設定に戻る"
    );
    assert!(shows(&h, "1400 → 500 ms"));
    assert!(shows(&h, "3000 → 1000 ms"));

    // Defense-in-depth: even if `show_convert_inspector` is ever rendered directly while
    // 1 track is Done and 1 track is Processing, it must report progress ("変換中…") and never "失敗".
    let mut sess = super::Session::default();
    sess.apply(Command::Add(vec![item("a.wav"), item("b.wav")], Vec::new()));
    let s = Settings::default();
    let req = match sess.apply(Command::ProcessAll(s.clone())).pop() {
        Some(Effect::Plan(req)) => req,
        other => panic!("expected Plan, got {other:?}"),
    };
    sess.apply(WorkerEvent::Planned(Ok(answer(&req))));
    let run_req = match sess.apply(Command::ProcessAll(s.clone())).pop() {
        Some(Effect::Run(run_req)) => run_req,
        other => panic!("expected Run, got {other:?}"),
    };
    let jobs: Vec<EntryId> = run_req.jobs.iter().map(|j| j.id).collect();
    sess.apply(WorkerEvent::ItemStarted(jobs[0]));
    sess.apply(WorkerEvent::ItemFinished(
        jobs[0],
        Ok(report("C:/out/a.nomayeah.wav")),
    ));
    sess.apply(WorkerEvent::ItemStarted(jobs[1]));
    let rows = sess.track_rows(&s);
    let playback = crate::session::playback::PlaybackSession::default();
    let mut insp_settings = s;
    let mut adv_open = false;
    let mut narrow_open = false;
    let mut insp_state = super::metadata_inspector::InspectorState::default();
    let previews = std::collections::HashMap::new();
    let mut actions = Vec::new();
    let mut installed = false;
    let mut h_mid = Harness::builder()
        .with_size(vec2(320.0, 560.0))
        .build_ui(|ui| {
            if !installed {
                super::theme::install(ui.ctx(), &super::theme::UiPreferences::default());
                installed = true;
            }
            super::convert_inspector::show_convert_inspector(
                ui,
                &sess,
                &rows,
                &mut insp_settings,
                &playback,
                super::Run::Running,
                true,
                &mut adv_open,
                &mut narrow_open,
                &mut insp_state,
                &previews,
                &mut actions,
            );
        });
    h_mid.run_ok();
    assert!(
        h_mid
            .query_all_by_label_contains("変換中…（完了 1 / 2 曲）")
            .next()
            .is_some(),
        "readonly TagAdjust inspector during mid-run must show progress count"
    );
    assert!(
        h_mid.query_all_by_label_contains("失敗").next().is_none(),
        "readonly TagAdjust inspector must never count Processing track as 失敗"
    );
}

#[test]
fn ux_v2_phase4_fix3_tag_cleanup_preset_stays_in_convert_and_never_touches_metadata_workspace() {
    // Must-fix 3: loading direct.wav in Tag Edit and convert.wav in Convert, then applying
    // 「タグ整理・C2PA 除去」 from Convert's 「管理…」 modal must keep Convert active, target
    // convert.wav, and leave direct.wav (both staged state and disk bytes) completely untouched.
    let dir = tempfile::tempdir().unwrap();
    let direct_wav = dir.path().join("direct.wav");
    let convert_wav = dir.path().join("convert.wav");
    let convert_wav_2 = dir.path().join("convert2.wav");
    write_test_pcm_wav_with_title_and_c2pa(&direct_wav, "  Direct Title  ", true);
    write_test_pcm_wav_with_title_and_c2pa(&convert_wav, "  Convert Title  ", true);
    write_test_pcm_wav_with_title_and_c2pa(&convert_wav_2, "  Second Convert  ", true);
    let direct_bytes_before = std::fs::read(&direct_wav).unwrap();

    let mut h = sized(1120.0, 760.0);

    // 1. Load direct.wav into Tag Edit workspace.
    let tag_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut h, tag_tab);
    drop_real_file(&mut h, &direct_wav);
    wait_for(&mut h, "direct.wav");
    assert_eq!(h.state().metadata.items.len(), 1);
    assert!(!h.state().metadata.items[0].is_dirty());
    let meta_rev_before = h.state().metadata.revision();

    // 2. Switch back to Convert and load convert.wav.
    let conv_tab = h.get_by_role_and_label(Role::Tab, "変換").rect();
    click_rect_real_pointer(&mut h, conv_tab);
    drop_real_file(&mut h, &convert_wav);
    wait_for(&mut h, "convert.wav");
    // Wait for background input metadata scan on convert.wav so resolved title is loaded.
    let scan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while h.state().session.files[0]
        .input_metadata
        .metadata()
        .is_none()
    {
        h.run_ok();
        assert!(std::time::Instant::now() < scan_deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // 3. Open 「管理…」 (プリセットの登録・管理) from Convert's left panel and apply 「タグ整理・C2PA 除去」.
    let manage_rect = h
        .get_by_role_and_label(Role::Button, "プリセットの登録・管理")
        .rect();
    click_rect_real_pointer(&mut h, manage_rect);
    h.run_ok();
    click_preset_modal_apply(&mut h, "タグ整理・C2PA 除去");
    h.run_ok();

    // 4. Must stay in Convert workspace (TagAdjust), apply cleanup to convert.wav, and never touch direct.wav.
    assert_eq!(
        h.state().view.mode,
        super::AppMode::Convert,
        "applying タグ整理・C2PA 除去 from Convert must NOT switch to Direct Edit Mode"
    );
    assert_eq!(
        h.state().view.convert_mode,
        super::ConvertViewMode::TagAdjust,
        "applying TagTemplate preset in Convert opens TagAdjust to show applied changes"
    );
    assert!(!h.state().settings.keep_c2pa);
    assert_eq!(
        h.state().settings.metadata_options.wav_tag_policy,
        crate::metadata::model::WavTagPolicy::Id3AndListInfoSync
    );
    let rows = h.state().session.track_rows(&h.state().settings);
    let resolved = h
        .state()
        .session
        .resolve_track(&rows[0], &h.state().settings);
    assert_eq!(
        resolved.title.value.as_deref(),
        Some("Convert Title"),
        "タグ整理・C2PA 除去 must trim whitespace on convert.wav in Convert workspace"
    );

    // Tag Edit workspace (direct.wav) must be 100% untouched.
    assert_eq!(h.state().metadata.revision(), meta_rev_before);
    assert!(
        !h.state().metadata.items[0].is_dirty(),
        "direct.wav in Tag Edit must have zero staged changes"
    );
    assert_eq!(
        h.state().metadata.items[0].draft.title.as_deref(),
        Some("  Direct Title  "),
        "direct.wav draft title must stay untouched"
    );
    assert_eq!(
        std::fs::read(&direct_wav).unwrap(),
        direct_bytes_before,
        "direct.wav bytes on disk must stay untouched"
    );

    // 5. Also verify scoped selection in Convert: selecting only convert2.wav applies cleanup only to convert2.wav.
    let back_rect = h
        .get_by_role_and_label(Role::Button, "変換設定に戻る")
        .rect();
    click_rect_real_pointer(&mut h, back_rect);
    h.state_mut().apply(Command::Undo); // revert prior rules
    h.run_ok();
    drop_real_file(&mut h, &convert_wav_2);
    wait_for(&mut h, "convert2.wav");
    while h.state().session.files[1]
        .input_metadata
        .metadata()
        .is_none()
    {
        h.run_ok();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let second_id = h.state().session.files[1].id;
    h.state_mut().apply(Command::SelectOnly(second_id));
    h.run_ok();
    let manage_rect2 = h
        .get_by_role_and_label(Role::Button, "プリセットの登録・管理")
        .rect();
    click_rect_real_pointer(&mut h, manage_rect2);
    click_preset_modal_apply(&mut h, "タグ整理・C2PA 除去");
    h.run_ok();
    let rows2 = h.state().session.track_rows(&h.state().settings);
    let r0 = h
        .state()
        .session
        .resolve_track(&rows2[0], &h.state().settings);
    let r1 = h
        .state()
        .session
        .resolve_track(&rows2[1], &h.state().settings);
    assert_eq!(r0.title.value.as_deref(), Some("  Convert Title  "));
    assert_eq!(r1.title.value.as_deref(), Some("Second Convert"));
    assert!(!h.state().metadata.items[0].is_dirty());
}

#[test]
fn ux_v2_phase4_fix3_c2pa_keep_setting_reflected_in_diagnostics_and_persists_on_save() {
    // Must-fix 4: exact review repro flow — edit title on C2PA WAV, uncheck C2PA removal in
    // save confirm, press Esc back to Tag Edit, open 「ファイルの診断」 -> must report that
    // C2PA will be KEPT (not auto-removed), and subsequent save actually preserves riff:C2PA.
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("c2pa_diag.wav");
    write_test_pcm_wav_with_title_and_c2pa(&wav, "Before Title", true);

    let mut h = sized(1120.0, 960.0);
    let tag_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut h, tag_tab);
    drop_real_file(&mut h, &wav);
    wait_for(&mut h, "c2pa_diag.wav");

    // Select the row via real pointer click on filename cell, then edit Title.
    let row_cell = h
        .query_all_by_role(Role::Cell)
        .find(|n| n.accesskit_node().label().as_deref() == Some("c2pa_diag.wav"))
        .expect("c2pa_diag.wav cell")
        .rect();
    click_rect_real_pointer(&mut h, row_cell);
    h.get_by_label("タイトル").click();
    h.run_ok();
    h.get_by_label("タイトル").type_text(" Edited");
    h.run_ok();

    // Open save confirmation and uncheck C2PA removal.
    let save_btn = h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").rect();
    click_rect_real_pointer(&mut h, save_btn);
    wait_for(
        &mut h,
        "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します",
    );
    assert!(
        shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"),
        "auto-expanded single-row detail must show plain-Japanese C2PA location"
    );
    assert!(!shows(&h, "C2PA 除去: riff:C2PA"));

    let c2pa_cb = h
        .get_by_role_and_label(Role::CheckBox, "上書き保存時に C2PA を除去する（既定 ON）")
        .rect();
    click_rect_real_pointer(&mut h, c2pa_cb);
    let replan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while shows(&h, "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します")
        || shows(&h, "WAV チャンク（riff:C2PA）")
        || !shows(&h, "上書き保存を実行")
    {
        h.run_ok();
        assert!(std::time::Instant::now() < replan_deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Press Esc back to Tag Edit and open 「ファイルの診断」.
    press(&mut h, Key::Escape);
    assert!(h.state().metadata.phase.is_idle());
    let diag_btn = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .as_deref()
                .is_some_and(|l| l.starts_with("ファイルの診断"))
        })
        .expect("ファイルの診断 disclosure button")
        .rect();
    click_rect_real_pointer(&mut h, diag_btn);
    h.run_ok();

    assert!(
        shows(
            &h,
            "注意: 1 曲の AI 来歴情報（C2PA）を上書き保存後も保持します"
        ),
        "diagnostics must reflect strip_c2pa=false and warn that C2PA will be kept"
    );
    assert!(
        !shows(&h, "上書き保存するときに自動で取り除きます"),
        "diagnostics must NOT claim auto-removal when strip_c2pa is OFF"
    );

    // Re-enter save confirm and execute overwrite save; verify riff:C2PA stays intact on disk.
    let save_btn2 = h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").rect();
    click_rect_real_pointer(&mut h, save_btn2);
    wait_for(&mut h, "上書き保存を実行");
    let exec_btn = h.get_by_label("上書き保存を実行").rect();
    click_rect_real_pointer(&mut h, exec_btn);
    wait_for(&mut h, "1 ファイルを上書き保存しました");

    let saved = crate::metadata::read_metadata(&wav).unwrap();
    assert!(
        saved
            .diagnostics
            .c2pa_locations
            .iter()
            .any(|l| l == "riff:C2PA"),
        "riff:C2PA must remain intact on disk"
    );
    assert_eq!(saved.metadata.title.as_deref(), Some("Before Title Edited"));
}

#[test]
fn ux_v2_phase4_fix3_delivery_master_chip_matches_preset_modal_settings_identically() {
    // Must-fix 5: selecting 「配信マスター」 (or 「軽量 OGG」) via the Left Panel quick
    // purpose chip MUST yield the exact same Settings (including wav_tag_policy, id3v2_version,
    // copy_metadata, etc.) as applying the built-in preset from 「管理…」.
    let mut h = sized(1120.0, 760.0);

    // Diverge detail settings first via the UI (WAV tag policy -> LIST/INFO only, keep C2PA ON).
    let adv_btn = h.get_by_role_and_label(Role::Button, "詳細設定…").rect();
    click_rect_real_pointer(&mut h, adv_btn);
    h.run_steps(3);
    h.state_mut().settings.metadata_options.wav_tag_policy =
        crate::metadata::model::WavTagPolicy::ListInfoOnly;
    h.state_mut().settings.metadata_options.id3v2_version =
        crate::metadata::model::Id3v2VersionPolicy::V23Utf16;
    h.state_mut().settings.keep_c2pa = true;
    h.run_ok();
    let close_adv = h
        .get_by_role_and_label(Role::Button, "詳細設定を閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_adv);
    h.run_ok();

    // 1. Click 「配信マスター」 chip via real pointer.
    let chip_rect = h.get_by_role_and_label(Role::Button, "配信マスター").rect();
    click_rect_real_pointer(&mut h, chip_rect);
    let from_chip = h.state().settings.clone();
    assert_eq!(
        from_chip.metadata_options.wav_tag_policy,
        crate::metadata::model::WavTagPolicy::Id3AndListInfoSync,
        "配信マスター chip must reset WAV tag policy to Id3AndListInfoSync"
    );
    assert_eq!(
        from_chip.metadata_options.id3v2_version,
        crate::metadata::model::Id3v2VersionPolicy::Preserve
    );

    // 2. Diverge again, then apply 「配信マスター」 from 「管理…」 modal via real pointer.
    h.state_mut().settings.metadata_options.wav_tag_policy =
        crate::metadata::model::WavTagPolicy::ListInfoOnly;
    h.state_mut().settings.metadata_options.id3v2_version =
        crate::metadata::model::Id3v2VersionPolicy::V23Utf16;
    h.state_mut().settings.keep_c2pa = true;
    h.run_ok();
    let manage_rect = h
        .get_by_role_and_label(Role::Button, "プリセットの登録・管理")
        .rect();
    click_rect_real_pointer(&mut h, manage_rect);
    click_preset_modal_apply(&mut h, "配信マスター");
    let from_modal = h.state().settings.clone();

    let assert_same_settings = |a: &Settings, b: &Settings, label: &str| {
        assert_eq!(a.formats, b.formats, "{label}: formats");
        assert_eq!(
            a.normalize_enabled, b.normalize_enabled,
            "{label}: normalize_enabled"
        );
        assert_eq!(a.head_ms, b.head_ms, "{label}: head_ms");
        assert_eq!(a.tail_ms, b.tail_ms, "{label}: tail_ms");
        assert_eq!(
            format!("{:?}", a.fade_out),
            format!("{:?}", b.fade_out),
            "{label}: fade_out"
        );
        assert_eq!(a.mp3_mode, b.mp3_mode, "{label}: mp3_mode");
        assert_eq!(a.mp3_kbps, b.mp3_kbps, "{label}: mp3_kbps");
        assert_eq!(
            a.mp3_vbr_quality, b.mp3_vbr_quality,
            "{label}: mp3_vbr_quality"
        );
        assert_eq!(a.ogg_quality, b.ogg_quality, "{label}: ogg_quality");
        assert_eq!(a.ogg_mono, b.ogg_mono, "{label}: ogg_mono");
        assert_eq!(a.append_suffix, b.append_suffix, "{label}: append_suffix");
        assert_eq!(a.copy_metadata, b.copy_metadata, "{label}: copy_metadata");
        assert_eq!(a.keep_c2pa, b.keep_c2pa, "{label}: keep_c2pa");
        assert_eq!(
            a.metadata_options, b.metadata_options,
            "{label}: metadata_options"
        );
        assert_eq!(a.output_dir, b.output_dir, "{label}: output_dir");
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "{label}: full Debug equality"
        );
    };
    assert_same_settings(&from_chip, &from_modal, "配信マスター chip vs 管理… preset");

    // 3. Same strict equivalence for 「軽量 OGG」.
    h.state_mut().settings.metadata_options.wav_tag_policy =
        crate::metadata::model::WavTagPolicy::ListInfoOnly;
    h.state_mut().settings.copy_metadata = true;
    h.run_ok();
    let ogg_chip = h.get_by_role_and_label(Role::Button, "軽量 OGG").rect();
    click_rect_real_pointer(&mut h, ogg_chip);
    let ogg_from_chip = h.state().settings.clone();

    h.state_mut().settings.metadata_options.wav_tag_policy =
        crate::metadata::model::WavTagPolicy::ListInfoOnly;
    h.state_mut().settings.copy_metadata = true;
    h.run_ok();
    let manage_rect2 = h
        .get_by_role_and_label(Role::Button, "プリセットの登録・管理")
        .rect();
    click_rect_real_pointer(&mut h, manage_rect2);
    click_preset_modal_apply(&mut h, "軽量 OGG");
    let ogg_from_modal = h.state().settings.clone();

    assert_same_settings(
        &ogg_from_chip,
        &ogg_from_modal,
        "軽量 OGG chip vs 管理… preset",
    );
}

#[test]
fn ux_v2_phase4_fix3_short_empty_state_renders_live_diagram_across_all_narrow_viewports() {
    // Must-fix 6: all 4 formerly exempted short viewports (V2, V3, V4, V8) must visibly render
    // the live before->after silence diagram and update it when settings change via UI.
    for (name, phys_w, phys_h, ppp) in [
        ("V2", 720.0_f32, 560.0_f32, 1.15_f32),
        ("V3", 720.0_f32, 560.0_f32, 1.30_f32),
        ("V4", 720.0_f32, 560.0_f32, 1.50_f32),
        ("V8", 1120.0_f32, 760.0_f32, 1.50_f32),
    ] {
        let mut h = Harness::builder()
            .with_size(vec2(phys_w / ppp, phys_h / ppp))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| {
                let mut app = super::App::new(cc);
                app.view.prefs.theme = super::theme::ThemeMode::Paper;
                app.view.prefs.zoom_factor = 1.0;
                super::theme::apply_preferences(&cc.egui_ctx, &app.view.prefs);
                app
            });
        h.run_ok();

        let screen = h.ctx.content_rect();
        let diag = h
            .query_all_by_role(Role::Image)
            .find(|n| {
                !n.accesskit_node().is_hidden()
                    && n.accesskit_node().has_bounds()
                    && n.accesskit_node()
                        .label()
                        .as_deref()
                        .is_some_and(|l| l.contains("仕上がりイメージ"))
            })
            .unwrap_or_else(|| panic!("{name}: empty-state live silence diagram must be rendered"));
        assert!(
            screen.intersects(diag.rect()),
            "{name}: diagram rect {:?} must intersect viewport {:?}",
            diag.rect(),
            screen
        );
        assert!(
            diag.accesskit_node()
                .label()
                .as_deref()
                .is_some_and(|l| l.contains("冒頭 500 ミリ秒、末尾 1000 ミリ秒")),
            "{name}: diagram must reflect initial 500/1000 ms settings"
        );

        // Open narrow settings drawer via real pointer, pick 短め 250/500, close, verify live update.
        let open_btn = h
            .get_by_role_and_label(Role::Button, "無音・詳細を設定…")
            .rect();
        click_rect_real_pointer(&mut h, open_btn);
        h.run_steps(4);
        h.get_by_role_and_label(Role::Button, "短め 250/500")
            .scroll_to_me();
        h.run_ok();
        let short_chip = h.get_by_role_and_label(Role::Button, "短め 250/500").rect();
        click_rect_real_pointer(&mut h, short_chip);
        let close_btn = h
            .get_by_role_and_label(Role::Button, "変換設定を閉じる")
            .rect();
        click_rect_real_pointer(&mut h, close_btn);
        h.run_ok();

        assert!(
            h.query_all_by_role(Role::Image).any(|n| {
                !n.accesskit_node().is_hidden()
                    && n.accesskit_node()
                        .label()
                        .as_deref()
                        .is_some_and(|l| l.contains("冒頭 250 ミリ秒、末尾 500 ミリ秒"))
            }),
            "{name}: compact empty diagram must live-update to 250/500 ms"
        );
    }
}

#[test]
fn ux_v2_phase4_fix3_output_example_reflects_naming_template_and_matches_real_output() {
    // Should-fix 1: exact review repro — drop 07_opening.wav, extract %track%_%title% via
    // Filename-to-Tag, set output filename template `$num(%track%,2) - %title%`, verify left
    // panel example displays `07 - opening.nomayeah.wav`, and real conversion writes that file.
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("07_opening.wav");
    write_test_pcm_wav(&wav, 16_000, 500, 1_000, 1_000);

    let mut h = sized(1120.0, 760.0);
    drop_real_file(&mut h, &wav);
    wait_for(&mut h, "07_opening.wav");
    assert!(shows(&h, "07_opening.nomayeah.wav"));

    // Enter TagAdjust -> Filename-to-Tag (%track%_%title%) -> Apply.
    let tag_btn = h.get_by_role_and_label(Role::Button, "タグも整える").rect();
    click_rect_real_pointer(&mut h, tag_btn);
    let fn2tag = h
        .get_by_role_and_label(Role::Button, "ファイル名からタグ…")
        .rect();
    click_rect_real_pointer(&mut h, fn2tag);
    h.state_mut().view.convert_tools.fn2tag_pattern = "%track%_%title%".to_owned();
    h.run_ok();
    let apply_btn = h
        .get_by_role_and_label(Role::Button, "プレビューを適用")
        .rect();
    click_rect_real_pointer(&mut h, apply_btn);

    // Open 「タグから出力ファイル名…」 via 「ほかのツール…」 menu and apply `$num(%track%,2) - %title%`.
    let more_tools = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .as_deref()
                .is_some_and(|l| l.contains("ほかのツール") || l.contains("ツール"))
        })
        .expect("other tools menu")
        .rect();
    click_rect_real_pointer(&mut h, more_tools);
    let tag2fn_item = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node()
                .label()
                .as_deref()
                .is_some_and(|l| l.starts_with("出力ファイル名"))
        })
        .expect("出力ファイル名 menu item")
        .rect();
    click_rect_real_pointer(&mut h, tag2fn_item);
    h.state_mut().view.convert_tools.tag2fn_pattern = "$num(%track%,2) - %title%".to_owned();
    h.run_ok();
    let apply_tpl = h
        .get_by_role_and_label(Role::Button, "プレビューを適用")
        .rect();
    click_rect_real_pointer(&mut h, apply_tpl);

    // Return to ConvertFocus and verify left-panel example matches the planned output filename.
    let back_btn = h
        .get_by_role_and_label(Role::Button, "変換設定に戻る")
        .rect();
    click_rect_real_pointer(&mut h, back_btn);
    assert!(
        shows(&h, "07 - opening.nomayeah.wav"),
        "left-panel output example must reflect active naming template"
    );
    assert!(
        !shows(&h, "出力名の例: 07_opening.nomayeah.wav"),
        "left-panel output example must not ignore the naming template"
    );

    // Run real conversion and verify the exact written file matches the shown example.
    let start_btn = h.get_by_label("変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);
    wait_for(&mut h, "1 ファイルを変換しました");
    assert!(
        dir.path().join("07 - opening.nomayeah.wav").is_file(),
        "real output file must match the displayed example name"
    );
}

#[test]
fn ux_v2_phase4_fix3_narrow_tag_adjust_button_immediately_opens_editor_drawer() {
    // Should-fix 2: on narrow viewports (720×560@100% and 720×560@150%), pressing 「タグも整える」
    // once MUST immediately open the foreground 「タグ調整」 editor drawer without requiring a
    // second click on 「編集」.
    for (name, phys_w, phys_h, ppp) in [
        ("V1-720x560@100", 720.0_f32, 560.0_f32, 1.0_f32),
        ("V4-720x560@150", 720.0_f32, 560.0_f32, 1.5_f32),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("narrow_demo.wav");
        write_test_pcm_wav(&wav, 16_000, 500, 1_000, 1_000);

        let mut h = Harness::builder()
            .with_size(vec2(phys_w / ppp, phys_h / ppp))
            .with_pixels_per_point(ppp)
            .build_eframe(|cc| {
                let mut app = super::App::new(cc);
                app.view.prefs.theme = super::theme::ThemeMode::Ink;
                app.view.prefs.zoom_factor = 1.0;
                super::theme::apply_preferences(&cc.egui_ctx, &app.view.prefs);
                app
            });
        h.run_ok();
        drop_real_file(&mut h, &wav);
        wait_for(&mut h, "narrow_demo.wav");

        let tag_btn = h.get_by_role_and_label(Role::Button, "タグも整える").rect();
        click_rect_real_pointer(&mut h, tag_btn);
        h.run_steps(4);

        assert_eq!(
            h.state().view.convert_mode,
            super::ConvertViewMode::TagAdjust,
            "{name}: must enter TagAdjust"
        );
        assert!(
            h.state().view.convert_narrow_inspector_open,
            "{name}: pressing タグも整える once must immediately open narrow editor drawer"
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "タグ調整を閉じる")
                .is_some(),
            "{name}: foreground タグ調整 drawer must be visibly open"
        );
        assert!(
            h.query_by_label("タイトル").is_some(),
            "{name}: tag editor fields must be immediately visible without pressing 編集"
        );

        let close_btn = h
            .get_by_role_and_label(Role::Button, "タグ調整を閉じる")
            .rect();
        click_rect_real_pointer(&mut h, close_btn);
        h.run_ok();
        assert!(!h.state().view.convert_narrow_inspector_open);
    }
}

// --- UX Redesign v2 Phase 4 Fix 4 (Gate E1 Real-Flow Regressions) ------------

fn painted_rect_matches_fill(h: &App<'_>, target: egui::Rect, fill: egui::Color32) -> bool {
    fn walk(shape: &egui::Shape, target: egui::Rect, fill: egui::Color32) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, target, fill)),
            egui::Shape::Rect(r) => {
                r.fill == fill
                    && (r.rect.left() - target.left()).abs() <= 2.5
                    && (r.rect.right() - target.right()).abs() <= 2.5
                    && (r.rect.top() - target.top()).abs() <= 2.5
                    && (r.rect.bottom() - target.bottom()).abs() <= 2.5
            }
            _ => false,
        }
    }
    h.output()
        .shapes
        .iter()
        .any(|c| walk(&c.shape, target, fill))
}

/// Collects every visible `Role::Button` currently painted with active primary (`p.signal`)
/// or danger (`p.danger`) fill, along with `(label, is_danger, is_disabled)`.
fn active_accent_buttons(h: &App<'_>) -> Vec<(String, bool, bool)> {
    let p = super::theme::palette(&h.ctx);
    h.query_all_by_role(Role::Button)
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .filter_map(|n| {
            let ak = n.accesskit_node();
            let rect = n.rect();
            let is_primary = painted_rect_matches_fill(h, rect, p.signal);
            let is_danger = painted_rect_matches_fill(h, rect, p.danger);
            (is_primary || is_danger)
                .then(|| (ak.label().unwrap_or_default(), is_danger, ak.is_disabled()))
        })
        .collect()
}

fn assert_single_enabled_primary(
    h: &App<'_>,
    expected_label: &str,
    expect_danger: bool,
    context: &str,
) {
    let found = active_accent_buttons(h);
    assert_eq!(
        found,
        vec![(expected_label.to_owned(), expect_danger, false)],
        "{context}: expected strictly one enabled primary/danger button `{expected_label}` (danger={expect_danger}), got {found:?}"
    );
}

fn build_themed_app(
    phys_w: f32,
    phys_h: f32,
    ppp: f32,
    theme: super::theme::ThemeMode,
) -> App<'static> {
    Harness::builder()
        .with_size(vec2(phys_w / ppp, phys_h / ppp))
        .with_pixels_per_point(ppp)
        .build_eframe(move |cc| {
            let mut app = super::App::new(cc);
            app.view.prefs.theme = theme;
            app.view.prefs.zoom_factor = 1.0;
            super::theme::apply_preferences(&cc.egui_ctx, &app.view.prefs);
            app
        })
}

#[test]
fn ux_v2_phase4_fix4_all_five_phases_have_single_enabled_primary_button() {
    // Gate E1 Task 3 + Medium stumble: across all 5 phases (startup, file added, converting,
    // completed, and all-failed error) via real WAVs, real pointer clicks, and the real worker,
    // strictly one enabled primary/danger button exists on screen at every step.
    for (theme_tag, theme) in [
        ("Ink", super::theme::ThemeMode::Ink),
        ("Paper", super::theme::ThemeMode::Paper),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut h = build_themed_app(1120.0, 760.0, 1.0, theme);
        h.run_ok();

        // Phase 1: Startup empty state -> 「WAV ファイルを選ぶ」 is the sole enabled Primary button.
        assert_single_enabled_primary(
            &h,
            "WAV ファイルを選ぶ",
            false,
            &format!("{theme_tag} Phase 1 startup"),
        );
        assert!(is_disabled(&h, "変換を開始"));
        assert!(shows(&h, "WAV ファイルを追加すると変換できます"));

        // Phase 2: Real WAVs dropped -> 「変換を開始」 is the sole enabled Primary button.
        // Use 4× 8-second WAVs encoded to OGG so Phase 3 (Running) is genuinely observable on worker.
        let mut wavs = Vec::new();
        for idx in 1..=4 {
            let wav = dir.path().join(format!("track_{idx:02}.wav"));
            write_test_pcm_wav(&wav, 44_100, 400, 7_000, 600);
            drop_real_file(&mut h, &wav);
            wavs.push(wav);
        }
        wait_for(&mut h, "track_04.wav");
        assert_single_enabled_primary(
            &h,
            "変換を開始",
            false,
            &format!("{theme_tag} Phase 2 after file add"),
        );

        // Switch to OGG (select OGG first, then uncheck WAV) so real encoding takes enough time
        // to observe Phase 3 (Running) deterministically without injecting state.
        let ogg_rect = h.get_by_role_and_label(Role::CheckBox, "OGG").rect();
        click_rect_real_pointer(&mut h, ogg_rect);
        let wav_rect = h.get_by_role_and_label(Role::CheckBox, "WAV").rect();
        click_rect_real_pointer(&mut h, wav_rect);

        // Phase 3: Click 「変換を開始」 via real pointer and observe genuine Run::Running state.
        let start_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
        let center = start_rect.center();
        h.hover_at(center);
        h.event(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
        h.event(egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_running = false;
        while std::time::Instant::now() < deadline {
            h.step();
            if h.state().run() == super::Run::Running {
                assert_single_enabled_primary(
                    &h,
                    "変換を停止",
                    true,
                    &format!("{theme_tag} Phase 3 converting"),
                );
                saw_running = true;
                break;
            }
            if h.state().session.last_summary.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            saw_running,
            "{theme_tag}: must observe genuine Run::Running phase on real worker"
        );

        // Phase 4: Wait for completion -> 「出力先フォルダーを開く」 is the sole enabled Primary button.
        wait_for(&mut h, "4 ファイルを変換しました");
        assert_single_enabled_primary(
            &h,
            "出力先フォルダーを開く",
            false,
            &format!("{theme_tag} Phase 4 completed"),
        );
        assert!(dir.path().join("track_01.nomayeah.ogg").is_file());

        // Reset via 「新しい曲を変換」 -> back to Phase 1 cleanly.
        let reset_rect = h
            .get_by_role_and_label(Role::Button, "新しい曲を変換")
            .rect();
        click_rect_real_pointer(&mut h, reset_rect);
        assert!(h.state().session.files.is_empty());
        assert_single_enabled_primary(
            &h,
            "WAV ファイルを選ぶ",
            false,
            &format!("{theme_tag} after reset to startup"),
        );

        // Phase 5: Real all-failed conversion with corrupt WAV (unsupported WAV format tag 0x0007).
        let corrupt = dir.path().join("corrupt.wav");
        let mut bad_wav = Vec::new();
        bad_wav.extend_from_slice(b"RIFF");
        bad_wav.extend_from_slice(&44u32.to_le_bytes());
        bad_wav.extend_from_slice(b"WAVE");
        bad_wav.extend_from_slice(b"fmt ");
        bad_wav.extend_from_slice(&16u32.to_le_bytes());
        bad_wav.extend_from_slice(&7u16.to_le_bytes()); // mu-law (unsupported format)
        bad_wav.extend_from_slice(&1u16.to_le_bytes());
        bad_wav.extend_from_slice(&44_100u32.to_le_bytes());
        bad_wav.extend_from_slice(&44_100u32.to_le_bytes());
        bad_wav.extend_from_slice(&1u16.to_le_bytes());
        bad_wav.extend_from_slice(&8u16.to_le_bytes());
        bad_wav.extend_from_slice(b"data");
        bad_wav.extend_from_slice(&8u32.to_le_bytes());
        bad_wav.extend_from_slice(&[0u8; 8]);
        std::fs::write(&corrupt, &bad_wav).unwrap();

        drop_real_file(&mut h, &corrupt);
        wait_for(&mut h, "corrupt.wav");
        let start2 = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
        click_rect_real_pointer(&mut h, start2);
        wait_for(&mut h, "1 件すべて失敗しました");

        assert_single_enabled_primary(
            &h,
            "新しい曲を変換",
            false,
            &format!("{theme_tag} Phase 5 all-failed non-retryable"),
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "変換を開始")
                .is_none(),
            "{theme_tag}: disabled 変換を開始 must not remain in CTA slot after all-failed error"
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "同じ曲をもう一度変換対象にする")
                .is_none(),
            "{theme_tag}: contradictory requeue-all banner button must be hidden on all-failed error"
        );
        assert!(!shows(&h, "WAV ファイルを追加すると変換できます"));

        // Clicking primary 「新しい曲を変換」 recovers straight back to startup empty state.
        let recover_rect = h
            .get_by_role_and_label(Role::Button, "新しい曲を変換")
            .rect();
        click_rect_real_pointer(&mut h, recover_rect);
        assert!(h.state().session.files.is_empty());
        assert_single_enabled_primary(
            &h,
            "WAV ファイルを選ぶ",
            false,
            &format!("{theme_tag} recovered from all-failed"),
        );
    }
}

#[test]
fn ux_v2_phase4_fix4_real_start_failure_missing_wav_shows_primary_recovery_and_accurate_footer() {
    // Gate E1 repro (05f_missing_file_error.png): drop real WAV, remove it from disk,
    // click 「変換を開始」 via real pointer -> start fails, footer matches failed list (NEVER
    // prompts to add WAV), primary CTA is enabled 「新しい曲を変換」, and clicking it clears
    // both the failed list and the start-failure notice band.
    for (tag, phys_w, phys_h, ppp, expected_footer) in [
        (
            "V6",
            1120.0_f32,
            760.0_f32,
            1.0_f32,
            "変換を開始できませんでした（1 曲）",
        ),
        ("V4", 720.0_f32, 560.0_f32, 1.5_f32, "1 件開始失敗"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("disappeared.wav");
        write_test_pcm_wav(&wav, 16_000, 300, 500, 400);

        let mut h = build_themed_app(phys_w, phys_h, ppp, super::theme::ThemeMode::Ink);
        h.run_ok();
        drop_real_file(&mut h, &wav);
        wait_for(&mut h, "disappeared.wav");

        // Remove the real file from disk before starting conversion.
        std::fs::remove_file(&wav).unwrap();

        let start_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
        click_rect_real_pointer(&mut h, start_rect);
        wait_for(&mut h, "変換を開始できませんでした。");

        assert_eq!(h.state().session.files.len(), 1);
        assert!(
            shows(&h, expected_footer),
            "{tag}: expected accurate failure footer `{expected_footer}`"
        );
        assert!(
            !shows(&h, "WAV ファイルを追加すると変換できます")
                && !shows(&h, "WAV を追加してください"),
            "{tag}: footer must NOT prompt adding WAV while failed track remains in list"
        );
        assert_single_enabled_primary(
            &h,
            "新しい曲を変換",
            false,
            &format!("{tag} missing-file start failure"),
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "変換を開始")
                .is_none(),
            "{tag}: disabled 変換を開始 must not occupy primary CTA on start failure"
        );

        // Clicking 「新しい曲を変換」 recovers cleanly to startup and clears the notice band.
        let recover = h
            .get_by_role_and_label(Role::Button, "新しい曲を変換")
            .rect();
        click_rect_real_pointer(&mut h, recover);
        assert!(h.state().session.files.is_empty());
        assert!(
            !shows(&h, "変換を開始できませんでした。"),
            "{tag}: start-failure notice must clear on reset"
        );
        assert_single_enabled_primary(
            &h,
            "WAV ファイルを選ぶ",
            false,
            &format!("{tag} recovered from missing-file start failure"),
        );
    }

    // Selection-only error (dropping a non-WAV file onto startup) also keeps footer accurate
    // and presents enabled primary 「新しい曲を変換」 instead of disabled 「変換を開始」.
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("notes.txt");
    std::fs::write(&txt, b"not wav").unwrap();
    let mut h = build_themed_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    h.run_ok();
    drop_real_file(&mut h, &txt);
    wait_for(&mut h, "notes.txt");
    assert!(shows(&h, "変換できる WAV がありません（1 件失敗）"));
    assert!(!shows(&h, "WAV ファイルを追加すると変換できます"));
    assert_single_enabled_primary(&h, "新しい曲を変換", false, "selection-only error");
}

#[cfg(windows)]
#[test]
fn ux_v2_phase4_fix4_real_start_failure_locked_wav_offers_retry_primary_and_recovers_on_unlock() {
    // Gate E1 repro (05h_locked_retryable_error.png): drop real WAV, hold an exclusive
    // Windows share lock (simulating a DAW), click 「変換を開始」 -> fails with retryable
    // FileLocked ("ほかのアプリがファイルを使っています。"), footer accurately reports
    // start failure, primary CTA is enabled 「失敗した曲だけ再変換」; releasing the lock and
    // clicking that primary CTA completes conversion and writes the real output WAV.
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("locked.wav");
    write_test_pcm_wav(&wav, 16_000, 300, 600, 400);

    let mut h = build_themed_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    h.run_ok();
    drop_real_file(&mut h, &wav);
    wait_for(&mut h, "locked.wav");

    // Hold exclusive share_mode(0) lock on the WAV while clicking 「変換を開始」.
    let lock_handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&wav)
        .expect("acquire exclusive Windows lock on locked.wav");

    let start_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_rect);
    wait_for(&mut h, "ほかのアプリがファイルを使っています。");

    assert!(shows(
        &h,
        "変換を開始できませんでした。ほかのアプリがファイルを使っています。"
    ));
    assert!(shows(
        &h,
        "失敗: ほかのアプリがファイルを使っています。「失敗した曲だけ再変換」からやり直せます。"
    ));
    assert!(shows(
        &h,
        "変換を開始できませんでした（1 曲、再試行できます）"
    ));
    assert!(!shows(&h, "WAV ファイルを追加すると変換できます"));
    assert!(!shows(&h, "この場所や名前は使えません"));

    assert_single_enabled_primary(
        &h,
        "失敗した曲だけ再変換",
        false,
        "locked WAV start failure",
    );
    assert!(
        h.query_by_role_and_label(Role::Button, "新しい曲を変換")
            .is_some(),
        "secondary 新しい曲を変換 must also be available on retryable start failure"
    );

    // Release the exclusive lock and click the primary 「失敗した曲だけ再変換」 button.
    drop(lock_handle);
    let retry_rect = h
        .get_by_role_and_label(Role::Button, "失敗した曲だけ再変換")
        .rect();
    click_rect_real_pointer(&mut h, retry_rect);
    wait_for(&mut h, "1 ファイルを変換しました");

    assert!(
        dir.path().join("locked.nomayeah.wav").is_file(),
        "retrying after unlock must produce real normalized output WAV"
    );
    assert!(!shows(&h, "変換を開始できませんでした。"));
    assert_single_enabled_primary(
        &h,
        "出力先フォルダーを開く",
        false,
        "after unlock + retry recovery",
    );
}

#[test]
fn ux_v2_phase4_fix4_sole_format_uncheck_shows_inline_feedback_and_clears_on_other_selection() {
    // Gate E1 repro (09a_uncheck_sole_wav.png): attempting to uncheck the sole selected format
    // immediately displays inline feedback instead of reacting silently, keeps V6 left panel
    // scrollbar-free, and clears automatically once another format is selected.
    const HINT: &str = "1 つ以上必要です。先にほかの形式を選んでください。";

    // 1. Wide (V6 1120x760 @ 100%)
    let mut h = build_themed_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    h.run_ok();
    assert!(
        !shows(&h, HINT),
        "hint must not appear before clicking sole WAV"
    );

    let wav_rect = h.get_by_role_and_label(Role::CheckBox, "WAV").rect();
    click_rect_real_pointer(&mut h, wav_rect);
    assert!(
        h.state().settings.formats.contains(OutputFormatKind::Wav)
            && h.state().settings.formats.is_single(),
        "WAV must stay selected as sole format"
    );
    assert!(
        shows(&h, HINT),
        "clicking sole selected WAV must immediately show inline feedback"
    );
    // Left panel at V6 must still fit without introducing a vertical scrollbar.
    let left_scrollbars: Vec<_> = h
        .query_all_by_role(Role::ScrollBar)
        .filter(|n| {
            !n.accesskit_node().is_hidden()
                && n.accesskit_node().has_bounds()
                && n.rect().right() <= super::SETTINGS_PANEL_WIDTH + 2.0
        })
        .collect();
    assert!(
        left_scrollbars.is_empty(),
        "V6 left settings panel must remain scrollbar-free even with format guard hint visible: {left_scrollbars:?}"
    );

    // Selecting FLAC clears the hint, then unchecking WAV succeeds cleanly.
    let flac_rect = h.get_by_role_and_label(Role::CheckBox, "FLAC").rect();
    click_rect_real_pointer(&mut h, flac_rect);
    assert!(
        !shows(&h, HINT),
        "hint must clear immediately once a second format is selected"
    );
    let wav_rect2 = h.get_by_role_and_label(Role::CheckBox, "WAV").rect();
    click_rect_real_pointer(&mut h, wav_rect2);
    assert_eq!(
        h.state().settings.formats,
        crate::session::FormatSet::only(OutputFormatKind::Flac)
    );
    assert!(!shows(&h, HINT));

    // Clicking sole FLAC triggers the same immediate feedback.
    let flac_rect2 = h.get_by_role_and_label(Role::CheckBox, "FLAC").rect();
    click_rect_real_pointer(&mut h, flac_rect2);
    assert!(shows(&h, HINT));

    // 2. Narrow top bar (V1 720x560 @ 100%)
    let mut hn = build_themed_app(720.0, 560.0, 1.0, super::theme::ThemeMode::Paper);
    hn.run_ok();
    assert!(!shows(&hn, HINT));
    let n_wav = hn.get_by_role_and_label(Role::CheckBox, "WAV").rect();
    click_rect_real_pointer(&mut hn, n_wav);
    assert!(
        shows(&hn, HINT),
        "narrow top bar must also show immediate inline feedback when clicking sole WAV"
    );
    let n_flac = hn.get_by_role_and_label(Role::CheckBox, "FLAC").rect();
    click_rect_real_pointer(&mut hn, n_flac);
    assert!(!shows(&hn, HINT));
    let n_wav2 = hn.get_by_role_and_label(Role::CheckBox, "WAV").rect();
    click_rect_real_pointer(&mut hn, n_wav2);
    assert_eq!(
        hn.state().settings.formats,
        crate::session::FormatSet::only(OutputFormatKind::Flac)
    );
}

#[test]
fn ux_v2_phase4_fix4_detail_drawer_on_empty_state_reflows_without_clipping_and_dims_tight_viewports(
) {
    // Gate E1 repro (07b_advanced_settings.png): opening 「詳細設定」 on the empty startup screen
    // reflows the center empty canvas into the exposed middle region on V6/V9/V10 so no heading,
    // diagram, drop box, or guide text is sliced behind the drawer; on tighter viewports (V5/V4),
    // paints the semantic scrim over the occluded empty background.
    fn collect_text_rects(h: &App<'_>) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => {
                    for s in shapes {
                        walk(s, out);
                    }
                }
                egui::Shape::Text(t) => {
                    out.push((
                        t.galley.text().to_owned(),
                        t.galley.rect.translate(t.pos.to_vec2()),
                    ));
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for c in &h.output().shapes {
            walk(&c.shape, &mut out);
        }
        out
    }

    for (tag, phys_w, phys_h, ppp) in [
        ("V6", 1120.0_f32, 760.0_f32, 1.0_f32),
        ("V9", 1920.0_f32, 1080.0_f32, 1.0_f32),
        ("V10", 1920.0_f32, 1080.0_f32, 1.5_f32),
    ] {
        for theme in [super::theme::ThemeMode::Ink, super::theme::ThemeMode::Paper] {
            let mut h = build_themed_app(phys_w, phys_h, ppp, theme);
            h.run_ok();

            let adv_btn = h.get_by_role_and_label(Role::Button, "詳細設定…").rect();
            click_rect_real_pointer(&mut h, adv_btn);
            h.run_steps(3);
            assert!(h.state().view.advanced_open);

            let win_w = h.ctx.content_rect().width();
            let drawer_left = (win_w - super::INSPECTOR_WIDTH).floor();
            let left_w = super::SETTINGS_PANEL_WIDTH;

            let texts = collect_text_rects(&h);
            for expected_snippet in [
                "WAV の前後の無音をそろえて",
                "ここに WAV ファイルをドロップ",
                "WAV ファイルを選ぶ",
                "元のファイルは変更しません",
                "上部の「タグ編集」を使います",
            ] {
                let matching: Vec<_> = texts
                    .iter()
                    .filter(|(txt, r)| txt.contains(expected_snippet) && r.left() >= left_w)
                    .collect();
                assert!(
                    !matching.is_empty(),
                    "{tag}/{theme:?}: expected empty-state text `{expected_snippet}` in center pane"
                );
                for (txt, rect) in matching {
                    assert!(
                        rect.right() <= drawer_left + 0.5,
                        "{tag}/{theme:?}: empty-state text `{txt}` clipped under detail drawer (right={:.1} > drawer_left={drawer_left:.1})",
                        rect.right()
                    );
                }
            }

            let pick_rect = h
                .get_by_role_and_label(Role::Button, "WAV ファイルを選ぶ")
                .rect();
            assert!(
                pick_rect.left() >= left_w && pick_rect.right() <= drawer_left + 0.5,
                "{tag}/{theme:?}: WAV ファイルを選ぶ must sit completely left of drawer: {pick_rect:?}"
            );
            let diag_rect = h
                .query_all_by_role(Role::Image)
                .find(|n| {
                    n.accesskit_node()
                        .label()
                        .as_deref()
                        .is_some_and(|l| l.contains("仕上がりイメージ"))
                })
                .expect("empty diagram")
                .rect();
            assert!(
                diag_rect.left() >= left_w && diag_rect.right() <= drawer_left + 0.5,
                "{tag}/{theme:?}: before/after diagram must fit completely left of drawer: {diag_rect:?}"
            );
        }
    }

    // Tight viewports (V5 wide 900x760 and V4 narrow 720x560@150%) paint the semantic scrim
    // over the occluded empty background behind the foreground drawer.
    fn has_scrim_fill(h: &App<'_>) -> bool {
        let scrim = super::theme::palette(&h.ctx).scrim;
        fn walk(shape: &egui::Shape, scrim: egui::Color32) -> bool {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, scrim)),
                egui::Shape::Rect(r) => r.fill == scrim && r.rect.width() >= 200.0,
                _ => false,
            }
        }
        h.output().shapes.iter().any(|c| walk(&c.shape, scrim))
    }

    // V5 (900x760 @ 100%): exposed width 259 pt < 328 pt -> dimmed scrim over empty canvas
    let mut hv5 = build_themed_app(900.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    hv5.run_ok();
    let adv_v5 = hv5.get_by_role_and_label(Role::Button, "詳細設定…").rect();
    click_rect_real_pointer(&mut hv5, adv_v5);
    hv5.run_steps(3);
    assert!(
        has_scrim_fill(&hv5),
        "V5 empty + Detail Settings drawer must paint scrim over occluded empty canvas"
    );

    // V4 (720x560 @ 150%): narrow drawer overlays empty canvas -> dimmed scrim
    let mut hv4 = build_themed_app(720.0, 560.0, 1.5, super::theme::ThemeMode::Paper);
    hv4.run_ok();
    let open_v4 = hv4
        .get_by_role_and_label(Role::Button, "無音・詳細を設定…")
        .rect();
    click_rect_real_pointer(&mut hv4, open_v4);
    hv4.run_steps(3);
    assert!(
        has_scrim_fill(&hv4),
        "V4 empty + narrow settings drawer must paint scrim over occluded empty canvas"
    );
}

// --- UX Redesign v2 Phase 4 Fix 5 (Gate E1 r2 Stumble Regressions) ------------

fn has_painted_color_in_y_band(h: &App<'_>, y_min: f32, y_max: f32, color: egui::Color32) -> bool {
    fn walk(shape: &egui::Shape, y_min: f32, y_max: f32, color: egui::Color32) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, y_min, y_max, color)),
            egui::Shape::LineSegment { points, stroke } => {
                stroke.color == color && points.iter().any(|pt| pt.y >= y_min && pt.y <= y_max)
            }
            egui::Shape::Path(path) => {
                path.stroke.color == egui::epaint::ColorMode::Solid(color)
                    && path.points.iter().any(|pt| pt.y >= y_min && pt.y <= y_max)
            }
            egui::Shape::Rect(r) => {
                (r.fill == color || r.stroke.color == color)
                    && r.rect.bottom() >= y_min
                    && r.rect.top() <= y_max
            }
            egui::Shape::Text(t) => {
                t.pos.y >= y_min
                    && t.pos.y <= y_max
                    && (t.override_text_color == Some(color)
                        || t.galley
                            .job
                            .sections
                            .iter()
                            .any(|s| s.format.color == color))
            }
            _ => false,
        }
    }
    h.output()
        .shapes
        .iter()
        .any(|c| walk(&c.shape, y_min, y_max, color))
}

#[test]
fn ux_v2_phase4_fix5_output_dir_start_failure_uses_danger_tone_accurate_row_and_recovers_on_retry()
{
    // Gate E1 r2 Obs #1: When custom output_dir becomes invalid (replaced by a file) before
    // starting, top notice must use red Danger semantics (matching red footer/row), row Output
    // column must display `失敗` instead of blank, row sub-reason must point to the output folder
    // rather than blaming the input WAV, and primary CTA must offer `失敗した曲だけ再変換` so
    // resetting/changing the output folder recovers cleanly.
    for (theme_tag, theme) in [
        ("Ink", super::theme::ThemeMode::Ink),
        ("Paper", super::theme::ThemeMode::Paper),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("sample.wav");
        write_test_pcm_wav(&wav, 44_100, 200, 300, 200);
        let out_target = dir.path().join("out_target");
        std::fs::create_dir(&out_target).unwrap();

        let mut h = build_themed_app(1120.0, 760.0, 1.0, theme);
        h.run_ok();
        drop_real_file(&mut h, &wav);
        wait_for(&mut h, "sample.wav");

        // Configure custom output folder via the real UI helper, then replace it with a file.
        h.state_mut().apply_output_dir(Some(out_target.clone()));
        h.run_steps(2);
        std::fs::remove_dir(&out_target).unwrap();
        std::fs::write(&out_target, b"occupied-by-file").unwrap();

        // Click 「変換を開始」 via real pointer -> triggers real worker plan_outputs failure.
        let start_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
        click_rect_real_pointer(&mut h, start_rect);
        wait_for(&mut h, "出力先フォルダーを使えません。");
        h.run_steps(2);

        let p = super::theme::palette(&h.ctx);
        // 1. Unified Danger semantics: notice state is Danger, top notice band paints p.danger
        //    and NOT yellow warning text/accent.
        let notice = h
            .state()
            .view
            .convert_notice
            .as_ref()
            .expect("convert notice present");
        assert_eq!(
            notice.tone,
            super::queue::NoticeTone::Danger,
            "{theme_tag}: start failure top notice must use Danger tone"
        );
        let notice_y_top = 48.0;
        let notice_y_bot = 150.0;
        assert!(
            has_painted_color_in_y_band(&h, notice_y_top, notice_y_bot, p.danger),
            "{theme_tag}: top notice band must render with p.danger"
        );
        assert!(
            !has_painted_color_in_y_band(&h, notice_y_top, notice_y_bot, p.warning),
            "{theme_tag}: top notice band must not paint yellow p.warning on start failure"
        );

        // 2. Output column shows `出力: 失敗` (never blank) and failure sub-row blames output folder.
        assert!(
            h.query_by_role_and_label(Role::Cell, "出力: 失敗")
                .is_some(),
            "{theme_tag}: Output column must show `出力: 失敗` for start-failure row"
        );
        assert!(
            shows(&h, "失敗: 出力先フォルダーを使えません。"),
            "{theme_tag}: row sub-reason must point to output folder"
        );
        assert!(
            !shows(&h, "この項目を外し、入力を確認して追加し直してください"),
            "{theme_tag}: output-folder failure must not blame the input WAV"
        );

        // 3. Footer and Primary CTA align on retryable recovery.
        assert!(
            shows(&h, "変換を開始できませんでした（1 曲、再試行できます）"),
            "{theme_tag}: footer must indicate retryable start failure"
        );
        assert_single_enabled_primary(
            &h,
            "失敗した曲だけ再変換",
            false,
            &format!("{theme_tag} output-dir start failure"),
        );
        assert!(h
            .query_by_role_and_label(Role::Button, "新しい曲を変換")
            .is_some());

        // 4. Click 「入力と同じに戻す」 then 「失敗した曲だけ再変換」 -> real WAV output is written!
        let reset_dir_rect = h
            .get_by_role_and_label(Role::Button, "入力と同じに戻す")
            .rect();
        click_rect_real_pointer(&mut h, reset_dir_rect);
        h.run_steps(2);
        assert_eq!(h.state().settings.output_dir, None);

        let retry_rect = h
            .get_by_role_and_label(Role::Button, "失敗した曲だけ再変換")
            .rect();
        click_rect_real_pointer(&mut h, retry_rect);
        wait_for(&mut h, "出力先フォルダーを開く");
        let expected_out = dir.path().join("sample.nomayeah.wav");
        assert!(
            expected_out.exists(),
            "{theme_tag}: retrying after resetting output_dir must create {expected_out:?}"
        );
        assert!(
            h.state().view.convert_notice.is_none(),
            "{theme_tag}: retry must clear prior start-failure notice"
        );
    }

    // Non-retryable missing-WAV start failure must ALSO use unified Danger tone and non-blank Output.
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("gone.wav");
    write_test_pcm_wav(&wav, 44_100, 200, 300, 200);
    let mut h = build_themed_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    h.run_ok();
    drop_real_file(&mut h, &wav);
    wait_for(&mut h, "gone.wav");
    std::fs::remove_file(&wav).unwrap();
    let start_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_rect);
    wait_for(&mut h, "変換を開始できませんでした（1 曲）");
    assert_eq!(
        h.state().view.convert_notice.as_ref().map(|n| n.tone),
        Some(super::queue::NoticeTone::Danger),
        "missing-WAV start failure top notice must also use Danger tone"
    );
    assert!(h
        .query_by_role_and_label(Role::Cell, "出力: 失敗")
        .is_some());
    assert_single_enabled_primary(&h, "新しい曲を変換", false, "missing-WAV start failure");
}

#[test]
fn ux_v2_phase4_fix5_mid_run_stop_shows_stopped_banner_exact_partial_remaining_count_and_resumes() {
    // Gate E1 r2 Obs #2: Stopping a 3-track × 4-format batch after track 1 finishes 3 formats
    // (leaving track 1's FLAC + tracks 2 & 3's 8 formats = 3 tracks / 9 files) must show a clear
    // stopped banner, report the exact 3 tracks / 9 remaining files (never 2 tracks / 8 files),
    // and resume cleanly to complete all 12 files when 「変換を開始」 is clicked.
    for (theme_tag, theme) in [
        ("Ink", super::theme::ThemeMode::Ink),
        ("Paper", super::theme::ThemeMode::Paper),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut wavs = Vec::new();
        for idx in 1..=3 {
            let wav = dir.path().join(format!("long{idx}.wav"));
            write_test_pcm_wav(&wav, 44_100, 150, 250, 150);
            wavs.push(wav);
        }

        let mut h = build_themed_app(1120.0, 760.0, 1.0, theme);
        h.run_ok();
        for wav in &wavs {
            drop_real_file(&mut h, wav);
        }
        wait_for(&mut h, "long3.wav");

        // Enable all 4 output formats via real pointer clicks.
        for label in ["MP3", "OGG", "FLAC"] {
            let rect = h.get_by_role_and_label(Role::CheckBox, label).rect();
            click_rect_real_pointer(&mut h, rect);
        }
        h.run_steps(2);
        assert!(shows(&h, "3 曲、計 12 ファイル"));

        // Run a real plan via the pipeline planner, execute 3 of long1's 4 formats via real worker
        // events (matching the exact Gate E1 r2 cancel snapshot: WAV/MP3/OGG Done, FLAC Queued),
        // then issue Command::Stop + RunEnded.
        let settings = h.state().settings.clone();
        let mut effects = h.state_mut().session.apply(Command::BeginPlan {
            settings: settings.clone(),
            auto_start: true,
        });
        let Effect::Plan(plan_req) = effects.pop().expect("Plan effect") else {
            panic!("expected Plan effect");
        };
        let planned_batches: Vec<PlannedBatch> = plan_req
            .batches
            .iter()
            .map(|b| {
                let outputs = crate::pipeline::plan::plan_outputs_in_dir(
                    &b.inputs,
                    b.format,
                    plan_req.append_suffix,
                    plan_req.output_dir.as_deref(),
                )
                .unwrap();
                PlannedBatch {
                    format: b.format,
                    outputs,
                    metadata: Vec::new(),
                }
            })
            .collect();
        let mut run_effects = h
            .state_mut()
            .session
            .apply(WorkerEvent::Planned(Ok(planned_batches)));
        let Effect::Run(run_req) = run_effects.pop().expect("Run effect") else {
            panic!("expected Run effect");
        };
        assert_eq!(run_req.jobs.len(), 12);

        // Execute long1.wav's first 3 formats through the real converter so actual files exist.
        let long1_jobs: Vec<_> = run_req
            .jobs
            .iter()
            .filter(|j| j.job.input == wavs[0])
            .take(3)
            .collect();
        for job in long1_jobs {
            h.state_mut()
                .session
                .apply(WorkerEvent::ItemStarted(job.id));
            let report = crate::pipeline::convert::convert(&job.job).expect("real convert");
            h.state_mut()
                .session
                .apply(WorkerEvent::ItemFinished(job.id, Ok(report)));
        }
        h.state_mut().session.apply(Command::Stop);
        h.state_mut().session.apply(WorkerEvent::RunEnded);
        h.run_steps(3);

        // 1. Stopped banner is visible with warning styling and exact counts (3 done, 9 remaining).
        assert!(
            shows(&h, "変換を停止しました（完了 3 ファイル、残り 9 ファイル）"),
            "{theme_tag}: stopped summary banner must appear with exact counts"
        );
        assert!(
            shows(
                &h,
                "未処理の 3 曲（計 9 ファイル）は「変換を開始」で続きから変換できます。"
            ),
            "{theme_tag}: stopped banner detail must report 3 tracks / 9 files"
        );
        // 2. Footer reports exact 3 tracks / 9 files and never the buggy 2 tracks / 8 files.
        assert!(
            shows(&h, "停止しました（完了 3、残り 3 曲、計 9 ファイル）"),
            "{theme_tag}: footer must show stopped status with exact 3 tracks / 9 files"
        );
        assert!(
            !shows(&h, "2 曲、計 8 ファイル"),
            "{theme_tag}: footer must not drop partially completed track's remaining format"
        );
        assert_single_enabled_primary(
            &h,
            "変換を開始",
            false,
            &format!("{theme_tag} after mid-run stop"),
        );

        // 3. Clicking 「変換を開始」 resumes via the real background worker and completes all 12!
        let resume_rect = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
        click_rect_real_pointer(&mut h, resume_rect);
        wait_for(&mut h, "12 ファイルを変換しました");
        assert!(
            !shows(&h, "変換を停止しました"),
            "{theme_tag}: stopped banner must clear once resumed run completes"
        );
        assert_single_enabled_primary(
            &h,
            "出力先フォルダーを開く",
            false,
            &format!("{theme_tag} after resumed completion"),
        );
        // Verify all 12 real output files exist on disk (including long1.nomayeah.flac).
        for wav in &wavs {
            let stem = wav.file_stem().unwrap().to_str().unwrap();
            for ext in ["wav", "mp3", "ogg", "flac"] {
                let out = dir.path().join(format!("{stem}.nomayeah.{ext}"));
                assert!(
                    out.exists(),
                    "{theme_tag}: resumed batch must produce {out:?}"
                );
            }
        }
    }
}

#[test]
fn ux_v2_phase4_fix5_sole_format_lock_cues_and_silence_ruler_drag_handles() {
    // Gate E1 r2 Obs #3:
    // (a) Before clicking, sole selected WAV displays heading hint (`他を選ぶと外せます`),
    //     a hollow-checked locked box (`p.bg_surface` fill + `p.signal` border), and a vector
    //     padlock icon — visually distinct from multi-selected cards (solid `p.signal` fill,
    //     no padlock) — while keeping V6 left panel scrollbar-free.
    // (b) Silence ruler paints 8×32 DAW-style drag handles (4 px grid aligned) for both head
    //     and tail knobs, and direct pointer dragging updates `head_ms` / `tail_ms`.
    fn count_rects_of_size_in_area(
        h: &App<'_>,
        area: egui::Rect,
        w: f32,
        h_size: f32,
        fill_filter: Option<egui::Color32>,
    ) -> usize {
        fn walk(
            shape: &egui::Shape,
            area: egui::Rect,
            w: f32,
            h_size: f32,
            fill_filter: Option<egui::Color32>,
            out: &mut usize,
        ) {
            match shape {
                egui::Shape::Vec(shapes) => {
                    for s in shapes {
                        walk(s, area, w, h_size, fill_filter, out);
                    }
                }
                egui::Shape::Rect(r)
                    if area.contains(r.rect.center())
                        && (r.rect.width() - w).abs() <= 0.6
                        && (r.rect.height() - h_size).abs() <= 0.6
                        && fill_filter.is_none_or(|c| r.fill == c) =>
                {
                    *out += 1;
                }
                _ => {}
            }
        }
        let mut count = 0;
        for c in &h.output().shapes {
            walk(&c.shape, area, w, h_size, fill_filter, &mut count);
        }
        count
    }

    for (theme_tag, theme) in [
        ("Ink", super::theme::ThemeMode::Ink),
        ("Paper", super::theme::ThemeMode::Paper),
    ] {
        let mut h = build_themed_app(1120.0, 760.0, 1.0, theme);
        h.run_ok();
        let p = super::theme::palette(&h.ctx);

        // (a) Initial state: sole WAV selected -> heading hint + padlock + hollow-checked box.
        assert!(
            shows(&h, "他を選ぶと外せます"),
            "{theme_tag}: sole-selected format heading hint must be visible before clicking"
        );
        let wav_rect = h.get_by_role_and_label(Role::CheckBox, "WAV").rect();
        assert_eq!(
            count_rects_of_size_in_area(&h, wav_rect, 10.0, 7.0, Some(p.text_secondary)),
            1,
            "{theme_tag}: sole WAV card must paint padlock body"
        );
        assert_eq!(
            count_rects_of_size_in_area(&h, wav_rect, 16.0, 16.0, Some(p.bg_surface)),
            1,
            "{theme_tag}: sole WAV card must paint hollow-checked box"
        );
        assert_eq!(
            count_rects_of_size_in_area(&h, wav_rect, 16.0, 16.0, Some(p.signal)),
            0,
            "{theme_tag}: sole WAV card must not use solid signal checkbox fill while locked"
        );

        // Selecting FLAC unlocks WAV -> padlock & heading hint vanish, solid signal checkbox appears.
        let flac_rect = h.get_by_role_and_label(Role::CheckBox, "FLAC").rect();
        click_rect_real_pointer(&mut h, flac_rect);
        h.run_steps(2);
        assert!(
            !shows(&h, "他を選ぶと外せます"),
            "{theme_tag}: heading hint must disappear once >= 2 formats are selected"
        );
        assert_eq!(
            count_rects_of_size_in_area(&h, wav_rect, 10.0, 7.0, Some(p.text_secondary)),
            0,
            "{theme_tag}: WAV padlock must disappear when multi-selected"
        );
        assert_eq!(
            count_rects_of_size_in_area(&h, wav_rect, 16.0, 16.0, Some(p.signal)),
            1,
            "{theme_tag}: multi-selected WAV must switch to solid signal checkbox"
        );

        // Unchecking WAV transfers sole-selected lock cues to FLAC.
        click_rect_real_pointer(&mut h, wav_rect);
        h.run_steps(2);
        assert!(shows(&h, "他を選ぶと外せます"));
        assert_eq!(
            count_rects_of_size_in_area(&h, flac_rect, 10.0, 7.0, Some(p.text_secondary)),
            1,
            "{theme_tag}: padlock must transfer to sole selected FLAC"
        );

        // (b) Silence ruler drag handles: 2 distinct 8×32 handles inside the left panel.
        let left_panel = egui::Rect::from_min_max(egui::pos2(0.0, 48.0), egui::pos2(344.0, 704.0));
        let handle_count = count_rects_of_size_in_area(&h, left_panel, 8.0, 32.0, None);
        assert_eq!(
            handle_count, 2,
            "{theme_tag}: silence ruler must paint two 8×32 drag handles (head & tail)"
        );

        // Drag the head silence slider handle to the right via real pointer events -> head_ms rises.
        let head_slider = h.get_by_role_and_label(Role::Slider, "冒頭の無音").rect();
        let before_head = h.state().settings.head_ms.get();
        let start = head_slider.center();
        let end = start + vec2(32.0, 0.0);
        h.hover_at(start);
        h.event(egui::Event::PointerButton {
            pos: start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
        h.event(egui::Event::PointerMoved(end));
        h.step();
        h.event(egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(2);
        assert!(
            h.state().settings.head_ms.get() > before_head,
            "{theme_tag}: dragging head ruler handle right must increase head_ms (before={before_head}, after={})",
            h.state().settings.head_ms.get()
        );
    }
}

#[test]
fn ux_v2_phase4_fix5_custom_output_dir_keeps_left_sidebar_unclipped_at_v6_and_v5() {
    // Gate E1 r2 Obs #4: Setting a custom output folder (both short and very long paths) must
    // keep 「入力と同じに戻す」 inline beside 「変更…」 so zero extra vertical height is added,
    // keeping 「詳細設定を開く…」 100% unclipped above the execution bar with zero left-panel
    // scrollbar at both V6 (1120×760) and V5 (900×760) — even with `format_guard_hint` visible.
    let long_dir = PathBuf::from(format!(
        "D:\\Exports\\{}",
        "LongAlbumFolderSegment_2026\\".repeat(7)
    ));
    for (vp_tag, phys_w, phys_h) in [("V6", 1120.0_f32, 760.0_f32), ("V5", 900.0_f32, 760.0_f32)] {
        for theme in [super::theme::ThemeMode::Ink, super::theme::ThemeMode::Paper] {
            for (path_tag, dir_path) in [
                ("short", PathBuf::from(r"D:\Exports\WinterEP")),
                ("long", long_dir.clone()),
            ] {
                let mut h = build_themed_app(phys_w, phys_h, 1.0, theme);
                h.run_ok();
                h.state_mut().settings.output_dir = Some(dir_path);
                // Also trigger the sole-format click guard hint simultaneously (worst-case height).
                let wav_rect = h.get_by_role_and_label(Role::CheckBox, "WAV").rect();
                click_rect_real_pointer(&mut h, wav_rect);
                h.run_steps(3);
                assert!(
                    h.state().view.format_guard_hint,
                    "{vp_tag}/{theme:?}/{path_tag}: guard hint active"
                );

                // 1. 「入力と同じに戻す」 sits inline on the same row as 「変更…」.
                let change_rect = h
                    .get_by_role_and_label(Role::Button, "出力先フォルダーを変更")
                    .rect();
                let reset_rect = h
                    .get_by_role_and_label(Role::Button, "入力と同じに戻す")
                    .rect();
                assert!(
                    (reset_rect.center().y - change_rect.center().y).abs() <= 1.0,
                    "{vp_tag}/{theme:?}/{path_tag}: reset button must sit inline with change button: reset={reset_rect:?} change={change_rect:?}"
                );
                assert!(
                    change_rect.left() - reset_rect.right() >= 3.5,
                    "{vp_tag}/{theme:?}/{path_tag}: H9 >= 4px gap between reset and change buttons"
                );

                // 2. Zero left-panel scrollbar.
                let left_w = if phys_w >= 1000.0 { 344.0 } else { 320.0 };
                let left_scrollbars: Vec<_> = h
                    .query_all_by_role(Role::ScrollBar)
                    .filter(|n| {
                        !n.accesskit_node().is_hidden()
                            && n.accesskit_node().has_bounds()
                            && n.rect().center().x <= left_w + 4.0
                    })
                    .collect();
                assert!(
                    left_scrollbars.is_empty(),
                    "{vp_tag}/{theme:?}/{path_tag}: left sidebar must not sprout a scrollbar with custom output dir: {left_scrollbars:?}"
                );

                // 3. 「詳細設定を開く…」 is 100% unclipped above the execution bar (y <= 704) and clickable!
                let bar_top = phys_h - 56.0;
                let adv_rect = h.get_by_role_and_label(Role::Button, "詳細設定…").rect();
                assert!(
                    adv_rect.height() >= 31.5 && adv_rect.bottom() <= bar_top - 1.0,
                    "{vp_tag}/{theme:?}/{path_tag}: 詳細設定… must be fully visible above execution bar (bar_top={bar_top}): {adv_rect:?}"
                );
                click_rect_real_pointer(&mut h, adv_rect);
                h.run_steps(2);
                assert!(
                    h.state().view.advanced_open,
                    "{vp_tag}/{theme:?}/{path_tag}: clicking unclipped 詳細設定… must open Detail Settings drawer"
                );
            }
        }
    }
}

#[test]
fn header_icon_loads_native_ico_tiers_and_selects_sharp_tier_for_dpi_scale() {
    let images = super::header_icon_images();
    for (img, expected_dim) in [
        (&images.px32, 32_usize),
        (&images.px48, 48_usize),
        (&images.px64, 64_usize),
        (&images.px128, 128_usize),
    ] {
        assert_eq!(img.resolution(), [expected_dim, expected_dim]);
        let last = expected_dim - 1;
        for (x, y) in [(0, 0), (last, 0), (0, last), (last, last)] {
            assert_eq!(
                img[(x, y)].a(),
                0,
                "header icon {expected_dim}x{expected_dim} corner ({x},{y}) must stay transparent"
            );
        }
    }
    assert_eq!(images.px128.pixels(), super::app_icon_image().pixels());

    let h = sized(1120.0, 760.0);
    let icons = &h.state().view.icons;
    assert_eq!(icons.for_scale(1.0).resolution(), [32, 32]);
    assert_eq!(icons.for_scale(1.15).resolution(), [48, 48]);
    assert_eq!(icons.for_scale(1.30).resolution(), [48, 48]);
    assert_eq!(icons.for_scale(1.50).resolution(), [48, 48]);
    assert_eq!(icons.for_scale(1.75).resolution(), [64, 64]);
    assert_eq!(icons.for_scale(2.0).resolution(), [64, 64]);
    assert_eq!(icons.for_scale(2.5).resolution(), [128, 128]);
}

/// Writes a valid PCM WAV carrying an embedded RIFF `id3 ` chunk with a genuine C2PA `GEOB`
/// frame (`application/c2pa`), so real `MetadataWorker` / `read_metadata` scans detect `id3:GEOB`.
fn write_test_pcm_wav_with_id3_geob_c2pa(path: &std::path::Path, title: &str) {
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{
        BinaryFrame, Frame, FrameId, GeneralEncapsulatedObject, Id3v2Tag, TextInformationFrame,
    };
    use lofty::tag::TagExt;
    use lofty::TextEncoding;

    write_test_pcm_wav(path, 16_000, 500, 1_000, 1_000);
    let mut tag = Id3v2Tag::new();
    let _ = tag.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        title.to_owned(),
    )));
    let c2pa_geob = GeneralEncapsulatedObject::new(
        TextEncoding::UTF8,
        Some("application/c2pa".to_owned()),
        Some("manifest.c2pa".to_owned()),
        Some("c2pa".to_owned()),
        b"test-id3-geob-c2pa-manifest".to_vec(),
    );
    let _ = tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("GEOB".into()),
        c2pa_geob.as_bytes(WriteOptions::new()).unwrap(),
    )));
    let mut id3_bytes = Vec::new();
    tag.dump_to(&mut id3_bytes, WriteOptions::new().use_id3v23(true))
        .expect("dump id3v23");

    let raw = std::fs::read(path).unwrap();
    let mut riff = crate::audio::riff::RiffFile::parse(&mut std::io::Cursor::new(raw)).unwrap();
    riff.chunks.push(crate::audio::riff::Chunk {
        id: *b"id3 ",
        payload: id3_bytes,
    });
    let mut out = Vec::new();
    riff.emit(&mut out).unwrap();
    std::fs::write(path, out).unwrap();
}

struct PaintedPrimitives {
    texts: Vec<String>,
    circles: Vec<(egui::Pos2, f32, egui::Color32)>,
    stroked_rects: Vec<(egui::Rect, egui::Color32)>,
}

/// Collects all visible painted strings, painted filled circles, and painted stroked rectangles
/// from the current frame output for direct visual/semantic verification (C3-v2, C7-v2).
fn collect_painted_primitives(h: &App<'_>) -> PaintedPrimitives {
    fn walk(shape: &egui::Shape, out: &mut PaintedPrimitives) {
        match shape {
            egui::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            egui::Shape::Text(t) => out.texts.push(t.galley.text().to_owned()),
            egui::Shape::Circle(c) if c.fill.a() > 0 => {
                out.circles.push((c.center, c.radius, c.fill));
            }
            egui::Shape::Rect(r) if r.stroke.width > 0.0 && r.stroke.color.a() > 0 => {
                out.stroked_rects.push((r.rect, r.stroke.color));
            }
            _ => {}
        }
    }
    let mut out = PaintedPrimitives {
        texts: Vec::new(),
        circles: Vec::new(),
        stroked_rects: Vec::new(),
    };
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

#[test]
fn ux_v2_dv2_fix1_sm12_real_flow_separates_auto_c2pa_from_user_edits_and_hides_raw_ids() {
    // Real-flow regression for D-V2-R1 (C3-v2) and D-V2-R2 (C7-v2) across Ink & Paper themes:
    // Drop 3 real WAV files (clean, id3:GEOB C2PA, riff:C2PA) into Tag Edit, apply a common
    // Album edit across all 3 plus a unique Title edit on file 3 only, then enter SM-12 via
    // real pointer clicks.
    // - Row 2 (auto C2PA only): MUST NOT paint `p.edited` purple dot; MUST paint neutral 40x20
    //   `[自動]` badge + plain Japanese; MUST NOT expose `id3:GEOB` while collapsed.
    // - Row 3 (mixed user edit + auto C2PA): MUST paint `p.edited` purple dot strictly for user
    //   edit AND separate neutral 40x20 `[自動]` badge; MUST NOT expose `riff:C2PA` while collapsed.
    // - Top `[自動]` disclosure band: MUST NOT expose `id3:GEOB` or `riff:C2PA`.
    // - Expanding each row reveals plain-Japanese annotated identifiers; collapsing hides them.
    // - Executing overwrite save still strips both C2PA stores on disk.
    for theme in [super::theme::ThemeMode::Ink, super::theme::ThemeMode::Paper] {
        let dir = tempfile::tempdir().unwrap();
        let clean_wav = dir.path().join("01_clean.wav");
        let geob_wav = dir.path().join("02_ai_geob.wav");
        let riff_wav = dir.path().join("03_mixed_riff.wav");
        write_test_pcm_wav_with_title_and_c2pa(&clean_wav, "Clean Track", false);
        write_test_pcm_wav_with_id3_geob_c2pa(&geob_wav, "AI Geob Track");
        write_test_pcm_wav_with_title_and_c2pa(&riff_wav, "Mixed Track", true);

        let mut h = build_themed_app(1120.0, 760.0, 1.0, theme);
        let p = super::theme::palette(&h.ctx);

        let tag_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
        click_rect_real_pointer(&mut h, tag_tab);
        drop_real_file(&mut h, &clean_wav);
        wait_for(&mut h, "01_clean.wav");
        drop_real_file(&mut h, &geob_wav);
        wait_for(&mut h, "02_ai_geob.wav");
        drop_real_file(&mut h, &riff_wav);
        wait_for(&mut h, "03_mixed_riff.wav");

        // Select all 3 files via real pointer click on the header select-all checkbox and set Album.
        let select_all = h
            .get_by_role_and_label(Role::CheckBox, "表示中の全ファイルを選択")
            .rect();
        click_rect_real_pointer(&mut h, select_all);
        h.get_by_label("アルバム").click();
        h.run_ok();
        h.get_by_label("アルバム").type_text("Winter EP");
        h.run_ok();

        // Now select ONLY 03_mixed_riff.wav via real pointer clicks and give it a unique Title edit.
        let deselect_all = h
            .get_by_role_and_label(Role::CheckBox, "表示中の全ファイルを選択")
            .rect();
        click_rect_real_pointer(&mut h, deselect_all);
        let row3_cell = h
            .query_all_by_role(Role::Cell)
            .find(|n| n.accesskit_node().label().as_deref() == Some("03_mixed_riff.wav"))
            .expect("03_mixed_riff.wav filename cell")
            .rect();
        click_rect_real_pointer(&mut h, row3_cell);
        h.get_by_label("タイトル").click();
        h.run_ok();
        h.get_by_label("タイトル").type_text(" Edited");
        h.run_ok();

        // Enter SM-12 via real pointer click on the execution bar primary button.
        let save_btn = h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").rect();
        click_rect_real_pointer(&mut h, save_btn);
        wait_for(&mut h, "上書き保存を実行");

        let PaintedPrimitives {
            texts: painted_texts,
            circles,
            stroked_rects,
        } = collect_painted_primitives(&h);
        let all_ak_labels: Vec<String> = h
            .root()
            .children_recursive()
            .flat_map(|n| {
                let ak = n.accesskit_node();
                ak.label().into_iter().chain(ak.value())
            })
            .collect();

        // R2 (C7-v2): ZERO raw internal C2PA identifiers anywhere while rows are collapsed.
        for forbidden in ["id3:GEOB", "riff:C2PA", "C2PA 除去:"] {
            assert!(
                !painted_texts.iter().any(|t| t.contains(forbidden)),
                "{theme:?}: unexpanded SM-12 painted forbidden raw identifier {forbidden:?}: {painted_texts:?}"
            );
            assert!(
                !all_ak_labels.iter().any(|l| l.contains(forbidden)),
                "{theme:?}: unexpanded SM-12 AccessKit leaked {forbidden:?}"
            );
        }
        assert!(
            painted_texts.iter().any(|t| t.contains(
                "AI 来歴情報（C2PA）を 2 ファイルから自動で除去します。残す場合は下のチェックを外してください。"
            )),
            "{theme:?}: top [自動] band must show plain-Japanese C2PA disclosure"
        );

        // Locate Row 2 (auto C2PA only) and Row 3 (mixed user edit + auto C2PA) vertical bands.
        let row2_y = h.get_by_label("02_ai_geob.wav").rect().center().y;
        let row3_y = h.get_by_label("03_mixed_riff.wav").rect().center().y;

        // R1 (C3-v2) on Row 2 (auto C2PA only):
        // - ZERO `p.edited` purple dots inside row 2's vertical band.
        // - Neutral 40x20 `[自動]` pill (`p.line_control`) IS painted inside row 2.
        // - Cell AccessKit label is `[自動] AI 来歴情報（C2PA）を除去` (never `変更あり`).
        let row2_edited_dots: Vec<_> = circles
            .iter()
            .filter(|(c, _, fill)| *fill == p.edited && (c.y - row2_y).abs() <= 16.0)
            .collect();
        assert!(
            row2_edited_dots.is_empty(),
            "{theme:?}: auto-C2PA-only row 2 must NOT paint p.edited purple dot: {row2_edited_dots:?}"
        );
        let row2_auto_pills: Vec<_> = stroked_rects
            .iter()
            .filter(|(r, col)| {
                *col == p.line_control
                    && (r.center().y - row2_y).abs() <= 16.0
                    && (r.width() - 40.0).abs() < 0.5
                    && (r.height() - 20.0).abs() < 0.5
            })
            .collect();
        assert_eq!(
            row2_auto_pills.len(),
            1,
            "{theme:?}: auto-C2PA-only row 2 must paint one neutral 40x20 [自動] badge"
        );
        assert!(
            all_ak_labels
                .iter()
                .any(|l| l == "[自動] AI 来歴情報（C2PA）を除去"),
            "{theme:?}: auto-C2PA-only row cell must expose explicit automatic AccessKit label"
        );

        // R1 (C3-v2) on Row 3 (mixed user edit + auto C2PA):
        // - Exactly 1 `p.edited` purple dot for user's Title edit on the left.
        // - Exactly 1 neutral 40x20 `[自動]` pill strictly to the right of the purple dot.
        let row3_edited_dots: Vec<_> = circles
            .iter()
            .filter(|(c, _, fill)| *fill == p.edited && (c.y - row3_y).abs() <= 16.0)
            .collect();
        let row3_auto_pills: Vec<_> = stroked_rects
            .iter()
            .filter(|(r, col)| {
                *col == p.line_control
                    && (r.center().y - row3_y).abs() <= 16.0
                    && (r.width() - 40.0).abs() < 0.5
                    && (r.height() - 20.0).abs() < 0.5
            })
            .collect();
        assert_eq!(
            row3_edited_dots.len(),
            1,
            "{theme:?}: mixed row 3 must paint p.edited dot for user edit"
        );
        assert_eq!(
            row3_auto_pills.len(),
            1,
            "{theme:?}: mixed row 3 must paint neutral 40x20 [自動] pill for auto C2PA"
        );
        assert!(
            row3_auto_pills[0].0.left() > row3_edited_dots[0].0.x + 20.0,
            "{theme:?}: mixed row 3 [自動] pill must sit cleanly separated to the right of user dot"
        );
        assert!(
            all_ak_labels.iter().any(|l| {
                l.contains("タイトル  Mixed Track → Mixed Track Edited、変更あり、自動処理: AI 来歴情報（C2PA）を除去")
            }),
            "{theme:?}: mixed row 3 cell AccessKit must separate user change and auto C2PA"
        );

        // R2 (C7-v2) expanded detail disclosure: expanding Row 2 & Row 3 reveals plain-Japanese
        // annotated container identifiers; collapsing Row 2 hides `id3:GEOB` again.
        let expand_r2 = h.get_by_label("02_ai_geob.wav の詳細を開く").rect();
        click_rect_real_pointer(&mut h, expand_r2);
        assert!(
            shows(&h, "自動で除去: ID3 タグ内（id3:GEOB）"),
            "{theme:?}: expanding row 2 must reveal plain-Japanese ID3 GEOB location"
        );
        let expand_r3 = h.get_by_label("03_mixed_riff.wav の詳細を開く").rect();
        click_rect_real_pointer(&mut h, expand_r3);
        assert!(
            shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"),
            "{theme:?}: expanding row 3 must reveal plain-Japanese RIFF C2PA location"
        );
        let collapse_r2 = h.get_by_label("02_ai_geob.wav の詳細を閉じる").rect();
        click_rect_real_pointer(&mut h, collapse_r2);
        assert!(
            !shows(&h, "id3:GEOB"),
            "{theme:?}: collapsing row 2 must hide id3:GEOB again"
        );

        // Execute overwrite save and confirm actual C2PA stripping behavior is unchanged.
        let exec_btn = h.get_by_label("上書き保存を実行").rect();
        click_rect_real_pointer(&mut h, exec_btn);
        wait_for(&mut h, "3 ファイルを上書き保存しました");

        let geob_after = crate::metadata::read_metadata(&geob_wav).unwrap();
        assert!(
            geob_after.diagnostics.c2pa_locations.is_empty(),
            "{theme:?}: id3:GEOB C2PA must still be stripped on disk"
        );
        assert_eq!(geob_after.metadata.album.as_deref(), Some("Winter EP"));

        let riff_after = crate::metadata::read_metadata(&riff_wav).unwrap();
        assert!(
            riff_after.diagnostics.c2pa_locations.is_empty(),
            "{theme:?}: riff:C2PA must still be stripped on disk"
        );
        assert_eq!(
            riff_after.metadata.title.as_deref(),
            Some("Mixed Track Edited")
        );
    }
}

#[test]
fn ux_v2_dv2_fix1_sc11_real_flow_common_c2pa_only_has_no_edited_purple_dot() {
    // Real-flow regression for the adjacent C3-v2 path (`render_common_changes_line`):
    // Drop 2 real WAV files that both carry `riff:C2PA` into Convert without editing any tags,
    // wait for real background metadata scan, and open SC-11 via real pointer click on
    // 「出力内容を確認…」. When common_changes contains ONLY `CommonChange::C2pa`:
    // - ZERO `p.edited` purple dots may be painted anywhere in the frame.
    // - Neutral 40x20 `[自動]` pill + plain Japanese MUST be painted in the common changes band.
    // - ZERO raw `riff:C2PA` appears while rows are collapsed; expanding reveals it.
    let dir = tempfile::tempdir().unwrap();
    let wav1 = dir.path().join("01_ai_a.wav");
    let wav2 = dir.path().join("02_ai_b.wav");
    write_test_pcm_wav_with_title_and_c2pa(&wav1, "Track A", true);
    write_test_pcm_wav_with_title_and_c2pa(&wav2, "Track B", true);

    let mut h = build_themed_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink);
    let p = super::theme::palette(&h.ctx);
    drop_real_file(&mut h, &wav1);
    drop_real_file(&mut h, &wav2);

    // Wait for background input metadata scan to detect C2PA on both tracks.
    let scan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while h.state().session.files.len() < 2
        || h.state().session.files.iter().any(|f| {
            f.input_metadata
                .snapshot()
                .is_none_or(|s| s.diagnostics.c2pa_locations.is_empty())
        })
    {
        h.run_ok();
        assert!(
            std::time::Instant::now() < scan_deadline,
            "timed out waiting for Convert background C2PA scan"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let preview_btn = h.get_by_label("出力内容を確認…").rect();
    click_rect_real_pointer(&mut h, preview_btn);
    wait_for(&mut h, "この内容で変換を開始");

    let PaintedPrimitives {
        texts: painted_texts,
        circles,
        stroked_rects,
    } = collect_painted_primitives(&h);
    let edited_dots: Vec<_> = circles
        .iter()
        .filter(|(_, _, fill)| *fill == p.edited)
        .collect();
    assert!(
        edited_dots.is_empty(),
        "SC-11 with automatic C2PA removal ONLY must paint zero p.edited purple dots: {edited_dots:?}"
    );
    assert!(
        stroked_rects.iter().any(|(r, col)| {
            *col == p.line_control
                && (r.width() - 40.0).abs() < 0.5
                && (r.height() - 20.0).abs() < 0.5
        }),
        "SC-11 common C2PA line must paint neutral 40x20 [自動] badge"
    );
    assert!(shows(&h, "全 2 曲に共通"));
    assert!(shows(&h, "[自動] AI 来歴情報（C2PA）を除去"));
    assert!(
        !painted_texts.iter().any(|t| t.contains("riff:C2PA")),
        "unexpanded SC-11 must not expose raw riff:C2PA"
    );

    // Expanding Track 1 reveals the plain-Japanese annotated location.
    let expand_btn = h.get_by_label("01_ai_a.nomayeah.wav の詳細を開く").rect();
    click_rect_real_pointer(&mut h, expand_btn);
    assert!(shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"));
}

// ============================================================================
// PR 2: Audio Preview & Playback UI Regression Suite
// ============================================================================

/// Writes a 16-bit stereo PCM WAV with exact leading silence, 440 Hz tone body,
/// and trailing silence for deterministic playback & silence-analysis UI tests.
fn write_playback_fixture_wav(
    path: &std::path::Path,
    sample_rate: u32,
    lead_ms: u32,
    body_ms: u32,
    trail_ms: u32,
) {
    let lead_frames = (u64::from(sample_rate) * u64::from(lead_ms) / 1000) as usize;
    let body_frames = (u64::from(sample_rate) * u64::from(body_ms) / 1000) as usize;
    let trail_frames = (u64::from(sample_rate) * u64::from(trail_ms) / 1000) as usize;
    let total_frames = lead_frames + body_frames + trail_frames;
    let channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (total_frames * usize::from(block_align)) as u32;
    let riff_size = 36u32 + data_bytes;

    let mut out = Vec::with_capacity((riff_size + 8) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for _ in 0..lead_frames {
        out.extend_from_slice(&0i16.to_le_bytes());
        out.extend_from_slice(&0i16.to_le_bytes());
    }
    for i in 0..body_frames {
        let t = i as f32 / sample_rate as f32;
        let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.45 * i16::MAX as f32) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
        out.extend_from_slice(&sample.to_le_bytes());
    }
    for _ in 0..trail_frames {
        out.extend_from_slice(&0i16.to_le_bytes());
        out.extend_from_slice(&0i16.to_le_bytes());
    }
    std::fs::write(path, out).expect("write playback fixture wav");
}

fn build_playback_app(
    w: f32,
    hgt: f32,
    ppp: f32,
    mode: super::theme::ThemeMode,
    prefs_path: PathBuf,
) -> (App<'static>, crate::playback::fake::FakeAudioController) {
    let (fake, ctrl) = crate::playback::fake::FakeAudioOutput::new(44_100);
    let mut harness = Harness::builder()
        .with_size(vec2(w, hgt))
        .with_pixels_per_point(ppp)
        .build_eframe(move |cc| {
            let mut app = super::App::new_with_playback_output(cc, prefs_path, Box::new(fake));
            app.view.prefs.theme = mode;
            app.view.prefs.zoom_factor = ppp;
            app.view.zoom_seen = ppp;
            super::theme::install(&cc.egui_ctx, &app.view.prefs);
            app
        });
    harness.run_ok();
    (harness, ctrl)
}

fn wait_for_playback_ready(h: &mut App<'_>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.state().playback.status != crate::session::playback::PlaybackStatus::Playing
        || h.state()
            .playback
            .active
            .as_ref()
            .is_none_or(|a| a.analysis.is_none())
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for playback Playing + analysis; current status={:?}",
            h.state().playback.status
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn wait_for_playback_error(h: &mut App<'_>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Error(_)
    ) {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for PlaybackStatus::Error; current status={:?}",
            h.state().playback.status
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn wait_for_convert_files(h: &mut App<'_>, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.state().session.files.len() < count {
        h.run_ok();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {count} dropped convert files"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn playback_pr2_unplayed_dock_is_zero_height_and_paints_zero_extra_nodes_or_repaints() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_quiet.wav");
    write_playback_fixture_wav(&wav, 44_100, 1200, 3000, 1500);
    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    assert_eq!(
        super::playback_bar::dock_height(&h.ctx, &h.state().playback),
        0.0,
        "stopped playback must reserve 0 pt dock height"
    );
    assert!(
        h.query_by_role_and_label(Role::Region, "試聴バー")
            .is_none(),
        "stopped playback must render zero playback dock AccessKit nodes"
    );
    assert!(
        !h.state().playback.needs_periodic_repaint(),
        "stopped playback must never request periodic repaints (A24/H12)"
    );
    assert_eq!(ctrl.open_count(), 0);
    h.try_run()
        .expect("stopped playback must settle within Harness max_steps=4 (H12)");
}

#[test]
fn playback_pr2_row_play_pause_switch_and_ab_mode_inheritance() {
    let dir = tempfile::tempdir().unwrap();
    let wav1 = dir.path().join("01_alpha.wav");
    let wav2 = dir.path().join("02_beta.wav");
    write_playback_fixture_wav(&wav1, 44_100, 1200, 4000, 1500);
    write_playback_fixture_wav(&wav2, 44_100, 800, 4000, 1200);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav1);
    drop_real_file(&mut h, &wav2);
    wait_for_convert_files(&mut h, 2);

    // 1. First click on row [▷] starts in Before mode (Confirmed Decision #2).
    let play1_rect = h
        .get_by_role_and_label(Role::Button, "01_alpha.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play1_rect);
    wait_for_playback_ready(&mut h);

    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::Before),
        "first play of queued track must start in Before mode"
    );
    assert!(
        h.query_by_role_and_label(Role::Region, "試聴バー")
            .is_some(),
        "playback dock must appear when playing"
    );
    assert_eq!(ctrl.active_stream_count(), 1);
    assert!(!ctrl.pump_frames(512).is_empty());

    // 2. Re-clicking the same row pauses and releases the audio output stream.
    let pause1_rect = h
        .get_by_role_and_label(Role::Button, "01_alpha.wav を一時停止（再生中）")
        .rect();
    click_rect_real_pointer(&mut h, pause1_rect);
    h.step();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Paused
    );
    // Sync pause completes on worker thread; poll briefly for stream release.
    let pause_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while ctrl.active_stream_count() != 0 {
        assert!(
            std::time::Instant::now() < pause_deadline,
            "Pause must release active audio stream"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // 3. Re-clicking resumes playing.
    let resume1_rect = h
        .get_by_role_and_label(Role::Button, "01_alpha.wav の再生を再開（一時停止中）")
        .rect();
    click_rect_real_pointer(&mut h, resume1_rect);
    wait_for_playback_ready(&mut h);
    let resume_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while ctrl.active_stream_count() != 1 {
        h.step();
        assert!(
            std::time::Instant::now() < resume_deadline,
            "Resume must re-open active audio stream"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(ctrl.active_stream_count(), 1);

    // 4. Switch to 変換後 via RadioButton, then verify B key toggles back and forth.
    let after_rect = h
        .get_by_role_and_label(Role::RadioButton, "変換後（無音調整後）")
        .rect();
    click_rect_real_pointer(&mut h, after_rect);
    h.step();
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::AfterVirtual)
    );
    h.key_press(Key::B);
    h.step();
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::Before)
    );
    h.key_press(Key::B);
    h.step();
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::AfterVirtual)
    );

    // 5. Playing track 2 inherits AfterVirtual because user switched to 変換後.
    let play2_rect = h
        .get_by_role_and_label(Role::Button, "02_beta.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play2_rect);
    wait_for_playback_ready(&mut h);
    assert_eq!(
        h.state()
            .playback
            .active
            .as_ref()
            .map(|a| a.file_name.as_str()),
        Some("02_beta.wav")
    );
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::AfterVirtual),
        "subsequent queued track play must inherit AfterVirtual once user chose 変換後"
    );

    // 6. When MP3 is also enabled, 変換後 carries the honest C7-v2 lossy disclaimer.
    h.state_mut().settings.formats = h.state().settings.formats.with(OutputFormatKind::Mp3);
    h.step();
    let after_node = h.get_by_role_and_label(Role::RadioButton, "変換後（無音調整後）");
    let desc = after_node
        .accesskit_node()
        .data()
        .description()
        .unwrap_or_default();
    assert_eq!(
        desc,
        crate::session::playback::VIRTUAL_PREVIEW_LOSSY_NOTE_JA,
        "when MP3/OGG selected, AfterVirtual must explain lossy compression is checked after conversion"
    );

    // 7. Turning off 無音正規化 forces Before and disables 変換後 with an A19 reason.
    h.state_mut().settings.normalize_enabled = false;
    h.step();
    h.step();
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::Before)
    );
    let disabled_after = h.get_by_role_and_label(Role::RadioButton, "変換後（無音調整後）");
    assert!(disabled_after.accesskit_node().is_disabled());
    let reason = disabled_after
        .accesskit_node()
        .data()
        .description()
        .unwrap_or_default();
    assert!(
        reason.contains("無音正規化がオフ"),
        "disabled 変換後 must carry an A19 Japanese reason; got {reason:?}"
    );
}

#[test]
fn playback_pr2_silence_ruler_live_edit_updates_after_virtual_without_stopping() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_ruler_live.wav");
    write_playback_fixture_wav(&wav, 44_100, 1500, 3000, 2000);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Paper,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    let play_rect = h
        .get_by_role_and_label(Role::Button, "01_ruler_live.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play_rect);
    wait_for_playback_ready(&mut h);

    // Switch to AfterVirtual and record total_frames with default (500ms / 500ms).
    h.key_press(Key::B);
    h.step();
    let frames_default = h.state().playback.active.as_ref().unwrap().total_frames;

    // Live edit leading & trailing silence targets (like dragging the left silence ruler).
    h.state_mut().settings.head_ms = crate::session::SilenceMs::new(100);
    h.state_mut().settings.tail_ms = crate::session::SilenceMs::new(200);
    h.step();

    let active = h.state().playback.active.as_ref().unwrap();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Playing,
        "editing silence ms must never stop playback"
    );
    assert_eq!(ctrl.active_stream_count(), 1);
    assert!(
        active.total_frames < frames_default,
        "reducing target silence ms must shorten AfterVirtual timeline immediately (before={frames_default}, after={})",
        active.total_frames
    );
    // Default head=500ms, tail=1000ms -> new head=100ms, tail=200ms => 1200ms shorter!
    let expected_delta = (44_100u64 * 1200) / 1000;
    let actual_delta = frames_default - active.total_frames;
    assert!(
        actual_delta.abs_diff(expected_delta) <= 44,
        "AfterVirtual duration delta should match silence ms change closely (expected ~{expected_delta}, got {actual_delta})"
    );

    // Toggling auto-fade triggers live reanalysis while keeping playback running.
    h.state_mut().settings.fade_out = Some(crate::session::FadeOut::default());
    h.step();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Playing
    );
    assert_eq!(ctrl.active_stream_count(), 1);
}

#[test]
fn playback_pr2_head_tail_jumps_and_seek_shortcuts_and_slider_keyboard() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_jumps.wav");
    write_playback_fixture_wav(&wav, 44_100, 1000, 8000, 1500);

    let (mut h, _ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    let play_rect = h
        .get_by_role_and_label(Role::Button, "01_jumps.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play_rect);
    wait_for_playback_ready(&mut h);

    // Pause first so we prove [末尾] / [冒頭] resume automatically.
    h.key_press(Key::P);
    h.step();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Paused
    );

    // Click [末尾] button -> seeks near tail silence & resumes Playing.
    let tail_rect = h
        .get_by_role_and_label(Role::Button, "末尾付近から試聴")
        .rect();
    click_rect_real_pointer(&mut h, tail_rect);
    h.step();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Playing
    );
    let tail_pos_ms = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        tail_pos_ms >= 5000,
        "JumpTail must land near end of body before trailing silence; got {tail_pos_ms} ms"
    );

    // Press `[` shortcut -> jumps back to 0 ms.
    h.key_press(Key::OpenBracket);
    h.step();
    assert_eq!(h.state().playback.active.as_ref().unwrap().position_ms(), 0);

    // Press `L` (+2s) and `Shift+L` (+10s clamped) and `J` (-2s).
    h.key_press(Key::L);
    h.step();
    let after_l = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        (1950..=2050).contains(&after_l),
        "L must seek +2000ms; got {after_l}"
    );

    h.key_press(Key::J);
    h.step();
    let after_j = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        after_j <= 50,
        "J must seek back -2000ms to ~0; got {after_j}"
    );

    // Press `]` shortcut -> tail jump again.
    h.key_press(Key::CloseBracket);
    h.step();
    assert!(
        h.state().playback.active.as_ref().unwrap().position_ms() >= 5000,
        "] shortcut must jump to tail"
    );

    // Focus seek slider and press Home -> 0 ms, ArrowRight -> +2000 ms.
    h.get_by_role_and_label(Role::Slider, "再生位置").focus();
    h.run_steps(2);
    h.key_press(Key::Home);
    h.step();
    assert_eq!(h.state().playback.active.as_ref().unwrap().position_ms(), 0);
    h.key_press(Key::ArrowRight);
    h.step();
    let after_arrow = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        (1950..=2050).contains(&after_arrow),
        "ArrowRight on seek slider must step +2000ms; got {after_arrow}"
    );
}

#[test]
fn playback_pr2_volume_mute_and_ui_prefs_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let prefs_path = dir.path().join("ui_prefs.json");
    let wav = dir.path().join("01_vol.wav");
    write_playback_fixture_wav(&wav, 44_100, 300, 2000, 300);

    {
        let (mut h, _ctrl) = build_playback_app(
            1120.0,
            760.0,
            1.0,
            super::theme::ThemeMode::Ink,
            prefs_path.clone(),
        );
        drop_real_file(&mut h, &wav);
        wait_for_convert_files(&mut h, 1);
        let play_rect = h
            .get_by_role_and_label(Role::Button, "01_vol.wav を試聴")
            .rect();
        click_rect_real_pointer(&mut h, play_rect);
        wait_for_playback_ready(&mut h);

        // Toggle mute via M key -> effective_gain becomes 0, volume stays 1.0.
        h.key_press(Key::M);
        h.step();
        assert!(h.state().playback.muted);
        assert_eq!(h.state().playback.effective_gain(), 0.0);
        h.key_press(Key::M);
        h.step();
        assert!(!h.state().playback.muted);

        // Focus volume slider and step down 4x (-20% -> 80%).
        h.get_by_role_and_label(Role::Slider, "試聴音量").focus();
        h.run_steps(2);
        for _ in 0..4 {
            h.key_press(Key::ArrowDown);
            h.step();
        }
        assert!(
            (h.state().playback.volume - 0.80).abs() < 0.02,
            "4x ArrowDown on volume slider must lower volume to ~0.80; got {}",
            h.state().playback.volume
        );
        // Trigger close flush to persist ui_prefs.json immediately.
        let ctx = h.ctx.clone();
        h.state_mut().flush_playback_volume_preference(&ctx);
    }

    // Reload a fresh App with the same prefs_path and verify volume survived.
    let (h2, _ctrl2) =
        build_playback_app(1120.0, 760.0, 1.0, super::theme::ThemeMode::Ink, prefs_path);
    assert!(
        (h2.state().playback.volume - 0.80).abs() < 0.02,
        "persisted playback_volume must restore on next launch; got {}",
        h2.state().playback.volume
    );
}

#[test]
fn playback_pr2_shortcuts_space_non_destructive_trailing_esc_and_f6_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_keys.wav");
    write_playback_fixture_wav(&wav, 44_100, 400, 3000, 400);

    let (mut h, _ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    // 1. Space inside the table toggles row selection and does NOT start playback.
    tab_into_table(&mut h);
    press(&mut h, Key::Space);
    assert_eq!(h.state().session.selection.len(), 1);
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped,
        "Space in table must preserve row-selection toggle and never trigger playback"
    );

    // 2. When stopped, F6 cycle skips 試聴バー completely.
    let mut visited_stopped = Vec::new();
    for _ in 0..8 {
        h.key_press(Key::F6);
        h.run_ok();
        visited_stopped.push(focused(&h));
    }
    assert!(
        !visited_stopped.iter().any(|f| {
            matches!(
                f.as_ref().map(|(_, lbl)| lbl.as_str()),
                Some("一時停止" | "再生" | "読み込み中" | "再生位置" | "試聴を停止して閉じる")
            )
        }),
        "F6 must skip Region::Playback while dock is hidden; visited={visited_stopped:?}"
    );

    // 3. Ctrl+Space starts playback for focused/selected track.
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::Space);
    wait_for_playback_ready(&mut h);

    // 4. Trailing Esc priority: first Esc clears row selection (keeping playback alive),
    //    second Esc stops playback and closes the dock.
    assert!(!h.state().session.selection.is_empty());
    h.key_press(Key::Escape);
    h.step();
    assert!(
        h.state().session.selection.is_empty(),
        "first Esc must clear row selection before stopping playback"
    );
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Playing,
        "first Esc clearing selection must NOT stop playback"
    );

    // Verify F6 cycle NOW reaches Region::Playback while dock is open!
    let mut visited_open = Vec::new();
    for _ in 0..10 {
        h.key_press(Key::F6);
        h.step();
        visited_open.push(focused(&h));
    }
    assert!(
        visited_open.iter().any(|f| {
            matches!(
                f.as_ref().map(|(_, lbl)| lbl.as_str()),
                Some("一時停止" | "再生" | "読み込み中" | "再生位置" | "試聴を停止して閉じる")
            )
        }),
        "F6 must reach Region::Playback when dock is open; visited={visited_open:?}"
    );

    // Second Esc with nothing else open stops playback and hides dock.
    h.key_press(Key::Escape);
    h.run_ok();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped
    );
    assert!(
        h.query_by_role_and_label(Role::Region, "試聴バー")
            .is_none(),
        "trailing Esc must stop playback and hide the dock"
    );
}

#[test]
fn playback_pr2_a25_write_stop_and_lifecycle_cleanup_and_running_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let wav1 = dir.path().join("01_lock.wav");
    let wav2 = dir.path().join("02_keep.wav");
    write_playback_fixture_wav(&wav1, 44_100, 300, 2000, 300);
    write_playback_fixture_wav(&wav2, 44_100, 300, 2000, 300);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav1);
    drop_real_file(&mut h, &wav2);
    wait_for_convert_files(&mut h, 2);

    // Start playing track 1.
    let play1 = h
        .get_by_role_and_label(Role::Button, "01_lock.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play1);
    wait_for_playback_ready(&mut h);
    assert_eq!(ctrl.active_stream_count(), 1);

    // Removing the actively playing track via its row menu stops playback cleanly.
    let menu_btn = h
        .get_by_role_and_label(Role::Button, "01_lock.wav の操作メニュー")
        .rect();
    click_rect_real_pointer(&mut h, menu_btn);
    let remove_btn = h.get_by_role_and_label(Role::Button, "一覧から外す").rect();
    click_rect_real_pointer(&mut h, remove_btn);
    h.run_ok();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped
    );
    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while ctrl.active_stream_count() != 0 {
        assert!(
            std::time::Instant::now() < stop_deadline,
            "removing playing track must release audio stream"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // Start playing track 2, then switch to Tag Edit mode via header tab -> stops playback.
    let play2 = h
        .get_by_role_and_label(Role::Button, "02_keep.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play2);
    wait_for_playback_ready(&mut h);
    let meta_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut h, meta_tab);
    h.run_ok();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped
    );
    let switch_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while ctrl.active_stream_count() != 0 {
        assert!(
            std::time::Instant::now() < switch_deadline,
            "switching workspace must release audio stream"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // Switch back to Convert, start playing again, then start conversion -> synchronous StopForWrite (A25)!
    let conv_tab = h.get_by_role_and_label(Role::Tab, "変換").rect();
    click_rect_real_pointer(&mut h, conv_tab);
    h.run_ok();
    let play2_again = h
        .get_by_role_and_label(Role::Button, "02_keep.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play2_again);
    wait_for_playback_ready(&mut h);
    assert_eq!(ctrl.active_stream_count(), 1);

    // Output into a fresh subdir and click 「変換を開始」 directly.
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    h.state_mut().settings.output_dir = Some(out_dir.clone());
    h.step();
    let start_btn = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);

    // Wait for async planning (`Phase::Planning`) to transition into `Phase::Running` (or complete).
    // Gate A25 stops playback synchronously at the exact transition into `Phase::Running`
    // BEFORE any `Effect::Run` job is dispatched to the conversion worker.
    let plan_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while matches!(
        h.state().session.phase,
        crate::session::Phase::Planning { .. }
    ) {
        h.step();
        assert!(
            std::time::Instant::now() < plan_deadline,
            "planning timed out before entering Phase::Running"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // Playback must stop synchronously before conversion runs (zero active streams).
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped,
        "A25: starting conversion must stop playback synchronously before conversion begins"
    );
    assert_eq!(
        ctrl.active_stream_count(),
        0,
        "A25: audio stream & file handle must be released synchronously before write"
    );

    // Wait for conversion to finish cleanly (zero FileLocked errors).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle) {
        h.step();
        assert!(std::time::Instant::now() < deadline, "conversion timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        out_dir.join("02_keep.nomayeah.wav").exists(),
        "A25: conversion of previously playing WAV must succeed cleanly"
    );

    // Requeue track 2 and enter Phase::Running via Session state transition (without worker)
    // to verify row play button is disabled with an A19 Japanese reason while converting.
    let id2 = h.state().session.files[0].source_id;
    h.state_mut().session.apply(Command::RequeueTrack(id2));
    h.run_ok();
    let preview_btn = h.get_by_label("出力内容を確認…").rect();
    click_rect_real_pointer(&mut h, preview_btn);
    wait_for(&mut h, "この内容で変換を開始");
    let settings = h.state().settings.clone();
    let _ = h.state_mut().session.apply(Command::ProcessAll(settings));
    h.step();
    let row_btn = h.get_by_role_and_label(Role::Button, "02_keep.wav を試聴");
    assert!(row_btn.accesskit_node().is_disabled());
    let reason = row_btn
        .accesskit_node()
        .data()
        .description()
        .unwrap_or_default();
    assert_eq!(
        reason, "変換の実行中は試聴できません",
        "row play button while Running must carry A19 disabled reason"
    );
}

#[test]
fn playback_pr2_sc11_confirm_snapshot_playback_uses_frozen_plan_settings() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_confirm.wav");
    write_playback_fixture_wav(&wav, 44_100, 1200, 3000, 1200);

    let (mut h, _ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    h.state_mut().settings.head_ms = crate::session::SilenceMs::new(250);
    h.state_mut().settings.tail_ms = crate::session::SilenceMs::new(250);
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    // Open SC-11 confirmation view.
    let preview_btn = h.get_by_label("出力内容を確認…").rect();
    click_rect_real_pointer(&mut h, preview_btn);
    wait_for(&mut h, "この内容で変換を開始");

    // Click row [▷] inside SC-11 confirmation table.
    let row_play = h
        .get_by_role_and_label(Role::Button, "01_confirm.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, row_play);
    wait_for_playback_ready(&mut h);

    let locked = matches!(
        h.state().playback.active.as_ref().map(|a| &a.context),
        Some(
            crate::session::playback::ActivePlaybackContext::ConvertQueued {
                locked_settings: true,
                ..
            }
        )
    );
    assert!(
        locked,
        "SC-11 playback must freeze plan settings (locked_settings=true)"
    );

    // Mutating live settings behind the scenes must NOT alter the frozen SC-11 playback config.
    h.state_mut().settings.head_ms = crate::session::SilenceMs::new(900);
    h.step();
    if let Some(crate::session::playback::ActivePlaybackContext::ConvertQueued {
        normalize, ..
    }) = h.state().playback.active.as_ref().map(|a| &a.context)
    {
        assert_eq!(normalize.unwrap().head_ms, 250);
    } else {
        panic!("expected ConvertQueued playback context");
    }

    // Returning from confirm via 「設定に戻る」 unlocks playback and syncs live settings.
    let back_btn = h.get_by_role_and_label(Role::Button, "設定に戻る").rect();
    click_rect_real_pointer(&mut h, back_btn);
    h.step();
    if let Some(crate::session::playback::ActivePlaybackContext::ConvertQueued {
        normalize,
        locked_settings,
        ..
    }) = h.state().playback.active.as_ref().map(|a| &a.context)
    {
        assert!(!locked_settings);
        assert_eq!(normalize.unwrap().head_ms, 900);
    } else {
        panic!("expected unlocked ConvertQueued context after CancelPlan");
    }
}

#[test]
fn playback_pr2_sc13_completed_wav_ab_detail_drawer_and_sc19_error_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_done.wav");
    write_playback_fixture_wav(&wav, 44_100, 1200, 2500, 1200);
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    h.state_mut().settings.output_dir = Some(out_dir.clone());
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    // Run real conversion so track enters SC-13 Completed with a real WAV output on disk.
    let start_btn = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle) {
        h.step();
        assert!(std::time::Instant::now() < deadline, "conversion timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_ok();

    let out_wav = out_dir.join("01_done.nomayeah.wav");
    assert!(out_wav.exists(), "expected converted output WAV");

    // 1. Clicking row [▷] on a completed track defaults to AfterOutput(Wav) (real converted file).
    let row_play = h
        .get_by_role_and_label(Role::Button, "01_done.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, row_play);
    wait_for_playback_ready(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::AfterOutput(
            OutputFormatKind::Wav
        )),
        "completed WAV track must play real converted output by default"
    );

    // 2. Open SC-13 completion detail drawer and verify the WAV output play button exists.
    let id = h.state().session.files[0].source_id;
    h.state_mut().session.selection.select_only(id);
    h.state_mut().view.convert_detail_open = true;
    h.run_steps(2);
    assert!(
        h.query_by_role_and_label(Role::Button, "01_done.nomayeah.wav を一時停止（再生中）")
            .is_some(),
        "SC-13 detail drawer must expose active WAV output playback button"
    );

    // 3. Stop, delete the converted output WAV externally, then play again -> SC-19 error dock
    //    with 「変換前を試聴」 fallback that recovers cleanly to Before.
    h.state_mut().view.convert_detail_open = false;
    h.step();
    let close_dock = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_dock);
    h.run_ok();
    std::fs::remove_file(&out_wav).unwrap();

    let row_play_missing = h
        .get_by_role_and_label(Role::Button, "01_done.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, row_play_missing);
    wait_for_playback_error(&mut h);

    let fallback_btn = h
        .get_by_role_and_label(Role::Button, "変換前（元の音）を試聴")
        .rect();
    click_rect_real_pointer(&mut h, fallback_btn);
    wait_for_playback_ready(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(crate::session::playback::PlaybackMode::Before),
        "SC-19 fallback button must recover by playing the original WAV"
    );

    // 4. Mid-playback device disconnect injects SC-19 error dock; [✕] closes it cleanly.
    assert!(ctrl.inject_stream_error(
        crate::playback::wasapi::PlaybackDeviceError::DeviceDisconnected("unplugged".into())
    ));
    wait_for_playback_error(&mut h);
    let close_btn = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_btn);
    h.run_ok();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Stopped
    );
}

#[test]
fn playback_pr2_a24_h12_zero_repaint_non_playing_and_a23_zero_signal_fill() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_gates.wav");
    write_playback_fixture_wav(&wav, 44_100, 600, 2500, 600);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    // Play and wait until Playing.
    let play_rect = h
        .get_by_role_and_label(Role::Button, "01_gates.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, play_rect);
    wait_for_playback_ready(&mut h);
    assert!(
        h.state().playback.needs_periodic_repaint(),
        "Playing state must request periodic repaints for smooth playhead updates"
    );

    // A23: ZERO playback buttons or A/B segments may paint p.signal fill — both normally AND
    // when a batch tool panel is open (A20).
    let p = super::theme::palette(&h.ctx);
    let assert_no_signal_fill_in_playback_controls = |h: &App<'_>, label: &str| {
        let play_btn_rect = h.get_by_role_and_label(Role::Button, "一時停止").rect();
        let close_btn_rect = h
            .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
            .rect();
        let seek_rect = h.get_by_role_and_label(Role::Slider, "再生位置").rect();
        let dock_rect = play_btn_rect.union(close_btn_rect).union(seek_rect);
        let vol_rect = h
            .query_by_role_and_label(Role::Slider, "試聴音量")
            .map(|n| n.rect())
            .unwrap_or(egui::Rect::NOTHING);
        let row_play_rect = h
            .get_by_role_and_label(Role::Button, "01_gates.wav を一時停止（再生中）")
            .rect();

        fn walk_filled_signal(
            shape: &egui::Shape,
            signal: egui::Color32,
            out: &mut Vec<egui::Rect>,
        ) {
            match shape {
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk_filled_signal(s, signal, out);
                    }
                }
                egui::Shape::Rect(r)
                    if r.fill == signal && r.rect.width() >= 24.0 && r.rect.height() >= 24.0 =>
                {
                    out.push(r.rect);
                }
                _ => {}
            }
        }
        let mut signal_buttons = Vec::new();
        for cs in &h.output().shapes {
            walk_filled_signal(&cs.shape, p.signal, &mut signal_buttons);
        }
        for r in &signal_buttons {
            assert!(
                !r.intersects(dock_rect) || r.intersects(seek_rect) || r.intersects(vol_rect),
                "A23 ({label}): playback dock button must NEVER use p.signal fill; found {r:?}"
            );
            assert!(
                !r.intersects(row_play_rect),
                "A23 ({label}): row play button must NEVER use p.signal fill; found {r:?}"
            );
        }
    };
    assert_no_signal_fill_in_playback_controls(&h, "SC-17 normal");

    // Also open a batch tool panel while playing (A20 + A23).
    h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
    h.state_mut().view.convert_tools.active_tool = Some(super::tools::ToolKind::ReplaceClean);
    h.step();
    assert_no_signal_fill_in_playback_controls(&h, "SC-17 + BatchEdit tool open");

    // A24 / H12: Pause -> zero periodic repaint AND Harness::try_run settles within max_steps=4!
    h.key_press(Key::P);
    h.step();
    assert_eq!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Paused
    );
    assert!(!h.state().playback.needs_periodic_repaint());
    h.try_run().expect(
        "A24/H12: Paused state must settle within Harness max_steps=4 with 0 periodic repaints",
    );

    // A24 / H12: Error state -> zero periodic repaint AND Harness::try_run settles within max_steps=4!
    ctrl.set_open_error(Some(
        crate::playback::wasapi::PlaybackDeviceError::NoOutputDevice,
    ));
    h.key_press(Key::P);
    wait_for_playback_error(&mut h);
    assert!(!h.state().playback.needs_periodic_repaint());
    h.try_run().expect(
        "A24/H12: Error state must settle within Harness max_steps=4 with 0 periodic repaints",
    );
}

// ============================================================================
// PR 3 Multi-Format Completed A/B (SC-18) & Tag Edit Simple Playback (SM-15)
// ============================================================================

fn wait_for_playback_playing(h: &mut App<'_>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.state().playback.status != crate::session::playback::PlaybackStatus::Playing
        || h.state()
            .playback
            .active
            .as_ref()
            .is_none_or(|a| a.sample_rate == 0)
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for playback Playing; current status={:?}",
            h.state().playback.status
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn wait_for_metadata_items(h: &mut App<'_>, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while h.state().metadata.items.len() < count || h.state().metadata.is_busy() {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {count} metadata items (have {}, busy={})",
            h.state().metadata.items.len(),
            h.state().metadata.is_busy()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn playback_pr3_sc18_four_format_completed_ab_dropdown_and_detail_drawer() {
    use crate::pipeline::OutputFormatKind;
    use crate::session::playback::{PlaybackMode, PlaybackStatus};

    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("01_fourfmt.wav");
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    write_playback_fixture_wav(&wav, 48_000, 1200, 4000, 1400);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    // Enable all 4 output formats (WAV, MP3, OGG, FLAC).
    h.state_mut().settings.formats = crate::session::FormatSet::only(OutputFormatKind::Wav)
        .with(OutputFormatKind::Mp3)
        .with(OutputFormatKind::Ogg)
        .with(OutputFormatKind::Flac);
    h.state_mut().settings.output_dir = Some(out_dir.clone());
    drop_real_file(&mut h, &wav);
    wait_for_convert_files(&mut h, 1);

    let start_btn = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle)
        || h.state().session.files.len() < 4
        || h.state()
            .session
            .files
            .iter()
            .any(|f| !matches!(f.status, crate::session::Status::Done(_)))
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "4-format conversion timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_ok();

    // 1. Click row play button -> defaults to AfterOutput(Wav) and produces audible samples in body.
    let row_play = h
        .get_by_role_and_label(Role::Button, "01_fourfmt.wav を試聴")
        .rect();
    click_rect_real_pointer(&mut h, row_play);
    wait_for_playback_playing(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(PlaybackMode::AfterOutput(OutputFormatKind::Wav))
    );
    // Seek past the 500 ms normalized head silence into the 440 Hz tone body.
    h.key_press(Key::L);
    h.step();
    let seek_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut peak = 0.0_f32;
    while std::time::Instant::now() < seek_deadline {
        let samples = ctrl.pump_frames(2_048);
        peak = samples.iter().fold(peak, |a, &s| a.max(s.abs()));
        if peak > 0.05 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        peak > 0.05,
        "WAV body must produce audible output after seek (peak={peak})"
    );

    // 2. Multi-format dropdown switches to MP3, OGG, and FLAC and renders audible audio for each.
    for (current_label, next_item, expected_fmt) in [
        (
            "変換後（出力ファイル・WAV）",
            "変換後 (MP3)",
            OutputFormatKind::Mp3,
        ),
        (
            "変換後（出力ファイル・MP3）",
            "変換後 (OGG)",
            OutputFormatKind::Ogg,
        ),
        (
            "変換後（出力ファイル・OGG）",
            "変換後 (FLAC)",
            OutputFormatKind::Flac,
        ),
    ] {
        let after_btn = h
            .get_by_role_and_label(Role::RadioButton, current_label)
            .rect();
        click_rect_real_pointer(&mut h, after_btn);
        h.step();
        let item_rect = h.get_by_role_and_label(Role::Button, next_item).rect();
        click_rect_real_pointer(&mut h, item_rect);
        wait_for_playback_playing(&mut h);
        assert_eq!(
            h.state().playback.active.as_ref().map(|a| a.mode),
            Some(PlaybackMode::AfterOutput(expected_fmt)),
            "dropdown switch to {next_item}"
        );
        let pcm = ctrl.pump_frames(4_096);
        let fpeak = pcm.iter().fold(0.0_f32, |a, &s| a.max(s.abs()));
        assert!(
            fpeak > 0.05,
            "{expected_fmt:?} must produce audible PCM output (peak={fpeak}, active={:?}, live={:?})",
            h.state().playback.active.as_ref().map(|a| (a.mode, a.sample_rate, a.position_frames, a.total_frames)),
            h.state().playback_worker.live_position()
        );
    }

    // 3. `B` key toggles AfterOutput(Flac) <-> Before (original WAV) and back.
    h.key_press(Key::B);
    h.step();
    wait_for_playback_playing(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(PlaybackMode::Before)
    );
    h.key_press(Key::B);
    h.step();
    wait_for_playback_playing(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(PlaybackMode::AfterOutput(OutputFormatKind::Flac))
    );

    // 4. `]` jump-to-tail on completed FLAC moves playhead cleanly near tail.
    h.key_press(Key::CloseBracket);
    h.step();
    let tail_ms = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        tail_ms >= 1_000,
        "JumpTail on completed FLAC should advance into body/tail pre-roll; got {tail_ms}ms"
    );

    // 5. Open SC-13 detail drawer -> ALL 4 completed format play buttons exist and work!
    let row_name_rect = h.get_by_role_and_label(Role::Cell, "01_fourfmt.wav").rect();
    click_rect_real_pointer(&mut h, row_name_rect);
    h.step();
    for out_name in [
        "01_fourfmt.nomayeah.wav を試聴",
        "01_fourfmt.nomayeah.mp3 を試聴",
        "01_fourfmt.nomayeah.ogg を試聴",
        "01_fourfmt.nomayeah.flac を一時停止（再生中）",
    ] {
        assert!(
            h.query_by_role_and_label(Role::Button, out_name).is_some(),
            "SC-13 detail drawer must show play button for {out_name}"
        );
    }
    // Scroll the detail drawer so the 3rd format (OGG) is inside the visible drawer clip rect, then click.
    for _ in 0..8 {
        let r = h
            .get_by_role_and_label(Role::Button, "01_fourfmt.nomayeah.ogg を試聴")
            .rect();
        if r.top() >= 80.0 && r.bottom() <= 680.0 {
            break;
        }
        h.input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(980.0, 350.0)));
        h.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -120.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
    }
    // Allow one settle frame after wheel scroll before clicking with real pointer.
    h.step();
    let ogg_btn = h
        .get_by_role_and_label(Role::Button, "01_fourfmt.nomayeah.ogg を試聴")
        .rect();
    assert!(
        ogg_btn.bottom() <= 700.0,
        "OGG detail play button should scroll into view; got {ogg_btn:?}"
    );
    click_rect_real_pointer(&mut h, ogg_btn);
    wait_for_playback_playing(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(PlaybackMode::AfterOutput(OutputFormatKind::Ogg))
    );

    // 6. Delete output MP3 externally -> scroll MP3 detail play into view & click -> SC-19 error dock -> recover to Before.
    let close_btn = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_btn);
    h.run_ok();
    assert_eq!(h.state().playback.status, PlaybackStatus::Stopped);

    std::fs::remove_file(out_dir.join("01_fourfmt.nomayeah.mp3")).unwrap();
    for _ in 0..12 {
        let r = h
            .get_by_role_and_label(Role::Button, "01_fourfmt.nomayeah.mp3 を試聴")
            .rect();
        if r.top() >= 124.0 && r.bottom() <= 680.0 {
            break;
        }
        let delta_y = if r.top() < 124.0 { 120.0 } else { -120.0 };
        h.input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(980.0, 350.0)));
        h.input_mut().events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, delta_y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
    }
    h.step();
    let mp3_btn = h
        .get_by_role_and_label(Role::Button, "01_fourfmt.nomayeah.mp3 を試聴")
        .rect();
    assert!(
        mp3_btn.top() >= 124.0 && mp3_btn.bottom() <= 680.0,
        "MP3 detail play button should scroll into view; got {mp3_btn:?}"
    );
    click_rect_real_pointer(&mut h, mp3_btn);
    wait_for_playback_error(&mut h);
    let recover = h
        .get_by_role_and_label(Role::Button, "変換前（元の音）を試聴")
        .rect();
    click_rect_real_pointer(&mut h, recover);
    wait_for_playback_playing(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().map(|a| a.mode),
        Some(PlaybackMode::Before)
    );
}

#[test]
fn playback_pr3_sm15_tag_edit_simple_playback_all_formats_shortcuts_and_narrow_ui() {
    use crate::audio::{Mp3BitrateMode, Mp3CbrKbps};
    use crate::pipeline::{convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions};
    use crate::session::playback::PlaybackStatus;

    let dir = tempfile::tempdir().unwrap();
    let wav_path = dir.path().join("01_track.wav");
    write_playback_fixture_wav(&wav_path, 48_000, 0, 2000, 0);

    let mp3_path = dir.path().join("02_track.mp3");
    convert(&ConvertJob {
        input: wav_path.clone(),
        output: mp3_path.clone(),
        normalize: None,
        format: OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    let ogg_path = dir.path().join("03_track.ogg");
    convert(&ConvertJob {
        input: wav_path.clone(),
        output: ogg_path.clone(),
        normalize: None,
        format: OutputFormat::Ogg {
            quality: OggQuality::new(5).unwrap(),
            mono: false,
        },
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();
    let flac_path = dir.path().join("04_track.flac");
    convert(&ConvertJob {
        input: wav_path.clone(),
        output: flac_path.clone(),
        normalize: None,
        format: OutputFormat::Flac,
        copy_metadata: false,
        keep_c2pa: false,
        metadata_patch: None,
        metadata_options: OutputMetadataOptions::default(),
    })
    .unwrap();

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs.json"),
    );
    let tag_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut h, tag_tab);
    h.run_ok();

    h.state_mut()
        .apply_metadata(crate::session::metadata::MetadataCommand::ScanPaths {
            paths: vec![
                wav_path.clone(),
                mp3_path.clone(),
                ogg_path.clone(),
                flac_path.clone(),
            ],
            recursive: false,
        });
    wait_for_metadata_items(&mut h, 4);

    // 1. Wide Tag Edit shows 「再生列」 header and per-row 「〜 を再生」 play buttons (not 試聴).
    assert!(
        h.query_by_role_and_label(Role::ColumnHeader, "再生列")
            .is_some(),
        "Tag Edit wide table must show 再生列 header"
    );

    // 2. Play all 4 formats (WAV / MP3 / OGG / FLAC): verify format badge, zero A/B & jumps, audible PCM.
    for (file_name, fmt_badge) in [
        ("01_track.wav", "形式 WAV"),
        ("02_track.mp3", "形式 MP3"),
        ("03_track.ogg", "形式 OGG"),
        ("04_track.flac", "形式 FLAC"),
    ] {
        let play_btn = h
            .get_by_role_and_label(Role::Button, &format!("{file_name} を再生"))
            .rect();
        click_rect_real_pointer(&mut h, play_btn);
        wait_for_playback_playing(&mut h);
        assert_eq!(
            h.state()
                .playback
                .active
                .as_ref()
                .map(|a| a.file_name.as_str()),
            Some(file_name),
            "active track must match clicked row"
        );
        assert!(
            h.query_by_role_and_label(Role::Region, "再生バー")
                .is_some(),
            "Tag Edit playback dock must expose 再生バー region"
        );
        assert!(
            h.query_by_role_and_label(Role::Label, fmt_badge).is_some(),
            "Tag Edit playback dock must show format badge {fmt_badge}"
        );
        assert!(
            h.query_by_role_and_label(Role::RadioGroup, "試聴の切り替え")
                .is_none(),
            "Tag Edit simple playback must NOT show A/B switch"
        );
        assert!(
            h.query_by_role_and_label(Role::Button, "冒頭から試聴")
                .is_none(),
            "Tag Edit simple playback must NOT show 冒頭 jump button"
        );
        let pcm = ctrl.pump_frames(4_096);
        let peak = pcm.iter().fold(0.0_f32, |a, &s| a.max(s.abs()));
        assert!(
            peak > 0.05,
            "Tag Edit {file_name} must render audible PCM (peak={peak})"
        );
    }

    // 3. B / [ / ] are inert in Tag Edit; P pauses with 0 periodic repaints (A24/H12) and 0 signal fill (A23).
    h.step();
    let pos_before = h.state().playback.active.as_ref().unwrap().position_frames;
    assert!(pos_before > 0, "pumped audio must advance playhead");
    h.key_press(Key::B);
    h.key_press(Key::OpenBracket);
    h.key_press(Key::CloseBracket);
    h.step();
    assert_eq!(
        h.state().playback.active.as_ref().unwrap().position_frames,
        pos_before,
        "B / [ / ] must be inert in Tag Edit simple playback"
    );

    // A23: zero p.signal fill inside Tag Edit playback dock or row play button.
    let p = super::theme::palette(&h.ctx);
    let dock_pause = h.get_by_role_and_label(Role::Button, "一時停止").rect();
    let dock_close = h
        .get_by_role_and_label(Role::Button, "再生を停止して閉じる")
        .rect();
    let seek_rect = h.get_by_role_and_label(Role::Slider, "再生位置").rect();
    let vol_rect = h
        .query_by_role_and_label(Role::Slider, "再生音量")
        .map(|n| n.rect())
        .unwrap_or(egui::Rect::NOTHING);
    let dock_rect = dock_pause.union(dock_close).union(seek_rect);
    fn walk_signal_rects(shape: &egui::Shape, sig: egui::Color32, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk_signal_rects(s, sig, out)),
            egui::Shape::Rect(r)
                if r.fill == sig && r.rect.width() >= 24.0 && r.rect.height() >= 24.0 =>
            {
                out.push(r.rect);
            }
            _ => {}
        }
    }
    let mut sig_rects = Vec::new();
    for cs in &h.output().shapes {
        walk_signal_rects(&cs.shape, p.signal, &mut sig_rects);
    }
    for r in &sig_rects {
        assert!(
            !r.intersects(dock_rect) || r.intersects(seek_rect) || r.intersects(vol_rect),
            "A23: Tag Edit playback button must never paint signal fill: {r:?}"
        );
    }

    // Pause with P -> A24/H12 zero repaint & try_run settles in <= 4 steps.
    h.key_press(Key::P);
    h.step();
    assert_eq!(h.state().playback.status, PlaybackStatus::Paused);
    assert!(!h.state().playback.needs_periodic_repaint());
    h.try_run()
        .expect("A24/H12: Paused Tag Edit playback must settle within max_steps=4");

    // 4. Space on table cell still toggles selection without toggling playback; Ctrl+Space resumes.
    // The grid tab-stop follows the last-clicked row (items[3] = 04_track.flac).
    let target_id = h.state().metadata.items[3].id;
    let selected_before = h.state().metadata.selection.contains(target_id);
    tab_into_table(&mut h);
    press(&mut h, Key::Space);
    assert_ne!(
        h.state().metadata.selection.contains(target_id),
        selected_before,
        "Space in Tag Edit table must still toggle row selection"
    );
    assert_eq!(
        h.state().playback.status,
        PlaybackStatus::Paused,
        "Space in Tag Edit table must NOT hijack playback"
    );
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::Space);
    h.step();
    assert_eq!(h.state().playback.status, PlaybackStatus::Playing);

    // 5. Removing active playing track stops playback cleanly.
    let playing_id = h.state().metadata.items[3].id; // 04_track.flac
    h.state_mut()
        .apply_metadata(crate::session::metadata::MetadataCommand::RemoveEntry(
            playing_id,
        ));
    h.step();
    assert_eq!(
        h.state().playback.status,
        PlaybackStatus::Stopped,
        "removing active Tag Edit track must stop playback"
    );

    // 6. Ctrl+Space when stopped starts selected/first visible track; switching tabs stops playback.
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::Space);
    wait_for_playback_playing(&mut h);
    let conv_tab = h.get_by_role_and_label(Role::Tab, "変換").rect();
    click_rect_real_pointer(&mut h, conv_tab);
    h.run_ok();
    assert_eq!(
        h.state().playback.status,
        PlaybackStatus::Stopped,
        "switching from Tag Edit to Convert must stop playback"
    );

    // 7. Narrow V4 (480×373 @ 150%): Play column hidden, row ⋯ menu & single-track inspector play work, 40 pt dock.
    let (mut narrow, _nctrl) = build_playback_app(
        480.0,
        373.0,
        1.5,
        super::theme::ThemeMode::Paper,
        dir.path().join("ui_prefs_v4.json"),
    );
    let tag_tab_v4 = narrow.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut narrow, tag_tab_v4);
    narrow.run_ok();
    narrow
        .state_mut()
        .apply_metadata(crate::session::metadata::MetadataCommand::ScanPaths {
            paths: vec![mp3_path.clone()],
            recursive: false,
        });
    wait_for_metadata_items(&mut narrow, 1);

    assert!(
        narrow
            .query_by_role_and_label(Role::ColumnHeader, "再生列")
            .is_none(),
        "V4 (< 620 pt) Tag Edit table must hide 再生列"
    );
    // Row ⋯ menu exposes 「再生する」.
    let menu_btn = narrow
        .get_by_role_and_label(Role::Button, "02_track.mp3 の操作メニュー")
        .rect();
    click_rect_real_pointer(&mut narrow, menu_btn);
    narrow.step();
    let play_item = narrow
        .get_by_role_and_label(Role::Button, "再生する")
        .rect();
    click_rect_real_pointer(&mut narrow, play_item);
    wait_for_playback_playing(&mut narrow);
    assert_eq!(
        super::playback_bar::dock_height(&narrow.ctx, &narrow.state().playback),
        40.0,
        "V4 Tag Edit dock must collapse to 40 pt single-row"
    );

    // Open narrow inspector drawer -> single-track mini play button is shown & works.
    let edit_btn = narrow.get_by_role_and_label(Role::Button, "編集").rect();
    click_rect_real_pointer(&mut narrow, edit_btn);
    narrow.step();
    let mini_pause = narrow
        .get_by_role_and_label(Role::Button, "02_track.mp3 を一時停止（再生中）")
        .rect();
    assert!(mini_pause.width() >= 32.0 && mini_pause.height() >= 32.0);
    click_rect_real_pointer(&mut narrow, mini_pause);
    narrow.step();
    assert_eq!(narrow.state().playback.status, PlaybackStatus::Paused);
}

/// Real-UI regression test covering cross-review Must-Fix #2 & #3:
/// - #2: Converting Batch 1 (A.wav @ head=500 ms, fade=2000 ms) and then Batch 2 (B.wav @ head=3000 ms,
///   fade=500 ms) must preserve A.wav's own conversion-time target silence & fade length when A.wav is
///   played from the track sheet row button, the completed detail drawer, OR keyboard `P`/`Ctrl+Space`.
/// - #3: On the confirmation view (`SC-11`, `Phase::Ready`) showing only newly added `B.wav`,
///   clearing selection and pressing real `P` or `Ctrl+Space` must start visible `B.wav` (using the
///   frozen `Plan.settings`), NEVER hidden already-completed `A.wav`.
#[test]
fn playback_fix_two_batches_preserve_per_row_completed_ab_and_confirm_keyboard_uses_visible_plan() {
    use crate::session::playback::{
        ActivePlaybackContext, PlaybackMode, PlaybackStatus, PlaybackTrackKey,
    };
    use crate::session::SilenceMs;

    let dir = tempfile::tempdir().unwrap();
    let wav_a = dir.path().join("A.wav");
    let wav_b = dir.path().join("B.wav");
    // 1000 ms lead silence + 5000 ms loud body + 1000 ms tail silence so body sync & fade are unambiguous.
    write_playback_fixture_wav(&wav_a, 44_100, 1_000, 5_000, 1_000);
    write_playback_fixture_wav(&wav_b, 44_100, 1_000, 5_000, 1_000);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs_batches.json"),
    );

    // --- Batch 1: Convert A.wav with head=500 ms, tail=500 ms, fade=2000 ms (WAV + FLAC) ---
    h.state_mut().settings.head_ms = SilenceMs::new(500);
    h.state_mut().settings.tail_ms = SilenceMs::new(500);
    h.state_mut().settings.fade_out = Some(crate::session::FadeOut::new(2_000, -35.0, 500));
    let flac_cb = h.get_by_role_and_label(Role::CheckBox, "FLAC").rect();
    click_rect_real_pointer(&mut h, flac_cb);
    h.run_ok();
    drop_real_file(&mut h, &wav_a);
    wait_for_convert_files(&mut h, 1);

    let start_btn = h.get_by_role_and_label(Role::Button, "変換を開始").rect();
    click_rect_real_pointer(&mut h, start_btn);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle)
        || h.state().session.last_summary.is_none()
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "Batch 1 conversion never completed"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(h.state().session.last_summary.as_ref().unwrap().failed, 0);

    // --- Batch 2: Add B.wav with head=3000 ms, tail=2000 ms, fade=500 ms -> open Confirmation (SC-11) ---
    h.state_mut().settings.head_ms = SilenceMs::new(3_000);
    h.state_mut().settings.tail_ms = SilenceMs::new(2_000);
    h.state_mut().settings.fade_out = Some(crate::session::FadeOut::new(500, -35.0, 500));
    drop_real_file(&mut h, &wav_b);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h
        .state()
        .session
        .files
        .iter()
        .any(|f| f.source.name == "B.wav")
    {
        h.run_ok();
        assert!(std::time::Instant::now() < deadline, "B.wav never appeared");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let id_a = h
        .state()
        .session
        .files
        .iter()
        .find(|f| f.source.name == "A.wav")
        .unwrap()
        .source_id;
    let id_b = h
        .state()
        .session
        .files
        .iter()
        .find(|f| f.source.name == "B.wav")
        .unwrap()
        .source_id;

    let confirm_btn = h
        .get_by_role_and_label(Role::Button, "出力内容を確認…")
        .rect();
    click_rect_real_pointer(&mut h, confirm_btn);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(h.state().session.phase, crate::session::Phase::Ready(_)) {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "Plan Ready never arrived"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.run_ok();

    // Must-Fix #3: Clear selection on Confirmation screen (where ONLY B.wav is shown) and press real `P`!
    h.state_mut().apply(Command::ClearSelection);
    h.run_ok();
    assert_eq!(h.state().playback.status, PlaybackStatus::Stopped);

    h.key_press(Key::P);
    wait_for_playback_ready(&mut h);
    {
        let active = h.state().playback.active.as_ref().expect("active playback");
        assert_eq!(
            active.file_name, "B.wav",
            "Confirm screen `P` must play visible planned row B.wav, NOT hidden A.wav"
        );
        assert_eq!(active.key, PlaybackTrackKey::ConvertTrack(id_b));
        match &active.context {
            ActivePlaybackContext::ConvertQueued {
                normalize,
                locked_settings,
                ..
            } => {
                assert!(
                    *locked_settings,
                    "SC-11 keyboard playback must lock plan settings"
                );
                assert_eq!(normalize.map(|c| c.head_ms), Some(3_000));
            }
            other => panic!("expected locked ConvertQueued on SC-11, got {other:?}"),
        }
    }

    // Stop via close button and verify `Ctrl+Space` on SC-11 also picks B.wav (even if A.wav were selected!).
    let close_btn = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_btn);
    h.run_ok();
    h.state_mut().apply(Command::SelectOnly(id_a));
    h.run_ok();
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::Space);
    wait_for_playback_ready(&mut h);
    assert_eq!(
        h.state().playback.active.as_ref().unwrap().file_name,
        "B.wav",
        "Confirm screen Ctrl+Space must ignore hidden selection A.wav and play visible B.wav"
    );

    // Run Batch 2 conversion from confirmation view.
    let go_btn = h
        .get_by_role_and_label(Role::Button, "この内容で変換を開始")
        .rect();
    click_rect_real_pointer(&mut h, go_btn);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle)
        || h.state()
            .session
            .files
            .iter()
            .any(|f| !matches!(f.status, crate::session::Status::Done(_)))
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "Batch 2 conversion never completed"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.run_ok();

    // --- Must-Fix #2: Click A.wav's real row play button -> MUST use Batch 1's 500 ms (NOT Batch 2's 3000 ms)! ---
    let play_a_btn = h.get_by_role_and_label(Role::Button, "A.wav を試聴").rect();
    click_rect_real_pointer(&mut h, play_a_btn);
    wait_for_playback_playing(&mut h);
    let _ = ctrl.pump_frames(1_024);

    let assert_row_a_timing = |app: &super::App, via: &str| {
        let active = app.playback.active.as_ref().expect("active");
        assert_eq!(active.key, PlaybackTrackKey::ConvertTrack(id_a), "{via}");
        match &active.context {
            ActivePlaybackContext::ConvertCompleted {
                normalize, timing, ..
            } => {
                let t = timing.expect("completed timing for A.wav");
                assert_eq!(
                    t.target_head_ms, 500,
                    "{via}: A.wav must preserve its own 500 ms head target, not Batch 2's 3000 ms"
                );
                assert_eq!(t.target_tail_ms, 500, "{via}: A.wav tail target");
                assert_eq!(t.fade_len_ms, 2_000, "{via}: A.wav fade length");
                assert_eq!(
                    normalize.map(|c| c.head_ms),
                    Some(500),
                    "{via}: A.wav normalize"
                );
            }
            other => panic!("{via}: expected ConvertCompleted for A.wav, got {other:?}"),
        }
    };
    assert_row_a_timing(h.state(), "track sheet row button");

    // Verify A/B coordinate mapping on A.wav in unclamped body (2500 ms AfterOutput -> ~3000 ms Before, NOT ~500 ms!).
    let sr_a = h.state().playback.active.as_ref().unwrap().sample_rate;
    let frame_2500ms = crate::audio::normalize::frames_for_duration(2_500, u64::from(sr_a));
    h.state_mut()
        .apply_playback(crate::session::playback::PlaybackCommand::SeekFrame(
            frame_2500ms,
        ));
    h.step();
    let _ = ctrl.pump_frames(512);
    h.key_press(Key::B);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.state().playback.status != PlaybackStatus::Playing
        || h.state().playback.active.as_ref().map(|a| a.mode) != Some(PlaybackMode::Before)
    {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "A/B switch to Before timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let pos_before_ms = h.state().playback.active.as_ref().unwrap().position_ms();
    // Body offset = 2500 - 500 = 2000 ms; detected_head ~ 1000 ms -> Before position ~ 3000 ms (under old 3000 ms bug it snapped to 0 ms!).
    assert!(
        (2_700..=3_400).contains(&pos_before_ms),
        "A.wav A/B switch must land at ~3000 ms in Before (using 500 ms target_head), got {pos_before_ms} ms"
    );

    // Stop, select A.wav, and start via keyboard `P` -> MUST match row button (500 ms).
    let close_btn = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_btn);
    h.run_ok();
    h.state_mut().apply(Command::SelectOnly(id_a));
    h.run_ok();
    h.key_press(Key::P);
    wait_for_playback_playing(&mut h);
    assert_row_a_timing(h.state(), "keyboard P");

    // Open A.wav's completed detail drawer and click its FLAC play button -> MUST also match 500 ms.
    let close_btn = h
        .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
        .rect();
    click_rect_real_pointer(&mut h, close_btn);
    h.run_ok();
    h.state_mut().view.convert_detail_open = true;
    h.run_ok();
    let flac_detail_btn = h
        .get_by_role_and_label(Role::Button, "A.nomayeah.flac を試聴")
        .rect();
    click_rect_real_pointer(&mut h, flac_detail_btn);
    wait_for_playback_playing(&mut h);
    assert_row_a_timing(h.state(), "completed detail drawer");

    // Finally click B.wav's row button -> MUST use Batch 2's 3000 ms / 2000 ms / 500 ms!
    h.state_mut().view.convert_detail_open = false;
    h.run_ok();
    let play_b_btn = h.get_by_role_and_label(Role::Button, "B.wav を試聴").rect();
    click_rect_real_pointer(&mut h, play_b_btn);
    wait_for_playback_playing(&mut h);
    match &h.state().playback.active.as_ref().unwrap().context {
        ActivePlaybackContext::ConvertCompleted { timing, .. } => {
            let t = timing.expect("completed timing for B.wav");
            assert_eq!(t.target_head_ms, 3_000);
            assert_eq!(t.target_tail_ms, 2_000);
            assert_eq!(t.fade_len_ms, 500);
        }
        other => panic!("expected ConvertCompleted for B.wav, got {other:?}"),
    }
}

/// Real-UI regression test covering cross-review Must-Fix #11:
/// While the Tag Edit Save Confirmation view (`SM-12`, `MetadataPhase::PreviewingSave`) is open
/// with the playback dock visible and focus outside text inputs, `J` / `L` (±2 s) and
/// `Shift+J` / `Shift+L` (±10 s) must seek cleanly.
#[test]
fn playback_fix_sm12_save_confirm_supports_j_l_and_shift_j_l_seek_keys() {
    use crate::session::playback::PlaybackStatus;

    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("sm12_seek.wav");
    // 18-second WAV so +2s, +10s, -2s, -10s stay comfortably inside [0, 18000] ms.
    write_playback_fixture_wav(&wav, 44_100, 0, 18_000, 0);

    let (mut h, ctrl) = build_playback_app(
        1120.0,
        760.0,
        1.0,
        super::theme::ThemeMode::Ink,
        dir.path().join("ui_prefs_sm12.json"),
    );

    // 1. Switch to Tag Edit and load real WAV.
    let tag_tab = h.get_by_role_and_label(Role::Tab, "タグ編集").rect();
    click_rect_real_pointer(&mut h, tag_tab);
    h.run_ok();
    drop_real_file(&mut h, &wav);
    wait_for_metadata_items(&mut h, 1);

    // 2. Start playing via real row button, then pause at ~100 ms so playhead stays deterministic.
    let play_btn = h
        .get_by_role_and_label(Role::Button, "sm12_seek.wav を再生")
        .rect();
    click_rect_real_pointer(&mut h, play_btn);
    wait_for_playback_playing(&mut h);
    let _ = ctrl.pump_frames(4_410); // ~100 ms
    h.step();

    // 3. Edit Title and open Save Confirmation (`SM-12`) via Ctrl+S.
    let title_box = h.get_by_label("タイトル").rect();
    click_rect_real_pointer(&mut h, title_box);
    h.step();
    h.get_by_label("タイトル").type_text("SM12 Seek Check");
    h.step();
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::S);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(
        h.state().metadata.phase,
        crate::session::metadata::MetadataPhase::PreviewingSave(_)
    ) {
        h.step();
        assert!(
            std::time::Instant::now() < deadline,
            "SM-12 Save Confirmation never opened"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.step();
    assert!(
        h.query_by_role_and_label(Role::Region, "再生バー")
            .is_some(),
        "dock must remain visible in SM-12"
    );

    // Focus seek slider (outside any text input), mirroring the review's exact reproduction path.
    let slider = h.get_by_role_and_label(Role::Slider, "再生位置");
    let slider_rect = slider.rect();
    // Click near the very left edge so we know the exact starting position (< 500 ms).
    let left_pt = egui::pos2(slider_rect.left() + 4.0, slider_rect.center().y);
    h.input_mut()
        .events
        .push(egui::Event::PointerMoved(left_pt));
    h.input_mut().events.push(egui::Event::PointerButton {
        pos: left_pt,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    h.input_mut().events.push(egui::Event::PointerButton {
        pos: left_pt,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    // Pause so real-time ticks don't drift during key checks.
    h.key_press(Key::P);
    h.step();
    assert_eq!(h.state().playback.status, PlaybackStatus::Paused);
    let t0 = h.state().playback.active.as_ref().unwrap().position_ms();

    // Press `L` (+2 s).
    h.key_press(Key::L);
    h.step();
    let t_l = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        t_l.abs_diff(t0 + 2_000) <= 50,
        "SM-12 `L` must seek +2000 ms (before={t0}, after={t_l})"
    );

    // Press `Shift+L` (+10 s).
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::L);
    h.step();
    let t_sl = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        t_sl.abs_diff(t_l + 10_000) <= 50,
        "SM-12 `Shift+L` must seek +10000 ms (before={t_l}, after={t_sl})"
    );

    // Press `J` (-2 s).
    h.key_press(Key::J);
    h.step();
    let t_j = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        t_j.abs_diff(t_sl - 2_000) <= 50,
        "SM-12 `J` must seek -2000 ms (before={t_sl}, after={t_j})"
    );

    // Press `Shift+J` (-10 s).
    h.key_press_modifiers(egui::Modifiers::SHIFT, Key::J);
    h.step();
    let t_sj = h.state().playback.active.as_ref().unwrap().position_ms();
    assert!(
        t_sj.abs_diff(t_j.saturating_sub(10_000)) <= 50,
        "SM-12 `Shift+J` must seek -10000 ms (before={t_j}, after={t_sj})"
    );
}
