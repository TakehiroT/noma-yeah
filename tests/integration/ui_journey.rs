//! Whole journeys through the window with the real worker and real files,
//! ported from the WebdriverIO specs (journey, real-wav-output, ogg-output).
//! Files enter the way an Explorer drop does; everything else is a click on
//! a widget found by its Japanese name.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::accesskit::Role;
use egui::{vec2, Key, Modifiers};
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use egui_kittest::Harness;
use sha2::{Digest, Sha256};
use wav_silence_normalizer_lib::audio::riff::RiffFile;
use wav_silence_normalizer_lib::metadata::read_metadata;
use wav_silence_normalizer_lib::ui::App;

const FIXTURE: &[u8] = include_bytes!("../fixtures/metadata.wav");
const FIXTURE_SHA256: &str = "9a9c9dc4bcd49c51a3a179a71ee0c2834dd56e080703b634d0c91f6faf43ed19";

fn window() -> Harness<'static, App> {
    Harness::builder()
        .with_size(vec2(960.0, 1600.0))
        .build_eframe(|cc| App::new(cc))
}

fn fixture_in(dir: &Path) -> PathBuf {
    let path = dir.join("metadata.wav");
    std::fs::write(&path, FIXTURE).unwrap();
    path
}

fn sha256(path: &Path) -> String {
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn drop_file(h: &mut Harness<'_, App>, path: &Path) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("the app reads paths, not bytes".to_owned())
        }
    }
    h.input_mut()
        .dropped_files
        .push(Arc::new(Dropped(path.to_path_buf())));
    h.run();
}

/// The worker repaints the window whenever it reports progress, so a frame budget
/// can run out while it works; `run_ok` keeps stepping without failing on that.
fn click(h: &mut Harness<'_, App>, name: &str) {
    h.get_by_label(name).click();
    h.run_ok();
}

fn toggle_format(h: &mut Harness<'_, App>, name: &str) {
    h.get_by_role_and_label(Role::CheckBox, name).click();
    h.run();
}

fn shows(h: &Harness<'_, App>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// Steps the window until `text` shows; the worker answers on its own thread.
fn wait_for(h: &mut Harness<'_, App>, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        h.run_ok();
        if shows(h, text) {
            return;
        }
        assert!(Instant::now() < deadline, "{text:?} never showed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Steps the window until a `Role::Button` with exact label `label` appears.
/// Avoids false-positive matches on error-row copy that quotes button names
/// (e.g. `「失敗した曲だけ再変換」からやり直せます。`) one frame before
/// `WorkerEvent::RunFinished` transitions the UI out of `Running`.
#[cfg(windows)]
fn wait_for_button(h: &mut Harness<'_, App>, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        h.run_ok();
        if h.query_by_role_and_label(Role::Button, label).is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "button {label:?} never showed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run_direct(h: &mut Harness<'_, App>) {
    click(h, "変換を開始");
    wait_for(h, "ファイルを変換しました");
}

fn open_completed_row_detail(h: &mut Harness<'_, App>, filename: &str) {
    h.get_by_role_and_label(Role::Cell, filename).click();
    h.run_ok();
    wait_for(h, "変換結果の詳細");
}

#[test]
fn a_dropped_wav_is_converted_and_the_summary_offers_its_folder() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();

    drop_file(&mut h, &input);
    run_direct(&mut h);

    assert!(shows(&h, "1 ファイルを変換しました"));
    assert!(dir.path().join("metadata.nomayeah.wav").is_file());
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());
    assert!(h.query_by_label("新しい曲を変換").is_some());
    assert!(h
        .query_by_role_and_label(Role::Label, "WAV、完了")
        .is_some());
    assert_eq!(
        sha256(&input),
        FIXTURE_SHA256,
        "the source is never touched"
    );
}

#[test]
fn an_output_taken_after_planning_fails_and_retrying_only_that_file_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();
    drop_file(&mut h, &input);
    click(&mut h, "出力内容を確認…");
    wait_for(&mut h, "この内容で変換を開始");

    // Another program claims the planned name between planning and writing.
    std::fs::write(
        dir.path().join("metadata.nomayeah.wav"),
        "occupied by another process",
    )
    .unwrap();
    click(&mut h, "この内容で変換を開始");
    wait_for(&mut h, "1 件すべて失敗しました");
    // One Japanese sentence for what happened, then what to do (§4.10, U13).
    assert!(shows(
        &h,
        "同じ名前の出力ファイル（metadata.nomayeah.wav）がすでにあります。「失敗した曲だけ再変換」からやり直せます。"
    ));
    assert!(!shows(&h, "output already exists"));

    click(&mut h, "失敗した曲だけ再変換");
    wait_for(&mut h, "1 ファイルを変換しました");

    assert!(dir.path().join("metadata.nomayeah (2).wav").is_file());
    assert_eq!(
        std::fs::read(dir.path().join("metadata.nomayeah.wav")).unwrap(),
        b"occupied by another process",
        "the other program's file is left alone"
    );
}

