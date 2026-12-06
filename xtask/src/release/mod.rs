//! Fail-closed local Windows release orchestrator (`cargo xtask release`) and release sub-modules
//! (`contract`, `relink_kit`, `collect`, `sync`), ported from `scripts/release-local.ps1`.

pub mod collect;
pub mod contract;
pub mod relink_kit;
pub mod sync;

use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::bundle::{self, PackagerContract};
use crate::dist_build::DIST_PROFILE;
use crate::installer_smoke::{self, SmokeOptions};
use crate::release::contract::{
    is_valid_version, parse_release_tag, validate_repo_slug, TagKind, APPROVED_RELEASE_REPOSITORY,
    EXPECTED_ASSET_COUNT, TAG_PREFIX,
};
use crate::release::sync::GhReleaseAssetApi;
use crate::{fs_safety, gh_command, lock, repo_root, tool_command, verify};

const USAGE: &str = "usage: cargo xtask release [--tag <tag>] [--repo <owner/repo>] \
[--validate-only] [--no-upload]";

/// Required repository visibility policy for public OSS releases on the approved repository.
const REQUIRED_REPO_VISIBILITY: &str = "PUBLIC";

/// External tools required on `PATH` before any release step runs (zero Python/Node/PowerShell).
const REQUIRED_COMMANDS: [&str; 5] = ["git", "gh", "cargo", "cargo-deny", "cargo-packager"];

/// Release output directories cleaned before building fresh artifacts.
const CLEANUP_OUTPUT_DIRS: [&str; 3] = [
    "target/dist/bundle",
    "release-assets",
    "installer-smoke-logs",
];

/// Maximum number of polling attempts for a freshly created GitHub Release draft to appear.
const DRAFT_WAIT_ATTEMPTS: usize = 10;
const DRAFT_WAIT_INTERVAL: Duration = Duration::from_secs(1);

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseOptions {
    pub tag: Option<String>,
    pub repo: Option<String>,
    pub validate_only: bool,
    pub no_upload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectReleaseContract {
    pub packager: PackagerContract,
    pub lock_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepository {
    pub name_with_owner: String,
    pub visibility: String,
    pub default_branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRelease {
    pub id: u64,
    pub draft: bool,
    pub tag_name: String,
}

#[derive(Debug, Deserialize)]
struct CargoLockFile {
    package: Option<Vec<CargoLockPackage>>,
}

#[derive(Debug, Deserialize)]
struct CargoLockPackage {
    name: String,
    version: String,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhRepoViewResponse {
    name_with_owner: Option<String>,
    visibility: Option<String>,
    default_branch_ref: Option<GhDefaultBranchRef>,
}

#[derive(Debug, Deserialize)]
struct GhDefaultBranchRef {
    name: Option<String>,
}

/// Abstracts all external side effects (OS, environment, git/gh, locks, builds, smoke, sync)
/// so the full fail-closed release pipeline can be deterministically unit-tested.
pub trait ReleaseHost {
    fn is_windows(&self) -> bool;
    fn env_var(&self, key: &str) -> Option<String>;
    fn is_command_available(&self, name: &str) -> bool;
    fn load_project_contract(&self, repo_root: &Path) -> Result<ProjectReleaseContract, String>;
    fn git_captured(&mut self, repo_root: &Path, args: &[&str]) -> Result<String, String>;
    fn git_checked(&mut self, repo_root: &Path, args: &[&str]) -> Result<(), String>;
    fn gh_captured(&mut self, repo_root: &Path, args: &[&str]) -> Result<String, String>;
    fn gh_checked(&mut self, repo_root: &Path, args: &[&str]) -> Result<(), String>;
    fn acquire_release_lock(&mut self, repo: &str, tag: &str) -> Result<Box<dyn Any>, String>;
    fn run_verify(&mut self) -> Result<(), String>;
    fn validate_windows_icons(&self, repo_root: &Path) -> Result<(), String>;
    fn remove_release_output(
        &mut self,
        repo_root: &Path,
        relative_path: &str,
    ) -> Result<(), String>;
    fn build_nsis_bundle(&mut self, repo_root: &Path, bundle_dir: &Path)
        -> Result<PathBuf, String>;
    fn build_relink_kit(
        &mut self,
        repo_root: &Path,
        source_ref: &str,
        output_dir: &Path,
    ) -> Result<PathBuf, String>;
    fn create_smoke_log_dir(&mut self, log_dir: &Path) -> Result<(), String>;
    fn find_single_nsis_installer(&self, nsis_dir: &Path) -> Result<PathBuf, String>;
    fn run_installer_smoke(&mut self, options: &SmokeOptions) -> Result<(), String>;
    fn collect_release_assets(
        &mut self,
        tag: &str,
        bundle_dir: &Path,
        output_dir: &Path,
        cargo_manifest: &Path,
    ) -> Result<Vec<PathBuf>, String>;
    fn validate_collected_assets(&self, output_dir: &Path) -> Result<Vec<PathBuf>, String>;
    fn sync_prepare(
        &mut self,
        repo: &str,
        tag: &str,
        release_id: u64,
        asset_dir: &Path,
    ) -> Result<(), String>;
    fn sync_verify(
        &mut self,
        repo: &str,
        tag: &str,
        release_id: u64,
        asset_dir: &Path,
    ) -> Result<(), String>;
    fn sleep(&mut self, duration: Duration);
}

#[derive(Debug, Default)]
pub struct SystemReleaseHost;

impl ReleaseHost for SystemReleaseHost {
    fn is_windows(&self) -> bool {
        cfg!(windows)
    }

    fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn is_command_available(&self, name: &str) -> bool {
        find_command_in_path(
            name,
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("PATHEXT").as_deref(),
        )
        .is_some()
    }

    fn load_project_contract(&self, repo_root: &Path) -> Result<ProjectReleaseContract, String> {
        load_project_contract_from_disk(repo_root)
    }

    fn git_captured(&mut self, repo_root: &Path, args: &[&str]) -> Result<String, String> {
        run_captured(tool_command("git"), "git", repo_root, args)
    }

    fn git_checked(&mut self, repo_root: &Path, args: &[&str]) -> Result<(), String> {
        run_checked(tool_command("git"), "git", repo_root, args)
    }

    fn gh_captured(&mut self, repo_root: &Path, args: &[&str]) -> Result<String, String> {
        run_captured(gh_command(), "gh", repo_root, args)
    }

    fn gh_checked(&mut self, repo_root: &Path, args: &[&str]) -> Result<(), String> {
        run_checked(gh_command(), "gh", repo_root, args)
    }

    fn acquire_release_lock(&mut self, repo: &str, tag: &str) -> Result<Box<dyn Any>, String> {
        let guard = lock::ProcessLock::acquire(
            &format!("release_{repo}"),
            &format!("local release for {tag}"),
        )?;
        Ok(Box::new(guard))
    }

    fn run_verify(&mut self) -> Result<(), String> {
        verify::run()
    }

    fn validate_windows_icons(&self, repo_root: &Path) -> Result<(), String> {
        assert_windows_icons(repo_root)
    }

    fn remove_release_output(
        &mut self,
        repo_root: &Path,
        relative_path: &str,
    ) -> Result<(), String> {
        remove_release_output(repo_root, relative_path)
    }

    fn build_nsis_bundle(
        &mut self,
        repo_root: &Path,
        bundle_dir: &Path,
    ) -> Result<PathBuf, String> {
        bundle::build_nsis_bundle(repo_root, bundle_dir)
    }

    fn build_relink_kit(
        &mut self,
        repo_root: &Path,
        source_ref: &str,
        output_dir: &Path,
    ) -> Result<PathBuf, String> {
        relink_kit::build_relink_kit(repo_root, source_ref, output_dir)
    }

    fn create_smoke_log_dir(&mut self, log_dir: &Path) -> Result<(), String> {
        fs_safety::validate_directory_parent(log_dir, "installer smoke logs")?;
        fs::create_dir_all(log_dir).map_err(|error| {
            format!(
                "cannot create installer smoke log directory ({}): {error}",
                log_dir.display()
            )
        })?;
        fs_safety::validate_directory(log_dir, "installer smoke logs")?;
        Ok(())
    }

    fn find_single_nsis_installer(&self, nsis_dir: &Path) -> Result<PathBuf, String> {
        find_single_file_with_suffix(nsis_dir, ".exe", "NSIS installer")
    }

    fn run_installer_smoke(&mut self, options: &SmokeOptions) -> Result<(), String> {
        installer_smoke::run_with_options(options)
    }

    fn collect_release_assets(
        &mut self,
        tag: &str,
        bundle_dir: &Path,
        output_dir: &Path,
        cargo_manifest: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        collect::collect_release_assets(tag, bundle_dir, output_dir, cargo_manifest)
    }

    fn validate_collected_assets(&self, output_dir: &Path) -> Result<Vec<PathBuf>, String> {
        validate_collected_release_assets(output_dir)
    }

    fn sync_prepare(
        &mut self,
        repo: &str,
        tag: &str,
        release_id: u64,
        asset_dir: &Path,
    ) -> Result<(), String> {
        let release_id_i64 = i64::try_from(release_id)
            .map_err(|_| format!("GitHub release id exceeds i64 range: {release_id}"))?;
        let mut api = GhReleaseAssetApi::new();
        sync::prepare_release_assets(repo, tag, asset_dir, &mut api, Some(release_id_i64))
    }

    fn sync_verify(
        &mut self,
        repo: &str,
        tag: &str,
        release_id: u64,
        asset_dir: &Path,
    ) -> Result<(), String> {
        let release_id_i64 = i64::try_from(release_id)
            .map_err(|_| format!("GitHub release id exceeds i64 range: {release_id}"))?;
        let mut api = GhReleaseAssetApi::new();
        sync::verify_release_assets(repo, tag, asset_dir, &mut api, Some(release_id_i64))
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let options = parse_args(args)?;
    let root = repo_root();
    let mut host = SystemReleaseHost;
    run_release(&mut host, &root, &options)
}

pub fn parse_args(args: &[&str]) -> Result<ReleaseOptions, String> {
    let mut options = ReleaseOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--tag" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --tag\n{USAGE}"))?;
                if value.trim().is_empty() {
                    return Err(format!("--tag must not be empty\n{USAGE}"));
                }
                options.tag = Some((*value).to_owned());
                index += 2;
            }
            "--repo" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --repo\n{USAGE}"))?;
                if value.trim().is_empty() {
                    return Err(format!("--repo must not be empty\n{USAGE}"));
                }
                options.repo = Some((*value).to_owned());
                index += 2;
            }
            "--validate-only" => {
                options.validate_only = true;
                index += 1;
            }
            "--no-upload" => {
                options.no_upload = true;
                index += 1;
            }
            "--prune-old-releases" => {
                return Err(
                    "--prune-old-releases is disabled for public releases: published GitHub Releases \
                     must be retained so recipients of older versions can always obtain the matching \
                     LGPL relink kit"
                        .to_owned(),
                );
            }
            "--help" | "-h" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(options)
}

/// Executes the complete fail-closed Windows local release pipeline in strict serial order.
pub fn run_release<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    options: &ReleaseOptions,
) -> Result<(), String> {
    if !host.is_windows() {
        return Err("local release builds are supported only on Windows".to_owned());
    }
    for command in REQUIRED_COMMANDS {
        if !host.is_command_available(command) {
            return Err(format!("required command is unavailable: {command}"));
        }
    }

    let project = host.load_project_contract(repo_root)?;
    let version =
        resolve_synchronized_version(&[&project.packager.version, &project.lock_version])?;
    let tag = resolve_stable_release_tag(&version, options.tag.as_deref())?;

    host.gh_checked(repo_root, &["auth", "status"])?;
    let target_repo = resolve_public_origin_repository(host, repo_root, options.repo.as_deref())?;
    let repo = target_repo.name_with_owner.clone();
    let default_branch = target_repo.default_branch.clone();

    let git_root_raw = host.git_captured(repo_root, &["rev-parse", "--show-toplevel"])?;
    assert_git_root_matches(repo_root, Path::new(git_root_raw.trim()))?;

    let status = host.git_captured(
        repo_root,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?;
    if !status.trim().is_empty() {
        return Err(format!(
            "release checkout must be clean before building:\n{}",
            status.trim_end()
        ));
    }

    let head_commit = host
        .git_captured(repo_root, &["rev-parse", "HEAD"])?
        .trim()
        .to_owned();
    let tag_commit_ref = format!("{tag}^{{commit}}");
    let tag_commit = host
        .git_captured(repo_root, &["rev-parse", &tag_commit_ref])?
        .trim()
        .to_owned();
    if !head_commit.eq_ignore_ascii_case(&tag_commit) {
        return Err(format!(
            "release tag {tag} does not point to HEAD ({head_commit} != {tag_commit})"
        ));
    }

    assert_remote_release_commit(host, repo_root, &tag, &head_commit, &default_branch)?;

    let existing_release = get_github_release_for_tag(host, repo_root, &repo, &tag)?;
    if existing_release
        .as_ref()
        .is_some_and(|release| !release.draft)
    {
        return Err(format!(
            "refusing to rebuild an already-published GitHub Release: {tag}"
        ));
    }

    let _release_lock = host.acquire_release_lock(&repo, &tag)?;

    println!("Preflight OK: repo={repo} tag={tag} commit={head_commit} version={version}");
    if options.validate_only {
        println!("Validation completed; no build or publication was performed.");
        return Ok(());
    }

    host.run_verify()?;
    host.validate_windows_icons(repo_root)?;

    for relative_target in CLEANUP_OUTPUT_DIRS {
        host.remove_release_output(repo_root, relative_target)?;
    }

    let bundle_dir = repo_root.join("target").join(DIST_PROFILE).join("bundle");
    host.build_nsis_bundle(repo_root, &bundle_dir)?;
    host.build_relink_kit(repo_root, &tag, &bundle_dir.join("relink-kit"))?;

    let smoke_logs_dir = repo_root.join("installer-smoke-logs");
    host.create_smoke_log_dir(&smoke_logs_dir)?;
    let nsis_installer = host.find_single_nsis_installer(&bundle_dir.join("nsis"))?;
    host.run_installer_smoke(&SmokeOptions {
        installer_path: nsis_installer,
        expected_version: version.clone(),
        product_name: project.packager.product_name.clone(),
        main_binary_name: project.packager.main_binary_name.clone(),
        mcp_binary_name: project
            .packager
            .companion_binaries
            .first()
            .cloned()
            .unwrap_or_else(|| bundle::MCP_BINARY_NAME.to_owned()),
        log_path: smoke_logs_dir.join("nsis-smoke.log"),
    })?;

    let release_assets_dir = repo_root.join("release-assets");
    let cargo_manifest = repo_root.join("Cargo.toml");
    host.collect_release_assets(&tag, &bundle_dir, &release_assets_dir, &cargo_manifest)?;
    let assets = host.validate_collected_assets(&release_assets_dir)?;

    if options.no_upload {
        println!(
            "Local release gates passed. Assets are ready in {}",
            release_assets_dir.display()
        );
        return Ok(());
    }

    publish_github_release_assets(
        host,
        repo_root,
        &repo,
        &tag,
        &version,
        &project.packager.product_name,
        &release_assets_dir,
        &assets,
    )?;

    println!("Release completed: https://github.com/{repo}/releases/tag/{tag}");
    Ok(())
}

/// Ensures every version source agrees on one identical version string.
pub fn resolve_synchronized_version(versions: &[&str]) -> Result<String, String> {
    if versions.is_empty() {
        return Err("no project versions provided".to_owned());
    }
    let first = versions[0].trim();
    if first.is_empty() || versions.iter().any(|value| value.trim() != first) {
        return Err(format!(
            "release versions are not synchronized: Cargo.toml/Cargo.lock={}",
            versions.join("/")
        ));
    }
    Ok(first.to_owned())
}

/// Validates that the project version is a stable `X.Y.Z` release (rejecting prereleases),
/// defaults the tag to `v<version>`, and checks exact tag/version match.
pub fn resolve_stable_release_tag(version: &str, tag: Option<&str>) -> Result<String, String> {
    if !is_valid_version(version, TagKind::Stable) {
        return Err(format!(
            "prerelease or unsupported project versions are not supported by the stable release pipeline: {version}"
        ));
    }
    let resolved_tag = match tag.map(str::trim).filter(|value| !value.is_empty()) {
        Some(explicit) => explicit.to_owned(),
        None => format!("{TAG_PREFIX}{version}"),
    };
    let tag_version = parse_release_tag(&resolved_tag, TagKind::Stable)
        .map_err(|_| format!("unsupported release tag format: {resolved_tag}"))?;
    if tag_version != version {
        return Err(format!(
            "release tag version '{tag_version}' does not match project version '{version}'"
        ));
    }
    Ok(resolved_tag)
}

/// Loads and validates `Cargo.toml` packager metadata and the synchronized `Cargo.lock` entry.
pub fn load_project_contract_from_disk(repo_root: &Path) -> Result<ProjectReleaseContract, String> {
    let manifest_path = repo_root.join("Cargo.toml");
    let packager = bundle::validate_packager_manifest(repo_root, &manifest_path)?;

    let lock_path = repo_root.join("Cargo.lock");
    fs_safety::validate_regular_file(&lock_path, "Cargo.lock", true)?;
    let lock_contents = fs::read_to_string(&lock_path)
        .map_err(|error| format!("cannot read Cargo.lock ({}): {error}", lock_path.display()))?;
    let lock_file: CargoLockFile = toml::from_str(&lock_contents)
        .map_err(|error| format!("cannot parse Cargo.lock ({}): {error}", lock_path.display()))?;

    let packages = lock_file.package.unwrap_or_default();
    let matching: Vec<&CargoLockPackage> = packages
        .iter()
        .filter(|pkg| pkg.name == packager.package_name && pkg.source.is_none())
        .collect();
    if matching.len() != 1 {
        return Err(format!(
            "Cargo.lock must contain exactly one local package entry for `{}`, found {}",
            packager.package_name,
            matching.len()
        ));
    }

    Ok(ProjectReleaseContract {
        packager,
        lock_version: matching[0].version.trim().to_owned(),
    })
}

/// Resolves `origin` via `gh repo view <origin_url>` (defeating `GH_REPO` redirection), verifies
/// any explicit `--repo` matches `origin`, restricts publication strictly to the approved public
/// repository (`nayuengin/noma-yeah` with `PUBLIC` visibility) and non-empty default branch, and
/// rejects any conflicting `GH_REPO` environment override.
pub fn resolve_public_origin_repository<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    requested_repo: Option<&str>,
) -> Result<GitHubRepository, String> {
    let requested = requested_repo
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let origin_url = host
        .git_captured(repo_root, &["remote", "get-url", "origin"])?
        .trim()
        .to_owned();
    if origin_url.is_empty() {
        return Err("git remote `origin` URL is empty".to_owned());
    }

    let origin_json = host.gh_captured(
        repo_root,
        &[
            "repo",
            "view",
            &origin_url,
            "--json",
            "nameWithOwner,visibility,defaultBranchRef",
        ],
    )?;
    let origin_repo = parse_github_repository(&origin_json)?;

    let target_slug = requested.unwrap_or(&origin_repo.name_with_owner);
    validate_repo_slug(target_slug)?;

    let target_repo = if let Some(explicit) = requested {
        let target_json = host.gh_captured(
            repo_root,
            &[
                "repo",
                "view",
                explicit,
                "--json",
                "nameWithOwner,visibility,defaultBranchRef",
            ],
        )?;
        parse_github_repository(&target_json)?
    } else {
        origin_repo.clone()
    };

    if !target_repo
        .name_with_owner
        .eq_ignore_ascii_case(&origin_repo.name_with_owner)
    {
        return Err(format!(
            "release repository must match git origin: target={} origin={}",
            target_repo.name_with_owner, origin_repo.name_with_owner
        ));
    }
    if !origin_repo
        .name_with_owner
        .eq_ignore_ascii_case(APPROVED_RELEASE_REPOSITORY)
        || !target_repo
            .name_with_owner
            .eq_ignore_ascii_case(APPROVED_RELEASE_REPOSITORY)
    {
        return Err(format!(
            "releases are restricted to approved repository {APPROVED_RELEASE_REPOSITORY}: got {}",
            target_repo.name_with_owner
        ));
    }
    if origin_repo.visibility != REQUIRED_REPO_VISIBILITY {
        return Err(format!(
            "releases are restricted to {REQUIRED_REPO_VISIBILITY} repositories: {} is {}",
            origin_repo.name_with_owner, origin_repo.visibility
        ));
    }
    if target_repo.visibility != REQUIRED_REPO_VISIBILITY {
        return Err(format!(
            "releases are restricted to {REQUIRED_REPO_VISIBILITY} repositories: {} is {}",
            target_repo.name_with_owner, target_repo.visibility
        ));
    }
    if target_repo.default_branch.trim().is_empty() {
        return Err(format!(
            "GitHub repository has no default branch: {}",
            target_repo.name_with_owner
        ));
    }

    if let Some(env_repo) = host.env_var("GH_REPO") {
        let trimmed = env_repo.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(&origin_repo.name_with_owner) {
            return Err(format!(
                "refusing to run with GH_REPO environment override: GH_REPO={trimmed} origin={}",
                origin_repo.name_with_owner
            ));
        }
    }

    Ok(target_repo)
}

