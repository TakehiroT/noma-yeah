//! Pure-Rust Tier 2 verification harness for Fixed State Matrix v2.2
//! (`docs/ARCHITECTURE.md` §20 & §31).
//!
//! Compiled ONLY under `cfg(test)` or `--features tier2-harness`; never linked into shipping
//! `nomayeah.exe` or `nomayeah-mcp.exe` builds.
//!
//! Provides:
//! - Exact 280-shot Matrix v2.1 Tier 2 manifest (Tier 2-A 120 + Tier 2-B 160 across `T2-01`..`T2-29`)
//! - Exact 6 B5 physical 1 px hairline targets and 7 B9 1000-track scroll benchmark cases
//!   (including `SC-17 × D6` 1000-track active playback scrolling)
//! - Real OpenGL `eframe::run_native` single-shot screenshot & 120-frame B9 scroll runner
//! - Pure-Rust pixel analyzers (B5, Judgment Point A, R4, R3) and B11 multi-size Windows icon
//!   verifier + contact sheet generator (`stack-policy` compliant)
//! - Contact sheet and nearest-neighbor zoom crop helpers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

use egui::{pos2, vec2, Context, Event, Modifiers, PointerButton, Ui};
use image::{imageops, Rgba, RgbaImage};

use super::theme::{self, ThemeMode, UiPreferences};
use super::tools::ToolKind;
use super::{App, AppMode, ConvertNotice};
use crate::error::{AppError, ProcessingError};
use crate::metadata::actions::TagAction;
use crate::metadata::artwork::{encode_rgba_to_png, prepare_picture_slot};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FieldPatch, FileDiff, FileMetadataSnapshot,
    FileRevision, ImageInput, OggMetadataMode, PictureKind, TagPatch, TrackMetadata,
};
use crate::metadata::{BatchEditOptions, BatchEditPlan, PlannedFileEdit};
use crate::pipeline::{ConvertAudioReport, OutputFormatKind, PlannedOutput};
use crate::preset::{builtin_presets, Preset, PresetKind};
use crate::selection::{InputIssue, WavItem};
use crate::session::metadata::{MetadataCommand, MetadataEntryStatus, MetadataPhase};
use crate::session::{
    Command, EditScope, Effect, EntryId, FadeOut, FormatSet, Mp3Mode, Phase, PlanRequest,
    PlannedBatch, WorkerEvent,
};

// ============================================================================
// 1. Matrix v2.1 Tier 2 Manifest Definitions (120 + 160 = 280 Shots, 6 B5, 7 B9)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tier2Viewport {
    pub id: &'static str,
    pub phys_w: u32,
    pub phys_h: u32,
    pub zoom_pct: u32,
}

impl Tier2Viewport {
    pub fn zoom(self) -> f32 {
        self.zoom_pct as f32 / 100.0
    }

    pub fn size_f32(self) -> [f32; 2] {
        [self.phys_w as f32, self.phys_h as f32]
    }
}

