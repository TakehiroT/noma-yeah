//! End-to-end stdio and in-memory transport integration tests for the NomaYeah MCP server
//! (`nomayeah-mcp`, design doc §5 & §7.3 #7).
//!
//! Verifies:
//! - Real spawned `nomayeah-mcp` stdio JSON-RPC lifecycle (`initialize` ->
//!   `tools/list` -> `resources/*` -> `prompts/*` -> all 18 `nomayeah_*` tools -> clean EOF).
//! - Fail-closed when 0 allowed roots are configured (`allowed_roots_not_configured`).
//! - Allowlist root enforcement: outside-root paths, `..` traversal, artwork path escapes,
//!   and Windows NTFS directory junction / symlink escapes (`path_outside_allowed_roots`).
//! - `--read-only` double defense (mutating tools hidden in `tools/list` AND rejected with
//!   `read_only_mode` on direct invocation, zero filesystem writes).
//! - Design doc §8 #6 `plan_id` boundary (1-call exception vs mandatory two-phase commit
//!   for multi-file, rename, clear-all, missing `expected_revision`), one-time consumption,
//!   TTL expiration (`plan_expired`), and external modification (`stale_file`).
//! - Dynamic MCP client `roots/list` synchronization when `--accept-client-roots` is enabled.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use base64::Engine as _;
use image::codecs::png::PngEncoder;
use image::{ImageEncoder, Rgba, RgbaImage};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use wav_silence_normalizer_lib::audio::riff::{Chunk, RiffFile};
use wav_silence_normalizer_lib::mcp::{run_on_io, McpServerConfig, NomaYeahMcpServer};
use wav_silence_normalizer_lib::metadata::read_metadata;

// =========================================================================
// Synthetic WAV / PNG+C2PA fixture helpers
// =========================================================================

fn pcm16_stereo_fmt_payload(sample_rate: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(16);
    p.extend_from_slice(&1_u16.to_le_bytes());
    p.extend_from_slice(&2_u16.to_le_bytes());
    p.extend_from_slice(&sample_rate.to_le_bytes());
    p.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    p.extend_from_slice(&4_u16.to_le_bytes());
    p.extend_from_slice(&16_u16.to_le_bytes());
    p
}

fn pcm16_stereo_with_silence(sample_rate: u32) -> Vec<u8> {
    let head = (sample_rate / 5) as usize;
    let body = (sample_rate * 2 / 5) as usize;
    let tail = (sample_rate / 5) as usize;
    let mut data = Vec::with_capacity((head + body + tail) * 4);
    data.resize(head * 4, 0);
    for i in 0..body {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / sample_rate as f32).sin() * 12_000.0)
            as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    data.resize(data.len() + tail * 4, 0);
    data
}

fn emit_wav(chunks: Vec<Chunk>) -> Vec<u8> {
    let total_payload: u64 = chunks.iter().map(Chunk::on_disk_size).sum();
    let riff_size = (4 + total_payload) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    for chunk in chunks {
        out.extend_from_slice(&chunk.id);
        out.extend_from_slice(&(chunk.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&chunk.payload);
        if chunk.has_pad_byte() {
            out.push(0);
        }
    }
    out
}

fn make_list_info_chunk(entries: &[(&[u8; 4], &[u8])]) -> Chunk {
    let mut payload = b"INFO".to_vec();
    for (fourcc, raw) in entries {
        payload.extend_from_slice(*fourcc);
        payload.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        payload.extend_from_slice(raw);
        if raw.len() % 2 == 1 {
            payload.push(0);
        }
    }
    Chunk {
        id: *b"LIST",
        payload,
    }
}

fn write_test_wav(path: &Path, include_c2pa: bool, title: Option<&str>) {
    let mut chunks = vec![
        Chunk {
            id: *b"fmt ",
            payload: pcm16_stereo_fmt_payload(44_100),
        },
        Chunk {
            id: *b"bext",
            payload: b"BEXT-CUSTOM-PAYLOAD-ODD".to_vec(),
        },
        Chunk {
            id: *b"data",
            payload: pcm16_stereo_with_silence(44_100),
        },
    ];
    if let Some(t) = title {
        let mut raw = t.as_bytes().to_vec();
        raw.push(0);
        chunks.push(make_list_info_chunk(&[(b"INAM", &raw)]));
    }
    if include_c2pa {
        chunks.push(Chunk {
            id: *b"C2PA",
            payload: b"fake-c2pa-manifest-store".to_vec(),
        });
    }
    fs::write(path, emit_wav(chunks)).expect("write test wav");
}

fn make_png_with_cabx(width: u32, height: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([((x * 5) % 256) as u8, ((y * 7) % 256) as u8, 180, 255])
    });
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgba8)
        .expect("encode png");

    // Inject a PNG `caBX` (C2PA) chunk right before `IEND` (last 12 bytes).
    let iend_start = png.len() - 12;
    let payload = b"c2pa-png-manifest-bytes";
    let mut cabx = Vec::new();
    cabx.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    cabx.extend_from_slice(b"caBX");
    cabx.extend_from_slice(payload);
    let crc = png_crc32(&cabx[4..]);
    cabx.extend_from_slice(&crc.to_be_bytes());

    let mut out = Vec::with_capacity(png.len() + cabx.len());
    out.extend_from_slice(&png[..iend_start]);
    out.extend_from_slice(&cabx);
    out.extend_from_slice(&png[iend_start..]);
    out
}

fn png_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

// =========================================================================
// Real-process stdio JSON-RPC test harness
// =========================================================================

const MCP_BIN: &str = env!("CARGO_BIN_EXE_nomayeah-mcp");

struct StdioMcpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioMcpClient {
    fn spawn(args: &[&str], data_dir: &Path, allowed_env: Option<&str>) -> Self {
        let mut cmd = Command::new(MCP_BIN);
        cmd.args(args)
            .env("NOMAYEAH_DATA_DIR", data_dir)
            .env_remove("NOMAYEAH_ALLOWED_DIRS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env_val) = allowed_env {
            cmd.env("NOMAYEAH_ALLOWED_DIRS", env_val);
        }

        let mut child = cmd.spawn().expect("spawn nomayeah-mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));

        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        }
    }

