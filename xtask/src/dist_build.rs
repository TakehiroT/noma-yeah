//! Reproducible pathless distribution builds (`--profile dist`) and personal-path / PE hygiene
//! auditing for distributed Windows artifacts (`nomayeah.exe`, `nomayeah-mcp.exe`, NSIS installer,
//! and bundled legal documents).
//!
//! Normal development builds (`cargo run`, `cargo test`, `cargo build`) keep full host source paths
//! and incremental caching under `target/debug/` (or `target/release/` for local release / relink
//! builds). Distribution builds use the dedicated `[profile.dist]` profile in `Cargo.toml` paired
//! with dynamically computed `--remap-path-prefix` flags and `/PDBALTPATH:%_PDB%` via
//! `CARGO_ENCODED_RUSTFLAGS`, while explicitly preserving `-C target-feature=+crt-static`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::bundle::{self, PackagerContract};
use crate::release::contract::sha256_hex;
use crate::{fs_safety, repo_root, tool_command};

/// Dedicated Cargo profile name for pathless distribution artifacts.
pub const DIST_PROFILE: &str = "dist";

/// Public publisher identifiers that are intentionally present in shipped binaries and legal
/// resources (e.g. `LegalCopyright`, `%APPDATA%\nayuengin\NomaYeah`, repository URLs).
/// Matches of the local build username that lie strictly inside one of these public identifiers
/// are tracked transparently as expected publisher references rather than personal-info leaks.
const PUBLIC_PUBLISHER_IDENTIFIERS: [&str; 1] = ["nayuengin"];

/// Unit separator (ASCII `0x1F`) required by `CARGO_ENCODED_RUSTFLAGS`.
const ENCODED_RUSTFLAGS_SEP: char = '\x1f';

/// Minimum length for standalone username / computer-name substring checks (full path needles such
/// as `C:\Users\<name>` are always checked regardless of username length).
const MIN_IDENTITY_NEEDLE_LEN: usize = 4;

const DIST_BUILD_USAGE: &str = "usage: cargo xtask dist-build";
const AUDIT_PATHS_USAGE: &str =
    "usage: cargo xtask audit-paths [--allow-third-party-users] [--check-pe] <path>...";

/// Snapshot of host-machine paths and identity strings used to construct `--remap-path-prefix`
/// mappings and verify zero leaks in built artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistEnv {
    pub repo_root: PathBuf,
    pub target_dir: PathBuf,
    pub user_profile: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub app_data: Option<PathBuf>,
    pub temp: Option<PathBuf>,
    pub tmp: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub rustup_home: Option<PathBuf>,
    pub rustc_sysroot: Option<PathBuf>,
    pub username: Option<String>,
    pub computer_name: Option<String>,
}

impl DistEnv {
    /// Collects host environment paths and active `rustc` sysroot without leaking repo git env.
    pub fn detect(root: &Path) -> Result<Self, String> {
        let target_dir =
            resolve_cargo_target_dir(root, std::env::var_os("CARGO_TARGET_DIR").as_deref())?;
        let user_profile = env_path("USERPROFILE");
        let home = env_path("HOME");
        let local_app_data = env_path("LOCALAPPDATA");
        let app_data = env_path("APPDATA");
        let temp = env_path("TEMP");
        let tmp = env_path("TMP");

        let default_home = user_profile.as_ref().or(home.as_ref());
        let cargo_home =
            env_path("CARGO_HOME").or_else(|| default_home.map(|dir| dir.join(".cargo")));
        let rustup_home =
            env_path("RUSTUP_HOME").or_else(|| default_home.map(|dir| dir.join(".rustup")));
        let rustc_sysroot = Some(detect_rustc_sysroot(root)?);

        let username = env_non_empty_string("USERNAME")
            .or_else(|| env_non_empty_string("USER"))
            .or_else(|| {
                user_profile
                    .as_ref()
                    .and_then(|dir| dir.file_name())
                    .and_then(|name| name.to_str())
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(ToOwned::to_owned)
            });
        let computer_name =
            env_non_empty_string("COMPUTERNAME").or_else(|| env_non_empty_string("HOSTNAME"));

        Ok(Self {
            repo_root: root.to_path_buf(),
            target_dir,
            user_profile,
            home,
            local_app_data,
            app_data,
            temp,
            tmp,
            cargo_home,
            rustup_home,
            rustc_sysroot,
            username,
            computer_name,
        })
    }
}

/// Output of a verified pathless distribution build (`cargo build --profile dist --locked`).
#[derive(Debug, Clone)]
pub struct DistBuildResult {
    pub dist_dir: PathBuf,
    pub contract: PackagerContract,
    pub env: DistEnv,
    pub remap_count: usize,
    pub reports: Vec<FileAuditReport>,
}

/// Policy knobs controlling how `audit_file` treats generic `:\Users\` paths and PE checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditPolicy {
    /// When true, any generic `:\Users\` or `:/Users/` match (even from another machine, such as a
    /// CI runner) fails the audit. Always enabled for our own compiled binaries.
    pub fail_on_generic_users_path: bool,
    /// When true, parses the file as a Windows PE executable and asserts static CRT linkage (no
    /// dynamic `vcruntime`/`msvcp`/`ucrtbase`/`api-ms-win-crt-*` imports) and a bare CodeView PDB
    /// filename (no directory separators or drive letters).
    pub check_pe_hygiene: bool,
}

impl AuditPolicy {
    /// Strict policy for first-party distributed executables (`nomayeah.exe`, `nomayeah-mcp.exe`).
    pub const FIRST_PARTY_EXE: Self = Self {
        fail_on_generic_users_path: true,
        check_pe_hygiene: true,
    };

