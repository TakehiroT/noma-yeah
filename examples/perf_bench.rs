//! Reproducible performance benchmark & output-parity verification harness for NomaYeah.
//!
//! Run in release mode:
//! ```text
//! cargo run --release --example perf_bench
//! ```
//! Optional filter substring (runs only benchmarks whose name contains the arg):
//! ```text
//! cargo run --release --example perf_bench -- convert/
//! ```
//!
//! Cross-commit output parity verification (same harness on baseline & target):
//! ```text
//! # 1. Copy `examples/perf_bench.rs` into a temporary worktree of the baseline commit
//! #    (e.g., `git worktree add ../nomayeah-base 4acc748`), then capture baseline digests:
//! cargo run --release --example perf_bench -- --save-digests baseline-digests.tsv
//!
//! # 2. On the target branch, verify every output digest (including decoded full-channel
//! #    OGG PCM SHA-256) against the saved baseline; exits non-zero on any mismatch:
//! cargo run --release --example perf_bench -- --verify-digests baseline-digests.tsv
//! ```
//!
//! Generates deterministic synthetic WAV fixtures in a temporary directory,
//! benchmarks audio DSP, single-file conversions, multi-format worker batches,
//! output planning, large-queue session reducers, and headless egui frame times,
//! then prints SHA-256 digests (and decoded full-channel PCM / metadata invariants)
//! so before/after runs can verify bit-for-bit behavioral invariance.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::io::{BufWriter, Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::vec2;
use egui_kittest::kittest::Queryable as _;
use egui_kittest::Harness;
use id3::frame::{ExtendedText, Picture, PictureType};
use id3::{Tag as Id3Tag, TagLike as _, Version as Id3Version};
use image::{ImageBuffer, Rgb};
use sha2::{Digest, Sha256};
use vorbis_rs::VorbisDecoder;
use wav_silence_normalizer_lib::audio::fade::apply_fade_out;
use wav_silence_normalizer_lib::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
use wav_silence_normalizer_lib::audio::normalize::{
    normalize_file, FadeOutConfig, NormalizeConfig,
};
use wav_silence_normalizer_lib::audio::riff::{Chunk, FmtInfo, RiffFile};
use wav_silence_normalizer_lib::audio::silence::{detect_boundaries, SilenceConfig};
use wav_silence_normalizer_lib::metadata::artwork::{
    encode_rgba_to_png, picture_slot_from_embedded,
};
use wav_silence_normalizer_lib::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FieldPatch, FileMetadataSnapshot,
    FileRevision, OggMetadataMode, PictureKind, TagPatch, TrackMetadata,
};
use wav_silence_normalizer_lib::metadata::read_metadata;
use wav_silence_normalizer_lib::pipeline::convert::{
    convert, ConvertJob, OggQuality, OutputFormat, OutputMetadataOptions,
};
use wav_silence_normalizer_lib::pipeline::plan::plan_outputs;
use wav_silence_normalizer_lib::pipeline::OutputFormatKind;
use wav_silence_normalizer_lib::selection::WavItem;
use wav_silence_normalizer_lib::session::metadata::{
    MetadataCommand, MetadataFilter, MetadataInput, MetadataSession, MetadataWorkerEvent,
    SortColumn,
};
use wav_silence_normalizer_lib::session::worker::Worker;
use wav_silence_normalizer_lib::session::{
    Command, EditScope, FormatSet, Input, Phase, Session, Settings, WorkerEvent,
};
use wav_silence_normalizer_lib::ui::App;

struct BenchResult {
    name: String,
    iters: usize,
    median_ms: f64,
    min_ms: f64,
    mean_ms: f64,
}

fn summarize_samples(name: &str, iters: usize, mut samples: Vec<f64>) -> BenchResult {
    samples.sort_by(|a, b| a.total_cmp(b));
    let min_ms = samples[0];
    let median_ms = if samples.len() % 2 == 1 {
        samples[samples.len() / 2]
    } else {
        (samples[samples.len() / 2 - 1] + samples[samples.len() / 2]) * 0.5
    };
    let mean_ms = samples.iter().sum::<f64>() / samples.len() as f64;
    BenchResult {
        name: name.to_owned(),
        iters,
        median_ms,
        min_ms,
        mean_ms,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchError {
    code: u8,
    message: String,
}

impl BenchError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }

    fn failed(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }
}

