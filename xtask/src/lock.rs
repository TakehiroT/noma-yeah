//! Inter-process exclusive locks without `unsafe` code.
//!
//! On Windows, opens a lock file with `share_mode(0)` so concurrent holders immediately fail
//! with a sharing violation and the OS kernel releases the lock automatically on drop or crash.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// An acquired inter-process exclusive lock backed by an OS file handle.
#[derive(Debug)]
pub struct ProcessLock {
    _file: File,
    #[cfg(any(not(windows), test))]
    path: PathBuf,
}

impl ProcessLock {
    /// Acquires a named lock inside the system temporary directory.
    pub fn acquire(name: &str, label: &str) -> Result<Self, String> {
        Self::acquire_at(default_lock_path(name), label)
    }

    /// Acquires an exclusive lock at an explicit file path.
    pub fn acquire_at(path: PathBuf, label: &str) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create lock directory ({}): {error}",
                    parent.display()
                )
            })?;
        }
        let file = open_exclusive(&path, label)?;
        Ok(Self {
            _file: file,
            #[cfg(any(not(windows), test))]
            path,
        })
    }

    /// Returns the underlying lock file path.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(not(windows))]
impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
fn open_exclusive(path: &Path, label: &str) -> Result<File, String> {
    use std::os::windows::fs::OpenOptionsExt;

    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
        .map_err(|error| {
            if matches!(
                error.raw_os_error(),
                Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
            ) {
                format!(
                    "another {label} is already running (lock: {})",
                    path.display()
                )
            } else {
                format!(
                    "cannot acquire lock for {label} ({}): {error}",
                    path.display()
                )
            }
        })
}

#[cfg(not(windows))]
fn open_exclusive(path: &Path, label: &str) -> Result<File, String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "another {label} is already running (lock: {})",
                    path.display()
                )
            } else {
                format!(
                    "cannot acquire lock for {label} ({}): {error}",
                    path.display()
                )
            }
        })
}

/// Computes the lock file path under `std::env::temp_dir()` with sanitized name characters.
pub fn default_lock_path(name: &str) -> PathBuf {
    let sanitized = sanitize_lock_name(name);
    std::env::temp_dir().join(format!("wav-silence-normalizer-{sanitized}.lock"))
}

fn sanitize_lock_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "default".to_owned()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn rejects_second_concurrent_holder_and_releases_on_drop() {
        let temp = TempDir::new().unwrap();
        let lock_path = temp.path().join("smoke.lock");

        let first = ProcessLock::acquire_at(lock_path.clone(), "installer smoke test").unwrap();
        assert_eq!(first.path(), lock_path.as_path());

        let err = ProcessLock::acquire_at(lock_path.clone(), "installer smoke test").unwrap_err();
        assert!(err.contains("already running"), "{err}");

        drop(first);

        let second = ProcessLock::acquire_at(lock_path, "installer smoke test");
        assert!(second.is_ok(), "lock should be re-acquirable after drop");
    }

    #[test]
    fn sanitizes_lock_names_for_filesystem_safety() {
        assert_eq!(sanitize_lock_name("installer-smoke"), "installer-smoke");
        assert_eq!(
            sanitize_lock_name("nayuengin/noma-yeah"),
            "nayuengin_noma-yeah"
        );
        assert_eq!(sanitize_lock_name(""), "default");
    }
}
