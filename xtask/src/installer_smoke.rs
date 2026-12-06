//! Windows NSIS installer smoke test ported from `scripts/installer-smoke.ps1`.
//!
//! Verifies: no pre-existing installation -> silent install -> uninstall registry entry ->
//! main GUI binary + companion MCP server binary + 7 legal documents -> PE version 3-segment match
//! on both binaries -> MCP `--version` and stdio JSON-RPC `initialize` handshake -> GUI launch and
//! 6s survival -> process termination -> silent uninstall -> up to 15s polling for directory &
//! registry removal -> post-cleanup check that no trace remains.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::bundle::{MAIN_BINARY_NAME, MCP_BINARY_NAME, REQUIRED_LEGAL_RESOURCES};
use crate::{fs_safety, lock};

const DEFAULT_PRODUCT_NAME: &str = "NomaYeah";
const DEFAULT_MAIN_BINARY: &str = MAIN_BINARY_NAME;
const DEFAULT_MCP_BINARY: &str = MCP_BINARY_NAME;
const OBSERVE_DURATION: Duration = Duration::from_secs(6);
const PROCESS_EXIT_WAIT: Duration = Duration::from_secs(10);
const HANDLE_RELEASE_WAIT: Duration = Duration::from_secs(1);
const UNINSTALL_POLL_TIMEOUT: Duration = Duration::from_secs(15);
const UNINSTALL_POLL_INTERVAL: Duration = Duration::from_millis(500);

const USAGE: &str = "usage: cargo xtask installer-smoke --type nsis --installer <path> \
--expected-version <X.Y.Z> --log <path> [--product-name <name>] [--main-binary <name>] [--mcp-binary <name>]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmokeOptions {
    pub installer_path: PathBuf,
    pub expected_version: String,
    pub product_name: String,
    pub main_binary_name: String,
    pub mcp_binary_name: String,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpInitializeProbe {
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub has_tools_capability: bool,
    pub exit_code: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NsisRegistryEntry {
    pub install_location: Option<String>,
    pub main_binary_name: Option<String>,
    pub uninstall_string: Option<String>,
    pub display_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArpEntry {
    pub root: String,
    pub subkey: String,
    pub display_name: Option<String>,
}

pub trait SmokeLogger {
    fn log(&mut self, line: &str);
}

struct TeeLogger {
    writer: BufWriter<File>,
}

impl TeeLogger {
    fn create(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "cannot create installer smoke log directory ({}): {error}",
                        parent.display()
                    )
                })?;
            }
        }
        fs_safety::validate_directory_parent(path, "installer smoke log")?;
        let file = File::create(path).map_err(|error| {
            format!(
                "cannot create installer smoke log ({}): {error}",
                path.display()
            )
        })?;
        Ok(Self {
            writer: BufWriter::new(file),
        })
    }
}

impl SmokeLogger for TeeLogger {
    fn log(&mut self, line: &str) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let formatted = format!("[{secs}] {line}");
        println!("{formatted}");
        let _ = writeln!(self.writer, "{formatted}");
        let _ = self.writer.flush();
    }
}

pub trait RunningProcess {
    fn id(&self) -> u32;
    fn try_wait(&mut self) -> Result<Option<i32>, String>;
    fn kill_and_wait(&mut self, timeout: Duration) -> Result<(), String>;
}

pub trait SmokeHost {
    type Process: RunningProcess;

    fn read_nsis_uninstall_entry(
        &self,
        product_name: &str,
    ) -> Result<Option<NsisRegistryEntry>, String>;
    fn list_arp_entries(&self) -> Result<Vec<ArpEntry>, String>;
    fn path_exists(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn run_and_wait(&mut self, program: &Path, args: &[&str]) -> Result<i32, String>;
    fn run_and_capture(&mut self, program: &Path, args: &[&str]) -> Result<CapturedOutput, String>;
    fn probe_mcp_stdio_initialize(&mut self, exe_path: &Path)
        -> Result<McpInitializeProbe, String>;
    fn spawn_app(&mut self, exe_path: &Path) -> Result<Self::Process, String>;
    fn read_pe_versions(&self, exe_path: &Path) -> Result<Vec<String>, String>;
    fn now(&self) -> Duration;
    fn sleep(&mut self, duration: Duration);
}

pub fn run(args: &[&str]) -> Result<(), String> {
    let options = parse_args(args)?;
    run_with_options(&options)
}

pub fn run_with_options(options: &SmokeOptions) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = options;
        Err("installer-smoke is supported on Windows only".to_owned())
    }
    #[cfg(windows)]
    {
        fs_safety::validate_regular_file(&options.installer_path, "NSIS installer", true)?;
        let mut logger = TeeLogger::create(&options.log_path)?;
        let _guard =
            lock::ProcessLock::acquire("installer-smoke", "NomaYeah installer smoke test")?;
        logger.log(&format!(
            "installer-smoke: type=nsis installer={} expected_version={} product_name={} main_binary={} mcp_binary={}",
            options.installer_path.display(),
            options.expected_version,
            options.product_name,
            options.main_binary_name,
            options.mcp_binary_name
        ));
        let mut host = windows_host::WindowsSmokeHost::new();
        let result = run_nsis_smoke(&mut host, &mut logger, options);
        if let Err(error) = &result {
            logger.log(&format!("ERROR: {error}"));
        }
        result
    }
}