fn try_measure<F>(
    name: &str,
    warmup: usize,
    iters: usize,
    mut f: F,
) -> Result<BenchResult, BenchError>
where
    F: FnMut() -> Result<(), BenchError>,
{
    for _ in 0..warmup {
        f()?;
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        f()?;
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok(summarize_samples(name, iters, samples))
}

fn try_measure_with_setup<T, Setup, Run, Verify>(
    name: &str,
    warmup: usize,
    iters: usize,
    mut setup: Setup,
    mut run: Run,
    mut verify: Verify,
) -> Result<BenchResult, BenchError>
where
    Setup: FnMut() -> Result<T, BenchError>,
    Run: FnMut(&mut T) -> Result<(), BenchError>,
    Verify: FnMut(&T) -> Result<(), BenchError>,
{
    for _ in 0..warmup {
        let mut state = setup()?;
        run(&mut state)?;
        verify(&state)?;
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let mut state = setup()?;
        let start = Instant::now();
        run(&mut state)?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        verify(&state)?;
        drop(state);
        samples.push(elapsed_ms);
    }
    Ok(summarize_samples(name, iters, samples))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    filter: Option<String>,
    save_digests: Option<PathBuf>,
    verify_digests: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Help,
    Run(CliOptions),
}

const CLI_USAGE: &str = "Usage: perf_bench [FILTER] [--save-digests PATH] [--verify-digests PATH]";
const BATCH1_BENCH_NAME: &str = "batch/worker_1track_4formats_48k16_30s";

fn parse_cli_args_from<I, S>(args: I) -> Result<CliAction, BenchError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let mut filter = None;
    let mut save_digests = None;
    let mut verify_digests = None;
    while let Some(arg) = iter.next() {
        let arg = arg.as_ref();
        match arg {
            "--save-digests" => {
                let path = iter.next().ok_or_else(|| {
                    BenchError::usage("error: --save-digests requires a file path")
                })?;
                save_digests = Some(PathBuf::from(path.as_ref()));
            }
            "--verify-digests" => {
                let path = iter.next().ok_or_else(|| {
                    BenchError::usage("error: --verify-digests requires a file path")
                })?;
                verify_digests = Some(PathBuf::from(path.as_ref()));
            }
            "--help" | "-h" => return Ok(CliAction::Help),
            other if other.starts_with('-') => {
                return Err(BenchError::usage(format!(
                    "error: unknown option '{other}'"
                )));
            }
            other => {
                if filter.is_some() {
                    return Err(BenchError::usage(format!(
                        "error: unexpected extra positional argument '{other}'"
                    )));
                }
                filter = Some(other.to_owned());
            }
        }
    }
    Ok(CliAction::Run(CliOptions {
        filter,
        save_digests,
        verify_digests,
    }))
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let lexical = normalize_lexical_path(path);
    let mut tail = Vec::new();
    let mut cur = lexical.as_path();
    while let Some(name) = cur.file_name() {
        let Some(parent) = cur.parent() else {
            break;
        };
        tail.push(name.to_os_string());
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    lexical
}

fn windows_ordinal_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '/' {
            out.push('\\');
            continue;
        }
        // Match Windows NTFS 1-to-1 `$UpCase` semantics for fallback comparisons when neither
        // file can be opened: fold single-char ASCII->ASCII or non-ASCII->non-ASCII uppercase
        // without cross-script folds such as Kelvin sign `K` (U+212A) -> `K` or `ſ` -> `S`,
        // and without 1-to-2 expansions such as `ß` -> `SS`.
        let mut upper = ch.to_uppercase();
        if let (Some(u), None) = (upper.next(), upper.next()) {
            if ch.is_ascii() == u.is_ascii() {
                out.push(u);
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn path_identity_key(path: &Path) -> String {
    let resolved = canonicalize_best_effort(path);
    let text = resolved.to_string_lossy();
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
    if cfg!(windows) {
        windows_ordinal_key(stripped)
    } else {
        stripped.to_owned()
    }
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    match (
        same_file::Handle::from_path(a),
        same_file::Handle::from_path(b),
    ) {
        // Both paths resolve on disk: trust the OS volume/file-ID comparison directly.
        (Ok(ha), Ok(hb)) => ha == hb,
        // Exactly one path resolves on disk and the other does not exist: if the missing path
        // aliased the existing file (case-insensitivity, `..`, link, short name), the OS would
        // have opened it above.
        (Ok(_), Err(err)) | (Err(err), Ok(_)) if err.kind() == std::io::ErrorKind::NotFound => {
            false
        }
        // Neither file exists yet (or an access/non-NotFound error prevented opening): fall back
        // to canonicalized path comparison with NTFS-safe casing.
        _ => path_identity_key(a) == path_identity_key(b),
    }
}

fn validate_cli_options(cli: &CliOptions) -> Result<(), BenchError> {
    if let (Some(save_path), Some(verify_path)) =
        (cli.save_digests.as_deref(), cli.verify_digests.as_deref())
    {
        if paths_refer_to_same_file(save_path, verify_path) {
            return Err(BenchError::usage(format!(
                "error: --save-digests ({}) and --verify-digests ({}) refer to the same file; refusing to overwrite baseline",
                save_path.display(),
                verify_path.display()
            )));
        }
    }
    Ok(())
}

/// Maps a digest key back to the benchmark name matched by `should_run`.
///
/// Single-file conversion cases emit their own benchmark name (`convert/*`),
/// whereas `batch/worker_1track_4formats_48k16_30s` emits per-format keys
/// (`batch1/wav`, `batch1/mp3`, `batch1/ogg`, `batch1/flac`).
fn digest_key_benchmark_name(key: &str) -> &str {
    if key.starts_with("batch1/") {
        BATCH1_BENCH_NAME
    } else {
        key
    }
}

fn digest_key_in_filter(key: &str, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(f) => digest_key_benchmark_name(key).contains(f),
    }
}

fn save_digests_tsv(path: &Path, digests: &[(String, String)]) -> Result<(), BenchError> {
    if digests.is_empty() {
        return Err(BenchError::usage(format!(
            "error: refusing to save empty digest set to {}",
            path.display()
        )));
    }
    let mut out = String::new();
    for (k, v) in digests {
        out.push_str(k);
        out.push('\t');
        out.push_str(v);
        out.push('\n');
    }
    std::fs::write(path, out).map_err(|err| {
        BenchError::usage(format!(
            "error: failed to write digests to {}: {err}",
            path.display()
        ))
    })?;
    println!();
    println!(
        "Saved {} output digests to {}",
        digests.len(),
        path.display()
    );
    Ok(())
}

fn verify_digests_tsv(
    path: &Path,
    digests: &[(String, String)],
    filter: Option<&str>,
) -> Result<(), BenchError> {
    let raw = std::fs::read_to_string(path).map_err(|err| {
        BenchError::usage(format!(
            "error: failed to read baseline digests {}: {err}",
            path.display()
        ))
    })?;
    let mut expected = BTreeMap::new();
    for (line_no, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('\t') else {
            return Err(BenchError::usage(format!(
                "error: malformed baseline digest at {}:{}: expected 'key<TAB>digest'",
                path.display(),
                line_no + 1
            )));
        };
        if k.is_empty() {
            return Err(BenchError::usage(format!(
                "error: empty digest key at {}:{}",
                path.display(),
                line_no + 1
            )));
        }
        if expected.insert(k.to_owned(), v.to_owned()).is_some() {
            return Err(BenchError::usage(format!(
                "error: duplicate baseline digest key `{k}` at {}:{}",
                path.display(),
                line_no + 1
            )));
        }
    }

    let expected_in_scope: BTreeMap<String, String> = expected
        .into_iter()
        .filter(|(k, _)| digest_key_in_filter(k, filter))
        .collect();

    let mut actual = BTreeMap::new();
    for (k, v) in digests {
        if actual.insert(k.clone(), v.clone()).is_some() {
            return Err(BenchError::failed(format!(
                "error: duplicate actual digest key `{k}` produced by current run"
            )));
        }
    }

    if actual.is_empty() && expected_in_scope.is_empty() {
        return Err(BenchError::failed(format!(
            "error: no output digests were produced or expected for --verify-digests {}",
            path.display()
        )));
    }

    let mut matched = 0_usize;
    let mut mismatched = 0_usize;
    let mut unexpected = 0_usize;
    let mut missing = 0_usize;
    for (k, v) in &actual {
        match expected_in_scope.get(k) {
            Some(exp) if exp == v => {
                matched += 1;
            }
            Some(exp) => {
                mismatched += 1;
                eprintln!("DIGEST MISMATCH for `{k}`:\n  expected: {exp}\n  actual:   {v}");
            }
            None => {
                unexpected += 1;
                eprintln!("UNEXPECTED DIGEST key `{k}` not present in baseline");
            }
        }
    }
    for k in expected_in_scope.keys() {
        if !actual.contains_key(k) {
            missing += 1;
            eprintln!("MISSING DIGEST key `{k}` from current run");
        }
    }

    let total_expected = expected_in_scope.len();
    println!();
    if mismatched == 0 && unexpected == 0 && missing == 0 {
        println!(
            "Output digest verification PASSED ({matched} / {total_expected} matched against {})",
            path.display()
        );
        Ok(())
    } else {
        Err(BenchError::failed(format!(
            "Output digest verification FAILED ({matched} / {total_expected} matched; {mismatched} mismatched, {missing} missing, {unexpected} unexpected against {})",
            path.display()
        )))
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, BenchError> {
    let bytes = std::fs::read(path).map_err(|err| {
        BenchError::failed(format!(
            "failed to read output {} for sha256: {err}",
            path.display()
        ))
    })?;
    Ok(sha256_bytes(&bytes))
}

/// Deterministic 512x512 textured PNG (~250-400 KB) approximating real cover artwork.
fn generate_cover_png(dim: u32) -> Vec<u8> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(dim, dim, |x, y| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let noise = ((state >> 56) as u8) & 0x3F;
        let r = ((x * 255 / dim.max(1)) as u8).wrapping_add(noise);
        let g = ((y * 255 / dim.max(1)) as u8).wrapping_add(noise >> 1);
        let b = (((x ^ y) * 3) as u8).wrapping_add(noise);
        Rgb([r, g, b])
    });
    let rgba = image::DynamicImage::ImageRgb8(img).to_rgba8();
    encode_rgba_to_png(dim, dim, &rgba.into_raw()).expect("encode deterministic PNG")
}

/// Build an ID3v2.4 tag payload with text fields, custom TXXX, and embedded PNG artwork.
fn build_id3_payload(title: &str, cover_png: &[u8]) -> Vec<u8> {
    let mut tag = Id3Tag::new();
    tag.set_title(title);
    tag.set_artist("NomaYeah Benchmark Artist");
    tag.set_album("Benchmark Master Collection");
    tag.set_album_artist("NomaYeah Ensemble");
    tag.set_genre("Electronic");
    tag.set_track(3);
    tag.set_total_tracks(12);
    tag.add_frame(ExtendedText {
        description: "MOOD".to_owned(),
        value: "Focused".to_owned(),
    });
    if !cover_png.is_empty() {
        tag.add_frame(Picture {
            mime_type: "image/png".to_owned(),
            picture_type: PictureType::CoverFront,
            description: "Cover".to_owned(),
            data: cover_png.to_vec(),
        });
    }
    let mut out = Vec::new();
    tag.write_to(&mut out, Id3Version::Id3v24)
        .expect("serialize ID3v2.4");
    out
}

fn build_list_info_payload(title: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"INFO");
    for (id, value) in [
        (*b"INAM", title),
        (*b"IART", "NomaYeah Benchmark Artist"),
        (*b"IPRD", "Benchmark Master Collection"),
        (*b"ICMT", "Deterministic RIFF preservation test"),
    ] {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        payload.extend_from_slice(&id);
        payload.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        payload.extend_from_slice(&bytes);
        if bytes.len() % 2 == 1 {
            payload.push(0);
        }
    }
    payload
}

fn build_fmt_payload(sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&FmtInfo::TAG_PCM.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf
}

/// Generate stereo integer PCM bytes with leading/trailing silence and rich multi-harmonic body.
fn generate_pcm_bytes(
    sample_rate: u32,
    bits_per_sample: u16,
    total_secs: usize,
    lead_silence_ms: usize,
    tail_silence_ms: usize,
    all_silent: bool,
) -> Vec<u8> {
    let total_frames = sample_rate as usize * total_secs;
    let lead_frames = sample_rate as usize * lead_silence_ms / 1000;
    let tail_frames = sample_rate as usize * tail_silence_ms / 1000;
    let body_end = total_frames.saturating_sub(tail_frames);
    let bytes_per_sample = usize::from(bits_per_sample / 8);
    let mut pcm = Vec::with_capacity(total_frames * 2 * bytes_per_sample);

    if all_silent {
        pcm.resize(total_frames * 2 * bytes_per_sample, 0);
        return pcm;
    }

    let sr = f64::from(sample_rate);
    for frame in 0..total_frames {
        let (l_f, r_f) = if frame < lead_frames || frame >= body_end {
            (0.0_f64, 0.0_f64)
        } else {
            let t = frame as f64 / sr;
            let env = 0.55 + 0.35 * (t * 2.1).sin();
            let l = env
                * (0.50 * (t * 220.0 * std::f64::consts::TAU).sin()
                    + 0.30 * (t * 554.37 * std::f64::consts::TAU).sin()
                    + 0.20 * (t * 1318.51 * std::f64::consts::TAU).cos());
            let r = env
                * (0.45 * (t * 277.18 * std::f64::consts::TAU).sin()
                    + 0.35 * (t * 659.25 * std::f64::consts::TAU).cos()
                    + 0.20 * (t * 1760.0 * std::f64::consts::TAU).sin());
            (l.clamp(-0.95, 0.95), r.clamp(-0.95, 0.95))
        };

        match bits_per_sample {
            16 => {
                let l = (l_f * 32_767.0).round() as i16;
                let r = (r_f * 32_767.0).round() as i16;
                pcm.extend_from_slice(&l.to_le_bytes());
                pcm.extend_from_slice(&r.to_le_bytes());
            }
            24 => {
                let l = (l_f * 8_388_607.0).round() as i32;
                let r = (r_f * 8_388_607.0).round() as i32;
                pcm.extend_from_slice(&l.to_le_bytes()[..3]);
                pcm.extend_from_slice(&r.to_le_bytes()[..3]);
            }
            _ => unreachable!("benchmark uses 16-bit and 24-bit PCM"),
        }
    }
    pcm
}

fn build_wav_riff(
    title: &str,
    sample_rate: u32,
    bits_per_sample: u16,
    pcm: Vec<u8>,
    cover_png: &[u8],
) -> RiffFile {
    let mut bext = vec![0_u8; 602];
    bext[..16].copy_from_slice(b"NomaYeahBenchWAV");
    let ixml = b"<BWFXML><PROJECT>NomaYeahPerf</PROJECT><SCENE>01</SCENE></BWFXML>".to_vec();

    RiffFile {
        chunks: vec![
            Chunk {
                id: *b"fmt ",
                payload: build_fmt_payload(sample_rate, 2, bits_per_sample),
            },
            Chunk {
                id: *b"bext",
                payload: bext,
            },
            Chunk {
                id: *b"iXML",
                payload: ixml,
            },
            Chunk {
                id: *b"data",
                payload: pcm,
            },
            Chunk {
                id: *b"LIST",
                payload: build_list_info_payload(title),
            },
            Chunk {
                id: *b"id3 ",
                payload: build_id3_payload(title, cover_png),
            },
        ],
    }
}

fn write_wav_file(path: &Path, riff: &RiffFile) -> Result<(), BenchError> {
    let total_payload: u64 = riff.chunks.iter().map(Chunk::on_disk_size).sum();
    let riff_size = (4 + total_payload) as u32;
    let file = std::fs::File::create(path).map_err(|err| {
        BenchError::failed(format!(
            "failed to create fixture wav {}: {err}",
            path.display()
        ))
    })?;
    let mut w = BufWriter::new(file);
    let io_err = |err: std::io::Error| {
        BenchError::failed(format!(
            "failed to write fixture wav {}: {err}",
            path.display()
        ))
    };
    w.write_all(b"RIFF").map_err(io_err)?;
    w.write_all(&riff_size.to_le_bytes()).map_err(io_err)?;
    w.write_all(b"WAVE").map_err(io_err)?;
    for chunk in &riff.chunks {
        w.write_all(&chunk.id).map_err(io_err)?;
        w.write_all(&(chunk.payload.len() as u32).to_le_bytes())
            .map_err(io_err)?;
        w.write_all(&chunk.payload).map_err(io_err)?;
        if chunk.has_pad_byte() {
            w.write_all(&[0_u8]).map_err(io_err)?;
        }
    }
    w.flush().map_err(io_err)?;
    Ok(())
}

fn run_worker_batch(inputs: &[PathBuf], settings: Settings) -> Result<Vec<PathBuf>, BenchError> {
    let mut session = Session::default();
    let mut items = Vec::with_capacity(inputs.len());
    for p in inputs {
        let name = p
            .file_name()
            .ok_or_else(|| BenchError::failed(format!("missing file name: {}", p.display())))?
            .to_string_lossy()
            .into_owned();
        let size = std::fs::metadata(p)
            .map_err(|err| BenchError::failed(format!("failed to stat {}: {err}", p.display())))?
            .len();
        items.push(WavItem {
            path: p.clone(),
            name,
            size,
        });
    }
    let _ = session.apply(Input::Command(Command::Add(items, Vec::new())));

    let worker = Worker::spawn(|| {});
    let effects = session.apply(Input::Command(Command::ProcessAll(settings.clone())));
    for effect in effects {
        worker.execute(effect);
    }

    // Drain until Ready.
    loop {
        if let Some(ev) = worker.try_recv() {
            let effs = session.apply(Input::Event(ev));
            for eff in effs {
                worker.execute(eff);
            }
            if matches!(session.phase, Phase::Ready(_)) {
                break;
            }
        } else {
            std::thread::yield_now();
        }
    }

    // Confirm and start the planned run.
    let effects = session.apply(Input::Command(Command::ProcessAll(settings)));
    for effect in effects {
        worker.execute(effect);
    }

    // Drain until Idle (run complete).
    loop {
        if let Some(ev) = worker.try_recv() {
            let effs = session.apply(Input::Event(ev));
            for eff in effs {
                worker.execute(eff);
            }
            if matches!(session.phase, Phase::Idle) {
                break;
            }
        } else {
            std::thread::yield_now();
        }
    }

    let summary = session
        .last_summary
        .as_ref()
        .ok_or_else(|| BenchError::failed("worker batch finished without summary"))?;
    if summary.failed != 0 {
        return Err(BenchError::failed(format!(
            "worker batch had {} failures",
            summary.failed
        )));
    }
    Ok(session
        .files
        .iter()
        .filter_map(|f| f.planned_output.clone())
        .collect())
}

fn verify_ogg_invariant(path: &Path) -> Result<String, BenchError> {
    let bytes = std::fs::read(path).map_err(|err| {
        BenchError::failed(format!("failed to read ogg {}: {err}", path.display()))
    })?;
    let mut decoder = VorbisDecoder::new(Cursor::new(&bytes)).map_err(|err| {
        BenchError::failed(format!("failed to decode ogg {}: {err}", path.display()))
    })?;
    let sr = decoder.sampling_frequency().get();
    let ch = decoder.channels().get();
    let mut frames = 0_usize;
    let mut pcm_hasher = Sha256::new();
    while let Some(block) = decoder.decode_audio_block().map_err(|err| {
        BenchError::failed(format!(
            "failed to decode ogg block {}: {err}",
            path.display()
        ))
    })? {
        let channels = block.samples();
        if channels.len() != usize::from(ch) {
            return Err(BenchError::failed(format!(
                "decoded OGG channel count mismatch: expected {ch}, got {}",
                channels.len()
            )));
        }
        let block_frames = channels[0].len();
        for ch_samples in channels {
            if ch_samples.len() != block_frames {
                return Err(BenchError::failed(format!(
                    "mismatched per-channel decoded OGG block length: expected {block_frames}, got {}",
                    ch_samples.len()
                )));
            }
        }
        // Hash interleaved (frame-major, channel-ordered) f32le samples so any
        // waveform mutation or L/R channel swap changes `pcm_sha256`.
        for frame_idx in 0..block_frames {
            for ch_samples in channels {
                pcm_hasher.update(ch_samples[frame_idx].to_bits().to_le_bytes());
            }
        }
        frames += block_frames;
    }
    let pcm_sha256: String = pcm_hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let snap = read_metadata(path).map_err(|err| {
        BenchError::failed(format!(
            "failed to read ogg metadata {}: {err}",
            path.display()
        ))
    })?;
    let art_hash = snap
        .metadata
        .pictures
        .first()
        .and_then(|p| p.raw_bytes.as_deref())
        .map(sha256_bytes)
        .unwrap_or_else(|| "none".to_owned());
    Ok(format!(
        "len={} sr={} ch={} frames={} pcm_sha256={} title={:?} pics={} art_sha256={}",
        bytes.len(),
        sr,
        ch,
        frames,
        pcm_sha256,
        snap.metadata.title,
        snap.metadata.pictures.len(),
        art_hash
    ))
}

fn verify_flac_invariant(path: &Path) -> Result<String, BenchError> {
    let bytes = std::fs::read(path).map_err(|err| {
        BenchError::failed(format!("failed to read flac {}: {err}", path.display()))
    })?;
    let file_hash = sha256_bytes(&bytes);
    let reader = claxon::FlacReader::new(Cursor::new(&bytes)).map_err(|err| {
        BenchError::failed(format!("failed to decode flac {}: {err}", path.display()))
    })?;
    let info = reader.streaminfo();
    let md5: String = info.md5sum.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "sha256={} len={} sr={} ch={} bps={} samples={:?} pcm_md5={}",
        file_hash,
        bytes.len(),
        info.sample_rate,
        info.channels,
        info.bits_per_sample,
        info.samples,
        md5
    ))
}