#[test]
fn a_plain_wav_conversion_keeps_every_metadata_chunk_byte_exact() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();
    drop_file(&mut h, &input);
    // With normalization off the sample data is not touched either.
    toggle_format(&mut h, "無音正規化を適用");

    run_direct(&mut h);

    assert!(shows(&h, "1 ファイルを変換しました"));
    let output = dir.path().join("metadata.nomayeah.wav");
    let source = RiffFile::read(&input).unwrap();
    let result = RiffFile::read(&output).unwrap();
    let chunks = |riff: &RiffFile| -> Vec<([u8; 4], Vec<u8>)> {
        riff.chunks
            .iter()
            .map(|chunk| (chunk.id, chunk.payload.clone()))
            .collect()
    };
    let (source, result) = (chunks(&source), chunks(&result));
    let ids: Vec<&[u8; 4]> = source.iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [b"fmt ", b"bext", b"iXML", b"data"]);
    assert_eq!(result, source, "every chunk, data included, is unchanged");
    open_completed_row_detail(&mut h, "metadata.wav");
    assert!(shows(&h, "00:00.600 → 00:00.600"));
    assert_eq!(sha256(&input), FIXTURE_SHA256);
}

#[test]
fn an_ogg_export_survives_going_back_to_the_settings() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();
    toggle_format(&mut h, "OGG");
    toggle_format(&mut h, "WAV");
    drop_file(&mut h, &input);

    click(&mut h, "出力内容を確認…");
    wait_for(&mut h, "この内容で変換を開始");
    click(&mut h, "設定に戻る");
    assert!(h.query_by_label("設定に戻る").is_none());
    run_direct(&mut h);

    let output = std::fs::read(dir.path().join("metadata.nomayeah.ogg")).unwrap();
    assert!(output.starts_with(b"OggS"));
    open_completed_row_detail(&mut h, "metadata.wav");
    assert!(shows(&h, "Vorbis q3"));
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());
    assert_eq!(sha256(&input), FIXTURE_SHA256);
}

#[test]
fn one_file_becomes_wav_mp3_and_ogg_and_each_row_reports_its_stream() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();
    toggle_format(&mut h, "MP3");
    toggle_format(&mut h, "OGG");
    drop_file(&mut h, &input);

    run_direct(&mut h);

    assert!(shows(&h, "3 ファイルを変換しました"));
    // Stage 1 (G8): 1 row = 1 track even with 3 output formats selected.
    // Rows of the track sheet table, without its header row (§6.4).
    let track_rows = h
        .get_all_by_role(Role::Row)
        .filter(|node| node.accesskit_node().label().as_deref() != Some("列の見出し"))
        .count();
    assert_eq!(track_rows, 1);
    for stamp in ["WAV、完了", "MP3、完了", "OGG、完了"] {
        assert!(
            h.query_by_role_and_label(Role::Label, stamp).is_some(),
            "missing stamp {stamp}"
        );
    }
    let wav = std::fs::read(dir.path().join("metadata.nomayeah.wav")).unwrap();
    let mp3 = std::fs::read(dir.path().join("metadata.nomayeah.mp3")).unwrap();
    let ogg = std::fs::read(dir.path().join("metadata.nomayeah.ogg")).unwrap();
    assert!(wav.starts_with(b"RIFF") && &wav[8..12] == b"WAVE");
    assert!(mp3.windows(2).any(|w| w[0] == 0xFF && w[1] & 0xE0 == 0xE0));
    assert!(ogg.starts_with(b"OggS"));
    open_completed_row_detail(&mut h, "metadata.wav");
    for text in [
        "16-bit",
        "CBR 128 kbps",
        "Vorbis q3",
        "00:00.600 → 00:01.900",
    ] {
        assert!(shows(&h, text), "missing {text}");
    }
    assert_eq!(sha256(&input), FIXTURE_SHA256);
}