pub fn parse_args(args: &[&str]) -> Result<SmokeOptions, String> {
    let mut bundle_type: Option<&str> = None;
    let mut installer_path: Option<PathBuf> = None;
    let mut expected_version: Option<String> = None;
    let mut product_name = DEFAULT_PRODUCT_NAME.to_owned();
    let mut main_binary_name = DEFAULT_MAIN_BINARY.to_owned();
    let mut mcp_binary_name = DEFAULT_MCP_BINARY.to_owned();
    let mut log_path: Option<PathBuf> = None;

    let mut index = 0;
    while index < args.len() {
        let flag = args[index];
        match flag {
            "--help" | "-h" => return Err(USAGE.to_owned()),
            "--type" | "--installer" | "--expected-version" | "--product-name"
            | "--main-binary" | "--mcp-binary" | "--log" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for {flag}\n{USAGE}"))?;
                if value.is_empty() {
                    return Err(format!("{flag} must not be empty\n{USAGE}"));
                }
                match flag {
                    "--type" => bundle_type = Some(*value),
                    "--installer" => installer_path = Some(PathBuf::from(value)),
                    "--expected-version" => expected_version = Some((*value).to_owned()),
                    "--product-name" => product_name = (*value).to_owned(),
                    "--main-binary" => main_binary_name = (*value).to_owned(),
                    "--mcp-binary" => mcp_binary_name = (*value).to_owned(),
                    "--log" => log_path = Some(PathBuf::from(value)),
                    _ => unreachable!(),
                }
                index += 2;
            }
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }

    match bundle_type {
        Some("nsis") => {}
        Some(other) => {
            return Err(format!(
                "unsupported installer type `{other}`; only `nsis` is supported (MSI was removed in #143)\n{USAGE}"
            ));
        }
        None => return Err(format!("missing required --type nsis\n{USAGE}")),
    }

    let installer_path =
        installer_path.ok_or_else(|| format!("missing required --installer <path>\n{USAGE}"))?;
    let expected_version = expected_version
        .ok_or_else(|| format!("missing required --expected-version <X.Y.Z>\n{USAGE}"))?;
    validate_expected_version(&expected_version)?;
    let log_path = log_path.ok_or_else(|| format!("missing required --log <path>\n{USAGE}"))?;

    Ok(SmokeOptions {
        installer_path,
        expected_version,
        product_name,
        main_binary_name,
        mcp_binary_name,
        log_path,
    })
}

fn validate_expected_version(version: &str) -> Result<(), String> {
    let parts: Vec<&str> = version.split('.').collect();
    let valid_prefix = parts.len() >= 3
        && parts[..3]
            .iter()
            .all(|segment| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()));
    if !valid_prefix {
        return Err(format!(
            "expected-version `{version}` must start with three numeric segments (X.Y.Z)"
        ));
    }
    Ok(())
}

fn strip_wrapping_quotes(value: &str) -> &str {
    value.trim().trim_matches('"')
}

fn first_three_segments(version: &str) -> Option<String> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.trim();
    let minor = parts.next()?.trim();
    let patch_raw = parts.next()?.trim();
    // Strip optional prerelease/build suffix from the 3rd segment (e.g. `0-beta.1` -> `0`).
    let patch_digits_len = patch_raw
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if major.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || minor.is_empty()
        || !minor.bytes().all(|b| b.is_ascii_digit())
        || patch_digits_len == 0
    {
        return None;
    }
    Some(format!(
        "{major}.{minor}.{}",
        &patch_raw[..patch_digits_len]
    ))
}

pub fn assert_version_match(
    exe_path: &Path,
    candidates: &[String],
    expected_version: &str,
    logger: &mut dyn SmokeLogger,
) -> Result<(), String> {
    let non_empty: Vec<&str> = candidates
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Err(format!(
            "no ProductVersion/FileVersion embedded in {}",
            exe_path.display()
        ));
    }
    let expected_three = first_three_segments(expected_version)
        .ok_or_else(|| format!("invalid expected version `{expected_version}`"))?;
    let matched = non_empty
        .iter()
        .copied()
        .find(|candidate| first_three_segments(candidate).as_deref() == Some(&expected_three));
    match matched {
        Some(found) => {
            logger.log(&format!(
                "version OK: {} reports '{found}' (expected {expected_version})",
                exe_path.display()
            ));
            Ok(())
        }
        None => Err(format!(
            "version mismatch: expected '{expected_version}', found [{}] in {}",
            non_empty.join(", "),
            exe_path.display()
        )),
    }
}

pub fn parse_mcp_initialize_response(
    line: &str,
) -> Result<(Option<String>, Option<String>, bool), String> {
    let parsed: Value = serde_json::from_str(line.trim()).map_err(|error| {
        format!("MCP stdio initialize returned non-JSON line ({line:?}): {error}")
    })?;
    if parsed.get("id").and_then(Value::as_u64) != Some(1) {
        return Err(format!(
            "MCP stdio initialize response id mismatch: expected 1, got {:?}",
            parsed.get("id")
        ));
    }
    if let Some(err_obj) = parsed.get("error") {
        return Err(format!(
            "MCP stdio initialize returned JSON-RPC error: {err_obj}"
        ));
    }
    let result = parsed
        .get("result")
        .ok_or_else(|| format!("MCP stdio initialize response missing `result`: {parsed}"))?;
    let server_info = result.get("serverInfo");
    let server_name = server_info
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let server_version = server_info
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let has_tools_capability = result
        .get("capabilities")
        .and_then(|caps| caps.get("tools"))
        .is_some_and(|tools| !tools.is_null());
    Ok((server_name, server_version, has_tools_capability))
}

fn assert_mcp_version_cli<H: SmokeHost>(
    host: &mut H,
    logger: &mut dyn SmokeLogger,
    mcp_exe_path: &Path,
    mcp_binary_name: &str,
    expected_version: &str,
) -> Result<(), String> {
    let output = host.run_and_capture(mcp_exe_path, &["--version"])?;
    if output.exit_code != 0 {
        return Err(format!(
            "MCP binary `--version` failed with exit code {} (stderr: {}): {}",
            output.exit_code,
            output.stderr.trim(),
            mcp_exe_path.display()
        ));
    }
    let trimmed = output.stdout.trim();
    let expected_prefix = format!("{mcp_binary_name} ");
    let reported_version = trimmed.strip_prefix(&expected_prefix).ok_or_else(|| {
        format!(
            "unexpected MCP `--version` output '{trimmed}' (expected prefix '{expected_prefix}') from {}",
            mcp_exe_path.display()
        )
    })?;
    let expected_three = first_three_segments(expected_version)
        .ok_or_else(|| format!("invalid expected version `{expected_version}`"))?;
    if first_three_segments(reported_version).as_deref() != Some(&expected_three) {
        return Err(format!(
            "MCP `--version` mismatch: expected '{expected_version}', found '{trimmed}' from {}",
            mcp_exe_path.display()
        ));
    }
    logger.log(&format!(
        "mcp binary --version OK: '{}' (expected {expected_version})",
        trimmed
    ));
    Ok(())
}

