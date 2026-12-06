//! Deterministic LGPL relinking source kit builder and verifier, ported from
//! `scripts/build-lgpl-relink-kit.py`.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter};

use crate::release::contract::{
    is_valid_sha256_hex, sha256_hex, RELINK_KIT_LEGAL_FILES, SOURCE_PACKAGES,
};
use crate::{fs_safety, repo_root, tool_command};

const USAGE: &str = "usage: cargo xtask relink-kit [--source-ref <ref>] [--output-dir <dir>]
       cargo xtask relink-kit --verify <zip>";

/// Minimum ZIP DOS timestamp: 1980-01-01 00:00:00 UTC.
const ZIP_MIN_EPOCH: i64 = 315_532_800;
/// Maximum ZIP DOS timestamp: 2107-12-31 23:59:58 UTC.
const ZIP_MAX_EPOCH: i64 = 4_354_819_198;

const UNIX_REGULAR_FILE_MODE: u32 = 0o100644;
const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_S_IFREG: u32 = 0o100000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelinkKitCommand {
    Build {
        source_ref: String,
        output_dir: PathBuf,
    },
    Verify {
        archive_path: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoPackageSource {
    pub version: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarMemberInfo {
    pub name: String,
    pub entry_type: tar::EntryType,
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let root = repo_root();
    let env_tag = std::env::var("RELEASE_TAG").ok();
    match parse_args(args, &root, env_tag.as_deref())? {
        RelinkKitCommand::Build {
            source_ref,
            output_dir,
        } => {
            let output = build_relink_kit(&root, &source_ref, &output_dir)?;
            println!("{}", output.display());
            Ok(())
        }
        RelinkKitCommand::Verify { archive_path } => {
            verify_archive(&archive_path)?;
            println!("Verified relink kit archive: {}", archive_path.display());
            Ok(())
        }
    }
}

pub fn parse_args(
    args: &[&str],
    root: &Path,
    env_release_tag: Option<&str>,
) -> Result<RelinkKitCommand, String> {
    let mut source_ref: Option<String> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut verify_path: Option<PathBuf> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--source-ref" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --source-ref\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--source-ref must not be empty\n{USAGE}"));
                }
                source_ref = Some((*value).to_owned());
                index += 2;
            }
            "--output-dir" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --output-dir\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--output-dir must not be empty\n{USAGE}"));
                }
                output_dir = Some(PathBuf::from(value));
                index += 2;
            }
            "--verify" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --verify\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--verify must not be empty\n{USAGE}"));
                }
                verify_path = Some(PathBuf::from(value));
                index += 2;
            }
            "--help" | "-h" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }

    if let Some(path) = verify_path {
        if source_ref.is_some() || output_dir.is_some() {
            return Err(format!(
                "--verify cannot be combined with --source-ref or --output-dir\n{USAGE}"
            ));
        }
        return Ok(RelinkKitCommand::Verify {
            archive_path: resolve_cli_path(path)?,
        });
    }

    let resolved_ref = source_ref
        .or_else(|| env_release_tag.map(str::to_owned))
        .unwrap_or_else(|| "WORKTREE".to_owned());
    let resolved_output_dir = match output_dir {
        Some(path) => resolve_cli_path(path)?,
        None => root.join("release-assets"),
    };

    Ok(RelinkKitCommand::Build {
        source_ref: resolved_ref,
        output_dir: resolved_output_dir,
    })
}

fn resolve_cli_path(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(path))
    }
}

/// Converts a ref or label into a safe filename stem, matching Python's `safe_name`.
pub fn safe_name(value: &str) -> Result<String, String> {
    let mut cleaned = String::with_capacity(value.len());
    let mut in_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            cleaned.push(ch);
            in_dash = false;
        } else if !in_dash {
            cleaned.push('-');
            in_dash = true;
        }
    }
    let trimmed = cleaned.trim_matches(|ch| ch == '-' || ch == '.');
    if trimmed.is_empty() {
        return Err("source ref does not produce a safe archive name".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Validates an archive member or manifest relative POSIX path against traversal,
/// drive letters, backslashes, duplicate slashes, and dot segments.
pub fn validate_archive_path(name: &str, archive_type: &str) -> Result<String, String> {
    if name.is_empty()
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.starts_with('/')
    {
        return Err(format!("{archive_type} contains an unsafe path: {name:?}"));
    }
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    if trimmed.is_empty() {
        return Err(format!("{archive_type} contains an unsafe path: {name:?}"));
    }
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("{archive_type} contains an unsafe path: {name:?}"));
        }
    }
    Ok(trimmed.to_owned())
}

/// Validates tar archive entries before extraction: safe paths, no duplicates, and
/// regular files or directories only (PAX global headers are ignored as tar metadata).
pub fn validate_tar_members(members: &[TarMemberInfo]) -> Result<(), String> {
    let mut seen: HashSet<String> = HashSet::new();
    for member in members {
        if member.entry_type == tar::EntryType::XGlobalHeader {
            continue;
        }
        let normalized = validate_archive_path(&member.name, "git archive")?;
        if !seen.insert(normalized.clone()) {
            return Err(format!(
                "git archive contains a duplicate path: {normalized}"
            ));
        }
        if !matches!(
            member.entry_type,
            tar::EntryType::Regular | tar::EntryType::Directory
        ) {
            return Err(format!(
                "git archive may contain only regular files and directories: {}",
                member.name
            ));
        }
    }
    Ok(())
}

/// Exports the application source tree from `WORKTREE` or a git commit/tag ref.
pub fn export_application(root: &Path, destination: &Path, source_ref: &str) -> Result<(), String> {
    if source_ref == "WORKTREE" {
        let names = run_command_bytes(
            "git",
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
            root,
        )?;
        return export_worktree_files(root, destination, &names);
    }

    let commit_ref = format!("{source_ref}^{{commit}}");
    run_command_utf8("git", &["rev-parse", "--verify", &commit_ref], root)?;
    let archive = run_command_bytes("git", &["archive", "--format=tar", source_ref], root)?;
    extract_tar_archive(&archive, destination)
}

fn export_worktree_files(
    root: &Path,
    destination: &Path,
    nul_separated_paths: &[u8],
) -> Result<(), String> {
    let mut normalized_paths: Vec<String> = Vec::new();
    for raw in nul_separated_paths.split(|&byte| byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let relative = std::str::from_utf8(raw)
            .map_err(|_| "git ls-files returned a non-UTF-8 path".to_owned())?;
        let posix = relative.replace('\\', "/");
        if relative.contains('\\') {
            return Err(format!("worktree contains an unsafe path: {relative:?}"));
        }
        let normalized = validate_archive_path(&posix, "worktree")?;
        if posix.ends_with('/') {
            return Err(format!("worktree contains an unsafe path: {relative:?}"));
        }
        normalized_paths.push(normalized);
    }
    normalized_paths.sort();

    for relative in normalized_paths {
        let source = join_posix(root, &relative);
        let target = join_posix(destination, &relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create worktree export directory ({}): {error}",
                    parent.display()
                )
            })?;
        }
        fs_safety::copy_regular_file(&source, &target, "worktree source")?;
    }

    fs_safety::validate_tree(destination, "exported worktree")
}

