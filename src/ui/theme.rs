//! "Crisp Audio Craft" (澄んだ音道具) v2 design tokens: Ink (墨) and Paper (紙)
//! 5-semantic-role palettes (`signal`, `success`, `edited`, `warning`, `danger`),
//! typography scale, 4 px spacing grid, corner radii, motion timings, system font
//! loading, and UI preference persistence (`docs/ARCHITECTURE.md` §21, §29 & §31).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use egui::{
    vec2, Align2, Atom, AtomExt, Color32, Context, CornerRadius, FontData, FontDefinitions,
    FontFamily, FontId, Frame, Margin, Pos2, Rect, RichText, Shadow, Stroke, TextStyle,
    TextWrapMode, Theme, ThemePreference, Ui, Visuals, WidgetText,
};
use serde::{Deserialize, Serialize};

use crate::audio::atomic::write_file_atomic;
use crate::error::{AppError, AppResult};
use crate::metadata::journal::default_roaming_data_dir;
use crate::pipeline::plan::{is_reparse_or_symlink, validate_directory_chain};

// ---------------------------------------------------------------------------
// Palette tokens (v2 §3.2)
// ---------------------------------------------------------------------------

/// Complete semantic color palette for one theme ("墨" Ink or "紙" Paper).
/// Every color literal in the UI lives exclusively in this module (quality gate A3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub bg_base: Color32,
    pub bg_surface: Color32,
    pub bg_raised: Color32,
    pub bg_overlay: Color32,
    pub bg_selected: Color32,
    pub line_hair: Color32,
    pub line_control: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_tertiary: Color32,
    pub text_disabled: Color32,
    /// Action, progress, and selection.
    pub signal: Color32,
    pub signal_on: Color32,
    /// Completion and healthy status.
    pub success: Color32,
    #[allow(dead_code)]
    pub success_on: Color32,
    /// User's own edits (dirty dot, changed fields, batch edit markers).
    pub edited: Color32,
    #[allow(dead_code)]
    pub edited_on: Color32,
    /// Actionable caution and direct-edit warning.
    pub warning: Color32,
    pub warning_text: Color32,
    #[allow(dead_code)]
    pub warning_on: Color32,
    /// Failure, stop, and destructive action.
    pub danger: Color32,
    pub danger_on: Color32,
    /// Brand gradient (silence ruler sound segment and active progress line only).
    pub brand_from: Color32,
    pub brand_to: Color32,
    /// Icon-derived coral brand accent (sparingly used emphasis).
    #[allow(dead_code)]
    pub brand_pop: Color32,
    /// Neutral modal backdrop dim (not a colored translucent box).
    pub scrim: Color32,
}

impl Palette {
    /// "墨" (Ink) — v2 dark theme harmonizing with the Trim Gate icon (deep ink, mint-cyan, coral, turquoise).
    pub const INK: Self = Self {
        dark: true,
        bg_base: Color32::from_rgb(0x0B, 0x13, 0x22),
        bg_surface: Color32::from_rgb(0x11, 0x1C, 0x30),
        bg_raised: Color32::from_rgb(0x18, 0x26, 0x40),
        bg_overlay: Color32::from_rgb(0x1E, 0x2F, 0x4D),
        bg_selected: Color32::from_rgb(0x15, 0x32, 0x47),
        line_hair: Color32::from_rgb(0x26, 0x36, 0x54),
        line_control: Color32::from_rgb(0x75, 0x88, 0xAB),
        text_primary: Color32::from_rgb(0xF0, 0xF5, 0xFC),
        text_secondary: Color32::from_rgb(0xB6, 0xC4, 0xD9),
        text_tertiary: Color32::from_rgb(0x95, 0xA5, 0xBF),
        text_disabled: Color32::from_rgb(0x77, 0x86, 0xA1),
        signal: Color32::from_rgb(0x38, 0xDC, 0xFF),
        signal_on: Color32::from_rgb(0x04, 0x1E, 0x2B),
        success: Color32::from_rgb(0x3A, 0xF2, 0xB2),
        success_on: Color32::from_rgb(0x04, 0x26, 0x1B),
        edited: Color32::from_rgb(0xB2, 0x85, 0xFF),
        edited_on: Color32::from_rgb(0x17, 0x07, 0x33),
        warning: Color32::from_rgb(0xFF, 0xD0, 0x36),
        warning_text: Color32::from_rgb(0xFF, 0xD0, 0x36),
        warning_on: Color32::from_rgb(0x26, 0x19, 0x00),
        danger: Color32::from_rgb(0xFF, 0x70, 0x58),
        danger_on: Color32::from_rgb(0x2B, 0x07, 0x02),
        brand_from: Color32::from_rgb(0x3A, 0xF7, 0xBA),
        brand_to: Color32::from_rgb(0x38, 0xDE, 0xFF),
        brand_pop: Color32::from_rgb(0xFF, 0x7A, 0x45),
        scrim: Color32::from_black_alpha(150),
    };

    /// "紙" (Paper) — v2 warm light theme tuned to WCAG AA/AAA and 8-pair CVD separation.
    pub const PAPER: Self = Self {
        dark: false,
        bg_base: Color32::from_rgb(0xF5, 0xF2, 0xEB),
        bg_surface: Color32::from_rgb(0xFC, 0xFB, 0xF7),
        bg_raised: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        bg_overlay: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        bg_selected: Color32::from_rgb(0xE0, 0xEC, 0xEF),
        line_hair: Color32::from_rgb(0xDD, 0xD6, 0xC8),
        line_control: Color32::from_rgb(0x7D, 0x77, 0x6A),
        text_primary: Color32::from_rgb(0x0E, 0x1A, 0x2E),
        text_secondary: Color32::from_rgb(0x3D, 0x4A, 0x63),
        text_tertiary: Color32::from_rgb(0x57, 0x63, 0x78),
        text_disabled: Color32::from_rgb(0x74, 0x7E, 0x90),
        signal: Color32::from_rgb(0x00, 0x66, 0x80),
        signal_on: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        success: Color32::from_rgb(0x0B, 0x78, 0x50),
        success_on: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        edited: Color32::from_rgb(0x7B, 0x2C, 0xBF),
        edited_on: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        warning: Color32::from_rgb(0xB8, 0x74, 0x00),
        warning_text: Color32::from_rgb(0x7A, 0x4B, 0x00),
        warning_on: Color32::from_rgb(0x0E, 0x1A, 0x2E),
        danger: Color32::from_rgb(0x9E, 0x16, 0x0C),
        danger_on: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        brand_from: Color32::from_rgb(0x0B, 0x78, 0x50),
        brand_to: Color32::from_rgb(0x00, 0x66, 0x80),
        brand_pop: Color32::from_rgb(0xB8, 0x34, 0x0B),
        scrim: Color32::from_black_alpha(120),
    };

    pub const fn of(theme: Theme) -> &'static Self {
        match theme {
            Theme::Dark => &Self::INK,
            Theme::Light => &Self::PAPER,
        }
    }
}

/// Active palette for the current egui context theme.
pub fn palette(ctx: &Context) -> &'static Palette {
    Palette::of(ctx.theme())
}

// ---------------------------------------------------------------------------
// Theme preference & persistence (§6.1, §8.1, §10 #4)
// ---------------------------------------------------------------------------

const MAX_PREFS_FILE_BYTES: u64 = 64 * 1024;

/// User-selectable theme mode. Defaults to following the OS theme (§10 #4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Ink,
    Paper,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Ink, Self::Paper];

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "OS に合わせる",
            Self::Ink => "墨",
            Self::Paper => "紙",
        }
    }

    pub const fn to_preference(self) -> ThemePreference {
        match self {
            Self::System => ThemePreference::System,
            Self::Ink => ThemePreference::Dark,
            Self::Paper => ThemePreference::Light,
        }
    }
}

fn default_zoom_factor() -> f32 {
    1.0
}

fn default_playback_volume() -> f32 {
    crate::session::playback::DEFAULT_PLAYBACK_VOLUME
}

/// A playback volume clamped to `0.0..=1.0`, falling back to default on non-finite input.
#[must_use]
pub fn clamp_playback_volume(vol: f32) -> f32 {
    if vol.is_finite() {
        vol.clamp(0.0, 1.0)
    } else {
        default_playback_volume()
    }
}

/// The sizes the 表示 menu offers (§6.2).
pub const ZOOM_STEPS: [f32; 4] = [1.0, 1.15, 1.3, 1.5];
/// The sizes the settings file keeps; Ctrl+＋ / − stop at the ends.
const ZOOM_MIN: f32 = 0.5;
const ZOOM_MAX: f32 = 2.5;

/// A zoom factor within the range the settings file keeps.
#[must_use]
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(ZOOM_MIN, ZOOM_MAX)
    } else {
        default_zoom_factor()
    }
}

/// Persisted display preferences saved in `%APPDATA%\nayuengin\NomaYeah\ui_prefs.json`
/// (overridable via `NOMAYEAH_DATA_DIR`, §8.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiPreferences {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default = "default_zoom_factor")]
    pub zoom_factor: f32,
    #[serde(default = "default_playback_volume")]
    pub playback_volume: f32,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            reduce_motion: false,
            zoom_factor: default_zoom_factor(),
            playback_volume: default_playback_volume(),
        }
    }
}

pub fn default_ui_prefs_path() -> PathBuf {
    default_roaming_data_dir().join("ui_prefs.json")
}