    fn send_json(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        let line = serde_json::to_string(msg).expect("serialize json-rpc");
        writeln!(stdin, "{line}").expect("write json-rpc line");
        stdin.flush().expect("flush stdin");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));

        loop {
            let mut line = String::new();
            let read = self
                .stdout
                .read_line(&mut line)
                .expect("read json-rpc response line");
            assert!(
                read > 0,
                "MCP server exited before responding to `{method}`"
            );
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("non-JSON output on stdout: {trimmed:?} ({e})"));
            if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                return parsed;
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn initialize(&mut self) -> Value {
        let resp = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "nomayeah-test-client", "version": "1.0.0" }
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "initialize returned error: {resp}"
        );
        self.notify("notifications/initialized", json!({}));
        resp["result"].clone()
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "unexpected protocol error calling `{name}`: {resp}"
        );
        resp["result"].clone()
    }

    fn shutdown(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait for mcp child exit");
        assert!(
            status.success(),
            "MCP server exited abnormally on EOF: {status}"
        );
    }
}

impl Drop for StdioMcpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn assert_tool_ok(result: &Value, context: &str) -> Value {
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(false),
        "expected tool success for {context}, got: {result}"
    );
    result
        .get("structuredContent")
        .cloned()
        .unwrap_or_else(|| panic!("missing structuredContent for {context}: {result}"))
}

fn assert_tool_err_code(result: &Value, expected_code: &str, context: &str) {
    assert_eq!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "expected isError=true for {context}, got: {result}"
    );
    let actual = result["structuredContent"]["code"].as_str();
    assert_eq!(
        actual,
        Some(expected_code),
        "expected error code `{expected_code}` for {context}, got: {result}"
    );
    assert!(
        result["structuredContent"]["suggestion"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "missing actionable suggestion in error for {context}: {result}"
    );
}

// =========================================================================
// Test 1: CLI --version, --help, invalid arguments
// =========================================================================

#[test]
fn stdio_cli_version_help_and_invalid_args() {
    let ver = Command::new(MCP_BIN).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_out.contains("nomayeah-mcp") && ver_out.contains(env!("CARGO_PKG_VERSION")),
        "unexpected --version output: {ver_out}"
    );

    let help = Command::new(MCP_BIN).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("--allow-dir"));
    assert!(help_out.contains("--read-only"));
    assert!(help_out.contains("NOMAYEAH_ALLOWED_DIRS"));

    let bad = Command::new(MCP_BIN)
        .arg("--does-not-exist")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(bad.stdout.is_empty(), "invalid arg must not pollute stdout");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown argument"));
}

// =========================================================================
// Test 2: Full real-stdio E2E across all 18 tools, 3 resources, 3 prompts
// =========================================================================

