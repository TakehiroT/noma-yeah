//! Synchronizes and strictly verifies GitHub Release assets against local `release-assets/`,
//! ported from `scripts/sync-release-assets.py`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::release::contract::{
    github_normalized_name, is_valid_sha256_digest, parse_release_tag, sha256_digest,
    validate_repo_slug, TagKind, EXPECTED_ASSET_COUNT,
};
use crate::{fs_safety, gh_command, repo_root};

const USAGE: &str = "usage: cargo xtask sync-assets <prepare|verify> --repo <owner/repo> --tag <tag> [--release-id <id>] [--asset-dir <dir>]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    Prepare,
    Verify,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOptions {
    pub action: SyncAction,
    pub repo: String,
    pub tag: String,
    pub release_id: Option<i64>,
    pub asset_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAsset {
    pub id: u64,
    pub name: String,
    pub size: u64,
    pub state: String,
    pub digest: Option<String>,
}

pub trait ReleaseAssetApi {
    fn release_id(&mut self, repo: &str, tag: &str) -> Result<u64, String>;
    fn list_assets(&mut self, repo: &str, release_id: u64) -> Result<Vec<Value>, String>;
    fn delete_asset(&mut self, repo: &str, asset_id: u64) -> Result<(), String>;
}

pub trait GhRunner {
    fn run(&mut self, args: &[&str]) -> Result<String, String>;
}

#[derive(Debug, Default)]
pub struct SystemGhRunner;

impl GhRunner for SystemGhRunner {
    fn run(&mut self, args: &[&str]) -> Result<String, String> {
        let output = gh_command().args(args).output().map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "GitHub CLI is unavailable".to_owned()
            } else {
                format!("cannot run GitHub CLI: {error}")
            }
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("exit code {}", output.status)
            } else {
                stderr
            };
            return Err(format!("GitHub API request failed: {detail}"));
        }
        String::from_utf8(output.stdout)
            .map_err(|error| format!("GitHub CLI output was not valid UTF-8: {error}"))
    }
}

pub struct GhReleaseAssetApi<R = SystemGhRunner> {
    runner: R,
}

impl GhReleaseAssetApi<SystemGhRunner> {
    pub fn new() -> Self {
        Self {
            runner: SystemGhRunner,
        }
    }
}

impl<R: GhRunner> GhReleaseAssetApi<R> {
    #[cfg(test)]
    pub fn with_runner(runner: R) -> Self {
        Self { runner }
    }

    fn run_json(&mut self, args: &[&str]) -> Result<Value, String> {
        let stdout = self.runner.run(args)?;
        serde_json::from_str(&stdout).map_err(|_| "GitHub API returned invalid JSON".to_owned())
    }
}

impl<R: GhRunner> ReleaseAssetApi for GhReleaseAssetApi<R> {
    fn release_id(&mut self, repo: &str, tag: &str) -> Result<u64, String> {
        let endpoint = format!(
            "repos/{repo}/releases/tags/{}",
            percent_encode_path_segment(tag)
        );
        let release = self.run_json(&["api", &endpoint])?;
        let obj = release
            .as_object()
            .ok_or_else(|| "GitHub release response is not an object".to_owned())?;
        obj.get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| "GitHub release response has no valid id".to_owned())
    }

    fn list_assets(&mut self, repo: &str, release_id: u64) -> Result<Vec<Value>, String> {
        let endpoint = format!("repos/{repo}/releases/{release_id}/assets?per_page=100");
        let pages = self.run_json(&["api", "--paginate", "--slurp", &endpoint])?;
        let page_list = pages.as_array().ok_or_else(|| {
            "GitHub release assets response has an invalid page structure".to_owned()
        })?;
        let mut assets: Vec<Value> = Vec::new();
        for page in page_list {
            let items = page.as_array().ok_or_else(|| {
                "GitHub release assets response has an invalid page structure".to_owned()
            })?;
            for asset in items {
                if !asset.is_object() {
                    return Err(
                        "GitHub release assets response contains an invalid asset".to_owned()
                    );
                }
                assets.push(asset.clone());
            }
        }
        Ok(assets)
    }

    fn delete_asset(&mut self, repo: &str, asset_id: u64) -> Result<(), String> {
        let endpoint = format!("repos/{repo}/releases/assets/{asset_id}");
        self.runner.run(&["api", "--method", "DELETE", &endpoint])?;
        Ok(())
    }
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let root = repo_root();
    let options = parse_args(args, &root)?;
    let mut api = GhReleaseAssetApi::new();
    match options.action {
        SyncAction::Prepare => prepare_release_assets(
            &options.repo,
            &options.tag,
            &options.asset_dir,
            &mut api,
            options.release_id,
        ),
        SyncAction::Verify => verify_release_assets(
            &options.repo,
            &options.tag,
            &options.asset_dir,
            &mut api,
            options.release_id,
        ),
    }
}

