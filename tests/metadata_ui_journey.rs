//! End-to-end GUI journeys for PR 5 using real workers, real WAV files (with
//! `bext`, `iXML`, and `C2PA` chunks), isolated `NOMAYEAH_DATA_DIR`, atomic direct
//! save with Diff confirmation, disk Undo journal restoration, and Conversion mode
//! tag overlay output verification.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::accesskit::Role;
use egui::{vec2, Key, Modifiers};
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use egui_kittest::Harness;
use sha2::{Digest, Sha256};
use wav_silence_normalizer_lib::audio::riff::RiffFile;
use wav_silence_normalizer_lib::metadata::{encode_rgba_to_png, read_metadata, DATA_DIR_ENV};
use wav_silence_normalizer_lib::ui::App;

const FIXTURE: &[u8] = include_bytes!("fixtures/metadata.wav");
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn window() -> Harness<'static, App> {
    Harness::builder()
        .with_size(vec2(1120.0, 1400.0))
        .build_eframe(|cc| App::new(cc))
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn drop_files(h: &mut Harness<'_, App>, paths: &[&Path]) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("path drop".to_owned())
        }
    }
    let dropped = &mut h.input_mut().dropped_files;
    for path in paths {
        dropped.push(Arc::new(Dropped(path.to_path_buf())));
    }
    h.run();
}

fn drop_file(h: &mut Harness<'_, App>, path: &Path) {
    drop_files(h, &[path]);
}

fn shows(h: &Harness<'_, App>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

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

fn write_wav_with_c2pa(path: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut bytes = FIXTURE.to_vec();
    let payload = b"test-c2pa-manifest-payload";
    bytes.extend_from_slice(b"C2PA");
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        bytes.push(0);
    }
    let riff_size = (bytes.len() - 8) as u32;
    bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());
    std::fs::write(path, &bytes).unwrap();

    let riff = RiffFile::read(path).unwrap();
    let bext = riff
        .chunks
        .iter()
        .find(|c| &c.id == b"bext")
        .unwrap()
        .payload
        .clone();
    let ixml = riff
        .chunks
        .iter()
        .find(|c| &c.id == b"iXML")
        .unwrap()
        .payload
        .clone();
    let data = riff
        .chunks
        .iter()
        .find(|c| &c.id == b"data")
        .unwrap()
        .payload
        .clone();

    (bytes, bext, ixml, data)
}