fn assert_mcp_stdio_initialize<H: SmokeHost>(
    host: &mut H,
    logger: &mut dyn SmokeLogger,
    mcp_exe_path: &Path,
    expected_version: &str,
) -> Result<(), String> {
    let probe = host.probe_mcp_stdio_initialize(mcp_exe_path)?;
    if probe.exit_code != 0 {
        return Err(format!(
            "MCP stdio server exited with non-zero code {} after EOF: {}",
            probe.exit_code,
            mcp_exe_path.display()
        ));
    }
    if !probe.has_tools_capability {
        return Err(format!(
            "MCP stdio initialize response did not advertise `capabilities.tools`: {}",
            mcp_exe_path.display()
        ));
    }
    let server_version = probe.server_version.as_deref().ok_or_else(|| {
        format!(
            "MCP stdio initialize response missing `serverInfo.version`: {}",
            mcp_exe_path.display()
        )
    })?;
    let expected_three = first_three_segments(expected_version)
        .ok_or_else(|| format!("invalid expected version `{expected_version}`"))?;
    if first_three_segments(server_version).as_deref() != Some(&expected_three) {
        return Err(format!(
            "MCP stdio serverInfo.version mismatch: expected '{expected_version}', found '{server_version}' from {}",
            mcp_exe_path.display()
        ));
    }
    let server_name = probe.server_name.as_deref().unwrap_or("<unnamed>");
    logger.log(&format!(
        "mcp stdio initialize OK: server='{server_name}' version='{server_version}' tools=true"
    ));
    Ok(())
}

pub fn find_arp_entry<'a>(entries: &'a [ArpEntry], product_name: &str) -> Option<&'a ArpEntry> {
    entries
        .iter()
        .find(|entry| entry.display_name.as_deref() == Some(product_name))
}

fn assert_product_not_installed<H: SmokeHost>(host: &H, product_name: &str) -> Result<(), String> {
    if host.read_nsis_uninstall_entry(product_name)?.is_some() {
        return Err(format!(
            "refusing to overwrite an existing NSIS installation: {product_name}"
        ));
    }
    let arp_entries = host.list_arp_entries()?;
    if let Some(entry) = find_arp_entry(&arp_entries, product_name) {
        return Err(format!(
            "refusing to overwrite an existing installation in Add/Remove Programs ({}\\{}): {product_name}",
            entry.root, entry.subkey
        ));
    }
    Ok(())
}

fn assert_process_launch_and_survival<H: SmokeHost>(
    host: &mut H,
    logger: &mut dyn SmokeLogger,
    exe_path: &Path,
) -> Result<(), String> {
    logger.log(&format!("launching {} ...", exe_path.display()));
    let mut child = host.spawn_app(exe_path)?;
    let pid = child.id();

    host.sleep(OBSERVE_DURATION);
    let survival_result = match child.try_wait() {
        Ok(Some(code)) => Err(format!(
            "process exited within {}s of launch with exit code {code} (unexpected crash): {}",
            OBSERVE_DURATION.as_secs(),
            exe_path.display()
        )),
        Ok(None) => {
            logger.log(&format!(
                "process alive after {}s (PID={pid})",
                OBSERVE_DURATION.as_secs()
            ));
            Ok(())
        }
        Err(error) => Err(format!(
            "cannot inspect launched process PID={pid}: {error}"
        )),
    };

    let stop_result = child.kill_and_wait(PROCESS_EXIT_WAIT);
    // Give the OS a beat to release file handles before uninstall.
    host.sleep(HANDLE_RELEASE_WAIT);

    match (survival_result, stop_result) {
        (Err(primary), Err(stop_err)) => {
            Err(format!("{primary}; failed stopping PID={pid}: {stop_err}"))
        }
        (Err(primary), Ok(())) => Err(primary),
        (Ok(()), Err(stop_err)) => Err(format!("failed stopping PID={pid}: {stop_err}")),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn invoke_nsis_cleanup<H: SmokeHost>(
    host: &mut H,
    logger: &mut dyn SmokeLogger,
    product_name: &str,
    known_install_location: Option<&Path>,
) -> Result<(), String> {
    let reg = host.read_nsis_uninstall_entry(product_name)?;
    let install_location: Option<PathBuf> =
        known_install_location.map(Path::to_path_buf).or_else(|| {
            reg.as_ref()
                .and_then(|entry| entry.install_location.as_deref())
                .map(strip_wrapping_quotes)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        });

    let location_exists = install_location
        .as_deref()
        .is_some_and(|path| host.path_exists(path));
    if reg.is_none() && !location_exists {
        return Ok(());
    }

    let candidate_from_dir = install_location
        .as_deref()
        .map(|dir| dir.join("uninstall.exe"))
        .filter(|path| host.is_file(path));
    let candidate_from_reg = reg
        .as_ref()
        .and_then(|entry| entry.uninstall_string.as_deref())
        .map(strip_wrapping_quotes)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| host.is_file(path));

    let uninstall_exe = candidate_from_dir.or(candidate_from_reg).ok_or_else(|| {
        format!("unable to locate NSIS uninstaller while cleaning '{product_name}'")
    })?;

    logger.log(&format!(
        "=== NSIS silent uninstall: {} ===",
        uninstall_exe.display()
    ));
    let exit_code = host.run_and_wait(&uninstall_exe, &["/S"])?;
    if exit_code != 0 {
        return Err(format!(
            "NSIS silent uninstall failed with exit code {exit_code}"
        ));
    }

    let deadline = host.now() + UNINSTALL_POLL_TIMEOUT;
    loop {
        let directory_remains = install_location
            .as_deref()
            .is_some_and(|path| host.path_exists(path));
        let registry_remains = host.read_nsis_uninstall_entry(product_name)?.is_some();
        if !directory_remains && !registry_remains {
            break;
        }
        if host.now() >= deadline {
            break;
        }
        host.sleep(UNINSTALL_POLL_INTERVAL);
    }

    if let Some(dir) = install_location.as_deref() {
        if host.path_exists(dir) {
            return Err(format!(
                "install directory still present after uninstall: {}",
                dir.display()
            ));
        }
    }
    if host.read_nsis_uninstall_entry(product_name)?.is_some() {
        return Err(format!(
            "uninstall registry entry still present after uninstall: HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{product_name}"
        ));
    }
    Ok(())
}

fn combine_smoke_errors(primary: Option<String>, cleanup: Option<String>) -> Result<(), String> {
    match (primary, cleanup) {
        (Some(primary_msg), Some(cleanup_msg)) => Err(format!(
            "installer smoke failed: {primary_msg}; cleanup also failed: {cleanup_msg}"
        )),
        (Some(primary_msg), None) => Err(primary_msg),
        (None, Some(cleanup_msg)) => Err(cleanup_msg),
        (None, None) => Ok(()),
    }
}

pub fn run_nsis_smoke<H: SmokeHost>(
    host: &mut H,
    logger: &mut dyn SmokeLogger,
    options: &SmokeOptions,
) -> Result<(), String> {
    assert_product_not_installed(host, &options.product_name)?;

    let mut install_location: Option<PathBuf> = None;
    let primary_result: Result<(), String> = (|| {
        logger.log(&format!(
            "=== NSIS silent install (currentUser): {} ===",
            options.installer_path.display()
        ));
        let install_code = host.run_and_wait(&options.installer_path, &["/S"])?;
        if install_code != 0 {
            return Err(format!(
                "NSIS silent install failed with exit code {install_code}"
            ));
        }

        let reg = host
            .read_nsis_uninstall_entry(&options.product_name)?
            .ok_or_else(|| {
                format!(
                    "expected uninstall registry entry not found after install: HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{}",
                    options.product_name
                )
            })?;

        let raw_location = reg
            .install_location
            .as_deref()
            .map(strip_wrapping_quotes)
            .unwrap_or("");
        let loc_path = PathBuf::from(raw_location);
        if raw_location.is_empty() || !host.is_dir(&loc_path) {
            return Err(format!(
                "InstallLocation missing or not a directory: '{raw_location}'"
            ));
        }
        install_location = Some(loc_path.clone());
        logger.log(&format!("install location: {}", loc_path.display()));

        let main_binary_file_name = reg
            .main_binary_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}.exe", options.main_binary_name));
        let exe_path = loc_path.join(&main_binary_file_name);
        if !host.is_file(&exe_path) {
            return Err(format!(
                "main binary not found at expected path: {}",
                exe_path.display()
            ));
        }

        for (_, target_rel) in REQUIRED_LEGAL_RESOURCES {
            let legal_path = loc_path.join(target_rel);
            if !host.is_file(&legal_path) {
                return Err(format!(
                    "required legal document missing from installation: {}",
                    legal_path.display()
                ));
            }
        }
        logger.log(&format!(
            "legal resources OK ({} files verified)",
            REQUIRED_LEGAL_RESOURCES.len()
        ));

        let versions = host.read_pe_versions(&exe_path)?;
        assert_version_match(&exe_path, &versions, &options.expected_version, logger)?;

        let mcp_exe_path = loc_path.join(format!("{}.exe", options.mcp_binary_name));
        if !host.is_file(&mcp_exe_path) {
            return Err(format!(
                "bundled MCP server binary not found at expected path: {}",
                mcp_exe_path.display()
            ));
        }
        let mcp_versions = host.read_pe_versions(&mcp_exe_path)?;
        assert_version_match(
            &mcp_exe_path,
            &mcp_versions,
            &options.expected_version,
            logger,
        )?;
        assert_mcp_version_cli(
            host,
            logger,
            &mcp_exe_path,
            &options.mcp_binary_name,
            &options.expected_version,
        )?;
        assert_mcp_stdio_initialize(host, logger, &mcp_exe_path, &options.expected_version)?;

        assert_process_launch_and_survival(host, logger, &exe_path)?;
        Ok(())
    })();

    let cleanup_result = invoke_nsis_cleanup(
        host,
        logger,
        &options.product_name,
        install_location.as_deref(),
    );

    combine_smoke_errors(primary_result.err(), cleanup_result.err())?;
    assert_product_not_installed(host, &options.product_name)?;
    logger.log("NSIS installer smoke passed.");
    Ok(())
}