    /// Policy for legal documents, outer NSIS installer wrapper, or directories containing
    /// prebuilt third-party plugins (such as `nsis_tauri_utils.dll`). Always fails on any host
    /// personal path, build username leak, or host computer name, while reporting generic
    /// `:\Users\` hits transparently.
    pub const BUNDLED_ARTIFACT: Self = Self {
        fail_on_generic_users_path: false,
        check_pe_hygiene: false,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeakMatch {
    pub category: String,
    pub encoding: &'static str,
    pub offset: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeHygieneReport {
    pub imported_dlls: Vec<String>,
    pub dynamic_crt_imports: Vec<String>,
    pub pdb_paths: Vec<String>,
    pub non_bare_pdb_paths: Vec<String>,
}

impl PeHygieneReport {
    pub fn is_clean(&self) -> bool {
        self.dynamic_crt_imports.is_empty() && self.non_bare_pdb_paths.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAuditReport {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
    pub host_path_hits: usize,
    pub username_leak_hits: usize,
    pub allowed_publisher_hits: usize,
    pub computer_name_hits: usize,
    pub generic_users_hits: usize,
    pub samples: Vec<LeakMatch>,
    pub pe_hygiene: Option<PeHygieneReport>,
}

impl FileAuditReport {
    pub fn has_failure(&self, policy: AuditPolicy) -> bool {
        self.host_path_hits > 0
            || self.username_leak_hits > 0
            || self.computer_name_hits > 0
            || (policy.fail_on_generic_users_path && self.generic_users_hits > 0)
            || self
                .pe_hygiene
                .as_ref()
                .is_some_and(|report| !report.is_clean())
    }
}

pub fn run_dist_build(args: &[&str]) -> Result<(), String> {
    match args {
        [] => {
            let root = repo_root();
            let result = build_dist_binaries(&root)?;
            println!(
                "dist-build OK (profile={DIST_PROFILE}, remaps={}):",
                result.remap_count
            );
            for report in &result.reports {
                print_audit_summary_line(report);
            }
            Ok(())
        }
        ["--help"] | ["-h"] => Err(DIST_BUILD_USAGE.to_owned()),
        other => Err(format!(
            "unknown argument(s) `{}`\n{DIST_BUILD_USAGE}",
            other.join(" ")
        )),
    }
}

pub fn run_audit_paths(args: &[&str]) -> Result<(), String> {
    let mut allow_third_party_users = false;
    let mut check_pe = false;
    let mut targets: Vec<PathBuf> = Vec::new();

    for &arg in args {
        match arg {
            "--help" | "-h" => return Err(AUDIT_PATHS_USAGE.to_owned()),
            "--allow-third-party-users" => allow_third_party_users = true,
            "--check-pe" => check_pe = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown argument `{other}`\n{AUDIT_PATHS_USAGE}"));
            }
            path => targets.push(PathBuf::from(path)),
        }
    }

    if targets.is_empty() {
        return Err(format!(
            "at least one file or directory path is required\n{AUDIT_PATHS_USAGE}"
        ));
    }

    let root = repo_root();
    let env = DistEnv::detect(&root)?;
    let policy = AuditPolicy {
        fail_on_generic_users_path: !allow_third_party_users,
        check_pe_hygiene: check_pe,
    };

    let mut files: Vec<PathBuf> = Vec::new();
    for target in &targets {
        collect_audit_files(target, &mut files)?;
    }
    files.sort();
    files.dedup();

    let mut failures: Vec<String> = Vec::new();
    for file in &files {
        let report = audit_file(file, &env, policy)?;
        print_audit_summary_line(&report);
        if report.has_failure(policy) {
            failures.push(format_audit_failure(&report, policy));
        }
    }

    if !failures.is_empty() {
        return Err(format!(
            "path/hygiene audit failed on {} file(s):\n{}",
            failures.len(),
            failures.join("\n")
        ));
    }

    println!("audit-paths: {} file(s) passed.", files.len());
    Ok(())
}

fn print_audit_summary_line(report: &FileAuditReport) {
    let pe_note = match &report.pe_hygiene {
        Some(pe) => format!(
            " crt_static={} pdb={:?}",
            pe.dynamic_crt_imports.is_empty(),
            pe.pdb_paths
        ),
        None => String::new(),
    };
    println!(
        "  {} ({} bytes, sha256={}..): host_paths={} username_leaks={} publisher_refs={} computer_name={} generic_users={}{pe_note}",
        report.path.display(),
        report.size_bytes,
        &report.sha256[..12],
        report.host_path_hits,
        report.username_leak_hits,
        report.allowed_publisher_hits,
        report.computer_name_hits,
        report.generic_users_hits,
    );
}

fn collect_audit_files(target: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let meta = fs::symlink_metadata(target).map_err(|error| {
        format!(
            "cannot inspect audit target ({}): {error}",
            target.display()
        )
    })?;
    if fs_safety::is_link_like(&meta) {
        return Err(format!(
            "refusing to audit symlink or reparse point: {}",
            target.display()
        ));
    }
    if meta.is_file() {
        out.push(target.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        let mut children: Vec<PathBuf> = Vec::new();
        let entries = fs::read_dir(target).map_err(|error| {
            format!(
                "cannot read audit directory ({}): {error}",
                target.display()
            )
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|error| {
                format!(
                    "cannot inspect audit directory entry ({}): {error}",
                    target.display()
                )
            })?;
            children.push(entry.path());
        }
        children.sort();
        for child in children {
            collect_audit_files(&child, out)?;
        }
        return Ok(());
    }
    Err(format!(
        "unsupported audit target type (not regular file or directory): {}",
        target.display()
    ))
}

/// Validates that `Cargo.toml` defines `[profile.dist]` inheriting from `release` with debuginfo
/// disabled and symbols stripped.
pub fn validate_dist_profile(manifest_path: &Path) -> Result<(), String> {
    fs_safety::validate_regular_file(manifest_path, "Cargo manifest", true)?;
    let contents = fs::read_to_string(manifest_path).map_err(|error| {
        format!(
            "cannot read Cargo manifest ({}): {error}",
            manifest_path.display()
        )
    })?;
    let manifest: toml::Value = toml::from_str(&contents).map_err(|error| {
        format!(
            "cannot parse Cargo manifest ({}): {error}",
            manifest_path.display()
        )
    })?;

    let profile = manifest
        .get("profile")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "Cargo.toml is missing [profile] tables".to_owned())?;

    let dist = profile
        .get(DIST_PROFILE)
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("Cargo.toml is missing [profile.{DIST_PROFILE}]"))?;

    if dist.get("inherits").and_then(toml::Value::as_str) != Some("release") {
        return Err(format!(
            "[profile.{DIST_PROFILE}].inherits must be \"release\""
        ));
    }

    let debug_disabled = match dist.get("debug") {
        Some(toml::Value::Boolean(false)) => true,
        Some(toml::Value::Integer(0)) => true,
        Some(toml::Value::String(s)) if s == "none" => true,
        _ => false,
    };
    if !debug_disabled {
        return Err(format!(
            "[profile.{DIST_PROFILE}].debug must be explicitly disabled (false / 0 / \"none\")"
        ));
    }

    let strip_enabled = match dist.get("strip") {
        Some(toml::Value::Boolean(true)) => true,
        Some(toml::Value::String(s)) if s == "symbols" || s == "debuginfo" => true,
        _ => false,
    };
    if !strip_enabled {
        return Err(format!(
            "[profile.{DIST_PROFILE}].strip must be enabled (true / \"symbols\" / \"debuginfo\")"
        ));
    }

    Ok(())
}

/// Resolves Cargo's effective target directory, honoring `CARGO_TARGET_DIR` when set.
pub fn resolve_cargo_target_dir(
    root: &Path,
    cargo_target_dir_env: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(raw) = cargo_target_dir_env {
        if !raw.is_empty() {
            let candidate = PathBuf::from(raw);
            let resolved = if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            };
            return Ok(strip_windows_verbatim_prefix(&resolved));
        }
    }
    Ok(strip_windows_verbatim_prefix(&root.join("target")))
}

/// Strips Windows extended-length verbatim path prefixes (`\\?\` / `\\?\UNC\`) so paths match the
/// non-verbatim form emitted by `cargo` and `rustc`.
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc_rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Builds the ordered `--remap-path-prefix` `(from, to)` table from most general to most specific.
/// Because `rustc` gives precedence to the last matching `--remap-path-prefix`, ordering specific
/// prefixes (such as `CARGO_HOME`, `rustc` sysroot, `repo_root`, `target_dir`) after `USERPROFILE`
/// produces clean virtual prefixes (`/cargo`, `/rustc`, `/workspace`, `/target`) while still
/// guaranteeing `/home` catches any other file under the user's home directory.
pub fn build_remap_rules(env: &DistEnv) -> Vec<(String, &'static str)> {
    let sources: [(Option<&Path>, &'static str); 11] = [
        (env.user_profile.as_deref(), "/home"),
        (env.home.as_deref(), "/home"),
        (env.local_app_data.as_deref(), "/localappdata"),
        (env.app_data.as_deref(), "/appdata"),
        (env.temp.as_deref(), "/tmp"),
        (env.tmp.as_deref(), "/tmp"),
        (env.cargo_home.as_deref(), "/cargo"),
        (env.rustup_home.as_deref(), "/rustup"),
        (env.rustc_sysroot.as_deref(), "/rustc"),
        (Some(env.repo_root.as_path()), "/workspace"),
        (Some(env.target_dir.as_path()), "/target"),
    ];

    // Collect candidates in general -> specific order. If the exact same `from` string appears
    // more than once, keep only its last (most specific) occurrence.
    let mut expanded: Vec<(String, &'static str)> = Vec::new();
    for (maybe_path, virtual_root) in sources {
        if let Some(path) = maybe_path {
            for variant in path_variants(path) {
                expanded.push((variant, virtual_root));
            }
        }
    }

    let mut last_index_by_from: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, (from, _)) in expanded.iter().enumerate() {
        last_index_by_from.insert(from.clone(), idx);
    }

    let mut rules: Vec<(String, &'static str)> = Vec::with_capacity(last_index_by_from.len());
    for (idx, pair) in expanded.into_iter().enumerate() {
        if last_index_by_from.get(&pair.0).copied() == Some(idx) {
            rules.push(pair);
        }
    }
    rules
}

/// Builds the full `rustc` flag list for distribution builds.
pub fn build_rustflags_list(env: &DistEnv, windows_msvc: bool) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    if windows_msvc {
        // `CARGO_ENCODED_RUSTFLAGS` overrides `.cargo/config.toml` target rustflags, so we must
        // explicitly preserve static MSVC CRT linkage and force bare CodeView PDB filenames.
        flags.push("-C".to_owned());
        flags.push("target-feature=+crt-static".to_owned());
        flags.push("-C".to_owned());
        flags.push("link-arg=/PDBALTPATH:%_PDB%".to_owned());
    }
    for (from, to) in build_remap_rules(env) {
        flags.push(format!("--remap-path-prefix={from}={to}"));
    }
    flags
}

/// Encodes `rustc` flags into Cargo's `CARGO_ENCODED_RUSTFLAGS` format (`0x1F`-delimited).
pub fn encode_rustflags(flags: &[String]) -> Result<String, String> {
    for flag in flags {
        if flag.contains(ENCODED_RUSTFLAGS_SEP) {
            return Err(format!(
                "rustflag contains ASCII 0x1F unit separator and cannot be encoded: {flag:?}"
            ));
        }
    }
    Ok(flags.join(&ENCODED_RUSTFLAGS_SEP.to_string()))
}

/// Builds both GUI (`nomayeah.exe`) and MCP (`nomayeah-mcp.exe`) under `[profile.dist]` with
/// dynamic path remapping and runs fail-closed personal-path and PE hygiene audits on both outputs.
pub fn build_dist_binaries(root: &Path) -> Result<DistBuildResult, String> {
    if !cfg!(windows) {
        return Err("distribution builds are supported on Windows only".to_owned());
    }

    let manifest_path = root.join("Cargo.toml");
    let contract = bundle::validate_packager_manifest(root, &manifest_path)?;
    validate_dist_profile(&manifest_path)?;

    let env = DistEnv::detect(root)?;
    let remap_rules = build_remap_rules(&env);
    let flags = build_rustflags_list(&env, true);
    let encoded_flags = encode_rustflags(&flags)?;

    eprintln!(
        "==> building pathless distribution binaries (cargo build --profile {DIST_PROFILE} --locked; {} path remap rules, +crt-static, /PDBALTPATH:%_PDB%)",
        remap_rules.len()
    );
    let build_status = tool_command("cargo")
        .args([
            "build",
            "--profile",
            DIST_PROFILE,
            "--locked",
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .env_remove("RUSTFLAGS")
        .env("CARGO_ENCODED_RUSTFLAGS", &encoded_flags)
        .current_dir(root)
        .status()
        .map_err(|error| format!("cannot start `cargo build --profile {DIST_PROFILE}`: {error}"))?;
    if !build_status.success() {
        return Err(format!(
            "`cargo build --profile {DIST_PROFILE} --locked` failed ({build_status})"
        ));
    }

    let dist_dir = env.target_dir.join(DIST_PROFILE);
    let main_exe = dist_dir.join(format!("{}.exe", contract.main_binary_name));
    fs_safety::validate_regular_file(&main_exe, "distribution main executable", true)?;

    let mut companion_exes: Vec<PathBuf> = Vec::with_capacity(contract.companion_binaries.len());
    for companion in &contract.companion_binaries {
        let companion_exe = dist_dir.join(format!("{companion}.exe"));
        fs_safety::validate_regular_file(
            &companion_exe,
            &format!("distribution companion executable ({companion})"),
            true,
        )?;
        companion_exes.push(companion_exe);
    }

    eprintln!("==> auditing distribution binaries for host paths, identity leaks, static CRT, and bare PDB");
    let mut reports: Vec<FileAuditReport> = Vec::with_capacity(1 + companion_exes.len());
    let mut failures: Vec<String> = Vec::new();
    for exe in std::iter::once(&main_exe).chain(companion_exes.iter()) {
        let report = audit_file(exe, &env, AuditPolicy::FIRST_PARTY_EXE)?;
        print_audit_summary_line(&report);
        if report.has_failure(AuditPolicy::FIRST_PARTY_EXE) {
            failures.push(format_audit_failure(&report, AuditPolicy::FIRST_PARTY_EXE));
        }
        reports.push(report);
    }
    if !failures.is_empty() {
        return Err(format!(
            "distribution binary hygiene audit failed:\n{}",
            failures.join("\n")
        ));
    }

    Ok(DistBuildResult {
        dist_dir,
        contract,
        env,
        remap_count: remap_rules.len(),
        reports,
    })
}

/// Scans a single regular file for host personal paths, build username leaks (outside intentional
/// public publisher identifiers), computer name, generic `:\Users\` strings, and (when requested)
/// Windows PE static-CRT & bare-PDB hygiene.
pub fn audit_file(
    path: &Path,
    env: &DistEnv,
    policy: AuditPolicy,
) -> Result<FileAuditReport, String> {
    fs_safety::validate_regular_file(path, "audit target", true)?;
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read audit target ({}): {error}", path.display()))?;
    let sha256 = sha256_hex(path)?;
    let pe_hygiene = if policy.check_pe_hygiene {
        Some(audit_pe_hygiene_bytes(&bytes, path)?)
    } else {
        None
    };

    Ok(audit_bytes(path, &bytes, sha256, env, pe_hygiene))
}

/// Pure in-memory scanner (deterministically unit-testable without disk I/O).
pub fn audit_bytes(
    path: &Path,
    bytes: &[u8],
    sha256: String,
    env: &DistEnv,
    pe_hygiene: Option<PeHygieneReport>,
) -> FileAuditReport {
    audit_bytes_with_allowed_publishers(
        path,
        bytes,
        sha256,
        env,
        pe_hygiene,
        &PUBLIC_PUBLISHER_IDENTIFIERS,
    )
}

fn audit_bytes_with_allowed_publishers(
    path: &Path,
    bytes: &[u8],
    sha256: String,
    env: &DistEnv,
    pe_hygiene: Option<PeHygieneReport>,
    allowed_publishers: &[&str],
) -> FileAuditReport {
    let mut samples: Vec<LeakMatch> = Vec::new();
    let max_samples = 16;

    // 1. Host personal & workspace path needles (both `\` and `/` forms, ASCII & UTF-16LE).
    let path_needles = collect_host_path_needles(env);
    let mut host_path_hits = 0usize;
    for needle in &path_needles {
        for offset in find_ascii_ci(bytes, needle.as_bytes()) {
            host_path_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "host_path".to_owned(),
                    encoding: "ascii",
                    offset,
                    snippet: extract_ascii_context(bytes, offset, needle.len()),
                });
            }
        }
        for offset in find_utf16le_ci(bytes, needle) {
            host_path_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "host_path".to_owned(),
                    encoding: "utf16le",
                    offset,
                    snippet: extract_utf16le_context(bytes, offset, needle.encode_utf16().count()),
                });
            }
        }
    }

    // 2. Build-machine username outside intentional public publisher identifiers (`nayuengin`).
    let mut username_leak_hits = 0usize;
    let mut allowed_publisher_hits = 0usize;
    if let Some(username) = env
        .username
        .as_deref()
        .map(str::trim)
        .filter(|name| name.len() >= MIN_IDENTITY_NEEDLE_LEN && name.is_ascii())
    {
        for offset in find_ascii_ci(bytes, username.as_bytes()) {
            if is_inside_public_publisher_ascii(bytes, offset, username.len(), allowed_publishers) {
                allowed_publisher_hits += 1;
            } else {
                username_leak_hits += 1;
                if samples.len() < max_samples {
                    samples.push(LeakMatch {
                        category: "username".to_owned(),
                        encoding: "ascii",
                        offset,
                        snippet: extract_ascii_context(bytes, offset, username.len()),
                    });
                }
            }
        }
        let utf16_len = username.encode_utf16().count();
        for offset in find_utf16le_ci(bytes, username) {
            if is_inside_public_publisher_utf16le(bytes, offset, utf16_len, allowed_publishers) {
                allowed_publisher_hits += 1;
            } else {
                username_leak_hits += 1;
                if samples.len() < max_samples {
                    samples.push(LeakMatch {
                        category: "username".to_owned(),
                        encoding: "utf16le",
                        offset,
                        snippet: extract_utf16le_context(bytes, offset, utf16_len),
                    });
                }
            }
        }
    }

    // 3. Host machine name (`COMPUTERNAME` / `HOSTNAME`).
    let mut computer_name_hits = 0usize;
    if let Some(computer_name) = env.computer_name.as_deref().map(str::trim).filter(|name| {
        name.len() >= MIN_IDENTITY_NEEDLE_LEN
            && name.is_ascii()
            && !allowed_publishers
                .iter()
                .any(|pub_id| pub_id.eq_ignore_ascii_case(name))
    }) {
        for offset in find_ascii_ci(bytes, computer_name.as_bytes()) {
            computer_name_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "computer_name".to_owned(),
                    encoding: "ascii",
                    offset,
                    snippet: extract_ascii_context(bytes, offset, computer_name.len()),
                });
            }
        }
        let utf16_len = computer_name.encode_utf16().count();
        for offset in find_utf16le_ci(bytes, computer_name) {
            computer_name_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "computer_name".to_owned(),
                    encoding: "utf16le",
                    offset,
                    snippet: extract_utf16le_context(bytes, offset, utf16_len),
                });
            }
        }
    }

    // 4. Generic Windows user home directory patterns (`:\Users\` and `:/Users/`).
    let mut generic_users_hits = 0usize;
    for needle in [r":\users\", ":/users/"] {
        for offset in find_ascii_ci(bytes, needle.as_bytes()) {
            generic_users_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "generic_users_path".to_owned(),
                    encoding: "ascii",
                    offset,
                    snippet: extract_ascii_context(bytes, offset, needle.len()),
                });
            }
        }
        let utf16_len = needle.encode_utf16().count();
        for offset in find_utf16le_ci(bytes, needle) {
            generic_users_hits += 1;
            if samples.len() < max_samples {
                samples.push(LeakMatch {
                    category: "generic_users_path".to_owned(),
                    encoding: "utf16le",
                    offset,
                    snippet: extract_utf16le_context(bytes, offset, utf16_len),
                });
            }
        }
    }

    FileAuditReport {
        path: path.to_path_buf(),
        size_bytes: bytes.len() as u64,
        sha256,
        host_path_hits,
        username_leak_hits,
        allowed_publisher_hits,
        computer_name_hits,
        generic_users_hits,
        samples,
        pe_hygiene,
    }
}

