use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::OutputFormatKind;
use crate::error::{AppError, AppResult};
use crate::metadata::actions::sanitize_filename_stem;
use crate::metadata::codec::wav as wav_codec;
use crate::metadata::model::{AudioFormat, TrackMetadata};
use crate::metadata::template::{Template, TemplateContext};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedOutput {
    pub input: PathBuf,
    pub output: PathBuf,
}

pub fn plan_outputs(
    input_paths: &[PathBuf],
    output_format: OutputFormatKind,
    append_suffix: bool,
) -> AppResult<Vec<PlannedOutput>> {
    plan_outputs_in_dir(input_paths, output_format, append_suffix, None)
}

/// Plans no-clobber output paths for `input_paths`, optionally placing every
/// output inside `output_dir` instead of each input's parent directory.
pub fn plan_outputs_in_dir(
    input_paths: &[PathBuf],
    output_format: OutputFormatKind,
    append_suffix: bool,
    output_dir: Option<&Path>,
) -> AppResult<Vec<PlannedOutput>> {
    plan_outputs_by(
        input_paths,
        output_format.extension(),
        append_suffix,
        output_dir,
        |_, raw_path| input_stem(raw_path),
    )
}

/// Plans no-clobber output paths for `input_paths`, optionally formatting each
/// output filename stem via `filename_template` (e.g. `"$num(%track%,2) - %title%"`)
/// evaluated against `resolved_metadata` (design doc §3.2).
///
/// When `filename_template` is `None`, behavior is identical to [`plan_outputs`].
/// Every planned output stays in the same parent directory as its input and is
/// checked against Windows forbidden characters, reserved device names, the 240
/// UTF-16 code unit ceiling, intra-batch collisions, and existing files on disk.
pub fn plan_outputs_with_template(
    input_paths: &[PathBuf],
    output_format: OutputFormatKind,
    append_suffix: bool,
    filename_template: Option<&Template>,
    resolved_metadata: Option<&[TrackMetadata]>,
    sanitize_replacement: &str,
) -> AppResult<Vec<PlannedOutput>> {
    let extension = output_format.extension();
    if input_paths.is_empty() {
        return Ok(Vec::new());
    }
    if let (Some(_), Some(metas)) = (filename_template, resolved_metadata) {
        if metas.len() != input_paths.len() {
            return Err(AppError::InvalidTemplate(format!(
                "resolved metadata count ({}) does not match input count ({})",
                metas.len(),
                input_paths.len()
            )));
        }
    }
    plan_outputs_by(
        input_paths,
        extension,
        append_suffix,
        None,
        |idx, raw_path| {
            let Some(template) = filename_template else {
                return input_stem(raw_path);
            };
            let owned_meta;
            let meta = match resolved_metadata {
                Some(metas) => &metas[idx],
                None => {
                    owned_meta = wav_codec::read_path(raw_path)?.metadata;
                    &owned_meta
                }
            };
            let rendered = template.render(&TemplateContext::new(meta, Some(raw_path)))?;
            Ok(sanitize_filename_stem(&rendered, sanitize_replacement, raw_path)?.stem)
        },
    )
}

/// Plans no-clobber output paths whose stems the caller already rendered (the GUI
/// renders them from its tag layers). Stems are sanitized again here, so a name that
/// is unsafe on Windows never reaches the disk.
pub fn plan_outputs_with_stems(
    input_paths: &[PathBuf],
    output_format: OutputFormatKind,
    append_suffix: bool,
    stems: &[String],
) -> AppResult<Vec<PlannedOutput>> {
    plan_outputs_with_stems_in_dir(input_paths, output_format, append_suffix, stems, None)
}

/// Like [`plan_outputs_with_stems`], optionally placing every output inside
/// `output_dir` instead of each input's parent directory.
pub fn plan_outputs_with_stems_in_dir(
    input_paths: &[PathBuf],
    output_format: OutputFormatKind,
    append_suffix: bool,
    stems: &[String],
    output_dir: Option<&Path>,
) -> AppResult<Vec<PlannedOutput>> {
    if stems.len() != input_paths.len() {
        return Err(AppError::InvalidTemplate(format!(
            "output stem count ({}) does not match input count ({})",
            stems.len(),
            input_paths.len()
        )));
    }
    plan_outputs_by(
        input_paths,
        output_format.extension(),
        append_suffix,
        output_dir,
        |idx, raw_path| Ok(sanitize_filename_stem(&stems[idx], "_", raw_path)?.stem),
    )
}