fn extract_tar_archive(archive_bytes: &[u8], destination: &Path) -> Result<(), String> {
    // Pass 1: inspect and validate every tar entry before touching the filesystem.
    let mut members: Vec<TarMemberInfo> = Vec::new();
    {
        let mut archive = tar::Archive::new(Cursor::new(archive_bytes));
        let entries = archive
            .entries()
            .map_err(|error| format!("cannot read git archive entries: {error}"))?;
        for entry_result in entries {
            let entry =
                entry_result.map_err(|error| format!("corrupt git archive entry: {error}"))?;
            let entry_type = entry.header().entry_type();
            if entry_type == tar::EntryType::XGlobalHeader {
                continue;
            }
            let raw_name = entry.path_bytes();
            let name = std::str::from_utf8(&raw_name)
                .map_err(|_| "git archive contains a non-UTF-8 path".to_owned())?
                .to_owned();
            members.push(TarMemberInfo { name, entry_type });
        }
    }
    validate_tar_members(&members)?;

    // Pass 2: extract directories and exclusively-created regular files.
    let mut archive = tar::Archive::new(Cursor::new(archive_bytes));
    let entries = archive
        .entries()
        .map_err(|error| format!("cannot re-read git archive entries: {error}"))?;
    for entry_result in entries {
        let mut entry =
            entry_result.map_err(|error| format!("corrupt git archive entry: {error}"))?;
        let entry_type = entry.header().entry_type();
        if entry_type == tar::EntryType::XGlobalHeader {
            continue;
        }
        let raw_name = entry.path_bytes();
        let name = std::str::from_utf8(&raw_name)
            .map_err(|_| "git archive contains a non-UTF-8 path".to_owned())?
            .to_owned();
        let normalized = validate_archive_path(&name, "git archive")?;
        let target = join_posix(destination, &normalized);

        if entry_type == tar::EntryType::Directory {
            fs::create_dir_all(&target).map_err(|error| {
                format!(
                    "cannot create exported directory ({}): {error}",
                    target.display()
                )
            })?;
            continue;
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create exported parent directory ({}): {error}",
                    parent.display()
                )
            })?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| {
                format!(
                    "cannot exclusively create exported file ({}): {error}",
                    target.display()
                )
            })?;
        io::copy(&mut entry, &mut output).map_err(|error| {
            format!(
                "failed writing exported file ({}): {error}",
                target.display()
            )
        })?;
    }

    fs_safety::validate_tree(destination, "exported git archive")
}

/// Copies a directory tree while rejecting symlinks/reparse points and excluding `target` and `.git`.
pub fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    fs_safety::validate_tree(source, "copy source")?;
    copy_tree_recursive(source, destination)?;
    fs_safety::validate_tree(source, "copy source")?;
    fs_safety::validate_tree(destination, "copied tree")?;
    Ok(())
}

fn copy_tree_recursive(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|error| {
        format!(
            "cannot create destination directory ({}): {error}",
            destination.display()
        )
    })?;

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let dir_entries = fs::read_dir(source).map_err(|error| {
        format!(
            "cannot read source directory ({}): {error}",
            source.display()
        )
    })?;
    for entry_result in dir_entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot read source directory entry ({}): {error}",
                source.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            format!(
                "source tree contains a non-UTF-8 entry under {}",
                source.display()
            )
        })?;
        if name == "target" || name == ".git" {
            continue;
        }
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, src_path) in entries {
        let metadata = fs::symlink_metadata(&src_path).map_err(|error| {
            format!(
                "cannot inspect source entry ({}): {error}",
                src_path.display()
            )
        })?;
        if fs_safety::is_link_like(&metadata) {
            return Err(format!(
                "copy source contains a symlink or reparse point: {}",
                src_path.display()
            ));
        }
        let dst_path = destination.join(&name);
        if metadata.file_type().is_dir() {
            copy_tree_recursive(&src_path, &dst_path)?;
        } else if metadata.file_type().is_file() {
            fs_safety::copy_regular_file(&src_path, &dst_path, "copy source file")?;
        } else {
            return Err(format!(
                "copy source contains a special entry: {}",
                src_path.display()
            ));
        }
    }
    Ok(())
}

/// Resolves the required LGPL crates from `cargo metadata --format-version 1 --locked`.
pub fn cargo_packages(
    manifest_path: &Path,
    working_dir: &Path,
) -> Result<BTreeMap<String, CargoPackageSource>, String> {
    let manifest_str = manifest_path.to_str().ok_or_else(|| {
        format!(
            "Cargo manifest path is not valid UTF-8: {}",
            manifest_path.display()
        )
    })?;
    let stdout = run_command_utf8(
        "cargo",
        &[
            "metadata",
            "--manifest-path",
            manifest_str,
            "--format-version",
            "1",
            "--locked",
        ],
        working_dir,
    )?;
    parse_cargo_source_packages(&stdout)
}

fn parse_cargo_source_packages(
    metadata_json: &str,
) -> Result<BTreeMap<String, CargoPackageSource>, String> {
    let metadata: Value = serde_json::from_str(metadata_json)
        .map_err(|error| format!("cargo metadata returned invalid JSON: {error}"))?;
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata JSON has no packages array".to_owned())?;

    let mut selected: BTreeMap<String, CargoPackageSource> = BTreeMap::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !SOURCE_PACKAGES.contains(&name) {
            continue;
        }
        let version = package
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("cargo metadata package `{name}` has no version"))?
            .to_owned();
        let manifest_path = package
            .get("manifest_path")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("cargo metadata package `{name}` has no manifest_path"))?;
        let dir = Path::new(manifest_path)
            .parent()
            .ok_or_else(|| format!("cargo metadata manifest_path has no parent: {manifest_path}"))?
            .to_path_buf();
        selected.insert(name.to_owned(), CargoPackageSource { version, dir });
    }

    let missing: Vec<&str> = SOURCE_PACKAGES
        .iter()
        .copied()
        .filter(|name| !selected.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Cargo metadata omitted required source packages: {missing:?}"
        ));
    }
    Ok(selected)
}

/// Appends `[patch.crates-io]` entries pointing one directory up (`../third-party-source/...`)
/// from the root `relink-workspace/Cargo.toml`.
pub fn add_local_source_patches(
    manifest: &Path,
    packages: &BTreeMap<String, CargoPackageSource>,
) -> Result<(), String> {
    fs_safety::validate_regular_file(manifest, "relink workspace Cargo.toml", true)?;
    let existing = fs::read(manifest).map_err(|error| {
        format!(
            "cannot read relink workspace manifest ({}): {error}",
            manifest.display()
        )
    })?;
    let mut patch_block = String::new();
    if !existing.ends_with(b"\n") {
        patch_block.push('\n');
    }
    patch_block.push_str("\n[patch.crates-io]\n");
    for name in SOURCE_PACKAGES {
        let pkg = packages
            .get(name)
            .ok_or_else(|| format!("missing package info for `{name}`"))?;
        patch_block.push_str(&format!(
            "{name} = {{ path = \"../third-party-source/{name}-{}\" }}\n",
            pkg.version
        ));
    }

    let mut file = OpenOptions::new()
        .append(true)
        .open(manifest)
        .map_err(|error| {
            format!(
                "cannot open relink workspace manifest for append ({}): {error}",
                manifest.display()
            )
        })?;
    file.write_all(patch_block.as_bytes()).map_err(|error| {
        format!(
            "cannot append patches to relink workspace manifest ({}): {error}",
            manifest.display()
        )
    })?;
    Ok(())
}

