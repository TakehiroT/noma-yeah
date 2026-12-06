//! Pure-Rust Tier 2 real-window capture, pixel verification, B11 icon audit, and B9 1000-track scroll
//! benchmark CLI for Fixed State Matrix v2.2 (`docs/ARCHITECTURE.md` §20 & §31).
//!
//! Run in release mode (never compiled into shipping `nomayeah` / `nomayeah-mcp` binaries):
//! ```text
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- list
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- capture --out-dir <dir> [--filter <substr>]
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- b9 --out-dir <dir> [--filter <substr>]
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- check-pixels --dir <dir> [--mode all|b5|judgment-a|r4|r3|b11]
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- check-icons [--out-dir <dir>]
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- sheet <out.png> <cols> <scale_pct> <in1.png> ...
//! cargo run --release --locked --features tier2-harness --example ui_verify_tier2 -- crop <in.png> <x> <y> <w> <h> <scale> <out.png>
//! ```

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use wav_silence_normalizer_lib::ui::tier2_harness::{
    all_tier2_shots, analyze_b11_windows_icons, analyze_b5_hairlines,
    analyze_convert_empty_drop_outline_4px_grid, analyze_drag_outline_4px_grid,
    analyze_judgment_point_a_modal, analyze_r3_flac_stamp, b5_expectation_for_viewport,
    b5_pixel_targets, b9_bench_cases, capture_custom_scenario_native, capture_shot_native,
    compose_b11_icon_contact_sheets, compose_contact_sheet, crop_zoom_nearest,
    expected_r4_exact_dimensions, run_b9_case_native, tier2_a_shots, tier2_b_shots, Tier2Group,
    Tier2Theme, V1, V10, V2, V3, V4, V5, V6, V8, V9,
};

const USAGE: &str = "Usage: ui_verify_tier2 <command> [options]
  list                                                           List fixed Matrix v2.2 Tier 2 manifest (280 shots, 6 B5, 7 B9)
  capture --out-dir <dir> [--filter <substr>]                    Capture Tier 2 PNGs in real OpenGL windows (1 child process per shot)
  capture-one --id <shot_id> --out <png> --prefs-dir <dir>       Capture a single Tier 2 shot in-process
  b9 --out-dir <dir> [--filter <substr>]                         Run fixed 7 B9 1000-track 120-frame scroll benchmarks (p95 & max < 16.7 ms)
  b9-one --id <case_id> --out <png> --prefs-dir <dir>            Run a single B9 benchmark case in-process
  check-pixels --dir <dir> [--mode all|b5|judgment-a|r4|r3|b11]  Run pure-Rust pixel & B11 icon checks on captured Tier 2 PNGs
  check-icons [--out-dir <dir>]                                  Run B11 7-size ICO/PNG pixel checks and optionally emit contact sheets
  sheet <out.png> <cols> <scale_pct> <in1.png> [...]             Compose a contact sheet PNG
  crop <in.png> <x> <y> <w> <h> <scale> <out.png>                Nearest-neighbor zoomed crop";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(USAGE.to_owned());
    };
    let rest = &args[1..];
    match cmd {
        "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        "list" => cmd_list(),
        "capture" => cmd_capture_batch(rest),
        "capture-one" => cmd_capture_one(rest),
        "capture-scenario" => cmd_capture_scenario(rest),
        "b9" => cmd_b9_batch(rest),
        "b9-one" => cmd_b9_one(rest),
        "check-pixels" => cmd_check_pixels(rest),
        "check-icons" => cmd_check_icons(rest),
        "sheet" => cmd_sheet(rest),
        "crop" => cmd_crop(rest),
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    }
}

fn parse_flag_value(args: &[String], flag: &str) -> Result<Option<String>, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("missing value for `{flag}`"))?;
            return Ok(Some(val.clone()));
        }
        i += 1;
    }
    Ok(None)
}

