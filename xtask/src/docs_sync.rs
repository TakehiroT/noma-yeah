//! Mechanical drift-prevention checks and canonical fact extraction (`docs-sync` / `doc-facts`).
//!
//! Extracts single-source-of-truth facts directly from code and Cargo manifests, then
//! verifies that user-facing documentation, installer metadata, GitHub label/Renovate
//! configuration, and (once present) the documentation site under `site/` match those facts.
//!
//! Checked dimensions:
//! 1. Locale layout & legacy path abolition (`README.md` = Japanese default, `README.en.md` =
//!    English with explicit Japanese-only GUI notice, `README.ja.md` and `site/ja/` absent).
//! 2. Version consistency (`Cargo.toml`, `Cargo.lock`, NSIS installer template/config,
//!    `CHANGELOG.md`, `README.md`, `README.en.md`).
//! 3. MCP tool count, read-only/write split, exact tool names, resource URIs, and prompt
//!    names (`src/mcp/tools.rs` & `src/mcp/mod.rs` vs `docs/MCP_REFERENCE.md`, `README.md`,
//!    `README.en.md`, `AGENTS.md`, optional `CLAUDE.md`, `.github/ISSUE_TEMPLATE/config.yml`).
//! 4. Supported input/output audio, WAV sample, and artwork formats (`src/pipeline/mod.rs`,
//!    `src/metadata/model.rs`, `src/selection.rs`, `src/audio/silence.rs`, `src/mcp/mod.rs`
//!    vs `README.md`, `README.en.md`, `docs/MCP_REFERENCE.md`, `docs/WAV_PRESERVATION.md`).
//! 5. MSRV (`Cargo.toml` + `xtask/Cargo.toml` vs `rust-toolchain.toml`, `README.md`,
//!    `README.en.md`, `CONTRIBUTING.md`, `docs/WINDOWS_RELINK.md`, `AGENTS.md`).
//! 6. Persistent data locations (`src/metadata/journal.rs`, `src/preset.rs`, `src/ui/theme.rs`
//!    vs `README.md`, `README.en.md`, `docs/MCP_REFERENCE.md`, `SECURITY.md`, `AGENTS.md`,
//!    optional `CLAUDE.md`).
//! 7. Pinned LGPL crate versions (`Cargo.lock` vs `docs/WINDOWS_RELINK.md`, `README*.md`).
//! 8. GitHub operational config consistency (Renovate vs Dependabot removal; all labels
//!    referenced by `renovate.json`, `labeler.yml`, `release.yml`, and `ISSUE_TEMPLATE/*.yml`
//!    exist in `.github/labels.yml`).
//! 9. Documentation site (`site/`) synchronization when `site/` exists (`facts.json`,
//!    `robots.txt`, `sitemap.xml`, `llms.txt`, `llms-full.txt`, `search-index.json`,
//!    JA root / `en/` page parity, HTML `lang`/`canonical`/`hreflang`/`og:url`,
//!    English Japanese-only GUI notice, relative link/asset/search-index & placeholder checks,
//!    MCP tools/resources/prompts, supported formats, WAV bit depths, MSRV, persistent data
//!    paths, LGPL crate versions, and font OFL notice).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::release::contract::APPROVED_RELEASE_REPOSITORY;
use crate::repo_root;

const DOCS_SYNC_USAGE: &str = "usage: cargo xtask docs-sync";
const DOC_FACTS_USAGE: &str = "usage: cargo xtask doc-facts";