pub const V1: Tier2Viewport = Tier2Viewport {
    id: "V1",
    phys_w: 720,
    phys_h: 560,
    zoom_pct: 100,
};
pub const V2: Tier2Viewport = Tier2Viewport {
    id: "V2",
    phys_w: 720,
    phys_h: 560,
    zoom_pct: 115,
};
pub const V3: Tier2Viewport = Tier2Viewport {
    id: "V3",
    phys_w: 720,
    phys_h: 560,
    zoom_pct: 130,
};
pub const V4: Tier2Viewport = Tier2Viewport {
    id: "V4",
    phys_w: 720,
    phys_h: 560,
    zoom_pct: 150,
};
pub const V5: Tier2Viewport = Tier2Viewport {
    id: "V5",
    phys_w: 900,
    phys_h: 760,
    zoom_pct: 100,
};
pub const V6: Tier2Viewport = Tier2Viewport {
    id: "V6",
    phys_w: 1120,
    phys_h: 760,
    zoom_pct: 100,
};
pub const V8: Tier2Viewport = Tier2Viewport {
    id: "V8",
    phys_w: 1120,
    phys_h: 760,
    zoom_pct: 150,
};
pub const V9: Tier2Viewport = Tier2Viewport {
    id: "V9",
    phys_w: 1920,
    phys_h: 1080,
    zoom_pct: 100,
};
pub const V10: Tier2Viewport = Tier2Viewport {
    id: "V10",
    phys_w: 1920,
    phys_h: 1080,
    zoom_pct: 150,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier2Theme {
    Ink,
    Paper,
}

impl Tier2Theme {
    pub const ALL: [Self; 2] = [Self::Ink, Self::Paper];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Ink => "ink",
            Self::Paper => "paper",
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Ink => "T1",
            Self::Paper => "T2",
        }
    }

    pub const fn is_paper(self) -> bool {
        matches!(self, Self::Paper)
    }

    pub const fn to_theme_mode(self) -> ThemeMode {
        match self {
            Self::Ink => ThemeMode::Ink,
            Self::Paper => ThemeMode::Paper,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier2Group {
    Tier2A,
    Tier2B(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2Shot {
    pub id: String,
    pub group: Tier2Group,
    pub screen_id: &'static str,
    pub data_profile: &'static str,
    pub scenario: &'static str,
    pub viewport: Tier2Viewport,
    pub theme: Tier2Theme,
    pub filename: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct B9Case {
    pub id: &'static str,
    pub screen_id: &'static str,
    pub scenario: &'static str,
    pub viewport: Tier2Viewport,
    pub theme: Tier2Theme,
    pub filename: &'static str,
}

/// Tier 2-A: Basic 10 states × 6 viewports (V1, V4, V6, V8, V9, V10) × 2 themes = 120 shots.
pub fn tier2_a_shots() -> Vec<Tier2Shot> {
    const STATES: [(&str, &str, &str, &str); 10] = [
        ("empty", "SC-01", "D1", "empty"),
        ("added", "SC-03", "D1", "added"),
        ("selected", "SC-05", "D1", "selected"),
        ("tool", "SC-08", "D1", "tool"),
        ("confirm", "SC-11", "D1", "confirm"),
        ("running", "SC-12", "D1", "running"),
        ("done", "SC-13", "D1", "done"),
        ("tagedit", "SM-06", "D1", "tagedit"),
        ("saveconfirm", "SM-12", "D1", "saveconfirm"),
        ("failure", "SC-13", "D4", "failure"),
    ];
    const VPS: [Tier2Viewport; 6] = [V1, V4, V6, V8, V9, V10];

    let mut out = Vec::with_capacity(120);
    for th in Tier2Theme::ALL {
        for vp in VPS {
            for (slug, screen_id, data_profile, scenario) in STATES {
                let id = format!("t2a-{slug}-{}-{}", vp.id.to_ascii_lowercase(), th.slug());
                let filename = format!(
                    "t2a-{slug}-{}x{}-{}-{}.png",
                    vp.phys_w,
                    vp.phys_h,
                    vp.zoom_pct,
                    th.slug()
                );
                out.push(Tier2Shot {
                    id,
                    group: Tier2Group::Tier2A,
                    screen_id,
                    data_profile,
                    scenario,
                    viewport: vp,
                    theme: th,
                    filename,
                });
            }
        }
    }
    out
}

/// Tier 2-B: Fixed 29 targeted boundary, v2, & playback regression items = 160 shots (§2.5 table).
pub fn tier2_b_shots() -> Vec<Tier2Shot> {
    let mut out = Vec::with_capacity(160);
    let mut push = |item: &'static str,
                    sub: &str,
                    screen_id: &'static str,
                    data_profile: &'static str,
                    scenario: &'static str,
                    vps: &[Tier2Viewport]| {
        for &th in &Tier2Theme::ALL {
            for &vp in vps {
                let id = format!(
                    "{}-{sub}-{}-{}",
                    item.to_ascii_lowercase(),
                    vp.id.to_ascii_lowercase(),
                    th.slug()
                );
                let filename = format!(
                    "{}-{sub}-{}x{}-{}-{}.png",
                    item.to_ascii_lowercase(),
                    vp.phys_w,
                    vp.phys_h,
                    vp.zoom_pct,
                    th.slug()
                );
                out.push(Tier2Shot {
                    id,
                    group: Tier2Group::Tier2B(item),
                    screen_id,
                    data_profile,
                    scenario,
                    viewport: vp,
                    theme: th,
                    filename,
                });
            }
        }
    };

    // T2-01 (4): Display menu open (SG-01, D1, V4/V8, T1/T2)
    push("T2-01", "display-menu", "SG-01", "D1", "menu", &[V4, V8]);
    // T2-02 (2): Preset modal default 5 — Judgment Point A (SG-03, D1, V6, T1/T2)
    push(
        "T2-02",
        "preset-modal-a",
        "SG-03",
        "D1",
        "added+pmodal",
        &[V6],
    );
    // T2-03 (4): Preset modal 100-char user names bottom + tooltip (SG-03, D2, V4/V6, T1/T2)
    push(
        "T2-03",
        "preset-modal-100",
        "SG-03",
        "D2",
        "added+n100+pmodal+bottom",
        &[V4, V6],
    );
    // T2-04 (4): Key list modal F1 (SG-04, D1, V4/V6, T1/T2)
    push("T2-04", "keys-f1", "SG-04", "D1", "keys", &[V4, V6]);
    // T2-05 (12): Detail settings + Auto Fade-Out ON top (SC-09, D3, V1/V3/V4/V6/V8/V10, T1/T2)
    push(
        "T2-05",
        "adv-fade-top",
        "SC-09",
        "D3",
        "adv+fadeout+wavonly",
        &[V1, V3, V4, V6, V8, V10],
    );
    // T2-06 (12): Detail settings + Auto Fade-Out ON + all formats bottom (SC-09, D3, V1/V3/V4/V6/V8/V10, T1/T2)
    push(
        "T2-06",
        "adv-fade-bot",
        "SC-09",
        "D3",
        "adv+fadeout+cbr+bottom",
        &[V1, V3, V4, V6, V8, V10],
    );
    // T2-07 (10): Convert confirm + 120-char multiple common changes (SC-11, D2, V1/V2/V3/V4/V6, T1/T2)
    push(
        "T2-07",
        "confirm-common120",
        "SC-11",
        "D2",
        "added+confirmcommon120",
        &[V1, V2, V3, V4, V6],
    );
    // T2-08 (10): Tag save confirm + 120-char common + save opts (SM-12, D2, V1/V2/V3/V4/V6, T1/T2)
    push(
        "T2-08",
        "saveconfirm-common120",
        "SM-12",
        "D2",
        "saveconfirm+tagconfirmcommon120+saveopts",
        &[V1, V2, V3, V4, V6],
    );
    // T2-09 (6): Convert 4 formats Done/Failed R3 (SC-13, D3+D4, V3/V4/V6, T1/T2)
    push(
        "T2-09",
        "fourfmt-done-fail",
        "SC-13",
        "D3+D4",
        "added+fourdone",
        &[V3, V4, V6],
    );
    // T2-10 (4): Convert empty & loaded drag hover R4 symmetric (SC-02, SC-04, D7, V6, T1/T2)
    push(
        "T2-10",
        "conv-empty-drop",
        "SC-02",
        "D7",
        "empty+dragover",
        &[V6],
    );
    push(
        "T2-10",
        "conv-rows-drop",
        "SC-04",
        "D7",
        "added+dragover",
        &[V6],
    );
    // T2-11 (4): Tag Edit empty & loaded drag hover R4 (SM-02, SM-04, D7, V6, T1/T2)
    push(
        "T2-11",
        "tag-empty-drop",
        "SM-02",
        "D7",
        "tagempty+dragover",
        &[V6],
    );
    push(
        "T2-11",
        "tag-rows-drop",
        "SM-04",
        "D7",
        "tagedit+dragover",
        &[V6],
    );
    // T2-12 (4): Convert stacked notices + rules + unnamed + 200-char folder error (SC-10, D5, V4/V6, T1/T2)
    push(
        "T2-12",
        "conv-notices-stacked",
        "SC-10",
        "D5",
        "added+presetunnamed+rules+foldererr+oggnone",
        &[V4, V6],
    );
    // T2-13 (4): Tag Edit notices + filter bar (SM-11, D5, V4/V6, T1/T2)
    push(
        "T2-13",
        "tag-notices-filter",
        "SM-11",
        "D5",
        "tagfilter+longnotice",
        &[V4, V6],
    );
    // T2-14 (4): Tag Edit all 7 status words incl. 外部で更新 (SM-05, D4, V3/V4, T1/T2)
    push(
        "T2-14",
        "tag-all-statuses",
        "SM-05",
        "D4",
        "tagstatus+bottom",
        &[V3, V4],
    );
    // T2-15 (4): Tag Edit diagnostics 120-char F1 (SM-06, D2+D4, V4/V6, T1/T2)
    push(
        "T2-15",
        "tag-diag120",
        "SM-06",
        "D2+D4",
        "tagedit+diag120+insp",
        &[V4, V6],
    );
    // T2-16 (8): Convert C2PA 1000 tracks & Tag Edit C2PA artwork optimize F2 (SC-05, SM-07, D4+D6, V4/V6, T1/T2)
    push(
        "T2-16",
        "conv-c2pa1000",
        "SC-05",
        "D4+D6",
        "selected+many+c2paall+insp",
        &[V4, V6],
    );
    push(
        "T2-16",
        "tag-c2pa-opt",
        "SM-07",
        "D4",
        "tagedit+tagc2papic+opt+insp",
        &[V4, V6],
    );
    // T2-17 (4): Convert narrow tool preview (2 scenes at V4 × T1/T2)
    push(
        "T2-17",
        "conv-narrow-textlist-outcand",
        "SC-08",
        "D1+D7",
        "tool+textlist+outcand",
        &[V4],
    );
    push(
        "T2-17",
        "conv-narrow-skipreason",
        "SC-08",
        "D1+D7",
        "tool+skipreason",
        &[V4],
    );
    // T2-18 (4): Tag Edit narrow tool preview (2 scenes at V4 × T1/T2)
    push(
        "T2-18",
        "tag-narrow-textlist-t2f",
        "SM-09",
        "D1+D7",
        "tagtool+textlist",
        &[V4],
    );
    push(
        "T2-18",
        "tag-narrow-skipreason",
        "SM-09",
        "D1+D7",
        "tagtool+skipreason",
        &[V4],
    );
    // --- Matrix v2.0 additions (`T2-19`..`T2-25`: +36 shots, Tier 2-B total = 140) ---
    // T2-19 (6): Narrow conversion settings foreground drawer (SC-15, D8, V1/V4/V8, T1/T2)
    push(
        "T2-19",
        "sc15-narrow-settings",
        "SC-15",
        "D8",
        "added+d8raw+customdir+narrowsettings",
        &[V1, V4, V8],
    );
    // T2-20 (8): Completion 0-click D8 silence feedback + auto-fade (SC-13, D8, V1/V4/V6/V9, T1/T2)
    push(
        "T2-20",
        "sc13-d8-done-fade",
        "SC-13",
        "D8",
        "added+d8done+d8fade",
        &[V1, V4, V6, V9],
    );
    // T2-21 (4): Completion row-click detail drawer (SC-13, D8, V4/V6, T1/T2)
    push(
        "T2-21",
        "sc13-d8-detail-drawer",
        "SC-13",
        "D8",
        "added+d8done+d8fade+detaildrawer",
        &[V4, V6],
    );
    // T2-22 (4): Completion D8 normalization-off (V6) & partial failure band (V4) (SC-13, D8, T1/T2)
    push(
        "T2-22",
        "sc13-d8-normoff",
        "SC-13",
        "D8",
        "added+d8normoff",
        &[V6],
    );
    push(
        "T2-22",
        "sc13-d8-partialfail",
        "SC-13",
        "D8",
        "added+d8partialfail",
        &[V4],
    );
    // T2-23 (4): Optional unedited D8 confirm preview A22 (SC-11, D8, V4/V6, T1/T2)
    push(
        "T2-23",
        "sc11-d8-unedited-confirm",
        "SC-11",
        "D8",
        "added+d8raw+uneditedconfirm",
        &[V4, V6],
    );
    // T2-24 (6): Post-done custom output folder + retry done (SC-16, V4/V6) & Tag Edit Direct Edit empty (SM-01, V6)
    push(
        "T2-24",
        "sc16-customdir-retried",
        "SC-16",
        "D8",
        "added+sc16retried",
        &[V4, V6],
    );
    push(
        "T2-24",
        "sm01-tag-direct-empty",
        "SM-01",
        "D1",
        "tagempty",
        &[V6],
    );
    // T2-25 (4): Running narrow read-only settings drawer A19 (SC-12, D1, V4/V8, T1/T2)
    push(
        "T2-25",
        "sc12-running-narrow-drawer",
        "SC-12",
        "D1",
        "running+narrowsettings",
        &[V4, V8],
    );
    // --- Matrix v2.1 playback additions (`T2-26`..`T2-29`: +20 shots, Tier 2-B total = 160) ---
    // T2-26 (8): Convert playback D8 silence-zone visualization + auto-fade + V4 40 pt (SC-17, D8, V1/V4/V6/V9, T1/T2)
    push(
        "T2-26",
        "sc17-d8-preview",
        "SC-17",
        "D8",
        "added+d8raw+play_after",
        &[V1, V4, V6, V9],
    );
    // T2-27 (4): Completed 4-format real-output A/B playback (SC-18, D3+D8, V4/V6, T1/T2)
    push(
        "T2-27",
        "sc18-4fmt-ab",
        "SC-18",
        "D3+D8",
        "added+d8raw+fourdone_ok+play_sc18",
        &[V4, V6],
    );
    // T2-28 (4): Convert playback missing audio device error dock (SC-19, D4, V4/V6, T1/T2)
    push(
        "T2-28",
        "sc19-nodevice-err",
        "SC-19",
        "D4",
        "added+play_nodevice",
        &[V4, V6],
    );
    // T2-29 (4): Tag Edit simple playback + 120-char filename (SM-15, D1+D2, V4/V6, T1/T2)
    push(
        "T2-29",
        "sm15-tag-play120",
        "SM-15",
        "D1+D2",
        "tagedit+play_sm15+play_sm15_long",
        &[V4, V6],
    );

    out
}

/// Complete fixed Matrix v2.1 Tier 2 manifest: 120 (Tier 2-A) + 160 (Tier 2-B) = 280 shots.
pub fn all_tier2_shots() -> Vec<Tier2Shot> {
    let mut shots = tier2_a_shots();
    shots.extend(tier2_b_shots());
    shots
}

/// Fixed 6 B5 physical 1 px hairline pixel-check targets (`SC-03` × `V6, V8, V10` × `T1, T2`).
pub fn b5_pixel_targets() -> Vec<Tier2Shot> {
    tier2_a_shots()
        .into_iter()
        .filter(|s| s.screen_id == "SC-03" && matches!(s.viewport.id, "V6" | "V8" | "V10"))
        .collect()
}

/// Fixed 7 B9 1000-track 120-frame release scroll benchmark cases (v2.2 / Matrix v2.1 §2.5).
pub fn b9_bench_cases() -> Vec<B9Case> {
    vec![
        B9Case {
            id: "b9-convert-v6-ink",
            screen_id: "SC-11",
            scenario: "confirm+many",
            viewport: V6,
            theme: Tier2Theme::Ink,
            filename: "b9-convert-1120x760-100-ink.png",
        },
        B9Case {
            id: "b9-convert-v3-ink",
            screen_id: "SC-11",
            scenario: "confirm+many",
            viewport: V3,
            theme: Tier2Theme::Ink,
            filename: "b9-convert-720x560-130-ink.png",
        },
        B9Case {
            id: "b9-convert-v4-ink",
            screen_id: "SC-11",
            scenario: "confirm+many",
            viewport: V4,
            theme: Tier2Theme::Ink,
            filename: "b9-convert-720x560-150-ink.png",
        },
        B9Case {
            id: "b9-convert-v4-paper",
            screen_id: "SC-11",
            scenario: "confirm+many",
            viewport: V4,
            theme: Tier2Theme::Paper,
            filename: "b9-convert-720x560-150-paper.png",
        },
        B9Case {
            id: "b9-tags-v6-ink",
            screen_id: "SM-12",
            scenario: "saveconfirm+many+bigplan+saveopts",
            viewport: V6,
            theme: Tier2Theme::Ink,
            filename: "b9-tags-1120x760-100-ink.png",
        },
        B9Case {
            id: "b9-tags-v4-ink",
            screen_id: "SM-12",
            scenario: "saveconfirm+many+bigplan+saveopts",
            viewport: V4,
            theme: Tier2Theme::Ink,
            filename: "b9-tags-720x560-150-ink.png",
        },
        B9Case {
            id: "b9-playback-v6-ink",
            screen_id: "SC-17",
            scenario: "added+many+play_after",
            viewport: V6,
            theme: Tier2Theme::Ink,
            filename: "b9-playback-1120x760-100-ink.png",
        },
    ]
}

// ============================================================================
// 2. B9 Frame Timing Summary & Gate (`p95 < 16.7 ms && max < 16.7 ms`)
// ============================================================================

pub const B9_FRAME_BUDGET_MS: f64 = 16.7;
pub const B9_REQUIRED_FRAMES: usize = 120;

#[derive(Debug, Clone, PartialEq)]
pub struct B9Stats {
    pub frames: usize,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

impl B9Stats {
    pub fn from_samples(samples_ms: &[f64]) -> Result<Self, String> {
        if samples_ms.is_empty() {
            return Err("B9 benchmark collected 0 frame samples".to_owned());
        }
        let mut sorted = samples_ms.to_vec();
        sorted.sort_by(f64::total_cmp);
        let frames = sorted.len();
        let avg_ms = sorted.iter().sum::<f64>() / frames as f64;
        let p50_ms = sorted[frames / 2];
        let p95_idx = ((frames * 95) / 100).min(frames - 1);
        let p95_ms = sorted[p95_idx];
        let max_ms = sorted[frames - 1];
        Ok(Self {
            frames,
            avg_ms,
            p50_ms,
            p95_ms,
            max_ms,
        })
    }

    pub fn passes(&self) -> bool {
        self.frames >= B9_REQUIRED_FRAMES
            && self.p95_ms < B9_FRAME_BUDGET_MS
            && self.max_ms < B9_FRAME_BUDGET_MS
    }

    pub fn format_line(&self) -> String {
        format!(
            "frames {} avg {:.2} ms p50 {:.2} ms p95 {:.2} ms max {:.2} ms",
            self.frames, self.avg_ms, self.p50_ms, self.p95_ms, self.max_ms
        )
    }

    pub fn format_line_with_scope(&self, scope: &str) -> String {
        format!("{} | scope={scope}", self.format_line())
    }
}

/// Human-readable scope description printed alongside each B9 benchmark result
/// so readers know exactly what was measured (and for the playback case, that
/// the synthetic playhead advance measures UI/dock rendering rather than
/// audio decoder or WASAPI callback load).
#[must_use]
pub fn b9_measurement_scope(scenario: &str) -> &'static str {
    if scenario.contains("play_") {
        "ui-scroll+dock-render (synthetic playhead advance; excludes decoder & WASAPI audio load/xruns)"
    } else {
        "ui-scroll-render (OpenGL 1000-track scroll frame CPU time)"
    }
}

// ============================================================================
// 3. Pure-Rust Pixel Analyzers (B5, Judgment Point A, R4, R3, Contact Sheet, Crop)
// ============================================================================

/// Expected divider presence for a B5 physical 1 px hairline check (Must-Fix #6).
///
/// Wide split viewports (`logical_width >= RESPONSIVE_INSPECTOR_BREAKPOINT`, e.g. `V6`, `V10`)
/// render BOTH horizontal track-sheet dividers AND the vertical sheet/inspector divider, so an
/// empty `vertical_divider_runs` MUST fail. Narrow stacked viewports (`V8` in `SC-03`, where the
/// inspector is collapsed) have no permanent vertical inspector divider while still requiring
/// horizontal 1 px dividers and rejecting any `!= 1 px` divider on either axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct B5LayoutExpectation {
    pub min_horizontal_dividers: usize,
    pub min_vertical_dividers: usize,
}

impl B5LayoutExpectation {
    pub const WIDE_SPLIT: Self = Self {
        min_horizontal_dividers: 1,
        min_vertical_dividers: 1,
    };
    pub const NARROW_STACKED: Self = Self {
        min_horizontal_dividers: 1,
        min_vertical_dividers: 0,
    };
}

/// Derives the B5 divider expectation from the viewport's logical width against
/// `RESPONSIVE_INSPECTOR_BREAKPOINT` (`900.0 pt`).
pub fn b5_expectation_for_viewport(vp: Tier2Viewport) -> B5LayoutExpectation {
    let logical_w = vp.phys_w as f32 / vp.zoom();
    if logical_w >= super::RESPONSIVE_INSPECTOR_BREAKPOINT {
        B5LayoutExpectation::WIDE_SPLIT
    } else {
        B5LayoutExpectation::NARROW_STACKED
    }
}

/// Fixed Matrix v2.0 expected drag-hover drop-zone outline dimensions for `SC-02` at `V6`
/// (1120×760@100%): centered right-pane drop surface `box_w = 520 px`, `box_h = 132 px`
/// (exact 4 px grid).
pub const SC02_V6_EXPECTED_DROP_OUTLINE: (u32, u32) = (520, 132);

/// Fixed Matrix v1.0 §2.4 / v2 §2.6 #3 expected drag-hover outline dimensions for `SM-02` at `V6`
/// (1120×760@100%). Accounting for the permanent 32 pt "Direct Edit Mode" band below the header,
/// height is `760 - 48 - 32 - 40 - 56 - 8 = 576 px` (exact 4 px grid).
pub const SM02_V6_EXPECTED_DROP_OUTLINE: (u32, u32) = (788, 576);

/// Returns exact expected R4 drag-outline pixel dimensions `(width, height)` when fixed by §2.4.
pub fn expected_r4_exact_dimensions(screen_id: &str, vp: Tier2Viewport) -> Option<(u32, u32)> {
    if vp != V6 {
        return None;
    }
    match screen_id {
        "SC-02" => Some(SC02_V6_EXPECTED_DROP_OUTLINE),
        "SM-02" => Some(SM02_V6_EXPECTED_DROP_OUTLINE),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct B5PixelReport {
    pub width: u32,
    pub height: u32,
    pub bg_rgb: [u8; 3],
    pub horizontal_dividers: Vec<(u32, u32)>, // (start_y, thickness_px)
    pub vertical_divider_runs: Vec<(u32, u32)>, // (start_x, thickness_px)
}

impl B5PixelReport {
    pub fn passes(&self, expectation: B5LayoutExpectation) -> bool {
        self.horizontal_dividers.len() >= expectation.min_horizontal_dividers
            && self.horizontal_dividers.iter().all(|&(_, t)| t == 1)
            && self.vertical_divider_runs.len() >= expectation.min_vertical_dividers
            && self.vertical_divider_runs.iter().all(|&(_, t)| t == 1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineBoxReport {
    pub x0: u32,
    pub x1: u32,
    pub y0: u32,
    pub y1: u32,
    pub width: u32,
    pub height: u32,
}

impl OutlineBoxReport {
    pub fn is_on_4px_grid(&self) -> bool {
        self.width.is_multiple_of(4) && self.height.is_multiple_of(4)
    }

    pub fn matches_exact_size(&self, expected_w: u32, expected_h: u32) -> bool {
        self.width == expected_w && self.height == expected_h
    }

    pub fn matches_judgment_point_a(&self) -> bool {
        self.matches_exact_size(552, 580)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StampPixelReport {
    pub left_x: u32,
    pub right_x: u32,
    pub top_y: u32,
    pub bot_y: u32,
    pub max_text_x: Option<u32>,
    pub overflow_px: i32,
}

impl StampPixelReport {
    pub fn passes(&self) -> bool {
        self.max_text_x.is_some() && self.overflow_px < 0
    }
}

fn dominant_rgb_in_rect(img: &RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32) -> [u8; 3] {
    let mut counts: BTreeMap<[u8; 3], usize> = BTreeMap::new();
    for y in y0..y1.min(img.height()) {
        for x in x0..x1.min(img.width()) {
            let p = img.get_pixel(x, y);
            *counts.entry([p[0], p[1], p[2]]).or_insert(0) += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map_or([0, 0, 0], |(rgb, _)| rgb)
}

fn max_channel_diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn contiguous_runs(points: &[u32]) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    let mut iter = points.iter().copied();
    let Some(mut start) = iter.next() else {
        return runs;
    };
    let mut prev = start;
    for pt in iter {
        if pt == prev + 1 {
            prev = pt;
        } else {
            runs.push((start, prev - start + 1));
            start = pt;
            prev = pt;
        }
    }
    runs.push((start, prev - start + 1));
    runs
}

/// Pure-Rust B5 physical 1 px hairline analyzer (replaces `verify_pixels_score6.py` / `pixel-check.py`).
/// Scans the track sheet body region for uniform horizontal row dividers and vertical inspector
/// divider, ignoring thick surface bands (> 10 px tall) so only actual divider lines are evaluated.
pub fn analyze_b5_hairlines(img: &RgbaImage) -> B5PixelReport {
    let w = img.width();
    let h = img.height();
    // Stay strictly inside the right-hand track sheet on wide 2-pane Convert (left panel is
    // 344 pt = 30.7% at V6 / 26.9% at V10) while remaining inside the left-hand sheet in
    // Tag Edit / TagAdjust (right inspector starts at 71.4% at V6 / 74.9% at V10).
    let x0 = ((w as f32 * 0.38) as u32).min(w.saturating_sub(1));
    let x1 = ((w as f32 * 0.70) as u32).min(w);
    let y0 = ((h as f32 * 0.24) as u32).min(h.saturating_sub(1));
    let y1 = ((h as f32 * 0.85) as u32).min(h);
    let bg = dominant_rgb_in_rect(img, x0, y0, x1, y1);
    let span_w = x1.saturating_sub(x0).max(1) as usize;

    let is_uniform_non_bg_row = |y: u32| -> bool {
        let mut non_bg_counts: BTreeMap<[u8; 3], usize> = BTreeMap::new();
        let mut non_bg_total = 0usize;
        for x in x0..x1 {
            let p = img.get_pixel(x, y);
            let rgb = [p[0], p[1], p[2]];
            if max_channel_diff(rgb, bg) >= 4 {
                non_bg_total += 1;
                *non_bg_counts.entry(rgb).or_insert(0) += 1;
            }
        }
        let max_same = non_bg_counts.values().copied().max().unwrap_or(0);
        non_bg_total * 100 >= span_w * 75 && max_same * 100 >= span_w * 70
    };
    let mut h_line_ys = Vec::new();
    for y in y0..y1 {
        if is_uniform_non_bg_row(y) {
            h_line_ys.push(y);
        }
    }
    // Exclude solid surface bands (> 10 px tall, e.g. export strip or output-folder bar)
    // to isolate divider lines. If a run touches `y0`, measure how many rows it continues
    // unbroken above `y0` so a thick surface band clipped by `y0` is not miscounted as a
    // 2 px divider, while a genuine 2 px divider sitting right at `y0` still fails.
    let horizontal_dividers: Vec<(u32, u32)> = contiguous_runs(&h_line_ys)
        .into_iter()
        .filter(|&(start, thickness)| {
            let mut full_thickness = thickness;
            if start == y0 {
                let mut probe = y0;
                while probe > 0 && full_thickness <= 10 {
                    probe -= 1;
                    if is_uniform_non_bg_row(probe) {
                        full_thickness += 1;
                    } else {
                        break;
                    }
                }
            }
            full_thickness <= 10
        })
        .collect();

    // Scan vertical pane divider in x in [22%..85%] of width so both the v2 Left Settings Panel
    // divider (30.7% at V6, 26.9% at V10) and right inspector dividers (71.4% at V6, 74.9% at V10)
    // are strictly checked. Separate contiguous same-color surface bands (> 10 px wide) BEFORE
    // merging adjacent divider columns into thickness runs, so a flush 1 px divider is isolated
    // while any 2+ px solid or anti-aliased divider merges into thickness >= 2 and fails.
    let vx0 = ((w as f32 * 0.22) as u32).min(w.saturating_sub(1));
    let vx1 = ((w as f32 * 0.85) as u32).min(w);
    let span_h = y1.saturating_sub(y0).max(1) as usize;
    let mut v_uniform_cols: Vec<(u32, [u8; 3])> = Vec::new();
    for x in vx0..vx1 {
        let mut non_bg_counts: BTreeMap<[u8; 3], usize> = BTreeMap::new();
        let mut non_bg_total = 0usize;
        for y in y0..y1 {
            let p = img.get_pixel(x, y);
            let rgb = [p[0], p[1], p[2]];
            if max_channel_diff(rgb, bg) >= 4 {
                non_bg_total += 1;
                *non_bg_counts.entry(rgb).or_insert(0) += 1;
            }
        }
        if let Some((&dom_rgb, _)) = non_bg_counts.iter().max_by_key(|(_, c)| *c) {
            let near_dom: usize = non_bg_counts
                .iter()
                .filter(|(&rgb, _)| max_channel_diff(rgb, dom_rgb) <= 2)
                .map(|(_, &c)| c)
                .sum();
            if non_bg_total * 100 >= span_h * 85 && near_dom * 100 >= span_h * 80 {
                v_uniform_cols.push((x, dom_rgb));
            }
        }
    }
    let mut v_line_xs = Vec::new();
    let mut col_i = 0;
    while col_i < v_uniform_cols.len() {
        let mut col_j = col_i + 1;
        while col_j < v_uniform_cols.len()
            && v_uniform_cols[col_j].0 == v_uniform_cols[col_j - 1].0 + 1
            && max_channel_diff(v_uniform_cols[col_j].1, v_uniform_cols[col_i].1) <= 2
        {
            col_j += 1;
        }
        if col_j - col_i <= 10 {
            for &(x, _) in &v_uniform_cols[col_i..col_j] {
                v_line_xs.push(x);
            }
        }
        col_i = col_j;
    }
    // Keep only vertical divider runs that border the track-sheet canvas (`bg`) on at least
    // one immediate side (e.g. Left Panel divider at x=344/516 touching right-pane canvas, or
    // right inspector divider at x=799/1438 touching left-pane canvas). This filters out small
    // internal `bg_surface` gutters buried deep inside the Left Settings Panel while preserving
    // strict 1 px vs 2+ px / anti-aliased detection on every real pane divider.
    let is_canvas_bg_col = |x: u32| -> bool {
        let mut bg_count = 0usize;
        for y in y0..y1 {
            let p = img.get_pixel(x, y);
            if max_channel_diff([p[0], p[1], p[2]], bg) < 4 {
                bg_count += 1;
            }
        }
        bg_count * 100 >= span_h * 75
    };
    let vertical_divider_runs: Vec<(u32, u32)> = contiguous_runs(&v_line_xs)
        .into_iter()
        .filter(|&(start, len)| {
            let touches_left_bg = start > 0 && is_canvas_bg_col(start - 1);
            let touches_right_bg = start + len < w && is_canvas_bg_col(start + len);
            touches_left_bg || touches_right_bg
        })
        .collect();

    B5PixelReport {
        width: w,
        height: h,
        bg_rgb: bg,
        horizontal_dividers,
        vertical_divider_runs,
    }
}

/// Pure-Rust Judgment Point A pixel analyzer (`V6 = 1120×760 @ 100%` preset modal outer box = `552×580 px`, Matrix v2.2).
pub fn analyze_judgment_point_a_modal(
    img: &RgbaImage,
    is_paper: bool,
) -> Result<OutlineBoxReport, String> {
    let w = img.width();
    let h = img.height();
    if w < 900 || h < 700 {
        return Err(format!("expected V6 1120x760 PNG, got {w}x{h}"));
    }
    // Sample dimmed backdrop near top-left outside the centered modal.
    let backdrop = {
        let p = img.get_pixel(20, 20);
        [p[0], p[1], p[2]]
    };
    let is_modal_pixel = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let rgb = [p[0], p[1], p[2]];
        if is_paper {
            max_channel_diff(rgb, backdrop) >= 18 && rgb[0] >= 220 && rgb[1] >= 218 && rgb[2] >= 210
        } else {
            max_channel_diff(rgb, backdrop) >= 10
                && (rgb[0] as u16 + rgb[1] as u16 + rgb[2] as u16) > 52
        }
    };

    // Centered modal spans roughly x in [250..870], y in [70..690]. Use a threshold of 240 px
    // (well under the 552×564 modal span so rows/cols containing bold headings or full-width
    // TextEdit borders stay contiguous, while far above any dimmed-backdrop noise).
    let mut modal_rows = Vec::new();
    for y in 60..h.saturating_sub(60) {
        let count = (250..870.min(w)).filter(|&x| is_modal_pixel(x, y)).count();
        if count >= 240 {
            modal_rows.push(y);
        }
    }
    let mut modal_cols = Vec::new();
    for x in 240..880.min(w) {
        let count = (70..690.min(h)).filter(|&y| is_modal_pixel(x, y)).count();
        if count >= 240 {
            modal_cols.push(x);
        }
    }
    // Merge gaps <= 6 px (internal 1 px dividers or TextEdit borders inside the modal), then take
    // the longest contiguous run on each axis so unrelated UI bars outside the backdrop (e.g.
    // bottom execution bar) cannot extend the measured modal bounding box.
    let merge_and_longest = |pts: &[u32], max_gap: u32| -> Option<(u32, u32)> {
        let mut iter = pts.iter().copied();
        let mut start = iter.next()?;
        let mut prev = start;
        let mut best = (start, 1_u32);
        for pt in iter {
            if pt <= prev + max_gap + 1 {
                prev = pt;
            } else {
                let len = prev - start + 1;
                if len > best.1 {
                    best = (start, len);
                }
                start = pt;
                prev = pt;
            }
        }
        let len = prev - start + 1;
        if len > best.1 {
            best = (start, len);
        }
        Some(best)
    };
    let Some((mut y0, y_len)) = merge_and_longest(&modal_rows, 6) else {
        return Err("preset modal horizontal edges not found".to_owned());
    };
    let mut y1 = y0 + y_len - 1;
    let Some((mut x0, x_len)) = merge_and_longest(&modal_cols, 6) else {
        return Err("preset modal vertical edges not found".to_owned());
    };
    let mut x1 = x0 + x_len - 1;

    // In Paper mode the modal's 1 px outer stroke is darker than its bright interior fill, so the
    // interior mask stops 1 px inside each edge. Include an immediately adjacent 1 px line if it
    // is a uniform border stroke distinct from the outside pixel.
    if is_paper {
        let is_uniform_h_border = |by: u32, out_y: u32, lo: u32, hi: u32| -> bool {
            let span = (hi - lo + 1) as usize;
            let mut counts: BTreeMap<[u8; 3], usize> = BTreeMap::new();
            let mut diff_outside = 0usize;
            for x in lo..=hi {
                let bp = img.get_pixel(x, by);
                let op = img.get_pixel(x, out_y);
                let brgb = [bp[0], bp[1], bp[2]];
                let orgb = [op[0], op[1], op[2]];
                *counts.entry(brgb).or_insert(0) += 1;
                if max_channel_diff(brgb, orgb) >= 6 {
                    diff_outside += 1;
                }
            }
            let max_same = counts.values().copied().max().unwrap_or(0);
            max_same * 100 >= span * 75 && diff_outside * 100 >= span * 70
        };
        let is_uniform_v_border = |bx: u32, out_x: u32, lo: u32, hi: u32| -> bool {
            let span = (hi - lo + 1) as usize;
            let mut counts: BTreeMap<[u8; 3], usize> = BTreeMap::new();
            let mut diff_outside = 0usize;
            for y in lo..=hi {
                let bp = img.get_pixel(bx, y);
                let op = img.get_pixel(out_x, y);
                let brgb = [bp[0], bp[1], bp[2]];
                let orgb = [op[0], op[1], op[2]];
                *counts.entry(brgb).or_insert(0) += 1;
                if max_channel_diff(brgb, orgb) >= 6 {
                    diff_outside += 1;
                }
            }
            let max_same = counts.values().copied().max().unwrap_or(0);
            max_same * 100 >= span * 75 && diff_outside * 100 >= span * 70
        };
        let inner_x0 = x0;
        let inner_x1 = x1;
        let inner_y0 = y0;
        let inner_y1 = y1;
        if y0 >= 2 && is_uniform_h_border(y0 - 1, y0 - 2, inner_x0, inner_x1) {
            y0 -= 1;
        }
        if y1 + 2 < h && is_uniform_h_border(y1 + 1, y1 + 2, inner_x0, inner_x1) {
            y1 += 1;
        }
        if x0 >= 2 && is_uniform_v_border(x0 - 1, x0 - 2, inner_y0, inner_y1) {
            x0 -= 1;
        }
        if x1 + 2 < w && is_uniform_v_border(x1 + 1, x1 + 2, inner_y0, inner_y1) {
            x1 += 1;
        }
    }

    Ok(OutlineBoxReport {
        x0,
        x1,
        y0,
        y1,
        width: x1 - x0 + 1,
        height: y1 - y0 + 1,
    })
}

/// Pure-Rust R4 empty-Convert drag-hover drop-zone outline analyzer (`SC-02` at `V6 = 1120×760`).
///
/// Unlike a raw signal-pixel count (which false-passes on non-hover `SC-01` because the left
/// settings panel and diagram already contain cyan/teal pixels), this scans ONLY the right empty
/// canvas (`x >= 352`) for the hollow 2 px `p.signal` rectangular drop-zone border (`520×132 px`,
/// `RADIUS_SURFACE = 6`). Normal non-hover `SC-01` draws a neutral gray border and a 28 px-tall
/// diagram track, so it fails deterministically.
pub fn analyze_convert_empty_drop_outline_4px_grid(
    img: &RgbaImage,
    is_paper: bool,
) -> Result<OutlineBoxReport, String> {
    let w = img.width();
    let h = img.height();
    let is_signal = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            b > r + 40 && g > r + 30 && r < 65 && b > 75
        } else {
            g > 150 && b > 180 && r < 110
        }
    };

    // Exclude the 344 px left Convert Settings panel + divider so left-panel signal controls
    // can never masquerade as a drop-zone outline.
    let x_start = 352.min(w);
    let x_end = w;
    let y_start = 48.min(h);
    let y_end = 710.min(h);

    // The 132 px drop-zone vertical edges (minus 6 px rounded corners) yield ~120 signal pixels
    // per column, whereas the 28 px diagram bar above can yield at most ~28.
    let longest_vertical_signal_run = |x: u32| -> Option<(u32, u32)> {
        let mut best: Option<(u32, u32)> = None;
        let mut y = y_start;
        while y < y_end {
            if is_signal(x, y) {
                let start = y;
                while y < y_end && is_signal(x, y) {
                    y += 1;
                }
                let end = y - 1;
                let len = end - start + 1;
                if best.is_none_or(|(bs, be)| len > be - bs + 1) {
                    best = Some((start, end));
                }
            } else {
                y += 1;
            }
        }
        best
    };

    let mut cols: Vec<(u32, u32, u32)> = Vec::new();
    for x in x_start..x_end {
        if let Some((vy0, vy1)) = longest_vertical_signal_run(x) {
            if vy1 - vy0 + 1 >= 90 {
                cols.push((x, vy0, vy1));
            }
        }
    }
    let (Some(&(x0, l_vy0, l_vy1)), Some(&(x1, r_vy0, r_vy1))) = (cols.first(), cols.last()) else {
        return Err("convert empty drop-zone vertical signal borders not found".to_owned());
    };
    let box_w = x1.saturating_sub(x0) + 1;
    if box_w < 400 {
        return Err(format!(
            "convert empty drop-zone vertical borders too close (width={box_w})"
        ));
    }

    // Restrict the horizontal top/bottom border scan to the immediate vertical span of the left
    // and right borders (+/- 10 px for the 6 px rounded corners) so the before->after diagram
    // track painted above the drop zone cannot be mistaken for the drop box's top edge.
    let v_top = l_vy0.min(r_vy0);
    let v_bot = l_vy1.max(r_vy1);
    let h_scan_start = v_top.saturating_sub(10).max(y_start);
    let h_scan_end = (v_bot + 10).min(y_end.saturating_sub(1));

    // Horizontal top and bottom borders inside `[x0..=x1]` (520 px minus 12 px rounded corners).
    let mut rows = Vec::new();
    for y in h_scan_start..=h_scan_end {
        let count = (x0..=x1).filter(|&x| is_signal(x, y)).count();
        if count >= 420 {
            rows.push(y);
        }
    }
    let (Some(&y0), Some(&y1)) = (rows.first(), rows.last()) else {
        return Err("convert empty drop-zone horizontal signal borders not found".to_owned());
    };
    if y0 > v_top || v_top.saturating_sub(y0) > 10 || y1 < v_bot || y1.saturating_sub(v_bot) > 10 {
        return Err(format!(
            "convert empty drop-zone horizontal borders ({y0}..={y1}) do not close vertical borders ({v_top}..={v_bot})"
        ));
    }
    let box_h = y1.saturating_sub(y0) + 1;
    if box_h < 96 {
        return Err(format!(
            "convert empty drop-zone horizontal borders too close (height={box_h})"
        ));
    }

    // Confirm the interior is hollow (surface background, not a solid signal-filled block).
    let mid_y = (y0 + y1) / 2;
    let inner_x0 = (x0 + 16).min(x1);
    let inner_x1 = x1.saturating_sub(16).max(inner_x0);
    let inner_span = (inner_x1 - inner_x0 + 1) as usize;
    let inner_signal = (inner_x0..=inner_x1)
        .filter(|&x| is_signal(x, mid_y))
        .count();
    if inner_signal * 10 > inner_span * 3 {
        return Err(format!(
            "convert empty drop-zone interior unexpectedly signal-filled ({inner_signal}/{inner_span})"
        ));
    }

    Ok(OutlineBoxReport {
        x0,
        x1,
        y0,
        y1,
        width: box_w,
        height: box_h,
    })
}

/// Pure-Rust R4 drag-hover outline pixel analyzer (`V6 = 1120×760 @ 100%`, checks `width % 4 == 0 && height % 4 == 0`).
pub fn analyze_drag_outline_4px_grid(
    img: &RgbaImage,
    is_paper: bool,
) -> Result<OutlineBoxReport, String> {
    let w = img.width();
    let h = img.height();
    let is_signal = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            b > r + 40 && g > r + 30 && r < 65 && b > 75
        } else {
            g > 150 && b > 180 && r < 110
        }
    };

    let y_start = 48.min(h);
    let y_end = 710.min(h);
    let x_end = w;
    let mut rows = Vec::new();
    for y in y_start..y_end {
        let count = (0..x_end).filter(|&x| is_signal(x, y)).count();
        if count > 450 {
            rows.push(y);
        }
    }
    let mut cols = Vec::new();
    for x in 0..x_end {
        let count = (y_start..y_end).filter(|&y| is_signal(x, y)).count();
        if count > 350 {
            cols.push(x);
        }
    }
    let (Some(&y0), Some(&y1)) = (rows.first(), rows.last()) else {
        return Err("drag outline horizontal segments not found".to_owned());
    };
    let (Some(&x0), Some(&x1)) = (cols.first(), cols.last()) else {
        return Err("drag outline vertical segments not found".to_owned());
    };
    Ok(OutlineBoxReport {
        x0,
        x1,
        y0,
        y1,
        width: x1 - x0 + 1,
        height: y1 - y0 + 1,
    })
}

/// Pure-Rust R3 FLAC stamp pixel overflow analyzer (replaces `check_r3_flac_stamp` in Python).
pub fn analyze_r3_flac_stamp(
    img: &RgbaImage,
    is_paper: bool,
    zoom_pct: u32,
) -> Result<StampPixelReport, String> {
    let w = img.width();
    let h = img.height();
    let is_border = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            b > r + 30 && g > r + 20 && r < 85
        } else {
            b > r + 30 && g > r + 20 && b > 95
        }
    };
    let is_text = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0], p[1], p[2]);
        if is_paper {
            r < 65 && g < 75 && b < 90
        } else {
            r > 180 && g > 190 && b > 200
        }
    };

    let (y_lo, y_hi) = if zoom_pct >= 140 {
        (240.min(h), 450.min(h))
    } else if zoom_pct >= 120 {
        (210.min(h), 440.min(h))
    } else {
        // Row 1 in v2/v3 ConvertFocus sits below header (48) + toolbar (40) + table header (28) ~= y 120..160.
        (110.min(h), 290.min(h))
    };
    let x_lo = ((w as f32 * 0.55) as u32).min(w);
    let x_hi = ((w as f32 * 0.99) as u32).min(w);
    let min_v_px = if zoom_pct >= 140 { 18 } else { 14 };

    let mut border_cols = Vec::new();
    for x in x_lo..x_hi {
        let count = (y_lo..y_hi).filter(|&y| is_border(x, y)).count();
        if count >= min_v_px {
            border_cols.push(x);
        }
    }
    let runs = contiguous_runs(&border_cols);
    if runs.len() >= 2 {
        // Bordered stamp path (Tag Edit / synthetic tests): rightmost pair of vertical borders
        // belongs to the 4th stamp (FLAC).
        let left_x = runs[runs.len() - 2].0;
        let right_x = runs[runs.len() - 1].0 + runs[runs.len() - 1].1 - 1;
        let ys: Vec<u32> = (y_lo..y_hi).filter(|&y| is_border(left_x, y)).collect();
        let (Some(&top_y), Some(&bot_y)) = (ys.first(), ys.last()) else {
            return Err("FLAC stamp vertical bounds not found".to_owned());
        };
        let mut max_text_x = None;
        let scan_y0 = (top_y + 4).min(bot_y);
        let scan_y1 = bot_y.saturating_sub(3);
        let scan_x0 = (left_x + 4).min(w);
        let scan_x1 = (right_x + 12).min(w);
        for x in scan_x0..scan_x1 {
            if (scan_y0..scan_y1).any(|y| is_text(x, y)) {
                max_text_x = Some(x);
            }
        }
        let overflow_px = match max_text_x {
            Some(tx) => tx as i32 - right_x as i32,
            None => 0,
        };
        return Ok(StampPixelReport {
            left_x,
            right_x,
            top_y,
            bot_y,
            max_text_x,
            overflow_px,
        });
    }

    // Borderless v2/v3 Convert 4-format output status path (`T2-09`, AC6: Row 1 has 4 slots in
    // strict order `✓ WAV` | `× MP3` | `× OGG` | `✓ FLAC` before the `⋯` row menu).
    // M5 hardening: explicitly identifies Row 1 and Slot 4 (`✓ FLAC`) via all 4 slots + real
    // multi-glyph `FLAC` ink dimensions so erasing `✓ FLAC` or injecting synthetic dots fails.
    let zoom = zoom_pct as f32 / 100.0;
    let is_success_green = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            g > r + 24 && g > b + 12 && g > 85
        } else {
            g > r + 28 && g > b + 16 && g > 120
        }
    };
    let is_failure_red = |x: u32, y: u32| -> bool {
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            r > g + 35 && r > b + 35 && r > 120
        } else {
            r > g + 40 && r > b + 40 && r > 140
        }
    };
    let is_status_text_glyph = |x: u32, y: u32| -> bool {
        if is_success_green(x, y) || is_failure_red(x, y) {
            return false;
        }
        let p = img.get_pixel(x, y);
        let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
        if is_paper {
            r < 110 && g < 115 && b < 130
        } else {
            r > 120 && g > 135 && b > 150
        }
    };
    let merge_runs = |vals: &[u32], max_gap: u32| -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        for &v in vals {
            if let Some(last) = out.last_mut() {
                let end = last.0 + last.1 - 1;
                if v <= end + max_gap {
                    last.1 = v - last.0 + 1;
                    continue;
                }
            }
            out.push((v, 1));
        }
        out
    };

    let row_h = (36.0 * zoom).round() as u32;
    let x_search_lo = ((w as f32 * 0.45) as u32).min(w);
    let menu_margin = (44.0 * zoom).round() as u32;
    let slot_right = w.saturating_sub(menu_margin);
    let mut green_ys = Vec::new();
    for y in y_lo..y_hi {
        if (x_search_lo..slot_right).any(|x| is_success_green(x, y)) {
            green_ys.push(y);
        }
    }
    let y_runs = merge_runs(&green_ys, 2);
    let Some(&(first_gy0, first_gh)) = y_runs.first() else {
        return Err("borderless Row 1 ✓ status icons not found".to_owned());
    };
    let min_check_h = (4.0 * zoom).round().max(4.0) as u32;
    let max_check_h = (14.0 * zoom).round() as u32;
    if first_gh < min_check_h || first_gh > max_check_h {
        return Err(format!(
            "Row 1 ✓ icon height {first_gh}px outside [{min_check_h}..={max_check_h}]"
        ));
    }
    let row_top = first_gy0.saturating_sub((row_h / 3).max(4));
    let row_bot = (first_gy0 + first_gh + (row_h / 3).max(4)).min(h);

    let mut green_xs = Vec::new();
    for x in x_search_lo..slot_right {
        if (row_top..row_bot).any(|y| is_success_green(x, y)) {
            green_xs.push(x);
        }
    }
    let x_runs = merge_runs(&green_xs, 2);
    if x_runs.len() < 2 {
        return Err(format!(
            "Row 1 requires both Slot 1 (✓ WAV) and Slot 4 (✓ FLAC) green ✓ icons; found {}",
            x_runs.len()
        ));
    }
    let (wav_x0, wav_w) = x_runs[0];
    let (flac_x0, flac_w) = x_runs[x_runs.len() - 1];
    let min_check_w = (4.0 * zoom).round().max(4.0) as u32;
    let max_check_w = (14.0 * zoom).round() as u32;
    if wav_w < min_check_w || wav_w > max_check_w || flac_w < min_check_w || flac_w > max_check_w {
        return Err(format!(
            "Row 1 ✓ icon widths (WAV={wav_w}px, FLAC={flac_w}px) outside [{min_check_w}..={max_check_w}]"
        ));
    }

    // Verify 4-format pitch between Slot 1 (WAV) and Slot 4 (FLAC)
    let slot_pitch = flac_x0.saturating_sub(wav_x0) as f32 / 3.0;
    let min_pitch = 42.0 * zoom;
    let max_pitch = 66.0 * zoom;
    if slot_pitch < min_pitch || slot_pitch > max_pitch {
        return Err(format!(
            "Row 1 4-format slot pitch {slot_pitch:.1}px (WAV x={wav_x0} -> FLAC x={flac_x0}) outside [{min_pitch:.1}..={max_pitch:.1}]"
        ));
    }

    // Verify Slot 2 (`× MP3`) and Slot 3 (`× OGG`) sit strictly between Slot 1 and Slot 4
    let mid_lo = (wav_x0 + wav_w + 1).min(flac_x0);
    let mut red_xs = Vec::new();
    for x in mid_lo..flac_x0 {
        if (row_top..row_bot).any(|y| is_failure_red(x, y)) {
            red_xs.push(x);
        }
    }
    let red_merge_gap = (12.0 * zoom).round().max(6.0) as u32;
    let red_clusters: Vec<(u32, u32)> = merge_runs(&red_xs, red_merge_gap)
        .into_iter()
        .filter(|&(_, cw)| cw >= (22.0 * zoom).round() as u32)
        .collect();
    if red_clusters.len() != 2 {
        return Err(format!(
            "Row 1 requires exactly 2 red failure slots (× MP3, × OGG) between WAV and FLAC; found {red_clusters:?}"
        ));
    }

    // Verify Slot 4 (`✓ FLAC`) actually sits in the 4th slot right before `slot_right`
    let flac_room = slot_right.saturating_sub(flac_x0);
    let min_flac_room = (30.0 * zoom).round() as u32;
    let max_flac_room = (72.0 * zoom).round() as u32;
    if flac_room < min_flac_room || flac_room > max_flac_room {
        return Err(format!(
            "Row 1 Slot 4 FLAC x={flac_x0} distance to slot_right={slot_right} is {flac_room}px (expected [{min_flac_room}..={max_flac_room}])"
        ));
    }

    let left_x = flac_x0;
    let right_x = slot_right;
    let text_scan_start = (flac_x0 + flac_w + 1).min(w);
    let text_scan_end = (slot_right + (8.0 * zoom).round() as u32).min(w);
    let mut text_min_x: Option<u32> = None;
    let mut text_max_x: Option<u32> = None;
    let mut text_min_y: Option<u32> = None;
    let mut text_max_y: Option<u32> = None;
    let mut text_px_count = 0usize;
    for x in text_scan_start..text_scan_end {
        for y in row_top..row_bot {
            if is_status_text_glyph(x, y) {
                text_px_count += 1;
                text_min_x = Some(text_min_x.map_or(x, |m| m.min(x)));
                text_max_x = Some(text_max_x.map_or(x, |m| m.max(x)));
                text_min_y = Some(text_min_y.map_or(y, |m| m.min(y)));
                text_max_y = Some(text_max_y.map_or(y, |m| m.max(y)));
            }
        }
    }
    let (Some(tx0), Some(tx1), Some(ty0), Some(ty1)) =
        (text_min_x, text_max_x, text_min_y, text_max_y)
    else {
        return Err("Row 1 Slot 4 FLAC text glyphs not found".to_owned());
    };
    let text_w = tx1 - tx0 + 1;
    let text_h = ty1 - ty0 + 1;
    let min_text_w = (20.0 * zoom).round() as u32;
    let min_text_h = (6.0 * zoom).round() as u32;
    let min_text_px = (35.0 * zoom * zoom).round() as usize;
    if text_w < min_text_w || text_h < min_text_h || text_px_count < min_text_px {
        return Err(format!(
            "Row 1 Slot 4 FLAC glyphs too small/sparse: {text_w}x{text_h}px ({text_px_count} px; need >={min_text_w}x{min_text_h}px & >={min_text_px} px)"
        ));
    }
    let overflow_px = tx1 as i32 - right_x as i32;
    Ok(StampPixelReport {
        left_x,
        right_x,
        top_y: row_top,
        bot_y: row_bot,
        max_text_x: Some(tx1),
        overflow_px,
    })
}