fn wait_for_ui_ready(
    harness: &mut Harness<'_, App>,
    bench_name: &str,
    timeout: Duration,
    is_ready: impl Fn(&Harness<'_, App>) -> bool,
) -> Result<(), BenchError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        harness.step();
        if is_ready(harness) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(BenchError::failed(format!(
        "{bench_name}: timed out waiting for all 200 tracks to finish loading"
    )))
}

fn drop_files_into_harness(h: &mut Harness<'_, App>, paths: &[PathBuf]) {
    #[derive(Debug)]
    struct Dropped(PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("path only".to_owned())
        }
    }
    for path in paths {
        h.input_mut()
            .dropped_files
            .push(Arc::new(Dropped(path.clone())));
    }
    h.run_ok();
}

fn main() -> std::process::ExitCode {
    match run_cli(std::env::args().skip(1)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            if !err.message.is_empty() {
                eprintln!("{}", err.message);
            }
            std::process::ExitCode::from(err.code)
        }
    }
}

fn run_cli<I, S>(args: I) -> Result<(), BenchError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let cli = match parse_cli_args_from(args)? {
        CliAction::Help => {
            eprintln!("{CLI_USAGE}");
            return Ok(());
        }
        CliAction::Run(cli) => cli,
    };
    validate_cli_options(&cli)?;
    run_benchmarks(&cli)
}

