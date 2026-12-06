//! Which picked or dropped paths become queue items and which become error
//! rows. Port of `src/lib/wav-items.ts`.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::ProcessingError;
use crate::metadata::edit::MAX_BATCH_FILES;
use crate::metadata::model::AudioFormat;
use crate::pipeline::plan::{is_reparse_or_symlink, windows_path_key};

const MAX_SCAN_DEPTH: usize = 32;

/// Path validation mode distinguishing WAV conversion intake from direct metadata editing (§3.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    /// Conversion pipeline intake: regular `.wav` files only, no directories or links.
    ConvertWav,
    /// Direct metadata editor intake: `.wav`/`.mp3`/`.ogg`/`.flac` files plus optional directory scan.
    MetadataEdit { recursive: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavItem {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

/// Validated audio file accepted by [`resolve_for_mode`] in [`SelectionMode::MetadataEdit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioItem {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub format: AudioFormat,
}

/// A path that cannot be queued, shown as an error row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputIssue {
    pub name: String,
    pub error: ProcessingError,
}

#[derive(Debug, Default)]
pub struct Selection {
    pub items: Vec<WavItem>,
    pub issues: Vec<InputIssue>,
}

/// Result of [`resolve_for_mode`].
#[derive(Debug, Default)]
pub struct ModeSelection {
    pub items: Vec<AudioItem>,
    pub issues: Vec<InputIssue>,
}

/// Same rule as `pipeline::validate_input`, so nothing passes here that
/// planning would later reject.
pub fn is_wav_path(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
}

/// Returns `true` when `path` has a supported Phase 1 metadata audio extension
/// (`.wav`, `.mp3`, `.ogg`, `.flac`).
pub fn is_metadata_audio_path(path: &Path) -> bool {
    AudioFormat::from_path(path).is_some()
}

/// Returns `true` when `path` has a supported cover artwork extension
/// (`.png`, `.jpg`, `.jpeg`, `.webp`).
pub fn is_artwork_path(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("png")
            || ext.eq_ignore_ascii_case("jpg")
            || ext.eq_ignore_ascii_case("jpeg")
            || ext.eq_ignore_ascii_case("webp")
    })
}

/// Splits on both separators on any OS, like the TS original.
pub fn filename_from_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    path.rsplit(['\\', '/']).next().unwrap_or(&path).to_owned()
}

fn issue(
    path: &Path,
    name: String,
    code: &'static str,
    stage: &'static str,
    detail: String,
    retryable: bool,
) -> InputIssue {
    InputIssue {
        name,
        error: ProcessingError {
            code,
            stage,
            path: Some(path.to_path_buf()),
            detail,
            retryable,
        },
    }
}

pub fn resolve(paths: &[PathBuf]) -> Selection {
    let mut selection = Selection::default();
    let mut seen = HashSet::new();
    for path in paths {
        let name = filename_from_path(path);
        if !seen.insert(windows_path_key(path)) {
            selection.issues.push(issue(
                path,
                name,
                "duplicate_input",
                "selection",
                "同じファイルが選択内で重複しています。".into(),
                false,
            ));
            continue;
        }
        if !is_wav_path(path) {
            selection.issues.push(issue(
                path,
                name,
                "invalid_extension",
                "selection",
                "WAV ファイルだけを追加できます。".into(),
                false,
            ));
            continue;
        }
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_file() => {
                selection.issues.push(issue(
                    path,
                    name,
                    "invalid_type",
                    "selection",
                    "通常の WAV ファイルではありません。フォルダーやリンクは追加できません。"
                        .into(),
                    false,
                ));
            }
            Ok(metadata) => selection.items.push(WavItem {
                path: path.clone(),
                name,
                size: metadata.len(),
            }),
            // Stage "stat", not "selection": the row counts as a failed attempt in the run summary.
            Err(error) => selection.issues.push(issue(
                path,
                name,
                "stat_error",
                "stat",
                error.to_string(),
                true,
            )),
        }
    }
    selection
}

