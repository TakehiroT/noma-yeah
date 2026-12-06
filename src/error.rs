use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid RIFF header: {0}")]
    InvalidRiff(String),
    #[error("Unsupported WAV format: {0}")]
    UnsupportedFormat(String),
    #[error("RF64 / Wave64 files are not supported (file >= 4 GiB)")]
    RiffTooLarge,
    #[error("Audio processing error: {0}")]
    Audio(String),
    #[error("MP3 encoding failed: {0}")]
    Mp3Encode(String),
    #[error("OGG encoding failed: {0}")]
    OggEncode(String),
    #[error("FLAC encoding failed: {0}")]
    FlacEncode(String),
    #[error("Resampling failed: {0}")]
    Resample(String),
    #[error("Metadata error: {0}")]
    Metadata(String),
    #[error("Unsupported image format: {0}")]
    UnsupportedImageFormat(String),
    #[error("Image exceeds limit: {0}")]
    ImageTooLarge(String),
    #[error("file modified externally {}: {detail}", path.display())]
    StaleFile { path: PathBuf, detail: String },
    #[error("file is locked by another process {}: {detail}", path.display())]
    FileLocked { path: PathBuf, detail: String },
    #[error("post-write verification failed for {}: {detail}", path.display())]
    VerificationFailed { path: PathBuf, detail: String },
    #[error("rename conflict for {}: {detail}", path.display())]
    RenameConflict { path: PathBuf, detail: String },
    #[error("invalid template: {0}")]
    InvalidTemplate(String),
    #[error("access denied for {}: {detail}", path.display())]
    AccessDenied { path: PathBuf, detail: String },
    #[error("output directory is not writable {}: {detail}", path.display())]
    OutputDirNotWritable { path: PathBuf, detail: String },
    #[error("output already exists: {0}")]
    OutputConflict(PathBuf),
    #[error("invalid path {}: {detail}", path.display())]
    InvalidPath { path: PathBuf, detail: String },
    #[error("background task failed: {0}")]
    TaskJoin(String),
    #[error("no audio output device available")]
    PlaybackNoDevice,
    #[error("audio output device is busy: {0}")]
    PlaybackDeviceBusy(String),
    #[error("audio output device disconnected: {0}")]
    PlaybackDeviceDisconnected(String),
    #[error("playback file missing {}: {detail}", path.display())]
    PlaybackFileMissing { path: PathBuf, detail: String },
    #[error("audio playback format unsupported: {0}")]
    PlaybackUnsupported(String),
    #[error("audio playback failed: {0}")]
    Playback(String),
    #[error("{stage} failed for {}: {source}", path.display())]
    Filesystem {
        stage: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{detail}")]
    Context {
        code: &'static str,
        stage: &'static str,
        path: PathBuf,
        detail: String,
        retryable: bool,
    },
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn at_path(self, stage: &'static str, path: &Path) -> Self {
        let code = self.code();
        let retryable = self.retryable();
        Self::Context {
            code,
            stage,
            path: path.to_path_buf(),
            detail: self.to_string(),
            retryable,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) | Self::Filesystem { .. } => "io_error",
            Self::InvalidRiff(_) => "invalid_riff",
            Self::UnsupportedFormat(_) => "unsupported_format",
            Self::RiffTooLarge => "riff_too_large",
            Self::Audio(_) => "audio_error",
            Self::Mp3Encode(_) => "mp3_encode_error",
            Self::OggEncode(_) => "ogg_encode_error",
            Self::FlacEncode(_) => "flac_encode_error",
            Self::Resample(_) => "resample_error",
            Self::Metadata(_) => "metadata_error",
            Self::UnsupportedImageFormat(_) => "unsupported_image_format",
            Self::ImageTooLarge(_) => "image_too_large",
            Self::StaleFile { .. } => "stale_file",
            Self::FileLocked { .. } => "file_locked",
            Self::VerificationFailed { .. } => "verification_failed",
            Self::RenameConflict { .. } => "rename_conflict",
            Self::InvalidTemplate(_) => "invalid_template",
            Self::AccessDenied { .. } => "access_denied",
            Self::OutputDirNotWritable { .. } => "output_dir_not_writable",
            Self::OutputConflict(_) => "output_conflict",
            Self::InvalidPath { .. } => "invalid_path",
            Self::TaskJoin(_) => "task_join_error",
            Self::PlaybackNoDevice => "playback_no_device",
            Self::PlaybackDeviceBusy(_) => "playback_device_busy",
            Self::PlaybackDeviceDisconnected(_) => "playback_device_disconnected",
            Self::PlaybackFileMissing { .. } => "playback_file_missing",
            Self::PlaybackUnsupported(_) => "playback_unsupported",
            Self::Playback(_) => "playback_error",
            Self::Context { code, .. } => code,
        }
    }

    pub fn stage(&self) -> &'static str {
        match self {
            Self::Io(_) => "filesystem",
            Self::InvalidRiff(_) => "read",
            Self::UnsupportedFormat(_) | Self::RiffTooLarge => "validate",
            Self::Audio(_) | Self::Resample(_) => "convert",
            Self::Mp3Encode(_) | Self::OggEncode(_) | Self::FlacEncode(_) => "encode",
            Self::Metadata(_) => "metadata",
            Self::UnsupportedImageFormat(_) | Self::ImageTooLarge(_) => "artwork",
            Self::StaleFile { .. } | Self::FileLocked { .. } => "commit",
            Self::VerificationFailed { .. } => "verify",
            Self::RenameConflict { .. } | Self::InvalidTemplate(_) => "planning",
            Self::AccessDenied { .. } => "authz",
            Self::OutputDirNotWritable { .. } => "planning",
            Self::OutputConflict(_) => "commit",
            Self::InvalidPath { .. } => "planning",
            Self::TaskJoin(_) => "runtime",
            Self::PlaybackNoDevice
            | Self::PlaybackDeviceBusy(_)
            | Self::PlaybackDeviceDisconnected(_)
            | Self::PlaybackFileMissing { .. }
            | Self::PlaybackUnsupported(_)
            | Self::Playback(_) => "playback",
            Self::Filesystem { stage, .. } | Self::Context { stage, .. } => stage,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::OutputConflict(path)
            | Self::InvalidPath { path, .. }
            | Self::StaleFile { path, .. }
            | Self::FileLocked { path, .. }
            | Self::VerificationFailed { path, .. }
            | Self::RenameConflict { path, .. }
            | Self::AccessDenied { path, .. }
            | Self::OutputDirNotWritable { path, .. }
            | Self::PlaybackFileMissing { path, .. }
            | Self::Filesystem { path, .. }
            | Self::Context { path, .. } => Some(path.as_path()),
            _ => None,
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::InvalidRiff(_)
            | Self::UnsupportedFormat(_)
            | Self::RiffTooLarge
            | Self::Metadata(_)
            | Self::UnsupportedImageFormat(_)
            | Self::ImageTooLarge(_)
            | Self::StaleFile { .. }
            | Self::VerificationFailed { .. }
            | Self::RenameConflict { .. }
            | Self::InvalidTemplate(_)
            | Self::AccessDenied { .. }
            | Self::InvalidPath { .. }
            | Self::PlaybackFileMissing { .. }
            | Self::PlaybackUnsupported(_) => false,
            Self::Context { retryable, .. } => *retryable,
            _ => true,
        }
    }
}