pub fn parse_args(args: &[&str], root: &Path) -> Result<SyncOptions, String> {
    let Some((first, rest)) = args.split_first() else {
        return Err(USAGE.to_owned());
    };
    let action = match *first {
        "prepare" => SyncAction::Prepare,
        "verify" => SyncAction::Verify,
        "--help" | "-h" => return Err(USAGE.to_owned()),
        other => return Err(format!("unknown sync-assets action `{other}`\n{USAGE}")),
    };

    let mut repo: Option<String> = None;
    let mut tag: Option<String> = None;
    let mut release_id: Option<i64> = None;
    let mut asset_dir: Option<PathBuf> = None;

    let mut index = 0;
    while index < rest.len() {
        match rest[index] {
            "--repo" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --repo\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--repo must not be empty\n{USAGE}"));
                }
                repo = Some((*value).to_owned());
                index += 2;
            }
            "--tag" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --tag\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--tag must not be empty\n{USAGE}"));
                }
                tag = Some((*value).to_owned());
                index += 2;
            }
            "--release-id" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --release-id\n{USAGE}"))?;
                let parsed = value.parse::<i64>().map_err(|_| {
                    format!("--release-id must be an integer, got `{value}`\n{USAGE}")
                })?;
                release_id = Some(parsed);
                index += 2;
            }
            "--asset-dir" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --asset-dir\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--asset-dir must not be empty\n{USAGE}"));
                }
                asset_dir = Some(PathBuf::from(value));
                index += 2;
            }
            "--help" | "-h" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }

    let repo = repo.ok_or_else(|| format!("missing required --repo\n{USAGE}"))?;
    let tag = tag.ok_or_else(|| format!("missing required --tag\n{USAGE}"))?;
    let asset_dir = match asset_dir {
        Some(path) if path.is_absolute() => path,
        Some(path) => std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(path),
        None => root.join("release-assets"),
    };

    Ok(SyncOptions {
        action,
        repo,
        tag,
        release_id,
        asset_dir,
    })
}

pub fn validate_repo_and_tag(repo: &str, tag: &str) -> Result<(), String> {
    validate_repo_slug(repo)?;
    parse_release_tag(tag, TagKind::AnySemver)?;
    Ok(())
}

/// Inspects `asset_dir` for the exact expected local release asset count, rejecting links and
/// zero-byte files, and returns `filename -> (size, "sha256:<hex>")`.
pub fn local_assets(asset_dir: &Path) -> Result<BTreeMap<String, (u64, String)>, String> {
    fs_safety::validate_tree(asset_dir, "local release assets")?;
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let dir_entries = fs::read_dir(asset_dir).map_err(|error| {
        format!(
            "cannot read local release assets ({}): {error}",
            asset_dir.display()
        )
    })?;
    for entry_result in dir_entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot inspect local release asset ({}): {error}",
                asset_dir.display()
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            format!(
                "local release asset has a non-UTF-8 name under {}",
                asset_dir.display()
            )
        })?;
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    if entries.len() != EXPECTED_ASSET_COUNT {
        return Err(format!(
            "local release asset count must be exactly {EXPECTED_ASSET_COUNT}, found {}",
            entries.len()
        ));
    }

    let mut assets: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for (name, path) in entries {
        let metadata = fs_safety::validate_regular_file(&path, "local release asset", true)?;
        if assets.contains_key(&name) {
            return Err(format!("duplicate local release asset name: {name}"));
        }
        let digest = sha256_digest(&path)?;
        assets.insert(name, (metadata.len(), digest));
    }
    Ok(assets)
}