/// Updates `relink-workspace/Cargo.lock` offline for the patched LGPL crates and verifies
/// via `cargo metadata --offline --locked` that both crates resolve to `third-party-source/`.
fn update_and_verify_relink_workspace(
    relink_manifest: &Path,
    third_party_dir: &Path,
    packages: &BTreeMap<String, CargoPackageSource>,
    working_dir: &Path,
) -> Result<(), String> {
    let manifest_str = relink_manifest.to_str().ok_or_else(|| {
        format!(
            "relink manifest path is not valid UTF-8: {}",
            relink_manifest.display()
        )
    })?;
    let encoder_version = &packages
        .get("mp3lame-encoder")
        .ok_or_else(|| "missing mp3lame-encoder metadata".to_owned())?
        .version;

    run_command_utf8(
        "cargo",
        &[
            "update",
            "--offline",
            "--manifest-path",
            manifest_str,
            "-p",
            "mp3lame-encoder",
            "--precise",
            encoder_version,
        ],
        working_dir,
    )?;

    let metadata_stdout = run_command_utf8(
        "cargo",
        &[
            "metadata",
            "--offline",
            "--locked",
            "--manifest-path",
            manifest_str,
            "--format-version",
            "1",
        ],
        working_dir,
    )?;
    verify_patched_metadata(&metadata_stdout, third_party_dir, packages)
}

fn verify_patched_metadata(
    metadata_json: &str,
    third_party_dir: &Path,
    packages: &BTreeMap<String, CargoPackageSource>,
) -> Result<(), String> {
    let metadata: Value = serde_json::from_str(metadata_json)
        .map_err(|error| format!("relink cargo metadata returned invalid JSON: {error}"))?;
    let meta_packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "relink cargo metadata has no packages array".to_owned())?;

    let expected_third_party = std::path::absolute(third_party_dir).map_err(|error| {
        format!(
            "cannot resolve third-party directory ({}): {error}",
            third_party_dir.display()
        )
    })?;

    for name in SOURCE_PACKAGES {
        let expected_version = &packages[name].version;
        let expected_manifest = expected_third_party
            .join(format!("{name}-{expected_version}"))
            .join("Cargo.toml");

        let matched: Vec<&Value> = meta_packages
            .iter()
            .filter(|pkg| pkg.get("name").and_then(Value::as_str) == Some(name))
            .collect();
        if matched.is_empty() {
            return Err(format!(
                "relink-workspace cargo metadata omitted `{name}` after patching"
            ));
        }

        let has_local_patch = matched.iter().any(|pkg| {
            let source_is_null = pkg.get("source").is_some_and(Value::is_null);
            let manifest_matches = pkg
                .get("manifest_path")
                .and_then(Value::as_str)
                .and_then(|path| std::path::absolute(Path::new(path)).ok())
                .is_some_and(|actual| paths_equivalent_lexically(&actual, &expected_manifest));
            source_is_null && manifest_matches
        });
        if !has_local_patch {
            return Err(format!(
                "relink-workspace patch verification failed: `{name}` did not resolve to local path {}",
                expected_manifest.display()
            ));
        }
    }
    Ok(())
}

fn paths_equivalent_lexically(left: &Path, right: &Path) -> bool {
    let norm = |path: &Path| {
        let raw = path.to_string_lossy();
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let unified = stripped.replace('\\', "/");
        if cfg!(windows) {
            unified.to_ascii_lowercase()
        } else {
            unified
        }
    };
    norm(left) == norm(right)
}

/// Writes `SHA256SUMS.txt` at `kit_root` with entries sorted in OS-independent POSIX UTF-8 order.
pub fn write_manifest(kit_root: &Path) -> Result<(), String> {
    fs_safety::validate_tree(kit_root, "relink kit staging")?;
    let files = collect_sorted_regular_files(kit_root)?;

    let mut content = String::new();
    for (relative, full_path) in files {
        if relative == "SHA256SUMS.txt" {
            continue;
        }
        let digest = sha256_hex(&full_path)?;
        content.push_str(&digest);
        content.push_str("  ");
        content.push_str(&relative);
        content.push('\n');
    }

    fs::write(kit_root.join("SHA256SUMS.txt"), content.as_bytes()).map_err(|error| {
        format!(
            "cannot write SHA256SUMS.txt under {}: {error}",
            kit_root.display()
        )
    })
}

/// Creates a deterministic DEFLATE level-9 ZIP archive with UNIX `0o100644` regular-file attributes,
/// `create_system == 3`, fixed UTC timestamp, and POSIX UTF-8 sorted entries (no directory entries).
pub fn zip_deterministically(source: &Path, output: &Path, epoch: i64) -> Result<(), String> {
    fs_safety::validate_tree(source, "relink kit staging")?;
    fs_safety::validate_directory_parent(output, "relink kit output")?;

    let files = collect_sorted_regular_files(source)?;
    let dt = epoch_to_zip_datetime(epoch)?;
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(9))
        .system(System::Unix)
        .external_attributes(UNIX_REGULAR_FILE_MODE << 16)
        .last_modified_time(dt);

    let file = File::create(output).map_err(|error| {
        format!(
            "cannot create relink kit ZIP ({}): {error}",
            output.display()
        )
    })?;
    let mut writer = ZipWriter::new(BufWriter::new(file));

    for (relative, full_path) in files {
        writer.start_file(&relative, options).map_err(|error| {
            format!(
                "cannot start ZIP entry `{relative}` in {}: {error}",
                output.display()
            )
        })?;
        let mut input = File::open(&full_path).map_err(|error| {
            format!(
                "cannot open staging file for ZIP ({}): {error}",
                full_path.display()
            )
        })?;
        io::copy(&mut input, &mut writer)
            .map_err(|error| format!("failed writing ZIP entry `{relative}`: {error}"))?;
    }

    let mut buffered = writer.finish().map_err(|error| {
        format!(
            "failed finalizing ZIP archive ({}): {error}",
            output.display()
        )
    })?;
    buffered.flush().map_err(|error| {
        format!(
            "failed flushing ZIP archive ({}): {error}",
            output.display()
        )
    })?;
    Ok(())
}