/// Canonical README & site locale paths (Japanese default at root; English secondary).
const README_JA: &str = "README.md";
const README_EN: &str = "README.en.md";
const LEGACY_README_JA: &str = "README.ja.md";
const SITE_EN_PREFIX: &str = "en/";
const LEGACY_SITE_JA_DIR: &str = "site/ja";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocFacts {
    pub product_name: String,
    pub package_name: String,
    pub identifier: String,
    pub version: String,
    pub release_repository: String,
    pub installer_asset_pattern: String,
    pub relink_kit_asset_pattern: String,
    pub msrv: MsrvFacts,
    pub mcp: McpFacts,
    pub formats: FormatFacts,
    pub data_paths: DataPathFacts,
    pub lgpl_crates: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MsrvFacts {
    pub app: String,
    pub xtask: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpToolFact {
    pub name: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpFacts {
    pub total_tools: usize,
    pub read_only_tools: usize,
    pub write_tools: usize,
    pub tools: Vec<McpToolFact>,
    pub resources: Vec<String>,
    pub prompts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormatFacts {
    pub convert_input: Vec<String>,
    pub convert_output: Vec<String>,
    pub metadata_edit: Vec<String>,
    pub artwork_input: Vec<String>,
    pub wav_pcm_bits: Vec<u16>,
    pub wav_float_bits: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DataPathFacts {
    pub override_env: String,
    pub presets_path: String,
    pub ui_prefs_path: String,
    pub undo_dir: String,
}

pub fn run_docs_sync(args: &[&str]) -> Result<(), String> {
    match args {
        [] => {
            check(&repo_root())?;
            println!("docs-sync: all documentation, metadata, label, and site checks passed.");
            Ok(())
        }
        ["--help"] | ["-h"] => Err(DOCS_SYNC_USAGE.to_owned()),
        other => Err(format!(
            "unknown argument(s) `{}`\n{DOCS_SYNC_USAGE}",
            other.join(" ")
        )),
    }
}

pub fn run_doc_facts(args: &[&str]) -> Result<(), String> {
    match args {
        [] => {
            let json = render_doc_facts_json(&repo_root())?;
            print!("{json}");
            Ok(())
        }
        ["--help"] | ["-h"] => Err(DOC_FACTS_USAGE.to_owned()),
        other => Err(format!(
            "unknown argument(s) `{}`\n{DOC_FACTS_USAGE}",
            other.join(" ")
        )),
    }
}

pub fn render_doc_facts_json(root: &Path) -> Result<String, String> {
    let facts = extract_doc_facts(root)?;
    let mut json = serde_json::to_string_pretty(&facts)
        .map_err(|err| format!("failed to serialize doc facts: {err}"))?;
    json.push('\n');
    Ok(json)
}

/// Gate entry point called by `cargo xtask verify`.
pub fn check(root: &Path) -> Result<(), String> {
    let facts = extract_doc_facts(root)?;
    let mut errors: Vec<String> = Vec::new();

    check_locale_layout(root, &mut errors);
    check_versions(root, &facts, &mut errors);
    check_mcp_docs(root, &facts, &mut errors);
    check_formats_docs(root, &facts, &mut errors);
    check_msrv_docs(root, &facts, &mut errors);
    check_data_paths_docs(root, &facts, &mut errors);
    check_lgpl_crate_versions(root, &facts, &mut errors);
    check_github_ops_config(root, &mut errors);
    check_site_sync(root, &facts, &mut errors);

    if errors.is_empty() {
        return Ok(());
    }

    let mut out = Vec::with_capacity(errors.len() + 1);
    out.push(format!(
        "documentation/config drift detected ({} issue(s)):",
        errors.len()
    ));
    for err in errors {
        out.push(format!("  - {err}"));
    }
    Err(out.join("\n"))
}

/// Extracts canonical facts from Rust source files and Cargo manifests.
pub fn extract_doc_facts(root: &Path) -> Result<DocFacts, String> {
    let cargo_raw = read_file(root, "Cargo.toml")?;
    let cargo_toml: toml::Value =
        toml::from_str(&cargo_raw).map_err(|err| format!("cannot parse Cargo.toml: {err}"))?;

    let package = cargo_toml
        .get("package")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "Cargo.toml missing [package]".to_owned())?;
    let package_name = required_toml_str(package, "name", "Cargo.toml [package]")?;
    let version = required_toml_str(package, "version", "Cargo.toml [package]")?;
    let msrv_app = required_toml_str(package, "rust-version", "Cargo.toml [package]")?;

    let packager = package
        .get("metadata")
        .and_then(|v| v.get("packager"))
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "Cargo.toml missing [package.metadata.packager]".to_owned())?;
    let product_name = required_toml_str(packager, "product-name", "[package.metadata.packager]")?;
    let identifier = required_toml_str(packager, "identifier", "[package.metadata.packager]")?;

    let xtask_raw = read_file(root, "xtask/Cargo.toml")?;
    let xtask_toml: toml::Value = toml::from_str(&xtask_raw)
        .map_err(|err| format!("cannot parse xtask/Cargo.toml: {err}"))?;
    let xtask_pkg = xtask_toml
        .get("package")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| "xtask/Cargo.toml missing [package]".to_owned())?;
    let msrv_xtask = required_toml_str(xtask_pkg, "rust-version", "xtask/Cargo.toml [package]")?;

    let lock_raw = read_file(root, "Cargo.lock")?;
    let lock_versions = parse_cargo_lock_versions(&lock_raw)?;
    let mut lgpl_crates = BTreeMap::new();
    for name in ["mp3lame-encoder", "mp3lame-sys"] {
        let ver = lock_versions
            .get(name)
            .and_then(|vers| vers.first())
            .ok_or_else(|| format!("Cargo.lock missing LGPL crate `{name}`"))?;
        lgpl_crates.insert(name.to_owned(), ver.clone());
    }

    let tools_src = read_file(root, "src/mcp/tools.rs")?;
    let tools = parse_mcp_tool_specs(&tools_src)?;
    let read_only_tools = tools.iter().filter(|t| t.read_only).count();
    let write_tools = tools.len() - read_only_tools;

    let mcp_mod_src = read_file(root, "src/mcp/mod.rs")?;
    let resources = parse_const_strings_with_prefix(&mcp_mod_src, "pub const RESOURCE_")?;
    let prompts = parse_const_strings_with_prefix(&mcp_mod_src, "pub const PROMPT_")?;

    let pipeline_mod_src = read_file(root, "src/pipeline/mod.rs")?;
    let convert_output = parse_enum_extension_arms(&pipeline_mod_src, "impl OutputFormatKind")?;

    let model_src = read_file(root, "src/metadata/model.rs")?;
    let metadata_edit = parse_enum_extension_arms(&model_src, "impl AudioFormat")?;

    let selection_src = read_file(root, "src/selection.rs")?;
    let convert_input = parse_eq_ignore_ascii_case_in_fn(&selection_src, "pub fn is_wav_path")?;
    let artwork_input = parse_eq_ignore_ascii_case_in_fn(&selection_src, "pub fn is_artwork_path")?;

    let silence_src = read_file(root, "src/audio/silence.rs")?;
    let (wav_pcm_bits, wav_float_bits) = parse_wav_sample_codecs(&silence_src)?;

    // Cross-check code-to-code invariants against `src/mcp/mod.rs` capabilities_json.
    for (key, expected) in [
        ("convert_input", &convert_input),
        ("convert_output", &convert_output),
        ("metadata_edit", &metadata_edit),
        ("artwork_input", &artwork_input),
    ] {
        let actual = parse_capabilities_string_array(&mcp_mod_src, key)?;
        if actual != *expected {
            return Err(format!(
                "code mismatch: src/mcp/mod.rs capabilities_json.formats.{key} is {actual:?}, \
                 expected {expected:?} from domain enums/validators"
            ));
        }
    }

    let journal_src = read_file(root, "src/metadata/journal.rs")?;
    let preset_src = read_file(root, "src/preset.rs")?;
    let theme_src = read_file(root, "src/ui/theme.rs")?;
    let data_paths = extract_data_paths(&journal_src, &preset_src, &theme_src)?;

    Ok(DocFacts {
        product_name: product_name.clone(),
        package_name,
        identifier,
        version,
        release_repository: APPROVED_RELEASE_REPOSITORY.to_owned(),
        installer_asset_pattern: format!("{product_name}_<version>_x64-setup.exe"),
        relink_kit_asset_pattern: "v<version>-lgpl-relink-kit.zip".to_owned(),
        msrv: MsrvFacts {
            app: msrv_app,
            xtask: msrv_xtask,
        },
        mcp: McpFacts {
            total_tools: tools.len(),
            read_only_tools,
            write_tools,
            tools,
            resources,
            prompts,
        },
        formats: FormatFacts {
            convert_input,
            convert_output,
            metadata_edit,
            artwork_input,
            wav_pcm_bits,
            wav_float_bits,
        },
        data_paths,
        lgpl_crates,
    })
}

fn has_japanese_only_gui_notice(text: &str) -> bool {
    text.contains("Japanese only") || text.contains("Japanese-only")
}

/// Verifies the Japanese-default bilingual layout and prevents legacy path regression.
fn check_locale_layout(root: &Path, errors: &mut Vec<String>) {
    if root.join(LEGACY_README_JA).exists() {
        errors.push(format!(
            "{LEGACY_README_JA} must not exist (Japanese README is `{README_JA}`; English is `{README_EN}`)"
        ));
    }
    if root.join(LEGACY_SITE_JA_DIR).exists() {
        errors.push(format!(
            "{LEGACY_SITE_JA_DIR} must not exist (Japanese site is at `site/` root; English is under `site/{SITE_EN_PREFIX}`)"
        ));
    }

    for file in [README_JA, README_EN] {
        if let Ok(doc) = read_file(root, file) {
            if !doc.contains("./README.md") || !doc.contains("./README.en.md") {
                errors.push(format!(
                    "{file} must cross-link both `./README.md` and `./README.en.md`"
                ));
            }
            if doc.contains(LEGACY_README_JA) {
                errors.push(format!(
                    "{file} contains legacy reference `{LEGACY_README_JA}`"
                ));
            }
            if file == README_EN && !has_japanese_only_gui_notice(&doc) {
                errors.push(format!(
                    "{README_EN} must state that the desktop GUI is Japanese-only"
                ));
            }
        }
    }
}

fn check_versions(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let ver = &facts.version;

    // 1. Cargo.lock must match Cargo.toml version
    match read_file(root, "Cargo.lock").and_then(|raw| parse_cargo_lock_versions(&raw)) {
        Ok(lock) => match lock.get(&facts.package_name) {
            Some(vers) if vers.len() == 1 && vers[0] == *ver => {}
            Some(vers) => errors.push(format!(
                "Cargo.lock `{}` version is {:?}, expected `{ver}` (Cargo.toml)",
                facts.package_name, vers
            )),
            None => errors.push(format!(
                "Cargo.lock missing package `{}`",
                facts.package_name
            )),
        },
        Err(err) => errors.push(err),
    }

    // 2. Installer version wiring (Cargo.toml packager metadata + assets/nsis/installer.nsi)
    if let Ok(cargo_raw) = read_file(root, "Cargo.toml") {
        if let Ok(cargo_toml) = toml::from_str::<toml::Value>(&cargo_raw) {
            if let Some(packager) = cargo_toml
                .get("package")
                .and_then(|v| v.get("metadata"))
                .and_then(|v| v.get("packager"))
                .and_then(toml::Value::as_table)
            {
                if let Some(override_ver) = packager.get("version").and_then(toml::Value::as_str) {
                    if override_ver != ver {
                        errors.push(format!(
                            "Cargo.toml [package.metadata.packager].version `{override_ver}` \
                             differs from [package].version `{ver}`"
                        ));
                    }
                }
                let template = packager
                    .get("nsis")
                    .and_then(|v| v.get("template"))
                    .and_then(toml::Value::as_str);
                if template != Some("assets/nsis/installer.nsi") {
                    errors.push(format!(
                        "Cargo.toml [package.metadata.packager.nsis].template is {template:?}, \
                         expected \"assets/nsis/installer.nsi\""
                    ));
                }
            }
        }
    }

    match read_file(root, "assets/nsis/installer.nsi") {
        Ok(nsi) => {
            for required in [
                "!define VERSION \"{{version}}\"",
                "!define VERSIONWITHBUILD \"{{version_with_build}}\"",
                "VIProductVersion \"${VERSIONWITHBUILD}\"",
                "VIAddVersionKey \"FileVersion\" \"${VERSION}\"",
                "VIAddVersionKey \"ProductVersion\" \"${VERSION}\"",
                "WriteRegStr SHCTX \"${UNINSTKEY}\" \"DisplayVersion\" \"${VERSION}\"",
            ] {
                if !nsi.contains(required) {
                    errors.push(format!(
                        "assets/nsis/installer.nsi missing dynamic version wiring `{required}`"
                    ));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 3. CHANGELOG.md latest release heading & versioned installer references
    match read_file(root, "CHANGELOG.md") {
        Ok(changelog) => match extract_latest_changelog_section(&changelog) {
            Some((heading_ver, body)) => {
                if heading_ver != *ver {
                    errors.push(format!(
                        "CHANGELOG.md latest release heading is `[{heading_ver}]`, \
                             expected `[{ver}]` (Cargo.toml)"
                    ));
                }
                check_no_stale_asset_versions("CHANGELOG.md (latest section)", &body, ver, errors);
            }
            None => errors.push(
                "CHANGELOG.md has no `## [X.Y.Z]` release heading matching Cargo.toml".to_owned(),
            ),
        },
        Err(err) => errors.push(err),
    }

    // 4. README.md (JA) and README.en.md (EN) current version markers & release tag examples
    for (file, marker_prefix) in [
        (README_JA, "**現行バージョン**:"),
        (README_EN, "**Current version**:"),
    ] {
        match read_file(root, file) {
            Ok(doc) => {
                let expected_line = format!("{marker_prefix} `v{ver}`");
                if !doc.contains(&expected_line) {
                    errors.push(format!(
                        "{file} must state `{expected_line}` matching Cargo.toml version `{ver}`"
                    ));
                }
                let expected_tag = format!("`v{ver}`");
                if !doc.contains(&expected_tag) {
                    errors.push(format!(
                        "{file} missing current release tag `{expected_tag}`"
                    ));
                }
                // Check release tag example in Release section doesn't drift to an older version.
                for line in doc.lines() {
                    if line.contains("tag format") || line.contains("タグ形式") {
                        for found_ver in extract_v_semver_tokens(line) {
                            if found_ver != *ver {
                                errors.push(format!(
                                    "{file} release tag example has `v{found_ver}`, expected `v{ver}`"
                                ));
                            }
                        }
                    }
                }
                check_no_stale_asset_versions(file, &doc, ver, errors);
            }
            Err(err) => errors.push(err),
        }
    }
}

fn check_mcp_docs(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let expected_tools: BTreeSet<String> = facts.mcp.tools.iter().map(|t| t.name.clone()).collect();
    let total = facts.mcp.total_tools;
    let write_count = facts.mcp.write_tools;
    let res_count = facts.mcp.resources.len();
    let prompt_count = facts.mcp.prompts.len();

    // 1. docs/MCP_REFERENCE.md
    match read_file(root, "docs/MCP_REFERENCE.md") {
        Ok(doc) => {
            if !doc.contains(&format!("全 {total} ツール")) {
                errors.push(format!(
                    "docs/MCP_REFERENCE.md must state `全 {total} ツール`"
                ));
            }
            if !doc.contains(&format!("書き込み系 {write_count} ツール")) {
                errors.push(format!(
                    "docs/MCP_REFERENCE.md must state `書き込み系 {write_count} ツール`"
                ));
            }
            if !doc.contains(&format!("Resources（{res_count} 種")) {
                errors.push(format!(
                    "docs/MCP_REFERENCE.md must state `Resources（{res_count} 種`"
                ));
            }
            if !doc.contains(&format!("Prompts（{prompt_count} 種")) {
                errors.push(format!(
                    "docs/MCP_REFERENCE.md must state `Prompts（{prompt_count} 種`"
                ));
            }

            let table_tools = extract_markdown_table_mcp_tools(&doc);
            compare_sets(
                "docs/MCP_REFERENCE.md tool specification tables",
                &expected_tools,
                &table_tools,
                errors,
            );
            let all_backtick_tools = extract_backtick_mcp_tools(&doc);
            compare_sets(
                "docs/MCP_REFERENCE.md mentioned nomayeah_* tools",
                &expected_tools,
                &all_backtick_tools,
                errors,
            );

            for uri in &facts.mcp.resources {
                if !doc.contains(uri) {
                    errors.push(format!("docs/MCP_REFERENCE.md missing resource `{uri}`"));
                }
            }
            for prompt in &facts.mcp.prompts {
                if !doc.contains(&format!("`{prompt}`")) {
                    errors.push(format!("docs/MCP_REFERENCE.md missing prompt `{prompt}`"));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 2. README.md (Japanese default)
    match read_file(root, README_JA) {
        Ok(doc) => {
            let cap_heading = format!(
                "### 提供する {total} ツール・{res_count} Resources・{prompt_count} Prompts"
            );
            if !doc.contains(&cap_heading) {
                errors.push(format!("{README_JA} missing heading `{cap_heading}`"));
            }
            if !doc.contains(&format!("全 {total} ツール")) {
                errors.push(format!(
                    "{README_JA} Documentation table must mention `全 {total} ツール`"
                ));
            }
            let found_tools = extract_backtick_mcp_tools(&doc);
            compare_sets(
                &format!("{README_JA} MCP tools"),
                &expected_tools,
                &found_tools,
                errors,
            );
            for uri in &facts.mcp.resources {
                if !doc.contains(uri) {
                    errors.push(format!("{README_JA} missing MCP resource `{uri}`"));
                }
            }
            for prompt in &facts.mcp.prompts {
                if !doc.contains(&format!("`{prompt}`")) {
                    errors.push(format!("{README_JA} missing MCP prompt `{prompt}`"));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 3. README.en.md (English)
    match read_file(root, README_EN) {
        Ok(doc) => {
            let cap_heading = format!(
                "### Capabilities ({total} tools, {res_count} resources, {prompt_count} prompts)"
            );
            if !doc.contains(&cap_heading) {
                errors.push(format!("{README_EN} missing heading `{cap_heading}`"));
            }
            if !doc.contains(&format!("{total}-tool reference")) {
                errors.push(format!(
                    "{README_EN} Documentation table must mention `{total}-tool reference`"
                ));
            }
            let found_tools = extract_backtick_mcp_tools(&doc);
            compare_sets(
                &format!("{README_EN} MCP tools"),
                &expected_tools,
                &found_tools,
                errors,
            );
            for uri in &facts.mcp.resources {
                if !doc.contains(uri) {
                    errors.push(format!("{README_EN} missing MCP resource `{uri}`"));
                }
            }
            for prompt in &facts.mcp.prompts {
                if !doc.contains(&format!("`{prompt}`")) {
                    errors.push(format!("{README_EN} missing MCP prompt `{prompt}`"));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 4. AGENTS.md, optional CLAUDE.md (dev repo only), and .github/ISSUE_TEMPLATE/config.yml tool counts
    let mut count_targets = vec![
        ("AGENTS.md", format!("全 {total} ツール")),
        (
            ".github/ISSUE_TEMPLATE/config.yml",
            format!("MCP Tool Reference ({total} tools)"),
        ),
    ];
    if root.join("CLAUDE.md").is_file() {
        count_targets.push(("CLAUDE.md", format!("全 {total} `nomayeah_*` ツール")));
    }
    for (file, required) in count_targets {
        match read_file(root, file) {
            Ok(doc) => {
                if !doc.contains(&required) {
                    errors.push(format!(
                        "{file} must contain `{required}` matching TOOL_SPECS count ({total})"
                    ));
                }
            }
            Err(err) => errors.push(err),
        }
    }
}

fn check_formats_docs(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let out_count = facts.formats.convert_output.len();
    let expected_audio: BTreeSet<String> = facts.formats.metadata_edit.iter().cloned().collect();
    let expected_convert_out: BTreeSet<String> =
        facts.formats.convert_output.iter().cloned().collect();
    let expected_convert_in: BTreeSet<String> =
        facts.formats.convert_input.iter().cloned().collect();
    let expected_artwork: BTreeSet<String> = facts.formats.artwork_input.iter().cloned().collect();

    // 1. docs/MCP_REFERENCE.md exact extension lists
    match read_file(root, "docs/MCP_REFERENCE.md") {
        Ok(doc) => {
            if !doc.contains(&format!("{out_count} 形式変換")) {
                errors.push(format!(
                    "docs/MCP_REFERENCE.md must state `{out_count} 形式変換`"
                ));
            }
            match doc.lines().find(|l| l.contains("対象音声形式:")) {
                Some(line) => {
                    let (left, right) = line.split_once('（').unwrap_or((line, ""));
                    let doc_audio = extract_dot_extensions(left);
                    compare_sets(
                        "docs/MCP_REFERENCE.md 対象音声形式",
                        &expected_audio,
                        &doc_audio,
                        errors,
                    );
                    let doc_in = extract_dot_extensions(right);
                    compare_sets(
                        "docs/MCP_REFERENCE.md 変換入力形式",
                        &expected_convert_in,
                        &doc_in,
                        errors,
                    );
                }
                None => errors.push(
                    "docs/MCP_REFERENCE.md missing `対象音声形式:` specification line".to_owned(),
                ),
            }
            match doc.lines().find(|l| l.contains("対象ジャケット画像形式:")) {
                Some(line) => {
                    let doc_art = extract_dot_extensions(line);
                    compare_sets(
                        "docs/MCP_REFERENCE.md 対象ジャケット画像形式",
                        &expected_artwork,
                        &doc_art,
                        errors,
                    );
                }
                None => errors.push(
                    "docs/MCP_REFERENCE.md missing `対象ジャケット画像形式:` specification line"
                        .to_owned(),
                ),
            }
            // Verify nomayeah_plan_convert formats list in table
            if let Some(line) = doc
                .lines()
                .find(|l| l.contains("| `nomayeah_plan_convert` |"))
            {
                let mut found_out = BTreeSet::new();
                for ext in ["wav", "mp3", "ogg", "flac", "opus", "m4a", "aac"] {
                    if line.contains(&format!("`{ext}`")) {
                        found_out.insert(ext.to_owned());
                    }
                }
                compare_sets(
                    "docs/MCP_REFERENCE.md nomayeah_plan_convert output formats",
                    &expected_convert_out,
                    &found_out,
                    errors,
                );
            }
        }
        Err(err) => errors.push(err),
    }

    // 2. README.md (Japanese default)
    match read_file(root, README_JA) {
        Ok(doc) => {
            if !doc.contains(&format!("{out_count} 形式（"))
                || !doc.contains(&format!("{out_count} 形式の一括変換"))
            {
                errors.push(format!(
                    "{README_JA} must describe `{out_count} 形式（` and `{out_count} 形式の一括変換`"
                ));
            }
            let slash_list = format_slash_list(&facts.formats.convert_output, true);
            let short_slash_list = format_slash_list(&facts.formats.metadata_edit, false);
            if !doc.contains(&slash_list) {
                errors.push(format!(
                    "{README_JA} must list conversion formats `{slash_list}`"
                ));
            }
            if !doc.contains(&short_slash_list) {
                errors.push(format!(
                    "{README_JA} must list metadata edit formats `{short_slash_list}`"
                ));
            }
            for input_ext in &facts.formats.convert_input {
                if !doc.contains(&format!("`.{input_ext}`")) {
                    errors.push(format!(
                        "{README_JA} missing conversion input extension `.{input_ext}`"
                    ));
                }
            }
            for art_label in ["PNG", "JPEG", "WebP"] {
                if !doc.contains(art_label) {
                    errors.push(format!(
                        "{README_JA} missing supported artwork format `{art_label}`"
                    ));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 3. README.en.md (English)
    match read_file(root, README_EN) {
        Ok(doc) => {
            if !doc.contains(&format!("{out_count}-format batch conversion"))
                || !doc.contains(&format!("{out_count}-format batch export"))
            {
                errors.push(format!(
                    "{README_EN} must describe `{out_count}-format batch conversion` and `{out_count}-format batch export`"
                ));
            }
            let slash_list = format_slash_list(&facts.formats.convert_output, true);
            let short_slash_list = format_slash_list(&facts.formats.metadata_edit, false);
            if !doc.contains(&slash_list) {
                errors.push(format!(
                    "{README_EN} must list conversion formats `{slash_list}`"
                ));
            }
            if !doc.contains(&short_slash_list) {
                errors.push(format!(
                    "{README_EN} must list metadata edit formats `{short_slash_list}`"
                ));
            }
            for input_ext in &facts.formats.convert_input {
                if !doc.contains(&format!("`.{input_ext}`")) {
                    errors.push(format!(
                        "{README_EN} missing conversion input extension `.{input_ext}`"
                    ));
                }
            }
            for art_label in ["PNG", "JPEG", "WebP"] {
                if !doc.contains(art_label) {
                    errors.push(format!(
                        "{README_EN} missing supported artwork format `{art_label}`"
                    ));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 4. docs/WAV_PRESERVATION.md sample format table vs src/audio/silence.rs SampleCodec
    match read_file(root, "docs/WAV_PRESERVATION.md") {
        Ok(doc) => {
            let mut doc_pcm = Vec::new();
            let mut doc_float = Vec::new();
            for line in doc.lines() {
                let cols: Vec<&str> = line.split('|').map(str::trim).collect();
                if cols.len() >= 4 {
                    if cols[1].contains("`0x0001`") && cols[1].contains("PCM") {
                        if let Ok(bits) = cols[2].parse::<u16>() {
                            doc_pcm.push(bits);
                        }
                    } else if cols[1].contains("`0x0003`") && cols[1].contains("float") {
                        if let Ok(bits) = cols[2].parse::<u16>() {
                            doc_float.push(bits);
                        }
                    }
                }
            }
            doc_pcm.sort_unstable();
            doc_float.sort_unstable();
            if doc_pcm != facts.formats.wav_pcm_bits {
                errors.push(format!(
                    "docs/WAV_PRESERVATION.md PCM bit depths {doc_pcm:?} differ from \
                     src/audio/silence.rs {:?}",
                    facts.formats.wav_pcm_bits
                ));
            }
            if doc_float != facts.formats.wav_float_bits {
                errors.push(format!(
                    "docs/WAV_PRESERVATION.md IEEE float bit depths {doc_float:?} differ from \
                     src/audio/silence.rs {:?}",
                    facts.formats.wav_float_bits
                ));
            }
        }
        Err(err) => errors.push(err),
    }
}

fn check_msrv_docs(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let app = &facts.msrv.app;
    let xtask = &facts.msrv.xtask;

    let checks: &[(&str, &str, Vec<String>)] = &[
        (
            "rust-toolchain.toml",
            "MSRV",
            vec![
                format!("MSRV): {app}"),
                format!("xtask requires {xtask}+"),
                format!(">= {app}"),
            ],
        ),
        (
            README_JA,
            "**Rust**:",
            vec![
                format!("**{app} 以降**"),
                format!("`xtask/` 単体は {xtask} 以上"),
            ],
        ),
        (
            README_EN,
            "**Rust**:",
            vec![
                format!("**{app} or later**"),
                format!("`xtask/` requires Rust {xtask}+"),
            ],
        ),
        (
            "CONTRIBUTING.md",
            "**Rust**:",
            vec![
                format!("**{app} 以降**"),
                format!("`xtask/` 単体は {xtask} 以上"),
            ],
        ),
        (
            "docs/WINDOWS_RELINK.md",
            "MSRV",
            vec![
                format!("MSRV {app} 以上"),
                format!("`xtask` は {xtask} 以上"),
            ],
        ),
        (
            "AGENTS.md",
            "MSRV",
            vec![
                format!("**Rust {app}**"),
                format!("`xtask/` 単体は **Rust {xtask}**"),
            ],
        ),
    ];

    for (file, anchor, required_fragments) in checks {
        match read_file(root, file) {
            Ok(doc) => {
                if !doc.contains(anchor) {
                    errors.push(format!("{file} missing MSRV anchor `{anchor}`"));
                    continue;
                }
                for frag in required_fragments {
                    if !doc.contains(frag) {
                        errors.push(format!(
                            "{file} MSRV mismatch: expected `{frag}` (app={app}, xtask={xtask})"
                        ));
                    }
                }
            }
            Err(err) => errors.push(err),
        }
    }
}

fn check_data_paths_docs(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let p = &facts.data_paths;
    let mut path_targets = vec![
        (
            README_JA,
            vec![
                p.override_env.as_str(),
                p.presets_path.as_str(),
                p.ui_prefs_path.as_str(),
                p.undo_dir.as_str(),
            ],
        ),
        (
            README_EN,
            vec![
                p.override_env.as_str(),
                p.presets_path.as_str(),
                p.ui_prefs_path.as_str(),
                p.undo_dir.as_str(),
            ],
        ),
        (
            "docs/MCP_REFERENCE.md",
            vec![p.override_env.as_str(), "presets.json", "undo/"],
        ),
        (
            "SECURITY.md",
            vec![
                p.override_env.as_str(),
                r"%APPDATA%\nayuengin\NomaYeah\",
                p.undo_dir.as_str(),
            ],
        ),
        (
            "AGENTS.md",
            vec![
                p.override_env.as_str(),
                p.presets_path.as_str(),
                p.ui_prefs_path.as_str(),
                p.undo_dir.as_str(),
            ],
        ),
    ];
    if root.join("CLAUDE.md").is_file() {
        path_targets.push((
            "CLAUDE.md",
            vec![
                p.override_env.as_str(),
                r"%APPDATA%\nayuengin\NomaYeah\",
                p.undo_dir.as_str(),
            ],
        ));
    }
    for (file, required) in path_targets {
        match read_file(root, file) {
            Ok(doc) => {
                for needle in required {
                    if !doc.contains(needle) {
                        errors.push(format!(
                            "{file} missing canonical persistent data path `{needle}`"
                        ));
                    }
                }
            }
            Err(err) => errors.push(err),
        }
    }
}

fn check_lgpl_crate_versions(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let Some(enc_ver) = facts.lgpl_crates.get("mp3lame-encoder") else {
        return;
    };
    let Some(sys_ver) = facts.lgpl_crates.get("mp3lame-sys") else {
        return;
    };

    for (file, sep) in [
        ("docs/WINDOWS_RELINK.md", '-'),
        (README_JA, ' '),
        (README_EN, ' '),
    ] {
        match read_file(root, file) {
            Ok(doc) => {
                for (crate_name, expected_ver) in
                    [("mp3lame-encoder", enc_ver), ("mp3lame-sys", sys_ver)]
                {
                    let prefix = format!("{crate_name}{sep}");
                    let found = extract_prefixed_semver_tokens(&doc, &prefix);
                    if found.is_empty() {
                        errors.push(format!(
                            "{file} LGPL crate version mismatch: expected `{prefix}{expected_ver}` from Cargo.lock"
                        ));
                    }
                    for actual_ver in found {
                        if actual_ver != *expected_ver {
                            errors.push(format!(
                                "{file} LGPL crate version mismatch: found `{prefix}{actual_ver}`, \
                                 expected `{prefix}{expected_ver}` from Cargo.lock"
                            ));
                        }
                    }
                }
            }
            Err(err) => errors.push(err),
        }
    }
}

fn extract_prefixed_semver_tokens(doc: &str, prefix: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut cursor = doc;
    while let Some(pos) = cursor.find(prefix) {
        let rest = &cursor[pos + prefix.len()..];
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        let candidate = &rest[..len];
        if is_semver_triple(candidate) {
            found.push(candidate.to_owned());
        }
        cursor = &rest[len.max(1)..];
    }
    found
}

fn check_github_ops_config(root: &Path, errors: &mut Vec<String>) {
    // 1. Dependabot must not coexist with Renovate.
    if root.join(".github/dependabot.yml").exists() {
        errors.push(
            ".github/dependabot.yml must not exist (dependency updates use .github/renovate.json)"
                .to_owned(),
        );
    }

    // 2. Canonical label definitions in .github/labels.yml
    let defined_labels = match read_file(root, ".github/labels.yml") {
        Ok(raw) => parse_defined_labels(&raw),
        Err(err) => {
            errors.push(err);
            return;
        }
    };
    if defined_labels.is_empty() {
        errors.push(".github/labels.yml defines zero labels".to_owned());
        return;
    }

    // 3. Renovate config: valid JSON, cargo + github-actions enabled, all labels defined.
    match read_file(root, ".github/renovate.json") {
        Ok(raw) => match serde_json::from_str::<JsonValue>(&raw) {
            Ok(json) => {
                let managers: BTreeSet<&str> = json
                    .get("enabledManagers")
                    .and_then(JsonValue::as_array)
                    .map(|arr| arr.iter().filter_map(JsonValue::as_str).collect())
                    .unwrap_or_default();
                for required_mgr in ["cargo", "github-actions"] {
                    if !managers.contains(required_mgr) {
                        errors.push(format!(
                            ".github/renovate.json enabledManagers missing `{required_mgr}`"
                        ));
                    }
                }
                for label in collect_renovate_labels(&json) {
                    if !defined_labels.contains(&label) {
                        errors.push(format!(
                            ".github/renovate.json references undefined label `{label}`"
                        ));
                    }
                }
            }
            Err(err) => errors.push(format!(".github/renovate.json is invalid JSON: {err}")),
        },
        Err(err) => errors.push(err),
    }

    // 4. .github/labeler.yml top-level keys must exist in .github/labels.yml.
    match read_file(root, ".github/labeler.yml") {
        Ok(raw) => {
            let labeler_keys = parse_labeler_keys(&raw);
            if labeler_keys.is_empty() {
                errors.push(".github/labeler.yml defines no label rules".to_owned());
            }
            for label in labeler_keys {
                if !defined_labels.contains(&label) {
                    errors.push(format!(
                        ".github/labeler.yml references undefined label `{label}`"
                    ));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 5. .github/release.yml labels (other than `*`) must exist in .github/labels.yml.
    match read_file(root, ".github/release.yml") {
        Ok(raw) => {
            let release_labels = parse_release_yml_labels(&raw);
            if release_labels.is_empty() {
                errors.push(".github/release.yml defines no label mappings".to_owned());
            }
            for label in release_labels {
                if label != "*" && !defined_labels.contains(&label) {
                    errors.push(format!(
                        ".github/release.yml references undefined label `{label}`"
                    ));
                }
            }
        }
        Err(err) => errors.push(err),
    }

    // 6. .github/ISSUE_TEMPLATE/*.yml `labels:` arrays must only reference defined labels.
    let issue_dir = root.join(".github/ISSUE_TEMPLATE");
    if issue_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&issue_dir) {
            let mut paths: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".yml") && n != "config.yml")
                })
                .collect();
            paths.sort();
            for path in paths {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                match fs::read_to_string(&path) {
                    Ok(raw) => {
                        for label in parse_issue_template_labels(&raw) {
                            if !defined_labels.contains(&label) {
                                errors.push(format!("{rel} references undefined label `{label}`"));
                            }
                        }
                    }
                    Err(err) => errors.push(format!("cannot read {rel}: {err}")),
                }
            }
        }
    }
}

const SITE_BASE_URL: &str = "https://nayuengin.github.io/noma-yeah/";

/// Checks documentation site synchronization whenever `site/` exists.
///
/// Once `site/` is committed, this check enforces that its generated facts, SEO/LLMO files
/// (`robots.txt`, `sitemap.xml`, `llms.txt`, `llms-full.txt`), bundled font license, internal
/// relative links, and HTML pages stay synchronized with canonical code and documentation.
fn check_site_sync(root: &Path, facts: &DocFacts, errors: &mut Vec<String>) {
    let site_dir = root.join("site");
    if !site_dir.is_dir() {
        return;
    }

    let ver = &facts.version;
    let total = facts.mcp.total_tools;
    let write_count = facts.mcp.write_tools;
    let res_count = facts.mcp.resources.len();
    let prompt_count = facts.mcp.prompts.len();
    let expected_tools: BTreeSet<String> = facts.mcp.tools.iter().map(|t| t.name.clone()).collect();

    // 0. Core site files must exist when `site/` is present.
    for required in [
        "site/.nojekyll",
        "site/facts.json",
        "site/robots.txt",
        "site/sitemap.xml",
        "site/llms.txt",
        "site/llms-full.txt",
        "site/index.html",
        "site/en/index.html",
        "site/docs/mcp.html",
        "site/en/docs/mcp.html",
    ] {
        if !root.join(required).is_file() {
            errors.push(format!("missing required site file `{required}`"));
        }
    }

    // 1. Machine-readable facts file (`site/facts.json` or optional `site/data/facts.json`).
    for rel in ["site/facts.json", "site/data/facts.json"] {
        let path = root.join(rel);
        if path.is_file() {
            match (
                fs::read_to_string(&path),
                serde_json::to_string_pretty(facts),
            ) {
                (Ok(actual), Ok(mut expected)) => {
                    expected.push('\n');
                    if actual.replace("\r\n", "\n") != expected {
                        errors.push(format!(
                            "{rel} is out of date with canonical facts (regenerate via `cargo xtask doc-facts`)"
                        ));
                    }
                }
                (Err(err), _) => errors.push(format!("cannot read {rel}: {err}")),
                (_, Err(err)) => errors.push(format!("cannot serialize expected facts: {err}")),
            }
        }
    }

    // 2. site/robots.txt
    if site_dir.join("robots.txt").is_file() {
        match read_file(root, "site/robots.txt") {
            Ok(txt) => {
                let expected_sitemap = format!("Sitemap: {SITE_BASE_URL}sitemap.xml");
                if !txt.contains(&expected_sitemap) {
                    errors.push(format!(
                        "site/robots.txt missing `{expected_sitemap}` directive"
                    ));
                }
                for llms_file in ["llms.txt", "llms-full.txt"] {
                    if !txt.contains(llms_file) {
                        errors.push(format!(
                            "site/robots.txt missing reference to `{llms_file}`"
                        ));
                    }
                }
            }
            Err(err) => errors.push(err),
        }
    }

    // 3. site/llms.txt
    if site_dir.join("llms.txt").is_file() {
        match read_file(root, "site/llms.txt") {
            Ok(txt) => {
                if !txt.contains(&format!("v{ver}")) && !txt.contains(&format!("Version**: {ver}"))
                {
                    errors.push(format!(
                        "site/llms.txt does not mention current version `{ver}`"
                    ));
                }
                let has_tool_count = txt.contains(&format!("{total} tools"))
                    || txt.contains(&format!("{total}-tool"))
                    || txt.contains(&format!("{total} ツール"));
                if !has_tool_count {
                    errors.push(format!(
                        "site/llms.txt does not mention canonical MCP tool count ({total})"
                    ));
                }
                for fmt in &facts.formats.convert_output {
                    let upper = fmt.to_ascii_uppercase();
                    if !txt.contains(&upper) {
                        errors.push(format!("site/llms.txt missing supported format `{upper}`"));
                    }
                }
                if !txt.contains(&facts.msrv.app) {
                    errors.push(format!(
                        "site/llms.txt missing app MSRV `{}`",
                        facts.msrv.app
                    ));
                }
                if !txt.contains(&facts.data_paths.override_env) {
                    errors.push(format!(
                        "site/llms.txt missing data override env `{}`",
                        facts.data_paths.override_env
                    ));
                }
                check_no_stale_asset_versions("site/llms.txt", &txt, ver, errors);
                check_no_legacy_site_refs("site/llms.txt", &txt, errors);
                if !txt.contains(&format!("{SITE_BASE_URL}{SITE_EN_PREFIX}")) {
                    errors.push(format!(
                        "site/llms.txt missing English site URL `{SITE_BASE_URL}{SITE_EN_PREFIX}`"
                    ));
                }
            }
            Err(err) => errors.push(err),
        }
    }

    // 4. site/llms-full.txt
    if site_dir.join("llms-full.txt").is_file() {
        match read_file(root, "site/llms-full.txt") {
            Ok(txt) => {
                if !txt.contains(&format!("v{ver}")) && !txt.contains(&format!("Version**: {ver}"))
                {
                    errors.push(format!(
                        "site/llms-full.txt does not mention current version `{ver}`"
                    ));
                }
                let has_tool_count = txt.contains(&format!("{total} tools"))
                    || txt.contains(&format!("{total}-tool"))
                    || txt.contains(&format!("{total} ツール"));
                if !has_tool_count {
                    errors.push(format!(
                        "site/llms-full.txt does not mention canonical MCP tool count ({total})"
                    ));
                }
                let found_tools = extract_identifier_mcp_tools(&txt);
                compare_sets(
                    "site/llms-full.txt MCP tools",
                    &expected_tools,
                    &found_tools,
                    errors,
                );
                for uri in &facts.mcp.resources {
                    if !txt.contains(uri) {
                        errors.push(format!("site/llms-full.txt missing MCP resource `{uri}`"));
                    }
                }
                for prompt in &facts.mcp.prompts {
                    if !txt.contains(prompt) {
                        errors.push(format!("site/llms-full.txt missing MCP prompt `{prompt}`"));
                    }
                }
                for fmt in &facts.formats.convert_output {
                    let upper = fmt.to_ascii_uppercase();
                    if !txt.contains(&upper) {
                        errors.push(format!(
                            "site/llms-full.txt missing supported format `{upper}`"
                        ));
                    }
                }
                for msrv in [&facts.msrv.app, &facts.msrv.xtask] {
                    if !txt.contains(msrv) {
                        errors.push(format!("site/llms-full.txt missing MSRV `{msrv}`"));
                    }
                }
                for data_path in [
                    facts.data_paths.override_env.as_str(),
                    facts.data_paths.presets_path.as_str(),
                    facts.data_paths.ui_prefs_path.as_str(),
                    facts.data_paths.undo_dir.as_str(),
                ] {
                    if !txt.contains(data_path) {
                        errors.push(format!(
                            "site/llms-full.txt missing canonical data path `{data_path}`"
                        ));
                    }
                }
                check_lgpl_versions_in_text("site/llms-full.txt", &txt, facts, errors);
                check_no_stale_asset_versions("site/llms-full.txt", &txt, ver, errors);
                check_no_legacy_site_refs("site/llms-full.txt", &txt, errors);
                if !txt.contains(&format!("{SITE_BASE_URL}{SITE_EN_PREFIX}")) {
                    errors.push(format!(
                        "site/llms-full.txt missing English site URL `{SITE_BASE_URL}{SITE_EN_PREFIX}`"
                    ));
                }
            }
            Err(err) => errors.push(err),
        }
    }

    // 5. All HTML files under site/
    let mut html_files = Vec::new();
    collect_files_with_extensions(&site_dir, &["html", "htm"], &mut html_files);
    html_files.sort();

    let mut actual_html_rel_paths: BTreeSet<String> = BTreeSet::new();
    let mut ja_pages: BTreeSet<String> = BTreeSet::new();
    let mut en_pages: BTreeSet<String> = BTreeSet::new();
    for path in &html_files {
        let rel_under_site = path
            .strip_prefix(&site_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        actual_html_rel_paths.insert(rel_under_site.clone());
        if let Some(en_logical) = rel_under_site.strip_prefix(SITE_EN_PREFIX) {
            en_pages.insert(en_logical.to_owned());
        } else {
            ja_pages.insert(rel_under_site.clone());
        }

        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        match fs::read_to_string(path) {
            Ok(html) => {
                check_no_stale_asset_versions(&rel, &html, ver, errors);
                check_no_legacy_site_refs(&rel, &html, errors);

                let attr_versions = extract_attr_values(&html, "data-nomayeah-version=\"");
                if attr_versions.is_empty() {
                    errors.push(format!(
                        "{rel} missing required `data-nomayeah-version=\"{ver}\"` attribute"
                    ));
                }
                for attr_ver in attr_versions {
                    if attr_ver != *ver {
                        errors.push(format!(
                            "{rel} has data-nomayeah-version=\"{attr_ver}\", expected \"{ver}\""
                        ));
                    }
                }

                // Verify HTML lang, canonical, hreflang (x-default -> JA root), and og:url.
                check_site_html_locale_meta(&rel, &rel_under_site, &html, errors);

                // Reject leftover placeholder links and broken relative href/src/search-index targets.
                check_site_html_links(&site_dir, path, &rel, &html, errors);

                // Page-type specific canonical fact checks.
                let is_home_page =
                    rel_under_site == "index.html" || rel_under_site == "en/index.html";
                if is_home_page {
                    if !html.contains(&format!("v{ver}")) {
                        errors.push(format!("{rel} missing visible version `v{ver}`"));
                    }
                    if !html.contains(&format!("\"softwareVersion\":\"{ver}\"")) {
                        errors.push(format!(
                            "{rel} JSON-LD missing `\"softwareVersion\":\"{ver}\"`"
                        ));
                    }
                    for fmt in &facts.formats.convert_output {
                        let upper = fmt.to_ascii_uppercase();
                        if !html.contains(&upper) {
                            errors.push(format!("{rel} missing supported format `{upper}`"));
                        }
                    }
                    if !html.contains(&format!("Rust {}", facts.msrv.app)) {
                        errors.push(format!("{rel} missing app MSRV `Rust {}`", facts.msrv.app));
                    }
                    if !html.contains(&format!("{write_count} "))
                        && !html.contains(&format!(" {write_count} "))
                    {
                        errors.push(format!(
                            "{rel} missing MCP write-tool count `{write_count}`"
                        ));
                    }
                    if rel_under_site == "en/index.html" && !has_japanese_only_gui_notice(&html) {
                        errors.push(format!(
                            "{rel} must state that the desktop GUI is Japanese-only"
                        ));
                    }
                }

                let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if file_name.eq_ignore_ascii_case("mcp.html") {
                    let found_tools = extract_identifier_mcp_tools(&html);
                    compare_sets(
                        &format!("{rel} MCP tools"),
                        &expected_tools,
                        &found_tools,
                        errors,
                    );
                    if !html.contains(&format!("{total} ツール"))
                        && !html.contains(&format!("{total} tools"))
                    {
                        errors.push(format!("{rel} missing MCP total tool count ({total})"));
                    }
                    if !html.contains(&format!("{write_count} ツール"))
                        && !html.contains(&format!("{write_count} write"))
                    {
                        errors.push(format!(
                            "{rel} missing MCP write tool count ({write_count})"
                        ));
                    }
                    if !html.contains(&format!("{res_count} Resources"))
                        && !html.contains(&format!("{res_count} resources"))
                    {
                        errors.push(format!("{rel} missing MCP resource count ({res_count})"));
                    }
                    if !html.contains(&format!("{prompt_count} Prompts"))
                        && !html.contains(&format!("{prompt_count} prompts"))
                    {
                        errors.push(format!("{rel} missing MCP prompt count ({prompt_count})"));
                    }
                    for uri in &facts.mcp.resources {
                        if !html.contains(uri) {
                            errors.push(format!("{rel} missing MCP resource `{uri}`"));
                        }
                    }
                    for prompt in &facts.mcp.prompts {
                        if !html.contains(&format!("<code>{prompt}</code>")) {
                            errors
                                .push(format!("{rel} missing MCP prompt `<code>{prompt}</code>`"));
                        }
                    }
                    for ext in &facts.formats.metadata_edit {
                        if !html.contains(&format!(".{ext}")) {
                            errors.push(format!("{rel} missing audio format `.{ext}`"));
                        }
                    }
                    for ext in &facts.formats.artwork_input {
                        if !html.contains(&format!(".{ext}")) {
                            errors.push(format!("{rel} missing artwork format `.{ext}`"));
                        }
                    }
                    if !html.contains(&facts.data_paths.override_env) {
                        errors.push(format!(
                            "{rel} missing data override env `{}`",
                            facts.data_paths.override_env
                        ));
                    }
                } else if file_name.eq_ignore_ascii_case("installation.html") {
                    for msrv in [&facts.msrv.app, &facts.msrv.xtask] {
                        if !html.contains(msrv) {
                            errors.push(format!("{rel} missing MSRV `{msrv}`"));
                        }
                    }
                    for data_path in [
                        facts.data_paths.override_env.as_str(),
                        facts.data_paths.presets_path.as_str(),
                        facts.data_paths.ui_prefs_path.as_str(),
                        facts.data_paths.undo_dir.as_str(),
                    ] {
                        if !html.contains(data_path) {
                            errors.push(format!(
                                "{rel} missing canonical persistent data path `{data_path}`"
                            ));
                        }
                    }
                } else if file_name.eq_ignore_ascii_case("conversion.html") {
                    for fmt in &facts.formats.convert_output {
                        let upper = fmt.to_ascii_uppercase();
                        if !html.contains(&upper) {
                            errors
                                .push(format!("{rel} missing conversion output format `{upper}`"));
                        }
                    }
                    for ext in &facts.formats.convert_input {
                        if !html.contains(&format!(".{ext}")) {
                            errors.push(format!("{rel} missing conversion input `.{ext}`"));
                        }
                    }
                } else if file_name.eq_ignore_ascii_case("wav-preservation.html") {
                    for tag in ["0x0001", "0x0003", "0xFFFE"] {
                        if !html.contains(tag) {
                            errors.push(format!("{rel} missing WAV format tag `{tag}`"));
                        }
                    }
                    for bits in &facts.formats.wav_pcm_bits {
                        if !html.contains(&format!("<td>{bits}</td>"))
                            && !html.contains(&format!(">{bits}</td>"))
                        {
                            errors.push(format!("{rel} missing PCM bit depth `{bits}` in table"));
                        }
                    }
                    for bits in &facts.formats.wav_float_bits {
                        if !html.contains(&format!("<td>{bits}</td>"))
                            && !html.contains(&format!(">{bits}</td>"))
                        {
                            errors.push(format!(
                                "{rel} missing IEEE float bit depth `{bits}` in table"
                            ));
                        }
                    }
                } else if file_name.eq_ignore_ascii_case("project.html") {
                    check_lgpl_versions_in_text(&rel, &html, facts, errors);
                    for msrv in [&facts.msrv.app, &facts.msrv.xtask] {
                        if !html.contains(msrv) {
                            errors.push(format!("{rel} missing MSRV `{msrv}`"));
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("cannot read {rel}: {err}")),
        }
    }

    // 5b. Every Japanese root page must have a matching English page under site/en/ (and vice versa).
    compare_sets(
        "site/ JA root pages vs site/en/ pages",
        &ja_pages,
        &en_pages,
        errors,
    );

    // 6. site/sitemap.xml must match the exact set of HTML pages under site/.
    if site_dir.join("sitemap.xml").is_file() {
        match read_file(root, "site/sitemap.xml") {
            Ok(xml) => {
                check_no_legacy_site_refs("site/sitemap.xml", &xml, errors);
                if xml.contains(&format!(
                    "hreflang=\"x-default\" href=\"{SITE_BASE_URL}{SITE_EN_PREFIX}"
                )) {
                    errors.push(
                        "site/sitemap.xml `hreflang=\"x-default\"` must point to Japanese root URLs, not `/en/`"
                            .to_owned(),
                    );
                }
                let sitemap_paths = parse_sitemap_html_paths(&xml, errors);
                compare_sets(
                    "site/sitemap.xml URLs vs site/**/*.html",
                    &actual_html_rel_paths,
                    &sitemap_paths,
                    errors,
                );
            }
            Err(err) => errors.push(err),
        }
    }

    // 7. Docs search index (when present) must resolve cleanly for both JA and EN doc trees.
    if site_dir.join("assets/data/search-index.json").is_file() {
        check_site_search_index(&site_dir, errors);
    }

    // 8. Bundled web fonts under site/assets/fonts/ must ship OFL.txt alongside .woff2 files.
    let fonts_dir = site_dir.join("assets/fonts");
    if fonts_dir.is_dir() {
        let mut woff_files = Vec::new();
        collect_files_with_extensions(&fonts_dir, &["woff2", "woff", "ttf"], &mut woff_files);
        if !woff_files.is_empty() && !fonts_dir.join("OFL.txt").is_file() {
            errors.push(
                "site/assets/fonts/ contains bundled font files but is missing `OFL.txt`"
                    .to_owned(),
            );
        }
    }
}

fn check_lgpl_versions_in_text(
    file: &str,
    content: &str,
    facts: &DocFacts,
    errors: &mut Vec<String>,
) {
    let Some(enc_ver) = facts.lgpl_crates.get("mp3lame-encoder") else {
        return;
    };
    let Some(sys_ver) = facts.lgpl_crates.get("mp3lame-sys") else {
        return;
    };
    for (crate_name, expected_ver) in [("mp3lame-encoder", enc_ver), ("mp3lame-sys", sys_ver)] {
        let mut found = extract_prefixed_semver_tokens(content, &format!("{crate_name} "));
        found.extend(extract_prefixed_semver_tokens(
            content,
            &format!("{crate_name}-"),
        ));
        if found.is_empty() {
            errors.push(format!(
                "{file} LGPL crate version missing: expected `{crate_name} {expected_ver}` from Cargo.lock"
            ));
        }
        for actual_ver in found {
            if actual_ver != *expected_ver {
                errors.push(format!(
                    "{file} LGPL crate version mismatch: found `{crate_name}` `{actual_ver}`, \
                     expected `{expected_ver}` from Cargo.lock"
                ));
            }
        }
    }
}

fn parse_sitemap_html_paths(xml: &str, errors: &mut Vec<String>) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    let mut cursor = xml;
    while let Some(pos) = cursor.find("<loc>") {
        let rest = &cursor[pos + "<loc>".len()..];
        let Some((url, tail)) = rest.split_once("</loc>") else {
            errors.push("site/sitemap.xml has unterminated `<loc>` element".to_owned());
            break;
        };
        let url = url.trim();
        if let Some(rel) = url.strip_prefix(SITE_BASE_URL) {
            let mapped = if rel.is_empty() {
                "index.html".to_owned()
            } else if rel.ends_with('/') {
                format!("{rel}index.html")
            } else {
                rel.to_owned()
            };
            paths.insert(mapped);
        } else {
            errors.push(format!(
                "site/sitemap.xml `<loc>` URL `{url}` does not start with `{SITE_BASE_URL}`"
            ));
        }
        cursor = tail;
    }
    paths
}

fn check_no_legacy_site_refs(file: &str, content: &str, errors: &mut Vec<String>) {
    let legacy_site_url = format!("{SITE_BASE_URL}ja/");
    if content.contains(&legacy_site_url) {
        errors.push(format!(
            "{file} contains legacy Japanese site URL `{legacy_site_url}` (Japanese is now at `{SITE_BASE_URL}`)"
        ));
    }
    if content.contains(LEGACY_README_JA) {
        errors.push(format!(
            "{file} contains legacy reference `{LEGACY_README_JA}` (use `{README_JA}` / `{README_EN}`)"
        ));
    }
}

fn site_page_url_suffix(logical_rel: &str) -> String {
    if logical_rel == "index.html" {
        String::new()
    } else if let Some(prefix) = logical_rel.strip_suffix("/index.html") {
        format!("{prefix}/")
    } else {
        logical_rel.to_owned()
    }
}

fn check_site_html_locale_meta(
    rel: &str,
    rel_under_site: &str,
    html: &str,
    errors: &mut Vec<String>,
) {
    let (is_en, logical_rel) = match rel_under_site.strip_prefix(SITE_EN_PREFIX) {
        Some(stripped) => (true, stripped),
        None => (false, rel_under_site),
    };
    let expected_lang = if is_en { "en" } else { "ja" };
    let expected_html_prefix = format!("<html lang=\"{expected_lang}\"");
    if !html.contains(&expected_html_prefix) {
        errors.push(format!("{rel} must declare `{expected_html_prefix}`"));
    }

    let suffix = site_page_url_suffix(logical_rel);
    let expected_ja = format!("{SITE_BASE_URL}{suffix}");
    let expected_en = format!("{SITE_BASE_URL}{SITE_EN_PREFIX}{suffix}");
    let expected_self = if is_en { &expected_en } else { &expected_ja };

    let required_tags = [
        format!("<link rel=\"canonical\" href=\"{expected_self}\">"),
        format!("<link rel=\"alternate\" hreflang=\"ja\" href=\"{expected_ja}\">"),
        format!("<link rel=\"alternate\" hreflang=\"en\" href=\"{expected_en}\">"),
        format!("<link rel=\"alternate\" hreflang=\"x-default\" href=\"{expected_ja}\">"),
        format!("<meta property=\"og:url\" content=\"{expected_self}\">"),
    ];
    for tag in required_tags {
        if !html.contains(&tag) {
            errors.push(format!("{rel} missing expected locale/SEO tag `{tag}`"));
        }
    }
}

fn check_site_search_index(site_dir: &Path, errors: &mut Vec<String>) {
    let rel = "site/assets/data/search-index.json";
    let path = site_dir.join("assets/data/search-index.json");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            errors.push(format!("cannot read {rel}: {err}"));
            return;
        }
    };
    check_no_legacy_site_refs(rel, &raw, errors);

    let parsed: JsonValue = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            errors.push(format!("{rel} is invalid JSON: {err}"));
            return;
        }
    };

    for (lang, base_dir) in [
        ("ja", site_dir.join("docs")),
        ("en", site_dir.join("en/docs")),
    ] {
        let Some(entries) = parsed.get(lang).and_then(JsonValue::as_array) else {
            errors.push(format!("{rel} missing `{lang}` array"));
            continue;
        };
        if entries.is_empty() {
            errors.push(format!("{rel} `{lang}` array is empty"));
            continue;
        }
        for entry in entries {
            let Some(href) = entry.get("href").and_then(JsonValue::as_str) else {
                errors.push(format!("{rel} `{lang}` entry missing string `href`"));
                continue;
            };
            let target = href.split('#').next().unwrap_or(href);
            let resolved = normalize_lexical_path(&base_dir.join(target));
            let exists = if target.ends_with('/') || resolved.is_dir() {
                resolved.join("index.html").is_file()
            } else {
                resolved.is_file()
            };
            if !exists {
                errors.push(format!(
                    "{rel} `{lang}` entry has broken href `{href}` (resolved from {})",
                    base_dir.display()
                ));
            }
        }
    }
}

fn check_site_html_links(
    site_dir: &Path,
    html_path: &Path,
    rel: &str,
    html: &str,
    errors: &mut Vec<String>,
) {
    let base_dir = html_path.parent().unwrap_or(site_dir);
    for attr_prefix in ["href=\"", "src=\"", "data-search-index=\""] {
        for raw_target in extract_attr_values(html, attr_prefix) {
            let target = raw_target.trim();
            if target == "#" {
                errors.push(format!("{rel} contains placeholder link `href=\"#\"`"));
                continue;
            }
            if target.is_empty()
                || target.starts_with('#')
                || target.starts_with("http://")
                || target.starts_with("https://")
                || target.starts_with("mailto:")
                || target.starts_with("data:")
            {
                continue;
            }
            let without_fragment = target
                .split('#')
                .next()
                .unwrap_or(target)
                .split('?')
                .next()
                .unwrap_or(target);
            if without_fragment.is_empty() {
                continue;
            }
            let resolved = if let Some(abs_rel) = without_fragment.strip_prefix('/') {
                site_dir.join(abs_rel)
            } else {
                base_dir.join(without_fragment)
            };
            let normalized = normalize_lexical_path(&resolved);
            let exists = if without_fragment.ends_with('/') || normalized.is_dir() {
                normalized.join("index.html").is_file()
            } else {
                normalized.is_file()
            };
            if !exists {
                errors.push(format!(
                    "{rel} has broken local reference `{attr_prefix}{target}\"`"
                ));
            }
        }
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// --- Parsing & helper utilities ---

fn read_file(root: &Path, rel: &str) -> Result<String, String> {
    let path = root.join(rel);
    fs::read_to_string(&path).map_err(|err| format!("cannot read {rel}: {err}"))
}

fn required_toml_str(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    context: &str,
) -> Result<String, String> {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{context} missing non-empty string `{key}`"))
}

fn parse_cargo_lock_versions(raw: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let parsed: toml::Value =
        toml::from_str(raw).map_err(|err| format!("cannot parse Cargo.lock: {err}"))?;
    let packages = parsed
        .get("package")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "Cargo.lock missing [[package]] entries".to_owned())?;
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pkg in packages {
        if let (Some(name), Some(version)) = (
            pkg.get("name").and_then(toml::Value::as_str),
            pkg.get("version").and_then(toml::Value::as_str),
        ) {
            map.entry(name.to_owned())
                .or_default()
                .push(version.to_owned());
        }
    }
    Ok(map)
}

fn parse_mcp_tool_specs(src: &str) -> Result<Vec<McpToolFact>, String> {
    let start = src
        .find("const TOOL_SPECS: &[ToolSpec] = &[")
        .ok_or_else(|| {
            "src/mcp/tools.rs missing `const TOOL_SPECS: &[ToolSpec] = &[`".to_owned()
        })?;
    let slice = &src[start..];
    let end = slice
        .find("\n];")
        .ok_or_else(|| "src/mcp/tools.rs: unterminated `TOOL_SPECS` array".to_owned())?;
    let block = &slice[..end];

    let mut tools = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current_name: Option<String> = None;

    for line in block.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name: \"") {
            if let Some((name, _)) = rest.split_once('"') {
                if current_name.is_some() {
                    return Err(format!(
                        "src/mcp/tools.rs: ToolSpec `{name}` started before previous read_only field"
                    ));
                }
                current_name = Some(name.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("read_only: ") {
            let read_only = if rest.starts_with("true") {
                true
            } else if rest.starts_with("false") {
                false
            } else {
                continue;
            };
            if let Some(name) = current_name.take() {
                if !name.starts_with("nomayeah_") {
                    return Err(format!(
                        "src/mcp/tools.rs: tool `{name}` does not start with `nomayeah_`"
                    ));
                }
                if !seen.insert(name.clone()) {
                    return Err(format!("src/mcp/tools.rs: duplicate tool `{name}`"));
                }
                tools.push(McpToolFact { name, read_only });
            }
        }
    }

    if tools.is_empty() {
        return Err("src/mcp/tools.rs: parsed zero tools from TOOL_SPECS".to_owned());
    }
    Ok(tools)
}

fn parse_const_strings_with_prefix(src: &str, prefix: &str) -> Result<Vec<String>, String> {
    let mut values = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with(prefix) {
            if let Some((_, rhs)) = trimmed.split_once("= \"") {
                if let Some((val, _)) = rhs.split_once('"') {
                    values.push(val.to_owned());
                }
            }
        }
    }
    if values.is_empty() {
        return Err(format!("no constants matching `{prefix}` found"));
    }
    Ok(values)
}

fn parse_enum_extension_arms(src: &str, impl_header: &str) -> Result<Vec<String>, String> {
    let start = src
        .find(impl_header)
        .ok_or_else(|| format!("missing `{impl_header}`"))?;
    let after_impl = &src[start..];
    let fn_start = after_impl
        .find("pub const fn extension(")
        .ok_or_else(|| format!("{impl_header} missing `pub const fn extension`"))?;
    let fn_body = &after_impl[fn_start..];
    let fn_end = fn_body
        .find("\n    }")
        .ok_or_else(|| format!("{impl_header}::extension body not terminated"))?;
    let block = &fn_body[..fn_end];

    let mut exts = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Self::") {
            if let Some((_, rhs)) = trimmed.split_once("=> \"") {
                if let Some((ext, _)) = rhs.split_once('"') {
                    exts.push(ext.to_owned());
                }
            }
        }
    }
    if exts.is_empty() {
        return Err(format!("{impl_header}::extension parsed zero extensions"));
    }
    Ok(exts)
}

fn parse_eq_ignore_ascii_case_in_fn(src: &str, fn_sig: &str) -> Result<Vec<String>, String> {
    let start = src
        .find(fn_sig)
        .ok_or_else(|| format!("src/selection.rs missing `{fn_sig}`"))?;
    let slice = &src[start..];
    let end = slice
        .find("\n}")
        .ok_or_else(|| format!("src/selection.rs: `{fn_sig}` body not terminated"))?;
    let block = &slice[..end];

    let mut exts = Vec::new();
    let needle = "eq_ignore_ascii_case(\"";
    let mut cursor = block;
    while let Some(pos) = cursor.find(needle) {
        let rest = &cursor[pos + needle.len()..];
        if let Some((ext, tail)) = rest.split_once('"') {
            exts.push(ext.to_ascii_lowercase());
            cursor = tail;
        } else {
            break;
        }
    }
    if exts.is_empty() {
        return Err(format!(
            "src/selection.rs: `{fn_sig}` parsed zero extensions"
        ));
    }
    Ok(exts)
}

fn parse_capabilities_string_array(src: &str, key: &str) -> Result<Vec<String>, String> {
    let needle = format!("\"{key}\": [");
    let start = src
        .find(&needle)
        .ok_or_else(|| format!("src/mcp/mod.rs missing `{needle}` in capabilities_json"))?;
    let rest = &src[start + needle.len()..];
    let end = rest
        .find(']')
        .ok_or_else(|| format!("src/mcp/mod.rs: unterminated `{key}` array"))?;
    let inner = &rest[..end];

    let mut items = Vec::new();
    let mut cursor = inner;
    while let Some(q1) = cursor.find('"') {
        let after = &cursor[q1 + 1..];
        let Some((val, tail)) = after.split_once('"') else {
            break;
        };
        items.push(val.to_owned());
        cursor = tail;
    }
    if items.is_empty() {
        return Err(format!("src/mcp/mod.rs: `{key}` array is empty"));
    }
    Ok(items)
}

fn parse_wav_sample_codecs(src: &str) -> Result<(Vec<u16>, Vec<u16>), String> {
    let start = src
        .find("pub(crate) fn for_fmt(")
        .ok_or_else(|| "src/audio/silence.rs missing `SampleCodec::for_fmt`".to_owned())?;
    let slice = &src[start..];
    let end = slice
        .find("\n    }")
        .ok_or_else(|| "src/audio/silence.rs: `for_fmt` body not terminated".to_owned())?;
    let block = &slice[..end];

    let mut pcm_bits = Vec::new();
    let mut float_bits = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("(FmtInfo::TAG_PCM, ") {
            if let Some((num, _)) = rest.split_once(')') {
                if let Ok(bits) = num.trim().parse::<u16>() {
                    pcm_bits.push(bits);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("(FmtInfo::TAG_IEEE_FLOAT, ") {
            if let Some((num, _)) = rest.split_once(')') {
                if let Ok(bits) = num.trim().parse::<u16>() {
                    float_bits.push(bits);
                }
            }
        }
    }
    pcm_bits.sort_unstable();
    float_bits.sort_unstable();
    if pcm_bits.is_empty() || float_bits.is_empty() {
        return Err("src/audio/silence.rs: failed to parse WAV sample bit depths".to_owned());
    }
    Ok((pcm_bits, float_bits))
}

fn extract_data_paths(
    journal_src: &str,
    preset_src: &str,
    theme_src: &str,
) -> Result<DataPathFacts, String> {
    let override_env = parse_const_strings_with_prefix(journal_src, "pub const DATA_DIR_ENV:")?
        .into_iter()
        .next()
        .ok_or_else(|| "src/metadata/journal.rs missing DATA_DIR_ENV".to_owned())?;

    if !journal_src.contains(".join(\"nayuengin\").join(\"NomaYeah\")") {
        return Err(
            "src/metadata/journal.rs missing `.join(\"nayuengin\").join(\"NomaYeah\")`".to_owned(),
        );
    }
    if !journal_src.contains("default_local_data_dir().join(\"undo\")") {
        return Err(
            "src/metadata/journal.rs missing `default_local_data_dir().join(\"undo\")`".to_owned(),
        );
    }
    if !preset_src.contains("default_roaming_data_dir().join(\"presets.json\")") {
        return Err(
            "src/preset.rs missing `default_roaming_data_dir().join(\"presets.json\")`".to_owned(),
        );
    }
    if !theme_src.contains("default_roaming_data_dir().join(\"ui_prefs.json\")") {
        return Err(
            "src/ui/theme.rs missing `default_roaming_data_dir().join(\"ui_prefs.json\")`"
                .to_owned(),
        );
    }

    Ok(DataPathFacts {
        override_env,
        presets_path: r"%APPDATA%\nayuengin\NomaYeah\presets.json".to_owned(),
        ui_prefs_path: r"%APPDATA%\nayuengin\NomaYeah\ui_prefs.json".to_owned(),
        undo_dir: r"%LOCALAPPDATA%\nayuengin\NomaYeah\undo\".to_owned(),
    })
}

fn extract_latest_changelog_section(changelog: &str) -> Option<(String, String)> {
    let lines: Vec<&str> = changelog.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let Some(rest) = line.strip_prefix("## [") else {
            continue;
        };
        let Some((label, _)) = rest.split_once(']') else {
            continue;
        };
        if label.eq_ignore_ascii_case("unreleased") {
            continue;
        }
        if !is_semver_triple(label) {
            continue;
        }
        let mut body_lines = Vec::new();
        for next in &lines[idx + 1..] {
            if next.starts_with("## [") {
                break;
            }
            body_lines.push(*next);
        }
        return Some((label.to_owned(), body_lines.join("\n")));
    }
    None
}

fn is_semver_triple(s: &str) -> bool {
    let mut parts = s.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|ch| ch.is_ascii_digit())
                && b.bytes().all(|ch| ch.is_ascii_digit())
                && c.bytes().all(|ch| ch.is_ascii_digit())
    )
}

fn check_no_stale_asset_versions(
    file: &str,
    content: &str,
    expected_ver: &str,
    errors: &mut Vec<String>,
) {
    // Check `NomaYeah_<X.Y.Z>_x64-setup.exe`
    let mut cursor = content;
    while let Some(pos) = cursor.find("NomaYeah_") {
        let rest = &cursor[pos + "NomaYeah_".len()..];
        if let Some((ver, tail)) = rest.split_once("_x64-setup.exe") {
            if is_semver_triple(ver) && ver != expected_ver {
                errors.push(format!(
                    "{file} references stale installer `NomaYeah_{ver}_x64-setup.exe`, \
                     expected `{expected_ver}`"
                ));
            }
            cursor = tail;
        } else {
            cursor = rest;
        }
    }

    // Check `v<X.Y.Z>-lgpl-relink-kit.zip`
    let mut cursor = content;
    while let Some(pos) = cursor.find("-lgpl-relink-kit.zip") {
        let prefix = &cursor[..pos];
        if let Some(v_pos) = prefix.rfind('v') {
            let candidate = &prefix[v_pos + 1..];
            if is_semver_triple(candidate) && candidate != expected_ver {
                errors.push(format!(
                    "{file} references stale relink kit `v{candidate}-lgpl-relink-kit.zip`, \
                     expected `{expected_ver}`"
                ));
            }
        }
        cursor = &cursor[pos + "-lgpl-relink-kit.zip".len()..];
    }
}

fn extract_v_semver_tokens(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'v' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                    end += 1;
                }
                let candidate = &line[start..end];
                if is_semver_triple(candidate) {
                    found.push(candidate.to_owned());
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    found
}

fn extract_markdown_table_mcp_tools(doc: &str) -> BTreeSet<String> {
    let mut tools = BTreeSet::new();
    for line in doc.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("| `nomayeah_") {
            if let Some((suffix, _)) = rest.split_once('`') {
                let name = format!("nomayeah_{suffix}");
                if is_valid_tool_ident(&name) {
                    tools.insert(name);
                }
            }
        }
    }
    tools
}

fn extract_backtick_mcp_tools(doc: &str) -> BTreeSet<String> {
    let mut tools = BTreeSet::new();
    let mut cursor = doc;
    while let Some(pos) = cursor.find("`nomayeah_") {
        let rest = &cursor[pos + 1..];
        if let Some((token, tail)) = rest.split_once('`') {
            if token != "nomayeah_*" && is_valid_tool_ident(token) {
                tools.insert(token.to_owned());
            }
            cursor = tail;
        } else {
            break;
        }
    }
    tools
}

fn extract_identifier_mcp_tools(text: &str) -> BTreeSet<String> {
    let mut tools = BTreeSet::new();
    let mut cursor = text;
    while let Some(pos) = cursor.find("nomayeah_") {
        let prev_ok = pos == 0
            || !text.as_bytes()[..text.len() - cursor.len() + pos]
                .last()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        let slice = &cursor[pos..];
        let len = slice
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        let token = &slice[..len];
        if prev_ok && token.len() > "nomayeah_".len() && is_valid_tool_ident(token) {
            tools.insert(token.to_owned());
        }
        cursor = &slice[len.max(1)..];
    }
    tools
}

fn is_valid_tool_ident(name: &str) -> bool {
    name.starts_with("nomayeah_")
        && name.len() > "nomayeah_".len()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn extract_dot_extensions(segment: &str) -> BTreeSet<String> {
    let mut exts = BTreeSet::new();
    let mut cursor = segment;
    while let Some(pos) = cursor.find("`.") {
        let rest = &cursor[pos + 2..];
        if let Some((ext, tail)) = rest.split_once('`') {
            if !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                exts.insert(ext.to_ascii_lowercase());
            }
            cursor = tail;
        } else {
            break;
        }
    }
    exts
}

fn format_slash_list(exts: &[String], expand_ogg_vorbis: bool) -> String {
    exts.iter()
        .map(|ext| {
            if expand_ogg_vorbis && ext == "ogg" {
                "OGG Vorbis".to_owned()
            } else {
                ext.to_ascii_uppercase()
            }
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

fn compare_sets(
    context: &str,
    expected: &BTreeSet<String>,
    actual: &BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    let missing: Vec<&String> = expected.difference(actual).collect();
    let extra: Vec<&String> = actual.difference(expected).collect();
    if !missing.is_empty() {
        errors.push(format!(
            "{context}: missing expected item(s): {:?}",
            missing
        ));
    }
    if !extra.is_empty() {
        errors.push(format!("{context}: unexpected extra item(s): {:?}", extra));
    }
}

fn parse_defined_labels(raw: &str) -> BTreeSet<String> {
    let mut labels = BTreeSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("- name:") {
            let val = unquote_yaml_scalar(rest.trim());
            if !val.is_empty() {
                labels.insert(val);
            }
        }
    }
    labels
}

fn collect_renovate_labels(val: &JsonValue) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    collect_renovate_labels_rec(val, &mut out);
    out
}

fn collect_renovate_labels_rec(val: &JsonValue, out: &mut BTreeSet<String>) {
    match val {
        JsonValue::Object(map) => {
            for (k, v) in map {
                if k == "labels" {
                    if let Some(arr) = v.as_array() {
                        for item in arr {
                            if let Some(s) = item.as_str() {
                                out.insert(s.to_owned());
                            }
                        }
                    }
                } else {
                    collect_renovate_labels_rec(v, out);
                }
            }
        }
        JsonValue::Array(arr) => {
            for item in arr {
                collect_renovate_labels_rec(item, out);
            }
        }
        _ => {}
    }
}

fn parse_labeler_keys(raw: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for line in raw.lines() {
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            continue;
        }
        let trimmed = line.trim();
        if let Some(key) = trimmed.strip_suffix(':') {
            let unquoted = unquote_yaml_scalar(key.trim());
            if !unquoted.is_empty() {
                keys.insert(unquoted);
            }
        }
    }
    keys
}

fn parse_release_yml_labels(raw: &str) -> BTreeSet<String> {
    let mut labels = BTreeSet::new();
    let mut in_labels_indent: Option<usize> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if let Some(base_indent) = in_labels_indent {
            if indent <= base_indent {
                in_labels_indent = None;
            } else if let Some(rest) = trimmed.strip_prefix("- ") {
                let val = unquote_yaml_scalar(rest.trim());
                if !val.is_empty() {
                    labels.insert(val);
                }
                continue;
            }
        }
        if trimmed == "labels:" {
            in_labels_indent = Some(indent);
        }
    }
    labels
}

fn parse_issue_template_labels(raw: &str) -> BTreeSet<String> {
    let mut labels = BTreeSet::new();
    for line in raw.lines() {
        if line.starts_with("labels:") {
            let rhs = line.trim_start_matches("labels:").trim();
            if let Some(inner) = rhs.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                for item in inner.split(',') {
                    let val = unquote_yaml_scalar(item.trim());
                    if !val.is_empty() {
                        labels.insert(val);
                    }
                }
            }
        }
    }
    labels
}

fn unquote_yaml_scalar(s: &str) -> String {
    if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn extract_attr_values(html: &str, prefix: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut cursor = html;
    while let Some(pos) = cursor.find(prefix) {
        let rest = &cursor[pos + prefix.len()..];
        if let Some((val, tail)) = rest.split_once('"') {
            values.push(val.to_owned());
            cursor = tail;
        } else {
            break;
        }
    }
    values
}

fn collect_files_with_extensions(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_files_with_extensions(&path, exts, out);
        } else if path.is_file() {
            let ext_match = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| exts.iter().any(|allowed| e.eq_ignore_ascii_case(allowed)));
            if ext_match {
                out.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const FIXTURE_FILES: &[&str] = &[
        "Cargo.toml",
        "Cargo.lock",
        "xtask/Cargo.toml",
        "rust-toolchain.toml",
        "assets/nsis/installer.nsi",
        "CHANGELOG.md",
        "README.md",
        "README.en.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "AGENTS.md",
        "docs/MCP_REFERENCE.md",
        "docs/WAV_PRESERVATION.md",
        "docs/WINDOWS_RELINK.md",
        "src/mcp/tools.rs",
        "src/mcp/mod.rs",
        "src/pipeline/mod.rs",
        "src/metadata/model.rs",
        "src/selection.rs",
        "src/audio/silence.rs",
        "src/metadata/journal.rs",
        "src/preset.rs",
        "src/ui/theme.rs",
        ".github/labels.yml",
        ".github/labeler.yml",
        ".github/release.yml",
        ".github/renovate.json",
        ".github/ISSUE_TEMPLATE/config.yml",
        ".github/ISSUE_TEMPLATE/bug_report.yml",
        ".github/ISSUE_TEMPLATE/feature_request.yml",
        ".github/ISSUE_TEMPLATE/question.yml",
    ];

    fn clone_fixture_repo() -> TempDir {
        let src_root = repo_root();
        let temp = TempDir::new().unwrap();
        for rel in FIXTURE_FILES {
            let dst = temp.path().join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::copy(src_root.join(rel), &dst)
                .unwrap_or_else(|err| panic!("failed to copy {rel}: {err}"));
        }
        let claude_src = src_root.join("CLAUDE.md");
        if claude_src.is_file() {
            fs::copy(&claude_src, temp.path().join("CLAUDE.md"))
                .expect("failed to copy optional CLAUDE.md");
        }
        temp
    }

    fn check_drift_after_replace(root: &Path, rel: &str, from: &str, to: &str) -> String {
        let path = root.join(rel);
        let original = fs::read_to_string(&path).unwrap();
        assert!(
            original.contains(from),
            "expected `{from}` in {rel} before mutation"
        );
        fs::write(&path, original.replacen(from, to, 1)).unwrap();
        let err = check(root).expect_err(&format!(
            "expected docs-sync to fail after mutating `{from}` -> `{to}` in {rel}"
        ));
        fs::write(&path, original).unwrap();
        err
    }

    fn populate_valid_site(root: &Path) {
        let facts = extract_doc_facts(root).unwrap();
        let facts_json = render_doc_facts_json(root).unwrap();
        let site = root.join("site");
        fs::create_dir_all(site.join("docs")).unwrap();
        fs::create_dir_all(site.join("en/docs")).unwrap();
        fs::create_dir_all(site.join("assets/data")).unwrap();
        fs::write(site.join(".nojekyll"), "").unwrap();
        fs::write(site.join("facts.json"), facts_json).unwrap();
        fs::write(
            site.join("robots.txt"),
            format!(
                "# llms.txt & llms-full.txt\nUser-agent: *\nAllow: /\nSitemap: {SITE_BASE_URL}sitemap.xml\n"
            ),
        )
        .unwrap();

        let ver = &facts.version;
        let total = facts.mcp.total_tools;
        let write_count = facts.mcp.write_tools;
        let res_count = facts.mcp.resources.len();
        let prompt_count = facts.mcp.prompts.len();
        let enc_ver = facts.lgpl_crates.get("mp3lame-encoder").unwrap();
        let sys_ver = facts.lgpl_crates.get("mp3lame-sys").unwrap();

        let tool_list: String = facts
            .mcp
            .tools
            .iter()
            .map(|t| format!("- `{}`\n", t.name))
            .collect();
        let res_list: String = facts
            .mcp
            .resources
            .iter()
            .map(|r| format!("- `{r}`\n"))
            .collect();
        let prompt_list: String = facts
            .mcp
            .prompts
            .iter()
            .map(|p| format!("- `{p}`\n"))
            .collect();

        fs::write(
            site.join("llms.txt"),
            format!(
                "# NomaYeah\n- **Version**: {ver}\n- **MSRV**: Rust {}\n- **MCP**: {total} tools\n\
                 - **Formats**: WAV / MP3 / OGG / FLAC\n\
                 - **Data override**: `{}`\n\
                 - Home (JA): {SITE_BASE_URL}\n\
                 - Home (EN): {SITE_BASE_URL}en/\n\
                 - Installer: NomaYeah_{ver}_x64-setup.exe\n",
                facts.msrv.app, facts.data_paths.override_env
            ),
        )
        .unwrap();

        fs::write(
            site.join("llms-full.txt"),
            format!(
                "# NomaYeah Full Reference (v{ver})\n\
                 - Official Website (JA): {SITE_BASE_URL}\n\
                 - Official Website (EN): {SITE_BASE_URL}en/\n\n\
                 ## Specs\n- Formats: WAV / MP3 / OGG / FLAC\n\
                 - MSRV: Rust {} / xtask {}\n\
                 - Data: `{}` / `{}` / `{}` / `{}`\n\
                 - LGPL: mp3lame-encoder {enc_ver}, mp3lame-sys {sys_ver}\n\
                 ## MCP ({total} tools)\n{tool_list}\n\
                 ## Resources\n{res_list}\n## Prompts\n{prompt_list}\n\
                 Installer: NomaYeah_{ver}_x64-setup.exe / v{ver}-lgpl-relink-kit.zip\n",
                facts.msrv.app,
                facts.msrv.xtask,
                facts.data_paths.override_env,
                facts.data_paths.presets_path,
                facts.data_paths.ui_prefs_path,
                facts.data_paths.undo_dir,
            ),
        )
        .unwrap();

        let wrap_page = |lang: &str, logical_rel: &str, body: &str| -> String {
            let suffix = site_page_url_suffix(logical_rel);
            let ja_url = format!("{SITE_BASE_URL}{suffix}");
            let en_url = format!("{SITE_BASE_URL}en/{suffix}");
            let self_url = if lang == "en" { &en_url } else { &ja_url };
            format!(
                "<!doctype html><html lang=\"{lang}\" data-nomayeah-version=\"{ver}\"><head>\
                 <link rel=\"canonical\" href=\"{self_url}\">\
                 <link rel=\"alternate\" hreflang=\"ja\" href=\"{ja_url}\">\
                 <link rel=\"alternate\" hreflang=\"en\" href=\"{en_url}\">\
                 <link rel=\"alternate\" hreflang=\"x-default\" href=\"{ja_url}\">\
                 <meta property=\"og:url\" content=\"{self_url}\">\
                 </head><body>{body}</body></html>"
            )
        };

        let home_body_ja = format!(
            "<script type=\"application/ld+json\">{{\"softwareVersion\":\"{ver}\"}}</script>\
             <p>v{ver} WAV MP3 OGG FLAC .wav Rust {} {write_count} ツール</p>\
             <a href=\"docs/mcp.html\">MCP</a>\
             <a href=\"en/\">English</a>\
             <a href=\"https://github.com/nayuengin/noma-yeah/releases/download/v{ver}/NomaYeah_{ver}_x64-setup.exe\">Download</a>\
             <a href=\"https://github.com/nayuengin/noma-yeah/releases/download/v{ver}/v{ver}-lgpl-relink-kit.zip\">Relink Kit</a>",
            facts.msrv.app,
        );
        let home_body_en = format!(
            "<script type=\"application/ld+json\">{{\"softwareVersion\":\"{ver}\"}}</script>\
             <p>v{ver} WAV MP3 OGG FLAC .wav Rust {} {write_count} tools. Desktop GUI is Japanese only.</p>\
             <a href=\"docs/mcp.html\">MCP</a>\
             <a href=\"../\">日本語</a>\
             <a href=\"https://github.com/nayuengin/noma-yeah/releases/download/v{ver}/NomaYeah_{ver}_x64-setup.exe\">Download</a>\
             <a href=\"https://github.com/nayuengin/noma-yeah/releases/download/v{ver}/v{ver}-lgpl-relink-kit.zip\">Relink Kit</a>",
            facts.msrv.app,
        );
        fs::write(
            site.join("index.html"),
            wrap_page("ja", "index.html", &home_body_ja),
        )
        .unwrap();
        fs::write(
            site.join("en/index.html"),
            wrap_page("en", "index.html", &home_body_en),
        )
        .unwrap();

        let html_tools: String = facts
            .mcp
            .tools
            .iter()
            .map(|t| format!("<li><code>{}</code></li>", t.name))
            .collect();
        let html_res: String = facts
            .mcp
            .resources
            .iter()
            .map(|r| format!("<li><code>{r}</code></li>"))
            .collect();
        let html_prompts: String = facts
            .mcp
            .prompts
            .iter()
            .map(|p| format!("<li><code>{p}</code></li>"))
            .collect();
        let mcp_body_ja = format!(
            "<input data-search-index=\"../assets/data/search-index.json\">\
             <p>{total} ツール, {write_count} ツール, {res_count} Resources, {prompt_count} Prompts</p>\
             <p>.wav .mp3 .ogg .flac .png .jpg .jpeg .webp {}</p>\
             <ul>{html_tools}{html_res}{html_prompts}</ul>",
            facts.data_paths.override_env
        );
        let mcp_body_en = format!(
            "<input data-search-index=\"../../assets/data/search-index.json\">\
             <p>{total} tools, {write_count} write tools, {res_count} Resources, {prompt_count} Prompts</p>\
             <p>.wav .mp3 .ogg .flac .png .jpg .jpeg .webp {}</p>\
             <ul>{html_tools}{html_res}{html_prompts}</ul>",
            facts.data_paths.override_env
        );
        fs::write(
            site.join("docs/mcp.html"),
            wrap_page("ja", "docs/mcp.html", &mcp_body_ja),
        )
        .unwrap();
        fs::write(
            site.join("en/docs/mcp.html"),
            wrap_page("en", "docs/mcp.html", &mcp_body_en),
        )
        .unwrap();

        let install_body = format!(
            "<p>Rust {} xtask {} {} {} {} {}</p>",
            facts.msrv.app,
            facts.msrv.xtask,
            facts.data_paths.override_env,
            facts.data_paths.presets_path,
            facts.data_paths.ui_prefs_path,
            facts.data_paths.undo_dir,
        );
        fs::write(
            site.join("docs/installation.html"),
            wrap_page("ja", "docs/installation.html", &install_body),
        )
        .unwrap();
        fs::write(
            site.join("en/docs/installation.html"),
            wrap_page("en", "docs/installation.html", &install_body),
        )
        .unwrap();

        let wav_body = "<table><tr><td>0x0001</td><td>8</td></tr><tr><td>16</td><td>24</td></tr>\
             <tr><td>0x0003</td><td>32</td><td>64</td></tr><tr><td>0xFFFE</td></tr></table>";
        fs::write(
            site.join("docs/wav-preservation.html"),
            wrap_page("ja", "docs/wav-preservation.html", wav_body),
        )
        .unwrap();
        fs::write(
            site.join("en/docs/wav-preservation.html"),
            wrap_page("en", "docs/wav-preservation.html", wav_body),
        )
        .unwrap();

        let project_body = format!(
            "<p>mp3lame-encoder {enc_ver} mp3lame-sys {sys_ver} Rust {} xtask {}</p>",
            facts.msrv.app, facts.msrv.xtask,
        );
        fs::write(
            site.join("docs/project.html"),
            wrap_page("ja", "docs/project.html", &project_body),
        )
        .unwrap();
        fs::write(
            site.join("en/docs/project.html"),
            wrap_page("en", "docs/project.html", &project_body),
        )
        .unwrap();

        fs::write(
            site.join("assets/data/search-index.json"),
            r#"{"ja":[{"title":"MCP","href":"mcp.html"}],"en":[{"title":"MCP","href":"mcp.html"}]}"#,
        )
        .unwrap();

        fs::write(
            site.join("sitemap.xml"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset>\n\
                 <url><loc>{SITE_BASE_URL}</loc><xhtml:link rel=\"alternate\" hreflang=\"x-default\" href=\"{SITE_BASE_URL}\"/></url>\n\
                 <url><loc>{SITE_BASE_URL}en/</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}docs/mcp.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}en/docs/mcp.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}docs/installation.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}en/docs/installation.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}docs/wav-preservation.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}en/docs/wav-preservation.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}docs/project.html</loc></url>\n\
                 <url><loc>{SITE_BASE_URL}en/docs/project.html</loc></url>\n\
                 </urlset>\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn current_repository_passes_docs_sync_and_renders_valid_doc_facts() {
        let root = repo_root();
        check(&root).expect("current repository must pass all docs-sync checks");
        let facts = extract_doc_facts(&root).unwrap();
        assert_eq!(facts.mcp.total_tools, 18);
        assert_eq!(facts.mcp.read_only_tools, 6);
        assert_eq!(facts.mcp.write_tools, 12);
        assert_eq!(facts.formats.convert_input, vec!["wav"]);
        assert_eq!(
            facts.formats.convert_output,
            vec!["wav", "mp3", "ogg", "flac"]
        );
        assert_eq!(
            facts.formats.metadata_edit,
            vec!["wav", "mp3", "ogg", "flac"]
        );
        assert_eq!(
            facts.formats.artwork_input,
            vec!["png", "jpg", "jpeg", "webp"]
        );
        let json = render_doc_facts_json(&root).unwrap();
        let parsed: JsonValue = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["version"], facts.version);
    }

    #[test]
    fn negative_version_drift_fails_for_lock_installer_changelog_and_readmes() {
        let temp = clone_fixture_repo();

        let err = check_drift_after_replace(
            temp.path(),
            "Cargo.lock",
            "name = \"wav-silence-normalizer\"\nversion = \"1.4.2\"",
            "name = \"wav-silence-normalizer\"\nversion = \"1.4.0\"",
        );
        assert!(err.contains("Cargo.lock"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "assets/nsis/installer.nsi",
            "!define VERSION \"{{version}}\"",
            "!define VERSION \"1.4.0\"",
        );
        assert!(err.contains("assets/nsis/installer.nsi"), "got:\n{err}");

        let err =
            check_drift_after_replace(temp.path(), "CHANGELOG.md", "## [1.4.2]", "## [1.4.0]");
        assert!(err.contains("CHANGELOG.md"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "README.md",
            "**現行バージョン**: `v1.4.2`",
            "**現行バージョン**: `v1.4.0`",
        );
        assert!(err.contains("README.md"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "README.en.md",
            "**Current version**: `v1.4.2`",
            "**Current version**: `v1.4.0`",
        );
        assert!(err.contains("README.en.md"), "got:\n{err}");
    }

    #[test]
    fn negative_mcp_tool_count_and_name_drift_fails() {
        let temp = clone_fixture_repo();

        let err = check_drift_after_replace(
            temp.path(),
            "docs/MCP_REFERENCE.md",
            "| `nomayeah_delete_preset` |",
            "| `nomayeah_removed_preset` |",
        );
        assert!(
            err.contains("nomayeah_delete_preset") && err.contains("nomayeah_removed_preset"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "README.en.md",
            "### Capabilities (18 tools, 3 resources, 3 prompts)",
            "### Capabilities (17 tools, 3 resources, 3 prompts)",
        );
        assert!(err.contains("README.en.md missing heading"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "README.md",
            "`nomayeah_delete_preset`",
            "`nomayeah_delete_preset`, `nomayeah_bogus_tool`",
        );
        assert!(err.contains("nomayeah_bogus_tool"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "src/mcp/tools.rs",
            "        name: \"nomayeah_delete_preset\",\n        read_only: false,",
            "        name: \"nomayeah_delete_preset\",\n        read_only: false,\n    },\n    ToolSpec {\n        name: \"nomayeah_new_undocumented\",\n        read_only: true,",
        );
        assert!(err.contains("nomayeah_new_undocumented"), "got:\n{err}");
    }

    #[test]
    fn negative_supported_format_drift_fails() {
        let temp = clone_fixture_repo();

        let err = check_drift_after_replace(
            temp.path(),
            "docs/MCP_REFERENCE.md",
            "`.wav`, `.mp3`, `.ogg`, `.flac`",
            "`.wav`, `.mp3`, `.ogg`",
        );
        assert!(
            err.contains("対象音声形式") && err.contains("flac"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "README.en.md",
            "4-format batch conversion",
            "3-format batch conversion",
        );
        assert!(err.contains("4-format batch conversion"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "README.md",
            "4 形式の一括変換",
            "3 形式の一括変換",
        );
        assert!(err.contains("4 形式の一括変換"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "docs/WAV_PRESERVATION.md",
            "| `0x0003` IEEE float | 64 |",
            "| `0x0003` IEEE float | 128 |",
        );
        assert!(err.contains("WAV_PRESERVATION.md"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "src/mcp/mod.rs",
            "\"convert_output\": [\"wav\", \"mp3\", \"ogg\", \"flac\"]",
            "\"convert_output\": [\"wav\", \"mp3\", \"ogg\"]",
        );
        assert!(
            err.contains("capabilities_json.formats.convert_output"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "src/pipeline/mod.rs",
            "Self::Flac => \"flac\",",
            "Self::Flac => \"flac\",\n            Self::Opus => \"opus\",",
        );
        assert!(
            err.contains("capabilities_json.formats.convert_output") && err.contains("opus"),
            "got:\n{err}"
        );
    }

    #[test]
    fn negative_msrv_and_data_path_drift_fails() {
        let temp = clone_fixture_repo();

        let err = check_drift_after_replace(
            temp.path(),
            "Cargo.toml",
            "rust-version = \"1.95\"",
            "rust-version = \"1.96\"",
        );
        assert!(
            err.contains("README.md MSRV mismatch")
                && err.contains("README.en.md MSRV mismatch")
                && err.contains("CONTRIBUTING.md MSRV mismatch")
                && err.contains("AGENTS.md MSRV mismatch"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "xtask/Cargo.toml",
            "rust-version = \"1.88\"",
            "rust-version = \"1.90\"",
        );
        assert!(
            err.contains("docs/WINDOWS_RELINK.md MSRV mismatch"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "README.md",
            r"%APPDATA%\nayuengin\NomaYeah\presets.json",
            r"%APPDATA%\old\presets.json",
        );
        assert!(
            err.contains("README.md missing canonical persistent data path"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "docs/WINDOWS_RELINK.md",
            "mp3lame-encoder-0.2.5",
            "mp3lame-encoder-0.2.4",
        );
        assert!(
            err.contains("docs/WINDOWS_RELINK.md LGPL crate version mismatch"),
            "got:\n{err}"
        );
    }

    #[test]
    fn negative_github_ops_config_drift_fails() {
        let temp = clone_fixture_repo();

        let dep_path = temp.path().join(".github/dependabot.yml");
        fs::write(&dep_path, "version: 2\n").unwrap();
        let err = check(temp.path()).unwrap_err();
        fs::remove_file(&dep_path).unwrap();
        assert!(err.contains("dependabot.yml must not exist"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            ".github/release.yml",
            "\"Problem: Bug\"",
            "\"type/bug\"",
        );
        assert!(
            err.contains(".github/release.yml references undefined label `type/bug`"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            ".github/labeler.yml",
            "\"Scope: MCP\":",
            "\"scope/mcp\":",
        );
        assert!(
            err.contains(".github/labeler.yml references undefined label `scope/mcp`"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            ".github/ISSUE_TEMPLATE/bug_report.yml",
            "\"Problem: Bug\"",
            "\"legacy-bug\"",
        );
        assert!(
            err.contains("bug_report.yml references undefined label `legacy-bug`"),
            "got:\n{err}"
        );
    }

    #[test]
    fn site_sync_passes_when_matching_and_fails_on_drift() {
        let temp = clone_fixture_repo();
        populate_valid_site(temp.path());
        check(temp.path()).expect("matching site/ fixture must pass docs-sync");

        let err = check_drift_after_replace(
            temp.path(),
            "site/facts.json",
            "\"version\": \"1.4.2\"",
            "\"version\": \"1.4.0\"",
        );
        assert!(
            err.contains("site/facts.json is out of date"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "site/llms.txt",
            "NomaYeah_1.4.2_x64-setup.exe",
            "NomaYeah_1.4.0_x64-setup.exe",
        );
        assert!(
            err.contains("site/llms.txt references stale installer"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "site/llms-full.txt",
            "- `nomayeah_apply_plan`\n",
            "",
        );
        assert!(
            err.contains("site/llms-full.txt MCP tools") && err.contains("nomayeah_apply_plan"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "site/index.html",
            "data-nomayeah-version=\"1.4.2\"",
            "data-nomayeah-version=\"1.4.0\"",
        );
        assert!(err.contains("data-nomayeah-version"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/docs/mcp.html",
            "</ul>",
            "<li><code>nomayeah_fake_site_tool</code></li></ul>",
        );
        assert!(err.contains("nomayeah_fake_site_tool"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/docs/mcp.html",
            "nomayeah://history",
            "nomayeah://missing",
        );
        assert!(err.contains("nomayeah://history"), "got:\n{err}");

        let err =
            check_drift_after_replace(temp.path(), "site/docs/installation.html", "1.95", "1.94");
        assert!(err.contains("missing MSRV `1.95`"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/docs/wav-preservation.html",
            "<td>64</td>",
            "<td>128</td>",
        );
        assert!(
            err.contains("missing IEEE float bit depth `64`"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "site/docs/project.html",
            "mp3lame-encoder 0.2.5",
            "mp3lame-encoder 0.2.4",
        );
        assert!(err.contains("LGPL crate version mismatch"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/index.html",
            "href=\"docs/mcp.html\"",
            "href=\"docs/nonexistent.html\"",
        );
        assert!(err.contains("broken local reference"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/index.html",
            "href=\"docs/mcp.html\"",
            "href=\"#\"",
        );
        assert!(err.contains("placeholder link"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/sitemap.xml",
            "<url><loc>https://nayuengin.github.io/noma-yeah/docs/project.html</loc></url>\n",
            "",
        );
        assert!(
            err.contains("sitemap.xml URLs") && err.contains("docs/project.html"),
            "got:\n{err}"
        );

        let err = check_drift_after_replace(
            temp.path(),
            "site/en/docs/mcp.html",
            "data-search-index=\"../../assets/data/search-index.json\"",
            "data-search-index=\"../assets/data/search-index.json\"",
        );
        assert!(err.contains("broken local reference"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/assets/data/search-index.json",
            "\"href\":\"mcp.html\"",
            "\"href\":\"missing.html\"",
        );
        assert!(err.contains("broken href `missing.html`"), "got:\n{err}");
    }

    #[test]
    fn negative_locale_layout_and_seo_drift_fails() {
        let temp = clone_fixture_repo();
        populate_valid_site(temp.path());
        check(temp.path()).expect("matching fixture must pass");

        // 1. Legacy README.ja.md reintroduction must fail.
        let legacy_readme = temp.path().join("README.ja.md");
        fs::write(&legacy_readme, "# legacy\n").unwrap();
        let err = check(temp.path()).unwrap_err();
        fs::remove_file(&legacy_readme).unwrap();
        assert!(err.contains("README.ja.md must not exist"), "got:\n{err}");

        // 2. Legacy site/ja/ directory reintroduction must fail.
        let legacy_site_ja = temp.path().join("site/ja");
        fs::create_dir_all(&legacy_site_ja).unwrap();
        let err = check(temp.path()).unwrap_err();
        fs::remove_dir_all(&legacy_site_ja).unwrap();
        assert!(err.contains("site/ja must not exist"), "got:\n{err}");

        // 3. Missing Japanese-only GUI notice in README.en.md must fail.
        let readme_en_path = temp.path().join("README.en.md");
        let original_en = fs::read_to_string(&readme_en_path).unwrap();
        fs::write(
            &readme_en_path,
            original_en
                .replace("Japanese only", "localized")
                .replace("Japanese-only", "localized"),
        )
        .unwrap();
        let err = check(temp.path()).unwrap_err();
        fs::write(&readme_en_path, original_en).unwrap();
        assert!(
            err.contains("README.en.md must state that the desktop GUI is Japanese-only"),
            "got:\n{err}"
        );

        // 4. Wrong HTML lang attribute on root / en pages must fail.
        let err = check_drift_after_replace(
            temp.path(),
            "site/index.html",
            "<html lang=\"ja\"",
            "<html lang=\"en\"",
        );
        assert!(
            err.contains("must declare `<html lang=\"ja\"`"),
            "got:\n{err}"
        );

        // 5. Wrong x-default hreflang pointing to /en/ must fail.
        let err = check_drift_after_replace(
            temp.path(),
            "site/en/index.html",
            "<link rel=\"alternate\" hreflang=\"x-default\" href=\"https://nayuengin.github.io/noma-yeah/\">",
            "<link rel=\"alternate\" hreflang=\"x-default\" href=\"https://nayuengin.github.io/noma-yeah/en/\">",
        );
        assert!(
            err.contains("missing expected locale/SEO tag"),
            "got:\n{err}"
        );

        // 6. Missing Japanese-only GUI notice in site/en/index.html must fail.
        let err = check_drift_after_replace(
            temp.path(),
            "site/en/index.html",
            "Japanese only",
            "multilingual",
        );
        assert!(
            err.contains("site/en/index.html must state that the desktop GUI is Japanese-only"),
            "got:\n{err}"
        );

        // 7. Unpaired single-language page must fail JA/EN parity check.
        let extra = temp.path().join("site/docs/extra.html");
        fs::write(
            &extra,
            "<!doctype html><html lang=\"ja\" data-nomayeah-version=\"1.4.2\"><head>\
             <link rel=\"canonical\" href=\"https://nayuengin.github.io/noma-yeah/docs/extra.html\">\
             <link rel=\"alternate\" hreflang=\"ja\" href=\"https://nayuengin.github.io/noma-yeah/docs/extra.html\">\
             <link rel=\"alternate\" hreflang=\"en\" href=\"https://nayuengin.github.io/noma-yeah/en/docs/extra.html\">\
             <link rel=\"alternate\" hreflang=\"x-default\" href=\"https://nayuengin.github.io/noma-yeah/docs/extra.html\">\
             <meta property=\"og:url\" content=\"https://nayuengin.github.io/noma-yeah/docs/extra.html\">\
             </head><body></body></html>",
        )
        .unwrap();
        let err = check(temp.path()).unwrap_err();
        fs::remove_file(&extra).unwrap();
        assert!(
            err.contains("JA root pages vs site/en/ pages") && err.contains("docs/extra.html"),
            "got:\n{err}"
        );

        // 8. Legacy /ja/ URL in llms.txt or sitemap.xml x-default pointing to /en/ must fail.
        let err = check_drift_after_replace(
            temp.path(),
            "site/llms.txt",
            "https://nayuengin.github.io/noma-yeah/en/",
            "https://nayuengin.github.io/noma-yeah/ja/",
        );
        assert!(err.contains("legacy Japanese site URL"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "site/sitemap.xml",
            "hreflang=\"x-default\" href=\"https://nayuengin.github.io/noma-yeah/\"",
            "hreflang=\"x-default\" href=\"https://nayuengin.github.io/noma-yeah/en/\"",
        );
        assert!(
            err.contains("hreflang=\"x-default\"` must point to Japanese root URLs"),
            "got:\n{err}"
        );
    }

    #[test]
    fn docs_sync_allows_absent_claude_md_and_catches_drift_when_present() {
        let temp = clone_fixture_repo();
        let claude_path = temp.path().join("CLAUDE.md");
        if claude_path.is_file() {
            fs::remove_file(&claude_path).unwrap();
        }
        check(temp.path()).expect("public tree without CLAUDE.md must pass docs-sync");

        fs::write(
            &claude_path,
            "全 18 `nomayeah_*` ツール\n\
             `NOMAYEAH_DATA_DIR`\n\
             `%APPDATA%\\nayuengin\\NomaYeah\\`\n\
             `%LOCALAPPDATA%\\nayuengin\\NomaYeah\\undo\\`\n",
        )
        .unwrap();
        check(temp.path()).expect("dev tree with synchronized CLAUDE.md must pass docs-sync");

        let err = check_drift_after_replace(
            temp.path(),
            "CLAUDE.md",
            "全 18 `nomayeah_*` ツール",
            "全 17 `nomayeah_*` ツール",
        );
        assert!(err.contains("CLAUDE.md must contain"), "got:\n{err}");

        let err = check_drift_after_replace(
            temp.path(),
            "CLAUDE.md",
            "NOMAYEAH_DATA_DIR",
            "LEGACY_DATA_DIR",
        );
        assert!(
            err.contains("CLAUDE.md missing canonical persistent data path"),
            "got:\n{err}"
        );
    }
}