#[test]
fn a_dropped_wav_exports_lossless_flac_and_reports_bit_depth() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();
    toggle_format(&mut h, "FLAC");
    toggle_format(&mut h, "WAV");
    drop_file(&mut h, &input);

    run_direct(&mut h);

    assert!(shows(&h, "1 ファイルを変換しました"));
    let flac_path = dir.path().join("metadata.nomayeah.flac");
    assert!(flac_path.is_file());
    let flac_bytes = std::fs::read(&flac_path).unwrap();
    assert!(flac_bytes.starts_with(b"fLaC"));

    let src_fmt = RiffFile::read(&input).unwrap().fmt_info().unwrap();
    let mut reader = claxon::FlacReader::open(&flac_path).unwrap();
    let info = reader.streaminfo();
    assert_eq!(info.bits_per_sample, u32::from(src_fmt.bits_per_sample));
    assert_eq!(info.sample_rate, src_fmt.sample_rate);
    assert_eq!(info.channels, u32::from(src_fmt.channels));
    assert!(reader.samples().next().is_some());

    assert!(h
        .query_by_role_and_label(Role::Label, "FLAC、完了")
        .is_some());
    open_completed_row_detail(&mut h, "metadata.wav");
    assert!(shows(&h, "16-bit"));
    assert!(shows(&h, "00:00.600 → 00:01.900"));
    assert_eq!(sha256(&input), FIXTURE_SHA256);
}

/// Quality gate A8 (§7.1, v2 §2.6–§2.7): full main journey (add via drop -> enter TagAdjust
/// by keyboard -> edit tag -> direct export via Ctrl+Enter) completed strictly with keyboard
/// events and zero mouse clicks after the file drop.
#[test]
fn a8_keyboard_only_journey_edits_tags_confirms_and_writes_real_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = fixture_in(dir.path());
    let mut h = window();

    // 1. Inject WAV via drop (only non-keyboard input allowed by A8)
    drop_file(&mut h, &input);
    wait_for(&mut h, "metadata.wav");

    // 2. Navigate to 「タグも整える」 strictly by keyboard (F6 -> Tab -> Enter)
    let mut reached_tag_adjust = false;
    for _ in 0..40 {
        if h.query_by_role_and_label(Role::Button, "タグも整える")
            .is_some_and(|n| n.is_focused())
        {
            h.key_press(Key::Enter);
            h.run_ok();
            reached_tag_adjust = true;
            break;
        }
        h.key_press(Key::Tab);
        h.run_ok();
    }
    assert!(
        reached_tag_adjust,
        "Tab must reach 「タグも整える」 without any mouse click"
    );
    wait_for(&mut h, "変換設定に戻る");

    // 3. Select row via Ctrl+A, open inline title edit via F2, type title, commit via Enter
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    h.run_ok();
    h.key_press(Key::F2);
    h.run_ok();
    // Send raw text directly to the focused inline TextEdit without any pointer click
    h.input_mut()
        .events
        .push(egui::Event::Text("Keyboard Journey Title".to_owned()));
    h.run_ok();
    h.key_press(Key::Enter);
    h.run_ok();

    // 4. Open optional Confirmation View via keyboard (Tab to 「出力内容を確認…」 -> Enter)
    let mut reached_preview = false;
    for _ in 0..60 {
        if h.query_by_role_and_label(Role::Button, "出力内容を確認…")
            .is_some_and(|n| n.is_focused())
        {
            h.key_press(Key::Enter);
            h.run_ok();
            reached_preview = true;
            break;
        }
        h.key_press(Key::Tab);
        h.run_ok();
    }
    assert!(
        reached_preview,
        "Tab must reach 「出力内容を確認…」 without any mouse click"
    );
    wait_for(&mut h, "この内容で変換を開始");
    assert!(shows(&h, "出力先"));
    assert!(shows(&h, "metadata.nomayeah.wav"));
    assert!(shows(&h, "Keyboard Journey Title"));

    // 5. Return to Track Sheet via Esc, then execute direct conversion via Ctrl+Enter
    h.key_press(Key::Escape);
    h.run_ok();
    assert!(h.query_by_label("設定に戻る").is_none());

    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::Enter]);
    wait_for(&mut h, "1 ファイルを変換しました");

    // 6. Verify real output WAV carries the keyboard-entered tag while source stays byte-exact
    let output = dir.path().join("metadata.nomayeah.wav");
    assert!(output.is_file());
    let out_snap = read_metadata(&output).unwrap();
    assert_eq!(
        out_snap.metadata.title.as_deref(),
        Some("Keyboard Journey Title")
    );
    assert_eq!(sha256(&input), FIXTURE_SHA256);
}

