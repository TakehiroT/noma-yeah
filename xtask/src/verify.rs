use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::{docs_sync, hooks, notices, repo_root, stack_policy, tool_command};

/// One quality gate: either an in-process Rust check or an external command run from `dir`.
pub struct Gate {
    name: &'static str,
    kind: GateKind,
}

enum GateKind {
    Builtin {
        description: &'static str,
        run: fn(&Path) -> Result<(), String>,
    },
    Command {
        program: &'static str,
        args: &'static [&'static str],
        dir: &'static str,
    },
}

const APP_MANIFEST: &str = "Cargo.toml";
const XTASK_MANIFEST: &str = "xtask/Cargo.toml";

// Pure-Rust quality gates for both the app crate and xtask (no Node/Python/PowerShell).
const GATES: &[Gate] = &[
    Gate {
        name: "stack-policy",
        kind: GateKind::Builtin {
            description: "check git-tracked files against Rust-only stack policy",
            run: stack_policy::check,
        },
    },
    Gate {
        name: "docs-sync",
        kind: GateKind::Builtin {
            description:
                "check version, MCP tools, formats, MSRV, data paths, labels, and site sync",
            run: docs_sync::check,
        },
    },
    Gate {
        name: "third-party-notices",
        kind: GateKind::Builtin {
            description: "verify THIRD_PARTY_NOTICES.md matches Cargo.lock Windows runtime crates",
            run: notices::check,
        },
    },
    Gate {
        name: "app-rustfmt",
        kind: GateKind::Command {
            program: "cargo",
            args: &["fmt", "--manifest-path", APP_MANIFEST, "--", "--check"],
            dir: ".",
        },
    },
    Gate {
        name: "app-clippy",
        kind: GateKind::Command {
            program: "cargo",
            args: &[
                "clippy",
                "--manifest-path",
                APP_MANIFEST,
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
            dir: ".",
        },
    },
    Gate {
        name: "app-test",
        kind: GateKind::Command {
            program: "cargo",
            args: &["test", "--manifest-path", APP_MANIFEST],
            dir: ".",
        },
    },
    Gate {
        name: "app-deny",
        kind: GateKind::Command {
            program: "cargo",
            args: &[
                "deny",
                "--manifest-path",
                APP_MANIFEST,
                "check",
                "advisories",
                "bans",
                "licenses",
                "sources",
            ],
            dir: ".",
        },
    },
    Gate {
        name: "xtask-rustfmt",
        kind: GateKind::Command {
            program: "cargo",
            args: &["fmt", "--manifest-path", XTASK_MANIFEST, "--", "--check"],
            dir: ".",
        },
    },
    Gate {
        name: "xtask-clippy",
        kind: GateKind::Command {
            program: "cargo",
            args: &[
                "clippy",
                "--manifest-path",
                XTASK_MANIFEST,
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
            dir: ".",
        },
    },
    Gate {
        name: "xtask-test",
        kind: GateKind::Command {
            program: "cargo",
            args: &["test", "--manifest-path", XTASK_MANIFEST],
            dir: ".",
        },
    },
    Gate {
        name: "xtask-deny",
        kind: GateKind::Command {
            program: "cargo",
            args: &[
                "deny",
                "--manifest-path",
                XTASK_MANIFEST,
                "--config",
                "deny.toml",
                "check",
                "advisories",
                "bans",
                "licenses",
                "sources",
            ],
            dir: ".",
        },
    },
];

const VERIFY_USAGE: &str = "usage: cargo xtask verify [--gates <name1,name2,...>] [--list-gates]";

pub fn all_gate_names() -> Vec<&'static str> {
    GATES.iter().map(|gate| gate.name).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VerifyCliAction {
    RunAll,
    RunGates(Vec<String>),
    ListGates,
}

fn parse_verify_cli_args(args: &[&str]) -> Result<VerifyCliAction, String> {
    match args {
        [] => Ok(VerifyCliAction::RunAll),
        ["--list-gates"] => Ok(VerifyCliAction::ListGates),
        ["--help"] | ["-h"] => Err(VERIFY_USAGE.to_owned()),
        ["--gates", spec] => parse_gate_list(spec).map(VerifyCliAction::RunGates),
        [single] if single.starts_with("--gates=") => {
            let spec = single.trim_start_matches("--gates=");
            parse_gate_list(spec).map(VerifyCliAction::RunGates)
        }
        other => Err(format!(
            "unknown verify argument(s) `{}`\n{VERIFY_USAGE}",
            other.join(" ")
        )),
    }
}

fn parse_gate_list(spec: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for raw in spec.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            return Err(format!(
                "--gates contains an empty gate name\n{VERIFY_USAGE}"
            ));
        }
        if find(name).is_none() {
            return Err(format!("unknown gate `{name}`"));
        }
        if names.iter().any(|existing: &String| existing == name) {
            return Err(format!("duplicate gate `{name}` in --gates"));
        }
        names.push(name.to_owned());
    }
    if names.is_empty() {
        return Err(format!(
            "--gates requires at least one gate name\n{VERIFY_USAGE}"
        ));
    }
    Ok(names)
}

