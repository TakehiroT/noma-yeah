//! Validates local release outputs against the version/naming/count contract and copies them
//! into `release-assets/`, ported from `scripts/collect-release-assets.py`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::dist_build::DIST_PROFILE;
use crate::release::contract::{expected_asset_names, parse_release_tag, TagKind};
use crate::{fs_safety, repo_root};

const USAGE: &str = "usage: cargo xtask collect-assets --tag <tag> [--bundle-dir <dir>] [--output-dir <dir>] [--manifest <path>]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectOptions {
    pub tag: String,
    pub bundle_dir: PathBuf,
    pub output_dir: PathBuf,
    pub cargo_manifest: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CargoManifest {
    package: PackageSection,
}

#[derive(Debug, Deserialize)]
struct PackageSection {
    version: String,
    metadata: Option<PackageMetadata>,
}

#[derive(Debug, Deserialize)]
struct PackageMetadata {
    packager: Option<PackagerMetadata>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackagerMetadata {
    #[serde(alias = "product-name", alias = "product_name")]
    product_name: Option<String>,
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let root = repo_root();
    let options = parse_args(args, &root)?;
    let copied = collect_release_assets(
        &options.tag,
        &options.bundle_dir,
        &options.output_dir,
        &options.cargo_manifest,
    )?;
    for path in copied {
        println!("{}", path.display());
    }
    Ok(())
}

pub fn parse_args(args: &[&str], root: &Path) -> Result<CollectOptions, String> {
    let mut tag: Option<String> = None;
    let mut bundle_dir: Option<PathBuf> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut cargo_manifest: Option<PathBuf> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--tag" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --tag\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--tag must not be empty\n{USAGE}"));
                }
                tag = Some((*value).to_owned());
                index += 2;
            }
            "--bundle-dir" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --bundle-dir\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--bundle-dir must not be empty\n{USAGE}"));
                }
                bundle_dir = Some(PathBuf::from(value));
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
            "--manifest" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --manifest\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--manifest must not be empty\n{USAGE}"));
                }
                cargo_manifest = Some(PathBuf::from(value));
                index += 2;
            }
            "--help" | "-h" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }

    let tag = tag.ok_or_else(|| format!("missing required --tag\n{USAGE}"))?;
    let resolve = |opt: Option<PathBuf>, default: PathBuf| -> Result<PathBuf, String> {
        match opt {
            Some(path) if path.is_absolute() => Ok(path),
            Some(path) => Ok(std::env::current_dir()
                .map_err(|error| format!("cannot resolve current directory: {error}"))?
                .join(path)),
            None => Ok(default),
        }
    };

    Ok(CollectOptions {
        tag,
        bundle_dir: resolve(
            bundle_dir,
            root.join("target").join(DIST_PROFILE).join("bundle"),
        )?,
        output_dir: resolve(output_dir, root.join("release-assets"))?,
        cargo_manifest: resolve(cargo_manifest, root.join("Cargo.toml"))?,
    })
}

fn read_manifest_metadata(cargo_manifest: &Path) -> Result<(String, String), String> {
    let contents = fs::read_to_string(cargo_manifest).map_err(|error| {
        format!(
            "cannot read Cargo manifest ({}): {error}",
            cargo_manifest.display()
        )
    })?;
    let manifest: CargoManifest = toml::from_str(&contents).map_err(|error| {
        format!(
            "cannot parse Cargo manifest ({}): {error}",
            cargo_manifest.display()
        )
    })?;

    let version = manifest.package.version.trim().to_owned();
    if version.is_empty() {
        return Err("Cargo package has no version".to_owned());
    }
    let product_name = manifest
        .package
        .metadata
        .and_then(|meta| meta.packager)
        .and_then(|packager| packager.product_name)
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            "[package.metadata.packager].product-name must be a non-empty string".to_owned()
        })?;
    Ok((version, product_name))
}

fn regular_files(
    directory: &Path,
    suffix: &str,
    label: &str,
    count: usize,
) -> Result<Vec<PathBuf>, String> {
    fs_safety::validate_tree(directory, &format!("{label} artifact directory"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(directory).map_err(|error| {
        format!(
            "cannot read {label} artifact directory ({}): {error}",
            directory.display()
        )
    })?;
    for entry_result in entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot inspect {label} artifact entry ({}): {error}",
                directory.display()
            )
        })?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(suffix))
        {
            paths.push(path);
        }
    }
    paths.sort();

    if paths.len() != count {
        return Err(format!(
            "{label} artifact count must be exactly {count}, found {}",
            paths.len()
        ));
    }
    for path in &paths {
        fs_safety::validate_regular_file(path, &format!("{label} artifact"), true)?;
    }
    Ok(paths)
}