/// Pure-Rust contact sheet generator (replaces `contact-sheets.py` / `capture_stage4.rs sheet`).
pub fn compose_contact_sheet(
    inputs: &[PathBuf],
    out_path: &Path,
    cols: u32,
    scale_pct: u32,
) -> Result<(), String> {
    if inputs.is_empty() || cols == 0 || scale_pct == 0 {
        return Err(
            "compose_contact_sheet requires non-empty inputs, cols > 0, scale_pct > 0".to_owned(),
        );
    }
    let mut imgs = Vec::with_capacity(inputs.len());
    for p in inputs {
        let raw = image::open(p)
            .map_err(|e| format!("open {}: {e}", p.display()))?
            .to_rgba8();
        let rw = (raw.width() * scale_pct / 100).max(1);
        let rh = (raw.height() * scale_pct / 100).max(1);
        imgs.push(imageops::resize(
            &raw,
            rw,
            rh,
            imageops::FilterType::Triangle,
        ));
    }
    let cell_w = imgs.iter().map(RgbaImage::width).max().unwrap_or(1) + 8;
    let cell_h = imgs.iter().map(RgbaImage::height).max().unwrap_or(1) + 8;
    let rows = (imgs.len() as u32).div_ceil(cols);
    let mut canvas =
        RgbaImage::from_pixel(cell_w * cols, cell_h * rows, Rgba([128, 128, 128, 255]));
    for (idx, img) in imgs.iter().enumerate() {
        let x = (idx as u32 % cols) * cell_w + 4;
        let y = (idx as u32 / cols) * cell_h + 4;
        imageops::overlay(&mut canvas, img, i64::from(x), i64::from(y));
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    canvas
        .save(out_path)
        .map_err(|e| format!("save {}: {e}", out_path.display()))
}

/// Pure-Rust nearest-neighbor crop helper (replaces `capture_stage4.rs crop`).
pub fn crop_zoom_nearest(
    input: &Path,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    scale: u32,
    out_path: &Path,
) -> Result<(), String> {
    if w == 0 || h == 0 || scale == 0 {
        return Err("crop dimensions and scale must be > 0".to_owned());
    }
    let raw = image::open(input)
        .map_err(|e| format!("open {}: {e}", input.display()))?
        .to_rgba8();
    let sub = imageops::crop_imm(
        &raw,
        x,
        y,
        w.min(raw.width().saturating_sub(x)),
        h.min(raw.height().saturating_sub(y)),
    )
    .to_image();
    let big = imageops::resize(
        &sub,
        sub.width() * scale,
        sub.height() * scale,
        imageops::FilterType::Nearest,
    );
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    big.save(out_path)
        .map_err(|e| format!("save {}: {e}", out_path.display()))
}

// ============================================================================
// 3.5 Pure-Rust B11 Windows Icon Multi-Size Pixel Verifier & Contact Sheets
// ============================================================================

/// Expected 7 Windows ICO sizes for NomaYeah v2 (`assets/icons/icon.ico`).
pub const B11_EXPECTED_ICO_SIZES: [u32; 7] = [256, 128, 64, 48, 32, 24, 16];

/// Per-image B11 multi-size icon pixel & visibility report.
#[derive(Debug, Clone)]
pub struct B11IconEntryReport {
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub corners_transparent: bool,
    pub opaque_bbox: Option<(u32, u32, u32, u32)>,
    pub fill_ratio_w: f32,
    pub fill_ratio_h: f32,
    pub center_offset_ratio: f32,
    pub min_bg_contrast_coverage: f32,
    pub min_cvd_luma_span: f32,
}

impl B11IconEntryReport {
    pub fn passes(&self) -> bool {
        self.corners_transparent
            && self.opaque_bbox.is_some()
            && self.fill_ratio_w >= 0.65
            && self.fill_ratio_h >= 0.65
            && self.center_offset_ratio <= 0.12
            && self.min_bg_contrast_coverage >= 0.30
            && self.min_cvd_luma_span >= 0.35
    }
}

/// Complete B11 icon audit report across `icon.ico` (7 sizes), `128x128.png`, and `source.png`.
#[derive(Debug, Clone)]
pub struct B11IconAuditReport {
    pub entries: Vec<B11IconEntryReport>,
    pub ico_128_matches_png: bool,
    pub errors: Vec<String>,
}

impl B11IconAuditReport {
    pub fn passes(&self) -> bool {
        self.errors.is_empty()
            && self.ico_128_matches_png
            && self.entries.len() == 9
            && self.entries.iter().all(B11IconEntryReport::passes)
    }
}

const B11_BACKGROUNDS: [(&str, [u8; 3]); 4] = [
    ("dark_taskbar", [0x1C, 0x1C, 0x1C]),
    ("light_taskbar", [0xF3, 0xF3, 0xF3]),
    ("ink_ui", [0x0B, 0x13, 0x22]),
    ("paper_ui", [0xF5, 0xF2, 0xEB]),
];

const B11_MACHADO_P: [[f64; 3]; 3] = [
    [0.152286, 1.052583, -0.204868],
    [0.114503, 0.786281, 0.099216],
    [-0.003882, -0.048116, 1.051998],
];
const B11_MACHADO_D: [[f64; 3]; 3] = [
    [0.367322, 0.860646, -0.227968],
    [0.280085, 0.672501, 0.047413],
    [-0.011820, 0.042940, 0.968881],
];
const B11_MACHADO_T: [[f64; 3]; 3] = [
    [1.255528, -0.076749, -0.178779],
    [-0.078411, 0.930809, 0.147602],
    [0.004733, 0.691367, 0.303900],
];

fn srgb_u8_to_lin(c: u8) -> f64 {
    let x = f64::from(c) / 255.0;
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

fn lin_to_srgb_u8(v: f64) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let s = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

fn simulate_cvd_rgb(rgb: [u8; 3], mat: [[f64; 3]; 3]) -> [u8; 3] {
    let lr = srgb_u8_to_lin(rgb[0]);
    let lg = srgb_u8_to_lin(rgb[1]);
    let lb = srgb_u8_to_lin(rgb[2]);
    let nr = mat[0][0] * lr + mat[0][1] * lg + mat[0][2] * lb;
    let ng = mat[1][0] * lr + mat[1][1] * lg + mat[1][2] * lb;
    let nb = mat[2][0] * lr + mat[2][1] * lg + mat[2][2] * lb;
    [lin_to_srgb_u8(nr), lin_to_srgb_u8(ng), lin_to_srgb_u8(nb)]
}

fn luma_01(rgb: [u8; 3]) -> f32 {
    (0.2126 * f32::from(rgb[0]) + 0.7152 * f32::from(rgb[1]) + 0.0722 * f32::from(rgb[2])) / 255.0
}

fn composite_over_bg(px: Rgba<u8>, bg: [u8; 3]) -> [u8; 3] {
    let a = f32::from(px[3]) / 255.0;
    let inv = 1.0 - a;
    [
        (f32::from(px[0]) * a + f32::from(bg[0]) * inv).round() as u8,
        (f32::from(px[1]) * a + f32::from(bg[1]) * inv).round() as u8,
        (f32::from(px[2]) * a + f32::from(bg[2]) * inv).round() as u8,
    ]
}

/// Decodes all entries from a Windows `.ico` binary (both PNG-encoded and 32-bit BGRA BMP DIB +
/// 1-bpp AND mask entries) in pure Rust and validates mask consistency.
pub fn decode_windows_ico_entries(bytes: &[u8]) -> Result<Vec<(u32, RgbaImage)>, String> {
    if bytes.len() < 6 {
        return Err("ICO file truncated (< 6 bytes)".to_owned());
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let ico_type = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err(format!(
            "invalid ICO header: reserved={reserved}, type={ico_type}, count={count}"
        ));
    }
    let dir_end = 6 + count * 16;
    if bytes.len() < dir_end {
        return Err("ICO directory truncated".to_owned());
    }
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let off = 6 + idx * 16;
        let w = if bytes[off] == 0 {
            256_u32
        } else {
            u32::from(bytes[off])
        };
        let h = if bytes[off + 1] == 0 {
            256_u32
        } else {
            u32::from(bytes[off + 1])
        };
        if w != h {
            return Err(format!("ICO entry {idx} non-square: {w}x{h}"));
        }
        let payload_len = u32::from_le_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]) as usize;
        let payload_off = u32::from_le_bytes([
            bytes[off + 12],
            bytes[off + 13],
            bytes[off + 14],
            bytes[off + 15],
        ]) as usize;
        let payload = bytes
            .get(payload_off..payload_off.saturating_add(payload_len))
            .ok_or_else(|| format!("ICO entry {idx} ({w}x{h}) slice out of bounds"))?;
        let img = if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
            let decoded = image::load_from_memory_with_format(payload, image::ImageFormat::Png)
                .map_err(|e| format!("ICO PNG entry {idx} ({w}x{h}): {e}"))?
                .to_rgba8();
            if decoded.width() != w || decoded.height() != h {
                return Err(format!(
                    "ICO PNG entry {idx} declared {w}x{h}, decoded {}x{}",
                    decoded.width(),
                    decoded.height()
                ));
            }
            decoded
        } else {
            if payload.len() < 40 {
                return Err(format!("ICO BMP DIB entry {idx} truncated (< 40 bytes)"));
            }
            let bi_size =
                u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
            let bi_w = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bi_h = i32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
            let bi_bpp = u16::from_le_bytes([payload[14], payload[15]]);
            if bi_w != w as i32 || bi_h != (h * 2) as i32 || bi_bpp != 32 {
                return Err(format!(
                    "ICO DIB entry {idx} unexpected header: {bi_w}x{bi_h} @{bi_bpp}bpp (expected {w}x{} @32bpp)",
                    h * 2
                ));
            }
            let xor_len = (w * h * 4) as usize;
            let and_row_stride = (w.div_ceil(32) * 4) as usize;
            let and_len = and_row_stride * h as usize;
            let xor_slice = payload
                .get(bi_size..bi_size + xor_len)
                .ok_or_else(|| format!("ICO DIB entry {idx} XOR plane out of bounds"))?;
            let and_slice = payload
                .get(bi_size + xor_len..bi_size + xor_len + and_len)
                .ok_or_else(|| format!("ICO DIB entry {idx} AND mask out of bounds"))?;
            let mut rgba = RgbaImage::new(w, h);
            for y in 0..h {
                let src_row = (h - 1 - y) as usize; // bottom-up DIB
                for x in 0..w {
                    let px_off = (src_row * w as usize + x as usize) * 4;
                    let b = xor_slice[px_off];
                    let g = xor_slice[px_off + 1];
                    let r = xor_slice[px_off + 2];
                    let a = xor_slice[px_off + 3];
                    let mask_byte = and_slice[src_row * and_row_stride + (x as usize / 8)];
                    let mask_bit = (mask_byte >> (7 - (x % 8))) & 1;
                    if a == 0 && mask_bit == 0 {
                        return Err(format!(
                            "ICO DIB entry {idx} ({w}x{h}) at ({x},{y}): alpha=0 but AND mask bit=0"
                        ));
                    }
                    rgba.put_pixel(x, y, Rgba([r, g, b, a]));
                }
            }
            rgba
        };
        out.push((w, img));
    }
    Ok(out)
}