pub fn run_cli(args: &[&str]) -> Result<(), String> {
    match parse_verify_cli_args(args)? {
        VerifyCliAction::RunAll => run(),
        VerifyCliAction::ListGates => {
            for name in all_gate_names() {
                println!("{name}");
            }
            Ok(())
        }
        VerifyCliAction::RunGates(names) => {
            let root = repo_root();
            check_hooks_path(&root)?;
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let gates = resolve_gates(&refs)?;
            execute(&root, &gates)
        }
    }
}

pub fn run() -> Result<(), String> {
    run_at(&repo_root())
}

fn run_at(root: &Path) -> Result<(), String> {
    check_hooks_path(root)?;
    execute(root, &GATES.iter().collect::<Vec<_>>())
}

pub fn run_named(names: &[&str]) -> Result<(), String> {
    let gates = resolve_gates(names)?;
    execute(&repo_root(), &gates)
}

fn resolve_gates(names: &[&str]) -> Result<Vec<&'static Gate>, String> {
    names
        .iter()
        .map(|name| find(name).ok_or_else(|| format!("unknown gate `{name}`")))
        .collect()
}

pub fn find(name: &str) -> Option<&'static Gate> {
    GATES.iter().find(|gate| gate.name == name)
}

/// Fast pure-filesystem builtin gates that fail fast synchronously before any
/// Cargo subprocesses are spawned. Builtins that invoke Cargo (`third-party-notices`
/// runs `cargo metadata`, taking 15-27s on cold/warm CI runners) run in a
/// parallel lane instead so they never block compile/lint/test lanes.
fn is_fast_sync_builtin(name: &str) -> bool {
    matches!(name, "stack-policy" | "docs-sync")
}

/// Disjoint execution lanes for gates run in parallel. Gates inside the same lane
/// share mutable state (a Cargo target directory or cargo-deny's advisory DB) and
/// run sequentially; different lanes run concurrently without target-dir contention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Notices,
    AppFmt,
    AppCargo,
    XtaskFmt,
    XtaskCargo,
    Deny,
}

fn gate_lane(name: &str) -> Lane {
    match name {
        "third-party-notices" => Lane::Notices,
        "app-rustfmt" => Lane::AppFmt,
        "app-clippy" | "app-test" => Lane::AppCargo,
        "xtask-rustfmt" => Lane::XtaskFmt,
        "xtask-clippy" | "xtask-test" => Lane::XtaskCargo,
        "app-deny" | "xtask-deny" => Lane::Deny,
        _ => Lane::AppCargo,
    }
}

/// CLI flag placement for `cargo-deny`.
///
/// `cargo-deny` 0.20.2 (EmbarkStudios/cargo-deny#881) moved `--config` from the
/// `check` subcommand to the root command and removed `check --disable-fetch`
/// (its replacement, root `--offline`, also runs `cargo fetch`/`cargo metadata`
/// offline, which would fail on a cold CI runner for cross-target `xtask` crates
/// not yet in `$CARGO_HOME`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoDenyCli {
    /// `cargo-deny < 0.20.2`: `check [--disable-fetch] --config deny.toml ...`
    LegacySubcommandFlags,
    /// `cargo-deny >= 0.20.2`: `--config deny.toml ... check ...`
    RootFlags,
}