/// §4.6, §4.9: a rule from the filename and an output name format, set with the
/// tools, reach the real output file; the source stays byte for byte.
#[test]
fn a_filename_rule_and_an_output_name_format_reach_the_written_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("07_opening.wav");
    std::fs::write(&input, FIXTURE).unwrap();
    let mut h = window();

    drop_file(&mut h, &input);
    click(&mut h, "タグも整える");
    // The 960 px window folds the tools into one menu.
    click(&mut h, "ツール…");
    click(&mut h, "ファイル名からタグ…");
    click(&mut h, "番号_曲名（%track%_%title%） 1 / 1 曲に一致");
    h.get_by_role_and_label(Role::CheckBox, "あとから追加する曲にも適用する")
        .click();
    h.run_ok();
    click(&mut h, "プレビューを適用");
    assert!(shows(&h, "ルール: ファイル名 → タグ"));

    click(&mut h, "ツール…");
    click(&mut h, "出力ファイル名…");
    wait_for(&mut h, "07 - opening.nomayeah.wav、ツールの結果（未適用）");
    click(&mut h, "プレビューを適用");
    assert!(shows(&h, "出力名: $num(%track%,2) - %title%"));

    run_direct(&mut h);

    let output = dir.path().join("07 - opening.nomayeah.wav");
    assert!(output.is_file(), "the output carries the formatted name");
    let written = read_metadata(&output).unwrap();
    assert_eq!(written.metadata.title.as_deref(), Some("opening"));
    assert_eq!(written.metadata.track_number, Some(7));
    assert_eq!(
        sha256(&input),
        FIXTURE_SHA256,
        "the source is never touched"
    );
}

#[test]
fn a_file_that_is_not_a_wav_fails_with_a_japanese_reason_and_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("notes.wav");
    std::fs::write(
        &input,
        b"This is not a WAV file, just text with a .wav name.\n",
    )
    .unwrap();
    let mut h = window();
    drop_file(&mut h, &input);

    click(&mut h, "変換を開始");

    wait_for(&mut h, "1 件すべて失敗しました");
    assert!(shows(
        &h,
        "失敗 (WAV): WAV ファイルとして読み取れません。この項目を外し、入力を確認して追加し直してください。"
    ));
    assert!(!shows(&h, "Invalid RIFF"));
}

#[test]
fn converting_into_a_custom_output_folder_writes_there_and_avoids_clobber() {
    let dir = tempfile::tempdir().unwrap();
    let in_dir = dir.path().join("inputs");
    let out_dir_1 = dir.path().join("exports_a");
    let out_dir_2 = dir.path().join("exports_b");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_dir_1).unwrap();
    std::fs::create_dir_all(&out_dir_2).unwrap();

    let input = fixture_in(&in_dir);
    let mut h = window();
    drop_file(&mut h, &input);

    // Choose custom folder in left panel, verify it shows, then inspect via optional confirm.
    h.state_mut().apply_output_dir(Some(out_dir_1.clone()));
    h.run_ok();
    assert!(shows(&h, "exports_a"));
    assert!(h.query_by_label("入力と同じに戻す").is_some());

    click(&mut h, "出力内容を確認…");
    wait_for(&mut h, "この内容で変換を開始");
    assert!(shows(&h, "exports_a"));
    assert!(shows(
        &h,
        "指定したフォルダー。既存のファイルは上書きしません"
    ));

    // Change the destination folder live on SC-11 without going back.
    h.state_mut().apply_output_dir(Some(out_dir_2.clone()));
    wait_for(&mut h, "exports_b");
    wait_for(&mut h, "この内容で変換を開始");

    click(&mut h, "この内容で変換を開始");
    wait_for(&mut h, "1 ファイルを変換しました");

    let first_out = out_dir_2.join("metadata.nomayeah.wav");
    assert!(first_out.is_file(), "output must be written into exports_b");
    assert!(
        !in_dir.join("metadata.nomayeah.wav").exists(),
        "input folder must not receive the output"
    );
    assert!(
        !out_dir_1.join("metadata.nomayeah.wav").exists(),
        "replaced earlier folder must not receive the output"
    );
    assert_eq!(sha256(&input), FIXTURE_SHA256, "source WAV stays untouched");
    assert!(h.query_by_label("出力先フォルダーを開く").is_some());

    // Second batch into the same custom folder keeps existing file safe via (2) suffix.
    click(&mut h, "クリア");
    assert!(
        shows(&h, "exports_b"),
        "empty state keeps active folder visible"
    );
    drop_file(&mut h, &input);
    run_direct(&mut h);
    assert!(
        out_dir_2.join("metadata.nomayeah (2).wav").is_file(),
        "existing file in custom output folder must never be overwritten"
    );
}