/// An [`AppError`] flattened into plain data, so queue rows can store and
/// clone a failure (`AppError` itself is not `Clone`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessingError {
    pub code: &'static str,
    pub stage: &'static str,
    pub path: Option<PathBuf>,
    pub detail: String,
    pub retryable: bool,
}

impl ProcessingError {
    /// The reason people read on screen; see [`reason_ja`].
    #[must_use]
    pub fn reason_ja(&self) -> String {
        reason_ja(self.code, &self.detail, self.path.as_deref())
    }
}

/// The reason people read on screen (§4.10, U13): plain Japanese chosen by `code`,
/// never the English `detail` kept for MCP and logs. Ends with 「。」.
#[must_use]
pub fn reason_ja(code: &str, detail: &str, path: Option<&Path>) -> String {
    let mut reason = match code {
        // The app writes these details in Japanese itself (selection and planning).
        "duplicate_input"
        | "invalid_extension"
        | "invalid_type"
        | "empty_folder"
        | "batch_limit_exceeded"
        | "invalid_plan" => detail.to_owned(),
        "output_conflict" => match path.and_then(Path::file_name) {
            Some(name) => format!(
                "同じ名前の出力ファイル（{}）がすでにあります",
                name.to_string_lossy()
            ),
            None => "同じ名前の出力ファイルがすでにあります".to_owned(),
        },
        code => reason_for_code(code).to_owned(),
    };
    if !reason.ends_with('。') {
        reason.push('。');
    }
    reason
}