/// Verifies that `origin` has `refs/tags/<tag>` resolving to `head_commit` (preferring peeled
/// annotated tags `^{}`) and that `head_commit` is an ancestor of `origin/<default_branch>`.
pub fn assert_remote_release_commit<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    tag: &str,
    head_commit: &str,
    default_branch: &str,
) -> Result<(), String> {
    let direct_ref = format!("refs/tags/{tag}");
    let peeled_ref = format!("refs/tags/{tag}^{{}}");
    let output = host.git_captured(
        repo_root,
        &[
            "ls-remote",
            "--exit-code",
            "origin",
            &direct_ref,
            &peeled_ref,
        ],
    )?;

    let mut refs: BTreeMap<String, String> = BTreeMap::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(sha), Some(reference), None) = (parts.next(), parts.next(), parts.next()) {
            if is_git_commit_sha(sha) && reference.starts_with("refs/tags/") {
                refs.insert(reference.to_owned(), sha.to_ascii_lowercase());
            }
        }
    }

    let remote_commit = refs.get(&peeled_ref).or_else(|| refs.get(&direct_ref));
    let expected_head = head_commit.trim().to_ascii_lowercase();
    if remote_commit.map(String::as_str) != Some(expected_head.as_str()) {
        let actual = remote_commit.map(String::as_str).unwrap_or("");
        return Err(format!(
            "origin tag {tag} does not resolve to HEAD: remote={actual} local={head_commit}"
        ));
    }

    host.git_checked(repo_root, &["fetch", "--no-tags", "origin", default_branch])?;
    host.git_captured(
        repo_root,
        &["merge-base", "--is-ancestor", head_commit, "FETCH_HEAD"],
    )
    .map_err(|_| {
        format!("release commit is not reachable from origin/{default_branch}: {head_commit}")
    })?;
    Ok(())
}

/// Queries all paginated releases for `repo` and returns the unique entry matching `tag` exactly.
pub fn get_github_release_for_tag<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    repo: &str,
    tag: &str,
) -> Result<Option<GitHubRelease>, String> {
    let endpoint = format!("repos/{repo}/releases?per_page=100");
    let raw = host.gh_captured(repo_root, &["api", "--paginate", "--slurp", &endpoint])?;
    parse_release_for_tag_pages(&raw, tag)
}

fn wait_github_release_for_tag<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    repo: &str,
    tag: &str,
    attempts: usize,
) -> Result<Option<GitHubRelease>, String> {
    for attempt in 1..=attempts {
        if let Some(release) = get_github_release_for_tag(host, repo_root, repo, tag)? {
            return Ok(Some(release));
        }
        if attempt < attempts {
            host.sleep(DRAFT_WAIT_INTERVAL);
        }
    }
    Ok(None)
}

/// Creates/reuses a draft GitHub Release, prepares remote assets, uploads with `--clobber`,
/// strictly verifies remote sizes and SHA-256 digests, and publishes (`--draft=false`) strictly
/// last. Previously published releases are never deleted so recipients of older versions can
/// always obtain the matching LGPL relink kit.
#[allow(clippy::too_many_arguments)]
pub fn publish_github_release_assets<H: ReleaseHost>(
    host: &mut H,
    repo_root: &Path,
    repo: &str,
    tag: &str,
    version: &str,
    product_name: &str,
    asset_dir: &Path,
    assets: &[PathBuf],
) -> Result<(), String> {
    let mut release = get_github_release_for_tag(host, repo_root, repo, tag)?;
    if release.as_ref().is_some_and(|existing| !existing.draft) {
        return Err(format!(
            "refusing to modify an already-published GitHub Release: {tag}"
        ));
    }
    if release.is_none() {
        let title = format!("{product_name} v{version}");
        host.gh_checked(
            repo_root,
            &[
                "release",
                "create",
                tag,
                "--repo",
                repo,
                "--verify-tag",
                "--draft",
                "--generate-notes",
                "--title",
                &title,
            ],
        )?;
        release = wait_github_release_for_tag(host, repo_root, repo, tag, DRAFT_WAIT_ATTEMPTS)?;
        if !release.as_ref().is_some_and(|created| created.draft) {
            return Err(format!(
                "new GitHub Release was not returned as a draft: {tag}"
            ));
        }
    }

    let release_id = release.expect("checked above").id;
    host.sync_prepare(repo, tag, release_id, asset_dir)?;

    let mut asset_strings: Vec<String> = Vec::with_capacity(assets.len());
    for asset in assets {
        let text = asset
            .to_str()
            .ok_or_else(|| format!("release asset path is not valid UTF-8: {}", asset.display()))?;
        asset_strings.push(text.to_owned());
    }
    let mut upload_args: Vec<&str> = Vec::with_capacity(asset_strings.len() + 6);
    upload_args.extend(["release", "upload", tag]);
    for asset in &asset_strings {
        upload_args.push(asset.as_str());
    }
    upload_args.extend(["--clobber", "--repo", repo]);
    host.gh_checked(repo_root, &upload_args)?;

    host.sync_verify(repo, tag, release_id, asset_dir)?;

    host.gh_checked(
        repo_root,
        &["release", "edit", tag, "--repo", repo, "--draft=false"],
    )?;
    Ok(())
}