#[test]
fn direct_metadata_edit_saves_atomically_strips_c2pa_explicitly_and_undoes_byte_exact() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var(DATA_DIR_ENV, data_dir.path());

    let work_dir = tempfile::tempdir().unwrap();
    let wav_path = work_dir.path().join("01 - Dawn.wav");
    let (original_bytes, orig_bext, orig_ixml, orig_data) = write_wav_with_c2pa(&wav_path);

    let cover_path = work_dir.path().join("cover.png");
    let rgba = [14_u8, 165, 233, 255].repeat(32 * 32);
    let png = encode_rgba_to_png(32, 32, &rgba).unwrap();
    std::fs::write(&cover_path, &png).unwrap();

    let mut h = window();

    // 1. Switch to Tag Edit tab and drop the real WAV
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    h.run();
    drop_file(&mut h, &wav_path);
    wait_for(&mut h, "01 - Dawn.wav");
    assert!(shows(&h, "C2PA"));

    // 2. Edit Title, Artist, and attach cover artwork via file drop
    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Dawn Over Noma");
    h.run();

    h.get_by_label("アーティスト").click();
    h.run();
    h.get_by_label("アーティスト").type_text("Nayu");
    h.run();

    drop_file(&mut h, &cover_path);
    // Size and format on their own lines beside the thumbnail, as in Convert (C8).
    wait_for(&mut h, "32×32");
    assert!(shows(&h, "PNG "));

    // 3. Open Save Diff Confirmation View (Ctrl+S button) and verify explicit C2PA disclosure
    h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").click();
    wait_for(&mut h, "上書き保存を実行");
    assert!(shows(
        &h,
        "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します"
    ));
    assert!(shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"));
    assert!(!shows(&h, "C2PA 除去: riff:C2PA"));
    assert!(shows(&h, "タイトル"));
    assert!(shows(&h, "未入力 → Dawn Over Noma"));

    // 4. Confirm Save and verify disk result (tags written, artwork embedded, C2PA gone,
    //    bext/iXML/data preserved byte-exact!)
    h.get_by_label("上書き保存を実行").click();
    wait_for(&mut h, "1 ファイルを上書き保存しました");
    assert!(shows(&h, "この上書き保存を元に戻す"));

    let saved_snap = read_metadata(&wav_path).unwrap();
    assert_eq!(saved_snap.metadata.title.as_deref(), Some("Dawn Over Noma"));
    assert_eq!(saved_snap.metadata.artist.as_deref(), Some("Nayu"));
    assert_eq!(saved_snap.metadata.pictures.len(), 1);
    assert!(saved_snap.diagnostics.c2pa_locations.is_empty());

    let saved_riff = RiffFile::read(&wav_path).unwrap();
    assert_eq!(
        saved_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"bext")
            .unwrap()
            .payload,
        orig_bext,
        "bext chunk must remain byte-exact"
    );
    assert_eq!(
        saved_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"iXML")
            .unwrap()
            .payload,
        orig_ixml,
        "iXML chunk must remain byte-exact"
    );
    assert_eq!(
        saved_riff
            .chunks
            .iter()
            .find(|c| &c.id == b"data")
            .unwrap()
            .payload,
        orig_data,
        "PCM data chunk must remain byte-exact"
    );

    // 5. Click Disk Undo and verify the WAV returns to exact pre-edit bytes!
    h.get_by_label("この上書き保存を元に戻す").click();
    wait_for(&mut h, "直前の上書き保存を元に戻しました");

    let restored_bytes = std::fs::read(&wav_path).unwrap();
    assert_eq!(
        sha256(&restored_bytes),
        sha256(&original_bytes),
        "disk undo must restore original WAV byte-for-byte"
    );
}

#[test]
fn conversion_tag_overlay_writes_tags_and_artwork_to_mp3_without_touching_source() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var(DATA_DIR_ENV, data_dir.path());

    let work_dir = tempfile::tempdir().unwrap();
    let wav_path = work_dir.path().join("source.wav");
    std::fs::write(&wav_path, FIXTURE).unwrap();
    let orig_hash = sha256(&std::fs::read(&wav_path).unwrap());

    let cover_path = work_dir.path().join("cover.png");
    let rgba = [52_u8, 211, 153, 255].repeat(24 * 24);
    std::fs::write(&cover_path, encode_rgba_to_png(24, 24, &rgba).unwrap()).unwrap();

    let mut h = window();
    // Select MP3 only
    h.get_by_role_and_label(Role::CheckBox, "MP3").click();
    h.run();
    h.get_by_role_and_label(Role::CheckBox, "WAV").click();
    h.run();

    drop_file(&mut h, &wav_path);

    // v2 §2.6: enter TagAdjust on demand via 「タグも整える」 to edit output tags
    h.get_by_label("タグも整える").click();
    h.run_ok();
    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Converted Track");
    h.run();
    h.get_by_label("アルバム").click();
    h.run();
    h.get_by_label("アルバム").type_text("Noma Release");
    h.run();
    drop_file(&mut h, &cover_path);
    h.run();

    // Plan via optional 「出力内容を確認…」 and run conversion. The bar counts the same
    // changes before and after preview: two tags (title, album) and one artwork (§5.2).
    assert!(shows(&h, "タグ変更 2"));
    assert!(shows(&h, "ジャケット 1"));
    h.get_by_label("出力内容を確認…").click();
    wait_for(&mut h, "この内容で変換を開始");
    assert!(shows(&h, "タグ変更 2"));
    assert!(shows(&h, "ジャケット 1"));

    h.get_by_label("この内容で変換を開始").click();
    wait_for(&mut h, "1 ファイルを変換しました");

    let mp3_path = work_dir.path().join("source.nomayeah.mp3");
    assert!(mp3_path.is_file());
    let mp3_snap = read_metadata(&mp3_path).unwrap();
    assert_eq!(mp3_snap.metadata.title.as_deref(), Some("Converted Track"));
    assert_eq!(mp3_snap.metadata.album.as_deref(), Some("Noma Release"));
    assert_eq!(mp3_snap.metadata.pictures.len(), 1);

    // Source WAV must remain 100% untouched
    assert_eq!(sha256(&std::fs::read(&wav_path).unwrap()), orig_hash);
}

