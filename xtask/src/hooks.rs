use std::path::Path;

use crate::{commit_msg, repo_root, tool_command, verify};

pub const DIR: &str = ".githooks";

// pre-commit runs only the two rustfmt gates `verify` also runs; the rest waits for pre-push.
const PRE_COMMIT_GATES: [&str; 2] = ["app-rustfmt", "xtask-rustfmt"];

type Hook = fn(&[&str]) -> Result<(), String>;

// Each script in .githooks/ is a one-line `exec cargo xtask hook <name> "$@"`.
const HOOKS: [(&str, Hook); 3] = [
    ("pre-commit", pre_commit),
    ("commit-msg", commit_msg_hook),
    ("pre-push", pre_push),
];

pub fn run(name: &str, args: &[&str]) -> Result<(), String> {
    let (_, hook) = HOOKS
        .iter()
        .find(|(hook_name, _)| *hook_name == name)
        .ok_or_else(|| format!("unknown hook `{name}`"))?;
    hook(args)
}

pub fn install() -> Result<(), String> {
    let root = repo_root();
    if !root.join(DIR).is_dir() {
        return Err(format!("{DIR}/ not found in {}", root.display()));
    }
    let status = tool_command("git")
        .args(["config", "core.hooksPath", DIR])
        .current_dir(&root)
        .status()
        .map_err(|error| format!("cannot run git: {error}"))?;
    if !status.success() {
        return Err(format!(
            "`git config core.hooksPath {DIR}` failed ({status})"
        ));
    }
    eprintln!("core.hooksPath set to {DIR}");
    Ok(())
}

fn pre_commit(_: &[&str]) -> Result<(), String> {
    verify::run_named(&PRE_COMMIT_GATES)
}

fn commit_msg_hook(args: &[&str]) -> Result<(), String> {
    match args {
        [file, ..] => commit_msg::check_file(Path::new(file)),
        [] => Err("commit-msg hook needs the message file path".to_owned()),
    }
}

fn pre_push(_: &[&str]) -> Result<(), String> {
    verify::run()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn every_githooks_script_forwards_to_its_own_xtask_hook() {
        let dir = repo_root().join(DIR);
        let mut scripts: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        scripts.sort();
        let mut names: Vec<&str> = HOOKS.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        assert_eq!(scripts, names);
        for name in names {
            let script = fs::read_to_string(dir.join(name)).unwrap();
            assert!(
                script.contains(&format!("exec cargo xtask hook {name} \"$@\"")),
                "{name} must exec `cargo xtask hook {name}`"
            );
        }
    }

    #[test]
    fn pre_commit_only_names_gates_that_exist() {
        for name in PRE_COMMIT_GATES {
            assert!(verify::find(name).is_some(), "{name}");
        }
    }

    #[test]
    fn unknown_hooks_are_rejected() {
        assert_eq!(
            run("post-merge", &[]),
            Err("unknown hook `post-merge`".to_owned())
        );
    }

    #[test]
    fn commit_msg_hook_requires_the_message_file() {
        assert!(run("commit-msg", &[]).is_err());
    }
}