fn input_stem(raw_path: &Path) -> AppResult<String> {
    Ok(raw_path
        .file_stem()
        .and_then(OsStr::to_str)
        .ok_or_else(|| invalid_path(raw_path, "input filename is not valid Unicode"))?
        .to_owned())
}

/// Shared planner: validates inputs, asks `stem_for` for each output stem, then
/// resolves collisions against the batch and the disk.
fn plan_outputs_by(
    input_paths: &[PathBuf],
    extension: &str,
    append_suffix: bool,
    output_dir: Option<&Path>,
    mut stem_for: impl FnMut(usize, &Path) -> AppResult<String>,
) -> AppResult<Vec<PlannedOutput>> {
    if input_paths.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(dir) = output_dir {
        validate_output_dir(dir)?;
    }
    let mut inputs = Vec::with_capacity(input_paths.len());
    let mut input_keys = HashSet::with_capacity(input_paths.len());
    // Track physical file identity in O(N) instead of O(N^2) pairwise
    // `is_same_file` opens. Scoped to this validation loop so every handle is
    // closed immediately once physical uniqueness is verified.
    {
        let mut seen_handles = HashSet::with_capacity(input_paths.len());
        for raw in input_paths {
            let path = Path::new(raw);
            validate_input(path)?;
            let canonical = canonicalize_checked(path, "input path cannot be resolved")?;
            let key = windows_path_key(&canonical);
            if !input_keys.insert(key) {
                return Err(invalid_path(path, "duplicate input path"));
            }
            let handle = same_file::Handle::from_path(&canonical).map_err(|error| {
                if crate::audio::atomic::is_io_sharing_violation(&error) {
                    AppError::FileLocked {
                        path: path.to_path_buf(),
                        detail: format!("input identity cannot be verified: {error}"),
                    }
                } else {
                    invalid_path(path, format!("input identity cannot be verified: {error}"))
                }
            })?;
            if !seen_handles.insert(handle) {
                return Err(invalid_path(path, "duplicate physical input file"));
            }
            inputs.push((raw.clone(), canonical));
        }
    }

    let mut unavailable = input_keys;
    let mut validated_parents: HashSet<PathBuf> = HashSet::new();
    let mut plan = Vec::with_capacity(inputs.len());
    for (idx, (raw, _canonical)) in inputs.iter().enumerate() {
        // `output_path` must be built from the original, non-canonicalized
        // input path. `std::fs::canonicalize` returns Windows' `\\?\`
        // verbatim-prefixed form, which must never leak into the UI or the
        // write path. The canonical form (`_canonical`) stays scoped to the
        // duplicate / physical-identity checks performed above.
        let raw_path = Path::new(raw);
        let parent = match output_dir {
            Some(dir) => dir,
            None => {
                let p = raw_path
                    .parent()
                    .ok_or_else(|| invalid_path(raw_path, "input has no parent directory"))?;
                if !validated_parents.contains(p) {
                    validate_directory(p)?;
                    validated_parents.insert(p.to_path_buf());
                }
                p
            }
        };
        let stem = stem_for(idx, raw_path)?;
        let base = if append_suffix {
            format!("{stem}.nomayeah")
        } else {
            stem
        };
        let mut suffix = 1_u32;
        let output = loop {
            let filename = if suffix == 1 {
                format!("{base}.{extension}")
            } else {
                format!("{base} ({suffix}).{extension}")
            };
            let candidate = parent.join(filename);
            validate_safe_path(&candidate)?;
            if windows_utf16_len(&candidate) > 240 {
                return Err(invalid_path(
                    &candidate,
                    "planned output path exceeds 240 UTF-16 units",
                ));
            }
            let key = windows_path_key(&candidate);
            if unavailable.contains(&key) || path_item_exists(&candidate)? {
                suffix = suffix.checked_add(1).ok_or_else(|| {
                    invalid_path(&candidate, "no collision-free output name is available")
                })?;
                continue;
            }
            unavailable.insert(key);
            break candidate;
        };
        plan.push(PlannedOutput {
            input: raw.clone(),
            output,
        });
    }
    Ok(plan)
}