fn run_benchmarks(cli: &CliOptions) -> Result<(), BenchError> {
    let filter = cli.filter.as_deref();
    let should_run = |name: &str| filter.is_none_or(|f| name.contains(f));

    let work = tempfile::tempdir()
        .map_err(|err| BenchError::failed(format!("failed to create tempdir: {err}")))?;
    let cover_png = generate_cover_png(512);
    println!(
        "# NomaYeah Performance Benchmark (cover_png={} bytes, sha256={})",
        cover_png.len(),
        &sha256_bytes(&cover_png)[..16]
    );

    // Prepare synthetic fixtures lazily so filtered CLI invocations only pay for
    // the fixtures their selected benchmarks actually use.
    struct WavFixture {
        riff: RiffFile,
        fmt: FmtInfo,
        path: PathBuf,
    }

    let make_wav_fixture = |title: &str,
                            filename: &str,
                            sample_rate: u32,
                            bits_per_sample: u16,
                            total_secs: usize,
                            lead_ms: usize,
                            tail_ms: usize|
     -> Result<WavFixture, BenchError> {
        let pcm = generate_pcm_bytes(
            sample_rate,
            bits_per_sample,
            total_secs,
            lead_ms,
            tail_ms,
            false,
        );
        let riff = build_wav_riff(title, sample_rate, bits_per_sample, pcm, &cover_png);
        let path = work.path().join(filename);
        write_wav_file(&path, &riff)?;
        let fmt = riff
            .fmt_info()
            .map_err(|err| BenchError::failed(format!("fmt {title}: {err}")))?;
        Ok(WavFixture { riff, fmt, path })
    };

    let mut fx_48k16_30s: Option<WavFixture> = None;
    let mut fx_48k24_30s: Option<WavFixture> = None;
    let mut fx_96k24_15s: Option<WavFixture> = None;

    macro_rules! fixture_48k16_30s {
        () => {{
            if fx_48k16_30s.is_none() {
                fx_48k16_30s = Some(make_wav_fixture(
                    "Track 48k16",
                    "track_48k_16b_30s.wav",
                    48_000,
                    16,
                    30,
                    1500,
                    1500,
                )?);
            }
            fx_48k16_30s.as_ref().unwrap()
        }};
    }
    macro_rules! fixture_48k24_30s {
        () => {{
            if fx_48k24_30s.is_none() {
                fx_48k24_30s = Some(make_wav_fixture(
                    "Track 48k24",
                    "track_48k_24b_30s.wav",
                    48_000,
                    24,
                    30,
                    1500,
                    1500,
                )?);
            }
            fx_48k24_30s.as_ref().unwrap()
        }};
    }
    macro_rules! fixture_96k24_15s {
        () => {{
            if fx_96k24_15s.is_none() {
                fx_96k24_15s = Some(make_wav_fixture(
                    "Track 96k24",
                    "track_96k_24b_15s.wav",
                    96_000,
                    24,
                    15,
                    1000,
                    1000,
                )?);
            }
            fx_96k24_15s.as_ref().unwrap()
        }};
    }

    let norm_cfg = NormalizeConfig {
        fade_out: Some(FadeOutConfig {
            fade_len_ms: 1000,
            ..FadeOutConfig::default()
        }),
        ..NormalizeConfig::default()
    };

    let mut results: Vec<BenchResult> = Vec::new();
    let mut digests: Vec<(String, String)> = Vec::new();

    // -------------------------------------------------------------------------
    // 1. DSP microbenchmarks
    // -------------------------------------------------------------------------
    if should_run("dsp/silence_detect_48k16_30s") {
        let fx = fixture_48k16_30s!();
        let data_48k16 = &fx.riff.chunks[3].payload;
        let cfg = SilenceConfig::default();
        results.push(try_measure("dsp/silence_detect_48k16_30s", 2, 15, || {
            let b = detect_boundaries(black_box(data_48k16), &fx.fmt, &cfg)
                .map_err(|err| BenchError::failed(format!("detect_boundaries: {err}")))?;
            black_box(b);
            Ok(())
        })?);
    }
    if should_run("dsp/silence_detect_48k24_30s") {
        let fx = fixture_48k24_30s!();
        let data_48k24 = &fx.riff.chunks[3].payload;
        let cfg = SilenceConfig::default();
        results.push(try_measure("dsp/silence_detect_48k24_30s", 2, 15, || {
            let b = detect_boundaries(black_box(data_48k24), &fx.fmt, &cfg)
                .map_err(|err| BenchError::failed(format!("detect_boundaries: {err}")))?;
            black_box(b);
            Ok(())
        })?);
    }
    if should_run("dsp/silence_detect_silent_60s") {
        let pcm_silent_60s = generate_pcm_bytes(48_000, 16, 60, 0, 0, true);
        let fmt_48k16 = FmtInfo {
            format_tag: FmtInfo::TAG_PCM,
            channels: 2,
            sample_rate: 48_000,
            byte_rate: 48_000 * 4,
            block_align: 4,
            bits_per_sample: 16,
            sub_format_tag: None,
        };
        let cfg = SilenceConfig::default();
        results.push(try_measure("dsp/silence_detect_silent_60s", 1, 7, || {
            let b = detect_boundaries(black_box(&pcm_silent_60s), &fmt_48k16, &cfg)
                .map_err(|err| BenchError::failed(format!("detect_boundaries: {err}")))?;
            black_box(b);
            Ok(())
        })?);
    }
    if should_run("dsp/fade_out_48k16_5s") {
        let fx = fixture_48k16_30s!();
        let mut buf = fx.riff.chunks[3].payload.clone();
        results.push(try_measure("dsp/fade_out_48k16_5s", 2, 15, || {
            apply_fade_out(&mut buf, &fx.fmt, 48_000 * 5)
                .map_err(|err| BenchError::failed(format!("apply_fade_out: {err}")))?;
            black_box(buf[0]);
            Ok(())
        })?);
    }
    if should_run("dsp/fade_out_48k24_5s") {
        let fx = fixture_48k24_30s!();
        let mut buf = fx.riff.chunks[3].payload.clone();
        results.push(try_measure("dsp/fade_out_48k24_5s", 2, 15, || {
            apply_fade_out(&mut buf, &fx.fmt, 48_000 * 5)
                .map_err(|err| BenchError::failed(format!("apply_fade_out: {err}")))?;
            black_box(buf[0]);
            Ok(())
        })?);
    }
    if should_run("dsp/normalize_file_48k24_30s") {
        let wav_48k24_30s = fixture_48k24_30s!().path.clone();
        let norm_dir = work.path().join("norm_file_48k24");
        std::fs::create_dir_all(&norm_dir)
            .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
        let mut seq = 0_usize;
        results.push(try_measure("dsp/normalize_file_48k24_30s", 1, 7, || {
            let out = norm_dir.join(format!("out_{seq}.wav"));
            seq += 1;
            let rep = normalize_file(&wav_48k24_30s, &out, &norm_cfg)
                .map_err(|err| BenchError::failed(format!("normalize_file: {err}")))?;
            black_box(rep);
            Ok(())
        })?);
    }
    if should_run("dsp/riff_read_48k24_30s") {
        let wav_48k24_30s = fixture_48k24_30s!().path.clone();
        results.push(try_measure("dsp/riff_read_48k24_30s", 1, 9, || {
            let riff = RiffFile::read(&wav_48k24_30s)
                .map_err(|err| BenchError::failed(format!("RiffFile::read: {err}")))?;
            black_box(riff.chunks.len());
            Ok(())
        })?);
    }

    // -------------------------------------------------------------------------
    // 2. End-to-end single-file pipeline::convert
    // -------------------------------------------------------------------------
    enum ConvertFixture {
        Wav48k16_30s,
        Wav48k24_30s,
        Wav96k24_15s,
    }

    let mut run_convert_case = |name: &str,
                                iters: usize,
                                input_kind: ConvertFixture,
                                format: OutputFormat,
                                metadata_patch: Option<TagPatch>,
                                metadata_options: OutputMetadataOptions,
                                verify_kind: &str|
     -> Result<(), BenchError> {
        if !should_run(name) {
            return Ok(());
        }
        let input = match input_kind {
            ConvertFixture::Wav48k16_30s => &fixture_48k16_30s!().path,
            ConvertFixture::Wav48k24_30s => &fixture_48k24_30s!().path,
            ConvertFixture::Wav96k24_15s => &fixture_96k24_15s!().path,
        };
        let case_dir = work.path().join(name.replace('/', "_"));
        std::fs::create_dir_all(&case_dir)
            .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
        let mut seq = 0_usize;
        let mut last_out = PathBuf::new();
        let res = try_measure(name, 1, iters, || {
            let out = case_dir.join(format!("out_{seq}.{}", format.kind().extension()));
            seq += 1;
            let job = ConvertJob {
                input: input.to_path_buf(),
                output: out.clone(),
                normalize: Some(norm_cfg),
                format,
                copy_metadata: true,
                keep_c2pa: false,
                metadata_patch: metadata_patch.clone(),
                metadata_options,
            };
            let report = convert(&job)
                .map_err(|err| BenchError::failed(format!("{name}: convert failed: {err}")))?;
            black_box(report);
            last_out = out;
            Ok(())
        })?;
        let digest = match verify_kind {
            "ogg" => verify_ogg_invariant(&last_out)?,
            "flac" => verify_flac_invariant(&last_out)?,
            _ => {
                let len = std::fs::metadata(&last_out)
                    .map_err(|err| {
                        BenchError::failed(format!("failed to stat {}: {err}", last_out.display()))
                    })?
                    .len();
                format!("sha256={} len={}", sha256_file(&last_out)?, len)
            }
        };
        digests.push((name.to_owned(), digest));
        results.push(res);
        Ok(())
    };

    let sample_patch = TagPatch {
        album: FieldPatch::Set("Patched Album".to_owned()),
        ..TagPatch::default()
    };

    run_convert_case(
        "convert/wav_48k16_30s_norm",
        7,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Wav,
        None,
        OutputMetadataOptions::default(),
        "bytes",
    )?;
    run_convert_case(
        "convert/wav_48k24_30s_norm_patch",
        7,
        ConvertFixture::Wav48k24_30s,
        OutputFormat::Wav,
        Some(sample_patch),
        OutputMetadataOptions::default(),
        "bytes",
    )?;
    run_convert_case(
        "convert/mp3_cbr192_48k16_30s",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
        None,
        OutputMetadataOptions::default(),
        "bytes",
    )?;
    run_convert_case(
        "convert/mp3_vbr_q2_48k16_30s",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Mp3(Mp3BitrateMode::Vbr(
            Mp3VbrQuality::new(2)
                .map_err(|err| BenchError::failed(format!("Mp3VbrQuality: {err}")))?,
        )),
        None,
        OutputMetadataOptions::default(),
        "bytes",
    )?;
    run_convert_case(
        "convert/mp3_cbr192_96k24_15s_resample",
        5,
        ConvertFixture::Wav96k24_15s,
        OutputFormat::Mp3(Mp3BitrateMode::Cbr(Mp3CbrKbps::Kbps192)),
        None,
        OutputMetadataOptions::default(),
        "bytes",
    )?;
    run_convert_case(
        "convert/ogg_q3_stereo_none_48k16_30s",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Ogg {
            quality: OggQuality::new(3)
                .map_err(|err| BenchError::failed(format!("OggQuality: {err}")))?,
            mono: false,
        },
        None,
        OutputMetadataOptions::default(),
        "ogg",
    )?;
    run_convert_case(
        "convert/ogg_q3_stereo_full_48k16_30s",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Ogg {
            quality: OggQuality::new(3)
                .map_err(|err| BenchError::failed(format!("OggQuality: {err}")))?,
            mono: false,
        },
        None,
        OutputMetadataOptions {
            ogg_metadata_mode: OggMetadataMode::Full,
            ..OutputMetadataOptions::default()
        },
        "ogg",
    )?;
    run_convert_case(
        "convert/ogg_q3_mono_none_48k16_30s",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Ogg {
            quality: OggQuality::new(3)
                .map_err(|err| BenchError::failed(format!("OggQuality: {err}")))?,
            mono: true,
        },
        None,
        OutputMetadataOptions::default(),
        "ogg",
    )?;
    run_convert_case(
        "convert/ogg_q3_stereo_none_96k24_15s_resample",
        5,
        ConvertFixture::Wav96k24_15s,
        OutputFormat::Ogg {
            quality: OggQuality::new(3)
                .map_err(|err| BenchError::failed(format!("OggQuality: {err}")))?,
            mono: false,
        },
        None,
        OutputMetadataOptions::default(),
        "ogg",
    )?;
    run_convert_case(
        "convert/flac_48k16_30s_tagged",
        5,
        ConvertFixture::Wav48k16_30s,
        OutputFormat::Flac,
        None,
        OutputMetadataOptions::default(),
        "flac",
    )?;
    run_convert_case(
        "convert/flac_96k24_15s_tagged",
        5,
        ConvertFixture::Wav96k24_15s,
        OutputFormat::Flac,
        None,
        OutputMetadataOptions::default(),
        "flac",
    )?;

    // -------------------------------------------------------------------------
    // 3. Multi-format batch via Worker (real Session + Worker path)
    // -------------------------------------------------------------------------
    let all_formats = FormatSet::only(OutputFormatKind::Wav)
        .with(OutputFormatKind::Mp3)
        .with(OutputFormatKind::Ogg)
        .with(OutputFormatKind::Flac);

    if should_run(BATCH1_BENCH_NAME) {
        let wav_48k16_30s = fixture_48k16_30s!().path.clone();
        let settings = Settings {
            formats: all_formats,
            ..Settings::default()
        };
        let mut run_idx = 0_usize;
        let mut last_outputs = Vec::new();
        results.push(try_measure(BATCH1_BENCH_NAME, 1, 3, || {
            let dir = work.path().join(format!("batch1_{run_idx}"));
            run_idx += 1;
            std::fs::create_dir_all(&dir)
                .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
            let inp = dir.join("song.wav");
            std::fs::hard_link(&wav_48k16_30s, &inp)
                .map_err(|err| BenchError::failed(format!("hard_link: {err}")))?;
            last_outputs = run_worker_batch(&[inp], settings.clone())?;
            black_box(last_outputs.len());
            Ok(())
        })?);
        for out in &last_outputs {
            let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("");
            let tag = format!("batch1/{ext}");
            let digest = match ext {
                "ogg" => verify_ogg_invariant(out)?,
                "flac" => verify_flac_invariant(out)?,
                _ => format!("sha256={}", sha256_file(out)?),
            };
            digests.push((tag, digest));
        }
    }

    if should_run("batch/worker_4tracks_4formats_48k16_10s") {
        let pcm_48k16_10s = generate_pcm_bytes(48_000, 16, 10, 800, 800, false);
        let riff_48k16_10s = build_wav_riff("Track 10s", 48_000, 16, pcm_48k16_10s, &cover_png);
        let base_10s = work.path().join("base_10s.wav");
        write_wav_file(&base_10s, &riff_48k16_10s)?;
        let settings = Settings {
            formats: all_formats,
            ..Settings::default()
        };
        let mut run_idx = 0_usize;
        results.push(try_measure(
            "batch/worker_4tracks_4formats_48k16_10s",
            1,
            3,
            || {
                let dir = work.path().join(format!("batch4_{run_idx}"));
                run_idx += 1;
                std::fs::create_dir_all(&dir)
                    .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
                let mut inputs = Vec::with_capacity(4);
                for i in 0..4 {
                    let p = dir.join(format!("track_{i:02}.wav"));
                    std::fs::copy(&base_10s, &p)
                        .map_err(|err| BenchError::failed(format!("copy: {err}")))?;
                    inputs.push(p);
                }
                let outs = run_worker_batch(&inputs, settings.clone())?;
                if outs.len() != 16 {
                    return Err(BenchError::failed(format!(
                        "expected 16 worker outputs, got {}",
                        outs.len()
                    )));
                }
                black_box(outs.len());
                Ok(())
            },
        )?);
    }

    // -------------------------------------------------------------------------
    // 4. Output planning (`plan_outputs`)
    // -------------------------------------------------------------------------
    for count in [50_usize, 200, 500] {
        let bench_name = format!("plan/plan_outputs_{count}");
        if !should_run(&bench_name) {
            continue;
        }
        let dir = work.path().join(format!("plan_dir_{count}"));
        std::fs::create_dir_all(&dir)
            .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
        let tiny_wav = build_wav_riff("Tiny", 48_000, 16, vec![0_u8; 400], &[]);
        let mut paths = Vec::with_capacity(count);
        for i in 0..count {
            let p = dir.join(format!("clip_{i:04}.wav"));
            write_wav_file(&p, &tiny_wav)?;
            paths.push(p);
        }
        let iters = if count >= 500 { 3 } else { 7 };
        results.push(try_measure(&bench_name, 1, iters, || {
            let planned = plan_outputs(&paths, OutputFormatKind::Wav, true)
                .map_err(|err| BenchError::failed(format!("plan_outputs: {err}")))?;
            if planned.len() != count {
                return Err(BenchError::failed(format!(
                    "expected {count} planned outputs, got {}",
                    planned.len()
                )));
            }
            black_box(planned.len());
            Ok(())
        })?);
    }

    // -------------------------------------------------------------------------
    // 5. Session & MetadataSession operations (1,000 tracks)
    // -------------------------------------------------------------------------
    let build_session_1000 = || {
        let mut session = Session::default();
        let items: Vec<WavItem> = (0..1000)
            .map(|i| WavItem {
                path: PathBuf::from(format!("C:\\bench\\track_{i:04}.wav")),
                name: format!("track_{i:04}.wav"),
                size: 1_000_000,
            })
            .collect();
        let _ = session.apply(Input::Command(Command::Add(items, Vec::new())));
        let meta_results: Vec<_> = session
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let snap = FileMetadataSnapshot {
                    path: f.source.path.clone().unwrap_or_default(),
                    format: AudioFormat::Wav,
                    revision: FileRevision::from_bytes(b"bench", 1_700_000_000),
                    audio_info: AudioStreamInfo {
                        sample_rate: Some(48_000),
                        channels: Some(2),
                        bits_per_sample: Some(16),
                        bitrate_kbps: Some(1536),
                        duration_ms: Some(30_000),
                    },
                    metadata: TrackMetadata {
                        title: Some(format!("Song Title {i:04}")),
                        artist: Some("Artist Name".to_owned()),
                        album: Some("Album Name".to_owned()),
                        track_number: Some((i + 1) as u32),
                        track_total: Some(1000),
                        custom: BTreeMap::from([("MOOD".to_owned(), vec!["Chill".to_owned()])]),
                        ..TrackMetadata::default()
                    },
                    diagnostics: ContainerDiagnostics::default(),
                };
                (f.id, Ok(Box::new(snap)))
            })
            .collect();
        (session, meta_results)
    };

    if should_run("session/metadata_read_1000") {
        results.push(try_measure_with_setup(
            "session/metadata_read_1000",
            1,
            7,
            || {
                let (session, meta_results) = build_session_1000();
                Ok((session, Some(meta_results)))
            },
            |(session, meta_results)| {
                let results = meta_results
                    .take()
                    .ok_or_else(|| BenchError::failed("missing fresh metadata batch"))?;
                let _ = session.apply(Input::Event(WorkerEvent::MetadataRead(results)));
                black_box(session.revision());
                Ok(())
            },
            |(session, _)| {
                if session.files.len() != 1000 {
                    return Err(BenchError::failed(format!(
                        "expected 1000 session files, got {}",
                        session.files.len()
                    )));
                }
                if !session
                    .files
                    .iter()
                    .all(|f| f.input_metadata.snapshot().is_some())
                {
                    return Err(BenchError::failed(
                        "all 1,000 tracks must have loaded metadata snapshots",
                    ));
                }
                Ok(())
            },
        )?);
    }

    if should_run("session/apply_metadata_edit_1000") {
        let patch = TagPatch {
            artist: FieldPatch::Set("Updated Artist".to_owned()),
            ..TagPatch::default()
        };
        results.push(try_measure_with_setup(
            "session/apply_metadata_edit_1000",
            1,
            7,
            || {
                let (mut session, meta_results) = build_session_1000();
                let _ = session.apply(Input::Event(WorkerEvent::MetadataRead(meta_results)));
                let all_ids: Vec<_> = session.files.iter().map(|f| f.source_id).collect();
                let _ = session.apply(Input::Command(Command::SelectAll));
                if session.can_undo() {
                    return Err(BenchError::failed(
                        "fresh session must start without undo history",
                    ));
                }
                Ok((session, Some(all_ids), Some(patch.clone())))
            },
            |(session, all_ids, patch_opt)| {
                let ids = all_ids
                    .take()
                    .ok_or_else(|| BenchError::failed("missing track ids"))?;
                let edit_patch = patch_opt
                    .take()
                    .ok_or_else(|| BenchError::failed("missing edit patch"))?;
                let _ = session.apply(Input::Command(Command::ApplyMetadataEdit {
                    scope: EditScope::Tracks(ids),
                    patch: Box::new(edit_patch),
                }));
                black_box(session.revision());
                Ok(())
            },
            |(session, _, _)| {
                if !session.can_undo() {
                    return Err(BenchError::failed(
                        "apply_metadata_edit must mutate values and push an Undo step",
                    ));
                }
                if session.metadata_overrides.len() != 1000 {
                    return Err(BenchError::failed(format!(
                        "expected 1000 metadata overrides, got {}",
                        session.metadata_overrides.len()
                    )));
                }
                if !session
                    .metadata_overrides
                    .values()
                    .all(|p| p.artist == FieldPatch::Set("Updated Artist".to_owned()))
                {
                    return Err(BenchError::failed(
                        "all 1,000 tracks must have artist updated to 'Updated Artist'",
                    ));
                }
                Ok(())
            },
        )?);
    }

    if should_run("session/remove_selected_500_of_1000") {
        results.push(try_measure_with_setup(
            "session/remove_selected_500_of_1000",
            1,
            9,
            || {
                let (mut session, meta_results) = build_session_1000();
                let _ = session.apply(Input::Event(WorkerEvent::MetadataRead(meta_results)));
                let first = session.files[0].source_id;
                let last = session.files[499].source_id;
                let _ = session.apply(Input::Command(Command::SelectOnly(first)));
                let _ = session.apply(Input::Command(Command::SelectRange(last)));
                if session.selection.len() != 500 {
                    return Err(BenchError::failed(format!(
                        "expected 500 selected tracks, got {}",
                        session.selection.len()
                    )));
                }
                Ok(session)
            },
            |session| {
                let _ = session.apply(Input::Command(Command::RemoveSelected));
                black_box(session.files.len());
                Ok(())
            },
            |session| {
                if session.files.len() != 500 {
                    return Err(BenchError::failed(format!(
                        "expected 500 remaining tracks, got {}",
                        session.files.len()
                    )));
                }
                Ok(())
            },
        )?);
    }

    if should_run("session/track_rows_1000") {
        let (mut session, meta_results) = build_session_1000();
        let _ = session.apply(Input::Event(WorkerEvent::MetadataRead(meta_results)));
        let settings = Settings::default();
        results.push(try_measure("session/track_rows_1000", 2, 25, || {
            let rows = session.track_rows(&settings);
            black_box(rows.len());
            Ok(())
        })?);
    }

    if should_run("metadata_session/visible_indices_1000")
        || should_run("metadata_session/dirty_counts_1000_with_art")
    {
        let mut meta_session = MetadataSession::default();
        let loaded: Vec<(FileMetadataSnapshot, u64)> = (0..1000)
            .map(|i| {
                let pic = picture_slot_from_embedded(
                    PictureKind::CoverFront,
                    Some("image/png"),
                    "Cover".to_owned(),
                    cover_png.clone(),
                );
                let snap = FileMetadataSnapshot {
                    path: PathBuf::from(format!("C:\\bench\\meta_{i:04}.wav")),
                    format: AudioFormat::Wav,
                    revision: FileRevision::from_bytes(b"bench", 1_700_000_000),
                    audio_info: AudioStreamInfo {
                        sample_rate: Some(48_000),
                        channels: Some(2),
                        bits_per_sample: Some(16),
                        bitrate_kbps: Some(1536),
                        duration_ms: Some(30_000),
                    },
                    metadata: TrackMetadata {
                        title: Some(format!("Synth Track {:04}", 999 - i)),
                        artist: Some(format!("Artist {}", i % 17)),
                        album: Some("Bench Album".to_owned()),
                        pictures: vec![pic],
                        ..TrackMetadata::default()
                    },
                    diagnostics: ContainerDiagnostics::default(),
                };
                (snap, 1_000_000)
            })
            .collect();
        let _ = meta_session.apply(MetadataInput::Event(MetadataWorkerEvent::ScanFinished {
            loaded,
            issues: Vec::new(),
        }));

        if should_run("metadata_session/visible_indices_1000") {
            let _ = meta_session.apply(MetadataInput::Command(MetadataCommand::SetFilter(
                MetadataFilter {
                    query: "synth".to_owned(),
                    ..MetadataFilter::default()
                },
            )));
            let _ = meta_session.apply(MetadataInput::Command(MetadataCommand::ToggleSort(
                SortColumn::Title,
            )));
            results.push(try_measure(
                "metadata_session/visible_indices_1000",
                2,
                25,
                || {
                    let vis = meta_session.visible_indices();
                    if vis.len() != 1000 {
                        return Err(BenchError::failed(format!(
                            "expected 1000 visible metadata items, got {}",
                            vis.len()
                        )));
                    }
                    black_box(vis.len());
                    Ok(())
                },
            )?);
        }

        if should_run("metadata_session/dirty_counts_1000_with_art") {
            results.push(try_measure(
                "metadata_session/dirty_counts_1000_with_art",
                1,
                9,
                || {
                    let df = meta_session.dirty_file_count();
                    let di = meta_session.dirty_item_count();
                    black_box((df, di));
                    Ok(())
                },
            )?);
        }
    }

    // -------------------------------------------------------------------------
    // 6. Headless egui frame render time (egui_kittest::Harness<App>)
    // -------------------------------------------------------------------------
    if should_run("ui/convert_mode_200_tracks_60frames")
        || should_run("ui/metadata_mode_200_tracks_art_60frames")
    {
        let ui_dir = work.path().join("ui_200");
        std::fs::create_dir_all(&ui_dir)
            .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
        // 8 kHz 16-bit stereo × 32,000 bytes = exactly 1,000 ms per track so
        // 200 loaded tracks display total duration "3:20" (vs "3:19" for 199).
        let small_wav = build_wav_riff("UI Track", 8_000, 16, vec![0_u8; 32_000], &cover_png);
        let mut ui_paths = Vec::with_capacity(200);
        for i in 0..200 {
            let p = ui_dir.join(format!("ui_track_{i:03}.wav"));
            write_wav_file(&p, &small_wav)?;
            ui_paths.push(p);
        }

        if should_run("ui/convert_mode_200_tracks_60frames") {
            let mut h = Harness::builder()
                .with_size(vec2(1280.0, 900.0))
                .build_eframe(|cc| App::new(cc));
            drop_files_into_harness(&mut h, &ui_paths);
            wait_for_ui_ready(
                &mut h,
                "ui/convert_mode_200_tracks_60frames",
                Duration::from_secs(30),
                |harness| {
                    harness.query_by_label("200 曲").is_some()
                        && harness.query_by_label("3:20").is_some()
                        && harness
                            .query_all_by_label_contains("UI Track")
                            .next()
                            .is_some()
                        && harness
                            .query_all_by_label_contains("読み込み中")
                            .next()
                            .is_none()
                },
            )?;
            for _ in 0..5 {
                h.step();
            }
            let mut frame_ms = Vec::with_capacity(60);
            for _ in 0..60 {
                let t = Instant::now();
                h.step();
                frame_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            frame_ms.sort_by(|a, b| a.total_cmp(b));
            results.push(BenchResult {
                name: "ui/convert_mode_200_tracks_60frames (per frame)".to_owned(),
                iters: 60,
                median_ms: (frame_ms[29] + frame_ms[30]) * 0.5,
                min_ms: frame_ms[0],
                mean_ms: frame_ms.iter().sum::<f64>() / frame_ms.len() as f64,
            });
        }

        if should_run("ui/metadata_mode_200_tracks_art_60frames") {
            let mut h = Harness::builder()
                .with_size(vec2(1280.0, 900.0))
                .build_eframe(|cc| App::new(cc));
            h.get_by_label("タグ編集").click();
            h.run_ok();
            drop_files_into_harness(&mut h, &ui_paths);
            wait_for_ui_ready(
                &mut h,
                "ui/metadata_mode_200_tracks_art_60frames",
                Duration::from_secs(30),
                |harness| {
                    // The Tag Edit toolbar counts the loaded files as Convert's does.
                    harness
                        .query_all_by_label_contains("200 曲")
                        .next()
                        .is_some()
                        && harness
                            .query_all_by_label_contains("UI Track")
                            .next()
                            .is_some()
                        && harness
                            .query_all_by_label_contains("読み込み中")
                            .next()
                            .is_none()
                },
            )?;
            for _ in 0..5 {
                h.step();
            }
            let mut frame_ms = Vec::with_capacity(60);
            for _ in 0..60 {
                let t = Instant::now();
                h.step();
                frame_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            frame_ms.sort_by(|a, b| a.total_cmp(b));
            results.push(BenchResult {
                name: "ui/metadata_mode_200_tracks_art_60frames (per frame)".to_owned(),
                iters: 60,
                median_ms: (frame_ms[29] + frame_ms[30]) * 0.5,
                min_ms: frame_ms[0],
                mean_ms: frame_ms.iter().sum::<f64>() / frame_ms.len() as f64,
            });
        }
    }

    println!();
    println!("| Benchmark | Iters | Median (ms) | Min (ms) | Mean (ms) |");
    println!("|---|---:|---:|---:|---:|");
    for r in &results {
        println!(
            "| `{}` | {} | {:.3} | {:.3} | {:.3} |",
            r.name, r.iters, r.median_ms, r.min_ms, r.mean_ms
        );
    }

    if !digests.is_empty() {
        println!();
        println!("## Output Invariance Digests");
        for (k, v) in &digests {
            println!("- `{k}`: {v}");
        }
    }

    // Verify before saving so a baseline file is read before any disk write,
    // and re-check path distinctness as defense-in-depth before writing.
    let verify_result = cli
        .verify_digests
        .as_deref()
        .map(|verify_path| verify_digests_tsv(verify_path, &digests, filter));

    if let Some(save_path) = cli.save_digests.as_deref() {
        if let Some(verify_path) = cli.verify_digests.as_deref() {
            if paths_refer_to_same_file(save_path, verify_path) {
                return Err(BenchError::usage(format!(
                    "error: --save-digests ({}) and --verify-digests ({}) refer to the same file; refusing to overwrite baseline",
                    save_path.display(),
                    verify_path.display()
                )));
            }
        }
        save_digests_tsv(save_path, &digests)?;
    }

    if let Some(result) = verify_result {
        result?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_cli_rejects_same_file_variants_and_preserves_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let baseline = dir.path().join("baseline.tsv");
        let original = "convert/ogg_q3_stereo_full_48k16_30s\tpcm_sha256=deadbeef\n";
        std::fs::write(&baseline, original).unwrap();

        // Identical path in both flag orders.
        for args in [
            vec![
                "--save-digests".to_owned(),
                baseline.to_string_lossy().into_owned(),
                "--verify-digests".to_owned(),
                baseline.to_string_lossy().into_owned(),
            ],
            vec![
                "--verify-digests".to_owned(),
                baseline.to_string_lossy().into_owned(),
                "--save-digests".to_owned(),
                baseline.to_string_lossy().into_owned(),
            ],
        ] {
            let err = run_cli(&args).unwrap_err();
            assert_eq!(err.code, 2);
            assert!(err.message.contains("same file"), "{}", err.message);
            assert_eq!(std::fs::read_to_string(&baseline).unwrap(), original);
        }

        // Alias via `..` segment.
        let sub = dir.path().join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let dotdot = sub.join("..").join("baseline.tsv");
        let cli = CliOptions {
            filter: None,
            save_digests: Some(dotdot),
            verify_digests: Some(baseline.clone()),
        };
        assert_eq!(validate_cli_options(&cli).unwrap_err().code, 2);

        // Hard link to the same underlying file.
        let hardlink = dir.path().join("baseline_link.tsv");
        std::fs::hard_link(&baseline, &hardlink).unwrap();
        let cli_hl = CliOptions {
            filter: None,
            save_digests: Some(hardlink),
            verify_digests: Some(baseline.clone()),
        };
        assert_eq!(validate_cli_options(&cli_hl).unwrap_err().code, 2);

        // Case-only difference on Windows.
        if cfg!(windows) {
            let upper = dir.path().join("BASELINE.TSV");
            let cli_case = CliOptions {
                filter: None,
                save_digests: Some(upper),
                verify_digests: Some(baseline.clone()),
            };
            assert_eq!(validate_cli_options(&cli_case).unwrap_err().code, 2);
        }

        // Non-existent identical target path is also rejected before running.
        let missing = dir.path().join("not_created_yet.tsv");
        let cli_missing = CliOptions {
            filter: None,
            save_digests: Some(missing.clone()),
            verify_digests: Some(missing),
        };
        assert_eq!(validate_cli_options(&cli_missing).unwrap_err().code, 2);

        // Distinct files are accepted.
        let other = dir.path().join("actual.tsv");
        let cli_ok = CliOptions {
            filter: None,
            save_digests: Some(other),
            verify_digests: Some(baseline.clone()),
        };
        assert!(validate_cli_options(&cli_ok).is_ok());

        // Perf review item 13: on Windows NTFS, `K` (U+004B) and Kelvin sign `K` (U+212A)
        // are distinct filenames even though Unicode `.to_lowercase()` folds both to `k`.
        if cfg!(windows) {
            let ascii_k = dir.path().join("K-results.tsv");
            let kelvin_k = dir.path().join("\u{212A}-results.tsv");
            std::fs::write(&ascii_k, "convert/wav_48k16_30s_norm\tsha256=aaa\n").unwrap();

            // 1. Existing `K-results.tsv` vs not-yet-existing `K-results.tsv` must be accepted.
            assert!(!kelvin_k.exists());
            let cli_new_kelvin = CliOptions {
                filter: None,
                save_digests: Some(kelvin_k.clone()),
                verify_digests: Some(ascii_k.clone()),
            };
            assert!(
                validate_cli_options(&cli_new_kelvin).is_ok(),
                "distinct non-existent Kelvin-sign save target must not be rejected as same file"
            );

            // 2. Both `K-results.tsv` and `K-results.tsv` existing on disk with distinct NTFS
            //    file IDs (`same_file::is_same_file == Ok(false)`) must be accepted.
            std::fs::write(&kelvin_k, "").unwrap();
            assert!(!same_file::is_same_file(&ascii_k, &kelvin_k).unwrap());
            let cli_both_exist = CliOptions {
                filter: None,
                save_digests: Some(kelvin_k),
                verify_digests: Some(ascii_k),
            };
            assert!(
                validate_cli_options(&cli_both_exist).is_ok(),
                "distinct existing files with different NTFS file IDs must not be rejected"
            );

            // 3. Neither exists yet (`K-missing.tsv` vs `K-missing.tsv`): must still be distinct.
            let cli_both_missing = CliOptions {
                filter: None,
                save_digests: Some(dir.path().join("\u{212A}-missing.tsv")),
                verify_digests: Some(dir.path().join("K-missing.tsv")),
            };
            assert!(
                validate_cli_options(&cli_both_missing).is_ok(),
                "distinct non-existent K vs Kelvin-sign paths must not collide"
            );
        }
    }

    #[test]
    fn filtered_verify_detects_missing_keys_in_scope_and_ignores_out_of_scope() {
        let dir = tempfile::tempdir().unwrap();
        let baseline = dir.path().join("baseline.tsv");
        std::fs::write(
            &baseline,
            concat!(
                "convert/wav_48k16_30s_norm\tsha256=aaa len=10\n",
                "convert/wav_48k24_30s_norm_patch\tsha256=bbb len=20\n",
                "convert/wav_removed_case\tsha256=ccc len=30\n",
                "convert/mp3_cbr192_48k16_30s\tsha256=ddd len=40\n",
                "batch1/wav\tsha256=e1\n",
                "batch1/mp3\tsha256=e2\n",
                "batch1/ogg\tpcm_sha256=e3\n",
                "batch1/flac\tsha256=e4\n",
            ),
        )
        .unwrap();

        // Finding 9: `convert/wav_` has 3 expected keys, only 2 produced -> must fail.
        let actual_wav = vec![
            (
                "convert/wav_48k16_30s_norm".to_owned(),
                "sha256=aaa len=10".to_owned(),
            ),
            (
                "convert/wav_48k24_30s_norm_patch".to_owned(),
                "sha256=bbb len=20".to_owned(),
            ),
        ];
        let err = verify_digests_tsv(&baseline, &actual_wav, Some("convert/wav_")).unwrap_err();
        assert_eq!(err.code, 1);
        assert!(
            err.message.contains("2 / 3 matched") && err.message.contains("1 missing"),
            "unexpected error: {}",
            err.message
        );

        // Pinpointing the removed key directly produces 0 actual vs 1 expected -> must fail.
        let err_empty =
            verify_digests_tsv(&baseline, &[], Some("convert/wav_removed_case")).unwrap_err();
        assert_eq!(err_empty.code, 1);
        assert!(
            err_empty.message.contains("0 / 1 matched") && err_empty.message.contains("1 missing"),
            "unexpected error: {}",
            err_empty.message
        );

        // `batch/worker_1track` maps to `batch1/*`: 4 / 4 passes, 3 / 4 fails.
        let batch_full = vec![
            ("batch1/wav".to_owned(), "sha256=e1".to_owned()),
            ("batch1/mp3".to_owned(), "sha256=e2".to_owned()),
            ("batch1/ogg".to_owned(), "pcm_sha256=e3".to_owned()),
            ("batch1/flac".to_owned(), "sha256=e4".to_owned()),
        ];
        assert!(verify_digests_tsv(&baseline, &batch_full, Some("batch/worker_1track")).is_ok());

        let batch_missing_flac = batch_full[..3].to_vec();
        let err_batch =
            verify_digests_tsv(&baseline, &batch_missing_flac, Some("batch/worker_1track"))
                .unwrap_err();
        assert_eq!(err_batch.code, 1);
        assert!(
            err_batch.message.contains("3 / 4 matched") && err_batch.message.contains("1 missing"),
            "unexpected error: {}",
            err_batch.message
        );

        // Substring filter `wav` selects only `convert/wav_*` (NOT `batch1/wav` whose
        // benchmark name is `batch/worker_1track_4formats_48k16_30s`).
        let mut actual_wav_all = actual_wav.clone();
        actual_wav_all.push((
            "convert/wav_removed_case".to_owned(),
            "sha256=ccc len=30".to_owned(),
        ));
        assert!(verify_digests_tsv(&baseline, &actual_wav_all, Some("wav")).is_ok());

        // Filter matching no digest keys at all must fail instead of passing 0 / 0.
        let err_none = verify_digests_tsv(&baseline, &[], Some("dsp/")).unwrap_err();
        assert_eq!(err_none.code, 1);

        // Unfiltered verification checks all baseline keys (missing / mismatch / unexpected).
        let err_unfiltered = verify_digests_tsv(&baseline, &actual_wav, None).unwrap_err();
        assert_eq!(err_unfiltered.code, 1);
        assert!(
            err_unfiltered.message.contains("2 / 8 matched")
                && err_unfiltered.message.contains("6 missing"),
            "unexpected error: {}",
            err_unfiltered.message
        );

        // Duplicate keys in a baseline TSV are rejected as malformed input.
        let dup_baseline = dir.path().join("dup.tsv");
        std::fs::write(
            &dup_baseline,
            "convert/wav_48k16_30s_norm\tsha256=aaa\nconvert/wav_48k16_30s_norm\tsha256=bbb\n",
        )
        .unwrap();
        let err_dup = verify_digests_tsv(&dup_baseline, &actual_wav, None).unwrap_err();
        assert_eq!(err_dup.code, 2);
        assert!(err_dup.message.contains("duplicate"), "{}", err_dup.message);
    }

    #[test]
    fn ui_timeout_returns_error_and_drops_tempdir_cleanly() {
        let outer = tempfile::tempdir().unwrap();
        let mut tracked_work_path = PathBuf::new();

        let result: Result<(), BenchError> = (|| {
            let work = tempfile::tempdir_in(outer.path())
                .map_err(|err| BenchError::failed(format!("tempdir_in: {err}")))?;
            tracked_work_path = work.path().to_path_buf();
            let ui_dir = work.path().join("ui_corrupt");
            std::fs::create_dir_all(&ui_dir)
                .map_err(|err| BenchError::failed(format!("create_dir_all: {err}")))?;
            // Write 1 corrupt WAV so the 200-track readiness predicate can never become true.
            let bad_wav = ui_dir.join("corrupt.wav");
            std::fs::write(&bad_wav, b"NOT_A_RIFF_WAV")
                .map_err(|err| BenchError::failed(format!("write: {err}")))?;

            let mut h = Harness::builder()
                .with_size(vec2(1280.0, 900.0))
                .build_eframe(|cc| App::new(cc));
            drop_files_into_harness(&mut h, &[bad_wav]);
            wait_for_ui_ready(
                &mut h,
                "ui/convert_mode_200_tracks_60frames",
                Duration::from_millis(150),
                |harness| {
                    harness.query_by_label("200 曲").is_some()
                        && harness.query_by_label("3:20").is_some()
                },
            )?;
            Ok(())
        })();

        let err = result.unwrap_err();
        assert_eq!(err.code, 1);
        assert!(err.message.contains("timed out"), "{}", err.message);
        assert!(
            !tracked_work_path.exists(),
            "TempDir must be removed on UI timeout error"
        );
        assert_eq!(
            std::fs::read_dir(outer.path()).unwrap().count(),
            0,
            "no synthetic files may remain in temp parent after UI timeout"
        );
    }
}
