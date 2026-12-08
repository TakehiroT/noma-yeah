use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use crate::error::{AppError, AppResult};
use crate::metadata::model::FileRevision;
use crate::pipeline::plan::{
    is_existing_real_or_trusted_dir, is_reparse_or_symlink, is_write_denied_error,
    validate_directory_chain,
};

pub(crate) fn write_noclobber(
    output: &Path,
    write: impl FnOnce(&mut File) -> AppResult<()>,
) -> AppResult<()> {
    let parent = output.parent().ok_or_else(|| AppError::InvalidPath {
        path: output.to_path_buf(),
        detail: "output path has no parent directory".into(),
    })?;
    let metadata = std::fs::symlink_metadata(parent).map_err(|source| AppError::Filesystem {
        stage: "prepare",
        path: parent.to_path_buf(),
        source,
    })?;
    if !is_existing_real_or_trusted_dir(parent, &metadata) {
        #[cfg(windows)]
        let detail = {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_type().is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                "output parent cannot be a reparse point"
            } else {
                "output parent must be a real directory"
            }
        };
        #[cfg(not(windows))]
        let detail = "output parent must be a real directory";
        return Err(AppError::InvalidPath {
            path: parent.to_path_buf(),
            detail: detail.into(),
        });
    }

    let mut temporary = tempfile::Builder::new()
        .prefix(".wav-normalizer-")
        .tempfile_in(parent)
        .map_err(|source| {
            if is_write_denied_error(&source) {
                AppError::OutputDirNotWritable {
                    path: parent.to_path_buf(),
                    detail: source.to_string(),
                }
                .at_path("prepare", parent)
            } else {
                AppError::Filesystem {
                    stage: "prepare",
                    path: parent.to_path_buf(),
                    source,
                }
            }
        })?;
    write(temporary.as_file_mut()).map_err(|error| match error {
        AppError::Io(source) => AppError::Filesystem {
            stage: "write",
            path: output.to_path_buf(),
            source,
        },
        other => other,
    })?;
    temporary
        .as_file_mut()
        .flush()
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|source| AppError::Filesystem {
            stage: "write",
            path: output.to_path_buf(),
            source,
        })?;

    let final_file = temporary.persist_noclobber(output).map_err(|error| {
        if error.error.kind() == ErrorKind::AlreadyExists {
            AppError::OutputConflict(output.to_path_buf())
        } else if is_write_denied_error(&error.error) && !output.exists() {
            AppError::OutputDirNotWritable {
                path: parent.to_path_buf(),
                detail: error.error.to_string(),
            }
            .at_path("commit", output)
        } else {
            AppError::Filesystem {
                stage: "commit",
                path: output.to_path_buf(),
                source: error.error,
            }
        }
    })?;
    final_file
        .sync_all()
        .map_err(|source| AppError::Filesystem {
            stage: "commit",
            path: output.to_path_buf(),
            source,
        })?;
    sync_parent_directory(parent)?;
    Ok(())
}

#[cfg(not(windows))]
fn sync_parent_directory(parent: &Path) -> AppResult<()> {
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|source| AppError::Filesystem {
            stage: "commit",
            path: parent.to_path_buf(),
            source,
        })
}

#[cfg(windows)]
fn sync_parent_directory(_parent: &Path) -> AppResult<()> {
    // Stable Rust cannot open a Windows directory with the write access that
    // FlushFileBuffers requires. The persisted file itself is synced above;
    // persist_noclobber uses the same-volume atomic rename in this directory.
    Ok(())
}