/// Pure-Rust validation of Windows icon assets (`assets/icons/{source.png,128x128.png,icon.ico}`):
/// rejects symlinks/reparse points, empty files, malformed headers, wrong PNG dimensions, or
/// truncated ICO directories without requiring any external image tool.
pub fn assert_windows_icons(repo_root: &Path) -> Result<(), String> {
    let icons_dir = repo_root.join("assets").join("icons");
    fs_safety::validate_directory(&icons_dir, "Windows icons directory")?;

    let source_png = icons_dir.join("source.png");
    let (src_w, src_h) = validate_png_file(&source_png, "source icon PNG")?;
    if src_w == 0 || src_h == 0 {
        return Err(format!(
            "source icon PNG has zero dimensions ({src_w}x{src_h}): {}",
            source_png.display()
        ));
    }

    let png_128 = icons_dir.join("128x128.png");
    let (w, h) = validate_png_file(&png_128, "128x128 icon PNG")?;
    if w != 128 || h != 128 {
        return Err(format!(
            "128x128.png must be 128x128 px, found {w}x{h}: {}",
            png_128.display()
        ));
    }

    let icon_ico = icons_dir.join("icon.ico");
    validate_ico_file(&icon_ico, "Windows icon ICO")?;
    Ok(())
}

fn validate_png_file(path: &Path, context: &str) -> Result<(u32, u32), String> {
    fs_safety::validate_regular_file(path, context, true)?;
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read {context} ({}): {error}", path.display()))?;
    if bytes.len() < 24 {
        return Err(format!(
            "{context} is too short to be a valid PNG: {}",
            path.display()
        ));
    }
    if bytes[0..8] != PNG_MAGIC {
        return Err(format!(
            "{context} has invalid PNG signature: {}",
            path.display()
        ));
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return Err(format!(
            "{context} has invalid PNG IHDR chunk: {}",
            path.display()
        ));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

fn validate_ico_file(path: &Path, context: &str) -> Result<u16, String> {
    fs_safety::validate_regular_file(path, context, true)?;
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read {context} ({}): {error}", path.display()))?;
    if bytes.len() < 6 {
        return Err(format!(
            "{context} is too short to be a valid ICO: {}",
            path.display()
        ));
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let image_type = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]);
    if reserved != 0 || image_type != 1 || count == 0 {
        return Err(format!(
            "{context} has invalid ICO header (reserved={reserved}, type={image_type}, count={count}): {}",
            path.display()
        ));
    }
    let directory_end = 6usize
        .checked_add(usize::from(count) * 16)
        .ok_or_else(|| format!("{context} ICO directory size overflow"))?;
    if bytes.len() < directory_end {
        return Err(format!(
            "{context} is truncated inside ICO directory: {}",
            path.display()
        ));
    }
    for index in 0..usize::from(count) {
        let entry = &bytes[6 + index * 16..6 + (index + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(size).ok_or_else(|| {
            format!(
                "{context} ICO entry {index} offset/size overflow: {}",
                path.display()
            )
        })?;
        if size == 0 || offset < directory_end || end > bytes.len() {
            return Err(format!(
                "{context} ICO entry {index} is out of bounds (offset={offset}, size={size}, file_len={}): {}",
                bytes.len(),
                path.display()
            ));
        }
    }
    Ok(count)
}

/// Safely removes a release output directory strictly inside `repo_root` after checking for
/// path escape and symlinks/reparse points.
pub fn remove_release_output(repo_root: &Path, relative_path: &str) -> Result<(), String> {
    let rel = Path::new(relative_path);
    if relative_path.trim().is_empty() || rel.is_absolute() {
        return Err(format!(
            "refusing to remove non-relative path: {relative_path}"
        ));
    }
    if rel.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(format!(
            "refusing to remove path outside repository: {relative_path}"
        ));
    }

    let abs_root = std::path::absolute(repo_root).map_err(|error| {
        format!(
            "cannot resolve repository root ({}): {error}",
            repo_root.display()
        )
    })?;
    let target = std::path::absolute(abs_root.join(rel)).map_err(|error| {
        format!("cannot resolve release output path ({relative_path}): {error}")
    })?;

    let norm_root = normalize_lexical_path(&abs_root);
    let norm_target = normalize_lexical_path(&target);
    let root_prefix = format!("{norm_root}/");
    if !norm_target.starts_with(&root_prefix) {
        return Err(format!(
            "refusing to remove path outside repository: {}",
            target.display()
        ));
    }

    fs_safety::remove_dir_if_exists(&target, &format!("release output `{relative_path}`"))?;
    match fs::symlink_metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(format!(
            "release output still exists after cleanup: {}",
            target.display()
        )),
        Err(error) => Err(format!(
            "cannot verify release output cleanup ({}): {error}",
            target.display()
        )),
    }
}

fn find_single_file_with_suffix(
    directory: &Path,
    suffix: &str,
    description: &str,
) -> Result<PathBuf, String> {
    fs_safety::validate_tree(directory, description)?;
    let mut matches: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(directory).map_err(|error| {
        format!(
            "cannot read {description} directory ({}): {error}",
            directory.display()
        )
    })?;
    for entry_result in entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot inspect {description} entry ({}): {error}",
                directory.display()
            )
        })?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(suffix))
        {
            matches.push(path);
        }
    }
    matches.sort();
    if matches.len() != 1 {
        return Err(format!(
            "expected exactly one {description}, found {}",
            matches.len()
        ));
    }
    let file = matches.remove(0);
    fs_safety::validate_regular_file(&file, description, true)?;
    Ok(file)
}

fn validate_collected_release_assets(output_dir: &Path) -> Result<Vec<PathBuf>, String> {
    fs_safety::validate_tree(output_dir, "release-assets")?;
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let dir_entries = fs::read_dir(output_dir).map_err(|error| {
        format!(
            "cannot read release-assets directory ({}): {error}",
            output_dir.display()
        )
    })?;
    for entry_result in dir_entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot inspect release-assets entry ({}): {error}",
                output_dir.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            format!(
                "release asset has non-UTF-8 file name under {}",
                output_dir.display()
            )
        })?;
        entries.push((name, entry.path()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    if entries.len() != EXPECTED_ASSET_COUNT {
        return Err(format!(
            "release-assets must contain exactly {EXPECTED_ASSET_COUNT} non-empty files, found {}",
            entries.len()
        ));
    }

    let mut files: Vec<PathBuf> = Vec::with_capacity(entries.len());
    for (_, path) in entries {
        fs_safety::validate_regular_file(&path, "release asset", true)?;
        files.push(path);
    }
    Ok(files)
}

fn parse_github_repository(json: &str) -> Result<GitHubRepository, String> {
    let parsed: GhRepoViewResponse = serde_json::from_str(json)
        .map_err(|error| format!("GitHub repository response is invalid JSON: {error}"))?;
    let name_with_owner = parsed
        .name_with_owner
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "GitHub repository response is missing nameWithOwner".to_owned())?
        .to_owned();
    let visibility = parsed
        .visibility
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "GitHub repository response is missing visibility".to_owned())?
        .to_owned();
    let default_branch = parsed
        .default_branch_ref
        .and_then(|branch| branch.name)
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok(GitHubRepository {
        name_with_owner,
        visibility,
        default_branch,
    })
}

fn parse_release_for_tag_pages(json: &str, tag: &str) -> Result<Option<GitHubRelease>, String> {
    let parsed: Value = serde_json::from_str(json)
        .map_err(|error| format!("GitHub releases response is invalid JSON: {error}"))?;
    let pages = parsed
        .as_array()
        .ok_or_else(|| "GitHub releases response has invalid page structure".to_owned())?;

    let mut matches: Vec<&serde_json::Map<String, Value>> = Vec::new();
    for page in pages {
        let items = page
            .as_array()
            .ok_or_else(|| "GitHub releases response has invalid page structure".to_owned())?;
        for item in items {
            let obj = item
                .as_object()
                .ok_or_else(|| "GitHub releases response contains invalid item".to_owned())?;
            if obj.get("tag_name").and_then(Value::as_str) == Some(tag) {
                matches.push(obj);
            }
        }
    }

    if matches.len() > 1 {
        return Err(format!("GitHub returned multiple releases for tag {tag}"));
    }
    let Some(release) = matches.first() else {
        return Ok(None);
    };
    let id = release
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("GitHub release for {tag} has no numeric database id"))?;
    let draft = release
        .get("draft")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("GitHub release for {tag} has invalid state"))?;
    if id == 0 {
        return Err(format!("GitHub release for {tag} has invalid state"));
    }
    Ok(Some(GitHubRelease {
        id,
        draft,
        tag_name: tag.to_owned(),
    }))
}

fn assert_git_root_matches(repo_root: &Path, git_root: &Path) -> Result<(), String> {
    let abs_repo = std::path::absolute(repo_root).map_err(|error| {
        format!(
            "cannot resolve repository root ({}): {error}",
            repo_root.display()
        )
    })?;
    let abs_git = std::path::absolute(git_root)
        .map_err(|error| format!("cannot resolve git root ({}): {error}", git_root.display()))?;
    if normalize_lexical_path(&abs_repo) != normalize_lexical_path(&abs_git) {
        return Err(format!(
            "repository root does not match git root: repo={} git={}",
            repo_root.display(),
            git_root.display()
        ));
    }
    Ok(())
}

fn normalize_lexical_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let unified = stripped.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

