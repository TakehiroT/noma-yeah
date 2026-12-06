//! Filesystem safety guards ported from `scripts/release_safety.py`.
//!
//! All checks inspect paths lexically via `std::path::absolute` + `fs::symlink_metadata`
//! rather than `fs::canonicalize`, so symlinks and Windows NTFS reparse points
//! (junctions, mount points, etc.) are always rejected rather than silently followed.

use std::fs::{self, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Returns `true` if `metadata` represents a symlink or (on Windows) an NTFS reparse point.
pub fn is_link_like(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Validates that `path` and every ancestor component from the filesystem root down
/// exist and contain no symlink or reparse point.
pub fn validate_path_components(path: &Path, context: &str) -> Result<Metadata, String> {
    let absolute = std::path::absolute(path).map_err(|error| {
        format!(
            "{context} path cannot be resolved lexically ({}): {error}",
            path.display()
        )
    })?;
    let mut components: Vec<&Path> = absolute.ancestors().collect();
    components.reverse();

    let mut final_metadata: Option<Metadata> = None;
    for component in components {
        if component.as_os_str().is_empty() {
            continue;
        }
        let metadata = fs::symlink_metadata(component).map_err(|error| {
            format!(
                "{context} path entry cannot be inspected ({}): {error}",
                component.display()
            )
        })?;
        if is_link_like(&metadata) {
            return Err(format!(
                "{context} path contains a symlink or reparse point: {}",
                component.display()
            ));
        }
        if component == absolute {
            final_metadata = Some(metadata);
        }
    }

    final_metadata
        .ok_or_else(|| format!("{context} path has no filesystem entry: {}", path.display()))
}

/// Validates that `path` is a regular file with no symlink/reparse point in any ancestor.
pub fn validate_regular_file(
    path: &Path,
    context: &str,
    nonempty: bool,
) -> Result<Metadata, String> {
    let metadata = validate_path_components(path, context)?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "{context} must be a regular file without symlinks: {}",
            path.display()
        ));
    }
    if nonempty && metadata.len() == 0 {
        return Err(format!(
            "{context} must be a non-empty regular file: {}",
            path.display()
        ));
    }
    Ok(metadata)
}

/// Validates that `path` is a real directory with no symlink/reparse point in any ancestor.
pub fn validate_directory(path: &Path, context: &str) -> Result<Metadata, String> {
    let metadata = validate_path_components(path, context)?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "{context} must be a real directory: {}",
            path.display()
        ));
    }
    Ok(metadata)
}

/// Validates that the lexical parent directory of `path` is a real directory without links.
pub fn validate_directory_parent(path: &Path, context: &str) -> Result<(), String> {
    let absolute = std::path::absolute(path).map_err(|error| {
        format!(
            "{context} path cannot be resolved lexically ({}): {error}",
            path.display()
        )
    })?;
    let parent = absolute
        .parent()
        .ok_or_else(|| format!("{context} path has no parent directory: {}", path.display()))?;
    validate_directory(parent, &format!("{context} parent"))?;
    Ok(())
}

