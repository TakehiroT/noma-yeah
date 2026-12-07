//! Builds the release binaries (GUI + MCP server) and packages the Windows NSIS installer via `cargo-packager`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::dist_build::{self, AuditPolicy, DIST_PROFILE};
use crate::{fs_safety, repo_root, tool_command};

/// Main GUI executable binary name (without `.exe`).
pub const MAIN_BINARY_NAME: &str = "nomayeah";

/// Bundled companion MCP stdio server binary name (without `.exe`).
pub const MCP_BINARY_NAME: &str = "nomayeah-mcp";

/// Companion executables that must be declared alongside the main GUI executable in
/// `[package.metadata.packager].binaries` and shipped in the NSIS installer.
pub const REQUIRED_COMPANION_BINARIES: [&str; 1] = [MCP_BINARY_NAME];

/// Required `(source_path, installed_target_path)` legal documents bundled into the NSIS installer.
pub const REQUIRED_LEGAL_RESOURCES: [(&str, &str); 7] = [
    ("LICENSE", "legal/LICENSE-MIT.txt"),
    ("THIRD_PARTY_NOTICES.md", "legal/THIRD_PARTY_NOTICES.md"),
    ("docs/WINDOWS_RELINK.md", "legal/WINDOWS_RELINK.md"),
    ("licenses/GNU-GPL-3.0.txt", "legal/licenses/GNU-GPL-3.0.txt"),
    (
        "licenses/GNU-LGPL-2.0.txt",
        "legal/licenses/GNU-LGPL-2.0.txt",
    ),
    (
        "licenses/GNU-LGPL-2.1.txt",
        "legal/licenses/GNU-LGPL-2.1.txt",
    ),
    (
        "licenses/GNU-LGPL-3.0.txt",
        "legal/licenses/GNU-LGPL-3.0.txt",
    ),
];

const USAGE: &str = "usage: cargo xtask bundle [--out-dir <dir>]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleOptions {
    pub out_dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct CargoManifest {
    package: PackageSection,
}

#[derive(Debug, Deserialize)]
struct PackageSection {
    name: String,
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
    identifier: Option<String>,
    formats: Option<Vec<String>>,
    binaries: Option<Vec<PackagerBinary>>,
    resources: Option<Vec<PackagerResource>>,
    nsis: Option<PackagerNsis>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackagerBinary {
    path: String,
    #[serde(default)]
    main: bool,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PackagerResource {
    Mapped { src: String, target: String },
    Single(serde::de::IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackagerNsis {
    #[serde(alias = "installer-mode", alias = "installer_mode")]
    install_mode: Option<String>,
    languages: Option<Vec<String>>,
    #[serde(alias = "installer-icon", alias = "installer_icon")]
    installer_icon: Option<String>,
    template: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagerContract {
    pub package_name: String,
    pub version: String,
    pub product_name: String,
    pub identifier: String,
    pub main_binary_name: String,
    pub companion_binaries: Vec<String>,
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let root = repo_root();
    let options = parse_args(args, &root)?;
    let installer = build_nsis_bundle(&root, &options.out_dir)?;
    println!("{}", installer.display());
    Ok(())
}

pub fn parse_args(args: &[&str], root: &Path) -> Result<BundleOptions, String> {
    let mut out_dir: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "--out-dir" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for --out-dir\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("--out-dir must not be empty\n{USAGE}"));
                }
                out_dir = Some(PathBuf::from(value));
                index += 2;
            }
            "--help" | "-h" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }

    let out_dir = match out_dir {
        Some(path) if path.is_absolute() => path,
        Some(path) => std::env::current_dir()
            .map_err(|error| format!("cannot resolve current directory: {error}"))?
            .join(path),
        None => root.join("target").join(DIST_PROFILE).join("bundle"),
    };

    Ok(BundleOptions { out_dir })
}

/// Validates `[package.metadata.packager]` in `manifest_path` against the NSIS-only contract.
pub fn validate_packager_manifest(
    root: &Path,
    manifest_path: &Path,
) -> Result<PackagerContract, String> {
    fs_safety::validate_regular_file(manifest_path, "Cargo manifest", true)?;
    let contents = fs::read_to_string(manifest_path).map_err(|error| {
        format!(
            "cannot read Cargo manifest ({}): {error}",
            manifest_path.display()
        )
    })?;
    let manifest: CargoManifest = toml::from_str(&contents).map_err(|error| {
        format!(
            "cannot parse Cargo manifest ({}): {error}",
            manifest_path.display()
        )
    })?;

    let package_name = manifest.package.name.trim().to_owned();
    let version = manifest.package.version.trim().to_owned();
    if package_name.is_empty() {
        return Err("Cargo.toml [package].name must not be empty".to_owned());
    }
    if version.is_empty() {
        return Err("Cargo.toml [package].version must not be empty".to_owned());
    }

    let packager = manifest
        .package
        .metadata
        .and_then(|meta| meta.packager)
        .ok_or_else(|| "Cargo.toml is missing [package.metadata.packager]".to_owned())?;

    let product_name = packager
        .product_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "[package.metadata.packager].product-name must be non-empty".to_owned())?
        .to_owned();