/// Resolves picked or dropped paths according to `mode` (§3.3.1).
///
/// - [`SelectionMode::ConvertWav`] mirrors [`resolve`] (WAV regular files only).
/// - [`SelectionMode::MetadataEdit`] accepts `.wav`/`.mp3`/`.ogg`/`.flac` files and
///   scans dropped/picked directories (optionally recursively) without ever following
///   symlinks or NTFS reparse points.
pub fn resolve_for_mode(paths: &[PathBuf], mode: SelectionMode) -> ModeSelection {
    match mode {
        SelectionMode::ConvertWav => {
            let wav = resolve(paths);
            ModeSelection {
                items: wav
                    .items
                    .into_iter()
                    .map(|item| AudioItem {
                        path: item.path,
                        name: item.name,
                        size: item.size,
                        format: AudioFormat::Wav,
                    })
                    .collect(),
                issues: wav.issues,
            }
        }
        SelectionMode::MetadataEdit { recursive } => resolve_metadata_edit(paths, recursive),
    }
}

fn resolve_metadata_edit(paths: &[PathBuf], recursive: bool) -> ModeSelection {
    let mut selection = ModeSelection::default();
    let mut seen_files = HashSet::new();
    let mut seen_dirs = HashSet::new();
    let mut limit_warned = false;

    for path in paths {
        let name = filename_from_path(path);
        match std::fs::symlink_metadata(path) {
            Ok(meta) if is_reparse_or_symlink(&meta) => {
                selection.issues.push(issue(
                    path,
                    name,
                    "invalid_type",
                    "selection",
                    "シンボリックリンクやジャンクションは追加できません。".into(),
                    false,
                ));
            }
            Ok(meta) if meta.file_type().is_dir() => {
                let dir_key = windows_path_key(path);
                if !seen_dirs.insert(dir_key) {
                    continue;
                }
                let before = selection.items.len();
                scan_metadata_dir(
                    path,
                    recursive,
                    0,
                    &mut seen_files,
                    &mut selection,
                    &mut limit_warned,
                );
                if selection.items.len() == before && !limit_warned {
                    selection.issues.push(issue(
                        path,
                        name,
                        "empty_folder",
                        "selection",
                        "フォルダー内に対応する音声ファイル（WAV / MP3 / OGG / FLAC）がありません。"
                            .into(),
                        false,
                    ));
                }
            }
            Ok(meta) if meta.file_type().is_file() => {
                let key = windows_path_key(path);
                if !seen_files.insert(key) {
                    selection.issues.push(issue(
                        path,
                        name,
                        "duplicate_input",
                        "selection",
                        "同じファイルが選択内で重複しています。".into(),
                        false,
                    ));
                    continue;
                }
                let Some(format) = AudioFormat::from_path(path) else {
                    selection.issues.push(issue(
                        path,
                        name,
                        "invalid_extension",
                        "selection",
                        "WAV / MP3 / OGG / FLAC ファイルまたはフォルダーだけを追加できます。"
                            .into(),
                        false,
                    ));
                    continue;
                };
                if selection.items.len() >= MAX_BATCH_FILES {
                    if !limit_warned {
                        limit_warned = true;
                        selection.issues.push(issue(
                            path,
                            name,
                            "batch_limit_exceeded",
                            "selection",
                            format!("一度に追加できる上限（{MAX_BATCH_FILES} 件）を超えました。"),
                            false,
                        ));
                    }
                    continue;
                }
                selection.items.push(AudioItem {
                    path: path.clone(),
                    name,
                    size: meta.len(),
                    format,
                });
            }
            Ok(_) => {
                selection.issues.push(issue(
                    path,
                    name,
                    "invalid_type",
                    "selection",
                    "通常の音声ファイルまたはフォルダーではありません。".into(),
                    false,
                ));
            }
            Err(error) => {
                selection.issues.push(issue(
                    path,
                    name,
                    "stat_error",
                    "stat",
                    error.to_string(),
                    true,
                ));
            }
        }
    }

    selection
}