fn cmd_list() -> Result<(), String> {
    let a = tier2_a_shots();
    let b = tier2_b_shots();
    let b5 = b5_pixel_targets();
    let b9 = b9_bench_cases();
    println!(
        "# Matrix v2.2 Tier 2 Manifest: {} Tier 2-A + {} Tier 2-B = {} shots | {} B5 pixel targets | {} B9 scroll cases | 9 B11 icon assets",
        a.len(),
        b.len(),
        a.len() + b.len(),
        b5.len(),
        b9.len()
    );
    for shot in a.iter().chain(b.iter()) {
        let grp = match shot.group {
            Tier2Group::Tier2A => "T2-A",
            Tier2Group::Tier2B(item) => item,
        };
        println!(
            "{}\t{}\t{}\t{}\t{}x{}@{}%\t{}\t{}",
            shot.id,
            grp,
            shot.screen_id,
            shot.data_profile,
            shot.viewport.phys_w,
            shot.viewport.phys_h,
            shot.viewport.zoom_pct,
            shot.theme.slug(),
            shot.filename
        );
    }
    println!("\n# B5 Physical 1 px Pixel Targets ({})", b5.len());
    for target in &b5 {
        println!("{}\t{}", target.id, target.filename);
    }
    println!(
        "\n# B9 1000-Track 120-Frame Scroll Benchmark Cases ({})",
        b9.len()
    );
    for case in &b9 {
        println!(
            "{}\t{}\t{}x{}@{}%\t{}\t{}",
            case.id,
            case.screen_id,
            case.viewport.phys_w,
            case.viewport.phys_h,
            case.viewport.zoom_pct,
            case.theme.slug(),
            case.filename
        );
    }
    Ok(())
}

fn cmd_capture_batch(args: &[String]) -> Result<(), String> {
    let out_dir = PathBuf::from(
        parse_flag_value(args, "--out-dir")?
            .ok_or_else(|| "capture requires `--out-dir <dir>`".to_owned())?,
    );
    let filter = parse_flag_value(args, "--filter")?;
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let temp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let shots: Vec<_> = all_tier2_shots()
        .into_iter()
        .filter(|s| {
            filter.as_deref().is_none_or(|f| {
                s.id.contains(f) || s.filename.contains(f) || s.screen_id.contains(f)
            })
        })
        .collect();
    if shots.is_empty() {
        return Err("no Tier 2 shots matched filter".to_owned());
    }

    for (idx, shot) in shots.iter().enumerate() {
        let out_png = out_dir.join(&shot.filename);
        let prefs_dir = temp.path().join(&shot.id);
        let status = Command::new(&exe)
            .args(["capture-one", "--id", &shot.id, "--out"])
            .arg(&out_png)
            .arg("--prefs-dir")
            .arg(&prefs_dir)
            .env("NOMAYEAH_DATA_DIR", &prefs_dir)
            .status()
            .map_err(|e| format!("spawn capture-one {}: {e}", shot.id))?;
        if !status.success() {
            return Err(format!("capture-one `{}` failed ({status})", shot.id));
        }
        println!("[{}/{}] {}", idx + 1, shots.len(), shot.filename);
    }
    println!(
        "Captured {} Tier 2 screenshot(s) into {}",
        shots.len(),
        out_dir.display()
    );
    Ok(())
}

fn cmd_capture_one(args: &[String]) -> Result<(), String> {
    let id = parse_flag_value(args, "--id")?
        .ok_or_else(|| "capture-one requires `--id <shot_id>`".to_owned())?;
    let out = PathBuf::from(
        parse_flag_value(args, "--out")?
            .ok_or_else(|| "capture-one requires `--out <png>`".to_owned())?,
    );
    let prefs_dir = PathBuf::from(
        parse_flag_value(args, "--prefs-dir")?
            .ok_or_else(|| "capture-one requires `--prefs-dir <dir>`".to_owned())?,
    );
    let shot = all_tier2_shots()
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("unknown Tier 2 shot id `{id}`"))?;
    capture_shot_native(&shot, out, prefs_dir)
}