/// Verifies a relink kit ZIP by checking the raw Central Directory for duplicates and scanning
/// every entry via `by_index`: rejects duplicates, unsafe paths, non-UNIX / non-regular-file
/// entries, invalid or mismatched `SHA256SUMS.txt` entries, and SHA-256 mismatches.
pub fn verify_archive(output: &Path) -> Result<(), String> {
    fs_safety::validate_regular_file(output, "relink kit archive", true)?;
    let mut raw_file = File::open(output).map_err(|error| {
        format!(
            "cannot open relink kit archive ({}): {error}",
            output.display()
        )
    })?;
    let cd_entry_count = verify_central_directory_unique_entries(&mut raw_file, output)?;

    let file = File::open(output).map_err(|error| {
        format!(
            "cannot open relink kit archive ({}): {error}",
            output.display()
        )
    })?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(|error| {
        format!(
            "cannot parse relink kit ZIP ({}): {error}",
            output.display()
        )
    })?;
    if cd_entry_count != archive.len() as u64 {
        return Err("archive contains a duplicate ZIP entry".to_owned());
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut archive_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| {
            format!(
                "cannot read ZIP entry #{index} in {}: {error}",
                output.display()
            )
        })?;
        let name = entry
            .name()
            .map_err(|error| {
                format!(
                    "cannot decode ZIP entry #{index} name in {}: {error}",
                    output.display()
                )
            })?
            .into_owned();
        if !seen_names.insert(name.clone()) {
            return Err(format!("archive contains a duplicate ZIP entry: {name}"));
        }
        if name.ends_with('/') {
            return Err(format!("ZIP archive entry is not a regular file: {name}"));
        }
        validate_archive_path(&name, "ZIP archive")?;

        let mode = entry.external_attributes() >> 16;
        if entry.system() != System::Unix || (mode & UNIX_FILE_TYPE_MASK) != UNIX_S_IFREG {
            return Err(format!("ZIP archive entry is not a regular file: {name}"));
        }

        if name == "SHA256SUMS.txt" {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|error| format!("cannot read SHA256SUMS.txt from ZIP: {error}"))?;
            manifest_bytes = Some(buf);
        } else {
            let actual = sha256_reader(&mut entry, &name)?;
            archive_hashes.insert(name, actual);
        }
    }

    let manifest_raw =
        manifest_bytes.ok_or_else(|| "archive has no valid SHA256SUMS.txt".to_owned())?;
    let manifest_text = String::from_utf8(manifest_raw)
        .map_err(|_| "archive has no valid SHA256SUMS.txt".to_owned())?;

    let mut manifest: BTreeMap<String, String> = BTreeMap::new();
    for line in manifest_text.lines() {
        let Some((expected, relative)) = line.split_once("  ") else {
            return Err(format!("invalid archive manifest line: {line:?}"));
        };
        if !is_valid_sha256_hex(expected) || relative.is_empty() || relative.ends_with('/') {
            return Err(format!("invalid archive manifest line: {line:?}"));
        }
        validate_archive_path(relative, "archive manifest")?;
        if relative == "SHA256SUMS.txt" || manifest.contains_key(relative) {
            return Err(format!("duplicate archive manifest entry: {relative}"));
        }
        manifest.insert(relative.to_owned(), expected.to_owned());
    }

    for name in archive_hashes.keys() {
        if !manifest.contains_key(name) {
            return Err(format!("manifest-external ZIP entry: {name}"));
        }
    }
    for name in manifest.keys() {
        if !archive_hashes.contains_key(name) {
            return Err(format!("manifest references missing ZIP entry: {name}"));
        }
    }
    for (relative, expected) in &manifest {
        let actual = &archive_hashes[relative];
        if actual != expected {
            return Err(format!("archive hash verification failed: {relative}"));
        }
    }

    Ok(())
}

/// Scans the raw ZIP Central Directory directly because `zip::ZipArchive` deduplicates
/// entries by name in its internal `IndexMap`. Returns the raw Central Directory entry count.
fn verify_central_directory_unique_entries(file: &mut File, output: &Path) -> Result<u64, String> {
    use io::{Seek, SeekFrom};

    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x07];
    const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x06, 0x06];
    const CD_HEADER_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const EOCD_MIN_LEN: usize = 22;
    const MAX_EOCD_SEARCH: u64 = 65_535 + EOCD_MIN_LEN as u64;

    let file_len = file
        .seek(SeekFrom::End(0))
        .map_err(|error| format!("cannot seek ZIP archive ({}): {error}", output.display()))?;
    if file_len < EOCD_MIN_LEN as u64 {
        return Err(format!(
            "invalid ZIP archive (truncated): {}",
            output.display()
        ));
    }

    let tail_len = file_len.min(MAX_EOCD_SEARCH) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))
        .map_err(|error| format!("cannot seek ZIP tail ({}): {error}", output.display()))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|error| format!("cannot read ZIP tail ({}): {error}", output.display()))?;

    let mut eocd_rel: Option<usize> = None;
    for pos in (0..=tail_len - EOCD_MIN_LEN).rev() {
        if tail[pos..pos + 4] == EOCD_SIG {
            let comment_len = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]) as usize;
            if pos + EOCD_MIN_LEN + comment_len == tail_len {
                eocd_rel = Some(pos);
                break;
            }
        }
    }
    let eocd_rel = eocd_rel.ok_or_else(|| {
        format!(
            "cannot find ZIP End of Central Directory: {}",
            output.display()
        )
    })?;
    let eocd = &tail[eocd_rel..eocd_rel + EOCD_MIN_LEN];
    let eocd_abs = tail_start + eocd_rel as u64;

    let total_entries_16 = u16::from_le_bytes([eocd[10], eocd[11]]);
    let cd_size_32 = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]);
    let cd_offset_32 = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]);

    let (total_entries, cd_size, cd_offset) = if total_entries_16 == u16::MAX
        || cd_size_32 == u32::MAX
        || cd_offset_32 == u32::MAX
    {
        if eocd_abs < 20 {
            return Err(format!(
                "ZIP64 locator missing before EOCD: {}",
                output.display()
            ));
        }
        file.seek(SeekFrom::Start(eocd_abs - 20)).map_err(|error| {
            format!("cannot seek ZIP64 locator ({}): {error}", output.display())
        })?;
        let mut locator = [0u8; 20];
        file.read_exact(&mut locator).map_err(|error| {
            format!("cannot read ZIP64 locator ({}): {error}", output.display())
        })?;
        if locator[0..4] != ZIP64_LOCATOR_SIG {
            return Err(format!(
                "invalid ZIP64 locator signature: {}",
                output.display()
            ));
        }
        let z64_offset = u64::from_le_bytes(locator[8..16].try_into().unwrap());
        file.seek(SeekFrom::Start(z64_offset))
            .map_err(|error| format!("cannot seek ZIP64 EOCD ({}): {error}", output.display()))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)
            .map_err(|error| format!("cannot read ZIP64 EOCD ({}): {error}", output.display()))?;
        if z64[0..4] != ZIP64_EOCD_SIG {
            return Err(format!(
                "invalid ZIP64 EOCD signature: {}",
                output.display()
            ));
        }
        let entries = u64::from_le_bytes(z64[32..40].try_into().unwrap());
        let size = u64::from_le_bytes(z64[40..48].try_into().unwrap());
        let offset = u64::from_le_bytes(z64[48..56].try_into().unwrap());
        (entries, size, offset)
    } else {
        (
            u64::from(total_entries_16),
            u64::from(cd_size_32),
            u64::from(cd_offset_32),
        )
    };

    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= eocd_abs)
        .ok_or_else(|| {
            format!(
                "ZIP Central Directory range is invalid: {}",
                output.display()
            )
        })?;

    file.seek(SeekFrom::Start(cd_offset)).map_err(|error| {
        format!(
            "cannot seek ZIP Central Directory ({}): {error}",
            output.display()
        )
    })?;
    let mut reader = BufReader::new(file);
    let mut pos = cd_offset;
    let mut seen_raw_names: HashSet<Vec<u8>> = HashSet::new();
    let mut count: u64 = 0;

    while pos < cd_end {
        let mut header = [0u8; 46];
        reader.read_exact(&mut header).map_err(|error| {
            format!(
                "truncated ZIP Central Directory header ({}): {error}",
                output.display()
            )
        })?;
        if header[0..4] != CD_HEADER_SIG {
            return Err(format!(
                "invalid ZIP Central Directory signature at offset {pos}: {}",
                output.display()
            ));
        }
        let name_len = u16::from_le_bytes([header[28], header[29]]) as usize;
        let extra_len = u16::from_le_bytes([header[30], header[31]]) as usize;
        let comment_len = u16::from_le_bytes([header[32], header[33]]) as usize;

        let mut name_bytes = vec![0u8; name_len];
        reader.read_exact(&mut name_bytes).map_err(|error| {
            format!(
                "truncated ZIP Central Directory entry name ({}): {error}",
                output.display()
            )
        })?;
        if !seen_raw_names.insert(name_bytes.clone()) {
            return Err(format!(
                "archive contains a duplicate ZIP entry: {}",
                String::from_utf8_lossy(&name_bytes)
            ));
        }

        let skip = (extra_len + comment_len) as i64;
        if skip > 0 {
            reader.seek_relative(skip).map_err(|error| {
                format!(
                    "truncated ZIP Central Directory extra/comment ({}): {error}",
                    output.display()
                )
            })?;
        }
        pos = pos
            .checked_add(46 + name_len as u64 + extra_len as u64 + comment_len as u64)
            .ok_or_else(|| "ZIP Central Directory offset overflow".to_owned())?;
        count += 1;
    }

    if count != total_entries {
        return Err(format!(
            "ZIP Central Directory entry count mismatch: header says {total_entries}, found {count}"
        ));
    }
    Ok(count)
}