    let identifier = packager
        .identifier
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "[package.metadata.packager].identifier must be non-empty".to_owned())?
        .to_owned();

    let formats = packager.formats.as_deref().ok_or_else(|| {
        "[package.metadata.packager].formats must be set to [\"nsis\"]".to_owned()
    })?;
    if formats != ["nsis"] {
        return Err(format!(
            "[package.metadata.packager].formats must be [\"nsis\"] (NSIS-only), found {formats:?}"
        ));
    }

    let nsis = packager
        .nsis
        .as_ref()
        .ok_or_else(|| "Cargo.toml is missing [package.metadata.packager.nsis]".to_owned())?;
    if nsis.install_mode.as_deref() != Some("currentUser") {
        return Err(format!(
            "[package.metadata.packager.nsis].installMode must be \"currentUser\", found {:?}",
            nsis.install_mode
        ));
    }
    let languages = nsis.languages.as_deref().unwrap_or(&[]);
    for required_lang in ["English", "Japanese"] {
        if !languages.iter().any(|lang| lang == required_lang) {
            return Err(format!(
                "[package.metadata.packager.nsis].languages must include {required_lang:?}, found {languages:?}"
            ));
        }
    }
    if let Some(icon) = &nsis.installer_icon {
        fs_safety::validate_regular_file(&root.join(icon), "NSIS installer icon", true)?;
    } else {
        return Err(
            "[package.metadata.packager.nsis].installer-icon must be configured".to_owned(),
        );
    }
    if let Some(template) = &nsis.template {
        fs_safety::validate_regular_file(&root.join(template), "NSIS template", true)?;
    }

    let binaries = packager.binaries.as_deref().ok_or_else(|| {
        "[package.metadata.packager].binaries must explicitly list the main and companion binaries"
            .to_owned()
    })?;
    let mut main_binaries: Vec<&str> = Vec::new();
    let mut companion_binaries: Vec<String> = Vec::new();
    let mut seen_binaries: BTreeSet<String> = BTreeSet::new();
    for binary in binaries {
        let name = binary.path.trim();
        if name.is_empty() {
            return Err("[package.metadata.packager].binaries contains an empty path".to_owned());
        }
        if !seen_binaries.insert(name.to_owned()) {
            return Err(format!(
                "[package.metadata.packager].binaries contains duplicate entry {name:?}"
            ));
        }
        if binary.main {
            main_binaries.push(name);
        } else {
            companion_binaries.push(name.to_owned());
        }
    }
    if main_binaries != [MAIN_BINARY_NAME] {
        return Err(format!(
            "[package.metadata.packager].binaries must declare exactly one main binary matching {MAIN_BINARY_NAME:?}, found {main_binaries:?}"
        ));
    }
    let main_binary_name = main_binaries[0].to_owned();
    for required_companion in REQUIRED_COMPANION_BINARIES {
        if !companion_binaries
            .iter()
            .any(|name| name == required_companion)
        {
            return Err(format!(
                "[package.metadata.packager].binaries is missing required companion binary {required_companion:?}"
            ));
        }
    }

    let resources = packager.resources.as_deref().unwrap_or(&[]);
    let mapped_resources: Vec<(&str, &str)> = resources
        .iter()
        .filter_map(|resource| match resource {
            PackagerResource::Mapped { src, target } => Some((src.as_str(), target.as_str())),
            PackagerResource::Single(_) => None,
        })
        .collect();
    for (src, target) in REQUIRED_LEGAL_RESOURCES {
        let present = mapped_resources
            .iter()
            .any(|(mapped_src, mapped_target)| *mapped_src == src && *mapped_target == target);
        if !present {
            return Err(format!(
                "[package.metadata.packager].resources is missing legal mapping {src:?} -> {target:?}"
            ));
        }
        fs_safety::validate_regular_file(&root.join(src), &format!("legal resource {src}"), true)?;
    }

    Ok(PackagerContract {
        package_name,
        version,
        product_name,
        identifier,
        main_binary_name,
        companion_binaries,
    })
}