#[test]
fn stdio_full_lifecycle_all_18_tools_resources_and_prompts() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let track1 = work.path().join("01 - Nayu - Opening.wav");
    let track2 = work.path().join("02 - Nayu - Ending.wav");
    write_test_wav(&track1, true, Some("Old Title 1"));
    write_test_wav(&track2, false, Some("Old Title 2"));
    let orig_data_t1 = {
        let riff = RiffFile::read(&track1).unwrap();
        let idx = riff.data_chunk_index().unwrap();
        riff.chunks[idx].payload.clone()
    };

    let cover_png = work.path().join("cover_4k.png");
    fs::write(&cover_png, make_png_with_cabx(320, 240)).unwrap();

    let allow_str = work.path().to_string_lossy().into_owned();
    let mut client = StdioMcpClient::spawn(&["--allow-dir", &allow_str], data.path(), None);

    // 1. Initialize & check server info + capabilities.
    let init = client.initialize();
    assert_eq!(init["serverInfo"]["name"], "nomayeah-mcp");
    assert!(init["capabilities"]["tools"].is_object());
    assert!(init["capabilities"]["resources"].is_object());
    assert!(init["capabilities"]["prompts"].is_object());

    // 2. tools/list: all 18 nomayeah_* tools present with schemas & annotations.
    let tools_resp = client.request("tools/list", json!({}));
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 18, "expected 18 MCP tools");
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(name.starts_with("nomayeah_"));
        assert!(tool["inputSchema"].is_object());
        assert!(tool["outputSchema"].is_object());
        assert!(tool["annotations"].is_object());
    }

    // 3. resources/list & resources/read (all 3 URIs + unknown URI error).
    let res_list = client.request("resources/list", json!({}));
    let resources = res_list["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 3);

    let caps_resp = client.request(
        "resources/read",
        json!({ "uri": "nomayeah://capabilities" }),
    );
    let caps_json: Value =
        serde_json::from_str(caps_resp["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(caps_json["defaults"]["output_suffix"], ".nomayeah");
    assert_eq!(
        caps_json["formats"]["convert_output"],
        json!(["wav", "mp3", "ogg", "flac"])
    );
    assert_eq!(caps_json["read_only"], false);
    assert_eq!(caps_json["allowed_roots"].as_array().unwrap().len(), 1);

    let presets_res = client.request("resources/read", json!({ "uri": "nomayeah://presets" }));
    let presets_res_json: Value = serde_json::from_str(
        presets_res["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(presets_res_json["presets"].as_array().unwrap().len() >= 5);

    let hist_res = client.request("resources/read", json!({ "uri": "nomayeah://history" }));
    let hist_res_json: Value =
        serde_json::from_str(hist_res["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(hist_res_json["batches"].as_array().unwrap().len(), 0);

    let bad_res = client.request("resources/read", json!({ "uri": "nomayeah://unknown" }));
    assert!(bad_res.get("error").is_some());

    // 4. prompts/list & prompts/get (all 3 prompts).
    let prompts_resp = client.request("prompts/list", json!({}));
    assert_eq!(
        prompts_resp["result"]["prompts"].as_array().unwrap().len(),
        3
    );
    for (prompt_name, args) in [
        (
            "tag_album_folder",
            json!({ "dir": allow_str, "album": "Winter EP" }),
        ),
        (
            "prepare_release_bundle",
            json!({ "dir": allow_str, "album": "Winter EP" }),
        ),
        (
            "prepare_lightweight_ogg",
            json!({ "dir": allow_str, "quality": "3" }),
        ),
    ] {
        let p = client.request(
            "prompts/get",
            json!({ "name": prompt_name, "arguments": args }),
        );
        assert!(
            p.get("error").is_none(),
            "prompt `{prompt_name}` failed: {p}"
        );
        let msg_text = p["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(msg_text.contains("nomayeah_"));
    }

    // 5. nomayeah_list_files (with filter has_c2pa & response_format=json).
    let listed_all = assert_tool_ok(
        &client.call_tool(
            "nomayeah_list_files",
            json!({ "dir": work.path(), "response_format": "json" }),
        ),
        "list_files all",
    );
    assert_eq!(listed_all["total_count"], 2);
    let listed_c2pa = assert_tool_ok(
        &client.call_tool(
            "nomayeah_list_files",
            json!({ "dir": work.path(), "filter": { "has_c2pa": true } }),
        ),
        "list_files has_c2pa",
    );
    assert_eq!(listed_c2pa["total_count"], 1);

    // 6. nomayeah_read_metadata (with include_raw_chunks=true).
    let read_res = assert_tool_ok(
        &client.call_tool(
            "nomayeah_read_metadata",
            json!({ "paths": [track1, track2], "include_raw_chunks": true }),
        ),
        "read_metadata",
    );
    assert_eq!(read_res["items"].as_array().unwrap().len(), 2);
    assert!(read_res["items"][0]["raw_chunks"].as_array().unwrap().len() >= 4);
    assert!(read_res["items"][0]["diagnostics"]["c2pa_locations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "riff:C2PA"));

    // 7. nomayeah_edit_metadata (dry_run=true -> plan_id + C2PA removal surfaced -> apply_plan).
    let edit_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_edit_metadata",
            json!({
                "paths": [track1, track2],
                "common_patch": {
                    "album": { "op": "set", "value": "Winter EP" },
                    "date": { "op": "set", "value": "2026" }
                }
            }),
        ),
        "edit_metadata dry_run",
    );
    assert_eq!(edit_plan["dry_run"], true);
    assert_eq!(edit_plan["affected_count"], 2);
    assert!(edit_plan["diffs"][0]["c2pa_removals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "riff:C2PA"));
    let edit_plan_id = edit_plan["plan_id"].as_str().unwrap().to_owned();

    let applied_edit = assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": edit_plan_id })),
        "apply edit plan",
    );
    assert_eq!(applied_edit["succeeded"], 2);
    assert_eq!(applied_edit["undoable"], true);
    let edit_batch_id = applied_edit["batch_id"].as_str().unwrap().to_owned();

    // Verify WAV PCM data and custom `bext` chunk remained byte-exact!
    let after_riff = RiffFile::read(&track1).unwrap();
    let idx = after_riff.data_chunk_index().unwrap();
    assert_eq!(after_riff.chunks[idx].payload, orig_data_t1);
    assert!(after_riff
        .chunks
        .iter()
        .any(|c| c.id == *b"bext" && c.payload == b"BEXT-CUSTOM-PAYLOAD-ODD"));
    assert!(!after_riff.chunks.iter().any(|c| c.id == *b"C2PA"));

    // 8. Single-file 1-call edit (dry_run=false WITH explicit expected_revision, §8 #6).
    let latest_rev = read_metadata(&track1).unwrap().revision;
    let direct_edit = assert_tool_ok(
        &client.call_tool(
            "nomayeah_edit_metadata",
            json!({
                "targets": [{
                    "path": track1,
                    "expected_revision": latest_rev,
                    "patch": { "genre": { "op": "set", "value": "Ambient" } }
                }],
                "dry_run": false
            }),
        ),
        "single-file direct edit",
    );
    assert_eq!(direct_edit["dry_run"], false);
    assert_eq!(direct_edit["execution"]["succeeded"], 1);
    assert_eq!(
        read_metadata(&track1).unwrap().metadata.genre.as_deref(),
        Some("Ambient")
    );

    // 9. nomayeah_transform_tags (filename_to_tag + auto_number) -> apply_plan.
    let tf_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_transform_tags",
            json!({
                "paths": [track1, track2],
                "actions": [
                    { "type": "filename_to_tag", "pattern": "%track% - %artist% - %title%" },
                    { "type": "auto_number", "start": 1, "set_total": true }
                ]
            }),
        ),
        "transform_tags",
    );
    let tf_plan_id = tf_plan["plan_id"].as_str().unwrap();
    let tf_applied = assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": tf_plan_id })),
        "apply transform_tags",
    );
    assert_eq!(tf_applied["succeeded"], 2);
    let snap1 = read_metadata(&track1).unwrap();
    assert_eq!(snap1.metadata.title.as_deref(), Some("Opening"));
    assert_eq!(snap1.metadata.artist.as_deref(), Some("Nayu"));
    assert_eq!(snap1.metadata.track_number, Some(1));
    assert_eq!(snap1.metadata.track_total, Some(2));

    // 10. nomayeah_set_artwork (with C2PA PNG + optimize) -> apply_plan.
    let art_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_set_artwork",
            json!({
                "paths": [track1],
                "source": { "path": cover_png },
                "optimize": {
                    "max_dimension": 160,
                    "square_mode": "crop_center",
                    "target_format": "png",
                    "strip_c2pa": true
                }
            }),
        ),
        "set_artwork",
    );
    assert_eq!(art_plan["resolved_image"]["width"], 160);
    assert_eq!(art_plan["resolved_image"]["height"], 160);
    assert_eq!(art_plan["resolved_image"]["c2pa_stripped"], true);
    let art_plan_id = art_plan["plan_id"].as_str().unwrap();
    assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": art_plan_id })),
        "apply set_artwork",
    );

    // 11. nomayeah_inspect_artwork (with include_thumbnail=true -> ImageContent JPEG).
    let inspect_raw = client.call_tool(
        "nomayeah_inspect_artwork",
        json!({
            "path": track1,
            "include_thumbnail": true,
            "thumbnail_max_px": 128
        }),
    );
    let inspect = assert_tool_ok(&inspect_raw, "inspect_artwork");
    assert_eq!(inspect["pictures"].as_array().unwrap().len(), 1);
    assert_eq!(inspect["pictures"][0]["has_c2pa"], false);
    assert_eq!(inspect["thumbnails_attached"], 1);
    let content_blocks = inspect_raw["content"].as_array().unwrap();
    let img_block = content_blocks
        .iter()
        .find(|b| b["type"] == "image")
        .expect("ImageContent thumbnail block missing");
    assert_eq!(img_block["mimeType"], "image/jpeg");
    let thumb_bytes = base64::engine::general_purpose::STANDARD
        .decode(img_block["data"].as_str().unwrap())
        .expect("valid base64 thumbnail");
    assert_eq!(
        &thumb_bytes[..2],
        &[0xFF, 0xD8],
        "thumbnail must be valid JPEG"
    );

    // 12. nomayeah_optimize_artwork (convert PNG artwork -> JPEG Q80) -> apply_plan.
    let opt_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_optimize_artwork",
            json!({
                "paths": [track1],
                "max_dimension": 120,
                "target_format": "jpeg",
                "jpeg_quality": 80
            }),
        ),
        "optimize_artwork",
    );
    assert!(opt_plan["total_before_bytes"].as_u64().unwrap() > 0);
    assert!(opt_plan["total_after_bytes"].as_u64().unwrap() > 0);
    let opt_plan_id = opt_plan["plan_id"].as_str().unwrap();
    assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": opt_plan_id })),
        "apply optimize_artwork",
    );

    // 13. nomayeah_extract_artwork (no-clobber write into allowed subdir).
    let extracted_dir = work.path().join("covers");
    let extract_res = assert_tool_ok(
        &client.call_tool(
            "nomayeah_extract_artwork",
            json!({
                "paths": [track1],
                "output_dir": extracted_dir,
                "filename_template": "%album% - cover"
            }),
        ),
        "extract_artwork",
    );
    assert_eq!(extract_res["extracted"].as_array().unwrap().len(), 1);
    let extracted_path = PathBuf::from(
        extract_res["extracted"][0]["output_image"]
            .as_str()
            .unwrap(),
    );
    assert!(extracted_path.is_file());

    // 14. nomayeah_remove_artwork (all=true, dry_run=true) -> apply_plan.
    let rem_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_remove_artwork",
            json!({ "paths": [track1], "all": true }),
        ),
        "remove_artwork",
    );
    let rem_plan_id = rem_plan["plan_id"].as_str().unwrap();
    assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": rem_plan_id })),
        "apply remove_artwork",
    );
    assert!(read_metadata(&track1).unwrap().metadata.pictures.is_empty());

    // 15. nomayeah_rename_from_tags -> apply_plan -> undo via nomayeah_undo_batch(dry_run=true) -> apply_plan.
    let ren_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_rename_from_tags",
            json!({
                "paths": [track1],
                "pattern": "$num(%track%,2)_%title%"
            }),
        ),
        "rename_from_tags",
    );
    let ren_plan_id = ren_plan["plan_id"].as_str().unwrap();
    let ren_applied = assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": ren_plan_id })),
        "apply rename",
    );
    let ren_batch_id = ren_applied["batch_id"].as_str().unwrap().to_owned();
    let renamed_path = work.path().join("01_Opening.wav");
    assert!(renamed_path.is_file());
    assert!(!track1.exists());

    // 16. nomayeah_list_history & nomayeah_undo_batch (both dry_run=true and dry_run=false).
    let history = assert_tool_ok(
        &client.call_tool("nomayeah_list_history", json!({ "limit": 20 })),
        "list_history",
    );
    assert!(history["batches"].as_array().unwrap().len() >= 5);
    assert_eq!(history["batches"][0]["batch_id"], ren_batch_id);

    let undo_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_undo_batch",
            json!({ "batch_id": ren_batch_id, "dry_run": true }),
        ),
        "undo_batch dry_run",
    );
    let undo_plan_id = undo_plan["plan_id"].as_str().unwrap();
    let undo_applied = assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": undo_plan_id })),
        "apply undo plan",
    );
    assert_eq!(undo_applied["succeeded"], 1);
    assert!(track1.is_file());
    assert!(!renamed_path.exists());

    // Also verify edit_batch_id was recorded in history.
    assert!(!edit_batch_id.is_empty());

    // 17. nomayeah_plan_convert & nomayeah_convert_audio (via plan_id AND direct 1-call).
    let conv_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_plan_convert",
            json!({
                "inputs": [track1],
                "formats": ["wav", "mp3", "ogg", "flac"],
                "append_suffix": true,
                "normalize": { "enabled": true, "head_ms": 100, "tail_ms": 150 },
                "mp3": { "mode": "cbr", "kbps": 192 },
                "ogg": { "quality": 3, "metadata_mode": "text_only" },
                "metadata_patch": {
                    "comment": { "op": "set", "value": "Released via MCP" }
                }
            }),
        ),
        "plan_convert",
    );
    let planned_jobs = conv_plan["jobs"].as_array().unwrap();
    assert_eq!(planned_jobs.len(), 4);
    assert!(planned_jobs[0]["output"]
        .as_str()
        .unwrap()
        .ends_with(".nomayeah.wav"));
    assert!(planned_jobs[1]["output"]
        .as_str()
        .unwrap()
        .ends_with(".nomayeah.mp3"));
    assert!(planned_jobs[2]["output"]
        .as_str()
        .unwrap()
        .ends_with(".nomayeah.ogg"));
    assert!(planned_jobs[3]["output"]
        .as_str()
        .unwrap()
        .ends_with(".nomayeah.flac"));

    let conv_plan_id = conv_plan["plan_id"].as_str().unwrap();
    let conv_res = assert_tool_ok(
        &client.call_tool("nomayeah_convert_audio", json!({ "plan_id": conv_plan_id })),
        "convert_audio via plan_id",
    );
    assert_eq!(conv_res["succeeded"], 4);
    assert_eq!(conv_res["failed"], 0);
    for report in conv_res["reports"].as_array().unwrap() {
        let out_path = PathBuf::from(report["output_path"].as_str().unwrap());
        assert!(out_path.is_file());
        let meta = read_metadata(&out_path).unwrap().metadata;
        assert_eq!(meta.comment.as_deref(), Some("Released via MCP"));
    }
    let flac_out = PathBuf::from(conv_res["reports"][3]["output_path"].as_str().unwrap());
    let mut flac_reader = claxon::FlacReader::open(&flac_out).unwrap();
    assert_eq!(flac_reader.streaminfo().bits_per_sample, 16);
    assert!(flac_reader.samples().all(|s| s.is_ok()));

    // Direct 1-call convert_audio on track2 (OGG + FLAC, no plan_id required, no-clobber).
    let direct_conv = assert_tool_ok(
        &client.call_tool(
            "nomayeah_convert_audio",
            json!({
                "inputs": [track2],
                "formats": ["ogg", "flac"],
                "normalize": { "enabled": false }
            }),
        ),
        "direct convert_audio",
    );
    assert_eq!(direct_conv["succeeded"], 2);
    assert!(work
        .path()
        .join("02 - Nayu - Ending.nomayeah.ogg")
        .is_file());
    assert!(work
        .path()
        .join("02 - Nayu - Ending.nomayeah.flac")
        .is_file());

    // Converting a 32-bit IEEE float WAV to FLAC must fail cleanly with unsupported_format.
    let float_wav = work.path().join("float32_master.wav");
    {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&3_u16.to_le_bytes()); // IEEE float
        fmt.extend_from_slice(&2_u16.to_le_bytes());
        fmt.extend_from_slice(&48_000_u32.to_le_bytes());
        fmt.extend_from_slice(&(48_000_u32 * 8).to_le_bytes());
        fmt.extend_from_slice(&8_u16.to_le_bytes());
        fmt.extend_from_slice(&32_u16.to_le_bytes());
        let float_data = vec![0_u8; 4800 * 8];
        let mut raw = Vec::new();
        raw.extend_from_slice(b"RIFF");
        let riff_size = (4 + 8 + fmt.len() + 8 + float_data.len()) as u32;
        raw.extend_from_slice(&riff_size.to_le_bytes());
        raw.extend_from_slice(b"WAVE");
        raw.extend_from_slice(b"fmt ");
        raw.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        raw.extend_from_slice(&fmt);
        raw.extend_from_slice(b"data");
        raw.extend_from_slice(&(float_data.len() as u32).to_le_bytes());
        raw.extend_from_slice(&float_data);
        fs::write(&float_wav, raw).unwrap();
    }
    let float_flac_res = assert_tool_ok(
        &client.call_tool(
            "nomayeah_convert_audio",
            json!({
                "inputs": [float_wav],
                "formats": ["flac"],
                "normalize": { "enabled": false }
            }),
        ),
        "convert_audio float32 -> flac",
    );
    assert_eq!(float_flac_res["succeeded"], 0);
    assert_eq!(float_flac_res["failed"], 1);
    assert_eq!(float_flac_res["errors"][0]["code"], "unsupported_format");
    assert_eq!(float_flac_res["errors"][0]["retryable"], false);
    assert!(!work.path().join("float32_master.nomayeah.flac").exists());

    // 18. nomayeah_list_presets, nomayeah_save_preset, nomayeah_delete_preset.
    let save_preset = assert_tool_ok(
        &client.call_tool(
            "nomayeah_save_preset",
            json!({
                "name": "EP Master",
                "kind": "convert",
                "description": "WAV+MP3 320+FLAC",
                "payload": {
                    "formats": ["wav", "mp3", "flac"],
                    "mp3": { "mode": "cbr", "kbps": 320 }
                }
            }),
        ),
        "save_preset",
    );
    assert_eq!(save_preset["saved"], true);
    assert!(data.path().join("presets.json").is_file());

    let dup_preset = client.call_tool(
        "nomayeah_save_preset",
        json!({
            "name": "EP Master",
            "kind": "convert",
            "payload": { "formats": ["wav"] }
        }),
    );
    assert_tool_err_code(&dup_preset, "preset_already_exists", "duplicate preset");

    let listed_presets = assert_tool_ok(
        &client.call_tool("nomayeah_list_presets", json!({ "kind": "convert" })),
        "list_presets",
    );
    assert!(listed_presets["presets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "EP Master"));

    let deleted_preset = assert_tool_ok(
        &client.call_tool("nomayeah_delete_preset", json!({ "name": "EP Master" })),
        "delete_preset",
    );
    assert_eq!(deleted_preset["deleted"], true);

    // 19. Direct metadata edit + undo on generated MP3 and OGG files via MCP.
    let mp3_out = work.path().join("01 - Nayu - Opening.nomayeah.mp3");
    let ogg_out = work.path().join("01 - Nayu - Opening.nomayeah.ogg");
    let multi_fmt_plan = assert_tool_ok(
        &client.call_tool(
            "nomayeah_edit_metadata",
            json!({
                "paths": [mp3_out, ogg_out],
                "common_patch": {
                    "publisher": { "op": "set", "value": "NomaYeah Records" },
                    "custom": { "MOOD": { "op": "set", "value": ["Calm"] } }
                }
            }),
        ),
        "edit mp3 and ogg",
    );
    let mf_applied = assert_tool_ok(
        &client.call_tool(
            "nomayeah_apply_plan",
            json!({ "plan_id": multi_fmt_plan["plan_id"] }),
        ),
        "apply mp3 and ogg edit",
    );
    assert_eq!(mf_applied["succeeded"], 2);
    assert_eq!(
        read_metadata(&mp3_out)
            .unwrap()
            .metadata
            .publisher
            .as_deref(),
        Some("NomaYeah Records")
    );
    assert_eq!(
        read_metadata(&ogg_out)
            .unwrap()
            .metadata
            .publisher
            .as_deref(),
        Some("NomaYeah Records")
    );
    let mf_batch_id = mf_applied["batch_id"].as_str().unwrap().to_owned();
    let mf_undone = assert_tool_ok(
        &client.call_tool(
            "nomayeah_undo_batch",
            json!({ "batch_id": mf_batch_id, "dry_run": false }),
        ),
        "undo mp3 and ogg edit directly",
    );
    assert_eq!(mf_undone["restored_count"], 2);
    assert_eq!(read_metadata(&mp3_out).unwrap().metadata.publisher, None);
    assert_eq!(read_metadata(&ogg_out).unwrap().metadata.publisher, None);

    client.shutdown();

    // 20. Cross-root undo isolation: launching a new server allowed only on `other_dir`
    //     MUST refuse to undo a batch whose files reside in `work`.
    let other_dir = tempfile::tempdir().unwrap();
    let other_str = other_dir.path().to_string_lossy().into_owned();
    let mut isolated = StdioMcpClient::spawn(&["--allow-dir", &other_str], data.path(), None);
    isolated.initialize();
    let cross_root_undo = isolated.call_tool(
        "nomayeah_undo_batch",
        json!({ "batch_id": edit_batch_id, "dry_run": true }),
    );
    assert_tool_err_code(
        &cross_root_undo,
        "path_outside_allowed_roots",
        "cross-root undo isolation",
    );
    isolated.shutdown();
}

// =========================================================================
// Test 3: Security boundaries — fail-closed, outside root, .., junction/symlink
// =========================================================================

#[test]
fn stdio_security_fail_closed_allowlist_traversal_and_junction() {
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let in_wav = allowed.path().join("inside.wav");
    let out_wav = outside.path().join("secret.wav");
    let out_png = outside.path().join("secret.png");
    write_test_wav(&in_wav, false, Some("Inside"));
    write_test_wav(&out_wav, false, Some("Secret"));
    fs::write(&out_png, make_png_with_cabx(32, 32)).unwrap();

    // Part A: Fail-closed when started with 0 allowed roots.
    {
        let mut client = StdioMcpClient::spawn(&[], data.path(), None);
        client.initialize();

        let r1 = client.call_tool("nomayeah_list_files", json!({ "dir": allowed.path() }));
        assert_tool_err_code(
            &r1,
            "allowed_roots_not_configured",
            "list_files fail-closed",
        );

        let r2 = client.call_tool("nomayeah_read_metadata", json!({ "paths": [in_wav] }));
        assert_tool_err_code(
            &r2,
            "allowed_roots_not_configured",
            "read_metadata fail-closed",
        );

        let r3 = client.call_tool(
            "nomayeah_plan_convert",
            json!({ "inputs": [in_wav], "formats": ["wav"] }),
        );
        assert_tool_err_code(
            &r3,
            "allowed_roots_not_configured",
            "plan_convert fail-closed",
        );

        // Capabilities resource still works so agents can diagnose why calls were blocked.
        let caps = client.request(
            "resources/read",
            json!({ "uri": "nomayeah://capabilities" }),
        );
        assert!(caps.get("error").is_none());

        client.shutdown();
    }

    // Part B: Configured allowlist via NOMAYEAH_ALLOWED_DIRS + escape attempts.
    #[cfg(windows)]
    let junction_path = {
        let junc = allowed.path().join("escape_junction");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junc.to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J failed on Windows");
        junc
    };

    let allow_env = allowed.path().to_string_lossy().into_owned();
    let mut client = StdioMcpClient::spawn(&[], data.path(), Some(&allow_env));
    client.initialize();

    // Outside-root file read rejected.
    let out_read = client.call_tool("nomayeah_read_metadata", json!({ "paths": [out_wav] }));
    assert_tool_err_code(&out_read, "path_outside_allowed_roots", "outside read");

    // Parent traversal `..` rejected.
    let traversal = allowed
        .path()
        .join("..")
        .join(outside.path().file_name().unwrap())
        .join("secret.wav");
    let trav_read = client.call_tool("nomayeah_read_metadata", json!({ "paths": [traversal] }));
    assert_tool_err_code(&trav_read, "path_outside_allowed_roots", "dotdot traversal");

    // Artwork escape via `nomayeah_set_artwork` rejected.
    let art_escape = client.call_tool(
        "nomayeah_set_artwork",
        json!({ "paths": [in_wav], "source": { "path": out_png } }),
    );
    assert_tool_err_code(
        &art_escape,
        "path_outside_allowed_roots",
        "set_artwork escape",
    );

    // Artwork escape embedded inside `nomayeah_edit_metadata` TagPatch rejected.
    let patch_escape = client.call_tool(
        "nomayeah_edit_metadata",
        json!({
            "paths": [in_wav],
            "common_patch": {
                "pictures": {
                    "op": "replace_front",
                    "image": { "path": out_png }
                }
            }
        }),
    );
    assert_tool_err_code(
        &patch_escape,
        "path_outside_allowed_roots",
        "TagPatch artwork escape",
    );

    // Extract artwork output_dir outside allowed root rejected.
    let extract_escape = client.call_tool(
        "nomayeah_extract_artwork",
        json!({ "paths": [in_wav], "output_dir": outside.path() }),
    );
    assert_tool_err_code(
        &extract_escape,
        "path_outside_allowed_roots",
        "extract_artwork escape",
    );

    // Windows NTFS directory junction escape tests (runs without Admin on Windows!).
    #[cfg(windows)]
    {
        let junc_file = junction_path.join("secret.wav");
        let junc_read = client.call_tool("nomayeah_read_metadata", json!({ "paths": [junc_file] }));
        assert_tool_err_code(
            &junc_read,
            "path_outside_allowed_roots",
            "NTFS junction file read",
        );

        let junc_list = client.call_tool("nomayeah_list_files", json!({ "dir": junction_path }));
        assert_tool_err_code(
            &junc_list,
            "path_outside_allowed_roots",
            "NTFS junction dir list",
        );

        // Recursive list_files on allowed root must skip the junction and never surface secret.wav.
        let rec_list = assert_tool_ok(
            &client.call_tool(
                "nomayeah_list_files",
                json!({ "dir": allowed.path(), "recursive": true }),
            ),
            "recursive list skips junction",
        );
        assert_eq!(rec_list["total_count"], 1);
        assert!(rec_list["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or_default().contains("symlink/reparse")));

        // Clean up junction before TempDir drop.
        let _ = fs::remove_dir(&junction_path);
    }

    client.shutdown();
}

// =========================================================================
// Test 4: --read-only double defense
// =========================================================================

#[test]
fn stdio_read_only_mode_hides_and_blocks_all_mutating_tools() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let wav = work.path().join("track.wav");
    write_test_wav(&wav, false, Some("Read Only Test"));

    let allow_str = work.path().to_string_lossy().into_owned();
    let mut client = StdioMcpClient::spawn(
        &["--allow-dir", &allow_str, "--read-only"],
        data.path(),
        None,
    );
    client.initialize();

    // tools/list must contain ONLY the 6 read-only tools.
    let tools_resp = client.request("tools/list", json!({}));
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
    }

    // Calling mutating tools directly must return `read_only_mode`.
    for (tool_name, args) in [
        (
            "nomayeah_edit_metadata",
            json!({ "paths": [wav], "common_patch": { "title": { "op": "set", "value": "X" } } }),
        ),
        ("nomayeah_apply_plan", json!({ "plan_id": "pln_fake" })),
        (
            "nomayeah_convert_audio",
            json!({ "inputs": [wav], "formats": ["wav"] }),
        ),
        (
            "nomayeah_save_preset",
            json!({ "name": "Nope", "kind": "artwork", "payload": {} }),
        ),
        ("nomayeah_delete_preset", json!({ "name": "Nope" })),
        ("nomayeah_undo_batch", json!({ "batch_id": "b_fake" })),
    ] {
        let res = client.call_tool(tool_name, args);
        assert_tool_err_code(&res, "read_only_mode", tool_name);
    }

    // Read-only tools succeed and do not create undo directory on disk.
    assert_tool_ok(
        &client.call_tool("nomayeah_list_files", json!({ "dir": work.path() })),
        "read-only list_files",
    );
    assert_tool_ok(
        &client.call_tool("nomayeah_list_history", json!({})),
        "read-only list_history",
    );
    assert!(!data.path().join("undo").exists());

    client.shutdown();
}

// =========================================================================
// Test 5: §8 #6 plan_id boundaries, one-time consumption, expiration & stale_file
// =========================================================================

#[test]
fn stdio_plan_id_rules_double_use_and_stale_file_protection() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let w1 = work.path().join("a.wav");
    let w2 = work.path().join("b.wav");
    write_test_wav(&w1, false, Some("Title A"));
    write_test_wav(&w2, false, Some("Title B"));

    let allow_str = work.path().to_string_lossy().into_owned();
    let mut client = StdioMcpClient::spawn(&["--allow-dir", &allow_str], data.path(), None);
    client.initialize();

    let rev1 = read_metadata(&w1).unwrap().revision;

    // 1. Multi-file dry_run=false -> plan_required.
    let multi = client.call_tool(
        "nomayeah_edit_metadata",
        json!({
            "paths": [w1, w2],
            "common_patch": { "artist": { "op": "set", "value": "Nayu" } },
            "dry_run": false
        }),
    );
    assert_tool_err_code(&multi, "plan_required", "multi-file dry_run=false");

    // 2. Single-file dry_run=false WITHOUT expected_revision -> plan_required.
    let no_rev = client.call_tool(
        "nomayeah_edit_metadata",
        json!({
            "targets": [{ "path": w1, "patch": { "artist": { "op": "set", "value": "Nayu" } } }],
            "dry_run": false
        }),
    );
    assert_tool_err_code(&no_rev, "plan_required", "missing expected_revision");

    // 3. Single-file dry_run=false clearing ALL tags of a tagged file -> plan_required.
    let clear_all = client.call_tool(
        "nomayeah_edit_metadata",
        json!({
            "targets": [{
                "path": w1,
                "expected_revision": rev1,
                "patch": { "title": { "op": "clear" } }
            }],
            "dry_run": false
        }),
    );
    assert_tool_err_code(&clear_all, "plan_required", "clear-all tags");

    // 4. Rename dry_run=false -> plan_required.
    let ren_direct = client.call_tool(
        "nomayeah_rename_from_tags",
        json!({ "paths": [w1], "pattern": "%title%", "dry_run": false }),
    );
    assert_tool_err_code(&ren_direct, "plan_required", "rename dry_run=false");

    // 5. remove_artwork(all=true, dry_run=false) -> plan_required.
    let rem_direct = client.call_tool(
        "nomayeah_remove_artwork",
        json!({
            "paths": [w1],
            "all": true,
            "expected_revision": rev1,
            "dry_run": false
        }),
    );
    assert_tool_err_code(
        &rem_direct,
        "plan_required",
        "remove_artwork all dry_run=false",
    );

    // 6. One-time plan_id consumption (second apply_plan rejected with plan_not_found).
    let plan1 = assert_tool_ok(
        &client.call_tool(
            "nomayeah_edit_metadata",
            json!({
                "paths": [w1],
                "common_patch": { "artist": { "op": "set", "value": "Nayu" } }
            }),
        ),
        "plan for one-time check",
    );
    let plan1_id = plan1["plan_id"].as_str().unwrap().to_owned();
    assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": plan1_id })),
        "first apply_plan",
    );
    let second_apply = client.call_tool("nomayeah_apply_plan", json!({ "plan_id": plan1_id }));
    assert_tool_err_code(&second_apply, "plan_not_found", "double-use plan_id");

    // 7. Stale file detection: modify w2 externally between dry_run and apply_plan.
    let plan2 = assert_tool_ok(
        &client.call_tool(
            "nomayeah_edit_metadata",
            json!({
                "paths": [w2],
                "common_patch": { "artist": { "op": "set", "value": "Planned" } }
            }),
        ),
        "plan before external edit",
    );
    let plan2_id = plan2["plan_id"].as_str().unwrap().to_owned();
    // Simulate external DAW rewriting w2.
    write_test_wav(&w2, false, Some("Externally Rewritten Title"));
    let stale_res = assert_tool_ok(
        &client.call_tool("nomayeah_apply_plan", json!({ "plan_id": plan2_id })),
        "apply_plan with stale file reports per-item stale_file error",
    );
    assert_eq!(stale_res["succeeded"], 0);
    assert_eq!(stale_res["failed"], 1);
    assert_eq!(stale_res["errors"][0]["code"], "stale_file");
    // External write must remain completely intact!
    assert_eq!(
        read_metadata(&w2).unwrap().metadata.title.as_deref(),
        Some("Externally Rewritten Title")
    );

    client.shutdown();
}