/// Evaluates a single RGBA icon image against Matrix v2.0 B11 pixel criteria:
/// non-tile transparent corners, optical centering, dark/light taskbar & UI visibility,
/// and Machado 2009 CVD 3-type / grayscale luminance separation.
pub fn analyze_b11_icon_image(label: &str, img: &RgbaImage) -> B11IconEntryReport {
    let w = img.width();
    let h = img.height();
    let corners_transparent = w >= 2
        && h >= 2
        && img.get_pixel(0, 0)[3] == 0
        && img.get_pixel(w - 1, 0)[3] == 0
        && img.get_pixel(0, h - 1)[3] == 0
        && img.get_pixel(w - 1, h - 1)[3] == 0;

    let mut min_x = w;
    let mut max_x = 0_u32;
    let mut min_y = h;
    let mut max_y = 0_u32;
    let mut opaque_pixels: Vec<Rgba<u8>> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let px = *img.get_pixel(x, y);
            if px[3] >= 128 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                opaque_pixels.push(px);
            }
        }
    }
    let opaque_bbox = (!opaque_pixels.is_empty()).then_some((min_x, min_y, max_x, max_y));
    let (fill_ratio_w, fill_ratio_h, center_offset_ratio) = match opaque_bbox {
        Some((x0, y0, x1, y1)) => {
            let bw = (x1 - x0 + 1) as f32;
            let bh = (y1 - y0 + 1) as f32;
            let cx = (x0 + x1) as f32 * 0.5;
            let cy = (y0 + y1) as f32 * 0.5;
            let dx = ((cx - (w - 1) as f32 * 0.5) / w as f32).abs();
            let dy = ((cy - (h - 1) as f32 * 0.5) / h as f32).abs();
            (bw / w as f32, bh / h as f32, dx.max(dy))
        }
        None => (0.0, 0.0, 1.0),
    };

    let min_bg_contrast_coverage = if opaque_pixels.is_empty() {
        0.0
    } else {
        B11_BACKGROUNDS
            .iter()
            .map(|&(_, bg)| {
                let contrasting = opaque_pixels
                    .iter()
                    .filter(|&&px| max_channel_diff(composite_over_bg(px, bg), bg) >= 40)
                    .count();
                contrasting as f32 / opaque_pixels.len() as f32
            })
            .fold(1.0_f32, f32::min)
    };

    let luma_span = |transform: fn([u8; 3]) -> [u8; 3]| -> f32 {
        if opaque_pixels.is_empty() {
            return 0.0;
        }
        let mut lo = 1.0_f32;
        let mut hi = 0.0_f32;
        for &px in &opaque_pixels {
            let lum = luma_01(transform([px[0], px[1], px[2]]));
            lo = lo.min(lum);
            hi = hi.max(lum);
        }
        hi - lo
    };
    let min_cvd_luma_span = [
        luma_span(|rgb| rgb),
        luma_span(|rgb| simulate_cvd_rgb(rgb, B11_MACHADO_P)),
        luma_span(|rgb| simulate_cvd_rgb(rgb, B11_MACHADO_D)),
        luma_span(|rgb| simulate_cvd_rgb(rgb, B11_MACHADO_T)),
    ]
    .into_iter()
    .fold(1.0_f32, f32::min);

    B11IconEntryReport {
        label: label.to_owned(),
        width: w,
        height: h,
        corners_transparent,
        opaque_bbox,
        fill_ratio_w,
        fill_ratio_h,
        center_offset_ratio,
        min_bg_contrast_coverage,
        min_cvd_luma_span,
    }
}

/// Runs the complete Matrix v2.0 B11 audit against `<repo_root>/assets/icons/`.
pub fn analyze_b11_windows_icons(repo_root: &Path) -> Result<B11IconAuditReport, String> {
    let icons_dir = repo_root.join("assets").join("icons");
    let ico_path = icons_dir.join("icon.ico");
    let png128_path = icons_dir.join("128x128.png");
    let source_path = icons_dir.join("source.png");

    let ico_bytes =
        std::fs::read(&ico_path).map_err(|e| format!("read {}: {e}", ico_path.display()))?;
    let ico_entries = decode_windows_ico_entries(&ico_bytes)?;
    let png128 = image::open(&png128_path)
        .map_err(|e| format!("open {}: {e}", png128_path.display()))?
        .to_rgba8();
    let source = image::open(&source_path)
        .map_err(|e| format!("open {}: {e}", source_path.display()))?
        .to_rgba8();

    let mut errors = Vec::new();
    let found_sizes: Vec<u32> = ico_entries.iter().map(|(s, _)| *s).collect();
    for expected in B11_EXPECTED_ICO_SIZES {
        if !found_sizes.contains(&expected) {
            errors.push(format!(
                "icon.ico missing required {expected}x{expected} entry"
            ));
        }
    }
    if found_sizes.len() != B11_EXPECTED_ICO_SIZES.len() {
        errors.push(format!(
            "icon.ico expected {} entries, found {}",
            B11_EXPECTED_ICO_SIZES.len(),
            found_sizes.len()
        ));
    }
    if (png128.width(), png128.height()) != (128, 128) {
        errors.push(format!(
            "128x128.png unexpected dimensions {}x{}",
            png128.width(),
            png128.height()
        ));
    }
    if (source.width(), source.height()) != (1024, 1024) {
        errors.push(format!(
            "source.png unexpected dimensions {}x{}",
            source.width(),
            source.height()
        ));
    }

    let ico_128_matches_png = ico_entries
        .iter()
        .find(|(s, _)| *s == 128)
        .is_some_and(|(_, img)| img.as_raw() == png128.as_raw());
    if !ico_128_matches_png {
        errors.push("icon.ico 128x128 entry does not match assets/icons/128x128.png".to_owned());
    }

    let mut entries = Vec::with_capacity(9);
    for (size, img) in &ico_entries {
        let rep = analyze_b11_icon_image(&format!("icon.ico[{size}x{size}]"), img);
        if !rep.passes() {
            errors.push(format!("B11 icon check failed for {}: {rep:?}", rep.label));
        }
        entries.push(rep);
    }
    for (label, img) in [("128x128.png", &png128), ("source.png", &source)] {
        let rep = analyze_b11_icon_image(label, img);
        if !rep.passes() {
            errors.push(format!("B11 icon check failed for {label}: {rep:?}"));
        }
        entries.push(rep);
    }

    Ok(B11IconAuditReport {
        entries,
        ico_128_matches_png,
        errors,
    })
}

/// Generates pure-Rust B11 visual evidence contact sheets directly from `assets/icons/icon.ico`:
/// 1. `b11-7sizes-1x-4bgs.png` (all 7 ICO sizes at 1x on dark/light taskbar + Ink/Paper UI)
/// 2. `b11-small-4x-4bgs.png` (64/48/32/24/16 px at 4x nearest-neighbor zoom on 4 backgrounds)
/// 3. `b11-cvd-grayscale.png` (64/32/16 px at 3x across Normal, P/D/T CVD, Grayscale on dark/light)
pub fn compose_b11_icon_contact_sheets(
    repo_root: &Path,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let ico_path = repo_root.join("assets").join("icons").join("icon.ico");
    let ico_bytes =
        std::fs::read(&ico_path).map_err(|e| format!("read {}: {e}", ico_path.display()))?;
    let ico_entries = decode_windows_ico_entries(&ico_bytes)?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;

    let composite_icon = |src: &RgbaImage, bg: [u8; 3], scale: u32, cvd: Option<u8>| -> RgbaImage {
        let mut flat = RgbaImage::new(src.width(), src.height());
        for y in 0..src.height() {
            for x in 0..src.width() {
                let mut rgb = composite_over_bg(*src.get_pixel(x, y), bg);
                rgb = match cvd {
                    Some(1) => simulate_cvd_rgb(rgb, B11_MACHADO_P),
                    Some(2) => simulate_cvd_rgb(rgb, B11_MACHADO_D),
                    Some(3) => simulate_cvd_rgb(rgb, B11_MACHADO_T),
                    Some(4) => {
                        let g = (luma_01(rgb) * 255.0).round().clamp(0.0, 255.0) as u8;
                        [g, g, g]
                    }
                    _ => rgb,
                };
                flat.put_pixel(x, y, Rgba([rgb[0], rgb[1], rgb[2], 255]));
            }
        }
        if scale > 1 {
            imageops::resize(
                &flat,
                flat.width() * scale,
                flat.height() * scale,
                imageops::FilterType::Nearest,
            )
        } else {
            flat
        }
    };

    // Sheet 1: 7 sizes at 1x across 4 backgrounds
    let pad = 20_u32;
    let strip_w: u32 = B11_EXPECTED_ICO_SIZES.iter().sum::<u32>() + pad * 8;
    let row_h = 256 + pad * 2;
    let mut sheet1 = RgbaImage::from_pixel(strip_w, row_h * 4, Rgba([0, 0, 0, 255]));
    for (row_idx, &(_, bg)) in B11_BACKGROUNDS.iter().enumerate() {
        let y0 = row_idx as u32 * row_h;
        for y in y0..(y0 + row_h) {
            for x in 0..strip_w {
                sheet1.put_pixel(x, y, Rgba([bg[0], bg[1], bg[2], 255]));
            }
        }
        let mut cursor_x = pad;
        for size in B11_EXPECTED_ICO_SIZES {
            if let Some((_, img)) = ico_entries.iter().find(|(s, _)| *s == size) {
                let rendered = composite_icon(img, bg, 1, None);
                let cy = y0 + (row_h - size) / 2;
                imageops::overlay(&mut sheet1, &rendered, i64::from(cursor_x), i64::from(cy));
            }
            cursor_x += size + pad;
        }
    }
    let p1 = out_dir.join("b11-7sizes-1x-4bgs.png");
    sheet1
        .save(&p1)
        .map_err(|e| format!("save {}: {e}", p1.display()))?;

    // Sheet 2: Small sizes (64, 48, 32, 24, 16) at 4x nearest-neighbor zoom across 4 backgrounds
    let small_sizes = [64_u32, 48, 32, 24, 16];
    let s2_w: u32 = small_sizes.iter().map(|s| s * 4).sum::<u32>() + pad * 6;
    let s2_row_h = 64 * 4 + pad * 2;
    let mut sheet2 = RgbaImage::from_pixel(s2_w, s2_row_h * 4, Rgba([0, 0, 0, 255]));
    for (row_idx, &(_, bg)) in B11_BACKGROUNDS.iter().enumerate() {
        let y0 = row_idx as u32 * s2_row_h;
        for y in y0..(y0 + s2_row_h) {
            for x in 0..s2_w {
                sheet2.put_pixel(x, y, Rgba([bg[0], bg[1], bg[2], 255]));
            }
        }
        let mut cursor_x = pad;
        for size in small_sizes {
            if let Some((_, img)) = ico_entries.iter().find(|(s, _)| *s == size) {
                let rendered = composite_icon(img, bg, 4, None);
                let cy = y0 + (s2_row_h - rendered.height()) / 2;
                imageops::overlay(&mut sheet2, &rendered, i64::from(cursor_x), i64::from(cy));
                cursor_x += rendered.width() + pad;
            }
        }
    }
    let p2 = out_dir.join("b11-small-4x-4bgs.png");
    sheet2
        .save(&p2)
        .map_err(|e| format!("save {}: {e}", p2.display()))?;

    // Sheet 3: CVD 3 types + Grayscale + Normal for 64 / 32 / 16 px at 3x on dark & light taskbars
    let cvd_modes: [Option<u8>; 5] = [None, Some(1), Some(2), Some(3), Some(4)];
    let cvd_sizes = [64_u32, 32, 16];
    let cell_w = (64 + 32 + 16) * 3 + pad * 4;
    let cell_h = 64 * 3 + pad * 2;
    let mut sheet3 = RgbaImage::from_pixel(
        cell_w * 2,
        cell_h * cvd_modes.len() as u32,
        Rgba([0, 0, 0, 255]),
    );
    for (r_idx, &cvd) in cvd_modes.iter().enumerate() {
        let y0 = r_idx as u32 * cell_h;
        for (c_idx, bg) in [[0x1C_u8, 0x1C, 0x1C], [0xF3, 0xF3, 0xF3]]
            .iter()
            .enumerate()
        {
            let x0 = c_idx as u32 * cell_w;
            for y in y0..(y0 + cell_h) {
                for x in x0..(x0 + cell_w) {
                    sheet3.put_pixel(x, y, Rgba([bg[0], bg[1], bg[2], 255]));
                }
            }
            let mut cursor_x = x0 + pad;
            for size in cvd_sizes {
                if let Some((_, img)) = ico_entries.iter().find(|(s, _)| *s == size) {
                    let rendered = composite_icon(img, *bg, 3, cvd);
                    let cy = y0 + (cell_h - rendered.height()) / 2;
                    imageops::overlay(&mut sheet3, &rendered, i64::from(cursor_x), i64::from(cy));
                    cursor_x += rendered.width() + pad;
                }
            }
        }
    }
    let p3 = out_dir.join("b11-cvd-grayscale.png");
    sheet3
        .save(&p3)
        .map_err(|e| format!("save {}: {e}", p3.display()))?;

    Ok(vec![p1, p2, p3])
}

// ============================================================================
// 4. Real OpenGL `eframe` Capture & B9 120-Frame Scroll Runner
// ============================================================================