/// Fetches and validates remote release assets from the API.
pub fn remote_assets(
    repo: &str,
    tag: &str,
    api: &mut impl ReleaseAssetApi,
    release_id: Option<i64>,
    require_uploaded: bool,
) -> Result<Vec<RemoteAsset>, String> {
    let resolved_id: u64 = match release_id {
        None => api.release_id(repo, tag)?,
        Some(id) if id > 0 => id as u64,
        Some(_) => return Err("GitHub release id must be a positive integer".to_owned()),
    };

    let raw_assets = api.list_assets(repo, resolved_id)?;
    parse_remote_assets(&raw_assets, require_uploaded)
}

pub fn parse_remote_assets(
    raw_assets: &[Value],
    require_uploaded: bool,
) -> Result<Vec<RemoteAsset>, String> {
    let mut parsed: Vec<RemoteAsset> = Vec::with_capacity(raw_assets.len());
    let mut ids: HashSet<u64> = HashSet::new();
    let mut names: HashSet<String> = HashSet::new();

    for asset in raw_assets {
        let obj = asset
            .as_object()
            .ok_or_else(|| "GitHub release assets response contains an invalid asset".to_owned())?;
        let asset_id = obj
            .get("id")
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| "GitHub release asset has no valid id".to_owned())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "GitHub release asset has no valid name".to_owned())?
            .to_owned();
        let size = obj
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("GitHub release asset has no valid size: {name:?}"))?;
        let state = obj
            .get("state")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("GitHub release asset has no valid state: {name:?}"))?
            .to_owned();
        let digest = obj
            .get("digest")
            .and_then(Value::as_str)
            .filter(|d| is_valid_sha256_digest(d))
            .map(str::to_owned);

        if require_uploaded && state != "uploaded" {
            return Err(format!(
                "GitHub release asset is not in uploaded state: {name:?} ({state:?})"
            ));
        }
        if require_uploaded && digest.is_none() {
            return Err(format!(
                "GitHub release asset has no valid SHA-256 digest: {name:?}"
            ));
        }
        if !ids.insert(asset_id) || !names.insert(name.clone()) {
            return Err("GitHub release assets contain a duplicate id or name".to_owned());
        }
        parsed.push(RemoteAsset {
            id: asset_id,
            name,
            size,
            state,
            digest,
        });
    }

    Ok(parsed)
}

/// Deletes any remote release asset that is unexpected (not matching local normalized names)
/// or incomplete (`state != "uploaded"`, `size == 0`, or missing valid SHA-256 digest).
pub fn prepare_release_assets(
    repo: &str,
    tag: &str,
    asset_dir: &Path,
    api: &mut impl ReleaseAssetApi,
    release_id: Option<i64>,
) -> Result<(), String> {
    validate_repo_and_tag(repo, tag)?;
    let expected = local_assets(asset_dir)?;
    let expected_normalized_names: HashSet<String> = expected
        .keys()
        .map(|name| github_normalized_name(name))
        .collect();

    for asset in remote_assets(repo, tag, api, release_id, false)? {
        let is_expected = expected_normalized_names.contains(&github_normalized_name(&asset.name));
        let is_complete = asset.state == "uploaded" && asset.size > 0 && asset.digest.is_some();
        if !is_expected || !is_complete {
            api.delete_asset(repo, asset.id)?;
            let reason = if is_expected {
                "incomplete"
            } else {
                "unexpected"
            };
            println!("Deleted {reason} remote release asset: {:?}", asset.name);
        }
    }
    Ok(())
}