/// Builds the pathless distribution binaries (GUI + MCP server via `--profile dist`), verifies
/// zero host personal paths / static CRT / bare PDB, packages `<out_dir>/nsis/<ProductName>_<version>_x64-setup.exe`,
/// and audits the bundled legal documents and resulting setup executable.
pub fn build_nsis_bundle(root: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    if !cfg!(windows) {
        return Err("NSIS bundling is supported on Windows only".to_owned());
    }

    let manifest_path = root.join("Cargo.toml");
    let built = dist_build::build_dist_binaries(root)?;
    let contract = built.contract;

    eprintln!("==> auditing bundled legal resources for host personal paths");
    for (src, _) in REQUIRED_LEGAL_RESOURCES {
        let legal_path = root.join(src);
        let report =
            dist_build::audit_file(&legal_path, &built.env, AuditPolicy::BUNDLED_ARTIFACT)?;
        if report.has_failure(AuditPolicy::BUNDLED_ARTIFACT) {
            return Err(format!(
                "bundled legal resource failed personal-path audit:\n{}",
                dist_build::format_audit_failure(&report, AuditPolicy::BUNDLED_ARTIFACT)
            ));
        }
    }

    ensure_clean_directory_path(out_dir, "bundle output directory")?;
    let staging = tempfile::Builder::new()
        .prefix(".packager-staging-")
        .tempdir_in(out_dir)
        .map_err(|error| {
            format!(
                "cannot create packager staging directory under {}: {error}",
                out_dir.display()
            )
        })?;

    eprintln!(
        "==> packaging NSIS installer (cargo packager --profile {DIST_PROFILE} --formats nsis --binaries-dir {})",
        built.dist_dir.display()
    );
    let packager_status = tool_command("cargo")
        .args([
            "packager",
            "--profile",
            DIST_PROFILE,
            "--formats",
            "nsis",
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .arg("--binaries-dir")
        .arg(&built.dist_dir)
        .arg("--out-dir")
        .arg(staging.path())
        .current_dir(root)
        .status()
        .map_err(|error| {
            format!("cannot start `cargo packager` (install cargo-packager first): {error}")
        })?;
    if !packager_status.success() {
        return Err(format!(
            "`cargo packager --profile {DIST_PROFILE} --formats nsis` failed ({packager_status})"
        ));
    }

    let raw_installer = find_packager_nsis_output(staging.path(), &contract)?;
    let nsis_dir = out_dir.join("nsis");
    fs_safety::remove_dir_if_exists(&nsis_dir, "NSIS output directory")?;
    fs::create_dir_all(&nsis_dir).map_err(|error| {
        format!(
            "cannot create NSIS output directory ({}): {error}",
            nsis_dir.display()
        )
    })?;
    fs_safety::validate_directory(&nsis_dir, "NSIS output directory")?;

    let expected_name = format!(
        "{}_{}_x64-setup.exe",
        contract.product_name, contract.version
    );
    let final_installer = nsis_dir.join(&expected_name);
    fs_safety::copy_regular_file(&raw_installer, &final_installer, "NSIS installer")?;
    fs_safety::validate_regular_file(&final_installer, "NSIS installer", true)?;
    fs_safety::validate_tree(&nsis_dir, "NSIS output directory")?;

    eprintln!("==> auditing generated NSIS setup binary for host personal paths");
    let installer_report =
        dist_build::audit_file(&final_installer, &built.env, AuditPolicy::BUNDLED_ARTIFACT)?;
    if installer_report.has_failure(AuditPolicy::BUNDLED_ARTIFACT) {
        return Err(format!(
            "generated NSIS installer failed personal-path audit:\n{}",
            dist_build::format_audit_failure(&installer_report, AuditPolicy::BUNDLED_ARTIFACT)
        ));
    }

    drop(staging);
    eprintln!("==> NSIS installer ready: {}", final_installer.display());
    Ok(final_installer)
}

fn ensure_clean_directory_path(dir: &Path, context: &str) -> Result<(), String> {
    let absolute = std::path::absolute(dir).map_err(|error| {
        format!(
            "{context} path cannot be resolved lexically ({}): {error}",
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
                "{context} ancestor cannot be inspected ({}): {error}",
                ancestor.display()
            )
        })?;
        if fs_safety::is_link_like(&metadata) {
            return Err(format!(
                "{context} path contains a symlink or reparse point: {}",
                ancestor.display()
            ));
        }
    }
    fs::create_dir_all(&absolute)
        .map_err(|error| format!("cannot create {context} ({}): {error}", absolute.display()))?;
    fs_safety::validate_directory(&absolute, context)?;
    Ok(())
}

fn find_packager_nsis_output(
    staging_dir: &Path,
    contract: &PackagerContract,
) -> Result<PathBuf, String> {
    let mut installers: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(staging_dir).map_err(|error| {
        format!(
            "cannot read packager staging directory ({}): {error}",
            staging_dir.display()
        )
    })?;
    for entry_result in entries {
        let entry = entry_result.map_err(|error| {
            format!(
                "cannot inspect packager staging entry ({}): {error}",
                staging_dir.display()
            )
        })?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".exe"))
        {
            installers.push(path);
        }
    }

    if installers.len() != 1 {
        return Err(format!(
            "expected exactly 1 NSIS installer in {}, found {}: {:?}",
            staging_dir.display(),
            installers.len(),
            installers
        ));
    }

    let installer = installers.remove(0);
    let actual_name = installer
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("non-UTF-8 installer file name: {}", installer.display()))?;
    let expected_raw_names = [
        format!(
            "{}_{}_x64-setup.exe",
            contract.product_name, contract.version
        ),
        format!(
            "{}_{}_x64-setup.exe",
            contract.main_binary_name, contract.version
        ),
        format!(
            "{}_{}_x64-setup.exe",
            contract.package_name, contract.version
        ),
    ];
    if !expected_raw_names.iter().any(|name| name == actual_name) {
        return Err(format!(
            "unexpected cargo-packager NSIS filename `{actual_name}`; expected one of {expected_raw_names:?}"
        ));
    }
    fs_safety::validate_regular_file(&installer, "raw NSIS installer", true)?;
    Ok(installer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn root_cargo_toml_satisfies_nsis_only_and_legal_resource_contract() {
        let root = repo_root();
        let contract = validate_packager_manifest(&root, &root.join("Cargo.toml")).unwrap();
        assert_eq!(contract.package_name, "wav-silence-normalizer");
        assert_eq!(contract.product_name, "NomaYeah");
        assert_eq!(contract.identifier, "io.github.nayuengin.nomayeah");
        assert_eq!(contract.main_binary_name, MAIN_BINARY_NAME);
        assert_eq!(contract.companion_binaries, vec![MCP_BINARY_NAME]);
    }

    #[test]
    fn rejects_non_nsis_formats_missing_binaries_or_missing_legal_resource() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("assets/icons")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("licenses")).unwrap();
        fs::write(root.join("assets/icons/icon.ico"), b"ico").unwrap();
        for (src, _) in REQUIRED_LEGAL_RESOURCES {
            fs::write(root.join(src), b"doc").unwrap();
        }

        let with_wix = r#"
