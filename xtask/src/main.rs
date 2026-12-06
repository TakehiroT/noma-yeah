mod bundle;
mod commit_msg;
mod dist_build;
mod docs_sync;
mod fs_safety;
mod hooks;
mod installer_smoke;
mod lock;
mod notices;
mod notices_supplemental;
mod release;
mod stack_policy;
mod verify;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

// Hooks run with the pushed repo's git env, so cargo-deny's advisory-db reset would hit that repo.
const REPO_SCOPED_GIT_ENV: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

const USAGE: &str = "usage: cargo xtask <command>
  verify [--gates <list>]        run all 11 quality gates (or a comma-separated subset; --list-gates lists names)
  docs-sync                      check docs, manifests, labels, and site synchronization
  doc-facts                      print canonical JSON facts extracted from code and manifests
  notices [--check]              regenerate or check THIRD_PARTY_NOTICES.md from Cargo.lock
  commit-msg <file>              check a commit message file against Conventional Commits
  install-hooks                  set core.hooksPath to .githooks
  hook <name> [args]             entry point of the .githooks scripts (pre-commit, commit-msg, pre-push)
  dist-build                     build pathless distribution exes (GUI + MCP, --profile dist) and audit them
  audit-paths [options] <path>.. scan built binaries or unpacked bundle trees for host paths / PE hygiene
  bundle [--out-dir <dir>]       build pathless dist exes (GUI + MCP), audit, and package the NSIS installer
  installer-smoke [options]      run the NSIS installer smoke test (install, verify, launch, uninstall)
  relink-kit [options]           build or verify the deterministic LGPL relink kit ZIP
  collect-assets [options]       validate and collect release assets into release-assets/
  sync-assets <action> [options] prepare or verify GitHub Release assets (prepare | verify)
  release [options]              run the fail-closed Windows public release pipeline";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["verify", rest @ ..] => verify::run_cli(rest),
        ["docs-sync", rest @ ..] => docs_sync::run_docs_sync(rest),
        ["doc-facts", rest @ ..] => docs_sync::run_doc_facts(rest),
        ["notices", rest @ ..] => notices::run(rest),
        ["commit-msg", file] => commit_msg::check_file(Path::new(file)),
        ["install-hooks"] => hooks::install(),
        ["hook", name, rest @ ..] => hooks::run(name, rest),
        ["dist-build", rest @ ..] => dist_build::run_dist_build(rest),
        ["audit-paths", rest @ ..] => dist_build::run_audit_paths(rest),
        ["bundle", rest @ ..] => bundle::run(rest),
        ["installer-smoke", rest @ ..] => installer_smoke::run(rest),
        ["relink-kit", rest @ ..] => release::relink_kit::run(rest),
        ["collect-assets", rest @ ..] => release::collect::run(rest),
        ["sync-assets", rest @ ..] => release::sync::run(rest),
        ["release", rest @ ..] => release::run(rest),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly below the repository root")
        .to_path_buf()
}

/// The only way xtask starts a child process.
fn tool_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for key in REPO_SCOPED_GIT_ENV {
        command.env_remove(key);
    }
    command
}

/// Starts `gh` with `GH_REPO` stripped in addition to git repo env vars so callers cannot be redirected.
fn gh_command() -> Command {
    let mut command = tool_command("gh");
    command.env_remove("GH_REPO");
    command
}

#[cfg(test)]
fn assert_repo_scoped_git_env_removed(command: &Command) {
    for key in REPO_SCOPED_GIT_ENV {
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == key && value.is_none()),
            "{key} would reach {:?}",
            command.get_program()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_processes_do_not_inherit_the_repo_scoped_git_env() {
        assert_repo_scoped_git_env_removed(&tool_command("git"));
    }

    #[test]
    fn gh_command_strips_gh_repo_and_git_env() {
        let command = gh_command();
        assert_repo_scoped_git_env_removed(&command);
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "GH_REPO" && value.is_none()),
            "GH_REPO would reach gh"
        );
    }
}