pub fn load_ui_preferences_from(path: &Path) -> UiPreferences {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return UiPreferences::default();
    };
    if is_reparse_or_symlink(&meta) || !meta.is_file() || meta.len() > MAX_PREFS_FILE_BYTES {
        return UiPreferences::default();
    }
    let Ok(bytes) = fs::read(path) else {
        return UiPreferences::default();
    };
    let mut prefs: UiPreferences = serde_json::from_slice(&bytes).unwrap_or_default();
    if !prefs.zoom_factor.is_finite() || !(ZOOM_MIN..=ZOOM_MAX).contains(&prefs.zoom_factor) {
        prefs.zoom_factor = default_zoom_factor();
    }
    prefs.playback_volume = clamp_playback_volume(prefs.playback_volume);
    prefs
}

pub fn save_ui_preferences_to(path: &Path, prefs: &UiPreferences) -> AppResult<()> {
    let parent = path.parent().ok_or_else(|| {
        AppError::Metadata("ui_prefs.json の保存先親フォルダーがありません".into())
    })?;
    if parent.exists() {
        validate_directory_chain(parent)?;
    } else {
        if let Some(existing_ancestor) = parent.ancestors().find(|a| a.exists()) {
            validate_directory_chain(existing_ancestor)?;
        }
        fs::create_dir_all(parent)?;
        validate_directory_chain(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_reparse_or_symlink(&meta) {
            return Err(AppError::Metadata(
                "ui_prefs.json がシンボリックリンクのため保存を中止しました".into(),
            ));
        }
    }
    let bytes = serde_json::to_vec_pretty(prefs)
        .map_err(|err| AppError::Metadata(format!("UI 設定のシリアライズ失敗: {err}")))?;
    write_file_atomic(path, &bytes)
}

// ---------------------------------------------------------------------------
// Typography tokens (§5.4)
// ---------------------------------------------------------------------------

/// The 4 permitted font sizes in the design system (at 100% scale; floor = 12 px, A4/C12).
pub const TEXT_SMALL: f32 = 12.0;
pub const TEXT_BODY: f32 = 14.0;
pub const TEXT_HEADING: f32 = 16.0;
pub const TEXT_LARGE: f32 = 22.0;

/// Line heights corresponding to the 4 type roles (v3 §4.1; all multiples of the 4 px grid).
pub const LINE_HEIGHT_SMALL: f32 = 16.0;
pub const LINE_HEIGHT_BODY: f32 = 20.0;
/// Wrapped multi-line Japanese body prose gets 24 px line height (1.71 em at 14 px; v3 §4.1).
pub const LINE_HEIGHT_BODY_WRAP: f32 = 24.0;
pub const LINE_HEIGHT_HEADING: f32 = 24.0;
pub const LINE_HEIGHT_LARGE: f32 = 28.0;

/// Extra letter spacing (+0.5 px) applied to uppercase format badges (v3 §4.2).
pub const BADGE_LETTER_SPACING: f32 = 0.5;

/// Font family names registered in [`font_definitions`].
pub const EMPHASIS: &str = "emphasis";
pub const BADGE: &str = "badge";
pub const NUMERAL: &str = "numeral";
pub const NUMERAL_BOLD: &str = "numeral_bold";

/// The face index inside a `.ttc` collection is the second field.
#[cfg(not(target_os = "macos"))]
const LATIN_REGULAR: [(&str, u32); 1] = [("segoeui.ttf", 0)];
/// Segoe UI Semibold shares Segoe UI / Yu Gothic UI vertical metrics (asc 2210 / desc 514 / gap 0),
/// so headings, primary labels, and uppercase format badges sit on the exact same baseline (v3 §4.2).
#[cfg(not(target_os = "macos"))]
const LATIN_SEMIBOLD: [(&str, u32); 1] = [("seguisb.ttf", 0)];
/// Segoe UI Bold keeps tabular 0-9 widths matching Segoe UI Regular and Yu Gothic UI baselines.
#[cfg(not(target_os = "macos"))]
const LATIN_BOLD: [(&str, u32); 1] = [("segoeuib.ttf", 0)];
/// Yu Gothic UI shares Segoe UI's vertical metrics, so mixed lines keep one baseline.
/// Meiryo UI covers older systems without Yu Gothic UI.
#[cfg(not(target_os = "macos"))]
const JAPANESE_REGULAR: [(&str, u32); 2] = [("YuGothM.ttc", 1), ("meiryo.ttc", 2)];
/// `YuGothB.ttc` face 2 is `Yu Gothic UI Semibold` (face 1 is `Yu Gothic UI Bold`).
/// Loading this gives Japanese headings real weight hierarchy (U7).
#[cfg(not(target_os = "macos"))]
const JAPANESE_BOLD: [(&str, u32); 3] =
    [("YuGothB.ttc", 2), ("YuGothB.ttc", 1), ("meiryob.ttc", 2)];
#[cfg(not(target_os = "macos"))]
const LATIN_REGULAR_NAME: &str = "Segoe UI";
#[cfg(not(target_os = "macos"))]
const LATIN_SEMIBOLD_NAME: &str = "Segoe UI Semibold";
#[cfg(not(target_os = "macos"))]
const LATIN_BOLD_NAME: &str = "Segoe UI Bold";

/// Helvetica Neue keeps tabular 0-9 widths (556/1000) across Regular (face 0),
/// Medium (face 10), and Bold (face 1), whereas SFNS.ttf uses proportional digits.
/// Helvetica.ttc (face 0 / face 1) serves as a tabular-digit fallback.
#[cfg(target_os = "macos")]
const LATIN_REGULAR: [(&str, u32); 2] = [("HelveticaNeue.ttc", 0), ("Helvetica.ttc", 0)];
#[cfg(target_os = "macos")]
const LATIN_SEMIBOLD: [(&str, u32); 2] = [("HelveticaNeue.ttc", 10), ("Helvetica.ttc", 1)];
#[cfg(target_os = "macos")]
const LATIN_BOLD: [(&str, u32); 2] = [("HelveticaNeue.ttc", 1), ("Helvetica.ttc", 1)];
/// Hiragino Sans W3 (fallback W4) for regular Japanese prose, W6 for bold headings (U7).
#[cfg(target_os = "macos")]
const JAPANESE_REGULAR: [(&str, u32); 2] = [
    ("ヒラギノ角ゴシック W3.ttc", 0),
    ("ヒラギノ角ゴシック W4.ttc", 0),
];
#[cfg(target_os = "macos")]
const JAPANESE_BOLD: [(&str, u32); 1] = [("ヒラギノ角ゴシック W6.ttc", 0)];
#[cfg(target_os = "macos")]
const LATIN_REGULAR_NAME: &str = "Helvetica Neue";
#[cfg(target_os = "macos")]
const LATIN_SEMIBOLD_NAME: &str = "Helvetica Neue Medium";
#[cfg(target_os = "macos")]
const LATIN_BOLD_NAME: &str = "Helvetica Neue Bold";

pub fn emphasis_family() -> FontFamily {
    FontFamily::Name(EMPHASIS.into())
}

pub fn badge_family() -> FontFamily {
    FontFamily::Name(BADGE.into())
}

pub fn numeral_family() -> FontFamily {
    FontFamily::Name(NUMERAL.into())
}

pub fn numeral_bold_family() -> FontFamily {
    FontFamily::Name(NUMERAL_BOLD.into())
}

pub fn font_small() -> FontId {
    FontId::new(TEXT_SMALL, FontFamily::Proportional)
}

pub fn font_body() -> FontId {
    FontId::new(TEXT_BODY, FontFamily::Proportional)
}

pub fn font_emphasis() -> FontId {
    FontId::new(TEXT_BODY, emphasis_family())
}

pub fn font_heading() -> FontId {
    FontId::new(TEXT_HEADING, emphasis_family())
}

pub fn font_badge() -> FontId {
    FontId::new(TEXT_SMALL, badge_family())
}

pub fn font_num_small() -> FontId {
    FontId::new(TEXT_SMALL, numeral_family())
}

pub fn font_num_table() -> FontId {
    FontId::new(TEXT_BODY, numeral_family())
}

#[allow(dead_code)]
pub fn font_num_large() -> FontId {
    FontId::new(TEXT_LARGE, numeral_bold_family())
}

pub fn text_small(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_small())
        .line_height(Some(LINE_HEIGHT_SMALL))
        .color(color)
}

pub fn text_body(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_body())
        .line_height(Some(LINE_HEIGHT_BODY))
        .color(color)
}

/// 14 px body text with generous 24 px line height for wrapped Japanese prose (v3 §4.1).
pub fn text_body_wrap(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_body())
        .line_height(Some(LINE_HEIGHT_BODY_WRAP))
        .color(color)
}

/// 14 px Japanese sentence helper (v3 §4.1): applies `LINE_HEIGHT_BODY` (20 pt) when the text
/// fits on a single line within `max_w`, and `LINE_HEIGHT_BODY_WRAP` (24 pt) when it wraps.
pub fn text_body_fitted(ui: &Ui, text: impl Into<String>, max_w: f32, color: Color32) -> RichText {
    let s: String = text.into();
    let single_w = ui
        .painter()
        .layout_no_wrap(s.clone(), font_body(), Color32::PLACEHOLDER)
        .size()
        .x;
    if single_w <= max_w {
        text_body(s, color)
    } else {
        text_body_wrap(s, color)
    }
}

pub fn text_emphasis(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_emphasis())
        .line_height(Some(LINE_HEIGHT_BODY))
        .color(color)
}

pub fn text_heading(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text)
        .font(font_heading())
        .line_height(Some(LINE_HEIGHT_HEADING))
        .color(color)
}

/// Builds a single-line `LayoutJob` for an uppercase format badge (`WAV` / `MP3` / `OGG` / `FLAC`)
/// using Segoe UI Semibold 12 px with +0.5 px letter spacing (v3 §4.2).
pub fn badge_layout_job(text: &str, color: Color32) -> egui::text::LayoutJob {
    let mut fmt = egui::text::TextFormat::simple(font_badge(), color);
    fmt.extra_letter_spacing = BADGE_LETTER_SPACING;
    egui::text::LayoutJob::single_section(text.to_owned(), fmt)
}