fn reason_for_code(code: &str) -> &'static str {
    match code {
        "io_error" => "ファイルを読み書きできませんでした",
        "stat_error" => "ファイルの情報を読み取れませんでした",
        "invalid_riff" => "WAV ファイルとして読み取れません",
        "unsupported_format" => "この音声の形式には対応していません",
        "riff_too_large" => "4 GB 以上の WAV には対応していません",
        "audio_error" => "音声を処理できませんでした",
        "mp3_encode_error" => "MP3 に変換できませんでした",
        "ogg_encode_error" => "OGG に変換できませんでした",
        "flac_encode_error" => "FLAC に変換できませんでした",
        "resample_error" => "標本化周波数を変換できませんでした",
        "metadata_error" => "タグを読み書きできませんでした",
        "unsupported_image_format" => "この画像の形式には対応していません",
        "image_too_large" => "画像が大きすぎます",
        "stale_file" => "読み込んだあとに、ファイルがほかのアプリで変更されました",
        "file_locked" => "ほかのアプリがファイルを使っています",
        "verification_failed" => "書き込んだ内容を確かめられませんでした",
        "rename_conflict" => "同じ名前のファイルがあるか、使えない名前です",
        "invalid_template" => "名前やタグの書式を読み取れません",
        "access_denied" => "このファイルにはアクセスできません",
        "output_dir_not_writable" => {
            "このフォルダーには書き込めません（アクセス権を確認してください）"
        }
        "invalid_path" => "この場所や名前は使えません",
        "task_join_error" => "処理が途中で止まりました",
        "playback_no_device" => {
            "音声の再生デバイスが見つかりません。スピーカーやヘッドホンを接続してからもう一度お試しください"
        }
        "playback_device_busy" => {
            "ほかのアプリが音声デバイスを使っています。ほかの再生を止めてからもう一度お試しください"
        }
        "playback_device_disconnected" => {
            "再生中に音声デバイスが切断されました。接続を確認してからもう一度再生してください"
        }
        "playback_file_missing" => {
            "再生するファイルが見つかりませんでした。移動または削除された可能性があります"
        }
        "playback_unsupported" => "この音声の再生には対応していません",
        "playback_error" => "音声を再生できませんでした",
        _ => "処理できませんでした",
    }
}

