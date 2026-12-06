//! Enforces the Rust-only stack policy across git-tracked files.
//!
//! Only two narrow exceptions are permitted:
//! 1. POSIX shell wrappers directly under `.githooks/` (Git requires shell hooks).
//! 2. Static GitHub Pages documentation site assets (`.html`, `.css`, `.js`) strictly under
//!    `site/` (no build toolchains, TypeScript, bundlers, Python, or shell scripts).
//!
//! Declarative non-script definitions such as `.nsi` (NSIS installer template) and `.wsb`
//! (Windows Sandbox XML config) are intentionally outside the prohibited set.
//! See `docs/ARCHITECTURE.md` §24.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;

use crate::tool_command;

/// Extensions prohibited anywhere in git-tracked files (except `SITE_STATIC_WEB_EXTENSIONS`
/// directly under `site/`).
const ALWAYS_PROHIBITED_EXTENSIONS: &[&str] = &[
    // TypeScript / JavaScript / Web frontend
    "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "css", "scss", "sass", "less", "html",
    "htm", // Python
    "py", "pyw", "pyi", "pyc", "pyo", // PowerShell
    "ps1", "psm1", "psd1", // Other scripting languages / Windows batch
    "bash", "zsh", "ksh", "bat", "cmd", "vbs",
];

/// Static GitHub Pages asset extensions allowed strictly under `site/`.
const SITE_STATIC_WEB_EXTENSIONS: &[&str] = &["html", "css", "js"];

/// Exact filenames (ASCII case-insensitive) prohibited anywhere in git-tracked files.
const PROHIBITED_FILENAMES: &[&str] = &[
    // Node / JS / Web / Tauri toolchain
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "deno.json",
    "deno.jsonc",
    "deno.lock",
    "tsconfig.json",
    "jsconfig.json",
    ".npmrc",
    ".nvmrc",
    ".node-version",
    ".yarnrc",
    ".yarnrc.yml",
    ".eslintrc",
    ".eslintrc.json",
    ".eslintrc.yml",
    ".eslintrc.yaml",
    ".prettierrc",
    ".prettierrc.json",
    ".prettierrc.yml",
    ".prettierrc.yaml",
    ".prettierignore",
    "tauri.conf.json",
    // Python toolchain
    "pyproject.toml",
    "requirements.txt",
    "pipfile",
    "pipfile.lock",
    "poetry.lock",
    "uv.lock",
    "setup.cfg",
    ".python-version",
];

const SHEBANG_PROBE_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub path: String,
    pub reason: String,
}

/// Checks every git-tracked file under `root` against the Rust-only stack policy.
pub fn check(root: &Path) -> Result<(), String> {
    let tracked = list_tracked_files(root)?;
    let violations = collect_violations(root, &tracked)?;
    if violations.is_empty() {
        return Ok(());
    }

    let mut lines = Vec::with_capacity(violations.len() + 2);
    lines.push(format!(
        "Rust-only stack policy violation ({} tracked file(s)):",
        violations.len()
    ));
    for violation in &violations {
        lines.push(format!("  - {}: {}", violation.path, violation.reason));
    }
    lines.push(
        "Only Rust code/tooling is allowed (sole exceptions: POSIX sh hooks directly under `.githooks/` and static `.html`/`.css`/`.js` GitHub Pages assets under `site/`)."
            .to_owned(),
    );
    Err(lines.join("\n"))
}

pub(crate) fn ls_files_command(root: &Path) -> Command {
    let mut command = tool_command("git");
    command
        .args(["ls-files", "--cached", "-z"])
        .current_dir(root);
    command
}

fn list_tracked_files(root: &Path) -> Result<Vec<String>, String> {
    let output = ls_files_command(root)
        .output()
        .map_err(|error| format!("cannot run `git ls-files`: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "`git ls-files --cached -z` failed ({}): {stderr}",
            output.status
        ));
    }

    let mut files = Vec::new();
    for raw in output.stdout.split(|&byte| byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(raw)
            .map_err(|error| format!("git tracked path is not valid UTF-8: {error}"))?;
        files.push(path.to_owned());
    }
    Ok(files)
}

fn collect_violations(root: &Path, tracked_paths: &[String]) -> Result<Vec<Violation>, String> {
    let mut violations = Vec::new();
    for path in tracked_paths {
        if let Some(reason) = check_path(path) {
            violations.push(Violation {
                path: path.clone(),
                reason,
            });
            continue;
        }
        if let Some(reason) = check_shebang(root, path)? {
            violations.push(Violation {
                path: path.clone(),
                reason,
            });
        }
    }
    Ok(violations)
}