/// Verifies that the remote release contains the exact expected number of uploaded, non-empty
/// assets whose normalized names, byte sizes, and SHA-256 digests match `asset_dir`.
pub fn verify_release_assets(
    repo: &str,
    tag: &str,
    asset_dir: &Path,
    api: &mut impl ReleaseAssetApi,
    release_id: Option<i64>,
) -> Result<(), String> {
    validate_repo_and_tag(repo, tag)?;
    let expected = local_assets(asset_dir)?;
    let mut expected_normalized: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for (name, metadata) in &expected {
        let normalized = github_normalized_name(name);
        if expected_normalized
            .insert(normalized.clone(), metadata.clone())
            .is_some()
        {
            return Err(format!(
                "local release assets collide after GitHub normalization: {normalized}"
            ));
        }
    }

    let actual = remote_assets(repo, tag, api, release_id, true)?;
    if actual.iter().any(|asset| asset.size == 0) {
        return Err("remote release assets must all be non-empty".to_owned());
    }

    let mut actual_normalized: BTreeMap<String, (u64, String)> = BTreeMap::new();
    for asset in &actual {
        let digest = asset.digest.clone().ok_or_else(|| {
            format!(
                "GitHub release asset has no valid SHA-256 digest: {:?}",
                asset.name
            )
        })?;
        actual_normalized.insert(github_normalized_name(&asset.name), (asset.size, digest));
    }

    if actual.len() != EXPECTED_ASSET_COUNT || actual_normalized != expected_normalized {
        return Err(format!(
            "remote release asset mismatch: expected={expected_normalized:?}, actual={actual_normalized:?}"
        ));
    }
    println!(
        "Verified exactly {EXPECTED_ASSET_COUNT} size- and SHA-256-matched GitHub Release assets"
    );
    Ok(())
}