/// Resolves the deterministic timestamp from `SOURCE_DATE_EPOCH` or `git show -s --format=%ct <ref>^{commit}`.
pub fn source_epoch(root: &Path, source_ref: &str) -> Result<i64, String> {
    let env_epoch = std::env::var("SOURCE_DATE_EPOCH").ok();
    source_epoch_with(source_ref, env_epoch.as_deref(), |args| {
        run_command_utf8("git", args, root)
    })
}

fn source_epoch_with<F>(
    source_ref: &str,
    env_epoch: Option<&str>,
    run_git: F,
) -> Result<i64, String>
where
    F: FnOnce(&[&str]) -> Result<String, String>,
{
    if let Some(configured) = env_epoch.filter(|value| !value.is_empty()) {
        return configured.trim().parse::<i64>().map_err(|error| {
            format!("SOURCE_DATE_EPOCH is not a valid integer ({configured:?}): {error}")
        });
    }
    let target_ref = if source_ref == "WORKTREE" {
        "HEAD"
    } else {
        source_ref
    };
    let commit_ref = format!("{target_ref}^{{commit}}");
    let raw = run_git(&["show", "-s", "--format=%ct", &commit_ref])?;
    raw.trim().parse::<i64>().map_err(|error| {
        format!(
            "git commit timestamp for {commit_ref} is not a valid integer ({:?}): {error}",
            raw.trim()
        )
    })
}

/// Builds the full deterministic LGPL relink kit ZIP and runs self-verification before returning.
pub fn build_relink_kit(
    root: &Path,
    source_ref: &str,
    output_dir: &Path,
) -> Result<PathBuf, String> {
    let label = safe_name(if source_ref == "WORKTREE" {
        "worktree"
    } else {
        source_ref
    })?;

    ensure_safe_output_dir(output_dir)?;
    let output = output_dir.join(format!("{label}-lgpl-relink-kit.zip"));

    let temp = tempfile::Builder::new()
        .prefix("wav-relink-kit-")
        .tempdir()
        .map_err(|error| format!("cannot create temporary staging directory: {error}"))?;
    let kit_root = temp.path().join("kit");
    let app_root = kit_root.join("application-source").join(&label);
    fs::create_dir_all(&app_root).map_err(|error| {
        format!(
            "cannot create application-source staging directory ({}): {error}",
            app_root.display()
        )
    })?;

    export_application(root, &app_root, source_ref)?;

    let third_party = kit_root.join("third-party-source");
    fs::create_dir(&third_party).map_err(|error| {
        format!(
            "cannot create third-party-source directory ({}): {error}",
            third_party.display()
        )
    })?;

    let app_manifest = app_root.join("Cargo.toml");
    let selected = cargo_packages(&app_manifest, &app_root)?;
    for name in SOURCE_PACKAGES {
        let pkg = &selected[name];
        copy_tree(
            &pkg.dir,
            &third_party.join(format!("{name}-{}", pkg.version)),
        )?;
    }

    let relink_workspace = kit_root.join("relink-workspace");
    copy_tree(&app_root, &relink_workspace)?;
    let relink_manifest = relink_workspace.join("Cargo.toml");
    add_local_source_patches(&relink_manifest, &selected)?;
    update_and_verify_relink_workspace(
        &relink_manifest,
        &third_party,
        &selected,
        &relink_workspace,
    )?;

    let legal_root = kit_root.join("legal");
    let legal_source_base = if source_ref == "WORKTREE" {
        root
    } else {
        &app_root
    };
    for relative in RELINK_KIT_LEGAL_FILES {
        let source = join_posix(legal_source_base, relative);
        let target = join_posix(&legal_root, relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "cannot create legal staging directory ({}): {error}",
                    parent.display()
                )
            })?;
        }
        fs_safety::copy_regular_file(&source, &target, "legal source")?;
    }

    let readme = format!(
        "NomaYeah LGPL relink kit\n\
         Application source ref: {source_ref}\n\
         application-source is the unmodified release source; relink-workspace adds only local Cargo patches.\n\
         Verify SHA256SUMS.txt, then read legal/docs/WINDOWS_RELINK.md.\n"
    );
    fs::write(kit_root.join("README.txt"), readme.as_bytes()).map_err(|error| {
        format!(
            "cannot write README.txt under {}: {error}",
            kit_root.display()
        )
    })?;

    write_manifest(&kit_root)?;
    let epoch = source_epoch(root, source_ref)?;
    zip_deterministically(&kit_root, &output, epoch)?;

    drop(temp);
    verify_archive(&output)?;
    Ok(output)
}

fn ensure_safe_output_dir(dir: &Path) -> Result<(), String> {
    let absolute = std::path::absolute(dir).map_err(|error| {
        format!(
            "relink kit output directory cannot be resolved lexically ({}): {error}",
            dir.display()
        )
    })?;
    let mut existing_ancestors: Vec<&Path> = absolute
        .ancestors()
        .filter(|ancestor| fs::symlink_metadata(ancestor).is_ok())
        .collect();
    existing_ancestors.reverse();
    for ancestor in existing_ancestors {
        let metadata = fs::symlink_metadata(ancestor).map_err(|error| {
            format!(
                "relink kit output ancestor cannot be inspected ({}): {error}",
                ancestor.display()
            )
        })?;
        if fs_safety::is_link_like(&metadata) {
            return Err(format!(
                "relink kit output path contains a symlink or reparse point: {}",
                ancestor.display()
            ));
        }
    }
    fs::create_dir_all(&absolute).map_err(|error| {
        format!(
            "cannot create relink kit output directory ({}): {error}",
            absolute.display()
        )
    })?;
    fs_safety::validate_directory(&absolute, "relink kit output directory")?;
    Ok(())
}

/// Walks `root` without following links and returns `(posix_relative_path, full_path)` for every
/// regular file, sorted strictly in UTF-8 byte ascending order of the POSIX relative path.
fn collect_sorted_regular_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut stack: Vec<(String, PathBuf)> = vec![(String::new(), root.to_path_buf())];

    while let Some((prefix, current_dir)) = stack.pop() {
        let entries = fs::read_dir(&current_dir).map_err(|error| {
            format!(
                "cannot read staging directory ({}): {error}",
                current_dir.display()
            )
        })?;
        for entry_result in entries {
            let entry = entry_result.map_err(|error| {
                format!(
                    "cannot inspect staging entry ({}): {error}",
                    current_dir.display()
                )
            })?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                format!(
                    "cannot inspect staging metadata ({}): {error}",
                    path.display()
                )
            })?;
            if fs_safety::is_link_like(&metadata) {
                return Err(format!(
                    "relink kit staging contains a symlink or reparse point: {}",
                    path.display()
                ));
            }
            let name = entry.file_name().into_string().map_err(|_| {
                format!(
                    "relink kit staging contains a non-UTF-8 entry under {}",
                    current_dir.display()
                )
            })?;
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if metadata.file_type().is_dir() {
                stack.push((relative, path));
            } else if metadata.file_type().is_file() {
                files.push((relative, path));
            } else {
                return Err(format!(
                    "relink kit staging contains a special entry: {}",
                    path.display()
                ));
            }
        }
    }

    files.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    Ok(files)
}