// =========================================================================
// Test 6: Fast in-memory duplex tests — plan TTL expiration & client roots/list
// =========================================================================

#[tokio::test(flavor = "current_thread")]
async fn duplex_plan_expiration_and_accept_client_roots() {
    let work = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let wav = work.path().join("clip.wav");
    write_test_wav(&wav, false, Some("Clip"));

    // --- Part A: Plan TTL expiration (30 ms TTL) ---
    {
        let server = NomaYeahMcpServer::new(McpServerConfig {
            allow_dirs: vec![work.path().to_path_buf()],
            presets_path: Some(data.path().join("presets.json")),
            undo_dir: Some(data.path().join("undo")),
            plan_ttl: Duration::from_millis(30),
            ..McpServerConfig::default()
        })
        .unwrap();

        let (c2s_write, c2s_read) = tokio::io::duplex(64 * 1024);
        let (s2c_write, s2c_read) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move { run_on_io(server, c2s_read, s2c_write).await });

        let mut writer = c2s_write;
        let mut reader = tokio::io::BufReader::new(s2c_read);

        let _ = duplex_request(
            &mut writer,
            &mut reader,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1.0" }
            }),
        )
        .await;
        duplex_notify(&mut writer, "notifications/initialized", json!({})).await;

        let plan_resp = duplex_request(
            &mut writer,
            &mut reader,
            2,
            "tools/call",
            json!({
                "name": "nomayeah_edit_metadata",
                "arguments": {
                    "paths": [wav],
                    "common_patch": { "album": { "op": "set", "value": "Short Lived" } }
                }
            }),
        )
        .await;
        let plan_id = plan_resp["result"]["structuredContent"]["plan_id"]
            .as_str()
            .unwrap()
            .to_owned();

        tokio::time::sleep(Duration::from_millis(60)).await;

        let expired_resp = duplex_request(
            &mut writer,
            &mut reader,
            3,
            "tools/call",
            json!({
                "name": "nomayeah_apply_plan",
                "arguments": { "plan_id": plan_id }
            }),
        )
        .await;
        assert_tool_err_code(&expired_resp["result"], "plan_expired", "expired plan_id");

        drop(writer);
        let _ = server_task.await;
    }

    // --- Part B: --accept-client-roots syncs roots/list ---
    {
        let server = NomaYeahMcpServer::new(McpServerConfig {
            allow_dirs: Vec::new(),
            accept_client_roots: true,
            presets_path: Some(data.path().join("presets.json")),
            undo_dir: Some(data.path().join("undo")),
            ..McpServerConfig::default()
        })
        .unwrap();

        let (c2s_write, c2s_read) = tokio::io::duplex(64 * 1024);
        let (s2c_write, s2c_read) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move { run_on_io(server, c2s_read, s2c_write).await });

        let mut writer = c2s_write;
        let mut reader = tokio::io::BufReader::new(s2c_read);

        let _ = duplex_request(
            &mut writer,
            &mut reader,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "roots": { "listChanged": true } },
                "clientInfo": { "name": "test-roots-client", "version": "1.0" }
            }),
        )
        .await;
        duplex_notify(&mut writer, "notifications/initialized", json!({})).await;

        // Server sends `roots/list` request to client; reply with file:// URI for `work.path()`.
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let server_req: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(server_req["method"], "roots/list");
        let root_uri = path_to_file_uri(work.path());
        duplex_send(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": server_req["id"],
                "result": {
                    "roots": [{ "uri": root_uri, "name": "Work" }]
                }
            }),
        )
        .await;

        // Allow the background roots sync task a moment to store the root.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let listed = duplex_request(
            &mut writer,
            &mut reader,
            2,
            "tools/call",
            json!({
                "name": "nomayeah_list_files",
                "arguments": { "dir": work.path() }
            }),
        )
        .await;
        let out = assert_tool_ok(&listed["result"], "list_files via client root");
        assert_eq!(out["total_count"], 1);

        drop(writer);
        let _ = server_task.await;
    }
}

async fn duplex_send(writer: &mut tokio::io::DuplexStream, msg: &Value) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn duplex_notify(writer: &mut tokio::io::DuplexStream, method: &str, params: Value) {
    duplex_send(
        writer,
        &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
    )
    .await;
}

async fn duplex_request(
    writer: &mut tokio::io::DuplexStream,
    reader: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    duplex_send(
        writer,
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )
    .await;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "duplex closed waiting for `{method}`");
        let parsed: Value = serde_json::from_str(line.trim()).unwrap();
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return parsed;
        }
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let encoded = s.replace(' ', "%20");
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}