fn is_git_commit_sha(value: &str) -> bool {
    (40..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn find_command_in_path(
    name: &str,
    path_var: Option<&OsStr>,
    pathext_var: Option<&OsStr>,
) -> Option<PathBuf> {
    let path_var = path_var?;
    let extensions: Vec<String> = if cfg!(windows) {
        pathext_var
            .and_then(|value| value.to_str())
            .map(|value| {
                value
                    .split(';')
                    .map(str::trim)
                    .filter(|ext| !ext.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .filter(|list: &Vec<String>| !list.is_empty())
            .unwrap_or_else(|| {
                vec![
                    ".COM".to_owned(),
                    ".EXE".to_owned(),
                    ".BAT".to_owned(),
                    ".CMD".to_owned(),
                ]
            })
    } else {
        Vec::new()
    };

    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(name);
        if fs::metadata(&direct).is_ok_and(|meta| meta.is_file()) {
            return Some(direct);
        }
        if cfg!(windows) {
            for ext in &extensions {
                let with_ext = dir.join(format!("{name}{ext}"));
                if fs::metadata(&with_ext).is_ok_and(|meta| meta.is_file()) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn run_checked(
    mut command: std::process::Command,
    program: &str,
    cwd: &Path,
    args: &[&str],
) -> Result<(), String> {
    let status = command
        .args(args)
        .current_dir(cwd)
        .status()
        .map_err(|error| format!("cannot start `{program}`: {error}"))?;
    if !status.success() {
        return Err(format!(
            "command failed ({status}): {program} {}",
            args.join(" ")
        ));
    }
    Ok(())
}

fn run_captured(
    mut command: std::process::Command,
    program: &str,
    cwd: &Path,
    args: &[&str],
) -> Result<String, String> {
    let output = command
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("cannot start `{program}`: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "command failed ({}): {program} {}\n{detail}",
            output.status,
            args.join(" ")
        ));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|error| format!("`{program}` output was not valid UTF-8: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::{bundle, repo_root};

    fn read_repo_file(root: &Path, relative: &str) -> String {
        fs::read_to_string(root.join(relative))
            .unwrap_or_else(|error| panic!("failed reading {relative}: {error}"))
    }

    // --- Revived from pre-PR-#154 `src/test/release-contract.test.ts` ---

    #[test]
    fn lgpl_notices_and_gnu_license_texts_are_complete() {
        let root = repo_root();
        let notices = read_repo_file(&root, "THIRD_PARTY_NOTICES.md");
        let relink = read_repo_file(&root, "docs/WINDOWS_RELINK.md");

        for needle in [
            "LAME 3.100",
            "LGPL-2.0-or-later",
            "LGPL-2.1-or-later",
            "mp3lame-encoder",
            "LGPL-3.0-only",
            "flacenc",
            "claxon",
            "rmcp",
            "Apache-2.0",
        ] {
            assert!(
                notices.contains(needle),
                "THIRD_PARTY_NOTICES.md must contain {needle:?}"
            );
        }

        for needle in [
            "mp3lame-sys-0.1.11",
            "relink-workspace",
            "cargo build --release --locked",
            "SHA256SUMS.txt",
            "Get-FileHash",
            "cargo xtask relink-kit --verify",
        ] {
            assert!(
                relink.contains(needle),
                "docs/WINDOWS_RELINK.md must contain {needle:?}"
            );
        }

        for forbidden in [
            "Node.js",
            "pnpm",
            "Python",
            "src-tauri",
            "tauri build",
            "MSI",
        ] {
            assert!(
                !relink.contains(forbidden),
                "docs/WINDOWS_RELINK.md must not reference retired tooling `{forbidden}`"
            );
        }

        assert!(read_repo_file(&root, "licenses/GNU-LGPL-2.0.txt")
            .contains("GNU LIBRARY GENERAL PUBLIC LICENSE"));
        assert!(
            read_repo_file(&root, "licenses/GNU-LGPL-2.1.txt")
                .contains("GNU LESSER GENERAL PUBLIC LICENSE")
                && read_repo_file(&root, "licenses/GNU-LGPL-2.1.txt")
                    .contains("Version 2.1, February 1999")
        );
        assert!(read_repo_file(&root, "licenses/GNU-LGPL-3.0.txt")
            .contains("GNU LESSER GENERAL PUBLIC LICENSE"));
        assert!(read_repo_file(&root, "licenses/GNU-GPL-3.0.txt")
            .contains("GNU GENERAL PUBLIC LICENSE"));
    }

    #[test]
    fn packager_metadata_ships_all_legal_resources() {
        let root = repo_root();
        let contract = bundle::validate_packager_manifest(&root, &root.join("Cargo.toml"))
            .expect("root Cargo.toml must satisfy packager and legal resource contract");
        assert_eq!(contract.product_name, "NomaYeah");
        assert_eq!(contract.main_binary_name, bundle::MAIN_BINARY_NAME);

        for (src, target) in bundle::REQUIRED_LEGAL_RESOURCES {
            let path = root.join(src);
            assert!(
                path.is_file(),
                "missing legal resource {src} (mapped to {target})"
            );
            assert!(
                fs::metadata(&path).unwrap().len() > 0,
                "legal resource {src} must not be empty"
            );
        }

        let readme = read_repo_file(&root, "README.md");
        let readme_en = read_repo_file(&root, "README.en.md");
        let agents = read_repo_file(&root, "AGENTS.md");
        let claude = root
            .join("CLAUDE.md")
            .is_file()
            .then(|| read_repo_file(&root, "CLAUDE.md"));
        let cargo = read_repo_file(&root, "Cargo.toml");
        let deny = read_repo_file(&root, "deny.toml");
        let relink = read_repo_file(&root, "docs/WINDOWS_RELINK.md");
        let troubleshooting = read_repo_file(&root, "docs/TROUBLESHOOTING.md");

        for (label, doc) in [("README.md", &readme), ("README.en.md", &readme_en)] {
            assert!(
                doc.contains("https://github.com/nayuengin/noma-yeah/releases"),
                "{label} must link to the public GitHub Releases page"
            );
            assert!(
                doc.contains("v<version>-lgpl-relink-kit.zip"),
                "{label} must document the v<version>-lgpl-relink-kit.zip asset name"
            );
        }
        assert!(
            relink.contains("vX.Y.Z-lgpl-relink-kit.zip"),
            "docs/WINDOWS_RELINK.md must document the vX.Y.Z-lgpl-relink-kit.zip filename"
        );
        assert!(
            troubleshooting.contains("cargo xtask release --tag vX.Y.Z --validate-only"),
            "docs/TROUBLESHOOTING.md must document the vX.Y.Z release tag format"
        );

        let mut checked_docs: Vec<(&str, &str)> = vec![
            ("README.md", &readme),
            ("README.en.md", &readme_en),
            ("AGENTS.md", &agents),
            ("Cargo.toml", &cargo),
            ("deny.toml", &deny),
            ("docs/WINDOWS_RELINK.md", &relink),
            ("docs/TROUBLESHOOTING.md", &troubleshooting),
        ];
        if let Some(ref claude_doc) = claude {
            checked_docs.push(("CLAUDE.md", claude_doc));
        }

        for (label, text) in checked_docs {
            for forbidden in [
                "PRIVATE GitHub Release",
                "PRIVATE Release",
                "wav-silence-normalizer-v",
                "--prune-old-releases",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "{label} must not contain stale private/legacy release text `{forbidden}`"
                );
            }
        }
    }

    fn validate_workflow_security(name: &str, content: &str) -> Result<(), String> {
        let lines: Vec<&str> = content.lines().collect();
        let mut uses_count = 0usize;
        let mut checkout_count = 0usize;

        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(after_uses) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            {
                let spec = after_uses.split('#').next().unwrap_or("").trim();
                if let Some(local_action) = spec.strip_prefix("./.github/actions/") {
                    if local_action.is_empty()
                        || local_action.contains("..")
                        || local_action.contains('@')
                    {
                        return Err(format!(
                            "{name}:{}: invalid local composite action reference `{spec}`",
                            idx + 1
                        ));
                    }
                    continue;
                }
                uses_count += 1;
                let Some((action, reference)) = spec.split_once('@') else {
                    return Err(format!(
                        "{name}:{}: `uses:` missing `@<sha>`: {raw_line}",
                        idx + 1
                    ));
                };
                if reference.len() != 40
                    || !reference
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(format!(
                        "{name}:{}: action `{action}` must be pinned to a full 40-char lowercase commit SHA, got `{reference}`",
                        idx + 1
                    ));
                }

                if action == "actions/checkout" {
                    checkout_count += 1;
                    let uses_indent = raw_line.len() - raw_line.trim_start().len();
                    let mut found_persist_false = false;
                    for lookahead in &lines[idx + 1..] {
                        let next_trimmed = lookahead.trim();
                        if next_trimmed.is_empty() || next_trimmed.starts_with('#') {
                            continue;
                        }
                        let next_indent = lookahead.len() - lookahead.trim_start().len();
                        if next_indent < uses_indent
                            || (next_indent == uses_indent && next_trimmed.starts_with('-'))
                        {
                            break;
                        }
                        if next_trimmed == "persist-credentials: false" {
                            found_persist_false = true;
                            break;
                        }
                    }
                    if !found_persist_false {
                        return Err(format!(
                            "{name}:{}: actions/checkout must explicitly set `persist-credentials: false`",
                            idx + 1
                        ));
                    }
                }
            }
        }

        if uses_count == 0 {
            return Err(format!("{name} must pin its external actions"));
        }
        if checkout_count == 0 {
            return Err(format!(
                "{name} must check out the repository via actions/checkout"
            ));
        }
        if content.contains("pull_request_target") {
            return Err(format!("{name} must never use pull_request_target"));
        }
        if content.contains("--prune-old-releases") {
            return Err(format!("{name} must never pass --prune-old-releases"));
        }

        // Verify `${{ inputs.` / `${{ github.event.` are never interpolated inside a `run:` block.
        let mut in_run_block_indent: Option<usize> = None;
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if let Some(base_indent) = in_run_block_indent {
                let indent = raw_line.len() - raw_line.trim_start().len();
                if !trimmed.is_empty() && indent <= base_indent {
                    in_run_block_indent = None;
                } else {
                    if raw_line.contains("${{ inputs.") || raw_line.contains("${{ github.event.") {
                        return Err(format!(
                            "{name}:{}: untrusted expression must not be interpolated inside run block: {raw_line}",
                            idx + 1
                        ));
                    }
                    continue;
                }
            }
            if let Some(after_run) = trimmed
                .strip_prefix("run:")
                .or_else(|| trimmed.strip_prefix("- run:"))
            {
                let rest = after_run.trim();
                if rest.contains("${{ inputs.") || rest.contains("${{ github.event.") {
                    return Err(format!(
                        "{name}:{}: untrusted expression must not be interpolated inside run: {raw_line}",
                        idx + 1
                    ));
                }
                if rest.starts_with('|') || rest.starts_with('>') {
                    in_run_block_indent = Some(raw_line.len() - raw_line.trim_start().len());
                }
            }
        }

        Ok(())
    }

    /// Strict security validator for repository-local composite actions under `.github/actions/`.
    fn validate_composite_action_security(name: &str, content: &str) -> Result<(), String> {
        let lines: Vec<&str> = content.lines().collect();
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(after_uses) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            {
                let spec = after_uses.split('#').next().unwrap_or("").trim();
                let Some((action, reference)) = spec.split_once('@') else {
                    return Err(format!(
                        "{name}:{}: composite action `uses:` missing `@<sha>`: {raw_line}",
                        idx + 1
                    ));
                };
                if reference.len() != 40
                    || !reference
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(format!(
                        "{name}:{}: action `{action}` must be pinned to a full 40-char lowercase commit SHA, got `{reference}`",
                        idx + 1
                    ));
                }
            }
        }
        let mut in_run_block_indent: Option<usize> = None;
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if let Some(base_indent) = in_run_block_indent {
                let indent = raw_line.len() - raw_line.trim_start().len();
                if !trimmed.is_empty() && indent <= base_indent {
                    in_run_block_indent = None;
                } else {
                    if raw_line.contains("${{ inputs.") || raw_line.contains("${{ github.event.") {
                        return Err(format!(
                            "{name}:{}: untrusted expression must not be interpolated inside run block: {raw_line}",
                            idx + 1
                        ));
                    }
                    continue;
                }
            }
            if let Some(after_run) = trimmed
                .strip_prefix("run:")
                .or_else(|| trimmed.strip_prefix("- run:"))
            {
                let rest = after_run.trim();
                if rest.contains("${{ inputs.") || rest.contains("${{ github.event.") {
                    return Err(format!(
                        "{name}:{}: untrusted expression must not be interpolated inside run: {raw_line}",
                        idx + 1
                    ));
                }
                if rest.starts_with('|') || rest.starts_with('>') {
                    in_run_block_indent = Some(raw_line.len() - raw_line.trim_start().len());
                }
            }
        }
        Ok(())
    }

    /// Strict validator for API-only PR labeler workflow (`pull_request_target` without checkout or `run:`).
    fn validate_api_only_labeler_workflow(name: &str, content: &str) -> Result<(), String> {
        let lines: Vec<&str> = content.lines().collect();
        let mut uses_actions: Vec<String> = Vec::new();
        for (idx, raw_line) in lines.iter().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with("run:") || trimmed.starts_with("- run:") {
                return Err(format!(
                    "{name}:{}: pull_request_target labeler workflow must never contain a `run:` step",
                    idx + 1
                ));
            }
            if let Some(after_uses) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            {
                let spec = after_uses.split('#').next().unwrap_or("").trim();
                let Some((action, reference)) = spec.split_once('@') else {
                    return Err(format!(
                        "{name}:{}: `uses:` missing `@<sha>`: {raw_line}",
                        idx + 1
                    ));
                };
                if reference.len() != 40
                    || !reference
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(format!(
                        "{name}:{}: action `{action}` must be pinned to a full 40-char lowercase commit SHA, got `{reference}`",
                        idx + 1
                    ));
                }
                if action == "actions/checkout" {
                    return Err(format!(
                        "{name}:{}: pull_request_target labeler workflow must never run actions/checkout",
                        idx + 1
                    ));
                }
                uses_actions.push(action.to_owned());
            }
        }
        if !content.contains("\npermissions: {}\n") {
            return Err(format!(
                "{name} must default to empty top-level permissions (`permissions: {{}}`)"
            ));
        }
        if uses_actions != vec!["actions/labeler".to_owned()] {
            return Err(format!(
                "{name} must only invoke `actions/labeler`, found {uses_actions:?}"
            ));
        }
        Ok(())
    }

    #[test]
    fn workflow_security_validator_rejects_unpinned_actions_persisted_creds_and_injection() {
        let sha = "a".repeat(40);
        let unpinned =
            "steps:\n  - uses: actions/checkout@v7\n    with:\n      persist-credentials: false\n";
        assert!(validate_workflow_security("bad.yml", unpinned)
            .unwrap_err()
            .contains("40-char"));

        let persisted = format!("steps:\n  - uses: actions/checkout@{sha}\n  - run: echo ok\n");
        assert!(validate_workflow_security("bad.yml", &persisted)
            .unwrap_err()
            .contains("persist-credentials: false"));

        let pr_target = format!(
            "on: [pull_request_target]\nsteps:\n  - uses: actions/checkout@{sha}\n    with:\n      persist-credentials: false\n"
        );
        assert!(validate_workflow_security("bad.yml", &pr_target)
            .unwrap_err()
            .contains("pull_request_target"));

        let injected = format!(
            "steps:\n  - uses: actions/checkout@{sha}\n    with:\n      persist-credentials: false\n  - run: |\n      echo ${{{{ inputs.tag }}}}\n"
        );
        assert!(validate_workflow_security("bad.yml", &injected)
            .unwrap_err()
            .contains("untrusted expression"));

        // API-only pull_request_target labeler negative checks
        let bad_labeler_checkout = format!(
            "on: [pull_request_target]\npermissions: {{}}\nsteps:\n  - uses: actions/checkout@{sha}\n  - uses: actions/labeler@{sha}\n"
        );
        assert!(
            validate_api_only_labeler_workflow("labeler.yml", &bad_labeler_checkout)
                .unwrap_err()
                .contains("must never run actions/checkout")
        );

        let bad_labeler_run = format!(
            "on: [pull_request_target]\npermissions: {{}}\nsteps:\n  - uses: actions/labeler@{sha}\n  - run: echo oops\n"
        );
        assert!(
            validate_api_only_labeler_workflow("labeler.yml", &bad_labeler_run)
                .unwrap_err()
                .contains("must never contain a `run:` step")
        );
    }

    #[test]
    fn github_workflows_and_renovate_enforce_public_oss_security_contract() {
        let root = repo_root();
        let workflows_dir = root.join(".github").join("workflows");
        assert!(
            workflows_dir.is_dir(),
            "expected .github/workflows directory for public OSS CI and release automation"
        );

        let mut workflow_files: Vec<String> = fs::read_dir(&workflows_dir)
            .expect("should read .github/workflows")
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                let lower = name.to_ascii_lowercase();
                lower.ends_with(".yml") || lower.ends_with(".yaml")
            })
            .collect();
        workflow_files.sort();
        assert_eq!(
            workflow_files,
            vec![
                "ci.yml",
                "labeler.yml",
                "labels.yml",
                "pages.yml",
                "release.yml",
                "security-audit.yml"
            ],
            "unexpected workflow inventory in .github/workflows"
        );

        let ci = read_repo_file(&root, ".github/workflows/ci.yml");
        let labeler = read_repo_file(&root, ".github/workflows/labeler.yml");
        let labels = read_repo_file(&root, ".github/workflows/labels.yml");
        let pages = read_repo_file(&root, ".github/workflows/pages.yml");
        let audit = read_repo_file(&root, ".github/workflows/security-audit.yml");
        let release = read_repo_file(&root, ".github/workflows/release.yml");

        for (name, content) in [
            ("ci.yml", &ci),
            ("labels.yml", &labels),
            ("pages.yml", &pages),
            ("security-audit.yml", &audit),
            ("release.yml", &release),
        ] {
            validate_workflow_security(name, content)
                .unwrap_or_else(|err| panic!("workflow security violation: {err}"));
        }
        validate_api_only_labeler_workflow("labeler.yml", &labeler)
            .unwrap_or_else(|err| panic!("labeler workflow security violation: {err}"));

        let setup_action = read_repo_file(&root, ".github/actions/setup-windows-rust/action.yml");
        validate_composite_action_security(
            ".github/actions/setup-windows-rust/action.yml",
            &setup_action,
        )
        .unwrap_or_else(|err| panic!("composite action security violation: {err}"));

        // GitHub Pages workflow: empty top-level permissions, main push on site/** + manual dispatch,
        // read-only artifact packaging in build, pages: write + id-token: write only in deploy.
        assert!(
            pages.contains("\npermissions: {}\n"),
            "pages.yml must default to empty top-level permissions"
        );
        assert!(
            pages.contains("push:")
                && pages.contains("- main")
                && pages.contains("\"site/**\"")
                && pages.contains("\".github/workflows/pages.yml\"")
                && pages.contains("workflow_dispatch:"),
            "pages.yml must trigger on main site/** pushes and manual workflow_dispatch"
        );
        assert!(
            !pages.contains("pull_request:"),
            "pages.yml must never deploy on pull_request"
        );
        assert!(
            !pages.contains("secrets."),
            "pages.yml must not reference any secrets"
        );
        assert!(
            !pages.contains("contents: write"),
            "pages.yml must never grant contents: write"
        );
        assert_eq!(
            pages.matches("pages: write").count(),
            1,
            "pages.yml must grant pages: write strictly to the deploy job"
        );
        assert_eq!(
            pages.matches("id-token: write").count(),
            1,
            "pages.yml must grant id-token: write strictly to the deploy job"
        );
        assert_eq!(
            pages.matches(": write").count(),
            2,
            "pages.yml must grant no write permissions other than pages: write and id-token: write"
        );
        let pages_build_pos = pages
            .find("\n  build:\n")
            .expect("pages.yml must define read-only build job");
        let pages_deploy_pos = pages
            .find("\n  deploy:\n")
            .expect("pages.yml must define deploy job");
        let pages_write_pos = pages
            .find("pages: write")
            .expect("pages.yml must grant pages: write in deploy");
        assert!(
            pages_build_pos < pages_deploy_pos && pages_write_pos > pages_deploy_pos,
            "pages: write must appear strictly inside the deploy job, never in build"
        );
        assert!(
            pages.contains("path: site"),
            "pages.yml must upload the static site/ directory"
        );

        // Labels sync workflow: empty top-level permissions, read-only dry-run on PR, issues: write only on sync.
        assert!(
            labels.contains("\npermissions: {}\n"),
            "labels.yml must default to empty top-level permissions"
        );
        assert_eq!(
            labels.matches("issues: write").count(),
            1,
            "labels.yml must grant issues: write strictly to the sync job"
        );
        assert_eq!(
            labels.matches(": write").count(),
            1,
            "labels.yml must grant no write permission other than sync job issues: write"
        );
        assert!(
            labels.contains("dry-run: true"),
            "labels.yml PR job must run in dry-run mode"
        );

        // Labeler workflow: pull-requests: write only, never checks out PR code.
        assert_eq!(
            labeler.matches("pull-requests: write").count(),
            1,
            "labeler.yml must grant pull-requests: write only"
        );
        assert_eq!(
            labeler.matches(": write").count(),
            1,
            "labeler.yml must grant no write permission other than pull-requests: write"
        );
        assert!(
            labeler.contains("configuration-path: .github/labeler.yml"),
            "labeler.yml must read .github/labeler.yml"
        );

        // CI workflow: parallel Windows MSVC jobs aggregated by required `Verify (Windows MSVC)`,
        // read-only, zero secrets, JP fonts checked, full 11-gate parity with `cargo xtask verify`.
        assert!(
            ci.contains("pull_request:"),
            "ci.yml must run on pull_request"
        );
        assert!(
            ci.contains("push:") && ci.contains("- main"),
            "ci.yml must run on main push"
        );
        assert!(
            ci.contains("cancel-in-progress: ${{ github.ref != 'refs/heads/main' }}"),
            "ci.yml must cancel superseded non-main runs while never canceling main pushes"
        );
        assert!(
            ci.contains("runs-on: windows-latest"),
            "ci.yml must run on Windows"
        );
        assert!(
            ci.contains("contents: read"),
            "ci.yml must request contents: read"
        );
        assert!(
            !ci.contains(": write"),
            "ci.yml must never request write permissions"
        );
        assert!(
            !ci.contains("secrets."),
            "ci.yml must not reference any secrets"
        );
        assert!(
            setup_action.contains("YuGothM.ttc")
                && setup_action.contains("YuGothB.ttc")
                && setup_action.contains("Language.Fonts.Jpan"),
            ".github/actions/setup-windows-rust/action.yml must verify/ensure Windows Japanese fonts required by UI tests"
        );
        assert_eq!(
            ci.matches("fonts: 'true'").count(),
            6,
            "ci.yml must enable Windows Japanese font verification on all 6 test jobs"
        );
        assert_eq!(
            release.matches("fonts: 'true'").count(),
            2,
            "release.yml must enable Windows Japanese font verification on both prepare and publish jobs"
        );
        assert!(
            ci.contains("cargo xtask install-hooks"),
            "ci.yml must configure git hooks path"
        );
        assert!(
            ci.contains("cargo xtask verify --gates "),
            "ci.yml must run cargo xtask verify for static/notices/deny/xtask gates"
        );
        assert!(
            ci.contains("name: Verify (Windows MSVC)") && ci.contains("if: always()"),
            "ci.yml must expose the required `Verify (Windows MSVC)` aggregator job with `if: always()`"
        );
        for required_job in [
            "- checks",
            "- clippy",
            "- test-unit-matrix-ink",
            "- test-unit-matrix-paper",
            "- test-unit-matrix-rest",
            "- test-unit-ui",
            "- test-unit-core",
            "- test-integration",
        ] {
            assert!(
                ci.contains(required_job),
                "ci.yml `Verify (Windows MSVC)` aggregator must depend on `{required_job}`"
            );
        }
        // Verify 11-gate parity: 9 gates in `cargo xtask verify --gates ...`, plus `app-clippy`
        // and the exact mathematical partition of `app-test` (5-way unit test shards via
        // `NOMAYEAH_TEST_SHARD` + bins/integration/examples + doc).
        let gates_line = ci
            .lines()
            .find_map(|line| {
                line.split_once("cargo xtask verify --gates ")
                    .map(|(_, rest)| rest.trim())
            })
            .expect("ci.yml must pass explicit gate list to `cargo xtask verify --gates`");
        let mut covered_gates: Vec<&str> = gates_line.split(',').map(str::trim).collect();
        assert!(
            ci.contains(
                "cargo clippy --manifest-path Cargo.toml --all-targets --all-features -- -D warnings"
            ),
            "ci.yml clippy job must match `app-clippy` gate arguments verbatim"
        );
        covered_gates.push("app-clippy");
        assert!(
            ci.contains("NOMAYEAH_TEST_SHARD: matrix")
                && ci.contains("NOMAYEAH_TEST_SHARD: ui-tests")
                && ci.contains("NOMAYEAH_TEST_SHARD: core")
                && ci.contains("cargo test --manifest-path Cargo.toml --lib -- --exact ui::matrix_tests::tier1_matrix_v2_1_all_38_screens_10_viewports_ink")
                && ci.contains("cargo test --manifest-path Cargo.toml --lib -- --exact ui::matrix_tests::tier1_matrix_v2_1_all_38_screens_10_viewports_paper")
                && ci.contains("cargo test --manifest-path Cargo.toml --lib -- ui::matrix_tests --skip ui::matrix_tests::tier1_matrix_v2_1_all_38_screens_10_viewports_ink --skip ui::matrix_tests::tier1_matrix_v2_1_all_38_screens_10_viewports_paper")
                && ci.contains("cargo test --manifest-path Cargo.toml --lib -- ui::tests")
                && ci.contains("cargo test --manifest-path Cargo.toml --lib -- --skip ui::matrix_tests --skip ui::tests")
                && ci.contains("cargo test --manifest-path Cargo.toml --bins --test '*' --examples")
                && ci.contains("cargo test --manifest-path Cargo.toml --doc"),
            "ci.yml test jobs must partition 100% of `app-test` (5-way lib split + bins/integration/examples + doc)"
        );
        covered_gates.push("app-test");
        covered_gates.sort_unstable();
        let mut expected_gates = verify::all_gate_names();
        expected_gates.sort_unstable();
        assert_eq!(
            covered_gates, expected_gates,
            "ci.yml must cover every single gate in `verify::GATES` without omission"
        );
        assert!(
            !ci.contains("xtask -> xtask/target") && !release.contains("xtask -> xtask/target"),
            "rust-cache workspaces must map `xtask -> target` (relative to workspace dir), not `xtask -> xtask/target`"
        );
        assert!(
            ci.contains("cache-on-failure: true") && release.contains("cache-on-failure: true"),
            "ci.yml and release.yml must preserve dependency caches on failure"
        );
        assert_eq!(
            ci.matches("shared-key: app-test\n          save-if: true")
                .count(),
            1,
            "ci.yml shared `app-test` cache must have exactly one designated cache writer to avoid cold-run reservation races"
        );

        // Scheduled security-audit workflow: cargo-deny advisories on both manifests, read-only, zero secrets.
        assert!(
            audit.contains("schedule:") && audit.contains("cron:"),
            "security-audit.yml must run on schedule"
        );
        assert!(
            audit.contains("contents: read"),
            "security-audit.yml must request contents: read"
        );
        assert!(
            !audit.contains(": write"),
            "security-audit.yml must never request write permissions"
        );
        assert!(
            !audit.contains("secrets."),
            "security-audit.yml must not reference any secrets"
        );
        assert!(
            audit.contains("cargo deny --locked --manifest-path Cargo.toml check advisories"),
            "security-audit.yml must audit root Cargo.toml advisories"
        );
        assert!(
            audit.contains(
                "cargo deny --locked --manifest-path xtask/Cargo.toml --config deny.toml check advisories"
            ),
            "security-audit.yml must audit xtask/Cargo.toml advisories with root --config (cargo-deny >= 0.20.2)"
        );
        assert!(
            !audit.contains("--disable-fetch"),
            "security-audit.yml must not pass removed cargo-deny flag --disable-fetch"
        );

        // Release workflow (aligned with restic-tray): triggers on `vX.Y.Z` tag push or manual
        // `workflow_dispatch` (with optional `tag` input when uniquely determined from the tag),
        // `permissions: {}` at top level, unconditional read-only `--no-upload` dry-run safety
        // valve (`prepare`) before `publish`, `contents: write` granted ONLY to `publish` under
        // `environment: release`, and guarded to `nayuengin/noma-yeah` and default MSVC linker.
        assert!(
            release.contains("\n  push:\n    tags:\n      - \"v[0-9]+.[0-9]+.[0-9]+\"\n"),
            "release.yml must trigger on semver release tag push (`v[0-9]+.[0-9]+.[0-9]+`)"
        );
        assert!(
            !release.contains("branches:"),
            "release.yml push trigger must be scoped strictly to tags, never branches"
        );
        assert!(
            release.contains("workflow_dispatch:") && !release.contains("required: true"),
            "release.yml must keep manual workflow_dispatch without requiring `tag` input when uniquely determined"
        );
        assert!(
            !release.contains("pull_request:"),
            "release.yml must never trigger on pull_request"
        );
        assert!(
            release.contains("\npermissions: {}\n"),
            "release.yml must default to empty top-level permissions"
        );
        assert_eq!(
            release.matches("contents: write").count(),
            1,
            "release.yml must grant contents: write strictly to the single publish job"
        );
        assert_eq!(
            release.matches(": write").count(),
            1,
            "release.yml must grant no write permission other than publish job contents: write"
        );
        let prepare_pos = release
            .find("\n  prepare:\n")
            .expect("release.yml must define read-only prepare job");
        let publish_pos = release
            .find("\n  publish:\n")
            .expect("release.yml must define publish job");
        let write_pos = release
            .find("contents: write")
            .expect("release.yml must grant contents: write to publish job");
        assert!(
            prepare_pos < publish_pos && write_pos > publish_pos,
            "contents: write must appear strictly inside the publish job, never in prepare"
        );
        let prepare_section = &release[prepare_pos..publish_pos];
        let publish_section = &release[publish_pos..];
        assert!(
            prepare_section.contains("cargo xtask release --tag \"$env:RELEASE_TAG\" --no-upload"),
            "release.yml prepare job must unconditionally run read-only `--no-upload` dry-run safety valve before publish"
        );
        assert!(
            publish_section.contains("needs: prepare")
                && publish_section.contains("environment: release")
                && publish_section.contains("cargo xtask release --tag \"$env:RELEASE_TAG\""),
            "release.yml publish job must depend on prepare, target `environment: release`, and invoke `cargo xtask release`"
        );
        assert!(
            !release.contains("linker: rust-lld"),
            "release.yml must keep the default MSVC linker for shipped distribution builds"
        );
        assert!(
            release.contains("github.repository == 'nayuengin/noma-yeah'"),
            "release.yml must guard execution to approved repository nayuengin/noma-yeah"
        );

        let pre_push = read_repo_file(&root, ".githooks/pre-push");
        assert!(
            pre_push.contains("cargo xtask hook pre-push"),
            ".githooks/pre-push must delegate to `cargo xtask hook pre-push`"
        );

        assert!(
            !root.join(".github/dependabot.yml").exists(),
            ".github/dependabot.yml must be removed after migrating to Renovate"
        );

        let renovate_raw = read_repo_file(&root, ".github/renovate.json");
        let renovate: Value =
            serde_json::from_str(&renovate_raw).expect(".github/renovate.json must be valid JSON");
        let managers: Vec<&str> = renovate["enabledManagers"]
            .as_array()
            .expect("renovate.json must declare enabledManagers")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            managers.contains(&"cargo") && managers.contains(&"github-actions"),
            ".github/renovate.json must enable cargo and github-actions managers"
        );
        assert!(
            renovate_raw.contains("helpers:pinGitHubActionDigests")
                && renovate_raw.contains("\"minimumReleaseAge\": \"3 days\"")
                && renovate_raw.contains("\"vulnerabilityAlerts\"")
                && renovate_raw.contains("\"mp3lame-encoder\"")
                && renovate_raw.contains("\"eframe\"")
                && renovate_raw.contains("\"xtask/Cargo.toml\""),
            ".github/renovate.json must pin action digests, enforce minimumReleaseAge, enable vulnerabilityAlerts, and protect pinned egui/LGPL/xtask crates"
        );
    }

    // --- Fake host for deterministic release orchestration & publication contract tests ---

    struct FakeReleaseHost {
        is_windows: bool,
        env: BTreeMap<String, String>,
        missing_commands: Vec<String>,
        project: ProjectReleaseContract,
        origin_url: String,
        git_root_override: Option<String>,
        git_status_output: String,
        head_commit: String,
        tag_commit: String,
        ls_remote_output: String,
        merge_base_ok: bool,
        gh_auth_ok: bool,
        gh_captured_queue: VecDeque<Result<String, String>>,
        gh_repo_view_responses: VecDeque<Result<String, String>>,
        gh_releases_responses: VecDeque<Result<String, String>>,
        fail_on_gh_checked_prefix: Option<String>,
        lock_available: bool,
        verify_ok: bool,
        icons_ok: bool,
        smoke_ok: bool,
        captured_calls: Vec<String>,
        checked_calls: Vec<String>,
        events: Vec<String>,
        sleep_calls: Vec<Duration>,
    }

    impl FakeReleaseHost {
        fn new(repo_root: &Path) -> Self {
            let commit = "a".repeat(40);
            Self {
                is_windows: true,
                env: BTreeMap::new(),
                missing_commands: Vec::new(),
                project: ProjectReleaseContract {
                    packager: PackagerContract {
                        package_name: "wav-silence-normalizer".to_owned(),
                        version: "1.2.3".to_owned(),
                        product_name: "NomaYeah".to_owned(),
                        identifier: "io.github.nayuengin.nomayeah".to_owned(),
                        main_binary_name: bundle::MAIN_BINARY_NAME.to_owned(),
                        companion_binaries: vec![bundle::MCP_BINARY_NAME.to_owned()],
                    },
                    lock_version: "1.2.3".to_owned(),
                },
                origin_url: "https://github.com/nayuengin/noma-yeah.git".to_owned(),
                git_root_override: Some(repo_root.to_string_lossy().into_owned()),
                git_status_output: String::new(),
                head_commit: commit.clone(),
                tag_commit: commit.clone(),
                ls_remote_output: format!("{commit}\trefs/tags/v1.2.3"),
                merge_base_ok: true,
                gh_auth_ok: true,
                gh_captured_queue: VecDeque::new(),
                gh_repo_view_responses: VecDeque::from([Ok(json!({
                    "nameWithOwner": "nayuengin/noma-yeah",
                    "visibility": "PUBLIC",
                    "defaultBranchRef": { "name": "main" }
                })
                .to_string())]),
                gh_releases_responses: VecDeque::from([Ok("[[]]".to_owned())]),
                fail_on_gh_checked_prefix: None,
                lock_available: true,
                verify_ok: true,
                icons_ok: true,
                smoke_ok: true,
                captured_calls: Vec::new(),
                checked_calls: Vec::new(),
                events: Vec::new(),
                sleep_calls: Vec::new(),
            }
        }
    }

    impl ReleaseHost for FakeReleaseHost {
        fn is_windows(&self) -> bool {
            self.is_windows
        }

        fn env_var(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }

        fn is_command_available(&self, name: &str) -> bool {
            !self.missing_commands.iter().any(|missing| missing == name)
        }

        fn load_project_contract(
            &self,
            _repo_root: &Path,
        ) -> Result<ProjectReleaseContract, String> {
            Ok(self.project.clone())
        }

        fn git_captured(&mut self, _repo_root: &Path, args: &[&str]) -> Result<String, String> {
            let call = format!("git {}", args.join(" "));
            self.captured_calls.push(call);
            match args {
                ["remote", "get-url", "origin"] => Ok(self.origin_url.clone()),
                ["rev-parse", "--show-toplevel"] => {
                    Ok(self.git_root_override.clone().unwrap_or_default())
                }
                ["status", "--porcelain", "--untracked-files=normal"] => {
                    Ok(self.git_status_output.clone())
                }
                ["rev-parse", "HEAD"] => Ok(self.head_commit.clone()),
                ["rev-parse", ref_spec] if ref_spec.ends_with("^{commit}") => {
                    Ok(self.tag_commit.clone())
                }
                ["ls-remote", "--exit-code", "origin", ..] => Ok(self.ls_remote_output.clone()),
                ["merge-base", "--is-ancestor", ..] => {
                    if self.merge_base_ok {
                        Ok(String::new())
                    } else {
                        Err("not an ancestor".to_owned())
                    }
                }
                _ => Err(format!("unexpected git_captured call: {args:?}")),
            }
        }

        fn git_checked(&mut self, _repo_root: &Path, args: &[&str]) -> Result<(), String> {
            let call = format!("git {}", args.join(" "));
            self.checked_calls.push(call.clone());
            self.events.push(call);
            Ok(())
        }

        fn gh_captured(&mut self, _repo_root: &Path, args: &[&str]) -> Result<String, String> {
            let call = format!("gh {}", args.join(" "));
            self.captured_calls.push(call);
            if let Some(queued) = self.gh_captured_queue.pop_front() {
                return queued;
            }
            match args {
                ["repo", "view", ..] => self
                    .gh_repo_view_responses
                    .pop_front()
                    .unwrap_or_else(|| Err("no mocked gh repo view response".to_owned())),
                ["api", "--paginate", "--slurp", ..] => {
                    if self.gh_releases_responses.len() > 1 {
                        self.gh_releases_responses.pop_front().unwrap()
                    } else {
                        self.gh_releases_responses
                            .front()
                            .cloned()
                            .unwrap_or_else(|| Ok("[[]]".to_owned()))
                    }
                }
                _ => Err(format!("unexpected gh_captured call: {args:?}")),
            }
        }

        fn gh_checked(&mut self, _repo_root: &Path, args: &[&str]) -> Result<(), String> {
            let call = format!("gh {}", args.join(" "));
            if args == ["auth", "status"] {
                self.captured_calls.push(call);
                return if self.gh_auth_ok {
                    Ok(())
                } else {
                    Err("You are not logged into any GitHub hosts".to_owned())
                };
            }
            self.checked_calls.push(call.clone());
            self.events.push(call.clone());
            if let Some(prefix) = &self.fail_on_gh_checked_prefix {
                if call.starts_with(prefix) {
                    return Err(format!("simulated failure for `{call}`"));
                }
            }
            Ok(())
        }

        fn acquire_release_lock(&mut self, repo: &str, tag: &str) -> Result<Box<dyn Any>, String> {
            if !self.lock_available {
                return Err(format!(
                    "another local release for {tag} is already running"
                ));
            }
            self.events.push(format!("lock:{repo}:{tag}"));
            Ok(Box::new(()))
        }

        fn run_verify(&mut self) -> Result<(), String> {
            self.events.push("verify".to_owned());
            if self.verify_ok {
                Ok(())
            } else {
                Err("verify gate failed".to_owned())
            }
        }

        fn validate_windows_icons(&self, _repo_root: &Path) -> Result<(), String> {
            if self.icons_ok {
                Ok(())
            } else {
                Err("invalid Windows icon".to_owned())
            }
        }

        fn remove_release_output(
            &mut self,
            _repo_root: &Path,
            relative_path: &str,
        ) -> Result<(), String> {
            self.events.push(format!("clean:{relative_path}"));
            Ok(())
        }

        fn build_nsis_bundle(
            &mut self,
            _repo_root: &Path,
            bundle_dir: &Path,
        ) -> Result<PathBuf, String> {
            self.events.push("bundle".to_owned());
            Ok(bundle_dir.join("nsis").join(format!(
                "{}_{}_x64-setup.exe",
                self.project.packager.product_name, self.project.packager.version
            )))
        }

        fn build_relink_kit(
            &mut self,
            _repo_root: &Path,
            source_ref: &str,
            output_dir: &Path,
        ) -> Result<PathBuf, String> {
            self.events.push(format!(
                "relink-kit:{source_ref}:{}",
                output_dir.file_name().unwrap().to_string_lossy()
            ));
            Ok(output_dir.join(format!("{source_ref}-lgpl-relink-kit.zip")))
        }

        fn create_smoke_log_dir(&mut self, _log_dir: &Path) -> Result<(), String> {
            self.events.push("mkdir:installer-smoke-logs".to_owned());
            Ok(())
        }

        fn find_single_nsis_installer(&self, nsis_dir: &Path) -> Result<PathBuf, String> {
            Ok(nsis_dir.join(format!(
                "{}_{}_x64-setup.exe",
                self.project.packager.product_name, self.project.packager.version
            )))
        }

        fn run_installer_smoke(&mut self, options: &SmokeOptions) -> Result<(), String> {
            self.events
                .push(format!("smoke:{}", options.expected_version));
            if self.smoke_ok {
                Ok(())
            } else {
                Err("NSIS installer smoke failed".to_owned())
            }
        }

        fn collect_release_assets(
            &mut self,
            tag: &str,
            _bundle_dir: &Path,
            output_dir: &Path,
            _cargo_manifest: &Path,
        ) -> Result<Vec<PathBuf>, String> {
            self.events.push(format!("collect:{tag}"));
            Ok(vec![
                output_dir.join(format!(
                    "{}_{}_x64-setup.exe",
                    self.project.packager.product_name, self.project.packager.version
                )),
                output_dir.join(format!("{tag}-lgpl-relink-kit.zip")),
            ])
        }

        fn validate_collected_assets(&self, output_dir: &Path) -> Result<Vec<PathBuf>, String> {
            Ok(vec![
                output_dir.join(format!(
                    "{}_{}_x64-setup.exe",
                    self.project.packager.product_name, self.project.packager.version
                )),
                output_dir.join(format!(
                    "{TAG_PREFIX}{}-lgpl-relink-kit.zip",
                    self.project.packager.version
                )),
            ])
        }

        fn sync_prepare(
            &mut self,
            repo: &str,
            tag: &str,
            release_id: u64,
            _asset_dir: &Path,
        ) -> Result<(), String> {
            let entry = format!("sync prepare --repo {repo} --tag {tag} --release-id {release_id}");
            self.checked_calls.push(entry.clone());
            self.events.push(entry);
            Ok(())
        }

        fn sync_verify(
            &mut self,
            repo: &str,
            tag: &str,
            release_id: u64,
            _asset_dir: &Path,
        ) -> Result<(), String> {
            let entry = format!("sync verify --repo {repo} --tag {tag} --release-id {release_id}");
            self.checked_calls.push(entry.clone());
            self.events.push(entry);
            Ok(())
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleep_calls.push(duration);
        }
    }

    // --- Ported from `test_release_local.py` (all remaining release orchestrator contracts) ---

    #[test]
    fn parses_release_cli_arguments_and_rejects_separator_and_pruning() {
        let defaults = parse_args(&[]).unwrap();
        assert_eq!(defaults, ReleaseOptions::default());

        let parsed = parse_args(&[
            "--tag",
            "v1.4.1",
            "--repo",
            "nayuengin/noma-yeah",
            "--validate-only",
            "--no-upload",
        ])
        .unwrap();
        assert_eq!(parsed.tag.as_deref(), Some("v1.4.1"));
        assert_eq!(parsed.repo.as_deref(), Some("nayuengin/noma-yeah"));
        assert!(parsed.validate_only);
        assert!(parsed.no_upload);

        // Pruning old published releases is disabled so older LGPL relink kits remain available.
        let prune_err = parse_args(&["--prune-old-releases"]).unwrap_err();
        assert!(
            prune_err.contains("disabled") && prune_err.contains("LGPL relink kit"),
            "{prune_err}"
        );

        // Mirrors `test_relink_kit_builder_does_not_forward_argument_separator`:
        // stray `--` is rejected rather than forwarded into subcommands.
        assert!(parse_args(&["--", "--validate-only"]).is_err());
        assert!(parse_args(&["--tag"]).is_err());
        assert!(parse_args(&["--tag", ""]).is_err());
        assert!(parse_args(&["--repo", "   "]).is_err());
        assert!(parse_args(&["--unknown"]).is_err());
    }

    #[test]
    fn resolves_synchronized_version_and_stable_release_tag() {
        assert_eq!(resolve_stable_release_tag("1.2.3", None).unwrap(), "v1.2.3");
        assert_eq!(
            resolve_synchronized_version(&["1.2.3", "1.2.3"]).unwrap(),
            "1.2.3"
        );

        let mismatch_err = resolve_synchronized_version(&["1.2.3", "1.2.4"]).unwrap_err();
        assert!(mismatch_err.contains("not synchronized"), "{mismatch_err}");

        let prerelease_ver = resolve_stable_release_tag("1.2.3-beta.1", None).unwrap_err();
        assert!(prerelease_ver.contains("prerelease"), "{prerelease_ver}");

        let prerelease_tag =
            resolve_stable_release_tag("1.2.3", Some("v1.2.3-beta.1")).unwrap_err();
        assert!(
            prerelease_tag.contains("unsupported release tag"),
            "{prerelease_tag}"
        );

        let legacy_tag =
            resolve_stable_release_tag("1.2.3", Some("wav-silence-normalizer-v1.2.3")).unwrap_err();
        assert!(
            legacy_tag.contains("unsupported release tag"),
            "{legacy_tag}"
        );

        let tag_mismatch = resolve_stable_release_tag("1.2.3", Some("v1.2.4")).unwrap_err();
        assert!(tag_mismatch.contains("does not match"), "{tag_mismatch}");
    }

    #[test]
    fn rejects_private_or_unapproved_repository_and_overrides_gh_repo_lookup_with_origin_url() {
        let root = Path::new("D:/repo");

        // 1. Target lookup returning PRIVATE visibility must fail closed even on approved repo,
        //    and origin lookup must pass the explicit origin URL rather than trusting GH_REPO.
        {
            let mut host = FakeReleaseHost::new(root);
            host.env
                .insert("GH_REPO".to_owned(), "attacker/override".to_owned());
            host.gh_repo_view_responses = VecDeque::from([
                Ok(json!({
                    "nameWithOwner": "nayuengin/noma-yeah",
                    "visibility": "PUBLIC",
                    "defaultBranchRef": { "name": "main" }
                })
                .to_string()),
                Ok(json!({
                    "nameWithOwner": "nayuengin/noma-yeah",
                    "visibility": "PRIVATE",
                    "defaultBranchRef": { "name": "main" }
                })
                .to_string()),
            ]);

            let err =
                resolve_public_origin_repository(&mut host, root, Some("nayuengin/noma-yeah"))
                    .unwrap_err();
            assert!(err.contains("PUBLIC") && err.contains("PRIVATE"), "{err}");
            assert!(
                host.captured_calls[1]
                    .starts_with("gh repo view https://github.com/nayuengin/noma-yeah.git "),
                "origin lookup did not pass explicit origin URL: {:?}",
                host.captured_calls
            );
            assert!(
                host.checked_calls.is_empty(),
                "PRIVATE rejection must cause zero mutations"
            );
        }

        // 2. Unapproved PUBLIC fork / dev repository must be rejected with zero mutations.
        for unapproved in ["forker/noma-yeah", "nayuengin/NomaYeah-dev", "owner/repo"] {
            let mut host = FakeReleaseHost::new(root);
            host.origin_url = format!("https://github.com/{unapproved}.git");
            host.gh_repo_view_responses = VecDeque::from([Ok(json!({
                "nameWithOwner": unapproved,
                "visibility": "PUBLIC",
                "defaultBranchRef": { "name": "main" }
            })
            .to_string())]);

            let err = resolve_public_origin_repository(&mut host, root, None).unwrap_err();
            assert!(
                err.contains(APPROVED_RELEASE_REPOSITORY),
                "{unapproved}: {err}"
            );
            assert!(host.checked_calls.is_empty());
        }
    }

    #[test]
    fn rejects_gh_repo_env_override_even_when_origin_is_approved_public() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.env
            .insert("GH_REPO".to_owned(), "attacker/repo".to_owned());

        let err = resolve_public_origin_repository(&mut host, root, None).unwrap_err();
        assert!(err.contains("GH_REPO"), "{err}");
        assert!(host.checked_calls.is_empty());

        // Matching GH_REPO (case-insensitive) is permitted (child `gh` still strips GH_REPO).
        let mut matching_host = FakeReleaseHost::new(root);
        matching_host
            .env
            .insert("GH_REPO".to_owned(), "NAYUENGIN/NOMA-YEAH".to_owned());
        let repo = resolve_public_origin_repository(&mut matching_host, root, None).unwrap();
        assert_eq!(repo.name_with_owner, "nayuengin/noma-yeah");
    }

    #[test]
    fn rejects_repository_mismatched_from_git_origin_without_mutations() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.gh_repo_view_responses = VecDeque::from([
            Ok(json!({
                "nameWithOwner": "nayuengin/noma-yeah",
                "visibility": "PUBLIC",
                "defaultBranchRef": { "name": "main" }
            })
            .to_string()),
            Ok(json!({
                "nameWithOwner": "other/repo",
                "visibility": "PUBLIC",
                "defaultBranchRef": { "name": "main" }
            })
            .to_string()),
        ]);

        let err =
            resolve_public_origin_repository(&mut host, root, Some("other/repo")).unwrap_err();
        assert!(err.contains("match git origin"), "{err}");
        assert!(host.checked_calls.is_empty());
    }

    #[test]
    fn rejects_remote_tag_mismatch_before_fetch_or_mutation() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.ls_remote_output = format!("{}\trefs/tags/v1.2.3", "1".repeat(40));

        let err = assert_remote_release_commit(&mut host, root, "v1.2.3", &"2".repeat(40), "main")
            .unwrap_err();
        assert!(err.contains("does not resolve"), "{err}");
        assert!(
            host.checked_calls.is_empty(),
            "remote tag mismatch must stop before git fetch"
        );
    }

    #[test]
    fn prefers_peeled_annotated_tag_commit_and_verifies_default_branch_reachability() {
        let root = Path::new("D:/repo");
        let tag_object = "1".repeat(40);
        let commit_sha = "2".repeat(40);
        let mut host = FakeReleaseHost::new(root);
        host.ls_remote_output = format!(
            "{tag_object}\trefs/tags/v1.2.3\n\
             {commit_sha}\trefs/tags/v1.2.3^{{}}\n"
        );

        assert_remote_release_commit(&mut host, root, "v1.2.3", &commit_sha, "main").unwrap();
        assert_eq!(host.checked_calls, vec!["git fetch --no-tags origin main"]);

        host.merge_base_ok = false;
        let err = assert_remote_release_commit(&mut host, root, "v1.2.3", &commit_sha, "main")
            .unwrap_err();
        assert!(err.contains("not reachable from origin/main"), "{err}");
    }

    #[test]
    fn refuses_to_modify_already_published_release() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.gh_releases_responses = VecDeque::from([Ok(json!([[{
            "id": 7,
            "draft": false,
            "tag_name": "v1.2.3"
        }]])
        .to_string())]);
        let assets = vec![root.join("release-assets/mock.bin")];

        let err = publish_github_release_assets(
            &mut host,
            root,
            "nayuengin/noma-yeah",
            "v1.2.3",
            "1.2.3",
            "NomaYeah",
            &root.join("release-assets"),
            &assets,
        )
        .unwrap_err();
        assert!(err.contains("already-published"), "{err}");
        assert!(host.checked_calls.is_empty());
    }

    #[test]
    fn creates_draft_retries_visibility_syncs_uploads_verifies_and_publishes_last_without_pruning()
    {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.gh_releases_responses = VecDeque::from([
            // 1. initial lookup -> absent
            Ok("[[]]".to_owned()),
            // 2. first poll after create -> still absent (triggers 1 sleep)
            Ok("[[]]".to_owned()),
            // 3. second poll -> draft appears alongside older published releases
            Ok(json!([[
                {"id": 98, "draft": false, "tag_name": "v1.0.0"},
                {"id": 99, "draft": false, "tag_name": "v1.1.0"},
                {"id": 42, "draft": true, "tag_name": "v1.2.3"}
            ]])
            .to_string()),
        ]);
        let assets = vec![
            root.join("release-assets/NomaYeah_1.2.3_x64-setup.exe"),
            root.join("release-assets/v1.2.3-lgpl-relink-kit.zip"),
        ];

        publish_github_release_assets(
            &mut host,
            root,
            "nayuengin/noma-yeah",
            "v1.2.3",
            "1.2.3",
            "NomaYeah",
            &root.join("release-assets"),
            &assets,
        )
        .unwrap();

        assert_eq!(host.checked_calls.len(), 5, "{:?}", host.checked_calls);
        assert!(
            host.checked_calls[0].starts_with("gh release create v1.2.3 ")
                && host.checked_calls[0].contains(" --draft ")
                && host.checked_calls[0].contains("--title NomaYeah v1.2.3"),
            "{}",
            host.checked_calls[0]
        );
        assert!(
            host.checked_calls[1].contains("sync prepare")
                && host.checked_calls[1].ends_with("--release-id 42"),
            "{}",
            host.checked_calls[1]
        );
        assert!(
            host.checked_calls[2].starts_with("gh release upload v1.2.3 ")
                && host.checked_calls[2].contains("--clobber --repo nayuengin/noma-yeah"),
            "{}",
            host.checked_calls[2]
        );
        assert!(
            host.checked_calls[3].contains("sync verify")
                && host.checked_calls[3].ends_with("--release-id 42"),
            "{}",
            host.checked_calls[3]
        );
        assert_eq!(
            host.checked_calls[4],
            "gh release edit v1.2.3 --repo nayuengin/noma-yeah --draft=false"
        );
        assert!(
            !host
                .checked_calls
                .iter()
                .any(|call| call.contains("release delete")),
            "public publication must never delete older releases or their LGPL relink kits: {:?}",
            host.checked_calls
        );
        assert_eq!(host.sleep_calls, vec![DRAFT_WAIT_INTERVAL]);
    }

    #[test]
    fn leaves_release_as_draft_when_upload_fails() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.gh_releases_responses = VecDeque::from([
            Ok("[[]]".to_owned()),
            Ok(json!([[
                {"id": 42, "draft": true, "tag_name": "v1.2.3"}
            ]])
            .to_string()),
        ]);
        host.fail_on_gh_checked_prefix = Some("gh release upload ".to_owned());
        let assets = vec![root.join("release-assets/mock.bin")];

        let err = publish_github_release_assets(
            &mut host,
            root,
            "nayuengin/noma-yeah",
            "v1.2.3",
            "1.2.3",
            "NomaYeah",
            &root.join("release-assets"),
            &assets,
        )
        .unwrap_err();
        assert!(err.contains("simulated failure"), "{err}");
        assert!(
            !host
                .checked_calls
                .iter()
                .any(|call| call.contains("--draft=false")),
            "failed upload must never publish draft: {:?}",
            host.checked_calls
        );
        assert!(
            !host
                .checked_calls
                .iter()
                .any(|call| call.contains("sync verify") || call.contains("release delete")),
            "failed upload must not verify or delete: {:?}",
            host.checked_calls
        );
    }

    // --- Full `run_release` fail-closed preflight & pipeline orchestration tests ---

    #[test]
    fn validate_only_rejects_all_preflight_violations_before_any_build() {
        let root = Path::new("D:/repo");
        let validate_opts = ReleaseOptions {
            validate_only: true,
            ..ReleaseOptions::default()
        };

        // 1. Version / tag mismatch
        {
            let mut host = FakeReleaseHost::new(root);
            let opts = ReleaseOptions {
                tag: Some("v9.9.9".to_owned()),
                validate_only: true,
                ..ReleaseOptions::default()
            };
            let err = run_release(&mut host, root, &opts).unwrap_err();
            assert!(err.contains("does not match"), "{err}");
            assert!(host.events.is_empty());
        }

        // 2. Retired legacy tag prefix rejected
        {
            let mut host = FakeReleaseHost::new(root);
            let opts = ReleaseOptions {
                tag: Some("wav-silence-normalizer-v1.2.3".to_owned()),
                validate_only: true,
                ..ReleaseOptions::default()
            };
            let err = run_release(&mut host, root, &opts).unwrap_err();
            assert!(err.contains("unsupported release tag"), "{err}");
            assert!(host.events.is_empty());
        }

        // 3. Dirty working tree
        {
            let mut host = FakeReleaseHost::new(root);
            host.git_status_output = " M Cargo.toml".to_owned();
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("must be clean"), "{err}");
            assert!(host.events.is_empty());
        }

        // 4. Unauthenticated `gh`
        {
            let mut host = FakeReleaseHost::new(root);
            host.gh_auth_ok = false;
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("not logged into"), "{err}");
            assert!(host.events.is_empty());
        }

        // 5. Non-PUBLIC origin (PRIVATE and INTERNAL) on approved repo
        for visibility in ["PRIVATE", "INTERNAL"] {
            let mut host = FakeReleaseHost::new(root);
            host.gh_repo_view_responses = VecDeque::from([Ok(json!({
                "nameWithOwner": "nayuengin/noma-yeah",
                "visibility": visibility,
                "defaultBranchRef": { "name": "main" }
            })
            .to_string())]);
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("PUBLIC"), "{visibility}: {err}");
            assert!(host.events.is_empty());
        }

        // 6. Unapproved PUBLIC origin (fork / separate repo)
        {
            let mut host = FakeReleaseHost::new(root);
            host.origin_url = "https://github.com/forker/noma-yeah.git".to_owned();
            host.gh_repo_view_responses = VecDeque::from([Ok(json!({
                "nameWithOwner": "forker/noma-yeah",
                "visibility": "PUBLIC",
                "defaultBranchRef": { "name": "main" }
            })
            .to_string())]);
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains(APPROVED_RELEASE_REPOSITORY), "{err}");
            assert!(host.events.is_empty());
        }

        // 7. GH_REPO environment override
        {
            let mut host = FakeReleaseHost::new(root);
            host.env
                .insert("GH_REPO".to_owned(), "attacker/repo".to_owned());
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("GH_REPO"), "{err}");
            assert!(host.events.is_empty());
        }

        // 8. Remote tag mismatch
        {
            let mut host = FakeReleaseHost::new(root);
            host.ls_remote_output = format!("{}\trefs/tags/v1.2.3", "b".repeat(40));
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("does not resolve to HEAD"), "{err}");
            assert!(host.events.is_empty());
        }

        // 9. Local tag does not point to HEAD
        {
            let mut host = FakeReleaseHost::new(root);
            host.tag_commit = "c".repeat(40);
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("does not point to HEAD"), "{err}");
            assert!(host.events.is_empty());
        }

        // 10. Already-published release rejected in preflight (after remote tag/branch check, before lock or build)
        {
            let mut host = FakeReleaseHost::new(root);
            host.gh_releases_responses = VecDeque::from([Ok(json!([[{
                "id": 11,
                "draft": false,
                "tag_name": "v1.2.3"
            }]])
            .to_string())]);
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("already-published"), "{err}");
            assert_eq!(host.events, vec!["git fetch --no-tags origin main"]);
        }

        // 11. Non-Windows OS rejected
        {
            let mut host = FakeReleaseHost::new(root);
            host.is_windows = false;
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("only on Windows"), "{err}");
            assert!(host.events.is_empty());
        }

        // 12. Missing required tool rejected
        {
            let mut host = FakeReleaseHost::new(root);
            host.missing_commands.push("cargo-packager".to_owned());
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("cargo-packager"), "{err}");
            assert!(host.events.is_empty());
        }

        // 13. Lock contention rejected
        {
            let mut host = FakeReleaseHost::new(root);
            host.lock_available = false;
            let err = run_release(&mut host, root, &validate_opts).unwrap_err();
            assert!(err.contains("already running"), "{err}");
        }
    }

    #[test]
    fn validate_only_succeeds_with_zero_build_or_publish_side_effects() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        let opts = ReleaseOptions {
            validate_only: true,
            ..ReleaseOptions::default()
        };

        run_release(&mut host, root, &opts).unwrap();
        assert_eq!(
            host.events,
            vec![
                "git fetch --no-tags origin main",
                "lock:nayuengin/noma-yeah:v1.2.3",
            ]
        );
    }

    #[test]
    fn no_upload_runs_full_local_pipeline_in_order_and_stops_before_github_mutation() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        let opts = ReleaseOptions {
            no_upload: true,
            ..ReleaseOptions::default()
        };

        run_release(&mut host, root, &opts).unwrap();
        assert_eq!(
            host.events,
            vec![
                "git fetch --no-tags origin main",
                "lock:nayuengin/noma-yeah:v1.2.3",
                "verify",
                "clean:target/dist/bundle",
                "clean:release-assets",
                "clean:installer-smoke-logs",
                "bundle",
                "relink-kit:v1.2.3:relink-kit",
                "mkdir:installer-smoke-logs",
                "smoke:1.2.3",
                "collect:v1.2.3",
            ]
        );
        assert!(
            !host
                .checked_calls
                .iter()
                .any(|call| call.starts_with("gh release ")),
            "no-upload must never mutate GitHub Releases: {:?}",
            host.checked_calls
        );
    }

    #[test]
    fn full_release_executes_every_stage_in_fail_closed_order_and_retains_prior_releases() {
        let root = Path::new("D:/repo");
        let mut host = FakeReleaseHost::new(root);
        host.gh_releases_responses = VecDeque::from([
            // preflight check
            Ok("[[]]".to_owned()),
            // publish re-check
            Ok("[[]]".to_owned()),
            // poll after create
            Ok(json!([[{
                "id": 77,
                "draft": true,
                "tag_name": "v1.2.3"
            }]])
            .to_string()),
        ]);

        let opts = ReleaseOptions::default();
        run_release(&mut host, root, &opts).unwrap();

        let last_five = &host.events[host.events.len() - 5..];
        assert!(
            last_five[0].starts_with("gh release create v1.2.3 ")
                && last_five[0].contains("--title NomaYeah v1.2.3"),
            "{}",
            last_five[0]
        );
        assert_eq!(
            last_five[1],
            "sync prepare --repo nayuengin/noma-yeah --tag v1.2.3 --release-id 77"
        );
        assert!(last_five[2].starts_with("gh release upload v1.2.3 "));
        assert_eq!(
            last_five[3],
            "sync verify --repo nayuengin/noma-yeah --tag v1.2.3 --release-id 77"
        );
        assert_eq!(
            last_five[4],
            "gh release edit v1.2.3 --repo nayuengin/noma-yeah --draft=false"
        );
        assert!(
            !host
                .events
                .iter()
                .any(|event| event.contains("release delete")),
            "full release must retain all older published releases and their LGPL relink kits: {:?}",
            host.events
        );
    }

    // --- Pure-Rust helper tests (icons, cleanup boundary, Cargo.lock sync, timestamps, release JSON) ---

    #[test]
    fn validates_real_repo_windows_icons_and_project_contract() {
        let root = repo_root();
        assert!(
            !root.join("scripts").exists(),
            "legacy scripts/ directory must be completely removed"
        );
        assert_windows_icons(&root).expect("repository icons must pass pure-Rust validation");
        let contract = load_project_contract_from_disk(&root)
            .expect("Cargo.toml and Cargo.lock must load and stay synchronized");
        assert_eq!(contract.packager.version, contract.lock_version);
    }

    #[test]
    fn load_project_contract_detects_cargo_lock_version_drift() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("assets/icons")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("licenses")).unwrap();
        fs::write(root.join("assets/icons/icon.ico"), b"ico").unwrap();
        for (src, _) in bundle::REQUIRED_LEGAL_RESOURCES {
            fs::write(root.join(src), b"doc").unwrap();
        }
        fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "wav-silence-normalizer"