/// Converts a UNIX epoch timestamp (seconds) to a UTC ZIP `DateTime`, clamped to `[1980-01-01, 2107-12-31]`.
pub fn epoch_to_zip_datetime(epoch: i64) -> Result<DateTime, String> {
    let clamped = epoch.clamp(ZIP_MIN_EPOCH, ZIP_MAX_EPOCH);
    let days = clamped.div_euclid(86_400);
    let rem = clamped.rem_euclid(86_400);
    let hour = (rem / 3_600) as u8;
    let minute = ((rem % 3_600) / 60) as u8;
    let second = (rem % 60) as u8;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian, UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let year = (y + i64::from(month <= 2)) as u16;

    DateTime::from_date_and_time(year, month, day, hour, minute, second).map_err(|error| {
        format!(
            "computed ZIP datetime ({year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}) is out of range: {error}"
        )
    })
}

fn sha256_reader(reader: &mut impl Read, label: &str) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| format!("cannot read ZIP entry `{label}`: {error}"))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(hex)
}

fn join_posix(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in relative.split('/') {
        path.push(segment);
    }
    path
}

fn run_command_bytes(program: &str, args: &[&str], cwd: &Path) -> Result<Vec<u8>, String> {
    let output = tool_command(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("cannot run `{program}`: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr
        };
        return Err(format!("`{program} {}` failed: {detail}", args.join(" ")));
    }
    Ok(output.stdout)
}