fn parse_cargo_deny_cli(version_output: &str) -> Option<CargoDenyCli> {
    // Expected format: `cargo-deny 0.22.3` (optional `-prerelease` / `+build`).
    let version = version_output.split_whitespace().nth(1)?;
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    let patch: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if (major, minor, patch) >= (0, 20, 2) {
        Some(CargoDenyCli::RootFlags)
    } else {
        Some(CargoDenyCli::LegacySubcommandFlags)
    }
}

fn detect_cargo_deny_cli(root: &Path) -> CargoDenyCli {
    let Ok(output) = tool_command("cargo")
        .args(["deny", "--version"])
        .current_dir(root)
        .output()
    else {
        return CargoDenyCli::RootFlags;
    };
    if !output.status.success() {
        return CargoDenyCli::RootFlags;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_cargo_deny_cli(&stdout).unwrap_or(CargoDenyCli::RootFlags)
}

/// Returns the effective CLI arguments for a command gate.
///
/// - On `cargo-deny >= 0.20.2` (`RootFlags`), `xtask-deny` uses the canonical
///   root `--config deny.toml` placement and omits `--offline` so a cold CI
///   runner can still fetch cross-target `xtask` crates (`Lane::Deny` already
///   serializes `app-deny` and `xtask-deny`, so the second advisory DB check is
///   only a fast incremental fetch).
/// - On `cargo-deny < 0.20.2` (`LegacySubcommandFlags`), `--config deny.toml`
///   is relocated after `check`, and `--disable-fetch` is inserted when
///   `xtask-deny` immediately follows a successful `app-deny` in the same
///   `verify` invocation.
fn effective_gate_args(
    name: &str,
    args: &[&'static str],
    advisory_db_fetched: bool,
    cargo_deny_cli: CargoDenyCli,
) -> Vec<&'static str> {
    if name != "xtask-deny" || cargo_deny_cli == CargoDenyCli::RootFlags {
        return args.to_vec();
    }

    let mut config_pair: Option<(&'static str, &'static str)> = None;
    let mut without_config = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--config" && i + 1 < args.len() {
            config_pair = Some((args[i], args[i + 1]));
            i += 2;
        } else {
            without_config.push(args[i]);
            i += 1;
        }
    }

    let mut effective = Vec::with_capacity(args.len() + usize::from(advisory_db_fetched));
    let mut inserted = false;
    for arg in without_config {
        effective.push(arg);
        if !inserted && arg == "check" {
            if advisory_db_fetched {
                effective.push("--disable-fetch");
            }
            if let Some((flag, value)) = config_pair {
                effective.push(flag);
                effective.push(value);
            }
            inserted = true;
        }
    }
    effective
}

struct GateOutcome {
    index: usize,
    name: &'static str,
    header: String,
    elapsed: Duration,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    result: Result<(), String>,
}