fn cmd_capture_scenario(args: &[String]) -> Result<(), String> {
    let scenario = parse_flag_value(args, "--scenario")?
        .ok_or_else(|| "capture-scenario requires `--scenario <spec>`".to_owned())?;
    let vp_id = parse_flag_value(args, "--viewport")?.unwrap_or_else(|| "V6".to_owned());
    let viewport = match vp_id.as_str() {
        "V1" => V1,
        "V2" => V2,
        "V3" => V3,
        "V4" => V4,
        "V5" => V5,
        "V6" => V6,
        "V8" => V8,
        "V9" => V9,
        "V10" => V10,
        other => return Err(format!("unknown viewport `{other}`")),
    };
    let theme_slug = parse_flag_value(args, "--theme")?.unwrap_or_else(|| "ink".to_owned());
    let theme = match theme_slug.as_str() {
        "ink" => Tier2Theme::Ink,
        "paper" => Tier2Theme::Paper,
        other => return Err(format!("unknown theme `{other}`")),
    };
    let out = PathBuf::from(
        parse_flag_value(args, "--out")?
            .ok_or_else(|| "capture-scenario requires `--out <png>`".to_owned())?,
    );
    let temp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let prefs_dir = match parse_flag_value(args, "--prefs-dir")? {
        Some(p) => PathBuf::from(p),
        None => temp.path().to_path_buf(),
    };
    capture_custom_scenario_native(&scenario, viewport, theme, out, prefs_dir)
}

fn cmd_b9_batch(args: &[String]) -> Result<(), String> {
    let out_dir = PathBuf::from(
        parse_flag_value(args, "--out-dir")?
            .ok_or_else(|| "b9 requires `--out-dir <dir>`".to_owned())?,
    );
    let filter = parse_flag_value(args, "--filter")?;
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let temp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let cases: Vec<_> = b9_bench_cases()
        .into_iter()
        .filter(|c| {
            filter
                .as_deref()
                .is_none_or(|f| c.id.contains(f) || c.filename.contains(f))
        })
        .collect();
    if cases.is_empty() {
        return Err("no B9 cases matched filter".to_owned());
    }

    let mut failed = Vec::new();
    for (idx, case) in cases.iter().enumerate() {
        let out_png = out_dir.join(case.filename);
        let prefs_dir = temp.path().join(case.id);
        let status = Command::new(&exe)
            .args(["b9-one", "--id", case.id, "--out"])
            .arg(&out_png)
            .arg("--prefs-dir")
            .arg(&prefs_dir)
            .env("NOMAYEAH_DATA_DIR", &prefs_dir)
            .status()
            .map_err(|e| format!("spawn b9-one {}: {e}", case.id))?;
        let perf_txt =
            std::fs::read_to_string(out_png.with_extension("perf.txt")).unwrap_or_default();
        println!(
            "[{}/{}] {} => {} ({})",
            idx + 1,
            cases.len(),
            case.id,
            if status.success() { "PASS" } else { "FAIL" },
            perf_txt.trim()
        );
        if !status.success() {
            failed.push(format!("{}: {}", case.id, perf_txt.trim()));
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "B9 failed ({} case(s)):\n{}",
            failed.len(),
            failed.join("\n")
        ));
    }
    println!(
        "B9 PASSED ({} / {} cases within p95 < 16.7 ms & max < 16.7 ms)",
        cases.len(),
        cases.len()
    );
    Ok(())
}

fn cmd_b9_one(args: &[String]) -> Result<(), String> {
    let id = parse_flag_value(args, "--id")?
        .ok_or_else(|| "b9-one requires `--id <case_id>`".to_owned())?;
    let out = PathBuf::from(
        parse_flag_value(args, "--out")?
            .ok_or_else(|| "b9-one requires `--out <png>`".to_owned())?,
    );
    let prefs_dir = PathBuf::from(
        parse_flag_value(args, "--prefs-dir")?
            .ok_or_else(|| "b9-one requires `--prefs-dir <dir>`".to_owned())?,
    );
    let case = b9_bench_cases()
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| format!("unknown B9 case id `{id}`"))?;
    run_b9_case_native(&case, out, prefs_dir)
}

fn open_rgba(path: &Path) -> Result<image::RgbaImage, String> {
    image::open(path)
        .map(|i| i.to_rgba8())
        .map_err(|e| format!("open {}: {e}", path.display()))
}