const DIR: &str = "C:\\Music\\WinterEP";
const TITLES: [(&str, Option<&str>, u64); 12] = [
    ("01_opening.wav", Some("Opening"), 222_000),
    ("02_night_drive.wav", Some("Night Drive"), 250_000),
    ("03_ending.wav", None, 178_000),
    ("04_snowfield.wav", Some("Snowfield"), 201_500),
    ("05_glass_lake.wav", Some("Glass Lake"), 189_200),
    ("06_aurora.wav", None, 243_800),
    ("07_lanterns.wav", Some("Lanterns"), 162_000),
    ("08_quiet_room.wav", Some("Quiet Room"), 305_400),
    ("09_frost.wav", Some("Frost"), 97_600),
    ("10_morning.wav", Some("Morning"), 214_300),
    ("11_harbor.wav", Some("Harbor Lights"), 268_900),
    ("12_coda.wav", Some("Coda"), 61_000),
];
const LONG_PRESET_NAMES: [&str; 2] = [
    "冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット",
    "Winter_Night_Quiet_Instrument_Mastering_Final_Delivery_Preset_2026_Extended_Edition_For_Distribution",
];
const LONG_VALUE_120: &str = "冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル";
const LONG_FILENAME_120: &str = "01_winter_night_quiet_instrument_mastering_final_verification_track_2026_deluxe_edition_remastered_version_012345678.wav";

fn make_snap(
    path: &Path,
    title: Option<&str>,
    duration_ms: u64,
    format: AudioFormat,
) -> FileMetadataSnapshot {
    FileMetadataSnapshot {
        path: path.to_path_buf(),
        format,
        revision: FileRevision::from_bytes(path.to_string_lossy().as_bytes(), 0),
        audio_info: AudioStreamInfo {
            sample_rate: Some(48_000),
            channels: Some(2),
            bits_per_sample: Some(24),
            bitrate_kbps: None,
            duration_ms: Some(duration_ms),
        },
        metadata: TrackMetadata {
            title: title.map(ToOwned::to_owned),
            artist: Some("Nayu".to_owned()),
            ..TrackMetadata::default()
        },
        diagnostics: ContainerDiagnostics::default(),
    }
}

fn scenario_tracks(scenario: &str) -> Vec<(PathBuf, Option<String>, u64)> {
    if scenario.contains("many") {
        return (1..=1000)
            .map(|i| {
                (
                    PathBuf::from(format!("{DIR}\\{i:04}_track.wav")),
                    Some(format!("Track {i}")),
                    60_000 + (i as u64 * 7_919) % 240_000,
                )
            })
            .collect();
    }
    TITLES
        .iter()
        .map(|(name, title, ms)| {
            (
                PathBuf::from(format!("{DIR}\\{name}")),
                title.map(ToOwned::to_owned),
                *ms,
            )
        })
        .collect()
}

fn seed_convert(app: &mut App, scenario: &str) {
    let list = scenario_tracks(scenario);
    let items: Vec<WavItem> = list
        .iter()
        .map(|(path, _, _)| WavItem {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: path.clone(),
            size: 24_000_000,
        })
        .collect();
    app.session.apply(Command::Add(items, Vec::new()));
    let ids = app.session.track_ids();
    let reads = ids
        .iter()
        .zip(&list)
        .map(|(id, (path, title, ms))| {
            let mut snap = make_snap(path, title.as_deref(), *ms, AudioFormat::Wav);
            if scenario.contains("+c2paall") {
                snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
            }
            (*id, Ok(Box::new(snap)))
        })
        .collect();
    app.session.apply(WorkerEvent::MetadataRead(reads));
}

fn answer_plan(request: &PlanRequest) -> Vec<PlannedBatch> {
    request
        .batches
        .iter()
        .map(|batch| {
            let snapshots: Vec<FileMetadataSnapshot> = batch
                .inputs
                .iter()
                .enumerate()
                .map(|(idx, input)| match batch.snapshots.get(idx) {
                    Some(crate::session::InputMetadata::Loaded(snap)) => (**snap).clone(),
                    _ => make_snap(input, None, 0, AudioFormat::Wav),
                })
                .collect();
            let metadata = crate::pipeline::plan_conversion_metadata_from_snapshots(
                &snapshots,
                batch.format,
                request.copy_metadata,
                request.keep_c2pa,
                &[],
                None,
                &batch.metadata_patches,
                &request.metadata_options,
            )
            .unwrap_or_default();
            PlannedBatch {
                format: batch.format,
                outputs: batch
                    .inputs
                    .iter()
                    .map(|input| {
                        let out_name =
                            input.with_extension(format!("nomayeah.{}", batch.format.extension()));
                        let output = match &request.output_dir {
                            Some(dir) => dir.join(out_name.file_name().unwrap_or_default()),
                            None => out_name,
                        };
                        PlannedOutput {
                            input: input.clone(),
                            output,
                        }
                    })
                    .collect(),
                metadata,
            }
        })
        .collect()
}

fn to_ready_sync(app: &mut App) {
    let settings = app.settings.clone();
    let Some(Effect::Plan(request)) = app.session.apply(Command::ProcessAll(settings)).pop() else {
        panic!("tier2_harness: expected Plan effect");
    };
    app.session
        .apply(WorkerEvent::Planned(Ok(answer_plan(&request))));
}

fn make_convert_report(input: &Path, output: &str, ms: u64, ext: &str) -> ConvertAudioReport {
    ConvertAudioReport {
        output_size_bytes: 21_400_000,
        ogg: None,
        input_path: input.display().to_string(),
        output_path: output.to_owned(),
        original_duration_ms: ms + 1_400,
        resulting_duration_ms: ms,
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 24,
        preserved_chunks: Vec::new(),
        output_format: ext.to_owned(),
        mp3_bitrate_kbps: (ext == "mp3").then_some(192),
        mp3_vbr_quality: None,
        mp3_resampled_to_48khz: None,
        metadata_copied: true,
        metadata_written: true,
        artwork_embedded: false,
        c2pa_removed: false,
        metadata_warnings: Vec::new(),
        normalize_applied: true,
        detected_head_silence_ms: Some(120),
        detected_tail_silence_ms: Some(2_400),
        fade_out_applied: None,
        fade_out_detect_rms_dbfs: None,
    }
}

fn run_convert_sim(app: &mut App, finished: usize, failures: bool, end: bool) {
    to_ready_sync(app);
    let settings = app.settings.clone();
    let Some(Effect::Run(request)) = app.session.apply(Command::ProcessAll(settings)).pop() else {
        panic!("tier2_harness: expected Run effect");
    };
    let jobs: Vec<(EntryId, PathBuf)> = request
        .jobs
        .iter()
        .map(|j| (j.id, j.job.output.clone()))
        .collect();
    for (idx, (id, out)) in jobs.iter().enumerate().take(finished) {
        app.session.apply(WorkerEvent::ItemStarted(*id));
        let ext = out
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("wav")
            .to_ascii_lowercase();
        let res = if failures && (idx % 4 == 1 || idx == 2 || idx == 5) {
            let err = if idx % 2 == 0 {
                AppError::OutputConflict(out.clone())
            } else {
                AppError::InvalidRiff("corrupt RIFF header".to_owned())
            };
            Err(ProcessingError::from(&err))
        } else {
            Ok(make_convert_report(
                &out.with_extension("wav"),
                &out.display().to_string(),
                185_000,
                &ext,
            ))
        };
        app.session.apply(WorkerEvent::ItemFinished(*id, res));
    }
    if end {
        app.session.apply(WorkerEvent::RunEnded);
    } else if let Some((id, _)) = jobs.get(finished) {
        app.session.apply(WorkerEvent::ItemStarted(*id));
    }
}

fn seed_tag_edit(app: &mut App, scenario: &str, with_plan: bool) {
    app.view.mode = AppMode::Metadata;
    let list = scenario_tracks(scenario);
    let count = if scenario.contains("many") { 1000 } else { 10 };
    let mut snapshots = Vec::with_capacity(count);
    for (index, (path, title, ms)) in list.into_iter().take(count).enumerate() {
        let fmt = [
            AudioFormat::Mp3,
            AudioFormat::Flac,
            AudioFormat::Ogg,
            AudioFormat::Wav,
        ][index % 4];
        let p = path.with_extension(fmt.extension());
        let mut snap = make_snap(&p, title.as_deref(), ms, fmt);
        if index == 3 {
            snap.diagnostics.c2pa_locations.push("id3:GEOB".to_owned());
        }
        snapshots.push(snap);
    }
    let ids: Vec<_> = snapshots
        .iter()
        .map(|s| app.metadata.push_snapshot(s.clone(), 18_000_000))
        .collect();
    app.metadata.selection.clear();
    for id in ids.iter().take(4) {
        app.apply_metadata(MetadataCommand::ToggleSelect(*id));
    }
    app.apply_metadata(MetadataCommand::ApplyPatchToSelection {
        patch: Box::new(TagPatch {
            album: FieldPatch::Set("Winter EP".to_owned()),
            ..TagPatch::default()
        }),
        description: "tier2".to_owned(),
        coalesce_key: None,
    });
    if with_plan {
        let take_n = if scenario.contains("+bigplan") {
            snapshots.len()
        } else {
            4
        };
        let album_val = if scenario.contains("+tagconfirmcommon120") {
            LONG_VALUE_120
        } else {
            "Winter EP"
        };
        let items: Vec<PlannedFileEdit> = snapshots
            .iter()
            .take(take_n)
            .map(|snap| {
                let mut after = snap.metadata.clone();
                after.album = Some(album_val.to_owned());
                if scenario.contains("+tagconfirmcommon120") {
                    after.artist = Some("Nayu / Mastering Studio".to_owned());
                    after.genre = Some("Electronic Ambient".to_owned());
                }
                PlannedFileEdit {
                    path: snap.path.clone(),
                    format: snap.format,
                    expected_revision: snap.revision.clone(),
                    audio_info: snap.audio_info.clone(),
                    before_metadata: snap.metadata.clone(),
                    after_metadata: after.clone(),
                    diff: FileDiff::compute(
                        snap.path.clone(),
                        &snap.metadata,
                        &after,
                        snap.diagnostics.c2pa_locations.clone(),
                        Vec::new(),
                    ),
                    needs_metadata_write: true,
                    rename_to: None,
                    is_case_only_rename: false,
                    warnings: Vec::new(),
                    diagnostics: snap.diagnostics.clone(),
                }
            })
            .collect();
        let plan = BatchEditPlan {
            affected_count: items.len(),
            items,
            unchanged_count: 0,
            rename_count: 0,
            c2pa_removal_count: 1,
            warnings: Vec::new(),
            options: BatchEditOptions::default(),
        };
        app.metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
    }
}

fn setup_scenario(app: &mut App, scenario: &str) {
    app.presets = builtin_presets();
    if scenario.contains("+customdir") {
        app.settings.output_dir = Some(PathBuf::from(r"D:\Exports\WinterEP"));
    }
    let base = scenario.split('+').next().unwrap_or(scenario);
    match base {
        "empty" => {}
        "allfail_nonretry" => {
            let p = PathBuf::from(format!("{DIR}\\corrupt.wav"));
            app.session.apply(Command::Add(
                vec![WavItem {
                    path: p.clone(),
                    name: "corrupt.wav".to_owned(),
                    size: 1_024,
                }],
                Vec::new(),
            ));
            to_ready_sync(app);
            let settings = app.settings.clone();
            if let Some(Effect::Run(req)) = app.session.apply(Command::ProcessAll(settings)).pop() {
                for job in &req.jobs {
                    app.session.apply(WorkerEvent::ItemStarted(job.id));
                    app.session.apply(WorkerEvent::ItemFinished(
                        job.id,
                        Err(ProcessingError::from(&AppError::UnsupportedFormat(
                            "mu-law".to_owned(),
                        ))),
                    ));
                }
                app.session.apply(WorkerEvent::RunEnded);
            }
        }
        "startfail_missing" => {
            let p = PathBuf::from(format!("{DIR}\\disappeared.wav"));
            app.session.apply(Command::Add(
                vec![WavItem {
                    path: p.clone(),
                    name: "disappeared.wav".to_owned(),
                    size: 40_960,
                }],
                Vec::new(),
            ));
            let err = ProcessingError::from(&AppError::InvalidPath {
                path: p,
                detail: "input metadata cannot be read: not found".to_owned(),
            });
            let settings = app.settings.clone();
            let _ = app.session.apply(Command::BeginPlan {
                settings,
                auto_start: true,
            });
            app.session.apply(WorkerEvent::Planned(Err(err.clone())));
            let _ = app.session.take_last_plan_error();
            app.view.convert_notice = Some(ConvertNotice::danger(format!(
                "変換を開始できませんでした。{}",
                err.reason_ja()
            )));
        }
        "startfail_locked" => {
            let p = PathBuf::from(format!("{DIR}\\locked.wav"));
            app.session.apply(Command::Add(
                vec![WavItem {
                    path: p.clone(),
                    name: "locked.wav".to_owned(),
                    size: 40_960,
                }],
                Vec::new(),
            ));
            let err = ProcessingError::from(&AppError::FileLocked {
                path: p,
                detail: "sharing violation".to_owned(),
            });
            let settings = app.settings.clone();
            let _ = app.session.apply(Command::BeginPlan {
                settings,
                auto_start: true,
            });
            app.session.apply(WorkerEvent::Planned(Err(err.clone())));
            let _ = app.session.take_last_plan_error();
            app.view.convert_notice = Some(ConvertNotice::danger(format!(
                "変換を開始できませんでした。{}",
                err.reason_ja()
            )));
        }
        "startfail_outdir" => {
            let out_dir = PathBuf::from(r"D:\Exports\OutTarget");
            app.settings.output_dir = Some(out_dir.clone());
            let p = PathBuf::from(format!("{DIR}\\sample.wav"));
            app.session.apply(Command::Add(
                vec![WavItem {
                    path: p.clone(),
                    name: "sample.wav".to_owned(),
                    size: 40_960,
                }],
                Vec::new(),
            ));
            let err = ProcessingError::from(&AppError::InvalidPath {
                path: out_dir,
                detail: "output_dir is not a directory".to_owned(),
            });
            let settings = app.settings.clone();
            let _ = app.session.apply(Command::BeginPlan {
                settings,
                auto_start: true,
            });
            app.session.apply(WorkerEvent::Planned(Err(err)));
            let _ = app.session.take_last_plan_error();
            app.view.convert_notice = Some(ConvertNotice::danger(
                "変換を開始できませんでした。出力先フォルダーを使えません。出力先を変更するか「入力と同じに戻す」で直して再変換できます。",
            ));
        }
        "stopped_partial" => {
            for f in OutputFormatKind::ALL {
                app.settings.formats = app.settings.formats.with(f);
            }
            let items: Vec<WavItem> = ["long1.wav", "long2.wav", "long3.wav"]
                .iter()
                .map(|name| WavItem {
                    path: PathBuf::from(format!("{DIR}\\{name}")),
                    name: (*name).to_owned(),
                    size: 528_000,
                })
                .collect();
            app.session.apply(Command::Add(items, Vec::new()));
            let snaps: Vec<_> = app
                .session
                .track_ids()
                .into_iter()
                .zip(["long1.wav", "long2.wav", "long3.wav"])
                .map(|(id, name)| {
                    let p = PathBuf::from(format!("{DIR}\\{name}"));
                    (
                        id,
                        Ok(Box::new(make_snap(&p, None, 180_000, AudioFormat::Wav))),
                    )
                })
                .collect();
            app.session.apply(WorkerEvent::MetadataRead(snaps));
            to_ready_sync(app);
            let settings = app.settings.clone();
            if let Some(Effect::Run(request)) =
                app.session.apply(Command::ProcessAll(settings)).pop()
            {
                let long1_path = PathBuf::from(format!("{DIR}\\long1.wav"));
                for job in request
                    .jobs
                    .iter()
                    .filter(|j| j.job.input == long1_path)
                    .take(3)
                {
                    let ext = job
                        .job
                        .output
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("wav")
                        .to_ascii_lowercase();
                    app.session.apply(WorkerEvent::ItemStarted(job.id));
                    app.session.apply(WorkerEvent::ItemFinished(
                        job.id,
                        Ok(make_convert_report(
                            &job.job.input,
                            &job.job.output.display().to_string(),
                            180_000,
                            &ext,
                        )),
                    ));
                }
                app.session.apply(Command::Stop);
                app.session.apply(WorkerEvent::RunEnded);
            }
        }
        "added" | "menu" => seed_convert(app, scenario),
        "selected" => {
            seed_convert(app, scenario);
            app.view.convert_mode = super::ConvertViewMode::TagAdjust;
            let ids = app.session.track_ids();
            if let Some(&first) = ids.first() {
                app.apply(Command::SelectOnly(first));
            }
        }
        "tool" => {
            seed_convert(app, scenario);
            app.view.convert_mode = super::ConvertViewMode::TagAdjust;
            app.view.convert_tools.active_tool = Some(ToolKind::FilenameToTag);
            app.view.convert_tools.fn2tag_pattern = "%track%_%title%".to_owned();
        }
        "confirm" => {
            seed_convert(app, scenario);
            app.apply(Command::ApplyMetadataEdit {
                scope: EditScope::Batch,
                patch: Box::new(TagPatch {
                    album: FieldPatch::Set("Winter EP".to_owned()),
                    ..TagPatch::default()
                }),
            });
            to_ready_sync(app);
        }
        "running" => {
            seed_convert(app, scenario);
            run_convert_sim(app, 5, false, false);
        }
        "done" => {
            seed_convert(app, scenario);
            let n = app.session.track_ids().len();
            run_convert_sim(app, n, false, true);
        }
        "keys" => {
            seed_convert(app, scenario);
            app.view.keys_open = true;
        }
        "adv" => {
            seed_convert(app, scenario);
            for f in OutputFormatKind::ALL {
                app.settings.formats = app.settings.formats.with(f);
            }
            app.settings.mp3_mode = Mp3Mode::Vbr;
            app.view.advanced_open = true;
        }
        "tagempty" => app.view.mode = AppMode::Metadata,
        "tagedit" => seed_tag_edit(app, scenario, false),
        "tagfilter" => {
            seed_tag_edit(app, scenario, false);
            app.view.table.filter_open = true;
        }
        "tagtool" => {
            seed_tag_edit(app, scenario, false);
            app.metadata.selection.clear();
            app.view.tools.active_tool = Some(ToolKind::FilenameToTag);
        }
        "saveconfirm" => seed_tag_edit(app, scenario, true),
        "tagstatus" => {
            app.view.mode = AppMode::Metadata;
            let fmts = [
                AudioFormat::Wav,
                AudioFormat::Mp3,
                AudioFormat::Flac,
                AudioFormat::Ogg,
                AudioFormat::Wav,
                AudioFormat::Mp3,
                AudioFormat::Flac,
            ];
            let ids: Vec<_> = scenario_tracks(scenario)
                .into_iter()
                .zip(fmts)
                .enumerate()
                .map(|(idx, ((p, title, ms), fmt))| {
                    let p = p.with_extension(fmt.extension());
                    let mut snap = make_snap(&p, title.as_deref(), ms, fmt);
                    match idx {
                        0 => snap
                            .diagnostics
                            .wav_sync_mismatches
                            .push("title".to_owned()),
                        1 => snap.diagnostics.c2pa_locations.push("id3:GEOB".to_owned()),
                        _ => {}
                    }
                    app.metadata.push_snapshot(snap, 18_000_000)
                })
                .collect();
            app.metadata.selection.clear();
            app.apply_metadata(MetadataCommand::ToggleSelect(ids[2]));
            app.apply_metadata(MetadataCommand::ApplyPatchToSelection {
                patch: Box::new(TagPatch {
                    album: FieldPatch::Set("Winter EP".to_owned()),
                    ..TagPatch::default()
                }),
                description: "tier2".to_owned(),
                coalesce_key: None,
            });
            let p5 = app.metadata.items[5].path.clone();
            let p6 = app.metadata.items[6].path.clone();
            app.metadata.items[3].status = MetadataEntryStatus::Saving;
            app.metadata.items[4].status = MetadataEntryStatus::Saved;
            app.metadata.items[5].status =
                MetadataEntryStatus::Failed(ProcessingError::from(&AppError::StaleFile {
                    path: p5,
                    detail: "changed".to_owned(),
                }));
            app.metadata.items[6].status =
                MetadataEntryStatus::Failed(ProcessingError::from(&AppError::FileLocked {
                    path: p6,
                    detail: "locked".to_owned(),
                }));
            app.metadata.selection.clear();
        }
        other => panic!("tier2_harness: unknown base scenario `{other}`"),
    }

    if scenario.contains("+d8raw") {
        seed_d8_raw_tracks(app);
    }
    if scenario.contains("+advopen") {
        app.view.advanced_open = true;
    }
    if scenario.contains("+fmtguard") {
        app.view.format_guard_hint = true;
    }
    if scenario.contains("+fadeout") {
        if scenario.contains("+wavonly") {
            app.settings.formats = FormatSet::only(OutputFormatKind::Wav);
        }
        app.settings.fade_out = Some(FadeOut::default());
        app.view.advanced_open = true;
    }
    if scenario.contains("+cbr") {
        app.settings.mp3_mode = Mp3Mode::Cbr;
    }
    if scenario.contains("+oggnone") {
        app.view.convert_mode = super::ConvertViewMode::TagAdjust;
        app.settings.formats = FormatSet::only(OutputFormatKind::Ogg);
        app.settings.metadata_options.ogg_metadata_mode = OggMetadataMode::None;
    }
    if scenario.contains("+narrowsettings") {
        app.view.convert_narrow_settings_open = true;
    }
    if scenario.contains("+uneditedconfirm") {
        to_ready_sync(app);
    }
    if scenario.contains("+n100") {
        let base_p = builtin_presets()
            .into_iter()
            .find(|p| p.kind == PresetKind::Convert)
            .expect("builtin convert preset");
        for name in LONG_PRESET_NAMES {
            app.presets.push(Preset {
                name: name.to_owned(),
                description: Some("配布サイト向けの組み合わせ".to_owned()),
                builtin: false,
                ..base_p.clone()
            });
        }
    }
    if scenario.contains("+pmodal") {
        app.view.preset_modal_open = true;
    }
    if scenario.contains("+confirmcommon120") {
        app.apply(Command::SetBatchMetadataPatch(Box::new(TagPatch {
            album: FieldPatch::Set(LONG_VALUE_120.to_owned()),
            artist: FieldPatch::Set("Nayu / Mastering Studio".to_owned()),
            genre: FieldPatch::Set("Electronic Ambient".to_owned()),
            ..TagPatch::default()
        })));
        to_ready_sync(app);
    }
    if scenario.contains("+fourdone_ok") {
        for f in OutputFormatKind::ALL {
            app.settings.formats = app.settings.formats.with(f);
        }
        if scenario.contains("+d8raw") {
            app.settings.fade_out = Some(FadeOut::default());
            run_d8_fourfmt_sim(app);
        } else {
            run_convert_sim(app, usize::MAX, false, true);
        }
    } else if scenario.contains("+fourdone") {
        for f in OutputFormatKind::ALL {
            app.settings.formats = app.settings.formats.with(f);
        }
        run_convert_sim(app, usize::MAX, true, true);
    }
    if scenario.contains("+presetunnamed") {
        app.view.preset_notice = Some(
            "変換プリセット「配布マスター」を適用しました。ルールと出力名の書式も適用しました。"
                .to_owned(),
        );
        app.apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
    }
    if scenario.contains("+rules") {
        app.apply(Command::AddRule(TagAction::FilenameToTag {
            pattern: "%track%_%title%".to_owned(),
            overwrite_existing: true,
        }));
    }
    if scenario.contains("+foldererr") {
        app.view.open_folder_error = Some(format!(
            "フォルダーを開けませんでした: C:\\Users\\user\\Music\\Projects\\{}\\01_opening.nomayeah.wav",
            "very_long_folder_segment_".repeat(6)
        ));
    }
    if scenario.contains("+longnotice") && app.view.mode == AppMode::Metadata {
        let locked = ProcessingError::from(&AppError::FileLocked {
            path: PathBuf::from(format!("{DIR}\\{LONG_FILENAME_120}")),
            detail: "locked".to_owned(),
        });
        app.metadata.last_error = Some(format!(
            "保存履歴を読み込めませんでした。{}",
            locked.reason_ja()
        ));
        app.metadata.issues = vec![InputIssue {
            name: LONG_FILENAME_120.to_owned(),
            error: locked,
        }];
    }
    if scenario.contains("+diag120") && !app.metadata.items.is_empty() {
        let item = &mut app.metadata.items[0];
        item.file_name = LONG_FILENAME_120.to_owned();
        item.path = PathBuf::from(format!("{DIR}\\{LONG_FILENAME_120}"));
        item.snapshot.path = item.path.clone();
        item.snapshot.diagnostics.c2pa_locations =
            vec!["riff:C2PA".to_owned(), "id3:GEOB".to_owned()];
        item.snapshot.diagnostics.wav_sync_mismatches =
            vec!["title".to_owned(), "artist".to_owned()];
        item.snapshot.diagnostics.warnings =
            vec!["ID3v2.2 tag detected; saving will upgrade it to ID3v2.4/v2.3".to_owned()];
        let first = item.id;
        app.metadata.selection.clear();
        app.apply_metadata(MetadataCommand::ToggleSelect(first));
        app.view.inspector.diagnostics_open = true;
    }
    if scenario.contains("+tagc2papic") && !app.metadata.items.is_empty() {
        let first = app.metadata.items[0].id;
        app.metadata.selection.clear();
        app.apply_metadata(MetadataCommand::ToggleSelect(first));
        let size = 64_u32;
        let rgba = [32_u8, 150, 240, 255].repeat((size * size) as usize);
        let png = encode_rgba_to_png(size, size, &rgba).expect("png");
        let img = ImageInput::Bytes {
            bytes: png,
            mime_type: Some("image/png".to_owned()),
        };
        let (mut pic, _) =
            prepare_picture_slot(PictureKind::CoverFront, String::new(), &img, None, false)
                .expect("pic");
        pic.has_c2pa = true;
        app.metadata.items[0].snapshot.metadata.pictures = vec![pic.clone()];
        app.metadata.items[0].draft.pictures = vec![pic];
    }
    if scenario.contains("+opt") {
        app.view.inspector.optimize_open = true;
    }
    if scenario.contains("+insp") {
        app.view.convert_narrow_inspector_open = true;
        app.view.metadata_inspector_open = true;
    }
    if scenario.contains("+saveopts") {
        app.view.tools.save_options_open = true;
    }
    if scenario.contains("+textlist") {
        if app.view.mode == AppMode::Metadata {
            app.view.tools.active_tool = Some(ToolKind::TextList);
            app.view.tools.textlist_text = "Dawn\nDusk\nNoon\nEcho\nHaze\nGlow".to_owned();
        } else {
            app.view.convert_tools.active_tool = Some(ToolKind::TextList);
            app.view.convert_tools.textlist_text = "Dawn\nDusk\nNoon\nEcho\nHaze\nGlow".to_owned();
        }
    }
    if scenario.contains("+outcand") {
        app.settings.formats = FormatSet::only(OutputFormatKind::Flac);
        app.view.convert_tools.active_tool = Some(ToolKind::TagToFilename);
        app.view.convert_tools.tag2fn_pattern = "%title%".to_owned();
    }
    if scenario.contains("+skipreason") {
        if app.view.mode == AppMode::Metadata {
            app.view.tools.active_tool = Some(ToolKind::FilenameToTag);
            app.view.tools.fn2tag_pattern = "%track% - %title%".to_owned();
        } else {
            app.view.convert_tools.active_tool = Some(ToolKind::FilenameToTag);
            app.view.convert_tools.fn2tag_pattern = "%track% - %title%".to_owned();
        }
    }
    if scenario.contains("+d8done")
        || scenario.contains("+d8normoff")
        || scenario.contains("+d8partialfail")
        || scenario.contains("+d8allfail")
    {
        seed_d8_completion_scenario(app, scenario);
    }
    if scenario.contains("+sc16retried") {
        seed_sc16_customdir_retried(app);
    }
    if scenario.contains("+detaildrawer") {
        if let Some(&first) = app.session.track_ids().first() {
            app.apply(Command::SelectOnly(first));
            app.view.convert_detail_open = true;
        }
    }
    if scenario.contains("+play_before")
        || scenario.contains("+play_after")
        || scenario.contains("+play_error")
        || scenario.contains("+play_nodevice")
        || scenario.contains("+play_sc18")
        || scenario.contains("+play_sm15")
    {
        seed_playback_preview_scenario(app, scenario);
    }
}