fn execute(root: &Path, gates: &[&Gate]) -> Result<(), String> {
    let total_start = Instant::now();
    let total = gates.len();

    // Run fast pure-filesystem builtin gates (notably `stack-policy` and `docs-sync`)
    // synchronously first so policy/doc violations fail fast before spawning any Cargo
    // subprocesses. Heavier gates (including `third-party-notices`, which shells out to
    // `cargo metadata`) execute concurrently across disjoint lanes.
    let mut pending_parallel: Vec<(usize, &Gate)> = Vec::new();
    for (index, gate) in gates.iter().enumerate() {
        match &gate.kind {
            GateKind::Builtin { description, run } if is_fast_sync_builtin(gate.name) => {
                let start = Instant::now();
                eprintln!("==> [{}/{}] {}: {description}", index + 1, total, gate.name);
                run(root).map_err(|detail| format!("gate `{}` failed:\n{detail}", gate.name))?;
                eprintln!(
                    "==> [{}/{}] {}: ok ({:.2}s)",
                    index + 1,
                    total,
                    gate.name,
                    start.elapsed().as_secs_f64()
                );
            }
            GateKind::Builtin { .. } | GateKind::Command { .. } => {
                pending_parallel.push((index, gate));
            }
        }
    }

    let cargo_deny_cli = if pending_parallel
        .iter()
        .any(|(_, gate)| gate.name == "xtask-deny")
    {
        detect_cargo_deny_cli(root)
    } else {
        CargoDenyCli::RootFlags
    };

    if pending_parallel.len() <= 1 {
        for (index, gate) in pending_parallel {
            match gate.kind {
                GateKind::Builtin { description, run } => {
                    let start = Instant::now();
                    eprintln!("==> [{}/{}] {}: {description}", index + 1, total, gate.name);
                    run(root)
                        .map_err(|detail| format!("gate `{}` failed:\n{detail}", gate.name))?;
                    eprintln!(
                        "==> [{}/{}] {}: ok ({:.2}s)",
                        index + 1,
                        total,
                        gate.name,
                        start.elapsed().as_secs_f64()
                    );
                }
                GateKind::Command { program, args, dir } => {
                    let effective_args =
                        effective_gate_args(gate.name, args, false, cargo_deny_cli);
                    let start = Instant::now();
                    eprintln!(
                        "==> [{}/{}] {}: {program} {}",
                        index + 1,
                        total,
                        gate.name,
                        effective_args.join(" ")
                    );
                    let status = command_for_gate(root, program, &effective_args, dir)
                        .status()
                        .map_err(|error| {
                            format!("gate `{}`: cannot start `{program}`: {error}", gate.name)
                        })?;
                    if !status.success() {
                        return Err(format!("gate `{}` failed ({status})", gate.name));
                    }
                    eprintln!(
                        "==> [{}/{}] {}: ok ({:.2}s)",
                        index + 1,
                        total,
                        gate.name,
                        start.elapsed().as_secs_f64()
                    );
                }
            }
        }
        eprintln!(
            "==> {total} gate(s) passed ({:.2}s)",
            total_start.elapsed().as_secs_f64()
        );
        return Ok(());
    }

    // Group remaining gates into disjoint lanes while preserving intra-lane order.
    let mut lanes: Vec<(Lane, Vec<(usize, &Gate)>)> = Vec::new();
    for item in pending_parallel {
        let lane = gate_lane(item.1.name);
        if let Some((_, list)) = lanes.iter_mut().find(|(l, _)| *l == lane) {
            list.push(item);
        } else {
            lanes.push((lane, vec![item]));
        }
    }

    eprintln!(
        "==> running {} gate(s) across {} parallel lane(s)...",
        lanes.iter().map(|(_, list)| list.len()).sum::<usize>(),
        lanes.len()
    );

    let mut outcomes: Vec<GateOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = lanes
            .into_iter()
            .map(|(_, lane_gates)| {
                scope.spawn(move || run_gate_lane(root, total, &lane_gates, cargo_deny_cli))
            })
            .collect();

        let mut collected = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(mut lane_outcomes) => collected.append(&mut lane_outcomes),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        collected
    });

    outcomes.sort_by_key(|outcome| outcome.index);

    let mut first_error: Option<String> = None;
    for outcome in &outcomes {
        eprintln!("{}", outcome.header);
        if !outcome.stderr.is_empty() {
            let _ = std::io::stderr().write_all(&outcome.stderr);
        }
        if !outcome.stdout.is_empty() {
            let _ = std::io::stdout().write_all(&outcome.stdout);
        }
        match &outcome.result {
            Ok(()) => eprintln!(
                "==> [{}/{}] {}: ok ({:.2}s)",
                outcome.index + 1,
                total,
                outcome.name,
                outcome.elapsed.as_secs_f64()
            ),
            Err(err) => {
                eprintln!(
                    "==> [{}/{}] {}: FAILED ({:.2}s)",
                    outcome.index + 1,
                    total,
                    outcome.name,
                    outcome.elapsed.as_secs_f64()
                );
                if first_error.is_none() {
                    first_error = Some(err.clone());
                }
            }
        }
    }

    if let Some(err) = first_error {
        return Err(err);
    }

    eprintln!(
        "==> {total} gate(s) passed ({:.2}s)",
        total_start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn run_gate_lane(
    root: &Path,
    total: usize,
    lane_gates: &[(usize, &Gate)],
    cargo_deny_cli: CargoDenyCli,
) -> Vec<GateOutcome> {
    let mut outcomes = Vec::with_capacity(lane_gates.len());
    let mut advisory_db_fetched = false;

    for &(index, gate) in lane_gates {
        match gate.kind {
            GateKind::Builtin { description, run } => {
                let header = format!("==> [{}/{}] {}: {description}", index + 1, total, gate.name);
                let start = Instant::now();
                let result =
                    run(root).map_err(|detail| format!("gate `{}` failed:\n{detail}", gate.name));
                let success = result.is_ok();
                outcomes.push(GateOutcome {
                    index,
                    name: gate.name,
                    header,
                    elapsed: start.elapsed(),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    result,
                });
                if !success {
                    break;
                }
            }
            GateKind::Command { program, args, dir } => {
                let effective_args =
                    effective_gate_args(gate.name, args, advisory_db_fetched, cargo_deny_cli);
                let header = format!(
                    "==> [{}/{}] {}: {program} {}",
                    index + 1,
                    total,
                    gate.name,
                    effective_args.join(" ")
                );
                let start = Instant::now();
                match command_for_gate(root, program, &effective_args, dir).output() {
                    Ok(output) => {
                        let elapsed = start.elapsed();
                        let success = output.status.success();
                        let result = if success {
                            if gate.name == "app-deny" {
                                advisory_db_fetched = true;
                            }
                            Ok(())
                        } else {
                            Err(format!("gate `{}` failed ({})", gate.name, output.status))
                        };
                        outcomes.push(GateOutcome {
                            index,
                            name: gate.name,
                            header,
                            elapsed,
                            stdout: output.stdout,
                            stderr: output.stderr,
                            result,
                        });
                        if !success {
                            break;
                        }
                    }
                    Err(error) => {
                        outcomes.push(GateOutcome {
                            index,
                            name: gate.name,
                            header,
                            elapsed: start.elapsed(),
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                            result: Err(format!(
                                "gate `{}`: cannot start `{program}`: {error}",
                                gate.name
                            )),
                        });
                        break;
                    }
                }
            }
        }
    }

    outcomes
}

fn command_for_gate(root: &Path, program: &str, args: &[&str], dir: &str) -> Command {
    let mut command = tool_command(program);
    command.args(args).current_dir(root.join(dir));
    command
}

// A clone that still points at husky's `.husky/_` (or at nothing) runs no hooks, silently.
fn check_hooks_path(root: &Path) -> Result<(), String> {
    let output = tool_command("git")
        .args(["config", "--get", "core.hooksPath"])
        .current_dir(root)
        .output()
        .map_err(|error| format!("cannot run git: {error}"))?;
    // `git config --get` exits 1 when the key is unset.
    let configured = output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    match hooks_path_error(configured.as_deref()) {
        Some(message) => Err(message),
        None => Ok(()),
    }
}

fn hooks_path_error(configured: Option<&str>) -> Option<String> {
    let current = match configured {
        Some(hooks::DIR) => return None,
        Some(other) => format!("`{other}`"),
        None => "unset".to_owned(),
    };
    Some(format!(
        "core.hooksPath is {current}, not `{}`, so git hooks would not run; \
         run `cargo xtask install-hooks` first",
        hooks::DIR
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn command_gates() -> impl Iterator<
        Item = (
            &'static str,
            &'static str,
            &'static [&'static str],
            &'static str,
        ),
    > {
        GATES.iter().filter_map(|gate| match gate.kind {
            GateKind::Command { program, args, dir } => Some((gate.name, program, args, dir)),
            GateKind::Builtin { .. } => None,
        })
    }

    #[test]
    fn runs_the_rust_gates_in_order() {
        let names: Vec<&str> = GATES.iter().map(|gate| gate.name).collect();
        assert_eq!(
            names,
            [
                "stack-policy",
                "docs-sync",
                "third-party-notices",
                "app-rustfmt",
                "app-clippy",
                "app-test",
                "app-deny",
                "xtask-rustfmt",
                "xtask-clippy",
                "xtask-test",
                "xtask-deny",
            ]
        );
    }

    #[test]
    fn no_gate_needs_node_python_or_powershell() {
        for (name, program, _, _) in command_gates() {
            let program_lower = program.to_ascii_lowercase();
            assert!(
                ![
                    "pnpm",
                    "npm",
                    "npx",
                    "node",
                    "python",
                    "python3",
                    "py",
                    "pwsh",
                    "powershell"
                ]
                .iter()
                .any(|tool| program_lower.starts_with(tool)),
                "{name} runs {program}"
            );
        }
    }

    #[test]
    fn cargo_deny_runs_every_check() {
        for name in ["app-deny", "xtask-deny"] {
            let GateKind::Command { args, .. } = find(name).unwrap().kind else {
                panic!("{name} must be a command gate");
            };
            assert!(
                args.ends_with(&["advisories", "bans", "licenses", "sources"]),
                "{name}: {:?}",
                args
            );
            assert!(args.contains(&"check"), "{name}");
        }
        let GateKind::Command { args, .. } = find("xtask-deny").unwrap().kind else {
            panic!("xtask-deny must be a command gate");
        };
        assert!(args.windows(2).any(|w| w == ["--config", "deny.toml"]));
        let config_pos = args.iter().position(|arg| *arg == "--config").unwrap();
        let check_pos = args.iter().position(|arg| *arg == "check").unwrap();
        assert!(
            config_pos < check_pos,
            "canonical xtask-deny args must place --config before check (cargo-deny >= 0.20.2): {args:?}"
        );
    }

    #[test]
    fn clippy_gates_deny_warnings_on_all_targets_and_features() {
        let clippy_gates: Vec<_> = command_gates()
            .filter(|(_, _, args, _)| args.first() == Some(&"clippy"))
            .collect();
        assert_eq!(clippy_gates.len(), 2);
        for (name, _, args, _) in clippy_gates {
            assert!(args.ends_with(&["--", "-D", "warnings"]), "{name}");
            assert!(args.contains(&"--all-targets"), "{name}");
            assert!(args.contains(&"--all-features"), "{name}");
        }
    }

    #[test]
    fn rustfmt_gates_only_check_and_never_rewrite_files() {
        let rustfmt_gates: Vec<_> = command_gates()
            .filter(|(_, _, args, _)| args.first() == Some(&"fmt"))
            .collect();
        assert_eq!(rustfmt_gates.len(), 2);
        for (name, _, args, _) in rustfmt_gates {
            assert!(args.ends_with(&["--", "--check"]), "{name}");
        }
    }

    #[test]
    fn every_gate_points_at_paths_that_exist() {
        let root = repo_root();
        for (name, _, args, dir) in command_gates() {
            assert!(root.join(dir).is_dir(), "{name}: dir {dir}");
            if let Some(at) = args.iter().position(|arg| *arg == "--manifest-path") {
                let manifest = root.join(args[at + 1]);
                assert!(manifest.is_file(), "{name}: {}", manifest.display());
            }
            if let Some(at) = args.iter().position(|arg| *arg == "--config") {
                let config = root.join(args[at + 1]);
                assert!(config.is_file(), "{name}: {}", config.display());
            }
        }
    }

    #[test]
    fn every_gate_runs_without_the_repo_scoped_git_env() {
        let root = repo_root();
        for (_, program, args, dir) in command_gates() {
            crate::assert_repo_scoped_git_env_removed(&command_for_gate(&root, program, args, dir));
        }
        crate::assert_repo_scoped_git_env_removed(&stack_policy::ls_files_command(&root));
        crate::assert_repo_scoped_git_env_removed(&notices::metadata_command(&root));
    }

    #[test]
    fn unknown_gate_names_are_rejected_before_anything_runs() {
        assert_eq!(
            run_named(&["no-such-gate"]),
            Err("unknown gate `no-such-gate`".to_owned())
        );
    }

    #[test]
    fn hooks_path_must_be_the_githooks_directory() {
        assert_eq!(hooks_path_error(Some(".githooks")), None);
        let husky = hooks_path_error(Some(".husky/_")).unwrap();
        assert!(husky.contains("`.husky/_`") && husky.contains("cargo xtask install-hooks"));
        let unset = hooks_path_error(None).unwrap();
        assert!(unset.contains("unset") && unset.contains("cargo xtask install-hooks"));
    }

    #[test]
    fn verify_fails_at_stack_policy_when_prohibited_files_are_tracked() {
        let temp = TempDir::new().unwrap();
        let run_git = |args: &[&str]| {
            let output = tool_command("git")
                .args(args)
                .current_dir(temp.path())
                .output()
                .expect("git must be runnable");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };

        run_git(&["init", "--quiet"]);
        run_git(&["config", "core.hooksPath", hooks::DIR]);
        fs::create_dir_all(temp.path().join(".githooks")).unwrap();
        fs::write(
            temp.path().join(".githooks/pre-push"),
            "#!/bin/sh\nexec cargo xtask hook pre-push \"$@\"\n",
        )
        .unwrap();
        fs::write(temp.path().join("package.json"), "{}\n").unwrap();
        fs::write(temp.path().join("helper.py"), "print('nope')\n").unwrap();
        fs::write(temp.path().join("deploy.ps1"), "Write-Host 'nope'\n").unwrap();
        run_git(&[
            "add",
            ".githooks/pre-push",
            "package.json",
            "helper.py",
            "deploy.ps1",
        ]);

        let err = run_at(temp.path()).unwrap_err();
        assert!(
            err.starts_with("gate `stack-policy` failed:"),
            "verify must stop immediately at stack-policy, got:\n{err}"
        );
        for file in ["package.json", "helper.py", "deploy.ps1"] {
            assert!(err.contains(file), "missing `{file}` in:\n{err}");
        }
    }

    #[test]
    fn parallel_lanes_isolate_shared_cargo_targets_and_advisory_db() {
        assert!(is_fast_sync_builtin("stack-policy"));
        assert!(is_fast_sync_builtin("docs-sync"));
        assert!(!is_fast_sync_builtin("third-party-notices"));
        assert_eq!(gate_lane("third-party-notices"), Lane::Notices);
        assert_ne!(gate_lane("third-party-notices"), gate_lane("app-test"));
        assert_ne!(gate_lane("third-party-notices"), gate_lane("xtask-test"));
        assert_ne!(gate_lane("third-party-notices"), gate_lane("app-deny"));
        assert_eq!(gate_lane("app-clippy"), gate_lane("app-test"));
        assert_eq!(gate_lane("xtask-clippy"), gate_lane("xtask-test"));
        assert_ne!(gate_lane("app-test"), gate_lane("xtask-test"));
        assert_eq!(gate_lane("app-deny"), gate_lane("xtask-deny"));
        assert_ne!(gate_lane("app-deny"), gate_lane("app-test"));
        assert_ne!(gate_lane("app-rustfmt"), gate_lane("xtask-rustfmt"));
    }

    #[test]
    fn verify_cli_parses_default_list_and_subset_flags() {
        assert_eq!(parse_verify_cli_args(&[]), Ok(VerifyCliAction::RunAll));
        assert_eq!(
            parse_verify_cli_args(&["--list-gates"]),
            Ok(VerifyCliAction::ListGates)
        );
        assert_eq!(
            parse_verify_cli_args(&["--gates", "stack-policy,docs-sync,app-rustfmt"]),
            Ok(VerifyCliAction::RunGates(vec![
                "stack-policy".to_owned(),
                "docs-sync".to_owned(),
                "app-rustfmt".to_owned(),
            ]))
        );
        assert_eq!(
            parse_verify_cli_args(&["--gates=xtask-test,xtask-deny"]),
            Ok(VerifyCliAction::RunGates(vec![
                "xtask-test".to_owned(),
                "xtask-deny".to_owned(),
            ]))
        );
        assert!(parse_verify_cli_args(&["--gates", ""]).is_err());
        assert!(parse_verify_cli_args(&["--gates", "stack-policy,"]).is_err());
        assert!(parse_verify_cli_args(&["--gates", "no-such-gate"]).is_err());
        assert!(parse_verify_cli_args(&["--gates", "docs-sync,docs-sync"]).is_err());
        assert!(parse_verify_cli_args(&["--unknown"]).is_err());
    }

    #[test]
    fn parse_cargo_deny_cli_detects_0_20_2_cli_refactor_boundary() {
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 0.19.4\n"),
            Some(CargoDenyCli::LegacySubcommandFlags)
        );
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 0.20.1\r\n"),
            Some(CargoDenyCli::LegacySubcommandFlags)
        );
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 0.20.2\n"),
            Some(CargoDenyCli::RootFlags)
        );
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 0.20.2-rc.1+build\n"),
            Some(CargoDenyCli::RootFlags)
        );
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 0.22.3\n"),
            Some(CargoDenyCli::RootFlags)
        );
        assert_eq!(
            parse_cargo_deny_cli("cargo-deny 1.0.0\n"),
            Some(CargoDenyCli::RootFlags)
        );
        assert_eq!(parse_cargo_deny_cli(""), None);
        assert_eq!(parse_cargo_deny_cli("cargo-deny"), None);
        assert_eq!(parse_cargo_deny_cli("cargo-deny not-a-version"), None);
    }

    #[test]
    fn xtask_deny_adapts_flags_for_modern_and_legacy_cargo_deny_cli() {
        let GateKind::Command {
            args: xtask_args, ..
        } = find("xtask-deny").unwrap().kind
        else {
            panic!("xtask-deny must be a command gate");
        };
        let GateKind::Command { args: app_args, .. } = find("app-deny").unwrap().kind else {
            panic!("app-deny must be a command gate");
        };

        // Modern cargo-deny (>= 0.20.2): root --config before check, no --disable-fetch or --offline.
        for fetched in [false, true] {
            let modern =
                effective_gate_args("xtask-deny", xtask_args, fetched, CargoDenyCli::RootFlags);
            assert_eq!(modern.as_slice(), xtask_args);
            assert!(!modern.contains(&"--disable-fetch"));
            assert!(!modern.contains(&"--offline"));
            let config_pos = modern.iter().position(|arg| *arg == "--config").unwrap();
            let check_pos = modern.iter().position(|arg| *arg == "check").unwrap();
            assert!(config_pos < check_pos);
            assert!(modern.ends_with(&["advisories", "bans", "licenses", "sources"]));
        }

        // Legacy cargo-deny (< 0.20.2): standalone puts --config after check without --disable-fetch.
        let legacy_standalone = effective_gate_args(
            "xtask-deny",
            xtask_args,
            false,
            CargoDenyCli::LegacySubcommandFlags,
        );
        assert!(!legacy_standalone.contains(&"--disable-fetch"));
        assert!(legacy_standalone
            .windows(3)
            .any(|w| w == ["check", "--config", "deny.toml"]));
        assert!(legacy_standalone.ends_with(&["advisories", "bans", "licenses", "sources"]));

        // Legacy cargo-deny (< 0.20.2) chained after app-deny reuses the DB via --disable-fetch.
        let legacy_chained = effective_gate_args(
            "xtask-deny",
            xtask_args,
            true,
            CargoDenyCli::LegacySubcommandFlags,
        );
        assert!(legacy_chained
            .windows(4)
            .any(|w| w == ["check", "--disable-fetch", "--config", "deny.toml"]));
        assert!(legacy_chained.ends_with(&["advisories", "bans", "licenses", "sources"]));

        // app-deny itself is never rewritten under either CLI variant.
        for cli in [CargoDenyCli::RootFlags, CargoDenyCli::LegacySubcommandFlags] {
            assert_eq!(
                effective_gate_args("app-deny", app_args, true, cli).as_slice(),
                app_args
            );
        }
    }
}
