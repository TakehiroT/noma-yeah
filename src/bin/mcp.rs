//! Console-subsystem MCP stdio server binary (`nomayeah-mcp`).
//!
//! `stdout` is reserved exclusively for JSON-RPC frames; all diagnostic messages
//! go to `stderr` (design doc §5.1).

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use wav_silence_normalizer_lib::mcp::guard::{parse_allowed_dirs_env, ALLOWED_DIRS_ENV};
use wav_silence_normalizer_lib::mcp::plans::DEFAULT_PLAN_TTL;
use wav_silence_normalizer_lib::mcp::{run_stdio, McpServerConfig, NomaYeahMcpServer};

const BIN_NAME: &str = "nomayeah-mcp";
const VERSION: &str = env!("CARGO_PKG_VERSION");

enum CliAction {
    Run(McpServerConfig),
    PrintHelp,
    PrintVersion,
}

fn parse_cli(
    args: impl IntoIterator<Item = OsString>,
    env_allowed: Option<OsString>,
) -> Result<CliAction, String> {
    let mut allow_dirs = env_allowed
        .as_deref()
        .map(parse_allowed_dirs_env)
        .unwrap_or_default();
    let mut accept_client_roots = false;
    let mut read_only = false;
    let mut plan_ttl = DEFAULT_PLAN_TTL;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            return Err("CLI argument is not valid UTF-8".to_owned());
        };
        match text {
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "--accept-client-roots" => accept_client_roots = true,
            "--read-only" => read_only = true,
            "--allow-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "`--allow-dir` requires a directory path".to_owned())?;
                if value.is_empty() {
                    return Err("`--allow-dir` path must not be empty".to_owned());
                }
                allow_dirs.push(PathBuf::from(value));
            }
            "--plan-ttl-secs" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "`--plan-ttl-secs` requires a positive integer".to_owned())?;
                let secs = parse_ttl_secs(&value.to_string_lossy())?;
                plan_ttl = Duration::from_secs(secs);
            }
            other if other.starts_with("--allow-dir=") => {
                let value = &other["--allow-dir=".len()..];
                if value.is_empty() {
                    return Err("`--allow-dir=` path must not be empty".to_owned());
                }
                allow_dirs.push(PathBuf::from(value));
            }
            other if other.starts_with("--plan-ttl-secs=") => {
                let value = &other["--plan-ttl-secs=".len()..];
                let secs = parse_ttl_secs(value)?;
                plan_ttl = Duration::from_secs(secs);
            }
            unknown => {
                return Err(format!(
                    "unknown argument `{unknown}` (run `{BIN_NAME} --help` for usage)"
                ));
            }
        }
    }

    Ok(CliAction::Run(McpServerConfig {
        allow_dirs,
        accept_client_roots,
        read_only,
        plan_ttl,
        ..McpServerConfig::default()
    }))
}

fn parse_ttl_secs(raw: &str) -> Result<u64, String> {
    let secs: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid `--plan-ttl-secs` value `{raw}`"))?;
    if !(1..=86_400).contains(&secs) {
        return Err(format!(
            "`--plan-ttl-secs` ({secs}) must be between 1 and 86400"
        ));
    }
    Ok(secs)
}

fn help_text() -> String {
    format!(
        "\
{BIN_NAME} {VERSION}
NomaYeah full MCP stdio server (WAV/MP3/OGG/FLAC metadata, artwork, C2PA, silence normalization)

USAGE:
    {BIN_NAME} [OPTIONS]

OPTIONS:
    --allow-dir <PATH>        Allow file operations under <PATH> (repeatable; absolute real directory)
    --accept-client-roots     Also accept MCP client `roots/list` directories
    --read-only               Expose only read-only tools and reject all write calls
    --plan-ttl-secs <SECS>    Plan token TTL in seconds (default: 900, range: 1..=86400)
    -V, --version             Print version information and exit
    -h, --help                Print help information and exit

ENVIRONMENT:
    NOMAYEAH_ALLOWED_DIRS     Path-list (`;` on Windows, `:` on Unix) of allowed workspace roots
    NOMAYEAH_DATA_DIR         Override roaming/local data root for presets.json and undo journal
"
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let action = match parse_cli(
        std::env::args_os().skip(1),
        std::env::var_os(ALLOWED_DIRS_ENV),
    ) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("[{BIN_NAME}] error: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::PrintHelp => {
            print!("{}", help_text());
            ExitCode::SUCCESS
        }
        CliAction::PrintVersion => {
            println!("{BIN_NAME} {VERSION}");
            ExitCode::SUCCESS
        }
        CliAction::Run(config) => {
            let server = match NomaYeahMcpServer::new(config) {
                Ok(server) => server,
                Err(err) => {
                    eprintln!("[{BIN_NAME}] startup failed [{}]: {}", err.code, err.detail);
                    eprintln!("[{BIN_NAME}] suggestion: {}", err.suggestion);
                    return ExitCode::from(2);
                }
            };

            if server.guard().effective_roots().is_empty() && !server.guard().accepts_client_roots()
            {
                eprintln!(
                    "[{BIN_NAME}] warning: started with 0 allowed roots (fail-closed). Pass `--allow-dir <PATH>` or set `{ALLOWED_DIRS_ENV}`."
                );
            }

            if let Err(err) = run_stdio(server).await {
                eprintln!("[{BIN_NAME}] transport error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_env_allowed_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().into_owned();
        let action = parse_cli(
            [
                OsString::from("--allow-dir"),
                OsString::from(&dir_str),
                OsString::from("--accept-client-roots"),
                OsString::from("--read-only"),
                OsString::from("--plan-ttl-secs=120"),
            ],
            None,
        )
        .unwrap();

        let CliAction::Run(cfg) = action else {
            panic!("expected CliAction::Run");
        };
        assert_eq!(cfg.allow_dirs, vec![dir.path().to_path_buf()]);
        assert!(cfg.accept_client_roots);
        assert!(cfg.read_only);
        assert_eq!(cfg.plan_ttl, Duration::from_secs(120));
    }

    #[test]
    fn handles_help_version_and_invalid_args() {
        assert!(matches!(
            parse_cli([OsString::from("--version")], None).unwrap(),
            CliAction::PrintVersion
        ));
        assert!(matches!(
            parse_cli([OsString::from("--help")], None).unwrap(),
            CliAction::PrintHelp
        ));
        assert!(parse_cli([OsString::from("--unknown-flag")], None).is_err());
        assert!(parse_cli([OsString::from("--allow-dir")], None).is_err());
        assert!(parse_cli([OsString::from("--plan-ttl-secs=0")], None).is_err());
    }
}