fn seed_playback_preview_scenario(app: &mut App, scenario: &str) {
    use crate::playback::source::WavTimelineMode;
    use crate::session::playback::{
        ActivePlayback, ActivePlaybackContext, CompletedOutputTrack, CompletedTiming,
        PlaybackAnalysisSummary, PlaybackMode, PlaybackStatus, PlaybackTrackKey,
    };

    if scenario.contains("+play_sm15") {
        let Some(target_idx) = app
            .metadata
            .items
            .iter()
            .position(|it| it.snapshot.format == AudioFormat::Flac)
            .or_else(|| (!app.metadata.items.is_empty()).then_some(0))
        else {
            return;
        };
        if scenario.contains("+play_sm15_long") {
            let long_flac = format!("{}.flac", LONG_FILENAME_120.trim_end_matches(".wav"));
            let item = &mut app.metadata.items[target_idx];
            item.file_name = long_flac.clone();
            item.path = PathBuf::from(format!("{DIR}\\{long_flac}"));
            item.snapshot.path = item.path.clone();
        }
        let item = &app.metadata.items[target_idx];
        let id = item.id;
        let path = item.path.clone();
        let file_name = item.file_name.clone();
        let format = item.snapshot.format;
        if scenario.contains("+insp") {
            app.metadata.selection.clear();
            app.apply_metadata(MetadataCommand::ToggleSelect(id));
        }
        let status = if scenario.contains("+play_sm15_err") {
            PlaybackStatus::Error(ProcessingError::from(&AppError::PlaybackUnsupported(
                "corrupt frame".to_owned(),
            )))
        } else {
            PlaybackStatus::Playing
        };
        let total_frames = 48_000_u64 * 214;
        app.playback.active = Some(ActivePlayback {
            key: PlaybackTrackKey::MetadataTrack(id),
            file_name,
            mode: PlaybackMode::Before,
            context: ActivePlaybackContext::MetadataTrack {
                entry_id: id,
                path,
                format,
            },
            sample_rate: 48_000,
            channels: 2,
            position_frames: 48_000_u64 * 88,
            total_frames,
            analysis: None,
            ended_naturally: false,
        });
        app.playback.status = status;
        return;
    }

    let Some(first) = app.session.files.first() else {
        return;
    };
    let id = first.source_id;
    let path = first
        .source
        .path
        .clone()
        .unwrap_or_else(|| PathBuf::from(r"C:\Music\Album\01_opening.wav"));
    let file_name = first.source.name.clone();

    let mut before_env = [0u8; 160];
    let mut body_env = [0u8; 160];
    for (i, slot) in before_env.iter_mut().enumerate() {
        if (14..142).contains(&i) {
            let p1 = ((i as f32 * 0.23).sin().abs() * 0.55 + (i as f32 * 0.67).cos().abs() * 0.35)
                .clamp(0.15, 0.95);
            *slot = (p1 * 255.0) as u8;
        } else {
            *slot = 2;
        }
    }
    for (i, slot) in body_env.iter_mut().enumerate() {
        let p1 = ((i as f32 * 0.21).sin().abs() * 0.55 + (i as f32 * 0.59).cos().abs() * 0.35)
            .clamp(0.18, 0.95);
        *slot = (p1 * 255.0) as u8;
    }

    if scenario.contains("+d8raw") && scenario.contains("+play_after") {
        app.settings.fade_out = Some(FadeOut::default());
    }

    let analysis = PlaybackAnalysisSummary {
        sample_rate: 44_100,
        channels: 2,
        bits_per_sample: 16,
        original_frames: 44_100 * 222,
        detected_head_frames: 44_100 * 14 / 10,
        detected_tail_frames: 44_100 * 185 / 10,
        body_frames: 44_100 * 2021 / 10,
        target_head_frames: 22_050,
        target_tail_frames: 44_100,
        fade_out_applied: true,
        fade_out_detect_rms_dbfs: Some(-17.8),
        fade_start_body_frame: 44_100 * 1991 / 10,
        fade_len_frames: 44_100 * 3,
        before_envelope: before_env,
        body_envelope: body_env,
    };

    let (mode, context, status) = if scenario.contains("+play_sc18") {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("01_opening");
        let outputs: Vec<CompletedOutputTrack> = OutputFormatKind::ALL
            .into_iter()
            .map(|format| CompletedOutputTrack {
                format,
                path: PathBuf::from(format!(
                    r"C:\Music\Out\{stem}.nomayeah.{}",
                    format.extension()
                )),
            })
            .collect();
        let selected_format = OutputFormatKind::Flac;
        (
            PlaybackMode::AfterOutput(selected_format),
            ActivePlaybackContext::ConvertCompleted {
                source_id: id,
                input_path: path.clone(),
                outputs,
                selected_format,
                normalize: app.settings.normalize_config(),
                timing: Some(CompletedTiming {
                    original_duration_ms: 222_000,
                    resulting_duration_ms: 203_600,
                    detected_head_ms: 1_400,
                    detected_tail_ms: 18_500,
                    target_head_ms: 500,
                    target_tail_ms: 1_000,
                    fade_out_applied: true,
                    fade_len_ms: 3_000,
                }),
            },
            PlaybackStatus::Playing,
        )
    } else if scenario.contains("+play_nodevice") {
        (
            PlaybackMode::Before,
            ActivePlaybackContext::ConvertQueued {
                source_id: id,
                path,
                normalize: app.settings.normalize_config(),
                locked_settings: matches!(app.session.phase, Phase::Ready(_)),
            },
            PlaybackStatus::Error(ProcessingError::from(&AppError::PlaybackNoDevice)),
        )
    } else if scenario.contains("+play_error") {
        (
            PlaybackMode::AfterOutput(OutputFormatKind::Wav),
            ActivePlaybackContext::ConvertCompleted {
                source_id: id,
                input_path: path.clone(),
                outputs: vec![CompletedOutputTrack {
                    format: OutputFormatKind::Wav,
                    path: PathBuf::from(r"C:\Music\Out\01_opening.nomayeah.wav"),
                }],
                selected_format: OutputFormatKind::Wav,
                normalize: app.settings.normalize_config(),
                timing: None,
            },
            PlaybackStatus::Error(ProcessingError::from(&AppError::PlaybackFileMissing {
                path: PathBuf::from(r"C:\Music\Out\01_opening.nomayeah.wav"),
                detail: "missing output file".to_owned(),
            })),
        )
    } else if scenario.contains("+play_after") {
        (
            PlaybackMode::AfterVirtual,
            ActivePlaybackContext::ConvertQueued {
                source_id: id,
                path,
                normalize: app.settings.normalize_config(),
                locked_settings: matches!(app.session.phase, Phase::Ready(_)),
            },
            PlaybackStatus::Playing,
        )
    } else {
        (
            PlaybackMode::Before,
            ActivePlaybackContext::ConvertQueued {
                source_id: id,
                path,
                normalize: app.settings.normalize_config(),
                locked_settings: matches!(app.session.phase, Phase::Ready(_)),
            },
            PlaybackStatus::Playing,
        )
    };

    let tl = match mode {
        PlaybackMode::Before => WavTimelineMode::Before,
        PlaybackMode::AfterVirtual | PlaybackMode::AfterOutput(_) => WavTimelineMode::AfterVirtual,
    };
    let total_frames = analysis.total_frames_for(tl);
    let has_wav_analysis = !matches!(
        mode,
        PlaybackMode::AfterOutput(
            OutputFormatKind::Mp3 | OutputFormatKind::Ogg | OutputFormatKind::Flac
        )
    );
    app.playback.active = Some(ActivePlayback {
        key: PlaybackTrackKey::ConvertTrack(id),
        file_name,
        mode,
        context,
        sample_rate: 44_100,
        channels: 2,
        position_frames: total_frames * 2 / 5,
        total_frames,
        analysis: has_wav_analysis.then_some(analysis),
        ended_naturally: false,
    });
    app.playback.status = status;
}

/// Seeds unorganized D8 tracks (completely untagged, realistic filenames, multi-folder mix) in
/// queued state for Matrix v2.0 `SC-15` / `SC-11/D8` scenarios.
fn seed_d8_raw_tracks(app: &mut App) {
    app.session.apply(Command::Reset);
    app.settings.normalize_enabled = true;
    app.settings.formats = FormatSet::only(OutputFormatKind::Wav);
    let d8_files: [(&str, &str, u64); 4] = [
        (r"C:\Music\RawTake", "final_mix_take3_20261203.wav", 222_000),
        (
            r"D:\Recordings\2026-12",
            "録音 2026-12-03 21-15.wav",
            250_000,
        ),
        (r"C:\Music\RawTake", "track (master).wav", 178_000),
        (r"D:\Recordings\2026-12", "live_cut_no_tail.wav", 204_000),
    ];
    let items: Vec<WavItem> = d8_files
        .iter()
        .map(|(dir, name, _)| WavItem {
            path: PathBuf::from(format!("{dir}\\{name}")),
            name: (*name).to_owned(),
            size: 26_400_000,
        })
        .collect();
    app.session.apply(Command::Add(items, Vec::new()));
    let ids = app.session.track_ids();
    let reads = ids
        .iter()
        .zip(&d8_files)
        .map(|(id, (dir, name, orig_ms))| {
            let p = PathBuf::from(format!("{dir}\\{name}"));
            let mut snap = make_snap(&p, None, *orig_ms, AudioFormat::Wav);
            snap.metadata = TrackMetadata::default();
            (*id, Ok(Box::new(snap)))
        })
        .collect();
    app.session.apply(WorkerEvent::MetadataRead(reads));
}

/// Runs a realistic 4-format (`WAV`/`MP3`/`OGG`/`FLAC`) completion simulation on the 4 D8 raw
/// tracks so `SC-18` (`T2-27`) displays authentic per-track silence diffs (`1400->500`,
/// `18500->1000`, `0->500`, `200->500 + fade`) matching the playback dock's converted duration.
fn run_d8_fourfmt_sim(app: &mut App) {
    // (orig_ms, res_ms, head_ms, tail_ms, fade_applied) matching D8 spec
    let d8_specs: [(u64, u64, u64, u64, bool); 4] = [
        (222_000, 203_600, 1_400, 18_500, false),
        (250_000, 251_380, 0, 120, false),
        (178_000, 178_000, 500, 1_000, false),
        (204_000, 205_300, 200, 0, true),
    ];
    let track_inputs: Vec<PathBuf> = app
        .session
        .files
        .iter()
        .filter_map(|f| f.source.path.clone())
        .collect();
    to_ready_sync(app);
    let settings = app.settings.clone();
    let Some(Effect::Run(request)) = app.session.apply(Command::ProcessAll(settings)).pop() else {
        panic!("tier2_harness: expected Run effect for D8 4-format sim");
    };
    for job in &request.jobs {
        app.session.apply(WorkerEvent::ItemStarted(job.id));
        let track_idx = track_inputs
            .iter()
            .position(|p| *p == job.job.input)
            .unwrap_or(0)
            .min(d8_specs.len() - 1);
        let (orig_ms, res_ms, head_ms, tail_ms, fade_applied) = d8_specs[track_idx];
        let ext = job
            .job
            .output
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("wav")
            .to_ascii_lowercase();
        let mut rep = make_convert_report(
            &job.job.input,
            &job.job.output.display().to_string(),
            res_ms,
            &ext,
        );
        rep.original_duration_ms = orig_ms;
        rep.resulting_duration_ms = res_ms;
        rep.normalize_applied = true;
        rep.detected_head_silence_ms = Some(head_ms);
        rep.detected_tail_silence_ms = Some(tail_ms);
        rep.fade_out_applied = Some(fade_applied);
        rep.fade_out_detect_rms_dbfs = Some(if fade_applied { -18.4 } else { -52.0 });
        rep.metadata_copied = false;
        rep.metadata_written = false;
        app.session
            .apply(WorkerEvent::ItemFinished(job.id, Ok(rep)));
    }
    app.session.apply(WorkerEvent::RunEnded);
}

/// Seeds Matrix v2.0 `SC-16`: D8 partial failure followed by custom output directory selection and
/// successful retry of the failed track so all 4 tracks are complete under the custom directory.
fn seed_sc16_customdir_retried(app: &mut App) {
    seed_d8_completion_scenario(app, "added+d8partialfail");
    app.settings.output_dir = Some(PathBuf::from(r"D:\Exports\WinterEP"));
    let settings = app.settings.clone();
    let Some(Effect::Plan(request)) = app.session.apply(Command::RetryFailed(settings)).pop()
    else {
        panic!("tier2_harness: expected Plan effect for SC-16 retry");
    };
    app.session
        .apply(WorkerEvent::Planned(Ok(answer_plan(&request))));
    let settings = app.settings.clone();
    let Some(Effect::Run(run_req)) = app.session.apply(Command::ProcessAll(settings)).pop() else {
        panic!("tier2_harness: expected Run effect for SC-16 retry");
    };
    for job in &run_req.jobs {
        app.session.apply(WorkerEvent::ItemStarted(job.id));
        let mut rep = make_convert_report(
            &job.job.input,
            &job.job.output.display().to_string(),
            205_300,
            "wav",
        );
        rep.original_duration_ms = 204_000;
        rep.resulting_duration_ms = 205_300;
        rep.normalize_applied = true;
        rep.detected_head_silence_ms = Some(200);
        rep.detected_tail_silence_ms = Some(0);
        rep.metadata_copied = false;
        rep.metadata_written = false;
        app.session
            .apply(WorkerEvent::ItemFinished(job.id, Ok(rep)));
    }
    app.session.apply(WorkerEvent::RunEnded);
}