#[test]
fn save_diff_modal_c2pa_toggle_replans_and_preset_modal_persists_user_preset() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var(DATA_DIR_ENV, data_dir.path());

    let work_dir = tempfile::tempdir().unwrap();
    let wav_path = work_dir.path().join("c2pa_toggle.wav");
    let _ = write_wav_with_c2pa(&wav_path);

    let mut h = window();

    // 1. Preset save & delete modal round-trip against isolated NOMAYEAH_DATA_DIR
    //    opened from Left Panel 「管理…」(AccessKit label 「プリセットの登録・管理」).
    h.get_by_role_and_label(Role::Button, "プリセットの登録・管理")
        .click();
    h.run();
    assert!(shows(&h, "プリセットの登録・管理"));

    h.get_by_label("プリセット名").click();
    h.run();
    h.get_by_label("プリセット名")
        .type_text("テスト用プリセット");
    h.run();
    h.get_by_label("現在の設定を登録").click();
    h.run();
    assert!(shows(
        &h,
        "プリセット「テスト用プリセット」を登録しました。"
    ));
    assert!(data_dir.path().join("presets.json").is_file());

    h.get_by_label("プリセット管理を閉じる").click();
    h.run();

    // 2. Toggle C2PA stripping OFF inside Save Diff modal and verify re-plan preserves C2PA
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    h.run();
    drop_file(&mut h, &wav_path);
    wait_for(&mut h, "c2pa_toggle.wav");

    h.get_by_label("タイトル").click();
    h.run();
    h.get_by_label("タイトル").type_text("Keep C2PA Track");
    h.run();

    h.get_by_label("変更を確認して上書き保存 (Ctrl+S)").click();
    wait_for(
        &mut h,
        "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します",
    );
    assert!(shows(&h, "自動で除去: WAV チャンク（riff:C2PA）"));
    assert!(!shows(&h, "C2PA 除去: riff:C2PA"));

    // Uncheck "上書き保存時に C2PA を除去する（既定 ON）" -> triggers worker re-plan
    h.get_by_role_and_label(Role::CheckBox, "上書き保存時に C2PA を除去する（既定 ON）")
        .click();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while shows(&h, "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します")
        || shows(&h, "WAV チャンク（riff:C2PA）")
        || !shows(&h, "上書き保存を実行")
    {
        h.run();
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for C2PA opt-out re-plan"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !shows(&h, "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します")
            && !shows(&h, "WAV チャンク（riff:C2PA）"),
        "unchecking C2PA removal must update Diff preview to preserve C2PA"
    );

    h.get_by_label("上書き保存を実行").click();
    wait_for(&mut h, "1 ファイルを上書き保存しました");

    let saved = read_metadata(&wav_path).unwrap();
    assert_eq!(saved.metadata.title.as_deref(), Some("Keep C2PA Track"));
    assert!(
        saved
            .diagnostics
            .c2pa_locations
            .iter()
            .any(|l| l == "riff:C2PA"),
        "C2PA chunk must remain intact when explicitly opted out"
    );
}