fn cmd_check_pixels(args: &[String]) -> Result<(), String> {
    let dir = PathBuf::from(
        parse_flag_value(args, "--dir")?
            .ok_or_else(|| "check-pixels requires `--dir <dir>`".to_owned())?,
    );
    let mode = parse_flag_value(args, "--mode")?.unwrap_or_else(|| "all".to_owned());
    let mut errors = Vec::new();
    let mut checked = 0usize;

    let run_b5 = mode == "all" || mode == "b5";
    let run_ja = mode == "all" || mode == "judgment-a";
    let run_r4 = mode == "all" || mode == "r4";
    let run_r3 = mode == "all" || mode == "r3";
    let run_b11 = mode == "all" || mode == "b11";
    if !run_b5 && !run_ja && !run_r4 && !run_r3 && !run_b11 {
        return Err(format!(
            "unknown --mode `{mode}` (expected all|b5|judgment-a|r4|r3|b11)"
        ));
    }

    if run_b5 {
        println!("=== B5 Physical 1 px Hairline Check ===");
        for target in b5_pixel_targets() {
            let p = dir.join(&target.filename);
            if !p.is_file() {
                errors.push(format!("B5 missing PNG: {}", p.display()));
                continue;
            }
            let img = open_rgba(&p)?;
            let rep = analyze_b5_hairlines(&img);
            let expect = b5_expectation_for_viewport(target.viewport);
            let pass = rep.passes(expect);
            checked += 1;
            println!(
                "  {} ({}x{}, expect h>={} v>={}): h_dividers={} v_dividers={:?} => {}",
                target.filename,
                rep.width,
                rep.height,
                expect.min_horizontal_dividers,
                expect.min_vertical_dividers,
                rep.horizontal_dividers.len(),
                rep.vertical_divider_runs,
                if pass { "PASS" } else { "FAIL" }
            );
            if !pass {
                errors.push(format!(
                    "B5 FAIL {} (expect h>={} v>={}): {rep:?}",
                    target.filename, expect.min_horizontal_dividers, expect.min_vertical_dividers
                ));
            }
        }
    }

    if run_ja {
        println!("=== Judgment Point A Preset Modal Outer Box (552x580) ===");
        for shot in tier2_b_shots()
            .into_iter()
            .filter(|s| s.group == Tier2Group::Tier2B("T2-02"))
        {
            let p = dir.join(&shot.filename);
            if !p.is_file() {
                errors.push(format!("Judgment-A missing PNG: {}", p.display()));
                continue;
            }
            let img = open_rgba(&p)?;
            checked += 1;
            match analyze_judgment_point_a_modal(&img, shot.theme.is_paper()) {
                Ok(rep) => {
                    println!(
                        "  {}: {}x{} (x={}..{}, y={}..{}) => {}",
                        shot.filename,
                        rep.width,
                        rep.height,
                        rep.x0,
                        rep.x1,
                        rep.y0,
                        rep.y1,
                        if rep.matches_judgment_point_a() {
                            "PASS"
                        } else {
                            "FAIL"
                        }
                    );
                    if !rep.matches_judgment_point_a() {
                        errors.push(format!(
                            "Judgment-A FAIL {}: {}x{}",
                            shot.filename, rep.width, rep.height
                        ));
                    }
                }
                Err(e) => errors.push(format!("Judgment-A FAIL {}: {e}", shot.filename)),
            }
        }
    }

    if run_r4 {
        println!("=== R4 Drag Outline 4 px Grid Pixel Check ===");
        for shot in tier2_b_shots()
            .into_iter()
            .filter(|s| matches!(s.group, Tier2Group::Tier2B("T2-10" | "T2-11")))
        {
            let p = dir.join(&shot.filename);
            if !p.is_file() {
                errors.push(format!("R4 missing PNG: {}", p.display()));
                continue;
            }
            let img = open_rgba(&p)?;
            checked += 1;
            if shot.screen_id == "SC-02" {
                match analyze_convert_empty_drop_outline_4px_grid(&img, shot.theme.is_paper()) {
                    Ok(rep) => {
                        let exact = expected_r4_exact_dimensions(shot.screen_id, shot.viewport);
                        let pass = rep.is_on_4px_grid()
                            && exact.is_none_or(|(ew, eh)| rep.matches_exact_size(ew, eh));
                        let exact_note = match exact {
                            Some((ew, eh)) => format!(" expected={ew}x{eh}"),
                            None => String::new(),
                        };
                        println!(
                            "  {}: empty-drop {}x{} (mod4={}, {}){exact_note} => {}",
                            shot.filename,
                            rep.width,
                            rep.height,
                            rep.width % 4,
                            rep.height % 4,
                            if pass { "PASS" } else { "FAIL" }
                        );
                        if !pass {
                            errors.push(format!(
                                "R4 FAIL {}: empty-drop {}x{}{exact_note}",
                                shot.filename, rep.width, rep.height
                            ));
                        }
                    }
                    Err(e) => errors.push(format!("R4 FAIL {}: {e}", shot.filename)),
                }
                continue;
            }
            match analyze_drag_outline_4px_grid(&img, shot.theme.is_paper()) {
                Ok(rep) => {
                    let exact = expected_r4_exact_dimensions(shot.screen_id, shot.viewport);
                    let pass = rep.is_on_4px_grid()
                        && exact.is_none_or(|(ew, eh)| rep.matches_exact_size(ew, eh));
                    let exact_note = match exact {
                        Some((ew, eh)) => format!(" expected={ew}x{eh}"),
                        None => String::new(),
                    };
                    println!(
                        "  {}: {}x{} (mod4={}, {}){exact_note} => {}",
                        shot.filename,
                        rep.width,
                        rep.height,
                        rep.width % 4,
                        rep.height % 4,
                        if pass { "PASS" } else { "FAIL" }
                    );
                    if !pass {
                        errors.push(format!(
                            "R4 FAIL {}: {}x{}{exact_note}",
                            shot.filename, rep.width, rep.height
                        ));
                    }
                }
                Err(e) => errors.push(format!("R4 FAIL {}: {e}", shot.filename)),
            }
        }
    }

    if run_r3 {
        println!("=== R3 FLAC Stamp Right-Border Pixel Check ===");
        for shot in tier2_b_shots()
            .into_iter()
            .filter(|s| s.group == Tier2Group::Tier2B("T2-09"))
        {
            let p = dir.join(&shot.filename);
            if !p.is_file() {
                errors.push(format!("R3 missing PNG: {}", p.display()));
                continue;
            }
            let img = open_rgba(&p)?;
            checked += 1;
            match analyze_r3_flac_stamp(&img, shot.theme.is_paper(), shot.viewport.zoom_pct) {
                Ok(rep) => {
                    println!(
                        "  {}: x=[{}..{}] max_text_x={:?} overflow={:+}px => {}",
                        shot.filename,
                        rep.left_x,
                        rep.right_x,
                        rep.max_text_x,
                        rep.overflow_px,
                        if rep.passes() { "PASS" } else { "FAIL" }
                    );
                    if !rep.passes() {
                        errors.push(format!("R3 FAIL {}: {rep:?}", shot.filename));
                    }
                }
                Err(e) => errors.push(format!("R3 FAIL {}: {e}", shot.filename)),
            }
        }
    }

    if run_b11 {
        println!("=== B11 Windows Icon 7-Size + PNG Multi-Background & CVD Check ===");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        match analyze_b11_windows_icons(root) {
            Ok(rep) => {
                for entry in &rep.entries {
                    checked += 1;
                    println!(
                        "  {}: {}x{} corners_alpha0={} bbox={:?} fill=({:.2},{:.2}) center_off={:.3} min_bg_cov={:.2} min_cvd_luma={:.2} => {}",
                        entry.label,
                        entry.width,
                        entry.height,
                        entry.corners_transparent,
                        entry.opaque_bbox,
                        entry.fill_ratio_w,
                        entry.fill_ratio_h,
                        entry.center_offset_ratio,
                        entry.min_bg_contrast_coverage,
                        entry.min_cvd_luma_span,
                        if entry.passes() { "PASS" } else { "FAIL" }
                    );
                }
                println!(
                    "  ico_128_matches_png={} => {}",
                    rep.ico_128_matches_png,
                    if rep.ico_128_matches_png {
                        "PASS"
                    } else {
                        "FAIL"
                    }
                );
                for err in rep.errors {
                    errors.push(format!("B11 FAIL: {err}"));
                }
            }
            Err(e) => errors.push(format!("B11 FAIL: {e}")),
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "Pixel verification FAILED ({} issue(s) across {checked} check(s)):\n{}",
            errors.len(),
            errors.join("\n")
        ));
    }
    println!("Pixel verification PASSED ({checked} check(s))");
    Ok(())
}