#[cfg(windows)]
mod windows_host {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::path::Path;
    use std::process::{Child, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use pelite::resources::version_info::{VersionInfo, Visit};
    use winreg::enums::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };
    use winreg::{RegKey, HKEY};

    use super::{
        parse_mcp_initialize_response, ArpEntry, CapturedOutput, McpInitializeProbe,
        NsisRegistryEntry, RunningProcess, SmokeHost, HANDLE_RELEASE_WAIT,
    };
    use crate::tool_command;

    const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    const MCP_INIT_TIMEOUT: Duration = Duration::from_secs(10);
    const MCP_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
    const MCP_INITIALIZE_REQUEST: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"clientInfo\":{\"name\":\"xtask-installer-smoke\",\"version\":\"1.0.0\"}}}\n";

    pub struct WindowsSmokeHost {
        started: Instant,
    }

    impl WindowsSmokeHost {
        pub fn new() -> Self {
            Self {
                started: Instant::now(),
            }
        }
    }

    pub struct ChildProcess {
        child: Child,
    }

    impl RunningProcess for ChildProcess {
        fn id(&self) -> u32 {
            self.child.id()
        }

        fn try_wait(&mut self) -> Result<Option<i32>, String> {
            match self.child.try_wait() {
                Ok(Some(status)) => Ok(Some(status.code().unwrap_or(-1))),
                Ok(None) => Ok(None),
                Err(error) => Err(error.to_string()),
            }
        }