/// Vertical optical baseline alignment offset (pt) for 12 px uppercase format badges (`WAV` / `MP3`
/// / `OGG` / `FLAC`) so their painted ink sits on the same typographic baseline as 14 px Segoe UI
/// row text and stays within <= 1.0 px ink-center delta against both digits (`3:42`) and mixed-case
/// labels with descenders (`01_opening.wav` / `Opening`; v3 §2.5 A, M2).
#[cfg(not(target_os = "macos"))]
pub const BADGE_BASELINE_Y_OFFSET: f32 = 2.0;
#[cfg(target_os = "macos")]
pub const BADGE_BASELINE_Y_OFFSET: f32 = 1.5;

/// Paints an uppercase format badge label aligned at `pos` with +0.5 px tracking and baseline
/// alignment matching 14 px body text (v3 §4.2, §2.5 A).
pub fn paint_badge_text(
    painter: &egui::Painter,
    pos: Pos2,
    align: Align2,
    text: &str,
    color: Color32,
) {
    let galley = painter.layout_job(badge_layout_job(text, color));
    let shifted = egui::pos2(pos.x, pos.y + BADGE_BASELINE_Y_OFFSET);
    let rect = align.anchor_size(shifted, galley.size());
    painter.galley(rect.min, galley, color);
}

// ---------------------------------------------------------------------------
// Spacing, size, stroke & corner radius tokens (§5.5, v3 §3.1)
// ---------------------------------------------------------------------------

/// 4 px grid spacing scale (§5.5).
pub const SPACE_1: f32 = 4.0;
pub const SPACE_2: f32 = 8.0;
pub const SPACE_3: f32 = 12.0;
pub const SPACE_4: f32 = 16.0;
pub const SPACE_6: f32 = 24.0;
#[allow(dead_code)]
pub const SPACE_8: f32 = 32.0;

/// Semantic spacing hierarchy (v3 §3.1): `GAP_INLINE < GAP_RELATED < GAP_GROUP < GAP_SECTION`.
/// Every adjacent tier differs by >= 1.5x and stays strictly on the 4 px grid.
pub const GAP_INLINE: f32 = SPACE_1;
pub const GAP_RELATED: f32 = SPACE_2;
pub const GAP_GROUP: f32 = SPACE_4;
pub const GAP_SECTION: f32 = SPACE_6;

pub const CONTROL_HEIGHT: f32 = 32.0;
pub const TABLE_HEADER_HEIGHT: f32 = 32.0;
pub const TABLE_ROW_HEIGHT: f32 = 36.0;
pub const EXEC_BAR_HEIGHT: f32 = 56.0;

/// Vertical gap between a 32 px table header hairline and its scrollable row body so
/// header controls keep >= 4 px separation from body row controls at every scroll position
/// (B3/H9). Collapses on ultra-short viewports (`<= 400 pt`, e.g. `720×560 @ 150%`) alongside
/// the other `<= 400 pt` compact margins so row 1's narrow tool preview stays fully above
/// the execution bar (B1).
pub fn table_header_body_gap(ctx: &Context) -> f32 {
    if ctx.content_rect().height() <= 400.0 {
        0.0
    } else {
        SPACE_1
    }
}

/// A 1-point line at 100%. Lines are drawn [`hair`] wide: one physical pixel at
/// every zoom, so a 150% window has no blurred two-pixel lines (§5.5, B5).
pub const STROKE_HAIR: f32 = 1.0;

/// One physical pixel, in points: the width of every hairline at the current zoom.
pub fn hair(ctx: &Context) -> f32 {
    1.0 / ctx.pixels_per_point()
}

/// Rebuilds both themes' widget strokes when the zoom changes, so egui's own
/// widgets (fields, combo boxes) keep 1-pixel borders too.
pub fn sync_hairlines(ctx: &Context) {
    let width = hair(ctx);
    let id = egui::Id::unique("hairline-width");
    if ctx.data(|data| data.get_temp::<f32>(id)) != Some(width) {
        ctx.set_visuals_of(Theme::Dark, visuals(&Palette::INK, width));
        ctx.set_visuals_of(Theme::Light, visuals(&Palette::PAPER, width));
        ctx.data_mut(|data| data.insert_temp(id, width));
    }
}
pub const STROKE_ICON: f32 = 1.5;
pub const STROKE_FOCUS: f32 = 2.0;
pub const FOCUS_RING_OFFSET: f32 = 2.0;
/// 6 px diameter change/attention indicator dot (§4.1, §6.1).
pub const CHANGE_DOT_RADIUS: f32 = 3.0;

/// Only these 4 corner radii are allowed across the entire UI (§5.5, A5, C4).
pub const RADIUS_NONE: u8 = 0;
pub const RADIUS_ARTWORK: u8 = 2;
pub const RADIUS_CONTROL: u8 = 3;
pub const RADIUS_SURFACE: u8 = 6;

// ---------------------------------------------------------------------------
// Motion tokens (§5.5)
// ---------------------------------------------------------------------------

pub const MOTION_INSTANT: Duration = Duration::from_millis(0);
pub const MOTION_FAST: Duration = Duration::from_millis(90);
pub const MOTION_STANDARD: Duration = Duration::from_millis(160);
pub const MOTION_SLOW: Duration = Duration::from_millis(280);

/// Returns `0 ms` when reduced motion is enabled, otherwise `duration`.
pub const fn motion_duration(duration: Duration, reduce_motion: bool) -> Duration {
    if reduce_motion {
        MOTION_INSTANT
    } else {
        duration
    }
}

/// Shared deceleration easing curve (`emath::easing::cubic_out`, §5.5).
pub fn ease_out(t: f32) -> f32 {
    egui::emath::easing::cubic_out(t.clamp(0.0, 1.0))
}

/// "動きを減らす" is on: [`apply_preferences`] then sets egui's animation time to 0.
pub fn reduced_motion(ctx: &Context) -> bool {
    ctx.style_of(ctx.theme()).animation_time == 0.0
}

/// Eased progress (0 to 1) of a change that starts when `key` changes, such as
/// the panel in the inspector slot being swapped (§5.5). The first key seen and
/// reduced motion give 1 at once. Only paint should follow it, never layout, so
/// hit areas are where they end up from the first frame.
pub fn transition(ctx: &Context, id: egui::Id, key: u64, duration: Duration) -> f32 {
    let now = ctx.input(|input| input.time);
    let started = ctx.data_mut(|data| {
        let entry = data.get_temp_mut_or_insert_with(id, || (key, f64::NEG_INFINITY));
        if entry.0 != key {
            *entry = (key, now);
        }
        entry.1
    });
    let seconds = motion_duration(duration, reduced_motion(ctx)).as_secs_f64();
    if seconds <= 0.0 {
        return 1.0;
    }
    let t = ((now - started) / seconds).clamp(0.0, 1.0) as f32;
    if t < 1.0 {
        ctx.request_repaint();
    }
    ease_out(t)
}

/// `target` approached with [`ease_out`] over `duration` from where it was, such
/// as the progress line closing in when a track finishes (§5.5 遅い). A smaller
/// target (a new run starting) is taken at once, never swept back.
pub fn eased_value(ctx: &Context, id: egui::Id, target: f32, duration: Duration) -> f32 {
    let now = ctx.input(|input| input.time);
    let seconds = motion_duration(duration, reduced_motion(ctx)).as_secs_f64();
    let (from, to, started) = ctx.data_mut(|data| {
        let entry = data.get_temp_mut_or_insert_with(id, || (target, target, f64::NEG_INFINITY));
        if target < entry.1 {
            *entry = (target, target, f64::NEG_INFINITY);
        } else if (entry.1 - target).abs() > f32::EPSILON {
            let t = if seconds > 0.0 {
                ((now - entry.2) / seconds).clamp(0.0, 1.0) as f32
            } else {
                1.0
            };
            let shown = entry.0 + (entry.1 - entry.0) * ease_out(t);
            *entry = (shown, target, now);
        }
        *entry
    });
    if seconds <= 0.0 {
        return to;
    }
    let t = ((now - started) / seconds).clamp(0.0, 1.0) as f32;
    if t < 1.0 {
        ctx.request_repaint();
    }
    from + (to - from) * ease_out(t)
}

// ---------------------------------------------------------------------------
// Installation & Visuals
// ---------------------------------------------------------------------------

pub fn install(ctx: &Context, prefs: &UiPreferences) {
    ctx.set_fonts(system_font_definitions());
    ctx.set_visuals_of(Theme::Dark, visuals(&Palette::INK, STROKE_HAIR));
    ctx.set_visuals_of(Theme::Light, visuals(&Palette::PAPER, STROKE_HAIR));
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, font_small()),
            (TextStyle::Body, font_body()),
            (TextStyle::Button, font_body()),
            (TextStyle::Heading, font_heading()),
            (TextStyle::Monospace, font_num_small()),
        ]
        .into();
        style.spacing.item_spacing = vec2(SPACE_2, SPACE_2);
        style.spacing.button_padding = vec2(SPACE_3, 6.0);
        style.spacing.interact_size.y = CONTROL_HEIGHT;
        style.spacing.icon_width = SPACE_4;
        style.spacing.icon_width_inner = 9.0;
        // Every scroll bar is drawn before the pointer comes near it, so a list or panel a
        // short window cuts off shows that it goes on (B1). egui's default draws it only
        // under the pointer.
        style.spacing.scroll = scroll_style();
        // With the 1 px border a popup's items sit 8 px in, so a popup on the grid keeps
        // its items on it; egui's 6 left them 2 px off (B3).
        style.spacing.menu_margin = Margin::same(7);
    });
    apply_preferences(ctx, prefs);
}

