//! Deterministic generator and freshness checker for `THIRD_PARTY_NOTICES.md`.
//!
//! Resolves the exact Windows (`x86_64-pc-windows-msvc`) statically linked runtime crate
//! graph from `Cargo.lock` via `cargo metadata --format-version 1 --filter-platform
//! x86_64-pc-windows-msvc --locked`, reads upstream license/notice files directly from
//! the unpacked Cargo registry cache, and combines them with NomaYeah's bundled C-codec
//! (LAME / libvorbis / libogg), MPL-2.0 (Symphonia), and NSIS 3.09 legal disclosures.
//!
//! Usage:
//! - `cargo xtask notices`          — regenerate `THIRD_PARTY_NOTICES.md`
//! - `cargo xtask notices --check`  — verify `THIRD_PARTY_NOTICES.md` is up to date

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::notices_supplemental::{
    ACCESSKIT_CHROMIUM_LICENSE_TEXT, CURSOR_ICON_W3C_SHORT_NOTICE_TEXT,
    FUTURES_CHANNEL_VYUKOV_BSD_TEXT, IMAGE_IJG_NOTICE_TEXT, KHRONOS_EGL_XML_LICENSE_TEXT,
    KHRONOS_WGL_XML_NOTICE_TEXT, NSIS_COPYING_TEXT, NSIS_TAURI_UTILS_MIT_TEXT,
    PROGRESS_STREAMS_1_1_0_MIT_TEXT, RING_0_16_20_ADDITIONAL_CRYPTO_ISC_TEXT,
    RING_0_16_20_LICENSE_TEXT, RMCP_LEGACY_MIT_TEXT, RUSTLS_SCT_ISC_TEXT,
    RUSTLS_WEBPKI_LICENSE_TEXT, SCHEMARS_REGEX_SYNTAX_MIT_TEXT, SPIN_0_5_2_MIT_TEXT,
    UNICODE_LICENSE_V3_TEXT, UNTRUSTED_0_7_1_LICENSE_TEXT, UREQ_2_7_1_MIT_TEXT,
    VORBIS_RS_LICENSE_TEXT, W3C_SOFTWARE_AND_DOCUMENT_LICENSE_TEXT, WINIT_W3C_SHORT_NOTICE_TEXT,
};
use crate::{repo_root, tool_command};

pub const TARGET_TRIPLE: &str = "x86_64-pc-windows-msvc";
const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.md";
const USAGE: &str = "usage: cargo xtask notices [--check]";

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<MetadataPackage>,
    resolve: MetadataResolve,
}

#[derive(Debug, Clone, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    version: String,
    manifest_path: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    license_file: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    targets: Vec<MetadataTarget>,
}

#[derive(Debug, Clone, Deserialize)]
struct MetadataTarget {
    #[serde(default)]
    kind: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MetadataResolve {
    root: Option<String>,
    nodes: Vec<MetadataNode>,
}

#[derive(Debug, Deserialize)]
struct MetadataNode {
    id: String,
    #[serde(default)]
    deps: Vec<MetadataDep>,
}

#[derive(Debug, Deserialize)]
struct MetadataDep {
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<MetadataDepKind>,
}

#[derive(Debug, Deserialize)]
struct MetadataDepKind {
    kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCrate {
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub license_file: Option<String>,
    pub repository: Option<String>,
    pub homepage: Option<String>,
    pub authors: Vec<String>,
    pub manifest_dir: PathBuf,
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let check_only = match args {
        [] => false,
        ["--check"] => true,
        ["--help"] | ["-h"] => return Err(USAGE.to_owned()),
        other => {
            return Err(format!(
                "unknown argument(s) `{}`\n{USAGE}",
                other.join(" ")
            ))
        }
    };

    let root = repo_root();
    if check_only {
        check(&root)?;
        println!("{NOTICES_FILE} is up to date.");
        return Ok(());
    }

    let rendered = render_notices_for_repo(&root)?;
    let path = root.join(NOTICES_FILE);
    fs::write(&path, rendered.as_bytes())
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    println!("Wrote {} ({} bytes)", path.display(), rendered.len());
    Ok(())
}

/// Gate entry point called by `cargo xtask verify`.
pub fn check(root: &Path) -> Result<(), String> {
    let crates = resolve_runtime_crates(root)?;
    let rendered = render_notices(&crates)?;
    let notices_path = root.join(NOTICES_FILE);
    let current = fs::read_to_string(&notices_path)
        .map_err(|err| format!("cannot read {}: {err}", notices_path.display()))?;
    verify_notices_match(&current, &rendered, &crates)
}

pub fn render_notices_for_repo(root: &Path) -> Result<String, String> {
    let crates = resolve_runtime_crates(root)?;
    render_notices(&crates)
}

pub(crate) fn metadata_command(root: &Path) -> Command {
    let mut cmd = tool_command("cargo");
    cmd.args([
        "metadata",
        "--format-version",
        "1",
        "--filter-platform",
        TARGET_TRIPLE,
        "--locked",
    ])
    .current_dir(root);
    cmd
}

/// Resolves all statically linked Windows normal runtime crates (excluding proc-macro-only crates).
pub fn resolve_runtime_crates(root: &Path) -> Result<Vec<RuntimeCrate>, String> {
    let output = metadata_command(root)
        .output()
        .map_err(|err| format!("cannot run `cargo metadata`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "`cargo metadata --filter-platform {TARGET_TRIPLE} --locked` failed ({}): {stderr}",
            output.status
        ));
    }
    let meta: CargoMetadata = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("invalid JSON from `cargo metadata`: {err}"))?;

    let pkgs: HashMap<&str, &MetadataPackage> = meta
        .packages
        .iter()
        .map(|pkg| (pkg.id.as_str(), pkg))
        .collect();
    let nodes: HashMap<&str, &MetadataNode> = meta
        .resolve
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();

    let root_id = meta
        .resolve
        .root
        .as_deref()
        .ok_or_else(|| "`cargo metadata` resolve graph has no root package".to_owned())?;

    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(root_id);

    while let Some(cur) = queue.pop_front() {
        if !visited.insert(cur) {
            continue;
        }
        let Some(node) = nodes.get(cur) else {
            continue;
        };
        for dep in &node.deps {
            let is_normal = dep.dep_kinds.iter().any(|dk| dk.kind.is_none());
            if !is_normal {
                continue;
            }
            let Some(dep_pkg) = pkgs.get(dep.pkg.as_str()) else {
                continue;
            };
            if is_proc_macro_only(dep_pkg) {
                continue;
            }
            queue.push_back(dep.pkg.as_str());
        }
    }

    visited.remove(root_id);

    let mut result = Vec::with_capacity(visited.len());
    for id in visited {
        let pkg = pkgs[id];
        let manifest_dir = Path::new(&pkg.manifest_path)
            .parent()
            .ok_or_else(|| format!("manifest path has no parent: {}", pkg.manifest_path))?
            .to_path_buf();
        result.push(RuntimeCrate {
            name: pkg.name.clone(),
            version: pkg.version.clone(),
            license: pkg.license.clone(),
            license_file: pkg.license_file.clone(),
            repository: pkg.repository.clone(),
            homepage: pkg.homepage.clone(),
            authors: pkg.authors.clone(),
            manifest_dir,
        });
    }

    result.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.version.cmp(&b.version))
    });
    Ok(result)
}

fn is_proc_macro_only(pkg: &MetadataPackage) -> bool {
    let mut lib_kinds: BTreeSet<&str> = BTreeSet::new();
    for target in &pkg.targets {
        for kind in &target.kind {
            if matches!(
                kind.as_str(),
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
            ) {
                lib_kinds.insert(kind.as_str());
            }
        }
    }
    lib_kinds.len() == 1 && lib_kinds.contains("proc-macro")
}

fn normalize_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').map(str::trim_end).collect();
    lines.join("\n").trim().to_owned()
}

fn nested_extra_license_paths(crate_name: &str) -> &'static [&'static str] {
    match crate_name {
        "regex-syntax" => &["src/unicode_tables/LICENSE-UNICODE"],
        "tracing-core" => &["src/spin/LICENSE"],
        "aotuv_lancer_vorbis_sys" => &["vorbis_vendor/COPYING", "ogg_vendor/COPYING"],
        "ogg_next_sys" => &["ogg_vendor/COPYING"],
        "mp3lame-sys" => &["lame-3.100/COPYING", "lame-3.100/LICENSE"],
        _ => &[],
    }
}