fn cmd_check_icons(args: &[String]) -> Result<(), String> {
    let out_dir = parse_flag_value(args, "--out-dir")?.map(PathBuf::from);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let rep = analyze_b11_windows_icons(root)?;
    println!("=== B11 Windows Icon Audit (Matrix v2.2) ===");
    for entry in &rep.entries {
        println!(
            "  {}: {}x{} corners_alpha0={} bbox={:?} fill=({:.2},{:.2}) center_off={:.3} min_bg_cov={:.2} min_cvd_luma={:.2} => {}",
            entry.label,
            entry.width,
            entry.height,
            entry.corners_transparent,
            entry.opaque_bbox,
            entry.fill_ratio_w,
            entry.fill_ratio_h,
            entry.center_offset_ratio,
            entry.min_bg_contrast_coverage,
            entry.min_cvd_luma_span,
            if entry.passes() { "PASS" } else { "FAIL" }
        );
    }
    println!("  ico_128_matches_png={}", rep.ico_128_matches_png);
    if let Some(dir) = out_dir {
        let sheets = compose_b11_icon_contact_sheets(root, &dir)?;
        for s in &sheets {
            println!("  wrote contact sheet: {}", s.display());
        }
    }
    if !rep.passes() {
        return Err(format!(
            "B11 icon verification FAILED:\n{}",
            rep.errors.join("\n")
        ));
    }
    println!(
        "B11 icon verification PASSED ({} entries)",
        rep.entries.len()
    );
    Ok(())
}