fn percent_encode_path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::contract::sha256_bytes;
    use serde_json::json;
    use tempfile::TempDir;

    struct MockGhRunner {
        calls: Vec<Vec<String>>,
        result: Result<String, String>,
    }

    impl MockGhRunner {
        fn returning(result: Result<String, String>) -> Self {
            Self {
                calls: Vec::new(),
                result,
            }
        }
    }

    impl GhRunner for MockGhRunner {
        fn run(&mut self, args: &[&str]) -> Result<String, String> {
            self.calls
                .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            self.result.clone()
        }
    }

    struct MockApi {
        release_id_result: Result<u64, String>,
        release_id_calls: Vec<(String, String)>,
        list_assets_result: Result<Vec<Value>, String>,
        list_assets_calls: Vec<(String, u64)>,
        delete_asset_result: Result<(), String>,
        delete_asset_calls: Vec<(String, u64)>,
    }

    impl MockApi {
        fn new() -> Self {
            Self {
                release_id_result: Ok(42),
                release_id_calls: Vec::new(),
                list_assets_result: Ok(Vec::new()),
                list_assets_calls: Vec::new(),
                delete_asset_result: Ok(()),
                delete_asset_calls: Vec::new(),
            }
        }
    }

    impl ReleaseAssetApi for MockApi {
        fn release_id(&mut self, repo: &str, tag: &str) -> Result<u64, String> {
            self.release_id_calls
                .push((repo.to_owned(), tag.to_owned()));
            self.release_id_result.clone()
        }

        fn list_assets(&mut self, repo: &str, release_id: u64) -> Result<Vec<Value>, String> {
            self.list_assets_calls.push((repo.to_owned(), release_id));
            self.list_assets_result.clone()
        }

        fn delete_asset(&mut self, repo: &str, asset_id: u64) -> Result<(), String> {
            self.delete_asset_calls.push((repo.to_owned(), asset_id));
            self.delete_asset_result.clone()
        }
    }

    struct Fixture {
        _temp: TempDir,
        assets: PathBuf,
        local_sizes: Vec<(&'static str, usize)>,
        api: MockApi,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let assets = temp.path().join("release-assets");
            fs::create_dir(&assets).unwrap();
            let local_sizes = vec![
                ("WAV Silence Normalizer_1.2.3_x64-setup.exe", 13),
                ("v1.2.3-lgpl-relink-kit.zip", 14),
            ];
            for &(name, size) in &local_sizes {
                fs::write(assets.join(name), vec![b'x'; size]).unwrap();
            }
            Self {
                _temp: temp,
                assets,
                local_sizes,
                api: MockApi::new(),
            }
        }

        fn remote(&self, name: &str, asset_id: u64, size: usize) -> Value {
            let digest = format!("sha256:{}", sha256_bytes(&vec![b'x'; size]));
            json!({
                "id": asset_id,
                "name": name,
                "size": size,
                "state": "uploaded",
                "digest": digest,
            })
        }

        fn exact_remote(&self) -> Vec<Value> {
            self.local_sizes
                .iter()
                .enumerate()
                .map(|(index, &(name, size))| self.remote(name, (index + 1) as u64, size))
                .collect()
        }
    }

    // --- Ported from GhReleaseAssetApiTests (3 cases) ---

    #[test]
    fn lists_every_paginated_rest_asset() {
        let first = json!({"id": 1, "name": "first", "size": 1});
        let second = json!({"id": 2, "name": "second", "size": 2});
        let payload = serde_json::to_string(&json!([[first], [second]])).unwrap();
        let mut api = GhReleaseAssetApi::with_runner(MockGhRunner::returning(Ok(payload)));

        let assets = api.list_assets("owner/repo", 42).unwrap();
        assert_eq!(assets, vec![first, second]);
        assert_eq!(
            api.runner.calls,
            vec![vec![
                "api",
                "--paginate",
                "--slurp",
                "repos/owner/repo/releases/42/assets?per_page=100",
            ]]
        );
    }

    #[test]
    fn deletes_only_through_release_assets_rest_endpoint() {
        let mut api = GhReleaseAssetApi::with_runner(MockGhRunner::returning(Ok(String::new())));
        api.delete_asset("owner/repo", 99).unwrap();

        assert_eq!(
            api.runner.calls,
            vec![vec![
                "api",
                "--method",
                "DELETE",
                "repos/owner/repo/releases/assets/99",
            ]]
        );
    }

    #[test]
    fn cli_api_failure_becomes_runtime_failure() {
        let mut api = GhReleaseAssetApi::with_runner(MockGhRunner::returning(Err(
            "GitHub API request failed: mock failure".to_owned(),
        )));
        let err = api.release_id("owner/repo", "v1.2.3").unwrap_err();
        assert!(err.contains("mock failure"), "{err}");
    }

    #[test]
    fn validate_repo_and_tag_rejects_retired_tag_prefix() {
        validate_repo_and_tag("nayuengin/noma-yeah", "v1.4.2").unwrap();
        let err = validate_repo_and_tag("nayuengin/noma-yeah", "wav-silence-normalizer-v1.4.2")
            .unwrap_err();
        assert!(err.contains("unsupported format"), "{err}");
    }

    // --- Ported from RemoteReleaseAssetContractTests (17 cases) ---

    #[test]
    fn prepare_deletes_every_unexpected_existing_asset() {
        let mut fx = Fixture::new();
        let (expected_name, expected_size) = fx.local_sizes[0];
        fx.api.list_assets_result = Ok(vec![
            fx.remote(expected_name, 1, expected_size),
            json!({
                "id": 99,
                "name": "obsolete-installer.exe",
                "size": 20,
                "state": "uploaded",
                "digest": format!("sha256:{}", "1".repeat(64)),
            }),
            json!({
                "id": 100,
                "name": "old-checksums.txt",
                "size": 30,
                "state": "uploaded",
                "digest": format!("sha256:{}", "2".repeat(64)),
            }),
        ]);

        prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();

        assert_eq!(
            fx.api.delete_asset_calls,
            vec![
                ("owner/repo".to_owned(), 99),
                ("owner/repo".to_owned(), 100),
            ]
        );
    }

    #[test]
    fn prepare_keeps_expected_same_name_for_upload_clobber() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(fx.exact_remote());

        prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();

        assert!(fx.api.delete_asset_calls.is_empty());
    }

    #[test]
    fn prepare_deletes_starter_asset_with_expected_name() {
        let mut fx = Fixture::new();
        let (expected_name, _) = fx.local_sizes[0];
        fx.api.list_assets_result = Ok(vec![json!({
            "id": 7,
            "name": expected_name,
            "size": 0,
            "state": "starter",
        })]);

        prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();

        assert_eq!(
            fx.api.delete_asset_calls,
            vec![("owner/repo".to_owned(), 7)]
        );
    }

    #[test]
    fn explicit_release_id_supports_draft_release_assets() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(Vec::new());

        prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, Some(314)).unwrap();

        assert!(fx.api.release_id_calls.is_empty());
        assert_eq!(
            fx.api.list_assets_calls,
            vec![("owner/repo".to_owned(), 314)]
        );
    }

    #[test]
    fn rejects_invalid_explicit_release_id_before_api_access() {
        let mut fx = Fixture::new();
        let err = prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, Some(0))
            .unwrap_err();

        assert!(err.contains("positive integer"), "{err}");
        assert!(fx.api.release_id_calls.is_empty());
        assert!(fx.api.list_assets_calls.is_empty());
    }

    #[test]
    fn verify_rejects_post_upload_name_count_or_size_mismatch() {
        let mut fx = Fixture::new();
        let exact = fx.exact_remote();

        let mut size_mismatch = exact.clone();
        size_mismatch[0]["size"] = json!(size_mismatch[0]["size"].as_u64().unwrap() + 1);

        let mut name_mismatch = exact.clone();
        name_mismatch[0]["name"] = json!("unexpected-installer.exe");

        let count_mismatch = exact[..exact.len() - 1].to_vec();

        for (label, remote) in [
            ("size", size_mismatch),
            ("name", name_mismatch),
            ("count", count_mismatch),
        ] {
            fx.api.list_assets_result = Ok(remote);
            let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
                .unwrap_err();
            assert!(
                err.contains("remote release asset mismatch"),
                "{label}: {err}"
            );
        }
    }

    #[test]
    fn api_failure_is_fail_closed() {
        let mut fx = Fixture::new();
        fx.api.release_id_result = Err("mock API failure".to_owned());

        let err = prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("mock API failure"), "{err}");
    }

    #[test]
    fn verify_accepts_exact_expected_nonzero_size_matched_assets() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(fx.exact_remote());

        verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();
    }

    #[test]
    fn verify_accepts_githubs_dot_normalized_asset_names() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(fx
            .local_sizes
            .iter()
            .enumerate()
            .map(|(index, &(name, size))| {
                fx.remote(&name.replace(' ', "."), (index + 1) as u64, size)
            })
            .collect());

        verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();
    }

    #[test]
    fn verify_still_rejects_a_genuinely_different_name() {
        let mut fx = Fixture::new();
        let mut remote = fx.exact_remote();
        remote[0]["name"] = json!("totally-unexpected-installer.exe");
        fx.api.list_assets_result = Ok(remote);

        let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("remote release asset mismatch"), "{err}");
    }

    #[test]
    fn prepare_keeps_githubs_dot_normalized_expected_asset() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(fx
            .local_sizes
            .iter()
            .enumerate()
            .map(|(index, &(name, size))| {
                fx.remote(&name.replace(' ', "."), (index + 1) as u64, size)
            })
            .collect());

        prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None).unwrap();

        assert!(fx.api.delete_asset_calls.is_empty());
    }

    #[test]
    fn verify_rejects_zero_byte_remote_asset() {
        let mut fx = Fixture::new();
        let mut remote = fx.exact_remote();
        remote[0]["size"] = json!(0);
        fx.api.list_assets_result = Ok(remote);

        let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("must all be non-empty"), "{err}");
    }

    #[test]
    fn verify_rejects_same_size_asset_with_different_digest() {
        let mut fx = Fixture::new();
        let mut remote = fx.exact_remote();
        remote[0]["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
        fx.api.list_assets_result = Ok(remote);

        let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("remote release asset mismatch"), "{err}");
    }

    #[test]
    fn verify_rejects_missing_remote_digest() {
        let mut fx = Fixture::new();
        let mut remote = fx.exact_remote();
        remote[0].as_object_mut().unwrap().remove("digest");
        fx.api.list_assets_result = Ok(remote);

        let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("SHA-256 digest"), "{err}");
    }

    #[test]
    fn verify_rejects_starter_asset() {
        let mut fx = Fixture::new();
        let mut remote = fx.exact_remote();
        remote[0]["state"] = json!("starter");
        remote[0].as_object_mut().unwrap().remove("digest");
        fx.api.list_assets_result = Ok(remote);

        let err = verify_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("not in uploaded state"), "{err}");
    }

    #[test]
    fn rejects_zero_byte_local_asset_before_api_access() {
        let mut fx = Fixture::new();
        fs::write(fx.assets.join(fx.local_sizes[0].0), b"").unwrap();

        let err = prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();

        assert!(err.contains("non-empty regular file"), "{err}");
        assert!(fx.api.release_id_calls.is_empty());
    }

    #[test]
    fn delete_api_failure_is_fail_closed() {
        let mut fx = Fixture::new();
        fx.api.list_assets_result = Ok(vec![json!({
            "id": 99,
            "name": "obsolete-installer.exe",
            "size": 20,
            "state": "uploaded",
            "digest": format!("sha256:{}", "1".repeat(64)),
        })]);
        fx.api.delete_asset_result = Err("mock delete failure".to_owned());

        let err = prepare_release_assets("owner/repo", "v1.2.3", &fx.assets, &mut fx.api, None)
            .unwrap_err();
        assert!(err.contains("mock delete failure"), "{err}");
    }

    // --- GitHub Release REST API JSON compatibility test (§6.2(B)) ---

    /// Synthetic fixture modeled on the `gh api repos/<owner>/<repo>/releases/<id>/assets?per_page=100`
    /// slurped array-of-pages response schema for a v1.3.0 release with legacy MSI assets.
    const V1_3_0_RELEASE_ASSETS_SLURPED_JSON: &str = r#"[
      [
        {
          "url": "https://api.github.com/repos/nayuengin/noma-yeah/releases/assets/200001",
          "id": 200001,
          "node_id": "RA_synthetic_asset_01",
          "name": "v1.3.0-lgpl-relink-kit.zip",
          "label": "",
          "uploader": { "login": "nayuengin", "id": 100001, "type": "User" },
          "content_type": "application/zip",
          "state": "uploaded",
          "size": 10832462,
          "digest": "sha256:0acbb92e31ca0cc77ac608ce72cd898ceeee5a736b766bbe2fd98b03a57f44ce",
          "download_count": 0,
          "created_at": "2026-10-02T09:20:01Z",
          "updated_at": "2026-10-02T09:20:02Z"
        },
        {
          "url": "https://api.github.com/repos/nayuengin/noma-yeah/releases/assets/200002",
          "id": 200002,
          "node_id": "RA_synthetic_asset_02",
          "name": "WAV.Silence.Normalizer_1.3.0_x64-setup.exe",
          "label": "",
          "uploader": { "login": "nayuengin", "id": 100001, "type": "User" },
          "content_type": "application/x-msdownload",
          "state": "uploaded",
          "size": 2091950,
          "digest": "sha256:b4877a582714090ee1df9dc86bb2969da654fcdd2ac12e4291a2a19c74ea3cc8",
          "download_count": 0,
          "created_at": "2026-10-02T09:20:01Z",
          "updated_at": "2026-10-02T09:20:02Z"
        },
        {
          "url": "https://api.github.com/repos/nayuengin/noma-yeah/releases/assets/200003",
          "id": 200003,
          "node_id": "RA_synthetic_asset_03",
          "name": "WAV.Silence.Normalizer_1.3.0_x64_en-US.msi",
          "label": "",
          "uploader": { "login": "nayuengin", "id": 100001, "type": "User" },
          "content_type": "application/octet-stream",
          "state": "uploaded",
          "size": 2822144,
          "digest": "sha256:df72b0ea8e6d8847bbcc7ce0930c9f71d09aac7f81a69e45068f3e12dcaf9849",
          "download_count": 0,
          "created_at": "2026-10-02T09:20:01Z",
          "updated_at": "2026-10-02T09:20:02Z"
        },
        {
          "url": "https://api.github.com/repos/nayuengin/noma-yeah/releases/assets/200004",
          "id": 200004,
          "node_id": "RA_synthetic_asset_04",
          "name": "WAV.Silence.Normalizer_1.3.0_x64_ja-JP.msi",
          "label": "",
          "uploader": { "login": "nayuengin", "id": 100001, "type": "User" },
          "content_type": "application/octet-stream",
          "state": "uploaded",
          "size": 2822144,
          "digest": "sha256:ef5057b71935d2b2298248f6426bc5d3008bfb8b19507997daaf9b622f85914f",
          "download_count": 0,
          "created_at": "2026-10-02T09:20:01Z",
          "updated_at": "2026-10-02T09:20:02Z"
        }
      ]
    ]"#;

    #[test]
    fn parses_real_v1_3_0_release_json_and_reconciles_under_nsis_only_contract() {
        // 1. Parse slurped GitHub API JSON via GhReleaseAssetApi.
        let mut gh_api = GhReleaseAssetApi::with_runner(MockGhRunner::returning(Ok(
            V1_3_0_RELEASE_ASSETS_SLURPED_JSON.to_owned(),
        )));
        let raw_assets = gh_api.list_assets("nayuengin/noma-yeah", 100001).unwrap();
        let parsed = parse_remote_assets(&raw_assets, true).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].id, 200001);
        assert_eq!(
            parsed[0].digest.as_deref(),
            Some("sha256:0acbb92e31ca0cc77ac608ce72cd898ceeee5a736b766bbe2fd98b03a57f44ce")
        );
        assert_eq!(parsed[1].name, "WAV.Silence.Normalizer_1.3.0_x64-setup.exe");
        assert_eq!(parsed[1].size, 2_091_950);

        // 2. Under NSIS-only 2-asset local dir, `prepare` preserves the dot-normalized NSIS exe
        //    and relink kit from v1.3.0, and deletes only the two legacy MSI assets.
        let temp = TempDir::new().unwrap();
        let local_dir = temp.path().join("release-assets");
        fs::create_dir(&local_dir).unwrap();
        let nsis_bytes = b"fake-nsis-payload";
        let kit_bytes = b"fake-kit-payload";
        fs::write(
            local_dir.join("WAV Silence Normalizer_1.3.0_x64-setup.exe"),
            nsis_bytes,
        )
        .unwrap();
        fs::write(local_dir.join("v1.3.0-lgpl-relink-kit.zip"), kit_bytes).unwrap();

        let mut api = MockApi::new();
        api.list_assets_result = Ok(raw_assets.clone());
        prepare_release_assets(
            "nayuengin/noma-yeah",
            "v1.3.0",
            &local_dir,
            &mut api,
            Some(100001),
        )
        .unwrap();
        assert_eq!(
            api.delete_asset_calls,
            vec![
                ("nayuengin/noma-yeah".to_owned(), 200003),
                ("nayuengin/noma-yeah".to_owned(), 200004),
            ]
        );

        // 3. `verify` succeeds against the same GitHub schema with dot-normalized NSIS name
        //    once only the 2 expected assets remain and their sizes/digests match.
        let mut two_asset_v1_3_0_schema = vec![raw_assets[0].clone(), raw_assets[1].clone()];
        two_asset_v1_3_0_schema[0]["size"] = json!(kit_bytes.len());
        two_asset_v1_3_0_schema[0]["digest"] = json!(format!("sha256:{}", sha256_bytes(kit_bytes)));
        two_asset_v1_3_0_schema[1]["size"] = json!(nsis_bytes.len());
        two_asset_v1_3_0_schema[1]["digest"] =
            json!(format!("sha256:{}", sha256_bytes(nsis_bytes)));
        api.list_assets_result = Ok(two_asset_v1_3_0_schema);

        verify_release_assets(
            "nayuengin/noma-yeah",
            "v1.3.0",
            &local_dir,
            &mut api,
            Some(100001),
        )
        .unwrap();
    }

    #[test]
    fn parses_sync_assets_cli_arguments() {
        let root = Path::new("D:/repo");
        let parsed = parse_args(
            &[
                "verify",
                "--repo",
                "nayuengin/noma-yeah",
                "--tag",
                "v1.4.2",
                "--release-id",
                "123",
            ],
            root,
        )
        .unwrap();
        assert_eq!(parsed.action, SyncAction::Verify);
        assert_eq!(parsed.repo, "nayuengin/noma-yeah");
        assert_eq!(parsed.tag, "v1.4.2");
        assert_eq!(parsed.release_id, Some(123));
        assert_eq!(parsed.asset_dir, root.join("release-assets"));

        assert!(parse_args(&["invalid", "--repo", "o/r", "--tag", "t"], root).is_err());
        assert!(parse_args(&["prepare", "--", "--repo", "o/r", "--tag", "t"], root).is_err());
    }
}