/// Seeds realistic unorganized D8 completion scenarios (trimmed, padded, unchanged, auto-fade,
/// normalization-off, partial/all failure) for Matrix v2.0 Tier 2 (`T2-20`..`T2-22`).
fn seed_d8_completion_scenario(app: &mut App, scenario: &str) {
    app.session.apply(Command::Reset);
    let norm_off = scenario.contains("+d8normoff");
    let partial_fail = scenario.contains("+d8partialfail");
    let all_fail = scenario.contains("+d8allfail");
    let with_fade = scenario.contains("+d8fade");
    app.settings.normalize_enabled = !norm_off;
    app.settings.formats = FormatSet::only(OutputFormatKind::Wav);
    if with_fade {
        app.settings.fade_out = Some(FadeOut::default());
    }

    // Matrix v2.0 §2.3 D8: multi-folder mix, completely untagged, 18,500 ms & 120 ms tail silences.
    let d8_files: [(&str, &str, u64, u64, u64, u64, bool); 4] = [
        // (folder, filename, orig_ms, res_ms, head_ms, tail_ms, fade_applied)
        (
            r"C:\Music\RawTake",
            "final_mix_take3_20261203.wav",
            222_000,
            203_600,
            1_400,
            18_500,
            false,
        ),
        (
            r"D:\Recordings\2026-12",
            "録音 2026-12-03 21-15.wav",
            250_000,
            251_380,
            0,
            120,
            false,
        ),
        (
            r"C:\Music\RawTake",
            "track (master).wav",
            178_000,
            178_000,
            500,
            1_000,
            false,
        ),
        (
            r"D:\Recordings\2026-12",
            "live_cut_no_tail.wav",
            204_000,
            205_300,
            200,
            0,
            with_fade,
        ),
    ];

    let items: Vec<WavItem> = d8_files
        .iter()
        .map(|(dir, name, _, _, _, _, _)| WavItem {
            path: PathBuf::from(format!("{dir}\\{name}")),
            name: (*name).to_owned(),
            size: 26_400_000,
        })
        .collect();
    app.session.apply(Command::Add(items, Vec::new()));
    let ids = app.session.track_ids();
    let reads = ids
        .iter()
        .zip(&d8_files)
        .map(|(id, (dir, name, orig_ms, _, _, _, _))| {
            let p = PathBuf::from(format!("{dir}\\{name}"));
            let mut snap = make_snap(&p, None, *orig_ms, AudioFormat::Wav);
            snap.metadata = TrackMetadata::default(); // D8: completely untagged
            (*id, Ok(Box::new(snap)))
        })
        .collect();
    app.session.apply(WorkerEvent::MetadataRead(reads));

    to_ready_sync(app);
    let settings = app.settings.clone();
    let Some(Effect::Run(request)) = app.session.apply(Command::ProcessAll(settings)).pop() else {
        panic!("tier2_harness: expected Run effect for D8");
    };
    for (idx, job) in request.jobs.iter().enumerate() {
        app.session.apply(WorkerEvent::ItemStarted(job.id));
        let (_, _, orig_ms, res_ms, head_ms, tail_ms, fade_applied) = d8_files[idx];
        let res = if all_fail || (partial_fail && idx == 3) {
            Err(ProcessingError::from(&AppError::OutputConflict(
                job.job.output.clone(),
            )))
        } else {
            let mut rep = make_convert_report(
                &job.job.input,
                &job.job.output.display().to_string(),
                if norm_off { orig_ms } else { res_ms },
                "wav",
            );
            rep.original_duration_ms = orig_ms;
            rep.resulting_duration_ms = if norm_off { orig_ms } else { res_ms };
            rep.normalize_applied = !norm_off;
            rep.detected_head_silence_ms = (!norm_off).then_some(head_ms);
            rep.detected_tail_silence_ms = (!norm_off).then_some(tail_ms);
            rep.fade_out_applied = with_fade.then_some(fade_applied);
            rep.fade_out_detect_rms_dbfs =
                with_fade.then_some(if fade_applied { -18.4 } else { -52.0 });
            rep.metadata_copied = false;
            rep.metadata_written = false;
            Ok(rep)
        };
        app.session.apply(WorkerEvent::ItemFinished(job.id, res));
    }
    app.session.apply(WorkerEvent::RunEnded);
}

fn synthetic_wav_bytes() -> Vec<u8> {
    let rate = 48_000_u32;
    let frames = (rate as f32 * 0.6) as u32;
    let mut data = Vec::with_capacity(frames as usize * 4);
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let v = if (0.2..0.4).contains(&t) {
            ((t * 440.0 * std::f32::consts::TAU).sin() * 9_000.0) as i16
        } else {
            0
        };
        data.extend_from_slice(&v.to_le_bytes());
        data.extend_from_slice(&v.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    out
}

struct RealFailureDriver {
    dir: PathBuf,
    stage: u8,
    done_frame: u32,
}

impl RealFailureDriver {
    fn start(app: &mut App, prefs_dir: &Path) -> Self {
        let dir = prefs_dir.join("tier2_realfail").join("WinterEP");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir realfail");
        let wav = synthetic_wav_bytes();
        let mut paths = Vec::new();
        for (idx, (name, _, _)) in TITLES.iter().take(6).enumerate() {
            let p = dir.join(name);
            if idx == 2 {
                std::fs::write(&p, b"not a valid RIFF WAV file\n").expect("write bad wav");
            } else {
                std::fs::write(&p, &wav).expect("write wav");
            }
            paths.push(p);
        }
        app.add(&paths);
        Self {
            dir,
            stage: 0,
            done_frame: 0,
        }
    }

    fn drive(&mut self, app: &mut App, frame: u32) -> bool {
        match self.stage {
            0 => {
                let ready = !app.session.files.is_empty()
                    && app.session.files.iter().all(|f| {
                        !matches!(f.input_metadata, crate::session::InputMetadata::Pending)
                    });
                if ready {
                    let settings = app.settings.clone();
                    app.apply(Command::ProcessAll(settings));
                    self.stage = 1;
                }
            }
            1 => {
                if matches!(app.session.phase, Phase::Ready(_)) {
                    let _ = std::fs::write(self.dir.join("04_snowfield.nomayeah.wav"), b"taken");
                    let settings = app.settings.clone();
                    app.apply(Command::ProcessAll(settings));
                    self.stage = 2;
                }
            }
            2 => {
                if matches!(app.session.phase, Phase::Idle) && app.session.last_summary.is_some() {
                    self.stage = 3;
                    self.done_frame = frame;
                }
            }
            _ => return frame >= self.done_frame + 12,
        }
        false
    }
}

struct RunnerConfig {
    scenario: String,
    viewport: Tier2Viewport,
    theme: Tier2Theme,
    out_png: PathBuf,
    prefs_dir: PathBuf,
    b9_mode: bool,
}

struct Tier2RunnerApp {
    app: App,
    cfg: RunnerConfig,
    frame: u32,
    shot: (
        mpsc::Sender<Arc<egui::ColorImage>>,
        mpsc::Receiver<Arc<egui::ColorImage>>,
    ),
    requested: bool,
    cpu_samples_ms: Vec<f64>,
    real_fail: Option<RealFailureDriver>,
}

fn save_color_image(image: &egui::ColorImage, out: &Path) {
    let [w, h] = image.resolution();
    let mut bytes = Vec::with_capacity(w * h * 4);
    for px in image.pixels() {
        bytes.extend_from_slice(&px.to_array());
    }
    let rgba = RgbaImage::from_raw(w as u32, h as u32, bytes).expect("rgba image");
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    rgba.save(out).expect("save screenshot png");
}

impl eframe::App for Tier2RunnerApp {
    fn logic(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        self.frame += 1;
        if self.frame == 2 {
            if self.cfg.scenario == "failure" {
                self.real_fail = Some(RealFailureDriver::start(&mut self.app, &self.cfg.prefs_dir));
            } else {
                setup_scenario(&mut self.app, &self.cfg.scenario);
            }
        }
        let real_ready = match self.real_fail.as_mut() {
            Some(driver) => driver.drive(&mut self.app, self.frame),
            None => true,
        };
        if self.cfg.b9_mode && self.frame > 40 && self.frame <= 40 + B9_REQUIRED_FRAMES as u32 {
            if let Some(cpu_s) = frame.info().cpu_usage {
                self.cpu_samples_ms.push(f64::from(cpu_s) * 1000.0);
            }
        }
        if self.cfg.b9_mode && self.frame == 41 + B9_REQUIRED_FRAMES as u32 {
            let stats = B9Stats::from_samples(&self.cpu_samples_ms).expect("b9 samples");
            let scope = b9_measurement_scope(&self.cfg.scenario);
            let line = stats.format_line_with_scope(scope);
            println!("B9 {} {line}", self.cfg.scenario);
            let perf_path = self.cfg.out_png.with_extension("perf.txt");
            let _ = std::fs::write(&perf_path, format!("{line}\n"));
        }

        // For B9 playback case (SC-17 × D6), advance playhead every measured scroll frame so the
        // waveform progress highlight, playhead needle, and `m:ss.d` timestamp repaint continuously.
        if self.cfg.b9_mode && self.frame > 40 && self.frame <= 40 + B9_REQUIRED_FRAMES as u32 {
            if let Some(active) = self.app.playback.active.as_mut() {
                if active.total_frames > 0 {
                    let step_frames = u64::from(active.sample_rate).div_ceil(60).max(1);
                    active.position_frames =
                        (active.position_frames + step_frames) % active.total_frames;
                }
            }
        }

        self.app.logic(ctx, frame);

        if let Ok(img) = self.shot.1.try_recv() {
            save_color_image(&img, &self.cfg.out_png);
            let exit_code = if self.cfg.b9_mode {
                match B9Stats::from_samples(&self.cpu_samples_ms) {
                    Ok(stats) if stats.passes() => 0,
                    _ => 2,
                }
            } else {
                0
            };
            std::process::exit(exit_code);
        }

        let settle = if self.cfg.b9_mode {
            45 + B9_REQUIRED_FRAMES as u32
        } else if self.cfg.scenario.contains("+bottom") {
            70
        } else {
            32
        };
        if self.frame >= settle && real_ready && !self.requested {
            self.requested = true;
            let tx = self.shot.0.clone();
            ctx.request_screenshot(move |img| {
                let _ = tx.send(img);
            });
        }
        ctx.request_repaint();
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        eframe::App::ui(&mut self.app, ui, frame);
    }

    fn raw_input_hook(&mut self, _ctx: &Context, raw_input: &mut egui::RawInput) {
        raw_input.focused = true;
        let lw = self.cfg.viewport.phys_w as f32 / self.cfg.viewport.zoom();
        let lh = self.cfg.viewport.phys_h as f32 / self.cfg.viewport.zoom();

        // Display menu click (`SG-01`)
        if self.cfg.scenario == "menu" && (self.frame == 16 || self.frame == 17) {
            let p = pos2(lw - 40.0, 24.0);
            raw_input.events.push(Event::PointerMoved(p));
            raw_input.events.push(Event::PointerButton {
                pos: p,
                button: PointerButton::Primary,
                pressed: self.frame == 16,
                modifiers: Modifiers::NONE,
            });
        }
        // Drag hover (`+dragover`)
        if self.cfg.scenario.contains("+dragover") && self.frame >= 16 {
            raw_input.hovered_files.push(egui::HoveredFile {
                path: Some(PathBuf::from(r"C:\Music\WinterEP\13_new.wav")),
                mime: String::new(),
            });
            raw_input
                .events
                .push(Event::PointerMoved(pos2(lw * 0.5, lh * 0.5)));
        }
        // Scroll to bottom (`+bottom`) then clear pointer (`PointerGone`)
        if self.cfg.scenario.contains("+bottom") && (32..=38).contains(&self.frame) {
            let p = pos2(lw - 160.0, lh * 0.5);
            raw_input.events.push(Event::PointerMoved(p));
            raw_input.events.push(Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -450.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            });
        }
        if self.cfg.scenario.contains("+bottom") && self.frame == 52 {
            raw_input.events.push(Event::PointerGone);
        }
        // B9 automated scroll over 120 frames
        if self.cfg.b9_mode && self.frame > 40 && self.frame <= 40 + B9_REQUIRED_FRAMES as u32 {
            let p = if self.cfg.scenario.contains("+play_") {
                // In 2-pane ConvertFocus (SC-17 × D6), aim squarely at the right track sheet above the dock.
                pos2(lw * 0.65, lh * 0.45)
            } else {
                pos2(lw * 0.5, lh * 0.55)
            };
            raw_input.events.push(Event::PointerMoved(p));
            raw_input.events.push(Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -180.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Modifiers::NONE,
            });
        }
    }
}

fn run_native_window(cfg: RunnerConfig) -> Result<(), String> {
    std::fs::create_dir_all(&cfg.prefs_dir)
        .map_err(|e| format!("create prefs dir {}: {e}", cfg.prefs_dir.display()))?;
    let prefs = UiPreferences {
        theme: cfg.theme.to_theme_mode(),
        reduce_motion: false,
        zoom_factor: cfg.viewport.zoom(),
        ..UiPreferences::default()
    };
    let prefs_path = cfg.prefs_dir.join("ui_prefs.json");
    theme::save_ui_preferences_to(&prefs_path, &prefs)
        .map_err(|e| format!("save ui_prefs: {e}"))?;
    let mut options = super::native_options();
    options.viewport = options
        .viewport
        .with_inner_size(cfg.viewport.size_f32())
        .with_min_inner_size([100.0, 100.0])
        .with_resizable(false);
    eframe::run_native(
        "NomaYeah Tier 2",
        options,
        Box::new(move |cc| {
            let app = App::new_with_prefs_path(cc, prefs_path);
            Ok(Box::new(Tier2RunnerApp {
                app,
                cfg,
                frame: 0,
                shot: mpsc::channel(),
                requested: false,
                cpu_samples_ms: Vec::with_capacity(B9_REQUIRED_FRAMES),
                real_fail: None,
            }))
        }),
    )
    .map_err(|e| format!("eframe::run_native failed: {e}"))
}

/// Captures a single Tier 2 shot in a real OpenGL window (exits the process on save).
pub fn capture_shot_native(
    shot: &Tier2Shot,
    out_png: PathBuf,
    prefs_dir: PathBuf,
) -> Result<(), String> {
    capture_custom_scenario_native(shot.scenario, shot.viewport, shot.theme, out_png, prefs_dir)
}

/// Captures an arbitrary scenario/viewport/theme in a real OpenGL window (exits on save).
pub fn capture_custom_scenario_native(
    scenario: &str,
    viewport: Tier2Viewport,
    theme: Tier2Theme,
    out_png: PathBuf,
    prefs_dir: PathBuf,
) -> Result<(), String> {
    run_native_window(RunnerConfig {
        scenario: scenario.to_owned(),
        viewport,
        theme,
        out_png,
        prefs_dir,
        b9_mode: false,
    })
}