[package]
name = "wav-silence-normalizer"
version = "1.4.2"

[package.metadata.packager]
product-name = "NomaYeah"
identifier = "io.github.nayuengin.nomayeah"
formats = ["nsis", "wix"]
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
"#;
        let manifest = root.join("Cargo.toml");
        fs::write(&manifest, with_wix).unwrap();
        let err = validate_packager_manifest(root, &manifest).unwrap_err();
        assert!(err.contains("NSIS-only"), "{err}");

        let nsis_only = with_wix.replace(r#"formats = ["nsis", "wix"]"#, r#"formats = ["nsis"]"#);

        let missing_mcp_binary =
            nsis_only.replace(r#"{ path = "nomayeah-mcp", main = false },"#, "");
        fs::write(&manifest, missing_mcp_binary).unwrap();
        let err = validate_packager_manifest(root, &manifest).unwrap_err();
        assert!(err.contains("nomayeah-mcp"), "{err}");

        let missing_legal = nsis_only.replace(
            r#"{ src = "docs/WINDOWS_RELINK.md", target = "legal/WINDOWS_RELINK.md" },"#,
            "",
        );
        fs::write(&manifest, missing_legal).unwrap();
        let err = validate_packager_manifest(root, &manifest).unwrap_err();
        assert!(err.contains("legal/WINDOWS_RELINK.md"), "{err}");
    }

    #[test]
    fn parses_bundle_cli_arguments() {
        let root = Path::new("D:/repo");
        let default = parse_args(&[], root).unwrap();
        assert_eq!(default.out_dir, root.join("target/dist/bundle"));

        let custom_dir = if cfg!(windows) {
            PathBuf::from(r"C:\custom\out")
        } else {
            PathBuf::from("/custom/out")
        };
        let custom_str = custom_dir.to_string_lossy().into_owned();
        let custom = parse_args(&["--out-dir", &custom_str], root).unwrap();
        assert_eq!(custom.out_dir, custom_dir);

        assert!(parse_args(&["--out-dir"], root).is_err());
        assert!(parse_args(&["--unknown"], root).is_err());
    }

    #[test]
    fn validates_staging_packager_output_filename_and_count() {
        let temp = TempDir::new().unwrap();
        let contract = PackagerContract {
            package_name: "wav-silence-normalizer".to_owned(),
            version: "1.4.2".to_owned(),
            product_name: "NomaYeah".to_owned(),
            identifier: "io.github.nayuengin.nomayeah".to_owned(),
            main_binary_name: MAIN_BINARY_NAME.to_owned(),
            companion_binaries: vec![MCP_BINARY_NAME.to_owned()],
        };

        assert!(find_packager_nsis_output(temp.path(), &contract).is_err());

        let expected = temp.path().join("NomaYeah_1.4.2_x64-setup.exe");
        fs::write(&expected, b"MZ-installer").unwrap();
        assert_eq!(
            find_packager_nsis_output(temp.path(), &contract).unwrap(),
            expected
        );

        fs::write(temp.path().join("extra.exe"), b"extra").unwrap();
        let err = find_packager_nsis_output(temp.path(), &contract).unwrap_err();
        assert!(err.contains("expected exactly 1"), "{err}");
    }
}
