//! End-to-end CLI regression tests for `examples/perf_bench.rs`.
//!
//! Covers:
//! - Finding 8 (must-fix): refusing identical `--save-digests` and
//!   `--verify-digests` paths before writing so baseline digests are never
//!   clobbered into a false pass.
//! - Finding 9 (must-fix): validating missing expected keys within the
//!   active filter scope instead of silently reporting `N / N matched`.
//! - Finding 11 (recommended): ensuring synthetic temporary files created by
//!   `perf_bench` are cleaned up even when digest verification fails.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

static PERF_BENCH_BIN: OnceLock<PathBuf> = OnceLock::new();

fn perf_bench_bin() -> &'static Path {
    PERF_BENCH_BIN
        .get_or_init(|| {
            let cargo = env!("CARGO");
            let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
            let mut cmd = Command::new(cargo);
            cmd.current_dir(manifest_dir).args([
                "build",
                "--quiet",
                "--example",
                "perf_bench",
                "--message-format=json",
            ]);
            if !cfg!(debug_assertions) {
                cmd.arg("--release");
            }

            let output = cmd.output().expect("build perf_bench example");
            assert!(
                output.status.success(),
                "cargo build --example perf_bench failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );

            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if value.get("reason").and_then(|v| v.as_str()) == Some("compiler-artifact")
                    && value
                        .get("target")
                        .and_then(|t| t.get("name"))
                        .and_then(|n| n.as_str())
                        == Some("perf_bench")
                {
                    if let Some(executable) = value.get("executable").and_then(|v| v.as_str()) {
                        return PathBuf::from(executable);
                    }
                }
            }
            panic!("could not locate perf_bench executable in cargo build JSON output");
        })
        .as_path()
}

fn run_perf_bench(args: &[&str], temp_root: &Path) -> Output {
    Command::new(perf_bench_bin())
        .args(args)
        .env("TMP", temp_root)
        .env("TEMP", temp_root)
        .env("TMPDIR", temp_root)
        .output()
        .expect("spawn perf_bench")
}

fn count_entries(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .expect("read temp dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect temp dir entries")
        .len()
}

fn flip_first_hex_digit(hex: &str) -> String {
    let mut chars = hex.chars();
    let first = chars.next().expect("non-empty hex");
    let flipped = if first == '0' { '1' } else { '0' };
    format!("{flipped}{}", chars.as_str())
}

#[test]
fn refuses_same_file_for_save_and_verify_without_overwriting_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    // Seed a baseline TSV with a deliberately corrupted OGG pcm_sha256,
    // matching the review reproduction for finding 8.
    let baseline = dir.path().join("ogg_baseline.tsv");
    let corrupted_content = concat!(
        "convert/ogg_q3_stereo_full_48k16_30s\t",
        "len=1348648 sr=48000 ch=2 frames=1368000 ",
        "pcm_sha256=0da33d907bccd13497c7c230f0641cd2280ed4410f042406d9d2af478bf1b639 ",
        "title=Some(\"Track 48k16\") pics=1 ",
        "art_sha256=bb5426044789c0c04a9489af32b01e379fc5f4614407f692bba828e171af8080\n"
    );
    std::fs::write(&baseline, corrupted_content).unwrap();
    let baseline_str = baseline.to_str().unwrap();

    // Order 1: --save-digests before --verify-digests
    let out1 = run_perf_bench(
        &[
            "convert/ogg_q3_stereo_full_48k16_30s",
            "--save-digests",
            baseline_str,
            "--verify-digests",
            baseline_str,
        ],
        &temp_root,
    );
    assert!(
        !out1.status.success(),
        "passing the same file to --save-digests and --verify-digests must fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr),
    );
    assert_eq!(
        std::fs::read_to_string(&baseline).unwrap(),
        corrupted_content,
        "baseline TSV must remain byte-for-byte untouched when rejected"
    );
    assert_eq!(
        count_entries(&temp_root),
        0,
        "temp directory must stay clean after rejecting identical digest paths"
    );

    // Order 2: --verify-digests before --save-digests, with an alias path via `..`
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let alias = sub.join("..").join("ogg_baseline.tsv");
    let alias_str = alias.to_str().unwrap();

    let out2 = run_perf_bench(
        &[
            "convert/ogg_q3_stereo_full_48k16_30s",
            "--verify-digests",
            baseline_str,
            "--save-digests",
            alias_str,
        ],
        &temp_root,
    );
    assert!(
        !out2.status.success(),
        "aliased same-file --verify-digests and --save-digests must fail\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr),
    );
    assert_eq!(
        std::fs::read_to_string(&baseline).unwrap(),
        corrupted_content,
        "baseline TSV must remain untouched when an aliased path is rejected"
    );
    assert_eq!(count_entries(&temp_root), 0);
}