pub fn apply_preferences(ctx: &Context, prefs: &UiPreferences) {
    ctx.set_theme(prefs.theme.to_preference());
    ctx.set_zoom_factor(clamp_zoom(prefs.zoom_factor));
    let anim = motion_duration(MOTION_FAST, prefs.reduce_motion).as_secs_f32();
    ctx.all_styles_mut(|style| {
        style.animation_time = anim;
    });
}

#[cfg(target_os = "macos")]
fn fonts_dir() -> PathBuf {
    PathBuf::from("/System/Library/Fonts")
}

#[cfg(not(target_os = "macos"))]
fn fonts_dir() -> PathBuf {
    let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(windows).join("Fonts")
}

/// Process-wide cache of OS system font definitions so repeated `Context` setups
/// (especially headless UI tests) share `Arc<FontData>` instead of re-reading ~30 MB of
/// system `.ttf`/`.ttc` files from disk every time.
fn system_font_definitions() -> FontDefinitions {
    static CACHE: OnceLock<FontDefinitions> = OnceLock::new();
    CACHE.get_or_init(|| font_definitions(&fonts_dir())).clone()
}

/// Only OS system fonts: nothing is bundled, so no font license ships with
/// the app, and paths keep `\` (Japanese fonts draw it as `¥`).
pub(super) fn font_definitions(dir: &Path) -> FontDefinitions {
    #[cfg(target_os = "macos")]
    let read_tweaked = |(file, index): (&str, u32), scale: f32| {
        let bytes = fs::read(dir.join(file)).ok()?;
        let mut data = FontData::from_blob(Arc::new(bytes), index);
        data.tweak.scale = scale;
        Some(Arc::new(data))
    };

    #[cfg(not(target_os = "macos"))]
    let read = |(file, index): (&str, u32)| {
        let bytes = fs::read(dir.join(file)).ok()?;
        Some(Arc::new(FontData::from_blob(Arc::new(bytes), index)))
    };

    let mut fonts = FontDefinitions::empty();
    let mut register = |name: &str, data: Option<Arc<FontData>>| {
        data.map(|data| {
            fonts.font_data.insert(name.to_owned(), data);
            name.to_owned()
        })
    };

    #[cfg(target_os = "macos")]
    let (latin, latin_semibold, latin_bold, japanese, japanese_bold) = {
        // Empirically tuned scale factors aligning macOS Helvetica Neue / Hiragino Sans
        // advance widths and line height with Windows Segoe UI / Yu Gothic UI layout bounds
        // so 4 px grid alignment and compact-viewport invariants hold on macOS too.
        // Helvetica Neue Medium/Bold are slightly wider than Regular, so they take a tighter scale.
        const MACOS_LATIN_REGULAR_SCALE: f32 = 0.94;
        const MACOS_LATIN_HEAVY_SCALE: f32 = 0.91;
        const MACOS_JP_SCALE: f32 = 0.86;
        (
            register(
                LATIN_REGULAR_NAME,
                LATIN_REGULAR
                    .into_iter()
                    .find_map(|spec| read_tweaked(spec, MACOS_LATIN_REGULAR_SCALE)),
            ),
            register(
                LATIN_SEMIBOLD_NAME,
                LATIN_SEMIBOLD
                    .into_iter()
                    .find_map(|spec| read_tweaked(spec, MACOS_LATIN_HEAVY_SCALE)),
            ),
            register(
                LATIN_BOLD_NAME,
                LATIN_BOLD
                    .into_iter()
                    .find_map(|spec| read_tweaked(spec, MACOS_LATIN_HEAVY_SCALE)),
            ),
            register(
                "Japanese",
                JAPANESE_REGULAR
                    .into_iter()
                    .find_map(|spec| read_tweaked(spec, MACOS_JP_SCALE)),
            ),
            register(
                "Japanese Bold",
                JAPANESE_BOLD
                    .into_iter()
                    .find_map(|spec| read_tweaked(spec, MACOS_JP_SCALE)),
            ),
        )
    };

    #[cfg(not(target_os = "macos"))]
    let (latin, latin_semibold, latin_bold, japanese, japanese_bold) = (
        register(LATIN_REGULAR_NAME, LATIN_REGULAR.into_iter().find_map(read)),
        register(
            LATIN_SEMIBOLD_NAME,
            LATIN_SEMIBOLD.into_iter().find_map(read),
        ),
        register(LATIN_BOLD_NAME, LATIN_BOLD.into_iter().find_map(read)),
        register("Japanese", JAPANESE_REGULAR.into_iter().find_map(read)),
        register("Japanese Bold", JAPANESE_BOLD.into_iter().find_map(read)),
    );

    let regular: Vec<String> = [latin.clone(), japanese.clone()]
        .into_iter()
        .flatten()
        .collect();
    let emphasis: Vec<String> = [
        latin_semibold.or_else(|| latin.clone()),
        japanese_bold.clone().or_else(|| japanese.clone()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let badge = emphasis.clone();
    let numeral_bold: Vec<String> = [latin_bold.or(latin), japanese_bold.or(japanese)]
        .into_iter()
        .flatten()
        .collect();

    fonts
        .families
        .insert(FontFamily::Proportional, regular.clone());
    fonts
        .families
        .insert(FontFamily::Monospace, regular.clone());
    fonts
        .families
        .insert(FontFamily::Name(NUMERAL.into()), regular);
    fonts
        .families
        .insert(FontFamily::Name(NUMERAL_BOLD.into()), numeral_bold);
    fonts
        .families
        .insert(FontFamily::Name(EMPHASIS.into()), emphasis);
    fonts.families.insert(FontFamily::Name(BADGE.into()), badge);
    fonts
}

fn visuals(p: &Palette, hair: f32) -> Visuals {
    let mut visuals = if p.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.dark_mode = p.dark;
    visuals.panel_fill = Color32::TRANSPARENT;
    visuals.window_fill = p.bg_overlay;
    visuals.window_stroke = Stroke::new(hair, p.line_control);
    visuals.window_corner_radius = CornerRadius::same(RADIUS_SURFACE);
    visuals.menu_corner_radius = CornerRadius::same(RADIUS_SURFACE);
    // No drop shadows or blurs; elevation comes from surface tone + 1 px borders (C5).
    visuals.window_shadow = Shadow::NONE;
    visuals.popup_shadow = Shadow::NONE;
    visuals.extreme_bg_color = p.bg_raised;
    visuals.text_edit_bg_color = Some(p.bg_raised);
    visuals.faint_bg_color = p.bg_surface;
    visuals.code.bg_color = p.bg_raised;
    visuals.weak_text_color = Some(p.text_tertiary);
    visuals.selection.bg_fill = p.bg_selected;
    visuals.selection.stroke = Stroke::new(STROKE_HAIR, p.signal);
    visuals.hyperlink_color = p.signal;
    visuals.warn_fg_color = p.warning_text;
    visuals.error_fg_color = p.danger;
    visuals.text_cursor.stroke = Stroke::new(STROKE_FOCUS, p.signal);
    visuals.grid.striped = false;
    visuals.table.striped = false;

    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = p.bg_surface;
    widgets.noninteractive.weak_bg_fill = p.bg_surface;
    widgets.noninteractive.fg_stroke = Stroke::new(STROKE_HAIR, p.text_primary);
    widgets.noninteractive.bg_stroke = Stroke::new(hair, p.line_hair);
    widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_CONTROL);

    widgets.inactive.bg_fill = p.bg_raised;
    widgets.inactive.weak_bg_fill = p.bg_raised;
    widgets.inactive.bg_stroke = Stroke::new(hair, p.line_control);
    widgets.inactive.fg_stroke = Stroke::new(STROKE_HAIR, p.text_primary);
    widgets.inactive.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    widgets.inactive.expansion = 0.0;

    widgets.hovered.bg_fill = p.bg_overlay;
    widgets.hovered.weak_bg_fill = p.bg_overlay;
    widgets.hovered.bg_stroke = Stroke::new(hair, p.signal);
    widgets.hovered.fg_stroke = Stroke::new(STROKE_HAIR, p.text_primary);
    widgets.hovered.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    widgets.hovered.expansion = 0.0;

    widgets.open.bg_fill = p.bg_overlay;
    widgets.open.weak_bg_fill = p.bg_overlay;
    widgets.open.bg_stroke = Stroke::new(hair, p.signal);
    widgets.open.fg_stroke = Stroke::new(STROKE_HAIR, p.text_primary);
    widgets.open.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    widgets.open.expansion = 0.0;

    // `active` is also the keyboard-focus style: a 2 px signal ring (§5.5, §13).
    widgets.active.bg_fill = p.bg_raised;
    widgets.active.weak_bg_fill = p.bg_overlay;
    widgets.active.bg_stroke = Stroke::new(STROKE_FOCUS, p.signal);
    widgets.active.fg_stroke = Stroke::new(STROKE_HAIR, p.text_primary);
    widgets.active.corner_radius = CornerRadius::same(RADIUS_CONTROL);
    widgets.active.expansion = 0.0;

    visuals
}

// ---------------------------------------------------------------------------
// Surface & painting helpers
// ---------------------------------------------------------------------------

/// Overlay surface (modals, floating panels): opaque `bg.overlay` + `line.control`.
/// The 1 px line takes the last pixel of the 16 px margin, so the outline is the
/// content plus 32 and stays on the 4 px grid (B3).
pub fn panel_surface(ctx: &Context, p: &Palette) -> Frame {
    Frame::new()
        .fill(p.bg_overlay)
        .stroke(Stroke::new(hair(ctx), p.line_control))
        .corner_radius(RADIUS_SURFACE)
        .inner_margin(Margin::same(SPACE_4 as i8 - 1))
}

/// Flat opaque window background (`bg.base`, no gradient per C5).
pub fn paint_background(ui: &Ui, rect: Rect) {
    let p = palette(ui.ctx());
    ui.painter().rect_filled(rect, RADIUS_NONE, p.bg_base);
}

/// The bar of an area a short window cuts off (B1): thin and always drawn. Its handle
/// takes the text colour, because the default handle and the track are both
/// `bg_raised`, which leaves no bar at all on paper. It keeps 8 px beside the content,
/// not egui's 6, so a 288 px inspector leaves 280 and its fields stay on the grid (B3).
pub fn scroll_style() -> egui::style::ScrollStyle {
    egui::style::ScrollStyle {
        foreground_color: true,
        floating_allocated_width: SPACE_2,
        bar_width: SPACE_2,
        ..egui::style::ScrollStyle::thin()
    }
}

/// The sheets' bar: drawn as `scroll_style` draws it, but over the rows' right padding
/// rather than beside the rows, so the columns keep the widths worked out for the sheet.
pub fn sheet_scroll_style() -> egui::style::ScrollStyle {
    egui::style::ScrollStyle {
        floating_allocated_width: 0.0,
        ..scroll_style()
    }
}

/// `area.show(ui, add_contents)`, which also brings the control the keyboard focus has
/// just moved to into view when it is in the area: egui scrolls for the wheel only, so
/// Tab could leave the focus under the execution bar of a short window (B1, §6.4).
pub fn show_following_focus<R>(
    area: egui::ScrollArea,
    ui: &mut Ui,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    area.show(ui, |ui| {
        let inner = add_contents(ui);
        follow_focus(ui);
        inner
    })
    .inner
}

/// Scrolls the control the keyboard focus has just moved to into view when it was laid
/// out in `ui`. Call it once `ui`, inside a scroll area, holds all it shows.
///
/// A control a click focused stays where it is: it is under the pointer already. Moved
/// then, a field would slide under the held button and egui would drag a selection from
/// the press to the line's end, which the next key typed replaces; and the second press
/// of a double click would land on another control. Typing still shows the cursor, as
/// egui scrolls a field's cursor into view.
pub fn follow_focus(ui: &Ui) {
    let ctx = ui.ctx();
    let Some(focused) = ctx
        .memory(|memory| memory.focused())
        .and_then(|id| ctx.read_response(id))
    else {
        return;
    };
    let clicked = ctx.input(|input| input.pointer.any_down() || input.pointer.any_released());
    // The narrow inspector is another layer over the sheet, so a field in it is not the sheet's.
    if focused.gained_focus()
        && !clicked
        && focused.layer_id == ui.layer_id()
        && ui.min_rect().contains_rect(focused.rect)
    {
        ui.scroll_to_rect(focused.rect, None);
    }
}

/// A control's text with its cell widened on the right to the 4 px grid, the text left
/// where it was. The rest of a check box (box 16, gap 4) and of a ComboBox (padding 12
/// each side, gap 4, arrow 16) is on the grid already, so the control lands on it
/// whatever the text says (B3).
pub fn grid_text<'a>(ui: &Ui, text: impl Into<WidgetText>) -> Atom<'a> {
    let text: WidgetText = text.into();
    let size = text
        .clone()
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Button,
        )
        .size();
    text.atom_size(vec2(round_up_grid(size.x), size.y))
        .atom_align(Align2::LEFT_CENTER)
}