/// Returns `true` when an I/O error represents a Windows sharing or lock violation
/// (`ERROR_SHARING_VIOLATION` = 32, `ERROR_LOCK_VIOLATION` = 33).
#[must_use]
pub(crate) fn is_io_sharing_violation(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Maps a filesystem I/O error to [`AppError::FileLocked`] when another process
/// holds a conflicting Windows share/lock on `path`, or [`AppError::Filesystem`] otherwise.
pub(crate) fn map_lock_or_fs_error(
    stage: &'static str,
    path: &Path,
    source: std::io::Error,
) -> AppError {
    if is_io_sharing_violation(&source) {
        AppError::FileLocked {
            path: path.to_path_buf(),
            detail: source.to_string(),
        }
    } else {
        AppError::Filesystem {
            stage,
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Checks whether a Windows `ERROR_ACCESS_DENIED` during atomic replace was actually
/// caused by another handle holding `target` open without `FILE_SHARE_DELETE`.
#[cfg(windows)]
fn probe_windows_sharing_lock(target: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    match OpenOptions::new().write(true).share_mode(0).open(target) {
        Ok(_) => false,
        Err(err) => is_io_sharing_violation(&err),
    }
}

#[cfg(not(windows))]
fn probe_windows_sharing_lock(_target: &Path) -> bool {
    false
}

fn check_replaceable_target(target: &Path) -> AppResult<()> {
    let metadata = std::fs::symlink_metadata(target)
        .map_err(|source| map_lock_or_fs_error("prepare", target, source))?;
    if is_reparse_or_symlink(&metadata) || !metadata.file_type().is_file() {
        return Err(AppError::InvalidPath {
            path: target.to_path_buf(),
            detail: "target must be a regular non-link file".into(),
        });
    }
    if metadata.permissions().readonly() {
        return Err(AppError::Filesystem {
            stage: "prepare",
            path: target.to_path_buf(),
            source: std::io::Error::new(ErrorKind::PermissionDenied, "target file is read-only"),
        });
    }
    Ok(())
}

fn check_expected_revision(target: &Path, expected_rev: &FileRevision) -> AppResult<()> {
    let actual_rev = FileRevision::from_path(target).map_err(|err| match err {
        AppError::Filesystem {
            stage,
            path,
            source,
        } => map_lock_or_fs_error(stage, &path, source),
        other => other,
    })?;
    if &actual_rev != expected_rev {
        return Err(AppError::StaleFile {
            path: target.to_path_buf(),
            detail: format!(
                "file changed since snapshot (expected len={} fingerprint={}, found len={} fingerprint={})",
                expected_rev.byte_len,
                &expected_rev.fingerprint[..expected_rev.fingerprint.len().min(12)],
                actual_rev.byte_len,
                &actual_rev.fingerprint[..actual_rev.fingerprint.len().min(12)],
            ),
        });
    }
    Ok(())
}

/// Atomically replaces an existing regular file via a sibling temporary file
/// (`.nomayeah-edit-*.tmp`), enforcing:
/// 1. Parent ancestor chain & target symlink / reparse point / read-only checks.
/// 2. Optimistic concurrency check against `expected_rev` before writing and again
///    immediately before persisting.
/// 3. `sync_all()` on the temporary file before post-write verification.
/// 4. Caller-supplied `verify_fn(&temp_path)` gate before the replace commits.
/// 5. Pure-safe `TempPath::persist` (`MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on
///    Windows, `rename(2)` on Unix), preserving `unsafe_code = "deny"` (design doc §8 #4).
///
/// Any failure drops the temporary file cleanly, leaving `target` untouched.
pub(crate) fn write_replace<T>(
    target: &Path,
    expected_rev: &FileRevision,
    write_fn: impl FnOnce(&Path) -> AppResult<T>,
    verify_fn: impl FnOnce(&Path) -> AppResult<()>,
) -> AppResult<(T, FileRevision)> {
    let parent = target.parent().ok_or_else(|| AppError::InvalidPath {
        path: target.to_path_buf(),
        detail: "target path has no parent directory".into(),
    })?;
    validate_directory_chain(parent)?;
    check_replaceable_target(target)?;
    check_expected_revision(target, expected_rev)?;

    let temporary = tempfile::Builder::new()
        .prefix(".nomayeah-edit-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|source| AppError::Filesystem {
            stage: "prepare",
            path: parent.to_path_buf(),
            source,
        })?;
    // Close the initial handle before handing the path to `write_fn` so format codecs
    // (lofty / RiffFile) and Windows `MoveFileExW` never contend on a second open handle.
    let temp_path = temporary.into_temp_path();

    let outcome = write_fn(&temp_path)?;

    OpenOptions::new()
        .write(true)
        .open(&temp_path)
        .and_then(|file| file.sync_all())
        .map_err(|source| AppError::Filesystem {
            stage: "write",
            path: target.to_path_buf(),
            source,
        })?;

    verify_fn(&temp_path)?;

    // Second TOCTOU guard right before atomic replace.
    check_replaceable_target(target)?;
    check_expected_revision(target, expected_rev)?;

    temp_path.persist(target).map_err(|persist_err| {
        let io_err = persist_err.error;
        if is_io_sharing_violation(&io_err)
            || (io_err.kind() == ErrorKind::PermissionDenied && probe_windows_sharing_lock(target))
        {
            AppError::FileLocked {
                path: target.to_path_buf(),
                detail: io_err.to_string(),
            }
        } else {
            AppError::Filesystem {
                stage: "commit",
                path: target.to_path_buf(),
                source: io_err,
            }
        }
    })?;

    sync_parent_directory(parent)?;
    let new_rev = FileRevision::from_path(target)?;
    Ok((outcome, new_rev))
}

/// Atomically writes `bytes` to `target` (creating or replacing it) via a sibling
/// temporary file and `sync_all()`. Used for undo journal metadata files.
pub(crate) fn write_file_atomic(target: &Path, bytes: &[u8]) -> AppResult<()> {
    let parent = target.parent().ok_or_else(|| AppError::InvalidPath {
        path: target.to_path_buf(),
        detail: "path has no parent directory".into(),
    })?;
    validate_directory_chain(parent)?;

    let mut temporary = tempfile::Builder::new()
        .prefix(".nomayeah-journal-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|source| AppError::Filesystem {
            stage: "prepare",
            path: parent.to_path_buf(),
            source,
        })?;
    temporary
        .as_file_mut()
        .write_all(bytes)
        .and_then(|()| temporary.as_file_mut().flush())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|source| AppError::Filesystem {
            stage: "write",
            path: target.to_path_buf(),
            source,
        })?;
    let temp_path = temporary.into_temp_path();
    temp_path
        .persist(target)
        .map_err(|persist_err| map_lock_or_fs_error("commit", target, persist_err.error))?;
    sync_parent_directory(parent)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn never_replaces_an_existing_final_and_removes_its_temp() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("final.wav");
        std::fs::write(&output, b"sentinel").unwrap();
        let before = std::fs::read_dir(directory.path()).unwrap().count();

        let error = write_noclobber(&output, |file| {
            file.write_all(b"replacement")?;
            Ok(())
        })
        .unwrap_err();

        assert!(matches!(error, crate::error::AppError::OutputConflict(_)));
        assert_eq!(std::fs::read(&output).unwrap(), b"sentinel");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), before);
    }

    #[test]
    fn commits_a_synced_file_when_the_final_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("final.mp3");
        write_noclobber(&output, |file| {
            file.write_all(b"complete")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(output).unwrap(), b"complete");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    // Issue #77 acceptance criterion: exercise a real filesystem write-
    // protection failure end to end and confirm it surfaces as a
    // structured error with the right retryable semantics.
    //
    // Real ACL-based permission denial (icacls deny rules, protected
    // system directories) is flaky in CI and depends on the runner's
    // elevation state, so these regression tests instead use two
    // filesystem conditions that are deterministic on every Windows
    // host: a read-only existing target and a directory occupying the
    // output path. Both make the OS-level rename underlying
    // `persist_noclobber` fail, which `write_noclobber` must map to
    // `AppError::OutputConflict` rather than leaking a raw io::Error or
    // silently destroying the pre-existing file/directory.
    #[test]
    fn write_noclobber_protects_a_readonly_existing_target() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("final.wav");
        std::fs::write(&output, b"sentinel").unwrap();
        let mut perms = std::fs::metadata(&output).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&output, perms).unwrap();
        let before = std::fs::read_dir(directory.path()).unwrap().count();

        let error = write_noclobber(&output, |file| {
            file.write_all(b"replacement")?;
            Ok(())
        })
        .unwrap_err();

        // Cleanup so tempdir drop can delete it regardless of outcome.
        // clippy::permissions_set_readonly_false warns because on Unix this
        // clears the whole mode bitmask (world-writable). This project is
        // Windows-only; on Windows `set_readonly(false)`
        // only clears FILE_ATTRIBUTE_READONLY, which is exactly what a test
        // cleanup needs here.
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut cleanup_perms = std::fs::metadata(&output).unwrap().permissions();
            cleanup_perms.set_readonly(false);
            std::fs::set_permissions(&output, cleanup_perms).unwrap();
        }

        assert!(matches!(error, AppError::OutputConflict(_)));
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"sentinel",
            "read-only target must survive untouched"
        );
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            before,
            "the write-side temp file must be cleaned up, not left behind"
        );

        assert_eq!(error.code(), "output_conflict");
        assert_eq!(error.stage(), "commit");
        assert_eq!(error.path(), Some(output.as_path()));
        // The queue replans a fresh, collision-free filename before
        // retrying (see plan_outputs / Command::RetryFailed), so
        // retryable=true is correct here: the user's *next* attempt won't
        // target this same occupied path again.
        assert!(
            error.retryable(),
            "retryable must stay true: a replanned filename can succeed"
        );
    }

    #[test]
    fn write_noclobber_protects_an_output_path_occupied_by_a_directory() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("final.wav");
        std::fs::create_dir(&output).unwrap();
        let before = std::fs::read_dir(directory.path()).unwrap().count();

        let error = write_noclobber(&output, |file| {
            file.write_all(b"replacement")?;
            Ok(())
        })
        .unwrap_err();

        assert!(matches!(error, AppError::OutputConflict(_)));
        assert!(
            output.is_dir(),
            "the colliding directory must survive untouched"
        );
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            before,
            "the write-side temp file must be cleaned up, not left behind"
        );

        assert_eq!(error.code(), "output_conflict");
        assert_eq!(error.stage(), "commit");
        assert_eq!(error.path(), Some(output.as_path()));
        assert!(error.retryable());
    }

    #[test]
    fn removes_the_temp_when_generation_fails() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("final.wav");
        let error = write_noclobber(&output, |file| {
            file.write_all(b"partial")?;
            Err(AppError::Audio("conversion stopped".into()))
        })
        .unwrap_err();
        assert!(matches!(error, AppError::Audio(_)));
        assert!(!output.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn write_replace_commits_verified_bytes_and_returns_new_revision() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("track.wav");
        std::fs::write(&target, b"original-bytes").unwrap();
        let rev_before = FileRevision::from_path(&target).unwrap();

        let (tag, rev_after) = write_replace(
            &target,
            &rev_before,
            |temp_path| {
                std::fs::write(temp_path, b"updated-bytes-verified")?;
                Ok("ok")
            },
            |temp_path| {
                assert_eq!(std::fs::read(temp_path)?, b"updated-bytes-verified");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(tag, "ok");
        assert_eq!(std::fs::read(&target).unwrap(), b"updated-bytes-verified");
        assert_ne!(rev_after, rev_before);
        assert_eq!(rev_after, FileRevision::from_path(&target).unwrap());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_replace_rejects_stale_revision_and_leaves_target_and_dir_clean() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("track.wav");
        std::fs::write(&target, b"v1").unwrap();
        let stale_rev = FileRevision::from_path(&target).unwrap();

        // External process edits target before our commit runs.
        std::fs::write(&target, b"v2-external").unwrap();

        let err = write_replace::<()>(
            &target,
            &stale_rev,
            |_temp| panic!("write_fn must not run when revision is already stale"),
            |_temp| Ok(()),
        )
        .unwrap_err();

        assert!(matches!(err, AppError::StaleFile { .. }));
        assert_eq!(err.code(), "stale_file");
        assert!(!err.retryable());
        assert_eq!(std::fs::read(&target).unwrap(), b"v2-external");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_replace_detects_toctou_modification_during_write() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("track.wav");
        std::fs::write(&target, b"v1").unwrap();
        let rev = FileRevision::from_path(&target).unwrap();

        let err = write_replace(
            &target,
            &rev,
            |temp_path| {
                std::fs::write(temp_path, b"our-edit")?;
                // Simulate concurrent external modification right before persist.
                std::fs::write(&target, b"concurrent-daw-export")?;
                Ok(())
            },
            |_temp| Ok(()),
        )
        .unwrap_err();

        assert!(matches!(err, AppError::StaleFile { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"concurrent-daw-export");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_replace_aborts_and_cleans_temp_when_verification_fails() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("track.wav");
        std::fs::write(&target, b"pristine").unwrap();
        let rev = FileRevision::from_path(&target).unwrap();

        let err = write_replace(
            &target,
            &rev,
            |temp_path| {
                std::fs::write(temp_path, b"corrupted")?;
                Ok(())
            },
            |_| {
                Err(AppError::VerificationFailed {
                    path: target.clone(),
                    detail: "checksum mismatch".into(),
                })
            },
        )
        .unwrap_err();

        assert!(matches!(err, AppError::VerificationFailed { .. }));
        assert_eq!(err.code(), "verification_failed");
        assert_eq!(std::fs::read(&target).unwrap(), b"pristine");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_replace_protects_readonly_target_and_leaves_no_temp_file() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("readonly.wav");
        std::fs::write(&target, b"sentinel").unwrap();
        let rev = FileRevision::from_path(&target).unwrap();

        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms).unwrap();

        let err = write_replace(
            &target,
            &rev,
            |temp_path| {
                std::fs::write(temp_path, b"new")?;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap_err();

        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut cleanup_perms = std::fs::metadata(&target).unwrap().permissions();
            cleanup_perms.set_readonly(false);
            std::fs::set_permissions(&target, cleanup_perms).unwrap();
        }

        assert!(matches!(err, AppError::Filesystem { .. }));
        assert_eq!(std::fs::read(&target).unwrap(), b"sentinel");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn write_replace_maps_windows_sharing_lock_to_retryable_file_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("playing.wav");
        std::fs::write(&target, b"audio-stream").unwrap();
        let rev = FileRevision::from_path(&target).unwrap();

        // Hold target open with FILE_SHARE_READ (1) only — simulates a media player
        // reading the file without FILE_SHARE_DELETE.
        let _player_handle = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&target)
            .unwrap();

        let err = write_replace(
            &target,
            &rev,
            |temp_path| {
                std::fs::write(temp_path, b"retagged-stream")?;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap_err();

        drop(_player_handle);

        assert!(
            matches!(err, AppError::FileLocked { .. }),
            "expected FileLocked, got {err:?}"
        );
        assert_eq!(err.code(), "file_locked");
        assert_eq!(err.stage(), "commit");
        assert!(err.retryable());
        assert_eq!(std::fs::read(&target).unwrap(), b"audio-stream");
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "temp file must be cleaned up when target is locked"
        );
    }

    #[test]
    fn write_file_atomic_creates_and_updates_files_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("record.json");

        write_file_atomic(&path, br#"{"v":1}"#).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"v":1}"#);

        write_file_atomic(&path, br#"{"v":2}"#).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"v":2}"#);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_noclobber_attaches_write_stage_and_output_path_to_bare_io_error() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("failed.wav");

        let err = write_noclobber(&output, |_file| {
            Err(AppError::Io(std::io::Error::other("simulated write fail")))
        })
        .unwrap_err();

        assert_eq!(err.code(), "io_error");
        assert_eq!(err.stage(), "write");
        assert_eq!(err.path(), Some(output.as_path()));
        assert!(!output.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn write_noclobber_accepts_direct_tmp_parent_on_macos() {
        struct CleanupFile(std::path::PathBuf);
        impl Drop for CleanupFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let unique = tempfile::Builder::new()
            .prefix("nomayeah-atomic-")
            .tempdir_in("/tmp")
            .unwrap();
        let output = Path::new("/tmp").join(format!(
            "{}.wav",
            unique.path().file_name().unwrap().to_string_lossy()
        ));
        let _cleanup = CleanupFile(output.clone());

        write_noclobber(&output, |file| {
            file.write_all(b"tmp-direct")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"tmp-direct");
    }

    #[cfg(unix)]
    #[test]
    fn write_noclobber_rejects_user_symlink_parent() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let real_dir = directory.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let link_dir = directory.path().join("link");
        symlink(&real_dir, &link_dir).unwrap();

        let err = write_noclobber(&link_dir.join("out.wav"), |file| {
            file.write_all(b"nope")?;
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, AppError::InvalidPath { .. }));
        assert_eq!(err.code(), "invalid_path");
    }
}