/// Pure path-based policy classification (no filesystem I/O).
pub fn check_path(relative_path: &str) -> Option<String> {
    let normalized = relative_path.replace('\\', "/");
    let file_name = normalized
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())?;
    let name_lower = file_name.to_ascii_lowercase();

    if PROHIBITED_FILENAMES.contains(&name_lower.as_str())
        || (name_lower.starts_with("tsconfig.") && name_lower.ends_with(".json"))
        || ((name_lower.starts_with("requirements-") || name_lower.starts_with("requirements."))
            && name_lower.ends_with(".txt"))
    {
        return Some(format!("prohibited non-Rust stack file `{file_name}`"));
    }

    if let Some(ext) = file_extension_lower(file_name) {
        if is_site_asset_path(&normalized) && SITE_STATIC_WEB_EXTENSIONS.contains(&ext.as_str()) {
            return None;
        }
        if ALWAYS_PROHIBITED_EXTENSIONS.contains(&ext.as_str()) {
            return Some(format!("prohibited non-Rust extension `.{ext}`"));
        }
        if ext == "sh" && !is_direct_githook_file(&normalized) {
            return Some("shell script `.sh` outside `.githooks/`".to_owned());
        }
    }

    None
}

fn check_shebang(root: &Path, relative_path: &str) -> Result<Option<String>, String> {
    let normalized = relative_path.replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let direct_githook = is_direct_githook_file(&normalized);

    // Only probe files without an extension (e.g. `scripts/deploy`, `.githooks/pre-push`)
    // or `.sh` hooks inside `.githooks/`.
    if !direct_githook && file_extension_lower(file_name).is_some() {
        return Ok(None);
    }

    let full_path = root.join(Path::new(&normalized));
    let mut file = match File::open(&full_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            // Skip directories (e.g. gitlinks/submodules) without failing on PermissionDenied/IsADirectory.
            if full_path.is_dir() {
                return Ok(None);
            }
            return Err(format!(
                "cannot inspect `{relative_path}` for stack policy: {error}"
            ));
        }
    };

    let metadata = file.metadata().map_err(|error| {
        format!("cannot read metadata of `{relative_path}` for stack policy: {error}")
    })?;
    if !metadata.is_file() {
        return Ok(None);
    }

    let mut buf = [0u8; SHEBANG_PROBE_BYTES];
    let read = file
        .read(&mut buf)
        .map_err(|error| format!("cannot read `{relative_path}` for stack policy: {error}"))?;
    let head = &buf[..read];
    if !head.starts_with(b"#!") {
        return Ok(None);
    }

    let first_line_bytes = head
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or(head)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| head.split(|&byte| byte == b'\n').next().unwrap_or(head));
    let first_line = String::from_utf8_lossy(first_line_bytes);
    let interpreter_spec = first_line.trim_start_matches("#!").trim();

    if direct_githook {
        if is_posix_sh_shebang(interpreter_spec) {
            return Ok(None);
        }
        return Ok(Some(format!(
            "non-sh shebang `{first_line}` is not allowed in `.githooks/`"
        )));
    }

    Ok(Some(format!(
        "shebang script `{first_line}` is not allowed outside `.githooks/`"
    )))
}

fn file_extension_lower(file_name: &str) -> Option<String> {
    Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
}

fn is_direct_githook_file(normalized_path: &str) -> bool {
    normalized_path
        .strip_prefix(".githooks/")
        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
}

fn is_site_asset_path(normalized_path: &str) -> bool {
    normalized_path
        .strip_prefix("site/")
        .is_some_and(|rest| !rest.is_empty())
}