pub fn format_audit_failure(report: &FileAuditReport, policy: AuditPolicy) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "  - {}: host_paths={}, username_leaks={}, computer_name={}, generic_users={} (fail_on_generic={})",
        report.path.display(),
        report.host_path_hits,
        report.username_leak_hits,
        report.computer_name_hits,
        report.generic_users_hits,
        policy.fail_on_generic_users_path,
    ));
    if let Some(pe) = &report.pe_hygiene {
        if !pe.dynamic_crt_imports.is_empty() {
            lines.push(format!(
                "      dynamic MSVC CRT import(s) detected (expected +crt-static): {:?}",
                pe.dynamic_crt_imports
            ));
        }
        if !pe.non_bare_pdb_paths.is_empty() {
            lines.push(format!(
                "      non-bare CodeView PDB path(s) detected (expected /PDBALTPATH:%_PDB%): {:?}",
                pe.non_bare_pdb_paths
            ));
        }
    }
    for sample in &report.samples {
        if sample.category == "generic_users_path" && !policy.fail_on_generic_users_path {
            continue;
        }
        lines.push(format!(
            "      [{} / {} @ 0x{:x}] {}",
            sample.category, sample.encoding, sample.offset, sample.snippet
        ));
    }
    lines.join("\n")
}

#[cfg(windows)]
pub fn audit_pe_hygiene_bytes(bytes: &[u8], path: &Path) -> Result<PeHygieneReport, String> {
    let image = pelite::PeFile::from_bytes(bytes)
        .map_err(|error| format!("cannot parse PE image ({}): {error}", path.display()))?;

    let mut imported_dlls: Vec<String> = Vec::new();
    let mut dynamic_crt_imports: Vec<String> = Vec::new();
    match image.imports() {
        Ok(imports) => {
            for desc in imports {
                let dll_name = desc
                    .dll_name()
                    .map_err(|error| {
                        format!(
                            "cannot read PE import DLL name ({}): {error}",
                            path.display()
                        )
                    })?
                    .to_str()
                    .map_err(|error| {
                        format!(
                            "PE import DLL name is not valid UTF-8 ({}): {error}",
                            path.display()
                        )
                    })?
                    .to_owned();
                if is_dynamic_msvc_crt_dll(&dll_name) {
                    dynamic_crt_imports.push(dll_name.clone());
                }
                imported_dlls.push(dll_name);
            }
        }
        Err(pelite::Error::Null) => {}
        Err(error) => {
            return Err(format!(
                "cannot read PE import directory ({}): {error}",
                path.display()
            ));
        }
    }
    imported_dlls.sort();
    imported_dlls.dedup();
    dynamic_crt_imports.sort();
    dynamic_crt_imports.dedup();

    let mut pdb_paths: Vec<String> = Vec::new();
    let mut non_bare_pdb_paths: Vec<String> = Vec::new();
    match image.debug() {
        Ok(debug) => {
            for entry in debug {
                match entry.entry() {
                    Ok(pelite::pe::debug::Entry::CodeView(cv)) => {
                        let pdb = cv
                            .pdb_file_name()
                            .to_str()
                            .unwrap_or("<non-utf8>")
                            .to_owned();
                        if !is_bare_pdb_filename(&pdb) {
                            non_bare_pdb_paths.push(pdb.clone());
                        }
                        pdb_paths.push(pdb);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return Err(format!(
                            "cannot decode PE debug directory entry ({}): {error}",
                            path.display()
                        ));
                    }
                }
            }
        }
        Err(pelite::Error::Null) => {}
        Err(error) => {
            return Err(format!(
                "cannot read PE debug directory ({}): {error}",
                path.display()
            ));
        }
    }

    Ok(PeHygieneReport {
        imported_dlls,
        dynamic_crt_imports,
        pdb_paths,
        non_bare_pdb_paths,
    })
}