#[cfg(windows)]
struct DenyCreateFilesGuard {
    dir: std::path::PathBuf,
    sid: String,
    locked: bool,
}

#[cfg(windows)]
impl DenyCreateFilesGuard {
    fn lock(dir: &std::path::Path) -> Self {
        let whoami = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .expect("whoami /user must run on Windows");
        assert!(whoami.status.success(), "whoami /user failed");
        let stdout = String::from_utf8_lossy(&whoami.stdout);
        let sid = stdout
            .trim()
            .rsplit(',')
            .next()
            .expect("CSV SID field")
            .trim()
            .trim_matches('"')
            .to_owned();
        assert!(sid.starts_with("S-1-"), "unexpected user SID: {sid:?}");

        let status = std::process::Command::new("icacls")
            .arg(dir)
            .args(["/deny", &format!("*{sid}:(WD)")])
            .output()
            .expect("icacls /deny must run");
        assert!(
            status.status.success(),
            "icacls /deny failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        // Confirm CreateNew truly fails with PermissionDenied before testing the app.
        let probe = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(".acl-precheck.tmp"));
        assert!(
            matches!(&probe, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "locked directory must reject CreateNew with PermissionDenied, got: {probe:?}"
        );
        Self {
            dir: dir.to_path_buf(),
            sid,
            locked: true,
        }
    }

    fn unlock(&mut self) {
        if self.locked {
            let _ = std::process::Command::new("icacls")
                .arg(&self.dir)
                .args(["/remove:d", &format!("*{}", self.sid)])
                .output();
            self.locked = false;
        }
    }
}

#[cfg(windows)]
impl Drop for DenyCreateFilesGuard {
    fn drop(&mut self) {
        self.unlock();
    }
}

#[cfg(windows)]
#[test]
fn repro_must_fix_1_unwritable_folder_is_rejected_and_post_selection_revocation_recovers_on_retry()
{
    let dir = tempfile::tempdir().unwrap();
    let in_dir = dir.path().join("inputs");
    let out_a = dir.path().join("out_a");
    let out_b = dir.path().join("out_b");
    let locked = dir.path().join("locked");
    std::fs::create_dir_all(&in_dir).unwrap();
    std::fs::create_dir_all(&out_a).unwrap();
    std::fs::create_dir_all(&out_b).unwrap();
    std::fs::create_dir_all(&locked).unwrap();

    let mut lock_locked = DenyCreateFilesGuard::lock(&locked);

    let input = fixture_in(&in_dir);
    let mut h = window();
    drop_file(&mut h, &input);

    // 1. Selecting an unwritable folder on the track sheet must be rejected with a clear reason.
    h.state_mut().apply_output_dir(Some(locked.clone()));
    h.run_ok();
    assert!(
        shows(&h, "入力と同じフォルダー"),
        "unwritable folder must not be accepted as output_dir on the track sheet"
    );
    assert!(
        !shows(&h, "locked"),
        "rejected unwritable folder name must not become the active output destination"
    );
    assert!(
        shows(&h, "このフォルダーには書き込めません"),
        "track sheet must show a Japanese writability error when an unwritable folder is picked"
    );

    // 2. Plan into writable `out_a`, then pick `locked` on SC-11:
    //    must reject `locked`, keep `out_a`, keep SC-11 ready, and explain why.
    h.state_mut().apply_output_dir(Some(out_a.clone()));
    h.run_ok();
    click(&mut h, "出力内容を確認…");
    wait_for(&mut h, "この内容で変換を開始");
    assert!(shows(&h, "out_a"));

    h.state_mut().apply_output_dir(Some(locked.clone()));
    h.run_ok();
    assert!(
        shows(&h, "out_a"),
        "SC-11 must keep displaying the previous writable output folder"
    );
    assert!(
        !shows(&h, "locked"),
        "SC-11 must not switch to the rejected unwritable folder"
    );
    assert!(
        shows(&h, "このフォルダーには書き込めません"),
        "SC-11 must surface a Japanese reason explaining the folder is not writable"
    );
    assert!(
        h.query_by_label("この内容で変換を開始").is_some(),
        "SC-11 must remain ready with the previous valid plan so the user can continue"
    );

    // 3. Post-selection permission revocation (TOCTOU): lock `out_a` AFTER entering SC-11,
    //    then export -> must fail cleanly with a retryable writability error and 0 output files.
    let mut lock_out_a = DenyCreateFilesGuard::lock(&out_a);
    click(&mut h, "この内容で変換を開始");
    wait_for_button(&mut h, "失敗した曲だけ再変換");
    assert!(
        shows(&h, "このフォルダーには書き込めません"),
        "write-time permission revocation must explain the folder is not writable"
    );
    assert!(
        !out_a.join("metadata.nomayeah.wav").exists(),
        "no output file may be created in a locked folder"
    );

    // 4. Must-fix 2 end-to-end: switch to writable `out_b` in left panel, click
    //    「失敗した曲だけ再変換」 -> retries directly into `out_b` (not `out_a`) and succeeds!
    h.state_mut().apply_output_dir(Some(out_b.clone()));
    h.run_ok();
    assert!(shows(&h, "out_b"));
    click(&mut h, "失敗した曲だけ再変換");
    wait_for(&mut h, "1 ファイルを変換しました");
    assert!(
        out_b.join("metadata.nomayeah.wav").is_file(),
        "retried conversion must write into out_b"
    );
    assert!(
        !out_a.join("metadata.nomayeah.wav").exists(),
        "old failed folder out_a must not receive output"
    );

    lock_out_a.unlock();
    lock_locked.unlock();
}

#[cfg(windows)]
#[test]
fn must_fix_1_and_2_unwritable_default_input_folder_blocks_plan_and_reset_to_default_retries_next_to_input(
) {
    let dir = tempfile::tempdir().unwrap();
    let in_locked = dir.path().join("in_locked");
    let in_writable = dir.path().join("in_writable");
    let out_a = dir.path().join("out_a");
    let out_b = dir.path().join("out_b");
    std::fs::create_dir_all(&in_locked).unwrap();
    std::fs::create_dir_all(&in_writable).unwrap();
    std::fs::create_dir_all(&out_a).unwrap();
    std::fs::create_dir_all(&out_b).unwrap();

    // Case A: Default output folder (`None`) when the input WAV lives in a locked directory.
    // Clicking 「出力内容を確認…」 must fail planning BEFORE entering SC-11, then switching to
    // writable `out_b` and clicking 「失敗した曲だけ再変換」 must succeed directly.
    let locked_input = fixture_in(&in_locked);
    let mut lock_in = DenyCreateFilesGuard::lock(&in_locked);
    {
        let mut h = window();
        drop_file(&mut h, &locked_input);
        click(&mut h, "出力内容を確認…");
        wait_for_button(&mut h, "失敗した曲だけ再変換");
        assert!(
            h.query_by_label("この内容で変換を開始").is_none(),
            "planning into an unwritable input folder must not enter SC-11"
        );
        assert!(
            shows(&h, "このフォルダーには書き込めません"),
            "failed row must explain the input folder is not writable"
        );

        h.state_mut().apply_output_dir(Some(out_b.clone()));
        h.run_ok();
        click(&mut h, "失敗した曲だけ再変換");
        wait_for(&mut h, "1 ファイルを変換しました");
        assert!(out_b.join("metadata.nomayeah.wav").is_file());
    }
    lock_in.unlock();

    // Case B: After a failure in `out_a`, clicking 「入力と同じに戻す」 in left panel
    // and then 「失敗した曲だけ再変換」 must write into `in_writable` (not `out_a`).
    let writable_input = fixture_in(&in_writable);
    {
        let mut h = window();
        drop_file(&mut h, &writable_input);
        h.state_mut().apply_output_dir(Some(out_a.clone()));
        h.run_ok();
        click(&mut h, "出力内容を確認…");
        wait_for(&mut h, "この内容で変換を開始");

        let mut lock_a = DenyCreateFilesGuard::lock(&out_a);
        click(&mut h, "この内容で変換を開始");
        wait_for_button(&mut h, "失敗した曲だけ再変換");

        click(&mut h, "入力と同じに戻す");
        assert!(shows(&h, "入力と同じフォルダー"));
        click(&mut h, "失敗した曲だけ再変換");
        wait_for(&mut h, "1 ファイルを変換しました");
        assert!(
            in_writable.join("metadata.nomayeah.wav").is_file(),
            "reset-to-default retry must write next to the input WAV"
        );
        assert!(
            !out_a.join("metadata.nomayeah.wav").exists(),
            "old failed folder out_a must not receive output"
        );
        lock_a.unlock();
    }
}