fn is_posix_sh_shebang(interpreter_spec: &str) -> bool {
    let mut parts = interpreter_spec.split_whitespace();
    matches!(
        (parts.next(), parts.next()),
        (Some("/bin/sh"), _) | (Some("/usr/bin/env"), Some("sh"))
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::repo_root;

    fn run_git(dir: &Path, args: &[&str]) {
        let output = tool_command("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git must be runnable in tests");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_temp_repo() -> TempDir {
        let temp = TempDir::new().unwrap();
        run_git(temp.path(), &["init", "--quiet"]);
        temp
    }

    fn write_and_stage_all(repo: &Path, files: &[(&str, &str)]) {
        let mut args = Vec::with_capacity(files.len() + 2);
        args.push("add");
        args.push("--");
        for &(relative, content) in files {
            let full = repo.join(relative);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, content).unwrap();
            args.push(relative);
        }
        run_git(repo, &args);
    }

    #[test]
    fn ls_files_command_strips_repo_scoped_git_env() {
        crate::assert_repo_scoped_git_env_removed(&ls_files_command(&repo_root()));
    }

    #[test]
    fn current_repository_passes_stack_policy() {
        check(&repo_root()).expect("repository tracked files must satisfy Rust-only stack policy");
    }

    #[test]
    fn path_classifier_rejects_prohibited_extensions_and_filenames() {
        for forbidden in [
            "package.json",
            "web/package.json",
            "Package.JSON",
            "pnpm-lock.yaml",
            "pnpm-workspace.yaml",
            "package-lock.json",
            "yarn.lock",
            "tsconfig.json",
            "tsconfig.node.json",
            "src-tauri/tauri.conf.json",
            "pyproject.toml",
            "requirements.txt",
            "requirements-dev.txt",
            "src/App.tsx",
            "src/index.ts",
            "src/helper.mts",
            "src/helper.cts",
            "scripts/tool.js",
            "scripts/tool.mjs",
            "scripts/tool.cjs",
            "src/App.jsx",
            "src/styles.css",
            "src/styles.scss",
            "index.html",
            "docs/page.htm",
            "scripts/build.py",
            "SCRIPTS/BUILD.PY",
            "scripts/release-local.ps1",
            "scripts/Helper.PSM1",
            "scripts/module.psd1",
            "scripts/deploy.sh",
            "scripts/deploy.bash",
            "tools/run.bat",
            "tools/run.cmd",
            ".githooks/evil.py",
            ".githooks/evil.ps1",
            ".githooks/package.json",
            ".githooks/helper.js",
            ".githooks/nested/hook.sh",
            "site/package.json",
            "site/build.py",
            "site/app.ts",
            "site/app.mjs",
            "site/deploy.sh",
            "site/script.ps1",
            "site/style.scss",
            "site/page.htm",
        ] {
            assert!(
                check_path(forbidden).is_some(),
                "expected `{forbidden}` to be rejected"
            );
        }
    }

    #[test]
    fn path_classifier_allows_rust_githooks_and_non_script_definitions() {
        for allowed in [
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "src/main.rs",
            "xtask/src/stack_policy.rs",
            ".githooks/pre-commit",
            ".githooks/commit-msg",
            ".githooks/pre-push",
            ".githooks/pre-push.sh",
            "assets/nsis/installer.nsi",
            "sandbox/smoke.wsb",
            ".github/renovate.json",
            ".github/labeler.yml",
            ".github/labels.yml",
            ".github/release.yml",
            ".github/workflows/ci.yml",
            ".github/workflows/labeler.yml",
            ".github/workflows/labels.yml",
            ".vscode/settings.json",
            ".gitignore",
            ".editorconfig",
            "LICENSE",
            "README.md",
            "README.en.md",
            "tests/fixtures/metadata.wav",
            "assets/icons/icon.ico",
            "assets/icons/source.svg",
            "site/.nojekyll",
            "site/index.html",
            "site/en/index.html",
            "site/docs/mcp.html",
            "site/assets/css/style.css",
            "site/assets/js/site.js",
            "site/facts.json",
            "site/robots.txt",
            "site/sitemap.xml",
            "site/llms.txt",
            "site/llms-full.txt",
        ] {
            assert_eq!(
                check_path(allowed),
                None,
                "expected `{allowed}` to be allowed"
            );
        }
    }

    #[test]
    fn temp_repo_allows_rust_githooks_and_declarative_files() {
        let temp = init_temp_repo();
        write_and_stage_all(
            temp.path(),
            &[
                ("Cargo.toml", "[package]\nname = \"demo\"\n"),
                ("src/main.rs", "fn main() {}\n"),
                (
                    ".githooks/pre-push",
                    "#!/bin/sh\nexec cargo xtask hook pre-push \"$@\"\n",
                ),
                (
                    ".githooks/pre-commit",
                    "#!/usr/bin/env sh\nexec cargo xtask hook pre-commit \"$@\"\n",
                ),
                ("assets/nsis/installer.nsi", "; NSIS installer definition\n"),
                (
                    "sandbox/test.wsb",
                    "<Configuration><VGpu>Enable</VGpu></Configuration>\n",
                ),
                (".vscode/settings.json", "{}\n"),
            ],
        );

        // Untracked prohibited files are outside git tracking and do not fail tracked-file policy.
        fs::write(temp.path().join("untracked.py"), "print('ignored')\n").unwrap();

        check(temp.path()).expect("clean Rust + .githooks + declarative files repo must pass");
    }

    #[test]
    fn temp_repo_rejects_tracked_prohibited_files() {
        let temp = init_temp_repo();
        write_and_stage_all(
            temp.path(),
            &[
                ("src/main.rs", "fn main() {}\n"),
                ("package.json", "{}\n"),
                ("scripts/foo.py", "print(1)\n"),
                ("scripts/bar.ps1", "Write-Host 'hi'\n"),
                ("web/app.ts", "export const x = 1;\n"),
                ("web/index.html", "<html></html>\n"),
                ("web/style.css", "body {}\n"),
                ("tools/run.sh", "#!/bin/sh\necho hi\n"),
            ],
        );

        let err = check(temp.path()).unwrap_err();
        for expected in [
            "package.json",
            "scripts/foo.py",
            "scripts/bar.ps1",
            "web/app.ts",
            "web/index.html",
            "web/style.css",
            "tools/run.sh",
        ] {
            assert!(
                err.contains(expected),
                "expected violation output to mention `{expected}`, got:\n{err}"
            );
        }
    }

    #[test]
    fn temp_repo_rejects_extensionless_shebang_scripts_and_non_sh_githooks() {
        let temp = init_temp_repo();
        write_and_stage_all(
            temp.path(),
            &[
                ("tools/deploy", "#!/bin/sh\necho deploy\n"),
                (
                    ".githooks/custom-hook",
                    "#!/usr/bin/env python3\nprint('no')\n",
                ),
            ],
        );

        let err = check(temp.path()).unwrap_err();
        assert!(err.contains("tools/deploy"), "got:\n{err}");
        assert!(err.contains(".githooks/custom-hook"), "got:\n{err}");
    }
}