fn scan_metadata_dir(
    dir: &Path,
    recursive: bool,
    depth: usize,
    seen_files: &mut HashSet<String>,
    selection: &mut ModeSelection,
    limit_warned: &mut bool,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(error) => {
            selection.issues.push(issue(
                dir,
                filename_from_path(dir),
                "stat_error",
                "stat",
                error.to_string(),
                true,
            ));
            return;
        }
    };
    let mut entries: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort_by_key(|p| windows_path_key(p));

    for entry_path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if is_reparse_or_symlink(&meta) {
            continue;
        }
        if meta.file_type().is_dir() {
            if recursive {
                scan_metadata_dir(
                    &entry_path,
                    recursive,
                    depth + 1,
                    seen_files,
                    selection,
                    limit_warned,
                );
            }
            continue;
        }
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(format) = AudioFormat::from_path(&entry_path) else {
            continue;
        };
        if !seen_files.insert(windows_path_key(&entry_path)) {
            continue;
        }
        if selection.items.len() >= MAX_BATCH_FILES {
            if !*limit_warned {
                *limit_warned = true;
                selection.issues.push(issue(
                    &entry_path,
                    filename_from_path(&entry_path),
                    "batch_limit_exceeded",
                    "selection",
                    format!("一度に追加できる上限（{MAX_BATCH_FILES} 件）を超えました。"),
                    false,
                ));
            }
            return;
        }
        selection.items.push(AudioItem {
            name: filename_from_path(&entry_path),
            path: entry_path,
            size: meta.len(),
            format,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn is_wav_path_accepts_any_case_of_the_extension() {
        for path in ["C:/music/song.wav", "song.WAV", "song.Wav"] {
            assert!(is_wav_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn is_wav_path_rejects_other_extensions_and_names_that_only_contain_wav() {
        for path in ["song.mp3", "song.flac", "song", "wave-sample.mp3"] {
            assert!(!is_wav_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn filename_from_path_handles_every_separator_style() {
        for (path, expected) in [
            ("C:\\Users\\me\\song.wav", "song.wav"),
            ("/home/me/song.wav", "song.wav"),
            ("song.wav", "song.wav"),
            ("C:/foo\\bar/baz.wav", "baz.wav"),
        ] {
            assert_eq!(filename_from_path(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn keeps_valid_files_when_another_stat_fails() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.wav");
        let denied = dir.path().join("denied.wav");
        fs::write(&ok, [0_u8; 42]).unwrap();

        let result = resolve(&[ok.clone(), denied.clone()]);

        assert_eq!(
            result.items,
            [WavItem {
                path: ok,
                name: "ok.wav".into(),
                size: 42
            }]
        );
        assert_eq!(result.issues.len(), 1);
        let issue = &result.issues[0];
        assert_eq!(issue.name, "denied.wav");
        assert_eq!(issue.error.path.as_ref(), Some(&denied));
        assert_eq!(issue.error.code, "stat_error");
        assert_eq!(issue.error.stage, "stat");
        assert!(issue.error.retryable);
        assert!(!issue.error.detail.is_empty());
    }

    #[test]
    fn reports_invalid_extensions_duplicates_and_wav_directories_per_item() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("folder.wav")).unwrap();
        fs::create_dir(dir.path().join("other.WAV")).unwrap();
        // song.mp3 and the FOLDER.wav duplicate do not exist on a case-sensitive disk:
        // a stat on either would surface as stat_error instead of the codes below.
        let result = resolve(&[
            dir.path().join("folder.wav"),
            dir.path().join("song.mp3"),
            dir.path().join("other.WAV"),
            dir.path().join("FOLDER.wav"),
        ]);

        assert!(result.items.is_empty());
        let codes: Vec<_> = result.issues.iter().map(|i| i.error.code).collect();
        assert_eq!(
            codes,
            [
                "invalid_type",
                "invalid_extension",
                "invalid_type",
                "duplicate_input"
            ]
        );
        assert!(result.issues.iter().all(|i| i.error.stage == "selection"));
        assert!(result.issues.iter().all(|i| !i.error.retryable));
    }

    #[test]
    fn issue_messages_are_the_original_japanese_strings() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("folder.wav")).unwrap();
        let folder = dir.path().join("folder.wav");
        let result = resolve(&[folder.clone(), folder, dir.path().join("a.mp3")]);

        let details: Vec<_> = result
            .issues
            .iter()
            .map(|i| i.error.detail.as_str())
            .collect();
        assert_eq!(
            details,
            [
                "通常の WAV ファイルではありません。フォルダーやリンクは追加できません。",
                "同じファイルが選択内で重複しています。",
                "WAV ファイルだけを追加できます。",
            ]
        );
    }

    #[test]
    fn treats_separator_and_case_variants_as_the_same_selected_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.wav");
        fs::write(&file, b"x").unwrap();
        let plain = file.display().to_string();
        let result = resolve(&[
            file,
            PathBuf::from(plain.replace('\\', "/")),
            PathBuf::from(plain.to_uppercase()),
        ]);

        assert_eq!(result.items.len(), 1);
        let codes: Vec<_> = result.issues.iter().map(|i| i.error.code).collect();
        assert_eq!(codes, ["duplicate_input", "duplicate_input"]);
    }

    #[test]
    fn rejects_a_symlink_to_a_wav_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.wav");
        let link = dir.path().join("link.wav");
        fs::write(&target, b"x").unwrap();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(windows))]
        let linked = std::os::unix::fs::symlink(&target, &link);
        if linked.is_err() {
            return; // creating symlinks needs a privilege this machine does not grant
        }

        let result = resolve(&[link]);

        assert!(result.items.is_empty());
        assert_eq!(result.issues[0].error.code, "invalid_type");
    }

    #[test]
    fn metadata_edit_mode_scans_multi_format_folders_recursively_and_non_recursively() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("disc2");
        fs::create_dir(&sub).unwrap();
        let wav = dir.path().join("01.wav");
        let mp3 = dir.path().join("02.mp3");
        let ogg = sub.join("03.ogg");
        let flac = sub.join("04.flac");
        let cover = dir.path().join("cover.png");
        for p in [&wav, &mp3, &ogg, &flac, &cover] {
            fs::write(p, b"data").unwrap();
        }

        let shallow = resolve_for_mode(
            &[dir.path().to_path_buf()],
            SelectionMode::MetadataEdit { recursive: false },
        );
        assert!(shallow.issues.is_empty());
        let shallow_names: Vec<_> = shallow.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(shallow_names, ["01.wav", "02.mp3"]);

        let deep = resolve_for_mode(
            &[dir.path().to_path_buf()],
            SelectionMode::MetadataEdit { recursive: true },
        );
        assert!(deep.issues.is_empty());
        let deep_formats: Vec<_> = deep.items.iter().map(|i| i.format).collect();
        assert_eq!(
            deep_formats,
            [
                AudioFormat::Wav,
                AudioFormat::Mp3,
                AudioFormat::Ogg,
                AudioFormat::Flac,
            ]
        );
    }

    #[test]
    fn metadata_edit_mode_reports_unsupported_files_and_empty_folders() {
        let dir = tempfile::tempdir().unwrap();
        let empty_dir = dir.path().join("empty");
        fs::create_dir(&empty_dir).unwrap();
        let txt = dir.path().join("notes.txt");
        fs::write(&txt, b"hello").unwrap();

        let res = resolve_for_mode(
            &[empty_dir, txt],
            SelectionMode::MetadataEdit { recursive: true },
        );
        assert!(res.items.is_empty());
        let codes: Vec<_> = res.issues.iter().map(|i| i.error.code).collect();
        assert_eq!(codes, ["empty_folder", "invalid_extension"]);
    }

    #[test]
    fn is_artwork_path_accepts_supported_image_extensions_case_insensitively() {
        for ok in ["cover.png", "ART.JPG", "front.JPEG", "thumb.WebP"] {
            assert!(is_artwork_path(Path::new(ok)), "{ok}");
        }
        for bad in ["song.wav", "track.mp3", "readme.txt", "noext"] {
            assert!(!is_artwork_path(Path::new(bad)), "{bad}");
        }
    }
}