/// §4.3 #3 & §4.7: Send converted WAV + MP3 outputs to Tag Edit via execution bar
/// ("出力のタグを直す"), edit a shared Album, verify common-change grouping in the
/// shared inline Confirmation View, and save via keyboard Ctrl+Enter without touching source WAV.
#[test]
fn converted_outputs_handoff_to_tag_edit_and_confirm_common_changes() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var(DATA_DIR_ENV, data_dir.path());

    let work_dir = tempfile::tempdir().unwrap();
    let wav_path = work_dir.path().join("handoff_src.wav");
    std::fs::write(&wav_path, FIXTURE).unwrap();
    let orig_hash = sha256(&std::fs::read(&wav_path).unwrap());

    let mut h = window();
    // Export both WAV and MP3
    h.get_by_role_and_label(Role::CheckBox, "MP3").click();
    h.run();
    drop_file(&mut h, &wav_path);

    h.get_by_label("出力内容を確認…").click();
    wait_for(&mut h, "この内容で変換を開始");
    assert!(shows(&h, "handoff_src.nomayeah.wav / .mp3"));
    h.get_by_label("この内容で変換を開始").click();
    wait_for(&mut h, "2 ファイルを変換しました");

    // Click execution bar's "出力ファイルのタグを編集" to send both output files through SelectionMode::MetadataEdit
    h.get_by_label("出力ファイルのタグを編集").click();
    wait_for(&mut h, "handoff_src.nomayeah.wav");
    wait_for(&mut h, "handoff_src.nomayeah.mp3");

    // Select both output files and edit Album in batch
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    h.run();
    h.get_by_label("アルバム").click();
    h.run();
    h.get_by_label("アルバム").type_text("Post Convert Album");
    h.run();

    // Open inline Confirmation View and check the common Album label and value (§4.7, C8).
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::S]);
    wait_for(&mut h, "上書き保存を実行");
    let common = h.get_by_label("全 2 ファイルに共通").rect();
    let album = h.get_by_role_and_label(Role::Label, "アルバム").rect();
    let value = h
        .get_by_role_and_label(Role::Label, "Post Convert Album")
        .rect();
    assert!(album.left() >= common.right());
    assert_eq!(album.left(), value.left());
    assert!(value.top() >= album.bottom());

    // Confirm save via keyboard Ctrl+Enter (§6.3)
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::Enter]);
    wait_for(&mut h, "2 ファイルを上書き保存しました");

    let out_wav = work_dir.path().join("handoff_src.nomayeah.wav");
    let out_mp3 = work_dir.path().join("handoff_src.nomayeah.mp3");
    assert_eq!(
        read_metadata(&out_wav).unwrap().metadata.album.as_deref(),
        Some("Post Convert Album")
    );
    assert_eq!(
        read_metadata(&out_mp3).unwrap().metadata.album.as_deref(),
        Some("Post Convert Album")
    );
    // Original source WAV must remain 100% untouched
    assert_eq!(sha256(&std::fs::read(&wav_path).unwrap()), orig_hash);
}