/// Validates that `root` and every descendant entry are real directories or regular files
/// with no symlinks, reparse points, or special filesystem entries.
pub fn validate_tree(root: &Path, context: &str) -> Result<(), String> {
    validate_directory(root, &format!("{context} root"))?;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = fs::read_dir(&current).map_err(|error| {
            format!(
                "{context} directory cannot be read ({}): {error}",
                current.display()
            )
        })?;
        for entry_result in entries {
            let entry = entry_result.map_err(|error| {
                format!(
                    "{context} directory entry failed ({}): {error}",
                    current.display()
                )
            })?;
            let entry_path = entry.path();
            let metadata = fs::symlink_metadata(&entry_path).map_err(|error| {
                format!(
                    "{context} entry cannot be inspected ({}): {error}",
                    entry_path.display()
                )
            })?;
            if is_link_like(&metadata) {
                return Err(format!(
                    "{context} contains a symlink or reparse point: {}",
                    entry_path.display()
                ));
            }
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                stack.push(entry_path);
            } else if !file_type.is_file() {
                return Err(format!(
                    "{context} contains a special entry: {}",
                    entry_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Copies a regular file while rejecting symlinks/reparse points and detecting TOCTOU size changes.
pub fn copy_regular_file(source: &Path, destination: &Path, context: &str) -> Result<(), String> {
    let before = validate_regular_file(source, context, false)?;
    validate_directory_parent(destination, "copied file")?;

    match fs::symlink_metadata(destination) {
        Ok(existing) => {
            if is_link_like(&existing) {
                return Err(format!(
                    "copied file destination is a symlink or reparse point: {}",
                    destination.display()
                ));
            }
            if !existing.file_type().is_file() {
                return Err(format!(
                    "copied file destination must be a regular file path: {}",
                    destination.display()
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "copied file destination cannot be inspected ({}): {error}",
                destination.display()
            ));
        }
    }

    let mut src_file = OpenOptions::new()
        .read(true)
        .open(source)
        .map_err(|error| {
            format!(
                "cannot open {context} for reading ({}): {error}",
                source.display()
            )
        })?;
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(destination)
        .map_err(|error| {
            format!(
                "cannot open copied file destination ({}): {error}",
                destination.display()
            )
        })?;
    io::copy(&mut src_file, &mut dst_file).map_err(|error| {
        format!(
            "failed copying {context} from {} to {}: {error}",
            source.display(),
            destination.display()
        )
    })?;
    dst_file.sync_data().map_err(|error| {
        format!(
            "failed flushing copied file ({}): {error}",
            destination.display()
        )
    })?;
    drop(dst_file);
    drop(src_file);

    let after = validate_regular_file(source, context, false)?;
    let copied = validate_regular_file(destination, "copied file", false)?;
    if before.len() != after.len() || copied.len() != after.len() {
        return Err(format!(
            "{context} changed size while being copied: {}",
            source.display()
        ));
    }
    Ok(())
}

/// Removes an existing directory tree only after validating that it contains no links.
pub fn remove_dir_if_exists(path: &Path, context: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_like(&metadata) {
                return Err(format!(
                    "{context} is a symlink or reparse point: {}",
                    path.display()
                ));
            }
            validate_tree(path, context)?;
            fs::remove_dir_all(path)
                .map_err(|error| format!("cannot remove {context} ({}): {error}", path.display()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{context} cannot be inspected ({}): {error}",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(windows)]
    fn create_directory_junction(link: &Path, target: &Path) {
        let status = crate::tool_command("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .expect("cmd.exe should be available on Windows");
        assert!(
            status.success(),
            "mklink /J {} -> {} failed ({status})",
            link.display(),
            target.display()
        );
    }

    #[cfg(not(windows))]
    fn create_directory_junction(link: &Path, target: &Path) {
        std::os::unix::fs::symlink(target, link).expect("unix directory symlink should succeed");
    }

    #[test]
    fn validates_regular_file_and_enforces_nonempty() {
        let temp = TempDir::new().unwrap();
        let empty = temp.path().join("empty.txt");
        let full = temp.path().join("full.txt");
        fs::write(&empty, b"").unwrap();
        fs::write(&full, b"hello").unwrap();

        assert!(validate_regular_file(&empty, "test file", false).is_ok());
        let err = validate_regular_file(&empty, "test file", true).unwrap_err();
        assert!(err.contains("non-empty regular file"), "{err}");

        let meta = validate_regular_file(&full, "test file", true).unwrap();
        assert_eq!(meta.len(), 5);

        let dir_err = validate_regular_file(temp.path(), "test file", false).unwrap_err();
        assert!(dir_err.contains("must be a regular file"), "{dir_err}");
    }

    #[test]
    fn validates_real_directory_and_nested_tree() {
        let temp = TempDir::new().unwrap();
        let nested = temp.path().join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("item.txt");
        fs::write(&file, b"ok").unwrap();

        assert!(validate_directory(&nested, "nested").is_ok());
        assert!(validate_tree(temp.path(), "clean tree").is_ok());
        assert!(validate_directory_parent(&nested.join("future.txt"), "future").is_ok());

        let err = validate_directory(&file, "file as dir").unwrap_err();
        assert!(err.contains("must be a real directory"), "{err}");
    }

    #[test]
    fn rejects_regular_file_through_reparse_parent() {
        let temp = TempDir::new().unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        fs::write(actual.join("source.txt"), b"source").unwrap();
        let linked = temp.path().join("linked");
        create_directory_junction(&linked, &actual);

        let err = validate_regular_file(&linked.join("source.txt"), "worktree source", false)
            .unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn rejects_tree_through_reparse_parent() {
        let temp = TempDir::new().unwrap();
        let actual = temp.path().join("actual");
        let subtree = actual.join("source");
        fs::create_dir_all(&subtree).unwrap();
        fs::write(subtree.join("main.rs"), b"fn main() {}").unwrap();
        let linked = temp.path().join("linked");
        create_directory_junction(&linked, &actual);

        let err = validate_tree(&linked.join("source"), "Cargo source").unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn rejects_reparse_entry_inside_tree() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        create_directory_junction(&root.join("escape"), &outside);

        let err = validate_tree(&root, "bundle").unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");

        let rm_err = remove_dir_if_exists(&root, "bundle").unwrap_err();
        assert!(rm_err.contains("symlink or reparse point"), "{rm_err}");
    }

    #[test]
    fn rejects_directory_parent_through_reparse_parent() {
        let temp = TempDir::new().unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let linked = temp.path().join("linked");
        create_directory_junction(&linked, &actual);

        let err = validate_directory_parent(&linked.join("out.exe"), "output").unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn copy_regular_file_copies_contents_and_rejects_links() {
        let temp = TempDir::new().unwrap();
        let actual = temp.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let src = actual.join("input.bin");
        let dst = temp.path().join("copied.bin");
        fs::write(&src, b"payload-12345").unwrap();

        copy_regular_file(&src, &dst, "installer").unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"payload-12345");

        let linked = temp.path().join("linked");
        create_directory_junction(&linked, &actual);
        let src_err = copy_regular_file(&linked.join("input.bin"), &dst, "installer").unwrap_err();
        assert!(src_err.contains("symlink or reparse point"), "{src_err}");

        let dst_err = copy_regular_file(&src, &linked.join("out.bin"), "installer").unwrap_err();
        assert!(dst_err.contains("symlink or reparse point"), "{dst_err}");
    }

    #[cfg(windows)]
    #[test]
    fn handles_windows_drive_root_and_verbatim_paths() {
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("sample.txt");
        fs::write(&file, b"ok").unwrap();

        assert!(validate_regular_file(&file, "normal path", true).is_ok());

        let abs = std::path::absolute(&file).unwrap();
        let verbatim = PathBuf::from(format!(r"\\?\{}", abs.display()));
        assert!(
            validate_regular_file(&verbatim, "verbatim path", true).is_ok(),
            "verbatim path {} should validate cleanly",
            verbatim.display()
        );
    }

    #[cfg(windows)]
    #[test]
    fn rejects_file_symlink_when_privilege_permits() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target.txt");
        let link = temp.path().join("link.txt");
        fs::write(&target, b"hello").unwrap();

        // File symlinks on Windows require Developer Mode or SeCreateSymbolicLinkPrivilege.
        if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
            let err = validate_regular_file(&link, "file link", false).unwrap_err();
            assert!(err.contains("symlink or reparse point"), "{err}");
        }
    }
}