impl From<&AppError> for ProcessingError {
    fn from(error: &AppError) -> Self {
        Self {
            code: error.code(),
            stage: error.stage(),
            path: error.path().map(Path::to_path_buf),
            detail: error.to_string(),
            retryable: error.retryable(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_conflict_is_a_retryable_commit_failure_at_the_output() {
        let error = ProcessingError::from(&AppError::OutputConflict(PathBuf::from("C:/out.wav")));
        assert_eq!((error.code, error.stage), ("output_conflict", "commit"));
        assert_eq!(error.path.as_deref(), Some(Path::new("C:/out.wav")));
        assert!(error.retryable);
        assert!(error.detail.contains("out.wav"));
    }

    #[test]
    fn an_invalid_riff_is_not_retryable_and_has_no_path() {
        let error = ProcessingError::from(&AppError::InvalidRiff("bad header".into()));
        assert_eq!((error.code, error.stage), ("invalid_riff", "read"));
        assert!(error.path.is_none());
        assert!(!error.retryable);
        assert!(error.detail.contains("bad header"));
    }

    #[test]
    fn context_keeps_the_original_code_and_adds_the_failing_path() {
        let error = ProcessingError::from(
            &AppError::InvalidRiff("bad header".into()).at_path("read", Path::new("C:/broken.wav")),
        );
        assert_eq!((error.code, error.stage), ("invalid_riff", "read"));
        assert_eq!(error.path.as_deref(), Some(Path::new("C:/broken.wav")));
        assert!(!error.retryable);
    }

    /// Runs of three or more ASCII letters read as English, except format names.
    fn english_words(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_ascii_alphabetic())
            .filter(|word| word.len() >= 3 && !["WAV", "OGG", "FLAC"].contains(word))
            .map(str::to_owned)
            .collect()
    }

    /// U13: every code the library can report reads as a Japanese sentence on screen,
    /// while `detail` keeps the English text MCP clients get.
    #[test]
    fn every_error_code_has_a_japanese_reason_and_keeps_the_english_detail() {
        let path = || PathBuf::from("C:/music/a.wav");
        let io = || std::io::Error::other("denied");
        let errors = [
            AppError::Io(io()),
            AppError::InvalidRiff("expected 'RIFF', found \"This\"".into()),
            AppError::UnsupportedFormat("32-bit float".into()),
            AppError::RiffTooLarge,
            AppError::Audio("x".into()),
            AppError::Mp3Encode("x".into()),
            AppError::OggEncode("x".into()),
            AppError::FlacEncode("x".into()),
            AppError::Resample("x".into()),
            AppError::Metadata("x".into()),
            AppError::UnsupportedImageFormat("gif".into()),
            AppError::ImageTooLarge("64 MB".into()),
            AppError::StaleFile {
                path: path(),
                detail: "x".into(),
            },
            AppError::FileLocked {
                path: path(),
                detail: "x".into(),
            },
            AppError::VerificationFailed {
                path: path(),
                detail: "x".into(),
            },
            AppError::RenameConflict {
                path: path(),
                detail: "x".into(),
            },
            AppError::InvalidTemplate("x".into()),
            AppError::AccessDenied {
                path: path(),
                detail: "x".into(),
            },
            AppError::OutputDirNotWritable {
                path: PathBuf::from("C:/locked"),
                detail: "permission denied".into(),
            },
            AppError::OutputConflict(PathBuf::from("C:/music/a.nomayeah.wav")),
            AppError::InvalidPath {
                path: path(),
                detail: "x".into(),
            },
            AppError::TaskJoin("x".into()),
            AppError::PlaybackNoDevice,
            AppError::PlaybackDeviceBusy("exclusive mode".into()),
            AppError::PlaybackDeviceDisconnected("unplugged".into()),
            AppError::PlaybackFileMissing {
                path: path(),
                detail: "not found".into(),
            },
            AppError::PlaybackUnsupported("bad codec".into()),
            AppError::Playback("stream init failed".into()),
            AppError::Filesystem {
                stage: "write",
                path: path(),
                source: io(),
            },
            AppError::InvalidRiff("bad".into()).at_path("read", &path()),
        ];
        for error in &errors {
            let flat = ProcessingError::from(error);
            let reason = flat.reason_ja();
            // A file name in （） is the person's own data, not an internal message.
            let prose = reason.split('（').next().unwrap_or_default();
            assert!(
                english_words(prose).is_empty(),
                "{}: English on screen: {reason}",
                flat.code
            );
            assert!(reason.ends_with('。'), "{reason}");
            assert_ne!(
                reason, "処理できませんでした。",
                "{} has no reason",
                flat.code
            );
            assert!(!english_words(&flat.detail).is_empty(), "{}", flat.detail);
        }
        let conflict = ProcessingError::from(&AppError::OutputConflict(PathBuf::from(
            "C:/music/06_aurora.nomayeah.wav",
        )));
        assert_eq!(
            conflict.reason_ja(),
            "同じ名前の出力ファイル（06_aurora.nomayeah.wav）がすでにあります。"
        );
    }

    #[test]
    fn app_written_japanese_details_pass_through_and_unknown_codes_stay_japanese() {
        let error = |code, detail: &str| ProcessingError {
            code,
            stage: "selection",
            path: None,
            detail: detail.to_owned(),
            retryable: false,
        };
        assert_eq!(
            error("invalid_extension", "WAV ファイルだけを追加できます。").reason_ja(),
            "WAV ファイルだけを追加できます。"
        );
        assert_eq!(
            error("stat_error", "The system cannot find the file (os error 2)").reason_ja(),
            "ファイルの情報を読み取れませんでした。"
        );
        assert_eq!(
            error("some_new_code", "Something broke").reason_ja(),
            "処理できませんでした。"
        );
    }

    #[test]
    fn metadata_and_artwork_errors_report_structured_codes_and_stages() {
        let cases = [
            (
                AppError::FlacEncode("invalid frame".into()),
                "flac_encode_error",
                "encode",
                None,
                true,
            ),
            (
                AppError::Metadata("bad tag".into()),
                "metadata_error",
                "metadata",
                None,
                false,
            ),
            (
                AppError::UnsupportedImageFormat("gif".into()),
                "unsupported_image_format",
                "artwork",
                None,
                false,
            ),
            (
                AppError::ImageTooLarge("64 MB".into()),
                "image_too_large",
                "artwork",
                None,
                false,
            ),
            (
                AppError::StaleFile {
                    path: PathBuf::from("C:/a.wav"),
                    detail: "changed".into(),
                },
                "stale_file",
                "commit",
                Some(Path::new("C:/a.wav")),
                false,
            ),
            (
                AppError::FileLocked {
                    path: PathBuf::from("C:/locked.wav"),
                    detail: "sharing violation".into(),
                },
                "file_locked",
                "commit",
                Some(Path::new("C:/locked.wav")),
                true,
            ),
            (
                AppError::VerificationFailed {
                    path: PathBuf::from("C:/a.wav"),
                    detail: "mismatch".into(),
                },
                "verification_failed",
                "verify",
                Some(Path::new("C:/a.wav")),
                false,
            ),
            (
                AppError::RenameConflict {
                    path: PathBuf::from("C:/CON.wav"),
                    detail: "reserved name".into(),
                },
                "rename_conflict",
                "planning",
                Some(Path::new("C:/CON.wav")),
                false,
            ),
            (
                AppError::InvalidTemplate("unknown function $foo".into()),
                "invalid_template",
                "planning",
                None,
                false,
            ),
            (
                AppError::AccessDenied {
                    path: PathBuf::from("C:/secret.wav"),
                    detail: "outside root".into(),
                },
                "access_denied",
                "authz",
                Some(Path::new("C:/secret.wav")),
                false,
            ),
            (
                AppError::OutputDirNotWritable {
                    path: PathBuf::from("C:/locked"),
                    detail: "permission denied".into(),
                },
                "output_dir_not_writable",
                "planning",
                Some(Path::new("C:/locked")),
                true,
            ),
        ];

        for (err, code, stage, path, retryable) in cases {
            let flat = ProcessingError::from(&err);
            assert_eq!(flat.code, code);
            assert_eq!(flat.stage, stage);
            assert_eq!(flat.path.as_deref(), path);
            assert_eq!(flat.retryable, retryable);
        }
    }
}