/// Runs a single B9 1000-track 120-frame scroll benchmark in a real OpenGL window.
pub fn run_b9_case_native(
    case: &B9Case,
    out_png: PathBuf,
    prefs_dir: PathBuf,
) -> Result<(), String> {
    run_native_window(RunnerConfig {
        scenario: case.scenario.to_owned(),
        viewport: case.viewport,
        theme: case.theme,
        out_png,
        prefs_dir,
        b9_mode: true,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    #[test]
    fn tier2_manifest_matches_exact_v2_1_counts_and_unique_filenames() {
        let a = tier2_a_shots();
        let b = tier2_b_shots();
        let all = all_tier2_shots();
        assert_eq!(a.len(), 120, "Tier 2-A must have exactly 120 shots");
        assert_eq!(b.len(), 160, "Tier 2-B must have exactly 160 shots");
        assert_eq!(all.len(), 280, "Tier 2 total must be exactly 280 shots");

        let mut ids = BTreeSet::new();
        let mut files = BTreeSet::new();
        for shot in &all {
            assert!(
                ids.insert(shot.id.as_str()),
                "duplicate shot id {}",
                shot.id
            );
            assert!(
                files.insert(shot.filename.as_str()),
                "duplicate filename {}",
                shot.filename
            );
        }

        // Verify every single T2-01..T2-29 item count matches Matrix v2.1 §2.5 table verbatim.
        let mut per_item: BTreeMap<&str, usize> = BTreeMap::new();
        for shot in &b {
            let Tier2Group::Tier2B(item) = shot.group else {
                panic!("expected Tier2B");
            };
            *per_item.entry(item).or_insert(0) += 1;
        }
        let expected: [(&str, usize); 29] = [
            ("T2-01", 4),
            ("T2-02", 2),
            ("T2-03", 4),
            ("T2-04", 4),
            ("T2-05", 12),
            ("T2-06", 12),
            ("T2-07", 10),
            ("T2-08", 10),
            ("T2-09", 6),
            ("T2-10", 4),
            ("T2-11", 4),
            ("T2-12", 4),
            ("T2-13", 4),
            ("T2-14", 4),
            ("T2-15", 4),
            ("T2-16", 8),
            ("T2-17", 4),
            ("T2-18", 4),
            ("T2-19", 6),
            ("T2-20", 8),
            ("T2-21", 4),
            ("T2-22", 4),
            ("T2-23", 4),
            ("T2-24", 6),
            ("T2-25", 4),
            ("T2-26", 8),
            ("T2-27", 4),
            ("T2-28", 4),
            ("T2-29", 4),
        ];
        assert_eq!(per_item.len(), expected.len());
        for (item, count) in expected {
            assert_eq!(
                per_item.get(item).copied(),
                Some(count),
                "{item} count mismatch"
            );
        }

        // B5: 6 targets; B9: 7 benchmark conditions (incl. SC-17 × D6 playback scroll)
        assert_eq!(b5_pixel_targets().len(), 6);
        assert_eq!(b9_bench_cases().len(), 7);
    }

    #[test]
    fn b11_icon_analyzer_validates_repo_v2_icons_and_rejects_opaque_tile_or_flat_monochrome() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let report = analyze_b11_windows_icons(root).expect("analyze repo assets/icons");
        assert!(
            report.passes(),
            "Matrix v2.0 B11 repo icons must pass all 9 entries; errors={:?} entries={:?}",
            report.errors,
            report.entries
        );

        // Negative canary 1: solid opaque square tile (corners alpha != 0) MUST FAIL B11.
        let opaque_tile = RgbaImage::from_pixel(32, 32, Rgba([0x10, 0x20, 0x40, 255]));
        let rep_tile = analyze_b11_icon_image("canary_opaque_tile", &opaque_tile);
        assert!(!rep_tile.corners_transparent);
        assert!(!rep_tile.passes(), "opaque square tile must fail B11");

        // Negative canary 2: flat mid-gray silhouette (transparent corners, zero luminance span) MUST FAIL B11.
        let mut flat = RgbaImage::from_pixel(32, 32, Rgba([0, 0, 0, 0]));
        for y in 4..28 {
            for x in 4..28 {
                flat.put_pixel(x, y, Rgba([128, 128, 128, 255]));
            }
        }
        let rep_flat = analyze_b11_icon_image("canary_flat", &flat);
        assert!(rep_flat.corners_transparent);
        assert!(rep_flat.min_cvd_luma_span < 0.01);
        assert!(
            !rep_flat.passes(),
            "flat single-luminance icon must fail B11"
        );
    }

    #[test]
    fn b5_pixel_analyzer_accepts_1px_hairlines_and_rejects_2px_lines() {
        let bg = Rgba([0x0B, 0x12, 0x20, 255]);
        let line = Rgba([0x27, 0x34, 0x4F, 255]);
        let mut ok_img = RgbaImage::from_pixel(1120, 760, bg);
        for y in [220_u32, 256, 292, 328] {
            for x in 100..800 {
                ok_img.put_pixel(x, y, line);
            }
        }
        for y in 150..680 {
            ok_img.put_pixel(800, y, line);
        }
        let rep = analyze_b5_hairlines(&ok_img);
        assert!(
            rep.passes(b5_expectation_for_viewport(V6)),
            "1 px horizontal + vertical lines must pass B5 wide layout: {rep:?}"
        );
        assert_eq!(rep.horizontal_dividers.len(), 4);
        assert_eq!(rep.vertical_divider_runs, vec![(800, 1)]);

        // Inject a 2 px thick blurred horizontal line
        let mut bad_img = ok_img.clone();
        for x in 100..800 {
            bad_img.put_pixel(x, 257, line);
        }
        let bad_rep = analyze_b5_hairlines(&bad_img);
        assert!(
            !bad_rep.passes(b5_expectation_for_viewport(V6)),
            "2 px horizontal line must fail B5: {bad_rep:?}"
        );
    }

    #[test]
    fn b5_pixel_analyzer_rejects_missing_or_2px_vertical_divider_on_wide_viewports() {
        assert_eq!(
            b5_expectation_for_viewport(V6),
            B5LayoutExpectation::WIDE_SPLIT
        );
        assert_eq!(
            b5_expectation_for_viewport(V10),
            B5LayoutExpectation::WIDE_SPLIT
        );
        assert_eq!(
            b5_expectation_for_viewport(V8),
            B5LayoutExpectation::NARROW_STACKED
        );

        let bg = Rgba([0x0B, 0x12, 0x20, 255]);
        let line = Rgba([0x27, 0x34, 0x4F, 255]);

        // V10 (1920x1080 @ 150%, logical 1280 >= 900) with horizontal 1 px dividers + vertical 1 px at x=1438.
        let mut v10_ok = RgbaImage::from_pixel(1920, 1080, bg);
        for y in [300_u32, 354, 408, 462] {
            for x in 200..1438 {
                v10_ok.put_pixel(x, y, line);
            }
        }
        for y in 200..960 {
            v10_ok.put_pixel(1438, y, line);
        }
        let ok_rep = analyze_b5_hairlines(&v10_ok);
        assert_eq!(ok_rep.vertical_divider_runs, vec![(1438, 1)]);
        assert!(ok_rep.passes(b5_expectation_for_viewport(V10)));

        // Reviewer exact reproduction: replace column x=1438 with left neighbor x=1437 -> MUST FAIL.
        let mut v10_erased = v10_ok.clone();
        for y in 0..v10_erased.height() {
            let left = *v10_erased.get_pixel(1437, y);
            v10_erased.put_pixel(1438, y, left);
        }
        let erased_rep = analyze_b5_hairlines(&v10_erased);
        assert!(erased_rep.vertical_divider_runs.is_empty());
        assert!(
            !erased_rep.passes(b5_expectation_for_viewport(V10)),
            "erased V10 vertical divider MUST fail wide B5 check: {erased_rep:?}"
        );

        // 2 px thick vertical divider at x=1438..=1439 -> MUST FAIL.
        let mut v10_2px = v10_ok;
        for y in 200..960 {
            v10_2px.put_pixel(1439, y, line);
        }
        let thick_rep = analyze_b5_hairlines(&v10_2px);
        assert_eq!(thick_rep.vertical_divider_runs, vec![(1438, 2)]);
        assert!(
            !thick_rep.passes(b5_expectation_for_viewport(V10)),
            "2 px vertical divider MUST fail B5: {thick_rep:?}"
        );

        // V6 flush inspector surface case: 1 px divider at x=799 immediately adjacent to 16 px
        // distinct inspector background fill (x=800..815), matching real V6 Ink/Paper screenshots.
        let surface = Rgba([0x11, 0x1A, 0x2C, 255]);
        let mut v6_flush = RgbaImage::from_pixel(1120, 760, bg);
        for y in [220_u32, 256, 292, 328] {
            for x in 100..799 {
                v6_flush.put_pixel(x, y, line);
            }
        }
        for y in 150..680 {
            v6_flush.put_pixel(799, y, line);
            for x in 800..816 {
                v6_flush.put_pixel(x, y, surface);
            }
        }
        let flush_rep = analyze_b5_hairlines(&v6_flush);
        assert_eq!(flush_rep.vertical_divider_runs, vec![(799, 1)]);
        assert!(flush_rep.passes(b5_expectation_for_viewport(V6)));

        // Erasing x=799 into inspector surface (x=799..815 all surface) -> MUST FAIL.
        let mut v6_erased = v6_flush.clone();
        for y in 150..680 {
            v6_erased.put_pixel(799, y, surface);
        }
        let v6_erased_rep = analyze_b5_hairlines(&v6_erased);
        assert!(v6_erased_rep.vertical_divider_runs.is_empty());
        assert!(!v6_erased_rep.passes(b5_expectation_for_viewport(V6)));

        // Anti-aliased 2 px divider (two slightly different blended columns) beside surface -> MUST FAIL.
        let mut v6_aa2 = v6_flush;
        for y in 150..680 {
            v6_aa2.put_pixel(799, y, Rgba([0x21, 0x2E, 0x45, 255]));
            v6_aa2.put_pixel(800, y, Rgba([0x1A, 0x25, 0x3A, 255]));
        }
        let v6_aa2_rep = analyze_b5_hairlines(&v6_aa2);
        assert_eq!(v6_aa2_rep.vertical_divider_runs, vec![(799, 2)]);
        assert!(!v6_aa2_rep.passes(b5_expectation_for_viewport(V6)));

        // Horizontal-only 1120x760 image: FAILS on wide V6, PASSES on narrow V8 (unless 2 px vertical added).
        let mut h_only = RgbaImage::from_pixel(1120, 760, bg);
        for y in [220_u32, 274, 328] {
            for x in 100..900 {
                h_only.put_pixel(x, y, line);
            }
        }
        let h_only_rep = analyze_b5_hairlines(&h_only);
        assert!(!h_only_rep.passes(b5_expectation_for_viewport(V6)));
        assert!(h_only_rep.passes(b5_expectation_for_viewport(V8)));
        for y in 150..680 {
            h_only.put_pixel(700, y, line);
            h_only.put_pixel(701, y, line);
        }
        assert!(
            !analyze_b5_hairlines(&h_only).passes(b5_expectation_for_viewport(V8)),
            "2 px vertical line must fail even on narrow V8"
        );

        // Thick 40 px surface band clipped at y0 (y=144..183 on 1120x760 where y0=182) must be
        // excluded as a surface band, while a genuine 2 px horizontal divider at y=182..183 MUST FAIL.
        let mut clipped_band = RgbaImage::from_pixel(1120, 760, bg);
        for y in 144..=183 {
            for x in 0..800 {
                clipped_band.put_pixel(x, y, surface);
            }
        }
        for y in [216_u32, 256] {
            for x in 100..780 {
                clipped_band.put_pixel(x, y, line);
            }
        }
        for y in 182..680 {
            clipped_band.put_pixel(799, y, line);
        }
        let clipped_rep = analyze_b5_hairlines(&clipped_band);
        assert_eq!(clipped_rep.horizontal_dividers, vec![(216, 1), (256, 1)]);
        assert!(clipped_rep.passes(b5_expectation_for_viewport(V6)));

        let mut real_2px_at_y0 = RgbaImage::from_pixel(1120, 760, bg);
        for y in [182_u32, 183, 216, 256] {
            for x in 100..780 {
                real_2px_at_y0.put_pixel(x, y, line);
            }
        }
        for y in 182..680 {
            real_2px_at_y0.put_pixel(799, y, line);
        }
        let real_2px_rep = analyze_b5_hairlines(&real_2px_at_y0);
        assert_eq!(
            real_2px_rep.horizontal_dividers,
            vec![(182, 2), (216, 1), (256, 1)]
        );
        assert!(!real_2px_rep.passes(b5_expectation_for_viewport(V6)));

        // v2 Left Settings Panel flush surface case: 16 px panel surface (x=328..343) immediately
        // left of 1 px vertical divider at x=344, with right-pane horizontal dividers (x=345..1120).
        let mut v2_left = RgbaImage::from_pixel(1120, 760, bg);
        for y in [220_u32, 256, 292, 328] {
            for x in 345..1120 {
                v2_left.put_pixel(x, y, line);
            }
        }
        for y in 150..680 {
            for x in 328..344 {
                v2_left.put_pixel(x, y, surface);
            }
            v2_left.put_pixel(344, y, line);
        }
        let v2_rep = analyze_b5_hairlines(&v2_left);
        assert_eq!(v2_rep.vertical_divider_runs, vec![(344, 1)]);
        assert!(v2_rep.passes(b5_expectation_for_viewport(V6)));

        // Erasing v2 Left Panel divider at x=344 -> MUST FAIL.
        let mut v2_erased = v2_left.clone();
        for y in 150..680 {
            v2_erased.put_pixel(344, y, surface);
        }
        let v2_erased_rep = analyze_b5_hairlines(&v2_erased);
        assert!(v2_erased_rep.vertical_divider_runs.is_empty());
        assert!(!v2_erased_rep.passes(b5_expectation_for_viewport(V6)));
    }

    #[test]
    fn judgment_point_a_pixel_analyzer_accepts_552x580_and_rejects_off_size() {
        let backdrop = Rgba([8, 12, 20, 255]);
        let surface = Rgba([0x18, 0x24, 0x3B, 255]);
        let mut ok_img = RgbaImage::from_pixel(1120, 760, backdrop);
        for y in 90..(90 + 580) {
            for x in 284..(284 + 552) {
                ok_img.put_pixel(x, y, surface);
            }
        }
        let rep = analyze_judgment_point_a_modal(&ok_img, false).unwrap();
        assert!(rep.matches_judgment_point_a(), "expected 552x580: {rep:?}");

        let mut bad_img = RgbaImage::from_pixel(1120, 760, backdrop);
        for y in 98..(98 + 564) {
            for x in 284..(284 + 552) {
                bad_img.put_pixel(x, y, surface);
            }
        }
        let bad_rep = analyze_judgment_point_a_modal(&bad_img, false).unwrap();
        assert!(!bad_rep.matches_judgment_point_a());
    }

    #[test]
    fn r4_drag_outline_pixel_analyzer_distinguishes_788x576_from_791x576() {
        let bg = Rgba([0x0B, 0x12, 0x20, 255]);
        let cyan = Rgba([0x3F, 0xD5, 0xF2, 255]);
        let paint_box = |w: u32, h: u32| {
            let mut img = RgbaImage::from_pixel(1120, 760, bg);
            let (x0, y0) = (4_u32, 124_u32);
            let (x1, y1) = (x0 + w - 1, y0 + h - 1);
            for t in 0..2 {
                for x in x0..=x1 {
                    img.put_pixel(x, y0 + t, cyan);
                    img.put_pixel(x, y1 - t, cyan);
                }
                for y in y0..=y1 {
                    img.put_pixel(x0 + t, y, cyan);
                    img.put_pixel(x1 - t, y, cyan);
                }
            }
            img
        };

        let ok = analyze_drag_outline_4px_grid(&paint_box(788, 576), false).unwrap();
        assert_eq!((ok.width, ok.height), (788, 576));
        assert!(ok.is_on_4px_grid());
        assert_eq!(expected_r4_exact_dimensions("SM-02", V6), Some((788, 576)));
        assert_eq!(expected_r4_exact_dimensions("SM-04", V6), None);
        assert!(ok.matches_exact_size(788, 576));

        let bad = analyze_drag_outline_4px_grid(&paint_box(791, 576), false).unwrap();
        assert_eq!((bad.width, bad.height), (791, 576));
        assert!(!bad.is_on_4px_grid());

        // Should-Fix #3: a 4 px shrinkage (784x576) stays on the 4 px grid, yet MUST fail exact SM-02 V6 check.
        let shrunk = analyze_drag_outline_4px_grid(&paint_box(784, 576), false).unwrap();
        assert_eq!((shrunk.width, shrunk.height), (784, 576));
        assert!(shrunk.is_on_4px_grid());
        let (ew, eh) = expected_r4_exact_dimensions("SM-02", V6).unwrap();
        assert!(
            !shrunk.matches_exact_size(ew, eh),
            "SM-02 V6 shrunk to 784x576 MUST fail exact 788x576 check"
        );
    }

    #[test]
    fn r4_convert_empty_drop_outline_rejects_non_hover_even_with_left_panel_and_diagram() {
        for (is_paper, bg, signal, gray) in [
            (
                false,
                Rgba([0x0B, 0x13, 0x22, 255]),
                Rgba([0x38, 0xDC, 0xFF, 255]),
                Rgba([0x75, 0x88, 0xAB, 255]),
            ),
            (
                true,
                Rgba([0xF5, 0xF2, 0xEB, 255]),
                Rgba([0x00, 0x66, 0x80, 255]),
                Rgba([0x7D, 0x77, 0x6A, 255]),
            ),
        ] {
            let paint_scene = |w: u32, h: u32, hover_signal_border: bool| {
                let mut img = RgbaImage::from_pixel(1120, 760, bg);
                // Left panel cyan controls (ruler + selected WAV card) — always present on SC-01.
                for y in 160..200 {
                    for x in 40..300 {
                        img.put_pixel(x, y, signal);
                    }
                }
                // Right-pane diagram bottom track (28 px tall, >450 px wide brand gradient right
                // above the drop zone — mirrors real SC-01 / SC-02 geometry).
                for y in 274..302 {
                    for x in 460..990 {
                        img.put_pixel(x, y, signal);
                    }
                }
                // Drop zone box centered in right pane (520x132 on V6, 2 px inside stroke).
                let x0 = 472_u32;
                let y0 = 360_u32;
                let x1 = x0 + w - 1;
                let y1 = y0 + h - 1;
                let border = if hover_signal_border { signal } else { gray };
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
                img
            };

            // Positive: real SC-02 hover outline passes exact 520x132 on 4 px grid.
            let ok =
                analyze_convert_empty_drop_outline_4px_grid(&paint_scene(520, 132, true), is_paper)
                    .expect("SC-02 hover box must pass");
            assert_eq!((ok.width, ok.height), (520, 132));
            assert!(ok.is_on_4px_grid());
            let (ew, eh) = expected_r4_exact_dimensions("SC-02", V6).unwrap();
            assert!(ok.matches_exact_size(ew, eh));

            // Negative canary (Must-fix 7): non-hover SC-01 image MUST fail even with left ruler + diagram.
            assert!(
                analyze_convert_empty_drop_outline_4px_grid(
                    &paint_scene(520, 132, false),
                    is_paper,
                )
                .is_err(),
                "non-hover SC-01 (is_paper={is_paper}) MUST fail R4 empty drop outline check"
            );

            // Off-grid & wrong-size negative canaries.
            let off_grid =
                analyze_convert_empty_drop_outline_4px_grid(&paint_scene(521, 132, true), is_paper)
                    .unwrap();
            assert!(!off_grid.is_on_4px_grid());
            let shrunk =
                analyze_convert_empty_drop_outline_4px_grid(&paint_scene(516, 132, true), is_paper)
                    .unwrap();
            assert!(!shrunk.matches_exact_size(ew, eh));
        }
    }

    #[test]
    fn r3_flac_stamp_pixel_analyzer_catches_right_border_overflow() {
        let bg = Rgba([0x0B, 0x12, 0x20, 255]);
        let border = Rgba([0x3F, 0xD5, 0xF2, 255]);
        let text = Rgba([0xEE, 0xF3, 0xFA, 255]);
        let make_stamp_img = |text_right_x: u32| {
            let mut img = RgbaImage::from_pixel(720, 560, bg);
            let (x0, x1, y0, y1) = (580_u32, 645_u32, 350_u32, 385_u32);
            for y in y0..=y1 {
                img.put_pixel(x0, y, border);
                img.put_pixel(x1, y, border);
            }
            for x in x0..=x1 {
                img.put_pixel(x, y0, border);
                img.put_pixel(x, y1, border);
            }
            for x in (x0 + 14)..=text_right_x {
                img.put_pixel(x, 368, text);
            }
            img
        };

        let ok = analyze_r3_flac_stamp(&make_stamp_img(640), false, 150).unwrap();
        assert!(ok.passes(), "inside text should pass: {ok:?}");

        let bad = analyze_r3_flac_stamp(&make_stamp_img(649), false, 150).unwrap();
        assert!(!bad.passes(), "overflowing text must fail: {bad:?}");
        assert_eq!(bad.overflow_px, 4);
    }

    #[test]
    fn r3_borderless_four_format_analyzer_rejects_erased_flac_and_synthetic_noise() {
        let bg = Rgba([0x0B, 0x13, 0x22, 255]);
        let green = Rgba([0x28, 0xD1, 0x7C, 255]);
        let red = Rgba([0xE6, 0x52, 0x45, 255]);
        let text = Rgba([0xEE, 0xF3, 0xFA, 255]);

        let paint_rect = |img: &mut RgbaImage, x0: u32, y0: u32, w: u32, h: u32, c: Rgba<u8>| {
            for y in y0..(y0 + h) {
                for x in x0..(x0 + w) {
                    img.put_pixel(x, y, c);
                }
            }
        };

        let make_borderless_row1 = |include_flac_check: bool, flac_text_w: u32| {
            let mut img = RgbaImage::from_pixel(1120, 760, bg);
            // Slot 1: ✓ WAV (x=858..895)
            paint_rect(&mut img, 858, 228, 6, 6, green);
            paint_rect(&mut img, 870, 227, 26, 9, text);
            // Slot 2: × MP3 (x=914..949)
            paint_rect(&mut img, 914, 228, 6, 6, red);
            paint_rect(&mut img, 926, 227, 24, 9, red);
            // Slot 3: × OGG (x=970..1006)
            paint_rect(&mut img, 970, 228, 6, 6, red);
            paint_rect(&mut img, 982, 227, 25, 9, red);
            // Slot 4: ✓ FLAC (x=1026..1065)
            if include_flac_check {
                paint_rect(&mut img, 1026, 228, 6, 6, green);
            }
            if flac_text_w > 0 {
                paint_rect(&mut img, 1038, 227, flac_text_w, 9, text);
            }
            img
        };

        // 1. Complete 4-format Row 1 passes cleanly (FLAC right edge 1064 <= slot_right 1076)
        let ok = analyze_r3_flac_stamp(&make_borderless_row1(true, 27), false, 100).unwrap();
        assert!(
            ok.passes(),
            "valid 4-format borderless Row 1 must pass: {ok:?}"
        );
        assert_eq!(ok.left_x, 1026);

        // 2. M5 canary A: erasing ✓ FLAC completely must FAIL (must NOT fall back to ✓ WAV)
        let erased_flac = make_borderless_row1(false, 0);
        assert!(
            analyze_r3_flac_stamp(&erased_flac, false, 100).is_err(),
            "erasing Row 1 ✓ FLAC must fail R3 instead of matching ✓ WAV"
        );

        // 3. M5 canary B: fake 4x4 green blob + 1 px text pixel inside scan band must FAIL
        let mut fake = RgbaImage::from_pixel(1120, 760, bg);
        paint_rect(&mut fake, 1026, 228, 4, 4, green);
        fake.put_pixel(1038, 230, text);
        assert!(
            analyze_r3_flac_stamp(&fake, false, 100).is_err(),
            "synthetic 4x4 green + 1px text noise must fail R3"
        );

        // 4. M5 canary C: keeping ✓ icon while erasing FLAC text must FAIL
        let no_text = make_borderless_row1(true, 0);
        assert!(
            analyze_r3_flac_stamp(&no_text, false, 100).is_err(),
            "missing FLAC glyphs after ✓ must fail R3"
        );

        // 5. M5 canary D: FLAC glyphs overflowing past slot_right (1076) must FAIL
        let overflow = analyze_r3_flac_stamp(&make_borderless_row1(true, 42), false, 100).unwrap();
        assert!(
            !overflow.passes(),
            "FLAC glyphs extending past slot_right must fail R3: {overflow:?}"
        );
        assert!(overflow.overflow_px > 0);
    }

    #[test]
    fn b9_stats_enforces_120_frames_and_16_7ms_p95_and_max_budget() {
        let fast = vec![2.5_f64; 120];
        let stats = B9Stats::from_samples(&fast).unwrap();
        assert!(stats.passes());

        let mut spike = vec![2.0_f64; 120];
        spike[119] = 17.2;
        assert!(!B9Stats::from_samples(&spike).unwrap().passes());

        let short = vec![1.0_f64; 60];
        assert!(!B9Stats::from_samples(&short).unwrap().passes());

        let pb_scope = b9_measurement_scope("added+many+play_after");
        assert!(
            pb_scope.contains("synthetic playhead") && pb_scope.contains("WASAPI"),
            "playback B9 scope must disclose synthetic playhead & non-audio scope: {pb_scope}"
        );
        let scroll_scope = b9_measurement_scope("confirm+many");
        assert!(scroll_scope.contains("ui-scroll-render"));
        let line = stats.format_line_with_scope(pb_scope);
        assert!(line.contains("p95 2.50 ms") && line.contains("scope="));
    }
}