fn select_license_files(pkg: &RuntimeCrate) -> Result<Vec<(String, String)>, String> {
    let pdir = &pkg.manifest_dir;
    let spdx = pkg.license.as_deref().unwrap_or("").trim();
    let spdx_upper = spdx.to_ascii_uppercase();

    let mut root_files: Vec<PathBuf> = Vec::new();
    if pdir.is_dir() {
        let entries = fs::read_dir(pdir)
            .map_err(|err| format!("cannot read crate directory {}: {err}", pdir.display()))?;
        for entry in entries {
            let entry = entry
                .map_err(|err| format!("cannot inspect entry in {}: {err}", pdir.display()))?;
            let path = entry.path();
            if path.is_file() {
                root_files.push(path);
            }
        }
    }
    root_files.sort_by(|a, b| {
        let an = a
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bn = b
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        an.cmp(&bn).then_with(|| a.cmp(b))
    });

    let mut selected: Vec<PathBuf> = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !selected.contains(&path) {
            selected.push(path);
        }
    };

    // 1. Explicit license_file declared in Cargo.toml
    if let Some(lic_file) = &pkg.license_file {
        let candidate = pdir.join(lic_file);
        if candidate.is_file() {
            push_unique(candidate);
        }
    }

    // 2. Known nested runtime notice/license files (embedded Unicode tables, vendored C codecs, etc.)
    for rel in nested_extra_license_paths(&pkg.name) {
        let candidate = pdir.join(rel);
        if candidate.is_file() {
            push_unique(candidate);
        }
    }

    // 3. Any NOTICE or COPYRIGHT files in crate root must always be preserved
    for f in &root_files {
        let upper = file_name_upper(f);
        if upper.contains("NOTICE") || upper.starts_with("COPYRIGHT") {
            push_unique(f.clone());
        }
    }

    // 4. Collect root LICENSE / LICENCE / COPYING / UNLICENSE files.
    // Skip *GPL* files for non-LGPL/GPL crates (e.g. dual-licensed `Apache-2.0 OR GPL-2.0-only`).
    let allow_gpl_files = spdx_upper == "LGPL-3.0"
        || spdx_upper == "LGPL-3.0-ONLY"
        || spdx_upper == "LGPL-2.0-OR-LATER";
    let lic_candidates: Vec<PathBuf> = root_files
        .iter()
        .filter(|f| {
            let upper = file_name_upper(f);
            let is_lic = upper.starts_with("LICENSE")
                || upper.starts_with("LICENCE")
                || upper.starts_with("COPYING")
                || upper.starts_with("UNLICENSE");
            is_lic && (allow_gpl_files || !upper.contains("GPL"))
        })
        .cloned()
        .collect();

    if spdx_upper.contains(" AND ") {
        let has_mit = lic_candidates
            .iter()
            .any(|f| file_name_upper(f).contains("MIT"));
        let has_apache = lic_candidates
            .iter()
            .any(|f| file_name_upper(f).contains("APACHE"));
        let has_mit_or_apache = spdx_upper.contains("(MIT OR APACHE-2.0)")
            || spdx_upper.contains("(APACHE-2.0 OR MIT)");
        for f in &lic_candidates {
            let upper = file_name_upper(f);
            if has_mit_or_apache && has_mit && has_apache && upper.contains("APACHE") {
                continue;
            }
            push_unique(f.clone());
        }
    } else if !lic_candidates.is_empty() {
        const PRIORITY: &[&str] = &[
            "LICENSE-MIT",
            "LICENCE-MIT",
            "LICENSE-BSD",
            "LICENSE-ISC",
            "LICENSE-ZLIB",
            "LICENSE-APACHE",
            "LICENCE-APACHE",
            "LICENSE-0BSD",
            "UNLICENSE",
            "LICENSE-UNLICENSE",
        ];
        let mut chosen: Option<PathBuf> = None;
        for pref in PRIORITY {
            if let Some(found) = lic_candidates
                .iter()
                .find(|f| file_name_upper(f).starts_with(pref))
            {
                chosen = Some(found.clone());
                break;
            }
        }
        let chosen = chosen.unwrap_or_else(|| lic_candidates[0].clone());
        push_unique(chosen);
    }

    let mut unique = Vec::new();
    for f in selected {
        let rel = f
            .strip_prefix(pdir)
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = fs::read(&f)
            .map_err(|err| format!("cannot read license file {}: {err}", f.display()))?;
        let text = normalize_text(&String::from_utf8_lossy(&bytes));
        if !text.is_empty() {
            unique.push((rel, text));
        }
    }
    Ok(unique)
}

fn file_name_upper(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_uppercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LicenseEntry {
    crate_name: String,
    version: String,
    spdx: String,
    rel_path: String,
}

fn summarize_license_heading(text: &str, entries: &[LicenseEntry]) -> String {
    let head: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let lower_prefix: String = text
        .chars()
        .take(600)
        .collect::<String>()
        .to_ascii_lowercase();

    if head.contains("gnu lesser general public license") {
        return "GNU Lesser General Public License v3.0 (LGPL-3.0)".to_owned();
    }
    if head.contains("gnu library general public license") {
        return "GNU Library General Public License v2.0 (LGPL-2.0-or-later)".to_owned();
    }
    if head.contains("mozilla public license") {
        return "Mozilla Public License 2.0 (MPL-2.0)".to_owned();
    }
    if head.contains("unicode, inc. license agreement") || head.contains("unicode license v3") {
        return "Unicode License v3 / Data Files Agreement (Unicode-3.0)".to_owned();
    }
    if head.contains("apache license") && head.contains("version 2.0") {
        return "Apache License 2.0".to_owned();
    }
    if head.contains("boost software license") {
        return "Boost Software License 1.0 (BSL-1.0)".to_owned();
    }
    if head.contains("rust-lang/libm") {
        return "MIT License (`rust-lang/libm` / `musl` Notice)".to_owned();
    }
    if head.contains("mit license")
        || lower_prefix.contains("permission is hereby granted, free of charge")
    {
        return "MIT License".to_owned();
    }
    if lower_prefix.contains("redistribution and use in source and binary forms") {
        if lower_prefix.contains("neither the name of")
            || lower_prefix.contains("names of its contributors")
        {
            return "BSD 3-Clause License".to_owned();
        }
        return "BSD 2-Clause License".to_owned();
    }
    if head.contains("isc license")
        || lower_prefix.contains("permission to use, copy, modify, and/or distribute")
    {
        return "ISC License".to_owned();
    }
    if head.contains("zlib")
        || text
            .to_ascii_lowercase()
            .contains("altered source versions must be plainly marked")
    {
        return "Zlib License".to_owned();
    }
    if head.contains("zero-clause bsd") || head.contains("0bsd") {
        return "BSD Zero Clause License (0BSD)".to_owned();
    }
    if head.contains("unlicense") || lower_prefix.contains("free and unencumbered software") {
        return "The Unlicense".to_owned();
    }
    if entries.iter().any(|entry| {
        let up = entry.rel_path.to_ascii_uppercase();
        up.contains("COPYRIGHT") || up.contains("NOTICE")
    }) {
        return "Copyright / Attribution Notice".to_owned();
    }
    let spdx_set: BTreeSet<&str> = entries
        .iter()
        .map(|entry| entry.spdx.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    if spdx_set.is_empty() {
        "Third-Party License / Notice".to_owned()
    } else {
        spdx_set.into_iter().collect::<Vec<_>>().join(" / ")
    }
}

fn find_crate_version<'a>(crates: &'a [RuntimeCrate], name: &str) -> Result<&'a str, String> {
    crates
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.version.as_str())
        .ok_or_else(|| {
            format!("expected runtime crate `{name}` not found in Windows dependency graph")
        })
}

fn optional_crate_version<'a>(crates: &'a [RuntimeCrate], name: &str) -> Option<&'a str> {
    crates
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.version.as_str())
}

fn push_fenced_text(out: &mut Vec<String>, text: &str) {
    let (fence, close) = if text.contains("```") {
        ("~~~~text", "~~~~")
    } else {
        ("```text", "```")
    };
    out.push(fence.to_owned());
    out.push(text.to_owned());
    out.push(close.to_owned());
}

