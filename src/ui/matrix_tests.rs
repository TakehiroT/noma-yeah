//! Fixed State Matrix v2.1 — Tier 1 Permanent Automated Regression Suite,
//! H1–H12 Blind-Spot Closures, Canary Self-Tests, Coverage Meta-Tests,
//! C-v2 & C8 Full-Source Audits, and Quality Gates A19–A25 (plus A26 in `playback::source`).
//!
//! Architecture reference:
//! - `docs/ARCHITECTURE.md` (§20, §29, §30, §31 — Matrix v2.2 gates A1–A30)
//!
//! Note: `src/ui/theme.rs`'s static source scanners stop at the first `#[cfg(test)]` line.
//! Placing `#[cfg(test)]` directly below keeps this test module excluded from production scans
//! while keeping all test paths under `ui::matrix_tests::*`.

#[cfg(test)]
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use egui::accesskit::Role;
use egui::{pos2, vec2, Align2, Color32, Key, Order, Pos2, Rect, Sense, Stroke, UiBuilder, Vec2};
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use egui_kittest::Harness;
use regex::Regex;

use super::theme::{self, ThemeMode, UiPreferences};
use super::tools::ToolKind;
use super::{AppMode, ConvertNotice, Run};
use crate::error::{AppError, ProcessingError};
use crate::metadata::actions::TagAction;
use crate::metadata::artwork::{encode_rgba_to_png, prepare_picture_slot};
use crate::metadata::model::{
    AudioFormat, AudioStreamInfo, ContainerDiagnostics, FieldPatch, FileDiff, FileMetadataSnapshot,
    FileRevision, ImageInput, OggMetadataMode, PictureKind, TagPatch, TrackMetadata,
};
use crate::metadata::{BatchEditOptions, BatchEditPlan, PlannedFileEdit, UndoBatchSummary};
use crate::pipeline::{ConvertAudioReport, OutputFormatKind, PlannedOutput};
use crate::preset::{builtin_presets, Preset, PresetKind, MAX_PRESET_NAME_LEN};
use crate::selection::{InputIssue, WavItem};
use crate::session::metadata::{
    MetadataCommand, MetadataEffect, MetadataEntryId, MetadataEntryStatus, MetadataPhase,
};
use crate::session::{
    Command, Effect, EntryId, FadeOut, FormatSet, Mp3Mode, PlanRequest, PlannedBatch, Settings,
    SilenceMs, WorkerEvent,
};

type AppHarness<'a> = Harness<'a, super::App>;

// ============================================================================
// 1. Fixed State Matrix v2.0 Declarative Schema (§2.1 – §2.4)
// ============================================================================

/// Axis V: Fixed 10 viewport × zoom conditions (§2.1).
#[derive(Debug, Clone, Copy, PartialEq)]
struct ViewportSpec {
    id: &'static str,
    phys_w: f32,
    phys_h: f32,
    zoom: f32,
}

impl ViewportSpec {
    const fn logical_size(self) -> Vec2 {
        vec2(self.phys_w / self.zoom, self.phys_h / self.zoom)
    }

    /// B3 4 px grid + Judgment Point A reference viewport (`V6`: 1120×760 @ 100%).
    fn is_b3_reference(self) -> bool {
        self.id == "V6"
    }

    fn is_narrow(self) -> bool {
        self.logical_size().x < super::RESPONSIVE_INSPECTOR_BREAKPOINT
    }
}

const VIEWPORTS: [ViewportSpec; 10] = [
    ViewportSpec {
        id: "V1",
        phys_w: 720.0,
        phys_h: 560.0,
        zoom: 1.0,
    },
    ViewportSpec {
        id: "V2",
        phys_w: 720.0,
        phys_h: 560.0,
        zoom: 1.15,
    },
    ViewportSpec {
        id: "V3",
        phys_w: 720.0,
        phys_h: 560.0,
        zoom: 1.3,
    },
    ViewportSpec {
        id: "V4",
        phys_w: 720.0,
        phys_h: 560.0,
        zoom: 1.5,
    },
    ViewportSpec {
        id: "V5",
        phys_w: 900.0,
        phys_h: 760.0,
        zoom: 1.0,
    },
    ViewportSpec {
        id: "V6",
        phys_w: 1120.0,
        phys_h: 760.0,
        zoom: 1.0,
    },
    ViewportSpec {
        id: "V7",
        phys_w: 1120.0,
        phys_h: 760.0,
        zoom: 1.15,
    },
    ViewportSpec {
        id: "V8",
        phys_w: 1120.0,
        phys_h: 760.0,
        zoom: 1.5,
    },
    ViewportSpec {
        id: "V9",
        phys_w: 1920.0,
        phys_h: 1080.0,
        zoom: 1.0,
    },
    ViewportSpec {
        id: "V10",
        phys_w: 1920.0,
        phys_h: 1080.0,
        zoom: 1.5,
    },
];

/// Representative 5 viewports for D6 (1000-track) Tier 1 execution (§2.5).
const D6_VIEWPORT_IDS: [&str; 5] = ["V1", "V3", "V4", "V6", "V8"];

/// Axis T: Both fixed themes (§2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThemeSpec {
    id: &'static str,
    mode: ThemeMode,
}

const THEMES: [ThemeSpec; 2] = [
    ThemeSpec {
        id: "T1",
        mode: ThemeMode::Ink,
    },
    ThemeSpec {
        id: "T2",
        mode: ThemeMode::Paper,
    },
];

/// Axis D: Fixed 8 data profiles (§2.3 — D8 unorganized realistic input added in Matrix v2.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DataProfile {
    D1,
    D2,
    D3,
    D4,
    D5,
    D6,
    D7,
    D8,
}

impl DataProfile {
    const ALL: [Self; 8] = [
        Self::D1,
        Self::D2,
        Self::D3,
        Self::D4,
        Self::D5,
        Self::D6,
        Self::D7,
        Self::D8,
    ];
}

/// Axis S: Fixed 38 screen & overlay states (§2.4 — SC-15/SC-16 in v2.0, SC-17..SC-19/SM-15 in v2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ScreenId {
    // Global (4)
    Sg01,
    Sg02,
    Sg03,
    Sg04,
    // Convert (19)
    Sc01,
    Sc02,
    Sc03,
    Sc04,
    Sc05,
    Sc06,
    Sc07,
    Sc08,
    Sc09,
    Sc10,
    Sc11,
    Sc12,
    Sc13,
    Sc14,
    Sc15,
    Sc16,
    Sc17,
    Sc18,
    Sc19,
    // Tag Edit / Metadata (15)
    Sm01,
    Sm02,
    Sm03,
    Sm04,
    Sm05,
    Sm06,
    Sm07,
    Sm08,
    Sm09,
    Sm10,
    Sm11,
    Sm12,
    Sm13,
    Sm14,
    Sm15,
}

impl ScreenId {
    const ALL: [Self; 38] = [
        Self::Sg01,
        Self::Sg02,
        Self::Sg03,
        Self::Sg04,
        Self::Sc01,
        Self::Sc02,
        Self::Sc03,
        Self::Sc04,
        Self::Sc05,
        Self::Sc06,
        Self::Sc07,
        Self::Sc08,
        Self::Sc09,
        Self::Sc10,
        Self::Sc11,
        Self::Sc12,
        Self::Sc13,
        Self::Sc14,
        Self::Sc15,
        Self::Sc16,
        Self::Sc17,
        Self::Sc18,
        Self::Sc19,
        Self::Sm01,
        Self::Sm02,
        Self::Sm03,
        Self::Sm04,
        Self::Sm05,
        Self::Sm06,
        Self::Sm07,
        Self::Sm08,
        Self::Sm09,
        Self::Sm10,
        Self::Sm11,
        Self::Sm12,
        Self::Sm13,
        Self::Sm14,
        Self::Sm15,
    ];

    const fn code(self) -> &'static str {
        match self {
            Self::Sg01 => "SG-01",
            Self::Sg02 => "SG-02",
            Self::Sg03 => "SG-03",
            Self::Sg04 => "SG-04",
            Self::Sc01 => "SC-01",
            Self::Sc02 => "SC-02",
            Self::Sc03 => "SC-03",
            Self::Sc04 => "SC-04",
            Self::Sc05 => "SC-05",
            Self::Sc06 => "SC-06",
            Self::Sc07 => "SC-07",
            Self::Sc08 => "SC-08",
            Self::Sc09 => "SC-09",
            Self::Sc10 => "SC-10",
            Self::Sc11 => "SC-11",
            Self::Sc12 => "SC-12",
            Self::Sc13 => "SC-13",
            Self::Sc14 => "SC-14",
            Self::Sc15 => "SC-15",
            Self::Sc16 => "SC-16",
            Self::Sc17 => "SC-17",
            Self::Sc18 => "SC-18",
            Self::Sc19 => "SC-19",
            Self::Sm01 => "SM-01",
            Self::Sm02 => "SM-02",
            Self::Sm03 => "SM-03",
            Self::Sm04 => "SM-04",
            Self::Sm05 => "SM-05",
            Self::Sm06 => "SM-06",
            Self::Sm07 => "SM-07",
            Self::Sm08 => "SM-08",
            Self::Sm09 => "SM-09",
            Self::Sm10 => "SM-10",
            Self::Sm11 => "SM-11",
            Self::Sm12 => "SM-12",
            Self::Sm13 => "SM-13",
            Self::Sm14 => "SM-14",
            Self::Sm15 => "SM-15",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MatrixEntry {
    screen: ScreenId,
    profiles: &'static [DataProfile],
    /// When `true` (`SC-15`), this screen exists only on narrow viewports (`logical_w < 900 pt`).
    narrow_only: bool,
}

/// Declarative binding of all 38 Matrix v2.1 screen states to their applicable data profiles (§2.4).
const MATRIX_TABLE: [MatrixEntry; 38] = [
    MatrixEntry {
        screen: ScreenId::Sg01,
        profiles: &[DataProfile::D1],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sg02,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sg03,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sg04,
        profiles: &[DataProfile::D1],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc01,
        profiles: &[DataProfile::D1, DataProfile::D3, DataProfile::D5],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc02,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc03,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D3,
            DataProfile::D4,
            DataProfile::D6,
            DataProfile::D8,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc04,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc05,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D4,
            DataProfile::D6,
            DataProfile::D7,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc06,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc07,
        profiles: &[DataProfile::D1, DataProfile::D3],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc08,
        profiles: &[DataProfile::D1, DataProfile::D2, DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc09,
        profiles: &[DataProfile::D1, DataProfile::D3],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc10,
        profiles: &[DataProfile::D2, DataProfile::D4, DataProfile::D5],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc11,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D3,
            DataProfile::D4,
            DataProfile::D6,
            DataProfile::D8,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc12,
        profiles: &[DataProfile::D1, DataProfile::D3, DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc13,
        profiles: &[
            DataProfile::D1,
            DataProfile::D3,
            DataProfile::D4,
            DataProfile::D8,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc14,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc15,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D3,
            DataProfile::D8,
        ],
        narrow_only: true,
    },
    MatrixEntry {
        screen: ScreenId::Sc16,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D4,
            DataProfile::D8,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc17,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D3,
            DataProfile::D6,
            DataProfile::D8,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc18,
        profiles: &[DataProfile::D3, DataProfile::D8],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sc19,
        profiles: &[DataProfile::D4],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm01,
        profiles: &[DataProfile::D1],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm02,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm03,
        profiles: &[DataProfile::D1, DataProfile::D6],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm04,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm05,
        profiles: &[DataProfile::D1, DataProfile::D4],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm06,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D4,
            DataProfile::D7,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm07,
        profiles: &[DataProfile::D1, DataProfile::D4],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm08,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm09,
        profiles: &[DataProfile::D1, DataProfile::D2, DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm10,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm11,
        profiles: &[DataProfile::D2, DataProfile::D5],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm12,
        profiles: &[
            DataProfile::D1,
            DataProfile::D2,
            DataProfile::D4,
            DataProfile::D6,
        ],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm13,
        profiles: &[DataProfile::D1, DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm14,
        profiles: &[DataProfile::D7],
        narrow_only: false,
    },
    MatrixEntry {
        screen: ScreenId::Sm15,
        profiles: &[DataProfile::D1, DataProfile::D2],
        narrow_only: false,
    },
];

/// Registered ToolKind list verified by coverage meta-test (§5.2 #2).
const MATRIX_TOOLS: [ToolKind; 6] = [
    ToolKind::FilenameToTag,
    ToolKind::TextList,
    ToolKind::AutoNumber,
    ToolKind::TagToTag,
    ToolKind::TagToFilename,
    ToolKind::ReplaceClean,
];

/// Registered OutputFormatKind list verified by coverage meta-test (§5.2 #2).
const MATRIX_FORMATS: [OutputFormatKind; 4] = OutputFormatKind::ALL;

/// Expected stamps sets for Collector 4 (H5).
const NO_STAMPS: &[&str] = &[];
const SINGLE_WAV_STAMP: &[&str] = &["WAV"];
const ALL_FOUR_STAMPS: &[&str] = &["WAV", "MP3", "OGG", "FLAC"];

/// Executed `(viewport_id, theme_id, screen, data_profile)` cell recorded ONLY when that exact
/// screen+profile state is entered and audited.
type ExecutedCell = (&'static str, &'static str, ScreenId, DataProfile);

fn tool_tag(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::FilenameToTag => "FilenameToTag",
        ToolKind::TextList => "TextList",
        ToolKind::AutoNumber => "AutoNumber",
        ToolKind::TagToTag => "TagToTag",
        ToolKind::TagToFilename => "TagToFilename",
        ToolKind::ReplaceClean => "ReplaceClean",
    }
}

/// Mandatory Matrix v2.0 §2.4 sub-states that MUST be entered and verified in the live matrix execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RequiredSubstate {
    // v1.0 inherited mandatory substates
    Sc05C2pa12Tracks,
    Sc06InlineEditActive,
    Sc08Tool(&'static str),
    Sc08NarrowTextListPreview,
    Sc08NarrowTagToFilenameOutputCandidate,
    Sc08NarrowFilenameToTagSkipReason,
    Sc09FadeOutOnTopAndBottom,
    Sc09All5ComboBoxes,
    Sc11RowDiffExpanded,
    Sc12SingleFormatPlanning,
    Sc12SingleFormatRunning,
    Sc12SingleFormatStopping,
    Sc12FourFormatRunning,
    Sc12FourFormatStopping,
    Sc13SingleFormatDoneAndRowMenu,
    Sc13FourFormatDoneFailedMixedAndInputReadFail,
    Sm05All7StatusWords,
    Sm08InlineEditActive,
    Sm09Tool(&'static str),
    Sm09NarrowTextListPreview,
    Sm09NarrowFilenameToTagSkipReason,
    Sm09NarrowTagToFilenamePreview,
    Sm12SaveOptions4ComboBoxes,
    Sm13All6BusyPhases,
    D6Sc05C2pa1000Tracks,
    D6Sc11ScrollBottomReached,
    D6Sm12ScrollBottomReached,
    // v2.0 newly added mandatory substates (Phase 0-3 coverage)
    Sc01EmptyPurposeAndDiagram,
    Sc03D8UntaggedTwoPaneNoTags,
    Sc05TagAdjustScopeSwitchAndBanner,
    Sc07PurposePresetSwitch,
    Sc11D8UneditedConfirmNoTagUi,
    Sc11ReadOnlyDetailSettingsDrawer,
    Sc12ReadOnlySettingsSummary,
    Sc13D8SilenceFeedbackZeroClick,
    Sc13CompletionDetailDrawer,
    Sc15NarrowSettingsDrawer,
    Sc16PostDoneCustomDirRetryAndRequeue,
    Sm01To14PermanentDirectEditBand,
    // v2.1 newly added mandatory playback substates (PR 1-4 coverage)
    Sc17BeforeCutLinesAndAfterVirtualFade,
    Sc17ForegroundDrawerShrunkDock,
    Sc18FourFormatDropdownAndDetailDrawer,
    Sc19DeviceAndMissingFileErrorRecovery,
    Sm15SimplePlaybackAllFormatsAndRailClearance,
    D6Sc17Playing1000TracksScroll,
}

#[derive(Debug, Default, Clone)]
struct ExecutionRecord {
    cells: BTreeSet<ExecutedCell>,
    substates: BTreeSet<(&'static str, &'static str, RequiredSubstate)>,
}

impl ExecutionRecord {
    fn record_cell(
        &mut self,
        vp: ViewportSpec,
        th: ThemeSpec,
        screen: ScreenId,
        profile: DataProfile,
    ) {
        self.cells.insert((vp.id, th.id, screen, profile));
    }

    fn record_substate(&mut self, vp: ViewportSpec, th: ThemeSpec, substate: RequiredSubstate) {
        self.substates.insert((vp.id, th.id, substate));
    }

    fn merge(&mut self, other: Self) {
        self.cells.extend(other.cells);
        self.substates.extend(other.substates);
    }
}

fn expected_tier1_main_coverage() -> ExecutionRecord {
    expected_tier1_main_coverage_for_themes(&THEMES)
}

fn expected_tier1_main_coverage_for_themes(themes: &[ThemeSpec]) -> ExecutionRecord {
    let mut expected = ExecutionRecord::default();
    for vp in VIEWPORTS {
        for &th in themes {
            for entry in MATRIX_TABLE {
                if entry.narrow_only && !vp.is_narrow() {
                    continue;
                }
                for &profile in entry.profiles {
                    if profile != DataProfile::D6 {
                        expected.record_cell(vp, th, entry.screen, profile);
                    }
                }
            }
            for sub in [
                RequiredSubstate::Sc01EmptyPurposeAndDiagram,
                RequiredSubstate::Sc03D8UntaggedTwoPaneNoTags,
                RequiredSubstate::Sc05C2pa12Tracks,
                RequiredSubstate::Sc05TagAdjustScopeSwitchAndBanner,
                RequiredSubstate::Sc06InlineEditActive,
                RequiredSubstate::Sc07PurposePresetSwitch,
                RequiredSubstate::Sc09FadeOutOnTopAndBottom,
                RequiredSubstate::Sc09All5ComboBoxes,
                RequiredSubstate::Sc11RowDiffExpanded,
                RequiredSubstate::Sc11D8UneditedConfirmNoTagUi,
                RequiredSubstate::Sc11ReadOnlyDetailSettingsDrawer,
                RequiredSubstate::Sc12SingleFormatPlanning,
                RequiredSubstate::Sc12SingleFormatRunning,
                RequiredSubstate::Sc12SingleFormatStopping,
                RequiredSubstate::Sc12FourFormatRunning,
                RequiredSubstate::Sc12FourFormatStopping,
                RequiredSubstate::Sc12ReadOnlySettingsSummary,
                RequiredSubstate::Sc13SingleFormatDoneAndRowMenu,
                RequiredSubstate::Sc13FourFormatDoneFailedMixedAndInputReadFail,
                RequiredSubstate::Sc13D8SilenceFeedbackZeroClick,
                RequiredSubstate::Sc13CompletionDetailDrawer,
                RequiredSubstate::Sc16PostDoneCustomDirRetryAndRequeue,
                RequiredSubstate::Sc17BeforeCutLinesAndAfterVirtualFade,
                RequiredSubstate::Sc18FourFormatDropdownAndDetailDrawer,
                RequiredSubstate::Sc19DeviceAndMissingFileErrorRecovery,
                RequiredSubstate::Sm01To14PermanentDirectEditBand,
                RequiredSubstate::Sm05All7StatusWords,
                RequiredSubstate::Sm08InlineEditActive,
                RequiredSubstate::Sm12SaveOptions4ComboBoxes,
                RequiredSubstate::Sm13All6BusyPhases,
                RequiredSubstate::Sm15SimplePlaybackAllFormatsAndRailClearance,
            ] {
                expected.record_substate(vp, th, sub);
            }
            if !vp.is_narrow() {
                expected.record_substate(vp, th, RequiredSubstate::Sc17ForegroundDrawerShrunkDock);
            }
            for kind in MATRIX_TOOLS {
                expected.record_substate(vp, th, RequiredSubstate::Sc08Tool(tool_tag(kind)));
                expected.record_substate(vp, th, RequiredSubstate::Sm09Tool(tool_tag(kind)));
            }
            if vp.is_narrow() {
                for sub in [
                    RequiredSubstate::Sc08NarrowTextListPreview,
                    RequiredSubstate::Sc08NarrowTagToFilenameOutputCandidate,
                    RequiredSubstate::Sc08NarrowFilenameToTagSkipReason,
                    RequiredSubstate::Sc15NarrowSettingsDrawer,
                    RequiredSubstate::Sm09NarrowTextListPreview,
                    RequiredSubstate::Sm09NarrowFilenameToTagSkipReason,
                    RequiredSubstate::Sm09NarrowTagToFilenamePreview,
                ] {
                    expected.record_substate(vp, th, sub);
                }
            }
        }
    }
    expected
}

fn expected_tier1_d6_coverage() -> ExecutionRecord {
    let mut expected = ExecutionRecord::default();
    for vp in VIEWPORTS
        .iter()
        .copied()
        .filter(|vp| D6_VIEWPORT_IDS.contains(&vp.id))
    {
        for th in THEMES {
            for entry in MATRIX_TABLE {
                if entry.profiles.contains(&DataProfile::D6) {
                    expected.record_cell(vp, th, entry.screen, DataProfile::D6);
                }
            }
            for sub in [
                RequiredSubstate::D6Sc05C2pa1000Tracks,
                RequiredSubstate::D6Sc11ScrollBottomReached,
                RequiredSubstate::D6Sc17Playing1000TracksScroll,
                RequiredSubstate::D6Sm12ScrollBottomReached,
            ] {
                expected.record_substate(vp, th, sub);
            }
        }
    }
    expected
}

fn validate_matrix_coverage(
    suite: &str,
    expected: &ExecutionRecord,
    actual: &ExecutionRecord,
) -> Result<(), String> {
    let missing_cells: Vec<String> = expected
        .cells
        .difference(&actual.cells)
        .map(|(vp, th, s, d)| format!("{vp}/{th} {}/{d:?}", s.code()))
        .collect();
    let unexpected_cells: Vec<String> = actual
        .cells
        .difference(&expected.cells)
        .map(|(vp, th, s, d)| format!("{vp}/{th} {}/{d:?}", s.code()))
        .collect();
    let missing_substates: Vec<String> = expected
        .substates
        .difference(&actual.substates)
        .map(|(vp, th, sub)| format!("{vp}/{th} {sub:?}"))
        .collect();
    if missing_cells.is_empty() && unexpected_cells.is_empty() && missing_substates.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing_cells.is_empty() {
        parts.push(format!(
            "missing {} cell(s): {}",
            missing_cells.len(),
            missing_cells
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !unexpected_cells.is_empty() {
        parts.push(format!(
            "unregistered {} cell(s): {}",
            unexpected_cells.len(),
            unexpected_cells
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !missing_substates.is_empty() {
        parts.push(format!(
            "missing {} required substate(s): {}",
            missing_substates.len(),
            missing_substates
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Err(format!("{suite} coverage mismatch: {}", parts.join(" | ")))
}

// ============================================================================
// 2. Fixed Boundary Fixtures & Real AppError Helpers (D1–D7, H10)
// ============================================================================

/// 120-character Japanese title/album value (D2).
const LONG_VALUE_120: &str = "冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル冬の夜の静かな計器マスタリング最終確認用タイトル";
/// 120-character no-space filename (D2).
const LONG_FILENAME_120: &str = "01_winter_night_quiet_instrument_mastering_final_verification_track_2026_deluxe_edition_remastered_version_012345678.wav";
/// 100-character user preset names — JP & no-space ASCII (D2).
const LONG_PRESET_NAMES: [&str; 2] = [
    "冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット冬の夜の静かな計器マスタリング最終確認用プリセット",
    "Winter_Night_Quiet_Instrument_Mastering_Final_Delivery_Preset_2026_Extended_Edition_For_Distribution",
];
/// Long Vorbis extended tag key/value (D2).
const LONG_TAG_KEY: &str = "MUSICBRAINZ_RELEASE_GROUP_ID_FOR_THE_WINTER_NIGHT_EP_DELUXE_EDITION";
const LONG_TAG_VALUE: &str = "Winter Night EP (Deluxe Edition) — remastered for the 2026 distribution, with the quiet instrumental takes and the live recordings";
/// 92-character output name template (D2).
const LONG_TEMPLATE_92: &str =
    "$num(%track%,2) - %artist% - %album% - %title% - WinterNightMasteringEdition2026FinalDeliver";

fn native_test_path(win_path: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(win_path)
    }
    #[cfg(not(windows))]
    {
        let bytes = win_path.as_bytes();
        let stripped = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            &win_path[2..]
        } else {
            win_path
        };
        let posix = stripped.replace('\\', "/");
        if posix.starts_with('/') {
            PathBuf::from(posix)
        } else {
            PathBuf::from(format!("/{posix}"))
        }
    }
}

fn long_path_200(file_name: &str) -> PathBuf {
    #[cfg(windows)]
    let (root, sep) = ("C:\\Users\\user\\Music\\Projects", '\\');
    #[cfg(not(windows))]
    let (root, sep) = ("/Users/user/Music/Projects", '/');
    let mut dir = String::from(root);
    let mut i = 0_u32;
    while dir.len() + 1 + file_name.len() < 200 {
        dir.push(sep);
        dir.push_str(&format!("winter_ep_session_{i:02}"));
        i += 1;
    }
    PathBuf::from(format!("{dir}{sep}{file_name}"))
}

fn long_folder_error_200() -> String {
    format!(
        "フォルダーを開けませんでした: {}",
        long_path_200("01_opening.nomayeah.wav").display()
    )
}

/// Real `AppError::StaleFile` -> `ProcessingError` (H10: never fake localized strings).
fn real_stale_error(path: PathBuf) -> ProcessingError {
    let err = AppError::StaleFile {
        path,
        detail: "mtime changed".to_owned(),
    };
    ProcessingError::from(&err)
}

/// Real `AppError::FileLocked` -> `ProcessingError` (H10).
fn real_locked_error(path: PathBuf) -> ProcessingError {
    let err = AppError::FileLocked {
        path,
        detail: "sharing violation".to_owned(),
    };
    ProcessingError::from(&err)
}

/// Real `AppError::OutputConflict` -> `ProcessingError` (H10).
fn real_output_conflict_error(path: PathBuf) -> ProcessingError {
    let err = AppError::OutputConflict(path);
    ProcessingError::from(&err)
}

/// Real `AppError::InvalidRiff` -> `ProcessingError` (H10).
fn real_invalid_wav_error() -> ProcessingError {
    let err = AppError::InvalidRiff("unexpected EOF in RIFF header".to_owned());
    ProcessingError::from(&err)
}

/// Real `AppError::Metadata` -> Japanese reason string via `ProcessingError` (H10).
fn real_metadata_read_error_text() -> String {
    let err = AppError::Metadata("corrupt ID3v2 frame header".to_owned());
    ProcessingError::from(&err).reason_ja()
}

fn build_app(vp: ViewportSpec, theme_spec: ThemeSpec) -> AppHarness<'static> {
    let mut h = Harness::builder()
        .with_size(vp.logical_size())
        .with_pixels_per_point(vp.zoom)
        .build_eframe(|cc| super::App::new(cc));
    let prefs = UiPreferences {
        theme: theme_spec.mode,
        reduce_motion: false,
        zoom_factor: 1.0,
        ..UiPreferences::default()
    };
    h.state_mut().view.prefs = prefs.clone();
    h.state_mut().view.zoom_seen = 1.0;
    h.state_mut().presets = builtin_presets();
    theme::apply_preferences(&h.ctx, &prefs);
    h.run();
    h.run();
    h
}

fn settle(h: &mut AppHarness<'_>) {
    h.run();
    h.run();
}

fn settle_steps(h: &mut AppHarness<'_>, steps: usize) {
    h.run_steps(steps);
}

fn pointer_gone(h: &mut AppHarness<'_>) {
    h.event(egui::Event::PointerGone);
    h.run_steps(2);
}

fn wheel_vertical(h: &mut AppHarness<'_>, at: Pos2, delta_y: f32) {
    h.hover_at(at);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, delta_y),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(10);
    pointer_gone(h);
}

fn make_snapshot(
    path: PathBuf,
    format: AudioFormat,
    title: Option<&str>,
    artist: Option<&str>,
    album: Option<&str>,
) -> FileMetadataSnapshot {
    FileMetadataSnapshot {
        revision: FileRevision::from_bytes(path.to_string_lossy().as_bytes(), 0),
        path,
        format,
        audio_info: AudioStreamInfo {
            sample_rate: Some(48_000),
            channels: Some(2),
            bits_per_sample: Some(24),
            bitrate_kbps: None,
            duration_ms: Some(185_000),
        },
        metadata: TrackMetadata {
            title: title.map(ToOwned::to_owned),
            artist: artist.map(ToOwned::to_owned),
            album: album.map(ToOwned::to_owned),
            ..TrackMetadata::default()
        },
        diagnostics: ContainerDiagnostics::default(),
    }
}

fn queue_tracks(h: &mut AppHarness<'_>, specs: &[(PathBuf, Option<&str>, Option<&str>)]) {
    let items: Vec<WavItem> = specs
        .iter()
        .map(|(path, _, _)| WavItem {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "track.wav".to_owned()),
            path: path.clone(),
            size: 12_000_000,
        })
        .collect();
    h.state_mut().session.apply(Command::Add(items, Vec::new()));
    let ids = h.state().session.track_ids();
    let reads = ids
        .iter()
        .zip(specs)
        .map(|(id, (path, title, artist))| {
            let snap = make_snapshot(path.clone(), AudioFormat::Wav, *title, *artist, None);
            (*id, Ok(Box::new(snap)))
        })
        .collect();
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(reads));
    settle(h);
}

fn plan_to_ready(h: &mut AppHarness<'_>) {
    let settings = h.state().settings.clone();
    let Some(Effect::Plan(request)) = h
        .state_mut()
        .session
        .apply(Command::ProcessAll(settings))
        .pop()
    else {
        panic!("expected Effect::Plan when transitioning to Ready");
    };
    let batches = build_planned_batches(&request);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(batches)));
    settle(h);
}

fn build_planned_batches(request: &PlanRequest) -> Vec<PlannedBatch> {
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
                    _ => make_snapshot(input.clone(), AudioFormat::Wav, None, None, None),
                })
                .collect();
            let mut metadata = crate::pipeline::plan_conversion_metadata_from_snapshots(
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
            for (idx, item) in metadata.iter_mut().enumerate() {
                if matches!(
                    batch.snapshots.get(idx),
                    Some(crate::session::InputMetadata::Failed(_))
                ) {
                    let notice = "入力タグを読めませんでした（変換はそのまま行えます）".to_owned();
                    item.warnings.push(notice.clone());
                    item.diff.warnings.push(notice);
                }
            }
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

fn start_running(h: &mut AppHarness<'_>) -> Vec<EntryId> {
    plan_to_ready(h);
    let settings = h.state().settings.clone();
    let effects = h.state_mut().session.apply(Command::ProcessAll(settings));
    let Some(Effect::Run(request)) = effects.into_iter().next() else {
        panic!("expected Effect::Run");
    };
    settle_steps(h, 2);
    request.jobs.iter().map(|job| job.id).collect()
}

fn make_report(output: &str, format: &str) -> ConvertAudioReport {
    ConvertAudioReport {
        output_size_bytes: 2_048_000,
        ogg: None,
        input_path: "C:/audio/in.wav".to_owned(),
        output_path: output.to_owned(),
        original_duration_ms: 186_400,
        resulting_duration_ms: 185_000,
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 24,
        preserved_chunks: Vec::new(),
        output_format: format.to_owned(),
        mp3_bitrate_kbps: (format == "mp3").then_some(192),
        mp3_vbr_quality: None,
        mp3_resampled_to_48khz: None,
        metadata_copied: true,
        metadata_written: true,
        artwork_embedded: false,
        c2pa_removed: false,
        metadata_warnings: Vec::new(),
        normalize_applied: true,
        detected_head_silence_ms: Some(120),
        detected_tail_silence_ms: Some(1_280),
        fade_out_applied: None,
        fade_out_detect_rms_dbfs: None,
    }
}

/// Fixed Matrix v2.0 `D8` realistic unorganized input specification (§2.3):
/// completely untagged, multi-folder mix, realistic Japanese/space/parens filenames,
/// covering all 4 silence shapes (trimmed, padded, unchanged, abrupt tail).
#[derive(Clone, Copy)]
struct D8TrackSpec {
    path: &'static str,
    orig_ms: u64,
    res_ms: u64,
    head_ms: u64,
    tail_ms: u64,
    fade_applied: bool,
}

const D8_TRACK_SPECS: [D8TrackSpec; 4] = [
    D8TrackSpec {
        path: r"C:\Music\RawTake\final_mix_take3_20261203.wav",
        orig_ms: 222_000,
        res_ms: 203_600,
        head_ms: 1_400,
        tail_ms: 18_500,
        fade_applied: false,
    },
    D8TrackSpec {
        path: r"D:\Recordings\2026-12\録音 2026-12-03 21-15.wav",
        orig_ms: 250_000,
        res_ms: 251_380,
        head_ms: 0,
        tail_ms: 120,
        fade_applied: false,
    },
    D8TrackSpec {
        path: r"C:\Music\RawTake\track (master).wav",
        orig_ms: 178_000,
        res_ms: 178_000,
        head_ms: 500,
        tail_ms: 1_000,
        fade_applied: false,
    },
    D8TrackSpec {
        path: r"D:\Recordings\2026-12\live_cut_no_tail.wav",
        orig_ms: 204_000,
        res_ms: 205_300,
        head_ms: 200,
        tail_ms: 0,
        fade_applied: true,
    },
];

fn queue_d8_tracks(h: &mut AppHarness<'_>) {
    let items: Vec<WavItem> = D8_TRACK_SPECS
        .iter()
        .map(|spec| {
            let path = native_test_path(spec.path);
            WavItem {
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path,
                size: 24_000_000,
            }
        })
        .collect();
    h.state_mut().session.apply(Command::Add(items, Vec::new()));
    let ids = h.state().session.track_ids();
    let reads: Vec<_> = ids
        .iter()
        .zip(&D8_TRACK_SPECS)
        .map(|(id, spec)| {
            let mut snap =
                make_snapshot(PathBuf::from(spec.path), AudioFormat::Wav, None, None, None);
            snap.audio_info.duration_ms = Some(spec.orig_ms);
            snap.metadata = TrackMetadata::default();
            (*id, Ok(Box::new(snap)))
        })
        .collect();
    h.state_mut()
        .session
        .apply(WorkerEvent::MetadataRead(reads));
    settle(h);
}

fn make_d8_report(
    spec: D8TrackSpec,
    output: &Path,
    norm_enabled: bool,
    with_fade: bool,
) -> ConvertAudioReport {
    let mut rep = make_report(&output.display().to_string(), "wav");
    rep.input_path = spec.path.to_owned();
    rep.original_duration_ms = spec.orig_ms;
    rep.resulting_duration_ms = if norm_enabled {
        spec.res_ms
    } else {
        spec.orig_ms
    };
    rep.normalize_applied = norm_enabled;
    rep.detected_head_silence_ms = norm_enabled.then_some(spec.head_ms);
    rep.detected_tail_silence_ms = norm_enabled.then_some(spec.tail_ms);
    rep.fade_out_applied = with_fade.then_some(spec.fade_applied);
    rep.fade_out_detect_rms_dbfs =
        with_fade.then_some(if spec.fade_applied { -18.4 } else { -52.0 });
    rep.metadata_copied = false;
    rep.metadata_written = false;
    rep
}

fn start_retry_running(h: &mut AppHarness<'_>) -> Vec<(EntryId, PathBuf)> {
    let settings = h.state().settings.clone();
    let effects = h.state_mut().session.apply(Command::RetryFailed(settings));
    let Some(Effect::Plan(request)) = effects.into_iter().next() else {
        panic!("expected Effect::Plan from Command::RetryFailed");
    };
    let planned = build_planned_batches(&request);
    h.state_mut()
        .session
        .apply(WorkerEvent::Planned(Ok(planned)));
    let settings = h.state().settings.clone();
    let effects = h.state_mut().session.apply(Command::ProcessAll(settings));
    let Some(Effect::Run(run_req)) = effects.into_iter().next() else {
        panic!("expected Effect::Run after RetryFailed plan");
    };
    settle_steps(h, 2);
    run_req
        .jobs
        .into_iter()
        .map(|j| (j.id, j.job.output))
        .collect()
}

fn add_long_user_presets(h: &mut AppHarness<'_>) {
    let base = builtin_presets()
        .into_iter()
        .find(|p| p.kind == PresetKind::Convert)
        .expect("built-in convert preset");
    for name in LONG_PRESET_NAMES {
        assert_eq!(name.chars().count(), MAX_PRESET_NAME_LEN);
        h.state_mut().presets.push(Preset {
            name: name.to_owned(),
            description: Some("配布サイト向けの組み合わせ".to_owned()),
            builtin: false,
            ..base.clone()
        });
    }
    settle(h);
}

const METADATA_WORKER_DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const METADATA_WORKER_WAIT_SLICE: Duration = Duration::from_millis(50);
const METADATA_WORKER_MAX_DRAIN_ROUNDS: usize = 16;

const fn matrix_worker_count_for(
    job_count: usize,
    available_cpus: usize,
    test_threads_override: Option<usize>,
) -> usize {
    if job_count == 0 {
        return 0;
    }
    let cpu_cap = if available_cpus == 0 {
        1
    } else {
        available_cpus
    };
    let cap = match test_threads_override {
        Some(override_cap) if override_cap > 0 && override_cap < cpu_cap => override_cap,
        _ => cpu_cap,
    };
    if job_count < cap {
        job_count
    } else {
        cap
    }
}

fn matrix_worker_count(job_count: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2);
    let override_cap = std::env::var("RUST_TEST_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0);
    matrix_worker_count_for(job_count, cpus, override_cap)
}

/// Runs matrix viewport/theme jobs with a worker pool bounded to `available_parallelism()`.
///
/// Unbounded 1-thread-per-pair fan-out (20 main + 10 D6 + 20 confirm = 50 UI threads, each
/// spawning 3 background worker threads -> 200+ OS threads) severely starves 2-vCPU CI runners
/// and causes `MetadataWorker` filesystem jobs (`UndoJournal::open_default`) to miss short
/// deadlines. Dynamic work-stealing keeps full 20-way speed on high-core dev machines while
/// keeping thread counts bounded on constrained runners.
fn run_matrix_jobs_bounded<T, R, F>(jobs: Vec<T>, run_job: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T) -> R + Sync,
{
    let worker_count = matrix_worker_count(jobs.len());
    if worker_count == 0 {
        return Vec::new();
    }
    if worker_count == 1 {
        return jobs.into_iter().map(run_job).collect();
    }

    let queue = std::sync::Mutex::new(jobs.into_iter());
    let aborted = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..worker_count)
            .map(|_| {
                let queue = &queue;
                let aborted = &aborted;
                let run_job = &run_job;
                scope.spawn(move || {
                    struct AbortOnPanic<'a>(&'a std::sync::atomic::AtomicBool);
                    impl Drop for AbortOnPanic<'_> {
                        fn drop(&mut self) {
                            if std::thread::panicking() {
                                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    let _abort_guard = AbortOnPanic(aborted);
                    let mut local = Vec::new();
                    loop {
                        if aborted.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let next = {
                            let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                            guard.next()
                        };
                        let Some(job) = next else {
                            break;
                        };
                        local.push(run_job(job));
                    }
                    local
                })
            })
            .collect();

        let mut collected = Vec::new();
        for handle in handles {
            match handle.join() {
                Ok(mut local) => collected.append(&mut local),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        collected
    })
}

fn wait_metadata_worker_until_idle(
    worker: &crate::session::worker::MetadataWorker,
    timeout: Duration,
) -> bool {
    if worker.is_idle() {
        return true;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return worker.is_idle();
        };
        if remaining.is_zero() {
            return worker.is_idle();
        }
        let slice = remaining.min(METADATA_WORKER_WAIT_SLICE);
        if worker.wait_idle(slice) || worker.is_idle() {
            return true;
        }
        std::thread::yield_now();
    }
}

fn try_wait_metadata_worker(
    h: &mut AppHarness<'_>,
    min_revision: Option<u64>,
    timeout: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    for round in 0..METADATA_WORKER_MAX_DRAIN_ROUNDS {
        if !wait_metadata_worker_until_idle(&h.state().metadata_worker, timeout) {
            return Err(match min_revision {
                Some(min_rev) => format!(
                    "timed out waiting for MetadataWorker after {:?} (timeout={timeout:?}, round={round}, rev={}, expected>={min_rev}, idle={}, busy={})",
                    started.elapsed(),
                    h.state().metadata.revision(),
                    h.state().metadata_worker.is_idle(),
                    h.state().metadata.is_busy(),
                ),
                None => format!(
                    "timed out waiting for MetadataWorker to become idle after {:?} (timeout={timeout:?}, round={round}, rev={}, idle={}, busy={})",
                    started.elapsed(),
                    h.state().metadata.revision(),
                    h.state().metadata_worker.is_idle(),
                    h.state().metadata.is_busy(),
                ),
            });
        }
        if min_revision.is_some() {
            h.run();
        } else {
            h.step();
            if h.state().metadata_worker.is_idle() {
                h.run();
            }
        }
        if h.state().metadata_worker.is_idle() {
            if let Some(min_rev) = min_revision {
                if h.state().metadata.revision() < min_rev || h.state().metadata.is_busy() {
                    return Err(format!(
                        "MetadataWorker stopped short of expected revision (rev={}, expected>={min_rev}, busy={})",
                        h.state().metadata.revision(),
                        h.state().metadata.is_busy(),
                    ));
                }
            }
            return Ok(());
        }
    }
    Err(format!(
        "MetadataWorker failed to settle after {METADATA_WORKER_MAX_DRAIN_ROUNDS} drain rounds (elapsed={:?}, rev={}, expected={min_revision:?}, idle={}, busy={})",
        started.elapsed(),
        h.state().metadata.revision(),
        h.state().metadata_worker.is_idle(),
        h.state().metadata.is_busy(),
    ))
}

fn wait_metadata_worker_fail_fast_with_timeout(
    h: &mut AppHarness<'_>,
    min_revision: u64,
    timeout: Duration,
) {
    if let Err(err) = try_wait_metadata_worker(h, Some(min_revision), timeout) {
        panic!("{err}");
    }
}

fn wait_metadata_worker_fail_fast(h: &mut AppHarness<'_>, min_revision: u64) {
    wait_metadata_worker_fail_fast_with_timeout(h, min_revision, METADATA_WORKER_DEFAULT_TIMEOUT);
}

fn wait_metadata_worker_idle(h: &mut AppHarness<'_>) {
    if let Err(err) = try_wait_metadata_worker(h, None, METADATA_WORKER_DEFAULT_TIMEOUT) {
        panic!("{err}");
    }
}

fn finish_history_click(h: &mut AppHarness<'_>) {
    let rev_before = h.state().metadata.revision();
    h.step(); // Dispatch the click before waiting for RequestRefreshHistory and HistoryLoaded.
    wait_metadata_worker_fail_fast(h, rev_before + 2);
}

fn switch_to_metadata(h: &mut AppHarness<'_>) {
    let expects_history =
        h.state().view.mode != AppMode::Metadata && h.state().metadata.history.is_empty();
    h.get_by_role_and_label(Role::Tab, "タグ編集").click();
    if expects_history {
        finish_history_click(h);
    } else {
        h.run();
    }
}

fn seed_metadata(h: &mut AppHarness<'_>, snaps: Vec<FileMetadataSnapshot>) -> Vec<MetadataEntryId> {
    let mut ids = Vec::with_capacity(snaps.len());
    for snap in snaps {
        ids.push(h.state_mut().metadata.push_snapshot(snap, 18_000_000));
    }
    settle(h);
    ids
}

fn make_c2pa_picture() -> crate::metadata::model::PictureSlot {
    let size = 64_u32;
    let rgba = [32_u8, 150, 240, 255].repeat((size * size) as usize);
    let png = encode_rgba_to_png(size, size, &rgba).expect("encode png");
    let img = ImageInput::Bytes {
        bytes: png,
        mime_type: Some("image/png".to_owned()),
    };
    let (mut pic, _) =
        prepare_picture_slot(PictureKind::CoverFront, String::new(), &img, None, false)
            .expect("prepare picture");
    pic.has_c2pa = true;
    pic
}

fn make_save_plan_from_snaps(
    snaps: &[FileMetadataSnapshot],
    album_value: &str,
    with_artist_genre: bool,
    c2pa_count: usize,
) -> BatchEditPlan {
    let items: Vec<PlannedFileEdit> = snaps
        .iter()
        .enumerate()
        .map(|(idx, snap)| {
            let mut after = snap.metadata.clone();
            after.album = Some(album_value.to_owned());
            if with_artist_genre {
                after.artist = Some("Nayu / Mastering Studio".to_owned());
                after.genre = Some("Electronic Ambient".to_owned());
            }
            let c2pa_removals = if idx < c2pa_count {
                vec!["riff:C2PA".to_owned()]
            } else {
                Vec::new()
            };
            let diff = FileDiff::compute(
                snap.path.clone(),
                &snap.metadata,
                &after,
                c2pa_removals.clone(),
                Vec::new(),
            );
            PlannedFileEdit {
                path: snap.path.clone(),
                format: snap.format,
                expected_revision: snap.revision.clone(),
                audio_info: snap.audio_info.clone(),
                before_metadata: snap.metadata.clone(),
                after_metadata: after,
                diff,
                needs_metadata_write: true,
                rename_to: None,
                is_case_only_rename: false,
                warnings: Vec::new(),
                diagnostics: snap.diagnostics.clone(),
            }
        })
        .collect();
    BatchEditPlan {
        affected_count: items.len(),
        items,
        unchanged_count: 0,
        rename_count: 0,
        c2pa_removal_count: c2pa_count.min(snaps.len()),
        warnings: Vec::new(),
        options: BatchEditOptions::default(),
    }
}

// ============================================================================
// 3. The 13 Hardened Invariant Collectors (Closing H1–H12)
// ============================================================================

/// Explicit rounding tolerance for non-integer zoom (egui rounds layout to 1/32 pt = 0.03125).
const LAYER_ROUNDING_EPS: f32 = egui::emath::GUI_ROUNDING;
const TEXT_CLIP_EPS: f32 = 0.5;
const GRID_EPS: f32 = 0.05;
const STAMP_MIN_CLEARANCE_PT: f32 = 2.0;

#[derive(Debug, Clone, Copy)]
struct AuditFlags {
    check_b3: bool,
    expected_stamps: &'static [&'static str],
    check_tool_apply: bool,
    check_sheet_visible: bool,
}

impl Default for AuditFlags {
    fn default() -> Self {
        Self {
            check_b3: false,
            expected_stamps: NO_STAMPS,
            check_tool_apply: false,
            check_sheet_visible: false,
        }
    }
}

fn visible_layers_all<T>(h: &Harness<'_, T>) -> Vec<(egui::LayerId, Rect)> {
    h.ctx.memory(|memory| {
        memory
            .areas()
            .visible_layer_ids()
            .into_iter()
            .filter_map(|layer| memory.area_rect(layer.id).map(|rect| (layer, rect)))
            .collect()
    })
}

fn open_overlay_layers<T>(h: &Harness<'_, T>) -> Vec<(egui::LayerId, Rect)> {
    visible_layers_all(h)
        .into_iter()
        .filter(|(layer, _)| layer.order != Order::Background)
        .collect()
}

/// Collector 1 (H8): Every visible layer INCLUDING `Order::Background`, PLUS `root_ui_min_rect`
/// and every top-level `Panel` / `CentralPanel` child `Ui` response rectangle in `prev_pass.widgets`
/// (in egui 0.37.0, `Panel` and `CentralPanel` render as child `Ui`s of `root_ui` rather than
/// independent `Area`s, so scanning `area_rect` alone misses panel overflows) must stay inside
/// `content_rect` within `LAYER_ROUNDING_EPS`.
fn collect_all_layers_within_window<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    let screen = h.ctx.content_rect().expand(LAYER_ROUNDING_EPS);
    for (layer, rect) in visible_layers_all(h) {
        if !rect.is_positive() {
            continue;
        }
        if !screen.contains_rect(rect) {
            bad.push(format!(
                "[C1/H8] {state}: layer {:?} (order={:?}) at {rect:?} exceeds window {screen:?}",
                layer.id, layer.order
            ));
        }
    }

    // Check root_ui_min_rect and every direct Panel / CentralPanel child Ui of root_ui.
    let root_ui_id = h.ctx.viewport_id().root_ui_id();
    let (root_min_rect, panel_rects): (Option<Rect>, Vec<(egui::Id, egui::Id, Rect)>) =
        h.ctx.viewport(|viewport| {
            let root_min = viewport.prev_pass.root_ui_min_rect;
            let panels = viewport
                .prev_pass
                .widgets
                .get_layer(egui::LayerId::background())
                .filter(|wr| wr.visible && (wr.id == root_ui_id || wr.parent_id == root_ui_id))
                .map(|wr| (wr.id, wr.parent_id, wr.rect))
                .collect();
            (root_min, panels)
        });
    if let Some(root_rect) = root_min_rect {
        if root_rect.is_positive() && !screen.contains_rect(root_rect) {
            bad.push(format!(
                "[C1/H8] {state}: root_ui min_rect {root_rect:?} exceeds window {screen:?}"
            ));
        }
    }
    for (id, parent_id, rect) in panel_rects {
        if !rect.is_positive() {
            continue;
        }
        if !screen.contains_rect(rect) {
            bad.push(format!(
                "[C1/H8] {state}: panel {:?} (parent={:?}) at {rect:?} exceeds window {screen:?}",
                id, parent_id
            ));
        }
    }
}

/// Collector 2 (H3): Every painted `Shape::Text` — INCLUDING text scrolled vertically out of view,
/// text completely pushed past the window's horizontal edges, and text clipped by narrow (`<= 20 pt`)
/// or collapsed parent clip rects — must fit horizontally inside its clip rect and inside the
/// viewport (`TextInput` / `MultilineTextInput` fields only excluded).
fn collect_horizontal_text_overflow<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    fn walk(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, clip, out);
                }
            }
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
                clip,
            )),
            _ => {}
        }
    }

    let screen = h.ctx.content_rect();
    let fields: Vec<Rect> = h
        .root()
        .children_recursive()
        .filter(|node| {
            let ak = node.accesskit_node();
            !ak.is_hidden()
                && ak.has_bounds()
                && matches!(ak.role(), Role::TextInput | Role::MultilineTextInput)
        })
        .map(|node| node.rect())
        .collect();

    let mut found = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, clipped.clip_rect, &mut found);
    }

    for (text, rect, clip) in found {
        if !rect.is_positive() || text.trim().is_empty() {
            continue;
        }
        let in_field = fields
            .iter()
            .any(|field| field.expand(2.0).contains_rect(clip));
        if in_field {
            continue;
        }
        // Check 1: Pushed completely or partially outside the viewport horizontally (even if scrolled vertically).
        if rect.left() < screen.left() - TEXT_CLIP_EPS
            || rect.right() > screen.right() + TEXT_CLIP_EPS
        {
            bad.push(format!(
                "[C2/H3] {state}: text {:?} at {rect:?} overflows window horizontally {screen:?}",
                text.chars().take(60).collect::<String>()
            ));
            continue;
        }
        // Check 2: Wider than its own horizontal clip rect — including narrow (<= 20 pt) or
        // fully collapsed horizontal clips (independent of vertical scroll clipping).
        let clip_left = clip.left().max(screen.left());
        let clip_right = clip.right().min(screen.right());
        if clip_right <= clip_left
            || rect.left() < clip_left - TEXT_CLIP_EPS
            || rect.right() > clip_right + TEXT_CLIP_EPS
        {
            bad.push(format!(
                "[C2/H3] {state}: text {:?} at {rect:?} exceeds horizontal clip [{clip_left:.2}..{clip_right:.2}] (raw={clip:?})",
                text.chars().take(60).collect::<String>()
            ));
        }
    }
}

/// Collector 3 (H3/H8): Every visible interactive control must fit horizontally inside the
/// viewport AND inside its parent scroll clip rect without horizontal truncation — including when
/// completely clipped horizontally (`interact_rect.width() <= 0.0`) or scrolled vertically out of view.
fn collect_controls_within_viewport_and_clip<T>(
    h: &Harness<'_, T>,
    state: &str,
    bad: &mut Vec<String>,
) {
    let screen = h.ctx.content_rect();
    let widgets: HashMap<u64, egui::WidgetRect> = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .filter(|rect| rect.visible)
            .map(|rect| (rect.id.value(), *rect))
            .collect()
    });

    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden() || !ak.has_bounds() {
            continue;
        }
        let is_control = matches!(
            ak.role(),
            Role::Button
                | Role::CheckBox
                | Role::ComboBox
                | Role::Slider
                | Role::TextInput
                | Role::MultilineTextInput
                | Role::RadioButton
                | Role::Tab
                | Role::SpinButton
        );
        if !is_control {
            continue;
        }
        let rect = node.rect();
        if rect.left() < screen.left() - TEXT_CLIP_EPS
            || rect.right() > screen.right() + TEXT_CLIP_EPS
        {
            bad.push(format!(
                "[C3/H3] {state}: {:?} {:?} at {rect:?} exceeds viewport horizontally {screen:?}",
                ak.role(),
                ak.label().unwrap_or_default()
            ));
        }
        if let Some(wr) = widgets.get(&ak.locate().0 .0) {
            if wr.rect.width() > 1.0
                && (wr.interact_rect.width() <= 0.0
                    || wr.rect.left() < wr.interact_rect.left() - 1.0
                    || wr.rect.right() > wr.interact_rect.right() + 1.0)
            {
                bad.push(format!(
                    "[C3/H3] {state}: {:?} {:?} rect {:?} horizontally clipped by parent {:?}",
                    ak.role(),
                    ak.label().unwrap_or_default(),
                    wr.rect,
                    wr.interact_rect
                ));
            }
        }
    }
}

/// Collector 4 (H5): Verifies 1-to-1 correspondence between painted format stamp frames (`height ≈ 24`)
/// and format labels (`WAV`/`MP3`/`OGG`/`FLAC`/`失敗`), enforces >= 2.0 pt left & right border
/// clearance and zero icon-text collision, confirms every format in `expected_stamps` is rendered as a
/// matched frame+label pair, and cross-checks visible AccessKit stamp nodes against matched frames.
fn collect_stamp_glyph_clearance<T>(
    h: &Harness<'_, T>,
    state: &str,
    expected_stamps: &[&str],
    bad: &mut Vec<String>,
) {
    fn walk(
        shape: &egui::Shape,
        clip: Rect,
        stamps: &mut Vec<(Rect, Rect)>,
        texts: &mut Vec<(String, Rect, Rect)>,
        strokes: &mut Vec<(Rect, Rect)>,
    ) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, clip, stamps, texts, strokes);
                }
            }
            egui::Shape::Rect(r) => {
                if r.stroke.width > 0.0
                    && (r.rect.height() - 24.0).abs() < 0.25
                    && (36.0..=64.0).contains(&r.rect.width())
                {
                    stamps.push((r.rect, clip));
                }
            }
            egui::Shape::Text(t) => {
                let txt = t.galley.text();
                if matches!(txt, "WAV" | "MP3" | "OGG" | "FLAC" | "失敗") {
                    texts.push((
                        txt.to_owned(),
                        t.galley.rect.translate(t.pos.to_vec2()),
                        clip,
                    ));
                }
            }
            egui::Shape::Path(path) if path.points.len() >= 2 => {
                let mut bounds = Rect::NOTHING;
                for &pt in &path.points {
                    bounds.extend_with(pt);
                }
                if bounds.is_positive() {
                    strokes.push((bounds.expand(path.stroke.width * 0.5), clip));
                }
            }
            egui::Shape::LineSegment { points, stroke } => {
                let bounds = Rect::from_two_pos(points[0], points[1]);
                strokes.push((bounds.expand(stroke.width * 0.5), clip));
            }
            _ => {}
        }
    }

    let mut stamps = Vec::new();
    let mut texts = Vec::new();
    let mut strokes = Vec::new();
    for clipped in &h.output().shapes {
        walk(
            &clipped.shape,
            clipped.clip_rect,
            &mut stamps,
            &mut texts,
            &mut strokes,
        );
    }

    let mut matched_formats: BTreeSet<String> = BTreeSet::new();
    let mut matched_pairs: Vec<(Rect, String)> = Vec::new();

    // Forward 1-to-1 check: EVERY painted stamp frame MUST bind to its label text.
    for (sr, s_clip) in &stamps {
        let bound: Vec<&(String, Rect, Rect)> = texts
            .iter()
            .filter(|(_, tr, text_clip)| {
                *text_clip == *s_clip
                    && sr.y_range().contains(tr.center().y)
                    && sr.expand2(vec2(16.0, 0.5)).intersects(*tr)
            })
            .collect();
        if bound.is_empty() {
            bad.push(format!(
                "[C4/H5] {state}: stamp frame {sr:?} has no matching format label text"
            ));
            continue;
        }
        // Pick the closest text horizontally if adjacent stamps on the same row are within 16 pt.
        let (txt, tr, _) = bound
            .into_iter()
            .min_by(|(_, a, _), (_, b, _)| {
                (a.center().x - sr.center().x)
                    .abs()
                    .total_cmp(&(b.center().x - sr.center().x).abs())
            })
            .unwrap();
        // Verify this stamp is actually the closest stamp for that text too (prevents two frames
        // sharing one text while another text disappeared).
        let text_owns_this_stamp = stamps
            .iter()
            .filter(|(other_sr, other_clip)| {
                *other_clip == *s_clip
                    && other_sr.y_range().contains(tr.center().y)
                    && other_sr.expand2(vec2(16.0, 0.5)).intersects(*tr)
            })
            .min_by(|(a, _), (b, _)| {
                (a.center().x - tr.center().x)
                    .abs()
                    .total_cmp(&(b.center().x - tr.center().x).abs())
            })
            .is_some_and(|(best, _)| *best == *sr);
        if !text_owns_this_stamp {
            bad.push(format!(
                "[C4/H5] {state}: stamp frame {sr:?} has no dedicated format label text (nearest text {txt:?} belongs to another stamp)"
            ));
            continue;
        }

        matched_formats.insert(txt.clone());
        matched_pairs.push((*sr, txt.clone()));

        let left_margin = tr.left() - sr.left();
        let right_margin = sr.right() - tr.right();
        if left_margin < STAMP_MIN_CLEARANCE_PT
            || right_margin < STAMP_MIN_CLEARANCE_PT
            || tr.top() < sr.top() - 0.5
            || tr.bottom() > sr.bottom() + 0.5
        {
            bad.push(format!(
                "[C4/H5] {state}: stamp {txt:?} text ({:.2}..{:.2}, w={:.2}) in stamp ({:.2}..{:.2}, w={:.2}) left_m={left_margin:.2} right_m={right_margin:.2}",
                tr.left(),
                tr.right(),
                tr.width(),
                sr.left(),
                sr.right(),
                sr.width()
            ));
        }
        for (icon, icon_clip) in &strokes {
            if icon_clip == s_clip
                && sr.expand(0.5).contains_rect(*icon)
                && icon.width() < 16.0
                && icon.height() < 16.0
                && icon.right() > tr.left() - 0.5
            {
                bad.push(format!(
                    "[C4/H5] {state}: stamp {txt:?} icon {icon:?} collides with text {tr:?} in {sr:?}"
                ));
            }
        }
    }

    // AccessKit cross-check & borderless Convert output status verification (AC6):
    // - Bordered Tag Edit stamps match a stroked 24 px frame in `matched_pairs`.
    // - Borderless Convert output statuses (AC6) have NO surrounding stroked frame; validate
    //   each visible AccessKit status rect directly against its painted format text & icon
    //   with the exact same `STAMP_MIN_CLEARANCE_PT` and zero icon-text collision checks.
    let screen = h.ctx.content_rect();
    for node in h.query_all_by_role(Role::Label) {
        let ak = node.accesskit_node();
        if ak.is_hidden() || !ak.has_bounds() {
            continue;
        }
        let Some(lbl) = ak.label().or_else(|| ak.value()) else {
            continue;
        };
        let Some((fmt, _)) = lbl.split_once('、') else {
            continue;
        };
        if !matches!(fmt, "WAV" | "MP3" | "OGG" | "FLAC") {
            continue;
        }
        let ak_rect = node.rect();
        if (ak_rect.height() - 24.0).abs() >= 0.5 || !(36.0..=64.0).contains(&ak_rect.width()) {
            continue;
        }
        if ak_rect.intersect(screen).height() < 12.0 {
            continue;
        }
        let has_bordered_pair = matched_pairs
            .iter()
            .any(|(sr, txt)| txt == fmt && sr.intersects(ak_rect));
        if has_bordered_pair {
            continue;
        }
        // Borderless Convert output status: must still bind 1-to-1 to its painted format text
        // with full horizontal/vertical clearance and zero icon-text overlap.
        let matching_text = texts
            .iter()
            .filter(|(txt, tr, _)| {
                txt == fmt
                    && ak_rect.y_range().contains(tr.center().y)
                    && ak_rect.expand2(vec2(16.0, 0.5)).intersects(*tr)
            })
            .min_by(|(_, a, _), (_, b, _)| {
                (a.center().x - ak_rect.center().x)
                    .abs()
                    .total_cmp(&(b.center().x - ak_rect.center().x).abs())
            });
        let Some((txt, tr, text_clip)) = matching_text else {
            bad.push(format!(
                "[C4/H5] {state}: AccessKit stamp {lbl:?} at {ak_rect:?} has no matching painted text"
            ));
            continue;
        };
        matched_formats.insert(txt.clone());
        matched_pairs.push((ak_rect, txt.clone()));
        let left_margin = tr.left() - ak_rect.left();
        let right_margin = ak_rect.right() - tr.right();
        if left_margin < STAMP_MIN_CLEARANCE_PT
            || right_margin < STAMP_MIN_CLEARANCE_PT
            || tr.top() < ak_rect.top() - 0.5
            || tr.bottom() > ak_rect.bottom() + 0.5
        {
            bad.push(format!(
                "[C4/H5] {state}: borderless status {txt:?} text ({:.2}..{:.2}, w={:.2}) in ({:.2}..{:.2}, w={:.2}) left_m={left_margin:.2} right_m={right_margin:.2}",
                tr.left(),
                tr.right(),
                tr.width(),
                ak_rect.left(),
                ak_rect.right(),
                ak_rect.width()
            ));
        }
        for (icon, icon_clip) in &strokes {
            if icon_clip == text_clip
                && ak_rect.expand(0.5).contains_rect(*icon)
                && icon.width() < 16.0
                && icon.height() < 16.0
                && icon.right() > tr.left() - 0.5
            {
                bad.push(format!(
                    "[C4/H5] {state}: borderless status {txt:?} icon {icon:?} collides with text {tr:?} in {ak_rect:?}"
                ));
            }
        }
    }

    // Expected format presence check: every required format must appear as a verified stamp/status.
    for &expected in expected_stamps {
        if !matched_formats.contains(expected) {
            bad.push(format!(
                "[C4/H5] {state}: expected format stamp {expected:?} missing (matched={matched_formats:?}, frames={})",
                stamps.len()
            ));
        }
    }
}

/// Collector 5: No overlap between (a) labels and controls on the same layer, (b) distinct
/// interactive controls on the same layer (unless one contains the other), (c) notice/warning
/// bands and table column headers, and (d) column headers and visible track rows.
fn collect_no_overlap_controls_labels_headers<T>(
    h: &Harness<'_, T>,
    state: &str,
    bad: &mut Vec<String>,
) {
    let widgets: HashMap<u64, egui::WidgetRect> = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .filter(|rect| rect.visible && rect.interact_rect.is_positive())
            .map(|rect| (rect.id.value(), *rect))
            .collect()
    });
    let clickable: Vec<&egui::WidgetRect> = widgets
        .values()
        .filter(|rect| rect.sense.senses_click())
        .collect();

    // (a) Label vs Control overlap on the same layer.
    for node in h.query_all_by_role(Role::Label) {
        let Some(label) = widgets.get(&node.accesskit_node().locate().0 .0) else {
            continue;
        };
        for control in &clickable {
            let overlap = label.interact_rect.intersect(control.interact_rect);
            if control.layer_id == label.layer_id
                && overlap.width() > 1.0
                && overlap.height() > 1.0
                && !control.interact_rect.contains_rect(label.interact_rect)
            {
                let text = node.accesskit_node();
                bad.push(format!(
                    "[C5] {state}: label {:?} at {:?} overlaps control at {:?}",
                    text.label().or_else(|| text.value()).unwrap_or_default(),
                    label.interact_rect,
                    control.interact_rect
                ));
            }
        }
    }

    // (b) Interactive Control vs Control overlap on the same layer (excluding parent-child nesting).
    let control_nodes: Vec<(Role, String, egui::WidgetRect)> = h
        .root()
        .children_recursive()
        .filter_map(|node| {
            let ak = node.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                return None;
            }
            if !matches!(
                ak.role(),
                Role::Button
                    | Role::CheckBox
                    | Role::ComboBox
                    | Role::Slider
                    | Role::TextInput
                    | Role::MultilineTextInput
                    | Role::RadioButton
                    | Role::Tab
            ) {
                return None;
            }
            let wr = *widgets.get(&ak.locate().0 .0)?;
            Some((ak.role(), ak.label().unwrap_or_default().to_owned(), wr))
        })
        .collect();
    for i in 0..control_nodes.len() {
        for j in (i + 1)..control_nodes.len() {
            let (ra, la, a) = &control_nodes[i];
            let (rb, lb, b) = &control_nodes[j];
            if a.layer_id != b.layer_id {
                continue;
            }
            if a.interact_rect.contains_rect(b.interact_rect)
                || b.interact_rect.contains_rect(a.interact_rect)
            {
                continue;
            }
            let overlap = a.interact_rect.intersect(b.interact_rect);
            if overlap.width() > 1.0 && overlap.height() > 1.0 {
                bad.push(format!(
                    "[C5] {state}: control {ra:?} {la:?} ({:?}) overlaps {rb:?} {lb:?} ({:?})",
                    a.interact_rect, b.interact_rect
                ));
            }
        }
    }

    // (c) & (d) Table ColumnHeader vs Notice/Warning bands & vs First Visible Row.
    let header_rect = h
        .query_all_by_role(Role::ColumnHeader)
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .fold(Rect::NOTHING, |acc, n| acc.union(n.rect()));

    if header_rect.is_positive() {
        let header_layer = h.query_all_by_role(Role::ColumnHeader).find_map(|n| {
            widgets
                .get(&n.accesskit_node().locate().0 .0)
                .map(|w| w.layer_id)
        });

        // Any Status/Alert/Label outside the header row itself on the same layer must not overlap the header.
        for node in h.query_all_by_role(Role::Label) {
            let ak = node.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                continue;
            }
            let Some(w) = widgets.get(&ak.locate().0 .0) else {
                continue;
            };
            if header_layer.is_some_and(|hl| w.layer_id != hl) {
                continue;
            }
            let overlap = w.interact_rect.intersect(header_rect);
            if overlap.width() > 2.0 && overlap.height() > 2.0 && !header_rect.contains_rect(w.rect)
            {
                bad.push(format!(
                    "[C5] {state}: label {:?} ({:?}) overlaps table header {header_rect:?}",
                    ak.label().or_else(|| ak.value()).unwrap_or_default(),
                    w.interact_rect
                ));
            }
        }

        // Visible cells on the same layer must sit below the column header.
        for node in h.query_all_by_role(Role::Cell) {
            let ak = node.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                continue;
            }
            let Some(w) = widgets.get(&ak.locate().0 .0) else {
                continue;
            };
            if header_layer.is_some_and(|hl| w.layer_id != hl) {
                continue;
            }
            if w.interact_rect.height() > 2.0 && w.interact_rect.top() < header_rect.bottom() - 1.0
            {
                bad.push(format!(
                    "[C5] {state}: cell {:?} ({:?}) overlaps column header {header_rect:?}",
                    ak.label().unwrap_or_default(),
                    w.interact_rect
                ));
            }
        }
    }
}

/// Collector 6 (H6): After `PointerGone`, every `Role::ScrollBar` must reside inside the viewport
/// AND have a painted filled handle whose clipped visible rect (`fill.intersect(clip).intersect(screen)`)
/// is non-empty inside the bar's bounds.
fn collect_visible_scrollbars_inside_viewport<T>(
    h: &Harness<'_, T>,
    state: &str,
    bad: &mut Vec<String>,
) {
    fn fills(shape: &egui::Shape, clip: Rect, out: &mut Vec<(Rect, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    fills(s, clip, out);
                }
            }
            egui::Shape::Rect(rect) if rect.fill.a() > 0 => out.push((rect.rect, clip)),
            _ => {}
        }
    }

    let screen = h.ctx.content_rect();
    let mut drawn = Vec::new();
    for clipped in &h.output().shapes {
        fills(&clipped.shape, clipped.clip_rect, &mut drawn);
    }

    for node in h.query_all_by_role(Role::ScrollBar) {
        let ak = node.accesskit_node();
        if ak.is_hidden() || !ak.has_bounds() {
            continue;
        }
        let bar = node.rect();
        let bar_visible = bar.intersect(screen);
        if bar_visible.width() < 2.0 || bar_visible.height() < 4.0 {
            bad.push(format!(
                "[C6/H6] {state}: scroll bar {bar:?} lies outside viewport {screen:?}"
            ));
            continue;
        }
        let shown = drawn.iter().any(|(rect, clip)| {
            let visible = rect.intersect(*clip).intersect(screen);
            visible.width() >= 1.0
                && visible.height() >= 4.0
                && rect.width() <= bar.width() + 0.05
                && bar.expand(0.5).contains_rect(visible)
        });
        if !shown {
            bad.push(format!(
                "[C6/H6] {state}: scroll bar at {bar:?} has no visible painted handle in clip∩screen"
            ));
        }
    }
}

/// Collector 7 (H7): Occlusion-aware painted texts inside the exposed region left of any opaque
/// foreground drawer (`x <= exposed_right + 0.5`, above `bar_top`). Excludes shapes occluded by
/// higher-order opaque foreground rects so hidden AccessKit nodes can never produce false positives.
fn visible_painted_texts_in_exposed_region<T>(
    h: &Harness<'_, T>,
    exposed_right: f32,
    bar_top: f32,
) -> Vec<(String, Rect, bool)> {
    fn walk_texts(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect, bool)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk_texts(s, clip, out);
                }
            }
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_owned(),
                text.galley.rect.translate(text.pos.to_vec2()),
                clip,
                text.galley.elided,
            )),
            _ => {}
        }
    }
    fn walk_opaque_rects(shape: &egui::Shape, clip: Rect, out: &mut Vec<Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk_opaque_rects(s, clip, out);
                }
            }
            egui::Shape::Rect(r)
                if r.fill.a() >= 250 && r.rect.width() >= 80.0 && r.rect.height() >= 80.0 =>
            {
                let vis = r.rect.intersect(clip);
                if vis.is_positive() {
                    out.push(vis);
                }
            }
            _ => {}
        }
    }

    let screen = h.ctx.content_rect();
    let exposed_box = Rect::from_min_max(
        pos2(screen.left() - 0.5, screen.top() - 0.5),
        pos2(exposed_right + 0.5, bar_top + 0.5),
    );

    // Track paint order: any later large opaque fill covering a text shape's center occludes it.
    let shapes = &h.output().shapes;
    let mut entries: Vec<(usize, String, Rect, Rect, bool)> = Vec::new();
    let mut occluders: Vec<(usize, Rect)> = Vec::new();
    for (idx, clipped) in shapes.iter().enumerate() {
        let mut texts = Vec::new();
        walk_texts(&clipped.shape, clipped.clip_rect, &mut texts);
        for (text, rect, clip, elided) in texts {
            entries.push((idx, text, rect, clip, elided));
        }
        let mut rects = Vec::new();
        walk_opaque_rects(&clipped.shape, clipped.clip_rect, &mut rects);
        for r in rects {
            occluders.push((idx, r));
        }
    }

    entries
        .into_iter()
        .filter_map(|(idx, text, rect, clip, elided)| {
            let shown = clip.intersect(screen);
            let visible = rect.intersect(shown);
            if !visible.is_positive()
                || rect.left() < exposed_box.left()
                || rect.right() > exposed_box.right()
                || visible.top() < exposed_box.top()
                || visible.bottom() > exposed_box.bottom()
            {
                return None;
            }
            let occluded = occluders
                .iter()
                .any(|(o_idx, o_rect)| *o_idx > idx && o_rect.contains(visible.center()));
            (!occluded).then_some((text, rect, elided))
        })
        .collect()
}

/// Collector 8 (A7): Every visible interactive control must be at least 32×32 pt.
fn collect_min_touch_target_32x32<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden() || !ak.has_bounds() {
            continue;
        }
        let is_control = matches!(
            ak.role(),
            Role::Button
                | Role::CheckBox
                | Role::RadioButton
                | Role::Tab
                | Role::ComboBox
                | Role::Slider
                | Role::TextInput
                | Role::SpinButton
        );
        if !is_control {
            continue;
        }
        let rect = node.rect();
        if rect.width() < 31.5 || rect.height() < 31.5 {
            bad.push(format!(
                "[C8/A7] {state}: {:?} {:?} is {:.1}x{:.1} (< 32x32)",
                ak.role(),
                ak.label().unwrap_or_default(),
                rect.width(),
                rect.height()
            ));
        }
    }
}

/// Collector 9: Fixed 7 status-column words must never be elided ("…").
fn collect_shortened_status_words<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    const STATUS_WORDS: [&str; 7] = [
        "WAV 不整合",
        "C2PA",
        "変更 1",
        "保存中…",
        "保存済み",
        "外部で更新",
        "失敗",
    ];
    fn walk(shape: &egui::Shape, state: &str, bad: &mut Vec<String>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, state, bad);
                }
            }
            egui::Shape::Text(text)
                if text.galley.elided && STATUS_WORDS.contains(&text.galley.text()) =>
            {
                bad.push(format!(
                    "[C9] {state}: status word {:?} was elided",
                    text.galley.text()
                ));
            }
            _ => {}
        }
    }
    for clipped in &h.output().shapes {
        walk(&clipped.shape, state, bad);
    }
}

/// Explicit whitelist for painted stroked rectangles that are NOT component outlines (H2):
/// - 1 px hairlines / rules (`width <= 1.5 || height <= 1.5`)
/// - 6 px change indicators / tiny markers (`width <= 8.0 && height <= 8.0`)
/// - 16 px / 18 px checkbox glyph boxes or small icon frames (`<= 18.0` on both axes, e.g. 16×16 / 18×18 check glyph inside a 32×32 touch target)
///
/// Everything larger (format stamps, rule chips, buttons, inputs, ruler frames, drop outlines,
/// modals, menus, cards) MUST land on the 4 px grid.
fn is_whitelisted_non_outline_stroke(rect: Rect) -> bool {
    let w = rect.width();
    let h = rect.height();
    // 1 px hairline divider / rule
    if w <= 1.5 || h <= 1.5 {
        return true;
    }
    // Tiny indicator dot / tick (<= 8x8)
    if w <= 8.0 && h <= 8.0 {
        return true;
    }
    // 16x16 / 18x18 inner checkbox square or icon glyph outline inside its 32x32 control
    if (w - 18.0).abs() <= 0.1 && (h - 18.0).abs() <= 0.1 {
        return true;
    }
    if (w - 16.0).abs() <= 0.1 && (h - 16.0).abs() <= 0.1 {
        return true;
    }
    false
}

/// Collector 10 (H1 + H2 + H9): B3 All-Parts 4 px Grid Audit at `V6` (1120×760 @ 100%).
/// Measures ALL 4 layers:
/// 1. AccessKit parts (excluding only pure text/container roles)
/// 2. All visible overlay layer outer frames (catches `Role::Dialog` where `has_bounds() == false`, H1)
/// 3. All painted stroked `Shape::Rect` outlines (with explicit non-outline whitelist, H2)
/// 4. Full-viewport adjacent control spacing >= 4 px (removed old right-inspector-only limit, H9)
fn collect_b3_all_parts_4px_grid<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    let off_grid = |v: f32| (v / 4.0 - (v / 4.0).round()).abs() * 4.0 > GRID_EPS;

    // Layer 1: AccessKit interactive / bounded parts.
    for node in h.root().children_recursive() {
        let ak = node.accesskit_node();
        if ak.is_hidden()
            || !ak.has_bounds()
            || matches!(
                ak.role(),
                Role::Label | Role::TextRun | Role::GenericContainer | Role::Window
            )
        {
            continue;
        }
        let rect = node.rect();
        if off_grid(rect.width()) || off_grid(rect.height()) {
            bad.push(format!(
                "[C10/B3-AK] {state}: {:?} {:?} {:.2}x{:.2} at ({:.2},{:.2}..{:.2},{:.2})",
                ak.role(),
                ak.label().unwrap_or_default(),
                rect.width(),
                rect.height(),
                rect.left(),
                rect.top(),
                rect.right(),
                rect.bottom()
            ));
        }
    }

    // Layer 2 (H1): Every visible non-Background layer frame (dialogs, menus, popups, drawers).
    for (layer, rect) in open_overlay_layers(h) {
        if off_grid(rect.width()) || off_grid(rect.height()) {
            bad.push(format!(
                "[C10/H1] {state}: layer {:?} {:.2}x{:.2} at ({:.2},{:.2}..{:.2},{:.2})",
                layer.id,
                rect.width(),
                rect.height(),
                rect.left(),
                rect.top(),
                rect.right(),
                rect.bottom()
            ));
        }
    }

    // Layer 3 (H2): Every painted stroked `Shape::Rect` outline (excluding explicit whitelist).
    fn walk_outlines(shape: &egui::Shape, out: &mut Vec<(Rect, Color32, f32)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk_outlines(s, out);
                }
            }
            egui::Shape::Rect(r) if r.stroke.width > 0.0 && r.stroke.color.a() > 0 => {
                out.push((r.rect, r.stroke.color, r.stroke.width));
            }
            _ => {}
        }
    }
    let mut outlines = Vec::new();
    for clipped in &h.output().shapes {
        walk_outlines(&clipped.shape, &mut outlines);
    }
    for (rect, color, sw) in outlines {
        if is_whitelisted_non_outline_stroke(rect) {
            continue;
        }
        if off_grid(rect.width()) || off_grid(rect.height()) {
            bad.push(format!(
                "[C10/H2] {state}: painted outline {:.2}x{:.2} at {rect:?} stroke={sw:.1} #{:02X}{:02X}{:02X}",
                rect.width(),
                rect.height(),
                color.r(),
                color.g(),
                color.b()
            ));
        }
    }

    // Layer 4 (H9): Full-viewport adjacent control spacing >= SPACE_1 (4 px) across BOTH
    // horizontal AND vertical axes for all visible controls sharing the same layer.
    let widgets: HashMap<u64, egui::WidgetRect> = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .filter(|r| r.visible && r.interact_rect.is_positive())
            .map(|r| (r.id.value(), *r))
            .collect()
    });
    let controls: Vec<(String, Rect, egui::LayerId)> = h
        .root()
        .children_recursive()
        .filter_map(|node| {
            let ak = node.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                return None;
            }
            if !matches!(
                ak.role(),
                Role::Button
                    | Role::ComboBox
                    | Role::TextInput
                    | Role::MultilineTextInput
                    | Role::CheckBox
                    | Role::RadioButton
                    | Role::Tab
            ) {
                return None;
            }
            let wr = widgets.get(&ak.locate().0 .0)?;
            if wr.interact_rect.width() < 1.0 || wr.interact_rect.height() < 1.0 {
                return None;
            }
            Some((
                ak.label().unwrap_or_default().to_owned(),
                wr.interact_rect,
                wr.layer_id,
            ))
        })
        .collect();
    for (a_label, a, a_layer) in &controls {
        for (b_label, b, b_layer) in &controls {
            if a_layer != b_layer {
                continue;
            }
            if a.contains_rect(*b) || b.contains_rect(*a) {
                continue;
            }
            let y_overlap = a.top().max(b.top()) < a.bottom().min(b.bottom()) - 0.5;
            let h_gap = b.left() - a.right();
            if y_overlap && (-1.0..theme::SPACE_1 - 0.01).contains(&h_gap) {
                bad.push(format!(
                    "[C10/H9] {state}: {a_label:?} {a:?} touches {b_label:?} {b:?} horizontally (h_gap={h_gap:.2} < 4.0)"
                ));
            }
            let x_overlap = a.left().max(b.left()) < a.right().min(b.right()) - 0.5;
            let v_gap = b.top() - a.bottom();
            if x_overlap && (-1.0..theme::SPACE_1 - 0.01).contains(&v_gap) {
                bad.push(format!(
                    "[C10/H9] {state}: {a_label:?} {a:?} touches {b_label:?} {b:?} vertically (v_gap={v_gap:.2} < 4.0)"
                ));
            }
        }
    }
}

/// Collector 12 sub-check: Tool `プレビューを適用` button stays in view above the execution bar.
fn collect_tool_apply_visible<T>(h: &Harness<'_, T>, state: &str, bad: &mut Vec<String>) {
    let bar_top = h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
    let mut found = false;
    for node in h.query_all_by_role_and_label(Role::Button, "プレビューを適用") {
        found = true;
        let rect = node.rect();
        if rect.top() < 0.0 || rect.bottom() > bar_top + 0.01 {
            bad.push(format!(
                "[C12] {state}: tool プレビューを適用 at {rect:?} outside above bar {bar_top:.1}"
            ));
        }
    }
    if !found {
        bad.push(format!(
            "[C12] {state}: expected visible tool プレビューを適用 button"
        ));
    }
}

/// Sheet visibility check for notice/warning stacked states (`SC-10`, `SM-11`).
fn collect_sheet_header_and_first_row_visible(
    h: &AppHarness<'_>,
    state: &str,
    bad: &mut Vec<String>,
) {
    let screen = h.ctx.content_rect();
    let header = h
        .query_all_by_role(Role::ColumnHeader)
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .fold(Rect::NOTHING, |acc, n| acc.union(n.rect()));
    if !header.is_positive() {
        bad.push(format!("[C5/R5] {state}: table column header missing"));
        return;
    }
    let bar_top = screen.bottom() - theme::EXEC_BAR_HEIGHT;
    if header.bottom() > bar_top + 0.5 {
        bad.push(format!(
            "[C5/R5] {state}: header {header:?} extends below execution bar top {bar_top:.1}"
        ));
    }
    let first_cell = h
        .query_all_by_role(Role::Cell)
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .map(|n| n.rect())
        .min_by(|a, b| a.top().total_cmp(&b.top()));
    match first_cell {
        Some(cell) => {
            if cell.top() < header.bottom() - 0.5 {
                bad.push(format!(
                    "[C5/R5] {state}: first row cell {cell:?} overlaps header {header:?}"
                ));
            }
            if cell.bottom() > bar_top + 0.5 {
                bad.push(format!(
                    "[C5/R5] {state}: first row cell {cell:?} clipped by bar at {bar_top:.1}"
                ));
            }
        }
        None => bad.push(format!("[C5/R5] {state}: no visible track row cell")),
    }
}

/// Unified audit runner applying all relevant invariant collectors to the current frame.
fn audit_frame(h: &mut AppHarness<'_>, state: &str, flags: AuditFlags, bad: &mut Vec<String>) {
    // H6: Clear pointer hover before measuring scrollbars so hover-only bars cannot hide.
    pointer_gone(h);
    collect_all_layers_within_window(h, state, bad);
    collect_horizontal_text_overflow(h, state, bad);
    collect_controls_within_viewport_and_clip(h, state, bad);
    collect_stamp_glyph_clearance(h, state, flags.expected_stamps, bad);
    collect_no_overlap_controls_labels_headers(h, state, bad);
    collect_visible_scrollbars_inside_viewport(h, state, bad);
    collect_min_touch_target_32x32(h, state, bad);
    collect_shortened_status_words(h, state, bad);
    // Must-fix 8 (A19): enforce disabled-button consistency across EVERY audited state × 10 viewports × 2 themes.
    validate_a19_disabled_buttons(&collect_visible_buttons(h), state, bad);
    // Must-fix 8 (AC8b): enforce permanent Direct Edit Mode band across EVERY Tag Edit frame.
    if h.state().view.mode == AppMode::Metadata && !frame_contains_visible_text(h, "直接編集モード")
    {
        bad.push(format!(
            "[Matrix/AC8b] {state}: permanent 直接編集モード band missing in Tag Edit mode"
        ));
    }
    // Must-fix 8 (AC9): enforce zero gray disabled settings inputs across SC-11 / SC-12 in every viewport.
    if h.state().view.mode == AppMode::Convert
        && matches!(
            h.state().session.phase,
            crate::session::Phase::Ready(_)
                | crate::session::Phase::Planning { .. }
                | crate::session::Phase::Running { .. }
        )
    {
        for role in [
            Role::CheckBox,
            Role::ComboBox,
            Role::Slider,
            Role::RadioButton,
            Role::TextInput,
        ] {
            for n in h.query_all_by_role(role) {
                let ak = n.accesskit_node();
                if !ak.is_hidden() && ak.has_bounds() && ak.is_disabled() {
                    bad.push(format!(
                        "[A19-GRAY-PANEL] {state}: found disabled {role:?} {:?} instead of read-only summary",
                        ak.label().unwrap_or_default()
                    ));
                }
            }
        }
    }
    if flags.check_b3 {
        collect_b3_all_parts_4px_grid(h, state, bad);
    }
    if flags.check_tool_apply {
        collect_tool_apply_visible(h, state, bad);
    }
    if flags.check_sheet_visible {
        collect_sheet_header_and_first_row_visible(h, state, bad);
    }
}

/// Finds the vertical `Role::ScrollBar` governing `scroll_pt` and extracts `(bar_rect, handle_rect)`.
/// In egui `ScrollArea`, the track background is painted first (`height ≈ bar.height()`) and the
/// handle is painted immediately after (`height < bar.height()`). When scrolled to the actual bottom,
/// `handle.bottom()` reaches `bar.bottom()`.
fn target_vertical_scrollbar_and_handle<T>(
    h: &Harness<'_, T>,
    scroll_pt: Pos2,
) -> Option<(Rect, Option<Rect>)> {
    fn collect_fills(shape: &egui::Shape, clip: Rect, out: &mut Vec<(Rect, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_fills(s, clip, out);
                }
            }
            egui::Shape::Rect(rect) if rect.fill.a() > 0 => out.push((rect.rect, clip)),
            _ => {}
        }
    }

    let screen = h.ctx.content_rect();
    let widgets: HashMap<u64, egui::WidgetRect> = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .filter(|r| r.visible)
            .map(|r| (r.id.value(), *r))
            .collect()
    });

    // Determine whether an opaque foreground overlay covers `scroll_pt`.
    let overlay_at_pt: Option<(egui::LayerId, Rect)> = open_overlay_layers(h)
        .into_iter()
        .filter(|(layer, rect)| {
            layer.order != Order::Tooltip && rect.expand(1.0).contains(scroll_pt)
        })
        .max_by_key(|(layer, _)| layer.order);

    let candidates: Vec<(Rect, Option<egui::LayerId>)> = h
        .query_all_by_role(Role::ScrollBar)
        .filter_map(|node| {
            let ak = node.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                return None;
            }
            let bar = node.rect();
            if bar.height() <= bar.width() || !bar.intersect(screen).is_positive() {
                return None;
            }
            let layer = widgets.get(&ak.locate().0 .0).map(|w| w.layer_id);
            Some((bar, layer))
        })
        .collect();

    let bar = candidates
        .iter()
        .filter(|(bar, layer)| {
            if let Some((ov_layer, ov_rect)) = overlay_at_pt {
                if layer.is_some_and(|l| l == ov_layer)
                    || (layer.is_none() && ov_rect.expand(4.0).contains_rect(*bar))
                {
                    return true;
                }
                return false;
            }
            bar.left() >= scroll_pt.x - 12.0 && bar.y_range().expand(24.0).contains(scroll_pt.y)
        })
        .min_by(|(a, _), (b, _)| {
            let da = (a.left() - scroll_pt.x).abs() + (a.center().y - scroll_pt.y).abs() * 0.25;
            let db = (b.left() - scroll_pt.x).abs() + (b.center().y - scroll_pt.y).abs() * 0.25;
            da.total_cmp(&db)
        })
        .or_else(|| {
            // Never fall back to an occluded background scrollbar when a foreground overlay/modal
            // is open at `scroll_pt` and fits without its own scrollbar.
            if overlay_at_pt.is_some() {
                return None;
            }
            candidates.iter().min_by(|(a, _), (b, _)| {
                let da = (a.center() - scroll_pt).length();
                let db = (b.center() - scroll_pt).length();
                da.total_cmp(&db)
            })
        })
        .map(|(bar, _)| *bar)?;

    let mut fills = Vec::new();
    for clipped in &h.output().shapes {
        collect_fills(&clipped.shape, clipped.clip_rect, &mut fills);
    }
    let handle = fills
        .into_iter()
        .rfind(|(rect, clip)| {
            let vis = rect.intersect(*clip).intersect(screen);
            vis.width() >= 1.0
                && vis.height() >= 4.0
                && rect.width() <= bar.width() + 0.05
                && bar.expand(0.5).contains_rect(vis)
        })
        .map(|(rect, _)| rect);

    Some((bar, handle))
}

fn frame_contains_visible_text<T>(h: &Harness<'_, T>, needle: &str) -> bool {
    fn walk(shape: &egui::Shape, clip: Rect, screen: Rect, needle: &str) -> bool {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, clip, screen, needle)),
            egui::Shape::Text(t) => {
                let r = t.galley.rect.translate(t.pos.to_vec2());
                r.intersect(clip).intersect(screen).is_positive()
                    && t.galley.text().contains(needle)
            }
            _ => false,
        }
    }
    let screen = h.ctx.content_rect();
    if h.output()
        .shapes
        .iter()
        .any(|c| walk(&c.shape, c.clip_rect, screen, needle))
    {
        return true;
    }
    h.root().children_recursive().any(|n| {
        let ak = n.accesskit_node();
        !ak.is_hidden()
            && ak.has_bounds()
            && n.rect().intersect(screen).is_positive()
            && (ak.label().is_some_and(|l| l.contains(needle))
                || ak.value().is_some_and(|v| v.contains(needle)))
    })
}

/// Checks whether the target scroll area at `scroll_pt` has actually reached its scroll bottom limit
/// (and optional bottom sentinel text). Pushes `[C11/H4]` error if not at bottom.
fn verify_scroll_reached_bottom<T>(
    h: &Harness<'_, T>,
    state: &str,
    scroll_pt: Pos2,
    expected_bottom_text: Option<&str>,
    bad: &mut Vec<String>,
) -> bool {
    let mut ok = true;
    if let Some((bar, handle)) = target_vertical_scrollbar_and_handle(h, scroll_pt) {
        match handle {
            Some(handle_rect) => {
                if bar.bottom() - handle_rect.bottom() > 2.0 {
                    bad.push(format!(
                        "[C11/H4] {state}: scroll handle {handle_rect:?} did not reach bottom of bar {bar:?} (remaining={:.2} pt)",
                        bar.bottom() - handle_rect.bottom()
                    ));
                    ok = false;
                }
            }
            None => {
                bad.push(format!(
                    "[C11/H4] {state}: scroll bar {bar:?} had no painted handle to verify bottom arrival"
                ));
                ok = false;
            }
        }
    }
    if let Some(sentinel) = expected_bottom_text {
        if !frame_contains_visible_text(h, sentinel) {
            bad.push(format!(
                "[C11/H4] {state}: expected bottom sentinel {sentinel:?} not visible at [bottom]"
            ));
            ok = false;
        }
    }
    ok
}

/// Scrolls a `ScrollArea` near `scroll_pt` until its vertical scrollbar handle actually reaches the
/// track bottom (or no vertical scrollbar exists), returning the effective scroll point used.
fn scroll_to_bottom(h: &mut AppHarness<'_>, scroll_pt: Pos2, step_delta: f32) -> Pos2 {
    let mut effective_pt = scroll_pt;
    for _ in 0..16 {
        let Some((bar, handle)) = target_vertical_scrollbar_and_handle(h, effective_pt) else {
            break;
        };
        if handle.is_some_and(|hr| bar.bottom() - hr.bottom() <= 1.5) {
            break;
        }
        // Aim squarely inside the ScrollArea immediately left of its own vertical scrollbar.
        effective_pt = pos2((bar.left() - 24.0).max(4.0), bar.center().y);
        wheel_vertical(h, effective_pt, -step_delta.abs());
    }
    effective_pt
}

/// Collector 11 (H4): Sweeps top, optional middle, and verified bottom scroll positions over
/// `scroll_pt`. Actively confirms arrival at the real scroll bottom (and optional bottom sentinel)
/// before auditing `[bottom]`.
fn audit_scroll_sweep(
    h: &mut AppHarness<'_>,
    state: &str,
    scroll_pt: Pos2,
    include_mid: bool,
    expected_bottom_text: Option<&str>,
    flags: AuditFlags,
    bad: &mut Vec<String>,
) -> bool {
    audit_frame(h, &format!("{state} [top]"), flags, bad);
    let mid_pt = target_vertical_scrollbar_and_handle(h, scroll_pt)
        .map(|(bar, _)| pos2((bar.left() - 24.0).max(4.0), bar.center().y))
        .unwrap_or(scroll_pt);
    if include_mid {
        wheel_vertical(h, mid_pt, -300.0);
        audit_frame(h, &format!("{state} [mid]"), flags, bad);
    }
    let bottom_pt = scroll_to_bottom(h, mid_pt, 4000.0);
    audit_frame(h, &format!("{state} [bottom]"), flags, bad);
    verify_scroll_reached_bottom(
        h,
        &format!("{state} [bottom]"),
        bottom_pt,
        expected_bottom_text,
        bad,
    )
}

fn click_control_real_pointer<T>(
    h: &mut Harness<'_, T>,
    role: Role,
    label: &str,
    state: &str,
    bad: &mut Vec<String>,
) -> bool {
    if !queue_real_pointer_click(h, role, label, state, bad) {
        return false;
    }
    h.run();
    h.run();
    true
}

/// H10 real-pointer click helper: scrolls target into view if needed, verifies hit-testable
/// `interact_rect` inside the viewport without bypassing hit-testing via `click_accesskit()`,
/// and queues the release at the control's visible center so the caller can synchronize its effects.
fn queue_real_pointer_click<T>(
    h: &mut Harness<'_, T>,
    role: Role,
    label: &str,
    state: &str,
    bad: &mut Vec<String>,
) -> bool {
    let Some(node) = h.query_by_role_and_label(role, label) else {
        bad.push(format!(
            "[Matrix/H10] {state}: control {role:?} {label:?} not found"
        ));
        return false;
    };
    node.scroll_to_me();
    h.run();
    h.run();

    let Some(node) = h.query_by_role_and_label(role, label) else {
        bad.push(format!(
            "[Matrix/H10] {state}: control {role:?} {label:?} vanished after scroll_to_me"
        ));
        return false;
    };
    let node_id = node.accesskit_node().locate().0 .0;
    let screen = h.ctx.content_rect();
    let wr = h.ctx.viewport(|viewport| {
        viewport
            .prev_pass
            .widgets
            .layers()
            .flat_map(|(_, rects)| rects.iter())
            .find(|r| r.id.value() == node_id)
            .copied()
    });
    let click_rect = wr
        .map(|r| r.interact_rect.intersect(screen))
        .unwrap_or_else(|| node.rect().intersect(screen));
    if !click_rect.is_positive() || click_rect.width() < 2.0 || click_rect.height() < 2.0 {
        bad.push(format!(
            "[Matrix/H10] {state}: control {role:?} {label:?} has non-hittable rect {click_rect:?} (node={:?})",
            node.rect()
        ));
        return false;
    }
    let pt = click_rect.center();
    h.hover_at(pt);
    h.event(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    h.event(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    true
}

fn open_popup_and_audit(
    h: &mut AppHarness<'_>,
    role: Role,
    label: &str,
    state: &str,
    flags: AuditFlags,
    bad: &mut Vec<String>,
) -> bool {
    let before = open_overlay_layers(h).len();
    if !click_control_real_pointer(h, role, label, state, bad) {
        return false;
    }
    let opened = open_overlay_layers(h).len() > before;
    if !opened {
        bad.push(format!(
            "[Matrix/H10] {state}: real-pointer click on {role:?} {label:?} opened no popup layer"
        ));
    } else {
        audit_frame(h, &format!("{state} ({label})"), flags, bad);
    }
    egui::Popup::close_all(&h.ctx);
    settle(h);
    opened
}

fn tool_menu_label(h: &AppHarness<'_>) -> &'static str {
    if h.query_by_label("ほかのツール…").is_some() {
        "ほかのツール…"
    } else {
        "ツール…"
    }
}

// ============================================================================
// 4. All 34 Screen State Runners (SG-01..04, SC-01..16, SM-01..14)
// ============================================================================

fn run_matrix_for_viewport_theme(
    vp: ViewportSpec,
    th: ThemeSpec,
) -> (Vec<String>, ExecutionRecord) {
    let mut bad = Vec::new();
    let mut cov = ExecutionRecord::default();
    let mut sm_direct_band_ok: BTreeSet<ScreenId> = BTreeSet::new();
    let prefix = format!("{}/{}", vp.id, th.id);
    let record_sm_direct_band =
        |h: &AppHarness<'_>, screen: ScreenId, ok_set: &mut BTreeSet<ScreenId>| {
            if h.state().view.mode == AppMode::Metadata
                && frame_contains_visible_text(h, "直接編集モード")
            {
                ok_set.insert(screen);
            }
        };
    let base_flags = AuditFlags {
        check_b3: vp.is_b3_reference(),
        expected_stamps: NO_STAMPS,
        check_tool_apply: false,
        check_sheet_visible: false,
    };

    // ------------------------------------------------------------------------
    // Harness A: Global (SG-01..SG-04) + Convert Empty/Hover/Detail Settings (SC-01, SC-02, SC-09)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);

        // SC-01 D1: Convert empty (default normalize ON, factual purpose 1-sentence + before/after diagram)
        // Must-fix 6: require the live before->after diagram unconditionally across ALL 10 viewports (zero exemption).
        audit_frame(&mut h, &format!("{prefix} SC-01/D1"), base_flags, &mut bad);
        let purpose_ok =
            frame_contains_visible_text(&h, "WAV の前後の無音をそろえて、選んだ形式に変換します");
        let diagram_ok = h.query_all_by_role(Role::Image).any(|n| {
            !n.accesskit_node().is_hidden()
                && n.accesskit_node().has_bounds()
                && n.accesskit_node()
                    .label()
                    .as_deref()
                    .is_some_and(|l| l.contains("仕上がりイメージ"))
        });
        if purpose_ok && diagram_ok {
            cov.record_substate(vp, th, RequiredSubstate::Sc01EmptyPurposeAndDiagram);
        } else {
            bad.push(format!(
                "[Matrix/C6-v2] {prefix} SC-01/D1: empty state purpose={purpose_ok} diagram_ok={diagram_ok}"
            ));
        }
        cov.record_cell(vp, th, ScreenId::Sc01, DataProfile::D1);

        // SG-01 D1: Header Display menu open
        if open_popup_and_audit(
            &mut h,
            Role::Button,
            "表示設定",
            &format!("{prefix} SG-01/D1"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sg01, DataProfile::D1);
        }

        // SG-02 D1: Header Preset dropdown (lives in Tag Edit header in v2; builtin 5)
        h.state_mut().view.mode = AppMode::Metadata;
        settle(&mut h);
        if open_popup_and_audit(
            &mut h,
            Role::ComboBox,
            "プリセットを選択",
            &format!("{prefix} SG-02/D1"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sg02, DataProfile::D1);
        }
        h.state_mut().view.mode = AppMode::Convert;
        settle(&mut h);

        // SG-03 D1: Preset modal (builtin 5)
        h.state_mut().view.preset_modal_open = true;
        settle(&mut h);
        audit_frame(&mut h, &format!("{prefix} SG-03/D1"), base_flags, &mut bad);
        cov.record_cell(vp, th, ScreenId::Sg03, DataProfile::D1);
        h.state_mut().view.preset_modal_open = false;
        settle(&mut h);

        // SG-04 D1: Key list modal (F1) with verified scroll sweep
        h.state_mut().view.keys_open = true;
        settle(&mut h);
        let center = h.ctx.content_rect().center();
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SG-04/D1"),
            center,
            false,
            None,
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sg04, DataProfile::D1);
        h.state_mut().view.keys_open = false;
        settle(&mut h);

        // SG-02 D2 & SG-03 D2: 100-char user presets + save notice + top/bottom + tooltips
        add_long_user_presets(&mut h);
        h.state_mut().view.mode = AppMode::Metadata;
        settle(&mut h);
        if open_popup_and_audit(
            &mut h,
            Role::ComboBox,
            "プリセットを選択",
            &format!("{prefix} SG-02/D2"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sg02, DataProfile::D2);
        }
        // Hover truncated long preset item in dropdown for tooltip (via real pointer click, H10)
        if click_control_real_pointer(
            &mut h,
            Role::ComboBox,
            "プリセットを選択",
            &format!("{prefix} SG-02/D2-hover"),
            &mut bad,
        ) {
            let item_rect = h
                .query_by_role_and_label(Role::Button, &format!("[変換] {}", LONG_PRESET_NAMES[1]))
                .map(|n| n.rect());
            if let Some(item_rect) = item_rect {
                h.hover_at(item_rect.center());
                settle_steps(&mut h, 6);
                if !open_overlay_layers(&h)
                    .iter()
                    .any(|(l, _)| l.order == Order::Tooltip)
                {
                    bad.push(format!(
                        "{prefix} SG-02/D2: long preset dropdown item showed no tooltip"
                    ));
                }
                collect_all_layers_within_window(
                    &h,
                    &format!("{prefix} SG-02/D2 tooltip"),
                    &mut bad,
                );
            } else {
                bad.push(format!(
                    "{prefix} SG-02/D2: long preset dropdown item not found after real-pointer open"
                ));
            }
        }
        egui::Popup::close_all(&h.ctx);
        pointer_gone(&mut h);
        h.state_mut().view.mode = AppMode::Convert;
        settle(&mut h);

        h.state_mut().view.preset_notice = Some(format!(
            "プリセット「{}」を登録しました。",
            LONG_PRESET_NAMES[0]
        ));
        h.state_mut().view.preset_modal_open = true;
        settle(&mut h);
        let modal_pt = h
            .query_by_label("プリセット名")
            .map(|n| n.rect().center())
            .unwrap_or_else(|| h.ctx.content_rect().center());
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SG-03/D2"),
            modal_pt,
            false,
            Some(LONG_PRESET_NAMES[0]),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sg03, DataProfile::D2);
        // Hover truncated 100-char preset name at bottom of modal
        let lbl_rect = h
            .query_all_by_role(Role::Label)
            .find(|n| {
                let ak = n.accesskit_node();
                ak.label().or_else(|| ak.value()).as_deref() == Some(LONG_PRESET_NAMES[0])
            })
            .map(|n| n.rect());
        if let Some(lbl_rect) = lbl_rect {
            h.hover_at(lbl_rect.center());
            settle_steps(&mut h, 6);
            if !open_overlay_layers(&h)
                .iter()
                .any(|(l, _)| l.order == Order::Tooltip)
            {
                bad.push(format!(
                    "{prefix} SG-03/D2: long preset modal label showed no tooltip"
                ));
            }
            collect_all_layers_within_window(&h, &format!("{prefix} SG-03/D2 tooltip"), &mut bad);
        } else {
            bad.push(format!(
                "{prefix} SG-03/D2: 100-char user preset label not found at modal bottom"
            ));
        }
        h.state_mut().view.preset_modal_open = false;
        h.state_mut().view.preset_notice = None;
        h.state_mut().presets = builtin_presets();
        settle(&mut h);

        // SC-01 D3: Convert empty + normalize OFF + all 4 formats + >2000ms silence
        {
            let s = &mut h.state_mut().settings;
            s.normalize_enabled = false;
            s.head_ms = SilenceMs::new(3500);
            s.tail_ms = SilenceMs::new(3500);
            for f in MATRIX_FORMATS {
                s.formats = s.formats.with(f);
            }
            s.metadata_options.ogg_metadata_mode = OggMetadataMode::None;
        }
        settle(&mut h);
        audit_frame(&mut h, &format!("{prefix} SC-01/D3"), base_flags, &mut bad);
        cov.record_cell(vp, th, ScreenId::Sc01, DataProfile::D3);

        // SC-01 D5: Convert empty + preset_notice + convert_notice
        h.state_mut().view.preset_notice =
            Some("変換プリセット「配布マスター」を適用しました。".to_owned());
        h.state_mut().view.convert_notice = Some(ConvertNotice::warning(
            "対応していないファイル形式のため追加できませんでした。",
        ));
        settle(&mut h);
        audit_frame(&mut h, &format!("{prefix} SC-01/D5"), base_flags, &mut bad);
        cov.record_cell(vp, th, ScreenId::Sc01, DataProfile::D5);
        h.state_mut().view.preset_notice = None;
        h.state_mut().view.convert_notice = None;
        h.state_mut().settings = Settings::default();
        settle(&mut h);

        // SC-02 D7: Convert empty + drag hover (normal & normalize OFF + advanced_open)
        let hovered = egui::HoveredFile {
            path: Some(PathBuf::from("C:/audio/13_new.wav")),
            mime: String::new(),
        };
        h.input_mut().hovered_files.push(hovered.clone());
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-02/D7 normal"),
            base_flags,
            &mut bad,
        );
        h.state_mut().settings.normalize_enabled = false;
        h.state_mut().view.advanced_open = true;
        h.input_mut().hovered_files.push(hovered);
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-02/D7 adv+normoff"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc02, DataProfile::D7);
        h.input_mut().hovered_files.clear();
        h.state_mut().view.advanced_open = false;
        h.state_mut().settings = Settings::default();
        settle(&mut h);

        // SC-09 D1: Detail Settings (default WAV) with top+bottom verified scroll
        h.state_mut().view.advanced_open = true;
        settle(&mut h);
        let screen = h.ctx.content_rect();
        let adv_pt = pos2(screen.right() - 120.0, screen.center().y);
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-09/D1"),
            adv_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc09, DataProfile::D1);

        // SC-09 D3: Detail Settings + Auto Fade-Out ON + 4 formats + VBR/CBR + normalize OFF + all 5 ComboBoxes + top/mid/bottom
        {
            let s = &mut h.state_mut().settings;
            for f in MATRIX_FORMATS {
                s.formats = s.formats.with(f);
            }
            s.fade_out = Some(FadeOut::default());
            s.mp3_mode = Mp3Mode::Cbr;
            s.metadata_options.ogg_metadata_mode = OggMetadataMode::Full;
        }
        settle(&mut h);
        wheel_vertical(&mut h, adv_pt, 5000.0);
        let fade_bottom_ok = audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-09/D3-cbr-fadeon"),
            adv_pt,
            true,
            None,
            base_flags,
            &mut bad,
        );
        if fade_bottom_ok {
            cov.record_substate(vp, th, RequiredSubstate::Sc09FadeOutOnTopAndBottom);
        }
        // Open all 5 ComboBoxes in Detail Settings via real pointer clicks
        let mut combos_opened = 0usize;
        for combo_label in [
            "ビットレート",
            "OGG 音質",
            "OGG タグ出力",
            "WAV タグ書き込み方式",
            "ID3v2 バージョン",
        ] {
            if open_popup_and_audit(
                &mut h,
                Role::ComboBox,
                combo_label,
                &format!("{prefix} SC-09/D3"),
                base_flags,
                &mut bad,
            ) {
                combos_opened += 1;
            }
        }
        if combos_opened == 5 {
            cov.record_substate(vp, th, RequiredSubstate::Sc09All5ComboBoxes);
        }
        // Switch to MP3 VBR + normalize OFF (fade disabled)
        h.state_mut().settings.mp3_mode = Mp3Mode::Vbr;
        h.state_mut().settings.normalize_enabled = false;
        settle(&mut h);
        wheel_vertical(&mut h, adv_pt, 5000.0);
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-09/D3-vbr-normoff"),
            adv_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc09, DataProfile::D3);
    }

    // ------------------------------------------------------------------------
    // Harness B: Convert Active Queue, Inspector, Inline Edit, Menus, Tools, Notices, Confirm
    // (SC-03, SC-04, SC-05, SC-06, SC-07, SC-08, SC-10, SC-11)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);
        let std_tracks = [
            (
                PathBuf::from("C:/audio/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            ),
            (
                PathBuf::from("C:/audio/02_night.wav"),
                Some("Night Drive"),
                Some("Nayu"),
            ),
            (PathBuf::from("C:/audio/03_ending.wav"), None, Some("Nayu")),
            (
                PathBuf::from("C:/audio/04_snow.wav"),
                Some("Snowfield"),
                Some("Nayu"),
            ),
            (
                PathBuf::from("C:/audio/05_lake.wav"),
                Some("Glass Lake"),
                Some("Nayu"),
            ),
            (
                PathBuf::from("C:/audio/06_coda.wav"),
                Some("Coda"),
                Some("Nayu"),
            ),
        ];
        queue_tracks(&mut h, &std_tracks);
        let single_stamp_flags = AuditFlags {
            expected_stamps: SINGLE_WAV_STAMP,
            ..base_flags
        };
        let four_stamp_flags = AuditFlags {
            expected_stamps: ALL_FOUR_STAMPS,
            ..base_flags
        };

        // SC-03 D1: Standard loaded queue (unselected, single WAV format)
        audit_frame(
            &mut h,
            &format!("{prefix} SC-03/D1"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D1);

        // SC-04 D7: Loaded queue + drag hover
        h.input_mut().hovered_files.push(egui::HoveredFile {
            path: Some(PathBuf::from("C:/audio/07_drop.wav")),
            mime: String::new(),
        });
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-04/D7 idle-hover"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc04, DataProfile::D7);
        h.input_mut().hovered_files.clear();
        settle_steps(&mut h, 2);

        // SC-07 D1: Row ⋯ menu + Purpose preset switch (wide left panel; narrow via SC-15) + Tool menu in TagAdjust
        if !vp.is_narrow()
            && click_control_real_pointer(
                &mut h,
                Role::Button,
                "配信マスター",
                &format!("{prefix} SC-07/D1-preset-master"),
                &mut bad,
            )
        {
            settle(&mut h);
            let switched_master = h.state().settings.formats.contains(OutputFormatKind::Mp3)
                && h.state().settings.formats.contains(OutputFormatKind::Flac);
            let restored_std = click_control_real_pointer(
                &mut h,
                Role::Button,
                "標準 (WAV)",
                &format!("{prefix} SC-07/D1-preset-std"),
                &mut bad,
            );
            settle(&mut h);
            if switched_master
                && restored_std
                && h.state().settings.formats == FormatSet::only(OutputFormatKind::Wav)
            {
                cov.record_substate(vp, th, RequiredSubstate::Sc07PurposePresetSwitch);
            } else {
                bad.push(format!(
                    "[Matrix] {prefix} SC-07/D1: purpose preset switch failed (master={switched_master}, restored={restored_std})"
                ));
            }
        }
        let sc07_row_ok = open_popup_and_audit(
            &mut h,
            Role::Button,
            "01_opening.wav の操作メニュー",
            &format!("{prefix} SC-07/D1"),
            base_flags,
            &mut bad,
        );
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.run_steps(15);
        settle(&mut h);
        let tmenu = tool_menu_label(&h);
        let sc07_tool_ok = open_popup_and_audit(
            &mut h,
            Role::Button,
            tmenu,
            &format!("{prefix} SC-07/D1"),
            base_flags,
            &mut bad,
        );
        h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
        settle(&mut h);
        if sc07_row_ok && sc07_tool_ok {
            cov.record_cell(vp, th, ScreenId::Sc07, DataProfile::D1);
        }

        // SC-03 D3 & SC-07 D3: All 4 formats + >2000ms silence + OGG tags None
        {
            let s = &mut h.state_mut().settings;
            for f in MATRIX_FORMATS {
                s.formats = s.formats.with(f);
            }
            s.head_ms = SilenceMs::new(3500);
            s.tail_ms = SilenceMs::new(3500);
            s.metadata_options.ogg_metadata_mode = OggMetadataMode::None;
        }
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-03/D3"),
            four_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D3);
        if open_popup_and_audit(
            &mut h,
            Role::Button,
            "01_opening.wav の操作メニュー",
            &format!("{prefix} SC-07/D3"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sc07, DataProfile::D3);
        }
        h.state_mut().settings = Settings::default();
        settle(&mut h);

        // SC-06 D1: Inline table editing (F2) inside TagAdjust mode
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.run_steps(15);
        settle(&mut h);
        h.get_by_role_and_label(Role::CheckBox, "01_opening.wav を選択")
            .click();
        h.run();
        h.key_press(Key::F2);
        h.run();
        if h.state().view.convert_table.inline_edit.is_some() {
            cov.record_substate(vp, th, RequiredSubstate::Sc06InlineEditActive);
            cov.record_cell(vp, th, ScreenId::Sc06, DataProfile::D1);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-06/D1: pressing F2 did not open inline editor"
            ));
        }
        audit_frame(&mut h, &format!("{prefix} SC-06/D1"), base_flags, &mut bad);
        h.key_press(Key::Escape);
        h.run();

        // SC-05 D1 / D7 (multi-select mixed) / D2 (120-char + extended tag) / D4 (C2PA 12 tracks)
        if vp.is_narrow() {
            h.state_mut().view.convert_narrow_inspector_open = true;
            settle(&mut h);
        }
        audit_frame(&mut h, &format!("{prefix} SC-05/D1"), base_flags, &mut bad);
        let has_batch_radio = h
            .query_by_role_and_label(Role::RadioButton, "全 6 曲に共通")
            .is_some();
        let has_sel_radio = h
            .query_by_role_and_label(Role::RadioButton, "選択中の 1 曲だけ")
            .is_some();
        let has_sel_banner = frame_contains_visible_text(&h, "01_opening.wav だけを編集中");
        if has_batch_radio && has_sel_radio && has_sel_banner {
            cov.record_substate(vp, th, RequiredSubstate::Sc05TagAdjustScopeSwitchAndBanner);
        } else {
            bad.push(format!(
                "[Matrix/AC8c] {prefix} SC-05/D1: scope switch/banner missing (batch={has_batch_radio}, sel={has_sel_radio}, banner={has_sel_banner})"
            ));
        }
        for menu_lbl in ["タイトル の操作", "ジャケットの操作", "トラック の操作"]
        {
            open_popup_and_audit(
                &mut h,
                Role::Button,
                menu_lbl,
                &format!("{prefix} SC-05/D1"),
                base_flags,
                &mut bad,
            );
        }
        cov.record_cell(vp, th, ScreenId::Sc05, DataProfile::D1);

        // D7: multi-select mixed values
        let ids = h.state().session.track_ids();
        h.state_mut().session.apply(Command::ToggleSelect(ids[1]));
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-05/D7 mixed"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc05, DataProfile::D7);

        // D2: 120-char title + long Vorbis extended tag + single-track C2PA
        {
            let mut reads = Vec::new();
            for (idx, id) in ids.iter().enumerate() {
                let mut snap = make_snapshot(
                    long_path_200(if idx == 0 {
                        LONG_FILENAME_120
                    } else {
                        "02_night.wav"
                    }),
                    AudioFormat::Wav,
                    Some(if idx == 0 {
                        LONG_VALUE_120
                    } else {
                        "Night Drive"
                    }),
                    Some("Nayu"),
                    Some(LONG_VALUE_120),
                );
                snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
                if idx == 0 {
                    snap.metadata
                        .custom
                        .insert(LONG_TAG_KEY.to_owned(), vec![LONG_TAG_VALUE.to_owned()]);
                }
                reads.push((*id, Ok(Box::new(snap))));
            }
            h.state_mut()
                .session
                .apply(WorkerEvent::MetadataRead(reads));
            h.state_mut().session.apply(Command::SelectOnly(ids[0]));
            h.state_mut().view.inspector.convert_advanced_open = true;
            h.state_mut().view.inspector.convert_custom_open = true;
        }
        settle(&mut h);
        let screen = h.ctx.content_rect();
        let insp_pt = pos2(screen.right() - 120.0, screen.center().y);
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-05/D2"),
            insp_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        open_popup_and_audit(
            &mut h,
            Role::Button,
            &format!("{LONG_TAG_KEY} の操作"),
            &format!("{prefix} SC-05/D2"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc05, DataProfile::D2);

        // D4 (Must-Fix #1): Genuine 12-track C2PA state in SC-05 (§2.4: C2PA 12/1000 曲).
        // Add 6 additional tracks (total = 12), attach riff:C2PA to all 12, and inspect all 12
        // tracks so the inspector actually renders "注意: 12 曲に C2PA があります（書き出すときに除去）".
        let extra_c2pa_ids: Vec<EntryId> = {
            let extra_items: Vec<WavItem> = (7..=12)
                .map(|i| WavItem {
                    name: format!("{i:02}_c2pa.wav"),
                    path: PathBuf::from(format!("C:/audio/{i:02}_c2pa.wav")),
                    size: 12_000_000,
                })
                .collect();
            h.state_mut()
                .session
                .apply(Command::Add(extra_items, Vec::new()));
            let all_ids = h.state().session.track_ids();
            let extra_ids = all_ids[6..].to_vec();
            let reads: Vec<_> = extra_ids
                .iter()
                .enumerate()
                .map(|(offset, id)| {
                    let num = offset + 7;
                    let mut snap = make_snapshot(
                        PathBuf::from(format!("C:/audio/{num:02}_c2pa.wav")),
                        AudioFormat::Wav,
                        Some(&format!("C2PA Track {num}")),
                        Some("Nayu"),
                        Some("Winter EP"),
                    );
                    snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
                    (*id, Ok(Box::new(snap)))
                })
                .collect();
            h.state_mut()
                .session
                .apply(WorkerEvent::MetadataRead(reads));
            // Empty selection -> EditScope::Batch ("すべての曲") covers all 12 editable tracks.
            h.state_mut().session.selection.clear();
            h.state_mut().view.inspector.convert_advanced_open = false;
            h.state_mut().view.inspector.convert_custom_open = false;
            extra_ids
        };
        settle(&mut h);
        wheel_vertical(&mut h, insp_pt, 5000.0);
        let saw_c2pa_12 = frame_contains_visible_text(&h, "AI 来歴情報（C2PA）を除去（12 曲）");
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-05/D4-c2pa12"),
            insp_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        let saw_c2pa_12 =
            saw_c2pa_12 || frame_contains_visible_text(&h, "AI 来歴情報（C2PA）を除去（12 曲）");
        if saw_c2pa_12 {
            cov.record_substate(vp, th, RequiredSubstate::Sc05C2pa12Tracks);
            cov.record_cell(vp, th, ScreenId::Sc05, DataProfile::D4);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-05/D4: inspector did not render 12-track C2PA notice (tracks={})",
                h.state().session.track_ids().len()
            ));
        }
        // Remove the 6 extra tracks so subsequent 6-track SC-08/TextList state stays exact.
        for extra_id in extra_c2pa_ids {
            h.state_mut().session.apply(Command::Remove(extra_id));
        }
        h.state_mut().session.apply(Command::SelectOnly(ids[0]));
        h.state_mut().view.convert_narrow_inspector_open = false;
        settle(&mut h);

        // SC-06 D2: Inline edit with 120-char title
        h.key_press(Key::F2);
        h.run();
        if h.state().view.convert_table.inline_edit.is_some() {
            cov.record_cell(vp, th, ScreenId::Sc06, DataProfile::D2);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-06/D2: pressing F2 did not open inline editor for 120-char title"
            ));
        }
        audit_frame(&mut h, &format!("{prefix} SC-06/D2"), base_flags, &mut bad);
        h.key_press(Key::Escape);
        h.run();

        // SC-03 D2 & D4: Long 120-char title/200-char path + input read failure row (in default ConvertFocus)
        h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
        h.state_mut().session.selection.clear();
        {
            let fail_id = ids[2];
            h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![(
                fail_id,
                Err(real_metadata_read_error_text()),
            )]));
        }
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-03/D2+D4"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D4);

        // SC-08 D1 / D2 / D7: All 6 Convert batch tools in TagAdjust + ComboBoxes + narrow preview (H7)
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.run_steps(15);
        settle(&mut h);
        let tool_flags = AuditFlags {
            check_tool_apply: true,
            ..base_flags
        };
        for kind in MATRIX_TOOLS {
            {
                let tools = &mut h.state_mut().view.convert_tools;
                tools.active_tool = Some(kind);
                match kind {
                    ToolKind::FilenameToTag => {
                        tools.fn2tag_pattern = "%track% - %title%".to_owned();
                    }
                    ToolKind::TextList => {
                        tools.textlist_text =
                            format!("Dawn\n{LONG_VALUE_120}\nNoon\nEcho\nHaze\nGlow");
                    }
                    ToolKind::TagToFilename => {
                        tools.tag2fn_pattern = "%title%".to_owned();
                    }
                    _ => {}
                }
            }
            settle(&mut h);
            audit_frame(
                &mut h,
                &format!("{prefix} SC-08/{kind:?}"),
                tool_flags,
                &mut bad,
            );
            cov.record_substate(vp, th, RequiredSubstate::Sc08Tool(tool_tag(kind)));

            // Collector 7 (H7): Narrow exposed region occlusion-aware check MUST run unconditionally
            // on every narrow viewport (missing drawer is an explicit failure, never a silent skip!).
            if vp.is_narrow() {
                match open_overlay_layers(&h)
                    .into_iter()
                    .find(|(l, _)| l.id == egui::Id::unique("convert-narrow-inspector-overlay"))
                {
                    None => {
                        bad.push(format!(
                            "[C7/H7] {prefix} SC-08/{kind:?}: expected convert-narrow-inspector-overlay on narrow viewport"
                        ));
                    }
                    Some((_, ov_rect)) => {
                        let bar_top = h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
                        let exposed =
                            visible_painted_texts_in_exposed_region(&h, ov_rect.left(), bar_top);
                        let col_hidden = |col_label: &str| {
                            h.query_all_by_role(Role::ColumnHeader)
                                .find(|n| {
                                    let ak = n.accesskit_node();
                                    !ak.is_hidden()
                                        && ak.has_bounds()
                                        && ak.label().as_deref() == Some(col_label)
                                })
                                .is_none_or(|n| n.rect().right() > ov_rect.left() + 0.5)
                        };
                        if kind == ToolKind::TextList {
                            let mut preview_ok = true;
                            if col_hidden("タイトル列") {
                                for hdr in ["項目", "変更前", "変更後"] {
                                    if !exposed.iter().any(|(t, _, elided)| t == hdr && !elided) {
                                        bad.push(format!(
                                            "[C7/H7] {prefix} SC-08/TextList: exposed heading {hdr:?} missing or elided left of drawer ({:.1})",
                                            ov_rect.left()
                                        ));
                                        preview_ok = false;
                                    }
                                }
                            } else if !exposed.iter().any(|(t, _, _)| t == "Dawn") {
                                bad.push(format!(
                                    "[C7/H7] {prefix} SC-08/TextList: direct proposed title \"Dawn\" missing in exposed region left of drawer ({:.1})",
                                    ov_rect.left()
                                ));
                                preview_ok = false;
                            }
                            if preview_ok {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sc08NarrowTextListPreview,
                                );
                            }
                        } else if kind == ToolKind::TagToFilename {
                            let mut preview_ok = true;
                            if col_hidden("ファイル名列") {
                                // Must show un-elided "出力名の候補" and a proposed ".nomayeah.wav"
                                // candidate left of the drawer, never mislabeled as "変更前".
                                let has_candidate_lbl = exposed
                                    .iter()
                                    .any(|(t, _, elided)| t == "出力名の候補" && !elided);
                                let has_proposed = exposed.iter().any(|(t, _, _)| {
                                    t.contains("nomayeah.wav")
                                        || t.starts_with("冬の夜の静かな")
                                        || t.contains("Night Drive")
                                });
                                let has_wrong_before =
                                    exposed.iter().any(|(t, _, _)| t == "変更前");
                                if !has_candidate_lbl || !has_proposed {
                                    bad.push(format!(
                                        "[C7/H7] {prefix} SC-08/TagToFilename: exposed output candidate missing left of drawer ({:.1}) (出力名の候補={has_candidate_lbl}, proposed={has_proposed})",
                                        ov_rect.left()
                                    ));
                                    preview_ok = false;
                                }
                                if has_wrong_before {
                                    bad.push(format!(
                                        "[C7/H7] {prefix} SC-08/TagToFilename: source filename mislabeled as 変更前 in exposed area"
                                    ));
                                    preview_ok = false;
                                }
                            } else {
                                let has_proposed = exposed.iter().any(|(t, _, _)| {
                                    t.contains("nomayeah.wav")
                                        || t.starts_with("冬の夜の静かな")
                                        || t.contains("Night Drive")
                                });
                                if !has_proposed {
                                    bad.push(format!(
                                        "[C7/H7] {prefix} SC-08/TagToFilename: proposed output name missing in exposed file column left of drawer ({:.1})",
                                        ov_rect.left()
                                    ));
                                    preview_ok = false;
                                }
                            }
                            if preview_ok {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sc08NarrowTagToFilenameOutputCandidate,
                                );
                            }
                        } else if kind == ToolKind::FilenameToTag {
                            if exposed
                                .iter()
                                .any(|(t, _, _)| t == "ファイル名が書式に合いません")
                            {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sc08NarrowFilenameToTagSkipReason,
                                );
                            } else {
                                bad.push(format!(
                                    "[C7/H7] {prefix} SC-08/FilenameToTag: skip reason not painted in exposed area left of {:.1}",
                                    ov_rect.left()
                                ));
                            }
                        }
                    }
                }
            }
            let combo = match kind {
                ToolKind::TagToTag => Some("変更する項目"),
                ToolKind::ReplaceClean => Some("置換の対象"),
                _ => None,
            };
            if let Some(combo_lbl) = combo {
                open_popup_and_audit(
                    &mut h,
                    Role::ComboBox,
                    combo_lbl,
                    &format!("{prefix} SC-08/{kind:?}"),
                    base_flags,
                    &mut bad,
                );
            }
        }
        cov.record_cell(vp, th, ScreenId::Sc08, DataProfile::D1);
        cov.record_cell(vp, th, ScreenId::Sc08, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sc08, DataProfile::D7);
        h.state_mut().view.convert_tools.active_tool = None;
        h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
        settle(&mut h);

        // SC-10 D2 / D4 / D5: Stacked notices + rules + 92-char template + 200-char folder error + unnamed warning
        {
            let app = h.state_mut();
            app.settings.formats = FormatSet::only(OutputFormatKind::Ogg);
            app.settings.metadata_options.ogg_metadata_mode = OggMetadataMode::None;
            app.view.preset_notice = Some(
                "変換プリセット「配布マスター」を適用しました。ルールと出力名の書式も適用しました。"
                    .to_owned(),
            );
            app.view.convert_notice =
                Some(ConvertNotice::warning("実行中はファイルを追加できません。"));
            app.view.open_folder_error = Some(long_folder_error_200());
            app.session.apply(Command::AddRule(TagAction::SyncWavTags));
            app.session.apply(Command::AddRule(TagAction::StripC2pa));
            app.session.apply(Command::SetOutputNameTemplate(Some(
                LONG_TEMPLATE_92.to_owned(),
            )));
        }
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-10/D2-92template"),
            AuditFlags {
                check_sheet_visible: true,
                ..base_flags
            },
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc10, DataProfile::D2);
        // Switch template to %title% so unnamed_band fires simultaneously with all notices (D4+D5)
        h.state_mut()
            .session
            .apply(Command::SetOutputNameTemplate(Some("%title%".to_owned())));
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-10/D4+D5-stacked"),
            AuditFlags {
                check_sheet_visible: true,
                ..base_flags
            },
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc10, DataProfile::D4);
        cov.record_cell(vp, th, ScreenId::Sc10, DataProfile::D5);

        // Reset notices/rules and enter SC-11 (Convert Confirm View) with expanded row diff
        {
            let app = h.state_mut();
            app.view.preset_notice = None;
            app.view.convert_notice = None;
            app.view.open_folder_error = None;
            app.session.apply(Command::SetRules {
                rules: Vec::new(),
                output_name_template: None,
            });
            app.settings = Settings::default();
            for f in MATRIX_FORMATS {
                app.settings.formats = app.settings.formats.with(f);
            }
            app.session
                .apply(Command::SetBatchMetadataPatch(Box::new(TagPatch {
                    album: FieldPatch::Set(LONG_VALUE_120.to_owned()),
                    artist: FieldPatch::Set("Nayu / Mastering Studio".to_owned()),
                    genre: FieldPatch::Set("Electronic Ambient".to_owned()),
                    comment: FieldPatch::Clear,
                    ..TagPatch::default()
                })));
        }
        plan_to_ready(&mut h);
        // Expand row 1 vertical diff via real pointer click (§2.4 SC-11: 行展開 Diff)
        let expand_lbl = h.query_all_by_role(Role::Button).find_map(|n| {
            let lbl = n.accesskit_node().label()?.to_owned();
            lbl.ends_with(" の詳細を開く").then_some(lbl)
        });
        if let Some(expand_lbl) = expand_lbl {
            if click_control_real_pointer(
                &mut h,
                Role::Button,
                &expand_lbl,
                &format!("{prefix} SC-11/expand"),
                &mut bad,
            ) {
                let close_lbl = expand_lbl.replace(" の詳細を開く", " の詳細を閉じる");
                if h.query_by_role_and_label(Role::Button, &close_lbl)
                    .is_some()
                {
                    cov.record_substate(vp, th, RequiredSubstate::Sc11RowDiffExpanded);
                } else {
                    bad.push(format!(
                        "[Matrix] {prefix} SC-11: clicking {expand_lbl:?} did not expand row diff"
                    ));
                }
            }
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-11: no row diff expand button found"
            ));
        }
        let c_pt = pos2(
            h.ctx.content_rect().center().x,
            h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT - 32.0,
        );
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-11/D1+D2+D3+D4"),
            c_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D1);
        cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D3);
        cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D4);
        // Exercise read-only Detail Settings drawer inside SC-11 via REAL pointer clicks (Must-fix 1 & 8).
        let opened_adv = click_control_real_pointer(
            &mut h,
            Role::Button,
            "詳細設定…",
            &format!("{prefix} SC-11/open-detail"),
            &mut bad,
        );
        settle_steps(&mut h, 6);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-11/ReadOnlyDetailSettings"),
            base_flags,
            &mut bad,
        );
        let dialog_shown = h
            .query_by_role_and_label(Role::Dialog, "詳細設定")
            .is_some();
        let closed_adv = click_control_real_pointer(
            &mut h,
            Role::Button,
            "詳細設定を閉じる",
            &format!("{prefix} SC-11/close-detail"),
            &mut bad,
        );
        settle(&mut h);
        let dialog_closed = h
            .query_by_role_and_label(Role::Dialog, "詳細設定")
            .is_none();
        if opened_adv && dialog_shown && closed_adv && dialog_closed {
            cov.record_substate(vp, th, RequiredSubstate::Sc11ReadOnlyDetailSettingsDrawer);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-11: read-only 詳細設定 drawer open/close failed (opened={opened_adv}, shown={dialog_shown}, closed={closed_adv}, hidden={dialog_closed})"
            ));
        }
    }

    // ------------------------------------------------------------------------
    // Harness C: Convert Single-Format (D1) + 4-Format (D3/D4/D7)
    // Planning / Running / Stopping / Done / Failed / Cross-Workspace
    // (SC-12, SC-13, SC-14, SM-14)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);
        let sample_tracks = [
            (
                PathBuf::from("C:/audio/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            ),
            (
                PathBuf::from("C:/audio/02_night.wav"),
                Some("Night"),
                Some("Nayu"),
            ),
            (
                PathBuf::from("C:/audio/03_ending.wav"),
                Some("Ending"),
                Some("Nayu"),
            ),
        ];

        // --- Part 1 (Must-Fix #1): Genuine SINGLE-FORMAT (WAV-only, D1) SC-12 & SC-13 ---
        h.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav);
        queue_tracks(&mut h, &sample_tracks);
        let single_stamp_flags = AuditFlags {
            expected_stamps: SINGLE_WAV_STAMP,
            ..base_flags
        };
        assert_eq!(
            h.state().settings.formats,
            FormatSet::only(OutputFormatKind::Wav)
        );

        // SC-12 D1: Single-format Planning
        let settings = h.state().settings.clone();
        let _ = h.state_mut().session.apply(Command::ProcessAll(settings));
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-12/D1-Planning-single"),
            base_flags,
            &mut bad,
        );
        cov.record_substate(vp, th, RequiredSubstate::Sc12SingleFormatPlanning);
        h.state_mut().session.apply(Command::Stop);
        h.state_mut()
            .session
            .apply(WorkerEvent::Planned(Ok(Vec::new())));
        settle(&mut h);

        // SC-12 D1: Single-format Running
        let single_job_ids = start_running(&mut h);
        assert_eq!(
            single_job_ids.len(),
            3,
            "single format must produce 1 job per track"
        );
        h.state_mut()
            .session
            .apply(WorkerEvent::ItemStarted(single_job_ids[0]));
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-12/D1-Running-single"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_substate(vp, th, RequiredSubstate::Sc12SingleFormatRunning);
        // Verify read-only "変換中の設定" summary (wide left panel OR narrow "設定を見る" drawer; AC9)
        if !vp.is_narrow() {
            if frame_contains_visible_text(&h, "変換中の設定") {
                cov.record_substate(vp, th, RequiredSubstate::Sc12ReadOnlySettingsSummary);
            } else {
                bad.push(format!(
                    "[Matrix/AC9] {prefix} SC-12: wide left panel missing read-only 変換中の設定"
                ));
            }
        } else {
            if click_control_real_pointer(
                &mut h,
                Role::Button,
                "設定を見る",
                &format!("{prefix} SC-12/narrow-settings-open"),
                &mut bad,
            ) {
                settle_steps(&mut h, 4);
                audit_frame(
                    &mut h,
                    &format!("{prefix} SC-12/D1-Running-narrow-drawer"),
                    base_flags,
                    &mut bad,
                );
                if frame_contains_visible_text(&h, "変換中の設定") {
                    cov.record_substate(vp, th, RequiredSubstate::Sc12ReadOnlySettingsSummary);
                } else {
                    bad.push(format!(
                        "[Matrix/AC9] {prefix} SC-12: narrow 設定を見る drawer missing 変換中の設定"
                    ));
                }
                h.state_mut().view.convert_narrow_settings_open = false;
                settle_steps(&mut h, 2);
            }
        }

        // SC-12 D1: Single-format Stopping
        h.state_mut().session.apply(Command::Stop);
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-12/D1-Stopping-single"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_substate(vp, th, RequiredSubstate::Sc12SingleFormatStopping);
        cov.record_cell(vp, th, ScreenId::Sc12, DataProfile::D1);

        // SC-13 D1: Single-format Done + Row ⋯ menu
        for (idx, eid) in single_job_ids.iter().enumerate() {
            let out_path = PathBuf::from(format!("C:/audio/single_out_{idx}.wav"));
            h.state_mut().session.apply(WorkerEvent::ItemStarted(*eid));
            h.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_report(&out_path.display().to_string(), "wav")),
            ));
        }
        h.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h, 4);
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-13/D1-single-wav-done"),
            single_stamp_flags,
            &mut bad,
        );
        if open_popup_and_audit(
            &mut h,
            Role::Button,
            "01_opening.wav の操作メニュー",
            &format!("{prefix} SC-13/D1"),
            base_flags,
            &mut bad,
        ) {
            cov.record_substate(vp, th, RequiredSubstate::Sc13SingleFormatDoneAndRowMenu);
            cov.record_cell(vp, th, ScreenId::Sc13, DataProfile::D1);
        }

        // --- Part 2: 4-FORMAT (D3/D4/D7) SC-12, SC-13 (with input tag read failure sub-row), SC-04 locked, SM-14, SC-14 ---
        let mut h = build_app(vp, th);
        for f in MATRIX_FORMATS {
            h.state_mut().settings.formats = h.state().settings.formats.with(f);
        }
        queue_tracks(&mut h, &sample_tracks);
        let four_ids = h.state().session.track_ids();
        // Track 0 keeps an input tag read failure notice through conversion (§2.4 SC-13: 入力タグ読取失敗サブ行)
        h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![(
            four_ids[0],
            Err(real_metadata_read_error_text()),
        )]));
        settle(&mut h);

        let four_stamp_flags = AuditFlags {
            expected_stamps: ALL_FOUR_STAMPS,
            ..base_flags
        };
        let job_ids = start_running(&mut h);
        assert_eq!(job_ids.len(), 12, "4 formats must produce 4 jobs per track");
        h.state_mut()
            .session
            .apply(WorkerEvent::ItemStarted(job_ids[0]));
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-12/Running-4fmt"),
            four_stamp_flags,
            &mut bad,
        );
        cov.record_substate(vp, th, RequiredSubstate::Sc12FourFormatRunning);

        // SC-04 D7 & SC-12 D7: Running drop hover & rejection
        h.input_mut().hovered_files.push(egui::HoveredFile {
            path: Some(PathBuf::from("C:/audio/99.wav")),
            mime: String::new(),
        });
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-04/D7 running-hover"),
            four_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc12, DataProfile::D7);
        h.input_mut().hovered_files.clear();

        // SM-14 D7: Convert Running viewed from Tag Edit
        switch_to_metadata(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-14/D7 convert-running"),
            base_flags,
            &mut bad,
        );
        h.get_by_role_and_label(Role::Tab, "変換").click();
        settle_steps(&mut h, 2);

        // SC-12 D3: 4-format Stopping
        h.state_mut().session.apply(Command::Stop);
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-12/Stopping-4fmt"),
            four_stamp_flags,
            &mut bad,
        );
        cov.record_substate(vp, th, RequiredSubstate::Sc12FourFormatStopping);
        cov.record_cell(vp, th, ScreenId::Sc12, DataProfile::D3);

        // SC-13 D3+D4: 4 formats Done / Failed / Mixed using REAL AppError reasons + input read failure sub-row
        let exts = ["wav", "mp3", "ogg", "flac"];
        for (idx, eid) in job_ids.iter().enumerate() {
            let ext = exts[idx % 4];
            let out_path = PathBuf::from(format!("C:/audio/out_{idx}.{ext}"));
            h.state_mut().session.apply(WorkerEvent::ItemStarted(*eid));
            let res = if idx < 4 || (idx >= 8 && idx % 2 == 0) {
                Ok(make_report(&out_path.display().to_string(), ext))
            } else if idx % 2 == 0 {
                Err(real_output_conflict_error(out_path))
            } else {
                Err(real_invalid_wav_error())
            };
            h.state_mut()
                .session
                .apply(WorkerEvent::ItemFinished(*eid, res));
        }
        h.state_mut().session.apply(WorkerEvent::RunEnded);
        // Let the slow progress-line easing settle before running the default max_steps = 4 check.
        settle_steps(&mut h, 4);
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-13/D3+D4-4fmt-done-failed-mixed"),
            four_stamp_flags,
            &mut bad,
        );
        if frame_contains_visible_text(&h, "入力タグを読めませんでした") {
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sc13FourFormatDoneFailedMixedAndInputReadFail,
            );
            cov.record_cell(vp, th, ScreenId::Sc13, DataProfile::D3);
            cov.record_cell(vp, th, ScreenId::Sc13, DataProfile::D4);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-13/D4: input metadata read failure sub-row not visible"
            ));
        }
        open_popup_and_audit(
            &mut h,
            Role::Button,
            "01_opening.wav の操作メニュー",
            &format!("{prefix} SC-13/D3"),
            base_flags,
            &mut bad,
        );

        // SM-14 D7: Convert Finished viewed from Tag Edit
        switch_to_metadata(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-14/D7 convert-done"),
            base_flags,
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm14, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm14, DataProfile::D7);

        // SC-14 D7: Tag Edit Saving viewed from Convert
        h.state_mut().metadata.phase = MetadataPhase::Saving {
            done: 3,
            total: 12,
            stop_requested: false,
        };
        h.get_by_role_and_label(Role::Tab, "変換").click();
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-14/D7 tag-saving"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc14, DataProfile::D7);
    }

    // ------------------------------------------------------------------------
    // Harness D: Tag Edit Empty, Drag Hover, Loaded, Filter, All 7 Statuses
    // (SM-01, SM-02, SM-03, SM-04, SM-05)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);
        switch_to_metadata(&mut h);

        // SM-01 D1: Tag Edit empty + permanent Direct Edit Mode band + 「フォルダーを追加…」 menu
        audit_frame(&mut h, &format!("{prefix} SM-01/D1"), base_flags, &mut bad);
        record_sm_direct_band(&h, ScreenId::Sm01, &mut sm_direct_band_ok);
        if open_popup_and_audit(
            &mut h,
            Role::Button,
            "フォルダーを追加…",
            &format!("{prefix} SM-01/D1"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sm01, DataProfile::D1);
        }

        // SM-02 D7: Tag Edit empty + drag hover (checks R4 788×608 4px grid on V6!)
        let hovered = egui::HoveredFile {
            path: Some(PathBuf::from("C:/audio/01.wav")),
            mime: String::new(),
        };
        h.input_mut().hovered_files.push(hovered.clone());
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-02/D7 empty-hover"),
            base_flags,
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm02, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm02, DataProfile::D7);
        h.input_mut().hovered_files.clear();
        settle(&mut h);

        // SM-03 D1 & SM-05 D1+D4: All 7 status words with real AppError::StaleFile / FileLocked
        let formats = [
            AudioFormat::Wav,
            AudioFormat::Mp3,
            AudioFormat::Flac,
            AudioFormat::Ogg,
            AudioFormat::Wav,
            AudioFormat::Mp3,
            AudioFormat::Flac,
        ];
        let snaps: Vec<FileMetadataSnapshot> = formats
            .iter()
            .enumerate()
            .map(|(i, &fmt)| {
                let mut snap = make_snapshot(
                    PathBuf::from(format!("C:/music/0{}_song.{}", i + 1, fmt.extension())),
                    fmt,
                    Some("Song"),
                    Some("Nayu"),
                    None,
                );
                match i {
                    0 => snap
                        .diagnostics
                        .wav_sync_mismatches
                        .push("title".to_owned()),
                    1 => snap.diagnostics.c2pa_locations.push("id3:GEOB".to_owned()),
                    _ => {}
                }
                snap
            })
            .collect();
        let ids = seed_metadata(&mut h, snaps);
        h.state_mut().metadata.selection.clear();
        let four_stamp_flags = AuditFlags {
            expected_stamps: ALL_FOUR_STAMPS,
            ..base_flags
        };
        audit_frame(
            &mut h,
            &format!("{prefix} SM-03/D1"),
            four_stamp_flags,
            &mut bad,
        );

        // SM-03 D1 filter bar open + 形式で絞り込む ComboBox
        h.state_mut().view.table.filter_open = true;
        settle(&mut h);
        if open_popup_and_audit(
            &mut h,
            Role::ComboBox,
            "形式で絞り込む",
            &format!("{prefix} SM-03/D1-filter"),
            base_flags,
            &mut bad,
        ) {
            record_sm_direct_band(&h, ScreenId::Sm03, &mut sm_direct_band_ok);
            cov.record_cell(vp, th, ScreenId::Sm03, DataProfile::D1);
        }
        h.state_mut().view.table.filter_open = false;
        settle(&mut h);

        // SM-04 D7: Loaded Tag Edit + drag hover
        h.input_mut().hovered_files.push(hovered);
        settle_steps(&mut h, 2);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-04/D7 loaded-hover"),
            four_stamp_flags,
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm04, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm04, DataProfile::D7);
        h.input_mut().hovered_files.clear();
        settle(&mut h);

        // SM-05 D1+D4: Set all 7 status words + scroll top & verified bottom
        {
            let app = h.state_mut();
            app.metadata.selection.clear();
            app.apply_metadata(MetadataCommand::ToggleSelect(ids[2]));
            app.apply_metadata(MetadataCommand::ApplyPatchToSelection {
                patch: Box::new(TagPatch {
                    album: FieldPatch::Set("Winter EP".to_owned()),
                    ..TagPatch::default()
                }),
                description: "matrix".to_owned(),
                coalesce_key: None,
            });
            let p5 = app.metadata.items[5].path.clone();
            let p6 = app.metadata.items[6].path.clone();
            app.metadata.items[3].status = MetadataEntryStatus::Saving;
            app.metadata.items[4].status = MetadataEntryStatus::Saved;
            app.metadata.items[5].status = MetadataEntryStatus::Failed(real_stale_error(p5));
            app.metadata.items[6].status = MetadataEntryStatus::Failed(real_locked_error(p6));
            app.metadata.selection.clear();
        }
        settle(&mut h);
        const ALL_7_STATUS_WORDS: [&str; 7] = [
            "WAV 不整合",
            "C2PA",
            "変更 1",
            "保存中…",
            "保存済み",
            "外部で更新",
            "失敗",
        ];
        let mut seen_status_words: BTreeSet<&str> = BTreeSet::new();
        for w in ALL_7_STATUS_WORDS {
            if frame_contains_visible_text(&h, w) {
                seen_status_words.insert(w);
            }
        }
        let sheet_pt = h
            .query_by_label("01_song.wav の状態: WAV 不整合")
            .map(|n| n.rect().center())
            .unwrap_or_else(|| h.ctx.content_rect().center());
        // At [top], all 4 formats (rows 0..3: WAV, MP3, FLAC, OGG) are audited.
        // At [bottom] on V4 (373 pt height with permanent 32 pt Direct Edit Mode band),
        // rows 4..6 (WAV, MP3+error, FLAC+error) fill the table while row 3 (OGG) scrolls
        // above the clip edge; audit every visible format stamp strictly at both ends.
        audit_frame(
            &mut h,
            &format!("{prefix} SM-05/D4 [top]"),
            four_stamp_flags,
            &mut bad,
        );
        let bottom_flags = if h.ctx.content_rect().height() <= 400.0 {
            AuditFlags {
                expected_stamps: &["WAV", "MP3", "FLAC"],
                ..base_flags
            }
        } else {
            four_stamp_flags
        };
        let sm05_mid = target_vertical_scrollbar_and_handle(&h, sheet_pt)
            .map(|(bar, _)| pos2((bar.left() - 24.0).max(4.0), bar.center().y))
            .unwrap_or(sheet_pt);
        let sm05_bottom = scroll_to_bottom(&mut h, sm05_mid, 4000.0);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-05/D4 [bottom]"),
            bottom_flags,
            &mut bad,
        );
        verify_scroll_reached_bottom(
            &h,
            &format!("{prefix} SM-05/D4 [bottom]"),
            sm05_bottom,
            Some("07_song.flac"),
            &mut bad,
        );
        for w in ALL_7_STATUS_WORDS {
            if frame_contains_visible_text(&h, w) {
                seen_status_words.insert(w);
            }
        }
        if seen_status_words.len() == ALL_7_STATUS_WORDS.len() {
            record_sm_direct_band(&h, ScreenId::Sm05, &mut sm_direct_band_ok);
            cov.record_substate(vp, th, RequiredSubstate::Sm05All7StatusWords);
            cov.record_cell(vp, th, ScreenId::Sm05, DataProfile::D1);
            cov.record_cell(vp, th, ScreenId::Sm05, DataProfile::D4);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SM-05/D4: only {}/7 status words seen: {:?}",
                seen_status_words.len(),
                seen_status_words
            ));
        }
    }

    // ------------------------------------------------------------------------
    // Harness E: Tag Edit Inspector, Artwork, Inline Edit, Tools, History, Notices, Confirm, Busy Phases
    // (SM-06, SM-07, SM-08, SM-09, SM-10, SM-11, SM-12, SM-13)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);
        switch_to_metadata(&mut h);

        let rename_dir = tempfile::tempdir().expect("tempdir for SM-09 TagToFilename");
        let mut snap1 = make_snapshot(
            long_path_200(LONG_FILENAME_120),
            AudioFormat::Wav,
            Some("Opening"),
            Some("Nayu"),
            None,
        );
        snap1.diagnostics.c2pa_locations = vec!["riff:C2PA".to_owned(), "id3:GEOB".to_owned()];
        snap1.diagnostics.wav_sync_mismatches = vec!["title".to_owned(), "artist".to_owned()];
        snap1.diagnostics.warnings =
            vec!["ID3v2.2 tag detected; saving will upgrade it to ID3v2.4/v2.3".to_owned()];
        snap1
            .metadata
            .custom
            .insert(LONG_TAG_KEY.to_owned(), vec![LONG_TAG_VALUE.to_owned()]);

        let snap2 = make_snapshot(
            rename_dir.path().join("02_ending.mp3"),
            AudioFormat::Mp3,
            Some("Ending"),
            Some("Other"),
            Some("Album B"),
        );
        let snaps_for_confirm = vec![snap1.clone(), snap2.clone()];
        let ids = seed_metadata(&mut h, vec![snap1, snap2]);
        let first = ids[0];

        // SM-06 D1 + D2 + D4: Selected + advanced + custom + 120-char diagnostics + menus + scroll sweep
        h.state_mut().metadata.selection.clear();
        h.state_mut()
            .apply_metadata(MetadataCommand::ToggleSelect(first));
        if vp.is_narrow() {
            h.state_mut().view.metadata_inspector_open = true;
        }
        settle(&mut h);
        audit_frame(&mut h, &format!("{prefix} SM-06/D1"), base_flags, &mut bad);
        record_sm_direct_band(&h, ScreenId::Sm06, &mut sm_direct_band_ok);
        open_popup_and_audit(
            &mut h,
            Role::Button,
            "タイトル の操作",
            &format!("{prefix} SM-06/D1"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sm06, DataProfile::D1);

        h.state_mut().view.inspector.advanced_open = true;
        h.state_mut().view.inspector.custom_open = true;
        h.state_mut().view.inspector.diagnostics_open = true;
        settle(&mut h);
        let screen = h.ctx.content_rect();
        let insp_pt = pos2(screen.right() - 120.0, screen.center().y);
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SM-06/D2+D4-diag120"),
            insp_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        open_popup_and_audit(
            &mut h,
            Role::Button,
            &format!("{LONG_TAG_KEY} の操作"),
            &format!("{prefix} SM-06/D2"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sm06, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sm06, DataProfile::D4);

        // SM-06 D7: multi-select mixed values
        h.state_mut().view.inspector.advanced_open = false;
        h.state_mut().view.inspector.custom_open = false;
        h.state_mut().view.inspector.diagnostics_open = false;
        h.state_mut()
            .apply_metadata(MetadataCommand::ToggleSelect(ids[1]));
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-06/D7 mixed"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sm06, DataProfile::D7);

        // SM-07 D1+D4: Artwork strip, menu, C2PA optimize (+ ComboBoxes), extract
        {
            let pic = make_c2pa_picture();
            let app = h.state_mut();
            app.metadata.selection.clear();
            app.apply_metadata(MetadataCommand::ToggleSelect(first));
            app.metadata.items[0].snapshot.metadata.pictures = vec![pic.clone()];
            app.metadata.items[0].draft.pictures = vec![pic];
            app.view.inspector.show_picture_strip = true;
        }
        settle(&mut h);
        open_popup_and_audit(
            &mut h,
            Role::ComboBox,
            "種類",
            &format!("{prefix} SM-07/D1"),
            base_flags,
            &mut bad,
        );
        open_popup_and_audit(
            &mut h,
            Role::Button,
            "ジャケットの操作",
            &format!("{prefix} SM-07/D1"),
            base_flags,
            &mut bad,
        );
        h.state_mut().view.inspector.optimize_open = true;
        h.step();
        wait_metadata_worker_idle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-07/D4-opt-c2pa"),
            base_flags,
            &mut bad,
        );
        for combo in ["出力形式", "正方形"] {
            open_popup_and_audit(
                &mut h,
                Role::ComboBox,
                combo,
                &format!("{prefix} SM-07/D4-opt"),
                base_flags,
                &mut bad,
            );
        }
        cov.record_cell(vp, th, ScreenId::Sm07, DataProfile::D4);
        h.state_mut().view.inspector.optimize_open = false;
        h.state_mut().view.inspector.extract_open = true;
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-07/D1-extract"),
            base_flags,
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm07, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm07, DataProfile::D1);
        h.state_mut().view.inspector.extract_open = false;
        h.state_mut().view.inspector.show_picture_strip = false;
        h.state_mut().view.metadata_inspector_open = false;
        settle(&mut h);

        // SM-08 D1+D2: Inline edit (F2), row ⋯ menu, tool menu
        let row_menu_lbl = format!("{LONG_FILENAME_120} の操作メニュー");
        if open_popup_and_audit(
            &mut h,
            Role::Button,
            &row_menu_lbl,
            &format!("{prefix} SM-08/D2"),
            base_flags,
            &mut bad,
        ) {
            cov.record_cell(vp, th, ScreenId::Sm08, DataProfile::D2);
        }
        let tmenu = tool_menu_label(&h);
        open_popup_and_audit(
            &mut h,
            Role::Button,
            tmenu,
            &format!("{prefix} SM-08/D1"),
            base_flags,
            &mut bad,
        );
        h.key_press(Key::F2);
        h.run();
        if h.state().view.table.inline_edit.is_some() {
            record_sm_direct_band(&h, ScreenId::Sm08, &mut sm_direct_band_ok);
            cov.record_substate(vp, th, RequiredSubstate::Sm08InlineEditActive);
            cov.record_cell(vp, th, ScreenId::Sm08, DataProfile::D1);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SM-08/D1: pressing F2 did not open Tag Edit inline editor"
            ));
        }
        audit_frame(
            &mut h,
            &format!("{prefix} SM-08/D1-inline"),
            base_flags,
            &mut bad,
        );
        h.key_press(Key::Escape);
        h.run();

        // SM-09 D1/D2/D7: All 6 Tag Edit batch tools + ComboBoxes + UNCONDITIONAL narrow exposed preview (H7)
        h.state_mut().metadata.selection.clear();
        let tool_flags = AuditFlags {
            check_tool_apply: true,
            ..base_flags
        };
        for kind in MATRIX_TOOLS {
            {
                let tools = &mut h.state_mut().view.tools;
                tools.active_tool = Some(kind);
                match kind {
                    ToolKind::TextList => {
                        tools.textlist_text = format!("Dawn\n{LONG_VALUE_120}");
                    }
                    ToolKind::FilenameToTag => {
                        tools.fn2tag_pattern = "%track% - %title%".to_owned();
                    }
                    ToolKind::TagToFilename => {
                        tools.tag2fn_pattern = "%title%".to_owned();
                    }
                    _ => {}
                }
            }
            settle(&mut h);
            audit_frame(
                &mut h,
                &format!("{prefix} SM-09/{kind:?}"),
                tool_flags,
                &mut bad,
            );
            cov.record_substate(vp, th, RequiredSubstate::Sm09Tool(tool_tag(kind)));

            if vp.is_narrow() {
                match open_overlay_layers(&h)
                    .into_iter()
                    .find(|(l, _)| l.id == egui::Id::unique("metadata-narrow-inspector-overlay"))
                {
                    None => {
                        bad.push(format!(
                            "[C7/H7] {prefix} SM-09/{kind:?}: expected metadata-narrow-inspector-overlay on narrow viewport"
                        ));
                    }
                    Some((_, ov_rect)) => {
                        let bar_top = h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
                        let exposed =
                            visible_painted_texts_in_exposed_region(&h, ov_rect.left(), bar_top);
                        let col_hidden = |sort_btn_label: &str| {
                            h.query_all_by_role(Role::Button)
                                .find(|n| {
                                    let ak = n.accesskit_node();
                                    !ak.is_hidden()
                                        && ak.has_bounds()
                                        && ak.label().as_deref() == Some(sort_btn_label)
                                })
                                .is_none_or(|n| n.rect().right() > ov_rect.left() + 0.5)
                        };
                        if kind == ToolKind::TextList {
                            let mut preview_ok = true;
                            if col_hidden("タイトルで並び替え") {
                                for hdr in ["項目", "変更前", "変更後"] {
                                    if !exposed.iter().any(|(t, _, elided)| t == hdr && !elided) {
                                        bad.push(format!(
                                            "[C7/H7] {prefix} SM-09/TextList: exposed heading {hdr:?} missing or elided left of drawer ({:.1})",
                                            ov_rect.left()
                                        ));
                                        preview_ok = false;
                                    }
                                }
                            } else if !exposed.iter().any(|(t, _, _)| t == "Dawn") {
                                bad.push(format!(
                                    "[C7/H7] {prefix} SM-09/TextList: direct proposed title \"Dawn\" missing in exposed region left of drawer ({:.1})",
                                    ov_rect.left()
                                ));
                                preview_ok = false;
                            }
                            if preview_ok {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sm09NarrowTextListPreview,
                                );
                            }
                        } else if kind == ToolKind::FilenameToTag {
                            if exposed
                                .iter()
                                .any(|(t, _, _)| t == "ファイル名が書式に合いません")
                            {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sm09NarrowFilenameToTagSkipReason,
                                );
                            } else {
                                bad.push(format!(
                                    "[C7/H7] {prefix} SM-09/FilenameToTag: skip reason not painted in exposed area left of {:.1}",
                                    ov_rect.left()
                                ));
                            }
                        } else if kind == ToolKind::TagToFilename {
                            let mut preview_ok = true;
                            if col_hidden("ファイル名で並び替え") {
                                for hdr in ["項目", "変更前", "変更後"] {
                                    if !exposed.iter().any(|(t, _, elided)| t == hdr && !elided) {
                                        bad.push(format!(
                                            "[C7/H7] {prefix} SM-09/TagToFilename: exposed heading {hdr:?} missing or elided left of drawer ({:.1})",
                                            ov_rect.left()
                                        ));
                                        preview_ok = false;
                                    }
                                }
                                if !exposed.iter().any(|(t, _, _)| t.contains("Ending.mp3")) {
                                    bad.push(format!(
                                        "[C7/H7] {prefix} SM-09/TagToFilename: proposed rename \"Ending.mp3\" missing left of drawer ({:.1})",
                                        ov_rect.left()
                                    ));
                                    preview_ok = false;
                                }
                            } else if !exposed.iter().any(|(t, _, _)| t.contains("Ending.mp3")) {
                                bad.push(format!(
                                    "[C7/H7] {prefix} SM-09/TagToFilename: direct proposed rename \"Ending.mp3\" missing left of drawer ({:.1})",
                                    ov_rect.left()
                                ));
                                preview_ok = false;
                            }
                            if preview_ok {
                                cov.record_substate(
                                    vp,
                                    th,
                                    RequiredSubstate::Sm09NarrowTagToFilenamePreview,
                                );
                            }
                        }
                    }
                }
            }
            let combo = match kind {
                ToolKind::TagToTag => Some("変更する項目"),
                ToolKind::TagToFilename => Some("名前が重なったとき"),
                ToolKind::ReplaceClean => Some("置換の対象"),
                _ => None,
            };
            if let Some(combo_lbl) = combo {
                open_popup_and_audit(
                    &mut h,
                    Role::ComboBox,
                    combo_lbl,
                    &format!("{prefix} SM-09/{kind:?}"),
                    base_flags,
                    &mut bad,
                );
            }
        }
        record_sm_direct_band(&h, ScreenId::Sm09, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm09, DataProfile::D1);
        cov.record_cell(vp, th, ScreenId::Sm09, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sm09, DataProfile::D7);
        h.state_mut().view.tools.active_tool = None;
        settle(&mut h);

        // SM-10 D1+D2: Save history panel (empty + long summary entries)
        h.state_mut().view.tools.history_open = true;
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-10/D1-empty"),
            base_flags,
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm10, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm10, DataProfile::D1);
        h.state_mut().metadata.history = vec![
            UndoBatchSummary {
                batch_id: "b2".to_owned(),
                created_at_unix_ms: 1_785_000_000_000,
                summary: format!("メタデータ直接編集: {LONG_VALUE_120}"),
                file_count: 12,
                undoable: true,
                undone: false,
            },
            UndoBatchSummary {
                batch_id: "b1".to_owned(),
                created_at_unix_ms: 1_784_000_000_000,
                summary: "メタデータ直接編集（2 ファイル）".to_owned(),
                file_count: 2,
                undoable: false,
                undone: true,
            },
        ];
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-10/D2-populated"),
            base_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sm10, DataProfile::D2);
        h.state_mut().view.tools.history_open = false;
        settle(&mut h);

        // SM-11 D2+D5: Dense 200-char last_error + real AppError issues + filter bar open
        {
            let locked_path = long_path_200("locked_track.flac");
            let locked_err = real_locked_error(locked_path);
            let app = h.state_mut();
            app.metadata.last_error = Some(long_folder_error_200());
            app.metadata.issues = vec![InputIssue {
                name: "locked_track.flac".to_owned(),
                error: locked_err,
            }];
            app.view.table.filter_open = true;
        }
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-11/D2+D5"),
            AuditFlags {
                check_sheet_visible: true,
                ..base_flags
            },
            &mut bad,
        );
        record_sm_direct_band(&h, ScreenId::Sm11, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm11, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sm11, DataProfile::D5);
        h.state_mut().metadata.last_error = None;
        h.state_mut().metadata.issues.clear();
        h.state_mut().view.table.filter_open = false;
        settle(&mut h);

        // SM-12 D1+D2+D4: Save Confirmation + 120-char common changes + C2PA + Save Options + all 4 ComboBoxes
        let plan = make_save_plan_from_snaps(&snaps_for_confirm, LONG_VALUE_120, true, 1);
        h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-12/D2+D4"),
            base_flags,
            &mut bad,
        );
        h.state_mut().view.tools.save_options_open = true;
        settle(&mut h);
        let c_pt = h.ctx.content_rect().center();
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SM-12/D4-opts"),
            c_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        wheel_vertical(&mut h, c_pt, 5000.0);
        let mut save_combos_opened = 0usize;
        for combo in ["フルバックアップ (.bak)", "WAV 方式", "ID3v2", "MP3 ID3v1"] {
            if open_popup_and_audit(
                &mut h,
                Role::ComboBox,
                combo,
                &format!("{prefix} SM-12/D4-opts"),
                base_flags,
                &mut bad,
            ) {
                save_combos_opened += 1;
            }
        }
        if save_combos_opened == 4 {
            cov.record_substate(vp, th, RequiredSubstate::Sm12SaveOptions4ComboBoxes);
        }
        record_sm_direct_band(&h, ScreenId::Sm12, &mut sm_direct_band_ok);
        cov.record_cell(vp, th, ScreenId::Sm12, DataProfile::D1);
        cov.record_cell(vp, th, ScreenId::Sm12, DataProfile::D2);
        cov.record_cell(vp, th, ScreenId::Sm12, DataProfile::D4);
        h.state_mut().view.tools.save_options_open = false;

        // SM-13 D1+D7: All 6 busy MetadataPhase variants
        let busy_phases: [(&str, MetadataPhase); 6] = [
            ("Scanning", MetadataPhase::Scanning { done: 4, total: 12 }),
            ("PlanningSave", MetadataPhase::PlanningSave),
            (
                "Saving",
                MetadataPhase::Saving {
                    done: 3,
                    total: 12,
                    stop_requested: false,
                },
            ),
            (
                "Undoing",
                MetadataPhase::Undoing {
                    batch_id: "b2".to_owned(),
                },
            ),
            ("PreparingArtwork", MetadataPhase::PreparingArtwork),
            ("ExtractingArtwork", MetadataPhase::ExtractingArtwork),
        ];
        let mut all_sm13_phases_have_band = true;
        for (phase_name, phase) in busy_phases {
            h.state_mut().metadata.phase = phase;
            settle_steps(&mut h, 2);
            audit_frame(
                &mut h,
                &format!("{prefix} SM-13/{phase_name}"),
                base_flags,
                &mut bad,
            );
            if !frame_contains_visible_text(&h, "直接編集モード") {
                all_sm13_phases_have_band = false;
            }
        }
        if all_sm13_phases_have_band {
            sm_direct_band_ok.insert(ScreenId::Sm13);
        }
        cov.record_substate(vp, th, RequiredSubstate::Sm13All6BusyPhases);
        cov.record_cell(vp, th, ScreenId::Sm13, DataProfile::D1);
        cov.record_cell(vp, th, ScreenId::Sm13, DataProfile::D7);
        const ALL_SM_SCREENS: [ScreenId; 14] = [
            ScreenId::Sm01,
            ScreenId::Sm02,
            ScreenId::Sm03,
            ScreenId::Sm04,
            ScreenId::Sm05,
            ScreenId::Sm06,
            ScreenId::Sm07,
            ScreenId::Sm08,
            ScreenId::Sm09,
            ScreenId::Sm10,
            ScreenId::Sm11,
            ScreenId::Sm12,
            ScreenId::Sm13,
            ScreenId::Sm14,
        ];
        let missing_sm: Vec<ScreenId> = ALL_SM_SCREENS
            .iter()
            .copied()
            .filter(|s| !sm_direct_band_ok.contains(s))
            .collect();
        if missing_sm.is_empty() {
            cov.record_substate(vp, th, RequiredSubstate::Sm01To14PermanentDirectEditBand);
        } else {
            bad.push(format!(
                "[Matrix/AC8b] {prefix}: permanent 直接編集モード band missing in SM screens: {missing_sm:?}"
            ));
        }
        h.state_mut().metadata.phase = MetadataPhase::Idle;
    }

    // ------------------------------------------------------------------------
    // Harness F: Matrix v2.0 D8 Realistic Flow, SC-15 (Narrow Settings Drawer),
    // SC-11/D8 (Unedited Optional Confirm), SC-13/D8 (0-Click Silence Feedback +
    // Completion Detail Drawer), and SC-16 (Custom Output Dir + Retry + Requeue)
    // ------------------------------------------------------------------------
    {
        let mut h = build_app(vp, th);
        queue_d8_tracks(&mut h);
        let single_stamp_flags = AuditFlags {
            expected_stamps: SINGLE_WAV_STAMP,
            ..base_flags
        };
        let long_dir = PathBuf::from(format!(
            r"C:\Music\Archive\{}\Exports_D2_200",
            "VeryLongOutputFolderSegment_".repeat(6)
        ));
        let short_dir = PathBuf::from(r"D:\Exports\WinterEP");

        // 1. SC-03/D8: Untagged realistic 2-pane ConvertFocus (0 tag inputs, 0 tag columns, A22)
        audit_frame(
            &mut h,
            &format!("{prefix} SC-03/D8"),
            single_stamp_flags,
            &mut bad,
        );
        let zero_tag_inputs = h
            .query_all_by_role(Role::TextInput)
            .filter(|n| !n.accesskit_node().is_hidden())
            .count()
            == 0;
        let zero_tag_cols = ["タイトル列", "アーティスト列", "アルバム列", "ジャケット列"]
            .iter()
            .all(|col| h.query_by_role_and_label(Role::ColumnHeader, col).is_none());
        let no_empty_title = !frame_contains_visible_text(&h, "タイトルが空です");
        if zero_tag_inputs && zero_tag_cols && no_empty_title {
            cov.record_substate(vp, th, RequiredSubstate::Sc03D8UntaggedTwoPaneNoTags);
            cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D8);
        } else {
            bad.push(format!(
                "[Matrix/A22] {prefix} SC-03/D8: tag leakage detected (zero_inputs={zero_tag_inputs}, zero_cols={zero_tag_cols}, no_empty_title={no_empty_title})"
            ));
        }

        // 2. SC-15 (Narrow-only < 900 pt): Full conversion settings foreground drawer across D1/D8/D2/D3
        if vp.is_narrow()
            && click_control_real_pointer(
                &mut h,
                Role::Button,
                "無音・詳細を設定…",
                &format!("{prefix} SC-15/D8-open"),
                &mut bad,
            )
        {
            settle_steps(&mut h, 6);
            let drawer_pt = h
                .query_by_role_and_label(Role::Button, "変換設定を閉じる")
                .map(|n| pos2((n.rect().left() - 60.0).max(4.0), n.rect().bottom() + 60.0))
                .unwrap_or_else(|| {
                    pos2(
                        h.ctx.content_rect().right() - 120.0,
                        h.ctx.content_rect().center().y,
                    )
                });
            // Purpose preset switch inside narrow settings drawer (SC-07 substate for narrow)
            if click_control_real_pointer(
                &mut h,
                Role::Button,
                "配信マスター",
                &format!("{prefix} SC-15/preset-master"),
                &mut bad,
            ) {
                settle(&mut h);
                let switched_master = h.state().settings.formats.contains(OutputFormatKind::Mp3)
                    && h.state().settings.formats.contains(OutputFormatKind::Flac);
                let restored_std = click_control_real_pointer(
                    &mut h,
                    Role::Button,
                    "標準 (WAV)",
                    &format!("{prefix} SC-15/preset-std"),
                    &mut bad,
                );
                settle(&mut h);
                if switched_master
                    && restored_std
                    && h.state().settings.formats == FormatSet::only(OutputFormatKind::Wav)
                {
                    cov.record_substate(vp, th, RequiredSubstate::Sc07PurposePresetSwitch);
                } else {
                    bad.push(format!(
                        "[Matrix] {prefix} SC-15: purpose preset switch failed (master={switched_master}, restored={restored_std})"
                    ));
                }
            }
            audit_scroll_sweep(
                &mut h,
                &format!("{prefix} SC-15/D1+D8"),
                drawer_pt,
                false,
                Some("詳細設定…"),
                base_flags,
                &mut bad,
            );
            validate_a19_disabled_buttons(
                &collect_visible_buttons(&h),
                &format!("{prefix} SC-15/D1+D8"),
                &mut bad,
            );
            cov.record_cell(vp, th, ScreenId::Sc15, DataProfile::D1);
            cov.record_cell(vp, th, ScreenId::Sc15, DataProfile::D8);

            // D2: 200-char custom output dir inside SC-15 drawer
            h.state_mut().settings.output_dir = Some(long_dir.clone());
            settle(&mut h);
            wheel_vertical(&mut h, drawer_pt, 5000.0);
            audit_scroll_sweep(
                &mut h,
                &format!("{prefix} SC-15/D2-longdir"),
                drawer_pt,
                false,
                None,
                base_flags,
                &mut bad,
            );
            cov.record_cell(vp, th, ScreenId::Sc15, DataProfile::D2);

            // D3: 4 formats + normalize OFF + 3500 ms silence inside SC-15 drawer
            {
                let s = &mut h.state_mut().settings;
                s.output_dir = None;
                for f in MATRIX_FORMATS {
                    s.formats = s.formats.with(f);
                }
                s.normalize_enabled = false;
                s.head_ms = SilenceMs::new(3500);
                s.tail_ms = SilenceMs::new(3500);
            }
            settle(&mut h);
            wheel_vertical(&mut h, drawer_pt, 5000.0);
            audit_scroll_sweep(
                &mut h,
                &format!("{prefix} SC-15/D3-extreme"),
                drawer_pt,
                false,
                None,
                base_flags,
                &mut bad,
            );
            cov.record_cell(vp, th, ScreenId::Sc15, DataProfile::D3);

            // Navigate from SC-15 bottom to Detail Settings (SC-09) and verify Dialog opens
            let reached_detail = click_control_real_pointer(
                &mut h,
                Role::Button,
                "詳細設定…",
                &format!("{prefix} SC-15/to-detail"),
                &mut bad,
            );
            settle_steps(&mut h, 6);
            if reached_detail
                && h.query_by_role_and_label(Role::Dialog, "詳細設定")
                    .is_some()
            {
                cov.record_substate(vp, th, RequiredSubstate::Sc15NarrowSettingsDrawer);
            } else {
                bad.push(format!(
                    "[Matrix] {prefix} SC-15: clicking 詳細設定… from narrow drawer did not open 詳細設定 dialog"
                ));
            }
            h.state_mut().view.advanced_open = false;
            h.state_mut().view.convert_narrow_settings_open = false;
            h.state_mut().settings = Settings::default();
            settle(&mut h);
        }

        // 3. SC-11/D8: Unedited optional confirmation preview (A22: 0 tag edits/warnings, read-only summary)
        plan_to_ready(&mut h);
        audit_frame(&mut h, &format!("{prefix} SC-11/D8"), base_flags, &mut bad);
        let confirm_zero_inputs = h
            .query_all_by_role(Role::TextInput)
            .filter(|n| !n.accesskit_node().is_hidden())
            .count()
            == 0;
        let confirm_clean = confirm_zero_inputs
            && !frame_contains_visible_text(&h, "この曲だけの変更")
            && !frame_contains_visible_text(&h, "タイトルが空です")
            && frame_contains_visible_text(&h, "final_mix_take3_20261203.nomayeah.wav");
        if confirm_clean {
            cov.record_substate(vp, th, RequiredSubstate::Sc11D8UneditedConfirmNoTagUi);
            cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D8);
        } else {
            bad.push(format!(
                "[Matrix/A22] {prefix} SC-11/D8: unedited confirm failed A22 checks (zero_inputs={confirm_zero_inputs})"
            ));
        }
        h.state_mut().session.apply(Command::CancelPlan);
        settle(&mut h);

        // 4. SC-13/D8: 0-click completion silence feedback (normalized + auto-fade) & completion detail drawer
        h.state_mut().settings.fade_out = Some(FadeOut::default());
        let d8_job_ids = start_running(&mut h);
        for (idx, eid) in d8_job_ids.iter().enumerate() {
            let spec = D8_TRACK_SPECS[idx];
            let out_path = PathBuf::from(spec.path).with_extension("nomayeah.wav");
            h.state_mut().session.apply(WorkerEvent::ItemStarted(*eid));
            h.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_d8_report(spec, &out_path, true, true)),
            ));
        }
        h.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h, 4);
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-13/D8-done-fade"),
            single_stamp_flags,
            &mut bad,
        );
        let saw_done_band =
            frame_contains_visible_text(&h, "4 曲の変換が完了しました（全 4 ファイル）");
        let saw_silence_delta = frame_contains_visible_text(&h, "1400 → 500 ms");
        if saw_done_band && saw_silence_delta {
            cov.record_substate(vp, th, RequiredSubstate::Sc13D8SilenceFeedbackZeroClick);
            cov.record_cell(vp, th, ScreenId::Sc13, DataProfile::D8);
        } else {
            bad.push(format!(
                "[Matrix/A21] {prefix} SC-13/D8: 0-click silence feedback missing (band={saw_done_band}, delta={saw_silence_delta})"
            ));
        }

        // Open Completed Row Detail Drawer (`convert_detail_open`) via REAL pointer click on
        // row 0's filename cell across all 10 viewports × 2 themes (Must-fix 8), then close via
        // REAL pointer click on 「変換結果の詳細を閉じる」.
        let clicked_row0 = click_control_real_pointer(
            &mut h,
            Role::Cell,
            "final_mix_take3_20261203.wav",
            &format!("{prefix} SC-13/D8-click-row0"),
            &mut bad,
        );
        settle_steps(&mut h, 6);
        let detail_pt = h
            .query_by_role_and_label(Role::Button, "変換結果の詳細を閉じる")
            .map(|n| pos2((n.rect().left() - 60.0).max(4.0), n.rect().bottom() + 60.0))
            .unwrap_or_else(|| {
                pos2(
                    h.ctx.content_rect().right() - 120.0,
                    h.ctx.content_rect().center().y,
                )
            });
        let saw_detail_heading =
            h.state().view.convert_detail_open && frame_contains_visible_text(&h, "変換結果の詳細");
        let saw_detail_delta = frame_contains_visible_text(&h, "900 ms 短縮");
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-13/D8-detail-drawer"),
            detail_pt,
            false,
            Some("変換待ちに戻す"),
            base_flags,
            &mut bad,
        );
        validate_a19_disabled_buttons(
            &collect_visible_buttons(&h),
            &format!("{prefix} SC-13/D8-detail-drawer"),
            &mut bad,
        );
        let closed_detail = click_control_real_pointer(
            &mut h,
            Role::Button,
            "変換結果の詳細を閉じる",
            &format!("{prefix} SC-13/D8-close-detail"),
            &mut bad,
        );
        settle(&mut h);
        if clicked_row0
            && saw_detail_heading
            && saw_detail_delta
            && closed_detail
            && !h.state().view.convert_detail_open
        {
            cov.record_substate(vp, th, RequiredSubstate::Sc13CompletionDetailDrawer);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-13/D8 detail drawer real-click failed (clicked={clicked_row0}, heading={saw_detail_heading}, delta={saw_detail_delta}, closed={closed_detail}, still_open={})",
                h.state().view.convert_detail_open
            ));
        }
        h.state_mut().session.apply(Command::ClearSelection);
        settle(&mut h);

        // Also audit SC-13/D8 with normalization OFF across all 10 viewports × 2 themes
        h.state_mut().session.apply(Command::RequeueAllCompleted);
        h.state_mut().settings.normalize_enabled = false;
        h.state_mut().settings.fade_out = None;
        settle(&mut h);
        let normoff_jobs = start_running(&mut h);
        for (idx, eid) in normoff_jobs.iter().enumerate() {
            let spec = D8_TRACK_SPECS[idx];
            let out_path = PathBuf::from(spec.path).with_extension("nomayeah.wav");
            h.state_mut().session.apply(WorkerEvent::ItemStarted(*eid));
            h.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_d8_report(spec, &out_path, false, false)),
            ));
        }
        h.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h, 4);
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-13/D8-normoff"),
            single_stamp_flags,
            &mut bad,
        );
        validate_a19_disabled_buttons(
            &collect_visible_buttons(&h),
            &format!("{prefix} SC-13/D8-normoff"),
            &mut bad,
        );

        // 5. SC-16: Post-completion custom output folder (D1 short & D2 200-char) + partial failure retry (D4)
        //    + single-track & all-track requeue with mixed multi-run silence targets (D8)
        let mut h16 = build_app(vp, th);
        queue_d8_tracks(&mut h16);
        let jobs16 = start_running(&mut h16);
        for (idx, eid) in jobs16.iter().enumerate() {
            let spec = D8_TRACK_SPECS[idx];
            let out_path = PathBuf::from(spec.path).with_extension("nomayeah.wav");
            h16.state_mut()
                .session
                .apply(WorkerEvent::ItemStarted(*eid));
            let res = if idx == 3 {
                Err(real_output_conflict_error(out_path))
            } else {
                Ok(make_d8_report(spec, &out_path, true, false))
            };
            h16.state_mut()
                .session
                .apply(WorkerEvent::ItemFinished(*eid, res));
        }
        h16.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h16, 4);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D4-partial-fail"),
            single_stamp_flags,
            &mut bad,
        );
        validate_a19_disabled_buttons(
            &collect_visible_buttons(&h16),
            &format!("{prefix} SC-16/D4-partial-fail"),
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc16, DataProfile::D4);

        // Switch to short custom output folder and retry the failed track -> all 4 complete
        h16.state_mut().settings.output_dir = Some(short_dir.clone());
        let retry_jobs = start_retry_running(&mut h16);
        for (eid, out_path) in &retry_jobs {
            h16.state_mut()
                .session
                .apply(WorkerEvent::ItemStarted(*eid));
            h16.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_d8_report(D8_TRACK_SPECS[3], out_path, true, false)),
            ));
        }
        h16.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h16, 4);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D1-customdir-retried"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc16, DataProfile::D1);

        // D2: 200-char custom output folder on completed SC-16 screen
        h16.state_mut().settings.output_dir = Some(long_dir);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D2-longdir-postdone"),
            single_stamp_flags,
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc16, DataProfile::D2);

        // D8: Single-track RequeueTrack -> re-convert with different target (250/500 ms) -> mixed targets
        //     -> RequeueAllCompleted back to editable queued state
        h16.state_mut().settings.output_dir = Some(short_dir);
        let ids16 = h16.state().session.track_ids();
        h16.state_mut()
            .session
            .apply(Command::RequeueTrack(ids16[0]));
        h16.state_mut().settings.head_ms = SilenceMs::new(250);
        h16.state_mut().settings.tail_ms = SilenceMs::new(500);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D8-requeue-single"),
            single_stamp_flags,
            &mut bad,
        );
        let requeued_jobs = start_running(&mut h16);
        for eid in &requeued_jobs {
            let out_path =
                PathBuf::from(r"D:\Exports\WinterEP\final_mix_take3_20261203.nomayeah.wav");
            h16.state_mut()
                .session
                .apply(WorkerEvent::ItemStarted(*eid));
            h16.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_d8_report(D8_TRACK_SPECS[0], &out_path, true, false)),
            ));
        }
        h16.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut h16, 4);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D8-multi-run-mixed"),
            single_stamp_flags,
            &mut bad,
        );
        let saw_mixed_targets = frame_contains_visible_text(&h16, "曲ごとの目標値に統一")
            || frame_contains_visible_text(&h16, "曲ごとの目標値");
        h16.state_mut().session.apply(Command::RequeueAllCompleted);
        settle(&mut h16);
        audit_frame(
            &mut h16,
            &format!("{prefix} SC-16/D8-requeue-all"),
            single_stamp_flags,
            &mut bad,
        );
        if saw_mixed_targets && h16.state().session.can_plan() {
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sc16PostDoneCustomDirRetryAndRequeue,
            );
            cov.record_cell(vp, th, ScreenId::Sc16, DataProfile::D8);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-16/D8: post-retry/requeue check failed (mixed_targets={saw_mixed_targets}, can_plan={})",
                h16.state().session.can_plan()
            ));
        }
    }

    // ---- Matrix v2.1 Playback & Silence Preview States (SC-17, SC-18, SC-19, SM-15) ----
    {
        use crate::session::playback::{
            ActivePlayback, ActivePlaybackContext, CompletedOutputTrack, CompletedTiming,
            PlaybackMode, PlaybackStatus, PlaybackTrackKey,
        };

        let pb_flags = AuditFlags {
            check_b3: vp.is_b3_reference(),
            check_tool_apply: false,
            check_sheet_visible: true,
            expected_stamps: &[],
        };

        // SC-17: ConvertFocus + playback dock across D1, D2 (120ch), D3 (4fmt + norm-off A19), D8
        {
            let sample_tracks: Vec<(PathBuf, Option<&str>, Option<&str>)> = (1..=8)
                .map(|i| {
                    (
                        PathBuf::from(format!("C:/Music/Album/{i:02}_summer_breeze_take.wav")),
                        Some("Summer Breeze"),
                        Some("Nayu"),
                    )
                })
                .collect();
            let mut h17 = build_app(vp, th);
            queue_tracks(&mut h17, &sample_tracks);
            seed_matrix_convert_playback(&mut h17, PlaybackMode::AfterVirtual, None);
            settle(&mut h17);

            let tag_d1 = format!("{prefix} SC-17/D1 (AfterVirtual)");
            audit_frame(&mut h17, &tag_d1, pb_flags, &mut bad);
            let expected_h = if vp.logical_size().y <= 420.0 {
                40.0
            } else {
                80.0
            };
            let actual_h = super::playback_bar::dock_height(&h17.ctx, &h17.state().playback);
            if (actual_h - expected_h).abs() > 0.5 {
                bad.push(format!(
                    "[SC-17/DockH] {tag_d1}: expected dock height {expected_h} pt, got {actual_h} pt"
                ));
            }
            let exec_bar_top = h17.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
            let close_rect = h17
                .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                .rect();
            if close_rect.bottom() > exec_bar_top + 1.0 {
                bad.push(format!(
                    "[SC-17/DockClip] {tag_d1}: dock close button bottom ({:.1}) clipped by exec bar ({:.1})",
                    close_rect.bottom(),
                    exec_bar_top
                ));
            }
            if vp.id == "V1" {
                let dock_top = close_rect.top() - theme::SPACE_1;
                let screen = h17.ctx.content_rect();
                let visible_area = Rect::from_min_max(Pos2::ZERO, pos2(screen.right(), dock_top));
                let visible_rows = (1..=8)
                    .filter(|i| {
                        h17.query_by_role_and_label(
                            Role::CheckBox,
                            &format!("{i:02}_summer_breeze_take.wav を選択"),
                        )
                        .is_some_and(|n| visible_area.contains_rect(n.rect()))
                    })
                    .count();
                if visible_rows < 6 {
                    bad.push(format!(
                        "[SC-17/B2] {tag_d1}: V1 must show >= 6 track rows while playing, got {visible_rows}"
                    ));
                }
            }
            if vp.id == "V6" {
                let left_scrollbars = h17
                    .query_all_by_role(Role::ScrollBar)
                    .filter(|n| !n.accesskit_node().is_hidden() && n.rect().right() <= 345.0)
                    .count();
                if left_scrollbars != 0 {
                    bad.push(format!(
                        "[SC-17/V6-Left] {tag_d1}: expected 0 left-panel scrollbars while playing, got {left_scrollbars}"
                    ));
                }
            }

            // Before mode with cut-line markers & TagAdjust wide/narrow play trigger
            seed_matrix_convert_playback(&mut h17, PlaybackMode::Before, None);
            settle(&mut h17);
            audit_frame(
                &mut h17,
                &format!("{prefix} SC-17/D1 (Before)"),
                pb_flags,
                &mut bad,
            );
            h17.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
            let first_id = h17.state().session.files[0].id;
            h17.state_mut().session.selection.select_only(first_id);
            if vp.is_narrow() {
                h17.state_mut().view.convert_narrow_inspector_open = true;
            }
            settle(&mut h17);
            audit_frame(
                &mut h17,
                &format!("{prefix} SC-17/D1 TagAdjust"),
                AuditFlags {
                    check_sheet_visible: !vp.is_narrow(),
                    ..pb_flags
                },
                &mut bad,
            );
            cov.record_cell(vp, th, ScreenId::Sc17, DataProfile::D1);

            // SC-17/D2: 120-char filename truncation inside dock
            h17.state_mut().view.convert_narrow_inspector_open = false;
            h17.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
            h17.state_mut().session.apply(Command::Reset);
            let long_wav = format!("{}.wav", "長い音源ファイル名_2026_final_take_".repeat(3));
            queue_tracks(
                &mut h17,
                &[(
                    PathBuf::from(format!("C:/Music/{long_wav}")),
                    Some(LONG_VALUE_120),
                    Some("Nayu"),
                )],
            );
            seed_matrix_convert_playback(&mut h17, PlaybackMode::AfterVirtual, None);
            settle(&mut h17);
            audit_frame(&mut h17, &format!("{prefix} SC-17/D2"), pb_flags, &mut bad);
            cov.record_cell(vp, th, ScreenId::Sc17, DataProfile::D2);

            // SC-17/D3: 4 formats + auto-fade + normalize-off A19 disabled reason on 変換後
            h17.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
                .with(OutputFormatKind::Mp3)
                .with(OutputFormatKind::Ogg)
                .with(OutputFormatKind::Flac);
            h17.state_mut().settings.fade_out = Some(FadeOut::default());
            h17.state_mut().settings.normalize_enabled = false;
            seed_matrix_convert_playback(&mut h17, PlaybackMode::Before, None);
            settle(&mut h17);
            audit_frame(
                &mut h17,
                &format!("{prefix} SC-17/D3 (NormOff)"),
                pb_flags,
                &mut bad,
            );
            h17.state_mut().settings.normalize_enabled = true;
            seed_matrix_convert_playback(&mut h17, PlaybackMode::AfterVirtual, None);
            settle(&mut h17);
            audit_frame(
                &mut h17,
                &format!("{prefix} SC-17/D3 (4fmt+Fade)"),
                pb_flags,
                &mut bad,
            );
            cov.record_cell(vp, th, ScreenId::Sc17, DataProfile::D3);

            // SC-17/D8: Realistic untagged D8 tracks + wide foreground drawer shrunk dock (H7) + V6 Vol popover (H1)
            h17.state_mut().settings = Settings::default();
            h17.state_mut().settings.fade_out = Some(FadeOut::default());
            queue_d8_tracks(&mut h17);
            seed_matrix_convert_playback(&mut h17, PlaybackMode::AfterVirtual, None);
            settle(&mut h17);
            audit_frame(&mut h17, &format!("{prefix} SC-17/D8"), pb_flags, &mut bad);
            if !vp.is_narrow() {
                h17.state_mut().view.advanced_open = true;
                settle(&mut h17);
                let dtag = format!("{prefix} SC-17/D8+DrawerOpen");
                audit_frame(&mut h17, &dtag, pb_flags, &mut bad);
                let drawer_close = h17
                    .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                    .rect();
                let drawer_left = h17.ctx.content_rect().right() - super::INSPECTOR_WIDTH;
                if drawer_close.right() > drawer_left + 1.0 {
                    bad.push(format!(
                        "[SC-17/H7] {dtag}: dock close button right ({:.1}) extends under foreground drawer ({:.1})",
                        drawer_close.right(),
                        drawer_left
                    ));
                }
                if vp.id == "V6" {
                    open_popup_and_audit(
                        &mut h17,
                        Role::Button,
                        "試聴音量を調整",
                        &format!("{dtag} VolPopover"),
                        pb_flags,
                        &mut bad,
                    );
                }
                cov.record_substate(vp, th, RequiredSubstate::Sc17ForegroundDrawerShrunkDock);
            }
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sc17BeforeCutLinesAndAfterVirtualFade,
            );
            cov.record_cell(vp, th, ScreenId::Sc17, DataProfile::D8);
        }

        // SC-18: Completed 4-format real-output A/B across D3 & D8 + V6 dropdown H1 + wide detail drawer H7
        {
            let seed_sc18_completed = |h: &mut AppHarness<'_>, selected_fmt: OutputFormatKind| {
                h.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
                    .with(OutputFormatKind::Mp3)
                    .with(OutputFormatKind::Ogg)
                    .with(OutputFormatKind::Flac);
                let job_ids = start_running(h);
                for job_id in job_ids {
                    let (fmt, name) = {
                        let f = h
                            .state()
                            .session
                            .files
                            .iter()
                            .find(|f| f.id == job_id)
                            .expect("job entry");
                        (
                            f.output_format.unwrap_or(OutputFormatKind::Wav),
                            f.source.name.clone(),
                        )
                    };
                    let stem = name.trim_end_matches(".wav");
                    let ext = fmt.extension();
                    let out_path =
                        native_test_path(&format!(r"C:\Music\Out\{stem}.nomayeah.{ext}"));
                    let mut r = make_report(&out_path.to_string_lossy(), ext);
                    r.detected_head_silence_ms = Some(1400);
                    r.detected_tail_silence_ms = Some(18_500);
                    r.fade_out_applied = Some(true);
                    h.state_mut()
                        .session
                        .apply(WorkerEvent::ItemFinished(job_id, Ok(r)));
                }
                h.state_mut().session.apply(WorkerEvent::RunEnded);

                let first = &h.state().session.files[0];
                let id = first.source_id;
                let file_name = first.source.name.clone();
                let path = first.source.path.clone().unwrap_or_else(|| {
                    native_test_path(r"C:\Music\Album\01_summer_breeze_take.wav")
                });
                let stem = file_name.trim_end_matches(".wav");
                let outputs: Vec<CompletedOutputTrack> = OutputFormatKind::ALL
                    .into_iter()
                    .map(|fmt| CompletedOutputTrack {
                        format: fmt,
                        path: native_test_path(&format!(
                            r"C:\Music\Out\{stem}.nomayeah.{}",
                            fmt.extension()
                        )),
                    })
                    .collect();
                h.state_mut().playback.active = Some(ActivePlayback {
                    key: PlaybackTrackKey::ConvertTrack(id),
                    file_name,
                    context: ActivePlaybackContext::ConvertCompleted {
                        source_id: id,
                        input_path: path,
                        outputs,
                        selected_format: selected_fmt,
                        normalize: h.state().settings.normalize_config(),
                        timing: Some(CompletedTiming {
                            original_duration_ms: 222_000,
                            resulting_duration_ms: 203_600,
                            detected_head_ms: 1400,
                            detected_tail_ms: 18_500,
                            target_head_ms: 500,
                            target_tail_ms: 1000,
                            fade_out_applied: true,
                            fade_len_ms: 3000,
                        }),
                    },
                    mode: PlaybackMode::AfterOutput(selected_fmt),
                    position_frames: 48_000 * 60,
                    total_frames: 48_000 * 203,
                    sample_rate: 48_000,
                    channels: 2,
                    analysis: None,
                    ended_naturally: false,
                });
                h.state_mut().playback.status = PlaybackStatus::Paused;
            };

            // SC-18/D3
            let mut h18 = build_app(vp, th);
            queue_tracks(
                &mut h18,
                &[
                    (
                        PathBuf::from("C:/Music/Album/01_summer_breeze_take.wav"),
                        Some("Summer Breeze"),
                        Some("Nayu"),
                    ),
                    (
                        PathBuf::from("C:/Music/Album/02_midnight_cafe_final.wav"),
                        Some("Midnight Cafe"),
                        Some("Nayu"),
                    ),
                ],
            );
            seed_sc18_completed(&mut h18, OutputFormatKind::Flac);
            settle(&mut h18);
            let tag_d3 = format!("{prefix} SC-18/D3 (4fmt FLAC)");
            audit_frame(&mut h18, &tag_d3, pb_flags, &mut bad);
            let exec_bar_top = h18.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
            let sc18_close = h18
                .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                .rect();
            if sc18_close.bottom() > exec_bar_top + 1.0 {
                bad.push(format!(
                    "[SC-18/DockClip] {tag_d3}: Convert dock close bottom ({:.1}) clipped by exec bar ({:.1})",
                    sc18_close.bottom(),
                    exec_bar_top
                ));
            }
            if vp.id == "V6" {
                open_popup_and_audit(
                    &mut h18,
                    Role::RadioButton,
                    "変換後（出力ファイル・FLAC）",
                    &format!("{tag_d3} FormatMenu"),
                    pb_flags,
                    &mut bad,
                );
            }
            if !vp.is_narrow() {
                let first_id = h18.state().session.files[0].source_id;
                h18.state_mut().session.selection.select_only(first_id);
                h18.state_mut().view.convert_detail_open = true;
                settle(&mut h18);
                let dtag = format!("{prefix} SC-18/D3+DetailDrawer");
                audit_frame(&mut h18, &dtag, pb_flags, &mut bad);
                let close_r = h18
                    .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                    .rect();
                let drawer_left = h18.ctx.content_rect().right() - super::INSPECTOR_WIDTH;
                if close_r.right() > drawer_left + 1.0 {
                    bad.push(format!(
                        "[SC-18/H7] {dtag}: close button right ({:.1}) extends under detail drawer ({:.1})",
                        close_r.right(),
                        drawer_left
                    ));
                }
            }
            cov.record_cell(vp, th, ScreenId::Sc18, DataProfile::D3);

            // SC-18/D8: Unorganized realistic D8 tracks completed in 4 formats
            let mut h18_d8 = build_app(vp, th);
            queue_d8_tracks(&mut h18_d8);
            seed_sc18_completed(&mut h18_d8, OutputFormatKind::Ogg);
            settle(&mut h18_d8);
            audit_frame(
                &mut h18_d8,
                &format!("{prefix} SC-18/D8"),
                pb_flags,
                &mut bad,
            );
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sc18FourFormatDropdownAndDetailDrawer,
            );
            cov.record_cell(vp, th, ScreenId::Sc18, DataProfile::D8);
        }

        // SC-19: Convert playback error dock (PlaybackNoDevice + PlaybackFileMissing with 変換前を試聴 fallback)
        {
            let mut h19 = build_app(vp, th);
            queue_d8_tracks(&mut h19);
            seed_matrix_convert_playback(
                &mut h19,
                PlaybackMode::Before,
                Some(ProcessingError::from(&AppError::PlaybackNoDevice)),
            );
            settle(&mut h19);
            audit_frame(
                &mut h19,
                &format!("{prefix} SC-19/D4 (NoDevice)"),
                pb_flags,
                &mut bad,
            );

            seed_matrix_convert_playback(
                &mut h19,
                PlaybackMode::AfterOutput(OutputFormatKind::Wav),
                Some(ProcessingError::from(&AppError::PlaybackFileMissing {
                    path: native_test_path(r"C:\Music\Out\final_mix_take3_20261203.nomayeah.wav"),
                    detail: "output file removed".to_owned(),
                })),
            );
            settle(&mut h19);
            let tag_missing = format!("{prefix} SC-19/D4 (FileMissing)");
            audit_frame(&mut h19, &tag_missing, pb_flags, &mut bad);
            let exec_bar_top = h19.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
            let err_close = h19
                .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                .rect();
            if err_close.bottom() > exec_bar_top + 1.0 {
                bad.push(format!(
                    "[SC-19/DockClip] {tag_missing}: error dock close bottom ({:.1}) clipped by exec bar ({:.1})",
                    err_close.bottom(),
                    exec_bar_top
                ));
            }
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sc19DeviceAndMissingFileErrorRecovery,
            );
            cov.record_cell(vp, th, ScreenId::Sc19, DataProfile::D4);
        }

        // SM-15: Tag Edit simple playback across D1 (4 formats + PreviewingSave + Error) & D2 (120-char FLAC)
        {
            let long_tag_name = format!(
                "{}.flac",
                "とても長い楽曲ファイル名_2026_master_take_".repeat(3)
            );
            let mut hm15 = build_app(vp, th);
            switch_to_metadata(&mut hm15);
            let snaps_d1 = vec![
                make_snapshot(
                    native_test_path("C:/Music/01_winter_song.flac"),
                    AudioFormat::Flac,
                    Some("Winter Song"),
                    Some("Nayu"),
                    Some("Winter EP"),
                ),
                make_snapshot(
                    native_test_path("C:/Music/02_night_walk.mp3"),
                    AudioFormat::Mp3,
                    Some("Night Walk"),
                    Some("Nayu"),
                    Some("Winter EP"),
                ),
                make_snapshot(
                    native_test_path("C:/Music/03_forest.ogg"),
                    AudioFormat::Ogg,
                    Some("Forest"),
                    Some("Nayu"),
                    Some("Winter EP"),
                ),
                make_snapshot(
                    native_test_path("C:/Music/04_master.wav"),
                    AudioFormat::Wav,
                    Some("Master"),
                    Some("Nayu"),
                    Some("Winter EP"),
                ),
            ];
            let ids_d1 = seed_metadata(&mut hm15, snaps_d1.clone());
            hm15.state_mut().metadata.selection.select_only(ids_d1[0]);
            seed_matrix_metadata_playback(
                &mut hm15,
                "01_winter_song.flac",
                AudioFormat::Flac,
                None,
            );
            settle(&mut hm15);
            audit_frame(&mut hm15, &format!("{prefix} SM-15/D1"), pb_flags, &mut bad);
            // Tag Edit error dock + PreviewingSave with active dock
            if matches!(vp.id, "V4" | "V6") {
                seed_matrix_metadata_playback(
                    &mut hm15,
                    "02_night_walk.mp3",
                    AudioFormat::Mp3,
                    Some(ProcessingError::from(&AppError::PlaybackFileMissing {
                        path: native_test_path(r"C:\Music\02_night_walk.mp3"),
                        detail: "missing file".to_owned(),
                    })),
                );
                settle(&mut hm15);
                audit_frame(
                    &mut hm15,
                    &format!("{prefix} SM-15/D1 ErrorDock"),
                    pb_flags,
                    &mut bad,
                );
                seed_matrix_metadata_playback(
                    &mut hm15,
                    "02_night_walk.mp3",
                    AudioFormat::Mp3,
                    None,
                );
                let plan = make_save_plan_from_snaps(&snaps_d1[..1], "更新後アルバム", false, 0);
                hm15.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
                settle(&mut hm15);
                audit_frame(
                    &mut hm15,
                    &format!("{prefix} SM-15/D1 PreviewingSave"),
                    AuditFlags {
                        check_sheet_visible: false,
                        ..pb_flags
                    },
                    &mut bad,
                );
                hm15.state_mut().metadata.phase = MetadataPhase::Idle;
            }
            cov.record_cell(vp, th, ScreenId::Sm15, DataProfile::D1);

            // SM-15/D2: 120-char FLAC + 3 px amber rail clearance + V4 40 pt + narrow inspector H7
            let mut hm15_d2 = build_app(vp, th);
            switch_to_metadata(&mut hm15_d2);
            let snaps_d2 = vec![make_snapshot(
                PathBuf::from(format!("C:/Music/{long_tag_name}")),
                AudioFormat::Flac,
                Some(LONG_VALUE_120),
                Some("Artist"),
                Some("Album"),
            )];
            let ids_d2 = seed_metadata(&mut hm15_d2, snaps_d2);
            hm15_d2
                .state_mut()
                .metadata
                .selection
                .select_only(ids_d2[0]);
            seed_matrix_metadata_playback(&mut hm15_d2, &long_tag_name, AudioFormat::Flac, None);
            settle(&mut hm15_d2);

            let tag_d2 = format!("{prefix} SM-15/D2 (FLAC 120ch)");
            audit_frame(&mut hm15_d2, &tag_d2, pb_flags, &mut bad);
            let play_rect = hm15_d2.get_by_role_and_label(Role::Button, "再生").rect();
            if play_rect.left() < 4.0 {
                bad.push(format!(
                    "[SM-15/Rail] {tag_d2}: playback dock Play left ({:.1}) overlaps 3 px amber rail",
                    play_rect.left()
                ));
            }
            let exec_bar_top = hm15_d2.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
            if play_rect.bottom() > exec_bar_top + 1.0 {
                bad.push(format!(
                    "[SM-15/DockClip] {tag_d2}: Tag Edit dock Play bottom ({:.1}) clipped by exec bar ({:.1})",
                    play_rect.bottom(),
                    exec_bar_top
                ));
            }
            let expected_h = if vp.logical_size().y <= 420.0 {
                40.0
            } else {
                80.0
            };
            let actual_h =
                super::playback_bar::dock_height(&hm15_d2.ctx, &hm15_d2.state().playback);
            if (actual_h - expected_h).abs() > 0.5 {
                bad.push(format!(
                    "[SM-15/DockH] {tag_d2}: expected dock height {expected_h}, got {actual_h}"
                ));
            }
            if vp.is_narrow() {
                hm15_d2.state_mut().view.metadata_inspector_open = true;
                settle(&mut hm15_d2);
                let ntag = format!("{prefix} SM-15/D2+NarrowInspector");
                audit_frame(
                    &mut hm15_d2,
                    &ntag,
                    AuditFlags {
                        check_sheet_visible: false,
                        ..pb_flags
                    },
                    &mut bad,
                );
                let dock_close = hm15_d2
                    .get_by_role_and_label(Role::Button, "再生を停止して閉じる")
                    .rect();
                for (layer, rect) in open_overlay_layers(&hm15_d2) {
                    if rect.intersects(dock_close) {
                        bad.push(format!(
                            "[SM-15/H7] {ntag}: foreground layer {:?} ({rect:?}) occludes Tag Edit dock ({dock_close:?})",
                            layer.id
                        ));
                    }
                }
            }
            cov.record_substate(
                vp,
                th,
                RequiredSubstate::Sm15SimplePlaybackAllFormatsAndRailClearance,
            );
            cov.record_cell(vp, th, ScreenId::Sm15, DataProfile::D2);
        }
    }

    (bad, cov)
}

fn make_matrix_playback_analysis() -> crate::session::playback::PlaybackAnalysisSummary {
    let mut before_env = [0u8; 160];
    let mut body_env = [0u8; 160];
    for (idx, slot) in before_env.iter_mut().enumerate() {
        if (16..140).contains(&idx) {
            let phase = (idx as f32 * 0.37).sin().abs();
            *slot = ((0.25 + 0.65 * phase) * 255.0) as u8;
        } else {
            *slot = 2;
        }
    }
    for (idx, slot) in body_env.iter_mut().enumerate() {
        let phase = (idx as f32 * 0.41).sin().abs();
        *slot = ((0.25 + 0.65 * phase) * 255.0) as u8;
    }
    crate::session::playback::PlaybackAnalysisSummary {
        sample_rate: 44_100,
        channels: 2,
        bits_per_sample: 16,
        original_frames: 44_100 * 180,
        detected_head_frames: 44_100 * 2,
        detected_tail_frames: 44_100 * 3,
        body_frames: 44_100 * 175,
        target_head_frames: 22_050,
        target_tail_frames: 22_050,
        fade_out_applied: true,
        fade_out_detect_rms_dbfs: Some(-18.0),
        fade_start_body_frame: 44_100 * 173,
        fade_len_frames: 44_100 * 2,
        before_envelope: before_env,
        body_envelope: body_env,
    }
}

fn seed_matrix_convert_playback(
    h: &mut AppHarness<'_>,
    mode: crate::session::playback::PlaybackMode,
    err: Option<ProcessingError>,
) {
    use crate::session::playback::{
        ActivePlayback, ActivePlaybackContext, CompletedOutputTrack, PlaybackMode, PlaybackStatus,
        PlaybackTrackKey,
    };

    let first = &h.state().session.files[0];
    let id = first.source_id;
    let path = first
        .source
        .path
        .clone()
        .unwrap_or_else(|| PathBuf::from("C:/Music/Album/01.wav"));
    let file_name = first.source.name.clone();
    let normalize = h.state().settings.normalize_config();
    let analysis = make_matrix_playback_analysis();
    let total_frames = match mode {
        PlaybackMode::Before => {
            analysis.total_frames_for(crate::playback::source::WavTimelineMode::Before)
        }
        PlaybackMode::AfterVirtual | PlaybackMode::AfterOutput(_) => {
            analysis.total_frames_for(crate::playback::source::WavTimelineMode::AfterVirtual)
        }
    };
    let context = match mode {
        PlaybackMode::AfterOutput(fmt) => ActivePlaybackContext::ConvertCompleted {
            source_id: id,
            input_path: path.clone(),
            outputs: vec![CompletedOutputTrack {
                format: fmt,
                path: PathBuf::from(format!(
                    "C:/Music/Out/{}.nomayeah.{}",
                    file_name.trim_end_matches(".wav"),
                    fmt.extension()
                )),
            }],
            selected_format: fmt,
            normalize,
            timing: None,
        },
        _ => ActivePlaybackContext::ConvertQueued {
            source_id: id,
            path,
            normalize,
            locked_settings: false,
        },
    };
    h.state_mut().playback.active = Some(ActivePlayback {
        key: PlaybackTrackKey::ConvertTrack(id),
        file_name,
        context,
        mode,
        position_frames: total_frames / 3,
        total_frames,
        sample_rate: 44_100,
        channels: 2,
        analysis: Some(analysis),
        ended_naturally: false,
    });
    h.state_mut().playback.status = match err {
        Some(e) => PlaybackStatus::Error(e),
        None => PlaybackStatus::Paused,
    };
}

fn seed_matrix_metadata_playback(
    h: &mut AppHarness<'_>,
    file_name: &str,
    format: AudioFormat,
    err: Option<ProcessingError>,
) {
    use crate::session::playback::{
        ActivePlayback, ActivePlaybackContext, PlaybackMode, PlaybackStatus, PlaybackTrackKey,
    };

    let entry_id = h
        .state()
        .metadata
        .items
        .first()
        .map_or(MetadataEntryId(1), |e| e.id);
    let path = h.state().metadata.items.first().map_or_else(
        || native_test_path(&format!(r"C:\Music\{file_name}")),
        |e| e.path.clone(),
    );
    let analysis = (format == AudioFormat::Wav).then(make_matrix_playback_analysis);
    h.state_mut().playback.active = Some(ActivePlayback {
        key: PlaybackTrackKey::MetadataTrack(entry_id),
        file_name: file_name.to_owned(),
        context: ActivePlaybackContext::MetadataTrack {
            entry_id,
            path,
            format,
        },
        mode: PlaybackMode::Before,
        position_frames: 48_000 * 42,
        total_frames: 48_000 * 210,
        sample_rate: 48_000,
        channels: 2,
        analysis,
        ended_naturally: false,
    });
    h.state_mut().playback.status = match err {
        Some(e) => PlaybackStatus::Error(e),
        None => PlaybackStatus::Paused,
    };
}

/// D6 (1000-track) runner for `SC-03`, `SC-05`, `SC-11`, `SC-17`, `SM-03`, `SM-12` on representative
/// 5 viewports (`V1, V3, V4, V6, V8`) × both themes (`T1, T2`) (§2.5).
fn run_d6_1000_tracks_for_viewport_theme(
    vp: ViewportSpec,
    th: ThemeSpec,
) -> (Vec<String>, ExecutionRecord) {
    let mut bad = Vec::new();
    let mut cov = ExecutionRecord::default();
    let prefix = format!("{}/{}/D6-1000", vp.id, th.id);
    let base_flags = AuditFlags {
        check_b3: vp.is_b3_reference(),
        ..AuditFlags::default()
    };

    // Convert 1000 tracks: SC-03, SC-05 (with C2PA on all 1000), SC-11 (with verified bottom scroll)
    {
        let mut h = build_app(vp, th);
        let items: Vec<WavItem> = (1..=1000)
            .map(|i| WavItem {
                name: format!("{i:04}_track.wav"),
                path: PathBuf::from(format!("C:/music/{i:04}_track.wav")),
                size: 16_000_000,
            })
            .collect();
        h.state_mut().session.apply(Command::Add(items, Vec::new()));
        let ids = h.state().session.track_ids();
        let reads: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(idx, id)| {
                let mut snap = make_snapshot(
                    PathBuf::from(format!("C:/music/{:04}_track.wav", idx + 1)),
                    AudioFormat::Wav,
                    Some(&format!("Track {}", idx + 1)),
                    Some("Nayu"),
                    None,
                );
                snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
                (*id, Ok(Box::new(snap)))
            })
            .collect();
        h.state_mut()
            .session
            .apply(WorkerEvent::MetadataRead(reads));
        settle(&mut h);

        audit_frame(
            &mut h,
            &format!("{prefix} SC-03"),
            AuditFlags {
                expected_stamps: SINGLE_WAV_STAMP,
                ..base_flags
            },
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sc03, DataProfile::D6);

        // SC-17 D6: 1000-track ConvertFocus with active playback dock open — audit [top], [mid], [bottom] (H4)
        {
            seed_matrix_convert_playback(
                &mut h,
                crate::session::playback::PlaybackMode::AfterVirtual,
                None,
            );
            settle(&mut h);
            let sc17_flags = AuditFlags {
                expected_stamps: SINGLE_WAV_STAMP,
                ..base_flags
            };
            audit_frame(
                &mut h,
                &format!("{prefix} SC-17 [top]"),
                sc17_flags,
                &mut bad,
            );
            let exec_bar_top = h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT;
            let close_rect = h
                .get_by_role_and_label(Role::Button, "試聴を停止して閉じる")
                .rect();
            if close_rect.bottom() > exec_bar_top + 1.0 {
                bad.push(format!(
                    "[D6/SC-17/DockClip] {prefix} SC-17: dock close bottom ({:.1}) clipped by exec bar ({:.1})",
                    close_rect.bottom(),
                    exec_bar_top
                ));
            }
            let dock_top = close_rect.top() - theme::SPACE_1;
            let sheet_probe = pos2(
                h.ctx.content_rect().right() - 48.0,
                (dock_top - 48.0).max(160.0),
            );
            let sheet_pt = target_vertical_scrollbar_and_handle(&h, sheet_probe)
                .map(|(bar, _)| pos2((bar.left() - 24.0).max(4.0), bar.center().y))
                .unwrap_or(sheet_probe);
            wheel_vertical(&mut h, sheet_pt, -15_000.0);
            audit_frame(
                &mut h,
                &format!("{prefix} SC-17 [mid]"),
                sc17_flags,
                &mut bad,
            );
            let laid_out_rows = h.query_all_by_role(Role::CheckBox).count();
            if laid_out_rows > 45 {
                bad.push(format!(
                    "[D6/SC-17/B9] {prefix} SC-17: virtual scroll laid out {laid_out_rows} checkboxes (> 45)"
                ));
            }
            let bottom_pt = scroll_to_bottom(&mut h, sheet_pt, 50_000.0);
            audit_frame(
                &mut h,
                &format!("{prefix} SC-17 [bottom]"),
                sc17_flags,
                &mut bad,
            );
            if verify_scroll_reached_bottom(
                &h,
                &format!("{prefix} SC-17 [bottom]"),
                bottom_pt,
                Some("1000_track"),
                &mut bad,
            ) {
                cov.record_substate(vp, th, RequiredSubstate::D6Sc17Playing1000TracksScroll);
                cov.record_cell(vp, th, ScreenId::Sc17, DataProfile::D6);
            }
            h.state_mut().playback.active = None;
            h.state_mut().playback.status = crate::session::playback::PlaybackStatus::Stopped;
            settle(&mut h);
        }

        // SC-05 D6: Batch scope (all 1000 tracks) in TagAdjust so the 1000-track C2PA attention line renders.
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.state_mut().session.selection.clear();
        if vp.is_narrow() {
            h.state_mut().view.convert_narrow_inspector_open = true;
        }
        settle(&mut h);
        let insp_pt = pos2(
            h.ctx.content_rect().right() - 120.0,
            h.ctx.content_rect().center().y,
        );
        let saw_c2pa_1000 = frame_contains_visible_text(&h, "AI 来歴情報（C2PA）を除去（1000 曲）");
        audit_scroll_sweep(
            &mut h,
            &format!("{prefix} SC-05-c2pa1000"),
            insp_pt,
            false,
            None,
            base_flags,
            &mut bad,
        );
        let saw_c2pa_1000 = saw_c2pa_1000
            || frame_contains_visible_text(&h, "AI 来歴情報（C2PA）を除去（1000 曲）");
        if saw_c2pa_1000 {
            cov.record_substate(vp, th, RequiredSubstate::D6Sc05C2pa1000Tracks);
            cov.record_cell(vp, th, ScreenId::Sc05, DataProfile::D6);
        } else {
            bad.push(format!(
                "[Matrix] {prefix} SC-05/D6: 1000-track C2PA attention line not visible"
            ));
        }
        h.state_mut().view.convert_narrow_inspector_open = false;
        h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;

        // SC-11 D6: 1000-track convert confirm — audit [top], [mid], AND verified [bottom] (H4)
        plan_to_ready(&mut h);
        let c_pt = pos2(
            h.ctx.content_rect().center().x,
            h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT - 32.0,
        );
        audit_frame(
            &mut h,
            &format!("{prefix} SC-11 [top]"),
            base_flags,
            &mut bad,
        );
        let list_pt = target_vertical_scrollbar_and_handle(&h, c_pt)
            .map(|(bar, _)| pos2((bar.left() - 24.0).max(4.0), bar.center().y))
            .unwrap_or(c_pt);
        wheel_vertical(&mut h, list_pt, -15_000.0);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-11 [mid]"),
            base_flags,
            &mut bad,
        );
        let laid_out = h.query_all_by_role(Role::ListItem).count();
        if laid_out > 40 {
            bad.push(format!(
                "[D6/B9] {prefix} SC-11: virtual scroll laid out {laid_out} items (> 40)"
            ));
        }
        // Scroll all the way to the verified bottom and assert 1000th track + handle bottom (H4)
        let bottom_pt = scroll_to_bottom(&mut h, list_pt, 50_000.0);
        audit_frame(
            &mut h,
            &format!("{prefix} SC-11 [bottom]"),
            base_flags,
            &mut bad,
        );
        if verify_scroll_reached_bottom(
            &h,
            &format!("{prefix} SC-11 [bottom]"),
            bottom_pt,
            Some("1000_track"),
            &mut bad,
        ) {
            cov.record_substate(vp, th, RequiredSubstate::D6Sc11ScrollBottomReached);
            cov.record_cell(vp, th, ScreenId::Sc11, DataProfile::D6);
        }
    }

    // Tag Edit 1000 tracks: SM-03, SM-12 (with verified [top], [mid], AND [bottom] scroll, H4)
    {
        let mut h = build_app(vp, th);
        switch_to_metadata(&mut h);
        let snaps: Vec<FileMetadataSnapshot> = (1..=1000)
            .map(|i| {
                let fmt = [
                    AudioFormat::Wav,
                    AudioFormat::Mp3,
                    AudioFormat::Ogg,
                    AudioFormat::Flac,
                ][i % 4];
                let mut snap = make_snapshot(
                    PathBuf::from(format!("C:/music/{i:04}_track.{}", fmt.extension())),
                    fmt,
                    Some(&format!("Track {i}")),
                    Some("Nayu"),
                    None,
                );
                snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
                snap
            })
            .collect();
        let _ = seed_metadata(&mut h, snaps.clone());
        h.state_mut().metadata.selection.clear();
        settle(&mut h);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-03"),
            AuditFlags {
                expected_stamps: ALL_FOUR_STAMPS,
                ..base_flags
            },
            &mut bad,
        );
        cov.record_cell(vp, th, ScreenId::Sm03, DataProfile::D6);

        let plan = make_save_plan_from_snaps(&snaps, "Winter EP", false, 1000);
        h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
        settle(&mut h);
        let c_pt = pos2(
            h.ctx.content_rect().center().x,
            h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT - 32.0,
        );
        audit_frame(
            &mut h,
            &format!("{prefix} SM-12 [top]"),
            base_flags,
            &mut bad,
        );
        let list_pt = target_vertical_scrollbar_and_handle(&h, c_pt)
            .map(|(bar, _)| pos2((bar.left() - 24.0).max(4.0), bar.center().y))
            .unwrap_or(c_pt);
        wheel_vertical(&mut h, list_pt, -15_000.0);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-12 [mid]"),
            base_flags,
            &mut bad,
        );
        // Scroll all the way to verified bottom and confirm 1000th track + handle bottom (H4)
        let bottom_pt = scroll_to_bottom(&mut h, list_pt, 50_000.0);
        audit_frame(
            &mut h,
            &format!("{prefix} SM-12 [bottom]"),
            base_flags,
            &mut bad,
        );
        if verify_scroll_reached_bottom(
            &h,
            &format!("{prefix} SM-12 [bottom]"),
            bottom_pt,
            Some("1000_track"),
            &mut bad,
        ) {
            cov.record_substate(vp, th, RequiredSubstate::D6Sm12ScrollBottomReached);
            cov.record_cell(vp, th, ScreenId::Sm12, DataProfile::D6);
        }
    }

    (bad, cov)
}

// ============================================================================
// 5. Tier 1 Matrix Entry-Point Tests (Integrated into Gate 4 `app-test`)
// ============================================================================

fn run_tier1_matrix_v2_1_for_theme(theme: ThemeSpec) {
    assert_eq!(
        THEMES.len(),
        2,
        "update Ink/Paper Tier 1 split entry points if THEMES changes"
    );
    let pairs: Vec<(ViewportSpec, ThemeSpec)> =
        VIEWPORTS.iter().copied().map(|vp| (vp, theme)).collect();

    let results = run_matrix_jobs_bounded(pairs, |(vp, th)| run_matrix_for_viewport_theme(vp, th));
    let mut all_bad = Vec::new();
    let mut actual_cov = ExecutionRecord::default();
    for (mut local_bad, local_cov) in results {
        all_bad.append(&mut local_bad);
        actual_cov.merge(local_cov);
    }

    let label = format!("Matrix v2.1 Tier 1 ({})", theme.id);
    if let Err(err) = validate_matrix_coverage(
        &label,
        &expected_tier1_main_coverage_for_themes(&[theme]),
        &actual_cov,
    ) {
        panic!(
            "{err}\n(collected {} audit message(s):\n{}\n)",
            all_bad.len(),
            all_bad.join("\n")
        );
    }

    assert!(
        all_bad.is_empty(),
        "{label} detected {} violation(s):\n{}",
        all_bad.len(),
        all_bad.join("\n")
    );
}

/// Permanent Tier 1 regression gate (T1 / Ink theme): all 38 Matrix v2.1 screen states ×
/// applicable D1–D5/D7/D8 × all 10 viewports (V1–V10; SC-15 on narrow V1–V4/V8), paired with
/// `tier1_matrix_v2_1_all_38_screens_10_viewports_paper` so both themes execute in parallel CI
/// shards with identical coverage validation against `MATRIX_TABLE` and §2.4 sub-states.
#[test]
fn tier1_matrix_v2_1_all_38_screens_10_viewports_ink() {
    assert_eq!(THEMES[0].mode, ThemeMode::Ink);
    run_tier1_matrix_v2_1_for_theme(THEMES[0]);
}

/// Permanent Tier 1 regression gate (T2 / Paper theme): sibling of
/// `tier1_matrix_v2_1_all_38_screens_10_viewports_ink`.
#[test]
fn tier1_matrix_v2_1_all_38_screens_10_viewports_paper() {
    assert_eq!(THEMES[1].mode, ThemeMode::Paper);
    run_tier1_matrix_v2_1_for_theme(THEMES[1]);
}

/// Permanent Tier 1 D6 (1000-track) gate across representative 5 viewports (V1, V3, V4, V6, V8)
/// × both themes (T1, T2) for SC-03, SC-05, SC-11, SC-17, SM-03, SM-12, with runtime coverage validation.
#[test]
fn tier1_matrix_v2_1_d6_1000_tracks_representative_viewports_and_themes() {
    let pairs: Vec<(ViewportSpec, ThemeSpec)> = VIEWPORTS
        .iter()
        .copied()
        .filter(|vp| D6_VIEWPORT_IDS.contains(&vp.id))
        .flat_map(|vp| THEMES.iter().copied().map(move |th| (vp, th)))
        .collect();
    assert_eq!(pairs.len(), 10);

    let results = run_matrix_jobs_bounded(pairs, |(vp, th)| {
        run_d6_1000_tracks_for_viewport_theme(vp, th)
    });
    let mut all_bad = Vec::new();
    let mut actual_cov = ExecutionRecord::default();
    for (mut local_bad, local_cov) in results {
        all_bad.append(&mut local_bad);
        actual_cov.merge(local_cov);
    }

    if let Err(err) = validate_matrix_coverage(
        "Matrix v2.1 D6 (1000-track)",
        &expected_tier1_d6_coverage(),
        &actual_cov,
    ) {
        panic!("{err}");
    }

    assert!(
        all_bad.is_empty(),
        "Matrix v2.1 D6 (1000-track) detected {} violation(s):\n{}",
        all_bad.len(),
        all_bad.join("\n")
    );
}

/// Collector 12: Layout contracts — B2 (5 visible rows at V1=720×560@100%), V6 Left Panel 0-scroll,
/// and Judgment Point A (Preset modal exact outer size 552×564 px, 0 inner scrollbars, 5 built-in
/// presets at V6) verified in BOTH Ink (T1) and Paper (T2).
#[test]
fn tier1_matrix_v2_layout_contracts_b2_and_judgment_point_a() {
    let v1 = VIEWPORTS[0];
    assert_eq!(v1.id, "V1");
    let v6 = VIEWPORTS[5];
    assert_eq!(v6.id, "V6");

    for th in THEMES {
        // B2: V1 × SC-03 × D1
        let mut h = build_app(v1, th);
        let tracks = [
            (PathBuf::from("C:/audio/01.wav"), Some("One"), Some("Nayu")),
            (PathBuf::from("C:/audio/02.wav"), Some("Two"), Some("Nayu")),
            (
                PathBuf::from("C:/audio/03.wav"),
                Some("Three"),
                Some("Nayu"),
            ),
            (PathBuf::from("C:/audio/04.wav"), Some("Four"), Some("Nayu")),
            (PathBuf::from("C:/audio/05.wav"), Some("Five"), Some("Nayu")),
            (PathBuf::from("C:/audio/06.wav"), Some("Six"), Some("Nayu")),
        ];
        queue_tracks(&mut h, &tracks);
        let screen = h.ctx.content_rect();
        for label in [
            "WAV",
            "MP3",
            "OGG",
            "FLAC",
            "無音・詳細を設定…",
            "出力先フォルダーを変更",
            "変換を開始",
        ] {
            let rect = h.get_by_label(label).rect();
            assert!(
                screen.contains_rect(rect),
                "B2 ({}): {label} {rect:?} outside {screen:?}",
                th.id
            );
        }
        let exec_top = h.get_by_label("変換を開始").rect().top();
        let visible_area = Rect::from_min_max(Pos2::ZERO, pos2(screen.right(), exec_top));
        let visible_rows = (1..=6)
            .filter(|i| {
                let r = h
                    .get_by_role_and_label(Role::CheckBox, &format!("{i:02}.wav を選択"))
                    .rect();
                visible_area.contains_rect(r)
            })
            .count();
        assert!(
            visible_rows >= 5,
            "B2 ({}): expected >= 5 rows without scroll, got {visible_rows}",
            th.id
        );

        // V6 Left Settings Panel fit contract (v2 §2.2): all controls fit without scrolling at 1120×760 @ 100%.
        let mut h_v6 = build_app(v6, th);
        queue_tracks(&mut h_v6, &tracks);
        let screen_v6 = h_v6.ctx.content_rect();
        for label in [
            "標準 (WAV)",
            "配信マスター",
            "軽量 OGG",
            "無音正規化を適用",
            "冒頭の無音 (ms)",
            "末尾の無音 (ms)",
            "WAV",
            "MP3",
            "OGG",
            "FLAC",
            "出力先フォルダーを変更",
            "詳細設定…",
            "出力内容を確認…",
            "変換を開始",
        ] {
            let rect = h_v6.get_by_label(label).rect();
            assert!(
                screen_v6.contains_rect(rect),
                "V6 Left Panel ({}): {label} {rect:?} outside {screen_v6:?}",
                th.id
            );
        }
        let left_panel_scrollbars = h_v6
            .query_all_by_role(Role::ScrollBar)
            .filter(|n| !n.accesskit_node().is_hidden() && n.rect().right() <= 345.0)
            .count();
        assert_eq!(
            left_panel_scrollbars, 0,
            "V6 Left Panel ({}): expected 0 vertical scrollbars at 1120x760@100%, got {left_panel_scrollbars}",
            th.id
        );

        // Judgment Point A (Matrix v2.2 / v3 §9): V6 × SG-03 × D1 -> outer 552×580 px, 0 inner scrollbars, 5 presets shown
        let mut h = build_app(v6, th);
        h.state_mut().view.preset_modal_open = true;
        settle(&mut h);
        let (_, modal_rect) = open_overlay_layers(&h)
            .into_iter()
            .find(|(layer, _)| layer.id == egui::Id::unique("preset-modal"))
            .unwrap_or_else(|| panic!("Judgment Point A ({}): preset-modal layer missing", th.id));
        assert!(
            (modal_rect.width() - 552.0).abs() <= 0.5 && (modal_rect.height() - 580.0).abs() <= 0.5,
            "Judgment Point A ({}): preset modal expected 552x580, got {:.2}x{:.2}",
            th.id,
            modal_rect.width(),
            modal_rect.height()
        );
        let inner_scrollbars = h
            .query_all_by_role(Role::ScrollBar)
            .filter(|n| !n.accesskit_node().is_hidden() && modal_rect.contains_rect(n.rect()))
            .count();
        assert_eq!(
            inner_scrollbars, 0,
            "Judgment Point A ({}): expected 0 inner scrollbars in preset modal, got {inner_scrollbars}",
            th.id
        );
        let visible_applies = h
            .query_all_by_role_and_label(Role::Button, "適用")
            .filter(|n| modal_rect.contains_rect(n.rect()))
            .count();
        assert_eq!(
            visible_applies, 5,
            "Judgment Point A ({}): expected 5 built-in preset 適用 buttons inside modal, got {visible_applies}",
            th.id
        );
    }
}

/// Shared H10 verification helper used by BOTH the normal 60 fps click-hold test AND Canary 8:
/// requires that `inserted` WAS ACTUALLY typed into the field (rejects unfocused/no-op input!)
/// AND that removing that single inserted char restores `original` verbatim (rejects any accidental
/// drag-selection overwrite of existing text).
fn verify_click_hold_typed_without_overwrite(
    original: &str,
    inserted: char,
    actual: &str,
) -> Result<(), String> {
    let inserted_count = actual.matches(inserted).count();
    if inserted_count == 0 {
        return Err(format!(
            "character {inserted:?} was never inserted (focus lost or input rejected): got {actual:?}"
        ));
    }
    if actual.len() != original.len() + inserted.len_utf8()
        || actual.replacen(inserted, "", 1) != original
    {
        return Err(format!(
            "existing text {original:?} was overwritten/corrupted during click-hold: got {actual:?}"
        ));
    }
    Ok(())
}

/// Collector 13 (H10, H11): 60 fps click-hold in BOTH Ink & Paper, and H11 1-frame width-switch
/// and live theme-switch transition check (inspecting the very first frame `h.step()` after
/// crossing responsive breakpoints or switching themes on the same instance).
#[test]
fn tier1_matrix_v2_interaction_regressions_and_single_frame_transitions() {
    // 1. H10: 60 fps click-hold (>= 6 frames) in BOTH Ink (T1) and Paper (T2).
    for th in THEMES {
        let mut h = Harness::builder()
            .with_size(VIEWPORTS[3].logical_size()) // V4: 720x560@150%
            .with_pixels_per_point(VIEWPORTS[3].zoom)
            .with_step_dt(1.0 / 60.0)
            .build_eframe(|cc| super::App::new(cc));
        let prefs = UiPreferences {
            theme: th.mode,
            reduce_motion: false,
            zoom_factor: 1.0,
            ..UiPreferences::default()
        };
        h.state_mut().view.prefs = prefs.clone();
        theme::apply_preferences(&h.ctx, &prefs);
        queue_tracks(
            &mut h,
            &[
                (
                    PathBuf::from("C:/audio/01.wav"),
                    Some("Opening"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/02.wav"),
                    Some("Ending"),
                    Some("Nayu"),
                ),
            ],
        );
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        h.run_steps(15);
        settle(&mut h);
        h.get_by_role_and_label(Role::CheckBox, "01.wav を選択")
            .click();
        h.state_mut().view.convert_narrow_inspector_open = true;
        // Let egui 0.38's floating ScrollArea `delayed_highlight` hover fade (`MOTION_FAST` = 90 ms,
        // ~6 frames at 60 fps) finish before verifying settlement under default max_steps = 4 (H12).
        h.run_steps(6);
        settle(&mut h);

        let screen = h.ctx.content_rect();
        let bar_top = screen.bottom() - theme::EXEC_BAR_HEIGHT;
        let artist_rect = h
            .get_by_role_and_label(Role::TextInput, "アーティスト")
            .rect();
        let over = pos2(artist_rect.center().x, screen.center().y);
        h.hover_at(over);
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -(artist_rect.top() - (bar_top - 30.0))),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(30);
        h.event(egui::Event::PointerGone);
        h.run_steps(5);

        let field = h
            .get_by_role_and_label(Role::TextInput, "アーティスト")
            .rect();
        assert!(
            field.top() < bar_top && field.bottom() > bar_top,
            "{}: field {field:?} not straddling bar {bar_top}",
            th.id
        );
        let at = pos2(field.left() + 24.0, field.top() + 7.0);
        h.hover_at(at);
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(6);
        assert_eq!(
            h.get_by_role_and_label(Role::TextInput, "アーティスト")
                .rect(),
            field,
            "{}: field moved during 6-frame 60fps press",
            th.id
        );
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(30);
        h.event(egui::Event::Text("Z".into()));
        h.run_steps(15);
        let value = h
            .get_by_role_and_label(Role::TextInput, "アーティスト")
            .accesskit_node()
            .value()
            .unwrap_or_default()
            .to_owned();
        if let Err(err) = verify_click_hold_typed_without_overwrite("Nayu", 'Z', &value) {
            panic!("{}: 60fps click-hold failed: {err}", th.id);
        }
    }

    // 2. H11: Single-frame width-switch AND same-instance theme-switch transition check.
    // Width sequence: 1120 -> 900 -> 720 -> 556 -> 900 -> 1120 (both Ink & Paper),
    // plus live same-instance theme switch Ink -> Paper -> Ink at V6.
    // Collectors evaluated on the VERY FIRST `h.step()` frame:
    //   - `collect_all_layers_within_window` (C1/H8)
    //   - `collect_no_overlap_controls_labels_headers` (C5)
    //   - `collect_min_touch_target_32x32` (C8/A7)
    //   - `collect_shortened_status_words` (C9)
    let mut bad = Vec::new();
    for th in THEMES {
        let mut h = build_app(VIEWPORTS[5], th); // Start at V6 (1120x760)
        queue_tracks(
            &mut h,
            &[
                (
                    PathBuf::from("C:/audio/01.wav"),
                    Some("Opening"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/02.wav"),
                    Some("Ending"),
                    Some("Nayu"),
                ),
            ],
        );
        for (label, target_size) in [
            ("1120->900", vec2(900.0, 760.0)),
            ("900->720", vec2(720.0, 560.0)),
            ("720->556", vec2(556.0, 440.0)),
            ("556->900", vec2(900.0, 760.0)),
            ("900->1120", vec2(1120.0, 760.0)),
        ] {
            h.set_size(target_size);
            // Inspect the VERY FIRST single frame (H11: do NOT wait for settle!).
            h.step();
            let tag = format!("H11-1frame {}/{label}", th.id);
            collect_all_layers_within_window(&h, &tag, &mut bad);
            collect_no_overlap_controls_labels_headers(&h, &tag, &mut bad);
            collect_min_touch_target_32x32(&h, &tag, &mut bad);
            collect_shortened_status_words(&h, &tag, &mut bad);
        }
    }
    // Live same-instance theme switch: Ink -> Paper -> Ink inspected on the very first `h.step()`.
    {
        let mut h = build_app(VIEWPORTS[5], THEMES[0]);
        queue_tracks(
            &mut h,
            &[
                (
                    PathBuf::from("C:/audio/01.wav"),
                    Some("Opening"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/02.wav"),
                    Some("Ending"),
                    Some("Nayu"),
                ),
            ],
        );
        for (label, next_mode) in [
            ("Ink->Paper", ThemeMode::Paper),
            ("Paper->Ink", ThemeMode::Ink),
        ] {
            let prefs = UiPreferences {
                theme: next_mode,
                reduce_motion: false,
                zoom_factor: 1.0,
                ..UiPreferences::default()
            };
            h.state_mut().view.prefs = prefs.clone();
            theme::apply_preferences(&h.ctx, &prefs);
            h.step();
            let tag = format!("H11-1frame theme/{label}");
            collect_all_layers_within_window(&h, &tag, &mut bad);
            collect_horizontal_text_overflow(&h, &tag, &mut bad);
            collect_controls_within_viewport_and_clip(&h, &tag, &mut bad);
            collect_no_overlap_controls_labels_headers(&h, &tag, &mut bad);
            collect_min_touch_target_32x32(&h, &tag, &mut bad);
            collect_shortened_status_words(&h, &tag, &mut bad);
        }
    }
    assert!(
        bad.is_empty(),
        "H11 single-frame transition violations:\n{}",
        bad.join("\n")
    );
}

// ============================================================================
// 6. Canary Self-Tests & Must-Fix Negative Proofs (§5.2 #1)
// ============================================================================

/// Builds a lightweight egui_kittest `Harness<'static, ()>` with the app's cached Windows
/// system fonts installed (`egui` has `default-features = false` in `Cargo.toml`).
fn build_canary_ui<F>(size: Vec2, step_dt: Option<f32>, mut draw: F) -> Harness<'static, ()>
where
    F: FnMut(&mut egui::Ui) + 'static,
{
    let mut installed = false;
    let mut builder = Harness::builder().with_size(size);
    if let Some(dt) = step_dt {
        builder = builder.with_step_dt(dt);
    }
    builder.build_ui(move |ui| {
        if !installed {
            theme::install(ui.ctx(), &UiPreferences::default());
            installed = true;
        }
        draw(ui);
    })
}

/// Canary 1 (H1): A `Role::Dialog` overlay whose layer frame is 2 px off the 4 px grid
/// (even though `Role::Dialog` has `has_bounds() == false`) MUST be detected by `collect_b3_all_parts_4px_grid`.
#[test]
fn canary_1_h1_dialog_layer_off_4px_grid_is_detected() {
    let h = build_canary_ui(vec2(1120.0, 760.0), None, |ui| {
        egui::Area::new(egui::Id::unique("canary-dialog"))
            .fixed_pos(pos2(100.0, 100.0))
            .order(Order::Foreground)
            .show(ui.ctx(), |ui| {
                let dialog = UiBuilder::new()
                    .accessibility_role(Role::Dialog)
                    .accessibility_label("Canary Dialog");
                ui.scope_builder(dialog, |ui| {
                    // Deliberately 2 px off the 4 px grid (302 x 202)
                    ui.allocate_exact_size(vec2(302.0, 202.0), Sense::hover());
                });
            });
    });
    let mut bad = Vec::new();
    collect_b3_all_parts_4px_grid(&h, "canary-1", &mut bad);
    assert!(
        bad.iter().any(|m| m.contains("[C10/H1]")),
        "Canary 1 failed to catch off-grid Role::Dialog layer; got: {bad:?}"
    );
}

/// Canary 2 (H2): A custom painted `Shape::Rect` stroked outline of `791×608` (R4 exact failure)
/// MUST be detected by `collect_b3_all_parts_4px_grid`.
#[test]
fn canary_2_h2_painted_outline_rect_791x608_off_4px_grid_is_detected() {
    let h = build_canary_ui(vec2(1120.0, 760.0), None, |ui| {
        let r = Rect::from_min_size(pos2(8.0, 88.0), vec2(791.0, 608.0));
        ui.painter().rect_stroke(
            r,
            theme::RADIUS_CONTROL,
            Stroke::new(2.0, theme::Palette::INK.signal),
            egui::StrokeKind::Inside,
        );
    });
    let mut bad = Vec::new();
    collect_b3_all_parts_4px_grid(&h, "canary-2", &mut bad);
    assert!(
        bad.iter()
            .any(|m| m.contains("[C10/H2]") && m.contains("791.00x608.00")),
        "Canary 2 failed to catch 791x608 painted outline; got: {bad:?}"
    );
}

/// Canary 3 (H3 + H8):
/// (a) Specific text scrolled vertically out of view that overflows horizontally,
/// (b) Specific text inside a narrow (`<= 20 pt`) parent clip while still inside window,
/// (c) Button pushed completely off-screen AND button completely clipped by parent (`interact_rect` empty),
/// (d) Background `Area` AND real `eframe::App` `Panel::top` + `CentralPanel` overflows (H8).
#[test]
fn canary_3_h3_h8_scrolled_out_text_and_pushed_offscreen_control_are_detected() {
    const SCROLLED_TEXT: &str =
        "UNWRAPPED_VERY_LONG_TEXT_SCROLLED_OUT_OF_VIEW_EXCEEDING_CLIP_WIDTH_0123456789";
    const NARROW_CLIP_TEXT: &str = "TEXT_INSIDE_12PT_PARENT_CLIP";

    let mut h = build_canary_ui(vec2(480.0, 360.0), None, |ui| {
        // (a) ScrollArea with an unwrapped long text below the visible vertical viewport
        egui::ScrollArea::vertical()
            .max_height(120.0)
            .show(ui, |ui| {
                ui.set_max_width(200.0);
                ui.allocate_exact_size(vec2(180.0, 240.0), Sense::hover());
                let pos = pos2(ui.min_rect().left(), ui.min_rect().top() + 260.0);
                ui.painter().text(
                    pos,
                    Align2::LEFT_TOP,
                    SCROLLED_TEXT,
                    egui::FontId::proportional(14.0),
                    Color32::WHITE,
                );
            });
        // (b) Text inside a 12 pt wide parent clip (<= 20 pt) whose coordinates stay inside window
        let narrow_clip = Rect::from_min_size(pos2(20.0, 150.0), vec2(12.0, 24.0));
        ui.painter().with_clip_rect(narrow_clip).text(
            pos2(20.0, 152.0),
            Align2::LEFT_TOP,
            NARROW_CLIP_TEXT,
            egui::FontId::proportional(14.0),
            Color32::WHITE,
        );
        // (c1) Button placed completely past the right edge of the 480 pt viewport
        let off_rect = Rect::from_min_size(pos2(520.0, 40.0), vec2(80.0, 32.0));
        ui.put(off_rect, egui::Button::new("OffscreenBtn"));
        // (c2) Button inside the window (x=220..300) completely cut off by parent clip (x=20..120)
        //      so `wr.interact_rect` is empty!
        let parent_clip = Rect::from_min_size(pos2(20.0, 200.0), vec2(100.0, 48.0));
        ui.scope_builder(UiBuilder::new().max_rect(parent_clip), |ui| {
            ui.set_clip_rect(parent_clip);
            let cut_rect = Rect::from_min_size(pos2(220.0, 204.0), vec2(80.0, 32.0));
            ui.put(cut_rect, egui::Button::new("FullyParentClippedBtn"));
        });
        // (d1) An Order::Background Area expanding past the 480 pt window right edge (H8)
        egui::Area::new(egui::Id::unique("canary-bg-overflow"))
            .order(Order::Background)
            .fixed_pos(pos2(0.0, 0.0))
            .constrain(false)
            .show(ui.ctx(), |ui| {
                ui.allocate_exact_size(vec2(620.0, 120.0), Sense::hover());
            });
    });
    h.run();

    let mut bad_text = Vec::new();
    collect_horizontal_text_overflow(&h, "canary-3", &mut bad_text);
    assert!(
        bad_text
            .iter()
            .any(|m| m.contains("[C2/H3]") && m.contains("UNWRAPPED_VERY_LONG_TEXT_SCROLLED_OUT")),
        "Canary 3a failed to identify scrolled-out text specifically; got: {bad_text:?}"
    );
    assert!(
        bad_text
            .iter()
            .any(|m| m.contains("[C2/H3]") && m.contains(NARROW_CLIP_TEXT)),
        "Canary 3a-narrow failed to catch text inside <=20 pt parent clip; got: {bad_text:?}"
    );

    let mut bad_ctrl = Vec::new();
    collect_controls_within_viewport_and_clip(&h, "canary-3", &mut bad_ctrl);
    assert!(
        bad_ctrl
            .iter()
            .any(|m| m.contains("[C3/H3]") && m.contains("OffscreenBtn")),
        "Canary 3b failed to catch button pushed completely off-screen; got: {bad_ctrl:?}"
    );
    assert!(
        bad_ctrl.iter().any(|m| {
            m.contains("[C3/H3]")
                && m.contains("FullyParentClippedBtn")
                && m.contains("horizontally clipped by parent")
        }),
        "Canary 3b-clipped failed to catch button completely cut off by parent (empty interact_rect); got: {bad_ctrl:?}"
    );

    let mut bad_layer = Vec::new();
    collect_all_layers_within_window(&h, "canary-3", &mut bad_layer);
    assert!(
        bad_layer
            .iter()
            .any(|m| m.contains("[C1/H8]") && m.contains("order=Background")),
        "Canary 3c failed to catch Background Area expanding past window; got: {bad_layer:?}"
    );

    // (d2) Real eframe::App Panel::top & CentralPanel overflow negative test (Must-Fix #3 H8)
    struct PanelOverflowApp {
        overflow_top: bool,
        overflow_central: bool,
    }
    impl eframe::App for PanelOverflowApp {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            egui::Panel::top("canary-header").show(ui, |ui| {
                let w = if self.overflow_top { 620.0 } else { 200.0 };
                ui.allocate_exact_size(vec2(w, 32.0), Sense::hover());
            });
            egui::CentralPanel::default().show(ui, |ui| {
                let w = if self.overflow_central { 640.0 } else { 200.0 };
                ui.allocate_exact_size(vec2(w, 120.0), Sense::hover());
            });
        }
    }

    // Overflowing Panel::top alone MUST be caught!
    let mut h_top = Harness::builder()
        .with_size(vec2(480.0, 360.0))
        .build_eframe(|cc| {
            theme::install(&cc.egui_ctx, &UiPreferences::default());
            PanelOverflowApp {
                overflow_top: true,
                overflow_central: false,
            }
        });
    h_top.run();
    let mut bad_top = Vec::new();
    collect_all_layers_within_window(&h_top, "canary-h8-top-panel", &mut bad_top);
    assert!(
        bad_top
            .iter()
            .any(|m| m.contains("[C1/H8]") && m.contains("panel")),
        "Canary 3d-top failed to catch Panel::top horizontal overflow; got: {bad_top:?}"
    );

    // Overflowing CentralPanel alone MUST be caught!
    let mut h_central = Harness::builder()
        .with_size(vec2(480.0, 360.0))
        .build_eframe(|cc| {
            theme::install(&cc.egui_ctx, &UiPreferences::default());
            PanelOverflowApp {
                overflow_top: false,
                overflow_central: true,
            }
        });
    h_central.run();
    let mut bad_central = Vec::new();
    collect_all_layers_within_window(&h_central, "canary-h8-central-panel", &mut bad_central);
    assert!(
        bad_central
            .iter()
            .any(|m| m.contains("[C1/H8]") && (m.contains("panel") || m.contains("root_ui"))),
        "Canary 3d-central failed to catch CentralPanel horizontal overflow; got: {bad_central:?}"
    );
}

/// Canary 4 (H5): Proves ALL 3 stamp failure modes are caught:
/// (a) `FLAC` text protruding right border of a `40×24` stamp frame,
/// (b) Stamp frame whose text disappeared completely (empty frame + missing expected format),
/// (c) `FLAC` text detached completely outside its stamp frame (no longer silently skipped!).
#[test]
fn canary_4_h5_flac_stamp_text_protruding_right_border_is_detected() {
    // 4a: Protruding right border
    let h = build_canary_ui(vec2(480.0, 200.0), None, |ui| {
        let stamp = Rect::from_min_size(pos2(40.0, 40.0), vec2(40.0, 24.0));
        ui.painter().rect_stroke(
            stamp,
            theme::RADIUS_CONTROL,
            Stroke::new(1.0, theme::Palette::INK.signal),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            pos2(stamp.left() + 18.0, stamp.center().y),
            Align2::LEFT_CENTER,
            "FLAC",
            egui::FontId::proportional(12.0),
            Color32::WHITE,
        );
    });
    let mut bad = Vec::new();
    collect_stamp_glyph_clearance(&h, "canary-4a", &["FLAC"], &mut bad);
    assert!(
        bad.iter()
            .any(|m| m.contains("[C4/H5]") && m.contains("FLAC") && m.contains("right_m=")),
        "Canary 4a failed to catch FLAC stamp right-border protrusion; got: {bad:?}"
    );

    // 4b: Frame present with NO text (missing label)
    let h_empty = build_canary_ui(vec2(480.0, 200.0), None, |ui| {
        let stamp = Rect::from_min_size(pos2(40.0, 40.0), vec2(52.0, 24.0));
        ui.painter().rect_stroke(
            stamp,
            theme::RADIUS_CONTROL,
            Stroke::new(1.0, theme::Palette::INK.signal),
            egui::StrokeKind::Inside,
        );
    });
    let mut bad_empty = Vec::new();
    collect_stamp_glyph_clearance(&h_empty, "canary-4b", &["FLAC"], &mut bad_empty);
    assert!(
        bad_empty
            .iter()
            .any(|m| m.contains("[C4/H5]") && m.contains("has no matching format label text")),
        "Canary 4b failed to catch empty stamp frame; got: {bad_empty:?}"
    );
    assert!(
        bad_empty
            .iter()
            .any(|m| m.contains("[C4/H5]") && m.contains("expected format stamp \"FLAC\" missing")),
        "Canary 4b failed to report missing expected FLAC stamp; got: {bad_empty:?}"
    );

    // 4c: Frame present + "FLAC" text shifted completely away from the frame (+60 pt right)
    let h_detached = build_canary_ui(vec2(480.0, 200.0), None, |ui| {
        let stamp = Rect::from_min_size(pos2(40.0, 40.0), vec2(52.0, 24.0));
        ui.painter().rect_stroke(
            stamp,
            theme::RADIUS_CONTROL,
            Stroke::new(1.0, theme::Palette::INK.signal),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            pos2(stamp.right() + 60.0, stamp.center().y),
            Align2::LEFT_CENTER,
            "FLAC",
            egui::FontId::proportional(12.0),
            Color32::WHITE,
        );
    });
    let mut bad_detached = Vec::new();
    collect_stamp_glyph_clearance(&h_detached, "canary-4c", &["FLAC"], &mut bad_detached);
    assert!(
        bad_detached
            .iter()
            .any(|m| m.contains("[C4/H5]") && m.contains("has no matching format label text")),
        "Canary 4c failed to catch detached FLAC text leaving frame unmatched; got: {bad_detached:?}"
    );
    assert!(
        bad_detached
            .iter()
            .any(|m| m.contains("[C4/H5]") && m.contains("expected format stamp \"FLAC\" missing")),
        "Canary 4c failed to report missing matched FLAC stamp; got: {bad_detached:?}"
    );
}

/// Canary 5 (H6): Both H6 ScrollBar defects MUST be detected:
/// (a) A `Role::ScrollBar` pushed past the right edge of the viewport (R1 defect)
/// (b) An egui default floating `Role::ScrollBar` whose handle disappears after `PointerGone`.
#[test]
fn canary_5_h6_offscreen_or_clipped_scrollbar_is_detected() {
    // 5a: ScrollBar pushed past screen.right() (320 pt) when a container expands past the viewport (R1).
    let mut h_off = build_canary_ui(vec2(320.0, 240.0), None, |ui| {
        let oversized = Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 200.0));
        ui.scope_builder(UiBuilder::new().max_rect(oversized), |ui| {
            ui.set_clip_rect(oversized);
            ui.spacing_mut().scroll = theme::scroll_style();
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .max_width(500.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.allocate_exact_size(vec2(480.0, 600.0), Sense::hover());
                });
        });
    });
    h_off.run();
    h_off.event(egui::Event::PointerGone);
    h_off.run_steps(2);
    let off_bar = h_off
        .query_all_by_role(Role::ScrollBar)
        .next()
        .expect("Canary 5a setup must produce a Role::ScrollBar node")
        .rect();
    let mut bad_off = Vec::new();
    collect_visible_scrollbars_inside_viewport(&h_off, "canary-5a", &mut bad_off);
    assert!(
        bad_off
            .iter()
            .any(|m| m.contains("[C6/H6]") && m.contains("outside viewport")),
        "Canary 5a failed to catch offscreen ScrollBar (bar={off_bar:?}); got: {bad_off:?}"
    );

    // 5b: Default floating ScrollBar (invisible when resting after PointerGone).
    let mut h_float = build_canary_ui(vec2(320.0, 240.0), None, |ui| {
        ui.spacing_mut().scroll = egui::style::ScrollStyle::floating();
        egui::ScrollArea::vertical()
            .max_height(140.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.allocate_exact_size(vec2(260.0, 600.0), Sense::hover());
            });
    });
    h_float.run();
    h_float.event(egui::Event::PointerGone);
    h_float.run_steps(10);
    let mut bad_float = Vec::new();
    collect_visible_scrollbars_inside_viewport(&h_float, "canary-5b", &mut bad_float);
    assert!(
        bad_float
            .iter()
            .any(|m| m.contains("[C6/H6]") && m.contains("no visible painted handle")),
        "Canary 5b failed to catch invisible floating ScrollBar after PointerGone; got: {bad_float:?}"
    );
}

/// Canary 6 (H7): Text painted on a background sheet that is covered by an opaque foreground
/// drawer MUST NOT be reported by `visible_painted_texts_in_exposed_region` (even though
/// AccessKit still reports the node).
#[test]
fn canary_6_h7_text_occluded_by_opaque_foreground_drawer_is_not_counted_visible() {
    let h = build_canary_ui(vec2(480.0, 360.0), None, |ui| {
        // Background sheet text at x = 220 (will be occluded by the foreground drawer)
        ui.painter().text(
            pos2(220.0, 120.0),
            Align2::LEFT_TOP,
            "HiddenPreviewValue",
            egui::FontId::proportional(14.0),
            Color32::WHITE,
        );
        // Exposed text at x = 20 (strictly left of the drawer)
        ui.painter().text(
            pos2(20.0, 120.0),
            Align2::LEFT_TOP,
            "ExposedPreviewValue",
            egui::FontId::proportional(14.0),
            Color32::WHITE,
        );
        // Opaque foreground drawer covering x = 160..480
        egui::Area::new(egui::Id::unique("canary-drawer"))
            .fixed_pos(pos2(160.0, 0.0))
            .order(Order::Foreground)
            .show(ui.ctx(), |ui| {
                let rect = Rect::from_min_size(pos2(160.0, 0.0), vec2(320.0, 360.0));
                ui.allocate_exact_size(rect.size(), Sense::hover());
                ui.painter()
                    .rect_filled(rect, 0, theme::Palette::INK.bg_surface);
            });
    });

    // Even if a buggy caller passes exposed_right = 480 (full screen), occlusion detection must
    // exclude HiddenPreviewValue because the opaque foreground drawer paints over it.
    let visible = visible_painted_texts_in_exposed_region(&h, 480.0, 320.0);
    assert!(
        visible.iter().any(|(t, _, _)| t == "ExposedPreviewValue"),
        "Canary 6 should still see genuinely exposed text; got: {visible:?}"
    );
    assert!(
        !visible.iter().any(|(t, _, _)| t == "HiddenPreviewValue"),
        "Canary 6 failed: occluded text behind opaque foreground drawer was reported visible: {visible:?}"
    );
}

/// Canary 7 (Overlap): A label overlapping a button AND a label overlapping a `Role::ColumnHeader`
/// MUST be detected by `collect_no_overlap_controls_labels_headers`.
#[test]
fn canary_7_overlap_label_or_warning_on_header_or_control_is_detected() {
    let mut h = build_canary_ui(vec2(480.0, 240.0), None, |ui| {
        // Put a button and an overlapping label at the same coordinates
        let r = Rect::from_min_size(pos2(40.0, 40.0), vec2(120.0, 32.0));
        ui.put(r, egui::Button::new("ActionBtn"));
        let overlap_r = Rect::from_min_size(pos2(10.0, 48.0), vec2(160.0, 20.0));
        ui.put(overlap_r, egui::Label::new("OverlappingLongLabelText"));

        // Put a ColumnHeader and an overlapping warning label
        let hdr_r = Rect::from_min_size(pos2(40.0, 120.0), vec2(200.0, 28.0));
        let mut hdr_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(hdr_r)
                .accessibility_role(Role::ColumnHeader),
        );
        let (_, resp) = hdr_ui.allocate_exact_size(hdr_r.size(), Sense::hover());
        resp.widget_info(|| egui::WidgetInfo::labeled(Role::ColumnHeader, true, "タイトル"));
        let warn_r = Rect::from_min_size(pos2(20.0, 124.0), vec2(260.0, 24.0));
        ui.put(warn_r, egui::Label::new("WarningCollidingWithHeader"));
    });
    h.run();

    let mut bad = Vec::new();
    collect_no_overlap_controls_labels_headers(&h, "canary-7", &mut bad);
    assert!(
        bad.iter()
            .any(|m| m.contains("[C5]") && m.contains("OverlappingLongLabelText")),
        "Canary 7a failed to catch label overlapping button; got: {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[C5]") && m.contains("WarningCollidingWithHeader")),
        "Canary 7b failed to catch warning overlapping column header; got: {bad:?}"
    );
}

/// Canary 8 (H10): Simulates the Round 4 regression where `scroll_to_me()` fires during a 60 fps
/// primary pointer hold on a partly hidden `TextEdit`, shifting the field under the held mouse
/// button, causing accidental drag-selection and overwriting existing characters when `'Z'` is
/// typed — proving BOTH the shift AND the exact mainline `verify_click_hold_typed_without_overwrite`
/// judgment reject it (and also proving unfocused/no-op input where `'Z'` is never inserted is rejected).
#[test]
fn canary_8_h10_60fps_click_hold_scroll_selection_regression_is_detected() {
    // 8a: Verify the mainline assertion rejects unfocused/no-op input where 'Z' was never inserted!
    assert!(
        verify_click_hold_typed_without_overwrite("Nayu", 'Z', "Nayu").is_err(),
        "mainline H10 judgment MUST reject when 'Z' was never inserted"
    );
    assert!(
        verify_click_hold_typed_without_overwrite("Nayu", 'Z', "NaZyu").is_ok(),
        "mainline H10 judgment must accept exact single-char insertion"
    );

    // 8b: Inject the Round 4 scroll_to_me bug and run the full press -> hold 6 frames -> release -> type 'Z' sequence.
    let mut text = "Nayu".to_owned();
    let mut h = build_canary_ui(vec2(320.0, 140.0), Some(1.0 / 60.0), move |ui| {
        egui::ScrollArea::vertical()
            .max_height(100.0)
            .show(ui, |ui| {
                ui.allocate_exact_size(vec2(260.0, 56.0), Sense::hover());
                let lbl = ui.label("アーティスト").id;
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut text)
                            .desired_width(200.0)
                            .min_size(vec2(200.0, 32.0)),
                    )
                    .labelled_by(lbl);
                // Inject the exact Round 4 bug: unconditionally scroll_to_me on gained_focus!
                if resp.gained_focus() {
                    resp.scroll_to_me(Some(egui::Align::Center));
                }
                ui.allocate_exact_size(vec2(260.0, 120.0), Sense::hover());
            });
    });
    h.run();

    let before = h
        .query_all_by_role(Role::TextInput)
        .next()
        .expect("input")
        .rect();
    assert!(
        before.top() < 104.0 && before.bottom() > 108.0,
        "Canary 8 setup: field {before:?} should straddle the ScrollArea bottom edge (~108)"
    );
    let at = pos2(before.left() + 14.0, before.top() + 4.0);
    h.hover_at(at);
    h.event(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(6);
    let during_hold = h
        .query_all_by_role(Role::TextInput)
        .next()
        .expect("input")
        .rect();
    assert_ne!(
        during_hold, before,
        "Canary 8 must observe the field shifting under the held pointer when the Round 4 bug is injected"
    );
    // Complete the exact mainline release + type 'Z' sequence and verify the mainline judgment catches the overwrite!
    h.event(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(30);
    h.event(egui::Event::Text("Z".into()));
    h.run_steps(15);
    let value = h
        .query_all_by_role(Role::TextInput)
        .next()
        .expect("input")
        .accesskit_node()
        .value()
        .unwrap_or_default()
        .to_owned();
    assert!(
        verify_click_hold_typed_without_overwrite("Nayu", 'Z', &value).is_err(),
        "Canary 8 mainline H10 judgment MUST reject the drag-selected overwrite; got {value:?}"
    );
}

/// Negative test (Must-Fix #2, H4): Proves `verify_scroll_reached_bottom` FAILS when a scrollable
/// region has only been scrolled partway (not reaching bottom handle limit or final row sentinel),
/// and PASSES once scrolled all the way to the actual bottom.
#[test]
fn canary_h4_scroll_bottom_check_fails_when_only_scrolled_midway() {
    let mut h = build_canary_ui(vec2(320.0, 240.0), None, |ui| {
        ui.spacing_mut().scroll = theme::scroll_style();
        egui::ScrollArea::vertical()
            .max_height(160.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for i in 1..=60 {
                    ui.label(format!("ROW_{i:04}"));
                }
            });
    });
    h.run();
    let pt = pos2(120.0, 80.0);

    // Scroll only partway down (far short of row 60 and scrollbar track bottom).
    h.hover_at(pt);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: vec2(0.0, -200.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    h.run_steps(10);
    h.event(egui::Event::PointerGone);
    h.run_steps(2);

    let mut bad_mid = Vec::new();
    let reached_mid =
        verify_scroll_reached_bottom(&h, "canary-h4-mid", pt, Some("ROW_0060"), &mut bad_mid);
    assert!(!reached_mid, "midway scroll MUST fail H4 bottom check");
    assert!(
        bad_mid
            .iter()
            .any(|m| m.contains("[C11/H4]") && m.contains("did not reach bottom")),
        "expected H4 handle-not-at-bottom error; got: {bad_mid:?}"
    );
    assert!(
        bad_mid
            .iter()
            .any(|m| m.contains("[C11/H4]") && m.contains("ROW_0060")),
        "expected H4 missing bottom sentinel error; got: {bad_mid:?}"
    );

    // Now scroll genuinely to the bottom and verify both handle and ROW_0060 pass.
    for _ in 0..8 {
        h.hover_at(pt);
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -2000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(10);
    }
    h.event(egui::Event::PointerGone);
    h.run_steps(2);
    let mut bad_bot = Vec::new();
    let reached_bot =
        verify_scroll_reached_bottom(&h, "canary-h4-bot", pt, Some("ROW_0060"), &mut bad_bot);
    assert!(
        reached_bot && bad_bot.is_empty(),
        "genuine bottom scroll must pass H4 check; got: {bad_bot:?}"
    );
}

/// Negative test (Must-Fix #3, H9): Proves `collect_b3_all_parts_4px_grid` catches BOTH vertical
/// (top-to-bottom gap < 4 px, including gap == 0) AND horizontal (left-to-right gap < 4 px)
/// touching controls, while accepting 4 px gaps on both axes.
#[test]
fn canary_h9_vertical_and_horizontal_adjacent_control_spacing_is_detected() {
    // Stacked vertically with 0 px gap (same x range) -> MUST fail vertically!
    let mut h_vert = build_canary_ui(vec2(480.0, 240.0), None, |ui| {
        ui.put(
            Rect::from_min_size(pos2(40.0, 40.0), vec2(120.0, 32.0)),
            egui::Button::new("TopBtn"),
        );
        ui.put(
            Rect::from_min_size(pos2(40.0, 72.0), vec2(120.0, 32.0)),
            egui::Button::new("BottomBtnZeroGap"),
        );
    });
    h_vert.run();
    let mut bad_vert = Vec::new();
    collect_b3_all_parts_4px_grid(&h_vert, "canary-h9-v", &mut bad_vert);
    assert!(
        bad_vert.iter().any(|m| {
            m.contains("[C10/H9]")
                && m.contains("vertically")
                && m.contains("TopBtn")
                && m.contains("BottomBtnZeroGap")
        }),
        "Canary H9 failed to detect vertically touching controls (v_gap=0); got: {bad_vert:?}"
    );

    // Side-by-side horizontally with 2 px gap -> MUST fail horizontally!
    let mut h_horiz = build_canary_ui(vec2(480.0, 240.0), None, |ui| {
        ui.put(
            Rect::from_min_size(pos2(40.0, 40.0), vec2(120.0, 32.0)),
            egui::Button::new("LeftBtn"),
        );
        ui.put(
            Rect::from_min_size(pos2(162.0, 40.0), vec2(120.0, 32.0)),
            egui::Button::new("RightBtn2pxGap"),
        );
    });
    h_horiz.run();
    let mut bad_horiz = Vec::new();
    collect_b3_all_parts_4px_grid(&h_horiz, "canary-h9-h", &mut bad_horiz);
    assert!(
        bad_horiz.iter().any(|m| {
            m.contains("[C10/H9]")
                && m.contains("horizontally")
                && m.contains("LeftBtn")
                && m.contains("RightBtn2pxGap")
        }),
        "Canary H9 failed to detect horizontally touching controls (h_gap=2); got: {bad_horiz:?}"
    );

    // 4 px gaps on BOTH axes -> MUST pass!
    let mut h_ok = build_canary_ui(vec2(480.0, 240.0), None, |ui| {
        ui.put(
            Rect::from_min_size(pos2(40.0, 40.0), vec2(120.0, 32.0)),
            egui::Button::new("OkTopLeft"),
        );
        ui.put(
            Rect::from_min_size(pos2(40.0, 76.0), vec2(120.0, 32.0)),
            egui::Button::new("OkBottomLeft"),
        );
        ui.put(
            Rect::from_min_size(pos2(164.0, 40.0), vec2(120.0, 32.0)),
            egui::Button::new("OkTopRight"),
        );
    });
    h_ok.run();
    let mut bad_ok = Vec::new();
    collect_b3_all_parts_4px_grid(&h_ok, "canary-h9-ok", &mut bad_ok);
    assert!(
        !bad_ok.iter().any(|m| m.contains("[C10/H9]")),
        "4 px vertical & horizontal spacing must pass H9; got: {bad_ok:?}"
    );
}

/// Negative test (Must-Fix #4, H10): Proves real-pointer click (`click_control_real_pointer`) does
/// NOT bypass hit-testing when an opaque foreground overlay covers a button (unlike `click_accesskit()`).
#[test]
fn canary_h10_real_pointer_click_is_blocked_by_foreground_overlay() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let clicked = Arc::new(AtomicBool::new(false));
    let clicked_cb = Arc::clone(&clicked);
    let mut h = build_canary_ui(vec2(320.0, 200.0), None, move |ui| {
        let btn_rect = Rect::from_min_size(pos2(40.0, 40.0), vec2(120.0, 32.0));
        if ui.put(btn_rect, egui::Button::new("CoveredBtn")).clicked() {
            clicked_cb.store(true, Ordering::SeqCst);
        }
        // Opaque foreground overlay directly covering CoveredBtn and absorbing pointer clicks.
        egui::Area::new(egui::Id::unique("blocking-overlay"))
            .fixed_pos(pos2(20.0, 20.0))
            .order(Order::Foreground)
            .show(ui.ctx(), |ui| {
                let r = Rect::from_min_size(pos2(20.0, 20.0), vec2(200.0, 120.0));
                ui.allocate_exact_size(r.size(), Sense::click());
                ui.painter()
                    .rect_filled(r, 0, theme::Palette::INK.bg_surface);
            });
    });
    h.run();

    let mut bad = Vec::new();
    let _ = click_control_real_pointer(
        &mut h,
        Role::Button,
        "CoveredBtn",
        "canary-h10-ov",
        &mut bad,
    );
    assert!(
        !clicked.load(Ordering::SeqCst),
        "real pointer click MUST NOT fire a button covered by a foreground overlay"
    );
}

// ============================================================================
// 7. Coverage Meta-Tests, H12 Contract, and Full-Source C8 Static Audit (§5.2 #2)
// ============================================================================

/// Independent set-equality & duplicate check (Should-Fix #1): verifies `actual` contains ZERO
/// duplicates and matches `expected` as an exact set (replacing one variant with a duplicate fails).
fn validate_unique_enum_set<T: Eq + std::fmt::Debug + Copy>(
    name: &str,
    expected: &[T],
    actual: &[T],
) -> Result<(), String> {
    let mut seen = Vec::with_capacity(actual.len());
    for item in actual {
        if seen.contains(item) {
            return Err(format!("{name}: duplicate entry {item:?}"));
        }
        seen.push(*item);
    }
    let missing: Vec<&T> = expected.iter().filter(|e| !seen.contains(e)).collect();
    let extra: Vec<&T> = seen.iter().filter(|a| !expected.contains(a)).collect();
    if !missing.is_empty() || !extra.is_empty() {
        return Err(format!(
            "{name}: set mismatch (missing={missing:?}, extra={extra:?})"
        ));
    }
    Ok(())
}

/// Coverage Meta-Test (Matrix v2.1 §4): Compile-time exhaustive matches AND independent no-
/// duplicate assertions guarantee that every `ToolKind` (6), `OutputFormatKind` (4), `ThemeMode` (3),
/// `theme::ZOOM_STEPS` (4), `Run` (5), `MetadataPhase` (8), `ConvertViewMode` (2), `AppMode` (2),
/// `PlaybackStatus` (5), `PlaybackMode` (3), `ActivePlaybackContext` (3), `Region` (7),
/// `ScreenId` (38), `DataProfile` (8, incl. D8), and `VIEWPORTS` (10) is registered uniquely and
/// completely in Matrix v2.1.
#[test]
fn meta_matrix_v2_1_covers_all_enums_viewports_themes_profiles_and_screens() {
    // 1. All 38 ScreenIds uniquely registered in MATRIX_TABLE
    assert_eq!(ScreenId::ALL.len(), 38);
    assert_eq!(MATRIX_TABLE.len(), 38);
    let table_screens: Vec<ScreenId> = MATRIX_TABLE.iter().map(|e| e.screen).collect();
    validate_unique_enum_set("MATRIX_TABLE screens", &ScreenId::ALL, &table_screens)
        .unwrap_or_else(|e| panic!("{e}"));

    let mut seen_profiles = BTreeSet::new();
    for entry in MATRIX_TABLE {
        assert!(
            !entry.profiles.is_empty(),
            "ScreenId {} has empty profiles",
            entry.screen.code()
        );
        let mut entry_profiles = BTreeSet::new();
        for &p in entry.profiles {
            assert!(
                entry_profiles.insert(p),
                "duplicate profile {p:?} in ScreenId {}",
                entry.screen.code()
            );
            seen_profiles.insert(p);
        }
    }
    assert_eq!(seen_profiles.len(), DataProfile::ALL.len());
    assert!(
        seen_profiles.contains(&DataProfile::D8),
        "Matrix v2.1 MUST register D8 realistic unorganized data profile"
    );
    // SC-15 is narrow-only (< 900 pt), while all other 37 screens cover all 10 viewports.
    let narrow_only_screens: Vec<ScreenId> = MATRIX_TABLE
        .iter()
        .filter(|e| e.narrow_only)
        .map(|e| e.screen)
        .collect();
    assert_eq!(narrow_only_screens, vec![ScreenId::Sc15]);
    assert_eq!(
        VIEWPORTS.iter().filter(|vp| vp.is_narrow()).count(),
        5,
        "Matrix v2.1 expects 5 narrow viewports (V1, V2, V3, V4, V8)"
    );

    // 2. All 10 Viewports uniquely registered & cover every `theme::ZOOM_STEPS` value
    assert_eq!(VIEWPORTS.len(), 10);
    let vp_ids: Vec<&str> = VIEWPORTS.iter().map(|v| v.id).collect();
    validate_unique_enum_set(
        "VIEWPORTS",
        &["V1", "V2", "V3", "V4", "V5", "V6", "V7", "V8", "V9", "V10"],
        &vp_ids,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    for &step in &theme::ZOOM_STEPS {
        assert!(
            VIEWPORTS.iter().any(|vp| (vp.zoom - step).abs() < 0.001),
            "ZOOM_STEPS value {step} is missing from VIEWPORTS"
        );
    }

    // 3. Independent exhaustive expected set + duplicate check on `ToolKind` (6)
    let expected_tools = [
        ToolKind::FilenameToTag,
        ToolKind::TextList,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];
    for t in expected_tools {
        // Compile-time guard: adding a variant to ToolKind breaks this match!
        match t {
            ToolKind::FilenameToTag
            | ToolKind::TextList
            | ToolKind::AutoNumber
            | ToolKind::TagToTag
            | ToolKind::TagToFilename
            | ToolKind::ReplaceClean => {}
        }
    }
    validate_unique_enum_set("MATRIX_TOOLS", &expected_tools, &MATRIX_TOOLS)
        .unwrap_or_else(|e| panic!("{e}"));
    // Negative check (Should-Fix #1): replacing 1 tool with a duplicate MUST fail even with len == 6!
    let dup_tools = [
        ToolKind::FilenameToTag,
        ToolKind::FilenameToTag,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];
    assert!(
        validate_unique_enum_set("MATRIX_TOOLS", &expected_tools, &dup_tools).is_err(),
        "duplicate replacement in MATRIX_TOOLS MUST fail independent enum check"
    );

    // 4. Independent exhaustive expected set + duplicate check on `OutputFormatKind` (4)
    let expected_formats = [
        OutputFormatKind::Wav,
        OutputFormatKind::Mp3,
        OutputFormatKind::Ogg,
        OutputFormatKind::Flac,
    ];
    for f in expected_formats {
        match f {
            OutputFormatKind::Wav
            | OutputFormatKind::Mp3
            | OutputFormatKind::Ogg
            | OutputFormatKind::Flac => {}
        }
    }
    validate_unique_enum_set("MATRIX_FORMATS", &expected_formats, &MATRIX_FORMATS)
        .unwrap_or_else(|e| panic!("{e}"));
    let dup_formats = [
        OutputFormatKind::Wav,
        OutputFormatKind::Wav,
        OutputFormatKind::Ogg,
        OutputFormatKind::Flac,
    ];
    assert!(
        validate_unique_enum_set("MATRIX_FORMATS", &expected_formats, &dup_formats).is_err(),
        "duplicate replacement in MATRIX_FORMATS MUST fail independent enum check"
    );

    // 5. Exhaustive compile-time match on `ThemeMode` (Ink & Paper uniquely in matrix, System resolves)
    let matrix_theme_modes: Vec<ThemeMode> = THEMES.iter().map(|t| t.mode).collect();
    validate_unique_enum_set(
        "THEMES",
        &[ThemeMode::Ink, ThemeMode::Paper],
        &matrix_theme_modes,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    for mode in ThemeMode::ALL {
        match mode {
            ThemeMode::Ink | ThemeMode::Paper => {
                assert!(THEMES.iter().any(|t| t.mode == mode));
            }
            ThemeMode::System => {
                assert_eq!(mode.to_preference(), egui::ThemePreference::System);
            }
        }
    }

    // 6. Exhaustive compile-time match on `Run` (5 variants all covered by SC-01..SC-13)
    let seen_screens: BTreeSet<ScreenId> = table_screens.into_iter().collect();
    let run_screen = |r: Run| match r {
        Run::Idle => ScreenId::Sc03,
        Run::Planning => ScreenId::Sc12,
        Run::Ready => ScreenId::Sc11,
        Run::Running => ScreenId::Sc12,
        Run::Stopping => ScreenId::Sc12,
    };
    for r in [
        Run::Idle,
        Run::Planning,
        Run::Ready,
        Run::Running,
        Run::Stopping,
    ] {
        assert!(seen_screens.contains(&run_screen(r)));
    }

    // 7. Exhaustive compile-time match on `MetadataPhase` (8 variants all covered by SM-01..SM-13)
    let sample_phases: [MetadataPhase; 8] = [
        MetadataPhase::Idle,
        MetadataPhase::Scanning { done: 0, total: 1 },
        MetadataPhase::PlanningSave,
        MetadataPhase::PreviewingSave(Box::new(BatchEditPlan {
            items: Vec::new(),
            affected_count: 0,
            unchanged_count: 0,
            rename_count: 0,
            c2pa_removal_count: 0,
            warnings: Vec::new(),
            options: BatchEditOptions::default(),
        })),
        MetadataPhase::Saving {
            done: 0,
            total: 1,
            stop_requested: false,
        },
        MetadataPhase::Undoing {
            batch_id: String::new(),
        },
        MetadataPhase::PreparingArtwork,
        MetadataPhase::ExtractingArtwork,
    ];
    for phase in &sample_phases {
        let mapped = match phase {
            MetadataPhase::Idle => ScreenId::Sm03,
            MetadataPhase::PreviewingSave(_) => ScreenId::Sm12,
            MetadataPhase::Scanning { .. }
            | MetadataPhase::PlanningSave
            | MetadataPhase::Saving { .. }
            | MetadataPhase::Undoing { .. }
            | MetadataPhase::PreparingArtwork
            | MetadataPhase::ExtractingArtwork => ScreenId::Sm13,
        };
        assert!(seen_screens.contains(&mapped));
    }

    // 8. Exhaustive compile-time match on `ConvertViewMode` (2 variants) & `AppMode` (2 variants)
    for cm in [
        super::ConvertViewMode::ConvertFocus,
        super::ConvertViewMode::TagAdjust,
    ] {
        let mapped = match cm {
            super::ConvertViewMode::ConvertFocus => ScreenId::Sc03,
            super::ConvertViewMode::TagAdjust => ScreenId::Sc05,
        };
        assert!(seen_screens.contains(&mapped));
    }
    for am in [AppMode::Convert, AppMode::Metadata] {
        let mapped = match am {
            AppMode::Convert => ScreenId::Sc01,
            AppMode::Metadata => ScreenId::Sm01,
        };
        assert!(seen_screens.contains(&mapped));
    }

    // 9. Exhaustive compile-time match on `PlaybackStatus` (5), `PlaybackMode` (3),
    //    `ActivePlaybackContext` (3), and `keyboard::Region` (7, incl. `Region::Playback`) (Matrix v2.1).
    {
        use crate::session::playback::{ActivePlaybackContext, PlaybackMode, PlaybackStatus};

        let pb_statuses = [
            PlaybackStatus::Stopped,
            PlaybackStatus::Loading,
            PlaybackStatus::Playing,
            PlaybackStatus::Paused,
            PlaybackStatus::Error(ProcessingError::from(&AppError::PlaybackNoDevice)),
        ];
        for st in &pb_statuses {
            let mapped = match st {
                PlaybackStatus::Stopped => ScreenId::Sc03,
                PlaybackStatus::Loading | PlaybackStatus::Playing | PlaybackStatus::Paused => {
                    ScreenId::Sc17
                }
                PlaybackStatus::Error(_) => ScreenId::Sc19,
            };
            assert!(seen_screens.contains(&mapped));
        }

        let pb_modes = [
            PlaybackMode::Before,
            PlaybackMode::AfterVirtual,
            PlaybackMode::AfterOutput(OutputFormatKind::Flac),
        ];
        for m in pb_modes {
            let mapped = match m {
                PlaybackMode::Before | PlaybackMode::AfterVirtual => ScreenId::Sc17,
                PlaybackMode::AfterOutput(_) => ScreenId::Sc18,
            };
            assert!(seen_screens.contains(&mapped));
        }

        let pb_contexts = [
            ActivePlaybackContext::ConvertQueued {
                source_id: EntryId(1),
                path: PathBuf::from("a.wav"),
                normalize: None,
                locked_settings: false,
            },
            ActivePlaybackContext::ConvertCompleted {
                source_id: EntryId(1),
                input_path: PathBuf::from("a.wav"),
                outputs: Vec::new(),
                selected_format: OutputFormatKind::Wav,
                normalize: None,
                timing: None,
            },
            ActivePlaybackContext::MetadataTrack {
                entry_id: MetadataEntryId(1),
                path: PathBuf::from("a.flac"),
                format: AudioFormat::Flac,
            },
        ];
        for ctx in &pb_contexts {
            let mapped = match ctx {
                ActivePlaybackContext::ConvertQueued { .. } => ScreenId::Sc17,
                ActivePlaybackContext::ConvertCompleted { .. } => ScreenId::Sc18,
                ActivePlaybackContext::MetadataTrack { .. } => ScreenId::Sm15,
            };
            assert!(seen_screens.contains(&mapped));
        }

        let expected_regions = [
            super::keyboard::Region::Header,
            super::keyboard::Region::Settings,
            super::keyboard::Region::Tools,
            super::keyboard::Region::Table,
            super::keyboard::Region::Inspector,
            super::keyboard::Region::Playback,
            super::keyboard::Region::ExecBar,
        ];
        for r in expected_regions {
            match r {
                super::keyboard::Region::Header
                | super::keyboard::Region::Settings
                | super::keyboard::Region::Tools
                | super::keyboard::Region::Table
                | super::keyboard::Region::Inspector
                | super::keyboard::Region::Playback
                | super::keyboard::Region::ExecBar => {}
            }
        }
        assert_eq!(super::keyboard::Region::ORDER, expected_regions);
    }
}

/// Negative meta-test (Must-Fix #1): Proves that omitting ANY single required `(V, T, S, D)` cell
/// OR ANY single mandatory Matrix v2.1 §2.4 sub-state (including v2.0 SC-15/SC-16 and v2.1
/// SC-17..SC-19 / SM-15 / D6 SC-17) causes `validate_matrix_coverage` to fail explicitly.
#[test]
fn meta_matrix_coverage_rejects_omitted_cell_or_substate() {
    let expected = expected_tier1_main_coverage();
    // Complete set passes.
    assert!(validate_matrix_coverage("meta-self", &expected, &expected).is_ok());

    // Wide viewport V6 must NOT expect narrow-only SC-15, while narrow V1 MUST expect SC-15/D8.
    assert!(
        !expected
            .cells
            .contains(&("V6", "T1", ScreenId::Sc15, DataProfile::D8)),
        "wide viewport V6 must not require narrow-only SC-15"
    );
    assert!(
        expected
            .cells
            .contains(&("V1", "T1", ScreenId::Sc15, DataProfile::D8)),
        "narrow viewport V1 must require SC-15/D8"
    );

    // Omitting any single (V, T, S, D) cell (inherited, v2.0, or v2.1 playback) MUST fail!
    for cell in [
        ("V4", "T1", ScreenId::Sc13, DataProfile::D1),
        ("V1", "T2", ScreenId::Sc15, DataProfile::D8),
        ("V6", "T1", ScreenId::Sc16, DataProfile::D8),
        ("V6", "T1", ScreenId::Sc17, DataProfile::D8),
        ("V4", "T2", ScreenId::Sc18, DataProfile::D3),
        ("V6", "T2", ScreenId::Sc19, DataProfile::D4),
        ("V1", "T1", ScreenId::Sm15, DataProfile::D2),
    ] {
        let mut missing_cell = expected.clone();
        assert!(missing_cell.cells.remove(&cell));
        let err = validate_matrix_coverage("meta-self", &expected, &missing_cell)
            .expect_err("omitting a required matrix cell MUST fail coverage validation");
        assert!(
            err.contains(cell.0) && err.contains(cell.2.code()),
            "error should name the missing cell {cell:?}; got: {err}"
        );
    }

    // Omitting any required sub-state (inherited, v2.0, or v2.1 playback) MUST fail!
    for (vp_id, th_id, sub) in [
        ("V6", "T1", RequiredSubstate::Sc12SingleFormatRunning),
        ("V6", "T2", RequiredSubstate::Sc05C2pa12Tracks),
        (
            "V4",
            "T1",
            RequiredSubstate::Sc08NarrowTagToFilenameOutputCandidate,
        ),
        ("V6", "T1", RequiredSubstate::Sc13CompletionDetailDrawer),
        ("V4", "T2", RequiredSubstate::Sc15NarrowSettingsDrawer),
        (
            "V6",
            "T2",
            RequiredSubstate::Sc16PostDoneCustomDirRetryAndRequeue,
        ),
        (
            "V6",
            "T1",
            RequiredSubstate::Sc17BeforeCutLinesAndAfterVirtualFade,
        ),
        ("V6", "T2", RequiredSubstate::Sc17ForegroundDrawerShrunkDock),
        (
            "V4",
            "T1",
            RequiredSubstate::Sc18FourFormatDropdownAndDetailDrawer,
        ),
        (
            "V6",
            "T1",
            RequiredSubstate::Sc19DeviceAndMissingFileErrorRecovery,
        ),
        (
            "V4",
            "T2",
            RequiredSubstate::Sm15SimplePlaybackAllFormatsAndRailClearance,
        ),
    ] {
        let mut missing_sub = expected.clone();
        assert!(missing_sub.substates.remove(&(vp_id, th_id, sub)));
        let err = validate_matrix_coverage("meta-self", &expected, &missing_sub)
            .expect_err("omitting a mandatory sub-state MUST fail coverage validation");
        assert!(
            err.contains(vp_id) && err.contains(&format!("{sub:?}")),
            "error should name the missing substate {sub:?}; got: {err}"
        );
    }

    // D6 coverage also rejects omitting a single D6 cell (incl. SC-17) or bottom-reach substate!
    let expected_d6 = expected_tier1_d6_coverage();
    assert!(validate_matrix_coverage("meta-d6", &expected_d6, &expected_d6).is_ok());
    let mut missing_d6_bot = expected_d6.clone();
    assert!(missing_d6_bot.substates.remove(&(
        "V6",
        "T1",
        RequiredSubstate::D6Sc11ScrollBottomReached
    )));
    let err_d6 = validate_matrix_coverage("meta-d6", &expected_d6, &missing_d6_bot)
        .expect_err("omitting D6Sc11ScrollBottomReached MUST fail D6 coverage validation");
    assert!(err_d6.contains("D6Sc11ScrollBottomReached"));

    let mut missing_d6_sc17 = expected_d6.clone();
    assert!(missing_d6_sc17.substates.remove(&(
        "V6",
        "T2",
        RequiredSubstate::D6Sc17Playing1000TracksScroll
    )));
    let err_d6_sc17 = validate_matrix_coverage("meta-d6", &expected_d6, &missing_d6_sc17)
        .expect_err("omitting D6Sc17Playing1000TracksScroll MUST fail D6 coverage validation");
    assert!(err_d6_sc17.contains("D6Sc17Playing1000TracksScroll"));
}

/// H12 Harness Contract Test (Must-Fix #4):
/// 1. `Harness::builder()` keeps default `max_steps = 4`.
/// 2. Mainline `wait_metadata_worker_fail_fast_with_timeout` / `try_wait_metadata_worker`
///    explicitly FAILS when `MetadataWorker` is genuinely busy past the deadline (never swallows timeout).
#[test]
fn h12_harness_contracts_keep_max_steps_4_and_fail_fast_worker_timeout() {
    struct AlwaysRepaint;
    impl egui::Plugin for AlwaysRepaint {
        fn debug_name(&self) -> &'static str {
            "h12_always_repaint"
        }
        fn on_end_pass(&mut self, ui: &mut egui::Ui) {
            ui.ctx().request_repaint();
        }
    }
    let mut h = Harness::builder()
        .with_size(vec2(720.0, 560.0))
        .build_eframe(|cc| super::App::new(cc));
    h.ctx.add_plugin(AlwaysRepaint);
    let err = h
        .try_run()
        .expect_err("default Harness must reject non-settling repaints at max_steps = 4");
    assert_eq!(err.max_steps, 4);

    // Idle worker reports idle immediately.
    let mut h_worker = build_app(VIEWPORTS[0], THEMES[0]);
    assert!(
        h_worker
            .state()
            .metadata_worker
            .wait_idle(Duration::from_millis(50)),
        "idle worker must report idle immediately"
    );

    // Deterministic timeout proof (Should-fix 5 / H12): hold the worker at the test gate while
    // a real MetadataEffect is in flight so timeout behavior is proven regardless of CPU speed.
    let min_rev = h_worker.state().metadata.revision() + 1;
    let pause = h_worker.state().metadata_worker.pause_for_test();
    h_worker
        .state()
        .metadata_worker
        .execute(MetadataEffect::ListHistory);

    // 1. Mainline timeout helper MUST return explicit timeout error while worker is held busy.
    let timeout_err =
        try_wait_metadata_worker(&mut h_worker, Some(min_rev), Duration::from_millis(5))
            .expect_err("mainline wait MUST explicitly fail when worker stays busy past deadline");
    assert!(
        timeout_err.contains("timed out waiting for MetadataWorker"),
        "expected explicit MetadataWorker timeout message; got: {timeout_err}"
    );

    // 2. Panicking fail-fast wrapper MUST panic deterministically while worker is held busy.
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_metadata_worker_fail_fast_with_timeout(
            &mut h_worker,
            min_rev,
            Duration::from_millis(5),
        );
    }));
    assert!(
        panic_res.is_err(),
        "wait_metadata_worker_fail_fast_with_timeout MUST panic when deadline expires while busy"
    );

    // 3. Releasing the test gate lets the real job complete cleanly without hanging.
    drop(pause);
    wait_metadata_worker_idle(&mut h_worker);

    // 4. Multi-slice wait succeeds cleanly when the worker finishes across slice boundaries
    //    (> METADATA_WORKER_WAIT_SLICE) without false timeout.
    let min_rev_delayed = h_worker.state().metadata.revision() + 1;
    let delayed_pause = h_worker.state().metadata_worker.pause_for_test();
    h_worker
        .state()
        .metadata_worker
        .execute(MetadataEffect::ListHistory);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(METADATA_WORKER_WAIT_SLICE + Duration::from_millis(30));
            drop(delayed_pause);
        });
        try_wait_metadata_worker(
            &mut h_worker,
            Some(min_rev_delayed),
            METADATA_WORKER_DEFAULT_TIMEOUT,
        )
        .expect("chunked MetadataWorker wait must complete cleanly once worker finishes");
    });

    // 5. Idle worker that did not advance revision still fails fast.
    let unreachable_rev = h_worker.state().metadata.revision() + 1;
    let short_err = try_wait_metadata_worker(
        &mut h_worker,
        Some(unreachable_rev),
        Duration::from_millis(50),
    )
    .expect_err("idle worker short of expected revision must fail fast");
    assert!(
        short_err.contains("MetadataWorker stopped short of expected revision"),
        "expected revision shortfall message; got: {short_err}"
    );
}

#[test]
fn h12_bounded_matrix_runner_caps_parallelism_and_preserves_all_jobs() {
    assert_eq!(matrix_worker_count_for(0, 4, None), 0);
    assert_eq!(matrix_worker_count_for(20, 0, None), 1);
    assert_eq!(matrix_worker_count_for(20, 1, None), 1);
    assert_eq!(matrix_worker_count_for(20, 2, None), 2);
    assert_eq!(matrix_worker_count_for(20, 4, None), 4);
    assert_eq!(matrix_worker_count_for(20, 24, None), 20);
    assert_eq!(matrix_worker_count_for(10, 24, None), 10);
    assert_eq!(matrix_worker_count_for(20, 24, Some(2)), 2);
    assert_eq!(matrix_worker_count_for(20, 2, Some(8)), 2);
    assert_eq!(matrix_worker_count_for(20, 4, Some(0)), 4);

    let mut out = run_matrix_jobs_bounded((0_usize..20).collect(), |x| x * 3 + 1);
    out.sort_unstable();
    let expected: Vec<usize> = (0_usize..20).map(|x| x * 3 + 1).collect();
    assert_eq!(out, expected);

    let panic_res = std::panic::catch_unwind(|| {
        run_matrix_jobs_bounded((0_usize..8).collect(), |x| {
            assert!(x != 3, "intentional bounded-runner panic canary");
            x
        })
    });
    assert!(
        panic_res.is_err(),
        "run_matrix_jobs_bounded must propagate worker panics"
    );
}

/// Static C8 Full-Source Audit (§0 #3, §7.3):
/// Scans EVERY production source file in `src/ui/*.rs` (including ALL of `src/ui/mod.rs` past
/// `#[cfg(test)] mod tests;`, fixing the `strip_comments_and_tests` early-break quirk) and
/// forbids middot/bullet info chains (`·`, `•`, ` ・ `) and non-diff arrow chains in UI strings.
#[test]
fn c8_full_ui_source_scan_forbids_middot_and_arrow_info_chains() {
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
    let string_re = Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();

    // Known legitimate before->after diff / conversion arrow literals (never multi-item info chains).
    let is_allowed_arrow = |lit: &str| -> bool {
        matches!(
            lit,
            r#""{} → {}""#
                | r#""{} → {}（{reduction}）""#
                | r#""ファイル名 {before} → {after}""#
                | r#""{label}  {before} → {after}""#
                | r#""ジャケット {} → {}""#
                | r#""{before} → {after}""#
                | r#"" → ""#
                | r#""全角英数 → 半角""#
                | r#""半角カナ → 全角""#
        )
    };

    let mut scanned_files = 0usize;
    let mut violations = Vec::new();

    let mut entries: Vec<PathBuf> = fs::read_dir(&ui_dir)
        .expect("read src/ui")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"))
        .collect();
    entries.sort();

    for path in entries {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if matches!(name, "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs") {
            continue;
        }
        scanned_files += 1;
        let source = fs::read_to_string(&path).expect("read ui source");
        let lines: Vec<&str> = source.lines().collect();
        let mut idx = 0;
        while idx < lines.len() {
            let trimmed = lines[idx].trim_start();
            // Skip `#[cfg(test)] mod tests;` external module declarations without stopping the file scan!
            // Stop only when entering an inline `#[cfg(test)] mod ... {` test block at the bottom of a file.
            if trimmed.starts_with("#[cfg(test)]") {
                let next_trimmed = lines.get(idx + 1).map(|l| l.trim_start()).unwrap_or("");
                if trimmed.ends_with(';') || next_trimmed.ends_with(';') {
                    idx += 1;
                    continue;
                }
                break;
            }
            let code = lines[idx].split("//").next().unwrap_or("");
            for m in string_re.find_iter(code) {
                let lit = m.as_str();
                // Forbid Latin middot (·), bullet (•), or spaced Japanese middot (" ・ ") info separators.
                if lit.contains('·') || lit.contains('•') || lit.contains(" ・ ") {
                    violations.push(format!(
                        "{name}:{}: forbidden middot/bullet info chain (C8): {lit}",
                        idx + 1
                    ));
                }
                // Forbid multiple Japanese middots chaining 3+ items inside one literal.
                if lit.matches('・').count() >= 2 {
                    violations.push(format!(
                        "{name}:{}: multiple middots chaining items (C8): {lit}",
                        idx + 1
                    ));
                }
                // Forbid any arrow not in the explicit single before->after transition set.
                if lit.contains('→') && !is_allowed_arrow(lit) {
                    violations.push(format!(
                        "{name}:{}: unexpected arrow in UI string (C8): {lit}",
                        idx + 1
                    ));
                }
            }
            idx += 1;
        }
    }

    // Confirm all 11 production UI modules (mod, confirm, convert_inspector, grid, keyboard,
    // metadata_inspector, metadata_table, metadata_tools, queue, settings, theme, tools = 12 files) were scanned.
    assert!(
        scanned_files >= 11,
        "expected >= 11 production UI files scanned, got {scanned_files}"
    );
    assert!(
        violations.is_empty(),
        "C8 full-source violations:\n{}",
        violations.join("\n")
    );
}

/// Phase 2 regression test for D-01 (+ symmetric inspector multiline fields):
/// Multiline `TextEdit` controls (`TextList` in Convert & Tag Edit, plus expanded Comment/Lyrics
/// fields in both inspectors) and their parent tool-panel `ScrollBar` MUST stay on the 4 px grid
/// at `V6` (`1120×760 @ 100%`) even when text wraps across many lines in both Ink and Paper.
#[test]
fn d01_multiline_text_inputs_and_tool_scrollbar_stay_on_4px_grid() {
    let v6 = VIEWPORTS[5];
    let b3_flags = AuditFlags {
        check_b3: true,
        ..AuditFlags::default()
    };
    let mut bad = Vec::new();
    let long_multiline = format!("Dawn\n{LONG_VALUE_120}\nNoon\nEcho\nHaze\nGlow");
    let six_line_comment = "Line 1\nLine 2\nLine 3\nLine 4\nLine 5\nLine 6".to_owned();

    for th in THEMES {
        // 1. Convert SC-08/TextList (11 wrapped lines -> triggered 280x221 & ScrollBar 8x365)
        {
            let mut h = build_app(v6, th);
            let tracks = [
                (
                    PathBuf::from("C:/audio/01_opening.wav"),
                    Some("Opening"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/02_theme.wav"),
                    Some("Theme"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/03_mid.wav"),
                    Some("Mid"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/04_end.wav"),
                    Some("End"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/05_echo.wav"),
                    Some("Echo"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/audio/06_glow.wav"),
                    Some("Glow"),
                    Some("Nayu"),
                ),
            ];
            queue_tracks(&mut h, &tracks);
            {
                let tools = &mut h.state_mut().view.convert_tools;
                tools.active_tool = Some(ToolKind::TextList);
                tools.textlist_text = long_multiline.clone();
            }
            settle(&mut h);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D01-SC08-TextList", th.id), &mut bad);
        }

        // 2. Tag Edit SM-09/TextList (7+ wrapped lines -> triggered 288x145)
        {
            let mut h = build_app(v6, th);
            switch_to_metadata(&mut h);
            let snaps = vec![
                make_snapshot(
                    PathBuf::from("C:/music/01_song.flac"),
                    AudioFormat::Flac,
                    Some("Song 1"),
                    Some("Nayu"),
                    Some("Album"),
                ),
                make_snapshot(
                    PathBuf::from("C:/music/02_song.flac"),
                    AudioFormat::Flac,
                    Some("Song 2"),
                    Some("Nayu"),
                    Some("Album"),
                ),
            ];
            let _ = seed_metadata(&mut h, snaps);
            h.state_mut().metadata.selection.clear();
            {
                let tools = &mut h.state_mut().view.tools;
                tools.active_tool = Some(ToolKind::TextList);
                tools.textlist_text = format!("Dawn\n{LONG_VALUE_120}");
            }
            settle(&mut h);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D01-SM09-TextList", th.id), &mut bad);
        }

        // 3. Symmetric check: Convert & Tag Edit inspector multiline Lyrics field with 6 lines (126 px off-grid)
        {
            let mut h = build_app(v6, th);
            let tracks = [(
                PathBuf::from("C:/audio/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            )];
            queue_tracks(&mut h, &tracks);
            let id = h.state().session.files[0].id;
            h.state_mut().session.selection.select_only(id);
            h.state_mut().view.inspector.convert_advanced_open = true;
            let patch = TagPatch {
                lyrics: FieldPatch::Set(six_line_comment.clone()),
                ..TagPatch::default()
            };
            h.state_mut().session.apply(Command::ApplyMetadataEdit {
                scope: crate::session::EditScope::Tracks(vec![id]),
                patch: Box::new(patch),
            });
            settle(&mut h);
            collect_b3_all_parts_4px_grid(
                &h,
                &format!("V6/{} D01-SC05-InspectorLyrics", th.id),
                &mut bad,
            );
        }

        {
            let mut h = build_app(v6, th);
            switch_to_metadata(&mut h);
            let mut snap = make_snapshot(
                PathBuf::from("C:/music/01_song.flac"),
                AudioFormat::Flac,
                Some("Song 1"),
                Some("Nayu"),
                Some("Album"),
            );
            snap.metadata.lyrics = Some(six_line_comment.clone());
            let ids = seed_metadata(&mut h, vec![snap]);
            h.state_mut().metadata.selection.select_only(ids[0]);
            h.state_mut().view.inspector.advanced_open = true;
            settle(&mut h);
            audit_frame(
                &mut h,
                &format!("V6/{} D01-SM06-InspectorLyrics", th.id),
                b3_flags,
                &mut bad,
            );
        }
    }

    assert!(
        bad.is_empty(),
        "D-01 multiline TextEdit / tool scrollbar off 4 px grid:\n{}",
        bad.join("\n")
    );
}

/// Phase 2 regression test for D-02 (`src/ui/confirm.rs:997`):
/// Both Convert Confirm (`SC-11`) and Tag Edit Save Confirm (`SM-12`) with 1000 tracks MUST snap
/// their row `ScrollArea` height to the 4 px grid at `V6` (`T1`/`T2`) across `[top]` and `[mid]`.
#[test]
fn d02_confirm_rows_scrollbar_snaps_to_4px_grid_for_1000_tracks() {
    let v6 = VIEWPORTS[5];
    let mut bad = Vec::new();

    for th in THEMES {
        // Tag Edit SM-12 with 1000 tracks (where D-02 manifested as ScrollBar 8.00x406.00)
        {
            let mut h = build_app(v6, th);
            switch_to_metadata(&mut h);
            let snaps: Vec<FileMetadataSnapshot> = (1..=1000)
                .map(|i| {
                    let mut snap = make_snapshot(
                        PathBuf::from(format!("C:/music/{i:04}_track.flac")),
                        AudioFormat::Flac,
                        Some(&format!("Track {i}")),
                        Some("Nayu"),
                        None,
                    );
                    snap.diagnostics.c2pa_locations.push("riff:C2PA".to_owned());
                    snap
                })
                .collect();
            let _ = seed_metadata(&mut h, snaps.clone());
            let plan = make_save_plan_from_snaps(&snaps, "Winter EP", false, 1000);
            h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
            settle(&mut h);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D02-SM12 [top]", th.id), &mut bad);
            let c_pt = pos2(
                h.ctx.content_rect().center().x,
                h.ctx.content_rect().bottom() - theme::EXEC_BAR_HEIGHT - 32.0,
            );
            wheel_vertical(&mut h, c_pt, -15_000.0);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D02-SM12 [mid]", th.id), &mut bad);
        }

        // Convert SC-11 with 1000 tracks + multiple common changes (symmetric confirmation surface)
        {
            let mut h = build_app(v6, th);
            let tracks: Vec<(PathBuf, Option<&str>, Option<&str>)> = (1..=1000)
                .map(|i| {
                    (
                        PathBuf::from(format!("C:/audio/{i:04}_track.wav")),
                        Some("Track"),
                        Some("Nayu"),
                    )
                })
                .collect();
            queue_tracks(&mut h, &tracks);
            let patch = TagPatch {
                album: FieldPatch::Set(LONG_VALUE_120.to_owned()),
                ..TagPatch::default()
            };
            h.state_mut().session.apply(Command::ApplyMetadataEdit {
                scope: crate::session::EditScope::Batch,
                patch: Box::new(patch),
            });
            plan_to_ready(&mut h);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D02-SC11 [top]", th.id), &mut bad);
        }
    }

    assert!(
        bad.is_empty(),
        "D-02 confirm rows ScrollBar off 4 px grid:\n{}",
        bad.join("\n")
    );
}

/// Phase 2 regression test for D-03 (`src/ui/queue.rs`, `src/ui/metadata_table.rs`):
/// Table header controls (select-all checkbox and sort buttons) MUST keep `v_gap >= 4.0 px` from
/// body row controls (row checkboxes and inline `TextEdit`) at `[top]` AND after partial scrolling
/// in both Convert and Tag Edit workspaces at `V6` (`T1`/`T2`).
#[test]
fn d03_table_header_and_row_controls_keep_4px_vertical_gap_across_scroll() {
    let v6 = VIEWPORTS[5];
    let mut bad = Vec::new();

    for th in THEMES {
        // 1. Convert table at [top] and partial scroll
        {
            let mut h = build_app(v6, th);
            let tracks: Vec<(PathBuf, Option<&str>, Option<&str>)> = (1..=40)
                .map(|i| {
                    (
                        PathBuf::from(format!("C:/audio/{i:02}_track.wav")),
                        Some("Track"),
                        Some("Nayu"),
                    )
                })
                .collect();
            queue_tracks(&mut h, &tracks);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D03-Convert [top]", th.id), &mut bad);
            wheel_vertical(&mut h, pos2(300.0, 320.0), -18.0);
            collect_b3_all_parts_4px_grid(
                &h,
                &format!("V6/{} D03-Convert [partial-scroll]", th.id),
                &mut bad,
            );
        }

        // 2. Tag Edit table at [top], inline edit on row 1, and partial scroll
        {
            let mut h = build_app(v6, th);
            switch_to_metadata(&mut h);
            let snaps: Vec<FileMetadataSnapshot> = (1..=40)
                .map(|i| {
                    make_snapshot(
                        PathBuf::from(format!("C:/music/{i:02}_song.flac")),
                        AudioFormat::Flac,
                        Some(&format!("Song {i}")),
                        Some("Nayu"),
                        Some("Album"),
                    )
                })
                .collect();
            let _ = seed_metadata(&mut h, snaps);
            h.state_mut().metadata.selection.clear();
            settle(&mut h);
            collect_b3_all_parts_4px_grid(&h, &format!("V6/{} D03-TagEdit [top]", th.id), &mut bad);

            // Start inline edit on row 1 title via real pointer click + F2
            click_control_real_pointer(
                &mut h,
                Role::Cell,
                "Song 1",
                &format!("V6/{} D03-TagEdit", th.id),
                &mut bad,
            );
            h.key_press(Key::F2);
            h.run();
            assert!(
                h.state().view.table.inline_edit.is_some(),
                "pressing F2 on Song 1 must open inline editor"
            );
            collect_b3_all_parts_4px_grid(
                &h,
                &format!("V6/{} D03-TagEdit [inline-edit]", th.id),
                &mut bad,
            );
            h.key_press(Key::Escape);
            h.run();
            wheel_vertical(&mut h, pos2(300.0, 320.0), -18.0);
            collect_b3_all_parts_4px_grid(
                &h,
                &format!("V6/{} D03-TagEdit [partial-scroll]", th.id),
                &mut bad,
            );
        }
    }

    assert!(
        bad.is_empty(),
        "D-03 table header to row controls vertical spacing violation:\n{}",
        bad.join("\n")
    );
}

/// Tier 1 regression & dead-button guard for SC-11 read-only Detail Settings toggle
/// and conversion custom output folder UX across all 10 viewports (V1–V10) × both themes (T1–T2).
#[test]
fn tier1_confirm_detail_settings_and_output_folder_regressions() {
    let long_dir = PathBuf::from(format!(
        r"C:\Music\Archive\{}\Exports_D2_200",
        "VeryLongOutputFolderSegment_".repeat(6)
    ));
    assert!(
        long_dir.to_string_lossy().chars().count() >= 200,
        "D2 LongDir200 fixture must reach at least 200 characters (got {})",
        long_dir.to_string_lossy().chars().count()
    );
    let short_dir = PathBuf::from(r"D:\Exports\WinterEP");

    let jobs: Vec<(ViewportSpec, ThemeSpec)> = VIEWPORTS
        .iter()
        .copied()
        .flat_map(|vp| THEMES.iter().copied().map(move |th| (vp, th)))
        .collect();

    let failures: Vec<String> = run_matrix_jobs_bounded(jobs, |(vp, th)| {
        let long_dir = long_dir.clone();
        let short_dir = short_dir.clone();
        let mut bad = Vec::new();
        let flags = AuditFlags {
            check_b3: vp.is_b3_reference(),
            ..AuditFlags::default()
        };

        let seed_tracks = |h: &mut AppHarness<'_>| {
            queue_tracks(
                h,
                &[
                    (
                        PathBuf::from(r"C:\Music\WinterEP\01_opening.wav"),
                        Some("Opening"),
                        Some("Nayu"),
                    ),
                    (
                        PathBuf::from(r"C:\Music\WinterEP\02_night_drive.wav"),
                        Some("Night Drive"),
                        Some("Nayu"),
                    ),
                    (
                        PathBuf::from(r"C:\Music\WinterEP\03_ending.wav"),
                        None,
                        Some("Nayu"),
                    ),
                ],
            );
            h.state_mut().session.apply(Command::SetBatchMetadataPatch(
                Box::new(TagPatch {
                    album: FieldPatch::Set("Winter EP".to_owned()),
                    ..TagPatch::default()
                }),
            ));
        };

        // 1. Detail Settings & Narrow Settings Drawer real-pointer open/scroll/close check
        //    across every viewport/theme (wide: Left Panel 「詳細設定…」; narrow: 「無音・詳細を設定…」 -> 「詳細設定…」).
        {
            let mut h = build_app(vp, th);
            seed_tracks(&mut h);
            settle(&mut h);
            assert!(
                h.query_by_role_and_label(Role::Dialog, "詳細設定")
                    .is_none(),
                "{}/{}: SC-03 should start with 詳細設定 closed",
                vp.id,
                th.id
            );
            let tag_open = format!("{}/{} SC-09+AdvOpen", vp.id, th.id);
            if vp.is_narrow() {
                click_control_real_pointer(
                    &mut h,
                    Role::Button,
                    "無音・詳細を設定…",
                    &format!("{}/{} SC-15+Open", vp.id, th.id),
                    &mut bad,
                );
                settle_steps(&mut h, 6);
                audit_frame(
                    &mut h,
                    &format!("{}/{} SC-15+Drawer", vp.id, th.id),
                    flags,
                    &mut bad,
                );
                // On short narrow viewports, scroll the settings drawer down to reach 「詳細設定…」
                if let Some(close_btn) =
                    h.query_by_role_and_label(Role::Button, "変換設定を閉じる")
                {
                    let r = close_btn.rect();
                    let pt = pos2(r.left() - 60.0, r.bottom() + 60.0);
                    scroll_to_bottom(&mut h, pt, 360.0);
                }
            } else if let Some(lbl) = h.query_by_label("出力先フォルダーを変更") {
                if h.query_by_role_and_label(Role::Button, "詳細設定…")
                    .is_none_or(|n| !h.ctx.content_rect().contains_rect(n.rect()))
                {
                    let pt = lbl.rect().center();
                    scroll_to_bottom(&mut h, pt, 360.0);
                }
            }
            click_control_real_pointer(
                &mut h,
                Role::Button,
                "詳細設定…",
                &tag_open,
                &mut bad,
            );
            settle_steps(&mut h, 6);
            if h.query_by_role_and_label(Role::Dialog, "詳細設定")
                .is_none()
            {
                bad.push(format!(
                    "[DEAD-BTN] {tag_open}: clicking 詳細設定… did not open 詳細設定 dialog"
                ));
            } else {
                if let Some(close_btn) =
                    h.query_by_role_and_label(Role::Button, "詳細設定を閉じる")
                {
                    let r = close_btn.rect();
                    let pt = pos2(r.left() - 60.0, r.bottom() + 60.0);
                    audit_scroll_sweep(
                        &mut h,
                        &tag_open,
                        pt,
                        false,
                        Some("ID3v2 バージョン"),
                        flags,
                        &mut bad,
                    );
                } else {
                    bad.push(format!(
                        "[DEAD-BTN] {tag_open}: 詳細設定を閉じる button missing"
                    ));
                }
                click_control_real_pointer(
                    &mut h,
                    Role::Button,
                    "詳細設定を閉じる",
                    &tag_open,
                    &mut bad,
                );
                settle_steps(&mut h, 4);
                if h.query_by_role_and_label(Role::Dialog, "詳細設定")
                    .is_some()
                {
                    bad.push(format!(
                        "[DEAD-BTN] {tag_open}: 詳細設定を閉じる did not close dialog"
                    ));
                }
            }
        }

        // 2. Default output folder visibility on SC-03 and SC-08 (TagToFilename preview)
        //    across every viewport (including V4 720x560 @ 150%).
        {
            let mut h = build_app(vp, th);
            seed_tracks(&mut h);
            settle(&mut h);
            let tag = format!("{}/{} SC-03+DefaultDir", vp.id, th.id);
            let mut sheet_flags = flags;
            sheet_flags.check_sheet_visible = true;
            audit_frame(&mut h, &tag, sheet_flags, &mut bad);
            if !frame_contains_visible_text(&h, "入力と同じフォルダー") {
                bad.push(format!(
                    "[DEST] {tag}: default destination label missing or clipped"
                ));
            }
            if h.query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
                .is_none()
            {
                bad.push(format!(
                    "[DEST] {tag}: 出力先フォルダーを変更 button missing"
                ));
            }
        }
        {
            let mut h = build_app(vp, th);
            seed_tracks(&mut h);
            {
                h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
                let tools = &mut h.state_mut().view.convert_tools;
                tools.active_tool = Some(ToolKind::TagToFilename);
                tools.tag2fn_pattern = "%title%".to_owned();
            }
            settle(&mut h);
            let tag = format!("{}/{} SC-08+TagToFilename+DefaultDir", vp.id, th.id);
            audit_frame(&mut h, &tag, flags, &mut bad);
            if !frame_contains_visible_text(&h, "入力と同じフォルダー") {
                bad.push(format!(
                    "[DEST] {tag}: default destination label missing during output-name preview"
                ));
            }
            if h.query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
                .is_none()
            {
                bad.push(format!(
                    "[DEST] {tag}: 出力先フォルダーを変更 button missing during output-name preview"
                ));
            }
        }

        // 3. Custom output folder (normal & 200-char D2 path) across SC-01, SC-03, SC-08, SC-09, SC-11, and SC-11+AdvOpen.
        for (dir_tag, dir_path) in [("ShortDir", &short_dir), ("LongDir200", &long_dir)] {
            // SC-01 Empty State with active custom output folder
            {
                let mut h = build_app(vp, th);
                h.state_mut().settings.output_dir = Some(dir_path.clone());
                settle(&mut h);
                let tag = format!("{}/{} SC-01+{dir_tag}", vp.id, th.id);
                audit_frame(&mut h, &tag, flags, &mut bad);
            }
            // SC-03 Track Sheet with custom output folder
            {
                let mut h = build_app(vp, th);
                h.state_mut().settings.output_dir = Some(dir_path.clone());
                seed_tracks(&mut h);
                settle(&mut h);
                let tag = format!("{}/{} SC-03+{dir_tag}", vp.id, th.id);
                let mut sheet_flags = flags;
                sheet_flags.check_sheet_visible = true;
                audit_frame(&mut h, &tag, sheet_flags, &mut bad);
            }
            // SC-08 TagToFilename output-name preview with custom output folder (ShortDir & 200-char D2)
            {
                let mut h = build_app(vp, th);
                h.state_mut().settings.output_dir = Some(dir_path.clone());
                seed_tracks(&mut h);
                {
                    h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
                    let tools = &mut h.state_mut().view.convert_tools;
                    tools.active_tool = Some(ToolKind::TagToFilename);
                    tools.tag2fn_pattern = "%title%".to_owned();
                }
                settle(&mut h);
                let tag = format!("{}/{} SC-08+TagToFilename+{dir_tag}", vp.id, th.id);
                audit_frame(&mut h, &tag, flags, &mut bad);
                if dir_tag == "ShortDir"
                    && !frame_contains_visible_text(&h, r"D:\Exports\WinterEP")
                {
                    bad.push(format!(
                        "[DEST] {tag}: custom destination folder missing during preview"
                    ));
                }
                if h.query_by_role_and_label(Role::Button, "出力先フォルダーを変更")
                    .is_none()
                {
                    bad.push(format!(
                        "[DEST] {tag}: 出力先フォルダーを変更 button missing during preview"
                    ));
                }
            }
            // SC-09 Detail Settings with custom output folder
            {
                let mut h = build_app(vp, th);
                h.state_mut().settings.output_dir = Some(dir_path.clone());
                seed_tracks(&mut h);
                h.state_mut().view.advanced_open = true;
                settle(&mut h);
                let tag = format!("{}/{} SC-09+{dir_tag}", vp.id, th.id);
                audit_frame(&mut h, &tag, flags, &mut bad);
            }
            // SC-11 Confirmation Screen (with and without read-only 詳細設定 open)
            {
                let mut h = build_app(vp, th);
                h.state_mut().settings.output_dir = Some(dir_path.clone());
                seed_tracks(&mut h);
                plan_to_ready(&mut h);
                settle(&mut h);
                let tag = format!("{}/{} SC-11+{dir_tag}", vp.id, th.id);
                audit_frame(&mut h, &tag, flags, &mut bad);
                if vp.id == "V4" && !frame_contains_visible_text(&h, "nomayeah.wav") {
                    bad.push(format!(
                        "[CONFIRM-ROW1] {tag}: first output filename not visible before scrolling on V4"
                    ));
                }
                h.state_mut().view.advanced_open = true;
                settle_steps(&mut h, 6);
                audit_frame(
                    &mut h,
                    &format!("{tag}+AdvOpen"),
                    flags,
                    &mut bad,
                );
            }
        }
        bad
    })
    .into_iter()
    .flatten()
    .collect();

    assert!(
        failures.is_empty(),
        "confirm detail-settings & output-folder regressions ({} issues):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Quality Gate A22 (`docs/ARCHITECTURE.md` §20 & §29) & AC6 shape separation:
/// - In default `ConvertFocus` (`SC-03`) with untagged WAVs (`D8`):
///   * ZERO tag input fields (`Role::TextInput`), ZERO tag columns (`タイトル列`/`アーティスト列`/`アルバム列`/`ジャケット列`),
///   * ZERO `この曲だけの変更` / `タイトルが空です`,
///   * Row output format statuses are borderless (no stroked 24 px pill frame; AC6).
/// - In unedited optional preview (`SC-11`, `D8` untagged WAVs):
///   * ZERO `Role::TextInput`, ZERO `この曲だけの変更`, ZERO `変更内容`, ZERO `タイトルが空です`,
///   * Output filenames are visibly shown.
/// - Negative canary: entering `TagAdjust` (`タグも整える`) and editing a tag MUST trigger tag
///   inputs and tag-change / empty-title rendering on `SC-11`, proving this gate is non-vacuous.
#[test]
fn a22_default_convert_and_unedited_confirm_hide_all_tag_editing_and_empty_title_warnings() {
    let target_viewports = [VIEWPORTS[0], VIEWPORTS[3], VIEWPORTS[5], VIEWPORTS[9]]; // V1, V4, V6, V10
    let untagged = [
        (PathBuf::from(r"C:\Music\Raw\01_demo.wav"), None, None),
        (PathBuf::from(r"C:\Music\Raw\02_loop.wav"), None, None),
        (PathBuf::from(r"C:\Music\Raw\03_bgm.wav"), None, None),
    ];

    for vp in target_viewports {
        for th in THEMES {
            let mut h = build_app(vp, th);
            queue_tracks(&mut h, &untagged);
            settle(&mut h);

            // 1. SC-03 default ConvertFocus checks
            let text_inputs: Vec<String> = h
                .query_all_by_role(Role::TextInput)
                .filter(|n| !n.accesskit_node().is_hidden())
                .map(|n| n.accesskit_node().label().unwrap_or_default())
                .collect();
            assert!(
                text_inputs.is_empty(),
                "A22 ({}/{} SC-03): expected 0 TextInput nodes in default ConvertFocus, found {text_inputs:?}",
                vp.id,
                th.id
            );
            for forbidden_col in ["タイトル列", "アーティスト列", "アルバム列", "ジャケット列"]
            {
                assert!(
                    h.query_by_role_and_label(Role::ColumnHeader, forbidden_col)
                        .is_none(),
                    "A22 ({}/{} SC-03): tag column {forbidden_col:?} must be hidden in ConvertFocus",
                    vp.id,
                    th.id
                );
            }
            for forbidden_text in ["この曲だけの変更", "タイトルが空です"] {
                assert!(
                    !frame_contains_visible_text(&h, forbidden_text),
                    "A22 ({}/{} SC-03): forbidden tag text {forbidden_text:?} leaked into default ConvertFocus",
                    vp.id,
                    th.id
                );
            }

            // AC6: row output status in Convert must NOT have a stroked 24 px pill frame
            let mut stroked_24_rects = Vec::new();
            fn find_stroked_24(shape: &egui::Shape, out: &mut Vec<Rect>) {
                match shape {
                    egui::Shape::Vec(v) => v.iter().for_each(|s| find_stroked_24(s, out)),
                    egui::Shape::Rect(r)
                        if r.stroke.width > 0.0
                            && (r.rect.height() - 24.0).abs() < 0.25
                            && (36.0..=64.0).contains(&r.rect.width()) =>
                    {
                        out.push(r.rect);
                    }
                    _ => {}
                }
            }
            for clipped in &h.output().shapes {
                find_stroked_24(&clipped.shape, &mut stroked_24_rects);
            }
            assert!(
                stroked_24_rects.is_empty(),
                "AC6 ({}/{} SC-03): Convert row output statuses must be borderless, found stroked frames {stroked_24_rects:?}",
                vp.id,
                th.id
            );

            // 2. SC-11 unedited optional confirmation checks
            plan_to_ready(&mut h);
            settle(&mut h);
            let confirm_inputs = h
                .query_all_by_role(Role::TextInput)
                .filter(|n| !n.accesskit_node().is_hidden())
                .count();
            assert_eq!(
                confirm_inputs, 0,
                "A22 ({}/{} SC-11 unedited): expected 0 TextInput nodes, got {confirm_inputs}",
                vp.id, th.id
            );
            for forbidden in ["この曲だけの変更", "変更内容", "タイトルが空です"]
            {
                assert!(
                    !frame_contains_visible_text(&h, forbidden),
                    "A22 ({}/{} SC-11 unedited): forbidden text {forbidden:?} must not render when tags were not edited",
                    vp.id,
                    th.id
                );
            }
            assert!(
                frame_contains_visible_text(&h, "01_demo.nomayeah.wav"),
                "A22 ({}/{} SC-11 unedited): output filename must be visibly rendered",
                vp.id,
                th.id
            );
        }
    }

    // 3. Negative canary: TagAdjust + edited tag MUST surface TextInputs, tag-change column, and empty-title notice
    let mut h = build_app(VIEWPORTS[5], THEMES[0]); // V6 Ink
    queue_tracks(&mut h, &untagged);
    h.get_by_role_and_label(Role::Button, "タグも整える")
        .click();
    settle(&mut h);
    assert!(
        h.query_by_role_and_label(Role::TextInput, "タイトル")
            .is_some(),
        "A22 canary: TagAdjust mode must expose tag TextInputs"
    );
    h.state_mut()
        .session
        .apply(Command::SetBatchMetadataPatch(Box::new(TagPatch {
            album: FieldPatch::Set("Raw EP".to_owned()),
            ..TagPatch::default()
        })));
    plan_to_ready(&mut h);
    settle(&mut h);
    assert!(
        frame_contains_visible_text(&h, "この曲だけの変更"),
        "A22 canary: edited SC-11 must show この曲だけの変更"
    );
    assert!(
        frame_contains_visible_text(&h, "タイトルが空です"),
        "A22 canary: edited SC-11 with empty titles must show タイトルが空です"
    );
}

/// Recursively inspects all painted `Shape::Rect` instances in `h` and returns whether
/// a painted rectangle matching `target` (within ±2 pt on both axes) carries exact `fill`.
fn button_has_painted_fill(h: &AppHarness<'_>, target: Rect, fill: Color32) -> bool {
    fn walk(shape: &egui::Shape, target: Rect, fill: Color32) -> bool {
        match shape {
            egui::Shape::Vec(v) => v.iter().any(|s| walk(s, target, fill)),
            egui::Shape::Rect(r) => {
                r.fill == fill
                    && r.rect.intersects(target)
                    && (r.rect.left() - target.left()).abs() <= 2.5
                    && (r.rect.right() - target.right()).abs() <= 2.5
                    && (r.rect.top() - target.top()).abs() <= 2.5
                    && (r.rect.bottom() - target.bottom()).abs() <= 2.5
            }
            _ => false,
        }
    }
    h.output()
        .shapes
        .iter()
        .any(|c| walk(&c.shape, target, fill))
}

#[derive(Debug, Clone)]
struct AuditedButtonInfo {
    label: String,
    disabled: bool,
    description: Option<String>,
    has_signal_fill: bool,
    has_danger_fill: bool,
}

fn collect_visible_buttons(h: &AppHarness<'_>) -> Vec<AuditedButtonInfo> {
    let p = theme::palette(&h.ctx);
    h.query_all_by_role(Role::Button)
        .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
        .map(|n| {
            let ak = n.accesskit_node();
            let rect = n.rect();
            AuditedButtonInfo {
                label: ak.label().unwrap_or_default(),
                disabled: ak.is_disabled(),
                description: ak.description(),
                has_signal_fill: button_has_painted_fill(h, rect, p.signal),
                has_danger_fill: button_has_painted_fill(h, rect, p.danger),
            }
        })
        .collect()
}

/// Core A19 disabled-button invariant validator (pure so both the main gate and negative canary
/// exercise the exact same code path).
fn validate_a19_disabled_buttons(
    buttons: &[AuditedButtonInfo],
    state_tag: &str,
    bad: &mut Vec<String>,
) {
    for b in buttons.iter().filter(|b| b.disabled) {
        if b.has_signal_fill || b.has_danger_fill {
            bad.push(format!(
                "[A19-DISABLED-TONE] {state_tag}: disabled button {:?} painted with active primary/danger fill",
                b.label
            ));
        }
        let has_reason = b
            .description
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty());
        if !has_reason {
            bad.push(format!(
                "[A19-DISABLED-REASON] {state_tag}: disabled button {:?} has no AccessKit disabled reason",
                b.label
            ));
        }
    }
}

/// Core A20 tool-open primary-button validator (shared by main gate & negative canary).
fn validate_a20_primary_focus(
    buttons: &[AuditedButtonInfo],
    expect_apply_enabled: bool,
    exec_btn_label: &str,
    bar_reason_visible: bool,
    state_tag: &str,
    bad: &mut Vec<String>,
) {
    let primary_buttons: Vec<&str> = buttons
        .iter()
        .filter(|b| b.has_signal_fill)
        .map(|b| b.label.as_str())
        .collect();
    if expect_apply_enabled {
        if primary_buttons != ["プレビューを適用"] {
            bad.push(format!(
                "[A20-PRIMARY-SINGLE] {state_tag}: expected only [\"プレビューを適用\"] as Primary (signal-filled), got {primary_buttons:?}"
            ));
        }
    } else if !primary_buttons.is_empty() {
        bad.push(format!(
            "[A20-PRIMARY-NONE] {state_tag}: expected 0 Primary buttons when preview cannot apply, got {primary_buttons:?}"
        ));
    }

    match buttons.iter().find(|b| b.label == exec_btn_label) {
        None => bad.push(format!(
            "[A20-EXEC-MISSING] {state_tag}: expected execution bar button {exec_btn_label:?} to remain visible in retired disabled state"
        )),
        Some(exec) => {
            if !exec.disabled {
                bad.push(format!(
                    "[A20-EXEC-ENABLED] {state_tag}: execution bar button {exec_btn_label:?} MUST be disabled while a tool is open"
                ));
            }
            if exec.has_signal_fill {
                bad.push(format!(
                    "[A20-EXEC-PRIMARY] {state_tag}: execution bar button {exec_btn_label:?} MUST NOT keep Primary signal fill while a tool is open"
                ));
            }
            if exec.description.as_deref() != Some("ツールの適用またはキャンセル後に実行できます")
            {
                bad.push(format!(
                    "[A20-EXEC-REASON] {state_tag}: execution bar button {exec_btn_label:?} missing tool-open disabled reason (got {:?})",
                    exec.description
                ));
            }
        }
    }

    if !bar_reason_visible {
        bad.push(format!(
            "[A20-BAR-NOTE] {state_tag}: execution bar must visibly explain \"ツールの適用またはキャンセル後に実行できます\""
        ));
    }
}

fn assert_state_changed<T: PartialEq + std::fmt::Debug>(
    before: &T,
    after: &T,
    button_label: &str,
    state_tag: &str,
    bad: &mut Vec<String>,
) {
    if before == after {
        bad.push(format!(
            "[A19-DEAD-BTN] {state_tag}: clicking enabled button {button_label:?} caused zero observable state change ({before:?})"
        ));
    }
}

/// Quality Gate A19 (`docs/ARCHITECTURE.md` §20 & §29, AC9):
/// 1. `SC-11` (Confirm) and `SC-12` (Planning/Running/Stopping) replace gray disabled settings
///    panels with read-only summaries (0 disabled settings CheckBox/ComboBox/Slider/RadioButton/TextInput).
/// 2. Every disabled `Role::Button` across Convert & Tag Edit states uses disabled styling (never
///    `p.signal` or `p.danger` fill) AND carries an explicit non-empty Japanese disabled reason.
/// 3. Enabled in-app buttons exercised via real pointer clicks MUST produce genuine state/UI changes
///    (zero dead buttons).
#[test]
fn a19_zero_dead_buttons_and_disabled_controls_consistency() {
    let mut bad = Vec::new();
    let sample_tracks = [
        (
            native_test_path(r"C:\Music\Album\01_opening.wav"),
            Some("Opening"),
            Some("Nayu"),
        ),
        (
            native_test_path(r"C:\Music\Album\02_theme.wav"),
            Some("Theme"),
            Some("Nayu"),
        ),
    ];

    let check_no_disabled_settings_inputs =
        |h: &AppHarness<'_>, tag: &str, bad: &mut Vec<String>| {
            for role in [
                Role::CheckBox,
                Role::ComboBox,
                Role::Slider,
                Role::RadioButton,
                Role::TextInput,
            ] {
                for n in h.query_all_by_role(role) {
                    let ak = n.accesskit_node();
                    if !ak.is_hidden() && ak.has_bounds() && ak.is_disabled() {
                        bad.push(format!(
                            "[A19-GRAY-PANEL] {tag}: found disabled {role:?} {:?} instead of read-only summary",
                            ak.label().unwrap_or_default()
                        ));
                    }
                }
            }
        };

    // Part 1 & 2: Read-only SC-11 / SC-12 + disabled-button audit across representative states
    // on wide (V6) and narrow (V4) across Ink (T1) and Paper (T2).
    for vp in [VIEWPORTS[5], VIEWPORTS[3]] {
        for th in THEMES {
            let prefix = format!("{}/{}", vp.id, th.id);

            // SC-01 Empty
            {
                let mut h = build_app(vp, th);
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SC-01"),
                    &mut bad,
                );
            }

            // SC-03 Loaded & SC-05 TagAdjust (Batch + Selected) & SC-09 Detail Settings & SG-03 Preset Modal
            {
                let mut h = build_app(vp, th);
                queue_tracks(&mut h, &sample_tracks);
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SC-03"),
                    &mut bad,
                );

                // SC-05 TagAdjust Batch
                h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SC-05-Batch"),
                    &mut bad,
                );

                // SC-05 TagAdjust Selected + Advanced fields open (includes custom tag 追加 button)
                let first_id = h.state().session.files[0].id;
                h.state_mut().session.selection.select_only(first_id);
                h.state_mut().view.inspector.convert_advanced_open = true;
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SC-05-Selected"),
                    &mut bad,
                );

                // SC-09 Detail Settings
                h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;
                h.state_mut().view.advanced_open = true;
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SC-09"),
                    &mut bad,
                );

                // SG-03 Preset Modal (empty preset name -> disabled 現在の設定を登録)
                h.state_mut().view.advanced_open = false;
                h.state_mut().view.preset_modal_open = true;
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SG-03"),
                    &mut bad,
                );
            }

            // SC-11 Optional Confirm (normal + read-only Detail Settings open): 0 gray disabled panels
            {
                let mut h = build_app(vp, th);
                queue_tracks(&mut h, &sample_tracks);
                plan_to_ready(&mut h);
                settle(&mut h);
                let tag = format!("{prefix} SC-11");
                if !frame_contains_visible_text(&h, "変換内容の確認") {
                    bad.push(format!("[A19-SC11-HEADER] {tag}: missing 変換内容の確認"));
                }
                check_no_disabled_settings_inputs(&h, &tag, &mut bad);
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag, &mut bad);

                let tag_adv = format!("{prefix} SC-11+AdvOpen");
                click_control_real_pointer(&mut h, Role::Button, "詳細設定…", &tag_adv, &mut bad);
                settle(&mut h);
                if h.query_by_role_and_label(Role::Dialog, "詳細設定")
                    .is_none()
                {
                    bad.push(format!(
                        "[A19-SC11-ADV] {tag_adv}: clicking 詳細設定… on SC-11 did not open read-only 詳細設定"
                    ));
                }
                check_no_disabled_settings_inputs(&h, &tag_adv, &mut bad);
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag_adv, &mut bad);
                click_control_real_pointer(
                    &mut h,
                    Role::Button,
                    "詳細設定を閉じる",
                    &tag_adv,
                    &mut bad,
                );
                settle(&mut h);
            }

            // SC-12 Running (wide left panel & narrow drawer + read-only Detail Settings): 0 gray disabled panels
            {
                let mut h = build_app(vp, th);
                queue_tracks(&mut h, &sample_tracks);
                let job_ids = start_running(&mut h);
                h.state_mut()
                    .session
                    .apply(WorkerEvent::ItemStarted(job_ids[0]));
                settle_steps(&mut h, 2);
                let tag = format!("{prefix} SC-12-Running");
                if !vp.is_narrow() && !frame_contains_visible_text(&h, "変換中の設定") {
                    bad.push(format!(
                        "[A19-SC12-SUMMARY] {tag}: wide SC-12 must show read-only 変換中の設定"
                    ));
                }
                check_no_disabled_settings_inputs(&h, &tag, &mut bad);
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag, &mut bad);

                if vp.is_narrow() {
                    click_control_real_pointer(&mut h, Role::Button, "設定を見る", &tag, &mut bad);
                    settle_steps(&mut h, 4);
                    let tag_drawer = format!("{prefix} SC-12-NarrowDrawer");
                    if !frame_contains_visible_text(&h, "変換中の設定") {
                        bad.push(format!(
                            "[A19-SC12-DRAWER] {tag_drawer}: narrow drawer must show read-only 変換中の設定"
                        ));
                    }
                    check_no_disabled_settings_inputs(&h, &tag_drawer, &mut bad);
                    validate_a19_disabled_buttons(
                        &collect_visible_buttons(&h),
                        &tag_drawer,
                        &mut bad,
                    );
                }

                h.state_mut().view.advanced_open = true;
                settle_steps(&mut h, 2);
                let tag_adv = format!("{prefix} SC-12+AdvOpen");
                check_no_disabled_settings_inputs(&h, &tag_adv, &mut bad);
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag_adv, &mut bad);
            }

            // Tag Edit: SM-01 Empty, SM-03 Loaded, SM-06 Selected + Advanced, SM-12 Confirm
            {
                let mut h = build_app(vp, th);
                switch_to_metadata(&mut h);
                settle(&mut h);
                let tag01 = format!("{prefix} SM-01");
                if !frame_contains_visible_text(&h, "直接編集モード") {
                    bad.push(format!(
                        "[A19-DIRECT-BAND] {tag01}: permanent 直接編集モード band missing"
                    ));
                }
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag01, &mut bad);

                let snaps = vec![
                    make_snapshot(
                        native_test_path(r"C:\Music\Tags\01_song.flac"),
                        AudioFormat::Flac,
                        Some("Song 1"),
                        Some("Nayu"),
                        Some("Album"),
                    ),
                    make_snapshot(
                        native_test_path(r"C:\Music\Tags\02_song.mp3"),
                        AudioFormat::Mp3,
                        Some("Song 2"),
                        Some("Nayu"),
                        Some("Album"),
                    ),
                ];
                let ids = seed_metadata(&mut h, snaps.clone());
                h.state_mut().metadata.selection.clear();
                settle(&mut h);
                let tag03 = format!("{prefix} SM-03");
                if !frame_contains_visible_text(&h, "直接編集モード") {
                    bad.push(format!(
                        "[A19-DIRECT-BAND] {tag03}: permanent 直接編集モード band missing"
                    ));
                }
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag03, &mut bad);

                h.state_mut().metadata.selection.select_only(ids[0]);
                h.state_mut().view.inspector.advanced_open = true;
                if vp.is_narrow() {
                    h.state_mut().view.metadata_inspector_open = true;
                }
                settle(&mut h);
                validate_a19_disabled_buttons(
                    &collect_visible_buttons(&h),
                    &format!("{prefix} SM-06"),
                    &mut bad,
                );

                let plan = make_save_plan_from_snaps(&snaps, "Album 2", false, 2);
                h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(plan));
                h.state_mut().view.metadata_inspector_open = false;
                settle(&mut h);
                let tag12 = format!("{prefix} SM-12");
                if !frame_contains_visible_text(&h, "直接編集モード") {
                    bad.push(format!(
                        "[A19-DIRECT-BAND] {tag12}: permanent 直接編集モード band missing on SM-12"
                    ));
                }
                validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag12, &mut bad);
            }
        }
    }

    // Part 3: Zero dead buttons via real pointer clicks across wide (V6) & narrow (V4) × Ink & Paper
    for th in THEMES {
        let tag_w = format!("A19-V6/{}", th.id);
        let mut h = build_app(VIEWPORTS[5], th); // V6 wide
        h.state_mut().settings.output_dir = Some(native_test_path(r"D:\Exports\Temp"));
        settle(&mut h);

        // Quick preset chip & silence chip & format card & output folder reset
        let before_norm = (h.state().settings.head_ms, h.state().settings.tail_ms);
        click_control_real_pointer(&mut h, Role::Button, "短め 250/500", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &before_norm,
            &(h.state().settings.head_ms, h.state().settings.tail_ms),
            "短め 250/500",
            &tag_w,
            &mut bad,
        );

        let before_mp3 = h.state().settings.formats.contains(OutputFormatKind::Mp3);
        click_control_real_pointer(&mut h, Role::CheckBox, "MP3", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &before_mp3,
            &h.state().settings.formats.contains(OutputFormatKind::Mp3),
            "MP3",
            &tag_w,
            &mut bad,
        );

        let before_dir = h.state().settings.output_dir.is_some();
        click_control_real_pointer(&mut h, Role::Button, "入力と同じに戻す", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &before_dir,
            &h.state().settings.output_dir.is_some(),
            "入力と同じに戻す",
            &tag_w,
            &mut bad,
        );

        // Preset modal open / close
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "プリセットの登録・管理",
            &tag_w,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().view.preset_modal_open,
            "プリセットの登録・管理",
            &tag_w,
            &mut bad,
        );
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "プリセット管理を閉じる",
            &tag_w,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &true,
            &h.state().view.preset_modal_open,
            "プリセット管理を閉じる",
            &tag_w,
            &mut bad,
        );

        // Detail settings open / close
        click_control_real_pointer(&mut h, Role::Button, "詳細設定…", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().view.advanced_open,
            "詳細設定…",
            &tag_w,
            &mut bad,
        );
        click_control_real_pointer(&mut h, Role::Button, "詳細設定を閉じる", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &true,
            &h.state().view.advanced_open,
            "詳細設定を閉じる",
            &tag_w,
            &mut bad,
        );

        // Loaded Convert -> TagAdjust -> Scope switch -> Tool -> Cancel -> Back to ConvertFocus
        queue_tracks(&mut h, &sample_tracks);
        settle(&mut h);
        click_control_real_pointer(&mut h, Role::Button, "タグも整える", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &super::ConvertViewMode::ConvertFocus,
            &h.state().view.convert_mode,
            "タグも整える",
            &tag_w,
            &mut bad,
        );

        click_control_real_pointer(
            &mut h,
            Role::RadioButton,
            "選択中の曲だけ",
            &tag_w,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &0usize,
            &h.state().session.selection.len(),
            "選択中の曲だけ",
            &tag_w,
            &mut bad,
        );

        click_control_real_pointer(&mut h, Role::Button, "全曲共通に戻る", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().session.selection.is_empty(),
            "全曲共通に戻る",
            &tag_w,
            &mut bad,
        );

        // Tool open & cancel
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "ファイル名からタグ…",
            &tag_w,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &None,
            &h.state().view.convert_tools.active_tool,
            "ファイル名からタグ…",
            &tag_w,
            &mut bad,
        );
        click_control_real_pointer(&mut h, Role::Button, "キャンセル", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &Some(ToolKind::FilenameToTag),
            &h.state().view.convert_tools.active_tool,
            "キャンセル",
            &tag_w,
            &mut bad,
        );

        // Return to ConvertFocus
        click_control_real_pointer(&mut h, Role::Button, "変換設定に戻る", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &super::ConvertViewMode::TagAdjust,
            &h.state().view.convert_mode,
            "変換設定に戻る",
            &tag_w,
            &mut bad,
        );

        // Optional confirm -> read-only 詳細設定… open/close -> 設定に戻って変更
        plan_to_ready(&mut h);
        settle(&mut h);
        click_control_real_pointer(&mut h, Role::Button, "詳細設定…", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().view.advanced_open,
            "SC-11 詳細設定…",
            &tag_w,
            &mut bad,
        );
        click_control_real_pointer(&mut h, Role::Button, "詳細設定を閉じる", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &true,
            &h.state().view.advanced_open,
            "SC-11 詳細設定を閉じる",
            &tag_w,
            &mut bad,
        );
        click_control_real_pointer(&mut h, Role::Button, "設定に戻って変更", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &true,
            &matches!(h.state().session.phase, crate::session::Phase::Ready(_)),
            "設定に戻って変更",
            &tag_w,
            &mut bad,
        );

        // Running -> 変換を停止
        let _ = start_running(&mut h);
        settle_steps(&mut h, 2);
        click_control_real_pointer(&mut h, Role::Button, "変換を停止", &tag_w, &mut bad);
        settle_steps(&mut h, 2);
        assert_state_changed(
            &false,
            &matches!(
                h.state().session.phase,
                crate::session::Phase::Running {
                    stop_requested: true,
                    ..
                }
            ),
            "変換を停止",
            &tag_w,
            &mut bad,
        );

        // Tag Edit tab -> Filter -> History -> Clear -> Convert tab
        if queue_real_pointer_click(&mut h, Role::Tab, "タグ編集", &tag_w, &mut bad) {
            finish_history_click(&mut h);
        }
        assert_state_changed(
            &super::AppMode::Convert,
            &h.state().view.mode,
            "タグ編集",
            &tag_w,
            &mut bad,
        );

        let snaps = vec![make_snapshot(
            native_test_path(r"C:\Music\Tags\01_song.flac"),
            AudioFormat::Flac,
            Some("Song 1"),
            Some("Nayu"),
            Some("Album"),
        )];
        let _ = seed_metadata(&mut h, snaps);
        settle(&mut h);

        click_control_real_pointer(&mut h, Role::Button, "絞り込み", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().view.table.filter_open,
            "絞り込み",
            &tag_w,
            &mut bad,
        );

        if queue_real_pointer_click(&mut h, Role::Button, "上書き保存の履歴", &tag_w, &mut bad)
        {
            finish_history_click(&mut h);
        }
        assert_state_changed(
            &false,
            &h.state().view.tools.history_open,
            "上書き保存の履歴",
            &tag_w,
            &mut bad,
        );

        click_control_real_pointer(
            &mut h,
            Role::Button,
            "上書き保存の履歴を閉じる",
            &tag_w,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &true,
            &h.state().view.tools.history_open,
            "上書き保存の履歴を閉じる",
            &tag_w,
            &mut bad,
        );

        click_control_real_pointer(&mut h, Role::Button, "クリア", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().metadata.items.is_empty(),
            "クリア",
            &tag_w,
            &mut bad,
        );

        click_control_real_pointer(&mut h, Role::Tab, "変換", &tag_w, &mut bad);
        settle(&mut h);
        assert_state_changed(
            &super::AppMode::Metadata,
            &h.state().view.mode,
            "変換",
            &tag_w,
            &mut bad,
        );

        // Narrow (V4) real pointer flow: settings drawer, TagAdjust immediate drawer, SC-11 detail,
        // SC-13 completed row click -> detail drawer, and Tag Edit narrow drawer.
        let tag_n = format!("A19-V4/{}", th.id);
        let mut hn = build_app(VIEWPORTS[3], th); // V4 narrowest
        queue_tracks(&mut hn, &sample_tracks);
        settle(&mut hn);

        click_control_real_pointer(&mut hn, Role::Button, "無音・詳細を設定…", &tag_n, &mut bad);
        settle_steps(&mut hn, 4);
        assert_state_changed(
            &false,
            &hn.state().view.convert_narrow_settings_open,
            "無音・詳細を設定…",
            &tag_n,
            &mut bad,
        );
        click_control_real_pointer(&mut hn, Role::Button, "変換設定を閉じる", &tag_n, &mut bad);
        settle(&mut hn);
        assert_state_changed(
            &true,
            &hn.state().view.convert_narrow_settings_open,
            "変換設定を閉じる",
            &tag_n,
            &mut bad,
        );

        if queue_real_pointer_click(&mut hn, Role::Button, "タグも整える", &tag_n, &mut bad) {
            // Opening the narrow TagAdjust drawer puts its floating ScrollArea under the pointer;
            // egui 0.38's `delayed_highlight` hover fade adds 2 frames (6 total), so step through the
            // transition before asserting full settlement under default max_steps = 4 (H12).
            settle_steps(&mut hn, 4);
            settle(&mut hn);
        }
        assert_state_changed(
            &false,
            &hn.state().view.convert_narrow_inspector_open,
            "狭幅 タグも整える (immediate drawer)",
            &tag_n,
            &mut bad,
        );
        click_control_real_pointer(&mut hn, Role::Button, "タグ調整を閉じる", &tag_n, &mut bad);
        settle(&mut hn);
        assert_state_changed(
            &true,
            &hn.state().view.convert_narrow_inspector_open,
            "タグ調整を閉じる",
            &tag_n,
            &mut bad,
        );
        click_control_real_pointer(&mut hn, Role::Button, "変換設定に戻る", &tag_n, &mut bad);
        settle(&mut hn);

        plan_to_ready(&mut hn);
        settle(&mut hn);
        click_control_real_pointer(&mut hn, Role::Button, "詳細設定…", &tag_n, &mut bad);
        settle_steps(&mut hn, 4);
        assert_state_changed(
            &false,
            &hn.state().view.advanced_open,
            "狭幅 SC-11 詳細設定…",
            &tag_n,
            &mut bad,
        );
        click_control_real_pointer(&mut hn, Role::Button, "詳細設定を閉じる", &tag_n, &mut bad);
        settle(&mut hn);
        click_control_real_pointer(&mut hn, Role::Button, "設定に戻って変更", &tag_n, &mut bad);
        settle(&mut hn);

        let jobs = start_running(&mut hn);
        for (i, eid) in jobs.iter().enumerate() {
            hn.state_mut().session.apply(WorkerEvent::ItemStarted(*eid));
            let spec = D8_TRACK_SPECS[i];
            let out_p = PathBuf::from(spec.path).with_extension("nomayeah.wav");
            hn.state_mut().session.apply(WorkerEvent::ItemFinished(
                *eid,
                Ok(make_d8_report(spec, &out_p, true, false)),
            ));
        }
        hn.state_mut().session.apply(WorkerEvent::RunEnded);
        settle_steps(&mut hn, 4);
        click_control_real_pointer(&mut hn, Role::Cell, "01_opening.wav", &tag_n, &mut bad);
        settle_steps(&mut hn, 4);
        assert_state_changed(
            &false,
            &hn.state().view.convert_detail_open,
            "狭幅 SC-13 完了行クリック",
            &tag_n,
            &mut bad,
        );
        click_control_real_pointer(
            &mut hn,
            Role::Button,
            "変換結果の詳細を閉じる",
            &tag_n,
            &mut bad,
        );
        settle(&mut hn);
        assert_state_changed(
            &true,
            &hn.state().view.convert_detail_open,
            "狭幅 変換結果の詳細を閉じる",
            &tag_n,
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A19 zero dead buttons / disabled consistency violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A19: proves the validator fails loudly on (a) a disabled button
/// missing an AccessKit reason, (b) a disabled button painted with Primary fill, and (c) an
/// enabled dead button whose click leaves state unchanged.
#[test]
fn a19_canary_detects_dead_button_and_missing_disabled_reason() {
    let mut bad = Vec::new();
    let broken_buttons = vec![
        AuditedButtonInfo {
            label: "壊れた無効ボタン".to_owned(),
            disabled: true,
            description: None,
            has_signal_fill: false,
            has_danger_fill: false,
        },
        AuditedButtonInfo {
            label: "誤塗色の無効ボタン".to_owned(),
            disabled: true,
            description: Some("理由はあっても主ボタン塗りは違反".to_owned()),
            has_signal_fill: true,
            has_danger_fill: false,
        },
    ];
    validate_a19_disabled_buttons(&broken_buttons, "canary", &mut bad);
    assert_state_changed(&false, &false, "無反応ボタン", "canary", &mut bad);

    assert!(
        bad.iter().any(|m| m.contains("[A19-DISABLED-REASON]")),
        "A19 canary must flag disabled button without reason; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A19-DISABLED-TONE]")),
        "A19 canary must flag disabled button with active Primary fill; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A19-DEAD-BTN]")),
        "A19 canary must flag zero-effect enabled button; got {bad:?}"
    );
}

/// Quality Gate A20 (`docs/ARCHITECTURE.md` §20 & §29, AC10):
/// Across all 6 batch tools in BOTH Convert (`SC-08`) and Tag Edit (`SM-09`) on wide (`V6`)
/// and narrow (`V4`) × Ink (`T1`) & Paper (`T2`):
/// 1. When preview changes can be applied, `プレビューを適用` is the ONLY `Tone::Primary`
///    (`p.signal`-filled) button on the entire screen.
/// 2. The bottom execution bar button (`変換を開始` / `変更を確認して上書き保存`) is retired to
///    a disabled neutral state carrying reason `"ツールの適用またはキャンセル後に実行できます"`,
///    and that message is visibly shown in the bar.
/// 3. `Ctrl+Enter` (Convert) and `Ctrl+S` (Tag Edit) are suppressed while a tool is open.
/// 4. When preview has no applicable changes (e.g. empty `TextList`), 0 Primary buttons exist and
///    `プレビューを適用` carries an explicit disabled reason.
#[test]
fn a20_open_tool_focuses_single_primary_button_and_retires_exec_bar() {
    let mut bad = Vec::new();
    let tracks = [
        (
            native_test_path(r"C:\Music\Album\01_opening.wav"),
            Some("Opening"),
            Some("Nayu"),
        ),
        (
            native_test_path(r"C:\Music\Album\02_theme.wav"),
            Some("Theme"),
            Some("Nayu"),
        ),
    ];
    let all_tools = [
        ToolKind::FilenameToTag,
        ToolKind::TextList,
        ToolKind::AutoNumber,
        ToolKind::TagToTag,
        ToolKind::TagToFilename,
        ToolKind::ReplaceClean,
    ];

    let seed_tool_for_apply = |tools: &mut super::tools::ToolsState, kind: ToolKind| {
        tools.active_tool = Some(kind);
        match kind {
            ToolKind::FilenameToTag => {
                tools.fn2tag_pattern = "%track%_%title%".to_owned();
            }
            ToolKind::TextList => {
                tools.textlist_text = "Alpha\nBeta".to_owned();
            }
            ToolKind::AutoNumber => {
                tools.autonum_start = "1".to_owned();
            }
            ToolKind::TagToTag => {
                tools.tag2tag_format = "%artist% - %title%".to_owned();
            }
            ToolKind::TagToFilename => {
                tools.tag2fn_pattern = "%artist% - %title%".to_owned();
            }
            ToolKind::ReplaceClean => {
                tools.replace_find = "e".to_owned();
                tools.replace_with = "E".to_owned();
            }
        }
    };

    for vp in [VIEWPORTS[5], VIEWPORTS[3]] {
        for th in THEMES {
            // 1. Convert SC-08 across all 6 tools
            let mut h = build_app(vp, th);
            queue_tracks(&mut h, &tracks);
            h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
            for &kind in &all_tools {
                seed_tool_for_apply(&mut h.state_mut().view.convert_tools, kind);
                settle(&mut h);
                let tag = format!("{}/{} SC-08/{kind:?}", vp.id, th.id);
                let buttons = collect_visible_buttons(&h);
                validate_a20_primary_focus(
                    &buttons,
                    true,
                    "変換を開始",
                    frame_contains_visible_text(&h, "ツールの適用またはキャンセル後に実行できます"),
                    &tag,
                    &mut bad,
                );
                validate_a19_disabled_buttons(&buttons, &tag, &mut bad);
            }
            // Ctrl+Enter MUST NOT start conversion while a tool is open
            h.key_press_modifiers(egui::Modifiers::COMMAND, Key::Enter);
            settle(&mut h);
            if !matches!(h.state().session.phase, crate::session::Phase::Idle) {
                bad.push(format!(
                    "[A20-SHORTCUT] {}/{} SC-08: Ctrl+Enter started conversion while tool was open",
                    vp.id, th.id
                ));
            }
            // Empty TextList -> 0 Primary buttons, disabled プレビューを適用 with reason
            {
                let tools = &mut h.state_mut().view.convert_tools;
                tools.active_tool = Some(ToolKind::TextList);
                tools.textlist_text.clear();
            }
            settle(&mut h);
            let empty_tag = format!("{}/{} SC-08/TextList-Empty", vp.id, th.id);
            let empty_buttons = collect_visible_buttons(&h);
            validate_a20_primary_focus(
                &empty_buttons,
                false,
                "変換を開始",
                frame_contains_visible_text(&h, "ツールの適用またはキャンセル後に実行できます"),
                &empty_tag,
                &mut bad,
            );
            validate_a19_disabled_buttons(&empty_buttons, &empty_tag, &mut bad);

            // 2. Tag Edit SM-09 across all 6 tools (with a pending edit so save would normally be Primary!)
            let tmp_dir = tempfile::tempdir().expect("tempdir for A20 SM-09");
            let mut h = build_app(vp, th);
            switch_to_metadata(&mut h);
            let snaps = vec![
                make_snapshot(
                    tmp_dir.path().join("01_opening.flac"),
                    AudioFormat::Flac,
                    Some("Opening"),
                    Some("Nayu"),
                    Some("Album"),
                ),
                make_snapshot(
                    tmp_dir.path().join("02_theme.flac"),
                    AudioFormat::Flac,
                    Some("Theme"),
                    Some("Nayu"),
                    Some("Album"),
                ),
            ];
            let ids = seed_metadata(&mut h, snaps);
            h.state_mut().metadata.selection.select_only(ids[0]);
            let dirty_patch = TagPatch {
                album: FieldPatch::Set("Edited Album".to_owned()),
                ..TagPatch::default()
            };
            h.state_mut()
                .metadata
                .apply(MetadataCommand::ApplyPatchToSelection {
                    patch: Box::new(dirty_patch),
                    description: "テスト変更".to_owned(),
                    coalesce_key: None,
                });
            h.state_mut().metadata.selection.clear();

            for &kind in &all_tools {
                seed_tool_for_apply(&mut h.state_mut().view.tools, kind);
                settle(&mut h);
                let tag = format!("{}/{} SM-09/{kind:?}", vp.id, th.id);
                let buttons = collect_visible_buttons(&h);
                validate_a20_primary_focus(
                    &buttons,
                    true,
                    "変更を確認して上書き保存 (Ctrl+S)",
                    frame_contains_visible_text(&h, "ツールの適用またはキャンセル後に実行できます"),
                    &tag,
                    &mut bad,
                );
                validate_a19_disabled_buttons(&buttons, &tag, &mut bad);
            }
            // Ctrl+S MUST NOT open save confirmation while a tool is open
            h.key_press_modifiers(egui::Modifiers::COMMAND, Key::S);
            settle(&mut h);
            if !matches!(h.state().metadata.phase, MetadataPhase::Idle) {
                bad.push(format!(
                    "[A20-SHORTCUT] {}/{} SM-09: Ctrl+S triggered save while tool was open",
                    vp.id, th.id
                ));
            }
            // Empty TextList -> 0 Primary buttons
            {
                let tools = &mut h.state_mut().view.tools;
                tools.active_tool = Some(ToolKind::TextList);
                tools.textlist_text.clear();
            }
            settle(&mut h);
            let empty_tag = format!("{}/{} SM-09/TextList-Empty", vp.id, th.id);
            let empty_buttons = collect_visible_buttons(&h);
            validate_a20_primary_focus(
                &empty_buttons,
                false,
                "変更を確認して上書き保存 (Ctrl+S)",
                frame_contains_visible_text(&h, "ツールの適用またはキャンセル後に実行できます"),
                &empty_tag,
                &mut bad,
            );
            validate_a19_disabled_buttons(&empty_buttons, &empty_tag, &mut bad);
        }
    }

    assert!(
        bad.is_empty(),
        "A20 tool primary-button focus violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A20: proves the validator catches a competing `Tone::Primary`
/// bottom execution button or an unretired enabled execution button while a tool is open.
#[test]
fn a20_canary_detects_competing_primary_buttons_when_tool_open() {
    let mut bad = Vec::new();
    let competing = vec![
        AuditedButtonInfo {
            label: "プレビューを適用".to_owned(),
            disabled: false,
            description: None,
            has_signal_fill: true,
            has_danger_fill: false,
        },
        AuditedButtonInfo {
            label: "変換を開始".to_owned(),
            disabled: false,
            description: None,
            has_signal_fill: true,
            has_danger_fill: false,
        },
    ];
    validate_a20_primary_focus(&competing, true, "変換を開始", false, "canary", &mut bad);

    assert!(
        bad.iter().any(|m| m.contains("[A20-PRIMARY-SINGLE]")),
        "A20 canary must flag competing Primary buttons; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A20-EXEC-ENABLED]")),
        "A20 canary must flag enabled execution button; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A20-EXEC-PRIMARY]")),
        "A20 canary must flag signal-filled execution button; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A20-BAR-NOTE]")),
        "A20 canary must flag missing bar status message; got {bad:?}"
    );
}

/// Writes a genuine 16-bit mono PCM WAV with exact silence + sine tone + silence segments
/// and zero tag chunks (D8 unorganized realistic input for Gate A21).
fn write_a21_d8_wav(
    path: &Path,
    sample_rate: u32,
    head_silence_ms: u32,
    body_tone_ms: u32,
    tail_silence_ms: u32,
) {
    let frames_for = |ms: u32| (u64::from(sample_rate) * u64::from(ms) / 1000) as usize;
    let head_frames = frames_for(head_silence_ms);
    let body_frames = frames_for(body_tone_ms);
    let tail_frames = frames_for(tail_silence_ms);
    let total_frames = head_frames + body_frames + tail_frames;
    let data_bytes = (total_frames * 2) as u32;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2_u16.to_le_bytes()); // block align
    out.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    out.resize(out.len() + head_frames * 2, 0);
    for i in 0..body_frames {
        let t = i as f32 / sample_rate as f32;
        let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out.resize(out.len() + tail_frames * 2, 0);
    fs::write(path, out).expect("write synthetic D8 wav");
}

/// Collects all visible painted `Shape::Text` entries `(text, elided)` inside the viewport.
fn collect_visible_painted_texts<T>(h: &Harness<'_, T>) -> Vec<(String, bool)> {
    let screen = h.ctx.content_rect();
    visible_painted_texts_in_exposed_region(h, screen.right(), screen.bottom())
        .into_iter()
        .map(|(text, _, elided)| (text, elided))
        .collect()
}

/// Validates Gate A21 invariants against real painted texts: every expected feedback substring
/// MUST appear visibly in painted text AND MUST NOT be elided (`…`).
fn validate_a21_silence_feedback(
    painted: &[(String, bool)],
    expected_substrings: &[&str],
    tag: &str,
    bad: &mut Vec<String>,
) {
    for &needle in expected_substrings {
        let matches: Vec<&(String, bool)> = painted
            .iter()
            .filter(|(text, _)| text.contains(needle))
            .collect();
        if matches.is_empty() {
            let sample: Vec<&str> = painted
                .iter()
                .map(|(t, _)| t.as_str())
                .filter(|t| !t.trim().is_empty())
                .take(40)
                .collect();
            bad.push(format!(
                "[A21-MISSING] {tag}: expected painted silence feedback {needle:?} not visible (painted={sample:?})"
            ));
        } else if matches.iter().all(|(_, elided)| *elided) {
            bad.push(format!(
                "[A21-ELIDED] {tag}: silence feedback {needle:?} was truncated/elided"
            ));
        }
    }
}

/// Clicks `変換を開始` via real pointer events without calling `Harness::run()` while the
/// real background worker is actively running (and repainting its progress animation).
fn click_start_convert_real_pointer(h: &mut AppHarness<'_>, tag: &str, bad: &mut Vec<String>) {
    let Some(node) = h.query_by_role_and_label(Role::Button, "変換を開始") else {
        bad.push(format!("[A21-START] {tag}: 変換を開始 button not found"));
        return;
    };
    let pt = node.rect().center();
    h.hover_at(pt);
    h.event(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
    h.event(egui::Event::PointerButton {
        pos: pt,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.step();
}

/// Steps the harness until real conversion finishes (`Phase::Idle` + `last_summary.is_some()`),
/// failing fast if the worker exceeds the bounded timeout (H12).
fn wait_real_convert_done(h: &mut AppHarness<'_>, tag: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        h.step();
        if matches!(h.state().session.phase, crate::session::Phase::Idle)
            && h.state().session.last_summary.is_some()
        {
            settle_steps(h, 4);
            settle(h);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{tag}: timed out waiting for real conversion to complete"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Quality Gate A21 (`docs/ARCHITECTURE.md` §20 & §29, AC11):
/// Runs REAL audio conversion on REAL unorganized `D8` WAV files (zero tags, realistic names,
/// trimmed + padded + unchanged + auto-fade + normalization-off) across wide (`V6`) and narrow
/// (`V1`, `V4`) × Ink (`T1`) & Paper (`T2`), verifying that:
/// 1. With ZERO extra clicks on any row (`selection.is_empty()` and `!convert_detail_open`),
///    the completion summary band and EVERY track's before→after length, head silence, and tail
///    silence are visibly painted without elision.
/// 2. Wide (`V6`) renders dedicated `冒頭無音` / `末尾無音` / `結果` columns; narrow (`V1`, `V4`)
///    renders aligned silence sub-rows directly beneath the filename without horizontal overflow.
/// 3. All 4 silence states (短縮 / 補完 / 変更なし / 無音正規化オフ) + 自動フェードアウト適用
///    are accurately shown on real WAV output.
/// 4. All 13 hardened invariant collectors (including `B3` 4 px grid on `V6`) and A19 pass.
#[test]
fn a21_completion_displays_before_after_silence_without_extra_clicks() {
    let mut bad = Vec::new();
    let v1 = VIEWPORTS[0]; // 720x560 @ 100% (narrow)
    let v4 = VIEWPORTS[3]; // 720x560 @ 150% (narrowest)
    let v6 = VIEWPORTS[5]; // 1120x760 @ 100% (wide + B3)

    // Part 1: Normalized D8 real WAVs (短縮 + 補完 + 変更なし, multi-folder mix + existing
    // `.nomayeah.wav` collision case matching Matrix v2.0 §2.3 D8) across V6, V1, V4 × Ink & Paper.
    for vp in [v6, v1, v4] {
        for th in THEMES {
            let dir = tempfile::tempdir().expect("tempdir for A21 D8");
            let folder_a = dir.path().join("RawTake");
            let folder_b = dir.path().join("Recordings_2026-12");
            fs::create_dir_all(&folder_a).expect("create RawTake");
            fs::create_dir_all(&folder_b).expect("create Recordings_2026-12");
            let p_trim = folder_a.join("final_mix_take3_20261203.wav");
            let p_pad = folder_b.join("録音 2026-12-03 21-15.wav");
            let p_same = folder_a.join("track (master).wav");
            write_a21_d8_wav(&p_trim, 16_000, 1_400, 3_000, 18_500);
            write_a21_d8_wav(&p_pad, 16_000, 0, 2_000, 120);
            write_a21_d8_wav(&p_same, 16_000, 500, 2_000, 1_000);
            // Pre-existing output collision sentinel (must remain untouched; new file gets ` (2)`).
            let existing_collision = folder_a.join("track (master).nomayeah.wav");
            let sentinel = b"existing-nomayeah-must-not-be-overwritten";
            fs::write(&existing_collision, sentinel).expect("write collision sentinel");

            let mut h = build_app(vp, th);
            let sel = crate::selection::resolve(&[p_trim, p_pad, p_same]);
            h.state_mut().apply(Command::Add(sel.items, sel.issues));
            settle(&mut h);

            let tag = format!("{}/{} SC-13/D8-normalized", vp.id, th.id);
            click_start_convert_real_pointer(&mut h, &tag, &mut bad);
            wait_real_convert_done(&mut h, &tag);

            // Must show results with ZERO clicks on any row.
            if !h.state().session.selection.is_empty() || h.state().view.convert_detail_open {
                bad.push(format!(
                    "[A21-ZERO-CLICK] {tag}: selection or detail drawer unexpectedly active"
                ));
            }
            for expected_out in [
                folder_a.join("final_mix_take3_20261203.nomayeah.wav"),
                folder_b.join("録音 2026-12-03 21-15.nomayeah.wav"),
                folder_a.join("track (master).nomayeah (2).wav"),
            ] {
                if !expected_out.is_file() {
                    bad.push(format!(
                        "[A21-OUTPUT] {tag}: missing real output {}",
                        expected_out.display()
                    ));
                }
            }
            if fs::read(&existing_collision).ok().as_deref() != Some(sentinel.as_slice()) {
                bad.push(format!(
                    "[A21-NOCLOBBER] {tag}: pre-existing collision file was modified"
                ));
            }

            let painted = collect_visible_painted_texts(&h);
            if !vp.is_narrow() {
                // Wide V6: completion band + dedicated columns + all 3 tracks visible immediately.
                validate_a21_silence_feedback(
                    &painted,
                    &[
                        "3 曲の変換が完了しました（全 3 ファイル）",
                        "無音を整えた曲：3 / 3 曲（冒頭 500 ms ／ 末尾 1000 ms に統一）",
                        "冒頭無音",
                        "末尾無音",
                        "結果",
                        "0:23 → 0:05",
                        "1400 → 500 ms",
                        "18500 → 1000 ms",
                        "0:02 → 0:04",
                        "0 → 500 ms",
                        "120 → 1000 ms",
                        "0:04（変化なし）",
                        "500 ms（変更なし）",
                        "1000 ms（変更なし）",
                    ],
                    &tag,
                    &mut bad,
                );
            } else if vp.id == "V1" {
                // Narrow V1 (720x560@100%): completion band + all 3 tracks' aligned sub-rows visible immediately.
                validate_a21_silence_feedback(
                    &painted,
                    &[
                        "3 曲の変換が完了しました（全 3 ファイル）",
                        "無音を整えた曲：3 / 3 曲（冒頭 500 ms ／ 末尾 1000 ms に統一）",
                        "0:23 → 0:05",
                        "冒頭 1400 → 500 ms",
                        "末尾 18500 → 1000 ms",
                        "0:02 → 0:04",
                        "冒頭 0 → 500 ms",
                        "末尾 120 → 1000 ms",
                        "0:04（変化なし）",
                        "冒頭 500 ms（変更なし）",
                        "末尾 1000 ms（変更なし）",
                    ],
                    &tag,
                    &mut bad,
                );
            } else {
                // Ultra-narrow V4 (480x373 pt): completion band + Row 1 (main + silence sub-row)
                // immediately visible without scroll, then stepping down confirms Rows 2 & 3 sub-rows.
                validate_a21_silence_feedback(
                    &painted,
                    &[
                        "3 曲の変換が完了しました（全 3 ファイル）",
                        "無音を整えた曲：3 / 3 曲（冒頭 500 ms ／ 末尾 1000 ms）",
                        "0:23 → 0:05",
                        "冒頭 1400 → 500 ms",
                        "末尾 18500 → 1000 ms",
                    ],
                    &tag,
                    &mut bad,
                );
                let scroll_pt = pos2(
                    h.ctx.content_rect().center().x,
                    h.ctx.content_rect().bottom() - 80.0,
                );
                wheel_vertical(&mut h, scroll_pt, -56.0);
                let row2_painted = collect_visible_painted_texts(&h);
                validate_a21_silence_feedback(
                    &row2_painted,
                    &["0:02 → 0:04", "冒頭 0 → 500 ms", "末尾 120 → 1000 ms"],
                    &format!("{tag}-row2"),
                    &mut bad,
                );
                wheel_vertical(&mut h, scroll_pt, -120.0);
                let row3_painted = collect_visible_painted_texts(&h);
                validate_a21_silence_feedback(
                    &row3_painted,
                    &[
                        "0:04（変化なし）",
                        "冒頭 500 ms（変更なし）",
                        "末尾 1000 ms（変更なし）",
                    ],
                    &format!("{tag}-row3"),
                    &mut bad,
                );
            }

            let flags = AuditFlags {
                check_b3: vp.id == "V6",
                expected_stamps: SINGLE_WAV_STAMP,
                ..AuditFlags::default()
            };
            audit_frame(&mut h, &tag, flags, &mut bad);
            validate_a19_disabled_buttons(&collect_visible_buttons(&h), &tag, &mut bad);
        }
    }

    // Part 2: Normalization OFF on real D8 WAVs (V6 wide + V1 narrow × Ink & Paper)
    for vp in [v6, v1] {
        for th in THEMES {
            let dir = tempfile::tempdir().expect("tempdir for A21 norm-off");
            let p_trim = dir.path().join("final_mix_take3_20261203.wav");
            let p_same = dir.path().join("track (master).wav");
            write_a21_d8_wav(&p_trim, 16_000, 1_400, 3_000, 18_500);
            write_a21_d8_wav(&p_same, 16_000, 500, 2_000, 1_000);

            let mut h = build_app(vp, th);
            h.state_mut().settings.normalize_enabled = false;
            let sel = crate::selection::resolve(&[p_trim, p_same]);
            h.state_mut().apply(Command::Add(sel.items, sel.issues));
            settle(&mut h);

            let tag = format!("{}/{} SC-13/D8-norm-off", vp.id, th.id);
            click_start_convert_real_pointer(&mut h, &tag, &mut bad);
            wait_real_convert_done(&mut h, &tag);

            let painted = collect_visible_painted_texts(&h);
            if !vp.is_narrow() {
                validate_a21_silence_feedback(
                    &painted,
                    &[
                        "2 曲の変換が完了しました（全 2 ファイル）",
                        "無音はそのまま（形式変換のみ）",
                        "0:23（変化なし）",
                        "0:04（変化なし）",
                        "—（オフ）",
                    ],
                    &tag,
                    &mut bad,
                );
            } else {
                validate_a21_silence_feedback(
                    &painted,
                    &[
                        "2 曲の変換が完了しました（全 2 ファイル）",
                        "無音はそのまま（形式変換のみ）",
                        "0:23（変化なし）",
                        "無音はそのまま（無音正規化オフ）",
                    ],
                    &tag,
                    &mut bad,
                );
            }
            let flags = AuditFlags {
                check_b3: vp.id == "V6",
                expected_stamps: SINGLE_WAV_STAMP,
                ..AuditFlags::default()
            };
            audit_frame(&mut h, &tag, flags, &mut bad);
        }
    }

    // Part 3: Auto fade-out applied on abrupt-ending real D8 WAV + real pointer click on requeue button (V6 × Ink & Paper)
    for th in THEMES {
        let dir = tempfile::tempdir().expect("tempdir for A21 fadeout");
        let p_abrupt = dir.path().join("live_cut_no_tail.wav");
        write_a21_d8_wav(&p_abrupt, 16_000, 200, 2_500, 0);

        let mut h = build_app(v6, th);
        h.state_mut().settings.fade_out = Some(crate::session::FadeOut::default());
        let sel = crate::selection::resolve(&[p_abrupt]);
        h.state_mut().apply(Command::Add(sel.items, sel.issues));
        settle(&mut h);

        let tag = format!("V6/{} SC-13/D8-fadeout", th.id);
        click_start_convert_real_pointer(&mut h, &tag, &mut bad);
        wait_real_convert_done(&mut h, &tag);

        let painted = collect_visible_painted_texts(&h);
        validate_a21_silence_feedback(
            &painted,
            &[
                "1 曲の変換が完了しました（全 1 ファイル）",
                "無音を整えた曲：1 / 1 曲（冒頭 500 ms ／ 末尾 1000 ms に統一） ／ 自動フェードアウト適用：1 曲",
                "200 → 500 ms",
                "0 → 1000 ms",
            ],
            &tag,
            &mut bad,
        );
        audit_frame(
            &mut h,
            &tag,
            AuditFlags {
                check_b3: true,
                expected_stamps: SINGLE_WAV_STAMP,
                ..AuditFlags::default()
            },
            &mut bad,
        );

        // Real pointer click on 「同じ曲をもう一度変換対象にする」 must requeue cleanly (zero dead button).
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "同じ曲をもう一度変換対象にする",
            &tag,
            &mut bad,
        );
        settle(&mut h);
        assert_state_changed(
            &false,
            &h.state().session.can_plan(),
            "同じ曲をもう一度変換対象にする",
            &tag,
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A21 completion silence feedback violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A21: proves the validator fails loudly when before→after silence
/// text is absent, truncated/elided, or normalization-off feedback is missing.
#[test]
fn a21_canary_detects_missing_silence_feedback() {
    let mut bad = Vec::new();
    let broken_painted = vec![
        ("1400 → 500 ms".to_owned(), true), // elided!
        (
            "3 曲の変換が完了しました（全 3 ファイル）".to_owned(),
            false,
        ),
    ];
    validate_a21_silence_feedback(
        &broken_painted,
        &[
            "1400 → 500 ms",
            "18500 → 1000 ms",
            "無音はそのまま（形式変換のみ）",
        ],
        "canary",
        &mut bad,
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[A21-ELIDED]") && m.contains("1400 → 500 ms")),
        "A21 canary must flag elided silence feedback; got {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[A21-MISSING]") && m.contains("18500 → 1000 ms")),
        "A21 canary must flag missing tail silence feedback; got {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[A21-MISSING]") && m.contains("無音はそのまま（形式変換のみ）")),
        "A21 canary must flag missing norm-off feedback; got {bad:?}"
    );
}

/// Pure validator shared by `c_v2_craft_checks_purpose_plain_jargon_and_labeled_silence_ruler`
/// and its negative canary: enforces Criterion C-v2 (`C6-v2`, `C7-v2`, `C13-v2`).
fn validate_c_v2_required_and_forbidden(
    painted: &[(String, bool)],
    required: &[&str],
    forbidden: &[&str],
    tag: &str,
    bad: &mut Vec<String>,
) {
    for &needle in required {
        let found = painted.iter().any(|(text, _)| text.contains(needle));
        if !found {
            bad.push(format!(
                "[C-v2-MISSING] {tag}: expected {needle:?} to be visibly painted"
            ));
        }
    }
    for &ban in forbidden {
        if painted.iter().any(|(text, _)| text.contains(ban)) {
            bad.push(format!(
                "[C-v2-FORBIDDEN] {tag}: forbidden slogan/jargon {ban:?} appeared"
            ));
        }
    }
}

/// Criterion C-v2 Automated Craft Checks (`docs/ARCHITECTURE.md` §20 & §29):
/// - `C6-v2`: Empty state (`SC-01`) states the factual 1-sentence purpose + before/after diagram,
///   with zero empty marketing slogans (`音声素材を、使いやすく。`) anywhere in UI sources or frame.
/// - `C7-v2`: In-place plain-Japanese explanations accompany `.nomayeah`, C2PA (`[自動]`),
///   `-60 dBFS`, `CBR`/`VBR`, `ID3`/`LIST INFO`, and `Vorbis Comment` (Detail Settings).
/// - `C13-v2`: Labeled 3-zone silence ruler (`冒頭の無音`/`曲の音`/`末尾の無音`) shows live values,
///   value-explicit chips (`短め 250/500`, `標準 500/1000`, `ゆったり 1000/2000`), `上限超` past
///   2000 ms, and `無音はそのまま（長さは変えません）` when disabled.
#[test]
fn c_v2_craft_checks_purpose_plain_jargon_and_labeled_silence_ruler() {
    let mut bad = Vec::new();
    let v6 = VIEWPORTS[5]; // 1120x760 @ 100%

    // Static C6-v2 scan: ensure removed marketing slogan never re-enters `src/ui/*.rs`.
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
    for entry in fs::read_dir(&ui_dir).expect("read src/ui") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if matches!(name, "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs") {
            continue;
        }
        let source = fs::read_to_string(&path).expect("read ui source");
        if source.contains("音声素材を、使いやすく。") {
            bad.push(format!(
                "[C6-v2-SLOGAN] {name}: deprecated marketing slogan 「音声素材を、使いやすく。」 found"
            ));
        }
    }

    for th in THEMES {
        let prefix = format!("V6/{}", th.id);

        // 1. SC-01 Empty state (C6-v2, C7-v2 .nomayeah, C13-v2 ruler + chips)
        let mut h = build_app(v6, th);
        let painted_empty = collect_visible_painted_texts(&h);
        validate_c_v2_required_and_forbidden(
            &painted_empty,
            &[
                "WAV の前後の無音をそろえて、選んだ形式に変換します",
                "冒頭の無音",
                "曲の音",
                "末尾の無音",
                "500 ms",
                "1000 ms",
                "短め 250/500",
                "標準 500/1000",
                "ゆったり 1000/2000",
                ".nomayeah",
                "末尾 .nomayeah で元のファイルと区別",
            ],
            &["音声素材を、使いやすく。"],
            &format!("{prefix} SC-01"),
            &mut bad,
        );

        // 2. C13-v2: > 2000 ms overflow label + normalization OFF label
        h.state_mut().settings.head_ms = SilenceMs::new(3500);
        settle(&mut h);
        validate_c_v2_required_and_forbidden(
            &collect_visible_painted_texts(&h),
            &["3500 ms（上限超）"],
            &[],
            &format!("{prefix} SC-01/>2000ms"),
            &mut bad,
        );
        h.state_mut().settings.normalize_enabled = false;
        settle(&mut h);
        validate_c_v2_required_and_forbidden(
            &collect_visible_painted_texts(&h),
            &["無音はそのまま（長さは変えません）"],
            &[],
            &format!("{prefix} SC-01/norm-off"),
            &mut bad,
        );

        // 3. C7-v2: Detail Settings plain-Japanese jargon explanations (top + mid + bottom scroll)
        h.state_mut().settings = Settings::default();
        for f in MATRIX_FORMATS {
            h.state_mut().settings.formats = h.state().settings.formats.with(f);
        }
        h.state_mut().settings.fade_out = Some(FadeOut::default());
        h.state_mut().view.advanced_open = true;
        settle(&mut h);
        let mut adv_painted = collect_visible_painted_texts(&h);
        let adv_pt = pos2(
            h.ctx.content_rect().right() - 120.0,
            h.ctx.content_rect().center().y,
        );
        for _ in 0..5 {
            wheel_vertical(&mut h, adv_pt, -240.0);
            adv_painted.extend(collect_visible_painted_texts(&h));
        }
        scroll_to_bottom(&mut h, adv_pt, 5000.0);
        adv_painted.extend(collect_visible_painted_texts(&h));
        validate_c_v2_required_and_forbidden(
            &adv_painted,
            &[
                "CBR（固定ビットレート）は再生互換性重視",
                "ファイル容量を抑えるため、既定は",
                "無音の判定しきい値（-60 dBFS）",
                "この音量より小さい区間を無音とみなして冒頭・末尾の長さをそろえます。",
                "生成 AI ツールが付与した来歴データ（C2PA）を変換前に自動で取り除きます",
                "ソフト間の互換性を保つため、標準は ID3 と LIST INFO の両方へ同じタグを書きます。",
            ],
            &[],
            &format!("{prefix} SC-09/C7-v2"),
            &mut bad,
        );

        // 4. C7-v2: Neutral `[自動]` + plain-Japanese C2PA disclosure in TagAdjust inspector
        h.state_mut().view.advanced_open = false;
        h.state_mut().settings = Settings::default();
        queue_d8_tracks(&mut h);
        let first_id = h.state().session.track_ids()[0];
        let mut c2pa_snap = make_snapshot(
            PathBuf::from(D8_TRACK_SPECS[0].path),
            AudioFormat::Wav,
            None,
            None,
            None,
        );
        c2pa_snap
            .diagnostics
            .c2pa_locations
            .push("riff:C2PA".to_owned());
        h.state_mut().session.apply(WorkerEvent::MetadataRead(vec![(
            first_id,
            Ok(Box::new(c2pa_snap)),
        )]));
        h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        settle(&mut h);
        validate_c_v2_required_and_forbidden(
            &collect_visible_painted_texts(&h),
            &["自動", "AI 来歴情報（C2PA）を除去"],
            &[],
            &format!("{prefix} SC-05/C7-v2-c2pa"),
            &mut bad,
        );

        // 5. C3-v2 & C7-v2: Unexpanded SM-12 with auto-C2PA-only row must hide raw container
        //    identifiers (`id3:GEOB`, `riff:C2PA`) and never paint `p.edited` purple dot on the
        //    auto-C2PA-only row.
        h.state_mut().view.mode = AppMode::Metadata;
        let sm12_snaps = vec![
            make_snapshot(
                PathBuf::from(r"C:\Music\WinterEP\01_opening.mp3"),
                AudioFormat::Mp3,
                Some("Opening"),
                Some("Nayu"),
                None,
            ),
            make_snapshot(
                PathBuf::from(r"C:\Music\WinterEP\02_snowfield.wav"),
                AudioFormat::Wav,
                Some("Snowfield"),
                Some("Nayu"),
                None,
            ),
        ];
        let mut sm12_plan = make_save_plan_from_snaps(&sm12_snaps, "Winter EP", false, 0);
        sm12_plan.items[1].diff.c2pa_removals = vec!["id3:GEOB".to_owned()];
        sm12_plan.c2pa_removal_count = 1;
        h.state_mut().metadata.phase = MetadataPhase::PreviewingSave(Box::new(sm12_plan));
        settle(&mut h);
        validate_c_v2_required_and_forbidden(
            &collect_visible_painted_texts(&h),
            &[
                "自動",
                "AI 来歴情報（C2PA）を 1 ファイルから自動で除去します",
                "AI 来歴情報（C2PA）を除去",
            ],
            &["id3:GEOB", "riff:C2PA", "C2PA 除去:"],
            &format!("{prefix} SM-12/C7-v2-unexpanded"),
            &mut bad,
        );
        let p = super::theme::palette(&h.ctx);
        let row2_y = h.get_by_label("02_snowfield.wav").rect().center().y;
        fn find_edited_dot_in_band(
            shape: &egui::Shape,
            edited: egui::Color32,
            band_y: f32,
        ) -> bool {
            match shape {
                egui::Shape::Vec(v) => v.iter().any(|s| find_edited_dot_in_band(s, edited, band_y)),
                egui::Shape::Circle(c) => c.fill == edited && (c.center.y - band_y).abs() <= 16.0,
                _ => false,
            }
        }
        if h.output()
            .shapes
            .iter()
            .any(|cs| find_edited_dot_in_band(&cs.shape, p.edited, row2_y))
        {
            bad.push(format!(
                "[C3-v2] {prefix} SM-12: auto-C2PA-only row painted p.edited purple dot"
            ));
        }
    }

    assert!(
        bad.is_empty(),
        "Criterion C-v2 craft check violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Criterion C-v2: proves missing ruler zone labels, missing jargon
/// explanations, or a reintroduced marketing slogan are caught immediately.
#[test]
fn c_v2_canary_detects_slogan_or_missing_ruler_labels() {
    let mut bad = Vec::new();
    let broken = vec![
        ("音声素材を、使いやすく。".to_owned(), false),
        ("500 ms".to_owned(), false),
    ];
    validate_c_v2_required_and_forbidden(
        &broken,
        &[
            "WAV の前後の無音をそろえて、選んだ形式に変換します",
            "冒頭の無音",
            "曲の音",
            "末尾の無音",
        ],
        &["音声素材を、使いやすく。"],
        "canary",
        &mut bad,
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[C-v2-FORBIDDEN]") && m.contains("音声素材を、使いやすく。")),
        "C-v2 canary must reject deprecated slogan; got {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[C-v2-MISSING]") && m.contains("冒頭の無音")),
        "C-v2 canary must reject missing silence ruler zone label; got {bad:?}"
    );
}

// ============================================================================
// 6. Matrix v2.1 Playback Quality Gates (A23–A25) & Negative Canaries
//    (A26 + negative canary live in `src/playback/source.rs::tests`)
// ============================================================================

#[derive(Debug, Clone)]
struct AuditedPlaybackControl {
    label: String,
    is_playback_control: bool,
    has_signal_fill: bool,
}

fn is_playback_control_label(label: &str) -> bool {
    label.ends_with(" を試聴")
        || label.ends_with(" を再生")
        || label.ends_with(" を一時停止（再生中）")
        || label.ends_with(" の再生を再開（一時停止中）")
        || label.ends_with(" を読み込み中")
        || matches!(
            label,
            "再生"
                | "一時停止"
                | "読み込み中"
                | "試聴を停止して閉じる"
                | "再生を停止して閉じる"
                | "冒頭から試聴"
                | "末尾を試聴"
                | "変換前（元の音）を試聴"
                | "ミュート"
                | "ミュート解除"
                | "試聴音量を調整"
                | "再生音量を調整"
        )
        || label.starts_with("変換前（")
        || label.starts_with("変換後（")
}

fn collect_visible_a23_controls(h: &AppHarness<'_>) -> Vec<AuditedPlaybackControl> {
    let p = theme::palette(&h.ctx);
    let dock_rect = h
        .query_all_by_role(Role::Region)
        .find(|n| {
            let ak = n.accesskit_node();
            !ak.is_hidden()
                && ak.has_bounds()
                && matches!(ak.label().as_deref(), Some("試聴バー" | "再生バー"))
        })
        .map(|n| n.rect());
    let mut out = Vec::new();
    for role in [Role::Button, Role::RadioButton] {
        for n in h.query_all_by_role(role) {
            let ak = n.accesskit_node();
            if ak.is_hidden() || !ak.has_bounds() {
                continue;
            }
            let label = ak.label().unwrap_or_default();
            let rect = n.rect();
            let in_dock = dock_rect.is_some_and(|dr| dr.intersects(rect));
            out.push(AuditedPlaybackControl {
                is_playback_control: in_dock || is_playback_control_label(&label),
                label,
                has_signal_fill: button_has_painted_fill(h, rect, p.signal),
            });
        }
    }
    out
}

/// Core Gate A23 validator (shared by main gate and negative canary):
/// 1. ZERO playback buttons or A/B radio segments may paint `Tone::Primary` (`p.signal` fill).
/// 2. At most ONE `p.signal`-filled primary button may exist on the entire screen, matching
///    `expected_primary` when present.
fn validate_a23_playback_primary_exclusivity(
    controls: &[AuditedPlaybackControl],
    expected_primary: Option<&str>,
    state_tag: &str,
    bad: &mut Vec<String>,
) {
    for c in controls
        .iter()
        .filter(|c| c.is_playback_control && c.has_signal_fill)
    {
        bad.push(format!(
            "[A23-PLAYBACK-PRIMARY] {state_tag}: playback control {:?} MUST NOT paint p.signal Primary fill",
            c.label
        ));
    }
    let primaries: Vec<&str> = controls
        .iter()
        .filter(|c| c.has_signal_fill)
        .map(|c| c.label.as_str())
        .collect();
    match expected_primary {
        Some(exp) => {
            if primaries != [exp] {
                bad.push(format!(
                    "[A23-PRIMARY-SINGLE] {state_tag}: expected sole Primary button [{exp:?}], got {primaries:?}"
                ));
            }
        }
        None => {
            if !primaries.is_empty() {
                bad.push(format!(
                    "[A23-PRIMARY-NONE] {state_tag}: expected 0 Primary buttons, got {primaries:?}"
                ));
            }
        }
    }
}

/// Quality Gate A23 (`docs/ARCHITECTURE.md` §20 & §30):
/// Across `SC-17` (Before/AfterVirtual, Playing/Paused), `SC-18` (4-format + detail drawer),
/// `SC-19` (error dock), `SM-15` (clean & dirty Tag Edit), AND batch tools open during playback
/// (`SC-08 + SC-17`, `SM-09 + SM-15`) on wide (`V6`) & narrow (`V4`) × Ink (`T1`) & Paper (`T2`):
/// zero playback controls paint `Tone::Primary` (`p.signal`), and the screen's Primary CTA remains unique.
#[test]
fn a23_playback_ui_never_uses_primary_fill_and_preserves_single_primary_button() {
    use crate::session::playback::{
        ActivePlayback, ActivePlaybackContext, CompletedOutputTrack, PlaybackMode, PlaybackStatus,
        PlaybackTrackKey,
    };

    let sample_tracks = [
        (
            PathBuf::from(r"C:\Music\Album\01_opening.wav"),
            Some("Opening"),
            Some("Nayu"),
        ),
        (
            PathBuf::from(r"C:\Music\Album\02_theme.wav"),
            Some("Theme"),
            Some("Nayu"),
        ),
    ];

    let mut bad = Vec::new();
    for vp in [VIEWPORTS[5], VIEWPORTS[3]] {
        for th in THEMES {
            let prefix = format!("{}/{}", vp.id, th.id);

            // 1. SC-17 Before & AfterVirtual (Paused & Playing) -> sole Primary is 変換を開始
            let mut h = build_app(vp, th);
            queue_tracks(&mut h, &sample_tracks);
            for mode in [PlaybackMode::Before, PlaybackMode::AfterVirtual] {
                seed_matrix_convert_playback(&mut h, mode, None);
                h.state_mut().playback.status = PlaybackStatus::Playing;
                h.run_steps(2);
                let controls = collect_visible_a23_controls(&h);
                validate_a23_playback_primary_exclusivity(
                    &controls,
                    Some("変換を開始"),
                    &format!("{prefix} SC-17/{mode:?}/Playing"),
                    &mut bad,
                );
                h.state_mut().playback.status = PlaybackStatus::Paused;
                settle(&mut h);
                let controls = collect_visible_a23_controls(&h);
                validate_a23_playback_primary_exclusivity(
                    &controls,
                    Some("変換を開始"),
                    &format!("{prefix} SC-17/{mode:?}/Paused"),
                    &mut bad,
                );
            }

            // 2. SC-08 + SC-17: Batch tool open while playing -> sole Primary is プレビューを適用 (A20 + A23)
            h.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
            h.state_mut().view.convert_tools.active_tool = Some(ToolKind::TextList);
            h.state_mut().view.convert_tools.textlist_text = "Alpha\nBeta".to_owned();
            settle(&mut h);
            let controls = collect_visible_a23_controls(&h);
            validate_a23_playback_primary_exclusivity(
                &controls,
                Some("プレビューを適用"),
                &format!("{prefix} SC-08+SC-17 ToolOpen"),
                &mut bad,
            );
            h.state_mut().view.convert_tools.active_tool = None;
            h.state_mut().view.convert_mode = super::ConvertViewMode::ConvertFocus;

            // 3. SC-19 Error dock with 変換前を試聴 recovery button -> sole Primary stays 変換を開始
            seed_matrix_convert_playback(
                &mut h,
                PlaybackMode::AfterOutput(OutputFormatKind::Wav),
                Some(ProcessingError::from(&AppError::PlaybackFileMissing {
                    path: PathBuf::from(r"C:\Music\Out\01_opening.nomayeah.wav"),
                    detail: "missing".to_owned(),
                })),
            );
            settle(&mut h);
            let controls = collect_visible_a23_controls(&h);
            validate_a23_playback_primary_exclusivity(
                &controls,
                Some("変換を開始"),
                &format!("{prefix} SC-19 ErrorDock"),
                &mut bad,
            );

            // 4. SC-18 Completed 4-format A/B + detail drawer -> zero Primary (all done) & 0 playback signal fill
            let mut h18 = build_app(vp, th);
            queue_tracks(&mut h18, &sample_tracks);
            h18.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
                .with(OutputFormatKind::Mp3)
                .with(OutputFormatKind::Ogg)
                .with(OutputFormatKind::Flac);
            let job_ids = start_running(&mut h18);
            for job_id in job_ids {
                let f = h18
                    .state()
                    .session
                    .files
                    .iter()
                    .find(|f| f.id == job_id)
                    .expect("job");
                let fmt = f.output_format.unwrap_or(OutputFormatKind::Wav);
                let out_path = format!(r"C:\Music\Out\01_opening.nomayeah.{}", fmt.extension());
                let rep = make_report(&out_path, fmt.extension());
                h18.state_mut()
                    .session
                    .apply(WorkerEvent::ItemFinished(job_id, Ok(rep)));
            }
            h18.state_mut().session.apply(WorkerEvent::RunEnded);
            let id = h18.state().session.files[0].source_id;
            h18.state_mut().playback.active = Some(ActivePlayback {
                key: PlaybackTrackKey::ConvertTrack(id),
                file_name: "01_opening.wav".to_owned(),
                context: ActivePlaybackContext::ConvertCompleted {
                    source_id: id,
                    input_path: PathBuf::from(r"C:\Music\Album\01_opening.wav"),
                    outputs: OutputFormatKind::ALL
                        .into_iter()
                        .map(|format| CompletedOutputTrack {
                            format,
                            path: PathBuf::from(format!(
                                r"C:\Music\Out\01_opening.nomayeah.{}",
                                format.extension()
                            )),
                        })
                        .collect(),
                    selected_format: OutputFormatKind::Flac,
                    normalize: h18.state().settings.normalize_config(),
                    timing: None,
                },
                mode: PlaybackMode::AfterOutput(OutputFormatKind::Flac),
                position_frames: 48_000 * 10,
                total_frames: 48_000 * 60,
                sample_rate: 48_000,
                channels: 2,
                analysis: None,
                ended_naturally: false,
            });
            h18.state_mut().playback.status = PlaybackStatus::Paused;
            if !vp.is_narrow() {
                h18.state_mut().session.selection.select_only(id);
                h18.state_mut().view.convert_detail_open = true;
            }
            settle(&mut h18);
            let controls = collect_visible_a23_controls(&h18);
            validate_a23_playback_primary_exclusivity(
                &controls,
                Some("出力先フォルダーを開く"),
                &format!("{prefix} SC-18 Completed4Fmt"),
                &mut bad,
            );

            // 5. SM-15 Tag Edit (clean, dirty, and SM-09 tool open during playback)
            let mut hm = build_app(vp, th);
            switch_to_metadata(&mut hm);
            let snaps = vec![
                make_snapshot(
                    PathBuf::from(r"C:\Music\01_song.flac"),
                    AudioFormat::Flac,
                    Some("Song 1"),
                    Some("Nayu"),
                    Some("Album"),
                ),
                make_snapshot(
                    PathBuf::from(r"C:\Music\02_song.mp3"),
                    AudioFormat::Mp3,
                    Some("Song 2"),
                    Some("Nayu"),
                    Some("Album"),
                ),
            ];
            let ids = seed_metadata(&mut hm, snaps);
            seed_matrix_metadata_playback(&mut hm, "01_song.flac", AudioFormat::Flac, None);
            settle(&mut hm);
            let controls = collect_visible_a23_controls(&hm);
            validate_a23_playback_primary_exclusivity(
                &controls,
                None,
                &format!("{prefix} SM-15 Clean"),
                &mut bad,
            );

            hm.state_mut().metadata.selection.select_only(ids[0]);
            hm.state_mut()
                .metadata
                .apply(MetadataCommand::ApplyPatchToSelection {
                    patch: Box::new(TagPatch {
                        album: FieldPatch::Set("Edited Album".to_owned()),
                        ..TagPatch::default()
                    }),
                    description: "A23".to_owned(),
                    coalesce_key: None,
                });
            hm.state_mut().metadata.selection.clear();
            settle(&mut hm);
            let controls = collect_visible_a23_controls(&hm);
            validate_a23_playback_primary_exclusivity(
                &controls,
                Some("変更を確認して上書き保存 (Ctrl+S)"),
                &format!("{prefix} SM-15 Dirty"),
                &mut bad,
            );

            hm.state_mut().view.tools.active_tool = Some(ToolKind::TextList);
            hm.state_mut().view.tools.textlist_text = "One\nTwo".to_owned();
            settle(&mut hm);
            let controls = collect_visible_a23_controls(&hm);
            validate_a23_playback_primary_exclusivity(
                &controls,
                Some("プレビューを適用"),
                &format!("{prefix} SM-09+SM-15 ToolOpen"),
                &mut bad,
            );
        }
    }

    assert!(
        bad.is_empty(),
        "A23 playback primary-button exclusivity violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A23: proves a signal-filled playback button, a signal-filled A/B
/// radio segment, or competing primary buttons are all caught immediately.
#[test]
fn a23_canary_detects_signal_filled_playback_control_or_competing_primary() {
    let mut bad = Vec::new();
    let broken = vec![
        AuditedPlaybackControl {
            label: "変換を開始".to_owned(),
            is_playback_control: false,
            has_signal_fill: true,
        },
        AuditedPlaybackControl {
            label: "一時停止".to_owned(),
            is_playback_control: true,
            has_signal_fill: true,
        },
        AuditedPlaybackControl {
            label: "変換後（無音調整後）".to_owned(),
            is_playback_control: true,
            has_signal_fill: true,
        },
    ];
    validate_a23_playback_primary_exclusivity(&broken, Some("変換を開始"), "canary", &mut bad);
    assert!(
        bad.iter()
            .any(|m| m.contains("[A23-PLAYBACK-PRIMARY]") && m.contains("一時停止")),
        "A23 canary must reject signal-filled play/pause button; got {bad:?}"
    );
    assert!(
        bad.iter()
            .any(|m| m.contains("[A23-PLAYBACK-PRIMARY]") && m.contains("変換後")),
        "A23 canary must reject signal-filled A/B segment; got {bad:?}"
    );
    assert!(
        bad.iter().any(|m| m.contains("[A23-PRIMARY-SINGLE]")),
        "A23 canary must reject competing primary buttons; got {bad:?}"
    );
}

fn build_playback_matrix_app(
    vp: ViewportSpec,
    th: ThemeSpec,
    reduce_motion: bool,
    prefs_path: PathBuf,
) -> (
    AppHarness<'static>,
    crate::playback::fake::FakeAudioController,
) {
    let (fake, ctrl) = crate::playback::fake::FakeAudioOutput::new(44_100);
    let mut h = Harness::builder()
        .with_size(vp.logical_size())
        .with_pixels_per_point(vp.zoom)
        .build_eframe(move |cc| {
            let mut app = super::App::new_with_playback_output(cc, prefs_path, Box::new(fake));
            app.view.prefs = UiPreferences {
                theme: th.mode,
                reduce_motion,
                zoom_factor: 1.0,
                ..UiPreferences::default()
            };
            app.view.zoom_seen = 1.0;
            app.presets = builtin_presets();
            theme::apply_preferences(&cc.egui_ctx, &app.view.prefs);
            app
        });
    h.run();
    h.run();
    (h, ctrl)
}

fn wait_matrix_playback_playing(h: &mut AppHarness<'_>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.state().playback.status != crate::session::playback::PlaybackStatus::Playing {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PlaybackStatus::Playing; status={:?}",
            h.state().playback.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_matrix_playback_error(h: &mut AppHarness<'_>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(
        h.state().playback.status,
        crate::session::playback::PlaybackStatus::Error(_)
    ) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PlaybackStatus::Error; status={:?}",
            h.state().playback.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Core Gate A24 validator (shared by main gate and negative canary):
/// Checks zero periodic repaint, settled `try_run()` within `max_steps = 4`, zero post-settle
/// repaint request, and discrete (non-tick-spam) `Role::Status` announcements.
fn validate_a24_non_playing_repaint_invariants(
    needs_periodic_repaint: bool,
    requested_repaint_after_settle: bool,
    try_run_ok: bool,
    status_changed_on_playhead_tick: bool,
    state_tag: &str,
    bad: &mut Vec<String>,
) {
    if needs_periodic_repaint {
        bad.push(format!(
            "[A24-PERIODIC-REPAINT] {state_tag}: non-playing state reported needs_periodic_repaint() == true"
        ));
    }
    if requested_repaint_after_settle {
        bad.push(format!(
            "[A24-REPAINT-REQUESTED] {state_tag}: settled non-playing frame still requested repaint"
        ));
    }
    if !try_run_ok {
        bad.push(format!(
            "[A24-MAX-STEPS] {state_tag}: non-playing state failed to settle within Harness max_steps=4"
        ));
    }
    if status_changed_on_playhead_tick {
        bad.push(format!(
            "[A24-STATUS-SPAM] {state_tag}: Role::Status announcement mutated on continuous playhead tick"
        ));
    }
}

/// Quality Gate A24 (`docs/ARCHITECTURE.md` §20 & §30):
/// Proves zero repaint requests and `max_steps = 4` settling in `Stopped`, `Paused`, and `Error`
/// across both Convert (`SC-17`/`SC-19`) and Tag Edit (`SM-15`) with normal and `reduce_motion`,
/// and verifies `Role::Status` never spams screen readers during playhead progression.
#[test]
fn a24_non_playing_states_request_zero_repaints_and_preserve_max_steps_4() {
    use crate::session::playback::PlaybackCommand;

    let tmp = tempfile::tempdir().expect("tempdir for A24");
    let wav_path = tmp.path().join("01_a24_gate.wav");
    write_a21_d8_wav(&wav_path, 44_100, 400, 1_800, 400);

    let mut bad = Vec::new();
    for (th, reduce_motion) in [(THEMES[0], false), (THEMES[1], true)] {
        let tag_base = format!("{}/rm={reduce_motion}", th.id);
        let (mut h, ctrl) = build_playback_matrix_app(
            VIEWPORTS[5],
            th,
            reduce_motion,
            tmp.path()
                .join(format!("prefs_{}_{reduce_motion}.json", th.id)),
        );

        // 1. Stopped state (before any playback)
        let try_ok = h.try_run().is_ok();
        validate_a24_non_playing_repaint_invariants(
            h.state().playback.needs_periodic_repaint(),
            h.ctx.has_requested_repaint(),
            try_ok,
            false,
            &format!("{tag_base} Stopped"),
            &mut bad,
        );

        // Queue real WAV and start Playing
        h.state_mut().add(std::slice::from_ref(&wav_path));
        h.run_steps(4);
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "01_a24_gate.wav を試聴",
            &format!("{tag_base} play"),
            &mut bad,
        );
        wait_matrix_playback_playing(&mut h);
        assert!(
            h.state().playback.needs_periodic_repaint(),
            "Playing state must request periodic repaints"
        );

        // Verify continuous playhead tick does NOT mutate Role::Status announcement (NVDA non-spam §4.3)
        let status_before = h.state().playback.status_announcement().map(str::to_owned);
        ctrl.pump_frames(2048);
        h.step();
        let status_after = h.state().playback.status_announcement().map(str::to_owned);
        let status_tick_spam = status_before != status_after;

        // 2. Paused state -> 0 repaints & max_steps = 4
        h.state_mut().apply_playback(PlaybackCommand::Pause);
        let try_ok = h.try_run().is_ok();
        validate_a24_non_playing_repaint_invariants(
            h.state().playback.needs_periodic_repaint(),
            h.ctx.has_requested_repaint(),
            try_ok,
            status_tick_spam,
            &format!("{tag_base} SC-17 Paused"),
            &mut bad,
        );

        // 3. Error state (PlaybackNoDevice) -> 0 repaints & max_steps = 4
        ctrl.set_open_error(Some(
            crate::playback::wasapi::PlaybackDeviceError::NoOutputDevice,
        ));
        h.state_mut().apply_playback(PlaybackCommand::Resume);
        wait_matrix_playback_error(&mut h);
        let try_ok = h.try_run().is_ok();
        validate_a24_non_playing_repaint_invariants(
            h.state().playback.needs_periodic_repaint(),
            h.ctx.has_requested_repaint(),
            try_ok,
            false,
            &format!("{tag_base} SC-19 Error"),
            &mut bad,
        );

        // 4. Tag Edit SM-15 Paused -> 0 repaints & max_steps = 4
        ctrl.set_open_error(None);
        h.state_mut().apply_playback(PlaybackCommand::Stop);
        h.state_mut().view.mode = AppMode::Metadata;
        let snap = crate::metadata::read_metadata(&wav_path).expect("read wav metadata");
        let meta_id = h.state_mut().metadata.push_snapshot(snap, 64_000);
        h.state_mut().metadata.selection.select_only(meta_id);
        settle(&mut h);
        click_control_real_pointer(
            &mut h,
            Role::Button,
            "01_a24_gate.wav を再生",
            &format!("{tag_base} meta play"),
            &mut bad,
        );
        wait_matrix_playback_playing(&mut h);
        h.state_mut().apply_playback(PlaybackCommand::Pause);
        let try_ok = h.try_run().is_ok();
        validate_a24_non_playing_repaint_invariants(
            h.state().playback.needs_periodic_repaint(),
            h.ctx.has_requested_repaint(),
            try_ok,
            false,
            &format!("{tag_base} SM-15 Paused"),
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A24 non-playing repaint / H12 violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A24: proves (a) the validator flags periodic repaint, post-settle
/// repaint, max_steps failure, and status tick spam, and (b) injecting a 33 ms repaint request
/// during `Paused` makes `Harness::try_run()` fail explicitly at `max_steps = 4`.
#[test]
fn a24_canary_detects_non_playing_repaint_or_status_tick_spam() {
    let mut bad = Vec::new();
    validate_a24_non_playing_repaint_invariants(true, true, false, true, "canary", &mut bad);
    assert!(bad.iter().any(|m| m.contains("[A24-PERIODIC-REPAINT]")));
    assert!(bad.iter().any(|m| m.contains("[A24-REPAINT-REQUESTED]")));
    assert!(bad.iter().any(|m| m.contains("[A24-MAX-STEPS]")));
    assert!(bad.iter().any(|m| m.contains("[A24-STATUS-SPAM]")));

    struct LeakyPausedRepaint;
    impl egui::Plugin for LeakyPausedRepaint {
        fn debug_name(&self) -> &'static str {
            "a24_leaky_paused_repaint"
        }
        fn on_end_pass(&mut self, ui: &mut egui::Ui) {
            ui.ctx().request_repaint();
        }
    }
    let mut h = build_app(VIEWPORTS[5], THEMES[0]);
    queue_tracks(
        &mut h,
        &[(PathBuf::from(r"C:\Music\01.wav"), Some("One"), Some("Nayu"))],
    );
    seed_matrix_convert_playback(
        &mut h,
        crate::session::playback::PlaybackMode::AfterVirtual,
        None,
    );
    h.ctx.add_plugin(LeakyPausedRepaint);
    let err = h
        .try_run()
        .expect_err("A24 canary: leaky repaint during Paused MUST fail Harness::try_run()");
    assert_eq!(err.max_steps, 4);
}

/// Core Gate A25 validator (shared by main gate and negative canary):
/// Ensures playback is fully stopped and dock closed before entering any disk-writing phase.
fn validate_a25_pre_write_stopped(
    status: &crate::session::playback::PlaybackStatus,
    dock_visible: bool,
    trigger: &str,
    bad: &mut Vec<String>,
) {
    if !matches!(status, crate::session::playback::PlaybackStatus::Stopped) {
        bad.push(format!(
            "[A25-STILL-ACTIVE] {trigger}: playback status was {status:?} instead of Stopped"
        ));
    }
    if dock_visible {
        bad.push(format!(
            "[A25-DOCK-OPEN] {trigger}: playback dock remained visible after stop trigger"
        ));
    }
}

/// Quality Gate A25 (`docs/ARCHITECTURE.md` §20 & §30):
/// Proves synchronous stop + OS file-handle release across ALL 6 lifecycle & write triggers:
/// 1. Pause releases OS file handle (verified by Windows `std::fs::rename` round-trip)
/// 2. Convert start (`Phase::Running`) synchronously stops playback before conversion worker runs
/// 3. Workspace tab switch (`Convert` <-> `Metadata`) stops playback & closes dock
/// 4. Playing row removal & queue/list clear stop playback & close dock
/// 5. Tag Edit Save (`MetadataPhase::Saving`) synchronously stops & writes with 0 `FileLocked`
/// 6. Tag Edit Disk Undo (`MetadataPhase::Undoing`) synchronously stops & restores with 0 `FileLocked`.
#[test]
fn a25_pre_write_sync_stop_and_os_handle_release_across_all_triggers() {
    use crate::session::playback::PlaybackStatus;

    let tmp = tempfile::tempdir().expect("tempdir for A25");
    let wav_path = tmp.path().join("01_a25_lockcheck.wav");
    write_a21_d8_wav(&wav_path, 44_100, 300, 1_500, 300);

    let (mut h, _ctrl) = build_playback_matrix_app(
        VIEWPORTS[5],
        THEMES[0],
        false,
        tmp.path().join("prefs_a25.json"),
    );
    let mut bad = Vec::new();

    // 1. Add real WAV, start playing, pump frames so the worker holds an active OS handle,
    //    then click the real Pause button -> verify OS file handle is released synchronously
    //    so BOTH atomic `NamedTempFile::persist` and Windows exclusive write open succeed on
    //    the VERY FIRST attempt with zero retries (design §2.5, verification plan §2.5 A25).
    h.state_mut().add(std::slice::from_ref(&wav_path));
    h.run_steps(4);
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を試聴",
        "A25 play 1",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);
    let _ = _ctrl.pump_frames(2_048);

    click_control_real_pointer(
        &mut h,
        Role::Button,
        "一時停止",
        "A25 pause click",
        &mut bad,
    );
    if h.state().playback.status != PlaybackStatus::Paused {
        bad.push(format!(
            "[A25-PAUSE-STATE] expected Paused immediately after clicking Pause, got {:?}",
            h.state().playback.status
        ));
    }
    let original_bytes = std::fs::read(&wav_path).expect("read wav bytes");
    {
        let mut tmp_file = tempfile::NamedTempFile::new_in(tmp.path()).expect("named temp");
        std::io::Write::write_all(&mut tmp_file, &original_bytes).expect("write temp");
        if let Err(err) = tmp_file.persist(&wav_path) {
            bad.push(format!(
                "[A25-PAUSE-LOCK] first-attempt atomic persist failed immediately after Pause: {err}"
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        if let Err(err) = std::fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&wav_path)
        {
            bad.push(format!(
                "[A25-PAUSE-EXCL] first-attempt exclusive write open failed immediately after Pause: {err}"
            ));
        }
    }

    // 2. Resume playing via real button -> start real conversion (Phase::Running) -> sync stop BEFORE conversion!
    click_control_real_pointer(&mut h, Role::Button, "再生", "A25 resume click", &mut bad);
    wait_matrix_playback_playing(&mut h);
    let settings = h.state().settings.clone();
    h.state_mut().apply(Command::ProcessAll(settings.clone()));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(h.state().session.phase, crate::session::Phase::Ready(_)) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Plan Ready"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    h.state_mut().apply(Command::ProcessAll(settings));
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "Phase::Running",
        &mut bad,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !matches!(h.state().session.phase, crate::session::Phase::Idle) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Convert completion"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let summary = h
        .state()
        .session
        .last_summary
        .as_ref()
        .expect("convert summary");
    if summary.failed != 0 {
        bad.push(format!(
            "[A25-CONVERT-FAIL] conversion failed with {} errors after sync stop",
            summary.failed
        ));
    }

    // 3. Remove playing row & Clear queue stop playback cleanly via real UI controls
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を試聴",
        "A25 play completed",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav の操作メニュー",
        "A25 row menu",
        &mut bad,
    );
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "一覧から外す",
        "A25 remove row",
        &mut bad,
    );
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "RemoveTrack",
        &mut bad,
    );

    h.state_mut().add(std::slice::from_ref(&wav_path));
    h.run_steps(4);
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を試聴",
        "A25 play before clear",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);
    click_control_real_pointer(&mut h, Role::Button, "クリア", "A25 clear", &mut bad);
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "Command::Reset",
        &mut bad,
    );

    // 4. Workspace tab switch (Convert <-> Metadata) stops playback & closes dock
    h.state_mut().add(std::slice::from_ref(&wav_path));
    h.run_steps(4);
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を試聴",
        "A25 play before tab switch",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);
    click_control_real_pointer(&mut h, Role::Tab, "タグ編集", "A25 tab switch", &mut bad);
    settle(&mut h);
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "SwitchMode Convert->Metadata",
        &mut bad,
    );

    // 5. Tag Edit Saving & Undoing sync-stop barrier + real on-disk write with 0 FileLocked
    let snap = crate::metadata::read_metadata(&wav_path).expect("read wav for tag edit");
    let meta_id = h.state_mut().metadata.push_snapshot(snap, 64_000);
    h.state_mut().metadata.selection.select_only(meta_id);
    h.state_mut()
        .metadata
        .apply(MetadataCommand::ApplyPatchToSelection {
            patch: Box::new(TagPatch {
                title: FieldPatch::Set("A25 Saved Title".to_owned()),
                ..TagPatch::default()
            }),
            description: "A25 edit".to_owned(),
            coalesce_key: None,
        });
    settle(&mut h);

    // Start playing WAV in Tag Edit, then run Save directly while playing!
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を再生",
        "A25 meta play save",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);

    h.state_mut()
        .apply_metadata(MetadataCommand::RequestSavePreview);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(h.state().metadata.phase, MetadataPhase::PreviewingSave(_)) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for SavePreview"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    h.state_mut().apply_metadata(MetadataCommand::ConfirmSave);
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "MetadataPhase::Saving",
        &mut bad,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !matches!(h.state().metadata.phase, MetadataPhase::Idle) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Save completion"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let save_failed = h
        .state()
        .metadata
        .items
        .iter()
        .filter(|it| matches!(it.status, MetadataEntryStatus::Failed(_)))
        .count();
    if save_failed != 0 {
        bad.push(format!(
            "[A25-SAVE-LOCK] Tag Edit save failed ({save_failed}) while file was playing"
        ));
    }

    // 6. Start playing again, then execute Disk Undo -> sync-stop barrier & 0 FileLocked!
    let batch_id = h
        .state()
        .metadata
        .last_batch
        .as_ref()
        .and_then(|b| b.batch_id.clone())
        .expect("undo batch created by save");
    click_control_real_pointer(
        &mut h,
        Role::Button,
        "01_a25_lockcheck.wav を再生",
        "A25 meta play undo",
        &mut bad,
    );
    wait_matrix_playback_playing(&mut h);
    h.state_mut()
        .apply_metadata(MetadataCommand::RequestDiskUndo { batch_id });
    validate_a25_pre_write_stopped(
        &h.state().playback.status,
        h.state().playback.is_dock_visible(),
        "MetadataPhase::Undoing",
        &mut bad,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !matches!(h.state().metadata.phase, MetadataPhase::Idle) {
        h.step();
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Undo completion"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Some(err) = &h.state().metadata.last_error {
        bad.push(format!(
            "[A25-UNDO-LOCK] Tag Edit disk undo failed while file was playing: {err}"
        ));
    }

    assert!(
        bad.is_empty(),
        "A25 pre-write stop / handle-release violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A25: proves (a) the validator flags active playback or open dock
/// upon entering a write phase, and (b) on Windows, an intentionally held read handle genuinely
/// blocks `std::fs::rename` until released (proving the OS lock test is falsifiable).
#[test]
fn a25_canary_detects_active_playback_on_write_and_real_windows_file_lock() {
    use crate::session::playback::PlaybackStatus;

    let mut bad = Vec::new();
    validate_a25_pre_write_stopped(&PlaybackStatus::Playing, true, "canary-write", &mut bad);
    assert!(bad.iter().any(|m| m.contains("[A25-STILL-ACTIVE]")));
    assert!(bad.iter().any(|m| m.contains("[A25-DOCK-OPEN]")));

    #[cfg(windows)]
    {
        let tmp = tempfile::tempdir().expect("tempdir for A25 canary");
        let fpath = tmp.path().join("held_handle.wav");
        std::fs::write(&fpath, b"RIFF0000WAVE").expect("write");
        let held = std::fs::File::open(&fpath).expect("open held read handle");
        let mut tmp_blocked = tempfile::NamedTempFile::new_in(tmp.path()).expect("named temp");
        std::io::Write::write_all(&mut tmp_blocked, b"RIFF0000WAVE").expect("write temp");
        assert!(
            tmp_blocked.persist(&fpath).is_err(),
            "A25 Windows canary: an un-released File handle MUST block atomic persist replacement"
        );
        drop(held);
        let mut tmp_ok = tempfile::NamedTempFile::new_in(tmp.path()).expect("named temp 2");
        std::io::Write::write_all(&mut tmp_ok, b"RIFF0000WAVE").expect("write temp 2");
        tmp_ok
            .persist(&fpath)
            .expect("atomic persist replacement must succeed once File handle is dropped");
    }
}

// ===========================================================================
// Matrix v2.2 Automated Gates A27–A30 (UI Density, Typography, Icons & UD v3)
// (`docs/ARCHITECTURE.md` §20 & §31, Matrix v2.2)
// ===========================================================================

fn validate_a27_spacing_scale(gaps: [f32; 4], bad: &mut Vec<String>) {
    let names = ["GAP_INLINE", "GAP_RELATED", "GAP_GROUP", "GAP_SECTION"];
    for (name, g) in names.iter().zip(gaps) {
        if g <= 0.0 || (g % 4.0).abs() > 0.01 {
            bad.push(format!(
                "[A27-GRID] {name}={g} is not a positive 4 px multiple"
            ));
        }
    }
    for i in 0..3 {
        let ratio = gaps[i + 1] / gaps[i].max(0.001);
        if gaps[i + 1] <= gaps[i] || ratio < 1.5 - 0.001 {
            bad.push(format!(
                "[A27-RATIO] {} ({}) -> {} ({}) ratio {ratio:.2}x < 1.5x",
                names[i],
                gaps[i],
                names[i + 1],
                gaps[i + 1]
            ));
        }
    }
}

fn validate_a27_proximity_pair(
    label_to_input: f32,
    input_to_next_label: f32,
    ctx: &str,
    bad: &mut Vec<String>,
) {
    if (label_to_input - theme::GAP_INLINE).abs() > 1.5 {
        bad.push(format!(
            "[A27-PROXIMITY-IN] {ctx}: label->input gap {label_to_input:.1} != {} (±1.5)",
            theme::GAP_INLINE
        ));
    }
    if (input_to_next_label - theme::GAP_GROUP).abs() > 1.5 {
        bad.push(format!(
            "[A27-PROXIMITY-OUT] {ctx}: input->next-label gap {input_to_next_label:.1} != {} (±1.5)",
            theme::GAP_GROUP
        ));
    }
    if input_to_next_label < label_to_input * 2.5 {
        bad.push(format!(
            "[A27-PROXIMITY-RATIO] {ctx}: group/inline gap ratio too weak ({label_to_input:.1} vs {input_to_next_label:.1})"
        ));
    }
}

fn collect_horizontal_hairlines(h: &AppHarness<'_>, max_x: f32, min_len: f32) -> Vec<f32> {
    fn walk(shape: &egui::Shape, max_x: f32, min_len: f32, out: &mut Vec<f32>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, max_x, min_len, out);
                }
            }
            egui::Shape::LineSegment { points, stroke } => {
                let [a, b] = *points;
                if stroke.width > 0.0
                    && stroke.width <= 1.5
                    && (a.y - b.y).abs() <= 0.5
                    && a.x.max(b.x) <= max_x
                    && (b.x - a.x).abs() >= min_len
                {
                    out.push(a.y);
                }
            }
            _ => {}
        }
    }
    let mut ys = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, max_x, min_len, &mut ys);
    }
    ys.sort_by(|a, b| a.total_cmp(b));
    ys.dedup_by(|a, b| (*a - *b).abs() <= 1.0);
    ys
}

fn collect_vertical_hairlines(h: &AppHarness<'_>, y_range: egui::Rangef, min_len: f32) -> Vec<f32> {
    fn walk(shape: &egui::Shape, y_range: egui::Rangef, min_len: f32, out: &mut Vec<f32>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, y_range, min_len, out);
                }
            }
            egui::Shape::LineSegment { points, stroke } => {
                let [a, b] = *points;
                if stroke.width > 0.0
                    && stroke.width <= 1.5
                    && (a.x - b.x).abs() <= 0.5
                    && a.y.min(b.y) >= y_range.min - 2.0
                    && a.y.max(b.y) <= y_range.max + 2.0
                    && (b.y - a.y).abs() >= min_len
                {
                    out.push(a.x);
                }
            }
            _ => {}
        }
    }
    let mut xs = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, y_range, min_len, &mut xs);
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup_by(|a, b| (*a - *b).abs() <= 1.0);
    xs
}

/// Gate A27 (Matrix v2.2): Verifies the 4-step semantic spacing hierarchy (`4/8/16/24`),
/// zero left-panel scrollbar & symmetric 24 pt section dividers at V6, and exact 4:1
/// label->input (4 pt) vs input->next-label (16 pt) proximity ratio in both inspectors.
#[test]
fn a27_spacing_hierarchy_proximity_and_symmetric_dividers() {
    let mut bad = Vec::new();
    validate_a27_spacing_scale(
        [
            theme::GAP_INLINE,
            theme::GAP_RELATED,
            theme::GAP_GROUP,
            theme::GAP_SECTION,
        ],
        &mut bad,
    );

    let v6 = VIEWPORTS[5];
    for th in THEMES {
        // 1. V6 Left panel: 0 scrollbars + 3 horizontal section dividers cleanly placed inside left panel.
        let h_sc01 = build_app(v6, th);
        let left_scrollbars = h_sc01
            .query_all_by_role(Role::ScrollBar)
            .filter(|n| !n.accesskit_node().is_hidden() && n.rect().right() <= 345.0)
            .count();
        if left_scrollbars != 0 {
            bad.push(format!(
                "[A27-SCROLL] V6/{} SC-01: left panel has {left_scrollbars} scrollbar(s)",
                th.id
            ));
        }
        // 1b. M1 worst-case combination at V6 (1120×760) & V5 (900×760): WAV track queued +
        //     custom output folder + head_ms > 2000 ms (3000 & 3500 ms) + sole WAV click guard hint.
        //     Zero left-panel scrollbar and bottom explanation line must sit fully unclipped.
        for vp_m1 in [VIEWPORTS[5], VIEWPORTS[4]] {
            let left_w = if vp_m1.phys_w >= 1000.0 { 344.0 } else { 320.0 };
            for overflow_ms in [3000_u32, 3500_u32] {
                let mut h_m1 = build_app(vp_m1, th);
                queue_tracks(
                    &mut h_m1,
                    &[(
                        PathBuf::from("C:/Music/01_opening.wav"),
                        Some("Opening"),
                        Some("Nayu"),
                    )],
                );
                h_m1.state_mut().settings.output_dir = Some(PathBuf::from(r"D:\Exports\WinterEP"));
                h_m1.state_mut().settings.head_ms = SilenceMs::new(overflow_ms);
                settle(&mut h_m1);
                let wav_rect = h_m1.get_by_role_and_label(Role::CheckBox, "WAV").rect();
                h_m1.input_mut()
                    .events
                    .push(egui::Event::PointerMoved(wav_rect.center()));
                h_m1.step();
                h_m1.input_mut().events.push(egui::Event::PointerButton {
                    pos: wav_rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
                h_m1.step();
                h_m1.input_mut().events.push(egui::Event::PointerButton {
                    pos: wav_rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
                settle(&mut h_m1);
                if !h_m1.state().view.format_guard_hint {
                    bad.push(format!(
                        "[A27-M1-GUARD] {}/{} ({overflow_ms}ms): clicking sole WAV did not show guard hint",
                        vp_m1.id, th.id
                    ));
                }
                let m1_scrollbars = h_m1
                    .query_all_by_role(Role::ScrollBar)
                    .filter(|n| !n.accesskit_node().is_hidden() && n.rect().right() <= left_w + 4.0)
                    .count();
                if m1_scrollbars != 0 {
                    bad.push(format!(
                        "[A27-M1-SCROLL] {}/{} ({overflow_ms}ms): left panel sprouted {m1_scrollbars} scrollbar(s) in custom-dir + overflow + guard-hint state",
                        vp_m1.id, th.id
                    ));
                }
                let exec_bar_top = vp_m1.logical_size().y - theme::EXEC_BAR_HEIGHT;
                let suffix_note = collect_painted_text_bounds(&h_m1)
                    .into_iter()
                    .find(|(t, r)| t.contains("元のファイルと区別") && r.left() <= left_w);
                match suffix_note {
                    Some((_, r)) if r.bottom() <= exec_bar_top - 4.0 => {}
                    Some((_, r)) => bad.push(format!(
                        "[A27-M1-CLIP] {}/{} ({overflow_ms}ms): suffix note bottom={:.1} clips near exec bar top={:.1}",
                        vp_m1.id, th.id, r.bottom(), exec_bar_top
                    )),
                    None => bad.push(format!(
                        "[A27-M1-MISSING] {}/{} ({overflow_ms}ms): suffix note missing from left panel",
                        vp_m1.id, th.id
                    )),
                }
            }
        }
        // 1c. S1 & S2 Tag Edit toolbar ergonomics:
        //     - S1 (V6 1120×760): 「ファイル名からタグ…」 directly visible on Row 1.
        //     - S2 (V1 720×560): 3 groups on Row 1 keep 16 pt gap + centered vertical hairline dividers.
        {
            let mut h_s1 = build_app(v6, th);
            h_s1.state_mut().view.mode = AppMode::Metadata;
            settle(&mut h_s1);
            let add_r = h_s1.get_by_role_and_label(Role::Button, "追加").rect();
            match h_s1.query_by_role_and_label(Role::Button, "ファイル名からタグ…") {
                Some(fn_btn) => {
                    if (fn_btn.rect().center().y - add_r.center().y).abs() > 2.0 {
                        bad.push(format!(
                            "[A27-S1-ROW] V6/{} Tag Edit: ファイル名からタグ… wrapped off Row 1: {:?}",
                            th.id,
                            fn_btn.rect()
                        ));
                    }
                }
                None => bad.push(format!(
                    "[A27-S1-DIRECT] V6/{} Tag Edit: ファイル名からタグ… hidden in menu at default 1120×760",
                    th.id
                )),
            }

            let mut h_s2 = build_app(VIEWPORTS[0], th);
            h_s2.state_mut().view.mode = AppMode::Metadata;
            settle(&mut h_s2);
            let clear_r = h_s2.get_by_role_and_label(Role::Button, "クリア").rect();
            let tool_r = h_s2.get_by_role_and_label(Role::Button, "ツール…").rect();
            let hist_r = h_s2
                .get_by_role_and_label(Role::Button, "上書き保存の履歴")
                .rect();
            let gap1 = tool_r.left() - clear_r.right();
            let gap2 = hist_r.left() - tool_r.right();
            if (gap1 - theme::GAP_GROUP).abs() > 1.5 || (gap2 - theme::GAP_GROUP).abs() > 1.5 {
                bad.push(format!(
                    "[A27-S2-GAP] V1/{} Tag Edit narrow toolbar group gaps must be 16 pt: gap1={gap1:.1}, gap2={gap2:.1}",
                    th.id
                ));
            }
            let vlines = collect_vertical_hairlines(&h_s2, clear_r.y_range(), 16.0);
            let has_div1 = vlines
                .iter()
                .any(|&x| x > clear_r.right() + 2.0 && x < tool_r.left() - 2.0);
            let has_div2 = vlines
                .iter()
                .any(|&x| x > tool_r.right() + 2.0 && x < hist_r.left() - 2.0);
            if !has_div1 || !has_div2 {
                bad.push(format!(
                    "[A27-S2-DIVIDER] V1/{} Tag Edit narrow toolbar missing group dividers (div1={has_div1}, div2={has_div2}, vlines={vlines:?})",
                    th.id
                ));
            }

            // V4 (720×560@150%, 480 pt logical): Group 3 wraps to Row 2, so Row 1 must NOT leave
            // a dangling vertical hairline to the right of `ツール…`.
            let mut h_s2_v4 = build_app(VIEWPORTS[3], th);
            h_s2_v4.state_mut().view.mode = AppMode::Metadata;
            settle(&mut h_s2_v4);
            let clear_v4 = h_s2_v4.get_by_role_and_label(Role::Button, "クリア").rect();
            let tool_v4 = h_s2_v4
                .get_by_role_and_label(Role::Button, "ツール…")
                .rect();
            let hist_v4 = h_s2_v4
                .get_by_role_and_label(Role::Button, "上書き保存の履歴")
                .rect();
            if hist_v4.top() > tool_v4.bottom() {
                let vlines_v4 = collect_vertical_hairlines(&h_s2_v4, clear_v4.y_range(), 16.0);
                let has_dangling = vlines_v4.iter().any(|&x| x > tool_v4.right());
                if has_dangling {
                    bad.push(format!(
                        "[A27-S2-DANGLING] V4/{} Tag Edit wrapped Row 1 has dangling divider after ツール… (tool_right={:.1}, vlines={vlines_v4:?})",
                        th.id,
                        tool_v4.right()
                    ));
                }
            }
        }
        let dividers = collect_horizontal_hairlines(&h_sc01, 344.0, 260.0);
        if dividers.len() < 3 {
            bad.push(format!(
                "[A27-DIVIDER] V6/{} SC-01: expected >= 3 left-panel section dividers, got {dividers:?}",
                th.id
            ));
        } else {
            // Check symmetry around Divider 1 (between Purpose chips & Silence toggle)
            // and Divider 2 (between Silence chips & Format heading).
            let purpose_bot = h_sc01.get_by_label("標準 (WAV)").rect().bottom();
            let silence_top = h_sc01.get_by_label("無音正規化を適用").rect().top();
            let d0 = dividers[0];
            let above0 = d0 - purpose_bot;
            let below0 = silence_top - d0;
            if (above0 - below0).abs() > 2.5 || (above0 + below0 - theme::GAP_SECTION).abs() > 2.5 {
                bad.push(format!(
                    "[A27-SYM-D0] V6/{} divider 0 asymmetric: above={above0:.1}, below={below0:.1} (expected ~12+12=24)",
                    th.id
                ));
            }
            let chip_bot = h_sc01.get_by_label("標準 500/1000").rect().bottom();
            let fmt_top = h_sc01.get_by_label("出力する形式").rect().top();
            let d1 = dividers[1];
            let above1 = d1 - chip_bot;
            let below1 = fmt_top - d1;
            if (above1 - below1).abs() > 2.5 || (above1 + below1 - theme::GAP_SECTION).abs() > 2.5 {
                bad.push(format!(
                    "[A27-SYM-D1] V6/{} divider 1 asymmetric: above={above1:.1}, below={below1:.1} (expected ~12+12=24)",
                    th.id
                ));
            }
        }

        // 2. Tag Edit Inspector (SM-06): 4 pt label->input, 16 pt input->next-label.
        let mut h_sm06 = build_app(v6, th);
        h_sm06.state_mut().view.mode = AppMode::Metadata;
        let ids = seed_metadata(
            &mut h_sm06,
            vec![make_snapshot(
                PathBuf::from("C:/Music/01_opening.mp3"),
                AudioFormat::Mp3,
                Some("Opening"),
                Some("Nayu"),
                Some("Winter EP"),
            )],
        );
        h_sm06.state_mut().metadata.selection.clear();
        h_sm06
            .state_mut()
            .apply_metadata(MetadataCommand::ToggleSelect(ids[0]));
        settle(&mut h_sm06);
        let title_inp = h_sm06
            .get_by_role_and_label(Role::TextInput, "タイトル")
            .rect();
        let artist_inp = h_sm06
            .get_by_role_and_label(Role::TextInput, "アーティスト")
            .rect();
        let album_inp = h_sm06
            .get_by_role_and_label(Role::TextInput, "アルバム")
            .rect();
        let sm_texts = collect_painted_text_bounds(&h_sm06);
        let find_insp_label = |name: &str, inp: Rect| {
            sm_texts
                .iter()
                .find(|(t, r)| t == name && r.left() >= inp.left() - 4.0 && r.bottom() <= inp.top())
                .unwrap_or_else(|| panic!("V6/{} SM-06 missing inspector label {name}", th.id))
                .1
        };
        let title_lbl = find_insp_label("タイトル", title_inp);
        let artist_lbl = find_insp_label("アーティスト", artist_inp);
        let album_lbl = find_insp_label("アルバム", album_inp);
        validate_a27_proximity_pair(
            title_inp.top() - title_lbl.bottom(),
            artist_lbl.top() - title_inp.bottom(),
            &format!("V6/{} SM-06 Title->Artist", th.id),
            &mut bad,
        );
        validate_a27_proximity_pair(
            artist_inp.top() - artist_lbl.bottom(),
            album_lbl.top() - artist_inp.bottom(),
            &format!("V6/{} SM-06 Artist->Album", th.id),
            &mut bad,
        );

        // 3. Convert TagAdjust Inspector (SC-05): same 4:1 proximity ratio.
        let mut h_sc05 = build_app(v6, th);
        queue_tracks(
            &mut h_sc05,
            &[(
                PathBuf::from("C:/Music/01_song.wav"),
                Some("Song"),
                Some("Nayu"),
            )],
        );
        h_sc05.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
        settle(&mut h_sc05);
        let c_title_inp = h_sc05
            .get_by_role_and_label(Role::TextInput, "タイトル")
            .rect();
        let c_artist_inp = h_sc05
            .get_by_role_and_label(Role::TextInput, "アーティスト")
            .rect();
        let sc_texts = collect_painted_text_bounds(&h_sc05);
        let find_sc_label = |name: &str, inp: Rect| {
            sc_texts
                .iter()
                .find(|(t, r)| t == name && r.left() >= inp.left() - 4.0 && r.bottom() <= inp.top())
                .unwrap_or_else(|| panic!("V6/{} SC-05 missing inspector label {name}", th.id))
                .1
        };
        let c_title_lbl = find_sc_label("タイトル", c_title_inp);
        let c_artist_lbl = find_sc_label("アーティスト", c_artist_inp);
        validate_a27_proximity_pair(
            c_title_inp.top() - c_title_lbl.bottom(),
            c_artist_lbl.top() - c_title_inp.bottom(),
            &format!("V6/{} SC-05 Title->Artist", th.id),
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A27 spacing hierarchy / proximity violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A27: proves inverted/non-grid spacing scales and phantom
/// inspector gaps (`18 px` label->input vs `14 px` group gap) are reliably rejected.
#[test]
fn a27_canary_rejects_gap_inversion_and_asymmetric_dividers() {
    let mut bad = Vec::new();
    validate_a27_spacing_scale([4.0, 8.0, 10.0, 24.0], &mut bad);
    assert!(bad.iter().any(|m| m.contains("[A27-GRID]")));
    assert!(bad.iter().any(|m| m.contains("[A27-RATIO]")));

    let mut bad_prox = Vec::new();
    validate_a27_proximity_pair(18.0, 14.0, "canary-v2-phantom", &mut bad_prox);
    assert!(bad_prox.iter().any(|m| m.contains("[A27-PROXIMITY-IN]")));
    assert!(bad_prox.iter().any(|m| m.contains("[A27-PROXIMITY-RATIO]")));
}

fn scan_a28_typography_source(file_name: &str, source: &str, bad: &mut Vec<String>) {
    let lines: Vec<&str> = source.lines().collect();
    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.starts_with("#[cfg(test)]") {
            let next = lines.get(idx + 1).map(|s| s.trim()).unwrap_or("");
            if next.starts_with("mod ") {
                break;
            }
        }
        let code = raw.split("//").next().unwrap_or("");
        if code.to_ascii_lowercase().contains("bahnschrift") {
            bad.push(format!(
                "[A28-BAHNSCHRIFT] {file_name}:{}: forbidden Bahnschrift font reference",
                idx + 1
            ));
        }
        if code.contains("font_small_emphasis") || code.contains("text_small_emphasis") {
            bad.push(format!(
                "[A28-12PX-BOLD] {file_name}:{}: forbidden 12 px bold helper",
                idx + 1
            ));
        }
        if code.contains("TEXT_SMALL") && code.contains("emphasis_family") {
            bad.push(format!(
                "[A28-12PX-BOLD] {file_name}:{}: forbidden raw 12 px emphasis FontId",
                idx + 1
            ));
        }
    }
}

fn validate_a28_badge_vertical_alignment(
    badge_center_y: f32,
    row_text_center_y: f32,
    ctx: &str,
    bad: &mut Vec<String>,
) {
    let delta = (badge_center_y - row_text_center_y).abs();
    if delta > 1.0 {
        bad.push(format!(
            "[A28-BADGE-ALIGN] {ctx}: badge center_y={badge_center_y:.2} vs row text center_y={row_text_center_y:.2} (delta={delta:.2} px > 1.0 px)"
        ));
    }
}

fn collect_painted_text_bounds(h: &AppHarness<'_>) -> Vec<(String, Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Text(t) => {
                let mut tight = Rect::NOTHING;
                for placed in &t.galley.rows {
                    let row_rect = placed.rect().translate(t.pos.to_vec2());
                    tight = tight.union(row_rect);
                }
                if tight.is_positive() {
                    out.push((t.galley.text().to_owned(), tight));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Collects actual rasterized glyph-ink bounding boxes (from `glyph.pos + glyph.uv_rect.offset`
/// and `glyph.uv_rect.size`, matching OpenGL pixel ink rather than logical line boxes; M2).
fn collect_painted_glyph_ink_bounds(h: &AppHarness<'_>) -> Vec<(String, Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Text(t) => {
                let mut ink = Rect::NOTHING;
                for placed in &t.galley.rows {
                    let row_origin = t.pos + placed.pos.to_vec2();
                    for glyph in &placed.row.glyphs {
                        if glyph.uv_rect.is_nothing() {
                            continue;
                        }
                        let min = row_origin + glyph.pos.to_vec2() + glyph.uv_rect.offset;
                        ink = ink.union(Rect::from_min_size(min, glyph.uv_rect.size));
                    }
                }
                if ink.is_positive() {
                    out.push((t.galley.text().to_owned(), ink));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Painted text typography metrics (`(text, min_font_size, min_line_height, row_count)`) for M3.
fn collect_painted_text_metrics(h: &AppHarness<'_>) -> Vec<(String, f32, f32, usize)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, f32, f32, usize)>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Text(t) => {
                let txt = t.galley.text();
                if txt.trim().is_empty() {
                    return;
                }
                let min_size = t
                    .galley
                    .job
                    .sections
                    .iter()
                    .map(|s| s.format.font_id.size)
                    .fold(f32::INFINITY, f32::min);
                let min_lh = t
                    .galley
                    .job
                    .sections
                    .iter()
                    .filter_map(|s| s.format.line_height)
                    .fold(f32::INFINITY, f32::min);
                let row_h = t.galley.rows.first().map_or(0.0, |r| r.rect().height());
                let eff_lh = if min_lh.is_finite() { min_lh } else { row_h };
                out.push((txt.to_owned(), min_size, eff_lh, t.galley.rows.len()));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn validate_a28_prose_metrics(
    metrics: &[(String, f32, f32, usize)],
    needle: &str,
    ctx: &str,
    bad: &mut Vec<String>,
) {
    let Some((_, size, lh, rows)) = metrics.iter().find(|(t, _, _, _)| t.contains(needle)) else {
        bad.push(format!(
            "[A28-PROSE-MISSING] {ctx}: missing text containing `{needle}`"
        ));
        return;
    };
    if *size < theme::TEXT_BODY - 0.1 {
        bad.push(format!(
            "[A28-PROSE-SIZE] {ctx}: `{needle}` font_size={size:.1} < 14.0 px (M3)"
        ));
    }
    let min_lh = if *rows > 1 {
        theme::LINE_HEIGHT_BODY_WRAP
    } else {
        theme::LINE_HEIGHT_BODY
    };
    if *lh < min_lh - 0.5 {
        bad.push(format!(
            "[A28-PROSE-LH] {ctx}: `{needle}` line_height={lh:.1} < {min_lh:.1} pt (rows={rows}, M3)"
        ));
    }
}

/// Gate A28 (Matrix v2.2): Forbids 12 px bold and Bahnschrift across all production UI files,
/// verifies 4 px grid line heights, and asserts <= 1.0 px vertical alignment delta between
/// format badges (`WAV`/`MP3`/`OGG`/`FLAC`) and adjacent table row text.
#[test]
fn a28_typography_no_12px_bold_no_bahnschrift_and_badge_vertical_alignment() {
    let mut bad = Vec::new();

    // 1. Line-height tokens strictly on 4 px grid and >= font size + 4 px.
    for (name, size, lh) in [
        ("SMALL", theme::TEXT_SMALL, theme::LINE_HEIGHT_SMALL),
        ("BODY", theme::TEXT_BODY, theme::LINE_HEIGHT_BODY),
        ("BODY_WRAP", theme::TEXT_BODY, theme::LINE_HEIGHT_BODY_WRAP),
        ("HEADING", theme::TEXT_HEADING, theme::LINE_HEIGHT_HEADING),
        ("LARGE", theme::TEXT_LARGE, theme::LINE_HEIGHT_LARGE),
    ] {
        if (lh % 4.0).abs() > 0.01 || lh < size + 4.0 {
            bad.push(format!(
                "[A28-LINE-HEIGHT] {name}: size={size}, line_height={lh} invalid"
            ));
        }
    }

    // 2. Full production UI source scan.
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("ui");
    let mut scanned = 0usize;
    for entry in std::fs::read_dir(&ui_dir).expect("read src/ui") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs"
        ) {
            continue;
        }
        scanned += 1;
        let src = std::fs::read_to_string(&path).expect("read ui source");
        scan_a28_typography_source(&name, &src, &mut bad);
    }
    assert!(
        scanned >= 11,
        "A28 must scan all production UI files; got {scanned}"
    );

    // 3. Runtime glyph-ink vertical alignment check (M2: actual raster ink bounds, not logical
    //    line rects!) on Convert (SC-03) and Tag Edit (SM-03) tables at V6, comparing against both
    //    digit cells (`3:42`) and mixed-case descender cells (`01_opening.wav` / `Opening`).
    let v6 = VIEWPORTS[5];
    for th in THEMES {
        let mut h_conv = build_app(v6, th);
        h_conv.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
        queue_tracks(
            &mut h_conv,
            &[(
                PathBuf::from("C:/Music/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            )],
        );
        let texts = collect_painted_glyph_ink_bounds(&h_conv);
        let row_name = texts
            .iter()
            .find(|(t, r)| t == "01_opening.wav" && r.left() > 344.0)
            .expect("convert row filename painted")
            .1;
        let row_dur = texts
            .iter()
            .find(|(t, r)| {
                t.contains(':')
                    && r.left() > 344.0
                    && (r.center().y - row_name.center().y).abs() < 12.0
            })
            .map(|(_, r)| *r);
        for fmt in ["WAV", "MP3", "OGG", "FLAC"] {
            let badge = texts
                .iter()
                .find(|(t, r)| {
                    t == fmt
                        && r.left() > 344.0
                        && (r.center().y - row_name.center().y).abs() < 12.0
                })
                .unwrap_or_else(|| panic!("V6/{} SC-03 missing {fmt} row badge", th.id))
                .1;
            validate_a28_badge_vertical_alignment(
                badge.center().y,
                row_name.center().y,
                &format!("V6/{} SC-03 {fmt} vs 01_opening.wav (ink)", th.id),
                &mut bad,
            );
            if let Some(dur) = row_dur {
                validate_a28_badge_vertical_alignment(
                    badge.center().y,
                    dur.center().y,
                    &format!("V6/{} SC-03 {fmt} vs duration (ink)", th.id),
                    &mut bad,
                );
            }
        }

        let mut h_meta = build_app(v6, th);
        h_meta.state_mut().view.mode = AppMode::Metadata;
        seed_metadata(
            &mut h_meta,
            vec![
                make_snapshot(
                    PathBuf::from("C:/Music/01_opening.mp3"),
                    AudioFormat::Mp3,
                    Some("Opening"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/02_night_drive.flac"),
                    AudioFormat::Flac,
                    Some("Night Drive"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/03_interlude.ogg"),
                    AudioFormat::Ogg,
                    Some("Interlude"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/04_finale.wav"),
                    AudioFormat::Wav,
                    Some("Finale"),
                    Some("Nayu"),
                    None,
                ),
            ],
        );
        settle(&mut h_meta);
        let mtexts = collect_painted_glyph_ink_bounds(&h_meta);
        for (fname, title, fmt) in [
            ("01_opening.mp3", "Opening", "MP3"),
            ("02_night_drive.flac", "Night Drive", "FLAC"),
            ("03_interlude.ogg", "Interlude", "OGG"),
            ("04_finale.wav", "Finale", "WAV"),
        ] {
            let row_ref = mtexts
                .iter()
                .find(|(t, _)| t == fname)
                .unwrap_or_else(|| panic!("V6/{} SM-03 missing {fname}", th.id))
                .1;
            let row_title = mtexts
                .iter()
                .find(|(t, r)| t == title && (r.center().y - row_ref.center().y).abs() < 12.0)
                .unwrap_or_else(|| panic!("V6/{} SM-03 missing {title}", th.id))
                .1;
            let badge = mtexts
                .iter()
                .find(|(t, r)| t == fmt && (r.center().y - row_ref.center().y).abs() < 12.0)
                .unwrap_or_else(|| panic!("V6/{} SM-03 missing {fmt} stamp", th.id))
                .1;
            validate_a28_badge_vertical_alignment(
                badge.center().y,
                row_title.center().y,
                &format!("V6/{} SM-03 {fmt} vs {title} (ink)", th.id),
                &mut bad,
            );
        }

        // 4. M3: Overwrite notices and blocking warnings must render at 14 px (20 pt single / 24 pt wrapped).
        let mut h_sm01 = build_app(v6, th);
        h_sm01.state_mut().view.mode = AppMode::Metadata;
        settle(&mut h_sm01);
        let sm01_m = collect_painted_text_metrics(&h_sm01);
        validate_a28_prose_metrics(
            &sm01_m,
            "選んだファイルを書き換えます。",
            &format!("V6/{} SM-01 empty note", th.id),
            &mut bad,
        );
        validate_a28_prose_metrics(
            &sm01_m,
            "選んだファイル自体を書き換えます",
            &format!("V6/{} SM-01 direct-edit banner", th.id),
            &mut bad,
        );

        let mut h_guard = build_app(v6, th);
        h_guard.state_mut().view.format_guard_hint = true;
        settle(&mut h_guard);
        validate_a28_prose_metrics(
            &collect_painted_text_metrics(&h_guard),
            "1 つ以上必要です。先にほかの形式を選んでください。",
            &format!("V6/{} SC-01 format guard hint", th.id),
            &mut bad,
        );

        let mut h_conf = build_app(v6, th);
        queue_tracks(
            &mut h_conf,
            &[(
                PathBuf::from("C:/Music/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            )],
        );
        plan_to_ready(&mut h_conf);
        validate_a28_prose_metrics(
            &collect_painted_text_metrics(&h_conf),
            "既存のファイルは上書きしません",
            &format!("V6/{} SC-11 confirm safety note", th.id),
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A28 typography / badge alignment violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A28: proves Bahnschrift, 12 px bold helpers, and > 1 px badge
/// vertical offsets are reliably caught.
#[test]
fn a28_canary_rejects_12px_bold_bahnschrift_and_misaligned_badge() {
    let mut bad = Vec::new();
    scan_a28_typography_source(
        "canary.rs",
        "const F: &str = \"Bahnschrift\";\nlet _ = theme::text_small_emphasis(\"x\", c);\nlet _ = FontId::new(TEXT_SMALL, emphasis_family());\n",
        &mut bad,
    );
    assert!(bad.iter().any(|m| m.contains("[A28-BAHNSCHRIFT]")));
    assert_eq!(
        bad.iter().filter(|m| m.contains("[A28-12PX-BOLD]")).count(),
        2
    );

    let mut bad_align = Vec::new();
    validate_a28_badge_vertical_alignment(205.5, 203.0, "canary-bahnschrift", &mut bad_align);
    assert!(bad_align.iter().any(|m| m.contains("[A28-BADGE-ALIGN]")));

    let mut bad_prose = Vec::new();
    validate_a28_prose_metrics(
        &[("1 つ以上必要です。".to_owned(), 12.0, 16.0, 2)],
        "1 つ以上必要です。",
        "canary-m3-12px",
        &mut bad_prose,
    );
    assert!(bad_prose.iter().any(|m| m.contains("[A28-PROSE-SIZE]")));
    assert!(bad_prose.iter().any(|m| m.contains("[A28-PROSE-LH]")));
}

fn validate_a29_tooltip_visible(tooltip_texts: &[String], ctx: &str, bad: &mut Vec<String>) {
    if tooltip_texts.iter().all(|s| s.trim().is_empty()) {
        bad.push(format!(
            "[A29-NO-TOOLTIP] {ctx}: hovering icon-only button painted no visible tooltip text"
        ));
    }
}

fn validate_a29_checkbox_hit_rect(rect: Rect, ctx: &str, bad: &mut Vec<String>) {
    if rect.width() < theme::CONTROL_HEIGHT - 0.5 || rect.height() < theme::CONTROL_HEIGHT - 0.5 {
        bad.push(format!(
            "[A29-CHECKBOX-HIT] {ctx}: table checkbox hit rect {rect:?} smaller than 32x32"
        ));
    }
}

fn hover_and_collect_tooltip_texts(h: &mut AppHarness<'_>, target: Pos2) -> Vec<String> {
    h.hover_at(target);
    settle_steps(h, 6);
    let tip_rects: Vec<Rect> = open_overlay_layers(h)
        .into_iter()
        .filter(|(layer, rect)| layer.order == egui::Order::Tooltip && rect.is_positive())
        .map(|(_, rect)| rect)
        .collect();
    if tip_rects.is_empty() {
        return Vec::new();
    }
    let mut texts = Vec::new();
    for (txt, rect) in collect_painted_text_bounds(h) {
        if tip_rects
            .iter()
            .any(|tr| tr.expand(2.0).contains_rect(rect))
        {
            texts.push(txt);
        }
    }
    texts
}

/// Strict allowlist scanner for Gate A29 (v3 §5.2, M4): every call to `icon_button*` across
/// production `src/ui/*.rs` MUST pass only `paint_close` or `paint_menu_dots` (playback uses
/// dedicated `row_play_button` / `dock_play_pause_button`). Closures and all other icons (such
/// as `paint_chevron` or `paint_volume`) are rejected so only the 3 approved kinds stay icon-only.
fn scan_a29_icon_only_allowlist(file_name: &str, source: &str, bad: &mut Vec<String>) {
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("#[cfg(test)]") {
            let next = lines.get(i + 1).map(|s| s.trim()).unwrap_or("");
            if next.starts_with("mod ") {
                break;
            }
        }
        let code = lines[i].split("//").next().unwrap_or("");
        let has_ident_call = |haystack: &str, needle: &str| -> bool {
            let mut search_start = 0usize;
            while let Some(rel) = haystack[search_start..].find(needle) {
                let abs = search_start + rel;
                let prev_is_ident = abs > 0 && haystack.as_bytes()[abs - 1].is_ascii_alphanumeric()
                    || (abs > 0 && haystack.as_bytes()[abs - 1] == b'_');
                if !prev_is_ident {
                    return true;
                }
                search_start = abs + needle.len();
            }
            false
        };
        let is_call = (has_ident_call(code, "icon_button(")
            || has_ident_call(code, "icon_button_with_tooltip(")
            || has_ident_call(code, "icon_button_with_sense("))
            && !code.contains("fn icon_button")
            && !(file_name == "queue.rs" && code.contains("icon_button_with_tooltip(ui, name,"));
        if is_call {
            let mut snippet = code.to_owned();
            let mut depth: i32 = 0;
            let mut started = false;
            let mut j = i;
            'collect: loop {
                let line_code = lines[j].split("//").next().unwrap_or("");
                if j > i {
                    snippet.push(' ');
                    snippet.push_str(line_code.trim());
                }
                for ch in line_code.chars() {
                    if ch == '(' {
                        depth += 1;
                        started = true;
                    } else if ch == ')' {
                        depth -= 1;
                        if started && depth <= 0 {
                            break 'collect;
                        }
                    }
                }
                j += 1;
                if j >= lines.len() || j > i + 12 {
                    break;
                }
            }
            let allowed = !snippet.contains('|')
                && (snippet.contains("paint_close") || snippet.contains("paint_menu_dots"));
            if !allowed {
                bad.push(format!(
                    "[A29-ICON-ONLY-KIND] {file_name}:{}: icon_button* restricted strictly to paint_close / paint_menu_dots (found `{}`)",
                    i + 1,
                    snippet.trim()
                ));
            }
        }
        i += 1;
    }
}

fn validate_a29_button_has_visible_label(
    painted_texts: &[(String, Rect)],
    btn_rect: Rect,
    expected_substr: &str,
    ctx: &str,
    bad: &mut Vec<String>,
) {
    let found = painted_texts
        .iter()
        .any(|(t, r)| t.contains(expected_substr) && btn_rect.expand(2.0).contains_rect(*r));
    if !found {
        bad.push(format!(
            "[A29-MISSING-LABEL] {ctx}: button at {btn_rect:?} missing always-visible text `{expected_substr}`"
        ));
    }
}

/// Gate A29 (Matrix v2.2): Verifies (a) every icon-only button renders a visible hover tooltip
/// on pointer hover, (b) icon-only buttons are strictly restricted to the 3 approved kinds
/// (play / close / more `⋯`) and confirm-row expand & playback volume/mute buttons display
/// always-visible text labels (M4), and (c) table checkboxes have full `>= 32×32` hit targets
/// clickable outside the 16×16 drawn box (closing §5.2, §5.3, §5.5, §11).
#[test]
fn a29_icon_only_buttons_show_hover_tooltips_and_checkbox_hit_targets_are_32x32() {
    let mut bad = Vec::new();

    // 1. Strict allowlist static check across all production UI files.
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("ui");
    for entry in std::fs::read_dir(&ui_dir).expect("read src/ui") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs"
        ) {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read ui source");
        scan_a29_icon_only_allowlist(&name, &src, &mut bad);
    }

    // 2. Runtime hover tooltip verification on icon-only buttons across screens at V6.
    let v6 = VIEWPORTS[5];
    let th = THEMES[0];
    let click_pt = |h: &mut AppHarness<'_>, pt: Pos2| {
        h.input_mut().events.push(egui::Event::PointerMoved(pt));
        h.step();
        h.input_mut().events.push(egui::Event::PointerButton {
            pos: pt,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
        h.input_mut().events.push(egui::Event::PointerButton {
            pos: pt,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        h.step();
    };

    // SC-03: row menu ⋯ + table checkbox 32×32 hit target + corner click toggle
    let mut h_conv = build_app(v6, th);
    queue_tracks(
        &mut h_conv,
        &[
            (PathBuf::from("C:/Music/01_song.wav"), Some("Song 1"), None),
            (PathBuf::from("C:/Music/02_track.wav"), Some("Song 2"), None),
        ],
    );
    let menu_pos = h_conv
        .get_by_role_and_label(Role::Button, "01_song.wav の操作メニュー")
        .rect()
        .center();
    let tips = hover_and_collect_tooltip_texts(&mut h_conv, menu_pos);
    validate_a29_tooltip_visible(&tips, "SC-03 row menu ⋯", &mut bad);

    let conv_cb = h_conv
        .get_by_role_and_label(Role::CheckBox, "01_song.wav を選択")
        .rect();
    validate_a29_checkbox_hit_rect(conv_cb, "SC-03 row 1 checkbox", &mut bad);
    // Click near the top-left corner of the 32×32 cell (outside the centered 16×16 visual box!).
    let corner_pt = pos2(conv_cb.left() + 3.0, conv_cb.top() + 3.0);
    assert!(
        !Rect::from_center_size(conv_cb.center(), vec2(16.0, 16.0)).contains(corner_pt),
        "corner click must lie outside the 16x16 drawn square"
    );
    let was_selected = !h_conv.state().session.selection.is_empty();
    click_pt(&mut h_conv, corner_pt);
    settle(&mut h_conv);
    if (!h_conv.state().session.selection.is_empty()) == was_selected {
        bad.push(format!(
            "[A29-CHECKBOX-CORNER] SC-03: clicking 32x32 cell corner {corner_pt:?} did not toggle row selection"
        ));
    }

    // SC-09: Detail Settings close ✕
    h_conv.state_mut().view.advanced_open = true;
    settle(&mut h_conv);
    let close_adv_pos = h_conv
        .get_by_role_and_label(Role::Button, "詳細設定を閉じる")
        .rect()
        .center();
    let tips_adv = hover_and_collect_tooltip_texts(&mut h_conv, close_adv_pos);
    validate_a29_tooltip_visible(&tips_adv, "SC-09 close ✕", &mut bad);

    // SC-05: TagAdjust inspector field menu ⋯
    let mut h_tag = build_app(v6, th);
    queue_tracks(
        &mut h_tag,
        &[(PathBuf::from("C:/Music/01_song.wav"), Some("Song"), None)],
    );
    h_tag.state_mut().view.convert_mode = super::ConvertViewMode::TagAdjust;
    settle(&mut h_tag);
    let field_menu_pos = h_tag
        .get_by_role_and_label(Role::Button, "タイトル の操作")
        .rect()
        .center();
    let tips_field = hover_and_collect_tooltip_texts(&mut h_tag, field_menu_pos);
    validate_a29_tooltip_visible(&tips_field, "SC-05 field menu ⋯", &mut bad);

    // SG-03: Preset modal close ✕
    let mut h_modal = build_app(v6, th);
    h_modal.state_mut().view.preset_modal_open = true;
    settle(&mut h_modal);
    let close_modal_pos = h_modal
        .get_by_role_and_label(Role::Button, "プリセット管理を閉じる")
        .rect()
        .center();
    let tips_modal = hover_and_collect_tooltip_texts(&mut h_modal, close_modal_pos);
    validate_a29_tooltip_visible(&tips_modal, "SG-03 close ✕", &mut bad);

    // SM-06: Tag Edit table checkbox 32×32 hit target + corner click + field menu ⋯ tooltip
    let mut h_meta = build_app(v6, th);
    h_meta.state_mut().view.mode = AppMode::Metadata;
    seed_metadata(
        &mut h_meta,
        vec![make_snapshot(
            PathBuf::from("C:/Music/01_opening.mp3"),
            AudioFormat::Mp3,
            Some("Opening"),
            Some("Nayu"),
            None,
        )],
    );
    h_meta.state_mut().metadata.selection.clear();
    settle(&mut h_meta);
    let meta_cb = h_meta
        .get_by_role_and_label(Role::CheckBox, "01_opening.mp3 を選択")
        .rect();
    validate_a29_checkbox_hit_rect(meta_cb, "SM-03 row 1 checkbox", &mut bad);
    let meta_corner = pos2(meta_cb.left() + 3.0, meta_cb.top() + 3.0);
    click_pt(&mut h_meta, meta_corner);
    settle(&mut h_meta);
    if h_meta.state().metadata.selection.is_empty() {
        bad.push(format!(
            "[A29-CHECKBOX-CORNER] SM-03: clicking 32x32 cell corner {meta_corner:?} did not select Tag Edit row"
        ));
    }
    let meta_field_menu = h_meta
        .get_by_role_and_label(Role::Button, "タイトル の操作")
        .rect()
        .center();
    let tips_meta_field = hover_and_collect_tooltip_texts(&mut h_meta, meta_field_menu);
    validate_a29_tooltip_visible(&tips_meta_field, "SM-06 field menu ⋯", &mut bad);

    // 3. M4 runtime checks: Confirm row expand button and Playback dock mute/volume buttons
    //    must display always-visible Japanese text labels.
    {
        let mut h_conf = build_app(v6, th);
        queue_tracks(
            &mut h_conf,
            &[
                (
                    PathBuf::from("C:/Music/01_opening.wav"),
                    Some("Opening"),
                    Some("Nayu"),
                ),
                (
                    PathBuf::from("C:/Music/02_ending.wav"),
                    Some("Ending"),
                    Some("Nayu"),
                ),
            ],
        );
        plan_to_ready(&mut h_conf);
        let expand_rect = h_conf
            .query_all_by_role(Role::Button)
            .find(|n| {
                n.accesskit_node()
                    .label()
                    .is_some_and(|l| l.ends_with(" の詳細を開く") || l.ends_with(" の詳細を閉じる"))
            })
            .expect("SC-11 confirm row expand button")
            .rect();
        validate_a29_button_has_visible_label(
            &collect_painted_text_bounds(&h_conf),
            expand_rect,
            "詳細",
            "SC-11 confirm row expand",
            &mut bad,
        );

        let mut h_pb_wide = build_app(v6, th);
        queue_tracks(
            &mut h_pb_wide,
            &[(
                PathBuf::from("C:/Music/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            )],
        );
        seed_matrix_convert_playback(
            &mut h_pb_wide,
            crate::session::playback::PlaybackMode::AfterVirtual,
            None,
        );
        settle(&mut h_pb_wide);
        let mute_rect = h_pb_wide
            .get_by_role_and_label(Role::Button, "ミュート")
            .rect();
        validate_a29_button_has_visible_label(
            &collect_painted_text_bounds(&h_pb_wide),
            mute_rect,
            "消音",
            "SC-17 V6 dock mute",
            &mut bad,
        );

        let mut h_pb_narrow = build_app(VIEWPORTS[3], th);
        queue_tracks(
            &mut h_pb_narrow,
            &[(
                PathBuf::from("C:/Music/01_opening.wav"),
                Some("Opening"),
                Some("Nayu"),
            )],
        );
        seed_matrix_convert_playback(
            &mut h_pb_narrow,
            crate::session::playback::PlaybackMode::AfterVirtual,
            None,
        );
        settle(&mut h_pb_narrow);
        let vol_rect = h_pb_narrow
            .get_by_role_and_label(Role::Button, "試聴音量を調整")
            .rect();
        validate_a29_button_has_visible_label(
            &collect_painted_text_bounds(&h_pb_narrow),
            vol_rect,
            "音量",
            "SC-17 V4 dock volume popover button",
            &mut bad,
        );
        click_pt(&mut h_pb_narrow, vol_rect.center());
        settle(&mut h_pb_narrow);
        let pop_mute_rect = h_pb_narrow
            .get_by_role_and_label(Role::Button, "ミュート")
            .rect();
        validate_a29_button_has_visible_label(
            &collect_painted_text_bounds(&h_pb_narrow),
            pop_mute_rect,
            "消音",
            "SC-17 V4 volume popover mute button",
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A29 icon tooltip / checkbox hit-target violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A29: proves missing icon tooltips, undersized `16×16`
/// checkbox hit rects, non-exempt icon-only buttons (`paint_chevron`/`paint_volume`),
/// and unlabeled buttons are caught.
#[test]
fn a29_canary_rejects_untooltipped_icon_button_and_small_checkbox() {
    let mut bad = Vec::new();
    validate_a29_tooltip_visible(&[], "canary-icon", &mut bad);
    validate_a29_checkbox_hit_rect(
        Rect::from_min_size(pos2(0.0, 0.0), vec2(16.0, 16.0)),
        "canary-cb",
        &mut bad,
    );
    scan_a29_icon_only_allowlist(
        "confirm.rs",
        "let r = icon_button(ui, \"詳細を開く\", true, |ui, c, col| {\n    paint_chevron(ui, c, false, col);\n});\n",
        &mut bad,
    );
    scan_a29_icon_only_allowlist(
        "playback_bar.rs",
        "let r = icon_button_with_tooltip(ui, \"ミュート\", \"tip\", true, Sense::click(), |ui, c, col| {\n    paint_volume(ui, c, 1.0, false, col);\n});\n",
        &mut bad,
    );
    validate_a29_button_has_visible_label(
        &[],
        Rect::from_min_size(pos2(10.0, 10.0), vec2(32.0, 32.0)),
        "詳細",
        "canary-unlabeled",
        &mut bad,
    );
    assert!(bad.iter().any(|m| m.contains("[A29-NO-TOOLTIP]")));
    assert!(bad.iter().any(|m| m.contains("[A29-CHECKBOX-HIT]")));
    assert_eq!(
        bad.iter()
            .filter(|m| m.contains("[A29-ICON-ONLY-KIND]"))
            .count(),
        2
    );
    assert!(bad.iter().any(|m| m.contains("[A29-MISSING-LABEL]")));
}

fn scan_a30_shape_separation(file_name: &str, source: &str, bad: &mut Vec<String>) {
    const ALLOWED_PLAYBACK_POLY_FNS: &[&str] = &[
        "paint_play",
        "paint_jump_head",
        "paint_jump_tail",
        "paint_volume",
    ];
    let lines: Vec<&str> = source.lines().collect();
    let mut current_fn = String::new();
    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.starts_with("#[cfg(test)]") {
            let next = lines.get(idx + 1).map(|s| s.trim()).unwrap_or("");
            if next.starts_with("mod ") {
                break;
            }
        }
        let code = raw.split("//").next().unwrap_or("");
        if let Some(pos) = code.find("fn ") {
            let after = &code[pos + 3..];
            let fn_name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !fn_name.is_empty() {
                current_fn = fn_name;
            }
        }
        for ch in ['▸', '▾', '▼'] {
            if code.contains(ch) {
                bad.push(format!(
                    "[A30-TRIANGLE-GLYPH] {file_name}:{}: filled triangle glyph {ch:?} forbidden (use line-only paint_chevron)",
                    idx + 1
                ));
            }
        }
        if code.contains("rotated_triangle") {
            bad.push(format!(
                "[A30-FILLED-POLY] {file_name}:{}: rotated_triangle forbidden (use line-only chevron)",
                idx + 1
            ));
        }
        if file_name != "theme.rs"
            && (code.contains("ComboBox::from_id_salt") || code.contains("ComboBox::from_label"))
        {
            bad.push(format!(
                "[A30-DEFAULT-COMBOBOX] {file_name}:{}: direct egui::ComboBox draws a filled triangle; use theme::combo_box instead",
                idx + 1
            ));
        }
        if code.contains("convex_polygon") {
            let allowed = file_name == "playback_bar.rs"
                && ALLOWED_PLAYBACK_POLY_FNS.contains(&current_fn.as_str());
            if !allowed {
                bad.push(format!(
                    "[A30-FILLED-POLY] {file_name}:{}: convex_polygon in fn `{current_fn}` forbidden (allowed only in playback_bar.rs playback/volume painters)",
                    idx + 1
                ));
            }
        }
    }
}

fn collect_filled_triangle_rects(h: &AppHarness<'_>) -> Vec<Rect> {
    fn walk(shape: &egui::Shape, out: &mut Vec<Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Path(p) if p.fill.a() > 0 && p.points.len() == 3 => {
                let mut r = Rect::NOTHING;
                for &pt in &p.points {
                    r = r.union(Rect::from_min_max(pt, pt));
                }
                if r.is_positive() {
                    out.push(r);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

fn validate_a30_no_filled_dropdown_triangles(
    combo_rects: &[(String, Rect)],
    filled_tris: &[Rect],
    ctx: &str,
    bad: &mut Vec<String>,
) {
    for (label, cr) in combo_rects {
        if let Some(tri) = filled_tris
            .iter()
            .find(|tr| cr.expand(1.0).intersects(**tr))
        {
            bad.push(format!(
                "[A30-DROPDOWN-FILLED-TRI] {ctx}: ComboBox `{label}` at {cr:?} rendered filled triangle at {tri:?}"
            ));
        }
    }
}

fn validate_a30_no_bordered_format_stamps(
    stroked_rects: &[Rect],
    badge_rects: &[Rect],
    ctx: &str,
    bad: &mut Vec<String>,
) {
    for br in badge_rects {
        let has_frame = stroked_rects.iter().any(|sr| {
            sr.height() >= 18.0
                && sr.height() <= 28.0
                && sr.width() >= 36.0
                && sr.width() <= 80.0
                && sr.expand(2.0).contains_rect(*br)
        });
        if has_frame {
            bad.push(format!(
                "[A30-BORDERED-STAMP] {ctx}: non-interactive format stamp at {br:?} has a button-like rectangular border"
            ));
        }
    }
}

fn collect_stroked_rects(h: &AppHarness<'_>) -> Vec<Rect> {
    fn walk(shape: &egui::Shape, out: &mut Vec<Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    walk(s, out);
                }
            }
            egui::Shape::Rect(r) if r.stroke.width > 0.0 && r.stroke.color.a() > 0 => {
                out.push(r.rect);
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &h.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Gate A30 (Matrix v2.2): Enforces strict shape separation between filled playback triangles
/// (`▶` in `playback_bar.rs`) and line-only disclosure chevrons (`›`/`⌄`), and verifies both
/// Convert and Tag Edit table format stamps render borderless (unified non-interactive status).
#[test]
fn a30_play_vs_disclosure_shape_separation_and_borderless_format_stamps() {
    let mut bad = Vec::new();

    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("ui");
    for entry in std::fs::read_dir(&ui_dir).expect("read src/ui") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if matches!(
            name.as_str(),
            "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs"
        ) {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read ui source");
        scan_a30_shape_separation(&name, &src, &mut bad);
    }

    let v6 = VIEWPORTS[5];
    for th in THEMES {
        // 1. Convert table (SC-03, 4 formats): borderless output format statuses.
        let mut h_conv = build_app(v6, th);
        h_conv.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
        queue_tracks(
            &mut h_conv,
            &[(
                PathBuf::from("C:/Music/01_song.wav"),
                Some("Song"),
                Some("Nayu"),
            )],
        );
        let conv_badges: Vec<Rect> = collect_painted_text_bounds(&h_conv)
            .into_iter()
            .filter(|(t, r)| {
                matches!(t.as_str(), "WAV" | "MP3" | "OGG" | "FLAC") && r.left() > 344.0
            })
            .map(|(_, r)| r)
            .collect();
        assert_eq!(conv_badges.len(), 4, "V6/{} SC-03 4 format badges", th.id);
        validate_a30_no_bordered_format_stamps(
            &collect_stroked_rects(&h_conv),
            &conv_badges,
            &format!("V6/{} SC-03", th.id),
            &mut bad,
        );

        // 2. Tag Edit table (SM-03, 4 formats): borderless format stamps unified with Convert.
        let mut h_meta = build_app(v6, th);
        h_meta.state_mut().view.mode = AppMode::Metadata;
        seed_metadata(
            &mut h_meta,
            vec![
                make_snapshot(
                    PathBuf::from("C:/Music/01_opening.mp3"),
                    AudioFormat::Mp3,
                    Some("Opening"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/02_night_drive.flac"),
                    AudioFormat::Flac,
                    Some("Night Drive"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/03_interlude.ogg"),
                    AudioFormat::Ogg,
                    Some("Interlude"),
                    Some("Nayu"),
                    None,
                ),
                make_snapshot(
                    PathBuf::from("C:/Music/04_finale.wav"),
                    AudioFormat::Wav,
                    Some("Finale"),
                    Some("Nayu"),
                    None,
                ),
            ],
        );
        settle(&mut h_meta);
        let meta_badges: Vec<Rect> = collect_painted_text_bounds(&h_meta)
            .into_iter()
            .filter(|(t, r)| {
                matches!(t.as_str(), "WAV" | "MP3" | "OGG" | "FLAC") && r.top() > 120.0
            })
            .map(|(_, r)| r)
            .collect();
        assert!(
            meta_badges.len() >= 4,
            "V6/{} SM-03 expected >= 4 format badges, got {}",
            th.id,
            meta_badges.len()
        );
        validate_a30_no_bordered_format_stamps(
            &collect_stroked_rects(&h_meta),
            &meta_badges,
            &format!("V6/{} SM-03", th.id),
            &mut bad,
        );

        // 3. M6 runtime check: Tag Edit header 「プリセットを選択」 and filter ComboBox must draw
        //    line-only chevrons (zero filled triangles inside any ComboBox rect).
        h_meta.state_mut().view.table.filter_open = true;
        settle(&mut h_meta);
        let meta_combos: Vec<(String, Rect)> = h_meta
            .query_all_by_role(Role::ComboBox)
            .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
            .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.rect()))
            .collect();
        assert!(
            meta_combos.iter().any(|(l, _)| l == "プリセットを選択"),
            "V6/{} SM-03 must expose プリセットを選択 ComboBox: {meta_combos:?}",
            th.id
        );
        validate_a30_no_filled_dropdown_triangles(
            &meta_combos,
            &collect_filled_triangle_rects(&h_meta),
            &format!("V6/{} SM-03 ComboBoxes", th.id),
            &mut bad,
        );

        // 4. M6 runtime check: Detail Settings (SC-09) all 5 ComboBoxes have zero filled triangles.
        let mut h_adv = build_app(v6, th);
        h_adv.state_mut().settings.formats = FormatSet::only(OutputFormatKind::Wav)
            .with(OutputFormatKind::Mp3)
            .with(OutputFormatKind::Ogg)
            .with(OutputFormatKind::Flac);
        h_adv.state_mut().view.advanced_open = true;
        settle(&mut h_adv);
        let adv_combos: Vec<(String, Rect)> = h_adv
            .query_all_by_role(Role::ComboBox)
            .filter(|n| !n.accesskit_node().is_hidden() && n.accesskit_node().has_bounds())
            .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.rect()))
            .collect();
        validate_a30_no_filled_dropdown_triangles(
            &adv_combos,
            &collect_filled_triangle_rects(&h_adv),
            &format!("V6/{} SC-09 ComboBoxes", th.id),
            &mut bad,
        );
    }

    assert!(
        bad.is_empty(),
        "A30 shape separation / borderless stamp violations ({}):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Negative canary for Gate A30: proves filled disclosure triangles (including inside
/// `playback_bar.rs` dropdown helpers), default `egui::ComboBox`, filled dropdown triangles
/// in rendered shapes, and bordered rectangular format stamps are reliably caught.
#[test]
fn a30_canary_rejects_filled_triangle_disclosure_and_bordered_stamp() {
    let mut bad = Vec::new();
    scan_a30_shape_separation(
        "queue.rs",
        "let label = \"タグも整える ▸\";\npainter.add(Shape::convex_polygon(pts, c, Stroke::NONE));\n",
        &mut bad,
    );
    scan_a30_shape_separation(
        "playback_bar.rs",
        "fn paint_dropdown_arrow(ui: &Ui) {\n    ui.painter().add(Shape::convex_polygon(tri, c, Stroke::NONE));\n}\n",
        &mut bad,
    );
    scan_a30_shape_separation(
        "mod.rs",
        "let r = egui::ComboBox::from_id_salt(\"header-preset-select\");\n",
        &mut bad,
    );
    assert!(bad.iter().any(|m| m.contains("[A30-TRIANGLE-GLYPH]")));
    assert_eq!(
        bad.iter()
            .filter(|m| m.contains("[A30-FILLED-POLY]"))
            .count(),
        2,
        "must catch both queue.rs and playback_bar.rs dropdown convex_polygon: {bad:?}"
    );
    assert!(bad.iter().any(|m| m.contains("[A30-DEFAULT-COMBOBOX]")));

    let mut bad_tri = Vec::new();
    validate_a30_no_filled_dropdown_triangles(
        &[(
            "プリセットを選択".to_owned(),
            Rect::from_min_size(pos2(900.0, 8.0), vec2(136.0, 32.0)),
        )],
        &[Rect::from_min_size(pos2(1018.0, 20.0), vec2(12.0, 7.0))],
        "canary-preset-combobox",
        &mut bad_tri,
    );
    assert!(bad_tri
        .iter()
        .any(|m| m.contains("[A30-DROPDOWN-FILLED-TRI]")));

    let mut bad_stamp = Vec::new();
    validate_a30_no_bordered_format_stamps(
        &[Rect::from_min_size(pos2(400.0, 200.0), vec2(56.0, 24.0))],
        &[Rect::from_min_size(pos2(412.0, 205.0), vec2(32.0, 14.0))],
        "canary-stamp",
        &mut bad_stamp,
    );
    assert!(bad_stamp.iter().any(|m| m.contains("[A30-BORDERED-STAMP]")));
}