fn cmd_sheet(args: &[String]) -> Result<(), String> {
    if args.len() < 4 {
        return Err(
            "Usage: ui_verify_tier2 sheet <out.png> <cols> <scale_pct> <in1.png> [...]".to_owned(),
        );
    }
    let out = PathBuf::from(&args[0]);
    let cols: u32 = args[1].parse().map_err(|e| format!("invalid cols: {e}"))?;
    let scale_pct: u32 = args[2]
        .parse()
        .map_err(|e| format!("invalid scale_pct: {e}"))?;
    let inputs: Vec<PathBuf> = args[3..].iter().map(PathBuf::from).collect();
    compose_contact_sheet(&inputs, &out, cols, scale_pct)
}

fn cmd_crop(args: &[String]) -> Result<(), String> {
    if args.len() != 7 {
        return Err(
            "Usage: ui_verify_tier2 crop <in.png> <x> <y> <w> <h> <scale> <out.png>".to_owned(),
        );
    }
    let input = PathBuf::from(&args[0]);
    let x: u32 = args[1].parse().map_err(|e| format!("invalid x: {e}"))?;
    let y: u32 = args[2].parse().map_err(|e| format!("invalid y: {e}"))?;
    let w: u32 = args[3].parse().map_err(|e| format!("invalid w: {e}"))?;
    let h: u32 = args[4].parse().map_err(|e| format!("invalid h: {e}"))?;
    let scale: u32 = args[5].parse().map_err(|e| format!("invalid scale: {e}"))?;
    let out = PathBuf::from(&args[6]);
    crop_zoom_nearest(&input, x, y, w, h, scale, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_rejects_unknown_command_and_missing_flag_values() {
        assert!(dispatch(&[]).is_err());
        assert!(dispatch(&["bogus".to_owned()]).is_err());
        assert!(dispatch(&["capture".to_owned(), "--out-dir".to_owned()]).is_err());
        assert!(dispatch(&[
            "check-pixels".to_owned(),
            "--dir".to_owned(),
            ".".to_owned(),
            "--mode".to_owned(),
            "unknown".to_owned()
        ])
        .is_err());
        assert!(dispatch(&["list".to_owned()]).is_ok());
    }

    #[test]
    fn cli_check_pixels_b5_rejects_horizontal_only_and_v10_missing_vertical_divider() {
        use image::{Rgba, RgbaImage};
        let dir = tempfile::tempdir().expect("tempdir");
        let bg = Rgba([0x0B, 0x12, 0x20, 255]);
        let line = Rgba([0x27, 0x34, 0x4F, 255]);

        let make_b5_img = |w: u32, h: u32, v_x: Option<u32>| {
            let mut img = RgbaImage::from_pixel(w, h, bg);
            let h_end = v_x.unwrap_or((w * 3) / 4);
            for step in 0..4_u32 {
                let y = (h * 30 / 100) + step * 40;
                for x in (w / 6)..h_end {
                    img.put_pixel(x, y, line);
                }
            }
            if let Some(vx) = v_x {
                for y in (h * 18 / 100)..(h * 90 / 100) {
                    img.put_pixel(vx, y, line);
                }
            }
            img
        };

        // 1. Valid set: V6 has vertical at x=800, V8 has horizontal only, V10 has vertical at x=1438.
        for target in b5_pixel_targets() {
            let v_x = match target.viewport.id {
                "V6" => Some(800),
                "V10" => Some(1438),
                _ => None,
            };
            make_b5_img(target.viewport.phys_w, target.viewport.phys_h, v_x)
                .save(dir.path().join(&target.filename))
                .expect("save png");
        }
        let dir_str = dir.path().display().to_string();
        assert!(
            dispatch(&[
                "check-pixels".to_owned(),
                "--dir".to_owned(),
                dir_str.clone(),
                "--mode".to_owned(),
                "b5".to_owned(),
            ])
            .is_ok(),
            "valid 6 B5 PNGs must pass"
        );

        // 2. Tamper ONLY V10 Ink/Paper by replacing x=1438 with x=1437 (reviewer exact reproduction).
        for target in b5_pixel_targets()
            .into_iter()
            .filter(|t| t.viewport.id == "V10")
        {
            let p = dir.path().join(&target.filename);
            let mut img = open_rgba(&p).expect("open v10");
            for y in 0..img.height() {
                let left = *img.get_pixel(1437, y);
                img.put_pixel(1438, y, left);
            }
            img.save(&p).expect("save tampered v10");
        }
        let err = dispatch(&[
            "check-pixels".to_owned(),
            "--dir".to_owned(),
            dir_str,
            "--mode".to_owned(),
            "b5".to_owned(),
        ])
        .expect_err("V10 with erased x=1438 vertical divider MUST fail CLI check-pixels --mode b5");
        assert!(err.contains("t2a-added-1920x1080-150-ink.png"));
        assert!(err.contains("t2a-added-1920x1080-150-paper.png"));
    }

    #[test]
    fn cli_check_pixels_r4_rejects_sm02_v6_shrunk_to_784x576() {
        use image::{Rgba, RgbaImage};
        let dir = tempfile::tempdir().expect("tempdir");
        let paint_r4 =
            |is_paper: bool, box_w: u32, box_h: u32, is_sc02: bool, hover_border: bool| {
                let bg = if is_paper {
                    Rgba([0xF4, 0xF1, 0xEA, 255])
                } else {
                    Rgba([0x0B, 0x12, 0x20, 255])
                };
                let sig = if is_paper {
                    Rgba([0x10, 0x62, 0x7A, 255])
                } else {
                    Rgba([0x3F, 0xD5, 0xF2, 255])
                };
                let gray = if is_paper {
                    Rgba([0x7D, 0x77, 0x6A, 255])
                } else {
                    Rgba([0x75, 0x88, 0xAB, 255])
                };
                let mut img = RgbaImage::from_pixel(1120, 760, bg);
                if is_sc02 {
                    // Left panel signal controls + right-pane diagram track (always present even on SC-01).
                    for y in 160..200 {
                        for x in 40..300 {
                            img.put_pixel(x, y, sig);
                        }
                    }
                    for y in 274..302 {
                        for x in 460..990 {
                            img.put_pixel(x, y, sig);
                        }
                    }
                    let (x0, y0) = (472_u32, 360_u32);
                    let (x1, y1) = (x0 + box_w - 1, y0 + box_h - 1);
                    let border = if hover_border { sig } else { gray };
                    for t in 0..2 {
                        for x in (x0 + 6)..=(x1 - 6) {
                            img.put_pixel(x, y0 + t, border);
                            img.put_pixel(x, y1 - t, border);
                        }
                        for y in (y0 + 6)..=(y1 - 6) {
                            img.put_pixel(x0 + t, y, border);
                            img.put_pixel(x1 - t, y, border);
                        }
                    }
                    return img;
                }
                let (x0, y0) = (4_u32, 124_u32);
                let (x1, y1) = (x0 + box_w - 1, y0 + box_h - 1);
                for t in 0..2 {
                    for x in x0..=x1 {
                        img.put_pixel(x, y0 + t, sig);
                        img.put_pixel(x, y1 - t, sig);
                    }
                    for y in y0..=y1 {
                        img.put_pixel(x0 + t, y, sig);
                        img.put_pixel(x1 - t, y, sig);
                    }
                }
                img
            };

        let r4_shots: Vec<_> = tier2_b_shots()
            .into_iter()
            .filter(|s| matches!(s.group, Tier2Group::Tier2B("T2-10" | "T2-11")))
            .collect();
        for shot in &r4_shots {
            let (w, h, is_sc02) = if shot.screen_id == "SC-02" {
                (520, 132, true)
            } else {
                (788, 576, false)
            };
            paint_r4(shot.theme.is_paper(), w, h, is_sc02, true)
                .save(dir.path().join(&shot.filename))
                .expect("save r4");
        }
        let dir_str = dir.path().display().to_string();
        assert!(
            dispatch(&[
                "check-pixels".to_owned(),
                "--dir".to_owned(),
                dir_str.clone(),
                "--mode".to_owned(),
                "r4".to_owned(),
            ])
            .is_ok(),
            "valid SC-02 (520x132) + 788x576 R4 set must pass"
        );

        // Must-fix 7 negative canary: replacing SC-02 with non-hover SC-01 MUST FAIL on both themes.
        for shot in r4_shots.iter().filter(|s| s.screen_id == "SC-02") {
            paint_r4(shot.theme.is_paper(), 520, 132, true, false)
                .save(dir.path().join(&shot.filename))
                .expect("save non-hover sc02");
        }
        let err_sc02 = dispatch(&[
            "check-pixels".to_owned(),
            "--dir".to_owned(),
            dir_str.clone(),
            "--mode".to_owned(),
            "r4".to_owned(),
        ])
        .expect_err("non-hover SC-02 swap MUST fail CLI check-pixels --mode r4");
        assert!(err_sc02.contains("t2-10-conv-empty-drop-1120x760-100-ink.png"));
        assert!(err_sc02.contains("t2-10-conv-empty-drop-1120x760-100-paper.png"));
        for shot in r4_shots.iter().filter(|s| s.screen_id == "SC-02") {
            paint_r4(shot.theme.is_paper(), 520, 132, true, true)
                .save(dir.path().join(&shot.filename))
                .expect("restore valid sc02");
        }

        // Shrink SM-02 (tag-empty-drop) by 4 px to 784x576 (still on 4 px grid) -> MUST FAIL.
        for shot in r4_shots.iter().filter(|s| s.screen_id == "SM-02") {
            paint_r4(shot.theme.is_paper(), 784, 576, false, true)
                .save(dir.path().join(&shot.filename))
                .expect("save shrunk sm02");
        }
        let err = dispatch(&[
            "check-pixels".to_owned(),
            "--dir".to_owned(),
            dir_str,
            "--mode".to_owned(),
            "r4".to_owned(),
        ])
        .expect_err("SM-02 V6 shrunk to 784x576 MUST fail CLI check-pixels --mode r4");
        assert!(err.contains("t2-11-tag-empty-drop-1120x760-100-ink.png"));
        assert!(err.contains("784x576"));
        assert!(err.contains("expected=788x576"));
    }

    #[test]
    fn cli_check_icons_validates_repo_assets_and_emits_contact_sheets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_str = dir.path().display().to_string();
        assert!(
            dispatch(&["check-icons".to_owned(), "--out-dir".to_owned(), dir_str,]).is_ok(),
            "check-icons must pass on repo v2 icons"
        );
        for name in [
            "b11-7sizes-1x-4bgs.png",
            "b11-small-4x-4bgs.png",
            "b11-cvd-grayscale.png",
        ] {
            assert!(
                dir.path().join(name).is_file(),
                "expected B11 contact sheet {name}"
            );
        }
    }
}