pub fn render_notices(crates: &[RuntimeCrate]) -> Result<String, String> {
    let mp3lame_sys_ver = find_crate_version(crates, "mp3lame-sys")?;
    let mp3lame_enc_ver = find_crate_version(crates, "mp3lame-encoder")?;
    let vorbis_rs_ver = find_crate_version(crates, "vorbis_rs")?;
    let aotuv_ver = find_crate_version(crates, "aotuv_lancer_vorbis_sys")?;
    let ogg_sys_ver = find_crate_version(crates, "ogg_next_sys")?;
    let symphonia_ver = find_crate_version(crates, "symphonia")?;

    let mut symphonia_crates: Vec<String> = crates
        .iter()
        .filter(|c| c.name == "symphonia" || c.name.starts_with("symphonia-"))
        .map(|c| format!("`{}`", c.name))
        .collect();
    symphonia_crates.sort();

    // Group identical license/notice texts while preserving exact copyright headers.
    let mut text_groups: BTreeMap<String, Vec<LicenseEntry>> = BTreeMap::new();
    let mut no_file_crates: Vec<&RuntimeCrate> = Vec::new();

    for pkg in crates {
        let spdx = pkg
            .license
            .as_deref()
            .unwrap_or("See crate manifest")
            .to_owned();
        let files = select_license_files(pkg)?;
        if files.is_empty() {
            no_file_crates.push(pkg);
            continue;
        }
        for (rel, txt) in files {
            text_groups.entry(txt).or_default().push(LicenseEntry {
                crate_name: pkg.name.clone(),
                version: pkg.version.clone(),
                spdx: spdx.clone(),
                rel_path: rel,
            });
        }
    }

    let mut ordered_groups: Vec<(String, Vec<LicenseEntry>)> = text_groups.into_iter().collect();
    for (_, entries) in &mut ordered_groups {
        entries.sort_by(|a, b| {
            a.crate_name
                .to_ascii_lowercase()
                .cmp(&b.crate_name.to_ascii_lowercase())
                .then_with(|| a.crate_name.cmp(&b.crate_name))
                .then_with(|| a.version.cmp(&b.version))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        });
    }
    ordered_groups.sort_by(|(text_a, entries_a), (text_b, entries_b)| {
        entries_b
            .len()
            .cmp(&entries_a.len())
            .then_with(|| {
                entries_a[0]
                    .crate_name
                    .to_ascii_lowercase()
                    .cmp(&entries_b[0].crate_name.to_ascii_lowercase())
            })
            .then_with(|| entries_a[0].version.cmp(&entries_b[0].version))
            .then_with(|| {
                entries_a[0]
                    .rel_path
                    .to_ascii_lowercase()
                    .cmp(&entries_b[0].rel_path.to_ascii_lowercase())
            })
            .then_with(|| text_a.cmp(text_b))
    });

    let mut out: Vec<String> = Vec::new();
    out.push("# Third-Party Notices".to_owned());
    out.push(String::new());
    out.push(
        "NomaYeah is distributed under the MIT License (`Copyright (c) 2026 nayuengin`; \
         repository: `LICENSE`, installed copy: `LICENSE-MIT.txt` alongside this file in \
         `legal/`, relink kit: `legal/LICENSE`). The Windows installer \
         (`NomaYeah_<version>_x64-setup.exe`) ships two executables — the desktop GUI \
         (`nomayeah.exe`) and the local MCP stdio server (`nomayeah-mcp.exe`) — both statically \
         linked against `wav_silence_normalizer_lib`."
            .to_owned(),
    );
    out.push(String::new());
    out.push(format!(
        "> **Reproducibility**: This file is generated deterministically from `Cargo.lock` for \
         target `{TARGET_TRIPLE}` ({} statically linked runtime crates, excluding compile-time-only \
         proc-macros) plus verified supplemental disclosures for non-crate installer components, \
         source-embedded notices, generated bindings, and Unicode data tables by running:",
        crates.len()
    ));
    out.push(">".to_owned());
    out.push("> ```bash".to_owned());
    out.push("> cargo xtask notices".to_owned());
    out.push("> ```".to_owned());
    out.push(">".to_owned());
    out.push(
        "> Freshness is enforced in `cargo xtask verify` (`third-party-notices` gate / \
         `cargo xtask notices --check`)."
            .to_owned(),
    );
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 1: LGPL components
    out.push("## 1. LGPL Components (Statically Linked — MP3 Encoding)".to_owned());
    out.push(String::new());
    out.push("### LAME 3.100 / libmp3lame".to_owned());
    out.push(String::new());
    out.push(
        "- **Copyright**: Copyright (c) 1999-2009 The LAME team and contributors, including \
         per-file attributions in the compiled C sources (such as `libmp3lame/gain_analysis.c`/`.h` \
         by David Robinson and Glen Sawyer, 2001; and `libmp3lame/fft.c` by Ron Mayer, 1988/1993, \
         and Takehiro Tominaga, 1999-2000 — see the source files in the relink kit)."
            .to_owned(),
    );
    out.push("- **Project**: <https://lame.sourceforge.io/>".to_owned());
    out.push(
        "- **License**: Mixed LGPL versions across the 20 compiled `libmp3lame` C sources listed \
         in `mp3lame-sys/build.rs`: most files (such as `lame.c`, `encoder.c`, `psymodel.c`) are \
         licensed under the GNU Library General Public License, version 2 or any later version \
         (`LGPL-2.0-or-later`), while `libmp3lame/gain_analysis.c` and `libmp3lame/gain_analysis.h` \
         (which are compiled and linked on Windows) are licensed under the GNU Lesser General \
         Public License, version 2.1 or any later version (`LGPL-2.1-or-later`). The lowest \
         common license across the compiled `libmp3lame` object set is therefore `LGPL-2.1-or-later` \
         (and all compiled files permit redistribution under `LGPL-3.0`, matching the `LGPL-3.0-only` \
         Rust wrappers below). Note on `libmp3lame/fft.c`: its header retains Ron Mayer's historical \
         note referencing an earlier GPL implementation alongside upstream LAME's LGPL distribution; \
         the original header is preserved unmodified in the relink kit."
            .to_owned(),
    );
    out.push(
        "- **Use**: `mp3lame-sys` compiles only the 20 `libmp3lame` encoder C sources enumerated in \
         `mp3lame-sys/build.rs` (`lame-3.100/libmp3lame/*.c` and `vector/xmm_quantize_sub.c`) with \
         MSVC and statically links them into both Windows executables (`nomayeah.exe` and \
         `nomayeah-mcp.exe`). The optional `decoder` feature (`mpglib`) is **not** enabled, so \
         `mpglib` is not compiled or linked into the shipped binaries."
            .to_owned(),
    );
    out.push(
        "- **Scope of the relink kit source archive**: The relink kit includes the unmodified \
         upstream `lame-3.100/` tree packaged inside `mp3lame-sys`, which also contains uncompiled \
         directories such as `mpglib/`, `debian/`, and build scripts (e.g., `config.sub` with its \
         autoconf exception). Historically, LAME's root `README` / `debian/copyright` describe \
         `mpglib` as GPL while `mpglib/README` states LGPL and `mpglib/interface.c` carries an \
         `LGPL-2.0-or-later` header. All original per-file copyright and license notices are \
         preserved unaltered in the relink kit."
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "The full LAME 3.100 source, its `COPYING` and `LICENSE` files, and the material needed \
         to replace and relink it are provided in the `v<version>-lgpl-relink-kit.zip` asset \
         attached to the same GitHub Release as the installer."
            .to_owned(),
    );
    out.push(String::new());
    out.push(format!("### mp3lame-sys {mp3lame_sys_ver}"));
    out.push(String::new());
    out.push("- **Copyright**: Douman Ash and contributors".to_owned());
    out.push("- **Project**: <https://github.com/DoumanAsh/mp3lame-sys>".to_owned());
    out.push(
        "- **Declared license**: GNU Lesser General Public License version 3 only \
         (`LGPL-3.0-only`; Cargo manifest uses the deprecated equivalent identifier `LGPL-3.0`)"
            .to_owned(),
    );
    out.push(String::new());
    out.push(format!("### mp3lame-encoder {mp3lame_enc_ver}"));
    out.push(String::new());
    out.push("- **Copyright**: Douman Ash and contributors".to_owned());
    out.push("- **Project**: <https://github.com/DoumanAsh/mp3lame-encoder>".to_owned());
    out.push(
        "- **Declared license**: GNU Lesser General Public License version 3 only \
         (`LGPL-3.0-only`; Cargo manifest uses the deprecated equivalent identifier `LGPL-3.0`)"
            .to_owned(),
    );
    out.push(String::new());
    out.push("### License Texts and Relinking Material".to_owned());
    out.push(String::new());
    out.push(
        "The installed application contains this notice (`legal/THIRD_PARTY_NOTICES.md`), the \
         application's MIT license (`legal/LICENSE-MIT.txt`), the GNU Library General Public \
         License v2 (`legal/licenses/GNU-LGPL-2.0.txt`), the GNU Lesser General Public License \
         v2.1 (`legal/licenses/GNU-LGPL-2.1.txt`), the GNU Lesser General Public License v3 \
         (`legal/licenses/GNU-LGPL-3.0.txt`), the GNU General Public License v3 \
         (`legal/licenses/GNU-GPL-3.0.txt`), and the Windows relinking guide \
         (`legal/WINDOWS_RELINK.md` — repository path: `docs/WINDOWS_RELINK.md`; relink kit path: \
         `legal/docs/WINDOWS_RELINK.md`). The exact same documents and complete corresponding \
         source are included in the relink kit."
            .to_owned(),
    );
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 2: Bundled C libraries under BSD-3-Clause
    out.push("## 2. Bundled C Libraries Under BSD-3-Clause (Ogg Vorbis / libogg)".to_owned());
    out.push(String::new());
    out.push(format!(
        "Ogg Vorbis encoding uses `vorbis_rs {vorbis_rs_ver}` (`BSD-3-Clause`, \
         <https://github.com/ComunidadAylas/vorbis-rs>), bundled `libvorbis` C sources with \
         aoTuV/Lancer patches (`aotuv_lancer_vorbis_sys {aotuv_ver}`), and bundled `libogg` C \
         sources (`ogg_next_sys {ogg_sys_ver}` / `aotuv_lancer_vorbis_sys {aotuv_ver}`). The \
         upstream `libvorbis` / `libogg` `COPYING` texts are included verbatim from the crate \
         archives in Section 8 below; the `vorbis-rs` binding license text (not bundled inside \
         the published crates.io archive, fetched from commit \
         `6934784e7188e98dd053370c79604c72b201e97a`) is reproduced verbatim here:"
    ));
    out.push(String::new());
    push_fenced_text(&mut out, VORBIS_RS_LICENSE_TEXT);
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 3: MPL-2.0 components
    out.push("## 3. MPL-2.0 Components (Weak File-Level Copyleft, Unmodified)".to_owned());
    out.push(String::new());
    out.push(format!(
        "### Symphonia {symphonia_ver} (`symphonia` and `symphonia-*` sub-crates)"
    ));
    out.push(String::new());
    out.push(
        "- **Copyright**: 2019-2026 The Project Symphonia Developers (Philip Deljanov and contributors)"
            .to_owned(),
    );
    out.push(format!(
        "- **Project and source code**: <https://github.com/pdeljanov/Symphonia> \
         (version-pinned crates.io source archives: \
         `https://static.crates.io/crates/<name>/<name>-{symphonia_ver}.crate`)"
    ));
    out.push(
        "- **License**: Mozilla Public License, Version 2.0 (`MPL-2.0`, \
         <https://www.mozilla.org/en-US/MPL/2.0/>; full text in Section 8 below)"
            .to_owned(),
    );
    out.push(format!(
        "- **Crates used** (unmodified from crates.io at version `{symphonia_ver}`): {}",
        symphonia_crates.join(", ")
    ));
    out.push(
        "- **Use**: Pure-Rust read-only decoding of MP3, OGG Vorbis, and FLAC files for GUI \
         preview playback and Tag Edit playback in `nomayeah.exe` (`default-features = false`, \
         zero C dependencies). `nomayeah-mcp.exe` does not link `symphonia` or `cpal`. WAV \
         decoding remains on NomaYeah's own byte-exact RIFF implementation."
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "### `webpki-roots 0.23.1` (Embedded Inside NSIS Plugin `nsis_tauri_utils.dll` v0.2.1)"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "- **Origin**: Mozilla CA root certificate store derived data bundled via `ureq 2.7.1` \
         (`tls` feature) inside the prebuilt `nsis_tauri_utils.dll` v0.2.1 NSIS installer plugin \
         (see Section 4 below)."
            .to_owned(),
    );
    out.push(
        "- **Project and source code**: <https://github.com/rustls/webpki-roots> \
         (unmodified crates.io source archive: \
         <https://static.crates.io/crates/webpki-roots/webpki-roots-0.23.1.crate>)"
            .to_owned(),
    );
    out.push(
        "- **License**: Mozilla Public License, Version 2.0 (`MPL-2.0`, \
         <https://www.mozilla.org/en-US/MPL/2.0/>; full text in Section 8 below)."
            .to_owned(),
    );
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 4: Windows NSIS installer
    out.push("## 4. Windows NSIS Installer Runtime, Template, and Plugins".to_owned());
    out.push(String::new());
    out.push(
        "The Windows installer executable (`NomaYeah_<version>_x64-setup.exe`) is built with \
         `cargo-packager 0.11.8` and NSIS 3.09 and embeds the following third-party installer \
         components:"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "- **NSIS 3.09 (Nullsoft Scriptable Install System)** — `Copyright (C) 1999-2023 \
         Contributors`, <https://nsis.sourceforge.io/> (prebuilt toolchain archived at \
         <https://github.com/tauri-apps/binary-releases/releases/tag/nsis-3.9>; official NSIS 3.09 \
         source archive at <https://sourceforge.net/projects/nsis/files/NSIS%203/3.09/>)."
            .to_owned(),
    );
    out.push(
        "  - Standard installer runtime, headers (`MUI2.nsh`, `MultiUser.nsh`, `FileFunc.nsh`, \
         `x64.nsh`, `WordFunc.nsh`, `StrFunc.nsh`), and built-in plugins (`nsDialogs.dll`, \
         `System.dll`, `StartMenu.dll`, `LangDLL.dll`): **zlib/libpng license**."
            .to_owned(),
    );
    out.push(
        "  - Solid LZMA decompression stub (`Stubs/lzma_solid-x86-unicode`): **Common Public \
         License Version 1.0 (`CPL-1.0`) with Special Exception for LZMA Compression Module** \
         (Igor Pavlov and Amir Szekely). Per CPL-1.0 Section 3(b)(iv), the source code for the \
         unmodified NSIS 3.09 LZMA module is available directly from the NSIS 3.09 release \
         archive at <https://sourceforge.net/projects/nsis/files/NSIS%203/3.09/> \
         (project home: <https://nsis.sourceforge.io/>)."
            .to_owned(),
    );
    out.push(
        "- **NSIS installer script template (`assets/nsis/installer.nsi`)** — derived from \
         `cargo-packager 0.11.8` (`src/package/nsis/installer.nsi`), `Copyright 2019-2023 Tauri \
         Programme within The Commons Conservancy` and `Copyright 2023-2023 CrabNebula Ltd.`, \
         `Apache-2.0 OR MIT` (elected `Apache-2.0`), with local modifications listed in the \
         header of `assets/nsis/installer.nsi`."
            .to_owned(),
    );
    out.push(
        "- **`nsis_tauri_utils.dll` (v0.2.1)** — prebuilt 32-bit x86 Unicode NSIS plugin \
         (1,188,352 bytes, SHA-256 \
         `0eed48313a7f904d7cc1977b70000ab3f11f18cadc8e6a69b807d288ca71f9db`) built from \
         <https://github.com/tauri-apps/nsis-tauri-utils/tree/nsis_tauri_utils-v0.2.1> \
         (commit `c3a4447060a260c5e4e09d94284948c4f864da02`, compiled with Rust 1.71.1 / \
         `eb26296b556cef10fb713a38f3d16b9886080f26`). Exports `Download`, `FindProcess`, \
         `KillProcess`, and `SemverCompare`; NomaYeah's `assets/nsis/installer.nsi` invokes \
         `SemverCompare`, `FindProcess`, and `KillProcess`. Because the shipped DLL statically \
         links the full workspace (`nsis-tauri-utils 0.2.1`, `nsis-download 0.3.0`, \
         `nsis-process 0.2.1`, `nsis-semvercompare 0.2.0`, `pluginapi 0.0.0`, `MIT OR Apache-2.0`) \
         including its `ureq` TLS download stack, the embedded crate notices and full license \
         texts are disclosed in Subsection 4.2 below."
            .to_owned(),
    );
    out.push(
        "- **`FileAssociation.nsh`** — helper macro header bundled by `cargo-packager` (written \
         by Saivert, improved by Nikku; included by the NSIS template, not invoked at runtime \
         because NomaYeah registers no file associations)."
            .to_owned(),
    );
    out.push(
        "- **Excluded plugin (`ApplicationID.dll`)**: `assets/nsis/installer.nsi` intentionally \
         omits `ApplicationID::Set` calls so `ApplicationID.dll` (whose upstream source and \
         archive lack an explicit redistribution license) is **not** bundled into \
         `NomaYeah_<version>_x64-setup.exe`."
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "### 4.1 NSIS 3.09 COPYING (zlib/libpng, bzip2, CPL-1.0, and LZMA Special Exception)"
            .to_owned(),
    );
    out.push(String::new());
    push_fenced_text(&mut out, NSIS_COPYING_TEXT);
    out.push(String::new());

    // Subsection 4.2: nsis_tauri_utils.dll v0.2.1 embedded dependencies and verbatim licenses
    out.push(
        "### 4.2 `nsis_tauri_utils.dll` (v0.2.1) — Plugin and Embedded Dependency Notices"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "Upstream tag `nsis_tauri_utils-v0.2.1` does not commit a `Cargo.lock` file. The \
         following dependency inventory combines (a) all 17 crate/version fingerprints verified \
         directly inside the shipped DLL (`0eed48313a7f904d7cc1977b70000ab3f11f18cadc8e6a69b807d288ca71f9db`), \
         (b) the workspace `Cargo.toml` manifests at commit `c3a4447060a260c5e4e09d94284948c4f864da02`, \
         and (c) the resolved Windows (`i686-pc-windows-msvc`) transitive dependencies of \
         `ureq 2.7.1` (`features = [\"tls\"]`, `default-features = false`) and `ring 0.16.20`:"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "- **Plugin workspace crates** (`nsis-tauri-utils 0.2.1`, `nsis-download 0.3.0`, \
         `nsis-process 0.2.1`, `nsis-semvercompare 0.2.0`, `pluginapi 0.0.0`): \
         `MIT OR Apache-2.0` (elected `MIT`; `Copyright (c) 2019 - 2022 Tauri Programme within \
         The Commons Conservancy`)."
            .to_owned(),
    );
    out.push(
        "- **`ring 0.16.20`** (verified in DLL): composite license — Brian Smith ISC-style \
         (`Copyright 2015-2016 Brian Smith`), OpenSSL License (`Copyright (c) 1998-2011 The \
         OpenSSL Project`), Original SSLeay License (`Copyright (C) 1995-1998 Eric Young`; \
         Tim Hudson), BoringSSL ISC (`Copyright (c) 2015, Google Inc.`), `crypto/` ISC headers \
         (`Copyright (c) 2014, Intel Corporation`, `Copyright (c) 2015, Intel Inc.`, \
         `Copyright (c) 2015, CloudFlare Ltd.`), and `third_party/fiat` MIT (`Copyright (c) \
         2015-2016 the fiat-crypto authors`). Required acknowledgments: *\"This product includes \
         software developed by the OpenSSL Project for use in the OpenSSL Toolkit \
         (http://www.openssl.org/)\"*, *\"This product includes cryptographic software written by \
         Eric Young (eay@cryptsoft.com)\"*, and *\"This product includes software written by Tim \
         Hudson (tjh@cryptsoft.com)\"*."
            .to_owned(),
    );
    out.push(
        "- **`rustls-webpki 0.101.3`** (verified in DLL; plus `rustls-webpki 0.100.x` via \
         `ureq 2.7.1` / `webpki-roots 0.23.1`): `ISC` (`Copyright 2015 Brian Smith`)."
            .to_owned(),
    );
    out.push(
        "- **`untrusted 0.7.1`** (verified in DLL): `ISC` (`Copyright 2015-2016 Brian Smith`)."
            .to_owned(),
    );
    out.push(
        "- **`webpki-roots 0.23.1`** (verified in DLL via embedded Mozilla CA root certificate \
         labels, 131/139 ASCII labels matched): `MPL-2.0` (unmodified; source at \
         <https://github.com/rustls/webpki-roots> and \
         <https://static.crates.io/crates/webpki-roots/webpki-roots-0.23.1.crate>)."
            .to_owned(),
    );
    out.push(
        "- **`rustls 0.21.6`** and **`sct 0.7.0`** (both verified in DLL): \
         `Apache-2.0 OR ISC OR MIT` (elected `ISC`; `Copyright (c) 2016, Joseph Birr-Pixton \
         <jpixton@gmail.com>`)."
            .to_owned(),
    );
    out.push(
        "- **`ureq 2.7.1`** (verified in DLL): `MIT OR Apache-2.0` (elected `MIT`; \
         `Copyright (c) 2019 Martin Algesten`)."
            .to_owned(),
    );
    out.push(
        "- **`spin 0.5.2`** (verified in DLL): `MIT` (`Copyright (c) 2014 Mathijs van de Nes`)."
            .to_owned(),
    );
    out.push(
        "- **`progress-streams 1.1.0`** (declared in `nsis-download/Cargo.toml`): `MIT` \
         (`Copyright (c) 2018 System76`)."
            .to_owned(),
    );
    out.push(
        "- **Other permissive dependencies inside `nsis_tauri_utils.dll` v0.2.1** (elected \
         `Apache-2.0`, full text in Section 8): `base64 0.21.2`, `once_cell 1.18.0`, `url 2.4.0`, \
         `idna 0.4.0`, `percent-encoding 2.3.0`, `semver 1.0.18`, `tinyvec 1.6.0`, \
         `unicode-normalization 0.1.22` (embeds UCD 15.0.0 data under the Unicode License; see \
         Section 5.6), `hashbrown 0.13.1` (Rust 1.71.1 std), `rustc-demangle 0.1.21` (Rust 1.71.1 \
         std), plus `Cargo.toml`-resolved Windows transitive crates (`windows-sys 0.48.0`, \
         `windows-targets 0.48.x`, `windows_i686_msvc 0.48.x`, `winapi 0.3.x`, \
         `form_urlencoded 1.2.x`, `unicode-bidi 0.3.x`, `log 0.4.x`, `tinyvec_macros 0.1.x`)."
            .to_owned(),
    );
    out.push(String::new());

    out.push("#### `nsis-tauri-utils` v0.2.1 (`LICENSE_MIT`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, NSIS_TAURI_UTILS_MIT_TEXT);
    out.push(String::new());

    out.push(
        "#### `ring 0.16.20` Composite `LICENSE` (Brian Smith ISC, OpenSSL, SSLeay, BoringSSL ISC, Fiat-Crypto MIT)"
            .to_owned(),
    );
    out.push(String::new());
    push_fenced_text(&mut out, RING_0_16_20_LICENSE_TEXT);
    out.push(String::new());

    out.push(
        "#### `ring 0.16.20` Additional `crypto/` ISC Copyright Headers (Intel, CloudFlare)"
            .to_owned(),
    );
    out.push(String::new());
    push_fenced_text(&mut out, RING_0_16_20_ADDITIONAL_CRYPTO_ISC_TEXT);
    out.push(String::new());

    out.push("#### `rustls-webpki 0.101.3` / `0.100.x` (`LICENSE`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, RUSTLS_WEBPKI_LICENSE_TEXT);
    out.push(String::new());

    out.push("#### `untrusted 0.7.1` (`LICENSE.txt`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, UNTRUSTED_0_7_1_LICENSE_TEXT);
    out.push(String::new());

    out.push("#### `rustls 0.21.6` & `sct 0.7.0` (`LICENSE-ISC`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, RUSTLS_SCT_ISC_TEXT);
    out.push(String::new());

    out.push("#### `ureq 2.7.1` (`LICENSE-MIT`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, UREQ_2_7_1_MIT_TEXT);
    out.push(String::new());

    out.push("#### `spin 0.5.2` (`LICENSE`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, SPIN_0_5_2_MIT_TEXT);
    out.push(String::new());

    out.push("#### `progress-streams 1.1.0` (`LICENSE`)".to_owned());
    out.push(String::new());
    push_fenced_text(&mut out, PROGRESS_STREAMS_1_1_0_MIT_TEXT);
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 5: Supplemental notices embedded in crate sources, generated bindings, and data tables
    out.push(
        "## 5. Supplemental Notices Embedded in Crate Sources, Generated Bindings, and Data Tables"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "The following third-party notices and license conditions appear inside individual source \
         files, upstream fixed Git revisions omitted from published `.crate` archives, build-time \
         Khronos API registry inputs, or generated Unicode tables of the statically linked Rust \
         dependencies listed in Section 7:"
            .to_owned(),
    );
    out.push(String::new());

    // 5.1 AccessKit Chromium BSD-3-Clause
    let ak_ver = optional_crate_version(crates, "accesskit");
    let ak_consumer_ver = optional_crate_version(crates, "accesskit_consumer");
    let ak_win_ver = optional_crate_version(crates, "accesskit_windows");
    if ak_ver.is_some() || ak_consumer_ver.is_some() || ak_win_ver.is_some() {
        out.push(
            "### 5.1 AccessKit — Chromium-Derived Accessibility Code (`BSD-3-Clause`, `LICENSE.chromium`)"
                .to_owned(),
        );
        out.push(String::new());
        let mut ak_list = Vec::new();
        if let Some(v) = ak_ver {
            ak_list.push(format!(
                "`accesskit {v}` (`src/lib.rs:6-9`, Copyright 2018 The Chromium Authors)"
            ));
        }
        if let Some(v) = ak_consumer_ver {
            ak_list.push(format!(
                "`accesskit_consumer {v}` (`src/iterators.rs:6`, Copyright 2018 The Chromium \
                 Authors; `src/node.rs:6-9`, Copyright 2021 The Chromium Authors)"
            ));
        }
        if let Some(v) = ak_win_ver {
            ak_list.push(format!(
                "`accesskit_windows {v}` (`src/node.rs:6-9`, Copyright 2021 The Chromium Authors)"
            ));
        }
        out.push(format!(
            "- **Applies to** (used by Windows UI Automation in `nomayeah.exe`): {}.",
            ak_list.join("; ")
        ));
        out.push(
            "- **Primary source**: \
             <https://github.com/AccessKit/accesskit/blob/f3026222559c7f5f46d8f25cb7404de68eb149f0/LICENSE.chromium> \
             (referenced by the source headers above but omitted from the published crates.io \
             archives)."
                .to_owned(),
        );
        out.push(String::new());
        push_fenced_text(&mut out, ACCESSKIT_CHROMIUM_LICENSE_TEXT);
        out.push(String::new());
    }

    // 5.2 image JPEG encoder IJG acknowledgment
    if let Some(image_ver) = optional_crate_version(crates, "image") {
        out.push(format!(
            "### 5.2 `image {image_ver}` — Independent JPEG Group (IJG) `libjpeg` 9a Attribution"
        ));
        out.push(String::new());
        out.push(
            "- **Required executable acknowledgment**: **this software is based in part on the \
             work of the Independent JPEG Group**."
                .to_owned(),
        );
        out.push(format!(
            "- **Applies to**: `image {image_ver}` (`src/codecs/jpeg/transform.rs:1-49`, Rust \
             translation of `jfdctint.c` from IJG `libjpeg` 9a, invoked via `image`'s JPEG \
             encoder when optimizing or writing cover artwork in `src/metadata/artwork.rs`)."
        ));
        out.push(format!(
            "- **Copyright & primary source**: `Copyright (C) 1991-2014, Thomas G. Lane, Guido \
             Vollbeding.` (<https://docs.rs/crate/image/{image_ver}/source/src/codecs/jpeg/transform.rs>)."
        ));
        out.push(String::new());
        push_fenced_text(&mut out, IMAGE_IJG_NOTICE_TEXT);
        out.push(String::new());
    }

    // 5.3 winit & cursor-icon W3C Software and Document License
    let winit_ver = optional_crate_version(crates, "winit");
    let cursor_icon_ver = optional_crate_version(crates, "cursor-icon");
    if winit_ver.is_some() || cursor_icon_ver.is_some() {
        out.push(
            "### 5.3 `winit` & `cursor-icon` — W3C Software and Document License and Short Notices"
                .to_owned(),
        );
        out.push(String::new());
        if let Some(v) = winit_ver {
            out.push(format!(
                "- **`winit {v}` (`src/keyboard.rs:3-68`, `Key` and `KeyCode` enums and \
                 documentation)**: This software or document includes material copied from or \
                 derived from *UI Events KeyboardEvent key Values* \
                 (<https://www.w3.org/TR/2017/CR-uievents-key-20170601/>) and *UI Events \
                 KeyboardEvent code Values* \
                 (<https://www.w3.org/TR/2017/CR-uievents-code-20170601/>). \
                 `Copyright © 2017 W3C® (MIT, ERCIM, Keio, Beihang).`"
            ));
        }
        if let Some(v) = cursor_icon_ver {
            out.push(format!(
                "- **`cursor-icon {v}` (`src/lib.rs:34-99`, `CursorIcon` enum and \
                 documentation)**: This software or document includes material copied from or \
                 derived from *CSS Basic User Interface Module Level 3* \
                 (<https://www.w3.org/TR/css-ui-3/#cursor>). \
                 `Copyright © 2018 W3C® (MIT, ERCIM, Keio, Beihang).`"
            ));
        }
        out.push(
            "- **Primary license URL**: \
             <https://www.w3.org/Consortium/Legal/2015/copyright-software-and-document>"
                .to_owned(),
        );
        out.push(String::new());
        push_fenced_text(&mut out, W3C_SOFTWARE_AND_DOCUMENT_LICENSE_TEXT);
        out.push(String::new());
        if winit_ver.is_some() {
            out.push("#### W3C Short Notice (`winit`)".to_owned());
            out.push(String::new());
            push_fenced_text(&mut out, WINIT_W3C_SHORT_NOTICE_TEXT);
            out.push(String::new());
        }
        if cursor_icon_ver.is_some() {
            out.push("#### W3C Short Notice (`cursor-icon`)".to_owned());
            out.push(String::new());
            push_fenced_text(&mut out, CURSOR_ICON_W3C_SHORT_NOTICE_TEXT);
            out.push(String::new());
        }
    }

    // 5.4 File-level BSD-2-Clause and MIT notices (futures-channel, schemars, rmcp)
    let fc_ver = optional_crate_version(crates, "futures-channel");
    let schemars_ver = optional_crate_version(crates, "schemars");
    let rmcp_ver = optional_crate_version(crates, "rmcp");
    if fc_ver.is_some() || schemars_ver.is_some() || rmcp_ver.is_some() {
        out.push(
            "### 5.4 File-Level BSD-2-Clause and MIT Notices (`futures-channel`, `schemars`, `rmcp`)"
                .to_owned(),
        );
        out.push(String::new());
        if let Some(v) = fc_ver {
            out.push(format!(
                "#### `futures-channel {v}` (`src/mpsc/queue.rs:1-24`, Dmitry Vyukov BSD-2-Clause)"
            ));
            out.push(String::new());
            out.push(
                "Active on Windows (`std` and pointer-atomic targets); reproduced verbatim from \
                 `src/mpsc/queue.rs`:"
                    .to_owned(),
            );
            out.push(String::new());
            push_fenced_text(&mut out, FUTURES_CHANNEL_VYUKOV_BSD_TEXT);
            out.push(String::new());
        }
        if let Some(v) = schemars_ver {
            out.push(format!(
                "#### `schemars {v}` (`src/_private/regex_syntax.rs`, The Rust Project Developers MIT)"
            ));
            out.push(String::new());
            out.push(
                "Used by `schemars/src/_private/mod.rs` (separate copyright holder from the crate \
                 root `LICENSE` by Graham Esau):"
                    .to_owned(),
            );
            out.push(String::new());
            push_fenced_text(&mut out, SCHEMARS_REGEX_SYNTAX_MIT_TEXT);
            out.push(String::new());
        }
        if let Some(v) = rmcp_ver {
            out.push(format!(
                "#### `rmcp {v}` (Pre-Relicensing MIT Notice, Model Context Protocol)"
            ));
            out.push(String::new());
            out.push(
                "`rmcp`'s root `LICENSE` notes that contributions made prior to its Apache-2.0 \
                 transition without explicit relicensing consent remain under the MIT License \
                 (documentation-only CC-BY-4.0 terms do not apply because no `rmcp` documentation \
                 is distributed). Original MIT text from commit `91e8ba6363e2` \
                 (<https://github.com/modelcontextprotocol/rust-sdk/blob/91e8ba6363e2/LICENSE>):"
                    .to_owned(),
            );
            out.push(String::new());
            push_fenced_text(&mut out, RMCP_LEGACY_MIT_TEXT);
            out.push(String::new());
        }
    }

    // 5.5 Generated OpenGL / EGL / WGL bindings from Khronos XML registries
    let egl_sys_ver = optional_crate_version(crates, "glutin_egl_sys");
    let wgl_sys_ver = optional_crate_version(crates, "glutin_wgl_sys");
    if egl_sys_ver.is_some() || wgl_sys_ver.is_some() {
        out.push(
            "### 5.5 Generated EGL / WGL Bindings (`glutin_egl_sys`, `glutin_wgl_sys` via `gl_generator` & `khronos_api`)"
                .to_owned(),
        );
        out.push(String::new());
        out.push(format!(
            "During Windows builds, `glutin_egl_sys {}` (`build.rs` -> `egl_bindings.rs`) and \
             `glutin_wgl_sys {}` (`build.rs` -> `wgl_bindings.rs`, `wgl_extra_bindings.rs`) \
             invoke `gl_generator 0.14.0` using XML registry inputs from `khronos_api 3.1.0` \
             (`api_egl/api/egl.xml` and `api/xml/wgl.xml`). Independently of whether bare API \
             identifiers are copyrightable or how much of the XML reaches the final binary, the \
             source registry notices are reproduced below:",
            egl_sys_ver.unwrap_or("n/a"),
            wgl_sys_ver.unwrap_or("n/a"),
        ));
        out.push(String::new());
        out.push(
            "#### Khronos EGL Registry (`khronos_api 3.1.0/api_egl/api/egl.xml:4-23`)".to_owned(),
        );
        out.push(String::new());
        push_fenced_text(&mut out, KHRONOS_EGL_XML_LICENSE_TEXT);
        out.push(String::new());
        out.push(
            "#### Khronos WGL Registry (`khronos_api 3.1.0/api/xml/wgl.xml:4-16`, Apache-2.0)"
                .to_owned(),
        );
        out.push(String::new());
        push_fenced_text(&mut out, KHRONOS_WGL_XML_NOTICE_TEXT);
        out.push(String::new());
    }

    // 5.6 Unicode Character Database (UCD) generated tables
    let ugc_ver = optional_crate_version(crates, "unicode-general-category");
    let useg_ver = optional_crate_version(crates, "unicode-segmentation");
    let harfrust_ver = optional_crate_version(crates, "harfrust");
    if ugc_ver.is_some() || useg_ver.is_some() || harfrust_ver.is_some() {
        out.push(
            "### 5.6 Unicode Character Database (UCD) Generated Tables (`unicode-general-category`, `unicode-segmentation`, `harfrust`, `nsis_tauri_utils`)"
                .to_owned(),
        );
        out.push(String::new());
        out.push(
            "In addition to the `Unicode-3.0` crates (`icu_*`, `litemap`, `potential_utf`, \
             `tinystr`, `writeable`, `yoke`, `zerofrom`, `zerotrie`, `zerovec`), the `AND \
             Unicode-3.0` crates (`unicode-normalization`, `unicode-properties`), and \
             `regex-syntax`'s `LICENSE-UNICODE` in Section 8, the following crates embed \
             generated tables derived from Unicode Character Database (UCD) data files:"
                .to_owned(),
        );
        out.push(String::new());
        if let Some(v) = ugc_ver {
            out.push(format!(
                "- **`unicode-general-category {v}` (`src/tables.rs`)**: generated from **UCD \
                 16.0.0** (`© 2024 Unicode®, Inc.`, primary source: \
                 <https://www.unicode.org/Public/16.0.0/ucd/ReadMe.txt>)."
            ));
        }
        if let Some(v) = useg_ver {
            out.push(format!(
                "- **`unicode-segmentation {v}` (`src/tables.rs`)**: generated from **UCD \
                 17.0.0** (`© 2025 Unicode®, Inc.`, primary source: \
                 <https://www.unicode.org/Public/17.0.0/ucd/ReadMe.txt>)."
            ));
        }
        if let Some(v) = harfrust_ver {
            out.push(format!(
                "- **`harfrust {v}` (`src/hb/ot_shaper_arabic_table.rs`, \
                 `src/hb/ot_shaper_indic_table.rs`, `src/hb/ot_shaper_use_table.rs`)**: generated \
                 from **UCD 17.0.0** (`ArabicShaping-17.0.0.txt`, `Blocks-17.0.0.txt`, \
                 `UnicodeData.txt`, `IndicSyllabicCategory-17.0.0.txt`, \
                 `IndicPositionalCategory-17.0.0.txt`, `DerivedCoreProperties-17.0.0.txt`, \
                 `Scripts-17.0.0.txt`; `© 2025 Unicode®, Inc.`, primary source example: \
                 <https://www.unicode.org/Public/17.0.0/ucd/ArabicShaping.txt>), plus Universal \
                 Shaping Engine (USE) override tables (`IndicSyllabicCategory-Additional.txt`, \
                 `IndicPositionalCategory-Additional.txt`, Unicode 7.0 through 16.0 by Andrew Glass)."
            ));
        }
        out.push(
            "- **`unicode-normalization 0.1.22` inside `nsis_tauri_utils.dll` v0.2.1 \
             (`src/tables.rs`)**: generated from **UCD 15.0.0** (Unicode®, Inc., \
             <https://www.unicode.org/Public/15.0.0/ucd/ReadMe.txt>)."
                .to_owned(),
        );
        out.push(String::new());
        out.push("#### Unicode License v3 (<https://www.unicode.org/license.txt>)".to_owned());
        out.push(String::new());
        push_fenced_text(&mut out, UNICODE_LICENSE_V3_TEXT);
        out.push(String::new());
    }

    out.push("---".to_owned());
    out.push(String::new());

    // Section 6: First-party assets, Rust std / MSVC CRT, and non-distributed build / dev deps
    out.push(
        "## 6. First-Party Assets, Rust Standard Library / CRT, and Non-Distributed Build / Dev Dependencies"
            .to_owned(),
    );
    out.push(String::new());
    out.push(
        "- **Application icons (`assets/icons/`)**: original NomaYeah \"Trim Gate\" artwork \
         (`source.svg`, `source-24.svg`, `source-small.svg`, `source.png`, `128x128.png`, \
         `icon.ico`), `Copyright (c) 2026 nayuengin`, distributed under the project MIT License \
         (`LICENSE`)."
            .to_owned(),
    );
    out.push(
        "- **Test audio fixture (`tests/fixtures/metadata.wav`, source / relink kit only)**: \
         first-party synthetic PCM test fixture (9,814 bytes, 16-bit mono 8 kHz PCM step waveform \
         with synthetic `bext`/`iXML` chunks; SHA-256 \
         `9a9c9dc4bcd49c51a3a179a71ee0c2834dd56e080703b634d0c91f6faf43ed19`), `Copyright (c) 2026 \
         nayuengin`, MIT License. Not embedded in the shipped executables."
            .to_owned(),
    );
    out.push(
        "- **Rust Standard Library and MSVC C Runtime (`+crt-static`)**: the compiled Windows \
         executables statically link the Rust Standard Library (`core`, `alloc`, `std` — \
         `Apache-2.0 OR MIT`, see <https://www.rust-lang.org/policies/licenses> and \
         `share/doc/rust/COPYRIGHT-library.html` in the Rust toolchain used to build the release) \
         and the Microsoft Visual C++ Runtime static libraries via `.cargo/config.toml` \
         (`target-feature=+crt-static`; governed by the Visual Studio redistributable terms at \
         <https://learn.microsoft.com/en-us/cpp/windows/determining-which-dlls-to-redistribute?view=msvc-170>). \
         The compiler toolchain itself is not redistributed."
            .to_owned(),
    );
    out.push(
        "- **Build-only and compile-time macro dependencies (not linked as runtime libraries)**: \
         `winresource` (`MIT`, invokes Windows SDK `rc.exe` during build), `cc` / `autocfg` / \
         `find-msvc-tools` / `cfg_aliases` / `version_check` / `shlex` / `xml-rs`, `gl_generator` \
         / `khronos_api` (whose generated EGL/WGL binding notices are disclosed in Section 5.5), \
         and proc-macro crates executed only by `rustc` at compile time."
            .to_owned(),
    );
    out.push(
        "- **Development and test-only dependencies (not linked into release binaries)**: \
         declared under `[dev-dependencies]` in `Cargo.toml` (`claxon`, `id3`, `egui_kittest`, \
         `proptest`) and used only during `cargo test`."
            .to_owned(),
    );
    out.push(
        "- **Repository development tooling (`xtask/`)**: separate Cargo workspace used for \
         verification, packaging, and release automation; not compiled into or shipped with \
         `nomayeah.exe`, `nomayeah-mcp.exe`, or the NSIS installer."
            .to_owned(),
    );
    out.push(String::new());
    out.push("---".to_owned());
    out.push(String::new());

    // Section 7: Complete table of statically linked runtime Rust crates
    out.push(format!(
        "## 7. Statically Linked Rust Crates ({} crates, `{TARGET_TRIPLE}`)",
        crates.len()
    ));
    out.push(String::new());
    out.push(
        "For dual- or multi-licensed crates (`OR` expressions), this distribution elects a \
         permissive license explicitly allowed by `deny.toml` (`MIT`, `Apache-2.0`, \
         `Apache-2.0 WITH LLVM-exception`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, or \
         `Unicode-3.0`). In particular, for `Unlicense OR MIT` crates (`byteorder`, \
         `byteorder-lite`, `jiff`, `jiff-core`, `memchr`, `same-file`, `winapi-util`) and \
         `0BSD OR ...` crates (`adler2`, `audio-codec-algorithms`), this distribution elects \
         `MIT` or `Apache-2.0` in alignment with `deny.toml` and includes their corresponding \
         license texts in Section 8. Copyleft exceptions (`LGPL-3.0` for `mp3lame-*`, `MPL-2.0` \
         for `symphonia*`) and `BSL-1.0` (`clipboard-win`, `error-code`) are explicitly scoped \
         in `deny.toml`."
            .to_owned(),
    );
    out.push(String::new());
    out.push("| Crate | Version | Declared SPDX License | Source |".to_owned());
    out.push("| :--- | :--- | :--- | :--- |".to_owned());
    for pkg in crates {
        let spdx = pkg
            .license
            .as_deref()
            .unwrap_or("See crate manifest")
            .replace('|', "\\|");
        let source = pkg
            .repository
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| pkg.homepage.as_deref().filter(|s| !s.trim().is_empty()))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("https://crates.io/crates/{}", pkg.name));
        out.push(format!(
            "| `{}` | `{}` | `{}` | <{}> |",
            pkg.name, pkg.version, spdx, source
        ));
    }
    out.push(String::new());

    if !no_file_crates.is_empty() {
        out.push("### Crates Without a Packaged License File in Their Crate Archive".to_owned());
        out.push(String::new());
        out.push(
            "The following crates declare their SPDX license in `Cargo.toml` without bundling a \
             standalone `LICENSE` file in their published crates.io archive. Their applicable \
             license terms appear in Section 2 (`vorbis_rs`), Section 5.1 (`accesskit*` Chromium \
             portions), or Section 8 below."
                .to_owned(),
        );
        out.push(String::new());
        for pkg in no_file_crates {
            let spdx = pkg.license.as_deref().unwrap_or("See crate manifest");
            let author_note = if pkg.authors.is_empty() {
                String::new()
            } else {
                format!(" — Authors: {}", pkg.authors.join(", "))
            };
            out.push(format!(
                "- `{} {}` (`{}`){}",
                pkg.name, pkg.version, spdx, author_note
            ));
        }
        out.push(String::new());
    }

    out.push("---".to_owned());
    out.push(String::new());

    // Section 8: Deduplicated full license texts and copyright notices
    out.push("## 8. Full License Texts and Copyright Notices".to_owned());
    out.push(String::new());
    for (idx, (text, entries)) in ordered_groups.iter().enumerate() {
        let heading = summarize_license_heading(text, entries);
        out.push(format!("### 8.{} {heading}", idx + 1));
        out.push(String::new());
        out.push("Applies to:".to_owned());
        out.push(String::new());
        for entry in entries {
            out.push(format!(
                "- `{} {}` (`{}`, file: `{}`)",
                entry.crate_name, entry.version, entry.spdx, entry.rel_path
            ));
        }
        out.push(String::new());
        push_fenced_text(&mut out, text);
        out.push(String::new());
    }

    let mut joined = out.join("\n");
    while joined.ends_with('\n') {
        joined.pop();
    }
    joined.push('\n');
    Ok(joined)
}

/// Verifies `current` matches `rendered` and produces an actionable dependency diff on mismatch.
pub fn verify_notices_match(
    current: &str,
    rendered: &str,
    expected_crates: &[RuntimeCrate],
) -> Result<(), String> {
    let normalized_current = current.replace("\r\n", "\n");
    if normalized_current == rendered {
        return Ok(());
    }

    let actual_set = parse_crate_table(&normalized_current);
    let expected_set: BTreeSet<(String, String, String)> = expected_crates
        .iter()
        .map(|c| {
            (
                c.name.clone(),
                c.version.clone(),
                c.license
                    .as_deref()
                    .unwrap_or("See crate manifest")
                    .to_owned(),
            )
        })
        .collect();

    let mut details = Vec::new();
    let missing: Vec<String> = expected_set
        .difference(&actual_set)
        .map(|(n, v, l)| format!("{n} {v} ({l})"))
        .collect();
    let extra: Vec<String> = actual_set
        .difference(&expected_set)
        .map(|(n, v, l)| format!("{n} {v} ({l})"))
        .collect();

    if !missing.is_empty() {
        details.push(format!(
            "missing/outdated in {NOTICES_FILE} ({}): {}",
            missing.len(),
            missing
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !extra.is_empty() {
        details.push(format!(
            "unexpected/stale in {NOTICES_FILE} ({}): {}",
            extra.len(),
            extra
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if details.is_empty() {
        details.push(format!(
            "{NOTICES_FILE} body or license text differs from deterministic output"
        ));
    }
    details.push("Run `cargo xtask notices` to regenerate THIRD_PARTY_NOTICES.md.".to_owned());
    Err(details.join("\n"))
}

fn parse_crate_table(markdown: &str) -> BTreeSet<(String, String, String)> {
    let mut entries = BTreeSet::new();
    let mut in_crate_table = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## 7. Statically Linked Rust Crates") {
            in_crate_table = true;
            continue;
        }
        if in_crate_table && trimmed.starts_with("## ") {
            break;
        }
        if !in_crate_table || !trimmed.starts_with("| `") {
            continue;
        }
        let cols: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        // Format: "", "`name`", "`version`", "`spdx`", "<source>", ""
        if cols.len() >= 5 {
            let name = cols[1].trim_matches('`').to_owned();
            let version = cols[2].trim_matches('`').to_owned();
            let spdx = cols[3].trim_matches('`').replace("\\|", "|");
            if !name.is_empty() && !version.is_empty() {
                entries.insert((name, version, spdx));
            }
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn make_fake_crate(
        root: &Path,
        name: &str,
        version: &str,
        license: &str,
        files: &[(&str, &str)],
    ) -> RuntimeCrate {
        let dir = root.join(format!("{name}-{version}"));
        fs::create_dir_all(&dir).unwrap();
        for &(rel, content) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, content).unwrap();
        }
        RuntimeCrate {
            name: name.to_owned(),
            version: version.to_owned(),
            license: Some(license.to_owned()),
            license_file: None,
            repository: Some(format!("https://example.invalid/{name}")),
            homepage: None,
            authors: vec!["Example Author".to_owned()],
            manifest_dir: dir,
        }
    }

    fn minimal_synthetic_graph(root: &Path) -> Vec<RuntimeCrate> {
        let mut crates = vec![
            make_fake_crate(
                root,
                "mp3lame-sys",
                "0.1.11",
                "LGPL-3.0",
                &[
                    ("LICENSE", "GNU LESSER GENERAL PUBLIC LICENSE Version 3"),
                    ("lame-3.100/LICENSE", "LAME library license notice"),
                ],
            ),
            make_fake_crate(
                root,
                "mp3lame-encoder",
                "0.2.5",
                "LGPL-3.0",
                &[("LICENSE", "GNU LESSER GENERAL PUBLIC LICENSE Version 3")],
            ),
            make_fake_crate(root, "vorbis_rs", "0.5.6", "BSD-3-Clause", &[]),
            make_fake_crate(
                root,
                "aotuv_lancer_vorbis_sys",
                "0.1.6",
                "BSD-3-Clause",
                &[("vorbis_vendor/COPYING", "Xiph.org BSD-3-Clause text")],
            ),
            make_fake_crate(
                root,
                "ogg_next_sys",
                "0.1.5",
                "BSD-3-Clause",
                &[("ogg_vendor/COPYING", "Xiph.org libogg BSD-3-Clause text")],
            ),
            make_fake_crate(
                root,
                "symphonia",
                "0.6.1",
                "MPL-2.0",
                &[("LICENSE", "Mozilla Public License Version 2.0")],
            ),
            make_fake_crate(
                root,
                "self_cell",
                "1.3.0",
                "Apache-2.0 OR GPL-2.0-only",
                &[
                    ("LICENSE-APACHE", "Apache License Version 2.0"),
                    ("LICENSE-GPL", "GNU GENERAL PUBLIC LICENSE Version 2"),
                ],
            ),
            make_fake_crate(
                root,
                "dpi",
                "0.1.2",
                "Apache-2.0 AND MIT",
                &[
                    ("LICENSE", "Apache License Version 2.0"),
                    ("LICENSE-LIBM-MIT", "rust-lang/libm MIT text"),
                ],
            ),
            make_fake_crate(
                root,
                "demo-notice",
                "1.0.0",
                "MIT OR Apache-2.0",
                &[
                    (
                        "LICENSE-MIT",
                        "MIT License\nPermission is hereby granted, free of charge",
                    ),
                    ("LICENSE-APACHE", "Apache License Version 2.0"),
                    ("NOTICE", "Demo attribution NOTICE"),
                ],
            ),
        ];
        crates.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        crates
    }

    #[test]
    fn metadata_command_strips_repo_scoped_git_env() {
        crate::assert_repo_scoped_git_env_removed(&metadata_command(&repo_root()));
    }

    #[test]
    fn current_repository_third_party_notices_matches_cargo_lock() {
        check(&repo_root()).expect("THIRD_PARTY_NOTICES.md must match Cargo.lock");
    }

    #[test]
    fn rendered_notices_cover_all_audit_disclosures_and_avoid_broken_relative_links() {
        let root = repo_root();
        let doc = render_notices_for_repo(&root).expect("must render notices");

        // No broken relative Markdown file links across repository / installed legal/ / relink kit layouts.
        assert!(
            !doc.contains("](LICENSE)") && !doc.contains("](docs/WINDOWS_RELINK.md)"),
            "THIRD_PARTY_NOTICES.md must not contain layout-dependent relative Markdown links"
        );

        // NSIS 3.09 COPYING matches verbatim upstream clauses (no mutated CPL/BZIP2 wording).
        assert!(
            NSIS_COPYING_TEXT.contains(
                "2. The origin of this software must not be misrepresented; you must not claim that you wrote the original software."
            ),
            "NSIS_COPYING_TEXT BZIP2 clause 2 must match NSIS 3.09 COPYING verbatim"
        );
        assert!(
            !NSIS_COPYING_TEXT.contains("a) Subject to the terms and conditions of this Agreement")
                && !NSIS_COPYING_TEXT
                    .contains("b) Subject to the terms and conditions of this Agreement"),
            "NSIS_COPYING_TEXT CPL §2(a),(b) must use 'Subject to the terms of this Agreement'"
        );

        // Installer script must not invoke ApplicationID::Set (ignore comment lines).
        let nsi = fs::read_to_string(root.join("assets/nsis/installer.nsi")).unwrap();
        assert!(
            !nsi.lines()
                .map(str::trim_start)
                .filter(|line| !line.starts_with(';'))
                .any(|line| line.contains("ApplicationID::")),
            "assets/nsis/installer.nsi must not invoke ApplicationID plugin"
        );

        // No Unlicense or 0BSD files selected (aligned with deny.toml allow list).
        assert!(
            !doc.contains("file: `UNLICENSE`") && !doc.contains("file: `LICENSE-0BSD`"),
            "elected crate license files must align with deny.toml allow list"
        );

        // Required disclosures from deep audit §2, §3, §4, §5.
        for needle in [
            "LGPL-2.1-or-later",
            "legal/licenses/GNU-LGPL-2.1.txt",
            "gain_analysis.c",
            "StartMenu.dll",
            "LangDLL.dll",
            "https://sourceforge.net/projects/nsis/files/NSIS%203/3.09/",
            "0eed48313a7f904d7cc1977b70000ab3f11f18cadc8e6a69b807d288ca71f9db",
            "ring 0.16.20",
            "This product includes software developed by the OpenSSL Project",
            "Eric Young (eay@cryptsoft.com)",
            "rustls-webpki 0.101.3",
            "untrusted 0.7.1",
            "webpki-roots 0.23.1",
            "Copyright 2015 The Chromium Authors",
            "Neither the name of Google Inc.",
            "this software is based in part on the work of the Independent JPEG Group",
            "Thomas G. Lane, Guido Vollbeding",
            "https://www.w3.org/TR/2017/CR-uievents-key-20170601/",
            "https://www.w3.org/TR/2017/CR-uievents-code-20170601/",
            "https://www.w3.org/TR/css-ui-3/#cursor",
            "https://www.w3.org/Consortium/Legal/2015/copyright-software-and-document",
            "Copyright (c) 2010-2011 Dmitry Vyukov",
            "Copyright (c) 2014 The Rust Project Developers",
            "Copyright (c) 2025 Model Context Protocol",
            "Copyright (c) 2013-2017 The Khronos Group Inc.",
            "Copyright (c) 2013-2018 The Khronos Group Inc.",
            "UCD 16.0.0",
            "UCD 17.0.0",
            "Andrew Glass",
            "UNICODE LICENSE V3",
            "APPENDIX: How to apply the Apache License to your work.",
        ] {
            assert!(
                doc.contains(needle),
                "rendered THIRD_PARTY_NOTICES.md missing required disclosure: {needle:?}"
            );
        }
    }

    #[test]
    fn license_selection_handles_or_and_notice_and_lgpl_correctly() {
        let temp = TempDir::new().unwrap();
        let crates = minimal_synthetic_graph(temp.path());

        let self_cell = crates.iter().find(|c| c.name == "self_cell").unwrap();
        let files = select_license_files(self_cell).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "LICENSE-APACHE");

        let dpi = crates.iter().find(|c| c.name == "dpi").unwrap();
        let dpi_files = select_license_files(dpi).unwrap();
        assert!(dpi_files.iter().any(|(r, _)| r == "LICENSE"));
        assert!(dpi_files.iter().any(|(r, _)| r == "LICENSE-LIBM-MIT"));

        let demo = crates.iter().find(|c| c.name == "demo-notice").unwrap();
        let demo_files = select_license_files(demo).unwrap();
        assert!(demo_files.iter().any(|(r, _)| r == "NOTICE"));
        assert!(demo_files.iter().any(|(r, _)| r == "LICENSE-MIT"));
        assert!(!demo_files.iter().any(|(r, _)| r == "LICENSE-APACHE"));

        let lame = crates.iter().find(|c| c.name == "mp3lame-sys").unwrap();
        let lame_files = select_license_files(lame).unwrap();
        assert!(lame_files.iter().any(|(r, _)| r == "LICENSE"));
        assert!(lame_files.iter().any(|(r, _)| r == "lame-3.100/LICENSE"));
    }

    #[test]
    fn negative_verify_fails_when_crate_is_added_removed_bumped_or_body_mutated() {
        let temp = TempDir::new().unwrap();
        let base_crates = minimal_synthetic_graph(temp.path());
        let base_doc = render_notices(&base_crates).unwrap();
        verify_notices_match(&base_doc, &base_doc, &base_crates).unwrap();

        // 1. Negative: a new crate is added to Cargo.lock without updating THIRD_PARTY_NOTICES.md
        let mut added_crates = base_crates.clone();
        added_crates.push(make_fake_crate(
            temp.path(),
            "new-runtime-dep",
            "0.4.2",
            "MIT",
            &[(
                "LICENSE-MIT",
                "MIT License\nPermission is hereby granted, free of charge",
            )],
        ));
        added_crates.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        let added_rendered = render_notices(&added_crates).unwrap();
        let err = verify_notices_match(&base_doc, &added_rendered, &added_crates).unwrap_err();
        assert!(
            err.contains("new-runtime-dep 0.4.2"),
            "expected missing crate in error, got:\n{err}"
        );

        // 2. Negative: a crate version changes in Cargo.lock
        let mut bumped_crates = base_crates.clone();
        bumped_crates
            .iter_mut()
            .find(|c| c.name == "demo-notice")
            .unwrap()
            .version = "1.0.1".to_owned();
        let bumped_rendered = render_notices(&bumped_crates).unwrap();
        let err = verify_notices_match(&base_doc, &bumped_rendered, &bumped_crates).unwrap_err();
        assert!(
            err.contains("demo-notice 1.0.1") && err.contains("demo-notice 1.0.0"),
            "expected version diff in error, got:\n{err}"
        );

        // 3. Negative: a crate is removed from Cargo.lock leaving a stale entry in THIRD_PARTY_NOTICES.md
        let removed_crates: Vec<RuntimeCrate> = base_crates
            .iter()
            .filter(|c| c.name != "demo-notice")
            .cloned()
            .collect();
        let removed_rendered = render_notices(&removed_crates).unwrap();
        let err = verify_notices_match(&base_doc, &removed_rendered, &removed_crates).unwrap_err();
        assert!(
            err.contains("unexpected/stale") && err.contains("demo-notice 1.0.0"),
            "expected stale crate in error, got:\n{err}"
        );

        // 4. Negative: a crate's SPDX license changes
        let mut relicensed = base_crates.clone();
        relicensed
            .iter_mut()
            .find(|c| c.name == "demo-notice")
            .unwrap()
            .license = Some("BSD-2-Clause".to_owned());
        let relicensed_rendered = render_notices(&relicensed).unwrap();
        let err = verify_notices_match(&base_doc, &relicensed_rendered, &relicensed).unwrap_err();
        assert!(
            err.contains("BSD-2-Clause"),
            "expected license change in error, got:\n{err}"
        );

        // 5. Negative: license text in THIRD_PARTY_NOTICES.md is tampered without changing the table
        let tampered = base_doc.replace("Demo attribution NOTICE", "TAMPERED NOTICE");
        let err = verify_notices_match(&tampered, &base_doc, &base_crates).unwrap_err();
        assert!(
            err.contains("body or license text differs"),
            "expected body drift error, got:\n{err}"
        );
    }
}