#[test]
fn filtered_verify_reports_missing_expected_case_and_cleans_temp_dir() {
    let dir = tempfile::tempdir().unwrap();
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    // Capture the real 2 `convert/wav_` digests first.
    let baseline = dir.path().join("wav_baseline.tsv");
    let baseline_str = baseline.to_str().unwrap();
    let save_out = run_perf_bench(
        &["convert/wav_", "--save-digests", baseline_str],
        &temp_root,
    );
    assert!(
        save_out.status.success(),
        "saving convert/wav_ baseline failed:\n{}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    assert_eq!(count_entries(&temp_root), 0);

    // Append a 3rd expected key matching the same filter prefix, matching
    // finding 9's exact reproduction (`convert/wav_removed_case`).
    let mut tsv = std::fs::read_to_string(&baseline).unwrap();
    assert_eq!(tsv.lines().count(), 2);
    tsv.push_str(
        "convert/wav_removed_case\tsha256=0000000000000000000000000000000000000000000000000000000000000000 len=1234\n",
    );
    let augmented = dir.path().join("wav_baseline_with_removed.tsv");
    std::fs::write(&augmented, &tsv).unwrap();

    let verify_out = run_perf_bench(
        &[
            "convert/wav_",
            "--verify-digests",
            augmented.to_str().unwrap(),
        ],
        &temp_root,
    );
    let stdout = String::from_utf8_lossy(&verify_out.stdout);
    let stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(
        !verify_out.status.success(),
        "filtered verify must fail when an expected key in filter scope is missing\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("convert/wav_removed_case"),
        "stderr must name the missing key:\n{stderr}"
    );
    assert!(
        stderr.contains("1 missing") && stderr.contains("2 / 3"),
        "stderr must report missing count and expected denominator (2 / 3):\n{stderr}"
    );
    assert_eq!(
        count_entries(&temp_root),
        0,
        "temp directory must contain 0 leftover files after verification failure"
    );
}

#[test]
fn digest_mismatch_fails_and_cleans_up_temp_directory() {
    let dir = tempfile::tempdir().unwrap();
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    let baseline = dir.path().join("single_wav.tsv");
    let baseline_str = baseline.to_str().unwrap();
    let save_out = run_perf_bench(
        &["convert/wav_48k16_30s_norm", "--save-digests", baseline_str],
        &temp_root,
    );
    assert!(
        save_out.status.success(),
        "saving single wav baseline failed:\n{}",
        String::from_utf8_lossy(&save_out.stderr)
    );
    assert_eq!(count_entries(&temp_root), 0);

    // Flip one hex digit of sha256=... and verify against a separate save path too.
    let original = std::fs::read_to_string(&baseline).unwrap();
    let (key, value) = original.trim_end().split_once('\t').unwrap();
    let rest = value.strip_prefix("sha256=").unwrap();
    let (hex, tail) = rest.split_once(' ').unwrap();
    let corrupted_tsv = format!("{key}\tsha256={} {tail}\n", flip_first_hex_digit(hex));
    let corrupted = dir.path().join("single_wav_corrupted.tsv");
    std::fs::write(&corrupted, &corrupted_tsv).unwrap();

    let separate_save = dir.path().join("actual_out.tsv");
    let verify_out = run_perf_bench(
        &[
            "convert/wav_48k16_30s_norm",
            "--verify-digests",
            corrupted.to_str().unwrap(),
            "--save-digests",
            separate_save.to_str().unwrap(),
        ],
        &temp_root,
    );
    let stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(
        !verify_out.status.success(),
        "corrupted digest must fail verification"
    );
    assert!(
        stderr.contains("DIGEST MISMATCH"),
        "stderr must report DIGEST MISMATCH:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&corrupted).unwrap(),
        corrupted_tsv,
        "baseline file must not be altered"
    );
    assert!(
        separate_save.is_file(),
        "saving to a distinct path alongside --verify-digests should still write the actual digests"
    );
    assert_eq!(
        count_entries(&temp_root),
        0,
        "temp directory must contain 0 leftover files after mismatch failure"
    );
}

#[cfg(windows)]
#[test]
fn windows_distinct_kelvin_sign_tsv_is_not_mistaken_for_ascii_k_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let temp_root = dir.path().join("tmp");
    std::fs::create_dir_all(&temp_root).unwrap();

    // Seed K-results.tsv (U+004B) with the real 2 `convert/wav_` baseline digests.
    let ascii_k = dir.path().join("K-results.tsv");
    let seed = run_perf_bench(
        &["convert/wav_", "--save-digests", ascii_k.to_str().unwrap()],
        &temp_root,
    );
    assert!(
        seed.status.success(),
        "seeding K-results.tsv failed:\n{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    let baseline_text = std::fs::read_to_string(&ascii_k).unwrap();
    assert_eq!(baseline_text.lines().count(), 2);

    // 1. Existing empty `K-results.tsv` (U+212A) — Kelvin sign vs ASCII K regression.
    let kelvin_existing = dir.path().join("\u{212A}-results.tsv");
    std::fs::write(&kelvin_existing, "").unwrap();
    assert!(
        !same_file::is_same_file(&ascii_k, &kelvin_existing).unwrap(),
        "NTFS must treat U+004B and U+212A as distinct files"
    );
    let out_existing = run_perf_bench(
        &[
            "convert/wav_",
            "--verify-digests",
            ascii_k.to_str().unwrap(),
            "--save-digests",
            kelvin_existing.to_str().unwrap(),
        ],
        &temp_root,
    );
    assert!(
        out_existing.status.success(),
        "distinct existing Kelvin-sign save target should succeed (code={:?})\nstdout:\n{}\nstderr:\n{}",
        out_existing.status.code(),
        String::from_utf8_lossy(&out_existing.stdout),
        String::from_utf8_lossy(&out_existing.stderr),
    );
    assert_eq!(
        std::fs::read_to_string(&kelvin_existing).unwrap(),
        baseline_text
    );
    assert_eq!(count_entries(&temp_root), 0);

    // 2. Not-yet-existing `K-new.tsv` (U+212A) alongside existing `K-new.tsv` (U+004B).
    let ascii_k2 = dir.path().join("K-new.tsv");
    std::fs::write(&ascii_k2, &baseline_text).unwrap();
    let kelvin_new = dir.path().join("\u{212A}-new.tsv");
    assert!(!kelvin_new.exists());
    let out_new = run_perf_bench(
        &[
            "convert/wav_",
            "--verify-digests",
            ascii_k2.to_str().unwrap(),
            "--save-digests",
            kelvin_new.to_str().unwrap(),
        ],
        &temp_root,
    );
    assert!(
        out_new.status.success(),
        "distinct non-existent Kelvin-sign save target should succeed (code={:?})\nstdout:\n{}\nstderr:\n{}",
        out_new.status.code(),
        String::from_utf8_lossy(&out_new.stdout),
        String::from_utf8_lossy(&out_new.stderr),
    );
    assert_eq!(std::fs::read_to_string(&kelvin_new).unwrap(), baseline_text);
    assert_eq!(count_entries(&temp_root), 0);
}