pub fn validate_input(path: &Path) -> AppResult<()> {
    validate_safe_path(path)?;
    if !path.is_absolute() {
        return Err(invalid_path(path, "input path must be absolute"));
    }
    if !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
    {
        return Err(invalid_path(path, "input must have a .wav extension"));
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        if crate::audio::atomic::is_io_sharing_violation(&error) {
            AppError::FileLocked {
                path: path.to_path_buf(),
                detail: format!("input metadata cannot be read: {error}"),
            }
        } else {
            invalid_path(path, format!("input metadata cannot be read: {error}"))
        }
    })?;
    if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_file() {
        return Err(invalid_path(path, "input must be a regular file"));
    }
    Ok(())
}

/// Validates that `path` is a safe, absolute, non-link existing cover artwork file
/// (`.png`, `.jpg`, `.jpeg`, or `.webp`) whose ancestor directories contain no
/// symlinks or NTFS reparse points.
pub fn validate_artwork_path(path: &Path) -> AppResult<()> {
    validate_safe_path(path)?;
    let supported_ext = path.extension().and_then(OsStr::to_str).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("png")
            || ext.eq_ignore_ascii_case("jpg")
            || ext.eq_ignore_ascii_case("jpeg")
            || ext.eq_ignore_ascii_case("webp")
    });
    if !supported_ext {
        return Err(AppError::UnsupportedImageFormat(format!(
            "unsupported artwork extension for {}; supported: .png, .jpg, .jpeg, .webp",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid_path(path, "artwork path has no parent directory"))?;
    validate_directory(parent)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|source| AppError::Filesystem {
        stage: "read",
        path: path.to_path_buf(),
        source,
    })?;
    if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_file() {
        return Err(invalid_path(
            path,
            "artwork input must be a regular file (links and directories are not allowed)",
        ));
    }
    Ok(())
}

/// Validates that `path` is a safe, absolute, non-link existing audio file in a
/// supported Phase 1 metadata format (`.wav`, `.mp3`, `.ogg`, `.flac`) and that
/// every ancestor directory is a real non-reparse directory.
pub fn validate_editable_target(path: &Path) -> AppResult<AudioFormat> {
    validate_safe_path(path)?;
    let format = AudioFormat::from_path(path).ok_or_else(|| {
        AppError::UnsupportedFormat(format!(
            "unsupported audio metadata format for {}",
            path.display()
        ))
        .at_path("validate", path)
    })?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid_path(path, "target has no parent directory"))?;
    validate_directory(parent)?;
    let metadata = std::fs::symlink_metadata(path).map_err(|source| AppError::Filesystem {
        stage: "validate",
        path: path.to_path_buf(),
        source,
    })?;
    if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_file() {
        return Err(invalid_path(
            path,
            "target must be a regular file (links and directories are not allowed)",
        ));
    }
    Ok(format)
}

/// Validates that `path` is a safe, absolute, existing, writable directory with no
/// symlinks or NTFS reparse points in `path` or any ancestor directory.
pub fn validate_output_dir(path: &Path) -> AppResult<()> {
    validate_safe_path(path)?;
    validate_directory(path)?;
    probe_directory_writable(path)
}