/// Line-only chevron painter for every `egui::ComboBox` (v3 §5.2, A30, M6).
/// Replaces egui's default filled triangle (`Shape::rotated_triangle`) so filled triangles stay
/// reserved exclusively for playback controls.
pub fn paint_combo_chevron(
    ui: &Ui,
    rect: Rect,
    visuals: &egui::style::WidgetVisuals,
    is_open: bool,
) {
    let p = palette(ui.ctx());
    let color = if !ui.is_enabled() {
        p.text_disabled
    } else if is_open || visuals.bg_stroke.color == p.signal {
        p.text_primary
    } else {
        p.text_secondary
    };
    let c = rect.center();
    let pts = if is_open {
        vec![
            egui::pos2(c.x - 4.0, c.y + 1.5),
            egui::pos2(c.x, c.y - 2.5),
            egui::pos2(c.x + 4.0, c.y + 1.5),
        ]
    } else {
        vec![
            egui::pos2(c.x - 4.0, c.y - 1.5),
            egui::pos2(c.x, c.y + 2.5),
            egui::pos2(c.x + 4.0, c.y - 1.5),
        ]
    };
    ui.painter()
        .add(egui::Shape::line(pts, Stroke::new(STROKE_ICON, color)));
}

/// Builds an `egui::ComboBox` pre-configured with NomaYeah's line-only chevron icon
/// (v3 §5.2, A30, M6).
pub fn combo_box(id_salt: impl std::hash::Hash + std::fmt::Debug) -> egui::ComboBox<'static> {
    egui::ComboBox::from_id_salt(id_salt).icon(paint_combo_chevron)
}

/// Rounds a dropdown's or dialog's contents up to the 4 px grid once they are laid out,
/// for a list wider than the box that opens it or a divider off the grid (B3).
pub fn snap_popup_size(ui: &mut Ui) {
    let rect = ui.min_rect();
    // Not `set_min_size`: its height is measured from the cursor, under the contents.
    ui.expand_to_include_rect(Rect::from_min_size(
        rect.min,
        vec2(round_up_grid(rect.width()), round_up_grid(rect.height())),
    ));
}

/// The width `text` takes on one line.
pub fn text_width(ui: &Ui, text: impl Into<WidgetText>) -> f32 {
    text.into()
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Body,
        )
        .size()
        .x
}

/// A one-line label cut with "…" where `ui` ends, for a name the user typed (B1, B8).
/// A cut label shows its whole text in a tooltip on the 4 px grid, where egui's own
/// tooltip for it would be off the grid (B3); assistive tech reads the whole text.
pub fn truncated_label(ui: &mut Ui, text: impl Into<WidgetText>) -> egui::Response {
    let text: WidgetText = text.into();
    let full = text.text().to_owned();
    let cut = text_width(ui, text.clone()) > ui.available_width();
    let response = ui.add(
        egui::Label::new(text)
            .truncate()
            .show_tooltip_when_elided(false),
    );
    if cut {
        hover_text(response, full)
    } else {
        response
    }
}

/// A tooltip like egui's `on_hover_text`, read aloud as the control's description
/// (when distinct from its accessible name), in a box on the 4 px grid however long its text is (B3).
pub fn hover_text(response: egui::Response, text: impl Into<String>) -> egui::Response {
    let text = text.into();
    if response.ctx.has_accesskit_node(response.id) {
        response.ctx.accesskit_node_builder(response.id, |node| {
            if node.description().is_none() && node.label() != Some(text.as_str()) {
                node.set_description(text.clone());
            }
        });
    }
    let show_tip = |ui: &mut Ui| {
        let p = palette(ui.ctx());
        ui.set_max_width(ui.spacing().tooltip_width.min(popup_room(ui)));
        ui.label(text_body_wrap(&text, p.text_primary));
        snap_popup_size(ui);
    };
    if response.enabled() {
        response.on_hover_ui(show_tip)
    } else {
        response.on_disabled_hover_ui(show_tip)
    }
}

/// The widest a menu, list or tooltip's contents may be and stay 24 px inside each side
/// of the window (B1): a short window at 150% is narrower than egui's 500 pt tooltip.
pub fn popup_room(ui: &Ui) -> f32 {
    round_down_grid(
        ui.ctx().content_rect().width() - 2.0 * SPACE_6 - ui.spacing().menu_margin.sum().x,
    )
}

/// Rounds a logical dimension down to the 4 px grid, for a share of a width that must
/// not grow past it (B3).
pub fn round_down_grid(value: f32) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    (value / SPACE_1).floor() * SPACE_1
}

/// A 2 px signal ring placed 2 px outside a custom-painted focused widget (§5.5).
pub fn focus_ring(ui: &Ui, rect: Rect, radius: u8) {
    let p = palette(ui.ctx());
    ui.painter().rect_stroke(
        rect.expand(FOCUS_RING_OFFSET),
        radius,
        Stroke::new(STROKE_FOCUS, p.signal),
        egui::StrokeKind::Outside,
    );
}

/// [`focus_ring`] with a 1 px `bg.surface` halo on both sides, for a widget drawn
/// over the brand gradient: `brand.to` is `signal` itself in Paper, so the bare ring
/// would vanish where it crosses the sound (B6).
pub fn focus_ring_haloed(ui: &Ui, rect: Rect, radius: u8) {
    let p = palette(ui.ctx());
    let ring = rect.expand(FOCUS_RING_OFFSET);
    ui.painter().rect_stroke(
        ring.shrink(hair(ui.ctx())),
        radius,
        Stroke::new(STROKE_FOCUS + 2.0 * hair(ui.ctx()), p.bg_surface),
        egui::StrokeKind::Outside,
    );
    focus_ring(ui, rect, radius);
}

/// Rounds a logical dimension up to the nearest 4 px grid multiple (B3, §5.5).
pub fn round_up_grid(value: f32) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    (value / SPACE_1).ceil() * SPACE_1
}

/// Snaps body line height up to the 4 px grid (20 px at 100% zoom, matching §5.4)
/// while laying out multiline text inputs so every wrapped row count keeps the input
/// frame on the 4 px grid (`20 * rows + 12 px` vertical padding; B3).
pub fn with_grid_line_height<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let prev = ui.spacing().extra_text_line_spacing;
    let font_id = TextStyle::Body.resolve(ui.style());
    let row_height = ui.fonts_mut(|f| f.row_height(&font_id));
    let target = round_up_grid(row_height);
    ui.spacing_mut().extra_text_line_spacing = (target - row_height).max(0.0);
    let out = add(ui);
    ui.spacing_mut().extra_text_line_spacing = prev;
    out
}