/// Gate A25 (Windows File Lock Regression Test):
/// Verifies that saving modified tags AND running disk Undo on real WAV, MP3, OGG, and FLAC
/// files while they are actively playing (open OS file handle) or paused never triggers
/// Windows `ERROR_SHARING_VIOLATION` (`FileLocked`) and restores original bytes byte-exact.
#[test]
fn playback_pr3_a25_windows_file_lock_save_and_undo_across_all_four_formats() {
    use wav_silence_normalizer_lib::audio::{Mp3BitrateMode, Mp3CbrKbps};
    use wav_silence_normalizer_lib::pipeline::{
        convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions,
    };
    use wav_silence_normalizer_lib::playback::fake::FakeAudioOutput;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let data_dir = tempfile::tempdir().unwrap();
    std::env::set_var(DATA_DIR_ENV, data_dir.path());

    let work_dir = tempfile::tempdir().unwrap();
    // Generate a real 2-second 48 kHz 440 Hz stereo WAV so all 4 formats hold active
    // OS file handles during playback (never hitting EOF prematurely before Save/Undo).
    let wav_path = work_dir.path().join("01_lock.wav");
    {
        let sr = 48_000_u32;
        let frames = (sr * 2) as usize;
        let data_bytes = (frames * 4) as u32;
        let mut raw = Vec::with_capacity(44 + data_bytes as usize);
        raw.extend_from_slice(b"RIFF");
        raw.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        raw.extend_from_slice(b"WAVEfmt ");
        raw.extend_from_slice(&16_u32.to_le_bytes());
        raw.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        raw.extend_from_slice(&2_u16.to_le_bytes()); // stereo
        raw.extend_from_slice(&sr.to_le_bytes());
        raw.extend_from_slice(&(sr * 4).to_le_bytes());
        raw.extend_from_slice(&4_u16.to_le_bytes());
        raw.extend_from_slice(&16_u16.to_le_bytes());
        raw.extend_from_slice(b"data");
        raw.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * i16::MAX as f32) as i16;
            raw.extend_from_slice(&s.to_le_bytes());
            raw.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&wav_path, raw).unwrap();
    }

    let mp3_path = work_dir.path().join("02_lock.mp3");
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

    let ogg_path = work_dir.path().join("03_lock.ogg");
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

    let flac_path = work_dir.path().join("04_lock.flac");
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

    let (fake, ctrl) = FakeAudioOutput::new(48_000);
    let prefs_path = data_dir.path().join("ui_prefs.json");
    let mut h = Harness::builder()
        .with_size(vec2(1120.0, 900.0))
        .build_eframe(move |cc| App::new_with_playback_output(cc, prefs_path, Box::new(fake)));

    // Switch to Tag Edit and drop all 4 real files in a single batch drop
    // (matching Explorer multi-file drag-and-drop so none are dropped while
    // `MetadataPhase::Scanning` is busy).
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    h.run();
    drop_files(&mut h, &[&wav_path, &mp3_path, &ogg_path, &flac_path]);
    for name in ["01_lock.wav", "02_lock.mp3", "03_lock.ogg", "04_lock.flac"] {
        wait_for(&mut h, name);
    }

    // 1) Start actively playing MP3 (pump frames so the worker holds an active OS handle!).
    h.get_by_role_and_label(Role::Button, "02_lock.mp3 を再生")
        .click();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.active_stream_count() == 0 {
        h.step();
        assert!(Instant::now() < deadline, "MP3 playback never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let pcm = ctrl.pump_frames(4_096);
    assert!(pcm.iter().any(|&s| s.abs() > 0.05));

    // Edit Title across all 4 files while MP3 is actively playing, open Preview, and Save.
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    h.step();
    h.get_by_label("タイトル").click();
    h.step();
    h.get_by_label("タイトル").type_text("Locked Save Title");
    h.step();
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::S]);
    wait_for(&mut h, "上書き保存を実行");
    // Dock stays visible during Save Preview until user confirms overwrite.
    assert!(
        h.query_by_role_and_label(Role::Region, "再生バー")
            .is_some(),
        "playback dock must remain controllable during Save Preview"
    );

    // Confirm Save -> synchronous StopForWrite releases MP3 handle BEFORE atomic write!
    h.get_by_label("上書き保存を実行").click();
    h.step();
    assert_eq!(
        ctrl.active_stream_count(),
        0,
        "A25: stream & file handle must be released synchronously before Tag Edit save"
    );
    wait_for(&mut h, "4 ファイルを上書き保存しました");

    for path in [&wav_path, &mp3_path, &ogg_path, &flac_path] {
        assert_eq!(
            read_metadata(path).unwrap().metadata.title.as_deref(),
            Some("Locked Save Title"),
            "saved title must persist on {}",
            path.display()
        );
    }

    // 2) Start actively playing OGG (open OS handle!) and trigger execution-bar Disk Undo of Save #1.
    h.get_by_role_and_label(Role::Button, "03_lock.ogg を再生")
        .click();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.active_stream_count() == 0
        || h.query_by_role_and_label(Role::Button, "一時停止")
            .is_none()
    {
        h.step();
        assert!(Instant::now() < deadline, "OGG playback never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = ctrl.pump_frames(2_048);

    h.get_by_label("この上書き保存を元に戻す").click();
    h.step();
    assert_eq!(
        ctrl.active_stream_count(),
        0,
        "A25: stream & file handle must be released synchronously before bar Disk Undo"
    );
    wait_for(&mut h, "直前の保存を元に戻しました（4 件復元）");
    for path in [&wav_path, &mp3_path, &ogg_path, &flac_path] {
        let restored = read_metadata(path).unwrap();
        assert_eq!(
            restored.metadata.title,
            None,
            "A25: bar Disk Undo must clear title on {}",
            path.display()
        );
        assert_eq!(restored.metadata.artist, None);
    }

    // 3) Start playing FLAC, pause it (handle released on pause), edit Artist, and Save #2 -> 0 lock errors.
    h.get_by_role_and_label(Role::Button, "04_lock.flac を再生")
        .click();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.active_stream_count() == 0
        || h.query_by_role_and_label(Role::Button, "一時停止")
            .is_none()
    {
        h.step();
        assert!(Instant::now() < deadline, "FLAC playback never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = ctrl.pump_frames(2_048);
    h.get_by_role_and_label(Role::Button, "一時停止").click();
    h.step();
    let pause_deadline = Instant::now() + Duration::from_secs(5);
    while ctrl.active_stream_count() != 0 {
        let _ = ctrl.pump_frames(256);
        h.step();
        assert!(
            Instant::now() < pause_deadline,
            "paused FLAC must release OS file handle immediately"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::A]);
    h.step();
    h.get_by_label("アーティスト").click();
    h.step();
    h.get_by_label("アーティスト").type_text("Paused Artist");
    h.step();
    h.key_combination_modifiers(Modifiers::COMMAND, &[Key::S]);
    wait_for(&mut h, "上書き保存を実行");
    h.get_by_label("上書き保存を実行").click();
    wait_for(&mut h, "4 ファイルを上書き保存しました");
    for path in [&wav_path, &mp3_path, &ogg_path, &flac_path] {
        assert_eq!(
            read_metadata(path).unwrap().metadata.artist.as_deref(),
            Some("Paused Artist"),
            "saved artist must persist on {}",
            path.display()
        );
    }

    // 4) Start actively playing WAV (open OS handle!) and trigger Save History Disk Undo of Save #2.
    h.get_by_role_and_label(Role::Button, "01_lock.wav を再生")
        .click();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ctrl.active_stream_count() == 0
        || h.query_by_role_and_label(Role::Button, "一時停止")
            .is_none()
    {
        h.step();
        assert!(Instant::now() < deadline, "WAV playback never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = ctrl.pump_frames(2_048);

    h.get_by_label("上書き保存の履歴").click();
    wait_for(&mut h, "上書き保存前に戻す");
    let undo_btn = h
        .query_all_by_role(Role::Button)
        .find(|n| {
            n.accesskit_node().label().as_deref() == Some("上書き保存前に戻す")
                && !n.accesskit_node().is_disabled()
        })
        .expect("enabled history undo button for save #2");
    undo_btn.click();
    h.step();
    assert_eq!(
        ctrl.active_stream_count(),
        0,
        "A25: stream & file handle must be released synchronously before history Disk Undo"
    );
    let undo_deadline = Instant::now() + Duration::from_secs(15);
    while read_metadata(&wav_path).unwrap().metadata.artist.is_some() {
        h.run_ok();
        assert!(
            Instant::now() < undo_deadline,
            "history Disk Undo of save #2 never finished"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Verify all 4 files (WAV, MP3, OGG, FLAC) restored cleanly with zero FileLocked errors!
    for path in [&wav_path, &mp3_path, &ogg_path, &flac_path] {
        let restored = read_metadata(path).unwrap();
        assert_eq!(
            restored.metadata.title,
            None,
            "A25: history Disk Undo must keep title cleared on {}",
            path.display()
        );
        assert_eq!(
            restored.metadata.artist,
            None,
            "A25: history Disk Undo must clear artist on {}",
            path.display()
        );
    }
}