/// Validates version synchronization, expected NSIS-only bundle outputs (1 NSIS + 1 relink kit),
/// and safely copies them into a freshly recreated `output_dir`.
pub fn collect_release_assets(
    tag: &str,
    bundle_dir: &Path,
    output_dir: &Path,
    cargo_manifest: &Path,
) -> Result<Vec<PathBuf>, String> {
    fs_safety::validate_regular_file(cargo_manifest, "Cargo manifest", true)?;
    fs_safety::validate_tree(bundle_dir, "release bundle")?;

    let version = parse_release_tag(tag, TagKind::AnySemver)?;
    let (cargo_version, product_name) = read_manifest_metadata(cargo_manifest)?;
    if cargo_version != version {
        return Err(format!(
            "release version mismatch: release tag={version:?}, Cargo package={cargo_version:?}"
        ));
    }

    let nsis = regular_files(&bundle_dir.join("nsis"), ".exe", "NSIS", 1)?;
    let kit = regular_files(&bundle_dir.join("relink-kit"), ".zip", "relink kit", 1)?;

    let expected: BTreeSet<String> = expected_asset_names(&product_name, version, tag)
        .into_iter()
        .collect();
    let mut sources: Vec<PathBuf> = Vec::with_capacity(nsis.len() + kit.len());
    sources.extend(nsis);
    sources.extend(kit);

    let mut actual: BTreeSet<String> = BTreeSet::new();
    for path in &sources {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("release asset has non-UTF-8 name: {}", path.display()))?;
        actual.insert(name.to_owned());
    }
    if actual != expected {
        return Err(format!(
            "release asset names do not match version/tag contract: expected={expected:?}, actual={actual:?}"
        ));
    }

    fs_safety::remove_dir_if_exists(output_dir, "release asset output")?;
    fs_safety::validate_directory_parent(output_dir, "release asset output")?;
    fs::create_dir(output_dir).map_err(|error| {
        format!(
            "cannot create release asset output directory ({}): {error}",
            output_dir.display()
        )
    })?;

    let mut copied: Vec<PathBuf> = Vec::with_capacity(sources.len());
    for source in &sources {
        let file_name = source
            .file_name()
            .ok_or_else(|| format!("release asset has no file name: {}", source.display()))?;
        let destination = output_dir.join(file_name);
        fs_safety::copy_regular_file(source, &destination, "release asset")?;
        copied.push(destination);
    }

    fs_safety::validate_tree(output_dir, "release asset output")?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        root: PathBuf,
        bundle: PathBuf,
        output: PathBuf,
        cargo: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let root = temp.path().to_path_buf();
            let bundle = root.join("bundle");
            let output = root.join("release-assets");
            let cargo = root.join("Cargo.toml");

            fs::write(
                &cargo,
                r#"[package]
name = "wav-silence-normalizer"
version = "1.2.3"

[package.metadata.packager]
product-name = "NomaYeah"
"#,
            )
            .unwrap();

            for relative in [
                "nsis/NomaYeah_1.2.3_x64-setup.exe",
                "relink-kit/v1.2.3-lgpl-relink-kit.zip",
            ] {
                let path = bundle.join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, relative.as_bytes()).unwrap();
            }

            Self {
                _temp: temp,
                root,
                bundle,
                output,
                cargo,
            }
        }

        fn collect(&self) -> Result<Vec<PathBuf>, String> {
            self.collect_from(&self.bundle, &self.output)
        }

        fn collect_from(&self, bundle: &Path, output: &Path) -> Result<Vec<PathBuf>, String> {
            collect_release_assets("v1.2.3", bundle, output, &self.cargo)
        }
    }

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

    // --- Ported from test_collect_release_assets.py (all 9 cases, updated for NSIS-only 2-asset contract) ---

    #[test]
    fn copies_expected_release_assets() {
        let fx = Fixture::new();
        let copied = fx.collect().unwrap();

        assert_eq!(copied.len(), 2);
        let mut names: Vec<String> = copied
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["NomaYeah_1.2.3_x64-setup.exe", "v1.2.3-lgpl-relink-kit.zip",]
        );
    }

    #[test]
    fn rejects_stale_or_extra_nsis_installer() {
        let fx = Fixture::new();
        let stale = fx.bundle.join("nsis").join("NomaYeah_0.9.0_x64-setup.exe");
        fs::write(&stale, b"stale").unwrap();

        let err = fx.collect().unwrap_err();
        assert!(err.contains("NSIS") && err.contains("exactly 1"), "{err}");
    }

    #[test]
    fn rejects_tag_and_cargo_version_mismatch() {
        let fx = Fixture::new();
        fs::write(
            &fx.cargo,
            r#"[package]
name = "wav-silence-normalizer"
version = "1.2.2"

[package.metadata.packager]
product-name = "NomaYeah"
"#,
        )
        .unwrap();

        let err = fx.collect().unwrap_err();
        assert!(err.contains("version mismatch"), "{err}");
    }

    #[test]
    fn rejects_unsupported_tag_format() {
        let fx = Fixture::new();
        for bad in ["wav-silence-normalizer-v1.2.3", "1.2.3"] {
            let err = collect_release_assets(bad, &fx.bundle, &fx.output, &fx.cargo).unwrap_err();
            assert!(err.contains("unsupported format"), "{bad}: {err}");
        }
    }

    #[test]
    fn rejects_unexpected_asset_name_contract() {
        let fx = Fixture::new();
        let original = fx.bundle.join("nsis").join("NomaYeah_1.2.3_x64-setup.exe");
        let renamed = fx
            .bundle
            .join("nsis")
            .join("Wrong Product_1.2.3_x64-setup.exe");
        fs::rename(&original, &renamed).unwrap();

        let err = fx.collect().unwrap_err();
        assert!(
            err.contains("asset names") && err.contains("version/tag contract"),
            "{err}"
        );
    }

    #[test]
    fn rejects_extra_relink_kit() {
        let fx = Fixture::new();
        let extra = fx.bundle.join("relink-kit").join("old-lgpl-relink-kit.zip");
        fs::write(&extra, b"stale").unwrap();

        let err = fx.collect().unwrap_err();
        assert!(
            err.contains("relink kit") && err.contains("exactly 1"),
            "{err}"
        );
    }

    #[test]
    fn rejects_bundle_through_reparse_parent() {
        let fx = Fixture::new();
        let actual_parent = fx.root.join("actual-parent");
        fs::create_dir(&actual_parent).unwrap();
        fs::rename(&fx.bundle, actual_parent.join("bundle")).unwrap();
        let linked_parent = fx.root.join("linked-parent");
        create_directory_link(&linked_parent, &actual_parent);

        let err = fx
            .collect_from(&linked_parent.join("bundle"), &fx.output)
            .unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn rejects_reparse_artifact_subdir() {
        let fx = Fixture::new();
        let actual_nsis = fx.root.join("actual-nsis");
        fs::rename(fx.bundle.join("nsis"), &actual_nsis).unwrap();
        create_directory_link(&fx.bundle.join("nsis"), &actual_nsis);

        let err = fx.collect().unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn rejects_output_through_reparse_parent() {
        let fx = Fixture::new();
        let actual_parent = fx.root.join("actual-output-parent");
        fs::create_dir(&actual_parent).unwrap();
        let linked_parent = fx.root.join("linked-output-parent");
        create_directory_link(&linked_parent, &actual_parent);

        let err = fx
            .collect_from(&fx.bundle, &linked_parent.join("release-assets"))
            .unwrap_err();
        assert!(err.contains("symlink or reparse point"), "{err}");
    }

    #[test]
    fn parses_collect_assets_cli_arguments() {
        let root = Path::new("D:/repo");
        let parsed = parse_args(&["--tag", "v1.4.2"], root).unwrap();
        assert_eq!(parsed.tag, "v1.4.2");
        assert_eq!(parsed.bundle_dir, root.join("target/dist/bundle"));
        assert_eq!(parsed.output_dir, root.join("release-assets"));
        assert_eq!(parsed.cargo_manifest, root.join("Cargo.toml"));

        assert!(parse_args(&[], root).is_err());
        assert!(parse_args(&["--", "--tag", "v1.4.2"], root).is_err());
    }
}