/// Snaps a logical coordinate to the nearest physical pixel center for crisp 1 px lines.
pub fn snap_hairline(ui: &Ui, coord: f32) -> f32 {
    let ppp = ui.ctx().pixels_per_point();
    ((coord * ppp).floor() + 0.5) / ppp
}

/// Draws a crisp 1 px horizontal divider aligned to physical pixels.
pub fn hline_hair(ui: &Ui, x_range: egui::Rangef, y: f32, color: Color32) {
    let y = snap_hairline(ui, y);
    ui.painter()
        .hline(x_range, y, Stroke::new(hair(ui.ctx()), color));
}

/// Draws a crisp 1 px vertical divider aligned to physical pixels.
pub fn vline_hair(ui: &Ui, x: f32, y_range: egui::Rangef, color: Color32) {
    let x = snap_hairline(ui, x);
    ui.painter()
        .vline(x, y_range, Stroke::new(hair(ui.ctx()), color));
}

/// Linearly interpolates two opaque palette colors (used only for the brand
/// gradient on the empty-state waveform and progress bar, §5.2).
#[must_use]
pub(super) fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix =
        |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use regex::Regex;

    use super::*;

    fn srgb_to_linear(channel: u8) -> f64 {
        let s = f64::from(channel) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(c: Color32) -> f64 {
        0.2126 * srgb_to_linear(c.r())
            + 0.7152 * srgb_to_linear(c.g())
            + 0.0722 * srgb_to_linear(c.b())
    }

    fn wcag_contrast(a: Color32, b: Color32) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// Machado, Oliveira, Fernandes (2009) severity 1.0 CVD simulation matrices in linear RGB.
    const PROTANOPIA: [[f64; 3]; 3] = [
        [0.152286, 1.052583, -0.204868],
        [0.114503, 0.786281, 0.099216],
        [-0.003882, -0.048116, 1.051998],
    ];
    const DEUTERANOPIA: [[f64; 3]; 3] = [
        [0.367322, 0.860646, -0.227968],
        [0.280085, 0.672501, 0.047413],
        [-0.011820, 0.042940, 0.968881],
    ];
    const TRITANOPIA: [[f64; 3]; 3] = [
        [1.255528, -0.076749, -0.178779],
        [-0.078411, 0.930809, 0.147602],
        [0.004733, 0.691367, 0.303900],
    ];
    const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    fn linear_rgb_to_lab(rgb: [f64; 3]) -> [f64; 3] {
        let [r, g, b] = [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ];
        // Linear sRGB -> CIE XYZ (D65)
        let x = 0.4124564 * r + 0.3575761 * g + 0.1804375 * b;
        let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
        let z = 0.0193339 * r + 0.1191920 * g + 0.9503041 * b;

        let f = |t: f64| {
            const DELTA: f64 = 6.0 / 29.0;
            if t > DELTA * DELTA * DELTA {
                t.cbrt()
            } else {
                t / (3.0 * DELTA * DELTA) + 4.0 / 29.0
            }
        };
        let fx = f(x / 0.95047);
        let fy = f(y / 1.00000);
        let fz = f(z / 1.08883);
        [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
    }

    fn simulate_linear(c: Color32, matrix: [[f64; 3]; 3]) -> [f64; 3] {
        let rgb = [
            srgb_to_linear(c.r()),
            srgb_to_linear(c.g()),
            srgb_to_linear(c.b()),
        ];
        [
            matrix[0][0] * rgb[0] + matrix[0][1] * rgb[1] + matrix[0][2] * rgb[2],
            matrix[1][0] * rgb[0] + matrix[1][1] * rgb[1] + matrix[1][2] * rgb[2],
            matrix[2][0] * rgb[0] + matrix[2][1] * rgb[1] + matrix[2][2] * rgb[2],
        ]
    }

    fn delta_e76(a: Color32, b: Color32, matrix: [[f64; 3]; 3]) -> f64 {
        let la = linear_rgb_to_lab(simulate_linear(a, matrix));
        let lb = linear_rgb_to_lab(simulate_linear(b, matrix));
        ((la[0] - lb[0]).powi(2) + (la[1] - lb[1]).powi(2) + (la[2] - lb[2]).powi(2)).sqrt()
    }

    /// Quality gate A1 (v2 §3.2): every semantic foreground/background pair meets WCAG contrast.
    #[test]
    fn a1_palette_contrast_ratios_meet_wcag_thresholds_in_both_themes() {
        for (theme_name, p) in [("Ink", &Palette::INK), ("Paper", &Palette::PAPER)] {
            let all_bgs = [
                ("bg.base", p.bg_base),
                ("bg.surface", p.bg_surface),
                ("bg.raised", p.bg_raised),
                ("bg.overlay", p.bg_overlay),
                ("bg.selected", p.bg_selected),
            ];
            let fg_checks = [
                ("text.primary", p.text_primary, 7.0),
                ("text.secondary", p.text_secondary, 4.5),
                ("text.tertiary", p.text_tertiary, 4.5),
                ("text.disabled", p.text_disabled, 3.0),
                ("line.control", p.line_control, 3.0),
                ("signal", p.signal, 4.5),
                ("success", p.success, 4.5),
                ("edited", p.edited, 4.5),
                ("warning.text", p.warning_text, 4.5),
                ("warning", p.warning, 3.0),
                ("danger", p.danger, 4.5),
                ("brand.from", p.brand_from, 3.0),
                ("brand.to", p.brand_to, 3.0),
                ("brand.pop", p.brand_pop, 4.5),
            ];
            for (fg_name, fg, min_ratio) in fg_checks {
                for (bg_name, bg) in all_bgs {
                    let ratio = wcag_contrast(fg, bg);
                    assert!(
                        ratio >= min_ratio,
                        "{theme_name}: {fg_name} on {bg_name} contrast {ratio:.2}:1 < {min_ratio}:1"
                    );
                }
            }

            let on_fill_checks = [
                ("signal.on", p.signal_on, "signal", p.signal, 4.5),
                ("success.on", p.success_on, "success", p.success, 4.5),
                ("edited.on", p.edited_on, "edited", p.edited, 4.5),
                ("warning.on", p.warning_on, "warning", p.warning, 4.5),
                ("danger.on", p.danger_on, "danger", p.danger, 4.5),
            ];
            for (fg_name, fg, bg_name, bg, min_ratio) in on_fill_checks {
                let ratio = wcag_contrast(fg, bg);
                assert!(
                    ratio >= min_ratio,
                    "{theme_name}: {fg_name} on {bg_name} contrast {ratio:.2}:1 < {min_ratio}:1"
                );
            }
        }
    }

    /// Quality gate A2 (v2 §3.2, AC7): all 8 co-occurring semantic color pairs maintain
    /// acceptance threshold ΔE76 >= 20.0 across normal vision and protanopia/deuteranopia/
    /// tritanopia (Machado 2009, severity 1.0; current v2 palette minimum is 24.25).
    #[test]
    fn a2_semantic_hues_maintain_delta_e76_at_least_20_across_color_vision_types() {
        let vision_types = [
            ("Normal", IDENTITY),
            ("Protanopia", PROTANOPIA),
            ("Deuteranopia", DEUTERANOPIA),
            ("Tritanopia", TRITANOPIA),
        ];
        for (theme_name, p) in [("Ink", &Palette::INK), ("Paper", &Palette::PAPER)] {
            let pairs = [
                ("edited vs warning", p.edited, p.warning),
                ("edited vs danger", p.edited, p.danger),
                ("warning vs danger", p.warning, p.danger),
                ("signal vs warning", p.signal, p.warning),
                ("signal vs danger", p.signal, p.danger),
                ("signal vs edited", p.signal, p.edited),
                ("success vs danger", p.success, p.danger),
                ("success vs warning", p.success, p.warning),
            ];
            for (pair_name, a, b) in pairs {
                for (vision_name, matrix) in vision_types {
                    let de = delta_e76(a, b, matrix);
                    assert!(
                        de >= 20.0,
                        "{theme_name} {pair_name} under {vision_name}: ΔE76={de:.2} < 20.0"
                    );
                }
            }
        }
    }

    fn is_test_or_harness_file(file: &str) -> bool {
        matches!(file, "tests.rs" | "matrix_tests.rs" | "tier2_harness.rs")
    }

    fn ui_source_files() -> Vec<(String, String)> {
        let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
        let mut files = Vec::new();
        for entry in fs::read_dir(&ui_dir).expect("read src/ui") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_owned();
                let source = fs::read_to_string(&path).expect("read source file");
                files.push((name, source));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    /// Strips `//` comments and inline `#[cfg(test)]` test blocks while continuing past
    /// external `#[cfg(test)] mod <name>;` declarations (e.g. `src/ui/mod.rs`).
    fn strip_comments_and_tests(source: &str) -> Vec<(usize, String)> {
        let lines: Vec<&str> = source.lines().collect();
        let mut out = Vec::new();
        let mut idx = 0;
        while idx < lines.len() {
            let trimmed = lines[idx].trim_start();
            if trimmed.starts_with("#[cfg(test)]") {
                let mut next = idx + 1;
                while next < lines.len() && lines[next].trim().is_empty() {
                    next += 1;
                }
                let next_trimmed = lines.get(next).map(|l| l.trim()).unwrap_or("");
                if next_trimmed.starts_with("mod ") && next_trimmed.ends_with(';') {
                    idx = next + 1;
                    continue;
                }
                break;
            }
            let code = lines[idx].split("//").next().unwrap_or("");
            out.push((idx + 1, code.to_owned()));
            idx += 1;
        }
        out
    }

    #[test]
    fn strip_comments_and_tests_scans_mod_rs_past_external_test_module_declarations() {
        let mod_src =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui/mod.rs"))
                .expect("read src/ui/mod.rs");
        let scanned = strip_comments_and_tests(&mod_src);
        assert!(
            scanned.len() > 2000,
            "expected strip_comments_and_tests to scan mod.rs production body, got only {} lines",
            scanned.len()
        );
    }

    /// Quality gate A3 (+ C2): raw color literals and `gamma_multiply` are forbidden outside `theme.rs`.
    #[test]
    fn a3_color_literals_and_translucent_tints_only_exist_in_theme() {
        let color_re = Regex::new(
            r"Color32::(?:from_|WHITE|BLACK|RED|GREEN|BLUE|YELLOW|GRAY|DARK_|LIGHT_|BROWN|GOLD|KHAKI|ORANGE|PURPLE|CYAN|MAGENTA)|\.gamma_multiply\s*\(",
        )
        .unwrap();

        for (file, source) in ui_source_files() {
            if is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                if file == "theme.rs" {
                    assert!(
                        !code.contains(".gamma_multiply("),
                        "theme.rs:{line_no}: translucent gamma_multiply tint forbidden (C2): {code}"
                    );
                    continue;
                }
                assert!(
                    !color_re.is_match(&code),
                    "{file}:{line_no}: raw color literal or gamma_multiply outside theme.rs (A3/C2): {code}"
                );
            }
        }
    }

    /// Quality gate A4 (+ C12): raw font sizes only live in `theme.rs`, none below 12 px,
    /// and the type scale has at most 4 sizes.
    #[test]
    fn a4_font_size_literals_only_exist_in_theme_and_never_below_12() {
        let size_re =
            Regex::new(r"\.size\s*\(\s*\d|FontId::(?:proportional|monospace|new)\s*\(\s*\d")
                .unwrap();

        for (file, source) in ui_source_files() {
            if file == "theme.rs" || is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                assert!(
                    !size_re.is_match(&code),
                    "{file}:{line_no}: raw font size outside theme.rs (A4): {code}"
                );
            }
        }

        let scale = [TEXT_SMALL, TEXT_BODY, TEXT_HEADING, TEXT_LARGE];
        assert!(scale.len() <= 4, "at most 4 font sizes per C12");
        for size in scale {
            assert!(size >= 12.0, "font size {size} < 12.0 violates A4/U6");
        }
        assert_eq!(scale, [12.0, 14.0, 16.0, 22.0]);
    }

    /// Quality gate A5 (+ C4): raw corner radius literals only live in `theme.rs`,
    /// restricted exclusively to `{0, 2, 3, 6}` (no pill radii).
    #[test]
    fn a5_corner_radius_literals_only_exist_in_theme_and_are_limited_to_0_2_3_6() {
        let radius_re = Regex::new(
            r"(?:\.corner_radius|CornerRadius::same)\s*\(\s*\d|(?:rect_filled|rect_stroke|focus_ring|rounded_rect_path)\s*\([^)]*,\s*\d",
        )
        .unwrap();
        let rect_radius_re = Regex::new(r"\.rect\s*\(\s*[^,]+,\s*\d").unwrap();

        for (file, source) in ui_source_files() {
            if file == "theme.rs" || is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                assert!(
                    !radius_re.is_match(&code) && !rect_radius_re.is_match(&code),
                    "{file}:{line_no}: raw corner radius literal outside theme.rs (A5/C4): {code}"
                );
            }
        }

        // Verify the only radius tokens in theme.rs are 0, 2, 3, 6.
        let allowed = [RADIUS_NONE, RADIUS_ARTWORK, RADIUS_CONTROL, RADIUS_SURFACE];
        assert_eq!(allowed, [0, 2, 3, 6]);

        let theme_src =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui/theme.rs"))
                .unwrap();
        let literal_radius_in_theme =
            Regex::new(r"(?:\.corner_radius|CornerRadius::same)\s*\(\s*(\d+)").unwrap();
        for (line_no, code) in strip_comments_and_tests(&theme_src) {
            for cap in literal_radius_in_theme.captures_iter(&code) {
                let value: u8 = cap[1].parse().unwrap();
                assert!(
                    allowed.contains(&value),
                    "theme.rs:{line_no}: radius {value} not in {{0, 2, 3, 6}}"
                );
            }
        }
    }

    /// Quality gate C5: visuals for both themes disable window and popup drop shadows.
    #[test]
    fn c5_both_themes_disable_shadows() {
        for p in [&Palette::INK, &Palette::PAPER] {
            let v = visuals(p, STROKE_HAIR);
            assert_eq!(v.window_shadow, Shadow::NONE);
            assert_eq!(v.popup_shadow, Shadow::NONE);
        }
    }

    /// Quality gate A16 (+ C9): no angle-bracket placeholder values (`<空>`, `<複数値 — 維持>`, etc.)
    /// anywhere in UI string literals.
    #[test]
    fn a16_no_angle_bracket_placeholders_in_ui_sources() {
        let string_re = Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
        let angle_re = Regex::new(r"<[^<>]+>").unwrap();

        for (file, source) in ui_source_files() {
            if is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                for m in string_re.find_iter(&code) {
                    let literal = m.as_str();
                    assert!(
                        !angle_re.is_match(literal),
                        "{file}:{line_no}: angle-bracket placeholder forbidden (A16/C9): {literal}"
                    );
                }
            }
        }
    }

    /// Checks one production UI string literal against Terminology Spec v2 (`§2.8`, gate A18).
    fn check_terminology_v2_literal(file: &str, line_no: usize, literal: &str) -> Vec<String> {
        let text = literal
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(literal);
        let mut violations = Vec::new();

        // Internal config-file error strings in `theme.rs` are not user-facing UI labels.
        if file == "theme.rs" && text.contains("ui_prefs.json") {
            return violations;
        }

        // 1. Globally forbidden terms across all UI files (§2.8, §5.2).
        for forbidden in [
            "変換 & 正規化",
            "書き出しタブ",
            "メタデータ編集",
            "保存ファイル",
            "保存フォルダー",
            "保存先",
            "書き出",
        ] {
            if text.contains(forbidden) {
                violations.push(format!(
                    "{file}:{line_no}: forbidden term `{forbidden}` (A18): {literal}"
                ));
            }
        }

        // 2. Standalone `正規化` without leading `無音`.
        for (idx, _) in text.match_indices("正規化") {
            if !text[..idx].ends_with("無音") {
                violations.push(format!(
                    "{file}:{line_no}: standalone `正規化` without `無音` (A18): {literal}"
                ));
            }
        }

        // 3. Preset UI must use `登録`, never `保存` (reserves `保存` strictly for Tag Edit overwrite).
        if (text.contains("プリセット")
            || text.contains("presets.json")
            || text.contains("現在の変換設定")
            || text.contains("現在の設定"))
            && text.contains("保存")
        {
            violations.push(format!(
                "{file}:{line_no}: preset wording mixes `保存` instead of `登録` (A18): {literal}"
            ));
        }

        // 4. Convert-only files must never use `保存`.
        if matches!(file, "settings.rs" | "convert_inspector.rs") && text.contains("保存") {
            violations.push(format!(
                "{file}:{line_no}: Convert UI must not use `保存` (A18): {literal}"
            ));
        }

        // 5. Shared/mixed UI files (`mod.rs`, `queue.rs`, `confirm.rs`, `keyboard.rs`) may only
        //    mention `保存` explicitly as `上書き保存` (Tag Edit overwrite branch).
        if matches!(file, "mod.rs" | "queue.rs" | "confirm.rs" | "keyboard.rs") {
            for (idx, _) in text.match_indices("保存") {
                if !text[..idx].ends_with("上書き") {
                    violations.push(format!(
                        "{file}:{line_no}: bare `保存` (not `上書き保存`) in shared/Convert file (A18): {literal}"
                    ));
                }
            }
        }

        // 6. Bare dash placeholder `―` / `—` forbidden in tag editors, diffs, and tool previews
        //    (use `未入力` instead; §2.8).
        if matches!(
            file,
            "convert_inspector.rs" | "metadata_inspector.rs" | "confirm.rs" | "tools.rs"
        ) && (text == "―" || text == "—")
        {
            violations.push(format!(
                "{file}:{line_no}: bare dash placeholder forbidden in tag field (use `未入力`, A18): {literal}"
            ));
        }

        violations
    }

    /// Quality gate A18 (AC5, v2 §2.8 & §5.2): enforces single-verb / single-noun terminology
    /// across all production UI string literals in `src/ui/*.rs`.
    #[test]
    fn a18_terminology_v2_enforces_single_verbs_and_nouns() {
        let string_re = Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
        let mut violations = Vec::new();
        let mut queue_dash_count = 0usize;
        let mut meta_table_dash_count = 0usize;

        for (file, source) in ui_source_files() {
            if is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                for m in string_re.find_iter(&code) {
                    let literal = m.as_str();
                    violations.extend(check_terminology_v2_literal(&file, line_no, literal));
                    if literal == r#""―""# || literal == r#""—""# {
                        match file.as_str() {
                            "queue.rs" => queue_dash_count += 1,
                            "metadata_table.rs" => meta_table_dash_count += 1,
                            _ => {}
                        }
                    }
                }
            }
        }

        // Only duration-unknown (`queue.rs`) and narrow 36 px `#` track-number cell (`metadata_table.rs`)
        // may render `"―"`; all title/artist/album tag cells must render `"未入力"`.
        assert!(
            queue_dash_count <= 1,
            "queue.rs has {queue_dash_count} bare dash literals (expected <= 1 for duration unknown)"
        );
        assert!(
            meta_table_dash_count <= 1,
            "metadata_table.rs has {meta_table_dash_count} bare dash literals (expected <= 1 for 36 px # cell)"
        );
        assert!(
            violations.is_empty(),
            "Terminology v2 (A18) violations ({}):\n{}",
            violations.len(),
            violations.join("\n")
        );
    }

    /// Negative canary proving gate A18 catches every forbidden terminology category.
    #[test]
    fn a18_terminology_v2_canary_rejects_forbidden_terms() {
        let forbidden_samples = [
            ("queue.rs", r#""この内容で書き出す""#),
            ("queue.rs", r#""a.wav を書き出し中""#),
            ("queue.rs", r#"" ファイルを書き出しました""#),
            ("queue.rs", r#""保存フォルダーを開く""#),
            ("confirm.rs", r#""保存先""#),
            ("settings.rs", r#""編集用の保存に。""#),
            ("convert_inspector.rs", r#""書き出し結果""#),
            ("mod.rs", r#""プリセットの保存・管理""#),
            ("mod.rs", r#""現在の変換設定を保存""#),
            ("mod.rs", r#""プリセット「X」を保存しました。""#),
            ("mod.rs", r#""変換 & 正規化""#),
            ("mod.rs", r#""書き出しタブ""#),
            ("mod.rs", r#""メタデータ編集""#),
            ("queue.rs", r#""保存ファイル""#),
            ("settings.rs", r#""音声を正規化""#),
            ("convert_inspector.rs", r#""―""#),
            ("metadata_inspector.rs", r#""―""#),
            ("confirm.rs", r#""―""#),
            ("tools.rs", r#""―""#),
        ];
        for (file, literal) in forbidden_samples {
            let found = check_terminology_v2_literal(file, 1, literal);
            assert!(
                !found.is_empty(),
                "A18 canary failed to reject {file} {literal}"
            );
        }

        // Valid v2 strings must pass cleanly.
        let valid_samples = [
            ("queue.rs", r#""この内容で変換を開始""#),
            ("queue.rs", r#""出力先フォルダーを開く""#),
            ("queue.rs", r#""変更を確認して上書き保存 (Ctrl+S)""#),
            ("queue.rs", r#""上書き保存を実行""#),
            ("mod.rs", r#""プリセットの登録・管理""#),
            ("mod.rs", r#""現在の設定を登録""#),
            ("settings.rs", r#""無音正規化を適用""#),
            ("convert_inspector.rs", r#""未入力""#),
        ];
        for (file, literal) in valid_samples {
            let found = check_terminology_v2_literal(file, 1, literal);
            assert!(
                found.is_empty(),
                "A18 falsely rejected valid string {file} {literal}: {found:?}"
            );
        }
    }

    /// Quality gate C11: no emoji or decorative symbols in UI source files.
    #[test]
    fn c11_no_emoji_or_decorative_symbols_in_ui_sources() {
        for (file, source) in ui_source_files() {
            if is_test_or_harness_file(&file) {
                continue;
            }
            for (line_no, code) in strip_comments_and_tests(&source) {
                for ch in code.chars() {
                    let cp = ch as u32;
                    let is_emoji = (0x1F300..=0x1FAFF).contains(&cp)
                        || (0x2600..=0x27BF).contains(&cp)
                        || (0x2B00..=0x2BFF).contains(&cp);
                    assert!(
                        !is_emoji,
                        "{file}:{line_no}: forbidden emoji/decorative symbol U+{cp:04X} ({ch})"
                    );
                }
            }
        }
    }

    /// Quality gate A12 (§5.4, §7.1): tabular numeral fonts render digits 0-9 with equal width.
    #[test]
    fn a12_numeral_fonts_have_equal_digit_widths() {
        let ctx = Context::default();
        install(&ctx, &UiPreferences::default());
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let fonts = [
                ("font_num_small", font_num_small()),
                ("font_num_table", font_num_table()),
                ("font_num_large", font_num_large()),
                ("Monospace", FontId::new(TEXT_SMALL, FontFamily::Monospace)),
            ];
            for (name, font_id) in fonts {
                let width = |s: &str| {
                    ui.painter()
                        .layout_no_wrap(s.to_owned(), font_id.clone(), Color32::PLACEHOLDER)
                        .size()
                        .x
                };
                let w0 = width("0000");
                let w1 = width("1111");
                let w8 = width("8888");
                assert!(
                    (w0 - w1).abs() < 0.05 && (w0 - w8).abs() < 0.05,
                    "{name}: non-tabular digits: 0000={w0:.3}, 1111={w1:.3}, 8888={w8:.3}"
                );
                for digit in '0'..='9' {
                    let sample: String = std::iter::repeat_n(digit, 4).collect();
                    let w = width(&sample);
                    assert!(
                        (w - w0).abs() < 0.05,
                        "{name}: digit '{digit}' width {w:.3} differs from '0' width {w0:.3}"
                    );
                }
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn system_theme_preference_follows_os_light_and_dark_themes() {
        let ctx = Context::default();
        install(&ctx, &UiPreferences::default());

        let mut out = ctx.run_ui(
            egui::RawInput {
                system_theme: Some(Theme::Light),
                ..Default::default()
            },
            |ui| {
                assert_eq!(ui.ctx().theme(), Theme::Light);
                assert_eq!(palette(ui.ctx()), &Palette::PAPER);
            },
        );
        out.textures_delta.clear();

        let mut out = ctx.run_ui(
            egui::RawInput {
                system_theme: Some(Theme::Dark),
                ..Default::default()
            },
            |ui| {
                assert_eq!(ui.ctx().theme(), Theme::Dark);
                assert_eq!(palette(ui.ctx()), &Palette::INK);
            },
        );
        out.textures_delta.clear();
    }

    /// Verifies Windows bold Japanese (`YuGothB.ttc`) loads cleanly and `badge` family is
    /// unified on `Segoe UI Semibold` without Bahnschrift (v3 §4.2).
    #[cfg(windows)]
    #[test]
    fn system_fonts_load_bold_japanese_and_unify_badge_with_segoe_semibold() {
        let defs = font_definitions(&fonts_dir());
        assert!(
            defs.font_data.contains_key("Japanese Bold"),
            "YuGothB.ttc bold Japanese face should load on Windows (U7)"
        );
        assert!(
            !defs.font_data.contains_key("Bahnschrift"),
            "Bahnschrift must not be loaded in v3 (baseline mismatch; §4.2)"
        );
        let emphasis = defs.families.get(&emphasis_family()).unwrap();
        assert!(
            emphasis.iter().any(|name| name == "Japanese Bold"),
            "emphasis family must include Japanese Bold: {emphasis:?}"
        );
        let badge = defs.families.get(&badge_family()).unwrap();
        assert_eq!(
            badge.first().map(String::as_str),
            Some("Segoe UI Semibold"),
            "badge family must lead with Segoe UI Semibold: {badge:?}"
        );
        assert_eq!(
            badge, emphasis,
            "badge family must share vertical metrics with emphasis family"
        );
    }

    /// Verifies macOS Latin (`HelveticaNeue.ttc`) and bold Japanese (`ヒラギノ角ゴシック W6.ttc`)
    /// load cleanly from `/System/Library/Fonts` and `badge` matches `emphasis`.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_fonts_load_bold_japanese_and_unify_badge_with_emphasis() {
        let defs = font_definitions(&fonts_dir());
        for expected in [
            LATIN_REGULAR_NAME,
            LATIN_SEMIBOLD_NAME,
            LATIN_BOLD_NAME,
            "Japanese",
            "Japanese Bold",
        ] {
            assert!(
                defs.font_data.contains_key(expected),
                "macOS system font {expected:?} should load from /System/Library/Fonts"
            );
        }
        let emphasis = defs.families.get(&emphasis_family()).unwrap();
        assert!(
            emphasis.iter().any(|name| name == "Japanese Bold"),
            "emphasis family must include Japanese Bold: {emphasis:?}"
        );
        let badge = defs.families.get(&badge_family()).unwrap();
        assert_eq!(
            badge.first().map(String::as_str),
            Some(LATIN_SEMIBOLD_NAME),
            "badge family must lead with {LATIN_SEMIBOLD_NAME}: {badge:?}"
        );
        assert_eq!(
            badge, emphasis,
            "badge family must share vertical metrics with emphasis family"
        );
    }

    #[test]
    fn ui_preferences_default_to_system_theme_and_round_trip_safely() {
        assert_eq!(UiPreferences::default().theme, ThemeMode::System);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui_prefs.json");
        assert_eq!(load_ui_preferences_from(&path), UiPreferences::default());

        let saved = UiPreferences {
            theme: ThemeMode::Paper,
            reduce_motion: true,
            zoom_factor: 1.15,
            playback_volume: 0.65,
        };
        save_ui_preferences_to(&path, &saved).unwrap();
        let loaded = load_ui_preferences_from(&path);
        assert_eq!(loaded, saved);

        // Legacy ui_prefs.json without playback_volume defaults cleanly to 1.0.
        fs::write(
            &path,
            br#"{"theme":"ink","reduce_motion":false,"zoom_factor":1.0}"#,
        )
        .unwrap();
        let legacy = load_ui_preferences_from(&path);
        assert_eq!(legacy.theme, ThemeMode::Ink);
        assert!((legacy.playback_volume - 1.0).abs() < f32::EPSILON);

        // Out-of-range volume values clamp cleanly into 0.0..=1.0.
        fs::write(&path, br#"{"playback_volume":2.5}"#).unwrap();
        assert!((load_ui_preferences_from(&path).playback_volume - 1.0).abs() < f32::EPSILON);
        fs::write(&path, br#"{"playback_volume":-0.5}"#).unwrap();
        assert!((load_ui_preferences_from(&path).playback_volume - 0.0).abs() < f32::EPSILON);
    }
}