fn run_command_utf8(program: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    let bytes = run_command_bytes(program, args, cwd)?;
    String::from_utf8(bytes)
        .map_err(|error| format!("`{program}` output was not valid UTF-8: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::contract::sha256_bytes;
    use tempfile::TempDir;

    #[cfg(windows)]
    fn create_directory_link(link: &Path, target: &Path) {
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
    fn create_directory_link(link: &Path, target: &Path) {
        std::os::unix::fs::symlink(target, link).expect("unix directory symlink should succeed");
    }

    /// Writes a custom ZIP file for negative verification tests. Uses raw options so tests can
    /// craft duplicate entries, unsafe paths, or non-regular/non-UNIX attributes.
    fn make_custom_zip(dir: &Path, name: &str, entries: &[(&str, &[u8], System, u32)]) -> PathBuf {
        let path = dir.join(name);
        let file = File::create(&path).unwrap();
        let mut writer = ZipWriter::new(file);
        for &(entry_name, contents, system, external_attr) in entries {
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .system(system)
                .external_attributes(external_attr);
            writer.start_file(entry_name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    /// Builds a raw ZIP containing duplicate entry names, bypassing `ZipWriter`'s duplicate check.
    fn make_duplicate_entry_zip(dir: &Path, name: &str, entries: &[(&str, &[u8])]) -> PathBuf {
        let mut out: Vec<u8> = Vec::new();
        let mut central_dir: Vec<u8> = Vec::new();
        let mut count: u16 = 0;

        for &(entry_name, data) in entries {
            let local_offset = out.len() as u32;
            let name_bytes = entry_name.as_bytes();
            let crc = crc32_ieee(data);
            let size = data.len() as u32;

            // Local file header (Stored, uncompressed, DOS date 1980-01-01 00:00:00)
            out.extend_from_slice(&0x04034b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = Stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header (version_made_by = (3 << 8) | 20, external_attr = 0o100644 << 16)
            central_dir.extend_from_slice(&0x02014b50u32.to_le_bytes());
            central_dir.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            central_dir.extend_from_slice(&20u16.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes());
            central_dir.extend_from_slice(&0x0021u16.to_le_bytes());
            central_dir.extend_from_slice(&crc.to_le_bytes());
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central_dir.extend_from_slice(&(UNIX_REGULAR_FILE_MODE << 16).to_le_bytes());
            central_dir.extend_from_slice(&local_offset.to_le_bytes());
            central_dir.extend_from_slice(name_bytes);

            count += 1;
        }

        let cd_offset = out.len() as u32;
        let cd_size = central_dir.len() as u32;
        out.extend_from_slice(&central_dir);

        // End of Central Directory record
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());

        let path = dir.join(name);
        fs::write(&path, out).unwrap();
        path
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xffff_ffff;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xedb8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    // --- Ported from test_build_lgpl_relink_kit.py (12 cases; first 2 also covered in fs_safety.rs) ---

    #[test]
    fn worktree_export_rejects_tracked_link() {
        let temp = TempDir::new().unwrap();
        let actual_dir = temp.path().join("actual");
        fs::create_dir(&actual_dir).unwrap();
        fs::write(actual_dir.join("tracked.txt"), b"source").unwrap();
        let linked_dir = temp.path().join("linked");
        create_directory_link(&linked_dir, &actual_dir);
        let destination = temp.path().join("export");
        fs::create_dir(&destination).unwrap();

        let err =
            export_worktree_files(temp.path(), &destination, b"linked/tracked.txt\0").unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");

        // Also test a direct file symlink when OS privilege allows creating one.
        #[cfg(windows)]
        {
            let file_link = temp.path().join("direct-link.txt");
            if std::os::windows::fs::symlink_file(actual_dir.join("tracked.txt"), &file_link)
                .is_ok()
            {
                let err = export_worktree_files(temp.path(), &destination, b"direct-link.txt\0")
                    .unwrap_err();
                assert!(err.contains("symlink or reparse point"), "{err}");
            }
        }
    }

    #[test]
    fn copy_tree_rejects_nested_link() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("cargo-source");
        fs::create_dir(&source).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        create_directory_link(&source.join("linked"), &outside);

        let err = copy_tree(&source, &temp.path().join("copied")).unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn staging_consumers_reject_nested_link() {
        let temp = TempDir::new().unwrap();
        let staging = temp.path().join("kit");
        fs::create_dir(&staging).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("actual.txt"), b"source").unwrap();
        create_directory_link(&staging.join("linked"), &outside);

        let manifest_err = write_manifest(&staging).unwrap_err();
        assert!(
            manifest_err.contains("symlink or reparse point"),
            "{manifest_err}"
        );

        let zip_err = zip_deterministically(&staging, &temp.path().join("kit.zip"), ZIP_MIN_EPOCH)
            .unwrap_err();
        assert!(zip_err.contains("symlink or reparse point"), "{zip_err}");
    }

    #[test]
    fn source_epoch_peels_annotated_tag() {
        let mut recorded_args: Vec<String> = Vec::new();
        let epoch = source_epoch_with("release-v1.1.1", None, |args| {
            recorded_args = args.iter().map(|arg| (*arg).to_owned()).collect();
            Ok("1784335730\n".to_owned())
        })
        .unwrap();

        assert_eq!(epoch, 1_784_335_730);
        assert_eq!(
            recorded_args,
            vec!["show", "-s", "--format=%ct", "release-v1.1.1^{commit}"]
        );

        let configured = source_epoch_with("WORKTREE", Some("1700000000"), |_| {
            panic!("should not invoke git")
        })
        .unwrap();
        assert_eq!(configured, 1_700_000_000);
    }

    #[test]
    fn tar_accepts_regular_files_and_dirs() {
        let members = [
            TarMemberInfo {
                name: "pax_global_header".to_owned(),
                entry_type: tar::EntryType::XGlobalHeader,
            },
            TarMemberInfo {
                name: "src/".to_owned(),
                entry_type: tar::EntryType::Directory,
            },
            TarMemberInfo {
                name: "src/main.rs".to_owned(),
                entry_type: tar::EntryType::Regular,
            },
        ];
        validate_tar_members(&members).unwrap();
    }

    #[test]
    fn tar_rejects_links_and_special_entries() {
        for entry_type in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Fifo,
            tar::EntryType::Char,
            tar::EntryType::Block,
        ] {
            let member = TarMemberInfo {
                name: "src/unsafe".to_owned(),
                entry_type,
            };
            let err = validate_tar_members(&[member]).unwrap_err();
            assert!(
                err.contains("regular files and directories"),
                "{entry_type:?}: {err}"
            );
        }
    }

    #[test]
    fn rejects_unsafe_archive_paths() {
        for name in [
            "../outside",
            "/absolute",
            "src/../../outside",
            r"src\outside",
            "C:drive",
            "src//double",
            "./leading-dot",
            "src/./nested-dot",
        ] {
            let member = TarMemberInfo {
                name: name.to_owned(),
                entry_type: tar::EntryType::Regular,
            };
            let err = validate_tar_members(&[member]).unwrap_err();
            assert!(err.contains("unsafe path"), "{name}: {err}");
        }
    }

    #[test]
    fn verify_rejects_duplicate_zip_entries() {
        let temp = TempDir::new().unwrap();
        let manifest = format!("{}  file.txt\n", sha256_bytes(b"one"));
        let zip_path = make_duplicate_entry_zip(
            temp.path(),
            "dup.zip",
            &[
                ("file.txt", b"one"),
                ("file.txt", b"two"),
                ("SHA256SUMS.txt", manifest.as_bytes()),
            ],
        );

        let err = verify_archive(&zip_path).unwrap_err();
        assert!(err.contains("duplicate ZIP entry"), "{err}");

        // Duplicate entries with identical payloads must also be caught even though their hashes match.
        let identical_dup = make_duplicate_entry_zip(
            temp.path(),
            "dup-identical.zip",
            &[
                ("file.txt", b"one"),
                ("file.txt", b"one"),
                ("SHA256SUMS.txt", manifest.as_bytes()),
            ],
        );
        let identical_err = verify_archive(&identical_dup).unwrap_err();
        assert!(
            identical_err.contains("duplicate ZIP entry"),
            "{identical_err}"
        );
    }

    #[test]
    fn verify_rejects_unsafe_zip_paths() {
        let temp = TempDir::new().unwrap();
        let zip_path = make_duplicate_entry_zip(
            temp.path(),
            "unsafe.zip",
            &[("../outside", b"bad"), ("SHA256SUMS.txt", b"")],
        );

        let err = verify_archive(&zip_path).unwrap_err();
        assert!(err.contains("unsafe path"), "{err}");
    }

    #[test]
    fn verify_rejects_manifest_external_entries() {
        let temp = TempDir::new().unwrap();
        let manifest = format!("{}  file.txt\n", sha256_bytes(b"one"));
        let mode = UNIX_REGULAR_FILE_MODE << 16;
        let zip_path = make_custom_zip(
            temp.path(),
            "extra.zip",
            &[
                ("file.txt", b"one", System::Unix, mode),
                ("extra.txt", b"two", System::Unix, mode),
                ("SHA256SUMS.txt", manifest.as_bytes(), System::Unix, mode),
            ],
        );

        let err = verify_archive(&zip_path).unwrap_err();
        assert!(err.contains("manifest-external ZIP entry"), "{err}");
    }

    // --- Additional determinism, attribute, and CLI contract tests (§5.5) ---

    #[test]
    fn two_runs_with_same_epoch_produce_identical_zip_sha256() {
        let temp = TempDir::new().unwrap();
        let kit1 = temp.path().join("kit1");
        let kit2 = temp.path().join("kit2");
        for kit in [&kit1, &kit2] {
            fs::create_dir_all(kit.join("src")).unwrap();
            fs::create_dir_all(kit.join("A-upper")).unwrap();
            fs::write(kit.join("README.txt"), b"hello\n").unwrap();
            fs::write(kit.join("src/main.rs"), b"fn main() {}\n").unwrap();
            fs::write(kit.join("A-upper/file.txt"), b"case-order\n").unwrap();
            write_manifest(kit).unwrap();
        }

        let zip1 = temp.path().join("out1.zip");
        let zip2 = temp.path().join("out2.zip");
        zip_deterministically(&kit1, &zip1, 1_700_000_000).unwrap();
        zip_deterministically(&kit2, &zip2, 1_700_000_000).unwrap();

        assert_eq!(sha256_hex(&zip1).unwrap(), sha256_hex(&zip2).unwrap());
        verify_archive(&zip1).unwrap();
    }

    #[test]
    fn zip_entries_have_unix_regular_file_mode_and_clamped_utc_time() {
        let temp = TempDir::new().unwrap();
        let kit = temp.path().join("kit");
        fs::create_dir_all(kit.join("application-source")).unwrap();
        fs::write(kit.join("application-source/lower.txt"), b"lower").unwrap();
        fs::write(kit.join("Cargo.toml"), b"upper").unwrap();
        write_manifest(&kit).unwrap();

        // Pre-1980 epoch must clamp to 1980-01-01 00:00:00 UTC.
        let clamped_zip = temp.path().join("clamped.zip");
        zip_deterministically(&kit, &clamped_zip, 100).unwrap();
        verify_archive(&clamped_zip).unwrap();

        // Known epoch 1700000000 -> 2023-11-14 22:13:20 UTC.
        let fixed_zip = temp.path().join("fixed.zip");
        zip_deterministically(&kit, &fixed_zip, 1_700_000_000).unwrap();
        verify_archive(&fixed_zip).unwrap();

        let mut archive = ZipArchive::new(File::open(&fixed_zip).unwrap()).unwrap();
        let mut names: Vec<String> = Vec::new();
        for i in 0..archive.len() {
            let entry = archive.by_index(i).unwrap();
            assert_eq!(entry.system(), System::Unix);
            assert_eq!(entry.external_attributes() >> 16, UNIX_REGULAR_FILE_MODE);
            assert_eq!(entry.compression(), CompressionMethod::Deflated);
            let dt = entry.last_modified().unwrap();
            assert_eq!(
                (
                    dt.year(),
                    dt.month(),
                    dt.day(),
                    dt.hour(),
                    dt.minute(),
                    dt.second()
                ),
                (2023, 11, 14, 22, 13, 20)
            );
            names.push(entry.name().unwrap().into_owned());
        }
        // POSIX UTF-8 byte ascending order puts 'C' (0x43) before 'S' (0x53) before 'a' (0x61),
        // unlike Windows case-insensitive path sorting which would put `application-source` first.
        assert_eq!(
            names,
            vec![
                "Cargo.toml",
                "SHA256SUMS.txt",
                "application-source/lower.txt"
            ]
        );

        let mut clamped_archive = ZipArchive::new(File::open(&clamped_zip).unwrap()).unwrap();
        let first = clamped_archive.by_index(0).unwrap();
        let dt = first.last_modified().unwrap();
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (1980, 1, 1, 0, 0, 0)
        );
    }

    #[test]
    fn verify_rejects_non_unix_or_non_regular_zip_entry_attributes() {
        let temp = TempDir::new().unwrap();
        let manifest = format!("{}  file.txt\n", sha256_bytes(b"data"));

        let dos_zip = make_custom_zip(
            temp.path(),
            "dos.zip",
            &[
                (
                    "file.txt",
                    b"data",
                    System::Dos,
                    UNIX_REGULAR_FILE_MODE << 16,
                ),
                (
                    "SHA256SUMS.txt",
                    manifest.as_bytes(),
                    System::Unix,
                    UNIX_REGULAR_FILE_MODE << 16,
                ),
            ],
        );
        let dos_err = verify_archive(&dos_zip).unwrap_err();
        assert!(dos_err.contains("not a regular file"), "{dos_err}");

        // Symlink mode (0o120777) must also be rejected.
        let symlink_zip = make_custom_zip(
            temp.path(),
            "symlink.zip",
            &[
                ("file.txt", b"data", System::Unix, 0o120777 << 16),
                (
                    "SHA256SUMS.txt",
                    manifest.as_bytes(),
                    System::Unix,
                    UNIX_REGULAR_FILE_MODE << 16,
                ),
            ],
        );
        let sym_err = verify_archive(&symlink_zip).unwrap_err();
        assert!(sym_err.contains("not a regular file"), "{sym_err}");
    }

    #[test]
    fn add_local_source_patches_writes_root_relative_patch_paths() {
        let temp = TempDir::new().unwrap();
        let manifest = temp.path().join("Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname = \"app\"\nversion = \"1.4.0\"\n",
        )
        .unwrap();

        let mut packages = BTreeMap::new();
        packages.insert(
            "mp3lame-encoder".to_owned(),
            CargoPackageSource {
                version: "0.2.5".to_owned(),
                dir: temp.path().join("unused1"),
            },
        );
        packages.insert(
            "mp3lame-sys".to_owned(),
            CargoPackageSource {
                version: "0.1.11".to_owned(),
                dir: temp.path().join("unused2"),
            },
        );

        add_local_source_patches(&manifest, &packages).unwrap();
        let updated = fs::read_to_string(&manifest).unwrap();
        assert!(updated.contains("[patch.crates-io]\n"));
        assert!(updated.contains(
            "mp3lame-encoder = { path = \"../third-party-source/mp3lame-encoder-0.2.5\" }\n"
        ));
        assert!(updated
            .contains("mp3lame-sys = { path = \"../third-party-source/mp3lame-sys-0.1.11\" }\n"));
    }

    #[test]
    fn parses_relink_kit_cli_arguments_and_rejects_separator() {
        let root = Path::new("D:/repo");
        assert_eq!(
            parse_args(&[], root, None).unwrap(),
            RelinkKitCommand::Build {
                source_ref: "WORKTREE".to_owned(),
                output_dir: root.join("release-assets"),
            }
        );
        assert_eq!(
            parse_args(&[], root, Some("v1.4.1")).unwrap(),
            RelinkKitCommand::Build {
                source_ref: "v1.4.1".to_owned(),
                output_dir: root.join("release-assets"),
            }
        );
        let abs_zip = if cfg!(windows) {
            r"C:\tmp\kit.zip"
        } else {
            "/tmp/kit.zip"
        };
        assert_eq!(
            parse_args(&["--verify", abs_zip], root, None).unwrap(),
            RelinkKitCommand::Verify {
                archive_path: PathBuf::from(abs_zip),
            }
        );
        assert!(parse_args(&["--", "--source-ref", "HEAD"], root, None).is_err());
        assert!(parse_args(&["--verify", abs_zip, "--source-ref", "HEAD"], root, None).is_err());
    }

    #[test]
    fn verify_rejects_hash_mismatch_and_missing_manifest_entry() {
        let temp = TempDir::new().unwrap();
        let mode = UNIX_REGULAR_FILE_MODE << 16;

        let wrong_hash = format!("{}  file.txt\n", sha256_bytes(b"different"));
        let bad_hash_zip = make_custom_zip(
            temp.path(),
            "bad-hash.zip",
            &[
                ("file.txt", b"actual", System::Unix, mode),
                ("SHA256SUMS.txt", wrong_hash.as_bytes(), System::Unix, mode),
            ],
        );
        let err = verify_archive(&bad_hash_zip).unwrap_err();
        assert!(err.contains("hash verification failed"), "{err}");

        let missing_manifest = format!(
            "{}  file.txt\n{}  ghost.txt\n",
            sha256_bytes(b"actual"),
            sha256_bytes(b"ghost")
        );
        let missing_zip = make_custom_zip(
            temp.path(),
            "missing.zip",
            &[
                ("file.txt", b"actual", System::Unix, mode),
                (
                    "SHA256SUMS.txt",
                    missing_manifest.as_bytes(),
                    System::Unix,
                    mode,
                ),
            ],
        );
        let missing_err = verify_archive(&missing_zip).unwrap_err();
        assert!(missing_err.contains("missing ZIP entry"), "{missing_err}");
    }

    #[test]
    fn extract_tar_archive_handles_regular_entries_and_rejects_symlinks_fail_closed() {
        let temp = TempDir::new().unwrap();
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);

            let mut dir_header = tar::Header::new_gnu();
            dir_header.set_entry_type(tar::EntryType::Directory);
            dir_header.set_size(0);
            dir_header.set_mode(0o755);
            dir_header.set_cksum();
            builder
                .append_data(&mut dir_header, "src/", io::empty())
                .unwrap();

            let payload = b"fn main() {}\n";
            let mut file_header = tar::Header::new_gnu();
            file_header.set_entry_type(tar::EntryType::Regular);
            file_header.set_size(payload.len() as u64);
            file_header.set_mode(0o644);
            file_header.set_cksum();
            builder
                .append_data(&mut file_header, "src/main.rs", &payload[..])
                .unwrap();

            builder.finish().unwrap();
        }
        let dest = temp.path().join("ok");
        fs::create_dir(&dest).unwrap();
        extract_tar_archive(&tar_bytes, &dest).unwrap();
        assert_eq!(
            fs::read(dest.join("src/main.rs")).unwrap(),
            b"fn main() {}\n"
        );

        // A tar containing a symlink after a regular file must fail before writing anything.
        let mut bad_tar = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bad_tar);
            let payload = b"should not be written";
            let mut file_header = tar::Header::new_gnu();
            file_header.set_entry_type(tar::EntryType::Regular);
            file_header.set_size(payload.len() as u64);
            file_header.set_mode(0o644);
            file_header.set_cksum();
            builder
                .append_data(&mut file_header, "clean.txt", &payload[..])
                .unwrap();

            let mut sym_header = tar::Header::new_gnu();
            sym_header.set_entry_type(tar::EntryType::Symlink);
            sym_header.set_size(0);
            sym_header.set_mode(0o777);
            sym_header.set_link_name("clean.txt").unwrap();
            sym_header.set_cksum();
            builder
                .append_data(&mut sym_header, "escape.txt", io::empty())
                .unwrap();

            builder.finish().unwrap();
        }
        let fail_dest = temp.path().join("fail");
        fs::create_dir(&fail_dest).unwrap();
        let err = extract_tar_archive(&bad_tar, &fail_dest).unwrap_err();
        assert!(err.contains("regular files and directories"), "{err}");
        assert!(
            !fail_dest.join("clean.txt").exists(),
            "failed tar validation must not extract earlier entries"
        );
    }
}