        fn kill_and_wait(&mut self, timeout: Duration) -> Result<(), String> {
            if self.child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Ok(());
            }
            if let Err(error) = self.child.kill() {
                if self.child.try_wait().map_err(|e| e.to_string())?.is_some() {
                    return Ok(());
                }
                return Err(format!("kill failed: {error}"));
            }
            let deadline = Instant::now() + timeout;
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => return Ok(()),
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            return Err(format!(
                                "process PID={} did not exit within {}s after kill",
                                self.child.id(),
                                timeout.as_secs()
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(error) => return Err(format!("wait after kill failed: {error}")),
                }
            }
        }
    }

    impl SmokeHost for WindowsSmokeHost {
        type Process = ChildProcess;

        fn read_nsis_uninstall_entry(
            &self,
            product_name: &str,
        ) -> Result<Option<NsisRegistryEntry>, String> {
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let path = format!(r"{UNINSTALL_SUBKEY}\{product_name}");
            let key = match hkcu.open_subkey_with_flags(&path, KEY_READ | KEY_WOW64_64KEY) {
                Ok(key) => key,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(format!("cannot open HKCU\\{path}: {error}"));
                }
            };
            Ok(Some(NsisRegistryEntry {
                install_location: key.get_value::<String, _>("InstallLocation").ok(),
                main_binary_name: key.get_value::<String, _>("MainBinaryName").ok(),
                uninstall_string: key.get_value::<String, _>("UninstallString").ok(),
                display_version: key.get_value::<String, _>("DisplayVersion").ok(),
            }))
        }

        fn list_arp_entries(&self) -> Result<Vec<ArpEntry>, String> {
            let roots: [(&str, HKEY, u32); 4] = [
                ("HKCU64", HKEY_CURRENT_USER, KEY_READ | KEY_WOW64_64KEY),
                ("HKCU32", HKEY_CURRENT_USER, KEY_READ | KEY_WOW64_32KEY),
                ("HKLM64", HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
                ("HKLM32", HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
            ];
            let mut entries = Vec::new();
            for (label, hive, flags) in roots {
                let root = RegKey::predef(hive);
                let Ok(uninstall_root) = root.open_subkey_with_flags(UNINSTALL_SUBKEY, flags)
                else {
                    continue;
                };
                for subkey_name in uninstall_root.enum_keys().flatten() {
                    let Ok(subkey) = uninstall_root.open_subkey_with_flags(&subkey_name, flags)
                    else {
                        continue;
                    };
                    let display_name = subkey.get_value::<String, _>("DisplayName").ok();
                    entries.push(ArpEntry {
                        root: label.to_owned(),
                        subkey: subkey_name,
                        display_name,
                    });
                }
            }
            Ok(entries)
        }

        fn path_exists(&self, path: &Path) -> bool {
            fs::symlink_metadata(path).is_ok()
        }

        fn is_dir(&self, path: &Path) -> bool {
            fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
        }

        fn is_file(&self, path: &Path) -> bool {
            fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        }

        fn run_and_wait(&mut self, program: &Path, args: &[&str]) -> Result<i32, String> {
            let status = tool_command(program)
                .args(args)
                .status()
                .map_err(|error| format!("cannot start {}: {error}", program.display()))?;
            Ok(status.code().unwrap_or(-1))
        }

        fn run_and_capture(
            &mut self,
            program: &Path,
            args: &[&str],
        ) -> Result<CapturedOutput, String> {
            let output = tool_command(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("cannot run {}: {error}", program.display()))?;
            Ok(CapturedOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }

        fn probe_mcp_stdio_initialize(
            &mut self,
            exe_path: &Path,
        ) -> Result<McpInitializeProbe, String> {
            let isolated_data = tempfile::Builder::new()
                .prefix("nomayeah-mcp-smoke-")
                .tempdir()
                .map_err(|error| format!("cannot create isolated MCP smoke data dir: {error}"))?;
            let mut child = tool_command(exe_path)
                .arg("--read-only")
                .env("NOMAYEAH_DATA_DIR", isolated_data.path())
                .env_remove("NOMAYEAH_ALLOWED_DIRS")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    format!("cannot spawn MCP binary ({}): {error}", exe_path.display())
                })?;

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "MCP child process missing piped stdin".to_owned())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "MCP child process missing piped stdout".to_owned())?;

            let (tx, rx) = mpsc::channel::<Result<String, String>>();
            let reader_handle = std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(Err(
                                "MCP stdio server closed stdout before responding to initialize"
                                    .to_owned(),
                            ));
                            break;
                        }
                        Ok(_) => {
                            if !line.trim().is_empty() {
                                let _ = tx.send(Ok(line));
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(format!("error reading MCP stdout: {error}")));
                            break;
                        }
                    }
                }
            });

            let write_result = stdin
                .write_all(MCP_INITIALIZE_REQUEST.as_bytes())
                .and_then(|()| stdin.flush())
                .map_err(|error| format!("failed writing MCP initialize request: {error}"));

            let response_result = match write_result {
                Ok(()) => match rx.recv_timeout(MCP_INIT_TIMEOUT) {
                    Ok(line_result) => line_result,
                    Err(_) => Err(format!(
                        "timed out after {}s waiting for MCP stdio initialize response from {}",
                        MCP_INIT_TIMEOUT.as_secs(),
                        exe_path.display()
                    )),
                },
                Err(error) => Err(error),
            };

            // Close stdin to signal clean EOF so the stdio server exits gracefully.
            drop(stdin);

            let exit_code_result = wait_or_kill_child(&mut child, MCP_EXIT_TIMEOUT);
            let _ = reader_handle.join();
            std::thread::sleep(HANDLE_RELEASE_WAIT);

            let response_line = response_result?;
            let (server_name, server_version, has_tools_capability) =
                parse_mcp_initialize_response(&response_line)?;
            let exit_code = exit_code_result?;

            Ok(McpInitializeProbe {
                server_name,
                server_version,
                has_tools_capability,
                exit_code,
            })
        }

        fn spawn_app(&mut self, exe_path: &Path) -> Result<Self::Process, String> {
            let child = tool_command(exe_path)
                .spawn()
                .map_err(|error| format!("cannot launch {}: {error}", exe_path.display()))?;
            Ok(ChildProcess { child })
        }

        fn read_pe_versions(&self, exe_path: &Path) -> Result<Vec<String>, String> {
            read_pe_version_candidates(exe_path)
        }

        fn now(&self) -> Duration {
            self.started.elapsed()
        }

        fn sleep(&mut self, duration: Duration) {
            std::thread::sleep(duration);
        }
    }

    fn wait_or_kill_child(child: &mut Child, timeout: Duration) -> Result<i32, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "MCP stdio process PID={} did not exit within {}s after stdin EOF",
                            child.id(),
                            timeout.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("cannot inspect MCP stdio child exit: {error}"));
                }
            }
        }
    }

    pub fn read_pe_version_candidates(exe_path: &Path) -> Result<Vec<String>, String> {
        let bytes = fs::read(exe_path)
            .map_err(|error| format!("cannot read PE binary ({}): {error}", exe_path.display()))?;
        let image = pelite::PeFile::from_bytes(&bytes)
            .map_err(|error| format!("cannot parse PE image ({}): {error}", exe_path.display()))?;
        let resources = image.resources().map_err(|error| {
            format!(
                "PE binary has no resource directory ({}): {error}",
                exe_path.display()
            )
        })?;
        let version_info = resources.version_info().map_err(|error| {
            format!(
                "PE binary has no VS_VERSIONINFO ({}): {error}",
                exe_path.display()
            )
        })?;
        Ok(extract_version_candidates(version_info))
    }

    fn extract_version_candidates(version_info: VersionInfo<'_>) -> Vec<String> {
        struct Collector {
            product_versions: Vec<String>,
            file_versions: Vec<String>,
        }
        impl Visit<'_> for Collector {
            fn string(&mut self, key: &[u16], value: &[u16]) {
                let key = String::from_utf16_lossy(key);
                let value = String::from_utf16_lossy(value).trim().to_owned();
                if value.is_empty() {
                    return;
                }
                if key.eq_ignore_ascii_case("ProductVersion") {
                    self.product_versions.push(value);
                } else if key.eq_ignore_ascii_case("FileVersion") {
                    self.file_versions.push(value);
                }
            }
        }

        let mut collector = Collector {
            product_versions: Vec::new(),
            file_versions: Vec::new(),
        };
        version_info.visit(&mut collector);

        let mut candidates = Vec::new();
        for value in collector
            .product_versions
            .into_iter()
            .chain(collector.file_versions)
        {
            if !candidates.contains(&value) {
                candidates.push(value);
            }
        }

        if let Some(fixed) = version_info.fixed() {
            let fixed_product = format!(
                "{}.{}.{}.{}",
                fixed.dwProductVersion.Major,
                fixed.dwProductVersion.Minor,
                fixed.dwProductVersion.Patch,
                fixed.dwProductVersion.Build
            );
            let fixed_file = format!(
                "{}.{}.{}.{}",
                fixed.dwFileVersion.Major,
                fixed.dwFileVersion.Minor,
                fixed.dwFileVersion.Patch,
                fixed.dwFileVersion.Build
            );
            for value in [fixed_product, fixed_file] {
                if !candidates.contains(&value) {
                    candidates.push(value);
                }
            }
        }

        candidates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    #[derive(Default)]
    struct VecLogger {
        lines: Vec<String>,
    }

    impl SmokeLogger for VecLogger {
        fn log(&mut self, line: &str) {
            self.lines.push(line.to_owned());
        }
    }

    struct FakeProcess {
        pid: u32,
        exit_code: Option<i32>,
        killed: bool,
        kill_error: Option<String>,
    }

    impl RunningProcess for FakeProcess {
        fn id(&self) -> u32 {
            self.pid
        }

        fn try_wait(&mut self) -> Result<Option<i32>, String> {
            Ok(self.exit_code)
        }

        fn kill_and_wait(&mut self, _timeout: Duration) -> Result<(), String> {
            self.killed = true;
            if let Some(err) = &self.kill_error {
                return Err(err.clone());
            }
            Ok(())
        }
    }

    struct FakeSmokeHost {
        install_dir: PathBuf,
        installed: bool,
        reg_entry: Option<NsisRegistryEntry>,
        arp_entries: Vec<ArpEntry>,
        existing_dirs: BTreeSet<PathBuf>,
        existing_files: BTreeSet<PathBuf>,
        pe_versions: Vec<String>,
        mcp_pe_versions: Option<Vec<String>>,
        mcp_version_output: CapturedOutput,
        mcp_probe: Result<McpInitializeProbe, String>,
        omit_mcp_binary: bool,
        install_exit_code: i32,
        uninstall_exit_code: i32,
        process_exit_code: Option<i32>,
        omit_legal_file: Option<&'static str>,
        leave_directory_on_uninstall: bool,
        leave_registry_on_uninstall: bool,
        async_uninstall_polls: usize,
        uninstall_polls_remaining: usize,
        clock: Duration,
        calls: Vec<String>,
    }

    impl FakeSmokeHost {
        fn new(root: &Path) -> Self {
            Self {
                install_dir: root.join(DEFAULT_PRODUCT_NAME),
                installed: false,
                reg_entry: None,
                arp_entries: Vec::new(),
                existing_dirs: BTreeSet::new(),
                existing_files: BTreeSet::new(),
                pe_versions: vec!["1.4.1".to_owned(), "1.4.1.0".to_owned()],
                mcp_pe_versions: None,
                mcp_version_output: CapturedOutput {
                    exit_code: 0,
                    stdout: format!("{DEFAULT_MCP_BINARY} 1.4.1\n"),
                    stderr: String::new(),
                },
                mcp_probe: Ok(McpInitializeProbe {
                    server_name: Some("nomayeah".to_owned()),
                    server_version: Some("1.4.1".to_owned()),
                    has_tools_capability: true,
                    exit_code: 0,
                }),
                omit_mcp_binary: false,
                install_exit_code: 0,
                uninstall_exit_code: 0,
                process_exit_code: None,
                omit_legal_file: None,
                leave_directory_on_uninstall: false,
                leave_registry_on_uninstall: false,
                async_uninstall_polls: 0,
                uninstall_polls_remaining: 0,
                clock: Duration::ZERO,
                calls: Vec::new(),
            }
        }

        fn populate_install(&mut self) {
            self.installed = true;
            self.existing_dirs.insert(self.install_dir.clone());
            self.existing_files
                .insert(self.install_dir.join(format!("{DEFAULT_MAIN_BINARY}.exe")));
            if !self.omit_mcp_binary {
                self.existing_files
                    .insert(self.install_dir.join(format!("{DEFAULT_MCP_BINARY}.exe")));
            }
            self.existing_files
                .insert(self.install_dir.join("uninstall.exe"));
            for (_, rel) in REQUIRED_LEGAL_RESOURCES {
                if self.omit_legal_file != Some(rel) {
                    self.existing_files.insert(self.install_dir.join(rel));
                }
            }
            self.reg_entry = Some(NsisRegistryEntry {
                install_location: Some(format!("\"{}\"", self.install_dir.display())),
                main_binary_name: Some(format!("{DEFAULT_MAIN_BINARY}.exe")),
                uninstall_string: Some(format!(
                    "\"{}\"",
                    self.install_dir.join("uninstall.exe").display()
                )),
                display_version: Some("1.4.1".to_owned()),
            });
        }

        fn complete_uninstall_removal(&mut self) {
            self.installed = false;
            if !self.leave_registry_on_uninstall {
                self.reg_entry = None;
            }
            if !self.leave_directory_on_uninstall {
                self.existing_dirs.remove(&self.install_dir);
                self.existing_files
                    .retain(|path| !path.starts_with(&self.install_dir));
            }
        }
    }

    impl SmokeHost for FakeSmokeHost {
        type Process = FakeProcess;

        fn read_nsis_uninstall_entry(
            &self,
            _product_name: &str,
        ) -> Result<Option<NsisRegistryEntry>, String> {
            Ok(self.reg_entry.clone())
        }

        fn list_arp_entries(&self) -> Result<Vec<ArpEntry>, String> {
            Ok(self.arp_entries.clone())
        }

        fn path_exists(&self, path: &Path) -> bool {
            self.existing_dirs.contains(path) || self.existing_files.contains(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.existing_dirs.contains(path)
        }

        fn is_file(&self, path: &Path) -> bool {
            self.existing_files.contains(path)
        }

        fn run_and_wait(&mut self, program: &Path, args: &[&str]) -> Result<i32, String> {
            self.calls
                .push(format!("{} {}", program.display(), args.join(" ")));
            if program
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("uninstall.exe"))
            {
                if self.uninstall_exit_code == 0 {
                    if self.async_uninstall_polls == 0 {
                        self.complete_uninstall_removal();
                    } else {
                        self.uninstall_polls_remaining = self.async_uninstall_polls;
                    }
                }
                return Ok(self.uninstall_exit_code);
            }

            if self.install_exit_code == 0 {
                self.populate_install();
            }
            Ok(self.install_exit_code)
        }

        fn run_and_capture(
            &mut self,
            program: &Path,
            args: &[&str],
        ) -> Result<CapturedOutput, String> {
            self.calls
                .push(format!("capture {} {}", program.display(), args.join(" ")));
            Ok(self.mcp_version_output.clone())
        }

        fn probe_mcp_stdio_initialize(
            &mut self,
            exe_path: &Path,
        ) -> Result<McpInitializeProbe, String> {
            self.calls.push(format!("mcp_probe {}", exe_path.display()));
            self.mcp_probe.clone()
        }

        fn spawn_app(&mut self, exe_path: &Path) -> Result<Self::Process, String> {
            self.calls.push(format!("spawn {}", exe_path.display()));
            Ok(FakeProcess {
                pid: 4242,
                exit_code: self.process_exit_code,
                killed: false,
                kill_error: None,
            })
        }

        fn read_pe_versions(&self, exe_path: &Path) -> Result<Vec<String>, String> {
            let is_mcp = exe_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case(&format!("{DEFAULT_MCP_BINARY}.exe"))
                });
            if is_mcp {
                if let Some(versions) = &self.mcp_pe_versions {
                    return Ok(versions.clone());
                }
            }
            Ok(self.pe_versions.clone())
        }

        fn now(&self) -> Duration {
            self.clock
        }

        fn sleep(&mut self, duration: Duration) {
            self.clock += duration;
            if self.uninstall_polls_remaining > 0 {
                self.uninstall_polls_remaining -= 1;
                if self.uninstall_polls_remaining == 0 {
                    self.complete_uninstall_removal();
                }
            }
        }
    }

    fn sample_options(root: &Path) -> SmokeOptions {
        SmokeOptions {
            installer_path: root.join(format!("{DEFAULT_PRODUCT_NAME}_1.4.1_x64-setup.exe")),
            expected_version: "1.4.1".to_owned(),
            product_name: DEFAULT_PRODUCT_NAME.to_owned(),
            main_binary_name: DEFAULT_MAIN_BINARY.to_owned(),
            mcp_binary_name: DEFAULT_MCP_BINARY.to_owned(),
            log_path: root.join("smoke.log"),
        }
    }

    #[test]
    fn parses_valid_and_invalid_cli_arguments() {
        let parsed = parse_args(&[
            "--type",
            "nsis",
            "--installer",
            "bundle/setup.exe",
            "--expected-version",
            "1.4.1",
            "--log",
            "logs/nsis.log",
        ])
        .unwrap();
        assert_eq!(parsed.expected_version, "1.4.1");
        assert_eq!(parsed.product_name, DEFAULT_PRODUCT_NAME);
        assert_eq!(parsed.main_binary_name, DEFAULT_MAIN_BINARY);
        assert_eq!(parsed.mcp_binary_name, DEFAULT_MCP_BINARY);

        let msi_err = parse_args(&[
            "--type",
            "msi",
            "--installer",
            "bundle/setup.msi",
            "--expected-version",
            "1.4.1",
            "--log",
            "logs/msi.log",
        ])
        .unwrap_err();
        assert!(msi_err.contains("only `nsis` is supported"), "{msi_err}");

        let ver_err = parse_args(&[
            "--type",
            "nsis",
            "--installer",
            "bundle/setup.exe",
            "--expected-version",
            "v1.4.1",
            "--log",
            "logs/nsis.log",
        ])
        .unwrap_err();
        assert!(ver_err.contains("three numeric segments"), "{ver_err}");

        assert!(parse_args(&["--", "--type", "nsis"],).is_err());
    }

    #[test]
    fn ignores_arp_entries_without_display_name() {
        let entries = vec![
            ArpEntry {
                root: "HKCU64".to_owned(),
                subkey: "missing-display-name".to_owned(),
                display_name: None,
            },
            ArpEntry {
                root: "HKLM64".to_owned(),
                subkey: "other".to_owned(),
                display_name: Some("Another Product".to_owned()),
            },
        ];
        assert!(find_arp_entry(&entries, DEFAULT_PRODUCT_NAME).is_none());

        let mut with_match = entries;
        with_match.push(ArpEntry {
            root: "HKLM64".to_owned(),
            subkey: "{11111111-1111-1111-1111-111111111111}".to_owned(),
            display_name: Some(DEFAULT_PRODUCT_NAME.to_owned()),
        });
        assert!(find_arp_entry(&with_match, DEFAULT_PRODUCT_NAME).is_some());
    }

    #[test]
    fn version_match_compares_first_three_segments() {
        let mut logger = VecLogger::default();
        let exe = Path::new("app.exe");

        assert!(assert_version_match(exe, &["1.4.1.0".to_owned()], "1.4.1", &mut logger).is_ok());
        assert!(assert_version_match(
            exe,
            &["2.0.0".to_owned(), "1.4.1.99".to_owned()],
            "1.4.1",
            &mut logger
        )
        .is_ok());
        assert!(assert_version_match(exe, &[], "1.4.1", &mut logger)
            .unwrap_err()
            .contains("no ProductVersion/FileVersion"));
        assert!(
            assert_version_match(exe, &["1.3.0.0".to_owned()], "1.4.1", &mut logger)
                .unwrap_err()
                .contains("version mismatch")
        );
    }

    #[test]
    fn nsis_smoke_passes_with_async_uninstall_polling_and_legal_docs() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.async_uninstall_polls = 3;
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        run_nsis_smoke(&mut host, &mut logger, &options).unwrap();

        assert!(!host.installed);
        assert!(host.reg_entry.is_none());
        let expected_legal_line = format!(
            "legal resources OK ({} files verified)",
            REQUIRED_LEGAL_RESOURCES.len()
        );
        assert!(logger
            .lines
            .iter()
            .any(|line| line.contains(&expected_legal_line)));
        assert!(logger
            .lines
            .iter()
            .any(|line| line.contains("mcp binary --version OK")));
        assert!(logger
            .lines
            .iter()
            .any(|line| line.contains("mcp stdio initialize OK")));
        assert!(logger
            .lines
            .iter()
            .any(|line| line.contains("NSIS installer smoke passed.")));
    }

    #[test]
    fn nsis_smoke_cleans_up_when_mcp_binary_or_stdio_probe_fails() {
        let temp = TempDir::new().unwrap();
        let options = sample_options(temp.path());

        let mut missing_host = FakeSmokeHost::new(temp.path());
        missing_host.omit_mcp_binary = true;
        let mut logger = VecLogger::default();
        let err = run_nsis_smoke(&mut missing_host, &mut logger, &options).unwrap_err();
        assert!(err.contains("bundled MCP server binary not found"), "{err}");
        assert!(!missing_host.installed);

        let mut bad_cli_host = FakeSmokeHost::new(temp.path());
        bad_cli_host.mcp_version_output.stdout = format!("{DEFAULT_MCP_BINARY} 1.3.0\n");
        let err = run_nsis_smoke(&mut bad_cli_host, &mut logger, &options).unwrap_err();
        assert!(err.contains("MCP `--version` mismatch"), "{err}");
        assert!(!bad_cli_host.installed);

        let mut bad_stdio_host = FakeSmokeHost::new(temp.path());
        bad_stdio_host.mcp_probe = Ok(McpInitializeProbe {
            server_name: Some("nomayeah".to_owned()),
            server_version: Some("1.4.1".to_owned()),
            has_tools_capability: false,
            exit_code: 0,
        });
        let err = run_nsis_smoke(&mut bad_stdio_host, &mut logger, &options).unwrap_err();
        assert!(err.contains("capabilities.tools"), "{err}");
        assert!(!bad_stdio_host.installed);
    }

    #[test]
    fn parses_mcp_initialize_json_rpc_responses() {
        let ok_line = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"nomayeah","version":"1.4.1"}}}"#;
        let (name, version, has_tools) = parse_mcp_initialize_response(ok_line).unwrap();
        assert_eq!(name.as_deref(), Some("nomayeah"));
        assert_eq!(version.as_deref(), Some("1.4.1"));
        assert!(has_tools);

        let err_line = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"bad"}}"#;
        assert!(parse_mcp_initialize_response(err_line)
            .unwrap_err()
            .contains("JSON-RPC error"));
        assert!(parse_mcp_initialize_response("not json").is_err());
    }

    #[test]
    fn nsis_smoke_cleans_up_when_version_verification_fails() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.pe_versions = vec!["1.3.0.0".to_owned()];
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(err.contains("version mismatch"), "{err}");
        assert!(!host.installed, "failed smoke must uninstall the product");
        assert!(
            host.calls
                .iter()
                .any(|call| call.contains("uninstall.exe /S")),
            "cleanup should invoke uninstall.exe /S: {:?}",
            host.calls
        );
    }

    #[test]
    fn nsis_smoke_cleans_up_when_legal_document_is_missing() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.omit_legal_file = Some("legal/licenses/GNU-LGPL-2.0.txt");
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(err.contains("required legal document missing"), "{err}");
        assert!(!host.installed);
        assert!(host
            .calls
            .iter()
            .any(|call| call.contains("uninstall.exe /S")));
    }

    #[test]
    fn nsis_smoke_cleans_up_when_process_exits_early() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.process_exit_code = Some(1);
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(err.contains("process exited within 6s"), "{err}");
        assert!(!host.installed);
    }

    #[test]
    fn nsis_smoke_rejects_leftover_install_directory_after_uninstall() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.leave_directory_on_uninstall = true;
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(
            err.contains("install directory still present after uninstall"),
            "{err}"
        );
    }

    #[test]
    fn nsis_smoke_rejects_leftover_registry_entry_after_uninstall() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.leave_registry_on_uninstall = true;
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(
            err.contains("uninstall registry entry still present after uninstall"),
            "{err}"
        );
    }

    #[test]
    fn nsis_smoke_refuses_to_overwrite_existing_installations() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.populate_install();
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let nsis_err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(
            nsis_err.contains("existing NSIS installation"),
            "{nsis_err}"
        );
        assert!(
            host.calls.is_empty(),
            "existing NSIS installation must never be modified"
        );

        let mut arp_host = FakeSmokeHost::new(temp.path());
        arp_host.arp_entries.push(ArpEntry {
            root: "HKLM64".to_owned(),
            subkey: "{11111111-1111-1111-1111-111111111111}".to_owned(),
            display_name: Some(DEFAULT_PRODUCT_NAME.to_owned()),
        });
        let arp_err = run_nsis_smoke(&mut arp_host, &mut logger, &options).unwrap_err();
        assert!(
            arp_err.contains("existing installation in Add/Remove Programs"),
            "{arp_err}"
        );
        assert!(arp_host.calls.is_empty());
    }

    #[test]
    fn nsis_smoke_combines_primary_and_cleanup_errors() {
        let temp = TempDir::new().unwrap();
        let mut host = FakeSmokeHost::new(temp.path());
        host.pe_versions = vec!["0.9.0".to_owned()];
        host.leave_directory_on_uninstall = true;
        let mut logger = VecLogger::default();
        let options = sample_options(temp.path());

        let err = run_nsis_smoke(&mut host, &mut logger, &options).unwrap_err();
        assert!(err.contains("version mismatch"), "{err}");
        assert!(err.contains("cleanup also failed"), "{err}");
        assert!(err.contains("install directory still present"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn pelite_reads_real_windows_pe_versions_and_rejects_non_pe() {
        let temp = TempDir::new().unwrap();
        let garbage = temp.path().join("not-a-pe.exe");
        fs::write(&garbage, b"not a PE file").unwrap();
        assert!(windows_host::read_pe_version_candidates(&garbage).is_err());

        let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
        if cmd_exe.is_file() {
            let versions = windows_host::read_pe_version_candidates(cmd_exe).unwrap();
            assert!(
                !versions.is_empty(),
                "cmd.exe should expose embedded version info"
            );
            assert!(
                versions
                    .iter()
                    .any(|version| first_three_segments(version).is_some()),
                "unexpected version strings from cmd.exe: {versions:?}"
            );
        }
    }
}