version = "1.4.0"

[package.metadata.packager]
product-name = "NomaYeah"
identifier = "io.github.nayuengin.nomayeah"
formats = ["nsis"]
binaries = [
    { path = "nomayeah", main = true },
    { path = "nomayeah-mcp", main = false },
]
resources = [
    { src = "LICENSE", target = "legal/LICENSE-MIT.txt" },
    { src = "THIRD_PARTY_NOTICES.md", target = "legal/THIRD_PARTY_NOTICES.md" },
    { src = "docs/WINDOWS_RELINK.md", target = "legal/WINDOWS_RELINK.md" },
    { src = "licenses/GNU-GPL-3.0.txt", target = "legal/licenses/GNU-GPL-3.0.txt" },
    { src = "licenses/GNU-LGPL-2.0.txt", target = "legal/licenses/GNU-LGPL-2.0.txt" },
    { src = "licenses/GNU-LGPL-2.1.txt", target = "legal/licenses/GNU-LGPL-2.1.txt" },
    { src = "licenses/GNU-LGPL-3.0.txt", target = "legal/licenses/GNU-LGPL-3.0.txt" },
]

[package.metadata.packager.nsis]
installer-icon = "assets/icons/icon.ico"
installMode = "currentUser"
languages = ["English", "Japanese"]
"#,
        )
        .unwrap();
        fs::write(
            root.join("Cargo.lock"),
            r#"version = 4

[[package]]
name = "wav-silence-normalizer"
version = "1.3.9"
"#,
        )
        .unwrap();

        let contract = load_project_contract_from_disk(root).unwrap();
        let err =
            resolve_synchronized_version(&[&contract.packager.version, &contract.lock_version])
                .unwrap_err();
        assert!(err.contains("not synchronized"), "{err}");
    }

    #[test]
    fn rejects_invalid_png_dimensions_and_corrupt_ico_files() {
        let temp = TempDir::new().unwrap();
        let icons = temp.path().join("assets").join("icons");
        fs::create_dir_all(&icons).unwrap();

        let make_png = |w: u32, h: u32| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&PNG_MAGIC);
            out.extend_from_slice(&13u32.to_be_bytes());
            out.extend_from_slice(b"IHDR");
            out.extend_from_slice(&w.to_be_bytes());
            out.extend_from_slice(&h.to_be_bytes());
            out.extend_from_slice(&[8, 6, 0, 0, 0]);
            out
        };
        let make_valid_ico = || -> Vec<u8> {
            let mut out = Vec::new();
            // ICONDIR: reserved=0, type=1, count=1
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            // ICONDIRENTRY: 32x32, size=4, offset=22
            out.extend_from_slice(&[32, 32, 0, 0]);
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&32u16.to_le_bytes());
            out.extend_from_slice(&4u32.to_le_bytes());
            out.extend_from_slice(&22u32.to_le_bytes());
            out.extend_from_slice(&[0, 1, 2, 3]);
            out
        };

        fs::write(icons.join("source.png"), make_png(1024, 1024)).unwrap();
        fs::write(icons.join("128x128.png"), make_png(128, 128)).unwrap();
        fs::write(icons.join("icon.ico"), make_valid_ico()).unwrap();
        assert_windows_icons(temp.path()).unwrap();

        // Wrong dimensions for 128x128.png
        fs::write(icons.join("128x128.png"), make_png(64, 64)).unwrap();
        let err = assert_windows_icons(temp.path()).unwrap_err();
        assert!(err.contains("128x128"), "{err}");

        // Restore valid PNG, break ICO with out-of-bounds entry
        fs::write(icons.join("128x128.png"), make_png(128, 128)).unwrap();
        let mut bad_ico = make_valid_ico();
        bad_ico.truncate(23); // declared 4 bytes at offset 22 -> needs 26 bytes
        fs::write(icons.join("icon.ico"), bad_ico).unwrap();
        let err = assert_windows_icons(temp.path()).unwrap_err();
        assert!(err.contains("out of bounds"), "{err}");
    }

    #[test]
    fn remove_release_output_rejects_paths_outside_repo_and_cleans_inside() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let outside = temp.path().join("outside");
        fs::create_dir_all(repo.join("release-assets")).unwrap();
        fs::write(repo.join("release-assets/item.bin"), b"data").unwrap();
        fs::create_dir_all(&outside).unwrap();

        let err = remove_release_output(&repo, "../outside").unwrap_err();
        assert!(err.contains("outside repository"), "{err}");
        assert!(outside.is_dir());

        assert!(remove_release_output(&repo, &outside.to_string_lossy()).is_err());
        assert!(outside.is_dir());

        remove_release_output(&repo, "release-assets").unwrap();
        assert!(!repo.join("release-assets").exists());
        // Calling again when absent succeeds cleanly.
        remove_release_output(&repo, "release-assets").unwrap();
    }

    #[test]
    fn parses_release_for_tag_strictly_rejecting_duplicates_and_invalid_types() {
        let ok = parse_release_for_tag_pages(
            &json!([[
                {"id": 10, "draft": false, "tag_name": "other"},
                {"id": 42, "draft": true, "tag_name": "v1.2.3"}
            ]])
            .to_string(),
            "v1.2.3",
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.id, 42);
        assert!(ok.draft);

        // Duplicate tag releases rejected
        let dup = parse_release_for_tag_pages(
            &json!([[
                {"id": 1, "draft": true, "tag_name": "t"},
                {"id": 2, "draft": true, "tag_name": "t"}
            ]])
            .to_string(),
            "t",
        )
        .unwrap_err();
        assert!(dup.contains("multiple releases"), "{dup}");

        // Non-numeric / zero id or non-bool draft rejected
        for bad in [
            json!([[{"id": true, "draft": true, "tag_name": "t"}]]),
            json!([[{"id": 0, "draft": true, "tag_name": "t"}]]),
            json!([[{"id": -1, "draft": true, "tag_name": "t"}]]),
            json!([[{"id": 5, "draft": "true", "tag_name": "t"}]]),
        ] {
            assert!(
                parse_release_for_tag_pages(&bad.to_string(), "t").is_err(),
                "expected invalid release payload to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn finds_commands_in_synthetic_path() {
        let temp = TempDir::new().unwrap();
        let tool = if cfg!(windows) {
            temp.path().join("fake-tool.exe")
        } else {
            temp.path().join("fake-tool")
        };
        fs::write(&tool, b"stub").unwrap();
        let joined = std::env::join_paths([temp.path()]).unwrap();

        let found = find_command_in_path("fake-tool", Some(joined.as_os_str()), None);
        assert!(found.is_some(), "expected fake-tool to be found in PATH");
        assert!(find_command_in_path("missing-tool", Some(joined.as_os_str()), None).is_none());
    }
}