#[cfg(not(windows))]
pub fn audit_pe_hygiene_bytes(_bytes: &[u8], _path: &Path) -> Result<PeHygieneReport, String> {
    Err("PE hygiene auditing is supported on Windows only".to_owned())
}

fn is_dynamic_msvc_crt_dll(dll_name: &str) -> bool {
    let lower = dll_name.to_ascii_lowercase();
    lower.starts_with("vcruntime")
        || lower.starts_with("msvcp")
        || lower.starts_with("msvcr")
        || lower.starts_with("ucrtbase")
        || lower.starts_with("api-ms-win-crt-")
}

fn is_bare_pdb_filename(pdb: &str) -> bool {
    !pdb.is_empty() && !pdb.contains('\\') && !pdb.contains('/') && !pdb.contains(':')
}

fn collect_host_path_needles(env: &DistEnv) -> Vec<String> {
    let paths: [Option<&Path>; 11] = [
        env.user_profile.as_deref(),
        env.home.as_deref(),
        env.local_app_data.as_deref(),
        env.app_data.as_deref(),
        env.temp.as_deref(),
        env.tmp.as_deref(),
        env.cargo_home.as_deref(),
        env.rustup_home.as_deref(),
        env.rustc_sysroot.as_deref(),
        Some(env.repo_root.as_path()),
        Some(env.target_dir.as_path()),
    ];

    let mut seen_lower: BTreeSet<String> = BTreeSet::new();
    let mut needles: Vec<String> = Vec::new();
    for maybe_path in paths {
        let Some(path) = maybe_path else {
            continue;
        };
        for variant in path_variants(path) {
            let backslash = variant.replace('/', "\\");
            let slash = variant.replace('\\', "/");
            for form in [backslash, slash] {
                let lower = form.to_ascii_lowercase();
                if seen_lower.insert(lower) {
                    needles.push(form);
                }
            }
        }
    }
    needles
}