/// Returns `true` when an I/O error represents a write-permission denial or a
/// read-only filesystem (`ERROR_ACCESS_DENIED` = 5, `ERROR_WRITE_PROTECT` = 19 on Windows).
#[must_use]
pub(crate) fn is_write_denied_error(source: &std::io::Error) -> bool {
    if matches!(
        source.kind(),
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(source.raw_os_error(), Some(5 | 19))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Verifies that the current process can create and remove a file inside `path`.
///
/// On Windows, `metadata.permissions().readonly()` on a directory does not reflect
/// NTFS ACL denials (such as `Deny FILE_ADD_FILE`), so we create and immediately
/// remove a unique temporary probe file.
pub fn probe_directory_writable(path: &Path) -> AppResult<()> {
    let probe = tempfile::Builder::new()
        .prefix(".nomayeah-probe-")
        .suffix(".tmp")
        .tempfile_in(path)
        .map_err(|source| {
            if is_write_denied_error(&source) {
                AppError::OutputDirNotWritable {
                    path: path.to_path_buf(),
                    detail: source.to_string(),
                }
            } else {
                AppError::Filesystem {
                    stage: "planning",
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
    if let Err(source) = probe.close() {
        if source.kind() != ErrorKind::NotFound {
            if is_write_denied_error(&source) {
                return Err(AppError::OutputDirNotWritable {
                    path: path.to_path_buf(),
                    detail: source.to_string(),
                });
            }
            return Err(AppError::Filesystem {
                stage: "planning",
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

/// Validates that every ancestor directory of `path` is a real directory without
/// symlinks or NTFS reparse points.
pub fn validate_directory_chain(path: &Path) -> AppResult<()> {
    validate_directory(path)
}

/// Validates a planned rename destination against Windows path safety, the 240
/// UTF-16 code unit limit, expected extension, and parent directory safety.
pub fn validate_rename_destination(path: &Path, expected_extension: &str) -> AppResult<()> {
    validate_safe_path(path).map_err(|err| AppError::RenameConflict {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    if windows_utf16_len(path) > 240 {
        return Err(AppError::RenameConflict {
            path: path.to_path_buf(),
            detail: "planned rename path exceeds 240 UTF-16 units".into(),
        });
    }
    if !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|actual| actual.eq_ignore_ascii_case(expected_extension))
    {
        return Err(AppError::RenameConflict {
            path: path.to_path_buf(),
            detail: format!("rename target must preserve .{expected_extension} extension"),
        });
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid_path(path, "rename target has no parent directory"))?;
    validate_directory(parent)
}

/// Returns `true` when the stem before the first `.` is a Windows reserved
/// device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`).
#[must_use]
pub fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .is_some_and(|number| number.len() == 1 && matches!(number.as_bytes()[0], b'1'..=b'9'))
        || upper
            .strip_prefix("LPT")
            .is_some_and(|number| number.len() == 1 && matches!(number.as_bytes()[0], b'1'..=b'9'))
}

fn validate_directory(path: &Path) -> AppResult<()> {
    for component in path.ancestors() {
        if component.as_os_str().is_empty() {
            continue;
        }
        let metadata = std::fs::symlink_metadata(component).map_err(|error| {
            invalid_path(
                component,
                format!("output directory component cannot be inspected: {error}"),
            )
        })?;
        if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_dir() {
            return Err(invalid_path(
                component,
                "output directory cannot contain a link or reparse point",
            ));
        }
    }
    canonicalize_checked(path, "output directory cannot be resolved")?;
    Ok(())
}

pub fn validate_safe_path(path: &Path) -> AppResult<()> {
    if !path.is_absolute() {
        return Err(invalid_path(path, "path must be absolute"));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(invalid_path(
                    path,
                    "path cannot contain parent traversal (`..`)",
                ));
            }
            Component::Normal(value) => {
                let value = value
                    .to_str()
                    .ok_or_else(|| invalid_path(path, "path component is not valid Unicode"))?;
                if value.is_empty()
                    || value.ends_with(['.', ' '])
                    || value.chars().any(|character| {
                        character <= '\u{1f}'
                            || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                    })
                {
                    return Err(invalid_path(
                        path,
                        "path contains an unsafe Windows component",
                    ));
                }
                let raw_stem = value.split('.').next().unwrap_or(value);
                let stem = raw_stem.trim_end();
                if is_windows_reserved_name(value) || stem.len() != raw_stem.len() {
                    return Err(invalid_path(path, "path contains a reserved Windows name"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn validate_output_path(path: &Path, extension: &str) -> AppResult<()> {
    validate_safe_path(path)?;
    if windows_utf16_len(path) > 240 {
        return Err(invalid_path(path, "output path exceeds 240 UTF-16 units"));
    }
    if !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|actual| actual.eq_ignore_ascii_case(extension))
    {
        return Err(invalid_path(
            path,
            format!("output must have a .{extension} extension"),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid_path(path, "output has no parent directory"))?;
    validate_directory(parent)
}

pub(crate) fn path_item_exists(path: &Path) -> AppResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(invalid_path(
            path,
            format!("output candidate cannot be inspected: {error}"),
        )),
    }
}

fn canonicalize_checked(path: &Path, context: &str) -> AppResult<std::path::PathBuf> {
    std::fs::canonicalize(path).map_err(|error| {
        if crate::audio::atomic::is_io_sharing_violation(&error) {
            AppError::FileLocked {
                path: path.to_path_buf(),
                detail: format!("{context}: {error}"),
            }
        } else {
            invalid_path(path, format!("{context}: {error}"))
        }
    })
}

fn invalid_path(path: &Path, detail: impl Into<String>) -> AppError {
    AppError::InvalidPath {
        path: path.to_path_buf(),
        detail: detail.into(),
    }
}

pub(crate) fn windows_path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

#[cfg(windows)]
pub(crate) fn windows_utf16_len(path: &Path) -> usize {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().count()
}

#[cfg(not(windows))]
pub(crate) fn windows_utf16_len(path: &Path) -> usize {
    path.to_string_lossy().encode_utf16().count()
}

pub(crate) fn is_reparse_or_symlink(metadata: &std::fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn with_suffix_appends_nomayeah_before_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("song.wav");
        fs::write(&input, b"audio").unwrap();
        let name = |format: OutputFormatKind| {
            let plan = plan_outputs(std::slice::from_ref(&input), format, true).unwrap();
            plan[0].output.file_name().unwrap().to_owned()
        };

        assert_eq!(name(OutputFormatKind::Wav), "song.nomayeah.wav");
        assert_eq!(name(OutputFormatKind::Mp3), "song.nomayeah.mp3");
        assert_eq!(name(OutputFormatKind::Ogg), "song.nomayeah.ogg");
        assert_eq!(name(OutputFormatKind::Flac), "song.nomayeah.flac");

        let template = Template::parse("$num(%track%,2) - %title%").unwrap();
        let meta = vec![TrackMetadata {
            track_number: Some(1),
            title: Some("Opening".to_owned()),
            ..TrackMetadata::default()
        }];
        let templated = plan_outputs_with_template(
            std::slice::from_ref(&input),
            OutputFormatKind::Mp3,
            true,
            Some(&template),
            Some(&meta),
            "_",
        )
        .unwrap();
        assert_eq!(
            templated[0].output.file_name().unwrap(),
            "01 - Opening.nomayeah.mp3"
        );
    }

    #[test]
    fn assigns_numbered_names_around_existing_and_batch_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("song.wav");
        let two = dir.path().join("song.nomayeah.wav");
        fs::write(&one, b"one").unwrap();
        fs::write(&two, b"two").unwrap();

        let plan = plan_outputs(&[one, two], OutputFormatKind::Wav, true).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].output.file_name().unwrap(), "song.nomayeah (2).wav");
        assert_eq!(
            plan[1].output.file_name().unwrap(),
            "song.nomayeah.nomayeah.wav"
        );
    }

    #[test]
    fn without_suffix_keeps_the_stem_and_numbers_only_on_collision() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("song.wav");
        fs::write(&input, b"audio").unwrap();
        let name = |format: OutputFormatKind| {
            let plan = plan_outputs(std::slice::from_ref(&input), format, false).unwrap();
            plan[0].output.file_name().unwrap().to_owned()
        };

        // WAV collides with the input itself and must never replace it.
        assert_eq!(name(OutputFormatKind::Wav), "song (2).wav");
        assert_eq!(name(OutputFormatKind::Mp3), "song.mp3");
        assert_eq!(name(OutputFormatKind::Ogg), "song.ogg");
        assert_eq!(name(OutputFormatKind::Flac), "song.flac");

        fs::write(dir.path().join("song.mp3"), b"existing").unwrap();
        assert_eq!(name(OutputFormatKind::Mp3), "song (2).mp3");
        fs::write(dir.path().join("song.flac"), b"existing").unwrap();
        assert_eq!(name(OutputFormatKind::Flac), "song (2).flac");
    }

    #[test]
    fn treats_case_aliases_as_the_same_planned_windows_path() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("VOICE.wav");
        let lower = dir.path().join("voice.WAV");
        fs::write(&upper, b"one").unwrap();
        if fs::write(&lower, b"two").is_ok() && upper != lower {
            let result = plan_outputs(&[upper, lower], OutputFormatKind::Mp3, true);
            #[cfg(windows)]
            assert!(
                result.is_err(),
                "Windows aliases must be rejected as duplicate inputs"
            );
            #[cfg(not(windows))]
            assert!(result.is_ok());
        }
    }

    #[test]
    fn rejects_reserved_names_trailing_space_and_relative_paths() {
        let relative = plan_outputs(&["track.wav".into()], OutputFormatKind::Wav, true);
        assert!(relative.is_err());

        let dir = tempfile::tempdir().unwrap();
        for name in ["CON.wav", "bad .wav"] {
            let path = dir.path().join(name);
            fs::write(&path, b"x").unwrap();
            assert!(plan_outputs(&[path], OutputFormatKind::Wav, true).is_err());
        }
    }

    #[test]
    fn hardlinked_inputs_are_rejected_as_the_same_physical_file() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("a.wav");
        let alias = dir.path().join("b.wav");
        fs::write(&original, b"audio").unwrap();
        fs::hard_link(&original, &alias).unwrap();
        assert!(plan_outputs(&[original, alias], OutputFormatKind::Wav, true).is_err());
    }

    #[test]
    fn planned_output_path_does_not_leak_the_windows_verbatim_prefix() {
        // std::fs::canonicalize() returns `\\?\C:\...` on Windows. That
        // internal form must never reach the UI or the write path — only
        // the raw (non-canonicalized) input path may be used to build
        // `output_path`. Canonicalization stays scoped to duplicate /
        // physical-identity checks.
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("clip.wav");
        fs::write(&input, b"audio").unwrap();

        let plan = plan_outputs(&[input], OutputFormatKind::Wav, true).unwrap();
        assert_eq!(plan.len(), 1);
        let (output, input) = (
            plan[0].output.display().to_string(),
            plan[0].input.display().to_string(),
        );
        assert!(
            !output.starts_with(r"\\?\"),
            "output_path leaked the verbatim prefix: {output}"
        );
        assert!(
            !input.starts_with(r"\\?\"),
            "input_path leaked the verbatim prefix: {input}"
        );
    }

    #[test]
    fn validate_editable_target_accepts_phase1_formats_and_rejects_others() {
        let dir = tempfile::tempdir().unwrap();
        for (name, expected) in [
            ("a.wav", AudioFormat::Wav),
            ("b.MP3", AudioFormat::Mp3),
            ("c.ogg", AudioFormat::Ogg),
            ("d.Flac", AudioFormat::Flac),
        ] {
            let p = dir.path().join(name);
            fs::write(&p, b"stub").unwrap();
            assert_eq!(validate_editable_target(&p).unwrap(), expected);
        }

        let unsupported = dir.path().join("e.m4a");
        fs::write(&unsupported, b"stub").unwrap();
        assert_eq!(
            validate_editable_target(&unsupported).unwrap_err().code(),
            "unsupported_format"
        );

        let subdir = dir.path().join("folder.wav");
        fs::create_dir(&subdir).unwrap();
        assert_eq!(
            validate_editable_target(&subdir).unwrap_err().code(),
            "invalid_path"
        );

        let traversal = dir.path().join("..").join("a.wav");
        assert_eq!(
            validate_editable_target(&traversal).unwrap_err().code(),
            "invalid_path"
        );
    }

    #[test]
    fn validate_rename_destination_rejects_reserved_forbidden_and_long_paths() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("01 - Track.mp3");
        assert!(validate_rename_destination(&ok, "mp3").is_ok());

        for bad in ["CON.mp3", "NUL.mp3", "COM1.mp3", "LPT9.mp3", "a<b.mp3"] {
            let p = dir.path().join(bad);
            let err = validate_rename_destination(&p, "mp3").unwrap_err();
            assert_eq!(err.code(), "rename_conflict", "expected conflict for {bad}");
        }

        let long_stem = "あ".repeat(250);
        let too_long = dir.path().join(format!("{long_stem}.mp3"));
        assert_eq!(
            validate_rename_destination(&too_long, "mp3")
                .unwrap_err()
                .code(),
            "rename_conflict"
        );
    }

    #[test]
    fn plan_outputs_with_template_renders_sanitizes_and_avoids_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let one = dir.path().join("raw1.wav");
        let two = dir.path().join("raw2.wav");
        fs::write(&one, b"one").unwrap();
        fs::write(&two, b"two").unwrap();
        // Existing file on disk to test no-clobber numbering.
        fs::write(dir.path().join("01 - Nayu - Opening_Live.mp3"), b"taken").unwrap();

        let template = Template::parse("$num(%track%,2) - %artist% - %title%").unwrap();
        let metas = vec![
            TrackMetadata {
                track_number: Some(1),
                artist: Some("Nayu".to_owned()),
                title: Some("Opening/Live".to_owned()),
                ..TrackMetadata::default()
            },
            TrackMetadata {
                track_number: Some(1),
                artist: Some("Nayu".to_owned()),
                title: Some("Opening\\Live".to_owned()),
                ..TrackMetadata::default()
            },
        ];

        let plan = plan_outputs_with_template(
            &[one.clone(), two.clone()],
            OutputFormatKind::Mp3,
            false,
            Some(&template),
            Some(&metas),
            "_",
        )
        .unwrap();
        assert_eq!(plan.len(), 2);
        // Both stay in `dir.path()` (no path escape via `/` or `\`) and avoid collisions.
        assert_eq!(plan[0].output.parent(), Some(dir.path()));
        assert_eq!(plan[1].output.parent(), Some(dir.path()));
        assert_eq!(
            plan[0].output.file_name().unwrap(),
            "01 - Nayu - Opening_Live (2).mp3"
        );
        assert_eq!(
            plan[1].output.file_name().unwrap(),
            "01 - Nayu - Opening_Live (3).mp3"
        );
        assert!(!plan[0].output.display().to_string().starts_with(r"\\?\"));

        // Mismatched metadata count is rejected cleanly.
        assert_eq!(
            plan_outputs_with_template(
                &[one.clone(), two],
                OutputFormatKind::Mp3,
                false,
                Some(&template),
                Some(&metas[..1]),
                "_",
            )
            .unwrap_err()
            .code(),
            "invalid_template"
        );

        // Windows reserved device name produced by template is rejected.
        let reserved_tpl = Template::parse("%title%").unwrap();
        let reserved_meta = vec![TrackMetadata {
            title: Some("CON".to_owned()),
            ..TrackMetadata::default()
        }];
        assert_eq!(
            plan_outputs_with_template(
                &[one],
                OutputFormatKind::Mp3,
                false,
                Some(&reserved_tpl),
                Some(&reserved_meta),
                "_",
            )
            .unwrap_err()
            .code(),
            "rename_conflict"
        );
    }

    #[test]
    fn validate_artwork_path_accepts_supported_images_and_rejects_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["cover.png", "cover.JPG", "cover.jpeg", "cover.WebP"] {
            let p = dir.path().join(name);
            fs::write(&p, b"stub").unwrap();
            assert!(validate_artwork_path(&p).is_ok(), "should accept {name}");
        }

        let txt = dir.path().join("notes.txt");
        fs::write(&txt, b"nope").unwrap();
        assert_eq!(
            validate_artwork_path(&txt).unwrap_err().code(),
            "unsupported_image_format"
        );

        let relative = Path::new("cover.png");
        assert_eq!(
            validate_artwork_path(relative).unwrap_err().code(),
            "invalid_path"
        );

        let traversal = dir.path().join("..").join("cover.png");
        assert_eq!(
            validate_artwork_path(&traversal).unwrap_err().code(),
            "invalid_path"
        );

        let folder = dir.path().join("dir.png");
        fs::create_dir(&folder).unwrap();
        assert_eq!(
            validate_artwork_path(&folder).unwrap_err().code(),
            "invalid_path"
        );
    }

    #[test]
    fn plan_outputs_in_dir_places_outputs_in_custom_folder_and_resolves_cross_folder_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let in_a = dir.path().join("disc1");
        let in_b = dir.path().join("disc2");
        let out_dir = dir.path().join("exports");
        fs::create_dir_all(&in_a).unwrap();
        fs::create_dir_all(&in_b).unwrap();
        fs::create_dir_all(&out_dir).unwrap();

        let a = in_a.join("song.wav");
        let b = in_b.join("song.wav");
        fs::write(&a, b"audio-a").unwrap();
        fs::write(&b, b"audio-b").unwrap();

        let planned =
            plan_outputs_in_dir(&[a, b], OutputFormatKind::Wav, true, Some(&out_dir)).unwrap();
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].output, out_dir.join("song.nomayeah.wav"));
        assert_eq!(planned[1].output, out_dir.join("song.nomayeah (2).wav"));
        for item in &planned {
            assert!(
                !item.output.to_string_lossy().starts_with(r"\\?\"),
                "verbatim prefix must never leak into planned output: {:?}",
                item.output
            );
        }
    }

    #[test]
    fn plan_outputs_in_dir_avoids_existing_files_and_supports_suffix_off_and_stems() {
        let dir = tempfile::tempdir().unwrap();
        let in_dir = dir.path().join("in");
        let out_dir = dir.path().join("out");
        fs::create_dir_all(&in_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();

        let input = in_dir.join("track.wav");
        fs::write(&input, b"audio").unwrap();
        fs::write(out_dir.join("track.nomayeah.wav"), b"existing").unwrap();
        fs::write(out_dir.join("track.wav"), b"existing-plain").unwrap();

        let with_suffix = plan_outputs_in_dir(
            std::slice::from_ref(&input),
            OutputFormatKind::Wav,
            true,
            Some(&out_dir),
        )
        .unwrap();
        assert_eq!(
            with_suffix[0].output,
            out_dir.join("track.nomayeah (2).wav")
        );

        let without_suffix = plan_outputs_in_dir(
            std::slice::from_ref(&input),
            OutputFormatKind::Wav,
            false,
            Some(&out_dir),
        )
        .unwrap();
        assert_eq!(without_suffix[0].output, out_dir.join("track (2).wav"));

        let stems = vec!["01 - Opening".to_owned()];
        let with_stems = plan_outputs_with_stems_in_dir(
            std::slice::from_ref(&input),
            OutputFormatKind::Flac,
            true,
            &stems,
            Some(&out_dir),
        )
        .unwrap();
        assert_eq!(
            with_stems[0].output,
            out_dir.join("01 - Opening.nomayeah.flac")
        );
    }

    #[test]
    fn validate_output_dir_rejects_relative_missing_file_reserved_and_overflow_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_output_dir(dir.path()).is_ok());

        assert_eq!(
            validate_output_dir(Path::new("relative_out"))
                .unwrap_err()
                .code(),
            "invalid_path"
        );
        assert_eq!(
            validate_output_dir(&dir.path().join("does_not_exist"))
                .unwrap_err()
                .code(),
            "invalid_path"
        );
        assert_eq!(
            validate_output_dir(&dir.path().join("..").join("sibling"))
                .unwrap_err()
                .code(),
            "invalid_path"
        );
        assert_eq!(
            validate_output_dir(&dir.path().join("CON"))
                .unwrap_err()
                .code(),
            "invalid_path"
        );

        let file = dir.path().join("regular.wav");
        fs::write(&file, b"not-a-dir").unwrap();
        assert_eq!(
            validate_output_dir(&file).unwrap_err().code(),
            "invalid_path"
        );

        // Deep custom directory pushing planned output past the 240 UTF-16 unit limit is rejected.
        let mut deep = dir.path().to_path_buf();
        while windows_utf16_len(&deep) < 225 {
            deep = deep.join("segment_1234567890");
            fs::create_dir_all(&deep).unwrap();
        }
        assert_eq!(
            plan_outputs_in_dir(
                std::slice::from_ref(&file),
                OutputFormatKind::Wav,
                true,
                Some(&deep),
            )
            .unwrap_err()
            .code(),
            "invalid_path"
        );
    }

    #[test]
    fn validate_output_dir_leaves_no_probe_file_in_writable_directory() {
        let dir = tempfile::tempdir().unwrap();
        let before = fs::read_dir(dir.path()).unwrap().count();
        assert!(validate_output_dir(dir.path()).is_ok());
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            before,
            "writability probe must clean up its temporary file immediately"
        );
    }

    #[cfg(windows)]
    #[test]
    fn plan_outputs_maps_windows_sharing_violation_to_retryable_file_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked.wav");
        fs::write(&locked, b"audio").unwrap();

        let _exclusive = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked)
            .expect("open WAV with exclusive Windows share lock");

        let err = plan_outputs(&[locked], OutputFormatKind::Wav, true)
            .expect_err("exclusively locked WAV must fail planning");
        assert!(
            matches!(err, AppError::FileLocked { .. }),
            "expected AppError::FileLocked, got {err:?}"
        );
        assert_eq!(err.code(), "file_locked");
        assert!(err.retryable(), "FileLocked must be retryable");
    }
}