fn path_variants(path: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let stripped = strip_windows_verbatim_prefix(path);
    if let Some(norm) = normalize_remap_source(&stripped) {
        out.push(norm);
    }
    if let Ok(canon) = fs::canonicalize(path) {
        let canon_stripped = strip_windows_verbatim_prefix(&canon);
        if let Some(norm) = normalize_remap_source(&canon_stripped) {
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
    }
    out
}

fn normalize_remap_source(path: &Path) -> Option<String> {
    let raw = path.to_str()?.trim();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    // Reject bare Windows drive root like `C:` so we never remap an entire drive letter.
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return None;
    }
    Some(trimmed.to_owned())
}

fn env_path(key: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(key)?;
    if raw.is_empty() {
        return None;
    }
    Some(strip_windows_verbatim_prefix(Path::new(&raw)))
}

fn env_non_empty_string(key: &str) -> Option<String> {
    let val = std::env::var(key).ok()?;
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn detect_rustc_sysroot(root: &Path) -> Result<PathBuf, String> {
    let output = tool_command("rustc")
        .args(["--print", "sysroot"])
        .current_dir(root)
        .output()
        .map_err(|error| format!("cannot run `rustc --print sysroot`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`rustc --print sysroot` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "`rustc --print sysroot` returned non-UTF-8 output".to_owned())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("`rustc --print sysroot` returned an empty path".to_owned());
    }
    Ok(strip_windows_verbatim_prefix(Path::new(trimmed)))
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return Vec::new();
    }
    let first_lo = needle[0].to_ascii_lowercase();
    let first_hi = needle[0].to_ascii_uppercase();
    let last_start = haystack.len() - needle.len();
    let mut matches = Vec::new();
    let mut i = 0;
    while i <= last_start {
        let byte = haystack[i];
        if (byte == first_lo || byte == first_hi)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            matches.push(i);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    matches
}

fn find_utf16le_ci(haystack: &[u8], needle: &str) -> Vec<usize> {
    let units: Vec<u16> = needle.encode_utf16().collect();
    let byte_len = units.len() * 2;
    if units.is_empty() || haystack.len() < byte_len {
        return Vec::new();
    }
    let first_lo = fold_ascii_u16(units[0]);
    let last_start = haystack.len() - byte_len;
    let mut matches = Vec::new();
    let mut i = 0;
    while i <= last_start {
        let unit0 = u16::from_le_bytes([haystack[i], haystack[i + 1]]);
        if fold_ascii_u16(unit0) == first_lo {
            let mut all_match = true;
            for (k, &expected) in units.iter().enumerate().skip(1) {
                let off = i + k * 2;
                let actual = u16::from_le_bytes([haystack[off], haystack[off + 1]]);
                if fold_ascii_u16(actual) != fold_ascii_u16(expected) {
                    all_match = false;
                    break;
                }
            }
            if all_match {
                matches.push(i);
                i += byte_len;
                continue;
            }
        }
        i += 1;
    }
    matches
}

#[inline]
fn fold_ascii_u16(unit: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&unit) {
        unit + 32
    } else {
        unit
    }
}

fn is_inside_public_publisher_ascii(
    haystack: &[u8],
    match_offset: usize,
    match_len: usize,
    allowed_publishers: &[&str],
) -> bool {
    let needle = &haystack[match_offset..match_offset + match_len];
    for &pub_id in allowed_publishers {
        let pub_bytes = pub_id.as_bytes();
        if pub_bytes.len() < match_len {
            continue;
        }
        // Check every relative position where `needle` occurs inside `pub_id`.
        for rel in 0..=(pub_bytes.len() - match_len) {
            if pub_bytes[rel..rel + match_len].eq_ignore_ascii_case(needle) {
                if let Some(start) = match_offset.checked_sub(rel) {
                    let end = start + pub_bytes.len();
                    if end <= haystack.len() && haystack[start..end].eq_ignore_ascii_case(pub_bytes)
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_inside_public_publisher_utf16le(
    haystack: &[u8],
    match_offset: usize,
    match_units: usize,
    allowed_publishers: &[&str],
) -> bool {
    let match_bytes = match_units * 2;
    for &pub_id in allowed_publishers {
        let pub_units: Vec<u16> = pub_id.encode_utf16().collect();
        if pub_units.len() < match_units {
            continue;
        }
        for rel in 0..=(pub_units.len() - match_units) {
            let mut sub_eq = true;
            for k in 0..match_units {
                let off = match_offset + k * 2;
                let actual = u16::from_le_bytes([haystack[off], haystack[off + 1]]);
                if fold_ascii_u16(actual) != fold_ascii_u16(pub_units[rel + k]) {
                    sub_eq = false;
                    break;
                }
            }
            if !sub_eq {
                continue;
            }
            let rel_bytes = rel * 2;
            let pub_bytes = pub_units.len() * 2;
            if let Some(start) = match_offset.checked_sub(rel_bytes) {
                let end = start + pub_bytes;
                if end <= haystack.len() {
                    let mut full_eq = true;
                    for (k, &expected) in pub_units.iter().enumerate() {
                        let off = start + k * 2;
                        let actual = u16::from_le_bytes([haystack[off], haystack[off + 1]]);
                        if fold_ascii_u16(actual) != fold_ascii_u16(expected) {
                            full_eq = false;
                            break;
                        }
                    }
                    if full_eq && match_bytes <= pub_bytes {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn extract_ascii_context(bytes: &[u8], offset: usize, len: usize) -> String {
    let start = offset.saturating_sub(16);
    let end = (offset + len + 48).min(bytes.len());
    bytes[start..end]
        .iter()
        .map(|&b| {
            if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

fn extract_utf16le_context(bytes: &[u8], offset: usize, units: usize) -> String {
    let start = offset.saturating_sub(16 * 2);
    let end = (offset + (units + 32) * 2).min(bytes.len());
    let slice = &bytes[start..end];
    let mut out = String::new();
    let (pairs, _) = slice.as_chunks::<2>();
    for &[lo, hi] in pairs {
        let u = u16::from_le_bytes([lo, hi]);
        if (0x20..=0x7e).contains(&u) {
            out.push((u as u8) as char);
        } else {
            out.push('.');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_env() -> DistEnv {
        DistEnv {
            repo_root: PathBuf::from(r"D:\work\repo"),
            target_dir: PathBuf::from(r"D:\shared-target"),
            user_profile: Some(PathBuf::from(r"C:\Users\alice")),
            home: None,
            local_app_data: Some(PathBuf::from(r"C:\Users\alice\AppData\Local")),
            app_data: Some(PathBuf::from(r"C:\Users\alice\AppData\Roaming")),
            temp: Some(PathBuf::from(r"C:\Users\alice\AppData\Local\Temp")),
            tmp: Some(PathBuf::from(r"C:\Users\alice\AppData\Local\Temp")),
            cargo_home: Some(PathBuf::from(r"C:\Users\alice\.cargo")),
            rustup_home: Some(PathBuf::from(r"C:\Users\alice\.rustup")),
            rustc_sysroot: Some(PathBuf::from(
                r"C:\Users\alice\.rustup\toolchains\stable-x86_64-pc-windows-msvc",
            )),
            username: Some("alice".to_owned()),
            computer_name: Some("BUILD-BOX".to_owned()),
        }
    }

    #[test]
    fn root_cargo_toml_satisfies_dist_profile_contract() {
        let root = repo_root();
        validate_dist_profile(&root.join("Cargo.toml"))
            .expect("root Cargo.toml must define a valid [profile.dist]");
    }

    #[test]
    fn rejects_missing_or_weakened_dist_profile() {
        let temp = TempDir::new().unwrap();
        let manifest = temp.path().join("Cargo.toml");

        fs::write(&manifest, "[package]\nname = \"x\"\nversion = \"0.1.0\"\n").unwrap();
        assert!(validate_dist_profile(&manifest).is_err());

        fs::write(
            &manifest,
            "[profile.dist]\ninherits = \"dev\"\ndebug = false\nstrip = true\n",
        )
        .unwrap();
        assert!(validate_dist_profile(&manifest)
            .unwrap_err()
            .contains("inherits"));

        fs::write(
            &manifest,
            "[profile.dist]\ninherits = \"release\"\ndebug = true\nstrip = true\n",
        )
        .unwrap();
        assert!(validate_dist_profile(&manifest)
            .unwrap_err()
            .contains("debug"));

        fs::write(
            &manifest,
            "[profile.dist]\ninherits = \"release\"\ndebug = false\nstrip = false\n",
        )
        .unwrap();
        assert!(validate_dist_profile(&manifest)
            .unwrap_err()
            .contains("strip"));
    }

    #[test]
    fn remap_rules_are_ordered_general_to_specific_and_deduplicated() {
        let env = sample_env();
        let rules = build_remap_rules(&env);

        let pos = |needle: &str| {
            rules
                .iter()
                .position(|(from, _)| from == needle)
                .unwrap_or_else(|| panic!("missing remap rule for {needle}"))
        };

        assert!(pos(r"C:\Users\alice") < pos(r"C:\Users\alice\.cargo"));
        assert!(pos(r"C:\Users\alice") < pos(r"C:\Users\alice\.rustup"));
        assert!(
            pos(r"C:\Users\alice\.rustup")
                < pos(r"C:\Users\alice\.rustup\toolchains\stable-x86_64-pc-windows-msvc")
        );
        // TEMP and TMP had identical paths; deduplicated to a single rule.
        assert_eq!(
            rules
                .iter()
                .filter(|(from, _)| from == r"C:\Users\alice\AppData\Local\Temp")
                .count(),
            1
        );
        assert!(rules
            .iter()
            .any(|(from, to)| from == r"D:\work\repo" && *to == "/workspace"));
        assert!(rules
            .iter()
            .any(|(from, to)| from == r"D:\shared-target" && *to == "/target"));
    }

    #[test]
    fn encoded_rustflags_preserves_crt_static_and_pdbaltpath() {
        let env = sample_env();
        let flags = build_rustflags_list(&env, true);
        assert!(flags
            .windows(2)
            .any(|w| w == ["-C", "target-feature=+crt-static"]));
        assert!(flags
            .windows(2)
            .any(|w| w == ["-C", "link-arg=/PDBALTPATH:%_PDB%"]));
        assert!(flags
            .iter()
            .any(|f| f == r"--remap-path-prefix=C:\Users\alice\.cargo=/cargo"));

        let encoded = encode_rustflags(&flags).unwrap();
        let round_trip: Vec<&str> = encoded.split(ENCODED_RUSTFLAGS_SEP).collect();
        assert_eq!(round_trip.len(), flags.len());
    }

    #[test]
    fn strips_windows_verbatim_prefixes_and_resolves_target_dir() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\D:\work\repo")),
            PathBuf::from(r"D:\work\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );

        let root = Path::new(r"D:\work\repo");
        assert_eq!(
            resolve_cargo_target_dir(root, None).unwrap(),
            root.join("target")
        );
        assert_eq!(
            resolve_cargo_target_dir(root, Some(OsStr::new(r"D:\shared-target"))).unwrap(),
            PathBuf::from(r"D:\shared-target")
        );
        assert_eq!(
            resolve_cargo_target_dir(root, Some(OsStr::new("custom-target"))).unwrap(),
            root.join("custom-target")
        );
    }

    #[test]
    fn audit_bytes_detects_ascii_and_utf16le_leaks_while_allowing_public_publisher() {
        let mut env = sample_env();
        // Simulate a synthetic local username that is a prefix of a public publisher identifier.
        env.username = Some("examp".to_owned());
        env.user_profile = Some(PathBuf::from(r"C:\Users\examp"));
        env.cargo_home = Some(PathBuf::from(r"C:\Users\examp\.cargo"));

        // Clean buffer containing only the public publisher string in ASCII and UTF-16LE.
        let mut clean = b"Copyright (c) 2026 examplepub /cargo/registry/src/foo.rs".to_vec();
        for u in "Copyright (c) 2026 examplepub".encode_utf16() {
            clean.extend_from_slice(&u.to_le_bytes());
        }
        let report = audit_bytes_with_allowed_publishers(
            Path::new("clean.exe"),
            &clean,
            "0".repeat(64),
            &env,
            Some(PeHygieneReport {
                imported_dlls: vec!["KERNEL32.dll".to_owned()],
                dynamic_crt_imports: Vec::new(),
                pdb_paths: vec!["nomayeah.pdb".to_owned()],
                non_bare_pdb_paths: Vec::new(),
            }),
            &["examplepub"],
        );
        assert!(!report.has_failure(AuditPolicy::FIRST_PARTY_EXE));
        assert_eq!(report.host_path_hits, 0);
        assert_eq!(report.username_leak_hits, 0);
        assert_eq!(report.allowed_publisher_hits, 2);
        assert_eq!(report.computer_name_hits, 0);
        assert_eq!(report.generic_users_hits, 0);

        // Also verify default `audit_bytes` recognizes the canonical `nayuengin` publisher string.
        let mut prod_env = sample_env();
        prod_env.username = Some("engin".to_owned());
        let prod_report = audit_bytes(
            Path::new("prod.exe"),
            b"Copyright (c) 2026 nayuengin",
            "0".repeat(64),
            &prod_env,
            None,
        );
        assert_eq!(prod_report.username_leak_hits, 0);
        assert_eq!(prod_report.allowed_publisher_hits, 1);

        // Buffer with an unremapped UTF-16LE home path, standalone username, and computer name.
        let mut leaky = b"hello BUILD-BOX and examp-personal".to_vec();
        for u in r"C:\Users\examp\.cargo\registry".encode_utf16() {
            leaky.extend_from_slice(&u.to_le_bytes());
        }
        let bad_report = audit_bytes_with_allowed_publishers(
            Path::new("leaky.exe"),
            &leaky,
            "0".repeat(64),
            &env,
            None,
            &["examplepub"],
        );
        assert!(bad_report.has_failure(AuditPolicy::FIRST_PARTY_EXE));
        assert!(bad_report.host_path_hits >= 1);
        assert!(bad_report.username_leak_hits >= 2);
        assert_eq!(bad_report.computer_name_hits, 1);
        assert_eq!(bad_report.generic_users_hits, 1);
    }

    #[test]
    fn audit_policy_distinguishes_third_party_generic_users_from_first_party_exe() {
        let env = sample_env();
        let third_party = b"C:\\Users\\runneradmin\\.cargo\\registry\\src\\foo.rs";
        let report = audit_bytes(
            Path::new("nsis_tauri_utils.dll"),
            third_party,
            "0".repeat(64),
            &env,
            None,
        );
        assert_eq!(report.host_path_hits, 0);
        assert_eq!(report.username_leak_hits, 0);
        assert_eq!(report.generic_users_hits, 1);
        assert!(report.has_failure(AuditPolicy::FIRST_PARTY_EXE));
        assert!(!report.has_failure(AuditPolicy::BUNDLED_ARTIFACT));
    }

    #[test]
    fn pe_hygiene_helpers_catch_dynamic_crt_and_non_bare_pdb_paths() {
        assert!(is_dynamic_msvc_crt_dll("VCRUNTIME140.dll"));
        assert!(is_dynamic_msvc_crt_dll("ucrtbase.dll"));
        assert!(is_dynamic_msvc_crt_dll("api-ms-win-crt-runtime-l1-1-0.dll"));
        assert!(!is_dynamic_msvc_crt_dll("KERNEL32.dll"));
        assert!(!is_dynamic_msvc_crt_dll("USER32.dll"));

        assert!(is_bare_pdb_filename("nomayeah.pdb"));
        assert!(!is_bare_pdb_filename(
            r"D:\work\repo\target\dist\nomayeah.pdb"
        ));
        assert!(!is_bare_pdb_filename("/workspace/nomayeah.pdb"));
        assert!(!is_bare_pdb_filename(""));
    }
}
